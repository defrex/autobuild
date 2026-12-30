//! Dispatch of repo-level custom reactive role turns (ADR 024 §2, runtime.md §1 item 2).
//!
//! A reactive custom role runs like the reactive Director: in the main checkout, under its own
//! `turn:<name>` lease, uncounted by `[runtime].max_concurrent_turns`, with fresh and resumed
//! prompt variants composed before the fenced launch transaction. Admission additionally goes
//! through the durable `role_circuit_breakers` loop backstop inside that same transaction.

use super::*;
use crate::board::lifecycle::hold_blocks_launch_tx;
use crate::runner::{
    CustomRolePromptInput, ResponderChannelContext, compose_custom_role_prompt,
    custom_role_refresh_sections,
};

/// `max_turns_per_hour` when a reactive role leaves it unset (ADR 024 §3).
pub const DEFAULT_MAX_TURNS_PER_HOUR: u16 = 20;

impl Supervisor {
    /// Dispatches pending wakes for the enabled reactive custom role `name`. Returns whether a
    /// turn launched. Disabled or removed roles are skipped by the caller and keep their wakes.
    pub(super) fn dispatch_reactive_custom_role(
        &self,
        board: &mut Board,
        db_path: &Path,
        name: &str,
    ) -> Result<bool> {
        let target = name.to_owned();
        let Some(binding) = board.instance(name)? else {
            return Ok(false);
        };
        if !Path::new(&binding.home).is_dir() {
            return Ok(false);
        }
        let name = binding.role.as_str();
        let profile = self.profile.as_ref().map(|ctx| ctx.current());
        let workdir = PathBuf::from(&binding.home);
        let (role, config_runner) = if let Some(p) = profile {
            let Some(r) = p
                .roster
                .get(name)
                .filter(|r| r.kind == crate::config::roster::Kind::Reactive)
            else {
                return Ok(false);
            };
            (
                crate::config::RoleConfig {
                    allow: Some(board.effective_grants(&binding.id, &r.allow)?),
                    max_turns_per_hour: r.max_turns_per_hour,
                    ..Default::default()
                },
                r.launch.clone(),
            )
        } else {
            let Some(role) = self.config.custom_reactive(name).cloned() else {
                return Ok(false);
            };
            (role, self.config.resolve_role(name))
        };

        // Cheap pre-checks; the fenced launch transaction re-validates both.
        if board.role_circuit_breaker(name)?.is_some_and(|b| b.paused)
            || hold_blocks_launch_tx(board.conn(), &target, None)?.is_some()
        {
            return Ok(false);
        }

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

        let pending_timers = match pending_prompt_timers(board, &target) {
            Ok(t) => t,
            Err(err) => {
                give_back(board);
                return Err(err.context(format!(
                    "failed to read pending timers for the `{target}` prompt"
                )));
            }
        };
        let display_tz_section = crate::runner::format_display_timezone_section(
            &board
                .display_timezone()
                .unwrap_or_else(|_| crate::timezone::DisplayTimezone::unset()),
            chrono::Utc::now(),
        );

        let channel_names: Vec<String> = board
            .responder_channels(&self.config, &target)?
            .into_iter()
            .map(str::to_owned)
            .collect();
        let mut summaries = Vec::with_capacity(channel_names.len());
        for ch in &channel_names {
            match board.get_channel(ch) {
                Ok(c) => summaries.push(c.and_then(|c| c.pinned_summary)),
                Err(err) => {
                    give_back(board);
                    return Err(err);
                }
            }
        }
        let channels: Vec<ResponderChannelContext<'_>> = channel_names
            .iter()
            .zip(&summaries)
            .map(|(ch, summary)| ResponderChannelContext {
                name: ch,
                description: self
                    .config
                    .channels
                    .get(ch)
                    .and_then(|c| c.description.as_deref()),
                pinned_summary: summary.as_deref(),
            })
            .collect();
        let covered: Vec<&str> = channel_names.iter().map(String::as_str).collect();

        let runner_target = RunnerTarget::repo(name);
        let destinations = if profile.is_some() {
            match board.destinations(&claimed) {
                Ok(text) => Some(text),
                Err(e) => {
                    give_back(board);
                    return Err(e);
                }
            }
        } else {
            None
        };
        let composed = (|| {
            let runner_cfg = board
                .preview_effective_runner(&runner_target, &config_runner)?
                .runner;
            let resume_ctx = self.resume_context(&runner_cfg, &workdir);
            let resume_plan =
                crate::resume::coordinator_resume_plan(board, &target, &resume_ctx)?.ok();
            let dm = DmTurnRead::load(board, &target)?;
            let mut unread_blocks = Vec::new();
            let mut fresh_delivery = PromptDelivery::new();
            let mut fresh_notices = String::new();
            let mut deltas = Vec::new();
            let mut resume_delivery = resume_plan.as_ref().map(|p| p.prev_delivery.clone());
            for &ch in &covered {
                let cur = board.get_cursor(&target, ch)?;
                let fresh = crate::resume::read_channel(board, &target, ch, cur)?;
                fresh_delivery.set_through(ch, fresh.through);
                fresh_notices.push_str(&more_unread_notice(
                    ch,
                    fresh.through,
                    fresh.delta.more_unread,
                ));
                if !fresh.delta.messages.is_empty() {
                    unread_blocks.push((ch.to_string(), fresh.delta.messages));
                }
                if let (Some(plan), Some(delivery)) = (&resume_plan, resume_delivery.as_mut()) {
                    let since = crate::resume::delta_since(cur, &plan.prev_delivery, ch);
                    let read = crate::resume::read_channel(board, &target, ch, since)?;
                    delivery.set_through(ch, read.through);
                    deltas.push(read.delta);
                }
            }
            let mut cross = board.cross_channel_wake_messages(
                &claimed,
                &target,
                &cross_excluding_dm(
                    if self.config.roster.is_some() {
                        &[]
                    } else {
                        &covered
                    },
                    dm.as_ref(),
                ),
            )?;
            cross.retain(|m| {
                !unread_blocks
                    .iter()
                    .any(|(_, page)| page.iter().any(|p| p.id == m.id))
            });
            fresh_delivery.add_cross(cross.iter().map(|m| m.id));
            let dm_fresh_section = dm.as_ref().map(|dm| {
                if let Some(p) = profile {
                    fresh_delivery.set_through(dm.id(), dm.fresh.through);
                    crate::runner::direct_messages::profile_section(
                        &dm.prompt_context(),
                        &p.state_dir,
                        true,
                    )
                } else {
                    dm.fresh_section(&mut fresh_delivery, &self.repo_root)
                }
            });
            if let (Some(dm), Some(plan), Some(delivery)) =
                (&dm, &resume_plan, resume_delivery.as_mut())
            {
                deltas.push(dm.resume_delta(board, &target, &plan.prev_delivery, delivery)?);
            }
            let dm_refresh_section = dm.as_ref().map(|dm| match profile {
                Some(p) => crate::runner::direct_messages::profile_section(
                    &dm.prompt_context(),
                    &p.state_dir,
                    false,
                ),
                None => dm.refresh_section(),
            });

            let mut fresh_prompt = if let Some(p) = profile {
                let skill = crate::skills::profile_skill(p, name)?;
                let mut prompt = format!(
                    "{skill}\nActor: {target}\nHome: {}\nBoard state: {}\n",
                    workdir.display(),
                    p.state_dir.display()
                );
                for section in custom_role_refresh_sections(
                    &target,
                    &role,
                    &channels,
                    &pending_timers,
                    &display_tz_section,
                ) {
                    push_prompt_section(&mut prompt, &crate::runner::profile_guidance(&section));
                }
                for (ch, msgs) in &unread_blocks {
                    push_prompt_section(
                        &mut prompt,
                        &crate::runner::profile_messages(ch, msgs, &p.state_dir),
                    );
                }
                for msg in &cross {
                    push_prompt_section(
                        &mut prompt,
                        &crate::runner::profile_messages(
                            &msg.channel_id,
                            std::slice::from_ref(msg),
                            &p.state_dir,
                        ),
                    );
                }
                prompt
            } else {
                compose_custom_role_prompt(&CustomRolePromptInput {
                    layout: &self.prompt_layout()?,
                    actor: &target,
                    name,
                    role: &role,
                    channels: &channels,
                    unread_blocks: &unread_blocks,
                    cross_channel_messages: &cross,
                    pending_timers: &pending_timers,
                    display_timezone: &display_tz_section,
                })?
            };
            fresh_prompt.push_str(&fresh_notices);
            if let Some(section) = &dm_fresh_section {
                push_prompt_section(&mut fresh_prompt, section);
            }
            Ok::<_, anyhow::Error>((
                runner_cfg,
                resume_ctx,
                resume_plan,
                resume_delivery,
                deltas,
                cross,
                fresh_prompt,
                fresh_delivery,
                dm_refresh_section,
            ))
        })();
        let (
            runner_cfg,
            resume_ctx,
            resume_plan,
            resume_delivery,
            deltas,
            cross,
            fresh_prompt,
            fresh_delivery,
            dm_refresh_section,
        ) = match composed {
            Ok(v) => v,
            Err(err) => {
                // A compose error changes no state: give the wakes and the lease back.
                give_back(board);
                return Err(err);
            }
        };

        let turn_id = new_turn_id();
        let transcript_rel = turn_transcript_rel_path(&turn_id);
        let resume_variant = match (resume_plan, resume_delivery) {
            (Some(plan), Some(mut delivery)) => {
                let (already, new_cross): (Vec<_>, Vec<_>) = cross
                    .iter()
                    .cloned()
                    .partition(|m| plan.prev_delivery.cross.contains(&m.id));
                delivery.add_cross(new_cross.iter().map(|m| m.id));
                let already_ids: Vec<i64> = already.iter().map(|m| m.id).collect();
                let mut prompt =
                    crate::resume::compose_continuation_prompt(&crate::resume::ContinuationInput {
                        prev_turn_id: &plan.candidate.id,
                        cause: plan.candidate.outcome_cause.as_deref(),
                        elapsed_ms: plan.candidate.duration_ms,
                        ended_at: plan.candidate.ended_at.as_deref(),
                        new_turn_id: &turn_id,
                        updated_assignment: None,
                        deltas: &deltas,
                        cross_new: &new_cross,
                        cross_already_delivered: &already_ids,
                    });
                for section in custom_role_refresh_sections(
                    &target,
                    &role,
                    &channels,
                    &pending_timers,
                    &display_tz_section,
                ) {
                    if profile.is_some() {
                        push_prompt_section(
                            &mut prompt,
                            &crate::runner::profile_guidance(&section),
                        );
                    } else {
                        push_prompt_section(&mut prompt, &section);
                    }
                }
                if let Some(section) = &dm_refresh_section {
                    push_prompt_section(&mut prompt, section);
                }
                Some((prompt, delivery, plan))
            }
            _ => None,
        };

        let fresh_mode = fresh_launch_mode(&runner_cfg);
        let fresh_session = fresh_mode.launch_session_id().map(str::to_string);
        let resume_choice = resume_variant
            .as_ref()
            .and_then(|(_, d, plan)| resume_choice_for(&plan.mode, d, true));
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
            capture: Some(RunnerCapture {
                target: runner_target,
                config_runner: &config_runner,
                expected: &runner_cfg,
                director_fallback: None,
            }),
            review_turns_interval: 0,
        };
        let cap = role
            .max_turns_per_hour
            .unwrap_or(DEFAULT_MAX_TURNS_PER_HOUR);
        let turn_run = match board.launch_turn_captured_with_role_limit(&spec, Some(cap)) {
            Ok(Ok(l)) => l.turn,
            Ok(Err(refusal)) => {
                give_back(board);
                match refusal {
                    LaunchRefusal::StampMismatch { .. } => {}
                    LaunchRefusal::RolePaused => self.log_sink.log(format!(
                        "[ab up] reactive role `{target}` paused by its circuit breaker ({cap} turns/hour); run `ab role resume {name}`"
                    )),
                    other => self
                        .log_sink
                        .log(format!("[ab up] reactive role `{target}` not launched: {other}")),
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

        let (mut prompt, mode) = match resume_variant {
            Some((prompt, _, plan)) if turn_run.resumed_from_turn_id.is_some() => {
                (prompt, plan.mode)
            }
            _ => (fresh_prompt, fresh_mode),
        };
        if let Some(from) = mode.resumed_from() {
            self.log_sink.log(format!(
                "[ab up] resuming `{target}` session from turn `{from}`"
            ));
        }

        if let Some(destinations) = destinations {
            prompt.push_str(&destinations);
        }
        let req = TurnRequest {
            turn_id: turn_run.id.clone(),
            actor: target.clone(),
            role: name.to_string(),
            build_slug: None,
            build_branch: None,
            target_branch: None,
            workdir: workdir.clone(),
            repo_root: self.repo_root.clone(),
            prompt,
            runner: runner_cfg,
            timeout_seconds: self.config.runtime.turn_timeout_seconds,
            override_scope: turn_run.override_scope.clone(),
            process_registry: Some(Arc::clone(&self.process_registry)),
        };

        let (worker_guard, mut ctl, fenced) = self.begin_worker(
            &turn_run.id,
            if binding.assignment_id.is_some() {
                WorkerKind::Assignment
            } else {
                WorkerKind::Coordinator
            },
        );
        ctl.mode = mode;
        if let Some(ctx) = &self.profile {
            ctl.child = Some(ctx.identity.child(workdir, None));
            ctl.assignment = binding.assignment_id;
            ctl.pinned_db = Some(db_path.into());
        }
        self.install_turn_hooks(&mut ctl, db_path, &turn_run.id);
        let db_path_clone = db_path.to_path_buf();
        let holder = self.holder.clone();
        let log_sink = self.log_sink.clone();
        log_sink.log(format!(
            "[ab up] waking reactive role `{target}` ({} coalesced wake(s))",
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
            let input = completion_input(&req.turn_id, res, holder, Some(resume_ctx), failure);
            finish_turn(
                ctl.cancel.requested().and_then(|r| r.deadline),
                &db_path_clone,
                &input,
                &log_sink,
                &format!("reactive role `{target}` turn"),
            );
            drop(worker_guard);
        });
        Ok(true)
    }
}
