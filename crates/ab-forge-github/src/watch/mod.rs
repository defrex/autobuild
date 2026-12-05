//! The conditional PR watcher (forge.md §6.2).
//!
//! - [`shared`]: session tokens, binding incarnations and the publication
//!   fence shared by the server loop and the poller thread.
//! - [`engine`]: the per-build state machine (`apply_tracked`, `poll_cycle`).
//! - [`diag`]: outage / rate-limit / auth episodes and the schedule.

pub mod diag;
pub mod engine;
pub mod shared;

use std::sync::Arc;
use std::thread::{self, JoinHandle};

use engine::Watcher;
use shared::{Publisher, WatchShared};

/// The poller loop: snapshot → `apply_tracked` → `poll_cycle` → wait. Exits
/// once the session's token is cancelled or superseded.
pub fn run_loop(shared: &WatchShared, publ: &dyn Publisher, watcher: &mut Watcher) {
    let token = watcher.token().clone();
    loop {
        let Some((snapshot, seq)) = shared.snapshot(&token) else {
            return;
        };
        watcher.apply_tracked(snapshot);
        let outcome = watcher.poll_cycle(publ);
        if outcome.stop || !shared.wait(&token, seq, outcome.min_delay, outcome.next_delay) {
            return;
        }
    }
}

/// Spawns a detached poller thread for one session (threads are not joined;
/// process exit reaps them).
pub fn spawn(shared: Arc<WatchShared>, mut watcher: Watcher) -> JoinHandle<()> {
    thread::Builder::new()
        .name(format!("ab-forge-watch-{}", watcher.token().id))
        .spawn(move || run_loop(&shared, shared.as_ref(), &mut watcher))
        .expect("spawn the watch thread")
}
