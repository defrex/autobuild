#![cfg(unix)]
//! F20 (T-63, T-84): a CLI `ab merge complete` and a Supervisor `event.pr_merged` both reach the
//! finalization commit point at the same time; exactly one commits, and exactly one executor
//! runs the post-merge steps (one set of notices).
//!
//! The event path does not execute inline: `route_pr_merged` commits the landing and nudges the
//! Supervisor finalizer thread, which then claims `finalize:<slug>` in a separate transaction
//! (forge.md §5.1.3). After the shared barrier releases there are two independent races, one
//! for the commit CAS and one for the claim, and either side may win each. The CLI's result is
//! therefore classified exhaustively ([`CliOutcome`]) and cross-checked against the durable
//! journal, whose `source` identifies the **commit** winner only (never the claim owner):
//!
//! | class | exit | already_finalized | resumed | finalization_complete | journal source |
//! | :--- | :--- | :--- | :--- | :--- | :--- |
//! | `RanAfterCommit` | 0 | F | F | any | `merge_complete` |
//! | `RanResumed` | 0 | F | T | any | `forge_event` |
//! | `FinalizedElsewhere` | 0 | T | F | T | either |
//! | `ResumedFinalizedElsewhere` | 0 | T | T | T | `forge_event` |
//! | `LostClaim` | ≠0, "in progress (claimant finalize\|…)" | | | | either |
//!
//! The single-owner invariant (journal completes, exactly one `Merged` notice per channel) is
//! asserted independently of the class. The deterministic `LostClaim` path lives in
//! `tests/finalize_race_cli_loser.rs`.
//!
//! This test sets the process-wide `AB_TEST_FINALIZE_PAUSE_AT` hook (debug builds), so it lives
//! in its own test binary where no other test can hit the pause.

use std::process::Output;
use std::thread;
use std::time::Duration;

use autobuild::board::finalize::BuildFinalization;

mod support;

#[path = "support/finalize_race_fixture.rs"]
mod fixture;

use fixture::{MERGED_SHA, PAUSE_ENV, RaceGuard, barrier_entries, paused, release, wait_until};

/// Every valid shape of the CLI's result (see the module table).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CliOutcome {
    /// A3: the CLI committed and ran the steps under its own claim.
    RanAfterCommit,
    /// B3: the event committed; the CLI resumed the incomplete journal under its own claim.
    RanResumed,
    /// A1 / C: another executor (the Supervisor) had already completed every step.
    FinalizedElsewhere,
    /// B1: the CLI saw an incomplete journal, but it completed before the CLI's executor read.
    ResumedFinalizedElsewhere,
    /// A2 / B2: the Supervisor finalizer held the claim; the CLI ran nothing and failed cleanly.
    LostClaim,
}

const MERGE_COMPLETE: &str = "merge_complete";
const FORGE_EVENT: &str = "forge_event";

/// Classifies the CLI result against the journal; panics with full context on any shape the
/// product does not document.
fn classify(out: &Output, journal: &BuildFinalization) -> CliOutcome {
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let source = journal.source.as_str();
    let ctx = || {
        format!(
            "cli {:?}\nstdout: {stdout}\nstderr: {stderr}\njournal: {journal:#?}",
            out.status
        )
    };
    assert!(
        source == MERGE_COMPLETE || source == FORGE_EVENT,
        "unexpected journal source\n{}",
        ctx()
    );
    if !out.status.success() {
        assert!(
            stdout.trim().is_empty(),
            "a losing CLI prints nothing\n{}",
            ctx()
        );
        assert!(
            stderr.contains("finalization of `feat` is in progress (claimant finalize|"),
            "the only valid failure is losing the claim to the Supervisor finalizer\n{}",
            ctx()
        );
        assert!(
            !stderr.contains("finalize-cli|"),
            "the CLI conflicted with itself\n{}",
            ctx()
        );
        eprintln!("T84 outcome=LostClaim source={source}");
        return CliOutcome::LostClaim;
    }

    let v: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("exit 0 with non-JSON stdout ({e})\n{}", ctx()));
    let flag = |k: &str| {
        v[k].as_bool()
            .unwrap_or_else(|| panic!("missing bool `{k}`\n{}", ctx()))
    };
    let (af, rs, fc) = (
        flag("already_finalized"),
        flag("resumed"),
        flag("finalization_complete"),
    );
    assert_eq!(v["build"]["status"], "merged", "{}", ctx());
    assert_eq!(v["merged_sha"], MERGED_SHA, "{}", ctx());
    let class = match (af, rs, fc) {
        (true, _, false) => panic!(
            "already_finalized is only reported for a complete journal\n{}",
            ctx()
        ),
        (false, false, _) => {
            assert_eq!(
                source,
                MERGE_COMPLETE,
                "a CLI that ran steps without resuming must have committed\n{}",
                ctx()
            );
            CliOutcome::RanAfterCommit
        }
        (false, true, _) => {
            assert_eq!(
                source,
                FORGE_EVENT,
                "a CLI that resumed lost the commit\n{}",
                ctx()
            );
            CliOutcome::RanResumed
        }
        (true, false, true) => CliOutcome::FinalizedElsewhere,
        (true, true, true) => {
            assert_eq!(
                source,
                FORGE_EVENT,
                "a CLI that resumed lost the commit\n{}",
                ctx()
            );
            CliOutcome::ResumedFinalizedElsewhere
        }
    };
    eprintln!(
        "T84 outcome={class:?} source={source} fc={fc} cleanup_deferred={}",
        v["cleanup_deferred"]
    );
    class
}

#[test]
fn concurrent_cli_and_event_finalization_single_owner() {
    let fx = fixture::setup();
    // Commit-point barrier for both executors.
    let pause = fx.barrier("pause");
    let spec = format!("before_commit:{}", pause.display());
    // SAFETY: set before any thread of this (single-test) binary reads it.
    unsafe { std::env::set_var(PAUSE_ENV, &spec) };

    let mut guard = RaceGuard::new(vec![pause.clone()]);
    guard.spawn_supervisor(&fx.root);
    guard.spawn_child(fx.merge_complete_cmd().env(PAUSE_ENV, &spec));
    fx.write_pr_merged_event();

    assert!(
        wait_until(Duration::from_secs(30), || paused(&pause) == 2),
        "both executors must reach the commit point: {:?}",
        barrier_entries(&pause)
    );
    release(&pause);

    let out = guard.wait_child(Duration::from_secs(60));
    // Whichever side won the commit CAS wrote the journal row (its `source` is immutable), and
    // the CLI only exits after its own CAS, so the row exists by now.
    let journal = fx
        .journal()
        .expect("a finalization journal after the commit race");
    let class = classify(&out, &journal);

    // Single-owner invariant, independent of the class.
    assert!(
        wait_until(Duration::from_secs(30), || {
            fx.build().status == "merged" && fx.journal().is_some_and(|j| j.is_complete())
        }),
        "finalization must complete ({class:?}): {:#?}",
        fx.journal()
    );
    // Let the supervisor settle any retry before counting.
    thread::sleep(Duration::from_millis(500));
    guard.finish();
    assert_eq!(
        fx.notice_counts(),
        (1, 1),
        "exactly one set of `Merged` notices ({class:?})"
    );
    assert!(fx.journal().unwrap().completed_at.is_some());
}
