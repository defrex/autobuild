use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::Result;

use crate::board::{Board, build_channel_id};
use crate::config::{Config, DirectorMode, board_db_path};
use crate::runner::{
    TurnRequest, compose_lead_prompt, compose_reactive_director_prompt, compose_specialist_prompt,
    run_headless_turn,
};

pub struct Supervisor {
    pub repo_root: PathBuf,
    pub config: Config,
    active_workers: Arc<AtomicUsize>,
}

impl Supervisor {
    pub fn new(repo_root: PathBuf, config: Config) -> Self {
        Self {
            repo_root,
            config,
            active_workers: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn active_count(&self) -> usize {
        self.active_workers.load(Ordering::SeqCst)
    }

    /// Runs the reactive supervisor loop until `shutdown` becomes true (e.g. via Ctrl-C).
    pub fn run_until_shutdown(&self, shutdown: Arc<AtomicBool>) -> Result<()> {
        let poll = Duration::from_millis(self.config.runtime.poll_interval_ms.max(50));
        while !shutdown.load(Ordering::SeqCst) {
            if let Err(err) = self.tick_once() {
                eprintln!("[ab up] supervisor tick error: {err:#}");
            }
            thread::sleep(poll);
        }
        // Wait briefly for in-flight workers to wrap up cleanly on shutdown.
        for _ in 0..50 {
            if self.active_count() == 0 {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        Ok(())
    }

    /// Executes one non-blocking supervisor pass:
    /// 1. Fires due Timers into Wakes.
    /// 2. Spawns runnable Specialist jobs (up to concurrency limit).
    /// 3. Dispatches runnable Wakes for `lead:<slug>` (and `director` if reactive).
    ///
    /// Returns the number of worker threads launched during this tick.
    pub fn tick_once(&self) -> Result<usize> {
        let db_path = board_db_path(&self.repo_root);
        let mut board = Board::open_and_init(&db_path)?;

        // 1. Timer wheel
        let fired = board.fire_due_timers()?;
        for t in &fired {
            eprintln!("[ab up] timer fired {} -> {} ({})", t.id, t.target, t.note);
        }

        let mut launched = 0;

        // 2. Queued specialist jobs
        let queued_jobs = board.list_specialist_jobs(None, Some("queued"))?;
        for job in queued_jobs {
            if self.active_count() >= self.config.runtime.max_concurrent_turns {
                break;
            }
            let Some(build) = board.get_build_by_slug(&job.build_id)? else {
                continue;
            };
            if matches!(build.status.as_str(), "merged" | "aborted") {
                board.finish_specialist_job(
                    &job.id,
                    false,
                    None,
                    None,
                    Some("build already finished"),
                )?;
                continue;
            }
            if build.turns_used >= build.turns_budget {
                self.pause_build_on_budget(
                    &mut board,
                    &build.slug,
                    build.turns_used,
                    build.turns_budget,
                )?;
                continue;
            }

            let write_lease_key = format!("worktree-write:{}", build.slug);
            if job.write_access {
                let got = board.acquire_lease(
                    &write_lease_key,
                    &job.id,
                    self.config.runtime.turn_timeout_seconds as i64 + 60,
                )?;
                if !got {
                    continue;
                }
            }

            if !board.mark_specialist_running(&job.id)? {
                if job.write_access {
                    let _ = board.release_lease(&write_lease_key, Some(&job.id));
                }
                continue;
            }

            let _ = board.increment_build_turns(&build.id)?;
            let ch_id = build_channel_id(&build.slug);
            let channel = board.get_channel(&ch_id)?;
            let recent = board.read_messages(Some(&ch_id), job.thread_id, None, 25)?;
            let last_msg_before = board
                .read_messages(Some(&ch_id), None, None, 1000)?
                .last()
                .map(|m| m.id)
                .unwrap_or(0);

            let prompt = compose_specialist_prompt(
                &self.repo_root,
                &build,
                &job,
                channel.as_ref().and_then(|c| c.pinned_summary.as_deref()),
                &recent,
            )?;

            let actor = format!("{}:{}", job.role, build.slug);
            let runner_cfg = self.config.resolve_role(&job.role);
            let turn_run = board.start_turn_run(
                &actor,
                Some(&build.id),
                &runner_cfg.runner,
                runner_cfg.model.as_deref(),
            )?;

            let req = TurnRequest {
                turn_id: turn_run.id.clone(),
                actor: actor.clone(),
                role: job.role.clone(),
                build_slug: Some(build.slug.clone()),
                workdir: PathBuf::from(&build.worktree_path),
                repo_root: self.repo_root.clone(),
                prompt,
                runner: runner_cfg,
                timeout_seconds: self.config.runtime.turn_timeout_seconds,
            };

            let counter = Arc::clone(&self.active_workers);
            counter.fetch_add(1, Ordering::SeqCst);
            let db_path_clone = db_path.clone();
            let build_slug = build.slug.clone();
            let job_id = job.id.clone();
            let job_role = job.role.clone();
            let job_thread = job.thread_id;
            let job_write = job.write_access;

            eprintln!("[ab up] spawning specialist `{actor}` ({job_id})");
            thread::spawn(move || {
                let res = run_headless_turn(&req);
                if let Ok(mut b) = Board::open_and_init(&db_path_clone) {
                    if job_write {
                        let _ =
                            b.release_lease(&format!("worktree-write:{build_slug}"), Some(&job_id));
                    }
                    let ch = build_channel_id(&build_slug);
                    match res {
                        Ok(out) => {
                            let ok = out.exit_code == 0 && !out.timed_out;
                            let _ = b.finish_turn_run(
                                &turn_run.id,
                                Some(out.exit_code),
                                out.duration_ms,
                                Some(&out.transcript_rel_path),
                            );
                            let _ = b.finish_specialist_job(
                                &job_id,
                                ok,
                                Some(out.exit_code),
                                Some(&out.transcript_rel_path),
                                Some(&out.tail_excerpt),
                            );
                            // Check if the specialist posted to the build channel; if not, post fallback summary.
                            let posted = b
                                .read_messages(Some(&ch), None, Some(last_msg_before), 100)
                                .unwrap_or_default()
                                .into_iter()
                                .any(|m| m.author == actor);
                            if !posted {
                                let status_str = if out.timed_out {
                                    "TIMED OUT".to_string()
                                } else if ok {
                                    "completed".to_string()
                                } else {
                                    format!("failed (exit {})", out.exit_code)
                                };
                                let excerpt = if out.tail_excerpt.is_empty() {
                                    String::new()
                                } else {
                                    format!("\n\n```\n{}\n```", out.tail_excerpt)
                                };
                                let _ = b.post_message(
                                    &ch,
                                    job_thread,
                                    "system",
                                    &format!(
                                        "Specialist `{job_role}` ({job_id}) {status_str}. Transcript: `.autobuild/artifacts/{}`{excerpt}",
                                        out.transcript_rel_path
                                    ),
                                    &[],
                                );
                            } else {
                                let _ = b.enqueue_wake(
                                    &format!("lead:{build_slug}"),
                                    "specialist_done",
                                    Some(&ch),
                                    None,
                                );
                            }
                        }
                        Err(err) => {
                            let _ = b.finish_turn_run(&turn_run.id, Some(-1), 0, None);
                            let _ = b.finish_specialist_job(
                                &job_id,
                                false,
                                Some(-1),
                                None,
                                Some(&err.to_string()),
                            );
                            let _ = b.post_message(
                                &ch,
                                job_thread,
                                "system",
                                &format!(
                                    "Specialist `{job_role}` ({job_id}) failed to launch: {err}"
                                ),
                                &[],
                            );
                        }
                    }
                }
                counter.fetch_sub(1, Ordering::SeqCst);
            });

            launched += 1;
        }

        // 3. Pending wakes for reactive coordinators (`lead:<slug>` and reactive `director`)
        let pending_wakes = board.list_pending_wakes(None)?;
        let mut seen_targets = HashSet::new();
        for w in pending_wakes {
            if self.active_count() >= self.config.runtime.max_concurrent_turns {
                break;
            }
            if !seen_targets.insert(w.target.clone()) {
                continue;
            }

            if w.target == "director" {
                if self.config.director.mode == DirectorMode::Interactive
                    || board.get_active_lease("director:interactive")?.is_some()
                {
                    continue;
                }
                if self.dispatch_reactive_director(&mut board, &db_path)? {
                    launched += 1;
                }
            } else if let Some(slug) = w.target.strip_prefix("lead:")
                && self.dispatch_reactive_lead(&mut board, &db_path, slug)?
            {
                launched += 1;
            }
        }

        Ok(launched)
    }

    fn pause_build_on_budget(
        &self,
        board: &mut Board,
        slug: &str,
        used: i64,
        budget: i64,
    ) -> Result<()> {
        let Some(build) = board.get_build_by_slug(slug)? else {
            return Ok(());
        };
        if build.status == "blocked"
            && build
                .blocked_reason
                .as_deref()
                .unwrap_or("")
                .contains("budget")
        {
            return Ok(());
        }
        let reason = format!("turn budget exhausted ({used}/{budget})");
        board.update_build_fields(slug, Some("blocked"), None, None, Some(Some(&reason)), None)?;
        let _ = board.post_message(
            "escalations",
            None,
            "system",
            &format!(
                "@director Build `{slug}` paused: {reason}. Run `ab build budget {slug} --add <n>` to resume."
            ),
            &[],
        );
        Ok(())
    }

    fn dispatch_reactive_lead(
        &self,
        board: &mut Board,
        db_path: &Path,
        slug: &str,
    ) -> Result<bool> {
        let target = format!("lead:{slug}");
        let Some(build) = board.get_build_by_slug(slug)? else {
            let claimed = board.claim_wakes_for_target(&target)?;
            let ids: Vec<i64> = claimed.iter().map(|w| w.id).collect();
            board.complete_wakes(&ids)?;
            return Ok(false);
        };
        if matches!(build.status.as_str(), "merged" | "aborted") {
            let claimed = board.claim_wakes_for_target(&target)?;
            let ids: Vec<i64> = claimed.iter().map(|w| w.id).collect();
            board.complete_wakes(&ids)?;
            return Ok(false);
        }

        if build.turns_used >= build.turns_budget {
            self.pause_build_on_budget(board, slug, build.turns_used, build.turns_budget)?;
            let claimed = board.claim_wakes_for_target(&target)?;
            let ids: Vec<i64> = claimed.iter().map(|w| w.id).collect();
            board.complete_wakes(&ids)?;
            return Ok(false);
        }

        let lease_key = format!("turn:{target}");
        let got = board.acquire_lease(
            &lease_key,
            "supervisor",
            self.config.runtime.turn_timeout_seconds as i64 + 60,
        )?;
        if !got {
            return Ok(false);
        }

        let claimed = board.claim_wakes_for_target(&target)?;
        if claimed.is_empty() {
            let _ = board.release_lease(&lease_key, Some("supervisor"));
            return Ok(false);
        }
        let wake_ids: Vec<i64> = claimed.iter().map(|w| w.id).collect();

        let _ = board.increment_build_turns(&build.id)?;
        let ch = build_channel_id(slug);
        let cursor = board.get_cursor(&target, &ch)?;
        let unread = board.read_messages(Some(&ch), None, Some(cursor), 100)?;
        let last_seen = unread.last().map(|m| m.id).unwrap_or(cursor);
        let channel = board.get_channel(&ch)?;
        let jobs = board.list_specialist_jobs(Some(&build.id), None)?;
        let prompt = compose_lead_prompt(
            &self.repo_root,
            &build,
            channel.as_ref().and_then(|c| c.pinned_summary.as_deref()),
            &unread,
            &jobs,
        )?;

        let runner_cfg = self.config.resolve_role("lead");
        let turn_run = board.start_turn_run(
            &target,
            Some(&build.id),
            &runner_cfg.runner,
            runner_cfg.model.as_deref(),
        )?;

        let req = TurnRequest {
            turn_id: turn_run.id.clone(),
            actor: target.clone(),
            role: "lead".to_string(),
            build_slug: Some(build.slug.clone()),
            workdir: PathBuf::from(&build.worktree_path),
            repo_root: self.repo_root.clone(),
            prompt,
            runner: runner_cfg,
            timeout_seconds: self.config.runtime.turn_timeout_seconds,
        };

        let counter = Arc::clone(&self.active_workers);
        counter.fetch_add(1, Ordering::SeqCst);
        let db_path_clone = db_path.to_path_buf();

        eprintln!(
            "[ab up] waking `{target}` ({} coalesced wake(s))",
            wake_ids.len()
        );
        thread::spawn(move || {
            let res = run_headless_turn(&req);
            if let Ok(mut b) = Board::open_and_init(&db_path_clone) {
                match res {
                    Ok(out) => {
                        let _ = b.finish_turn_run(
                            &turn_run.id,
                            Some(out.exit_code),
                            out.duration_ms,
                            Some(&out.transcript_rel_path),
                        );
                        if last_seen > cursor {
                            let _ = b.set_cursor(&target, &ch, last_seen);
                        }
                    }
                    Err(err) => {
                        let _ = b.finish_turn_run(&turn_run.id, Some(-1), 0, None);
                        let _ = b.post_message(
                            "escalations",
                            None,
                            "system",
                            &format!("Failed to run turn for `{target}`: {err}"),
                            &[],
                        );
                    }
                }
                let _ = b.complete_wakes(&wake_ids);
                let _ = b.release_lease(&lease_key, Some("supervisor"));
            }
            counter.fetch_sub(1, Ordering::SeqCst);
        });

        Ok(true)
    }

    fn dispatch_reactive_director(&self, board: &mut Board, db_path: &Path) -> Result<bool> {
        let target = "director".to_string();
        let lease_key = "turn:director".to_string();
        let got = board.acquire_lease(
            &lease_key,
            "supervisor",
            self.config.runtime.turn_timeout_seconds as i64 + 60,
        )?;
        if !got {
            return Ok(false);
        }

        let claimed = board.claim_wakes_for_target(&target)?;
        if claimed.is_empty() {
            let _ = board.release_lease(&lease_key, Some("supervisor"));
            return Ok(false);
        }
        let wake_ids: Vec<i64> = claimed.iter().map(|w| w.id).collect();

        let builds = board.list_builds(false)?;
        let mut unread_blocks = Vec::new();
        let mut new_cursors = Vec::new();
        for ch in ["general", "intake", "merges", "escalations"] {
            let cur = board.get_cursor(&target, ch)?;
            let msgs = board.read_messages(Some(ch), None, Some(cur), 100)?;
            if let Some(last) = msgs.last() {
                new_cursors.push((ch.to_string(), last.id));
                unread_blocks.push((ch.to_string(), msgs));
            }
        }

        let prompt = compose_reactive_director_prompt(&self.repo_root, &builds, &unread_blocks)?;
        let runner_cfg = self.config.resolve_role("director");
        let turn_run = board.start_turn_run(
            &target,
            None,
            &runner_cfg.runner,
            runner_cfg.model.as_deref(),
        )?;

        let req = TurnRequest {
            turn_id: turn_run.id.clone(),
            actor: target.clone(),
            role: "director".to_string(),
            build_slug: None,
            workdir: self.repo_root.clone(),
            repo_root: self.repo_root.clone(),
            prompt,
            runner: runner_cfg,
            timeout_seconds: self.config.runtime.turn_timeout_seconds,
        };

        let counter = Arc::clone(&self.active_workers);
        counter.fetch_add(1, Ordering::SeqCst);
        let db_path_clone = db_path.to_path_buf();

        eprintln!(
            "[ab up] waking reactive `director` ({} coalesced wake(s))",
            wake_ids.len()
        );
        thread::spawn(move || {
            let res = run_headless_turn(&req);
            if let Ok(mut b) = Board::open_and_init(&db_path_clone) {
                match res {
                    Ok(out) => {
                        let _ = b.finish_turn_run(
                            &turn_run.id,
                            Some(out.exit_code),
                            out.duration_ms,
                            Some(&out.transcript_rel_path),
                        );
                        for (ch, id) in new_cursors {
                            let _ = b.set_cursor(&target, &ch, id);
                        }
                    }
                    Err(err) => {
                        let _ = b.finish_turn_run(&turn_run.id, Some(-1), 0, None);
                        eprintln!("[ab up] reactive director failed: {err}");
                    }
                }
                let _ = b.complete_wakes(&wake_ids);
                let _ = b.release_lease(&lease_key, Some("supervisor"));
            }
            counter.fetch_sub(1, Ordering::SeqCst);
        });

        Ok(true)
    }
}
