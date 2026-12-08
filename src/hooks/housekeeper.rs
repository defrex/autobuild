//! `ab-hooks-housekeeper` (runtime.md §1 "Command hooks"): the only place cursor rows are
//! deleted and journal rows are pruned.
//!
//! The manager sends [`HkRequest`]s over a channel and drains [`HkReply`]s with `try_recv`, so the
//! supervisor tick never waits on this thread. Every DB call runs under [`hook_db_call`].

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use crate::board::Board;
use crate::board::hooks::event_ts;

use super::db::{HookDbError, hook_db_call, hook_open};
use super::{Clock, HookLog, HookTiming, StopToken};

/// A retirement target: a hook name and the incarnation its last worker observed (`None` deletes
/// by name).
pub type RetireTarget = (String, Option<String>);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HkRequest {
    /// List `(hook, incarnation)` of every cursor row.
    Inventory { id: u64 },
    /// Delete exactly these cursor rows, in one guarded transaction.
    Retire { id: u64, targets: Vec<RetireTarget> },
    /// Wake the thread to exit.
    Stop,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HkReply {
    Inventory {
        id: u64,
        result: Result<Vec<(String, String)>, String>,
    },
    /// Per-target outcome; a refused or failed transaction marks every target `false`.
    Retire {
        id: u64,
        results: Vec<(String, bool)>,
    },
}

/// Test gate run before each request is executed (may block until released).
pub type HkGate = Arc<dyn Fn(&HkRequest) + Send + Sync>;

pub struct HousekeeperParams {
    pub db_path: PathBuf,
    pub holder: String,
    pub stop: StopToken,
    pub requests: Receiver<HkRequest>,
    pub replies: Sender<HkReply>,
    pub timing: HookTiming,
    pub clock: Arc<dyn Clock>,
    pub log: HookLog,
    pub gate: Option<HkGate>,
}

struct Housekeeper {
    p: HousekeeperParams,
    board: Option<Board>,
    next_prune: Instant,
}

impl Housekeeper {
    fn log(&self, msg: impl AsRef<str>) {
        (self.p.log)(format!("[ab up] hooks housekeeper: {}", msg.as_ref()));
    }

    fn board(&mut self) -> Result<&mut Board, HookDbError> {
        if self.board.is_none() {
            self.board = Some(hook_open(&self.p.db_path, &self.p.stop)?);
        }
        Ok(self.board.as_mut().expect("opened above"))
    }

    fn call<T>(
        &mut self,
        op: impl FnOnce(&mut Board) -> anyhow::Result<T>,
    ) -> Result<T, HookDbError> {
        let stop = self.p.stop.clone();
        let board = self.board()?;
        let res = hook_db_call(board, &stop, op);
        if matches!(res, Err(HookDbError::Other(_))) {
            // Reopen next time (a broken connection never sticks).
            self.board = None;
        }
        res
    }

    fn handle(&mut self, req: HkRequest) -> Option<HkReply> {
        if let Some(gate) = &self.p.gate {
            gate(&req);
        }
        match req {
            HkRequest::Stop => None,
            HkRequest::Inventory { id } => {
                let result = self
                    .call(|b| b.list_hook_cursor_identities())
                    .map_err(|e| e.to_string());
                if let Err(e) = &result {
                    self.log(format!("cursor inventory failed: {e} (will retry)"));
                }
                Some(HkReply::Inventory { id, result })
            }
            HkRequest::Retire { id, targets } => {
                let holder = self.p.holder.clone();
                let res = self.call(|b| b.retire_hook_cursors_guarded(&targets, Some(&holder)));
                let ok = match res {
                    Ok(Some(_)) => true,
                    Ok(None) => {
                        self.log("cursor retirement refused (supervisor lease lost)");
                        false
                    }
                    Err(e) => {
                        self.log(format!("cursor retirement failed: {e} (will retry)"));
                        false
                    }
                };
                Some(HkReply::Retire {
                    id,
                    results: targets.into_iter().map(|(n, _)| (n, ok)).collect(),
                })
            }
        }
    }

    fn prune(&mut self) {
        let cutoff = event_ts(
            self.p.clock.now_utc()
                - chrono::Duration::from_std(self.p.timing.prune_age)
                    .unwrap_or_else(|_| chrono::Duration::hours(1)),
        );
        let batch = self.p.timing.prune_batch;
        loop {
            if self.p.stop.is_set() {
                return;
            }
            match self.call(|b| b.prune_board_events_batch(&cutoff, batch)) {
                Ok(n) => {
                    if n < batch {
                        break;
                    }
                }
                Err(HookDbError::Stopped) => return,
                Err(e) => {
                    self.log(format!(
                        "pruning the event journal failed: {e} (will retry)"
                    ));
                    break;
                }
            }
        }
    }

    fn run(mut self) {
        loop {
            if self.p.stop.is_set() {
                return;
            }
            let wait = self
                .next_prune
                .saturating_duration_since(self.p.clock.now_instant())
                .min(self.p.timing.wait_slice.max(Duration::from_millis(1)));
            match self.p.requests.recv_timeout(wait) {
                Ok(req) => {
                    if self.p.stop.is_set() {
                        return;
                    }
                    if let Some(reply) = self.handle(req)
                        && self.p.replies.send(reply).is_err()
                    {
                        return;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            if self.p.clock.now_instant() >= self.next_prune {
                self.prune();
                self.next_prune = self.p.clock.now_instant() + self.p.timing.prune_every;
            }
        }
    }
}

/// The housekeeper thread body.
pub fn run_housekeeper(p: HousekeeperParams) {
    let next_prune = p.clock.now_instant() + p.timing.prune_every;
    Housekeeper {
        p,
        board: None,
        next_prune,
    }
    .run();
}
