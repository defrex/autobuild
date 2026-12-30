use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use uuid::Uuid;

use crate::board::health::{HEALTH_CHECK_REASON, TicketSourceScope};
use crate::board::lifecycle::{
    Classified, CompletionInput, CompletionResult, CoordinatorFailure, DirectorFailureContext,
    DirectorFallbackSnapshot, LaunchRefusal, LaunchSpec, OutcomeCause, ProcessIdentity,
    PromptDelivery, ResumeChoice, ResumeContext, RunnerCapture, SessionSource, SpecialistLaunch,
    TurnOutcome,
};
use crate::board::{
    Board, Build, MirroredRemoveOutcome, PostOptions, REPO_CHANNELS, RunnerOverride, SpecialistJob,
    Timer, TimerKind, new_turn_id, now_rfc3339, turn_transcript_rel_path,
};
use crate::config::layout::{LayoutConflict, is_present, read_present};
use crate::config::{
    Config, ConfigSources, DirectorMode, LOCAL_CONFIG_LABEL, Layout, ResolvedRoleRunner,
    TicketsConfig, artifacts_dir, board_db_path, config_warnings_from_sources, resolve_layout,
};
use crate::process::TurnProcessRegistry;
use crate::runner::{
    CancelReason, LaunchMode, TurnControl, TurnOutput, TurnRequest, compose_assigned_lead_prompt,
    compose_project_prompt, format_pending_timers_section, fresh_launch_mode,
    is_shutdown_interruption, run_headless_turn_with,
};
use crate::runner_overrides::{EffectiveRunner, RunnerTarget};
use crate::stream::{FAILURE_TAIL_MAX_BYTES, failure_snippet, str_head, transcript_failure_tail};
use crate::tickets::adapter::{
    DEFAULT_RPC_TIMEOUT, SessionStopped, TicketAdapterWatchHandle, WatchStreamItem,
    WatchUnsupportedError,
};
use crate::tickets::protocol::AdapterEvent;
use crate::tickets::{READY_ASSIGNEE_ME, convert_snapshot_tickets, wire_ticket_to_board};

pub mod chat_agent;
pub mod custom_role;
pub mod finalizer;
pub mod forge_watch;
pub mod health_check;
pub mod lifecycle;
mod mechanical_upgrade;
pub mod orphan;
pub mod ownership;
pub mod reconcile;
pub mod skill_upgrade_notice;

use lifecycle::{
    Acquired, Deadline, LEASE_RENEW_INTERVAL, LeaseKeeper, SHUTDOWN_DRAIN, ShutdownSignal,
    SupervisorHolder, WorkerGuard, WorkerKind, WorkerRegistry, acquire_supervisor_lease,
};

const TURN_LEASE_GRACE_SECONDS: i64 = 60;
const DEFAULT_WATCH_MIN_BACKOFF: Duration = Duration::from_secs(2);
const DEFAULT_WATCH_MAX_BACKOFF: Duration = Duration::from_secs(60);
const DEFAULT_WATCH_BACKOFF_RESET_AFTER: Duration = Duration::from_secs(30);
const WATCH_DIAGNOSTIC_DEDUP_CAP: usize = 512;

pub const DEFAULT_LOG_BUFFER_CAPACITY: usize = 500;

/// The fresh prompt's "N more unread" notice (empty when nothing remains unread).
fn more_unread_notice(channel: &str, through: i64, more: usize) -> String {
    if more == 0 {
        return String::new();
    }
    format!("\n({more} more unread in #{channel} after #{through}; run `ab inbox`)\n")
}

/// The [`ResumeChoice`] of a resume launch mode (`None` for fresh modes).
fn resume_choice_for<'a>(
    mode: &'a LaunchMode,
    delivery: &'a PromptDelivery,
    require_latest: bool,
) -> Option<ResumeChoice<'a>> {
    match mode {
        LaunchMode::Resume {
            session_id,
            from_turn_id,
        } => Some(ResumeChoice {
            from_turn_id,
            session_id,
            delivery,
            require_latest,
        }),
        LaunchMode::Fresh { .. } => None,
    }
}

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

/// One config file as last observed by the hot-reload check.
#[derive(Debug, Clone, PartialEq, Eq)]
enum FileState {
    Missing,
    Present(Vec<u8>),
    ReadError(String),
}

impl FileState {
    /// Reads by presence ([`read_present`]): a directory or dangling symlink is a read error.
    fn observe(path: &Path) -> Self {
        match read_present(path) {
            Ok(Some(bytes)) => Self::Present(bytes),
            Ok(None) => Self::Missing,
            Err(err) => Self::ReadError(format!("failed to read {}: {err}", path.display())),
        }
    }

    fn bytes(&self) -> Option<Vec<u8>> {
        match self {
            Self::Present(bytes) => Some(bytes.clone()),
            _ => None,
        }
    }
}

/// Only observed non-empty → empty transitions need confirmation. This history is separate
/// from the reload/error cache, which also remembers rejected configurations.
const EMPTY_CONFIG_CONFIRMATION: Duration = Duration::from_millis(250);

#[derive(Default)]
enum ConfigEmptyState {
    #[default]
    Unarmed,
    NonEmpty,
    Pending(Instant),
    Confirmed,
}

impl ConfigEmptyState {
    fn defer(&mut self, observed: &FileState, now: Instant) -> bool {
        match observed {
            FileState::Present(bytes) if bytes.is_empty() => match self {
                Self::NonEmpty => {
                    *self = Self::Pending(now);
                    true
                }
                Self::Pending(since) if now.duration_since(*since) < EMPTY_CONFIG_CONFIRMATION => {
                    true
                }
                Self::Pending(_) => {
                    *self = Self::Confirmed;
                    false
                }
                _ => false,
            },
            FileState::Present(_) => {
                *self = Self::NonEmpty;
                false
            }
            FileState::Missing => {
                *self = Self::Unarmed;
                false
            }
            FileState::ReadError(_) => unreachable!("read errors precede debounce"),
        }
    }

    fn interrupt(&mut self) {
        if matches!(self, Self::Pending(_)) {
            *self = Self::NonEmpty;
        }
    }
}

/// The config files of the pinned layout as last observed: its primary, whether the other
/// layout's primary exists (only probed, never read), and `.autobuild/local.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ConfigFilesState {
    active: FileState,
    other_present: bool,
    local: FileState,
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
    root: PathBuf,
    base_branch: String,
    tickets: TicketsConfig,
}

struct TicketWatchWorker {
    config_key: TicketWatchConfigKey,
    stop_signal: Arc<(Mutex<bool>, Condvar)>,
    /// Observed by the adapter `initialize` / `watch.start` handshake (100ms slices), so a stop
    /// during a hung handshake never waits out the RPC timeout (T-49).
    stop_flag: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl TicketWatchWorker {
    /// Signals the worker to stop without waiting. The condvar flag is set before the handshake
    /// flag, so any [`SessionStopped`] the worker observes already sees `is_watch_stopped`.
    fn request_stop(&self) {
        let (lock, cvar) = &*self.stop_signal;
        if let Ok(mut stopped) = lock.lock() {
            *stopped = true;
            cvar.notify_all();
        }
        self.stop_flag.store(true, Ordering::SeqCst);
    }

    /// Joins the worker thread. Bounded once [`Self::request_stop`] was called: every adapter
    /// teardown path kills and reaps the adapter's process group within a few seconds.
    fn join(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }

    fn stop_and_join(&mut self) {
        self.request_stop();
        self.join();
    }
}

/// Supervisor admission's worktree-lock grace: none. Admission makes a single attempt (one call to
/// the nonblocking `flock` helper, no sleep) so N contended queued write jobs never delay a tick; a
/// spurious refusal (a sibling thread's fork-to-exec window, see `worktree_lock`) costs one tick.
const ADMISSION_LOCK_GRACE: Duration = Duration::ZERO;

/// T-76: Supervisor admission escalates a worktree-lock refusal only if the same resource was already
/// refused in an EARLIER tick, with no successful acquisition since. A single short fork-to-exec
/// window normally overlaps one tick, so it no longer yields a stale-lock notice by itself. This is
/// a mitigation, not a guarantee: a child descheduled between fork and exec for longer than a tick
/// can still cause refusals in two ticks.
#[derive(Debug, Default)]
#[cfg_attr(not(unix), allow(dead_code))] // only Unix admission takes the lock
struct LockRefusalStrikes {
    tick: u64,
    /// Writer resource → tick of the first refusal of the current streak.
    first_refused: HashMap<String, u64>,
}

impl LockRefusalStrikes {
    /// Start of the admission loop: advances the tick and drops entries whose resource has no queued
    /// write job in this tick's snapshot (a streak needs a continuously queued writer).
    fn begin_tick<'a>(&mut self, queued_resources: impl IntoIterator<Item = &'a str>) {
        self.tick += 1;
        if self.first_refused.is_empty() {
            return;
        }
        let live: HashSet<&str> = queued_resources.into_iter().collect();
        self.first_refused.retain(|k, _| live.contains(k.as_str()));
    }

    /// Records a refusal. `true` (escalation allowed) only if the streak began in an earlier tick;
    /// same-tick repeats never authorize escalation.
    fn refused(&mut self, resource: &str) -> bool {
        match self.first_refused.get(resource) {
            Some(&first) => first < self.tick,
            None => {
                self.first_refused.insert(resource.to_string(), self.tick);
                false
            }
        }
    }

    /// A successful `flock` resets the streak.
    fn acquired(&mut self, resource: &str) {
        self.first_refused.remove(resource);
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
    admission: Option<ownership::Admission>,
    profile: Option<crate::context::RuntimeContext>,
    db: PathBuf,
    pub repo_root: PathBuf,
    pub config: Config,
    /// The layout pinned for this session (docs/design/setup.md §1); `None` while the checkout
    /// has a dual-primary conflict, re-resolved every reload tick until it pins.
    layout: Option<Layout>,
    workers: WorkerRegistry,
    shutdown: ShutdownSignal,
    /// Our encoded supervisor lease holder once [`Supervisor::startup`] succeeded.
    holder: Option<String>,
    fenced: Arc<AtomicBool>,
    keeper: Option<LeaseKeeper>,
    ready: bool,
    /// `None` until the first hot-reload check.
    last_config_state: Option<ConfigFilesState>,
    primary_empty_state: ConfigEmptyState,
    local_empty_state: ConfigEmptyState,
    last_config_error: Option<String>,
    last_config_warnings: Vec<String>,
    log_sink: SupervisorLogSink,
    ticket_watch: Vec<TicketWatchWorker>,
    finalizer: Option<finalizer::FinalizerWorker>,
    skill_home: Option<PathBuf>,
    retry_upgrade: bool,
    upgrades: Option<mechanical_upgrade::Worker>,
    forge_watch: Vec<forge_watch::ForgeWatchWorker>,
    watch_backoff_bounds: (Duration, Duration),
    watch_backoff_reset_after: Duration,
    /// Test-only `[forge].poll_interval_seconds` override applied to the forge watch worker's
    /// cloned config (below the validated minimum of 5s). Never part of the watch config key.
    forge_poll_interval_override: Option<u64>,
    /// Count of real ticket adapter watch startup failures (deduplicated or
    /// not), owned here so it survives worker restarts. Test observability only.
    watch_startup_failures: Arc<AtomicUsize>,
    process_registry: Arc<TurnProcessRegistry>,
    /// Deduplicates "worktree lock held" launch refusals (slug + holder).
    lock_refusals_logged: BoundedDedupSet,
    /// Cross-tick gate for admission stale-lock escalations (T-76).
    lock_strikes: LockRefusalStrikes,
    /// `[hooks.<name>]` command hook workers (runtime.md §1 "Command hooks").
    hooks: crate::hooks::manager::HookManager,
    /// Set by the foreground TUI while a draft, attachment, send, paste, drag or modal is open
    /// (ADR 021 §4); a `when_idle` restart waits for it to clear.
    unsent_draft: Arc<AtomicBool>,
    /// The on-disk version probe for this launch (`None`: no probe).
    probe_cmd: Option<crate::restart::ProbeCommand>,
    probe: Option<crate::restart::probe::VersionProbeWorker>,
    /// Whether startup recorded `supervisor_runtime` (the probe then writes only on change).
    runtime_recorded: bool,
    restart: RestartState,
    /// The shutdown drain actually deleted our supervisor lease row.
    lease_released: bool,
    /// Bound of the shutdown drain ([`SHUTDOWN_DRAIN`]; tests shorten it).
    drain_timeout: Duration,
}

/// Restart progress for this incarnation (ADR 021 §4).
#[derive(Debug, Default)]
struct RestartState {
    /// A `when_idle` request is waiting for idle: no new launches or health checks.
    draining: bool,
    /// A restart was decided: the shutdown signal fired for it.
    intent: bool,
}

/// What `ab up` does once [`Supervisor::run`] returned `Ok` (ADR 021 §4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExitAction {
    Quit,
    /// Re-exec: a restart was decided and the drain released the lease.
    Restart,
    /// A restart was decided but the lease was not released; exit non-zero with this message.
    RestartAborted(String),
}

enum RestartStep {
    Continue,
    Hold,
}

impl Supervisor {
    pub fn new(repo_root: PathBuf, config: Config) -> Self {
        Self::with_log_sink(repo_root, config, SupervisorLogSink::Stderr)
    }

    #[doc(hidden)]
    pub fn set_skill_home(&mut self, home: Option<PathBuf>) {
        self.skill_home = home;
    }

    pub fn with_log_sink(repo_root: PathBuf, config: Config, log_sink: SupervisorLogSink) -> Self {
        let db = board_db_path(&repo_root);
        let layout = resolve_layout(&repo_root).layout().ok();
        Self::construct(repo_root, config, log_sink, db, layout)
    }
    pub fn for_profile(
        ctx: crate::context::RuntimeContext,
        admission: ownership::Admission,
    ) -> Self {
        let mut sup = Self::construct(
            ctx.identity.state.clone(),
            Config {
                runtime: ctx.current().runtime.clone(),
                ..Default::default()
            },
            SupervisorLogSink::Stderr,
            ctx.identity.db(),
            None,
        );
        sup.profile = Some(ctx);
        sup.with_admission(admission)
    }
    pub fn with_admission(mut self, admission: ownership::Admission) -> Self {
        self.admission = Some(admission);
        self
    }
    fn construct(
        repo_root: PathBuf,
        config: Config,
        log_sink: SupervisorLogSink,
        db: PathBuf,
        layout: Option<Layout>,
    ) -> Self {
        let fenced = Arc::new(AtomicBool::new(false));
        let hooks = {
            let sink = log_sink.clone();
            crate::hooks::manager::HookManager::new(
                repo_root.clone(),
                db.clone(),
                Arc::clone(&fenced),
                Arc::new(move |line| sink.log(line)),
            )
        };
        Self {
            admission: None,
            profile: None,
            db,
            repo_root,
            config,
            layout,
            workers: WorkerRegistry::new(),
            shutdown: ShutdownSignal::new(),
            holder: None,
            fenced,
            keeper: None,
            ready: false,
            last_config_state: None,
            primary_empty_state: ConfigEmptyState::default(),
            local_empty_state: ConfigEmptyState::default(),
            last_config_error: None,
            last_config_warnings: Vec::new(),
            log_sink,
            ticket_watch: Vec::new(),
            finalizer: None,
            skill_home: std::env::var_os("HOME").map(PathBuf::from),
            retry_upgrade: false,
            upgrades: None,
            forge_watch: Vec::new(),
            watch_backoff_bounds: (DEFAULT_WATCH_MIN_BACKOFF, DEFAULT_WATCH_MAX_BACKOFF),
            watch_backoff_reset_after: DEFAULT_WATCH_BACKOFF_RESET_AFTER,
            forge_poll_interval_override: None,
            watch_startup_failures: Arc::new(AtomicUsize::new(0)),
            process_registry: TurnProcessRegistry::new(),
            lock_refusals_logged: BoundedDedupSet::new(256),
            lock_strikes: LockRefusalStrikes::default(),
            hooks,
            unsent_draft: Arc::new(AtomicBool::new(false)),
            probe_cmd: None,
            probe: None,
            runtime_recorded: false,
            restart: RestartState::default(),
            lease_released: false,
            drain_timeout: SHUTDOWN_DRAIN,
        }
    }

    /// Enables durable restart (ADR 021 §4): the TUI's unsent-draft flag and the on-disk
    /// version probe for this launch.
    pub fn with_restart(
        mut self,
        unsent_draft: Arc<AtomicBool>,
        probe_cmd: Option<crate::restart::ProbeCommand>,
    ) -> Self {
        self.unsent_draft = unsent_draft;
        self.probe_cmd = probe_cmd;
        self
    }

    /// Shortens the shutdown drain (tests).
    #[doc(hidden)]
    pub fn set_drain_timeout_for_tests(&mut self, d: Duration) {
        self.drain_timeout = d;
    }

    /// What to do after [`Supervisor::run`] returned `Ok`.
    pub fn exit_action(&self) -> ExitAction {
        if !self.restart.intent {
            return ExitAction::Quit;
        }
        if self.lease_released {
            ExitAction::Restart
        } else {
            ExitAction::RestartAborted(
                "[ab up] restart requested, but `ab up` did not drain and release the supervisor lease; not restarting. Run `ab up` again.".to_string(),
            )
        }
    }

    /// Replaces the hook manager (tests: fast timings, mock clocks, gates).
    #[doc(hidden)]
    pub fn set_hook_manager_for_tests(&mut self, hooks: crate::hooks::manager::HookManager) {
        self.hooks = hooks;
    }

    /// The hook manager (tests).
    #[doc(hidden)]
    pub fn hook_manager_for_tests(&self) -> &crate::hooks::manager::HookManager {
        &self.hooks
    }

    /// The shared lease-loss flag (tests building a hook manager).
    #[doc(hidden)]
    pub fn fenced_flag_for_tests(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.fenced)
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

    /// Overrides the forge adapter poll interval handed to the watch worker (tests only; config
    /// validation enforces >= 5s). Applies to the worker's cloned config only: the in-memory
    /// config, hot-reload comparison and watch restart key are untouched.
    #[doc(hidden)]
    pub fn set_forge_poll_interval_for_tests(&mut self, seconds: u64) {
        self.forge_poll_interval_override = Some(seconds);
    }

    /// Number of ticket adapter watch startup failures observed so far, counted
    /// before error-log deduplication. Lets tests wait for retries instead of sleeping.
    #[doc(hidden)]
    pub fn watch_startup_failure_count_for_tests(&self) -> usize {
        self.watch_startup_failures.load(Ordering::SeqCst)
    }

    /// Stops and joins the background ticket adapter watch worker, if running.
    pub fn stop_ticket_watch(&mut self) {
        for mut worker in self.ticket_watch.drain(..) {
            worker.stop_and_join();
        }
    }

    /// Stops and joins the forge watch worker, if running.
    pub fn stop_forge_watch(&mut self) {
        for mut worker in self.forge_watch.drain(..) {
            worker.stop_and_join();
        }
    }

    /// Starts, restarts (config change) or stops (provider = local) the forge watch.
    fn sync_forge_watch(&mut self) {
        if self.is_fenced() {
            self.stop_forge_watch();
            return;
        }
        let mut desired = Vec::new();
        if let Some(ctx) = &self.profile {
            for (name, b) in &ctx.identity.checkouts {
                if let Ok(repo) = ctx.current().repo(name)
                    && repo.forge.is_enabled()
                {
                    desired.push(forge_watch::ForgeWatchConfigKey {
                        root: b.main_root.clone(),
                        base_branch: repo.base_branch.clone(),
                        forge: repo.forge.clone(),
                    });
                }
            }
        } else if self.config.forge.is_enabled() {
            desired.push(forge_watch::ForgeWatchConfigKey {
                root: self.repo_root.clone(),
                base_branch: self.config.base_branch.clone(),
                forge: self.config.forge.clone(),
            });
        }
        if self.forge_watch.iter().map(|w| &w.config_key).eq(&desired) {
            return;
        }
        self.stop_forge_watch();
        for key in desired {
            self.start_forge_watch(key);
        }
    }
    fn start_forge_watch(&mut self, desired_key: forge_watch::ForgeWatchConfigKey) {
        let Some(holder) = self.holder.clone() else {
            return;
        };
        let stop_signal = Arc::new((Mutex::new(false), Condvar::new()));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let mut worker_config = self.config.clone();
        worker_config.forge = desired_key.forge.clone();
        worker_config.base_branch = desired_key.base_branch.clone();
        if let Some(secs) = self.forge_poll_interval_override {
            worker_config.forge.poll_interval_seconds = secs;
        }
        let params = forge_watch::ForgeWatchParams {
            db: self.db.clone(),
            repo_root: desired_key.root.clone(),
            config: worker_config,
            log_sink: self.log_sink.clone(),
            stop_signal: Arc::clone(&stop_signal),
            stop_flag: Arc::clone(&stop_flag),
            backoff_bounds: self.watch_backoff_bounds,
            reset_after: self.watch_backoff_reset_after,
            holder,
            fenced: Arc::clone(&self.fenced),
            nudge: self.finalizer.as_ref().map(|f| f.nudger()),
        };
        match thread::Builder::new()
            .name("ab-forge-watch".to_string())
            .spawn(move || forge_watch::run_forge_watch_loop(params))
        {
            Ok(handle) => {
                self.forge_watch.push(forge_watch::ForgeWatchWorker {
                    config_key: desired_key,
                    stop_signal,
                    stop_flag,
                    handle: Some(handle),
                });
            }
            Err(err) => self.log_sink.log(format!(
                "[ab up] warning: failed to spawn forge watch thread: {err}"
            )),
        }
    }

    fn sync_ticket_watch(&mut self) {
        if self.is_fenced() {
            self.stop_ticket_watch();
            return;
        }
        let mut desired = Vec::new();
        if let Some(ctx) = &self.profile {
            let mut seen = std::collections::BTreeSet::new();
            for (name, t) in &ctx.current().trackers {
                if t.source != "local" && seen.insert(t.source_id()) {
                    let (root, cfg) = ctx
                        .current()
                        .tracker_config(name)
                        .expect("validated tracker");
                    if cfg.tickets.project_lead.is_some() {
                        desired.push((root, cfg));
                    }
                }
            }
        } else if self.config.tickets.source != "local" {
            desired.push((self.repo_root.clone(), self.config.clone()));
        }
        let keys: Vec<_> = desired
            .iter()
            .map(|(root, c)| TicketWatchConfigKey {
                root: root.clone(),
                base_branch: c.base_branch.clone(),
                tickets: c.tickets.clone(),
            })
            .collect();
        if self
            .ticket_watch
            .iter()
            .map(|w| &w.config_key)
            .eq(keys.iter())
        {
            return;
        }
        self.stop_ticket_watch();
        for ((repo_root, config), desired_key) in desired.into_iter().zip(keys) {
            let stop_signal = Arc::new((Mutex::new(false), Condvar::new()));
            let stop_flag = Arc::new(AtomicBool::new(false));
            let params = TicketWatchParams {
                fenced: self.fenced.clone(),
                repo_root,
                db_path: self.db.clone(),
                profile: self.profile.is_some(),
                config,
                log_sink: self.log_sink.clone(),
                stop_signal: Arc::clone(&stop_signal),
                stop_flag: Arc::clone(&stop_flag),
                backoff_bounds: self.watch_backoff_bounds,
                backoff_reset_after: self.watch_backoff_reset_after,
                startup_failures: Arc::clone(&self.watch_startup_failures),
            };

            match thread::Builder::new()
                .name("ab-ticket-watch".to_string())
                .spawn(move || run_ticket_watch_loop(params))
            {
                Ok(handle) => {
                    self.ticket_watch.push(TicketWatchWorker {
                        config_key: desired_key,
                        stop_signal,
                        stop_flag,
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
    }
    /// Registry of live headless-turn process groups owned by this supervisor.
    pub fn process_registry(&self) -> Arc<TurnProcessRegistry> {
        Arc::clone(&self.process_registry)
    }

    /// Every running worker turn (specialists and coordinators).
    pub fn active_count(&self) -> usize {
        self.workers.active_count()
    }

    /// Running specialist turns: the only turns capped by `runtime.max_concurrent_turns`
    /// (ADR 016 §1). Lead and Director turns are not counted.
    pub fn active_specialist_count(&self) -> usize {
        self.workers.specialist_count()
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

    /// Pins `layout` (the one `config` was loaded from), so a layout change between loading and
    /// supervising is reported instead of silently adopted.
    pub fn with_layout(mut self, layout: Layout) -> Self {
        self.layout = Some(layout);
        self
    }

    /// The pinned layout; `None` until a conflicting checkout is resolved.
    pub fn layout(&self) -> Option<&Layout> {
        self.layout.as_ref()
    }

    /// The pinned layout that agent prompts load skills from and describe; a conflict (no
    /// layout pinned) is a compose error, so the turn is not launched.
    fn prompt_layout(&self) -> Result<Layout> {
        self.layout
            .clone()
            .ok_or_else(|| LayoutConflict::for_root(&self.repo_root).into())
    }

    fn record_config_error(&mut self, msg: String) -> ConfigReloadOutcome {
        let logged = self.last_config_error.as_deref() != Some(msg.as_str());
        if logged {
            self.log_sink.log(format!(
                "[ab up] warning: failed to reload config (keeping previous config): {msg}"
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

    /// Hot-reloads the layered config (the pinned layout's primary + `.autobuild/local.toml`)
    /// when either file changed. A read, parse, allowlist or validation failure keeps the last
    /// good config; defaults apply only when both files are missing. The other layout's primary
    /// appearing (a conflict, or a layout change when the active primary is gone) keeps the last
    /// good config and layout until a restart (docs/design/setup.md §1).
    fn reload_config_if_changed(&mut self) -> ConfigReloadOutcome {
        self.reload_config_if_changed_at(Instant::now())
    }

    fn reload_config_if_changed_at(&mut self, now: Instant) -> ConfigReloadOutcome {
        const UI_RESTART_NOTE: &str =
            "[ab up] note: [ui] settings changed; restart `ab up` to apply [ui].tui changes";
        // Unpinned (started on a conflicting checkout): pin once the conflict is resolved.
        let layout = match &self.layout {
            Some(layout) => layout.clone(),
            None => match resolve_layout(&self.repo_root).layout() {
                Ok(layout) => {
                    self.layout = Some(layout.clone());
                    layout
                }
                Err(conflict) => return self.record_config_error(conflict.to_string()),
            },
        };
        let primary_path = layout.primary_path();
        let primary_label = layout.primary_label();
        let other_path = layout.other_primary_path();
        let observed = ConfigFilesState {
            active: FileState::observe(&primary_path),
            other_present: is_present(&other_path),
            local: FileState::observe(&layout.local_path()),
        };
        let was_unobserved = self.last_config_state.is_none();
        // The other primary wins over read errors: the config, layout and skill root stay put.
        if observed.other_present {
            self.primary_empty_state.interrupt();
            self.local_empty_state.interrupt();
            if self.last_config_state.as_ref() == Some(&observed) {
                return ConfigReloadOutcome::Unchanged;
            }
            let msg = if observed.active == FileState::Missing {
                format!(
                    "configuration now resolves to the {} layout ({}); this session keeps the {} layout; restart `ab up` to switch",
                    layout.kind().other_kind(),
                    other_path.display(),
                    layout.kind()
                )
            } else {
                let conflict = LayoutConflict::for_root(&self.repo_root);
                format!(
                    "both {} and {} exist; Autobuild never merges them. Move one aside, then restart `ab up` if you changed layouts",
                    conflict.shared.display(),
                    conflict.personal.display()
                )
            };
            self.last_config_state = Some(observed);
            return self.record_config_error(msg);
        }
        let read_error = [&observed.active, &observed.local]
            .into_iter()
            .find_map(|state| match state {
                FileState::ReadError(msg) => Some(msg.clone()),
                _ => None,
            });
        // Errors retain their precedence and invalidate pending confirmation evidence.
        if let Some(msg) = read_error {
            self.primary_empty_state.interrupt();
            self.local_empty_state.interrupt();
            self.last_config_state = Some(observed);
            return self.record_config_error(msg);
        }
        // Observe both layers even when one blocks. Hold the entire last-good config, and
        // leave the observation/error/warning cache untouched until all blockers clear.
        let primary_pending = self.primary_empty_state.defer(&observed.active, now);
        let local_pending = self.local_empty_state.defer(&observed.local, now);
        if primary_pending || local_pending {
            return ConfigReloadOutcome::Unchanged;
        }
        if self.last_config_state.as_ref() == Some(&observed) {
            return ConfigReloadOutcome::Unchanged;
        }

        if self.config.migrated_name().is_some() && observed.active == FileState::Missing {
            self.last_config_state = Some(observed);
            return self
                .record_config_error("restore primary and restart ab up for role rollback".into());
        }
        if observed.active == FileState::Missing && observed.local == FileState::Missing {
            self.last_config_state = Some(observed);
            self.last_config_error = None;
            self.last_config_warnings.clear();
            let defaults = Config::default();
            if was_unobserved && self.config == defaults {
                return ConfigReloadOutcome::Unchanged;
            }
            let ui_changed = defaults.ui != self.config.ui;
            self.config = defaults;
            self.log_sink.log(format!(
                "[ab up] {primary_label} removed; reloaded default config"
            ));
            if ui_changed {
                self.log_sink.log(UI_RESTART_NOTE);
            }
            return ConfigReloadOutcome::ReloadedDefault;
        }

        let sources = ConfigSources {
            base: observed.active.bytes(),
            local: observed.local.bytes(),
            primary_label,
        };
        let has_local = sources.local.is_some();
        // Remember the observation either way, so unchanged rejected bytes are not re-logged.
        self.last_config_state = Some(observed);
        match Config::from_sources_at(&sources, &primary_path) {
            Ok(mut new_cfg) => {
                if self.config.migrated_name() != new_cfg.migrated_name()
                    || crate::skill_upgrade::migration::incomplete(&self.repo_root).unwrap_or(true)
                {
                    return self.record_config_error(
                        "role transition pending, complete migration and restart ab up".into(),
                    );
                }
                new_cfg.tickets.resolve_checkout(&self.repo_root);
                let sync = if !board_db_path(&self.repo_root).exists()
                    && !new_cfg.channels.values().any(|c| c.enabled)
                    && new_cfg.enabled_reactive_names().is_empty()
                {
                    Ok(())
                } else {
                    Board::open_for_root(
                        &board_db_path(&self.repo_root),
                        new_cfg.explicit_seed(),
                        &self.repo_root,
                    )
                    .and_then(|mut b| {
                        anyhow::ensure!(!self.is_fenced(), LeaseLost);
                        b.sync_instances(&new_cfg, &self.repo_root)?;
                        b.ensure_custom_channels(&new_cfg.channels)?;
                        if self.admission.is_some() {
                            b.pin_checkout(&self.repo_root, &new_cfg)?;
                        }
                        Ok(())
                    })
                };
                if let Err(err) = sync {
                    self.last_config_state = None;
                    return self
                        .record_config_error(format!("failed to provision channels: {err:#}"));
                }
                let warnings = config_warnings_from_sources(&sources);
                self.last_config_error = None;
                if was_unobserved && new_cfg == self.config {
                    self.log_config_warnings_if_changed(warnings);
                    return ConfigReloadOutcome::Unchanged;
                }
                let ui_changed = new_cfg.ui != self.config.ui;
                self.config = new_cfg;
                let files = if has_local {
                    format!("{primary_label} + {LOCAL_CONFIG_LABEL}")
                } else {
                    primary_label.to_string()
                };
                self.log_sink.log(format!(
                    "[ab up] reloaded {files} ({}, max_concurrent_turns={}, poll_interval_ms={}, turn_timeout_seconds={}, lease_ttl_seconds={}, review_turns_interval={})",
                    self.config.lead_modes(),
                    self.config.runtime.max_concurrent_turns,
                    self.config.runtime.poll_interval_ms,
                    self.config.runtime.turn_timeout_seconds,
                    self.config.runtime.lease_ttl_seconds,
                    self.config.runtime.review_turns_interval
                ));
                self.log_config_warnings_if_changed(warnings);
                if ui_changed {
                    self.log_sink.log(UI_RESTART_NOTE);
                }
                ConfigReloadOutcome::Reloaded
            }
            Err(err) => self.record_config_error(format!("{err:#}")),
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
        if self.admission.is_none() {
            self.admission =
                Some(crate::context::RuntimeContext::legacy(&self.repo_root)?.admit(&[])?);
        }
        let db_path = self.db.clone();
        let identity = &self.admission.as_ref().unwrap().identity;
        let mut board = Board::open_bound(identity)?;
        board.migrate_as(
            self.config.explicit_seed(),
            &identity.checkouts.values().cloned().collect::<Vec<_>>(),
        )?;
        if let Some(ctx) = &self.profile {
            board.sync_profile(ctx.current())?;
            self.config.channels = ctx.current().channels.clone();
            self.config.hooks = ctx.current().hooks.clone();
            self.hooks.children = self
                .config
                .hooks
                .keys()
                .map(|n| Ok((n.clone(), ctx.hook_child(n)?)))
                .collect::<Result<_>>()?;
        } else {
            if self.config.migrated_name().is_some()
                || board.transition_pending(&self.repo_root)?
                || board
                    .instance("director")?
                    .is_some_and(|i| i.address != "director")
            {
                self.config = crate::board::director_migration::load(&self.repo_root)?;
            }
            board.sync_instances(&self.config, &self.repo_root)?;
            if Config::load(&self.repo_root).is_ok_and(|disk| disk == self.config) {
                board.pin_checkout(&self.repo_root, &self.config)?;
            }
        }
        board.ensure_custom_channels(&self.config.channels)?;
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
        // Reconcile what a crashed predecessor left behind, before the first dispatch.
        self.reconcile(&mut board, Some(&encoded), true)?;
        let log_sink = self.log_sink.clone();
        self.keeper = Some(LeaseKeeper::spawn(
            db_path,
            encoded.clone(),
            self.shutdown.clone(),
            Arc::clone(&self.fenced),
            LEASE_RENEW_INTERVAL,
            move |line| log_sink.log(line),
        ));
        {
            // One synchronous finalizer pass after reconciliation, before the first dispatch. Its
            // stop flag follows the shutdown signal (scoped watcher), so a hung adapter or Git
            // child cannot hold up exit.
            let stop = Arc::new(AtomicBool::new(false));
            let pass_done = Arc::new(AtomicBool::new(false));
            let watcher = {
                let (stop, done, signal) = (
                    Arc::clone(&stop),
                    Arc::clone(&pass_done),
                    self.shutdown.clone(),
                );
                thread::spawn(move || {
                    while !done.load(Ordering::SeqCst) {
                        if signal.wait_timeout(Duration::from_millis(50)) {
                            stop.store(true, Ordering::SeqCst);
                            return;
                        }
                    }
                })
            };
            let log_sink = self.log_sink.clone();
            if let Err(err) = finalizer::pass(
                &self.repo_root,
                &self.config,
                self.profile
                    .as_ref()
                    .map(crate::finalize::terminal::Profile::capture)
                    .as_ref(),
                &encoded,
                &self.workers,
                &stop,
                &move |line| log_sink.log(line),
            ) {
                self.log_sink
                    .log(format!("[ab up] startup finalizer pass failed: {err:#}"));
            }
            // Skill-upgrade detection (ADR 017 §4.1), after the finalizer pass so an upgrade build
            // that just landed is not reported as pending. Never fatal. The pinned layout picks the
            // tree and scope: shared posts the `#intake` notice, personal a local `#general` notice
            // (#1667). An unresolved dual-primary conflict (no pinned layout) skips detection.
            if let Some(layout) = self.layout.as_ref() {
                let outcome = skill_upgrade_notice::notify_skill_upgrade_if_pending(
                    &mut board,
                    &encoded,
                    layout,
                    &crate::skills::SkillDistribution::embedded(),
                    env!("CARGO_PKG_VERSION"),
                    self.skill_home.as_deref(),
                    stop.clone(),
                );
                self.retry_upgrade = outcome.outcome.retry();
                if let Some(line) = outcome.log_line() {
                    self.log_sink.log(line);
                }
            }
            pass_done.store(true, Ordering::SeqCst);
            let _ = watcher.join();
        }
        // Durable restart (ADR 021 §4): record our version and drop requests aimed at an
        // earlier incarnation. Never fatal.
        let rt = crate::board::restart::SupervisorRuntime::new(
            &encoded,
            env!("CARGO_PKG_VERSION"),
            None,
        );
        match board.init_supervisor_runtime(&encoded, &rt) {
            Ok(crate::board::forge::Guarded::Done(stale)) => {
                self.runtime_recorded = true;
                if stale > 0 {
                    self.log_sink.log(
                        "[ab up] cleared a restart request left by an earlier `ab up`".to_string(),
                    );
                }
            }
            Ok(crate::board::forge::Guarded::Fenced) => {}
            Err(err) => self.log_sink.log(format!(
                "[ab up] failed to record supervisor runtime: {err:#}"
            )),
        }
        self.holder = Some(encoded);
        Ok(())
    }

    /// Spawns the on-disk version probe thread (after `startup`, when a probe is configured).
    fn start_probe(&mut self) {
        if self.probe.is_some() {
            return;
        }
        let (Some(cmd), Some(holder)) = (self.probe_cmd.clone(), self.holder.clone()) else {
            return;
        };
        let Ok(running) = semver::Version::parse(env!("CARGO_PKG_VERSION")) else {
            return;
        };
        let sink = self.log_sink.clone();
        self.probe = Some(crate::restart::probe::VersionProbeWorker::spawn(
            crate::restart::probe::ProbeWorkerParams {
                cmd,
                db_path: self.db.clone(),
                holder,
                running,
                recorded: self.runtime_recorded.then_some(None),
                cfg: crate::restart::probe::ProbeConfig::from_env(),
                log: Arc::new(move |line| sink.log(line)),
            },
        ));
    }

    /// Spawns the background finalizer thread (after `startup`).
    fn start_finalizer(&mut self) {
        if self.finalizer.is_some() {
            return;
        }
        let Some(holder) = self.holder.clone() else {
            return;
        };
        self.finalizer = Some(finalizer::FinalizerWorker::spawn(
            self.repo_root.clone(),
            self.config.clone(),
            self.profile
                .as_ref()
                .map(crate::finalize::terminal::Profile::capture),
            holder,
            self.workers.clone(),
            self.log_sink.clone(),
        ));
    }

    /// Wakes the finalizer for an immediate pass (no-op before `run`).
    pub fn nudge_finalizer(&self) {
        if let Some(f) = &self.finalizer {
            let _ = f.nudger().send(());
        }
    }

    /// Resume pre-check inputs for the next turn on `runner` in `workdir`.
    fn resume_context(&self, runner: &ResolvedRoleRunner, workdir: &Path) -> ResumeContext {
        reconcile::resume_context_for(&self.config, runner, workdir)
    }

    /// Startup (`startup = true`: R1, R2 over every open turn, job/wake/lease repair) or
    /// per-tick (R1, R2 over held turns) reconciliation with the real `/proc` and pidfd signals.
    fn reconcile(
        &self,
        board: &mut Board,
        guard: Option<&str>,
        startup: bool,
    ) -> Result<reconcile::ReconcileReport> {
        let log_sink = self.log_sink.clone();
        let log = move |line: String| log_sink.log(line);
        let rec = reconcile::Reconciler {
            profile: self.profile.as_ref().map(|ctx| ctx.current()),
            repo_root: &self.repo_root,
            config: &self.config,
            guard,
            procfs: &orphan::RealProcFs,
            signaller: &orphan::PidfdSignaller,
            log: &log,
            own_live_turns: self.workers.turn_ids(),
            reaper_timing: None,
        };
        if startup {
            rec.startup(board)
        } else {
            rec.tick(board)
        }
    }

    /// Wires the guarded `on_spawn` (process identity) and `session_sink` (mid-turn session
    /// capture) hooks for a turn. Hook failures are logged; reconciliation backfills.
    fn install_turn_hooks(&self, ctl: &mut TurnControl, db_path: &Path, turn_id: &str) {
        let holder = self.holder.clone();
        let path = db_path.to_path_buf();
        let tid = turn_id.to_string();
        let log_sink = self.log_sink.clone();
        ctl.on_spawn = Some(Arc::new(move |identity: &ProcessIdentity| {
            let mut b = Board::open_and_init(&path)?;
            if !b.record_turn_process(&tid, identity, holder.as_deref())? {
                anyhow::bail!("fenced or finalized before the process identity was recorded");
            }
            Ok(())
        }));
        let holder = self.holder.clone();
        let path = db_path.to_path_buf();
        let tid = turn_id.to_string();
        ctl.session_sink = Some(Arc::new(move |session: &str| {
            let res = Board::open_and_init(&path).and_then(|mut b| {
                b.set_turn_session_id(&tid, session, SessionSource::Observed, holder.as_deref())
            });
            if let Err(err) = res {
                log_sink.log(format!(
                    "[ab up] failed to persist session for turn `{tid}` (reconciliation will backfill): {err:#}"
                ));
            }
        }));
    }

    /// Registers a worker turn. A worker started after shutdown began is cancelled at once.
    fn begin_worker(
        &self,
        turn_id: &str,
        kind: WorkerKind,
    ) -> (WorkerGuard, TurnControl, Arc<AtomicBool>) {
        let ctl = TurnControl::default();
        let guard = self.workers.register(turn_id, ctl.cancel.clone(), kind);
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
        self.start_finalizer();
        self.start_probe();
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
        let deadline = Deadline::after(self.drain_timeout);
        // Cancel every worker first, so each turn's reason is set before any signal reaches it.
        // Then mark the process registry closing: it SIGTERMs every registered turn group and
        // kills any turn spawned from now on at registration (T-29). Workers cut a pipe drain held
        // by an escaped descendant to `shutdown start + PIPE_DRAIN_GRACE`.
        let cancelled = self.workers.cancel_all(reason, Some(deadline.at));
        self.process_registry.begin_shutdown();
        // The TERM grace is anchored at `begin_shutdown`, never after background teardown.
        let term_wait = Deadline {
            at: deadline
                .at
                .min(Instant::now() + crate::runner::TERM_GRACE_MAX),
        };
        if cancelled > 0 {
            self.log_sink.log(format!(
                "[ab up] draining {cancelled} running turn(s) ({reason:?})"
            ));
        }
        // Signal the background adapter / finalizer threads without waiting: their adapter
        // teardown overlaps the TERM grace instead of deferring turn SIGKILL escalation (T-49).
        self.request_background_stops();
        // SIGKILL any group still registered after the TERM grace; its worker then finishes.
        if !self.workers.wait_empty(term_wait) {
            self.process_registry.kill_remaining();
        }
        // Only now join the (already stopping, bounded) background threads.
        self.join_background_workers();
        self.hooks.join_all(deadline.at);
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
            self.lease_released = self.release_lease_within(&holder, deadline);
        }
        if fenced {
            anyhow::bail!(LeaseLost);
        }
        Ok(())
    }

    /// Asks the ticket watch, forge watch and finalizer threads to stop, without joining.
    fn request_background_stops(&self) {
        if let Some(w) = &self.upgrades {
            w.stop.store(true, Ordering::SeqCst);
        }
        for w in &self.ticket_watch {
            w.request_stop();
        }
        for w in &self.forge_watch {
            w.request_stop();
        }
        if let Some(f) = &self.finalizer {
            f.request_stop();
        }
        if let Some(p) = &self.probe {
            p.request_stop();
        }
        self.hooks
            .request_stop_all(Some(Instant::now() + SHUTDOWN_DRAIN));
    }

    /// Stops (if not already requested) and joins every background thread.
    fn join_background_workers(&mut self) {
        if let Some(w) = self.upgrades.take() {
            w.join();
        }
        self.stop_ticket_watch();
        self.stop_forge_watch();
        if let Some(f) = self.finalizer.take() {
            f.stop_and_join();
        }
        if let Some(p) = self.probe.take() {
            p.stop_and_join();
        }
    }

    /// Deletes our supervisor lease row within `deadline`, together with our `supervisor_runtime`
    /// and `restart_request` rows in the same transaction (#1613). `true` only when the lease row
    /// was actually deleted (a restart re-execs only then).
    fn release_lease_within(&self, holder: &str, deadline: Deadline) -> bool {
        let Ok(left) = deadline.remaining() else {
            self.log_sink
                .log("[ab up] drain deadline passed before releasing the supervisor lease");
            return false;
        };
        let res = Board::open(&self.db).and_then(|mut b| {
            b.conn().busy_timeout(left)?;
            b.release_supervisor_and_restart_rows(holder)
        });
        match res {
            Ok(true) => true,
            Ok(false) => {
                self.log_sink
                    .log("[ab up] supervisor lease was no longer ours; nothing released");
                false
            }
            Err(err) => {
                self.log_sink.log(format!(
                    "[ab up] failed to release supervisor lease: {err:#}"
                ));
                false
            }
        }
    }

    /// Step 0c: acts on a `restart_request` aimed at this incarnation (ADR 021 §4). `Hold` ends
    /// the tick before health checks and launches.
    fn restart_step(&mut self, board: &mut Board, holder: &str) -> RestartStep {
        let req = match board.restart_request() {
            Ok(req) => req.filter(|r| r.incarnation == holder),
            Err(err) => {
                self.log_sink
                    .log(format!("[ab up] failed to read restart request: {err:#}"));
                return if self.restart.draining {
                    RestartStep::Hold
                } else {
                    RestartStep::Continue
                };
            }
        };
        let Some(req) = req else {
            if self.restart.draining {
                self.restart.draining = false;
                self.log_sink
                    .log("[ab up] restart cancelled; resuming dispatch");
            }
            return RestartStep::Continue;
        };
        if req.mode == crate::board::restart::RestartMode::WhenIdle {
            let running = self.workers.active_count();
            let draft = self.unsent_draft.load(Ordering::SeqCst);
            if !self.restart.draining {
                self.restart.draining = true;
                self.log_sink.log(format!(
                    "[ab up] draining for restart (when_idle): waiting for {running} running turn(s){}",
                    if draft { " and an unsent TUI draft" } else { "" }
                ));
            }
            if running > 0 || draft {
                return RestartStep::Hold;
            }
        }
        match board.clear_restart_request_for(holder) {
            Ok(crate::board::forge::Guarded::Done(true)) => {}
            // Cancelled or replaced between the read and the clear: re-read next tick.
            Ok(crate::board::forge::Guarded::Done(false)) => return RestartStep::Hold,
            // Lease loss takes over.
            Ok(crate::board::forge::Guarded::Fenced) => return RestartStep::Hold,
            Err(err) => {
                self.log_sink
                    .log(format!("[ab up] failed to clear restart request: {err:#}"));
                return RestartStep::Hold;
            }
        }
        self.restart.intent = true;
        self.log_sink.log(format!(
            "[ab up] restarting ({}, requested by {})",
            req.mode, req.requested_by
        ));
        self.shutdown.trigger(CancelReason::Shutdown);
        RestartStep::Hold
    }

    /// Executes one non-blocking supervisor pass:
    /// 0. Hot-reloads `autobuild.toml` + `.autobuild/local.toml` if either changed on disk and
    ///    reconciles the ticket watch worker.
    /// 1. Fires due Timers into Wakes.
    ///    Then (1c) enqueues the periodic Director `health_check` wake when due (ADR 016 §2).
    /// 2. Spawns runnable Specialist jobs (up to concurrency limit).
    /// 3. Dispatches runnable Wakes for `lead:<slug>` (and `director` if reactive).
    ///
    /// Returns the number of worker threads launched during this tick.
    pub fn tick_once(&mut self) -> Result<usize> {
        if self.is_fenced() {
            self.stop_ticket_watch();
            self.stop_forge_watch();
            return Ok(0);
        }
        if let Some(ctx) = &mut self.profile {
            let mut board = ctx.open_existing()?;
            match ctx.reload_candidate() {
                Err(e) => self
                    .log_sink
                    .log(format!("[ab up] keeping previous profile: {e:#}")),
                Ok(Some(candidate)) => {
                    let p = candidate.current();
                    if self.fenced.load(Ordering::SeqCst) {
                        self.stop_ticket_watch();
                        self.stop_forge_watch();
                        return Ok(0);
                    }
                    let fence = self.fenced.clone();
                    board
                        .conn()
                        .commit_hook(Some(move || fence.load(Ordering::SeqCst)));
                    let children = p
                        .hooks
                        .keys()
                        .map(|n| Ok((n.clone(), candidate.hook_child(n)?)))
                        .collect::<Result<_>>()?;
                    board.sync_profile(p)?;
                    board.ensure_custom_channels(&p.channels)?;
                    self.hooks.children = children;
                    self.config.runtime = p.runtime.clone();
                    self.config.hooks = p.hooks.clone();
                    self.config.channels = p.channels.clone();
                    *ctx = candidate;
                    if let Some(worker) = self.finalizer.take() {
                        worker.stop_and_join();
                        self.start_finalizer();
                        self.stop_forge_watch();
                    }
                }
                Ok(None) => {}
            }
            self.sync_ticket_watch();
            self.sync_forge_watch();
            self.hooks
                .sync(&self.config, self.holder.as_deref(), self.is_fenced());
            if self.is_fenced() {
                return Ok(0);
            }
            self.reconcile(&mut board, self.holder.as_deref(), false)?;
            for turn in board.terminating(self.holder.as_deref())? {
                self.workers.cancel(&turn, CancelReason::Terminated, None);
            }
            self.cancel_archived_chat_turns(&board);
            board.refresh_homes()?;
            board.fire_due_timers()?;
            if let Some(holder) = self.holder.clone()
                && let RestartStep::Hold = self.restart_step(&mut board, &holder)
            {
                return Ok(0);
            }
            let mut seen = HashSet::new();
            let mut launched = self.dispatch_specialists(&mut board)?;
            for wake in board.list_pending_wakes(None)? {
                if self.is_fenced() {
                    break;
                }
                let Some(i) = board.instance(&wake.target)? else {
                    continue;
                };
                if !seen.insert(i.id.clone())
                    || i.lifecycle != "active"
                    || crate::board::assignments::check_home(board.conn(), &i.id).is_err()
                {
                    continue;
                }
                let result = match i.kind.as_str() {
                    "reactive"
                        if i.assignment_id.is_none()
                            || self.active_specialist_count()
                                < self.config.runtime.max_concurrent_turns =>
                    {
                        self.dispatch_reactive_custom_role(&mut board, &self.db, &i.id)
                    }
                    "lead" => {
                        let slug: String = board.conn().query_row(
                            "SELECT slug FROM builds WHERE id=? AND lead_instance_id=?",
                            [i.build_id.as_deref().unwrap_or_default(), &i.id],
                            |r| r.get(0),
                        )?;
                        self.dispatch_reactive_lead(&mut board, &self.db, &slug)
                    }
                    "chat" => self.dispatch_chat_agent(&mut board, &self.db, &i.id),
                    _ => continue,
                };
                match result {
                    Ok(true) => launched += 1,
                    Ok(false) => {}
                    Err(e) => self
                        .log_sink
                        .log(format!("[ab up] dispatch {}: {e:#}", i.id)),
                }
            }
            return Ok(launched);
        }
        if matches!(
            self.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        ) && let Some(f) = self.finalizer.take()
        {
            // The finalizer runs against a config snapshot: restart it on reload.
            f.stop_and_join();
            self.start_finalizer();
            // The forge watch holds the old finalizer's nudge sender: restart it too
            // (`sync_forge_watch` respawns it unless the provider switched to local).
            if !self.forge_watch.is_empty() {
                self.stop_forge_watch();
                if !self.config.forge.is_enabled() {
                    self.log_sink.log(
                        "[ab up] stopped forge adapter watch (forge.provider switched to local)",
                    );
                }
            }
        }
        self.sync_ticket_watch();
        self.sync_forge_watch();
        self.sync_upgrades();
        if let Some(admission) = &self.admission
            && let Some(checkout) = admission.identity.checkouts.get("default")
        {
            self.hooks
                .children
                .retain(|name, _| self.config.hooks.contains_key(name));
            for name in self.config.hooks.keys() {
                self.hooks.children.entry(name.clone()).or_insert_with(|| {
                    admission
                        .identity
                        .child(checkout.main_root.clone(), Some("default".into()))
                });
            }
        }
        // Command hooks: in-memory transitions only (no DB I/O, no blocking joins).
        self.hooks
            .sync(&self.config, self.holder.as_deref(), self.is_fenced());

        if self.is_fenced() {
            self.stop_ticket_watch();
            return Ok(0);
        }
        let db_path = board_db_path(&self.repo_root);
        let mut board =
            Board::open_for_root(&db_path, self.config.explicit_seed(), &self.repo_root)?;
        board.bind_tracker(&self.config.tickets, false)?;
        if self.config.roster.is_some() {
            board.sync_instances(&self.config, &self.repo_root)?;
        }

        board.refresh_homes()?;
        // 0b. R1 (pending reconcile requests) then R2 (re-scan held turns).
        if !self.is_fenced()
            && let Err(err) = self.reconcile(&mut board, self.holder.as_deref(), false)
        {
            self.log_sink
                .log(format!("[ab up] reconcile error: {err:#}"));
        }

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

        // 0c'. Cancel running turns of archived chats (ADR 027 §4) before the restart step, so
        // archiving a chat also unblocks a `when_idle` drain.
        if !self.is_fenced() {
            self.cancel_archived_chat_turns(&board);
        }

        // 0c. Restart request (ADR 021 §4): a `when_idle` drain or a decided restart ends the tick
        // here, so no health check, specialist job or wake launches.
        if !self.is_fenced()
            && let Some(holder) = self.holder.clone()
            && let RestartStep::Hold = self.restart_step(&mut board, &holder)
        {
            return Ok(0);
        }

        // 1c. Director health check. Every input is a Board row, so restarts neither reset nor
        // double it; a pending health wake blocks re-enqueue (interactive mode, fallback hold).
        if !self.is_fenced() {
            let scope = TicketSourceScope::Tracker(self.config.tickets.source_id());
            let leads: Vec<_> = match &self.config.roster {
                Some(rs) => rs
                    .iter()
                    .filter_map(|(name, r)| Some((name, r.project_lead.as_ref()?)))
                    .collect(),
                None => vec![("director", &self.config.director)],
            };
            for (name, lead) in leads {
                let id = crate::board::instances::canonical(board.conn(), name)?;
                match board.enqueue_owner_health(
                    chrono::Utc::now(),
                    lead.health_check_interval_seconds,
                    scope.clone(),
                    &id,
                    self.config
                        .tickets
                        .project_lead
                        .as_ref()
                        .map_or(board.is_intake(&id)?, |lead| {
                            self.config.stored_role(lead) == id
                        }),
                ) {
                    Ok(Some(w)) => self.log_sink.log(format!(
                        "[ab up] director health check enqueued (wake {})",
                        w.id
                    )),
                    Ok(None) => {}
                    Err(err) => self
                        .log_sink
                        .log(format!("[ab up] director health check skipped: {err:#}")),
                }
            }
        }

        if !self.is_fenced()
            && let Some(holder) = self.holder.as_deref()
            && let Err(err) =
                board.tick_schedules(&self.config, holder, chrono::Utc::now(), &|| {
                    self.is_fenced() || self.shutdown.is_set()
                })
        {
            self.log_sink
                .log(format!("[ab up] schedule tick skipped: {err:#}"));
        }

        let mut launched = 0;

        launched += self.dispatch_specialists(&mut board)?;

        // 3. Pending wakes for reactive coordinators (`lead:<slug>`, reactive `director`, and
        // reactive custom roles)
        let pending_wakes = board.list_pending_wakes(None)?;
        let mut seen_targets = HashSet::new();
        // Coordinator turns are not capped by `max_concurrent_turns` (ADR 016 §1).
        for w in pending_wakes {
            let Some(i) = board.instance(&w.target)? else {
                continue;
            };
            if i.lifecycle != "active" || !seen_targets.insert(i.id.clone()) {
                continue;
            }

            if i.kind == "director" {
                let settings = self
                    .config
                    .roster
                    .as_ref()
                    .and_then(|rs| rs.get(self.config.declared_role(&i)))
                    .and_then(|r| r.project_lead.as_ref())
                    .unwrap_or(&self.config.director);
                if !Path::new(&i.home).is_dir()
                    || settings.mode == DirectorMode::Interactive
                    || board
                        .get_active_lease(&format!("{}:interactive", i.id))?
                        .is_some()
                    || board
                        .get_active_lease(&format!("{}:fallback-hold", i.id))?
                        .is_some()
                {
                    continue;
                }
                if self.dispatch_reactive_director(&mut board, &db_path, &i, settings)? {
                    launched += 1;
                }
            } else if i.kind == "lead" {
                if crate::board::assignments::check_home(board.conn(), &i.id).is_err() {
                    continue;
                }
                let slug: String = board.conn().query_row(
                    "SELECT slug FROM builds WHERE id=? AND lead_instance_id=?",
                    [i.build_id.as_deref().unwrap_or_default(), &i.id],
                    |r| r.get(0),
                )?;
                let slug = slug.as_str();
                if self.dispatch_reactive_lead(&mut board, &db_path, slug)? {
                    launched += 1;
                }
            } else if i.kind == "reactive" && self.config.custom_reactive(&i.role).is_some() {
                // Reactive custom roles are uncapped too (ADR 024); disabled or removed roles
                // keep their pending wakes until they are enabled again.
                if self.dispatch_reactive_custom_role(&mut board, &db_path, &w.target)? {
                    launched += 1;
                }
            } else if board.chat_agent(&w.target)?.is_some() {
                // Chat agents (ADR 027) are uncapped like reactive custom roles.
                if self.dispatch_chat_agent(&mut board, &db_path, &w.target)? {
                    launched += 1;
                }
            }
        }

        Ok(launched)
    }

    fn dispatch_specialists(&mut self, board: &mut Board) -> Result<usize> {
        let mut launched = 0;
        let db_path = self.db.clone();
        // 2. Queued specialist jobs
        let queued_jobs = board.list_specialist_jobs(None, Some("queued"))?;
        let assignments = queued_jobs
            .into_iter()
            .map(|j| {
                let target = board.job_target(&j.id)?;
                let key = target.write_lease_key();
                Ok((j, target, key))
            })
            .collect::<Result<Vec<_>>>()?;
        self.lock_strikes.begin_tick(
            assignments
                .iter()
                .filter(|(job, _, _)| job.write_access)
                .map(|(_, _, key)| key.as_str()),
        );
        'jobs: for (job, target, write_lease_key) in assignments {
            if self.is_fenced()
                || self.active_specialist_count() >= self.config.runtime.max_concurrent_turns
            {
                break;
            }
            let build = target.build;
            if matches!(build.status.as_str(), "merged" | "aborted") {
                if job.retry_of_job_id.is_some() {
                    // A queued successor (resume or retry) of a finished build is cancelled:
                    // the lineage ends with no turn and no `specialist_done` wake.
                    board.cancel_queued_job(&job.id, "build already finished")?;
                } else {
                    board.finish_specialist_job(
                        &job.id,
                        false,
                        None,
                        None,
                        Some("build already finished"),
                    )?;
                }
                continue;
            }
            if build.turns_used >= build.turns_budget {
                self.pause_build_on_budget(
                    board,
                    &build.slug,
                    build.turns_used,
                    build.turns_budget,
                )?;
                continue;
            }

            if crate::board::specialists::check_pins(
                board.conn(),
                &job.instance_id,
                crate::board::specialists::Phase::Launch,
            )
            .is_err()
            {
                board.refresh_homes()?;
                continue;
            }
            let Some(ch_id) = board.channel_for_build(&build.id)? else {
                self.abandon_specialist_launch(
                    board,
                    &build,
                    &job,
                    &anyhow::anyhow!("missing Build channel"),
                );
                continue;
            };
            let channel = board.get_channel(&ch_id)?;
            let recent = board.read_recent_messages(Some(&ch_id), job.thread_id, 25)?;
            let last_msg_before = board.latest_message_id(&ch_id)?;

            let actor = format!("{}:{}", job.role, build.slug);
            // ADR 009: compose for the *effective* runner (overrides included); the launch tx
            // re-captures it and refuses if the selection changed in between.
            let profile = self.profile.as_ref().map(|ctx| ctx.current());
            let roster = profile.map(|p| &p.roster).or(self.config.roster.as_ref());
            let config_runner = if let Some(rs) = roster {
                let Some(r) = rs.get(&job.role).filter(|r| {
                    r.instantiable && r.kind == crate::config::roster::Kind::Specialist
                }) else {
                    self.abandon_specialist_launch(
                        board,
                        &build,
                        &job,
                        &anyhow::anyhow!("specialist removed or disabled"),
                    );
                    continue;
                };
                r.launch.clone()
            } else {
                self.config.resolve_role(&job.role)
            };
            // One target per dispatch decision, shared by the preview and the launch capture.
            let runner_target =
                RunnerTarget::build(&job.role, &build.id, job.spawn_override.as_ref());
            let runner_cfg = board
                .preview_effective_runner(&runner_target, &config_runner)?
                .runner;
            let turn_id = new_turn_id();
            let transcript_rel = turn_transcript_rel_path(&turn_id);
            let workdir = PathBuf::from(&target.instance.home);
            let binding = match &target.change {
                Some(c) => format!(
                    "Selected change `{}` (`{}`)\nCheckout: {}\nWorktree: {}\nBranch: {}\nTarget: {}",
                    c.name, c.id, c.checkout_path, c.worktree_path, c.branch, c.target_branch
                ),
                None => "No change selected. Read-only assignment.".to_owned(),
            };
            let mut facts = format!(
                "Job `{}` | Instance `{}` | Build `{}`\nLaunch home: {}\n{binding}",
                job.id,
                job.instance_id,
                build.id,
                workdir.display()
            );
            push_prompt_section(&mut facts, &crate::runner::evidence_prompt(board, &build));
            let identity = crate::board::read_identity(board.conn())?;
            let child = identity.as_ref().map(|id| {
                let repo = target.change.as_ref().and_then(|c| {
                    id.checkouts
                        .iter()
                        .find(|(_, r)| {
                            r.common_dir == Path::new(&c.repository_id)
                                && r.main_root == Path::new(&c.checkout_path)
                                && crate::git::common_dir(&workdir).ok().as_ref()
                                    == Some(&r.common_dir)
                        })
                        .map(|(n, _)| n.clone())
                });
                id.child(workdir.clone(), repo)
            });
            let resume_ctx = self.resume_context(&runner_cfg, &workdir);

            // A `resume` successor resumes the turn linked to its predecessor job; eligibility is
            // re-checked here and a failing pre-check falls back to a fresh turn.
            let mut resume_plan = None;
            let mut fallback_note = None;
            if job.retry_mode.as_deref() == Some("resume")
                && let Some(prev_job_id) = job.resume_of_job_id.as_deref()
            {
                let prev_turn = match board.get_specialist_job(prev_job_id)? {
                    Some(prev) => match prev.turn_id.as_deref() {
                        Some(tid) => board.get_turn_run(tid)?,
                        None => None,
                    },
                    None => None,
                };
                match prev_turn {
                    Some(turn) => {
                        match crate::resume::turn_resume_plan(board, turn, &resume_ctx, false)? {
                            Ok(plan) => resume_plan = Some(plan),
                            Err(reason) => {
                                fallback_note = Some(format!(
                                    "previous attempt {prev_job_id} was interrupted ({reason}); check `git status` before continuing"
                                ))
                            }
                        }
                    }
                    None => {
                        fallback_note = Some(format!(
                            "previous attempt {prev_job_id} was interrupted; check `git status` before continuing"
                        ))
                    }
                }
            }

            // Both prompts are composed before the launch tx; the tx re-validates the resume
            // candidate and picks one.
            let resume_variant = match &resume_plan {
                Some(plan) => {
                    let since = plan
                        .prev_delivery
                        .launch_hwm
                        .unwrap_or(last_msg_before)
                        .min(last_msg_before);
                    let instance = job.instance_id.clone();
                    let delta = crate::resume::read_specialist_delta(
                        board,
                        &instance,
                        &ch_id,
                        job.thread_id,
                        since,
                    )?;
                    let prompt = crate::resume::compose_continuation_prompt(
                        &crate::resume::ContinuationInput {
                            prev_turn_id: &plan.candidate.id,
                            cause: plan.candidate.outcome_cause.as_deref(),
                            elapsed_ms: plan.candidate.duration_ms,
                            ended_at: plan.candidate.ended_at.as_deref(),
                            new_turn_id: &turn_id,
                            updated_assignment: job
                                .assignment_updated
                                .then_some(job.prompt.as_str()),
                            deltas: &[delta],
                            cross_new: &[],
                            cross_already_delivered: &[],
                        },
                    );
                    Some((prompt, plan.mode.clone()))
                }
                None => None,
            };
            let instructions = match (|| {
                let layout;
                let source = if let Some(p) = profile {
                    crate::runner::LeadSource::Profile(p)
                } else {
                    layout = self.prompt_layout()?;
                    crate::runner::LeadSource::Checkout(&layout)
                };
                crate::runner::specialist_instructions(source, &job, &self.config)
            })() {
                Ok(text) => text,
                Err(err) => {
                    self.abandon_specialist_launch(board, &build, &job, &err);
                    continue;
                }
            };
            let mut fresh_prompt = crate::runner::specialist_prompt(
                &instructions,
                &build,
                &ch_id,
                &job,
                channel.as_ref().and_then(|c| c.pinned_summary.as_deref()),
                &recent,
            );
            if fallback_note.is_none()
                && let Some(prev_job_id) = job.resume_of_job_id.as_deref()
            {
                // Used only when the tx rejects the resume candidate.
                fallback_note = Some(format!(
                    "previous attempt {prev_job_id} was interrupted; check `git status` before continuing"
                ));
            }
            if let Some(note) = &fallback_note {
                fresh_prompt.push_str(&format!("\n\nNote: {note}.\n"));
            }
            fresh_prompt.push_str(&format!("\n{facts}\n"));
            let resume_variant = resume_variant.map(|(prompt, mode)| {
                (
                    format!(
                        "{prompt}\n{instructions}\n{facts}\nChannel: #{ch_id}\nAssignment: {}",
                        job.prompt
                    ),
                    mode,
                )
            });
            let fresh_mode = fresh_launch_mode(&runner_cfg);
            let mut delivery = PromptDelivery::new();
            delivery.launch_hwm = Some(last_msg_before);
            let lease_ttl = self.turn_lease_ttl_seconds()?;
            let fresh_session = fresh_mode.launch_session_id().map(str::to_string);
            let resume_choice = resume_variant
                .as_ref()
                .and_then(|(_, mode)| resume_choice_for(mode, &delivery, false));
            let spec = LaunchSpec {
                turn_id: &turn_id,
                actor: &actor,
                build_id: Some(&build.id),
                runner: &runner_cfg.runner,
                model: runner_cfg.model.as_deref(),
                transcript_path: &transcript_rel,
                supervisor_holder: self.holder.as_deref(),
                lease_holder: None,
                resumed_from_turn_id: None,
                runner_session_id: fresh_session.as_deref(),
                session_source: fresh_session.as_ref().map(|_| SessionSource::Preassigned),
                prompt_delivery: Some(&delivery),
                claimed_wake_ids: &[],
                specialist: Some(SpecialistLaunch {
                    job_id: &job.id,
                    write_lease: job
                        .write_access
                        .then_some((write_lease_key.as_str(), lease_ttl)),
                }),
                resume: resume_choice,
                capture: Some(RunnerCapture {
                    target: runner_target,
                    config_runner: &config_runner,
                    expected: &runner_cfg,
                    director_fallback: None,
                }),
                review_turns_interval: self.config.runtime.review_turns_interval,
            };
            // Worktree lock (forge.md §5.4, admission locking): a write specialist must also win
            // the build's `flock`, so it never launches while a finalizer Git child (possibly
            // orphaned by a dead or stopped executor) still runs in this worktree. Contention is
            // treated like `WriteLeaseBusy`: the job stays queued and is retried next tick. The
            // lock is held across the launch tx only; the running turn is then excluded by its
            // `worktree-write` Board lease. Unix only (no lock elsewhere: unchanged behaviour).
            // A single attempt (`ADMISSION_LOCK_GRACE`); a stale-lock escalation needs refusals
            // in two different ticks with no success in between (`LockRefusalStrikes`, T-76).
            #[cfg(unix)]
            let admission_locks = {
                use crate::worktree_lock::{WorktreeLock, describe_holder};
                let mut locks = Vec::new();
                if job.write_access {
                    let state = db_path.parent().context("missing Board state")?;
                    let physical = target
                        .resource
                        .as_deref()
                        .map(|key| WorktreeLock::physical_path(state, key));
                    let legacy = (self.profile.is_none() && build.change_count == 1)
                        .then(|| WorktreeLock::lock_path(&self.repo_root, &build.slug));
                    for path in physical.into_iter().chain(legacy) {
                        match WorktreeLock::try_acquire_path_within(&path, ADMISSION_LOCK_GRACE) {
                            Ok(Some(lock)) => locks.push(lock),
                            Ok(None) => {
                                let diag = WorktreeLock::read_diag_at(&path);
                                let who = describe_holder(diag.as_ref());
                                if self
                                    .lock_refusals_logged
                                    .insert(format!("{write_lease_key}|{who}"))
                                {
                                    self.log_sink.log(format!("[ab up] specialist `{actor}` ({}) waits: worktree lock for `{}` held by {who} ({write_lease_key})",job.id,build.slug));
                                }
                                if self.lock_strikes.refused(&write_lease_key) {
                                    crate::finalize::parent::escalate_lock(
                                        board,
                                        &build.slug,
                                        self.holder.as_deref(),
                                        diag,
                                    );
                                }
                                continue 'jobs;
                            }
                            Err(err) => {
                                self.log_sink.log(format!("[ab up] specialist `{actor}` ({}) waits: worktree lock for `{}` unavailable: {err:#}",job.id,build.slug));
                                continue 'jobs;
                            }
                        }
                    }
                    self.lock_strikes.acquired(&write_lease_key);
                    for lock in &locks {
                        lock.mark_in_process("specialist-launch");
                    }
                }
                locks
            };
            let attempt = match board.launch_turn_captured(&spec) {
                Ok(attempt) => attempt,
                Err(err) => {
                    // The launch tx rolled back (nothing written); fail the job visibly.
                    self.abandon_specialist_launch(board, &build, &job, &err);
                    continue;
                }
            };
            // Admission only: the launch tx committed or refused; release the lock now.
            #[cfg(unix)]
            drop(admission_locks);
            let turn_run = match attempt {
                Ok(l) => l.turn,
                Err(LaunchRefusal::Fenced) => {
                    self.log_sink
                        .log("[ab up] fenced: skipped specialist launch (supervisor lease lost)");
                    break;
                }
                Err(LaunchRefusal::Held(hold)) => {
                    self.log_sink.log(format!(
                        "[ab up] specialist `{actor}` ({}) waits: held orphaned turn {} ({})",
                        job.id, hold.turn_id, hold.reason
                    ));
                    continue;
                }
                Err(LaunchRefusal::BudgetExhausted) => {
                    self.pause_build_on_budget(
                        board,
                        &build.slug,
                        build.turns_budget,
                        build.turns_budget,
                    )?;
                    continue;
                }
                Err(LaunchRefusal::BuildFinished) => {
                    // Finalization committed between the preview and the launch tx: same
                    // handling as the finished-build branch above.
                    if job.retry_of_job_id.is_some() {
                        board.cancel_queued_job(&job.id, "build already finished")?;
                    } else {
                        board.finish_specialist_job(
                            &job.id,
                            false,
                            None,
                            None,
                            Some("build already finished"),
                        )?;
                    }
                    continue;
                }
                Err(_) => continue,
            };

            let (prompt, mode) = match resume_variant {
                Some((prompt, mode)) if turn_run.resumed_from_turn_id.is_some() => (prompt, mode),
                _ => (fresh_prompt, fresh_mode),
            };

            let req = TurnRequest {
                turn_id: turn_run.id.clone(),
                actor: actor.clone(),
                role: job.role.clone(),
                build_slug: Some(build.slug.clone()),
                build_branch: target.change.as_ref().map(|c| c.branch.clone()),
                target_branch: target.change.as_ref().map(|c| c.target_branch.clone()),
                workdir,
                repo_root: self.repo_root.clone(),
                prompt,
                runner: runner_cfg,
                timeout_seconds: self.config.runtime.turn_timeout_seconds,
                override_scope: turn_run.override_scope.clone(),
                process_registry: Some(Arc::clone(&self.process_registry)),
            };

            let (worker_guard, mut ctl, fenced) =
                self.begin_worker(&turn_run.id, WorkerKind::Specialist);
            ctl.mode = mode;
            ctl.child = child;
            if target.home.is_some() {
                ctl.pinned_db = Some(db_path.clone());
            }
            self.install_turn_hooks(&mut ctl, &db_path, &turn_run.id);
            let db_path_clone = db_path.clone();
            let job_id = job.id.clone();
            let holder = self.holder.clone();
            let log_sink = self.log_sink.clone();

            log_sink.log(format!("[ab up] spawning specialist `{actor}` ({job_id})"));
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
                let input = completion_input(&req.turn_id, res, holder, Some(resume_ctx), None);
                finish_turn(
                    ctl.cancel.requested().and_then(|r| r.deadline),
                    &db_path_clone,
                    &input,
                    &log_sink,
                    &format!("specialist `{job_id}`"),
                );
                drop(worker_guard);
            });

            launched += 1;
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
        let _ = board.post_message_with_options(
            "escalations",
            None,
            "system",
            &format!(
                "@director Build `{slug}` paused: {reason}. Run `ab build budget {slug} --add <n>` to resume."
            ),
            &[],crate::board::PostOptions{build_id:Some(&build.id),suppress_mentions:true,..Default::default()},
        );
        Ok(())
    }

    /// Settle a queued launch failure and notify its Lead in one transaction.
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
        if matches!(board.channel_for_build(&build.id), Ok(None)) {
            self.log_sink.log(format!(
                "[ab up] build `{}` has no build channel, skipping launch-failure notice for `{}`",
                build.slug, job.id
            ));
        }
        if let Err(e) = board.abandon_job(
            job,
            &format!("launch capture failed: {err:#}"),
            self.holder.as_deref(),
        ) {
            self.log_sink.log(format!(
                "failed to settle {} in {}: {e:#}",
                job.id, build.slug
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
        let res = match target.strip_prefix("lead:") {
            Some(slug) => self.release_lead_wakes(board, slug, wake_ids, lease_key, lease_holder),
            None => board
                .requeue_wakes_and_release_lease(wake_ids, lease_key, lease_holder)
                .map(|_| ()),
        };
        if let Err(e) = res {
            self.log_sink.log(format!(
                "[ab up] failed to requeue wakes / release `{lease_key}` for `{target}`: {e:#}"
            ));
        }
    }

    /// Lead back-out (R3-2): retires the claimed wakes when the build finished meanwhile (else
    /// requeues them) and releases the `turn:lead:<slug>` lease, in one transaction.
    fn release_lead_wakes(
        &self,
        board: &mut Board,
        slug: &str,
        wake_ids: &[i64],
        lease_key: &str,
        lease_holder: &str,
    ) -> Result<()> {
        let build_id = board
            .get_build_by_slug(slug)?
            .map(|b| b.id)
            .unwrap_or_else(|| slug.to_string());
        board.release_unlaunched_lead_wakes(wake_ids, &build_id, lease_key, lease_holder)?;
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

        let profile = self.profile.as_ref().map(|ctx| ctx.current());
        let config_runner = if let Some(p) = profile {
            let Some(role) = p
                .roster
                .get("lead")
                .filter(|r| r.kind == crate::config::roster::Kind::BuildLead && r.instantiable)
            else {
                return Ok(false);
            };
            role.launch.clone()
        } else {
            self.config.resolve_role("lead")
        };
        if crate::board::assignments::check_home(board.conn(), &target).is_err() {
            board.refresh_homes()?;
            return Ok(false);
        }
        let pinned = crate::board::assignments::Pin::read(board.conn(), &target)?.is_some();
        let workdir = PathBuf::from(
            board
                .instance(&target)?
                .context("missing lead instance")?
                .home,
        );
        let child = if let Some(ctx) = &self.profile {
            Some(ctx.identity.child(workdir.clone(), None))
        } else if pinned
            && build
                .worktree_path
                .as_ref()
                .and_then(|path| fs::canonicalize(path).ok())
                .as_ref()
                != Some(&workdir)
        {
            let identity = match &self.admission {
                Some(a) => a.identity.clone(),
                None => crate::context::Identity::read(db_path.parent().context("missing state")?)?
                    .context("missing managed Board identity")?,
            };
            Some(identity.child(workdir.clone(), None))
        } else {
            if pinned {
                let registered = crate::board::changes::registered(&workdir)?;
                anyhow::ensure!(
                    registered == crate::context::CheckoutBinding::new(&self.repo_root)?
                        && build.repository_id.as_deref() == registered.common_dir.to_str(),
                    "Lead worktree registration changed"
                );
            }
            None
        };
        if build.turns_used >= build.turns_budget {
            self.pause_build_on_budget(board, slug, build.turns_used, build.turns_budget)?;
            let claimed = board.claim_wakes_for_target(&target)?;
            let ids: Vec<i64> = claimed.iter().map(|w| w.id).collect();
            board.complete_wakes(&ids)?;
            return Ok(false);
        }

        // Resolve the build channel (ADR 028) before taking the lease or claiming wakes, so a
        // missing channel leaves nothing to roll back.
        let ch = board.build_channel(&build)?;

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

        // One `## Pending Timers` snapshot feeds both prompt variants. A read error is handled
        // like a compose error: the wakes and the lease go back.
        let pending_timers = match pending_prompt_timers(board, &target) {
            Ok(t) => t,
            Err(err) => {
                let _ = board.release_unlaunched_lead_wakes(
                    &wake_ids,
                    &build.id,
                    &lease_key,
                    &lease_holder,
                );
                return Err(err.context("failed to read pending timers for the Lead prompt"));
            }
        };

        let cursor = board.get_cursor(&target, &ch)?;
        let dm = DmTurnRead::load(board, &target)?;
        let cross_channel_msgs = board.cross_channel_wake_messages(
            &claimed,
            &target,
            &cross_excluding_dm(&[&ch], dm.as_ref()),
        )?;

        let runner_target = RunnerTarget::build("lead", &build.id, None);
        let runner_cfg = board
            .preview_effective_runner(&runner_target, &config_runner)?
            .runner;
        let resume_ctx = self.resume_context(&runner_cfg, &workdir);
        let resume_plan = crate::resume::coordinator_resume_plan(board, &target, &resume_ctx)?;
        let turn_id = new_turn_id();
        let transcript_rel = turn_transcript_rel_path(&turn_id);

        // Both prompts are composed before the launch tx; the tx re-validates the resume
        // candidate and picks one. A compose error changes no state.
        let fresh_read = crate::resume::read_channel(board, &target, &ch, cursor)?;
        let last_seen = fresh_read.through;
        let fresh_more = fresh_read.delta.more_unread;
        let unread = fresh_read.delta.messages;
        let channel = board.get_channel(&ch)?;
        let jobs = board.list_specialist_jobs(Some(&build.id), None)?;
        let mut evidence = crate::runner::evidence_prompt(board, &build);
        if profile.is_some() || build.change_count > 1 {
            for c in board.list_changes(&build.id)? {
                let (repo, forge) = if let Some(ctx) = &self.profile {
                    let (key, _) = ctx
                        .identity
                        .checkouts
                        .iter()
                        .find(|(_, v)| v.common_dir == std::path::Path::new(&c.repository_id))
                        .context("missing change checkout")?;
                    (key.as_str(), &ctx.current().repo(key)?.forge)
                } else {
                    ("default", &self.config.forge)
                };
                evidence.push_str(&format!(
                    "\n--change {} --repo {} | {} -> {} | {} | forge {} | merge_policy {}",
                    c.name,
                    repo,
                    c.branch,
                    c.target_branch,
                    c.landing_state,
                    forge.provider,
                    forge.merge_policy
                ));
            }
        }
        let completed = claimed
            .iter()
            .filter_map(|w| w.specialist_job_id.as_deref())
            .collect::<Vec<_>>();
        let completed = if completed.is_empty() {
            String::new()
        } else {
            format!("Completed specialist jobs: {}", completed.join(", "))
        };
        let forge_ctx = if profile.is_none() && build.change_count == 1 {
            crate::forge::prompt_context(&self.config)
        } else {
            None
        };
        let mut fresh_delivery = PromptDelivery::new();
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
        let fresh_composed = (|| {
            let layout;
            let source = if let Some(p) = profile {
                crate::runner::LeadSource::Profile(p)
            } else {
                layout = self.prompt_layout()?;
                crate::runner::LeadSource::Checkout(&layout)
            };
            compose_assigned_lead_prompt(
                source,
                &build,
                &ch,
                channel.as_ref().and_then(|c| c.pinned_summary.as_deref()),
                &unread,
                &cross_channel_msgs,
                &jobs,
                forge_ctx.as_ref(),
                &pending_timers,
                self.config
                    .roster
                    .as_ref()
                    .and_then(|_| self.config.roles.get("lead")),
            )
        })()
        .map(|mut p| {
            push_prompt_section(&mut p, &completed);
            push_prompt_section(&mut p, &evidence);
            push_prompt_section(&mut p, &format!("Lead home: {}", workdir.display()));
            push_prompt_section(
                &mut p,
                &crate::runner::custom_specialists_section(&self.config),
            );
            p.push_str(&more_unread_notice(&ch, last_seen, fresh_more));
            if let Some(section) = &dm_fresh_section {
                push_prompt_section(&mut p, section);
            }
            p
        });
        fresh_delivery.set_through(&ch, last_seen);
        fresh_delivery.add_cross(cross_channel_msgs.iter().map(|m| m.id));

        let resume_variant = match resume_plan {
            Ok(plan) => {
                let since = crate::resume::delta_since(cursor, &plan.prev_delivery, &ch);
                let read = crate::resume::read_channel(board, &target, &ch, since)?;
                let mut delivery = plan.prev_delivery.clone();
                delivery.set_through(&ch, read.through);
                let mut deltas = vec![read.delta];
                if let Some(dm) = &dm {
                    deltas.push(dm.resume_delta(
                        board,
                        &target,
                        &plan.prev_delivery,
                        &mut delivery,
                    )?);
                }
                let (already, new_cross): (Vec<_>, Vec<_>) = cross_channel_msgs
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
                push_prompt_section(
                    &mut prompt,
                    &crate::runner::custom_specialists_section(&self.config),
                );
                push_prompt_section(&mut prompt, &completed);
                push_prompt_section(&mut prompt, &evidence);
                push_prompt_section(&mut prompt, &format_pending_timers_section(&pending_timers));
                if let Some(dm) = &dm {
                    let section = match profile {
                        Some(p) => crate::runner::direct_messages::profile_section(
                            &dm.prompt_context(),
                            &p.state_dir,
                            false,
                        ),
                        None => dm.refresh_section(),
                    };
                    push_prompt_section(&mut prompt, &section);
                }
                Some((prompt, delivery, plan))
            }
            Err(_) => None,
        };
        let fresh_prompt = match fresh_composed {
            Ok(p) => p,
            Err(err) => {
                // A compose error changes no state: give the wakes and the lease back.
                let _ = board.release_unlaunched_lead_wakes(
                    &wake_ids,
                    &build.id,
                    &lease_key,
                    &lease_holder,
                );
                return Err(err);
            }
        };
        let fresh_mode = fresh_launch_mode(&runner_cfg);
        let fresh_session = fresh_mode.launch_session_id().map(str::to_string);
        let resume_choice = resume_variant
            .as_ref()
            .and_then(|(_, d, plan)| resume_choice_for(&plan.mode, d, true));
        let spec = LaunchSpec {
            turn_id: &turn_id,
            actor: &target,
            build_id: Some(&build.id),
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
            review_turns_interval: self.config.runtime.review_turns_interval,
        };
        let turn_run = match board.launch_turn_captured(&spec) {
            Ok(Ok(l)) => l.turn,
            Ok(Err(refusal)) => {
                if matches!(refusal, LaunchRefusal::BudgetExhausted) {
                    self.pause_build_on_budget(
                        board,
                        slug,
                        build.turns_budget,
                        build.turns_budget,
                    )?;
                    board.complete_wakes(&wake_ids)?;
                    board.release_lease(&lease_key, Some(&lease_holder))?;
                    return Ok(false);
                }
                let _ = board.release_unlaunched_lead_wakes(
                    &wake_ids,
                    &build.id,
                    &lease_key,
                    &lease_holder,
                );
                if !matches!(
                    refusal,
                    LaunchRefusal::StampMismatch { .. } | LaunchRefusal::BuildFinished
                ) {
                    self.log_sink
                        .log(format!("[ab up] `{target}` not launched: {refusal}"));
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

        let req = TurnRequest {
            turn_id: turn_run.id.clone(),
            actor: target.clone(),
            role: "lead".to_string(),
            build_slug: Some(build.slug.clone()),
            build_branch: build.branch.clone(),
            target_branch: build.target_branch.clone(),
            workdir,
            repo_root: self.repo_root.clone(),
            prompt,
            runner: runner_cfg,
            timeout_seconds: self.config.runtime.turn_timeout_seconds,
            override_scope: turn_run.override_scope.clone(),
            process_registry: Some(Arc::clone(&self.process_registry)),
        };

        let (worker_guard, mut ctl, fenced) =
            self.begin_worker(&turn_run.id, WorkerKind::Coordinator);
        ctl.mode = mode;
        ctl.child = child;
        if pinned {
            ctl.pinned_db = Some(db_path.into());
        }
        self.install_turn_hooks(&mut ctl, db_path, &turn_run.id);
        let db_path_clone = db_path.to_path_buf();
        let holder = self.holder.clone();
        let log_sink = self.log_sink.clone();

        log_sink.log(format!(
            "[ab up] waking `{target}` ({} coalesced wake(s))",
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
                &format!("`{target}` turn"),
            );
            drop(worker_guard);
        });

        Ok(true)
    }

    fn dispatch_reactive_director(
        &self,
        board: &mut Board,
        db_path: &Path,
        i: &crate::board::instances::Instance,
        settings: &crate::config::DirectorConfig,
    ) -> Result<bool> {
        let target = i.id.clone();
        let intake = board.is_intake(&target)?;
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

        // `## Health Check` section for both prompt variants when a health wake was claimed.
        let health_section = if claimed.iter().any(|w| w.reason == HEALTH_CHECK_REASON) {
            match health_check::build_health_check_snapshot(board, &self.config, &claimed) {
                Ok(snap) => Some(health_check::format_health_check_section(
                    &snap,
                    chrono::Utc::now(),
                )),
                Err(err) => {
                    let _ = board.requeue_unstamped_wakes(&wake_ids);
                    let _ = board.release_lease(&lease_key, Some(&lease_holder));
                    return Err(err.context("failed to build the Director health-check snapshot"));
                }
            }
        } else {
            None
        };

        // One `## Pending Timers` snapshot feeds both prompt variants.
        let pending_timers = match pending_prompt_timers(board, &target) {
            Ok(t) => t,
            Err(err) => {
                let _ = board.requeue_unstamped_wakes(&wake_ids);
                let _ = board.release_lease(&lease_key, Some(&lease_holder));
                return Err(err.context("failed to read pending timers for the Director prompt"));
            }
        };

        // One `## Display Timezone` snapshot feeds both prompt variants. Display-only: a read
        // error falls back to UTC rather than blocking the Director turn.
        let display_tz_section = crate::runner::format_display_timezone_section(
            &board
                .display_timezone()
                .unwrap_or_else(|_| crate::timezone::DisplayTimezone::unset()),
            chrono::Utc::now(),
        );

        // One `## Restart Ready` snapshot (ADR 021 §4) feeds both prompt variants. A read error
        // omits it rather than blocking the Director turn.
        let restart_section = if self.config.roster.is_none()
            || self
                .config
                .actor_has_capability(self.config.declared_role(i), "restart")
        {
            crate::runner::format_restart_section(
                board.supervisor_runtime().ok().flatten().as_ref(),
                board.restart_request().ok().flatten().as_ref(),
            )
        } else {
            None
        };

        let upgrades = intake
            .then(|| board.list_open_mechanical_upgrade_prs())
            .transpose()
            .ok()
            .flatten()
            .and_then(|rows| crate::runner::format_mechanical_upgrades(&rows));
        let restart_section = match (restart_section, upgrades) {
            (Some(r), Some(u)) => Some(format!("{r}\n\n{u}")),
            (r, u) => r.or(u),
        };

        // One `## Active Runner Overrides` snapshot (ADR 009 amendment 2026-12-21) feeds both
        // prompt variants. A read error omits it rather than blocking the Director turn.
        let overrides_section = (|| -> Result<Option<String>> {
            let hold = board
                .get_active_lease(&format!("{target}:fallback-hold"))?
                .map(|l| crate::runner_overrides::DirectorFallbackHold::from_lease(&l));
            let mut repo = board.list_runner_overrides(false)?;
            let mut builds = board.list_build_runner_overrides(None, false)?;
            if self.config.roster.is_some() {
                let peers = board.project_leads()?;
                repo.retain(|r| {
                    r.scope == i.id || !peers.iter().any(|p| self.config.stored_role(p) == r.scope)
                });
                for row in &mut repo {
                    if row.scope == i.id {
                        row.scope.clone_from(&i.address)
                    }
                }
                let owned: HashSet<_> = board
                    .list_builds(false)?
                    .into_iter()
                    .filter(|b| b.project_lead_instance_id == target)
                    .map(|b| b.id)
                    .collect();
                builds.retain(|r| owned.contains(&r.build_id));
            }
            Ok(crate::runner::project_runner_overrides_section(
                &repo,
                &builds,
                hold.as_ref(),
                chrono::Utc::now(),
                &i.address,
            ))
        })()
        .ok()
        .flatten();

        let config_runner = self.config.resolve_role(self.config.declared_role(i));
        let runner_cfg = board
            .preview_effective_runner(&RunnerTarget::repo(&i.role), &config_runner)?
            .runner;
        let resume_ctx = self.resume_context(&runner_cfg, Path::new(&i.home));
        let resume_plan = crate::resume::coordinator_resume_plan(board, &target, &resume_ctx)?.ok();
        let turn_id = new_turn_id();
        let transcript_rel = turn_transcript_rel_path(&turn_id);
        let dm = DmTurnRead::load(board, &target)?;
        // Both prompts are composed before the launch tx; the tx re-validates the resume
        // candidate and picks one.
        let mut unread_blocks = Vec::new();
        let mut fresh_delivery = PromptDelivery::new();
        let mut fresh_notices = String::new();
        let mut deltas = Vec::new();
        let mut resume_delivery = resume_plan.as_ref().map(|p| p.prev_delivery.clone());
        let channels = board.responder_channels(&self.config, &target)?;
        for &ch in REPO_CHANNELS
            .iter()
            .chain(channels.iter().filter(|c| !REPO_CHANNELS.contains(c)))
        {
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
        let dm_fresh_section = dm
            .as_ref()
            .map(|dm| dm.fresh_section(&mut fresh_delivery, &self.repo_root));
        if let (Some(dm), Some(plan), Some(delivery)) =
            (&dm, &resume_plan, resume_delivery.as_mut())
        {
            deltas.push(dm.resume_delta(board, &target, &plan.prev_delivery, delivery)?);
        }

        let mut cross_channel_msgs = board.cross_channel_wake_messages(
            &claimed,
            &target,
            &cross_excluding_dm(
                if self.config.roster.is_some() {
                    &[]
                } else {
                    REPO_CHANNELS
                },
                dm.as_ref(),
            ),
        )?;
        cross_channel_msgs.retain(|m| {
            !unread_blocks
                .iter()
                .any(|(_, page)| page.iter().any(|p| p.id == m.id))
        });
        let resume_variant = match (resume_plan, resume_delivery) {
            (Some(plan), Some(mut delivery)) => {
                let (already, new_cross): (Vec<_>, Vec<_>) = cross_channel_msgs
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
                if let Some(section) = &health_section {
                    push_prompt_section(&mut prompt, section);
                }
                push_prompt_section(&mut prompt, &format_pending_timers_section(&pending_timers));
                push_prompt_section(&mut prompt, &display_tz_section);
                if let Some(section) = &restart_section {
                    push_prompt_section(&mut prompt, section);
                }
                if let Some(section) = &overrides_section {
                    push_prompt_section(&mut prompt, section);
                }
                push_prompt_section(
                    &mut prompt,
                    &crate::runner::custom_channels_and_roles_section(&self.config),
                );
                if let Some(dm) = &dm {
                    push_prompt_section(&mut prompt, &dm.refresh_section());
                }
                Some((prompt, delivery, plan))
            }
            _ => None,
        };
        let fresh_composed = (|| {
            let mut builds = board.list_builds(false)?;
            let active_ticket_ids: HashSet<&str> = builds
                .iter()
                .filter_map(|b| b.ticket_id.as_deref())
                .collect();
            let intake = self
                .config
                .tickets
                .project_lead
                .as_deref()
                .map_or(intake, |lead| self.config.stored_role(lead) == target);
            let ready_tickets: Vec<_> = board
                .list_tickets(Some("ready"))?
                .into_iter()
                .filter(|t| intake && !active_ticket_ids.contains(t.id.as_str()))
                .collect();
            builds.retain(|b| b.project_lead_instance_id == target);
            let mut briefings = Vec::new();
            if intake
                && let Some(pin) = board.get_channel("general")?.and_then(|c| c.pinned_summary)
            {
                briefings.push(pin)
            }
            for ch in &channels {
                if !REPO_CHANNELS.contains(ch)
                    && let Some(pin) = board.get_channel(ch)?.and_then(|c| c.pinned_summary)
                {
                    briefings.push(format!("#{ch}\n{pin}"))
                }
            }
            let forge_ctx = crate::forge::prompt_context(&self.config);
            let mut prompt = compose_project_prompt(
                &self.prompt_layout()?,
                &builds,
                &ready_tickets,
                (!briefings.is_empty())
                    .then(|| briefings.join("\n"))
                    .as_deref(),
                &unread_blocks,
                &cross_channel_msgs,
                health_section.as_deref(),
                forge_ctx.as_ref(),
                &pending_timers,
                Some(&display_tz_section),
                self.config
                    .custom_role(self.config.declared_role(i))
                    .map(|r| (self.config.declared_role(i), r)),
            )?;
            if let Some(section) = &restart_section {
                push_prompt_section(&mut prompt, section);
            }
            if let Some(section) = &overrides_section {
                push_prompt_section(&mut prompt, section);
            }
            push_prompt_section(
                &mut prompt,
                &crate::runner::custom_channels_and_roles_section(&self.config),
            );
            prompt.push_str(&fresh_notices);
            if let Some(section) = &dm_fresh_section {
                push_prompt_section(&mut prompt, section);
            }
            Ok::<_, anyhow::Error>(prompt)
        })();
        fresh_delivery.add_cross(cross_channel_msgs.iter().map(|m| m.id));
        let fresh_prompt = match fresh_composed {
            Ok(p) => p,
            Err(err) => {
                let _ = board.requeue_unstamped_wakes(&wake_ids);
                let _ = board.release_lease(&lease_key, Some(&lease_holder));
                return Err(err);
            }
        };
        let fresh_mode = fresh_launch_mode(&runner_cfg);
        let fresh_session = fresh_mode.launch_session_id().map(str::to_string);
        let resume_choice = resume_variant
            .as_ref()
            .and_then(|(_, d, plan)| resume_choice_for(&plan.mode, d, true));
        // [D6] In-flight turns keep the fallback/cooldown they launched with. The same snapshot
        // is persisted with the launch capture (T-58) so recovery cannot disagree with the
        // worker under a hot reload.
        let fallback = settings.fallback.clone();
        let cooldown_seconds = settings.fallback_cooldown_seconds;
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
                target: RunnerTarget::repo(&i.role),
                config_runner: &config_runner,
                expected: &runner_cfg,
                director_fallback: Some(DirectorFallbackSnapshot {
                    fallback: fallback.as_ref(),
                    cooldown_seconds,
                }),
            }),
            review_turns_interval: 0,
        };
        let (turn_run, effective) = match board.launch_turn_captured(&spec) {
            Ok(Ok(l)) => {
                let effective = l
                    .effective
                    .expect("a captured launch returns its effective runner");
                (l.turn, effective)
            }
            Ok(Err(refusal)) => {
                let _ = board.requeue_unstamped_wakes(&wake_ids);
                let _ = board.release_lease(&lease_key, Some(&lease_holder));
                if !matches!(refusal, LaunchRefusal::StampMismatch { .. }) {
                    self.log_sink.log(format!(
                        "[ab up] reactive `{target}` not launched: {refusal}"
                    ));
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
            Some((prompt, _, plan)) if turn_run.resumed_from_turn_id.is_some() => {
                (prompt, plan.mode)
            }
            _ => (fresh_prompt, fresh_mode),
        };

        let req = TurnRequest {
            turn_id: turn_run.id.clone(),
            actor: target.clone(),
            role: i.role.clone(),
            build_slug: None,
            build_branch: None,
            target_branch: None,
            workdir: i.home.clone().into(),
            repo_root: self.repo_root.clone(),
            prompt,
            runner: runner_cfg,
            // [D4] The liveness deadline applies to EVERY reactive headless Director turn.
            timeout_seconds: self
                .config
                .runtime
                .turn_timeout_seconds
                .min(settings.fallback_after_seconds),
            override_scope: turn_run.override_scope.clone(),
            process_registry: Some(Arc::clone(&self.process_registry)),
        };

        let (worker_guard, mut ctl, fenced) =
            self.begin_worker(&turn_run.id, WorkerKind::Coordinator);
        ctl.mode = mode;
        self.install_turn_hooks(&mut ctl, db_path, &turn_run.id);
        let db_path_clone = db_path.to_path_buf();
        let holder = self.holder.clone();
        let log_sink = self.log_sink.clone();

        log_sink.log(format!(
            "[ab up] waking reactive `{target}` ({} coalesced wake(s)) on `{}`{}",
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
            let failure = coordinator_failure(&res, timeout_seconds, &repo_root, &transcript_rel)
                .map(|f| {
                    // [D6] A failed fallback attempt reports the primary failure too.
                    let primary_snippet = effective.is_director_fallback().then(|| {
                        Board::open_and_init(&db_path_clone)
                            .map(|b| primary_failure_snippet(&b, &repo_root, &effective))
                            .unwrap_or_default()
                    });
                    CoordinatorFailure {
                        status: f.status,
                        snippet: f.snippet,
                        director: Some(DirectorFailureContext {
                            launch: effective,
                            fallback,
                            cooldown_seconds,
                            primary_snippet,
                        }),
                    }
                });
            let input = completion_input(&req.turn_id, res, holder, Some(resume_ctx), failure);
            finish_turn(
                ctl.cancel.requested().and_then(|r| r.deadline),
                &db_path_clone,
                &input,
                &log_sink,
                "reactive `director` turn",
            );
            drop(worker_guard);
        });

        Ok(true)
    }
}

/// Builds the completion input from a runner result. Runner errors become `failed`, except a
/// launch the closing process registry refused (typed [`TurnInterruptedByShutdown`]
/// attribution, T-29), which is `interrupted` by `shutdown`: its wakes requeue (or its job gets a
/// resume successor) with no escalation or failover.
///
/// [`TurnInterruptedByShutdown`]: crate::runner::TurnInterruptedByShutdown
fn completion_input(
    turn_id: &str,
    res: Result<TurnOutput>,
    supervisor_holder: Option<String>,
    resume_ctx: Option<ResumeContext>,
    coordinator_failure: Option<CoordinatorFailure>,
) -> CompletionInput {
    match res {
        Ok(out) => CompletionInput {
            turn_id: turn_id.to_string(),
            classified: out.classified,
            duration_ms: out.duration_ms,
            transcript_path: Some(out.transcript_rel_path),
            usage: Some(out.usage),
            tail_excerpt: out.tail_excerpt,
            primary_tail_excerpt: String::new(),
            error: None,
            supervisor_holder,
            resume_ctx,
            note: None,
            coordinator_failure,
        },
        Err(err) => CompletionInput {
            turn_id: turn_id.to_string(),
            classified: if err.is::<crate::runner::HomeUnavailable>() {
                Classified::new(
                    TurnOutcome::Interrupted,
                    Some(OutcomeCause::HomeUnavailable),
                    None,
                )
            } else if is_shutdown_interruption(&err) {
                Classified::new(
                    TurnOutcome::Interrupted,
                    Some(OutcomeCause::Shutdown),
                    Some(-1),
                )
            } else {
                Classified::new(TurnOutcome::Failed, None, Some(-1))
            },
            duration_ms: 0,
            transcript_path: None,
            usage: None,
            tail_excerpt: String::new(),
            primary_tail_excerpt: String::new(),
            error: Some(format!("{err:#}")),
            supervisor_holder,
            resume_ctx,
            note: None,
            coordinator_failure,
        },
    }
}

/// Runs the shared idempotent completion transaction for a finished worker turn. During a
/// drain, `deadline` bounds the tx: `busy_timeout = remaining`, and a passed deadline skips
/// completion (the turn stays unfinalized for the next startup to reconcile).
fn finish_turn(
    deadline: Option<Instant>,
    db_path: &Path,
    input: &CompletionInput,
    log_sink: &SupervisorLogSink,
    what: &str,
) {
    let res = match deadline.map(|at| Deadline { at }.remaining()) {
        Some(Err(_)) => {
            log_sink.log(format!(
                "[ab up] drain deadline passed: left {what} (turn `{}`) for startup reconciliation",
                input.turn_id
            ));
            return;
        }
        Some(Ok(left)) => Board::open_and_init(db_path).and_then(|mut b| {
            b.conn().busy_timeout(left)?;
            b.complete_turn(input)
        }),
        None => Board::open_and_init(db_path).and_then(|mut b| b.complete_turn(input)),
    };
    match res {
        Ok(CompletionResult::Completed(_)) | Ok(CompletionResult::AlreadyFinalized) => {}
        Ok(CompletionResult::Fenced) => log_sink.log(format!(
            "[ab up] fenced: skipped completion of {what} (supervisor lease lost)"
        )),
        Err(err) => log_sink.log(format!(
            "[ab up] failed to complete {what} (turn `{}`): {err:#}",
            input.turn_id
        )),
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        // Signal every background thread first so their adapter teardowns run concurrently.
        self.request_background_stops();
        if let Some(w) = self.upgrades.take() {
            w.join();
        }
        self.stop_ticket_watch();
        self.stop_forge_watch();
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

pub(crate) fn is_watch_stopped(stop_signal: &(Mutex<bool>, Condvar)) -> bool {
    stop_signal.0.lock().map(|g| *g).unwrap_or(true)
}

pub(crate) fn wait_watch_interruptible(
    stop_signal: &(Mutex<bool>, Condvar),
    duration: Duration,
) -> bool {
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

pub(crate) fn wait_until_watch_stopped(stop_signal: &(Mutex<bool>, Condvar)) {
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

struct TicketWatchParams {
    fenced: Arc<AtomicBool>,
    db_path: PathBuf,
    profile: bool,
    repo_root: PathBuf,
    config: Config,
    log_sink: SupervisorLogSink,
    stop_signal: Arc<(Mutex<bool>, Condvar)>,
    /// Passed to the adapter handshake so a stop interrupts a hung `initialize` / `watch.start`.
    stop_flag: Arc<AtomicBool>,
    backoff_bounds: (Duration, Duration),
    backoff_reset_after: Duration,
    startup_failures: Arc<AtomicUsize>,
}

fn run_ticket_watch_loop(params: TicketWatchParams) {
    let TicketWatchParams {
        fenced,
        db_path,
        profile,
        repo_root,
        config,
        log_sink,
        stop_signal,
        stop_flag,
        backoff_bounds,
        backoff_reset_after,
        startup_failures,
    } = params;
    let (min_backoff, max_backoff) = backoff_bounds;
    let max_backoff = max_backoff.max(min_backoff);
    let mut backoff = min_backoff;
    let mut last_startup_error: Option<String> = None;
    let stopped = || fenced.load(Ordering::SeqCst) || stop_flag.load(Ordering::SeqCst);
    let open = || -> Result<Board> {
        anyhow::ensure!(!stopped(), LeaseLost);
        // Startup/tick already initialized the schema. Veto commits even if
        // ownership changed while waiting for SQLite or applying a snapshot.
        let mut b = Board::open(&db_path)?;
        let fence = fenced.clone();
        let stop = stop_flag.clone();
        b.conn().commit_hook(Some(move || {
            fence.load(Ordering::SeqCst) || stop.load(Ordering::SeqCst)
        }));
        anyhow::ensure!(!stopped(), LeaseLost);
        b.bind_tracker(&config.tickets, profile)?;
        Ok(b)
    };
    while !stopped() {
        let stderr_sink = log_sink.clone();
        let stderr_cb: Arc<dyn Fn(String) + Send + Sync> = Arc::new(move |line: String| {
            stderr_sink.log(format!("[ab up] [ticket-adapter stderr] {line}"));
        });

        let handle = match TicketAdapterWatchHandle::start_with_stop(
            &repo_root,
            &config,
            DEFAULT_RPC_TIMEOUT,
            Some(stderr_cb),
            Some(&stop_flag),
        ) {
            Ok(h) => h,
            Err(err) => {
                // A stop during the handshake is not a startup failure.
                if err.downcast_ref::<SessionStopped>().is_some() || stopped() {
                    break;
                }
                if let Some(unsup) = err.downcast_ref::<WatchUnsupportedError>() {
                    log_sink.log(format!(
                        "[ab up] warning: {unsup}; live push-sync disabled for this adapter (CLI commands remain active)"
                    ));
                    wait_until_watch_stopped(&stop_signal);
                    break;
                }
                // Count every real startup failure, before deduplication below.
                startup_failures.fetch_add(1, Ordering::SeqCst);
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

        if stopped() {
            handle.stop();
            return;
        }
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
        // The session's effective config (`ready_assignee = "me"` resolved from `initialize`,
        // tickets.md §3.1): every `#intake` eligibility evaluation below uses it, never the raw
        // `[tickets]` config. `config.tickets.source` is still used for wire conversion.
        let tickets_cfg = handle.effective_tickets().clone();
        if config.tickets.ready_assignee.as_deref() == Some(READY_ASSIGNEE_ME)
            && let Some(login) = &tickets_cfg.ready_assignee
        {
            log_sink.log(format!(
                "[ab up] [tickets:{adapter_name}] ready_assignee \"me\" resolved to {login}"
            ));
        }

        let mut seen_diagnostics = BoundedDedupSet::new(WATCH_DIAGNOSTIC_DEDUP_CAP);
        let connected_at = Instant::now();
        // Reuse a single Board connection for the lifetime of this watch session (NB8),
        // reopening only if an unexpected SQLite error occurs.
        let mut board_opt: Option<Board> = match open() {
            Ok(b) => Some(b),
            Err(err) => {
                log_sink.log(format!(
                    "[ab up] [tickets:{adapter_name}] failed to open board.db: {err:#}"
                ));
                None
            }
        };

        loop {
            if stopped() {
                handle.stop();
                return;
            }
            let item = handle.events().recv_timeout(Duration::from_millis(100));
            if stopped() {
                handle.stop();
                return;
            }
            match item {
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    handle.stop();
                    if stopped() {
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
                    if stopped() {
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
                            match open() {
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
                        if stopped() {
                            handle.stop();
                            return;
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
                                    &tickets_cfg,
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
                                            &tickets_cfg,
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

/// Facts about an unsuccessful coordinator turn (any non-success: launch error, non-zero exit,
/// timeout) for the ADR 009 lead escalation / Director fallback.
struct TurnFailureInfo {
    status: String,
    snippet: String,
}

/// Classifies nothing: returns `None` only for `exit 0` without timeout; every other outcome is a
/// failure with a status line and a bounded (<= 4 KiB) snippet.
fn coordinator_failure(
    res: &Result<TurnOutput>,
    timeout_seconds: u64,
    repo_root: &Path,
    transcript_rel: &str,
) -> Option<TurnFailureInfo> {
    failure_in(
        res,
        timeout_seconds,
        &artifacts_dir(repo_root),
        transcript_rel,
    )
}
fn failure_in(
    res: &Result<TurnOutput>,
    timeout_seconds: u64,
    artifacts: &Path,
    transcript_rel: &str,
) -> Option<TurnFailureInfo> {
    let tail_of = |rel: &str| transcript_failure_tail(&artifacts.join(rel), FAILURE_TAIL_MAX_BYTES);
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
    let tail = primary_failure_tail(board, repo_root, sel);
    if tail.trim().is_empty() {
        failure_snippet(Some(&sel.reason), "")
    } else {
        failure_snippet(None, &tail)
    }
}

/// Transcript tail of the primary Director turn a fallback override failed over from (its
/// `source_turn_id`); empty when that turn or its transcript is gone. Shared by the live worker
/// and recovery (T-58).
pub(crate) fn primary_failure_tail(
    board: &Board,
    repo_root: &Path,
    sel: &RunnerOverride,
) -> String {
    sel.source_turn_id
        .as_deref()
        .and_then(|id| board.get_turn_run(id).ok().flatten())
        .and_then(|t| t.transcript_path)
        .map(|rel| {
            transcript_failure_tail(&artifacts_dir(repo_root).join(rel), FAILURE_TAIL_MAX_BYTES)
        })
        .unwrap_or_default()
}

/// Pending, Scheduled timers targeting `target`, for the `## Pending Timers` prompt section.
/// Fallback-hold cooldown timers are left out: the hold is reported by `ab status`, and
/// `ab runner clear director` (not `ab timer cancel`) lifts it.
pub(crate) fn pending_prompt_timers(board: &Board, target: &str) -> Result<Vec<Timer>> {
    Ok(board
        .list_timer_entries(Some("pending"), Some(target))?
        .into_iter()
        .filter(|e| e.kind == TimerKind::Scheduled)
        .map(|e| e.timer)
        .collect())
}

/// A DM peer's DM read for one turn (ADR 025 §5): the DM channel, the peer's cursor on it and
/// the bounded fresh read. DM messages are delivered only through the `## Direct Messages`
/// section (fresh) or a `### #dm-…` delta (resumed), never as unread or cross-channel messages.
struct DmTurnRead {
    channel: crate::board::Channel,
    cursor: i64,
    fresh: crate::resume::ChannelRead,
}

impl DmTurnRead {
    /// `None` until the user has opened a DM with `target`.
    fn load(board: &Board, target: &str) -> Result<Option<Self>> {
        let Some(channel) = board.dm_channel_for_peer(target)? else {
            return Ok(None);
        };
        let cursor = board.get_cursor(target, &channel.id)?;
        let fresh = crate::resume::read_channel(board, target, &channel.id, cursor)?;
        Ok(Some(Self {
            channel,
            cursor,
            fresh,
        }))
    }

    fn id(&self) -> &str {
        &self.channel.id
    }

    fn prompt_context(&self) -> crate::runner::DmPromptContext<'_> {
        crate::runner::DmPromptContext {
            channel_id: &self.channel.id,
            pinned_summary: self.channel.pinned_summary.as_deref(),
            unread: &self.fresh.delta.messages,
            through: self.fresh.through,
            more_unread: self.fresh.delta.more_unread,
        }
    }

    /// Records the fresh read in `delivery` and returns the fresh-prompt section.
    fn fresh_section(&self, delivery: &mut PromptDelivery, repo_root: &Path) -> String {
        delivery.set_through(self.id(), self.fresh.through);
        crate::runner::format_direct_messages_section(&self.prompt_context(), repo_root)
    }

    /// Reads the DM delta a resumed turn has not seen yet and records it in `delivery`.
    fn resume_delta(
        &self,
        board: &Board,
        target: &str,
        prev: &PromptDelivery,
        delivery: &mut PromptDelivery,
    ) -> Result<crate::resume::ChannelDelta> {
        let since = crate::resume::delta_since(self.cursor, prev, self.id());
        let read = crate::resume::read_channel(board, target, self.id(), since)?;
        delivery.set_through(self.id(), read.through);
        Ok(read.delta)
    }

    /// The continuation-prompt section (guidance and pinned summary, no messages).
    fn refresh_section(&self) -> String {
        crate::runner::direct_messages_refresh_section(&self.prompt_context())
    }
}

/// `covered` plus the peer's DM, for `cross_channel_wake_messages` exclusion only.
fn cross_excluding_dm<'a>(covered: &[&'a str], dm: Option<&'a DmTurnRead>) -> Vec<&'a str> {
    let mut out = covered.to_vec();
    if let Some(dm) = dm {
        out.push(dm.id());
    }
    out
}

/// Appends a prompt `section` (no-op when empty) to a continuation prompt on its own lines.
fn push_prompt_section(prompt: &mut String, section: &str) {
    let section = section.trim();
    if section.is_empty() {
        return;
    }
    prompt.push('\n');
    prompt.push_str(section);
    prompt.push('\n');
}

#[cfg(test)]
mod assignment_tests;
#[cfg(test)]
mod restart_tests;

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::config::{CONFIG_FILE, LayoutKind, local_config_path};

    #[test]
    fn pending_prompt_timers_keeps_own_scheduled_pending_and_drops_fallback_hold() {
        let dir = TempDir::new().unwrap();
        let mut board = Board::open_and_init(&dir.path().join("board.db")).unwrap();
        // A pending GaveUp-shaped hold: cooldown timer + active `timer:<id>` lease.
        let hold = board
            .set_timer(
                "director",
                "general",
                crate::board::failover::DIRECTOR_COOLDOWN_TIMER_NOTE,
                3600,
            )
            .unwrap();
        board
            .conn()
            .execute(
                "INSERT INTO leases (resource, holder, expires_at, acquired_at)
                 VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![
                    crate::runner_overrides::DIRECTOR_FALLBACK_HOLD_LEASE,
                    format!("timer:{}", hold.id),
                    hold.fire_at,
                    hold.created_at
                ],
            )
            .unwrap();
        assert!(board.director_fallback_hold().unwrap().is_some());
        let later = board
            .set_timer("director", "escalations", "later", 1200)
            .unwrap();
        let sooner = board
            .set_timer("director", "escalations", "sooner", 600)
            .unwrap();
        let cancelled = board.set_timer("director", "general", "gone", 600).unwrap();
        board.cancel_timer(&cancelled.id).unwrap();
        board
            .create_build("x", None, "main", "ab/x", "/tmp/x", None, 10)
            .unwrap();
        let lead = board.set_timer("lead:x", "general", "lead's", 600).unwrap();

        let ids = |ts: Vec<Timer>| ts.into_iter().map(|t| t.id).collect::<Vec<_>>();
        assert_eq!(
            ids(pending_prompt_timers(&board, "director").unwrap()),
            [sooner.id.clone(), later.id.clone()]
        );
        assert_eq!(
            ids(pending_prompt_timers(&board, "lead:x").unwrap()),
            [lead.id]
        );
        assert!(pending_prompt_timers(&board, "lead:y").unwrap().is_empty());

        // The Director prompt built from the helper's output omits the hold timer.
        let section =
            format_pending_timers_section(&pending_prompt_timers(&board, "director").unwrap());
        assert!(
            section.contains(&sooner.id) && section.contains(&later.id),
            "{section}"
        );
        assert!(!section.contains(&hold.id), "{section}");
    }

    /// ADR 028 (B2): a Lead dispatch for a build whose channel row is gone fails before the
    /// turn lease is taken or any wake is claimed, so nothing needs rolling back.
    #[test]
    fn dispatch_reactive_lead_without_a_build_channel_holds_nothing() {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("board.db");
        let mut board = Board::open_and_init(&db).unwrap();
        let build = board
            .create_build("nochan", None, "main", "ab/nochan", "/tmp/wt", None, 10)
            .unwrap();
        board
            .conn()
            .execute("DELETE FROM channels WHERE id = 'nochan'", [])
            .unwrap();
        board
            .enqueue_wake("lead:nochan", "timer", None, None)
            .unwrap();
        let sup = Supervisor::new(dir.path().to_path_buf(), Config::default());
        let err = sup
            .dispatch_reactive_lead(&mut board, &db, &build.slug)
            .unwrap_err();
        assert!(err.to_string().contains("has no build channel"), "{err:#}");
        assert!(
            board
                .get_active_lease("turn:lead:nochan")
                .unwrap()
                .is_none()
        );
        let pending = board.list_pending_wakes(Some("lead:nochan")).unwrap();
        assert_eq!(pending.len(), 1, "the wake stays pending");
    }

    /// ADR 028 (B2): an abandoned specialist launch on a build with no channel row skips the
    /// notice but still wakes the Lead with `specialist_done`.
    #[test]
    fn abandon_specialist_launch_without_a_build_channel_still_wakes_the_lead() {
        let dir = TempDir::new().unwrap();
        let mut board = Board::open_and_init(&dir.path().join("board.db")).unwrap();
        let build = board
            .create_build("lost", None, "main", "ab/lost", "/tmp/wt", None, 10)
            .unwrap();
        let job = board
            .enqueue_specialist_job(&build.id, "coder", None, "work", true, false)
            .unwrap();
        board
            .conn()
            .execute("DELETE FROM channels WHERE id = 'lost'", [])
            .unwrap();
        let (sup, logs) = buffered_supervisor(dir.path(), Config::default());
        sup.abandon_specialist_launch(&mut board, &build, &job, &anyhow::anyhow!("boom"));
        let wakes = board.list_pending_wakes(Some("lead:lost")).unwrap();
        assert_eq!(wakes.len(), 1);
        assert_eq!(wakes[0].reason, "specialist_done");
        assert_eq!(wakes[0].channel_id, None);
        assert_eq!(wakes[0].message_id, None);
        let mut cursor = 0;
        assert!(
            new_log_lines(&logs, &mut cursor)
                .iter()
                .any(|l| l.contains("has no build channel, skipping launch-failure notice")),
        );
    }

    #[test]
    fn push_prompt_section_appends_trimmed_or_nothing() {
        let mut p = "base".to_string();
        push_prompt_section(&mut p, "");
        assert_eq!(p, "base");
        push_prompt_section(&mut p, "\n\n## X\nbody");
        assert_eq!(p, "base\n## X\nbody\n");
    }

    #[test]
    fn admission_lock_grace_is_zero() {
        // Structural: admission never sleeps on the worktree lock.
        assert_eq!(ADMISSION_LOCK_GRACE, Duration::ZERO);
    }

    #[test]
    fn lock_strikes_same_tick_repeats_never_escalate() {
        let mut s = LockRefusalStrikes::default();
        s.begin_tick(["b1", "b1"]);
        assert!(!s.refused("b1"));
        assert!(!s.refused("b1"));
        s.begin_tick(["b1", "b1"]);
        assert!(s.refused("b1"));
        assert!(s.refused("b1"));
    }

    #[test]
    fn lock_strikes_success_resets_the_streak() {
        let mut s = LockRefusalStrikes::default();
        s.begin_tick(["b1"]);
        assert!(!s.refused("b1"));
        s.acquired("b1");
        s.begin_tick(["b1"]);
        assert!(!s.refused("b1"));
        s.begin_tick(["b1"]);
        assert!(s.refused("b1"));
    }

    #[test]
    fn lock_strikes_success_then_refusal_in_one_tick_starts_a_new_streak() {
        let mut s = LockRefusalStrikes::default();
        s.begin_tick(["b1"]);
        assert!(!s.refused("b1"));
        s.begin_tick(["b1", "b1"]);
        s.acquired("b1");
        assert!(!s.refused("b1"));
        s.begin_tick(["b1"]);
        assert!(s.refused("b1"));
    }

    #[test]
    fn lock_strikes_prune_builds_without_a_queued_writer() {
        let mut s = LockRefusalStrikes::default();
        s.begin_tick(["b1"]);
        assert!(!s.refused("b1"));
        s.begin_tick(["b2"]);
        s.begin_tick(["b1"]);
        assert!(
            !s.refused("b1"),
            "a pruned streak must not pre-authorize escalation"
        );
        s.begin_tick(["b1"]);
        assert!(s.refused("b1"));
    }

    #[test]
    fn lock_strikes_builds_are_independent() {
        let mut s = LockRefusalStrikes::default();
        s.begin_tick(["b1", "b2"]);
        assert!(!s.refused("b1"));
        s.begin_tick(["b1", "b2"]);
        assert!(!s.refused("b2"));
        assert!(s.refused("b1"));
        s.acquired("b1");
        s.begin_tick(["b1", "b2"]);
        assert!(s.refused("b2"));
        assert!(!s.refused("b1"));
    }

    #[test]
    fn profile_reload_publishes_only_after_board_writes() -> Result<()> {
        let tmp = TempDir::new()?;
        let path = tmp.path().join("profile.toml");
        let original = r#"profile_version=1
state_dir="state"
[runtime]
max_concurrent_turns=2
[inline]
role_version=1
[inline.roles.helper]
kind="reactive"
home="admin"
prompt="Help."
[inline.channels.feedback]
description="before"
[inline.hooks.check]
command="true"
events=["message.general"]
"#;
        std::fs::create_dir(tmp.path().join("admin"))?;
        std::fs::write(&path, original)?;
        let mut ctx = crate::context::RuntimeContext::profile(&path)?;
        let admission = ctx.admit(&[])?;
        let board = ctx.open_existing()?;
        let fingerprint = ctx.fingerprint.clone();
        let mut sup = Supervisor::for_profile(ctx, admission);
        sup.startup()?;
        board
            .conn()
            .execute("DELETE FROM channels WHERE id='feedback'", [])?;
        let child_home = sup.hooks.children["check"].home.clone();
        std::fs::write(
            &path,
            original
                .replace("turns=2", "turns=1")
                .replace("before", "after")
                .replace("command=\"true\"", "command=\"echo check\""),
        )?;
        for table in ["instances", "channels"] {
            let op = if table == "instances" {
                "UPDATE"
            } else {
                "INSERT"
            };
            board.conn().execute_batch(&format!(
                "CREATE TRIGGER reject BEFORE {op} ON {table}
                BEGIN SELECT RAISE(ABORT,'blocked write'); END;"
            ))?;
            let err = sup.tick_once().unwrap_err();
            assert!(format!("{err:#}").contains("blocked write"), "{err:#}");
            let ctx = sup.profile.as_ref().unwrap();
            assert_eq!(ctx.fingerprint, fingerprint);
            assert_eq!(ctx.current().runtime.max_concurrent_turns, 2);
            assert_eq!(sup.config.runtime.max_concurrent_turns, 2);
            assert_eq!(
                sup.config.channels["feedback"].description.as_deref(),
                Some("before")
            );
            assert_eq!(sup.config.hooks["check"].command.as_deref(), Some("true"));
            assert_eq!(sup.hooks.children["check"].home, child_home);
            board.conn().execute_batch("DROP TRIGGER reject")?;
        }
        sup.tick_once()?;
        assert_ne!(sup.profile.as_ref().unwrap().fingerprint, fingerprint);
        assert_eq!(sup.config.runtime.max_concurrent_turns, 1);
        assert_eq!(
            sup.config.channels["feedback"].description.as_deref(),
            Some("after")
        );
        assert_eq!(
            sup.config.hooks["check"].command.as_deref(),
            Some("echo check")
        );
        Ok(())
    }

    #[test]
    fn custom_channel_reload_retries_provisioning_failure() {
        let dir = tempfile::tempdir().unwrap();
        let board = Board::open_and_init(&board_db_path(dir.path())).unwrap();
        write_toml(dir.path(), "[channels.feedback]\nresponder='director'\n");
        board
            .conn()
            .execute(
                "INSERT INTO channels (id, kind, created_at) VALUES ('feedback', 'repo', 'now')",
                [],
            )
            .unwrap();
        let (mut sup, _) = buffered_supervisor(dir.path(), Config::default());
        sup.reload_config_if_changed();
        assert!(sup.config.channels.is_empty());
        board
            .conn()
            .execute("DELETE FROM channels WHERE id='feedback'", [])
            .unwrap();
        sup.reload_config_if_changed();
        assert!(sup.config.channels["feedback"].enabled);
        assert_eq!(
            board.get_channel("feedback").unwrap().unwrap().kind,
            "custom"
        );
        write_toml(dir.path(), "[channels.feedback]\nenabled=false\n");
        sup.reload_config_if_changed();
        assert!(!sup.config.channels["feedback"].enabled);
        assert!(board.get_channel("feedback").unwrap().is_some());
    }

    fn write_toml(dir: &Path, contents: &str) {
        fs::write(dir.join(CONFIG_FILE), contents).unwrap();
    }

    // ---- `.autobuild/local.toml` hot-reload ------------------------------------------------

    fn write_local_toml(dir: &Path, contents: &str) {
        let path = local_config_path(dir);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn buffered_supervisor(dir: &Path, cfg: Config) -> (Supervisor, Arc<SupervisorLogBuffer>) {
        let buffer = Arc::new(SupervisorLogBuffer::new(200));
        let sink = SupervisorLogSink::buffered(
            Arc::clone(&buffer),
            crate::config::supervisor_log_path(dir),
        );
        (
            Supervisor::with_log_sink(dir.to_path_buf(), cfg, sink),
            buffer,
        )
    }

    fn new_log_lines(buffer: &SupervisorLogBuffer, cursor: &mut usize) -> Vec<String> {
        let all: Vec<String> = buffer.snapshot().into_iter().map(|e| e.message).collect();
        let fresh = all[*cursor..].to_vec();
        *cursor = all.len();
        fresh
    }

    const LOCAL_TEST_BASE: &str =
        "base_branch = \"main-v2\"\n[runtime]\nmax_concurrent_turns = 5\n";

    // ---- Layout-aware hot-reload (docs/design/setup.md §1) ---------------------------------

    const PERSONAL_TOML: &str = ".autobuild/autobuild.toml";

    fn write_rel(dir: &Path, rel: &str, contents: &str) {
        let path = dir.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    /// Replaces whatever is at `rel` with a symlink to a missing target.
    fn dangle(dir: &Path, rel: &str) {
        let path = dir.join(rel);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(dir.join("missing-target"), &path).unwrap();
    }

    fn rel_of(kind: LayoutKind) -> &'static str {
        match kind {
            LayoutKind::Personal => PERSONAL_TOML,
            LayoutKind::Shared => CONFIG_FILE,
        }
    }

    #[test]
    fn empty_reload_confirms_each_layer_in_both_layouts() {
        for primary in [CONFIG_FILE, PERSONAL_TOML] {
            for target in [primary, ".autobuild/local.toml"] {
                for primary_missing in [false, true] {
                    if primary_missing && target == primary {
                        continue;
                    }
                    let tmp = TempDir::new().unwrap();
                    let root = tmp.path();
                    // Pin the personal layout before optionally removing its primary.
                    write_rel(
                        root,
                        primary,
                        &format!("unknown_key = true\n{LOCAL_TEST_BASE}"),
                    );
                    write_local_toml(root, "[runtime]\nmax_concurrent_turns = 7\n");
                    let (mut sup, buffer) = buffered_supervisor(root, Config::load(root).unwrap());
                    if primary_missing {
                        fs::remove_file(root.join(primary)).unwrap();
                    }
                    let t = Instant::now();
                    sup.reload_config_if_changed_at(t);
                    let good = sup.config.clone();
                    let warnings = sup.last_config_warnings.clone();
                    let state = sup.last_config_state.clone();
                    let logs = buffer.snapshot().len();
                    write_rel(root, target, "");
                    for ms in [0, 0, 249] {
                        assert_eq!(
                            sup.reload_config_if_changed_at(t + Duration::from_millis(ms)),
                            ConfigReloadOutcome::Unchanged
                        );
                        assert_eq!(sup.config, good);
                        assert_eq!(sup.last_config_state, state);
                        assert_eq!(sup.last_config_warnings, warnings);
                        assert_eq!(buffer.snapshot().len(), logs);
                    }
                    assert_eq!(
                        sup.reload_config_if_changed_at(t + EMPTY_CONFIG_CONFIRMATION),
                        ConfigReloadOutcome::Reloaded
                    );
                    assert_eq!(sup.config, Config::load(root).unwrap());
                    assert_eq!(
                        sup.reload_config_if_changed_at(t + Duration::from_secs(1)),
                        ConfigReloadOutcome::Unchanged
                    );
                }
            }
        }
    }

    #[test]
    fn first_observation_empty_is_valid_even_with_supplied_startup_config() {
        for primary in [CONFIG_FILE, PERSONAL_TOML] {
            for target in [primary, ".autobuild/local.toml"] {
                let tmp = TempDir::new().unwrap();
                write_rel(tmp.path(), primary, "");
                write_rel(tmp.path(), target, "");
                let mut supplied = Config::default();
                supplied.runtime.max_concurrent_turns = 9;
                let (mut sup, _) = buffered_supervisor(tmp.path(), supplied);
                assert_eq!(
                    sup.reload_config_if_changed_at(Instant::now()),
                    ConfigReloadOutcome::Reloaded
                );
                assert_eq!(sup.config, Config::default());
            }
        }
    }

    #[test]
    fn empty_reload_cancels_rearms_and_rejects_invalid_recovery() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        write_toml(root, LOCAL_TEST_BASE);
        let (mut sup, _) = buffered_supervisor(root, Config::load(root).unwrap());
        let t = Instant::now();
        sup.reload_config_if_changed_at(t);
        let good = sup.config.clone();
        for restored in [LOCAL_TEST_BASE, "[runtime]\nmax_concurrent_turns = 8\n"] {
            write_toml(root, "");
            assert_eq!(
                sup.reload_config_if_changed_at(t),
                ConfigReloadOutcome::Unchanged
            );
            write_toml(root, restored);
            sup.reload_config_if_changed_at(t + Duration::from_millis(100));
            assert_eq!(sup.config, Config::load(root).unwrap());
        }
        write_toml(root, "");
        assert_eq!(
            sup.reload_config_if_changed_at(t + Duration::from_secs(10)),
            ConfigReloadOutcome::Unchanged
        );
        let last_good = sup.config.clone();
        write_toml(root, "[broken");
        assert!(matches!(
            sup.reload_config_if_changed_at(t + Duration::from_secs(11)),
            ConfigReloadOutcome::Error { logged: true, .. }
        ));
        assert_eq!(
            sup.reload_config_if_changed_at(t + Duration::from_secs(12)),
            ConfigReloadOutcome::Unchanged
        );
        let error = sup.last_config_error.clone();
        write_toml(root, "");
        assert_eq!(
            sup.reload_config_if_changed_at(t + Duration::from_secs(13)),
            ConfigReloadOutcome::Unchanged
        );
        assert_eq!(sup.config, last_good);
        assert_eq!(sup.last_config_error, error);
        write_toml(root, LOCAL_TEST_BASE);
        assert_eq!(
            sup.reload_config_if_changed_at(t + Duration::from_secs(14)),
            ConfigReloadOutcome::Reloaded
        );
        assert_eq!(sup.config, good);
        // Whitespace/comments are non-empty and apply without confirmation.
        write_toml(root, " \n# intentional defaults\n");
        assert_eq!(
            sup.reload_config_if_changed_at(t + Duration::from_secs(15)),
            ConfigReloadOutcome::Reloaded
        );
        assert_eq!(sup.config, Config::default());
    }

    #[test]
    fn empty_layers_have_independent_windows_and_reload_current_snapshot() {
        for stagger in [0, 200] {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path();
            write_toml(root, LOCAL_TEST_BASE);
            write_local_toml(root, "[runtime]\nmax_concurrent_turns = 7\n");
            let (mut sup, _) = buffered_supervisor(root, Config::load(root).unwrap());
            let t = Instant::now();
            sup.reload_config_if_changed_at(t);
            let good = sup.config.clone();
            write_toml(root, "");
            sup.reload_config_if_changed_at(t);
            write_local_toml(root, "");
            sup.reload_config_if_changed_at(t + Duration::from_millis(stagger));
            assert_eq!(sup.config, good);
            assert_eq!(
                sup.reload_config_if_changed_at(t + Duration::from_millis(stagger + 249)),
                ConfigReloadOutcome::Unchanged
            );
            assert_eq!(
                sup.reload_config_if_changed_at(t + Duration::from_millis(stagger + 250)),
                ConfigReloadOutcome::Reloaded
            );
            assert_eq!(sup.config, Config::default());
            // Already confirmed primary must not re-arm when the other layer changes.
            write_local_toml(root, "[runtime]\nmax_concurrent_turns = 9\n");
            assert_eq!(
                sup.reload_config_if_changed_at(t + Duration::from_secs(1)),
                ConfigReloadOutcome::Reloaded
            );
            assert_eq!(sup.config.runtime.max_concurrent_turns, 9);
            write_local_toml(root, "");
            sup.reload_config_if_changed_at(t + Duration::from_secs(2));
            write_toml(root, LOCAL_TEST_BASE);
            sup.reload_config_if_changed_at(t + Duration::from_millis(2249));
            assert_eq!(sup.config.runtime.max_concurrent_turns, 9);
            sup.reload_config_if_changed_at(t + Duration::from_millis(2250));
            assert_eq!(sup.config, Config::load(root).unwrap());
        }
    }

    #[test]
    fn empty_confirmation_is_interrupted_by_conflicts_and_read_errors() {
        for fault in ["conflict", "directory", "dangling"] {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path();
            write_toml(root, LOCAL_TEST_BASE);
            let (mut sup, _) = buffered_supervisor(root, Config::load(root).unwrap());
            let t = Instant::now();
            sup.reload_config_if_changed_at(t);
            let good = sup.config.clone();
            write_toml(root, "");
            sup.reload_config_if_changed_at(t);
            let rel = if fault == "conflict" {
                PERSONAL_TOML
            } else {
                ".autobuild/local.toml"
            };
            match fault {
                "conflict" => write_rel(root, rel, ""),
                "directory" => fs::create_dir_all(root.join(rel)).unwrap(),
                _ => dangle(root, rel),
            }
            assert!(matches!(
                sup.reload_config_if_changed_at(t + Duration::from_secs(1)),
                ConfigReloadOutcome::Error { logged: true, .. }
            ));
            assert_eq!(sup.config, good);
            if fault == "directory" {
                fs::remove_dir(root.join(rel)).unwrap();
            } else {
                fs::remove_file(root.join(rel)).unwrap();
            }
            let recovery = t + Duration::from_secs(2);
            assert_eq!(
                sup.reload_config_if_changed_at(recovery),
                ConfigReloadOutcome::Unchanged
            );
            assert_eq!(
                sup.reload_config_if_changed_at(recovery + Duration::from_millis(249)),
                ConfigReloadOutcome::Unchanged
            );
            assert_eq!(
                sup.reload_config_if_changed_at(recovery + EMPTY_CONFIG_CONFIRMATION),
                ConfigReloadOutcome::Reloaded
            );
            assert_eq!(sup.config, Config::default());
        }
    }

    #[test]
    fn missing_cancels_empty_confirmation_and_defaults_apply_immediately() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        write_toml(root, LOCAL_TEST_BASE);
        let (mut sup, _) = buffered_supervisor(root, Config::load(root).unwrap());
        let t = Instant::now();
        sup.reload_config_if_changed_at(t);
        write_toml(root, "");
        sup.reload_config_if_changed_at(t);
        fs::remove_file(root.join(CONFIG_FILE)).unwrap();
        assert_eq!(
            sup.reload_config_if_changed_at(t),
            ConfigReloadOutcome::ReloadedDefault
        );
        write_toml(root, "");
        assert_eq!(
            sup.reload_config_if_changed_at(t),
            ConfigReloadOutcome::Reloaded
        );
    }

    #[cfg(unix)]
    #[test]
    fn legacy_hook_home_is_physical_and_removed_hooks_are_pruned() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("repo");
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .arg(&root)
                .status()
                .unwrap()
                .success()
        );
        let alias = tmp.path().join("alias");
        std::os::unix::fs::symlink(&root, &alias).unwrap();
        write_toml(
            &alias,
            "[hooks.sink]\ncommand='cat'\nevents=['message.general']\n",
        );
        let (mut sup, _) = buffered_supervisor(&alias, Config::load(&alias).unwrap());
        sup.startup().unwrap();
        sup.tick_once().unwrap();
        assert_eq!(
            sup.hooks.children["sink"].home,
            root.canonicalize().unwrap()
        );
        write_toml(&alias, "base_branch='main'\n");
        sup.tick_once().unwrap();
        assert!(sup.config.hooks.is_empty());
        assert!(sup.hooks.children.is_empty());
    }

    #[test]
    fn transient_empty_reload_keeps_real_hook_worker_and_cursor() {
        for invalid in [false, true] {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path();
            let output = root.join("delivered.jsonl");
            let text = format!(
                "[hooks.sink]\ncommand = 'cat >> {}'\nevents = ['message.general']\n",
                output.display()
            );
            write_toml(root, &text);
            let (mut sup, _) = buffered_supervisor(root, Config::load(root).unwrap());
            sup.startup().unwrap();
            let mut board = Board::open_and_init(&board_db_path(root)).unwrap();
            board.seed_default_channels().unwrap();
            let t = Instant::now();
            sup.reload_config_if_changed_at(t);
            let sync = |sup: &mut Supervisor| {
                sup.hooks
                    .sync(&sup.config, sup.holder.as_deref(), sup.is_fenced());
            };
            let wait = |sup: &mut Supervisor, condition: &dyn Fn() -> bool| {
                let deadline = Instant::now() + Duration::from_secs(10);
                loop {
                    sync(sup);
                    if condition() {
                        break;
                    }
                    assert!(Instant::now() < deadline, "hook condition timed out");
                    thread::sleep(Duration::from_millis(10));
                }
            };
            wait(&mut sup, &|| {
                board.get_hook_cursor("sink").unwrap().is_some()
            });
            let incarnation = board.get_hook_cursor("sink").unwrap().unwrap().incarnation;
            write_toml(root, "");
            assert_eq!(
                sup.reload_config_if_changed_at(t),
                ConfigReloadOutcome::Unchanged
            );
            sync(&mut sup);
            assert_eq!(
                sup.hooks.slot_states()["sink"],
                crate::hooks::manager::SlotState::Running
            );
            assert!(sup.hooks.pending_targets().is_empty());
            assert!(sup.hooks.outstanding_retire().is_none());
            let mut seqs = Vec::new();
            board
                .post_message("general", None, "user", "during empty", &[])
                .unwrap();
            seqs.push(board.latest_event_id().unwrap());
            wait(&mut sup, &|| {
                board
                    .get_hook_cursor("sink")
                    .unwrap()
                    .is_some_and(|c| c.last_event_id == seqs[0])
            });
            assert_eq!(
                board.get_hook_cursor("sink").unwrap().unwrap().incarnation,
                incarnation
            );
            if invalid {
                write_toml(root, "[broken");
                assert!(matches!(
                    sup.reload_config_if_changed_at(t + Duration::from_millis(100)),
                    ConfigReloadOutcome::Error { logged: true, .. }
                ));
                assert_eq!(
                    sup.reload_config_if_changed_at(t + Duration::from_millis(101)),
                    ConfigReloadOutcome::Unchanged
                );
                sync(&mut sup);
                board
                    .post_message("general", None, "user", "during invalid", &[])
                    .unwrap();
                seqs.push(board.latest_event_id().unwrap());
            }
            write_toml(root, &text);
            sup.reload_config_if_changed_at(t + Duration::from_millis(200));
            sync(&mut sup);
            board
                .post_message("general", None, "user", "restored", &[])
                .unwrap();
            seqs.push(board.latest_event_id().unwrap());
            wait(&mut sup, &|| {
                board
                    .get_hook_cursor("sink")
                    .unwrap()
                    .is_some_and(|c| c.last_event_id == *seqs.last().unwrap())
            });
            assert_eq!(
                board.get_hook_cursor("sink").unwrap().unwrap().incarnation,
                incarnation
            );
            let delivered: Vec<i64> = fs::read_to_string(output)
                .unwrap()
                .lines()
                .map(|line| {
                    serde_json::from_str::<serde_json::Value>(line).unwrap()["seq"]
                        .as_i64()
                        .unwrap()
                })
                .collect();
            assert_eq!(delivered, seqs);
            assert!(sup.hooks.sent_retires().is_empty());
            sup.drain().unwrap();
        }
    }

    fn reload_error(sup: &mut Supervisor) -> (String, bool) {
        match sup.reload_config_if_changed() {
            ConfigReloadOutcome::Error { message, logged } => (message, logged),
            other => panic!("expected a reload error, got {other:?}"),
        }
    }

    #[test]
    fn personal_primary_hot_reloads_edits_local_layer_and_deletion() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        write_rel(root, PERSONAL_TOML, LOCAL_TEST_BASE);
        let cfg = Config::load(root).unwrap();
        let (mut sup, buffer) = buffered_supervisor(root, cfg);
        let mut cursor = 0;
        assert_eq!(sup.layout().unwrap().kind(), LayoutKind::Personal);
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Unchanged
        );

        // An edit reloads, naming the personal primary.
        write_rel(
            root,
            PERSONAL_TOML,
            "base_branch = \"main-v2\"\n[runtime]\nmax_concurrent_turns = 4\n",
        );
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        assert_eq!(sup.config.runtime.max_concurrent_turns, 4);
        let lines = new_log_lines(&buffer, &mut cursor);
        assert!(
            lines
                .iter()
                .any(|l| l.contains("reloaded .autobuild/autobuild.toml (")),
            "{lines:?}"
        );

        // An invalid edit keeps the last good config; fixing it reloads.
        write_rel(root, PERSONAL_TOML, "[runtime]\nmax_concurrent_turns = 0\n");
        let (msg, logged) = reload_error(&mut sup);
        assert!(logged);
        assert!(
            msg.contains(".autobuild/autobuild.toml: runtime.max_concurrent_turns"),
            "{msg}"
        );
        assert_eq!(sup.config.runtime.max_concurrent_turns, 4);
        write_rel(root, PERSONAL_TOML, LOCAL_TEST_BASE);
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        assert_eq!(sup.config.runtime.max_concurrent_turns, 5);

        // `.autobuild/local.toml` under the personal layout: edit, invalid, delete.
        write_local_toml(root, "[runtime]\nmax_concurrent_turns = 2\n");
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        assert_eq!(sup.config.runtime.max_concurrent_turns, 2);
        let lines = new_log_lines(&buffer, &mut cursor);
        assert!(
            lines
                .iter()
                .any(|l| l.contains("reloaded .autobuild/autobuild.toml + .autobuild/local.toml")),
            "{lines:?}"
        );
        write_local_toml(root, "base_branch = \"x\"\n");
        let (msg, _) = reload_error(&mut sup);
        assert!(
            msg.contains("can only be set in .autobuild/autobuild.toml (the primary config)"),
            "{msg}"
        );
        assert_eq!(sup.config.runtime.max_concurrent_turns, 2);
        fs::remove_file(local_config_path(root)).unwrap();
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        assert_eq!(sup.config.runtime.max_concurrent_turns, 5);

        // Deleting the primary with local present: defaults plus local, layout retained.
        write_local_toml(root, "[runtime]\nmax_concurrent_turns = 2\n");
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        fs::remove_file(root.join(PERSONAL_TOML)).unwrap();
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        assert_eq!(sup.config.runtime.max_concurrent_turns, 2);
        assert_eq!(sup.config.base_branch, Config::default().base_branch);
        assert_eq!(sup.layout().unwrap().kind(), LayoutKind::Personal);

        // Both gone: defaults, logged against the personal primary; recreating it reloads.
        fs::remove_file(local_config_path(root)).unwrap();
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::ReloadedDefault
        );
        let lines = new_log_lines(&buffer, &mut cursor);
        assert!(
            lines
                .iter()
                .any(|l| l.contains(".autobuild/autobuild.toml removed; reloaded default config")),
            "{lines:?}"
        );
        write_rel(root, PERSONAL_TOML, LOCAL_TEST_BASE);
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        assert_eq!(sup.config.base_branch, "main-v2");
    }

    #[test]
    fn dangling_symlink_active_primary_keeps_last_good_config() {
        for kind in [LayoutKind::Personal, LayoutKind::Shared] {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path();
            let rel = rel_of(kind);
            write_rel(root, rel, LOCAL_TEST_BASE);
            let good = Config::load(root).unwrap();
            let (mut sup, _buffer) = buffered_supervisor(root, good.clone());
            assert_eq!(sup.layout().unwrap().kind(), kind);
            assert_eq!(
                sup.reload_config_if_changed(),
                ConfigReloadOutcome::Unchanged
            );

            dangle(root, rel);
            let (msg, logged) = reload_error(&mut sup);
            assert!(logged, "{kind}");
            assert!(
                msg.contains(&root.join(rel).display().to_string())
                    && msg.contains("symlink target does not exist"),
                "{kind}: {msg}"
            );
            assert_eq!(sup.config, good);
            // Read errors re-check every tick, deduplicated; never a default reload.
            assert_eq!(
                sup.reload_config_if_changed(),
                ConfigReloadOutcome::Error {
                    message: msg,
                    logged: false
                }
            );

            // Pointing the link at a valid file reloads.
            write_rel(root, "real.toml", "base_branch = \"pointed\"\n");
            fs::remove_file(root.join(rel)).unwrap();
            std::os::unix::fs::symlink(root.join("real.toml"), root.join(rel)).unwrap();
            assert_eq!(
                sup.reload_config_if_changed(),
                ConfigReloadOutcome::Reloaded
            );
            assert_eq!(sup.config.base_branch, "pointed");
            assert_eq!(sup.layout().unwrap().kind(), kind);
        }
    }

    #[test]
    fn conflict_keeps_last_good_dedups_and_recovers() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        write_toml(root, LOCAL_TEST_BASE);
        let good = Config::load(root).unwrap();
        let (mut sup, buffer) = buffered_supervisor(root, good.clone());
        let mut cursor = 0;
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Unchanged
        );

        write_rel(root, PERSONAL_TOML, "base_branch = \"personal\"\n");
        let (msg, logged) = reload_error(&mut sup);
        assert!(logged);
        assert!(
            msg.contains(&root.join(CONFIG_FILE).display().to_string())
                && msg.contains(&root.join(PERSONAL_TOML).display().to_string())
                && msg.contains("never merges"),
            "{msg}"
        );
        assert_eq!(sup.config, good);
        assert_eq!(new_log_lines(&buffer, &mut cursor).len(), 1);

        // Unchanged conflict: quiet.
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Unchanged
        );
        // An edit during the conflict is not applied and not re-logged.
        write_toml(root, "base_branch = \"edited\"\n");
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Error {
                message: msg,
                logged: false
            }
        );
        assert_eq!(sup.config, good);
        assert!(new_log_lines(&buffer, &mut cursor).is_empty());

        // Moving the personal primary aside reloads the pending edit.
        fs::remove_file(root.join(PERSONAL_TOML)).unwrap();
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        assert_eq!(sup.config.base_branch, "edited");
        assert_eq!(sup.last_config_error, None);
        assert_eq!(sup.layout().unwrap().kind(), LayoutKind::Shared);
    }

    #[test]
    fn other_primary_as_directory_or_dangling_link_is_a_conflict() {
        for shape in ["directory", "dangling"] {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path();
            write_toml(root, LOCAL_TEST_BASE);
            let good = Config::load(root).unwrap();
            let (mut sup, _buffer) = buffered_supervisor(root, good.clone());
            assert_eq!(
                sup.reload_config_if_changed(),
                ConfigReloadOutcome::Unchanged
            );
            match shape {
                "directory" => fs::create_dir_all(root.join(PERSONAL_TOML)).unwrap(),
                _ => dangle(root, PERSONAL_TOML),
            }
            let (msg, logged) = reload_error(&mut sup);
            assert!(logged, "{shape}");
            assert!(msg.contains("never merges"), "{shape}: {msg}");
            assert!(!msg.contains("failed to read"), "{shape}: {msg}");
            assert_eq!(sup.config, good);
        }
    }

    #[test]
    fn conflict_wins_over_an_unreadable_active_primary() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        write_toml(root, LOCAL_TEST_BASE);
        let good = Config::load(root).unwrap();
        let (mut sup, _buffer) = buffered_supervisor(root, good.clone());
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Unchanged
        );
        fs::remove_file(root.join(CONFIG_FILE)).unwrap();
        fs::create_dir(root.join(CONFIG_FILE)).unwrap();
        write_rel(root, PERSONAL_TOML, LOCAL_TEST_BASE);
        let (msg, _) = reload_error(&mut sup);
        assert!(msg.contains("never merges"), "{msg}");
        assert!(!msg.contains("failed to read"), "{msg}");
        assert_eq!(sup.config, good);
    }

    #[test]
    fn layout_change_keeps_pinned_layout_until_restart() {
        for pinned in [LayoutKind::Shared, LayoutKind::Personal] {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path();
            write_rel(root, rel_of(pinned), LOCAL_TEST_BASE);
            let good = Config::load(root).unwrap();
            let (mut sup, _buffer) = buffered_supervisor(root, good.clone());
            let skills_dir = sup.layout().unwrap().skills_dir();
            assert_eq!(
                sup.reload_config_if_changed(),
                ConfigReloadOutcome::Unchanged
            );

            let now = pinned.other_kind();
            fs::remove_file(root.join(rel_of(pinned))).unwrap();
            write_rel(root, rel_of(now), "base_branch = \"switched\"\n");
            let (msg, logged) = reload_error(&mut sup);
            assert!(logged);
            assert!(
                msg.contains(&format!("now resolves to the {now} layout"))
                    && msg.contains(&format!("keeps the {pinned} layout"))
                    && msg.contains("restart"),
                "{msg}"
            );
            assert_eq!(sup.config, good);
            assert_eq!(
                sup.reload_config_if_changed(),
                ConfigReloadOutcome::Unchanged
            );
            assert_eq!(sup.config, good);
            assert_eq!(sup.layout().unwrap().kind(), pinned);
            assert_eq!(sup.layout().unwrap().skills_dir(), skills_dir);
        }
    }

    #[test]
    fn fresh_and_shared_repair_pins_decide_which_new_primary_is_adopted() {
        // Fresh pins personal: a personal primary appearing is adopted...
        let tmp = TempDir::new().unwrap();
        let (mut sup, _b) = buffered_supervisor(tmp.path(), Config::default());
        assert_eq!(sup.layout().unwrap().kind(), LayoutKind::Personal);
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Unchanged
        );
        write_rel(tmp.path(), PERSONAL_TOML, "base_branch = \"p\"\n");
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        assert_eq!(sup.config.base_branch, "p");

        // ...while root `autobuild.toml` appearing is a layout change.
        let tmp = TempDir::new().unwrap();
        let (mut sup, _b) = buffered_supervisor(tmp.path(), Config::default());
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Unchanged
        );
        write_toml(tmp.path(), "base_branch = \"s\"\n");
        let (msg, _) = reload_error(&mut sup);
        assert!(msg.contains("now resolves to the shared layout"), "{msg}");
        assert_eq!(sup.config, Config::default());

        // Shared repair pins shared: root `autobuild.toml` appearing is adopted.
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agents/skills/ab-guide")).unwrap();
        let (mut sup, _b) = buffered_supervisor(tmp.path(), Config::default());
        assert_eq!(sup.layout().unwrap().kind(), LayoutKind::Shared);
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Unchanged
        );
        write_toml(tmp.path(), "base_branch = \"s\"\n");
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        assert_eq!(sup.config.base_branch, "s");
    }

    #[test]
    fn unpinned_conflicting_start_reresolves_each_tick_and_pins_on_recovery() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        write_toml(root, LOCAL_TEST_BASE);
        write_rel(root, PERSONAL_TOML, "base_branch = \"personal\"\n");
        let (mut sup, _buffer) = buffered_supervisor(root, Config::default());
        assert!(sup.layout().is_none());

        let (msg, logged) = reload_error(&mut sup);
        assert!(logged);
        assert!(msg.contains("never merges"), "{msg}");
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Error {
                message: msg,
                logged: false
            }
        );
        assert!(sup.layout().is_none());
        assert_eq!(sup.config, Config::default());

        fs::remove_file(root.join(CONFIG_FILE)).unwrap();
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        assert_eq!(sup.layout().unwrap().kind(), LayoutKind::Personal);
        assert_eq!(sup.config.base_branch, "personal");
        assert_eq!(sup.last_config_error, None);
    }

    #[test]
    fn regular_file_state_dir_does_not_break_shared_reloads() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::write(root.join(".autobuild"), "not a directory").unwrap();
        write_toml(root, LOCAL_TEST_BASE);
        let good = Config::load(root).unwrap();
        let mut sup = Supervisor::new(root.to_path_buf(), good);
        assert_eq!(sup.layout().unwrap().kind(), LayoutKind::Shared);
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Unchanged
        );
        write_toml(root, "base_branch = \"edited\"\n");
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        assert_eq!(sup.config.base_branch, "edited");
        assert_eq!(sup.last_config_error, None);
    }

    #[test]
    fn hot_reload_when_only_local_changes() {
        let tmp = TempDir::new().unwrap();
        write_toml(tmp.path(), LOCAL_TEST_BASE);
        let base_cfg = Config::load(tmp.path()).unwrap();
        let (mut sup, buffer) = buffered_supervisor(tmp.path(), base_cfg.clone());
        let mut cursor = 0;
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Unchanged
        );

        write_local_toml(tmp.path(), "[runtime]\nmax_concurrent_turns = 2\n");
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        assert_eq!(sup.config.runtime.max_concurrent_turns, 2);
        assert_eq!(sup.config.base_branch, "main-v2");
        let lines = new_log_lines(&buffer, &mut cursor);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].contains("reloaded autobuild.toml + .autobuild/local.toml")
                && lines[0].contains("max_concurrent_turns=2"),
            "{lines:?}"
        );

        write_local_toml(tmp.path(), "[runtime]\nmax_concurrent_turns = 3\n");
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        assert_eq!(sup.config.runtime.max_concurrent_turns, 3);
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Unchanged
        );

        fs::remove_file(local_config_path(tmp.path())).unwrap();
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        assert_eq!(sup.config, base_cfg);
        let lines = new_log_lines(&buffer, &mut cursor);
        let last = lines.last().unwrap();
        assert!(
            last.contains("reloaded autobuild.toml (") && !last.contains("local.toml"),
            "{lines:?}"
        );
    }

    #[test]
    fn hot_reload_first_observation_with_local_is_quiet() {
        let tmp = TempDir::new().unwrap();
        write_toml(tmp.path(), LOCAL_TEST_BASE);
        write_local_toml(
            tmp.path(),
            "[runtime]\nmax_concurrent_turns = 1\n[ui]\ntui = false\n",
        );
        let cfg = Config::load(tmp.path()).unwrap();
        assert_eq!(cfg.runtime.max_concurrent_turns, 1);
        let (mut sup, buffer) = buffered_supervisor(tmp.path(), cfg);
        let mut cursor = 0;
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Unchanged
        );
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Unchanged
        );
        assert!(new_log_lines(&buffer, &mut cursor).is_empty());
    }

    #[test]
    fn hot_reload_rejects_disallowed_local_key_keeps_last_good() {
        let tmp = TempDir::new().unwrap();
        write_toml(tmp.path(), LOCAL_TEST_BASE);
        let good = Config::load(tmp.path()).unwrap();
        let (mut sup, buffer) = buffered_supervisor(tmp.path(), good.clone());
        let mut cursor = 0;
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Unchanged
        );

        write_local_toml(tmp.path(), "[forge]\nmerge_policy = \"human\"\n");
        match sup.reload_config_if_changed() {
            ConfigReloadOutcome::Error { message, logged } => {
                assert!(logged);
                assert!(
                    message.contains("`forge.merge_policy`")
                        && message.contains(".autobuild/local.toml"),
                    "{message}"
                );
            }
            other => panic!("expected Error, got {other:?}"),
        }
        assert_eq!(sup.config, good);
        let lines = new_log_lines(&buffer, &mut cursor);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].contains("failed to reload config (keeping previous config)")
                && lines[0].contains("forge.merge_policy"),
            "{lines:?}"
        );
        // Unchanged rejected bytes are remembered: no re-log.
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Unchanged
        );
        assert!(new_log_lines(&buffer, &mut cursor).is_empty());

        write_local_toml(tmp.path(), "[runtime]\nmax_concurrent_turns = 2\n");
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        assert_eq!(sup.config.runtime.max_concurrent_turns, 2);
        // The error state was cleared: the same rejection logs again.
        write_local_toml(tmp.path(), "[forge]\nmerge_policy = \"human\"\n");
        assert!(matches!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Error { logged: true, .. }
        ));
    }

    #[test]
    fn hot_reload_local_read_error_recovers() {
        let tmp = TempDir::new().unwrap();
        write_toml(tmp.path(), LOCAL_TEST_BASE);
        let good = Config::load(tmp.path()).unwrap();
        let (mut sup, _buffer) = buffered_supervisor(tmp.path(), good.clone());
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Unchanged
        );

        fs::create_dir_all(local_config_path(tmp.path())).unwrap();
        match sup.reload_config_if_changed() {
            ConfigReloadOutcome::Error { message, logged } => {
                assert!(logged);
                assert!(
                    message.starts_with("failed to read")
                        && message.contains(".autobuild/local.toml"),
                    "{message}"
                );
            }
            other => panic!("expected Error, got {other:?}"),
        }
        assert_eq!(sup.config, good);
        assert!(matches!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Error { logged: false, .. }
        ));
        assert_eq!(sup.config, good);

        fs::remove_dir(local_config_path(tmp.path())).unwrap();
        write_local_toml(tmp.path(), "[runtime]\nmax_concurrent_turns = 2\n");
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        assert_eq!(sup.config.runtime.max_concurrent_turns, 2);
    }

    #[test]
    fn hot_reload_local_warnings_dedup() {
        let tmp = TempDir::new().unwrap();
        write_toml(tmp.path(), LOCAL_TEST_BASE);
        let good = Config::load(tmp.path()).unwrap();
        let (mut sup, buffer) = buffered_supervisor(tmp.path(), good);
        let mut cursor = 0;
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Unchanged
        );
        new_log_lines(&buffer, &mut cursor);

        write_local_toml(
            tmp.path(),
            "[ui]\nweb = true\n[runtime]\nmax_concurrent_turns = 2\n",
        );
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        let lines = new_log_lines(&buffer, &mut cursor);
        let warnings: Vec<_> = lines.iter().filter(|l| l.contains("[ui].web")).collect();
        assert_eq!(warnings.len(), 1, "{lines:?}");
        assert!(warnings[0].contains("remove it from .autobuild/local.toml"));

        // Same warning after an unrelated edit: not re-logged.
        write_local_toml(
            tmp.path(),
            "[ui]\nweb = true\n[runtime]\nmax_concurrent_turns = 3\n",
        );
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        let lines = new_log_lines(&buffer, &mut cursor);
        assert!(!lines.iter().any(|l| l.contains("[ui].web")), "{lines:?}");
    }

    #[test]
    fn hot_reload_both_files_deleted() {
        let local = "[runtime]\nmax_concurrent_turns = 2\n";
        let defaults_plus_local = {
            let mut cfg = Config::default();
            cfg.runtime.max_concurrent_turns = 2;
            cfg
        };

        // Base deleted while local remains -> defaults + local, then local deleted -> defaults.
        let tmp = TempDir::new().unwrap();
        write_toml(tmp.path(), LOCAL_TEST_BASE);
        write_local_toml(tmp.path(), local);
        let (mut sup, _buffer) = buffered_supervisor(tmp.path(), Config::load(tmp.path()).unwrap());
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Unchanged
        );
        fs::remove_file(tmp.path().join(CONFIG_FILE)).unwrap();
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        assert_eq!(sup.config, defaults_plus_local);
        fs::remove_file(local_config_path(tmp.path())).unwrap();
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::ReloadedDefault
        );
        assert_eq!(sup.config, Config::default());
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Unchanged
        );

        // Both deleted in one tick -> defaults, and active warnings are cleared.
        let tmp = TempDir::new().unwrap();
        write_toml(tmp.path(), LOCAL_TEST_BASE);
        write_local_toml(tmp.path(), "[roles.foo]\nrunner = \"codex\"\n");
        let (mut sup, _buffer) = buffered_supervisor(tmp.path(), Config::load(tmp.path()).unwrap());
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Unchanged
        );
        assert_eq!(sup.last_config_warnings.len(), 1);
        fs::remove_file(tmp.path().join(CONFIG_FILE)).unwrap();
        fs::remove_file(local_config_path(tmp.path())).unwrap();
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::ReloadedDefault
        );
        assert_eq!(sup.config, Config::default());
        assert!(sup.last_config_warnings.is_empty());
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
        // Pinned shared (as `ab up` pins the layout it loaded): a fresh checkout would resolve to
        // personal and report root `autobuild.toml` appearing as a layout change instead.
        let mut sup_missing =
            Supervisor::new(tmp_missing.path().to_path_buf(), default_cfg).with_layout(
                Layout::new(tmp_missing.path().to_path_buf(), LayoutKind::Shared),
            );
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
    fn health_snapshot_failure_requeues_wake_releases_lease_and_launches_nothing() {
        let tmp = TempDir::new().unwrap();
        let sup = Supervisor::new(tmp.path().to_path_buf(), Config::default());
        let db_path = board_db_path(tmp.path());
        fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        let mut board = Board::open_and_init(&db_path).unwrap();
        let wake = board
            .enqueue_wake("director", HEALTH_CHECK_REASON, None, None)
            .unwrap();

        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                health_check::FAIL_HEALTH_SNAPSHOT.with(|f| f.set(false));
            }
        }
        let _reset = Reset;
        health_check::FAIL_HEALTH_SNAPSHOT.with(|f| f.set(true));

        let instance = board.instance("director").unwrap().unwrap();
        let err = sup
            .dispatch_reactive_director(&mut board, &db_path, &instance, &sup.config.director)
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("injected health snapshot failure"),
            "{err:#}"
        );
        let pending = board.list_pending_wakes(Some("director")).unwrap();
        assert_eq!(
            pending.iter().map(|w| w.id).collect::<Vec<_>>(),
            vec![wake.id]
        );
        assert!(board.get_active_lease("turn:director").unwrap().is_none());
        let turns: i64 = board
            .conn()
            .query_row("SELECT COUNT(*) FROM turn_runs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(turns, 0);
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
    fn reload_ui_config_tracks_tui_and_ignores_removed_web_keys() {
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

        // A [ui].tui edit reloads cleanly; removed Web UI keys never fail, whatever their value.
        write_toml(
            tmp.path(),
            r#"
base_branch = "main-v2"
[ui]
tui = false
web = true
host = "not-a-valid-host"
port = "abc"
"#,
        );
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        assert!(!sup.config.ui.tui);

        let valid_before_error = sup.config.clone();

        // Genuinely invalid config is still rejected while retaining the previous config.
        write_toml(
            tmp.path(),
            r#"
base_branch = "main-v2"
[runtime]
lease_ttl_seconds = 0
[ui]
tui = true
"#,
        );
        match sup.reload_config_if_changed() {
            ConfigReloadOutcome::Error { message, logged } => {
                assert!(logged);
                assert!(message.contains("lease_ttl_seconds"), "{message}");
            }
            other => panic!("expected Error(logged=true), got {other:?}"),
        }
        assert_eq!(sup.config, valid_before_error);
    }

    #[test]
    fn reload_touching_only_removed_web_keys_warns_without_restart_note() {
        let tmp = TempDir::new().unwrap();
        let log_path = crate::config::supervisor_log_path(tmp.path());
        let buffer = Arc::new(SupervisorLogBuffer::new(100));
        let sink = SupervisorLogSink::buffered(Arc::clone(&buffer), log_path);

        write_toml(tmp.path(), "base_branch = \"main-v2\"\n[ui]\ntui = true\n");
        let initial = Config::load(tmp.path()).unwrap();
        let mut sup = Supervisor::with_log_sink(tmp.path().to_path_buf(), initial, sink);
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Unchanged
        );
        let before = buffer.len();

        // Add only removed Web UI keys: effective config is unchanged, so no TUI restart note,
        // but each removed key is reported.
        write_toml(
            tmp.path(),
            "base_branch = \"main-v2\"\n[ui]\ntui = true\nweb = true\nhost = \"0.0.0.0\"\nport = 4242\n",
        );
        let prior = sup.config.clone();
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        assert_eq!(sup.config, prior);

        let msgs: Vec<String> = buffer
            .snapshot()
            .into_iter()
            .skip(before)
            .map(|e| e.message)
            .collect();
        for key in ["web", "host", "port"] {
            let notice = crate::config::removed_web_ui_key_notice(key);
            assert!(
                msgs.iter().any(|m| m.contains(&notice)),
                "missing `{key}` warning in {msgs:?}"
            );
        }
        assert!(
            !msgs.iter().any(|m| m.contains("restart `ab up`")),
            "unexpected restart note in {msgs:?}"
        );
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
            "base_branch = \"main-v2\"\n[ui]\nenabled = true\ntui = false\n",
        );
        let mut sup = Supervisor::with_log_sink(tmp.path().to_path_buf(), Config::default(), sink);
        assert_eq!(
            sup.reload_config_if_changed(),
            ConfigReloadOutcome::Reloaded
        );
        let log_after = fs::read_to_string(&log_path).unwrap();
        assert!(log_after.contains("reloaded autobuild.toml"));
        assert!(log_after.contains("[ui].enabled is deprecated"));
        assert!(log_after.contains("[ui].tui changes"));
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
        assert!(err_msgs[0].contains("failed to reload config"));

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
