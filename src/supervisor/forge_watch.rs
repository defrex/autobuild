//! Supervisor forge watch (T-63, `docs/design/forge.md` §4): keeps one long-lived forge adapter
//! `watch.start` session, keeps its tracked set in sync with the Board (B4), and routes events
//! through [`crate::forge::router`].

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use ab_forge_protocol::TrackedBuild;

use super::{
    SupervisorLogSink, is_watch_stopped, wait_until_watch_stopped, wait_watch_interruptible,
};
use crate::adapter_host::SessionStopped;
use crate::board::{Board, Build, PostOptions};
use crate::config::{Config, ForgeConfig};
use crate::forge::router::{DiagState, RouteCtx, RouteOutcome, route_event};
use crate::forge::watch::{
    ForgeWatchHandle, ForgeWatchItem, ForgeWatchUnsupportedError, SetTrackedError,
};
use crate::forge::{ForgeText, client::DEFAULT_RPC_TIMEOUT};

/// `watch.set_tracked` acknowledgement bound.
pub const SET_TRACKED_ACK: Duration = Duration::from_secs(10);
static ACK_OVERRIDE_MS: AtomicU64 = AtomicU64::new(0);

/// Overrides the `set_tracked` ack timeout in this process (`ZERO` restores the default).
#[doc(hidden)]
pub fn set_forge_ack_timeout_for_tests(d: Duration) {
    ACK_OVERRIDE_MS.store(d.as_millis() as u64, Ordering::SeqCst);
}

fn ack_timeout() -> Duration {
    match ACK_OVERRIDE_MS.load(Ordering::SeqCst) {
        0 => SET_TRACKED_ACK,
        ms => Duration::from_millis(ms),
    }
}

/// Tracked-set resync interval.
pub const TRACKED_SYNC_INTERVAL: Duration = Duration::from_secs(1);
/// Consecutive `set_tracked` failures before one `#escalations` notice.
pub const SET_TRACKED_ESCALATE_AFTER: u32 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ForgeWatchConfigKey {
    pub root: std::path::PathBuf,
    pub base_branch: String,
    pub forge: ForgeConfig,
}

pub(super) struct ForgeWatchWorker {
    pub config_key: ForgeWatchConfigKey,
    pub stop_signal: Arc<(Mutex<bool>, Condvar)>,
    pub stop_flag: Arc<AtomicBool>,
    pub handle: Option<thread::JoinHandle<()>>,
}

impl ForgeWatchWorker {
    /// Signals the worker to stop without waiting. The condvar flag is set before the handshake
    /// flag, so any `SessionStopped` the worker observes already sees `is_watch_stopped`.
    pub fn request_stop(&self) {
        let (lock, cvar) = &*self.stop_signal;
        if let Ok(mut stopped) = lock.lock() {
            *stopped = true;
            cvar.notify_all();
        }
        self.stop_flag.store(true, Ordering::SeqCst);
    }

    /// Joins the worker thread (bounded once [`Self::request_stop`] was called).
    pub fn join(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }

    pub fn stop_and_join(&mut self) {
        self.request_stop();
        self.join();
    }
}

pub(super) struct ForgeWatchParams {
    pub db: std::path::PathBuf,
    pub repo_root: PathBuf,
    pub config: Config,
    pub log_sink: SupervisorLogSink,
    pub stop_signal: Arc<(Mutex<bool>, Condvar)>,
    pub stop_flag: Arc<AtomicBool>,
    pub backoff_bounds: (Duration, Duration),
    pub reset_after: Duration,
    pub holder: String,
    pub fenced: Arc<AtomicBool>,
    pub nudge: Option<mpsc::Sender<()>>,
}

pub fn tracked_from_builds(builds: &[Build]) -> Vec<TrackedBuild> {
    let mut v: Vec<TrackedBuild> = builds
        .iter()
        .filter_map(|b| {
            Some(TrackedBuild {
                build_id: b.id.clone(),
                slug: b.slug.clone(),
                branch: b.branch.clone()?,
                target_branch: b.target_branch.clone()?,
                pr_number: b.pr_number.and_then(|n| u64::try_from(n).ok()),
                pr_url: b.pr_url.clone(),
            })
        })
        .collect();
    v.sort_by(|a, b| a.build_id.cmp(&b.build_id));
    v
}

fn desired_tracked(db_path: &Path, root: &Path) -> anyhow::Result<Vec<TrackedBuild>> {
    let board = Board::open(db_path)?;
    let repo = crate::git::common_dir(root)?;
    let mut stmt = board.conn().prepare(
        "SELECT CASE WHEN b.change_count=1 THEN b.id ELSE c.id END,b.slug,
                c.branch,c.target_branch,c.pr_number,c.pr_url
         FROM changes c JOIN build_compat b ON b.id=c.build_id
         WHERE c.repository_id=? AND c.landing_state IN ('active','queued')
           AND b.status NOT IN ('merged','aborted') ORDER BY 1",
    )?;
    Ok(stmt
        .query_map([repo.to_str()], |r| {
            Ok(TrackedBuild {
                build_id: r.get(0)?,
                slug: r.get(1)?,
                branch: r.get(2)?,
                target_branch: r.get(3)?,
                pr_number: r.get(4)?,
                pr_url: r.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

enum Session {
    /// Restart through the backoff path.
    Restart,
    /// Stop the loop (stop requested or fenced).
    Exit,
}

pub(super) fn run_forge_watch_loop(p: ForgeWatchParams) {
    let (min_backoff, max_backoff) = p.backoff_bounds;
    let max_backoff = max_backoff.max(min_backoff);
    let mut backoff = min_backoff;
    let mut last_startup_error: Option<String> = None;
    let mut set_tracked_failures: u32 = 0;
    let mut escalated = false;
    let db_path = p.db.clone();
    let log = |line: String| p.log_sink.log(line);

    while !is_watch_stopped(&p.stop_signal) {
        if p.fenced.load(Ordering::SeqCst) {
            break;
        }
        let tracked = match desired_tracked(&db_path, &p.repo_root) {
            Ok(t) => t,
            Err(err) => {
                log(format!(
                    "[ab up] [forge] failed to read tracked builds: {err:#}"
                ));
                if wait_watch_interruptible(&p.stop_signal, backoff) {
                    break;
                }
                continue;
            }
        };
        let stderr_sink = p.log_sink.clone();
        let stderr_cb: Arc<dyn Fn(String) + Send + Sync> = Arc::new(move |line: String| {
            stderr_sink.log(format!(
                "[ab up] [forge-adapter stderr] {}",
                ForgeText(&line)
            ));
        });
        let handle = match ForgeWatchHandle::start(
            &p.repo_root,
            &p.config,
            tracked.clone(),
            DEFAULT_RPC_TIMEOUT,
            Some(stderr_cb),
            Some(&p.stop_flag),
        ) {
            Ok(h) => h,
            Err(err) => {
                // A stop during the handshake is not a startup failure.
                if err.downcast_ref::<SessionStopped>().is_some()
                    || is_watch_stopped(&p.stop_signal)
                {
                    break;
                }
                if let Some(unsup) = err.downcast_ref::<ForgeWatchUnsupportedError>() {
                    log(format!(
                        "[ab up] warning: {unsup}; forge push events disabled (use `ab merge complete` after upstream merges)"
                    ));
                    wait_until_watch_stopped(&p.stop_signal);
                    break;
                }
                let msg = format!("{err:#}");
                if last_startup_error.as_deref() != Some(msg.as_str()) {
                    log(format!(
                        "[ab up] warning: forge adapter watch failed to start: {} (retrying with backoff)",
                        ForgeText(&msg)
                    ));
                    last_startup_error = Some(msg);
                }
                if wait_watch_interruptible(&p.stop_signal, backoff) {
                    break;
                }
                backoff = backoff.saturating_mul(2).min(max_backoff);
                continue;
            }
        };
        last_startup_error = None;
        let name = handle.init_info().name.clone();
        log(format!(
            "[ab up] forge adapter watch connected ({} v{}, provider={}, tracking {} build(s))",
            ForgeText(&name),
            ForgeText(&handle.init_info().version),
            p.config.forge.provider,
            tracked.len()
        ));
        let connected_at = Instant::now();
        let outcome = run_session(
            &p,
            &handle,
            &name,
            tracked,
            &db_path,
            &mut set_tracked_failures,
            &mut escalated,
        );
        handle.stop();
        match outcome {
            Session::Exit => return,
            Session::Restart => {
                if is_watch_stopped(&p.stop_signal) {
                    return;
                }
                backoff = if connected_at.elapsed() >= p.reset_after {
                    min_backoff
                } else {
                    backoff.saturating_mul(2).min(max_backoff)
                };
                if wait_watch_interruptible(&p.stop_signal, backoff) {
                    return;
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_session(
    p: &ForgeWatchParams,
    handle: &ForgeWatchHandle,
    name: &str,
    mut applied: Vec<TrackedBuild>,
    db_path: &Path,
    failures: &mut u32,
    escalated: &mut bool,
) -> Session {
    let log = |line: String| p.log_sink.log(line);
    let mut diag = DiagState::default();
    let mut seen_proto = std::collections::HashSet::new();
    let mut board: Option<Board> = Board::open(db_path).ok();
    let mut last_sync = Instant::now();
    let mut force_sync = false;
    loop {
        if is_watch_stopped(&p.stop_signal) {
            return Session::Exit;
        }
        if p.fenced.load(Ordering::SeqCst) {
            log("[ab up] fenced: skipped (forge watch); stopping".to_string());
            return Session::Exit;
        }
        // Tracked-set sync (B4): `applied` changes only on an acknowledged set_tracked.
        if force_sync || last_sync.elapsed() >= TRACKED_SYNC_INTERVAL {
            force_sync = false;
            last_sync = Instant::now();
            match desired_tracked(db_path, &p.repo_root) {
                Ok(desired) if desired != applied => {
                    match handle.set_tracked(desired.clone(), ack_timeout(), &p.stop_flag) {
                        Ok(_) => {
                            applied = desired;
                            *failures = 0;
                            *escalated = false;
                        }
                        Err(SetTrackedError::Call(
                            crate::adapter_host::WatchCallError::Stopped,
                        )) => {
                            return Session::Exit;
                        }
                        Err(err) => {
                            *failures += 1;
                            log(format!(
                                "[ab up] warning: forge adapter `{}` watch.set_tracked failed: {} (restarting watch with the full tracked set)",
                                ForgeText(name),
                                ForgeText(&format!("{err:?}"))
                            ));
                            if *failures >= SET_TRACKED_ESCALATE_AFTER && !*escalated {
                                *escalated = true;
                                let body = format!(
                                    "Forge adapter `{}` keeps rejecting `watch.set_tracked`: {}; PR events for new/changed builds may be missed until fixed.",
                                    ForgeText(name),
                                    ForgeText(&format!("{err:?}"))
                                );
                                if let Ok(mut b) = Board::open(db_path) {
                                    let _ = b.post_guarded(
                                        Some(&p.holder),
                                        "escalations",
                                        &body,
                                        PostOptions::default(),
                                    );
                                }
                            }
                            return Session::Restart;
                        }
                    }
                }
                Ok(_) => {}
                Err(err) => log(format!("[ab up] [forge] tracked sync failed: {err:#}")),
            }
        }
        match handle.events().recv_timeout(Duration::from_millis(100)) {
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if !is_watch_stopped(&p.stop_signal) {
                    log(format!(
                        "[ab up] warning: forge adapter `{}` event stream disconnected; restarting",
                        ForgeText(name)
                    ));
                }
                return Session::Restart;
            }
            Ok(ForgeWatchItem::Disconnected {
                exit_code,
                stderr_tail,
            }) => {
                if is_watch_stopped(&p.stop_signal) {
                    return Session::Exit;
                }
                let tail = if stderr_tail.is_empty() {
                    String::new()
                } else {
                    format!("; stderr tail: {}", ForgeText(&stderr_tail.join(" | ")))
                };
                log(format!(
                    "[ab up] warning: forge adapter `{}` exited unexpectedly (exit_code={exit_code:?}){tail}; restarting",
                    ForgeText(name)
                ));
                return Session::Restart;
            }
            Ok(ForgeWatchItem::ProtocolError(msg)) => {
                if seen_proto.len() > 256 {
                    seen_proto.clear();
                }
                if seen_proto.insert(msg.clone()) {
                    log(format!(
                        "[ab up] [forge:{}] protocol error: {}",
                        ForgeText(name),
                        ForgeText(&msg)
                    ));
                }
            }
            Ok(ForgeWatchItem::Event(event)) => {
                if board.is_none() {
                    board = Board::open(db_path).ok();
                }
                let Some(b) = board.as_mut() else {
                    continue;
                };
                let ctx = RouteCtx {
                    repo_root: &p.repo_root,
                    config: &p.config,
                    guard: Some(&p.holder),
                    adapter_name: name,
                    nudge: p.nudge.as_ref(),
                    log: &log,
                };
                match route_event(b, &ctx, &mut diag, &event) {
                    Ok(RouteOutcome::Fenced) => {
                        log(format!(
                            "[ab up] fenced: skipped (forge {}); stopping forge watch",
                            event.method()
                        ));
                        return Session::Exit;
                    }
                    Ok(_) => {}
                    Err(err) => {
                        log(format!(
                            "[ab up] [forge:{}] failed to route {}: {err:#}",
                            ForgeText(name),
                            event.method()
                        ));
                        board = None;
                    }
                }
                force_sync = true;
            }
        }
    }
}
