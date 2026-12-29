//! `HookManager` (runtime.md §1 "Command hooks", lifecycle): the supervisor-owned slot state
//! machine. [`HookManager::sync`] runs every tick and performs no DB I/O and no blocking join:
//! only in-memory transitions, stop requests, joins of already-finished threads, `try_recv` of
//! housekeeper replies, channel sends and thread spawns.
//!
//! Cursor rows are deleted only through explicit retirement targets `(name, incarnation)`. A
//! target for `name` exists (pending or outstanding) only while `name`'s slot is
//! [`SlotState::AwaitingSweep`], and such a slot never starts a worker until its own target is
//! acked, so no delete can race a live worker of the same name, and a target never names another
//! hook.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::config::{Config, HookConfig};

use super::housekeeper::{
    HkGate, HkReply, HkRequest, HousekeeperParams, RetireTarget, run_housekeeper,
};
use super::worker::{WorkerExit, WorkerParams, run_worker};
use super::{Backoff, Clock, HookLog, HookTiming, StopToken, SystemClock};

/// What a spawner needs to start one worker.
#[derive(Clone)]
pub struct SpawnRequest {
    pub child: Option<crate::context::Child>,
    pub name: String,
    pub cfg: HookConfig,
    pub holder: String,
    pub stop: StopToken,
}

/// Starts worker threads (a seam: tests substitute gated mock workers).
pub trait WorkerSpawner: Send {
    fn spawn(&self, req: SpawnRequest) -> std::io::Result<JoinHandle<WorkerExit>>;
}

/// The production spawner: one `ab-hook-<name>` thread running [`run_worker`].
pub struct ThreadSpawner {
    pub repo_root: PathBuf,
    pub db_path: PathBuf,
    pub fenced: Arc<AtomicBool>,
    pub timing: HookTiming,
    pub clock: Arc<dyn Clock>,
    pub log: HookLog,
}

impl WorkerSpawner for ThreadSpawner {
    fn spawn(&self, req: SpawnRequest) -> std::io::Result<JoinHandle<WorkerExit>> {
        let params = WorkerParams {
            name: req.name.clone(),
            cfg: req.cfg,
            child: req.child,
            repo_root: self.repo_root.clone(),
            db_path: self.db_path.clone(),
            holder: req.holder,
            fenced: Arc::clone(&self.fenced),
            stop: req.stop,
            timing: self.timing.clone(),
            clock: Arc::clone(&self.clock),
            log: Arc::clone(&self.log),
        };
        thread::Builder::new()
            .name(format!("ab-hook-{}", req.name))
            .spawn(move || run_worker(params))
    }
}

struct WorkerHandle {
    handle: JoinHandle<WorkerExit>,
    stop: StopToken,
}

enum Slot {
    Running {
        child: Option<Box<crate::context::Child>>,
        cfg: HookConfig,
        worker: WorkerHandle,
        /// The restart delay that preceded this worker (doubles on the next failure).
        backoff: Option<Duration>,
    },
    Retiring {
        worker: WorkerHandle,
    },
    AwaitingSweep {
        target: Option<String>,
        acked: bool,
    },
    Backoff {
        until: Instant,
        delay: Duration,
    },
}

/// Observable slot state (tests, diagnostics).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlotState {
    Running,
    Retiring,
    AwaitingSweep { target: Option<String>, acked: bool },
    Backoff,
}

enum Inventory {
    Needed {
        not_before: Instant,
        backoff: Backoff,
    },
    Outstanding {
        id: u64,
        backoff: Backoff,
    },
    Done,
}

struct HousekeeperHandle {
    handle: JoinHandle<()>,
    stop: StopToken,
    tx: Sender<HkRequest>,
    rx: Receiver<HkReply>,
}

/// The supervisor's hook lifecycle owner.
pub struct HookManager {
    pub(crate) children: BTreeMap<String, crate::context::Child>,
    db_path: PathBuf,
    log: HookLog,
    timing: HookTiming,
    clock: Arc<dyn Clock>,
    spawner: Box<dyn WorkerSpawner>,
    slots: BTreeMap<String, Slot>,
    desired: BTreeMap<String, HookConfig>,
    housekeeper: Option<HousekeeperHandle>,
    housekeeper_gate: Option<HkGate>,
    pending_targets: BTreeMap<String, Option<String>>,
    outstanding_retire: Option<(u64, Vec<RetireTarget>)>,
    retire_not_before: Instant,
    retire_backoff: Backoff,
    inventory: Inventory,
    next_request_id: u64,
    holder: Option<String>,
    /// Every Retire request sent (tests).
    sent_retires: Vec<Vec<RetireTarget>>,
}

/// The enabled hooks of `config`.
pub fn desired_hooks(config: &Config) -> BTreeMap<String, HookConfig> {
    config
        .hooks
        .iter()
        .filter(|(_, h)| h.enabled)
        .map(|(n, h)| (n.clone(), h.clone()))
        .collect()
}

impl HookManager {
    /// The production manager.
    pub fn new(
        repo_root: PathBuf,
        db_path: PathBuf,
        fenced: Arc<AtomicBool>,
        log: HookLog,
    ) -> Self {
        let timing = HookTiming::default();
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let spawner = ThreadSpawner {
            repo_root,
            db_path: db_path.clone(),
            fenced,
            timing: timing.clone(),
            clock: Arc::clone(&clock),
            log: Arc::clone(&log),
        };
        Self::with_parts(db_path, log, timing, clock, Box::new(spawner))
    }

    /// A manager with explicit timing, clock and spawner (tests).
    pub fn with_parts(
        db_path: PathBuf,
        log: HookLog,
        timing: HookTiming,
        clock: Arc<dyn Clock>,
        spawner: Box<dyn WorkerSpawner>,
    ) -> Self {
        let now = clock.now_instant();
        let req_backoff = Backoff::new(timing.request_backoff_min, timing.request_backoff_max);
        Self {
            db_path,
            log,
            clock,
            spawner,
            children: BTreeMap::new(),
            slots: BTreeMap::new(),
            desired: BTreeMap::new(),
            housekeeper: None,
            housekeeper_gate: None,
            pending_targets: BTreeMap::new(),
            outstanding_retire: None,
            retire_not_before: now,
            retire_backoff: req_backoff,
            inventory: Inventory::Needed {
                not_before: now,
                backoff: req_backoff,
            },
            next_request_id: 1,
            holder: None,
            sent_retires: Vec::new(),
            timing,
        }
    }

    /// Installs a gate run by the housekeeper before each request (tests).
    pub fn set_housekeeper_gate(&mut self, gate: HkGate) {
        self.housekeeper_gate = Some(gate);
    }

    fn log(&self, msg: impl AsRef<str>) {
        (self.log)(format!("[ab up] {}", msg.as_ref()));
    }

    fn now(&self) -> Instant {
        self.clock.now_instant()
    }

    fn request_id(&mut self) -> u64 {
        let id = self.next_request_id;
        self.next_request_id += 1;
        id
    }

    /// One non-blocking reconciliation pass against `config` (see the module docs). Does nothing
    /// without a held lease or while fenced.
    pub fn sync(&mut self, config: &Config, holder: Option<&str>, fenced: bool) {
        self.sync_desired(desired_hooks(config), holder, fenced);
    }

    /// [`HookManager::sync`] with an explicit desired set.
    pub fn sync_desired(
        &mut self,
        desired: BTreeMap<String, HookConfig>,
        holder: Option<&str>,
        fenced: bool,
    ) {
        let Some(holder) = holder else {
            return;
        };
        if fenced {
            return;
        }
        self.holder = Some(holder.to_string());
        self.desired = desired;
        self.ensure_housekeeper();
        self.drain_replies();
        self.maybe_send_inventory();
        let names: BTreeSet<String> = self
            .slots
            .keys()
            .chain(self.desired.keys())
            .cloned()
            .collect();
        for name in names {
            self.step(&name);
        }
        self.maybe_send_retire();
    }

    fn ensure_housekeeper(&mut self) {
        if let Some(hk) = &self.housekeeper
            && hk.handle.is_finished()
        {
            let hk = self.housekeeper.take().expect("checked above");
            if hk.handle.join().is_err() {
                self.log("hooks housekeeper panicked; restarting it");
            }
            // Requests it never answered are reissued.
            if let Some((_, targets)) = self.outstanding_retire.take() {
                for (n, inc) in targets {
                    self.pending_targets.insert(n, inc);
                }
            }
            if let Inventory::Outstanding { backoff, .. } = self.inventory {
                self.inventory = Inventory::Needed {
                    not_before: self.now(),
                    backoff,
                };
            }
        }
        if self.housekeeper.is_some() {
            return;
        }
        let Some(holder) = self.holder.clone() else {
            return;
        };
        let (req_tx, req_rx) = mpsc::channel();
        let (rep_tx, rep_rx) = mpsc::channel();
        let stop = StopToken::new();
        let params = HousekeeperParams {
            db_path: self.db_path.clone(),
            holder,
            stop: stop.clone(),
            requests: req_rx,
            replies: rep_tx,
            timing: self.timing.clone(),
            clock: Arc::clone(&self.clock),
            log: Arc::clone(&self.log),
            gate: self.housekeeper_gate.clone(),
        };
        match thread::Builder::new()
            .name("ab-hooks-housekeeper".to_string())
            .spawn(move || run_housekeeper(params))
        {
            Ok(handle) => {
                self.housekeeper = Some(HousekeeperHandle {
                    handle,
                    stop,
                    tx: req_tx,
                    rx: rep_rx,
                });
            }
            Err(err) => self.log(format!(
                "warning: failed to spawn the hooks housekeeper (will retry): {err}"
            )),
        }
    }

    fn drain_replies(&mut self) {
        let mut replies = Vec::new();
        if let Some(hk) = &self.housekeeper {
            while let Ok(r) = hk.rx.try_recv() {
                replies.push(r);
            }
        }
        for reply in replies {
            match reply {
                HkReply::Inventory { id, result } => self.on_inventory(id, result),
                HkReply::Retire { id, results } => self.on_retire_ack(id, results),
            }
        }
    }

    fn on_inventory(&mut self, id: u64, result: Result<Vec<(String, String)>, String>) {
        let Inventory::Outstanding {
            id: want,
            mut backoff,
        } = self.inventory
        else {
            return;
        };
        if want != id {
            return;
        }
        match result {
            Ok(rows) => {
                // Decided now, against the current slots and desired set: a name with a slot or
                // in `desired` is owned by a worker (or about to be resumed) and never targeted.
                for (name, incarnation) in rows {
                    if self.slots.contains_key(&name) || self.desired.contains_key(&name) {
                        continue;
                    }
                    self.log(format!(
                        "retiring the cursor of hook `{name}` (no longer configured)"
                    ));
                    self.slots.insert(
                        name.clone(),
                        Slot::AwaitingSweep {
                            target: Some(incarnation.clone()),
                            acked: false,
                        },
                    );
                    self.pending_targets.insert(name, Some(incarnation));
                }
                self.inventory = Inventory::Done;
            }
            Err(_) => {
                let delay = backoff.next_delay();
                self.inventory = Inventory::Needed {
                    not_before: self.now() + delay,
                    backoff,
                };
            }
        }
    }

    fn on_retire_ack(&mut self, id: u64, results: Vec<(String, bool)>) {
        let Some((want, targets)) = self.outstanding_retire.take() else {
            return;
        };
        if want != id {
            self.outstanding_retire = Some((want, targets));
            return;
        }
        let ok: BTreeMap<String, bool> = results.into_iter().collect();
        let mut any_failed = false;
        for (name, incarnation) in targets {
            if ok.get(&name).copied().unwrap_or(false) {
                if let Some(Slot::AwaitingSweep { acked, .. }) = self.slots.get_mut(&name) {
                    *acked = true;
                }
            } else {
                any_failed = true;
                self.pending_targets.insert(name, incarnation);
            }
        }
        if any_failed {
            let delay = self.retire_backoff.next_delay();
            self.retire_not_before = self.now() + delay;
        } else {
            self.retire_backoff.reset();
        }
    }

    fn maybe_send_inventory(&mut self) {
        let Inventory::Needed {
            not_before,
            backoff,
        } = self.inventory
        else {
            return;
        };
        if self.now() < not_before {
            return;
        }
        let id = self.request_id();
        let Some(hk) = &self.housekeeper else {
            return;
        };
        if hk.tx.send(HkRequest::Inventory { id }).is_ok() {
            self.inventory = Inventory::Outstanding { id, backoff };
        }
    }

    fn maybe_send_retire(&mut self) {
        if self.outstanding_retire.is_some()
            || self.pending_targets.is_empty()
            || self.now() < self.retire_not_before
            || self.housekeeper.is_none()
        {
            return;
        }
        let mut targets: Vec<RetireTarget> = Vec::new();
        for (name, inc) in std::mem::take(&mut self.pending_targets) {
            // Defensive: the invariant says this always holds.
            if matches!(
                self.slots.get(&name),
                Some(Slot::AwaitingSweep { acked: false, .. })
            ) {
                targets.push((name, inc));
            } else {
                self.log(format!(
                    "error: dropped a retirement target for hook `{name}` whose slot is not awaiting a sweep"
                ));
            }
        }
        if targets.is_empty() {
            return;
        }
        let id = self.request_id();
        let hk = self.housekeeper.as_ref().expect("checked above");
        if hk
            .tx
            .send(HkRequest::Retire {
                id,
                targets: targets.clone(),
            })
            .is_ok()
        {
            self.sent_retires.push(targets.clone());
            self.outstanding_retire = Some((id, targets));
        } else {
            for (n, inc) in targets {
                self.pending_targets.insert(n, inc);
            }
        }
    }

    fn start(&mut self, name: &str, cfg: HookConfig, backoff: Option<Duration>) {
        let Some(holder) = self.holder.clone() else {
            return;
        };
        let stop = StopToken::new();
        let child = self.children.get(name).cloned();
        let req = SpawnRequest {
            child: child.clone(),
            name: name.to_string(),
            cfg: cfg.clone(),
            holder,
            stop: stop.clone(),
        };
        match self.spawner.spawn(req) {
            Ok(handle) => {
                self.slots.insert(
                    name.to_string(),
                    Slot::Running {
                        child: child.map(Box::new),
                        cfg,
                        worker: WorkerHandle { handle, stop },
                        backoff,
                    },
                );
            }
            Err(err) => {
                let delay = self.next_slot_delay(backoff);
                self.log(format!(
                    "warning: failed to start hook `{name}` (retrying in {delay:?}): {err}"
                ));
                self.slots.insert(
                    name.to_string(),
                    Slot::Backoff {
                        until: self.now() + delay,
                        delay,
                    },
                );
            }
        }
    }

    fn next_slot_delay(&self, prev: Option<Duration>) -> Duration {
        prev.map_or(self.timing.slot_backoff_min, |d| {
            (d * 2).min(self.timing.slot_backoff_max)
        })
    }

    fn sweep(&mut self, name: &str, target: Option<String>) {
        self.slots.insert(
            name.to_string(),
            Slot::AwaitingSweep {
                target: target.clone(),
                acked: false,
            },
        );
        self.pending_targets.insert(name.to_string(), target);
    }

    fn step(&mut self, name: &str) {
        let desired = self.desired.get(name).cloned();
        let Some(slot) = self.slots.remove(name) else {
            // 1. Desired with no slot: start (resuming any existing cursor).
            if let Some(cfg) = desired {
                self.start(name, cfg, None);
            }
            return;
        };
        match slot {
            Slot::Running {
                child,
                cfg,
                worker,
                backoff,
            } => {
                if desired.as_ref() != Some(&cfg) || child.as_deref() != self.children.get(name) {
                    // 1b / 2. Changed or no longer desired: stop, and decide at quiescence.
                    worker.stop.request_stop(None);
                    self.slots
                        .insert(name.to_string(), Slot::Retiring { worker });
                } else if worker.handle.is_finished() {
                    // The worker exited on its own (cursor gone, error): restart after a delay.
                    let delay = self.next_slot_delay(backoff);
                    match worker.handle.join() {
                        Ok(exit) => self.log(format!(
                            "hook `{name}` worker exited ({:?}); restarting in {delay:?}",
                            exit.reason
                        )),
                        Err(_) => self.log(format!(
                            "error: hook `{name}` worker panicked; restarting in {delay:?}"
                        )),
                    }
                    self.slots.insert(
                        name.to_string(),
                        Slot::Backoff {
                            until: self.now() + delay,
                            delay,
                        },
                    );
                } else {
                    self.slots.insert(
                        name.to_string(),
                        Slot::Running {
                            child,
                            cfg,
                            worker,
                            backoff,
                        },
                    );
                }
            }
            Slot::Retiring { worker } => {
                if !worker.handle.is_finished() {
                    self.slots
                        .insert(name.to_string(), Slot::Retiring { worker });
                    return;
                }
                // 3. Quiescence: decide against the desired set as it is now.
                match worker.handle.join() {
                    Ok(exit) => match desired {
                        Some(cfg) => self.start(name, cfg, None),
                        None => self.sweep(name, exit.incarnation),
                    },
                    Err(_) => {
                        let delay = self.timing.slot_backoff_min;
                        self.log(format!(
                            "error: hook `{name}` worker panicked while stopping; retrying in {delay:?}"
                        ));
                        self.slots.insert(
                            name.to_string(),
                            Slot::Backoff {
                                until: self.now() + delay,
                                delay,
                            },
                        );
                    }
                }
            }
            Slot::AwaitingSweep { target, acked } => {
                // 4. No start until this name's own target is acked.
                if !acked {
                    self.slots
                        .insert(name.to_string(), Slot::AwaitingSweep { target, acked });
                } else if let Some(cfg) = desired {
                    self.start(name, cfg, None);
                }
            }
            Slot::Backoff { until, delay } => {
                if self.now() < until {
                    self.slots
                        .insert(name.to_string(), Slot::Backoff { until, delay });
                } else if let Some(cfg) = desired {
                    self.start(name, cfg, Some(delay));
                } else {
                    // The last worker's incarnation is unknown: retire by name (no worker lives).
                    self.sweep(name, None);
                }
            }
        }
    }

    /// Signals every worker and the housekeeper to stop, bounded by `hard_deadline`. Never waits.
    pub fn request_stop_all(&self, hard_deadline: Option<Instant>) {
        for slot in self.slots.values() {
            if let Slot::Running { worker, .. } | Slot::Retiring { worker } = slot {
                worker.stop.request_stop(hard_deadline);
            }
        }
        if let Some(hk) = &self.housekeeper {
            hk.stop.request_stop(hard_deadline);
            let _ = hk.tx.send(HkRequest::Stop);
        }
    }

    /// Joins every hook thread by `deadline` (after [`HookManager::request_stop_all`]). A thread
    /// still running at the deadline is a bug: it is logged at error level and detached. Returns
    /// whether every thread was joined.
    pub fn join_all(&mut self, deadline: Instant) -> bool {
        let mut handles: Vec<(String, JoinHandle<()>)> = Vec::new();
        let mut workers: Vec<(String, JoinHandle<WorkerExit>)> = Vec::new();
        for (name, slot) in std::mem::take(&mut self.slots) {
            if let Slot::Running { worker, .. } | Slot::Retiring { worker } = slot {
                workers.push((name, worker.handle));
            }
        }
        if let Some(hk) = self.housekeeper.take() {
            handles.push(("housekeeper".to_string(), hk.handle));
        }
        let all_finished = || {
            workers.iter().all(|(_, h)| h.is_finished())
                && handles.iter().all(|(_, h)| h.is_finished())
        };
        while !all_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        let mut ok = true;
        for (name, h) in workers {
            if h.is_finished() {
                let _ = h.join();
            } else {
                ok = false;
                self.log(format!(
                    "error: hook `{name}` thread did not finish before the drain deadline; detaching it"
                ));
            }
        }
        for (name, h) in handles {
            if h.is_finished() {
                let _ = h.join();
            } else {
                ok = false;
                self.log(format!(
                    "error: hooks {name} thread did not finish before the drain deadline; detaching it"
                ));
            }
        }
        ok
    }

    /// Current slot states (tests, diagnostics).
    pub fn slot_states(&self) -> BTreeMap<String, SlotState> {
        self.slots
            .iter()
            .map(|(n, s)| {
                let st = match s {
                    Slot::Running { .. } => SlotState::Running,
                    Slot::Retiring { .. } => SlotState::Retiring,
                    Slot::AwaitingSweep { target, acked } => SlotState::AwaitingSweep {
                        target: target.clone(),
                        acked: *acked,
                    },
                    Slot::Backoff { .. } => SlotState::Backoff,
                };
                (n.clone(), st)
            })
            .collect()
    }

    /// Pending (unsent) retirement targets (tests).
    pub fn pending_targets(&self) -> BTreeMap<String, Option<String>> {
        self.pending_targets.clone()
    }

    /// The outstanding retire request's targets (tests).
    pub fn outstanding_retire(&self) -> Option<Vec<RetireTarget>> {
        self.outstanding_retire.as_ref().map(|(_, t)| t.clone())
    }

    /// Every retire request sent so far (tests).
    pub fn sent_retires(&self) -> &[Vec<RetireTarget>] {
        &self.sent_retires
    }

    /// Whether the startup inventory has been processed (tests).
    pub fn inventory_done(&self) -> bool {
        matches!(self.inventory, Inventory::Done)
    }

    /// Checks the retirement invariant: every pending or outstanding target's slot is an
    /// unacked `AwaitingSweep` (tests).
    pub fn invariant_holds(&self) -> bool {
        let outstanding = self
            .outstanding_retire
            .iter()
            .flat_map(|(_, t)| t.iter().map(|(n, _)| n));
        self.pending_targets
            .keys()
            .chain(outstanding)
            .all(|n| matches!(self.slots.get(n), Some(Slot::AwaitingSweep { .. })))
    }
}

#[cfg(test)]
mod tests;
