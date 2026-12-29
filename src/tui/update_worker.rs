//! Off-thread update jobs for Mission Control ([ADR 021] §2/§4): running a
//! deterministic upgrade (filing only on escalation) and requesting a `now` restart.
//!
//! Filing is serialized across cooperating TUIs on the same Board by an exclusive `flock` on
//! `.autobuild/locks/upgrade-ticket.lock` (the [`crate::worktree_lock`] primitive), held for the
//! whole re-check → create → mirror sequence. `Service::ticket_create` completes the adapter
//! create RPC **and** the mirror upsert before it returns, so a waiting filer's re-check always
//! sees the new ticket. No SQLite transaction is open while the lock is held.
//!
//! [ADR 021]: ../../docs/decisions/021-update-alerts-and-restart.md

use crate::restart::LaunchContext;
use crate::upgrade::{
    self, Outcome, UpgradeContext, UpgradeOptions, UpgradeReport, detect::InstallMethod,
    restart_handoff,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};

use crate::board::Ticket;
use crate::service::Service;
use crate::updates::AvailableUpdate;
use crate::worktree_lock::{self, LockDiag, WorktreeLock, describe_holder};

use super::update::{
    UpdateJobDone, UpdateJobResult, highest_open_upgrade, upgrade_ticket_body, upgrade_ticket_title,
};

/// How long a filer waits for another session's filing: above the 30 s adapter create RPC
/// timeout plus adapter startup.
pub const UPGRADE_TICKET_LOCK_WAIT: Duration = Duration::from_secs(60);
/// Sleep between refused lock attempts.
const UPGRADE_TICKET_LOCK_POLL: Duration = Duration::from_millis(50);
/// How long quitting waits for an in-flight job before detaching it.
pub(crate) const EXIT_DRAIN_LIMIT: Duration = Duration::from_secs(10);
/// Poll interval of [`UpdateWorker::drain`].
const DRAIN_POLL: Duration = Duration::from_millis(25);
/// The substring of `Service::restart`'s error when no `ab up` holds the supervisor lease.
const NO_SUPERVISOR_ERROR: &str = "no `ab up` supervisor is running";

/// `.autobuild/locks/upgrade-ticket.lock`, next to `board.db`.
pub fn upgrade_ticket_lock_path(repo_root: &Path) -> PathBuf {
    crate::config::state_dir(repo_root)
        .join("locks")
        .join("upgrade-ticket.lock")
}

/// What a filing did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileOutcome {
    Filed(Box<Ticket>),
    /// An upgrade ticket (any version) was already open; the highest one, as the re-check
    /// read it, so a caller can show it before its own snapshot catches up.
    AlreadyOpen {
        ticket: Box<Ticket>,
        version: String,
    },
}

fn noop_refused(_attempt: u32) {}
fn noop_locked() {}

/// Test seam for [`file_upgrade_ticket_for_tests`]; production always uses
/// [`FilingHooks::NONE`].
#[doc(hidden)]
pub struct FilingHooks<'a> {
    /// Called after each real `flock` refusal with the 0-based attempt index (never on `Err`).
    pub on_lock_refused: &'a dyn Fn(u32),
    /// Called after the lock is acquired, before the re-check.
    pub after_lock: &'a dyn Fn(),
}

impl FilingHooks<'static> {
    pub const NONE: Self = Self {
        on_lock_refused: &noop_refused,
        after_lock: &noop_locked,
    };
}

/// Files `Upgrade Autobuild to <update.version>` as `svc`'s actor with status `ready`, unless
/// an upgrade ticket is already open (then [`FileOutcome::AlreadyOpen`]). Waits up to
/// [`UPGRADE_TICKET_LOCK_WAIT`] for another session's filing.
pub fn file_upgrade_ticket(
    svc: &Service,
    repo_root: &Path,
    current: &str,
    update: &AvailableUpdate,
) -> Result<FileOutcome> {
    file_upgrade_ticket_inner(
        svc,
        repo_root,
        current,
        update,
        UPGRADE_TICKET_LOCK_WAIT,
        &FilingHooks::NONE,
        "",
    )
}

/// [`file_upgrade_ticket`] with an explicit lock wait and hooks (tests only).
#[doc(hidden)]
pub fn file_upgrade_ticket_for_tests(
    svc: &Service,
    repo_root: &Path,
    current: &str,
    update: &AvailableUpdate,
    lock_wait: Duration,
    hooks: &FilingHooks<'_>,
) -> Result<FileOutcome> {
    file_upgrade_ticket_inner(svc, repo_root, current, update, lock_wait, hooks, "")
}

fn file_upgrade_ticket_inner(
    svc: &Service,
    repo_root: &Path,
    current: &str,
    update: &AvailableUpdate,
    lock_wait: Duration,
    hooks: &FilingHooks<'_>,
    context: &str,
) -> Result<FileOutcome> {
    // Unsupported platforms keep the pre-lock behaviour (see `worktree_lock::supported`).
    let lock = if worktree_lock::supported() {
        let lock = acquire_upgrade_ticket_lock(repo_root, &update.version, lock_wait, hooks)?;
        (hooks.after_lock)();
        Some(lock)
    } else {
        None
    };

    // INVARIANT: `lock` stays held across the re-check, the create and its synchronous mirror.
    {
        let board = svc.open_board()?;
        let tickets = board.list_tickets(None)?;
        let builds = board.list_builds(true)?;
        if let Some(open) = highest_open_upgrade(&tickets, &builds) {
            return Ok(FileOutcome::AlreadyOpen {
                ticket: Box::new(open.ticket.clone()),
                version: open.version(),
            });
        }
    }
    // Returns only after the adapter create RPC and the mirror upsert (or the local insert and
    // its `#intake` announcement) have finished.
    let ticket = svc.ticket_create(
        &upgrade_ticket_title(&update.version),
        &(upgrade_ticket_body(current, update) + context),
        "ready",
        None,
    )?;
    let mut ticket = ticket;
    ticket.id = svc.open_board()?.tracker_id(&ticket.id)?;
    drop(lock);
    Ok(FileOutcome::Filed(Box::new(ticket)))
}

fn acquire_upgrade_ticket_lock(
    repo_root: &Path,
    version: &str,
    lock_wait: Duration,
    hooks: &FilingHooks<'_>,
) -> Result<WorktreeLock> {
    let path = upgrade_ticket_lock_path(repo_root);
    let start = Instant::now();
    let mut attempt: u32 = 0;
    loop {
        if let Some(lock) = WorktreeLock::try_acquire_path_within(&path, Duration::ZERO)? {
            lock.mark_in_process(&format!("upgrade-ticket|{version}"));
            return Ok(lock);
        }
        (hooks.on_lock_refused)(attempt);
        let waited = start.elapsed();
        if waited >= lock_wait {
            let diag = std::fs::read(&path)
                .ok()
                .and_then(|raw| serde_json::from_slice::<LockDiag>(&raw).ok());
            bail!(
                "another Autobuild session is filing the upgrade ticket ({}); try again",
                describe_holder(diag.as_ref())
            );
        }
        thread::sleep(UPGRADE_TICKET_LOCK_POLL.min(lock_wait - waited));
        attempt = attempt.saturating_add(1);
    }
}

/// `ab restart --now` as `svc`'s actor, mapped to a job result.
pub(crate) fn request_restart_now(svc: &Service, version: Option<&str>) -> UpdateJobResult {
    let reason = match version {
        Some(v) => format!("restart to {v} from Mission Control"),
        None => "restart from Mission Control".to_string(),
    };
    match svc.restart(true, false, Some(&reason)) {
        Ok(_) => UpdateJobResult::RestartRequested,
        Err(err) => {
            let msg = format!("{err:#}");
            if msg.contains(NO_SUPERVISOR_ERROR) {
                UpdateJobResult::NoSupervisor
            } else {
                UpdateJobResult::RestartFailed(msg)
            }
        }
    }
}

/// One admitted update job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UpdateJob {
    RunUpgrade {
        id: u64,
        current: String,
        update: Arc<AvailableUpdate>,
        retry: Option<String>,
    },
    RequestRestartNow {
        id: u64,
        version: Option<String>,
    },
}

impl UpdateJob {
    fn id(&self) -> u64 {
        match self {
            Self::RunUpgrade { id, .. } | Self::RequestRestartNow { id, .. } => *id,
        }
    }

    /// The result reported when the job could not run or its thread panicked.
    fn failure(&self, msg: &str) -> UpdateJobResult {
        match self {
            Self::RunUpgrade { .. } => UpdateJobResult::UpgradeFailed(msg.to_string()),
            Self::RequestRestartNow { .. } => UpdateJobResult::RestartFailed(msg.to_string()),
        }
    }

    fn run(
        self,
        repo_root: &Path,
        runner: &Runner,
        input: &AtomicBool,
        fixture: bool,
    ) -> UpdateJobDone {
        if fixture {
            thread::sleep(Duration::from_millis(900));
            return UpdateJobDone {
                id: self.id(),
                result: match self {
                    Self::RunUpgrade { update, .. } => UpdateJobResult::BinaryUpgraded {
                        version: update.version.clone(),
                        warning: None,
                    },
                    Self::RequestRestartNow { .. } => UpdateJobResult::NoSupervisor,
                },
            };
        }
        let id = self.id();
        // The same explicit `user` service `TuiDataLoader::post_channel_message` uses.
        let svc = match Service::for_repo(repo_root.to_path_buf(), "user".to_string(), None) {
            Ok(svc) => svc,
            Err(err) => {
                return UpdateJobDone {
                    id,
                    result: self.failure(&format!("{err:#}")),
                };
            }
        };
        let result = match self {
            Self::RunUpgrade {
                current,
                update,
                retry,
                ..
            } => {
                if let Some(context) = retry {
                    file_escalation(&svc, &current, &update, context)
                } else {
                    let run = || {
                        let opts = UpgradeOptions {
                            version: Some(semver::Version::parse(&update.version)?),
                            dry_run: false,
                            no_restart: true,
                        };
                        let report = runner(&opts)?;
                        route_report(&svc, &current, &update, report, input)
                    };
                    run().unwrap_or_else(|err| UpdateJobResult::UpgradeFailed(format!("{err:#}")))
                }
            }
            Self::RequestRestartNow { version, .. } => {
                request_restart_now(&svc, version.as_deref())
            }
        };
        UpdateJobDone { id, result }
    }
}

type Runner = dyn Fn(&UpgradeOptions) -> Result<UpgradeReport> + Send + Sync;

fn file_escalation(
    svc: &Service,
    current: &str,
    update: &AvailableUpdate,
    context: String,
) -> UpdateJobResult {
    match file_upgrade_ticket_inner(
        svc,
        &svc.repo_root,
        current,
        update,
        UPGRADE_TICKET_LOCK_WAIT,
        &FilingHooks::NONE,
        &context,
    ) {
        Ok(FileOutcome::Filed(ticket)) => UpdateJobResult::Filed(ticket),
        Ok(FileOutcome::AlreadyOpen { ticket, version }) => {
            UpdateJobResult::AlreadyOpen { ticket, version }
        }
        Err(err) => UpdateJobResult::FileFailed {
            error: format!("{err:#}"),
            context,
        },
    }
}

fn request_when_quiet(svc: &Service, version: &str, input: &AtomicBool) -> Result<()> {
    let board = svc.open_board()?;
    let rows = board.live_restart_rows()?;
    if rows.restart_request.is_some() {
        return Ok(());
    }
    let decision = restart_handoff::decide(
        false,
        rows.supervisor_runtime.is_some(),
        board.list_running_turns()?.len(),
        restart_handoff::may_restart(svc),
        &svc.actor,
    );
    if decision == restart_handoff::Decision::Request && !input.load(Ordering::SeqCst) {
        svc.restart(
            false,
            false,
            Some(&format!("upgrade to {version} from Mission Control")),
        )?;
    }
    Ok(())
}

fn route_report(
    svc: &Service,
    current: &str,
    update: &AvailableUpdate,
    mut r: UpgradeReport,
    input: &AtomicBool,
) -> Result<UpdateJobResult> {
    use UpdateJobResult as Job;
    let version = update.version.clone();
    let mut details = r.reason.take().unwrap_or_default();
    if let Some(p) = &r.mechanical {
        if !p.head_sha.is_empty() {
            details.push_str(&format!("\nBranch {} at {}", p.branch, p.head_sha));
        }
        if let Some(number) = p.pr_number {
            details.push_str(&format!("\nPR #{number}"));
        }
        if let Some(url) = &p.pr_url {
            details.push_str(&format!(" {url}"));
        }
    }
    if let Some(pin) = &r.repo_pinned
        && matches!(r.outcome, Outcome::ManualRequired | Outcome::BranchReady)
    {
        details.push_str(&format!("\n{}", pin.next.join("\n")));
    }
    if !r.warnings.is_empty() {
        details.push_str(&format!("\n{}", r.warnings.join("\n")));
    }
    let result = match r.outcome {
        Outcome::EscalateTier2 => file_escalation(svc, current, update, format!("\n{details}\n")),
        Outcome::ManualRequired => {
            let path = match &r.install {
                InstallMethod::Manual { exe, .. } => exe.as_ref(),
                InstallMethod::Homebrew { exe, .. } | InstallMethod::Standalone { exe, .. } => {
                    Some(exe)
                }
                InstallMethod::RepoPinnedNpm(pin) => Some(&pin.package_dir),
                InstallMethod::GlobalNpm { anchor, .. } => Some(anchor),
            };
            Job::ManualRequired {
                path: path
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "Unknown executable".into()),
                reason: details,
                command_hint: r.manual_command,
            }
        }
        Outcome::BranchReady => Job::BranchReady(details),
        Outcome::PrOpen => {
            let Some(p) = r.mechanical else {
                anyhow::bail!("Missing upgrade PR details. Check the forge.")
            };
            let (Some(number), Some(url)) =
                (p.pr_number, p.pr_url.filter(|url| !url.trim().is_empty()))
            else {
                anyhow::bail!(
                    "Missing PR number or URL for {}. Check the forge.",
                    p.branch
                )
            };
            Job::MechanicalPrOpened {
                number,
                url,
                version: p.version,
                warning: warning(r.warnings),
            }
        }
        Outcome::AlreadyCurrent => Job::AlreadyCurrent {
            version: r.installed_version,
            warning: warning(r.warnings),
        },
        Outcome::Planned => anyhow::bail!("Upgrade returned a plan without installing it"),
        Outcome::Upgraded => {
            anyhow::ensure!(
                r.target_version.as_ref() == Some(&version),
                "Unexpected upgrade target"
            );
            if matches!(r.install, InstallMethod::RepoPinnedNpm(_)) {
                if r.restart.is_none()
                    && r.mechanical
                        .as_ref()
                        .is_some_and(|p| p.sync_status.as_deref() == Some("pending"))
                {
                    return Ok(Job::SyncPending(details));
                }
                anyhow::ensure!(
                    r.restart.is_some()
                        || r.mechanical
                            .as_ref()
                            .is_some_and(|p| p.sync_status.as_deref() == Some("done")),
                    "Dependency sync unconfirmed. Check the checkout."
                );
            } else if let Err(e) = request_when_quiet(svc, &version, input) {
                r.warnings.push(format!("Restart request failed: {e:#}"));
            }
            Job::BinaryUpgraded {
                version,
                warning: warning(r.warnings),
            }
        }
    };
    Ok(result)
}

fn warning(warnings: Vec<String>) -> Option<String> {
    (!warnings.is_empty()).then(|| warnings.join(" · "))
}

/// Where admitted update jobs go: the live worker, or a recorder in tests. Headless rendering
/// never submits (it only shows the admitted job).
pub(crate) trait UpdateJobSink {
    fn publish_input(&self, _app: &super::App) {}
    fn submit(&mut self, job: UpdateJob);
}

/// Test sink: records jobs without running them.
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct RecordingUpdateJobs {
    pub jobs: Vec<UpdateJob>,
}

#[cfg(test)]
impl UpdateJobSink for RecordingUpdateJobs {
    fn submit(&mut self, job: UpdateJob) {
        self.jobs.push(job);
    }
}

/// How [`UpdateWorker::drain`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DrainOutcome {
    /// Nothing was in flight.
    Idle,
    /// Every job finished within the limit.
    Finished,
    /// The limit passed; these threads were detached.
    TimedOut { detached: usize },
}

struct JobThread {
    handle: JoinHandle<()>,
    /// Reported if the thread ends without sending its result (a panic).
    job_id: u64,
    failure: UpdateJobResult,
}

/// Runs each update job on its own `ab-update-action` thread and collects the results.
pub(crate) struct UpdateWorker {
    repo_root: PathBuf,
    runner: Arc<Runner>,
    input: Arc<AtomicBool>,
    supervisor_input: Option<Arc<AtomicBool>>,
    fixture: bool,
    tx: Sender<UpdateJobDone>,
    rx: Receiver<UpdateJobDone>,
    threads: Vec<JobThread>,
}

impl UpdateWorker {
    pub(crate) fn new(
        repo_root: PathBuf,
        launch: LaunchContext,
        fixture: bool,
        supervisor_input: Option<Arc<AtomicBool>>,
    ) -> Self {
        let main = repo_root.clone();
        let worktree = (!fixture)
            .then(|| crate::git::worktree_toplevel(&launch.cwd).ok())
            .flatten();
        let runner = Arc::new(move |opts: &UpgradeOptions| {
            let ctx = UpgradeContext {
                launch: &launch,
                main_root: Some(&main),
                worktree_root: worktree.as_deref(),
            };
            let mut r =
                upgrade::run_real(&ctx, opts, upgrade::EscalationRoute::MissionControlTicket)?;
            if let InstallMethod::Manual { exe, .. } = &mut r.install
                && exe.is_none()
            {
                exe.clone_from(&launch.exe);
            }
            Ok(r)
        });
        let (tx, rx) = mpsc::channel();
        Self {
            repo_root,
            runner,
            input: Arc::default(),
            supervisor_input,
            fixture,
            tx,
            rx,
            threads: Vec::new(),
        }
    }

    /// Finished results (including synthesized failures for panicked threads).
    pub(crate) fn poll(&mut self) -> Vec<UpdateJobDone> {
        let mut out: Vec<UpdateJobDone> = self.rx.try_iter().collect();
        out.extend(self.reap_finished());
        out
    }

    pub(crate) fn busy(&self) -> bool {
        !self.threads.is_empty()
    }

    /// Joins every finished thread (never an unfinished one). A thread that panicked never sent
    /// its result, so a failure is returned in its place.
    fn reap_finished(&mut self) -> Vec<UpdateJobDone> {
        let mut failures = Vec::new();
        let mut i = 0;
        while i < self.threads.len() {
            if self.threads[i].handle.is_finished() {
                let t = self.threads.swap_remove(i);
                if t.handle.join().is_err() {
                    failures.push(UpdateJobDone {
                        id: t.job_id,
                        result: t.failure,
                    });
                }
            } else {
                i += 1;
            }
        }
        failures
    }

    /// Waits up to `limit` for in-flight jobs, joining only finished threads, then detaches the
    /// rest. Best effort: a filing still running past the limit can leave a ticket created
    /// upstream but not yet mirrored (the ticket watch mirrors it on its next pass).
    pub(crate) fn drain(&mut self, limit: Duration) -> DrainOutcome {
        if self.threads.is_empty() {
            return DrainOutcome::Idle;
        }
        let deadline = Instant::now() + limit;
        loop {
            let _ = self.reap_finished();
            if self.threads.is_empty() {
                return DrainOutcome::Finished;
            }
            let now = Instant::now();
            if now >= deadline {
                let detached = self.threads.len();
                self.threads.clear();
                return DrainOutcome::TimedOut { detached };
            }
            thread::sleep(DRAIN_POLL.min(deadline - now));
        }
    }

    /// Pushes a raw thread for drain tests.
    #[cfg(test)]
    fn spawn_for_tests(&mut self, f: impl FnOnce() + Send + 'static) {
        self.threads.push(JobThread {
            handle: thread::spawn(f),
            job_id: 0,
            failure: UpdateJobResult::UpgradeFailed("test".into()),
        });
    }
}

impl UpdateJobSink for UpdateWorker {
    fn publish_input(&self, app: &super::App) {
        if let Some(flag) = &self.supervisor_input {
            flag.store(app.has_unsent_draft(), Ordering::SeqCst);
        }
        self.input
            .store(app.has_non_update_input(), Ordering::SeqCst);
    }

    fn submit(&mut self, job: UpdateJob) {
        let job_id = job.id();
        let failure = job.failure("the update job ended unexpectedly");
        let tx = self.tx.clone();
        let root = self.repo_root.clone();
        let runner = self.runner.clone();
        let input = self.input.clone();
        let fixture = self.fixture;
        let spawned = thread::Builder::new()
            .name("ab-update-action".to_string())
            .spawn({
                let job = job.clone();
                move || {
                    let _ = tx.send(job.run(&root, runner.as_ref(), &input, fixture));
                }
            });
        match spawned {
            Ok(handle) => self.threads.push(JobThread {
                handle,
                job_id,
                failure,
            }),
            Err(err) => {
                let _ = self.tx.send(UpdateJobDone {
                    id: job_id,
                    result: job.failure(&format!("could not start the update job: {err}")),
                });
            }
        }
    }
}

#[cfg(test)]
#[path = "update_worker_tests.rs"]
mod tests;
