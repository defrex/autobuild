#![cfg(unix)]
//! T-84: deterministic "CLI loses the claim" path of the finalization race (forge.md §5.1.3).
//!
//! `event.pr_merged` commits the landing and nudges the Supervisor finalizer, which claims
//! `finalize:<slug>` in a separate transaction. A concurrent `ab merge complete` that reaches
//! its executor while the finalizer holds the claim must fail cleanly with "finalization …
//! is in progress", write nothing, and leave the finalizer to run every step exactly once.
//!
//! The `AB_TEST_FINALIZE_PAUSE_AT` debug hook is read per process, so the in-process Supervisor
//! pauses at `before_cleanup` (after taking the claim, before any step effect) while the CLI
//! child pauses at `before_commit` (after reading the build unmerged). This binary sets the
//! process-wide hook, so it must stay its own test binary.

use std::time::{Duration, Instant};

mod support;

#[path = "support/finalize_race_fixture.rs"]
mod fixture;

use fixture::{PAUSE_ENV, RaceGuard, barrier_entries, paused, release, wait_until};

/// Unrenewed `finalize:<slug>` claim TTL is 120s; stay well below it while the claim is paused.
const CLAIM_PAUSE_BUDGET: Duration = Duration::from_secs(60);

#[test]
fn cli_losing_the_claim_to_the_supervisor_finalizer_fails_cleanly_and_writes_nothing() {
    let fx = fixture::setup();
    let sup_dir = fx.barrier("sup");
    let cli_dir = fx.barrier("cli");
    // SAFETY: set before any thread of this (single-test) binary reads it.
    unsafe { std::env::set_var(PAUSE_ENV, format!("before_cleanup:{}", sup_dir.display())) };

    let mut guard = RaceGuard::new(vec![cli_dir.clone(), sup_dir.clone()]);
    // 1. Supervisor (pauses at `before_cleanup`, holding the claim).
    guard.spawn_supervisor(&fx.root);

    // 2. The CLI reads the build unmerged and pauses at its commit CAS.
    guard.spawn_child(
        fx.merge_complete_cmd()
            .env(PAUSE_ENV, format!("before_commit:{}", cli_dir.display())),
    );
    assert!(
        wait_until(Duration::from_secs(15), || paused(&cli_dir) == 1),
        "CLI must reach its commit point: {:?}",
        barrier_entries(&cli_dir)
    );

    // 3. The event commits, nudges the finalizer, which claims and pauses before cleanup.
    fx.write_pr_merged_event();
    assert!(
        wait_until(Duration::from_secs(15), || paused(&sup_dir) == 1),
        "Supervisor finalizer must claim and pause before cleanup: {:?} (journal {:#?})",
        barrier_entries(&sup_dir),
        fx.journal()
    );
    let claim_paused_at = Instant::now();

    // 4. Snapshot A: landed by the event, nothing run yet, claim held by the Supervisor.
    assert_eq!(fx.build().status, "merged");
    let snapshot_a = fx.journal().expect("event committed the journal");
    assert_eq!(snapshot_a.source, "forge_event");
    assert!(snapshot_a.completed_at.is_none(), "{snapshot_a:#?}");
    assert_eq!(snapshot_a.cleanup_state, "pending", "{snapshot_a:#?}");
    let holder_a = fx.claim_holder().expect("finalize:feat claim is held");
    assert!(
        holder_a.starts_with("finalize|"),
        "the Supervisor finalizer holds the claim: {holder_a}"
    );
    assert_eq!(fx.notice_counts(), (0, 0));
    assert!(guard.child_running(), "the CLI is still paused");

    // 5. Release the CLI: its CAS finds the build merged, its executor finds the claim held.
    release(&cli_dir);
    let out = guard.wait_child(Duration::from_secs(20));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "a CLI losing the claim must fail: {stdout}"
    );
    assert!(stdout.trim().is_empty(), "stdout: {stdout}");
    assert!(
        stderr.contains("finalization of `feat` is in progress (claimant finalize|"),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains(&holder_a),
        "the error names the holding claimant ({holder_a}): {stderr}"
    );

    // 6. Snapshot B == snapshot A: the loser wrote nothing, and neither stole nor released the
    //    claim (same holder token, so the lease also has not expired).
    assert_eq!(fx.journal().as_ref(), Some(&snapshot_a));
    assert_eq!(fx.claim_holder().as_deref(), Some(holder_a.as_str()));
    assert_eq!(fx.notice_counts(), (0, 0));

    // 7. The claim was paused well inside its unrenewed TTL.
    assert!(
        claim_paused_at.elapsed() < CLAIM_PAUSE_BUDGET,
        "claim paused {:?}; the 120s TTL could have expired",
        claim_paused_at.elapsed()
    );

    // 8. Release the finalizer: it runs every step exactly once, then releases its claim. The
    //    journal completes inside the notices step tx, but the claim is released in a later,
    //    separate tx (after `run_steps` returns), so wait for both rather than assuming one
    //    implies the other.
    release(&sup_dir);
    assert!(
        wait_until(Duration::from_secs(30), || {
            fx.journal().is_some_and(|j| j.is_complete())
                && fx.claim_holder().as_deref() != Some(holder_a.as_str())
        }),
        "the Supervisor finalizer completes and releases its claim ({holder_a}): \
         holder {:?}, journal {:#?}",
        fx.claim_holder(),
        fx.journal()
    );
    // Notices post in the same tx that completes the journal.
    assert_eq!(fx.notice_counts(), (1, 1), "exactly one set of notices");

    // 9. A retry gets the documented `already_finalized` outcome.
    let mut retry = fx.merge_complete_cmd();
    retry.env_remove(PAUSE_ENV);
    guard.spawn_child(&mut retry);
    let out = guard.wait_child(Duration::from_secs(20));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "retry: {stdout} {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("retry JSON");
    assert_eq!(v["already_finalized"], true, "{v}");
    assert_eq!(v["resumed"], false, "{v}");
    assert_eq!(v["finalization_complete"], true, "{v}");
    assert_eq!(v["build"]["status"], "merged", "{v}");

    // 10. Stop and join the Supervisor (re-raising a Supervisor panic), then re-check.
    guard.finish();
    assert_eq!(fx.notice_counts(), (1, 1));
}
