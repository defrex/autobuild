//! Dispatch of chat-agent turns (ADR 027 §3, runtime.md §1 item 2).
//!
//! A chat agent runs like a reactive custom role: in the main checkout, under its own
//! `turn:<peer>` lease, uncounted by `[runtime].max_concurrent_turns`, behind the reactive-role
//! circuit breaker. Unlike every other coordinator it resumes its previous native session on
//! every turn (one continuous conversation per chat) and falls back to a fresh turn with the
//! bounded chat history when it cannot.

use super::*;
use crate::board::lifecycle::hold_blocks_launch_tx;
use crate::runner::{
    CHAT_HISTORY_READ_LIMIT, ChatPromptInput, chat_resume_candidate, compose_chat_agent_prompt,
    compose_chat_agent_resume_prompt,
};
use custom_role::DEFAULT_MAX_TURNS_PER_HOUR;

impl Supervisor {
    /// Dispatches pending wakes for the chat agent `peer`. Returns whether a turn launched.
    pub(super) fn dispatch_chat_agent(
        &self,
        board: &mut Board,
        db_path: &Path,
        peer: &str,
    ) -> Result<bool> {
        let Some(agent) = board.chat_agent(peer)? else {
            return Ok(false);
        };
        // An archived chat's stray wakes are dropped; the launch tx re-checks (ADR 027 §4).
        if board.chat_is_archived(peer)? {
            board.drop_pending_wakes_for_target(peer)?;
            return Ok(false);
        }
        // Cheap pre-checks; the fenced launch transaction re-validates both.
        if board.role_circuit_breaker(peer)?.is_some_and(|b| b.paused)
            || hold_blocks_launch_tx(board.conn(), peer, None)?.is_some()
        {
            return Ok(false);
        }
        if crate::board::assignments::check_home(board.conn(), peer).is_err() {
            return Ok(false);
        }
        let binding = board.instance(peer)?.context("missing chat")?;
        let workdir = if binding.home.is_empty() {
            self.repo_root.clone()
        } else {
            PathBuf::from(binding.home)
        };
        let pinned = board
            .conn()
            .prepare("SELECT 1 FROM instance_home_pins WHERE instance_id=?")?
            .exists([peer])?;
        let target = peer.to_string();
        let lease_key = format!("turn:{target}");
        let lease_holder = format!("supervisor:{}", &Uuid::new_v4().simple().to_string()[..12]);
        let lease_ttl = self.turn_lease_ttl_seconds()?;
        if !board.acquire_lease(&lease_key, &lease_holder, lease_ttl)? {
            return Ok(false);
        }
        let claimed = board.claim_wakes_for_target(&target)?;
        if claimed.is_empty() {
            let _ = board.release_lease(&lease_key, Some(&lease_holder));
            return Ok(false);
        }
        let wake_ids: Vec<i64> = claimed.iter().map(|w| w.id).collect();
        let give_back = |board: &mut Board| {
            let _ = board.requeue_unstamped_wakes(&wake_ids);
            let _ = board.release_lease(&lease_key, Some(&lease_holder));
        };

        // ADR 027 §2: runner and model come from the chat agent row, never from ADR 009
        // overrides or role configuration.
        let runner_cfg = ResolvedRoleRunner {
            runner: agent.runner.clone(),
            model: agent.model.clone(),
            args: Vec::new(),
        };
        let turn_id = new_turn_id();
        let composed = (|| {
            let Some(dm) = DmTurnRead::load(board, &target)? else {
                anyhow::bail!("chat agent `{target}` has no DM channel");
            };
            let display_tz = crate::runner::format_display_timezone_section(
                &board
                    .display_timezone()
                    .unwrap_or_else(|_| crate::timezone::DisplayTimezone::unset()),
                chrono::Utc::now(),
            );
            let mut history: Vec<_> = board
                .read_recent_messages(Some(dm.id()), None, CHAT_HISTORY_READ_LIMIT)?
                .into_iter()
                .filter(|m| m.id <= dm.cursor)
                .collect();
            history.sort_by_key(|m| m.id);
            let mut fresh_delivery = PromptDelivery::new();
            fresh_delivery.set_through(dm.id(), dm.fresh.through);
            let fresh_prompt = if let Some(ctx) = &self.profile {
                let state = &ctx.identity.state;
                let mut prompt = format!(
                    "You are @{target}, a chat agent in {}. Reply only via ab msg post {}.\n{display_tz}",
                    workdir.display(),
                    dm.id()
                );
                prompt.push_str(&crate::runner::profile_messages(dm.id(), &history, state));
                prompt.push_str(&crate::runner::profile_messages(
                    dm.id(),
                    dm.prompt_context().unread,
                    state,
                ));
                prompt
            } else {
                compose_chat_agent_prompt(&ChatPromptInput {
                    layout: &self.prompt_layout()?,
                    peer: &target,
                    display_timezone: &display_tz,
                    history: &history,
                    dm: dm.prompt_context(),
                })
            };

            let latest = board.latest_finished_turn_for_actor(&target)?;
            let resume = match chat_resume_candidate(latest.as_ref()) {
                Some((prev, session)) => {
                    let prev_delivery = prev
                        .prompt_delivery
                        .as_deref()
                        .and_then(PromptDelivery::parse)
                        .unwrap_or_default();
                    let mut delivery = prev_delivery.clone();
                    let delta = dm.resume_delta(board, &target, &prev_delivery, &mut delivery)?;
                    let prompt = if let Some(ctx) = &self.profile {
                        format!(
                            "Continue chat {target} from {}. Reply privately with ab msg post {}.\n{display_tz}\n{}",
                            prev.id,
                            dm.id(),
                            crate::runner::profile_messages(
                                dm.id(),
                                &delta.messages,
                                &ctx.identity.state
                            )
                        )
                    } else {
                        compose_chat_agent_resume_prompt(
                            &turn_id,
                            prev,
                            &delta,
                            dm.id(),
                            &display_tz,
                            &self.repo_root,
                        )
                    };
                    let mode = LaunchMode::Resume {
                        session_id: session.to_string(),
                        from_turn_id: prev.id.clone(),
                    };
                    Some((prompt, delivery, mode))
                }
                None => None,
            };
            Ok::<_, anyhow::Error>((fresh_prompt, fresh_delivery, resume))
        })();
        let (fresh_prompt, fresh_delivery, resume_variant) = match composed {
            Ok(v) => v,
            Err(err) => {
                // A compose error changes no state: give the wakes and the lease back.
                give_back(board);
                return Err(err);
            }
        };

        let transcript_rel = turn_transcript_rel_path(&turn_id);
        let fresh_mode = fresh_launch_mode(&runner_cfg);
        let fresh_session = fresh_mode.launch_session_id().map(str::to_string);
        let resume_choice = resume_variant
            .as_ref()
            .and_then(|(_, delivery, mode)| resume_choice_for(mode, delivery, true));
        let spec = LaunchSpec {
            turn_id: &turn_id,
            actor: &target,
            build_id: None,
            runner: &runner_cfg.runner,
            model: runner_cfg.model.as_deref(),
            transcript_path: &transcript_rel,
            supervisor_holder: self.holder.as_deref(),
            lease_holder: Some(&lease_holder),
            resumed_from_turn_id: None,
            runner_session_id: fresh_session.as_deref(),
            session_source: fresh_session.as_ref().map(|_| SessionSource::Preassigned),
            prompt_delivery: Some(&fresh_delivery),
            claimed_wake_ids: &wake_ids,
            specialist: None,
            resume: resume_choice,
            capture: None,
            review_turns_interval: 0,
        };
        let turn_run = match board
            .launch_turn_captured_with_role_limit(&spec, Some(DEFAULT_MAX_TURNS_PER_HOUR))
        {
            Ok(Ok(l)) => l.turn,
            Ok(Err(refusal)) => {
                // `ChatArchived` already retired the wakes in-tx; requeueing is then a no-op,
                // and the lease is always released.
                give_back(board);
                match refusal {
                    LaunchRefusal::StampMismatch { .. } | LaunchRefusal::ChatArchived => {}
                    // The breaker posted its one notice in the chat (ADR 027 §3).
                    LaunchRefusal::RolePaused => self.log_sink.log(format!(
                        "[ab up] chat agent `{target}` paused by its circuit breaker ({DEFAULT_MAX_TURNS_PER_HOUR} turns/hour); run `ab role resume {target}`"
                    )),
                    other => self
                        .log_sink
                        .log(format!("[ab up] chat agent `{target}` not launched: {other}")),
                }
                return Ok(false);
            }
            Err(err) => {
                self.abandon_coordinator_launch(
                    board,
                    &target,
                    &wake_ids,
                    &lease_key,
                    &lease_holder,
                    &err,
                );
                return Ok(false);
            }
        };

        let (prompt, mode) = match resume_variant {
            Some((prompt, _, mode)) if turn_run.resumed_from_turn_id.is_some() => (prompt, mode),
            _ => (fresh_prompt, fresh_mode),
        };
        if let Some(from) = mode.resumed_from() {
            self.log_sink.log(format!(
                "[ab up] resuming chat agent `{target}` session from turn `{from}`"
            ));
        }

        let req = TurnRequest {
            turn_id: turn_run.id.clone(),
            actor: target.clone(),
            role: target.clone(),
            build_slug: None,
            build_branch: None,
            target_branch: None,
            workdir: workdir.clone(),
            repo_root: self.repo_root.clone(),
            prompt,
            runner: runner_cfg,
            timeout_seconds: self.config.runtime.turn_timeout_seconds,
            override_scope: None,
            process_registry: Some(Arc::clone(&self.process_registry)),
        };

        let (worker_guard, mut ctl, fenced) =
            self.begin_worker(&turn_run.id, WorkerKind::Coordinator);
        ctl.mode = mode;
        if self.profile.is_some() || (pinned && workdir != self.repo_root) {
            ctl.child = self
                .admission
                .as_ref()
                .map(|a| a.identity.child(workdir, None));
        }
        if pinned {
            ctl.pinned_db = Some(db_path.into());
        }
        self.install_turn_hooks(&mut ctl, db_path, &turn_run.id);
        let db_path_clone = db_path.to_path_buf();
        let holder = self.holder.clone();
        let log_sink = self.log_sink.clone();
        log_sink.log(format!(
            "[ab up] waking chat agent `{target}` ({} coalesced wake(s))",
            wake_ids.len()
        ));
        let artifacts = db_path.parent().unwrap().join("artifacts");
        let timeout_seconds = req.timeout_seconds;
        let transcript_rel = turn_run
            .transcript_path
            .clone()
            .unwrap_or_else(|| transcript_rel.clone());
        thread::spawn(move || {
            let res = run_headless_turn_with(&req, &ctl);
            if fenced.load(Ordering::SeqCst) {
                log_sink.log(format!(
                    "[ab up] fenced: skipped completion of turn `{}` (supervisor lease lost)",
                    req.turn_id
                ));
                drop(worker_guard);
                return;
            }
            let failure = failure_in(&res, timeout_seconds, &artifacts, &transcript_rel).map(|f| {
                CoordinatorFailure {
                    status: f.status,
                    snippet: f.snippet,
                    director: None,
                }
            });
            let input = completion_input(&req.turn_id, res, holder, None, failure);
            finish_turn(
                ctl.cancel.requested().and_then(|r| r.deadline),
                &db_path_clone,
                &input,
                &log_sink,
                &format!("chat agent `{target}` turn"),
            );
            drop(worker_guard);
        });
        Ok(true)
    }

    /// Cancels this supervisor's running turns of chat agents whose DM the user archived
    /// (ADR 027 §4), the way an aborted build's turns are cancelled. Held turns and other
    /// supervisors' turns are skipped. A turn not registered yet is still inside its launch
    /// transaction, which refuses archived chats itself, so only `cancel` is needed.
    pub(super) fn cancel_archived_chat_turns(&self, board: &Board) {
        let turns = match board.open_turns_in_archived_chats() {
            Ok(t) => t,
            Err(err) => {
                self.log_sink
                    .log(format!("[ab up] archived chat scan failed: {err:#}"));
                return;
            }
        };
        let Some(holder) = self.holder.as_deref() else {
            return;
        };
        for t in turns {
            if t.reconcile_hold.is_some() || t.supervisor_holder.as_deref() != Some(holder) {
                continue;
            }
            let deadline =
                std::time::Instant::now() + crate::runner::TERM_GRACE_MAX + Duration::from_secs(2);
            // Repeated per tick until the turn ends; the first request's reason and deadline win.
            self.workers
                .cancel(&t.id, CancelReason::ChatArchived, Some(deadline));
        }
    }
}
