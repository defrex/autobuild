use std::collections::{HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use uuid::Uuid;

use crate::board::failover::{DirectorFailure, LeadFailure, TurnCompletion};
use crate::board::overrides::LaunchRequest;
use crate::board::{
    Board, Build, MirroredRemoveOutcome, PostOptions, REPO_CHANNELS, SpecialistJob,
    build_channel_id, new_turn_id, now_rfc3339, turn_transcript_rel_path,
};
use crate::config::{
    CONFIG_FILE, Config, DirectorMode, TicketsConfig, artifacts_dir, board_db_path,
    config_warnings_from_bytes,
};
use crate::process::TurnProcessRegistry;
use crate::runner::{
    CancelReason, TurnControl, TurnOutput, TurnRequest, compose_lead_prompt,
    compose_reactive_director_prompt, compose_specialist_prompt, is_shutdown_interruption,
    run_headless_turn_with,
};
use crate::runner_overrides::EffectiveRunner;
use crate::stream::{
    FAILURE_TAIL_MAX_BYTES, failure_snippet, fenced_block, str_head, transcript_failure_tail,
};
use crate::tickets::adapter::{
    DEFAULT_RPC_TIMEOUT, TicketAdapterWatchHandle, WatchStreamItem, WatchUnsupportedError,
};
use crate::tickets::protocol::AdapterEvent;
use crate::tickets::{convert_snapshot_tickets, wire_ticket_to_board};

pub mod lifecycle;

use lifecycle::{
    Acquired, Deadline, LEASE_RENEW_INTERVAL, LeaseKeeper, SHUTDOWN_DRAIN, ShutdownSignal,
    SupervisorHolder, WorkerGuard, WorkerRegistry, acquire_supervisor_lease,
};

const TURN_LEASE_GRACE_SECONDS: i64 = 60;
const DEFAULT_WATCH_MIN_BACKOFF: Duration = Duration::from_secs(2);
const DEFAULT_WATCH_MAX_BACKOFF: Duration = Duration::from_secs(60);
const DEFAULT_WATCH_BACKOFF_RESET_AFTER: Duration = Duration::from_secs(30);
const WATCH_DIAGNOSTIC_DEDUP_CAP: usize = 512;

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

#[derive(Debug, Clone, PartialEq, Eq)]
struct TicketWatchConfigKey {
    base_branch: String,
    tickets: TicketsConfig,
}

struct TicketWatchWorker {
    config_key: TicketWatchConfigKey,
    stop_signal: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<thread::JoinHandle<()>>,
}

impl TicketWatchWorker {
    fn stop_and_join(&mut self) {
        let (lock, cvar) = &*self.stop_signal;
        if let Ok(mut stopped) = lock.lock() {
            *stopped = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct BoundedDedupSet {
    set: HashSet<String>,
    order: VecDeque<String>,
    cap: usize,
}

impl BoundedDedupSet {
    fn new(cap: usize) -> Self {
        Self {
            set: HashSet::new(),
            order: VecDeque::new(),
            cap: cap.max(1),
        }
    }

    fn insert(&mut self, key: String) -> bool {
        if !self.set.insert(key.clone()) {
            return false;
        }
        self.order.push_back(key);
        while self.order.len() > self.cap {
            if let Some(oldest) = self.order.pop_front() {
                self.set.remove(&oldest);
            }
        }
        true
    }
}

pub struct Supervisor {
    pub repo_root: PathBuf,
    pub config: Config,
    workers: WorkerRegistry,
    shutdown: ShutdownSignal,
    /// Our encoded supervisor lease holder once [`Supervisor::startup`] succeeded.
    holder: Option<String>,
    fenced: Arc<AtomicBool>,
    keeper: Option<LeaseKeeper>,
    ready: bool,
    last_config_state: ConfigFileState,
    last_config_error: Option<String>,
    last_config_warnings: Vec<String>,
    log_sink: SupervisorLogSink,
    ticket_watch: Option<TicketWatchWorker>,
    watch_backoff_bounds: (Duration, Duration),
    watch_backoff_reset_after: Duration,
    process_registry: Arc<TurnProcessRegistry>,
}

impl Supervisor {
    pub fn new(repo_root: PathBuf, config: Config) -> Self {
        Self::with_log_sink(repo_root, config, SupervisorLogSink::Stderr)
    }

    pub fn with_log_sink(repo_root: PathBuf, config: Config, log_sink: SupervisorLogSink) -> Self {
        Self {
            repo_root,
            config,
            workers: WorkerRegistry::new(),
            shutdown: ShutdownSignal::new(),
            holder: None,
            fenced: Arc::new(AtomicBool::new(false)),
            keeper: None,
            ready: false,
            last_config_state: ConfigFileState::Unobserved,
            last_config_error: None,
            last_config_warnings: Vec::new(),
            log_sink,
            ticket_watch: None,
            watch_backoff_bounds: (DEFAULT_WATCH_MIN_BACKOFF, DEFAULT_WATCH_MAX_BACKOFF),
            watch_backoff_reset_after: DEFAULT_WATCH_BACKOFF_RESET_AFTER,
            process_registry: TurnProcessRegistry::new(),
        }
    }

    /// Overrides watch crash-restart backoff timings for deterministic tests.
    #[doc(hidden)]
    pub fn set_watch_backoff_for_tests(
        &mut self,
        min_backoff: Duration,
        max_backoff: Duration,
        reset_after: Duration,
    ) {
        self.watch_backoff_bounds = (min_backoff, max_backoff);
        self.watch_backoff_reset_after = reset_after;
    }

    /// Stops and joins the background ticket adapter watch worker, if running.
    pub fn stop_ticket_watch(&mut self) {
        if let Some(mut worker) = self.ticket_watch.take() {
            worker.stop_and_join();
        }
    }

    fn sync_ticket_watch(&mut self) {
        if self.config.tickets.source == "local" {
            if self.ticket_watch.is_some() {
                self.stop_ticket_watch();
                self.log_sink.log(
                    "[ab up] stopped ticket adapter watch worker (tickets.source switched to local)",
                );
            }
            return;
        }

        let desired_key = TicketWatchConfigKey {
            base_branch: self.config.base_branch.clone(),
            tickets: self.config.tickets.clone(),
        };
        if self
            .ticket_watch
            .as_ref()
            .is_some_and(|w| w.config_key == desired_key)
        {
            return;
        }
        if self.ticket_watch.is_some() {
            self.stop_ticket_watch();
            self.log_sink
                .log("[ab up] restarting ticket adapter watch worker after config change");
        }

        let stop_signal = Arc::new((Mutex::new(false), Condvar::new()));
        let worker_stop = Arc::clone(&stop_signal);
        let repo_root = self.repo_root.clone();
        let config = self.config.clone();
        let log_sink = self.log_sink.clone();
        let backoff_bounds = self.watch_backoff_bounds;
        let reset_after = self.watch_backoff_reset_after;

        match thread::Builder::new()
            .name("ab-ticket-watch".to_string())
            .spawn(move || {
                run_ticket_watch_loop(
                    repo_root,
                    config,
                    log_sink,
                    worker_stop,
                    backoff_bounds,
                    reset_after,
                );
            }) {
            Ok(handle) => {
                self.ticket_watch = Some(TicketWatchWorker {
                    config_key: desired_key,
                    stop_signal,
                    handle: Some(handle),
                });
            }
            Err(err) => {
                self.log_sink.log(format!(
                    "[ab up] warning: failed to spawn ticket adapter watch thread: {err}"
                ));
            }
        }
    }

    /// Registry of live headless-turn process groups owned by this supervisor.
    pub fn process_registry(&self) -> Arc<TurnProcessRegistry> {
        Arc::clone(&self.process_registry)
    }

    pub fn active_count(&self) -> usize {
        self.workers.active_count()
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

    /// Handle that stops [`Supervisor::run`] (ctrlc handlers, TUI quit).
    pub fn shutdown_signal(&self) -> ShutdownSignal {
        self.shutdown.clone()
    }

    /// Our supervisor lease holder string, once [`Supervisor::startup`] succeeded.
    pub fn lease_holder(&self) -> Option<&str> {
        self.holder.as_deref()
    }

    /// Whether this supervisor lost its lease (all Board writes are then skipped).
    pub fn is_fenced(&self) -> bool {
        self.fenced.load(Ordering::SeqCst)
    }

    /// Fenced startup: acquires the `supervisor` lease with the runtime.md §1 precedence (a live
    /// owner always refuses, even with an expired lease) and starts the [`LeaseKeeper`].
    /// Idempotent.
    pub fn startup(&mut self) -> Result<()> {
        if self.holder.is_some() {
            return Ok(());
        }
        let db_path = board_db_path(&self.repo_root);
        let mut board = Board::open_and_init(&db_path)?;
        let ours = SupervisorHolder::current();
        match acquire_supervisor_lease(&mut board, &ours)? {
            Acquired::Fresh => {}
            Acquired::TookOver {
                previous,
                cross_host: false,
            } => self.log_sink.log(format!(
                "[ab up] took over supervisor lease from dead holder `{previous}`"
            )),
            Acquired::TookOver {
                previous,
                cross_host: true,
            } => {
                let msg = format!(
                    "Supervisor lease taken over from expired cross-host holder `{previous}`. Cross-host supervisors are NOT fenced; make sure the other `ab up` is stopped."
                );
                self.log_sink.log(format!("[ab up] WARNING: {msg}"));
                if let Err(err) = board.post_message_with_options(
                    "escalations",
                    None,
                    "system",
                    &msg,
                    &[],
                    PostOptions::default(),
                ) {
                    self.log_sink.log(format!(
                        "[ab up] failed to post cross-host warning: {err:#}"
                    ));
                }
            }
        }
        let encoded = ours.encode();
        let log_sink = self.log_sink.clone();
        self.keeper = Some(LeaseKeeper::spawn(
            db_path,
            encoded.clone(),
            self.shutdown.clone(),
            Arc::clone(&self.fenced),
            LEASE_RENEW_INTERVAL,
            move |line| log_sink.log(line),
        ));
        self.holder = Some(encoded);
        Ok(())
    }

    /// Registers a worker turn. A worker started after shutdown began is cancelled at once.
    fn begin_worker(&self, turn_id: &str) -> (WorkerGuard, TurnControl, Arc<AtomicBool>) {
        let ctl = TurnControl::default();
        let guard = self.workers.register(turn_id, ctl.cancel.clone());
        if let Some(reason) = self.shutdown.reason() {
            ctl.cancel
                .cancel(reason, Some(Instant::now() + SHUTDOWN_DRAIN));
        }
        (guard, ctl, Arc::clone(&self.fenced))
    }

    /// Cancels one running turn (same path as deadline expiry or a liveness kill).
    #[doc(hidden)]
    pub fn cancel_turn(&self, turn_id: &str, reason: CancelReason) -> bool {
        self.workers.cancel(turn_id, reason, None)
    }

    /// Runs the reactive supervisor loop until `shutdown` becomes true (e.g. via Ctrl-C).
    pub fn run_until_shutdown(&mut self, shutdown: Arc<AtomicBool>) -> Result<()> {
        self.shutdown.bridge_flag(shutdown);
        self.run()
    }

    /// Fenced startup, then the reactive loop until the [`ShutdownSignal`] fires, then a drain
    /// bounded by [`SHUTDOWN_DRAIN`]. Returns `Err` when the supervisor lease was lost.
    pub fn run(&mut self) -> Result<()> {
        self.run_with_wait(|signal, poll| signal.wait_timeout(poll))
    }

    /// [`Supervisor::run`] with an injectable between-tick wait (returns `true` to stop).
    fn run_with_wait<F: FnMut(&ShutdownSignal, Duration) -> bool>(
        &mut self,
        mut wait: F,
    ) -> Result<()> {
        self.startup()?;
        if !self.ready {
            self.ready = true;
            self.log_sink.log(format!(
                "[ab up] supervisor ready (pid {})",
                std::process::id()
            ));
        }
        while !self.shutdown.is_set() {
            if let Err(err) = self.tick_once() {
                self.log_sink
                    .log(format!("[ab up] supervisor tick error: {err:#}"));
            }
            let poll = self.current_poll_interval();
            if wait(&self.shutdown, poll) {
                break;
            }
        }
        self.drain()
    }

    /// Stops dispatch and cancels every worker (TERM, grace, KILL of each process group) within
    /// one drain deadline. The supervisor lease is released only when every worker finished and
    /// we still own it; otherwise it is kept for the next startup to take over.
    fn drain(&mut self) -> Result<()> {
        let reason = self.shutdown.reason().unwrap_or(CancelReason::Shutdown);
        let deadline = Deadline::after(SHUTDOWN_DRAIN);
        // Cancel every worker first, so each turn's reason is set before any signal reaches it.
        // Then mark the process registry closing: it SIGTERMs every registered turn group and
        // kills any turn spawned from now on at registration (T-29). Workers cut a pipe drain held
        // by an escaped descendant to `shutdown start + PIPE_DRAIN_GRACE`. Turn groups are
        // signalled before the ticket watch is joined so adapter teardown never delays them.
        let cancelled = self.workers.cancel_all(reason, Some(deadline.at));
        self.process_registry.begin_shutdown();
        if cancelled > 0 {
            self.log_sink.log(format!(
                "[ab up] draining {cancelled} running turn(s) ({reason:?})"
            ));
        }
        self.stop_ticket_watch();
        // SIGKILL any group still registered after the TERM grace; its worker then finishes.
        let term_wait = Deadline {
            at: deadline
                .at
                .min(Instant::now() + crate::runner::TERM_GRACE_MAX),
        };
        if !self.workers.wait_empty(term_wait) {
            self.process_registry.kill_remaining();
        }
        let drained = self.workers.wait_empty(deadline);
        if let Some(keeper) = self.keeper.take() {
            keeper.stop(deadline);
        }
        let fenced = self.is_fenced() || reason == CancelReason::LeaseLost;
        if !drained {
            self.log_sink.log(format!(
                "[ab up] drain deadline passed with {} turn(s) still running; keeping the supervisor lease for the next startup",
                self.workers.active_count()
            ));
        } else if !fenced && let Some(holder) = self.holder.take() {
            self.release_lease_within(&holder, deadline);
        }
        if fenced {
            anyhow::bail!(LeaseLost);
        }
        Ok(())
    }

    fn release_lease_within(&self, holder: &str, deadline: Deadline) {
        let Ok(left) = deadline.remaining() else {
            return;
        };
        let res = Board::open(&board_db_path(&self.repo_root)).and_then(|mut b| {
            b.conn().busy_timeout(left)?;
            b.release_supervisor_lease(holder)
        });
        if let Err(err) = res {
            self.log_sink.log(format!(
                "[ab up] failed to release supervisor lease: {err:#}"
            ));
        }
    }

    /// Executes one non-blocking supervisor pass:
    /// 0. Hot-reloads `autobuild.toml` if changed on disk and reconciles the ticket watch worker.
    /// 1. Fires due Timers into Wakes.
    /// 2. Spawns runnable Specialist jobs (up to concurrency limit).
    /// 3. Dispatches runnable Wakes for `lead:<slug>` (and `director` if reactive).
    ///
    /// Returns the number of worker threads launched during this tick.
    pub fn tick_once(&mut self) -> Result<usize> {
        let _ = self.reload_config_if_changed();
        self.sync_ticket_watch();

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

        // 1b. Expire runner overrides (pending Director failover rows are never pruned).
        match board.prune_expired_runner_overrides() {
            Ok(expired) => {
                for o in &expired {
                    self.log_sink.log(format!(
                        "[ab up] runner override expired: {} -> {}",
                        o.scope, o.runner
                    ));
                }
            }
            Err(err) => self
                .log_sink
                .log(format!("[ab up] failed to prune runner overrides: {err:#}")),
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
            let config_runner = self.config.resolve_role(&job.role);
            let turn_id = new_turn_id();
            let transcript_rel = turn_transcript_rel_path(&turn_id);
            let capture = match board.begin_turn_launch(&LaunchRequest {
                turn_id: &turn_id,
                actor: &actor,
                build_id: Some(&build.id),
                role: &job.role,
                transcript_rel: &transcript_rel,
                config_runner: &config_runner,
            }) {
                Ok(c) => c,
                Err(err) => {
                    self.abandon_specialist_launch(&mut board, &build, &job, &err);
                    continue;
                }
            };
            let turn_run = capture.turn_run;
            let override_scope = capture.effective.override_scope().map(str::to_string);
            let runner_cfg = capture.effective.runner;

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
                override_scope,
                process_registry: Some(Arc::clone(&self.process_registry)),
            };

            let worker = self.begin_worker(&turn_run.id);
            let db_path_clone = db_path.clone();
            let build_slug = build.slug.clone();
            let job_id = job.id.clone();
            let job_role = job.role.clone();
            let job_thread = job.thread_id;
            let job_write = job.write_access;
            let log_sink = self.log_sink.clone();

            log_sink.log(format!("[ab up] spawning specialist `{actor}` ({job_id})"));
            thread::spawn(move || {
                let (worker_guard, ctl, fenced) = worker;
                let res = run_headless_turn_with(&req, &ctl);
                if fenced.load(Ordering::SeqCst) {
                    log_sink.log(format!(
                        "[ab up] fenced: skipped completion of turn `{}` (supervisor lease lost)",
                        req.turn_id
                    ));
                    drop(worker_guard);
                    return;
                }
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
                drop(worker_guard);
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
                    || board.director_fallback_hold()?.is_some()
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

    /// Backs out of a specialist launch whose atomic launch capture failed: finalizes the
    /// `running` job as failed, releases its write lease, posts a wake-suppressed notice, and
    /// enqueues the usual `specialist_done` wake so the Lead is never stalled.
    fn abandon_specialist_launch(
        &self,
        board: &mut Board,
        build: &Build,
        job: &SpecialistJob,
        err: &anyhow::Error,
    ) {
        self.log_sink.log(format!(
            "[ab up] launch capture failed for specialist `{}` ({}): {err:#}",
            job.role, job.id
        ));
        if let Err(e) = board.finish_specialist_job(
            &job.id,
            false,
            Some(-1),
            None,
            Some(&format!("launch capture failed: {err:#}")),
        ) {
            self.log_sink.log(format!(
                "[ab up] failed to finish specialist_job `{}`: {e:#}",
                job.id
            ));
        }
        if job.write_access
            && let Err(e) =
                board.release_lease(&format!("worktree-write:{}", build.slug), Some(&job.id))
        {
            self.log_sink.log(format!(
                "[ab up] failed to release worktree-write lease for `{}`: {e:#}",
                job.id
            ));
        }
        let ch = build_channel_id(&build.slug);
        let msg_id = match board.post_message_with_options(
            &ch,
            job.thread_id,
            "system",
            &format!(
                "Specialist `{}` ({}) failed to launch: launch capture failed: {err:#}",
                job.role, job.id
            ),
            &[],
            PostOptions {
                suppress_lead_wake: true,
                suppress_mentions: true,
                ..PostOptions::default()
            },
        ) {
            Ok(m) => Some(m.id),
            Err(e) => {
                self.log_sink.log(format!(
                    "[ab up] failed to post launch failure notice for `{}`: {e:#}",
                    job.id
                ));
                None
            }
        };
        if let Err(e) = board.enqueue_wake(
            &format!("lead:{}", build.slug),
            "specialist_done",
            Some(&ch),
            msg_id,
        ) {
            self.log_sink.log(format!(
                "[ab up] failed to enqueue specialist_done wake for `lead:{}`: {e:#}",
                build.slug
            ));
        }
    }

    /// Backs out of a coordinator (`lead:<slug>` / `director`) launch whose atomic launch capture
    /// failed: returns the claimed wakes to `pending` and releases the holder-checked turn lease.
    fn abandon_coordinator_launch(
        &self,
        board: &mut Board,
        target: &str,
        wake_ids: &[i64],
        lease_key: &str,
        lease_holder: &str,
        err: &anyhow::Error,
    ) {
        self.log_sink.log(format!(
            "[ab up] launch capture failed for `{target}`; requeueing {} wake(s): {err:#}",
            wake_ids.len()
        ));
        if let Err(e) = board.requeue_wakes_and_release_lease(wake_ids, lease_key, lease_holder) {
            self.log_sink.log(format!(
                "[ab up] failed to requeue wakes / release `{lease_key}` for `{target}`: {e:#}"
            ));
        }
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

        let config_runner = self.config.resolve_role("lead");
        let turn_id = new_turn_id();
        let transcript_rel = turn_transcript_rel_path(&turn_id);
        let capture = match board.begin_turn_launch(&LaunchRequest {
            turn_id: &turn_id,
            actor: &target,
            build_id: Some(&build.id),
            role: "lead",
            transcript_rel: &transcript_rel,
            config_runner: &config_runner,
        }) {
            Ok(c) => c,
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
        let turn_run = capture.turn_run;
        let override_scope = capture.effective.override_scope().map(str::to_string);
        let runner_cfg = capture.effective.runner;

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
            override_scope,
            process_registry: Some(Arc::clone(&self.process_registry)),
        };

        let worker = self.begin_worker(&turn_run.id);
        let db_path_clone = db_path.to_path_buf();
        let log_sink = self.log_sink.clone();

        log_sink.log(format!(
            "[ab up] waking `{target}` ({} coalesced wake(s))",
            wake_ids.len()
        ));
        let repo_root = self.repo_root.clone();
        let timeout_seconds = req.timeout_seconds;
        let slug = build.slug.clone();
        thread::spawn(move || {
            let (worker_guard, ctl, fenced) = worker;
            let res = run_headless_turn_with(&req, &ctl);
            if fenced.load(Ordering::SeqCst) {
                log_sink.log(format!(
                    "[ab up] fenced: skipped completion of turn `{}` (supervisor lease lost)",
                    req.turn_id
                ));
                drop(worker_guard);
                return;
            }
            let interrupted = shutdown_interrupted(&res);
            match Board::open_and_init(&db_path_clone) {
                Ok(mut b) if interrupted => record_shutdown_interruption(
                    &mut b,
                    &log_sink,
                    &target,
                    &turn_run.id,
                    &res,
                    &wake_ids,
                    &lease_key,
                    &lease_holder,
                ),
                Ok(mut b) => {
                    // Lead cursor behaviour is unchanged: any turn that ran advances it (before
                    // the turn lease is released, so the next Lead turn never re-reads).
                    if res.is_ok() {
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
                    match turn_failure(&res, timeout_seconds, &repo_root, &transcript_rel) {
                        None => {
                            let out = res.as_ref().expect("success implies Ok");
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
                        Some(fail) => {
                            let mut body = format!(
                                "@director Lead turn failed for build `{slug}` (turn `{}`): {}. Transcript: `.autobuild/artifacts/{transcript_rel}`",
                                turn_run.id, fail.status
                            );
                            if !fail.snippet.is_empty() {
                                body.push_str(&format!("\n\n{}", fenced_block(&fail.snippet)));
                            }
                            let completion = fail.completion(&turn_run.id, &res);
                            let outcome = with_retries(|| {
                                b.lead_turn_failed(&LeadFailure {
                                    completion,
                                    slug: &slug,
                                    wake_ids: &wake_ids,
                                    lease_key: &lease_key,
                                    lease_holder: &lease_holder,
                                    body: &body,
                                })
                            });
                            match outcome {
                                Ok(o) => log_sink.log(format!(
                                    "[ab up] `{target}` turn `{}` failed ({}): {o:?}",
                                    turn_run.id, fail.status
                                )),
                                Err(err) => log_sink.log(format!(
                                    "[ab up] failed to record lead failure for `{target}`: {err:#}"
                                )),
                            }
                        }
                    }
                }
                Err(err) => {
                    log_sink.log(format!(
                        "[ab up] failed to open board after `{target}` turn finished: {err:#}"
                    ));
                }
            }
            drop(worker_guard);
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
        let expect_local = self.config.tickets.source == "local";
        let ready_tickets: Vec<_> = board
            .list_tickets(Some("ready"))?
            .into_iter()
            .filter(|t| {
                !active_ticket_ids.contains(t.id.as_str())
                    && if expect_local {
                        t.source == "local"
                    } else {
                        t.source != "local"
                    }
            })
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
        let config_runner = self.config.resolve_role("director");
        let turn_id = new_turn_id();
        let transcript_rel = turn_transcript_rel_path(&turn_id);
        let capture = match board.begin_turn_launch(&LaunchRequest {
            turn_id: &turn_id,
            actor: &target,
            build_id: None,
            role: "director",
            transcript_rel: &transcript_rel,
            config_runner: &config_runner,
        }) {
            Ok(c) => c,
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
        let turn_run = capture.turn_run;
        let effective = capture.effective;
        let override_scope = effective.override_scope().map(str::to_string);
        let runner_cfg = effective.runner.clone();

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
            // [D4] The liveness deadline applies to EVERY reactive headless Director turn.
            timeout_seconds: self.config.reactive_director_timeout_seconds(),
            override_scope,
            process_registry: Some(Arc::clone(&self.process_registry)),
        };

        let worker = self.begin_worker(&turn_run.id);
        let db_path_clone = db_path.to_path_buf();
        let log_sink = self.log_sink.clone();

        log_sink.log(format!(
            "[ab up] waking reactive `director` ({} coalesced wake(s)) on `{}`{}",
            wake_ids.len(),
            req.runner.runner,
            if effective.is_director_fallback() {
                " (fallback)"
            } else {
                ""
            }
        ));
        let repo_root = self.repo_root.clone();
        let timeout_seconds = req.timeout_seconds;
        // [D6] In-flight turns keep the fallback/cooldown they launched with.
        let fallback = self.config.director.fallback.clone();
        let cooldown_seconds = self.config.director.fallback_cooldown_seconds;
        thread::spawn(move || {
            let (worker_guard, ctl, fenced) = worker;
            let res = run_headless_turn_with(&req, &ctl);
            if fenced.load(Ordering::SeqCst) {
                log_sink.log(format!(
                    "[ab up] fenced: skipped completion of turn `{}` (supervisor lease lost)",
                    req.turn_id
                ));
                drop(worker_guard);
                return;
            }
            let interrupted = shutdown_interrupted(&res);
            match Board::open_and_init(&db_path_clone) {
                Ok(mut b) if interrupted => record_shutdown_interruption(
                    &mut b,
                    &log_sink,
                    &target,
                    &turn_run.id,
                    &res,
                    &wake_ids,
                    &lease_key,
                    &lease_holder,
                ),
                Ok(mut b) => match turn_failure(&res, timeout_seconds, &repo_root, &transcript_rel)
                {
                    None => {
                        let out = res.as_ref().expect("success implies Ok");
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
                    Some(fail) => {
                        // [D5] A failed Director turn never advances cursors.
                        let primary_snippet = effective
                            .is_director_fallback()
                            .then(|| primary_failure_snippet(&b, &repo_root, &effective));
                        let completion = fail.completion(&turn_run.id, &res);
                        let outcome = with_retries(|| {
                            b.director_turn_failed(&DirectorFailure {
                                completion,
                                wake_ids: &wake_ids,
                                lease_key: &lease_key,
                                lease_holder: &lease_holder,
                                status: &fail.status,
                                snippet: &fail.snippet,
                                primary_snippet: primary_snippet.as_deref(),
                                launch: &effective,
                                fallback: fallback.as_ref(),
                                cooldown_seconds,
                            })
                        });
                        match outcome {
                            Ok(o) => log_sink.log(format!(
                                "[ab up] reactive director turn `{}` failed ({}): {o:?}",
                                turn_run.id, fail.status
                            )),
                            Err(err) => log_sink.log(format!(
                                "[ab up] failed to record director failure for turn `{}`: {err:#}",
                                turn_run.id
                            )),
                        }
                    }
                },
                Err(err) => {
                    log_sink.log(format!(
                        "[ab up] failed to open board after reactive `director` turn finished: {err:#}"
                    ));
                }
            }
            drop(worker_guard);
        });

        Ok(true)
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        self.stop_ticket_watch();
    }
}

/// `ab up` lost its supervisor lease to another holder and drained without writing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeaseLost;

impl std::fmt::Display for LeaseLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("supervisor lease lost")
    }
}

impl std::error::Error for LeaseLost {}

fn is_watch_stopped(stop_signal: &(Mutex<bool>, Condvar)) -> bool {
    stop_signal.0.lock().map(|g| *g).unwrap_or(true)
}

fn wait_watch_interruptible(stop_signal: &(Mutex<bool>, Condvar), duration: Duration) -> bool {
    let (lock, cvar) = stop_signal;
    let Ok(guard) = lock.lock() else {
        return true;
    };
    if *guard {
        return true;
    }
    let (guard, _) = match cvar.wait_timeout_while(guard, duration, |stopped| !*stopped) {
        Ok(res) => res,
        Err(poisoned) => poisoned.into_inner(),
    };
    *guard
}

fn wait_until_watch_stopped(stop_signal: &(Mutex<bool>, Condvar)) {
    let (lock, cvar) = stop_signal;
    let Ok(mut guard) = lock.lock() else {
        return;
    };
    while !*guard {
        guard = match cvar.wait(guard) {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
    }
}

fn run_ticket_watch_loop(
    repo_root: PathBuf,
    config: Config,
    log_sink: SupervisorLogSink,
    stop_signal: Arc<(Mutex<bool>, Condvar)>,
    backoff_bounds: (Duration, Duration),
    backoff_reset_after: Duration,
) {
    let (min_backoff, max_backoff) = backoff_bounds;
    let max_backoff = max_backoff.max(min_backoff);
    let mut backoff = min_backoff;
    let mut last_startup_error: Option<String> = None;
    let db_path = board_db_path(&repo_root);

    while !is_watch_stopped(&stop_signal) {
        let stderr_sink = log_sink.clone();
        let stderr_cb: Arc<dyn Fn(String) + Send + Sync> = Arc::new(move |line: String| {
            stderr_sink.log(format!("[ab up] [ticket-adapter stderr] {line}"));
        });

        let handle = match TicketAdapterWatchHandle::start(
            &repo_root,
            &config,
            DEFAULT_RPC_TIMEOUT,
            Some(stderr_cb),
        ) {
            Ok(h) => h,
            Err(err) => {
                if is_watch_stopped(&stop_signal) {
                    break;
                }
                if let Some(unsup) = err.downcast_ref::<WatchUnsupportedError>() {
                    log_sink.log(format!(
                        "[ab up] warning: {unsup}; live push-sync disabled for this adapter (CLI commands remain active)"
                    ));
                    wait_until_watch_stopped(&stop_signal);
                    break;
                }
                let err_msg = format!("{err:#}");
                if last_startup_error.as_deref() != Some(err_msg.as_str()) {
                    log_sink.log(format!(
                        "[ab up] warning: ticket adapter watch failed to start: {err_msg} (retrying with backoff)"
                    ));
                    last_startup_error = Some(err_msg);
                }
                if wait_watch_interruptible(&stop_signal, backoff) {
                    break;
                }
                backoff = backoff.saturating_mul(2).min(max_backoff);
                continue;
            }
        };

        last_startup_error = None;
        let adapter_name = handle.init_info().name.clone();
        let adapter_version = handle.init_info().version.clone();
        log_sink.log(format!(
            "[ab up] ticket adapter watch connected ({adapter_name} v{adapter_version}, source={})",
            config.tickets.source
        ));
        for warning in &handle.init_info().warnings {
            log_sink.log(format!(
                "[ab up] [tickets:{adapter_name}] init warning: {warning}"
            ));
        }

        let mut seen_diagnostics = BoundedDedupSet::new(WATCH_DIAGNOSTIC_DEDUP_CAP);
        let connected_at = Instant::now();
        // Reuse a single Board connection for the lifetime of this watch session (NB8),
        // reopening only if an unexpected SQLite error occurs.
        let mut board_opt: Option<Board> = match Board::open_and_init(&db_path) {
            Ok(b) => Some(b),
            Err(err) => {
                log_sink.log(format!(
                    "[ab up] [tickets:{adapter_name}] failed to open board.db: {err:#}"
                ));
                None
            }
        };

        loop {
            if is_watch_stopped(&stop_signal) {
                handle.stop();
                return;
            }
            match handle.events().recv_timeout(Duration::from_millis(100)) {
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    handle.stop();
                    if is_watch_stopped(&stop_signal) {
                        return;
                    }
                    log_sink.log(format!(
                        "[ab up] warning: ticket adapter `{adapter_name}` event stream disconnected unexpectedly; restarting"
                    ));
                    backoff = if connected_at.elapsed() >= backoff_reset_after {
                        min_backoff
                    } else {
                        backoff.saturating_mul(2).min(max_backoff)
                    };
                    if wait_watch_interruptible(&stop_signal, backoff) {
                        return;
                    }
                    break;
                }
                Ok(WatchStreamItem::Disconnected {
                    exit_code,
                    stderr_tail,
                }) => {
                    handle.stop();
                    // Check stop_signal BEFORE logging a crash or scheduling restart (NB3).
                    if is_watch_stopped(&stop_signal) {
                        return;
                    }
                    let tail = if stderr_tail.is_empty() {
                        String::new()
                    } else {
                        format!("; stderr tail: {}", stderr_tail.join(" | "))
                    };
                    log_sink.log(format!(
                        "[ab up] warning: ticket adapter `{adapter_name}` exited unexpectedly (exit_code={exit_code:?}){tail}; restarting"
                    ));
                    backoff = if connected_at.elapsed() >= backoff_reset_after {
                        min_backoff
                    } else {
                        backoff.saturating_mul(2).min(max_backoff)
                    };
                    if wait_watch_interruptible(&stop_signal, backoff) {
                        return;
                    }
                    break;
                }
                Ok(WatchStreamItem::ProtocolError(msg)) => {
                    if seen_diagnostics.insert(format!("proto:{msg}")) {
                        log_sink.log(format!(
                            "[ab up] [tickets:{adapter_name}] protocol error: {msg}"
                        ));
                    }
                }
                Ok(WatchStreamItem::Event(event)) => match event {
                    AdapterEvent::Diagnostic(diag) => {
                        let key = format!(
                            "diag:{}:{}:{}",
                            diag.level.as_str(),
                            diag.code,
                            diag.message
                        );
                        if seen_diagnostics.insert(key) {
                            log_sink.log(format!(
                                "[ab up] [tickets:{adapter_name}] [{}:{}] {}",
                                diag.level, diag.code, diag.message
                            ));
                        }
                        continue;
                    }
                    other => {
                        if board_opt.is_none() {
                            match Board::open_and_init(&db_path) {
                                Ok(b) => board_opt = Some(b),
                                Err(err) => {
                                    let key = format!("db-open:{err:#}");
                                    if seen_diagnostics.insert(key) {
                                        log_sink.log(format!(
                                                "[ab up] [tickets:{adapter_name}] failed to reopen board.db: {err:#}"
                                            ));
                                    }
                                    continue;
                                }
                            }
                        }
                        let board = board_opt.as_mut().expect("board initialized above");
                        match other {
                            AdapterEvent::Snapshot(snap) => {
                                for diag in snap.diagnostics {
                                    if seen_diagnostics.insert(format!("snap-diag:{diag}")) {
                                        log_sink.log(format!(
                                                "[ab up] [tickets:{adapter_name}] snapshot diagnostic: {diag}"
                                            ));
                                    }
                                }
                                // IDs present in the raw snapshot whose projections fail
                                // validation still count as present: an invalid entry is skipped
                                // (its previous mirrored row is preserved), never treated as a
                                // deletion.
                                let conversion = convert_snapshot_tickets(
                                    snap.tickets,
                                    &config.tickets.source,
                                    &config.base_branch,
                                );
                                for (wid, err) in &conversion.errors {
                                    let key = format!("wire:{wid}:{err}");
                                    if seen_diagnostics.insert(key) {
                                        log_sink.log(format!(
                                            "[ab up] [tickets:{adapter_name}] skipping invalid ticket `{wid}` in snapshot: {err}"
                                        ));
                                    }
                                }
                                match board.reconcile_mirrored_snapshot(
                                    &conversion.tickets,
                                    &conversion.unapplied_ids,
                                    &config.tickets,
                                ) {
                                    Ok(stats) => {
                                        for id in stats.local_collision_ids {
                                            if seen_diagnostics
                                                .insert(format!("local-collision:{id}"))
                                            {
                                                log_sink.log(format!(
                                                        "[ab up] [tickets:{adapter_name}] warning: skipped external ticket `{id}` colliding with local Board row"
                                                    ));
                                            }
                                        }
                                        for id in stats.fk_pinned_ids {
                                            if seen_diagnostics
                                                .insert(format!("fk-pinned-snap:{id}"))
                                            {
                                                log_sink.log(format!(
                                                        "[ab up] [tickets:{adapter_name}] kept vanished ticket `{id}` because build history references it"
                                                    ));
                                            }
                                        }
                                    }
                                    Err(err) => {
                                        log_sink.log(format!(
                                                "[ab up] [tickets:{adapter_name}] failed to reconcile snapshot: {err:#}"
                                            ));
                                        board_opt = None;
                                    }
                                }
                            }
                            AdapterEvent::TicketUpserted(ev) => {
                                let wid = ev.ticket.id.clone();
                                match wire_ticket_to_board(
                                    ev.ticket,
                                    &config.tickets.source,
                                    &config.base_branch,
                                ) {
                                    Ok(ticket) => {
                                        if let Err(err) = board.apply_mirrored_ticket_upsert(
                                            &ticket,
                                            &config.tickets,
                                            "system",
                                        ) {
                                            let msg = format!("{err:#}");
                                            if msg.contains("refusing to overwrite local ticket") {
                                                if seen_diagnostics
                                                    .insert(format!("local-collision:{wid}"))
                                                {
                                                    log_sink.log(format!(
                                                            "[ab up] [tickets:{adapter_name}] warning: {msg}"
                                                        ));
                                                }
                                            } else {
                                                log_sink.log(format!(
                                                        "[ab up] [tickets:{adapter_name}] failed to upsert mirrored ticket `{wid}`: {msg}"
                                                    ));
                                                board_opt = None;
                                            }
                                        }
                                    }
                                    Err(err) => {
                                        let key = format!("wire:{wid}:{err:#}");
                                        if seen_diagnostics.insert(key) {
                                            log_sink.log(format!(
                                                    "[ab up] [tickets:{adapter_name}] skipping invalid upserted ticket `{wid}`: {err:#}"
                                                ));
                                        }
                                    }
                                }
                            }
                            AdapterEvent::TicketRemoved(ev) => {
                                match board.apply_mirrored_ticket_removed(&ev.id) {
                                    Ok(MirroredRemoveOutcome::IgnoredLocal) => {
                                        if seen_diagnostics
                                            .insert(format!("remove-local:{}", ev.id))
                                        {
                                            log_sink.log(format!(
                                                    "[ab up] [tickets:{adapter_name}] ignored removal for local Board ticket `{}`",
                                                    ev.id
                                                ));
                                        }
                                    }
                                    Ok(MirroredRemoveOutcome::PinnedByBuilds {
                                        build_slugs,
                                        closed_open_ticket,
                                    }) => {
                                        let key = format!(
                                            "remove-pinned:{}:{}:{:?}",
                                            ev.id, closed_open_ticket, ev.reason
                                        );
                                        if seen_diagnostics.insert(key) {
                                            let reason_part = ev
                                                .reason
                                                .as_deref()
                                                .map(|r| format!(" (reason: {r})"))
                                                .unwrap_or_default();
                                            let status_part = if closed_open_ticket {
                                                "; marked mirrored row `closed`"
                                            } else {
                                                ""
                                            };
                                            log_sink.log(format!(
                                                    "[ab up] [tickets:{adapter_name}] kept removed ticket `{}`{reason_part} because build(s) reference it: {}{status_part}",
                                                    ev.id,
                                                    build_slugs.join(", ")
                                                ));
                                        }
                                    }
                                    Ok(
                                        MirroredRemoveOutcome::Deleted
                                        | MirroredRemoveOutcome::NotFound,
                                    ) => {}
                                    Err(err) => {
                                        log_sink.log(format!(
                                                "[ab up] [tickets:{adapter_name}] failed to remove mirrored ticket `{}`: {err:#}",
                                                ev.id
                                            ));
                                        board_opt = None;
                                    }
                                }
                            }
                            AdapterEvent::Diagnostic(_) => unreachable!(),
                        }
                    }
                },
            }
        }
    }
}

/// `true` when a coordinator turn was interrupted by supervisor shutdown rather than failing on
/// its own. Uses only the runner's typed attribution, captured when the leader's exit (or kill)
/// was observed or when a closing registry refused the launch: [`TurnOutput::shutdown_interrupted`]
/// for `Ok`, [`TurnInterruptedByShutdown`](crate::runner::TurnInterruptedByShutdown) for `Err`.
/// The registry's state after the runner returned is never consulted, so a failure observed
/// before shutdown began (even one whose bounded cleanup outlived `begin_shutdown`) still fails
/// over / escalates. Exit `-1` alone never qualifies.
fn shutdown_interrupted(res: &Result<TurnOutput>) -> bool {
    match res {
        Ok(out) => out.shutdown_interrupted,
        Err(err) => is_shutdown_interruption(err),
    }
}

/// Records a shutdown-interrupted coordinator turn like `Superseded`, but silently: the turn run
/// is closed, its claimed wakes are requeued and the turn lease is released in one transaction.
/// No override, hold, timer, notice, or escalation is written and cursors are not advanced.
#[allow(clippy::too_many_arguments)]
fn record_shutdown_interruption(
    b: &mut Board,
    log_sink: &SupervisorLogSink,
    target: &str,
    turn_id: &str,
    res: &Result<TurnOutput>,
    wake_ids: &[i64],
    lease_key: &str,
    lease_holder: &str,
) {
    let completion = TurnFailureInfo::shutdown_completion(turn_id, res);
    match with_retries(|| {
        b.turn_interrupted_by_shutdown(&completion, wake_ids, lease_key, lease_holder)
    }) {
        Ok(_) => log_sink.log(format!(
            "[ab up] `{target}` turn `{turn_id}` interrupted by shutdown; requeued {} wake(s)",
            wake_ids.len()
        )),
        Err(err) => log_sink.log(format!(
            "[ab up] failed to record shutdown interruption for `{target}` turn `{turn_id}`: {err:#}"
        )),
    }
}

/// Facts about an unsuccessful turn (any non-success: launch error, non-zero exit, timeout).
struct TurnFailureInfo {
    status: String,
    snippet: String,
}

impl TurnFailureInfo {
    fn completion<'a>(&self, turn_id: &'a str, res: &'a Result<TurnOutput>) -> TurnCompletion<'a> {
        Self::shutdown_completion(turn_id, res)
    }

    fn shutdown_completion<'a>(
        turn_id: &'a str,
        res: &'a Result<TurnOutput>,
    ) -> TurnCompletion<'a> {
        match res {
            Ok(out) => TurnCompletion {
                turn_id,
                exit_code: out.exit_code,
                duration_ms: out.duration_ms,
                transcript_path: Some(&out.transcript_rel_path),
                usage: Some(&out.usage),
            },
            Err(_) => TurnCompletion {
                turn_id,
                exit_code: -1,
                duration_ms: 0,
                transcript_path: None,
                usage: None,
            },
        }
    }
}

/// Classifies nothing: returns `None` only for `exit 0` without timeout; every other outcome is a
/// failure with a status line and a bounded (<= 4 KiB) snippet.
fn turn_failure(
    res: &Result<TurnOutput>,
    timeout_seconds: u64,
    repo_root: &Path,
    transcript_rel: &str,
) -> Option<TurnFailureInfo> {
    let tail_of = |rel: &str| {
        transcript_failure_tail(&artifacts_dir(repo_root).join(rel), FAILURE_TAIL_MAX_BYTES)
    };
    match res {
        Ok(out) if out.exit_code == 0 && !out.timed_out => None,
        Ok(out) => {
            let status = if out.timed_out {
                format!(
                    "timed out after {timeout_seconds}s (exit {})",
                    out.exit_code
                )
            } else {
                format!("exit {}", out.exit_code)
            };
            Some(TurnFailureInfo {
                status,
                snippet: failure_snippet(None, &tail_of(&out.transcript_rel_path)),
            })
        }
        Err(err) => {
            let full = format!("{err:#}");
            let first = full.lines().next().unwrap_or("").trim();
            Some(TurnFailureInfo {
                status: format!("launch error: {}", str_head(first, 300)),
                snippet: failure_snippet(Some(&full), &tail_of(transcript_rel)),
            })
        }
    }
}

/// Primary failure snippet for a failed fallback attempt, from launch-time provenance (the
/// selected override's `source_turn_id`), falling back to the override's recorded reason.
fn primary_failure_snippet(board: &Board, repo_root: &Path, effective: &EffectiveRunner) -> String {
    let Some(sel) = effective.selected_override.as_ref() else {
        return String::new();
    };
    let tail = sel
        .source_turn_id
        .as_deref()
        .and_then(|id| board.get_turn_run(id).ok().flatten())
        .and_then(|t| t.transcript_path)
        .map(|rel| {
            transcript_failure_tail(&artifacts_dir(repo_root).join(rel), FAILURE_TAIL_MAX_BYTES)
        })
        .unwrap_or_default();
    if tail.trim().is_empty() {
        failure_snippet(Some(&sel.reason), "")
    } else {
        failure_snippet(None, &tail)
    }
}

/// Retries a Board transition a few times (e.g. on transient SQLite busy errors).
fn with_retries<T>(mut f: impl FnMut() -> Result<T>) -> Result<T> {
    let mut last = None;
    for attempt in 0..3 {
        match f() {
            Ok(v) => return Ok(v),
            Err(e) => {
                last = Some(e);
                thread::sleep(Duration::from_millis(100 * (attempt + 1)));
            }
        }
    }
    Err(last.expect("at least one attempt"))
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
        let root = tmp.path().to_path_buf();
        let mut observed = Vec::new();

        sup.run_with_wait(|signal, dur| {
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
                    signal.trigger(CancelReason::Shutdown);
                }
            }
            signal.is_set()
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
