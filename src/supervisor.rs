use std::collections::{HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use uuid::Uuid;

use crate::board::{
    Board, PostOptions, REPO_CHANNELS, build_channel_id, new_turn_id, now_rfc3339,
    turn_transcript_rel_path,
};
use crate::config::{CONFIG_FILE, Config, DirectorMode, board_db_path, config_warnings_from_bytes};
use crate::runner::{
    TurnRequest, compose_lead_prompt, compose_reactive_director_prompt, compose_specialist_prompt,
    run_headless_turn,
};

const TURN_LEASE_GRACE_SECONDS: i64 = 60;

pub const DEFAULT_LOG_BUFFER_CAPACITY: usize = 500;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupervisorLogEntry {
    pub timestamp: String,
    pub message: String,
}

#[derive(Debug)]
pub struct SupervisorLogBuffer {
    capacity: usize,
    entries: Mutex<VecDeque<SupervisorLogEntry>>,
}

impl SupervisorLogBuffer {
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            entries: Mutex::new(VecDeque::with_capacity(
                cap.min(DEFAULT_LOG_BUFFER_CAPACITY),
            )),
        }
    }

    pub fn push(&self, entry: SupervisorLogEntry) {
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        while guard.len() >= self.capacity {
            guard.pop_front();
        }
        guard.push_back(entry);
    }

    pub fn snapshot(&self) -> Vec<SupervisorLogEntry> {
        let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard.iter().cloned().collect()
    }

    pub fn latest(&self) -> Option<SupervisorLogEntry> {
        let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard.back().cloned()
    }

    pub fn len(&self) -> usize {
        let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[derive(Clone)]
pub enum SupervisorLogSink {
    Stderr,
    Buffered {
        buffer: Arc<SupervisorLogBuffer>,
        file_lock: Arc<Mutex<()>>,
        log_path: PathBuf,
    },
}

impl SupervisorLogSink {
    pub fn buffered(buffer: Arc<SupervisorLogBuffer>, log_path: PathBuf) -> Self {
        Self::Buffered {
            buffer,
            file_lock: Arc::new(Mutex::new(())),
            log_path,
        }
    }

    pub fn log(&self, message: impl Into<String>) {
        let message = message.into();
        match self {
            Self::Stderr => {
                eprintln!("{message}");
            }
            Self::Buffered {
                buffer,
                file_lock,
                log_path,
            } => {
                let timestamp = now_rfc3339();
                let line = format!("{timestamp} {message}\n");
                buffer.push(SupervisorLogEntry { timestamp, message });
                let _guard = file_lock.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(parent) = log_path.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(log_path) {
                    let _ = file.write_all(line.as_bytes());
                    let _ = file.flush();
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ConfigFileState {
    Unobserved,
    Missing,
    Present(Vec<u8>),
    ReadError,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ConfigReloadOutcome {
    Unchanged,
    Reloaded,
    ReloadedDefault,
    Error { message: String, logged: bool },
}

pub struct Supervisor {
    pub repo_root: PathBuf,
    pub config: Config,
    active_workers: Arc<AtomicUsize>,
    last_config_state: ConfigFileState,
    last_config_error: Option<String>,
    last_config_warnings: Vec<String>,
    log_sink: SupervisorLogSink,
}

impl Supervisor {
    pub fn new(repo_root: PathBuf, config: Config) -> Self {
        Self::with_log_sink(repo_root, config, SupervisorLogSink::Stderr)
    }

    pub fn with_log_sink(repo_root: PathBuf, config: Config, log_sink: SupervisorLogSink) -> Self {
        Self {
            repo_root,
            config,
            active_workers: Arc::new(AtomicUsize::new(0)),
            last_config_state: ConfigFileState::Unobserved,
            last_config_error: None,
            last_config_warnings: Vec::new(),
            log_sink,
        }
    }

    pub fn active_count(&self) -> usize {
        self.active_workers.load(Ordering::SeqCst)
    }

    fn current_poll_interval(&self) -> Duration {
        Duration::from_millis(self.config.runtime.poll_interval_ms.max(50))
    }

    fn turn_lease_ttl_seconds(&self) -> Result<i64> {
        let timeout_i64 =
            i64::try_from(self.config.runtime.turn_timeout_seconds).with_context(|| {
                format!(
                    "turn_timeout_seconds out of range: {}",
                    self.config.runtime.turn_timeout_seconds
                )
            })?;
        let timeout_floor = timeout_i64
            .checked_add(TURN_LEASE_GRACE_SECONDS)
            .with_context(|| {
                format!(
                    "turn_timeout_seconds + {} overflows i64: {}",
                    TURN_LEASE_GRACE_SECONDS, self.config.runtime.turn_timeout_seconds
                )
            })?;
        Ok(self.config.runtime.lease_ttl_seconds.max(timeout_floor))
    }

    fn record_config_error(&mut self, msg: String) -> ConfigReloadOutcome {
        let logged = self.last_config_error.as_deref() != Some(msg.as_str());
        if logged {
            self.log_sink.log(format!(
                "[ab up] warning: failed to reload autobuild.toml (keeping previous config): {msg}"
            ));
            self.last_config_error = Some(msg.clone());
        }
        ConfigReloadOutcome::Error {
            message: msg,
            logged,
        }
    }

    fn log_config_warnings_if_changed(&mut self, warnings: Vec<String>) {
        if warnings == self.last_config_warnings {
            return;
        }
        for warning in &warnings {
            self.log_sink.log(format!("[ab up] warning: {warning}"));
        }
        self.last_config_warnings = warnings;
    }

    fn reload_config_if_changed(&mut self) -> ConfigReloadOutcome {
        let path = self.repo_root.join(CONFIG_FILE);
        let was_unobserved = self.last_config_state == ConfigFileState::Unobserved;

        match fs::read(&path) {
            Ok(bytes) => {
                let observed = ConfigFileState::Present(bytes);
                if !was_unobserved && observed == self.last_config_state {
                    return ConfigReloadOutcome::Unchanged;
                }
                let raw_bytes = match &observed {
                    ConfigFileState::Present(b) => b.as_slice(),
                    _ => unreachable!(),
                };
                match Config::from_toml_bytes(raw_bytes, &path) {
                    Ok(new_cfg) => {
                        let warnings = config_warnings_from_bytes(raw_bytes);
                        self.last_config_state = observed;
                        self.last_config_error = None;
                        if was_unobserved && new_cfg == self.config {
                            self.log_config_warnings_if_changed(warnings);
                            return ConfigReloadOutcome::Unchanged;
                        }
                        let ui_changed = new_cfg.ui != self.config.ui;
                        self.config = new_cfg;
                        self.log_sink.log(format!(
                            "[ab up] reloaded autobuild.toml (director_mode={:?}, max_concurrent_turns={}, poll_interval_ms={}, turn_timeout_seconds={}, lease_ttl_seconds={})",
                            self.config.director.mode,
                            self.config.runtime.max_concurrent_turns,
                            self.config.runtime.poll_interval_ms,
                            self.config.runtime.turn_timeout_seconds,
                            self.config.runtime.lease_ttl_seconds
                        ));
                        self.log_config_warnings_if_changed(warnings);
                        if ui_changed {
                            self.log_sink.log(
                                "[ab up] note: [ui] settings changed in autobuild.toml; restart `ab up` to apply tui/web/bind changes",
                            );
                        }
                        ConfigReloadOutcome::Reloaded
                    }
                    Err(err) => {
                        self.last_config_state = observed;
                        self.record_config_error(format!("{err:#}"))
                    }
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                if self.last_config_state == ConfigFileState::Missing {
                    return ConfigReloadOutcome::Unchanged;
                }
                self.last_config_state = ConfigFileState::Missing;
                self.last_config_error = None;
                self.last_config_warnings.clear();
                let defaults = Config::default();
                if was_unobserved && self.config == defaults {
                    return ConfigReloadOutcome::Unchanged;
                }
                let ui_changed = defaults.ui != self.config.ui;
                self.config = defaults;
                self.log_sink
                    .log("[ab up] autobuild.toml removed; reloaded default config");
                if ui_changed {
                    self.log_sink.log(
                        "[ab up] note: [ui] settings changed in autobuild.toml; restart `ab up` to apply tui/web/bind changes",
                    );
                }
                ConfigReloadOutcome::ReloadedDefault
            }
            Err(err) => {
                self.last_config_state = ConfigFileState::ReadError;
                self.record_config_error(format!("failed to read {}: {err}", path.display()))
            }
        }
    }

    /// Runs the reactive supervisor loop until `shutdown` becomes true (e.g. via Ctrl-C).
    pub fn run_until_shutdown(&mut self, shutdown: Arc<AtomicBool>) -> Result<()> {
        self.run_until_shutdown_with_sleep(shutdown, thread::sleep)
    }

    fn run_until_shutdown_with_sleep<F: FnMut(Duration)>(
        &mut self,
        shutdown: Arc<AtomicBool>,
        mut sleep_fn: F,
    ) -> Result<()> {
        while !shutdown.load(Ordering::SeqCst) {
            if let Err(err) = self.tick_once() {
                self.log_sink
                    .log(format!("[ab up] supervisor tick error: {err:#}"));
            }
            if shutdown.load(Ordering::SeqCst) {
                break;
            }
            let poll = self.current_poll_interval();
            sleep_fn(poll);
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
    /// 0. Hot-reloads `autobuild.toml` if changed on disk.
    /// 1. Fires due Timers into Wakes.
    /// 2. Spawns runnable Specialist jobs (up to concurrency limit).
    /// 3. Dispatches runnable Wakes for `lead:<slug>` (and `director` if reactive).
    ///
    /// Returns the number of worker threads launched during this tick.
    pub fn tick_once(&mut self) -> Result<usize> {
        let _ = self.reload_config_if_changed();

        let db_path = board_db_path(&self.repo_root);
        let mut board = Board::open_and_init(&db_path)?;

        // 1. Timer wheel
        let fired = board.fire_due_timers()?;
        for t in &fired {
            self.log_sink.log(format!(
                "[ab up] timer fired {} -> {} ({})",
                t.id, t.target, t.note
            ));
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
                let lease_ttl = self.turn_lease_ttl_seconds()?;
                let got = board.acquire_lease(&write_lease_key, &job.id, lease_ttl)?;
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
            let last_msg_before = board.latest_message_id(&ch_id)?;

            let prompt = compose_specialist_prompt(
                &self.repo_root,
                &build,
                &job,
                channel.as_ref().and_then(|c| c.pinned_summary.as_deref()),
                &recent,
            )?;

            let actor = format!("{}:{}", job.role, build.slug);
            let runner_cfg = self.config.resolve_role(&job.role);
            let turn_id = new_turn_id();
            let transcript_rel = turn_transcript_rel_path(&turn_id);
            let turn_run = board.start_turn_run(
                Some(&turn_id),
                &actor,
                Some(&build.id),
                &runner_cfg.runner,
                runner_cfg.model.as_deref(),
                Some(&transcript_rel),
            )?;

            let req = TurnRequest {
                turn_id: turn_run.id.clone(),
                actor: actor.clone(),
                role: job.role.clone(),
                build_slug: Some(build.slug.clone()),
                build_branch: Some(build.branch.clone()),
                target_branch: Some(build.target_branch.clone()),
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
            let log_sink = self.log_sink.clone();

            log_sink.log(format!("[ab up] spawning specialist `{actor}` ({job_id})"));
            thread::spawn(move || {
                let res = run_headless_turn(&req);
                match Board::open_and_init(&db_path_clone) {
                    Ok(mut b) => {
                        if job_write
                            && let Err(err) = b.release_lease(
                                &format!("worktree-write:{build_slug}"),
                                Some(&job_id),
                            )
                        {
                            log_sink.log(format!(
                                "[ab up] failed to release worktree-write lease for `{job_id}`: {err:#}"
                            ));
                        }
                        let ch = build_channel_id(&build_slug);
                        let wake_msg_id: Option<i64> = match res {
                            Ok(out) => {
                                let ok = out.exit_code == 0 && !out.timed_out;
                                if let Err(err) = b.finish_turn_run(
                                    &turn_run.id,
                                    Some(out.exit_code),
                                    out.duration_ms,
                                    Some(&out.transcript_rel_path),
                                    Some(&out.usage),
                                ) {
                                    log_sink.log(format!(
                                        "[ab up] failed to finish turn_run `{}`: {err:#}",
                                        turn_run.id
                                    ));
                                }
                                if let Err(err) = b.finish_specialist_job(
                                    &job_id,
                                    ok,
                                    Some(out.exit_code),
                                    Some(&out.transcript_rel_path),
                                    Some(&out.tail_excerpt),
                                ) {
                                    log_sink.log(format!(
                                        "[ab up] failed to finish specialist_job `{job_id}`: {err:#}"
                                    ));
                                }
                                // Check via SQL whether the specialist posted to the build channel
                                // since launch; if not, post a fallback summary.
                                // Note: actor identity is `role:slug`, so overlapping `--force`
                                // jobs of the same role share an author and cannot be attributed
                                // per-job by author alone.
                                match b.latest_message_id_by_author_since(
                                    &ch,
                                    &actor,
                                    last_msg_before,
                                ) {
                                    Ok(Some(msg_id)) => Some(msg_id),
                                    Ok(None) => {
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
                                        match b.post_message_with_options(
                                            &ch,
                                            job_thread,
                                            "system",
                                            &format!(
                                                "Specialist `{job_role}` ({job_id}) {status_str}. Transcript: `.autobuild/artifacts/{}`{excerpt}",
                                                out.transcript_rel_path
                                            ),
                                            &[],
                                            PostOptions {
                                                suppress_lead_wake: true,
                                                ..PostOptions::default()
                                            },
                                        ) {
                                            Ok(msg) => Some(msg.id),
                                            Err(err) => {
                                                log_sink.log(format!(
                                                    "[ab up] failed to post fallback summary for `{job_id}`: {err:#}"
                                                ));
                                                None
                                            }
                                        }
                                    }
                                    Err(err) => {
                                        log_sink.log(format!(
                                            "[ab up] failed to query specialist report for `{job_id}`: {err:#}"
                                        ));
                                        None
                                    }
                                }
                            }
                            Err(err) => {
                                if let Err(e) =
                                    b.finish_turn_run(&turn_run.id, Some(-1), 0, None, None)
                                {
                                    log_sink.log(format!(
                                        "[ab up] failed to finish turn_run `{}`: {e:#}",
                                        turn_run.id
                                    ));
                                }
                                if let Err(e) = b.finish_specialist_job(
                                    &job_id,
                                    false,
                                    Some(-1),
                                    None,
                                    Some(&err.to_string()),
                                ) {
                                    log_sink.log(format!(
                                        "[ab up] failed to finish specialist_job `{job_id}`: {e:#}"
                                    ));
                                }
                                match b.post_message_with_options(
                                    &ch,
                                    job_thread,
                                    "system",
                                    &format!(
                                        "Specialist `{job_role}` ({job_id}) failed to launch: {err}"
                                    ),
                                    &[],
                                    PostOptions {
                                        suppress_lead_wake: true,
                                        ..PostOptions::default()
                                    },
                                ) {
                                    Ok(msg) => Some(msg.id),
                                    Err(e) => {
                                        log_sink.log(format!(
                                            "[ab up] failed to post launch failure notice for `{job_id}`: {e:#}"
                                        ));
                                        None
                                    }
                                }
                            }
                        };

                        if let Err(err) = b.enqueue_wake(
                            &format!("lead:{build_slug}"),
                            "specialist_done",
                            Some(&ch),
                            wake_msg_id,
                        ) {
                            log_sink.log(format!(
                                "[ab up] failed to enqueue specialist_done wake for `lead:{build_slug}` ({job_id}): {err:#}"
                            ));
                        }
                    }
                    Err(err) => {
                        log_sink.log(format!(
                            "[ab up] failed to open board after specialist `{job_id}` finished: {err:#}"
                        ));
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
        let lease_holder = format!("supervisor:{}", &Uuid::new_v4().simple().to_string()[..12]);
        let lease_ttl = self.turn_lease_ttl_seconds()?;
        let got = board.acquire_lease(&lease_key, &lease_holder, lease_ttl)?;
        if !got {
            return Ok(false);
        }

        let claimed = board.claim_wakes_for_target(&target)?;
        if claimed.is_empty() {
            let _ = board.release_lease(&lease_key, Some(&lease_holder));
            return Ok(false);
        }
        let wake_ids: Vec<i64> = claimed.iter().map(|w| w.id).collect();

        let _ = board.increment_build_turns(&build.id)?;
        let ch = build_channel_id(slug);
        let cursor = board.get_cursor(&target, &ch)?;
        let raw_unread = board.read_messages(Some(&ch), None, Some(cursor), 100)?;
        let last_seen = raw_unread.last().map(|m| m.id).unwrap_or(cursor);
        let unread: Vec<_> = raw_unread
            .into_iter()
            .filter(|m| m.author != target)
            .collect();
        let cross_channel_msgs = board.cross_channel_wake_messages(&claimed, &target, &[&ch])?;
        let channel = board.get_channel(&ch)?;
        let jobs = board.list_specialist_jobs(Some(&build.id), None)?;
        let prompt = compose_lead_prompt(
            &self.repo_root,
            &build,
            channel.as_ref().and_then(|c| c.pinned_summary.as_deref()),
            &unread,
            &cross_channel_msgs,
            &jobs,
        )?;

        let runner_cfg = self.config.resolve_role("lead");
        let turn_id = new_turn_id();
        let transcript_rel = turn_transcript_rel_path(&turn_id);
        let turn_run = board.start_turn_run(
            Some(&turn_id),
            &target,
            Some(&build.id),
            &runner_cfg.runner,
            runner_cfg.model.as_deref(),
            Some(&transcript_rel),
        )?;

        let req = TurnRequest {
            turn_id: turn_run.id.clone(),
            actor: target.clone(),
            role: "lead".to_string(),
            build_slug: Some(build.slug.clone()),
            build_branch: Some(build.branch.clone()),
            target_branch: Some(build.target_branch.clone()),
            workdir: PathBuf::from(&build.worktree_path),
            repo_root: self.repo_root.clone(),
            prompt,
            runner: runner_cfg,
            timeout_seconds: self.config.runtime.turn_timeout_seconds,
        };

        let counter = Arc::clone(&self.active_workers);
        counter.fetch_add(1, Ordering::SeqCst);
        let db_path_clone = db_path.to_path_buf();
        let log_sink = self.log_sink.clone();

        log_sink.log(format!(
            "[ab up] waking `{target}` ({} coalesced wake(s))",
            wake_ids.len()
        ));
        thread::spawn(move || {
            let res = run_headless_turn(&req);
            match Board::open_and_init(&db_path_clone) {
                Ok(mut b) => {
                    match res {
                        Ok(out) => {
                            if let Err(err) = b.finish_turn_run(
                                &turn_run.id,
                                Some(out.exit_code),
                                out.duration_ms,
                                Some(&out.transcript_rel_path),
                                Some(&out.usage),
                            ) {
                                log_sink.log(format!(
                                    "[ab up] failed to finish turn_run `{}`: {err:#}",
                                    turn_run.id
                                ));
                            }
                            if last_seen > cursor
                                && let Err(err) = b.set_cursor(&target, &ch, last_seen)
                            {
                                log_sink.log(format!(
                                    "[ab up] failed to advance cursor for `{target}` on `#{ch}`: {err:#}"
                                ));
                            }
                            if let Err(err) = b.advance_cursor_past_own_messages(&target, &ch) {
                                log_sink.log(format!(
                                    "[ab up] failed to advance cursor past own messages for `{target}` on `#{ch}`: {err:#}"
                                ));
                            }
                        }
                        Err(err) => {
                            if let Err(e) = b.finish_turn_run(&turn_run.id, Some(-1), 0, None, None)
                            {
                                log_sink.log(format!(
                                    "[ab up] failed to finish turn_run `{}`: {e:#}",
                                    turn_run.id
                                ));
                            }
                            if let Err(e) = b.post_message(
                                "escalations",
                                None,
                                "system",
                                &format!("Failed to run turn for `{target}`: {err}"),
                                &[],
                            ) {
                                log_sink.log(format!(
                                    "[ab up] failed to post escalation for `{target}`: {e:#}"
                                ));
                            }
                        }
                    }
                    if let Err(err) = b.complete_wakes(&wake_ids) {
                        log_sink.log(format!(
                            "[ab up] failed to complete wakes for `{target}`: {err:#}"
                        ));
                    }
                    if let Err(err) = b.release_lease(&lease_key, Some(&lease_holder)) {
                        log_sink.log(format!(
                            "[ab up] failed to release lease `{lease_key}`: {err:#}"
                        ));
                    }
                }
                Err(err) => {
                    log_sink.log(format!(
                        "[ab up] failed to open board after `{target}` turn finished: {err:#}"
                    ));
                }
            }
            counter.fetch_sub(1, Ordering::SeqCst);
        });

        Ok(true)
    }

    fn dispatch_reactive_director(&self, board: &mut Board, db_path: &Path) -> Result<bool> {
        let target = "director".to_string();
        let lease_key = "turn:director".to_string();
        let lease_holder = format!("supervisor:{}", &Uuid::new_v4().simple().to_string()[..12]);
        let lease_ttl = self.turn_lease_ttl_seconds()?;
        let got = board.acquire_lease(&lease_key, &lease_holder, lease_ttl)?;
        if !got {
            return Ok(false);
        }

        let claimed = board.claim_wakes_for_target(&target)?;
        if claimed.is_empty() {
            let _ = board.release_lease(&lease_key, Some(&lease_holder));
            return Ok(false);
        }
        let wake_ids: Vec<i64> = claimed.iter().map(|w| w.id).collect();

        let builds = board.list_builds(false)?;
        let active_ticket_ids: HashSet<&str> = builds
            .iter()
            .filter_map(|b| b.ticket_id.as_deref())
            .collect();
        let ready_tickets: Vec<_> = board
            .list_tickets(Some("ready"))?
            .into_iter()
            .filter(|t| !active_ticket_ids.contains(t.id.as_str()))
            .collect();
        let mut unread_blocks = Vec::new();
        let mut new_cursors = Vec::new();
        for &ch in REPO_CHANNELS {
            let cur = board.get_cursor(&target, ch)?;
            let raw_msgs = board.read_messages(Some(ch), None, Some(cur), 100)?;
            if let Some(last) = raw_msgs.last() {
                new_cursors.push((ch.to_string(), last.id));
            }
            let msgs: Vec<_> = raw_msgs
                .into_iter()
                .filter(|m| m.author != target)
                .collect();
            if !msgs.is_empty() {
                unread_blocks.push((ch.to_string(), msgs));
            }
        }

        let cross_channel_msgs =
            board.cross_channel_wake_messages(&claimed, &target, REPO_CHANNELS)?;
        let general_channel = board.get_channel("general")?;
        let prompt = compose_reactive_director_prompt(
            &self.repo_root,
            &builds,
            &ready_tickets,
            general_channel
                .as_ref()
                .and_then(|c| c.pinned_summary.as_deref()),
            &unread_blocks,
            &cross_channel_msgs,
        )?;
        let runner_cfg = self.config.resolve_role("director");
        let turn_id = new_turn_id();
        let transcript_rel = turn_transcript_rel_path(&turn_id);
        let turn_run = board.start_turn_run(
            Some(&turn_id),
            &target,
            None,
            &runner_cfg.runner,
            runner_cfg.model.as_deref(),
            Some(&transcript_rel),
        )?;

        let req = TurnRequest {
            turn_id: turn_run.id.clone(),
            actor: target.clone(),
            role: "director".to_string(),
            build_slug: None,
            build_branch: None,
            target_branch: None,
            workdir: self.repo_root.clone(),
            repo_root: self.repo_root.clone(),
            prompt,
            runner: runner_cfg,
            timeout_seconds: self.config.runtime.turn_timeout_seconds,
        };

        let counter = Arc::clone(&self.active_workers);
        counter.fetch_add(1, Ordering::SeqCst);
        let db_path_clone = db_path.to_path_buf();
        let log_sink = self.log_sink.clone();

        log_sink.log(format!(
            "[ab up] waking reactive `director` ({} coalesced wake(s))",
            wake_ids.len()
        ));
        thread::spawn(move || {
            let res = run_headless_turn(&req);
            match Board::open_and_init(&db_path_clone) {
                Ok(mut b) => {
                    match res {
                        Ok(out) => {
                            if let Err(err) = b.finish_turn_run(
                                &turn_run.id,
                                Some(out.exit_code),
                                out.duration_ms,
                                Some(&out.transcript_rel_path),
                                Some(&out.usage),
                            ) {
                                log_sink.log(format!(
                                    "[ab up] failed to finish turn_run `{}`: {err:#}",
                                    turn_run.id
                                ));
                            }
                            for (ch, id) in new_cursors {
                                if let Err(err) = b.set_cursor(&target, &ch, id) {
                                    log_sink.log(format!(
                                        "[ab up] failed to advance cursor for `{target}` on `#{ch}`: {err:#}"
                                    ));
                                }
                            }
                            for &ch in REPO_CHANNELS {
                                if let Err(err) = b.advance_cursor_past_own_messages(&target, ch) {
                                    log_sink.log(format!(
                                        "[ab up] failed to advance cursor past own messages for `{target}` on `#{ch}`: {err:#}"
                                    ));
                                }
                            }
                        }
                        Err(err) => {
                            if let Err(e) = b.finish_turn_run(&turn_run.id, Some(-1), 0, None, None)
                            {
                                log_sink.log(format!(
                                    "[ab up] failed to finish turn_run `{}`: {e:#}",
                                    turn_run.id
                                ));
                            }
                            log_sink.log(format!("[ab up] reactive director failed: {err}"));
                        }
                    }
                    if let Err(err) = b.complete_wakes(&wake_ids) {
                        log_sink.log(format!(
                            "[ab up] failed to complete wakes for `{target}`: {err:#}"
                        ));
                    }
                    if let Err(err) = b.release_lease(&lease_key, Some(&lease_holder)) {
                        log_sink.log(format!(
                            "[ab up] failed to release lease `{lease_key}`: {err:#}"
                        ));
                    }
                }
                Err(err) => {
                    log_sink.log(format!(
                        "[ab up] failed to open board after reactive `director` turn finished: {err:#}"
                    ));
                }
            }
            counter.fetch_sub(1, Ordering::SeqCst);
        });

        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    fn write_toml(dir: &Path, contents: &str) {
        fs::write(dir.join(CONFIG_FILE), contents).unwrap();
    }

    #[test]
    fn startup_unchanged_file_and_missing_file_record_baseline_without_reload() {
        // Existing config file matching Startup Config -> tick 1 records baseline without Reloaded.
        let tmp = TempDir::new().unwrap();
        write_toml(
            tmp.path(),
            r#"
base_branch = "main-v2"

[runtime]
max_concurrent_turns = 2
"#,
        );
        let cfg = Config::load(tmp.path()).unwrap();
        let mut sup = Supervisor::new(tmp.path().to_path_buf(), cfg);
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Unchanged
        );
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Unchanged
        );

        write_toml(
            tmp.path(),
            r#"
base_branch = "main-v2"

[runtime]
max_concurrent_turns = 5
"#,
        );
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        assert_eq!(sup.config.runtime.max_concurrent_turns, 5);

        // Missing file with Config::default() -> tick 1 records baseline without ReloadedDefault.
        let tmp_missing = TempDir::new().unwrap();
        let default_cfg = Config::load(tmp_missing.path()).unwrap();
        let mut sup_missing = Supervisor::new(tmp_missing.path().to_path_buf(), default_cfg);
        assert_eq!(
            sup_missing.reload_config_if_changed(),
            ConfigReloadOutcome::Unchanged
        );
        assert_eq!(
            sup_missing.reload_config_if_changed(),
            ConfigReloadOutcome::Unchanged
        );

        write_toml(
            tmp_missing.path(),
            r#"
base_branch = "main-v2"
"#,
        );
        assert_eq!(
            sup_missing.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        assert_eq!(sup_missing.config.base_branch, "main-v2");
    }

    #[test]
    fn startup_race_edit_delete_and_invalid_between_load_and_first_tick() {
        // 1. Load A, overwrite with B before tick 1 -> tick 1 applies B.
        let tmp_edit = TempDir::new().unwrap();
        write_toml(
            tmp_edit.path(),
            r#"
base_branch = "main-v2"
[runtime]
max_concurrent_turns = 2
"#,
        );
        let cfg_a = Config::load(tmp_edit.path()).unwrap();
        write_toml(
            tmp_edit.path(),
            r#"
base_branch = "main-v2"
[runtime]
max_concurrent_turns = 6
"#,
        );
        let mut sup_edit = Supervisor::new(tmp_edit.path().to_path_buf(), cfg_a);
        assert_eq!(
            sup_edit.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        assert_eq!(sup_edit.config.runtime.max_concurrent_turns, 6);

        // 2. Load non-default A, delete autobuild.toml before tick 1 -> tick 1 applies defaults.
        let tmp_del = TempDir::new().unwrap();
        write_toml(
            tmp_del.path(),
            r#"
base_branch = "main-v2"
[runtime]
max_concurrent_turns = 7
"#,
        );
        let cfg_del = Config::load(tmp_del.path()).unwrap();
        fs::remove_file(tmp_del.path().join(CONFIG_FILE)).unwrap();
        let mut sup_del = Supervisor::new(tmp_del.path().to_path_buf(), cfg_del);
        assert_eq!(
            sup_del.reload_config_if_changed(),
            ConfigReloadOutcome::ReloadedDefault
        );
        assert_eq!(sup_del.config, Config::default());

        // 3. Load A, overwrite with invalid TOML before tick 1 -> tick 1 warns once and keeps A; tick 2 Unchanged.
        let tmp_bad = TempDir::new().unwrap();
        write_toml(
            tmp_bad.path(),
            r#"
base_branch = "main-v2"
[runtime]
max_concurrent_turns = 3
"#,
        );
        let cfg_bad = Config::load(tmp_bad.path()).unwrap();
        write_toml(tmp_bad.path(), "not = [valid toml");
        let mut sup_bad = Supervisor::new(tmp_bad.path().to_path_buf(), cfg_bad.clone());
        match sup_bad.reload_config_if_changed() {
            ConfigReloadOutcome::Error { logged, .. } => assert!(logged),
            other => panic!("expected Error with logged=true, got {other:?}"),
        }
        assert_eq!(sup_bad.config, cfg_bad);
        assert_eq!(
            sup_bad.reload_config_if_changed(),
            ConfigReloadOutcome::Unchanged
        );
    }

    #[test]
    fn reload_applies_valid_edits_including_same_size_rapid_edit() {
        let tmp = TempDir::new().unwrap();
        let cfg_v1 = r#"
base_branch = "main-v2"

[director]
mode = "interactive"
runner = "claude"
model = "dir-v1"
args = ["--flag-a"]

[runtime]
max_concurrent_turns = 2
poll_interval_ms = 120
turn_timeout_seconds = 100
lease_ttl_seconds = 400

[roles.default]
runner = "claude"
model = "mod-v1"
args = ["--arg-a"]
"#;
        let cfg_v2 = r#"
base_branch = "main-v2"

[director]
mode = "reactive"
runner = "codex"
model = "dir-v2"
args = ["--flag-b"]

[runtime]
max_concurrent_turns = 4
poll_interval_ms = 250
turn_timeout_seconds = 200
lease_ttl_seconds = 900

[roles.default]
runner = "agy"
model = "mod-v2"
args = ["--arg-b"]
"#;
        let cfg_v3_same_size =
            cfg_v2.replace("max_concurrent_turns = 4", "max_concurrent_turns = 8");
        assert_eq!(cfg_v2.len(), cfg_v3_same_size.len());

        write_toml(tmp.path(), cfg_v1);
        let initial = Config::load(tmp.path()).unwrap();
        let mut sup = Supervisor::new(tmp.path().to_path_buf(), initial);
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Unchanged
        );

        write_toml(tmp.path(), cfg_v2);
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        assert_eq!(sup.config.director.mode, DirectorMode::Reactive);
        let dir = sup.config.resolve_role("director");
        assert_eq!(dir.runner, "codex");
        assert_eq!(dir.model.as_deref(), Some("dir-v2"));
        assert_eq!(dir.args, vec!["--flag-b"]);
        let lead = sup.config.resolve_role("lead");
        assert_eq!(lead.runner, "agy");
        assert_eq!(lead.model.as_deref(), Some("mod-v2"));
        assert_eq!(lead.args, vec!["--arg-b"]);
        assert_eq!(sup.config.runtime.max_concurrent_turns, 4);
        assert_eq!(sup.config.runtime.poll_interval_ms, 250);
        assert_eq!(sup.config.runtime.turn_timeout_seconds, 200);
        assert_eq!(sup.config.runtime.lease_ttl_seconds, 900);

        // Immediate same-length edit with no sleep must still be detected.
        write_toml(tmp.path(), &cfg_v3_same_size);
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        assert_eq!(sup.config.runtime.max_concurrent_turns, 8);
    }

    #[test]
    fn reload_invalid_toml_same_error_different_bytes_and_recovery() {
        let tmp = TempDir::new().unwrap();
        let good_toml = r#"
base_branch = "main-v2"
[runtime]
max_concurrent_turns = 3
"#;
        write_toml(tmp.path(), good_toml);
        let good_cfg = Config::load(tmp.path()).unwrap();
        let mut sup = Supervisor::new(tmp.path().to_path_buf(), good_cfg.clone());
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Unchanged
        );

        // 1. Malformed TOML -> logged=true; unchanged broken file -> Unchanged.
        let malformed = "base_branch = [unclosed";
        write_toml(tmp.path(), malformed);
        match sup.reload_config_if_changed() {
            ConfigReloadOutcome::Error { logged, .. } => assert!(logged),
            other => panic!("expected Error(logged=true), got {other:?}"),
        }
        assert_eq!(sup.config, good_cfg);
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Unchanged
        );

        // 2. Validation error (max_concurrent_turns = 0) -> new error, logged=true.
        write_toml(
            tmp.path(),
            "base_branch = \"main-v2\"\n[runtime]\nmax_concurrent_turns = 0\n",
        );
        match sup.reload_config_if_changed() {
            ConfigReloadOutcome::Error { message, logged } => {
                assert!(logged);
                assert!(message.contains("max_concurrent_turns"));
            }
            other => panic!("expected Error(logged=true), got {other:?}"),
        }
        assert_eq!(sup.config, good_cfg);

        // 3. Different bytes yielding the exact same validation error -> logged=false.
        write_toml(
            tmp.path(),
            "# comment changing raw bytes\nbase_branch = \"main-v2\"\n[runtime]\nmax_concurrent_turns = 0\n",
        );
        match sup.reload_config_if_changed() {
            ConfigReloadOutcome::Error { message, logged } => {
                assert!(!logged);
                assert!(message.contains("max_concurrent_turns"));
            }
            other => panic!("expected Error(logged=false), got {other:?}"),
        }
        assert_eq!(sup.config, good_cfg);

        // 4. Different validation error (turn_timeout_seconds = 0) -> logged=true.
        write_toml(
            tmp.path(),
            "base_branch = \"main-v2\"\n[runtime]\nturn_timeout_seconds = 0\n",
        );
        match sup.reload_config_if_changed() {
            ConfigReloadOutcome::Error { message, logged } => {
                assert!(logged);
                assert!(message.contains("turn_timeout_seconds"));
            }
            other => panic!("expected Error(logged=true), got {other:?}"),
        }
        assert_eq!(sup.config, good_cfg);

        // 5. Recover back to the exact original valid bytes -> Reloaded, error state cleared.
        write_toml(tmp.path(), good_toml);
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        assert_eq!(sup.config, good_cfg);

        // 6. Break again with the same malformed TOML -> logged=true proves error state reset.
        write_toml(tmp.path(), malformed);
        match sup.reload_config_if_changed() {
            ConfigReloadOutcome::Error { logged, .. } => assert!(logged),
            other => panic!("expected Error(logged=true) after recovery, got {other:?}"),
        }
    }

    #[test]
    fn reload_read_error_directory_dedups_and_recovers() {
        let tmp = TempDir::new().unwrap();
        write_toml(
            tmp.path(),
            r#"
base_branch = "main-v2"
[runtime]
max_concurrent_turns = 3
"#,
        );
        let initial = Config::load(tmp.path()).unwrap();
        let mut sup = Supervisor::new(tmp.path().to_path_buf(), initial.clone());
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Unchanged
        );

        // Replace autobuild.toml with a directory to force a deterministic non-NotFound I/O error.
        let cfg_path = tmp.path().join(CONFIG_FILE);
        fs::remove_file(&cfg_path).unwrap();
        fs::create_dir(&cfg_path).unwrap();

        match sup.reload_config_if_changed() {
            ConfigReloadOutcome::Error { logged, .. } => assert!(logged),
            other => panic!("expected Error(logged=true) for directory, got {other:?}"),
        }
        assert_eq!(sup.config, initial);

        match sup.reload_config_if_changed() {
            ConfigReloadOutcome::Error { logged, .. } => assert!(!logged),
            other => {
                panic!("expected Error(logged=false) on repeated directory read, got {other:?}")
            }
        }
        assert_eq!(sup.config, initial);

        // Remove directory and write valid file -> Reloaded, error state reset.
        fs::remove_dir(&cfg_path).unwrap();
        write_toml(
            tmp.path(),
            r#"
base_branch = "main-v2"
[runtime]
max_concurrent_turns = 9
"#,
        );
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        assert_eq!(sup.config.runtime.max_concurrent_turns, 9);

        // Replace with directory again -> logged=true again.
        fs::remove_file(&cfg_path).unwrap();
        fs::create_dir(&cfg_path).unwrap();
        match sup.reload_config_if_changed() {
            ConfigReloadOutcome::Error { logged, .. } => assert!(logged),
            other => panic!("expected Error(logged=true) after recovery, got {other:?}"),
        }
    }

    #[test]
    fn reload_deleted_falls_back_to_default_and_recreated_reloads() {
        let tmp = TempDir::new().unwrap();
        write_toml(
            tmp.path(),
            r#"
base_branch = "main-v2"
[director]
mode = "interactive"
[runtime]
max_concurrent_turns = 6
"#,
        );
        let initial = Config::load(tmp.path()).unwrap();
        let mut sup = Supervisor::new(tmp.path().to_path_buf(), initial);
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Unchanged
        );

        fs::remove_file(tmp.path().join(CONFIG_FILE)).unwrap();
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::ReloadedDefault
        );
        assert_eq!(sup.config, Config::default());
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Unchanged
        );

        write_toml(
            tmp.path(),
            r#"
base_branch = "main-v2"
[runtime]
max_concurrent_turns = 2
"#,
        );
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        assert_eq!(sup.config.runtime.max_concurrent_turns, 2);
    }

    #[test]
    fn run_until_shutdown_updates_poll_interval_dynamically() {
        let tmp = TempDir::new().unwrap();
        write_toml(
            tmp.path(),
            r#"
base_branch = "main-v2"
[runtime]
poll_interval_ms = 10
"#,
        );
        let initial = Config::load(tmp.path()).unwrap();
        let mut sup = Supervisor::new(tmp.path().to_path_buf(), initial);
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_for_cb = Arc::clone(&shutdown);
        let root = tmp.path().to_path_buf();
        let mut observed = Vec::new();

        sup.run_until_shutdown_with_sleep(shutdown, |dur| {
            observed.push(dur);
            match observed.len() {
                1 => {
                    write_toml(
                        &root,
                        "base_branch = \"main-v2\"\n[runtime]\npoll_interval_ms = 275\n",
                    );
                }
                2 => {
                    write_toml(&root, "invalid = [toml");
                }
                3 => {
                    fs::remove_file(root.join(CONFIG_FILE)).unwrap();
                }
                _ => {
                    shutdown_for_cb.store(true, Ordering::SeqCst);
                }
            }
        })
        .unwrap();

        assert_eq!(
            observed,
            vec![
                Duration::from_millis(50),
                Duration::from_millis(275),
                Duration::from_millis(275),
                Duration::from_millis(300),
            ]
        );
    }

    #[test]
    fn turn_lease_ttl_seconds_respects_floor_and_rejects_overflow() {
        let tmp = TempDir::new().unwrap();
        let mut cfg = Config::default();
        cfg.runtime.turn_timeout_seconds = 120;
        cfg.runtime.lease_ttl_seconds = 30;
        let sup = Supervisor::new(tmp.path().to_path_buf(), cfg);
        assert_eq!(sup.turn_lease_ttl_seconds().unwrap(), 180);

        let mut cfg_above = Config::default();
        cfg_above.runtime.turn_timeout_seconds = 120;
        cfg_above.runtime.lease_ttl_seconds = 900;
        let sup_above = Supervisor::new(tmp.path().to_path_buf(), cfg_above);
        assert_eq!(sup_above.turn_lease_ttl_seconds().unwrap(), 900);

        let mut cfg_overflow = Config::default();
        cfg_overflow.runtime.turn_timeout_seconds = u64::MAX;
        let sup_overflow = Supervisor::new(tmp.path().to_path_buf(), cfg_overflow);
        assert!(sup_overflow.turn_lease_ttl_seconds().is_err());

        let mut cfg_i64_add_overflow = Config::default();
        cfg_i64_add_overflow.runtime.turn_timeout_seconds = i64::MAX as u64;
        let sup_add_overflow = Supervisor::new(tmp.path().to_path_buf(), cfg_i64_add_overflow);
        assert!(sup_add_overflow.turn_lease_ttl_seconds().is_err());
    }

    #[test]
    fn reload_ui_config_accepts_valid_and_keeps_prior_on_invalid_host() {
        let tmp = TempDir::new().unwrap();
        write_toml(
            tmp.path(),
            r#"
base_branch = "main-v2"
[ui]
tui = true
web = false
host = "127.0.0.1"
port = 4242
"#,
        );
        let initial = Config::load(tmp.path()).unwrap();
        let mut sup = Supervisor::new(tmp.path().to_path_buf(), initial);
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Unchanged
        );

        // Valid [ui] edit reloads cleanly.
        write_toml(
            tmp.path(),
            r#"
base_branch = "main-v2"
[ui]
tui = false
web = true
host = "::1"
port = 5050
"#,
        );
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        assert!(!sup.config.ui.tui);
        assert!(sup.config.ui.web);
        assert_eq!(sup.config.ui.host, "::1");
        assert_eq!(sup.config.ui.port, 5050);

        let valid_before_error = sup.config.clone();

        // Invalid [ui].host is rejected while retaining previous config.
        write_toml(
            tmp.path(),
            r#"
base_branch = "main-v2"
[ui]
tui = true
web = true
host = "not-a-valid-host"
port = 4242
"#,
        );
        match sup.reload_config_if_changed() {
            ConfigReloadOutcome::Error { message, logged } => {
                assert!(logged);
                assert!(message.contains("ui.host"));
            }
            other => panic!("expected Error(logged=true), got {other:?}"),
        }
        assert_eq!(sup.config, valid_before_error);
    }

    #[test]
    fn buffered_log_sink_bounds_ring_buffer_and_appends_to_file() {
        let tmp = TempDir::new().unwrap();
        let log_path = crate::config::supervisor_log_path(tmp.path());
        let buffer = Arc::new(SupervisorLogBuffer::new(3));
        let sink = SupervisorLogSink::buffered(Arc::clone(&buffer), log_path.clone());

        for i in 1..=5 {
            sink.log(format!("[ab up] event {i}"));
        }

        // Ring buffer retains only the most recent 3 entries.
        assert_eq!(buffer.len(), 3);
        let msgs: Vec<String> = buffer.snapshot().into_iter().map(|e| e.message).collect();
        assert_eq!(
            msgs,
            vec!["[ab up] event 3", "[ab up] event 4", "[ab up] event 5"]
        );
        assert_eq!(
            buffer.latest().map(|e| e.message),
            Some("[ab up] event 5".to_string())
        );

        // Log file contains all 5 entries with RFC3339 timestamps.
        let contents = fs::read_to_string(&log_path).unwrap();
        let lines: Vec<&str> = contents.lines().collect();
        assert_eq!(lines.len(), 5);
        for (idx, line) in lines.iter().enumerate() {
            let expected = format!("[ab up] event {}", idx + 1);
            assert!(
                line.ends_with(&expected),
                "expected line `{line}` to end with `{expected}`"
            );
        }

        // Supervisor wired with buffered sink logs reload notes into the buffer + file.
        write_toml(
            tmp.path(),
            "base_branch = \"main-v2\"\n[ui]\nenabled = true\nweb = true\n",
        );
        let mut sup = Supervisor::with_log_sink(tmp.path().to_path_buf(), Config::default(), sink);
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        let log_after = fs::read_to_string(&log_path).unwrap();
        assert!(log_after.contains("reloaded autobuild.toml"));
        assert!(log_after.contains("[ui].enabled is deprecated"));
        assert!(log_after.contains("tui/web/bind changes"));
    }

    #[test]
    fn supervisor_logs_config_warnings_on_startup_and_deduplicates_hot_reload() {
        let tmp = TempDir::new().unwrap();
        let log_path = crate::config::supervisor_log_path(tmp.path());
        let buffer = Arc::new(SupervisorLogBuffer::new(100));
        let sink = SupervisorLogSink::buffered(Arc::clone(&buffer), log_path);

        let take_new_messages = |buf: &SupervisorLogBuffer, cursor: &mut usize| -> Vec<String> {
            let all: Vec<String> = buf.snapshot().into_iter().map(|e| e.message).collect();
            let slice = all[*cursor..].to_vec();
            *cursor = all.len();
            slice
        };

        let mut cursor = 0usize;

        // Startup with 1.x key + [ui].enabled matching initial Config -> tick 1 returns Unchanged
        // and logs each warning once.
        let initial_toml = r#"
base_branch = "main-v2"
baseBranch = "main"

[runtime]
max_concurrent_turns = 2

[ui]
enabled = true
"#;
        write_toml(tmp.path(), initial_toml);
        let initial_cfg = Config::load(tmp.path()).unwrap();
        let mut sup = Supervisor::with_log_sink(tmp.path().to_path_buf(), initial_cfg, sink);

        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Unchanged
        );
        let startup_msgs = take_new_messages(&buffer, &mut cursor);
        assert_eq!(startup_msgs.len(), 2, "startup msgs: {startup_msgs:?}");
        assert!(
            startup_msgs
                .iter()
                .any(|m| m.contains("`baseBranch`") && m.contains("`base_branch`"))
        );
        assert!(
            startup_msgs
                .iter()
                .any(|m| m.contains(crate::config::DEPRECATED_UI_ENABLED_NOTICE))
        );

        // Tick 2 with unchanged file -> Unchanged and zero new log entries.
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Unchanged
        );
        assert!(take_new_messages(&buffer, &mut cursor).is_empty());

        // Edit unrelated runtime field keeping identical warnings -> Reloaded without re-logging warnings.
        let unrelated_edit = r#"
base_branch = "main-v2"
baseBranch = "main"

[runtime]
max_concurrent_turns = 4

[ui]
enabled = true
"#;
        write_toml(tmp.path(), unrelated_edit);
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        let unrelated_msgs = take_new_messages(&buffer, &mut cursor);
        assert_eq!(
            unrelated_msgs.len(),
            1,
            "unrelated msgs: {unrelated_msgs:?}"
        );
        assert!(unrelated_msgs[0].contains("reloaded autobuild.toml"));

        // Parse-error round trip: broken TOML -> error logged, last_config_warnings preserved;
        // fixing back to the same warning set must NOT re-log unchanged warnings.
        write_toml(tmp.path(), "base_branch = [broken");
        match sup.reload_config_if_changed() {
            ConfigReloadOutcome::Error { logged, .. } => assert!(logged),
            other => panic!("expected Error(logged=true), got {other:?}"),
        }
        let err_msgs = take_new_messages(&buffer, &mut cursor);
        assert_eq!(err_msgs.len(), 1, "err msgs: {err_msgs:?}");
        assert!(err_msgs[0].contains("failed to reload autobuild.toml"));

        write_toml(tmp.path(), unrelated_edit);
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        let recovered_msgs = take_new_messages(&buffer, &mut cursor);
        assert_eq!(
            recovered_msgs.len(),
            1,
            "recovered msgs should only log reload, not unchanged warnings: {recovered_msgs:?}"
        );
        assert!(recovered_msgs[0].contains("reloaded autobuild.toml"));

        // Add another unknown key (`capacity = 5`) -> Reloaded and logs updated warning set.
        let added_warning = r#"
base_branch = "main-v2"
baseBranch = "main"
capacity = 5

[runtime]
max_concurrent_turns = 4

[ui]
enabled = true
"#;
        write_toml(tmp.path(), added_warning);
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        let added_msgs = take_new_messages(&buffer, &mut cursor);
        assert!(added_msgs.iter().any(|m| m.contains("`capacity`")));
        assert!(added_msgs.iter().any(|m| m.contains("`baseBranch`")));
        assert!(
            added_msgs
                .iter()
                .any(|m| m.contains(crate::config::DEPRECATED_UI_ENABLED_NOTICE))
        );

        // Remove all unknown keys -> Reloaded with no warning logged.
        let clean_toml = r#"
base_branch = "main-v2"

[runtime]
max_concurrent_turns = 4
"#;
        write_toml(tmp.path(), clean_toml);
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        let clean_msgs = take_new_messages(&buffer, &mut cursor);
        assert_eq!(clean_msgs.len(), 1, "clean msgs: {clean_msgs:?}");
        assert!(clean_msgs[0].contains("reloaded autobuild.toml"));

        // Re-adding an unknown key logs it again.
        write_toml(
            tmp.path(),
            "base_branch = \"main-v2\"\ncapacity = 3\n[runtime]\nmax_concurrent_turns = 4\n",
        );
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        let readded_msgs = take_new_messages(&buffer, &mut cursor);
        assert!(readded_msgs.iter().any(|m| m.contains("`capacity`")));

        // Deleting autobuild.toml clears tracked warnings; recreating with the same key logs it again.
        fs::remove_file(tmp.path().join(CONFIG_FILE)).unwrap();
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::ReloadedDefault
        );
        let _ = take_new_messages(&buffer, &mut cursor);

        write_toml(
            tmp.path(),
            "base_branch = \"main-v2\"\ncapacity = 3\n[runtime]\nmax_concurrent_turns = 4\n",
        );
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        let recreated_msgs = take_new_messages(&buffer, &mut cursor);
        assert!(
            recreated_msgs.iter().any(|m| m.contains("`capacity`")),
            "expected recreated config to log warning again: {recreated_msgs:?}"
        );
    }
}
