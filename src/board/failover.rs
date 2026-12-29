//! Atomic failure transitions for reactive coordinator turns (ADR 009).
//!
//! Each outcome is ONE `BEGIN IMMEDIATE` transaction covering the turn-run finish (the ownership
//! check that makes the transition idempotent), override writes, wake requeue/completion, the
//! cooldown timer + fallback hold, the durable `#general` / `#escalations` notice, and the
//! holder-checked turn-lease release. Before commit the Board is exactly "turn still running".

use anyhow::{Context, Result};
use chrono::Utc;
use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use super::hooks::ExplicitEventSource;
use super::overrides::{
    is_system_director_override, override_notice_options, rfc3339_plus_seconds,
    runner_override_rev_counter,
};
use super::{Board, PostOptions, RunnerOverride, TurnUsage};
use crate::config::{DirectorFallbackConfig, MAX_LEASE_TTL_SECONDS, ResolvedRoleRunner};
use crate::runner_overrides::{
    EffectiveRunner, RunnerSource, SYSTEM_SET_BY, describe_runner, format_duration_short,
};
use crate::stream::fenced_block;

/// Note on the one-shot cooldown timer set when the Director gives up.
pub const DIRECTOR_COOLDOWN_TIMER_NOTE: &str =
    "Director fallback cooldown elapsed — retrying Director";

/// Current [`DirectorLaunchFacts`] format version.
pub const DIRECTOR_LAUNCH_FACTS_VERSION: u32 = 1;

/// Launch facts of a reactive Director turn, persisted as versioned JSON in
/// `turn_runs.director_launch` inside the launch transaction (T-58). Recovery and `ab build
/// reconcile` rebuild the launch capture and the `[director.fallback]` / cooldown snapshot from
/// them, so a recovered failed Director turn gets the same Superseded / FailedOver / GaveUp
/// transition as a live completion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectorLaunchFacts {
    pub v: u32,
    pub runner: String,
    pub model: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    /// The full selected override row (post-activation). `RunnerSource` is derived from it.
    pub selected_override: Option<RunnerOverride>,
    /// Revision of the `director` scope captured with the selection.
    pub scope_rev: i64,
    /// `[director.fallback]` snapshotted at launch.
    pub fallback: Option<DirectorFallbackConfig>,
    /// `fallback_cooldown_seconds` snapshotted at launch.
    pub cooldown_seconds: u64,
}

impl DirectorLaunchFacts {
    pub fn new(
        effective: &EffectiveRunner,
        fallback: Option<&DirectorFallbackConfig>,
        cooldown_seconds: u64,
    ) -> Self {
        Self {
            v: DIRECTOR_LAUNCH_FACTS_VERSION,
            runner: effective.runner.runner.clone(),
            model: effective.runner.model.clone(),
            args: effective.runner.args.clone(),
            selected_override: effective.selected_override.clone(),
            scope_rev: effective.scope_rev,
            fallback: fallback.cloned(),
            cooldown_seconds,
        }
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("DirectorLaunchFacts serializes")
    }

    /// Fail-soft parse: `None` for malformed JSON, an unknown version, or facts the failover
    /// transaction could not apply (an empty runner, or a cooldown outside the configured
    /// `1..=MAX_LEASE_TTL_SECONDS` range, which could not produce a valid retry timestamp).
    /// Callers treat `None` as a legacy row; it is never an error, so corrupt facts cannot wedge
    /// reconciliation.
    pub fn parse(s: &str) -> Option<Self> {
        let facts: Self = serde_json::from_str(s).ok()?;
        let valid = facts.v == DIRECTOR_LAUNCH_FACTS_VERSION
            && !facts.runner.trim().is_empty()
            && facts
                .fallback
                .as_ref()
                .is_none_or(|fb| !fb.runner.trim().is_empty())
            && (1..=MAX_LEASE_TTL_SECONDS as u64).contains(&facts.cooldown_seconds);
        valid.then_some(facts)
    }

    /// Rebuilds the launch capture. `source` derives from `selected_override` exactly as
    /// [`crate::runner_overrides::apply_override`] does.
    pub fn effective(&self) -> EffectiveRunner {
        let source = match &self.selected_override {
            Some(o) => RunnerSource::Override {
                scope: o.scope.clone(),
                set_by: o.set_by.clone(),
            },
            None => RunnerSource::Config,
        };
        EffectiveRunner {
            runner: ResolvedRoleRunner {
                runner: self.runner.clone(),
                model: self.model.clone(),
                args: self.args.clone(),
            },
            source,
            selected_override: self.selected_override.clone(),
            scope_rev: self.scope_rev,
            build_overrides: Vec::new(),
            spawn_override: None,
        }
    }
}

/// Terminal facts about a finished (or failed-to-launch) turn.
#[derive(Debug, Clone, Copy)]
pub struct TurnCompletion<'a> {
    pub turn_id: &'a str,
    pub exit_code: i32,
    pub duration_ms: i64,
    pub transcript_path: Option<&'a str>,
    pub usage: Option<&'a TurnUsage>,
}

/// Inputs for [`Board::lead_turn_failed`].
#[derive(Debug, Clone, Copy)]
pub struct LeadFailure<'a> {
    pub completion: TurnCompletion<'a>,
    pub slug: &'a str,
    pub wake_ids: &'a [i64],
    pub lease_key: &'a str,
    pub lease_holder: &'a str,
    /// Full `#escalations` body (already bounded; posted with mentions suppressed).
    pub body: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeadFailureOutcome {
    Escalated {
        message_id: i64,
    },
    /// The build was `merged`/`aborted` by finish time: turn finished, wakes completed, no post.
    BuildFinished,
    AlreadyHandled,
}

/// A runner as structured hook-event data (`{runner, model, args}`); notices use
/// [`describe_runner`]'s markdown instead.
fn runner_json(runner: &str, model: Option<&str>, args: &[String]) -> serde_json::Value {
    serde_json::json!({ "runner": runner, "model": model, "args": args })
}

/// Inputs for [`Board::director_turn_failed`].
#[derive(Debug, Clone, Copy)]
pub struct DirectorFailure<'a> {
    pub completion: TurnCompletion<'a>,
    pub wake_ids: &'a [i64],
    pub lease_key: &'a str,
    pub lease_holder: &'a str,
    /// `exit N`, `timed out after Ns (exit 124)`, or `launch error: ...`.
    pub status: &'a str,
    /// The failed turn's bounded failure snippet.
    pub snippet: &'a str,
    /// For a failed fallback attempt: the primary failure snippet (from launch provenance).
    pub primary_snippet: Option<&'a str>,
    /// Launch-time capture (selected override, scope revision).
    pub launch: &'a EffectiveRunner,
    /// `[director.fallback]` snapshotted at launch.
    pub fallback: Option<&'a DirectorFallbackConfig>,
    /// `fallback_cooldown_seconds` snapshotted at launch.
    pub cooldown_seconds: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectorFailureOutcome {
    /// A human/Director changed the `director` override during the turn: wakes requeued, no
    /// override written; the next dispatch runs on the current selection.
    Superseded,
    /// A pending system `director` override now points at the fallback; wakes requeued.
    FailedOver {
        replaced: Option<Box<RunnerOverride>>,
    },
    /// Notice + one-shot cooldown timer + fallback hold, all expiring at `retry_at`.
    GaveUp {
        retry_at: String,
        timer_id: String,
    },
    AlreadyHandled,
}

/// The `#escalations` body for a failed `lead:<slug>` turn (posted with mentions suppressed).
pub fn lead_failure_body(
    slug: &str,
    turn_id: &str,
    status: &str,
    transcript_rel: &str,
    snippet: &str,
) -> String {
    let mut body = format!(
        "@director Lead turn failed for build `{slug}` (turn `{turn_id}`): {status}. Transcript: `.autobuild/artifacts/{transcript_rel}`"
    );
    if !snippet.is_empty() {
        body.push_str(&format!("\n\n{}", fenced_block(snippet)));
    }
    body
}

impl Board {
    /// Finishes `turn_runs` only if it is still open. Returns `false` if it was already finished.
    pub(crate) fn finish_turn_run_if_open_tx(
        tx: &Transaction<'_>,
        c: &TurnCompletion<'_>,
        now: &str,
    ) -> Result<bool> {
        let (input, output, cached, total) = c
            .usage
            .map(|u| {
                (
                    u.input_tokens,
                    u.output_tokens,
                    u.cached_tokens,
                    u.total_tokens,
                )
            })
            .unwrap_or((None, None, None, None));
        let n = tx.execute(
            "UPDATE turn_runs
             SET ended_at = ?2, exit_code = ?3, duration_ms = ?4,
                 transcript_path = COALESCE(?5, transcript_path),
                 input_tokens = ?6, output_tokens = ?7, cached_tokens = ?8, total_tokens = ?9
             WHERE id = ?1 AND ended_at IS NULL",
            params![
                c.turn_id,
                now,
                c.exit_code,
                c.duration_ms,
                c.transcript_path,
                input,
                output,
                cached,
                total
            ],
        )?;
        Ok(n == 1)
    }

    /// Atomic outcome for a coordinator turn (`lead:<slug>` or reactive `director`) that
    /// supervisor shutdown interrupted (ADR 009; tester #772 G1). Like `Superseded` but silent:
    /// finish the turn run (ownership check), requeue the claimed wakes, and release the
    /// holder-checked turn lease. No override row, hold, timer, notice, or escalation is written,
    /// and cursors are left alone so the next `ab up` replays the same input on the same
    /// selection. Returns `false` if the turn run was already finished (nothing written).
    pub fn turn_interrupted_by_shutdown(
        &mut self,
        completion: &TurnCompletion<'_>,
        wake_ids: &[i64],
        lease_key: &str,
        lease_holder: &str,
    ) -> Result<bool> {
        let now = Utc::now().to_rfc3339();
        let tx = self.write_tx()?;
        if !Self::finish_turn_run_if_open_tx(&tx, completion, &now)? {
            return Ok(false);
        }
        Self::requeue_running_wakes_tx(&tx, wake_ids)?;
        Self::release_lease_tx(&tx, lease_key, Some(lease_holder))?;
        tx.commit()?;
        Ok(true)
    }

    /// Atomic failed-`lead` outcome: finish the turn run (ownership check), post the
    /// `#escalations` message (mentions suppressed; default routing wakes `director` with reason
    /// `lead_turn_failed`) unless the build already finished, complete the claimed wakes, and
    /// release the holder-checked turn lease.
    pub fn lead_turn_failed(&mut self, f: &LeadFailure<'_>) -> Result<LeadFailureOutcome> {
        let now = Utc::now().to_rfc3339();
        let tx = self.write_tx()?;
        if !Self::finish_turn_run_if_open_tx(&tx, &f.completion, &now)? {
            return Ok(LeadFailureOutcome::AlreadyHandled);
        }
        let outcome = Self::lead_failure_escalation_tx(&tx, f.slug, f.body)?;
        Self::complete_wakes_tx(&tx, f.wake_ids, &now)?;
        Self::release_lease_tx(&tx, f.lease_key, Some(f.lease_holder))?;
        tx.commit()?;
        Ok(outcome)
    }

    /// The failed-`lead` escalation inside `tx`: posts the `#escalations` message (mentions
    /// suppressed; default routing wakes `director` with reason `lead_turn_failed`) unless the
    /// build already finished. Shared by [`Board::lead_turn_failed`] and the T-41 completion
    /// transaction.
    pub(crate) fn lead_failure_escalation_tx(
        tx: &Transaction<'_>,
        slug: &str,
        body: &str,
    ) -> Result<LeadFailureOutcome> {
        let status: Option<String> = tx
            .query_row(
                "SELECT status FROM builds WHERE slug = ?1",
                params![slug],
                |r| r.get(0),
            )
            .optional()?;
        if matches!(status.as_deref(), Some("merged" | "aborted")) {
            return Ok(LeadFailureOutcome::BuildFinished);
        }
        let build_id: Option<String> = tx
            .query_row("SELECT id FROM builds WHERE slug=?", [slug], |r| r.get(0))
            .optional()?;
        let msg = Self::insert_message_tx(
            tx,
            "escalations",
            None,
            "system",
            body,
            &[],
            PostOptions {
                suppress_mentions: true,
                build_id: build_id.as_deref(),
                director_wake_reason: Some("lead_turn_failed"),
                ..PostOptions::default()
            },
        )?;
        Ok(LeadFailureOutcome::Escalated { message_id: msg.id })
    }

    /// Atomic failed reactive-Director outcome (`Superseded` / `FailedOver` / `GaveUp`). See
    /// [`DirectorFailureOutcome`]. Cursors are never advanced for a failed Director turn, so the
    /// next attempt replays the same unread input.
    pub fn director_turn_failed(
        &mut self,
        f: &DirectorFailure<'_>,
    ) -> Result<DirectorFailureOutcome> {
        let now_dt = Utc::now();
        let now = now_dt.to_rfc3339();
        let tx = self.write_tx()?;

        // 1. Ownership: the transition applies only while the turn run is still open.
        if !Self::finish_turn_run_if_open_tx(&tx, &f.completion, &now)? {
            return Ok(DirectorFailureOutcome::AlreadyHandled);
        }
        let outcome = Self::director_failure_tx(&tx, f, now_dt)?;
        tx.commit()?;
        Ok(outcome)
    }

    /// Steps 2–4 of [`Board::director_turn_failed`] inside `tx`, for a turn run the caller has
    /// already finished (its ownership check passed). Shared with the T-41 completion
    /// transaction. Requeues or completes `f.wake_ids` and releases the turn lease.
    pub(crate) fn director_failure_tx(
        tx: &Transaction<'_>,
        f: &DirectorFailure<'_>,
        now_dt: chrono::DateTime<Utc>,
    ) -> Result<DirectorFailureOutcome> {
        let now = now_dt.to_rfc3339();
        let turn_id = f.completion.turn_id;
        let launched_on = describe_runner(
            &f.launch.runner.runner,
            f.launch.runner.model.as_deref(),
            &f.launch.runner.args,
        );

        let id: String = tx.query_row(
            "SELECT instance_id FROM turn_runs WHERE id=?",
            [turn_id],
            |r| r.get(0),
        )?;
        let scope = id.as_str();
        // 2. Serialization: a human/Director set/clear of `director` during the turn wins.
        let rev = Self::runner_override_rev_tx(tx, scope)?;
        if rev != f.launch.scope_rev {
            let current = Self::get_runner_override_tx(tx, scope)?;
            let now_sel = match &current {
                Some(o) => format!(
                    "now {} set by `{}`",
                    describe_runner(&o.runner, o.model.as_deref(), &o.args),
                    o.set_by
                ),
                None => "now cleared".to_string(),
            };
            Self::requeue_running_wakes_tx(tx, f.wake_ids)?;
            Self::release_lease_tx(tx, f.lease_key, Some(f.lease_holder))?;
            let body = format!(
                "Director turn `{turn_id}` on {launched_on} failed ({}); the `director` runner override changed during the turn ({now_sel}) — retrying on the current selection.",
                f.status
            );
            Self::post_override_notice_tx(tx, &body, Some(scope), None)?;
            return Ok(DirectorFailureOutcome::Superseded);
        }

        let is_fallback_attempt = f.launch.is_director_fallback();
        if let Some(fb) = f.fallback
            && !is_fallback_attempt
        {
            // 3. FailedOver: write the fallback as a PENDING system override whose TTL starts at
            //    the first fallback launch.
            let replaced = Self::get_runner_override_tx(tx, scope)?;
            let ttl = i64::try_from(f.cooldown_seconds).context("cooldown out of range")?;
            let args_json = if fb.args.is_empty() {
                None
            } else {
                Some(serde_json::to_string(&fb.args)?)
            };
            let reason = format!("auto-failover: director turn {turn_id} {}", f.status);
            tx.execute(
                "INSERT INTO runner_overrides
                     (scope, runner, model, args_json, expires_at, set_by, reason, created_at,
                      source_turn_id, activated_at, pending_ttl_seconds)
                 VALUES (?9, ?1, ?2, ?3, NULL, ?4, ?5, ?6, ?7, NULL, ?8)
                 ON CONFLICT(scope) DO UPDATE SET
                     runner = excluded.runner, model = excluded.model,
                     args_json = excluded.args_json, expires_at = NULL,
                     set_by = excluded.set_by, reason = excluded.reason,
                     created_at = excluded.created_at, source_turn_id = excluded.source_turn_id,
                     activated_at = NULL, pending_ttl_seconds = excluded.pending_ttl_seconds",
                params![
                    fb.runner,
                    fb.model,
                    args_json,
                    SYSTEM_SET_BY,
                    reason,
                    now,
                    turn_id,
                    ttl,
                    scope
                ],
            )?;
            Self::bump_runner_override_rev_tx(tx, scope)?;
            Self::requeue_running_wakes_tx(tx, f.wake_ids)?;
            Self::release_lease_tx(tx, f.lease_key, Some(f.lease_holder))?;
            let mut body = format!(
                "Director turn `{turn_id}` on {launched_on} failed ({}). Director failing over to {}; cooldown {} starts when the fallback turn launches.",
                f.status,
                describe_runner(&fb.runner, fb.model.as_deref(), &fb.args),
                format_duration_short(ttl)
            );
            if let Some(prev) = &replaced {
                body.push_str(&format!(
                    " Replaced {} set by `{}`.",
                    describe_runner(&prev.runner, prev.model.as_deref(), &prev.args),
                    prev.set_by
                ));
            }
            if !f.snippet.is_empty() {
                body.push_str(&format!("\n\n{}", fenced_block(f.snippet)));
            }
            Self::post_override_notice_tx(tx, &body, Some(scope), None)?;
            Self::record_event_tx(
                tx,
                ExplicitEventSource::DirectorFailover,
                None,
                &serde_json::json!({
                    "turn_id": turn_id,
                    "status": f.status,
                    "runner": runner_json(&f.launch.runner.runner, f.launch.runner.model.as_deref(), &f.launch.runner.args),
                    "fallback": runner_json(&fb.runner, fb.model.as_deref(), &fb.args),
                    "cooldown_seconds": ttl,
                }),
            )?;
            return Ok(DirectorFailureOutcome::FailedOver {
                replaced: replaced.map(Box::new),
            });
        }

        // 4. GaveUp: one retry deadline shared by the timer, the hold, and (for a fallback
        //    attempt) the surviving launched-with system override.
        let ttl = i64::try_from(f.cooldown_seconds).context("cooldown out of range")?;
        let retry_at = rfc3339_plus_seconds(now_dt, ttl)?;
        let timer_id = Self::set_timer_tx(
            tx,
            scope,
            "general",
            DIRECTOR_COOLDOWN_TIMER_NOTE,
            &retry_at,
            &now,
        )?;
        Self::put_lease_tx(
            tx,
            &format!("{scope}:fallback-hold"),
            &format!("timer:{timer_id}"),
            &retry_at,
            &now,
        )?;
        if is_fallback_attempt
            && let Some(sel) = f
                .launch
                .selected_override
                .as_ref()
                .filter(|o| is_system_director_override(o))
        {
            // Rev is unchanged (checked above), so a surviving system row is the one launched
            // with. If expiry already pruned it, it is not recreated.
            tx.execute(
                "UPDATE runner_overrides SET expires_at = ?1
                  WHERE scope = ?5 AND set_by = 'system' AND activated_at IS NOT NULL
                    AND source_turn_id IS ?2
                    AND COALESCE((SELECT value FROM counters WHERE name = ?3), 0) = ?4",
                params![
                    retry_at,
                    sel.source_turn_id,
                    runner_override_rev_counter(scope),
                    f.launch.scope_rev,
                    scope
                ],
            )?;
        }
        Self::complete_wakes_tx(tx, f.wake_ids, &now)?;
        Self::release_lease_tx(tx, f.lease_key, Some(f.lease_holder))?;

        let mut body = format!(
            "Director is down: turn `{turn_id}` on {launched_on} failed ({}).",
            f.status
        );
        if is_fallback_attempt {
            let src = f
                .launch
                .selected_override
                .as_ref()
                .and_then(|o| o.source_turn_id.as_deref())
                .unwrap_or("?");
            body.push_str(&format!(
                " The fallback failed after the primary Director failed (turn `{src}`)."
            ));
            let primary = f.primary_snippet.unwrap_or("").trim();
            if !primary.is_empty() {
                body.push_str(&format!("\n\nPrimary failure:\n{}", fenced_block(primary)));
            }
            if !f.snippet.is_empty() {
                body.push_str(&format!(
                    "\n\nFallback failure:\n{}",
                    fenced_block(f.snippet)
                ));
            }
        } else if !f.snippet.is_empty() {
            body.push_str(&format!("\n\n{}", fenced_block(f.snippet)));
        }
        body.push_str(&format!(
            "\n\nNo automatic retry until {retry_at} (cooldown timer `{timer_id}`). Run `ab runner override {scope} --runner <runner>` or `ab runner clear {scope}` to recover early."
        ));
        Self::insert_message_tx(
            tx,
            "general",
            None,
            "system",
            &body,
            &[],
            PostOptions {
                recipient: Some(scope),
                ..override_notice_options()
            },
        )?;
        Self::record_event_tx(
            tx,
            ExplicitEventSource::DirectorGaveUp,
            None,
            &serde_json::json!({
                "turn_id": turn_id,
                "status": f.status,
                "runner": runner_json(&f.launch.runner.runner, f.launch.runner.model.as_deref(), &f.launch.runner.args),
                "fallback_attempt": is_fallback_attempt,
                "cooldown_seconds": ttl,
                "retry_at": retry_at,
            }),
        )?;
        Ok(DirectorFailureOutcome::GaveUp { retry_at, timer_id })
    }
}

#[cfg(test)]
mod tests {
    use rusqlite::types::Value;
    use tempfile::TempDir;

    use super::*;
    use crate::board::overrides::{ClearOverrides, LaunchRequest, NewRunnerOverride};
    use crate::config::ResolvedRoleRunner;

    const LEASE: &str = "turn:director";
    const HOLDER: &str = "supervisor:test";

    fn temp_board() -> (TempDir, Board) {
        let dir = TempDir::new().unwrap();
        let board = Board::open_and_init(&dir.path().join("board.db")).unwrap();
        (dir, board)
    }

    fn primary_cfg() -> ResolvedRoleRunner {
        ResolvedRoleRunner {
            runner: "sh:primary".into(),
            model: None,
            args: vec![],
        }
    }

    fn fallback_cfg() -> DirectorFallbackConfig {
        DirectorFallbackConfig {
            runner: "sh:fallback".into(),
            model: Some("fb-model".into()),
            args: vec!["--fb".into()],
        }
    }

    struct Launched {
        turn_id: String,
        wake_ids: Vec<i64>,
        effective: EffectiveRunner,
    }

    /// Claims a Director wake under the turn lease and launches a turn, as the dispatcher does.
    fn launch_director(board: &mut Board, turn_id: &str) -> Launched {
        board
            .enqueue_wake("director", "user_message", Some("general"), None)
            .unwrap();
        assert!(board.acquire_lease(LEASE, HOLDER, 3600).unwrap());
        let wake_ids = board
            .claim_wakes_for_target("director")
            .unwrap()
            .iter()
            .map(|w| w.id)
            .collect();
        let cfg = primary_cfg();
        let cap = board
            .begin_turn_launch(&LaunchRequest {
                turn_id,
                actor: "director",
                build_id: None,
                target: crate::runner_overrides::RunnerTarget::director(),
                transcript_rel: "runs/x.log",
                config_runner: &cfg,
            })
            .unwrap();
        Launched {
            turn_id: turn_id.to_string(),
            wake_ids,
            effective: cap.effective,
        }
    }

    fn fail(
        board: &mut Board,
        l: &Launched,
        fallback: Option<&DirectorFallbackConfig>,
        cooldown: u64,
        snippet: &str,
    ) -> Result<DirectorFailureOutcome> {
        board.director_turn_failed(&DirectorFailure {
            completion: TurnCompletion {
                turn_id: &l.turn_id,
                exit_code: 3,
                duration_ms: 10,
                transcript_path: None,
                usage: None,
            },
            wake_ids: &l.wake_ids,
            lease_key: LEASE,
            lease_holder: HOLDER,
            status: "exit 3",
            snippet,
            primary_snippet: Some("PRIMARY_SNIPPET"),
            launch: &l.effective,
            fallback,
            cooldown_seconds: cooldown,
        })
    }

    /// Full-row dumps of every table a transition may touch.
    fn snapshot(board: &Board) -> Vec<(String, Vec<String>)> {
        [
            "turn_runs",
            "wakes",
            "leases",
            "timers",
            "runner_overrides",
            "counters",
            "messages",
        ]
        .iter()
        .map(|t| {
            let mut stmt = board
                .conn()
                .prepare(&format!("SELECT * FROM {t} ORDER BY rowid"))
                .unwrap();
            let n = stmt.column_count();
            let rows = stmt
                .query_map([], |r| {
                    let mut cols = Vec::with_capacity(n);
                    for i in 0..n {
                        cols.push(format!("{:?}", r.get::<_, Value>(i)?));
                    }
                    Ok(cols.join("|"))
                })
                .unwrap()
                .map(Result::unwrap)
                .collect();
            (t.to_string(), rows)
        })
        .collect()
    }

    fn install_trigger(board: &Board, timing_event_table: &str) {
        board
            .conn()
            .execute_batch(&format!(
                "CREATE TEMP TRIGGER inject_fault BEFORE {timing_event_table}
                 BEGIN SELECT RAISE(ABORT, 'injected fault'); END;"
            ))
            .unwrap();
    }

    fn drop_trigger(board: &Board) {
        board
            .conn()
            .execute_batch("DROP TRIGGER temp.inject_fault;")
            .unwrap();
    }

    fn count(board: &Board, sql: &str) -> i64 {
        board.conn().query_row(sql, [], |r| r.get(0)).unwrap()
    }

    /// Runs one fault-injection case: the aborted transition must leave the Board byte-for-byte
    /// equal to its pre-transition snapshot; after removing the trigger it commits once, and a
    /// repeated call is `AlreadyHandled` with no extra rows.
    fn assert_rollback_case(
        setup: &dyn Fn(&mut Board) -> Launched,
        trigger: &str,
        fallback: Option<&DirectorFallbackConfig>,
        expect: fn(&DirectorFailureOutcome) -> bool,
    ) {
        let (_d, mut board) = temp_board();
        let l = setup(&mut board);
        let before = snapshot(&board);
        install_trigger(&board, trigger);
        let err = fail(&mut board, &l, fallback, 60, "SNIP").unwrap_err();
        assert!(
            format!("{err:#}").contains("injected fault"),
            "{trigger}: {err:#}"
        );
        assert_eq!(
            snapshot(&board),
            before,
            "rollback must restore snapshot ({trigger})"
        );
        drop_trigger(&board);
        let outcome = fail(&mut board, &l, fallback, 60, "SNIP").unwrap();
        assert!(expect(&outcome), "{trigger}: {outcome:?}");
        let after = snapshot(&board);
        assert_eq!(
            fail(&mut board, &l, fallback, 60, "SNIP").unwrap(),
            DirectorFailureOutcome::AlreadyHandled
        );
        assert_eq!(snapshot(&board), after, "idempotent ({trigger})");
    }

    fn primary_no_override(board: &mut Board) -> Launched {
        launch_director(board, "trn_primary")
    }

    fn primary_seeded(board: &mut Board) -> Launched {
        // Seed the revision counter and a human row so UPDATE triggers fire on the upsert/bump.
        board
            .set_runner_override(
                &NewRunnerOverride {
                    scope: "director".into(),
                    runner: "sh:human".into(),
                    model: None,
                    args: vec![],
                    ttl_seconds: 3600,
                    reason: String::new(),
                },
                "user",
            )
            .unwrap();
        launch_director(board, "trn_primary")
    }

    fn fallback_attempt(board: &mut Board) -> Launched {
        let first = launch_director(board, "trn_primary");
        fail(board, &first, Some(&fallback_cfg()), 60, "PRIMARY_DOWN").unwrap();
        let l = launch_director(board, "trn_fallback");
        assert!(l.effective.is_director_fallback());
        l
    }

    fn superseded(board: &mut Board) -> Launched {
        let l = launch_director(board, "trn_primary");
        board
            .set_runner_override(
                &NewRunnerOverride {
                    scope: "director".into(),
                    runner: "sh:human".into(),
                    model: None,
                    args: vec![],
                    ttl_seconds: 3600,
                    reason: String::new(),
                },
                "user",
            )
            .unwrap();
        l
    }

    fn is_failed_over(o: &DirectorFailureOutcome) -> bool {
        matches!(o, DirectorFailureOutcome::FailedOver { .. })
    }
    fn is_gave_up(o: &DirectorFailureOutcome) -> bool {
        matches!(o, DirectorFailureOutcome::GaveUp { .. })
    }
    fn is_superseded(o: &DirectorFailureOutcome) -> bool {
        matches!(o, DirectorFailureOutcome::Superseded)
    }

    fn facts_json(edit: impl FnOnce(&mut serde_json::Value)) -> String {
        let mut v = serde_json::to_value(DirectorLaunchFacts {
            v: DIRECTOR_LAUNCH_FACTS_VERSION,
            runner: "sh:primary".into(),
            model: None,
            args: vec![],
            selected_override: None,
            scope_rev: 3,
            fallback: Some(fallback_cfg()),
            cooldown_seconds: 1800,
        })
        .unwrap();
        edit(&mut v);
        v.to_string()
    }

    #[test]
    fn director_launch_facts_roundtrip_and_rebuild_the_capture() {
        let (_d, mut board) = temp_board();
        let l = launch_director(&mut board, "trn_primary");
        let fb = fallback_cfg();
        let facts = DirectorLaunchFacts::new(&l.effective, Some(&fb), 1800);
        let json = facts.to_json();
        assert_eq!(DirectorLaunchFacts::parse(&json), Some(facts.clone()));
        // Config source when nothing was selected.
        let e = facts.effective();
        assert_eq!(e, l.effective);
        assert_eq!(e.source, RunnerSource::Config);
        assert!(!e.is_director_fallback());

        // A failover row: the rebuilt capture is the system fallback attempt.
        fail(&mut board, &l, Some(&fb), 60, "PRIMARY_DOWN").unwrap();
        let fbl = launch_director(&mut board, "trn_fallback");
        let facts = DirectorLaunchFacts::new(&fbl.effective, Some(&fb), 60);
        let e = DirectorLaunchFacts::parse(&facts.to_json())
            .unwrap()
            .effective();
        assert_eq!(e, fbl.effective);
        assert!(e.is_director_fallback());
        assert_eq!(
            e.source,
            RunnerSource::Override {
                scope: "director".into(),
                set_by: SYSTEM_SET_BY.into()
            }
        );

        // A human-selected row.
        let (_d, mut board) = temp_board();
        board
            .set_runner_override(
                &NewRunnerOverride {
                    scope: "director".into(),
                    runner: "sh:human".into(),
                    model: Some("m".into()),
                    args: vec!["-x".into()],
                    ttl_seconds: 3600,
                    reason: String::new(),
                },
                "user",
            )
            .unwrap();
        let hl = launch_director(&mut board, "trn_h");
        let e = DirectorLaunchFacts::new(&hl.effective, None, 60).effective();
        assert_eq!(e, hl.effective);
        assert!(!e.is_director_fallback());
        assert_eq!(e.runner.runner, "sh:human");
    }

    #[test]
    fn director_launch_facts_parse_is_fail_soft() {
        assert!(DirectorLaunchFacts::parse(&facts_json(|_| {})).is_some());
        let bad = [
            "{bad".to_string(),
            String::new(),
            "null".to_string(),
            facts_json(|v| v["v"] = 2.into()),
            facts_json(|v| v["v"] = 0.into()),
            facts_json(|v| v["runner"] = "".into()),
            facts_json(|v| v["fallback"]["runner"] = " ".into()),
            facts_json(|v| v["cooldown_seconds"] = 0.into()),
            facts_json(|v| v["cooldown_seconds"] = (MAX_LEASE_TTL_SECONDS as u64 + 1).into()),
            facts_json(|v| v["cooldown_seconds"] = u64::MAX.into()),
            facts_json(|v| v["cooldown_seconds"] = (-5).into()),
            facts_json(|v| {
                v.as_object_mut().unwrap().remove("scope_rev");
            }),
        ];
        for s in bad {
            assert_eq!(DirectorLaunchFacts::parse(&s), None, "{s}");
        }
        // The configured maximum still produces a valid retry timestamp.
        let max = facts_json(|v| v["cooldown_seconds"] = (MAX_LEASE_TTL_SECONDS as u64).into());
        let facts = DirectorLaunchFacts::parse(&max).unwrap();
        rfc3339_plus_seconds(Utc::now(), facts.cooldown_seconds as i64).unwrap();
    }

    #[test]
    fn failed_over_fault_matrix_rolls_back_to_snapshot() {
        let fb = fallback_cfg();
        for trig in [
            "INSERT ON messages",
            "INSERT ON runner_overrides",
            "UPDATE ON wakes",
            "DELETE ON leases",
        ] {
            assert_rollback_case(&primary_no_override, trig, Some(&fb), is_failed_over);
        }
        for trig in ["UPDATE ON runner_overrides", "UPDATE ON counters"] {
            assert_rollback_case(&primary_seeded, trig, Some(&fb), is_failed_over);
        }
    }

    #[test]
    fn gave_up_fault_matrix_rolls_back_to_snapshot() {
        let fb = fallback_cfg();
        for trig in [
            "INSERT ON messages",
            "INSERT ON timers",
            "INSERT ON leases",
            "UPDATE ON runner_overrides",
            "UPDATE ON wakes",
            "DELETE ON leases",
        ] {
            assert_rollback_case(&fallback_attempt, trig, Some(&fb), is_gave_up);
        }
        for trig in [
            "INSERT ON messages",
            "INSERT ON timers",
            "INSERT ON leases",
            "UPDATE ON wakes",
        ] {
            assert_rollback_case(&primary_no_override, trig, None, is_gave_up);
        }
    }

    #[test]
    fn superseded_fault_matrix_rolls_back_to_snapshot() {
        let fb = fallback_cfg();
        for trig in ["INSERT ON messages", "UPDATE ON wakes", "DELETE ON leases"] {
            assert_rollback_case(&superseded, trig, Some(&fb), is_superseded);
        }
    }

    #[test]
    fn failed_over_writes_pending_row_requeues_wakes_and_notices_once() {
        let (_d, mut board) = temp_board();
        let l = primary_seeded(&mut board);
        let rev = board.runner_override_rev("director").unwrap();
        let out = fail(&mut board, &l, Some(&fallback_cfg()), 900, "PRIMARY_DOWN").unwrap();
        let DirectorFailureOutcome::FailedOver { replaced } = out else {
            panic!("{out:?}");
        };
        assert_eq!(replaced.unwrap().set_by, "user");
        let row = board.get_runner_override("director").unwrap().unwrap();
        assert!(row.is_pending());
        assert_eq!(row.set_by, "system");
        assert_eq!(row.runner, "sh:fallback");
        assert_eq!(row.model.as_deref(), Some("fb-model"));
        assert_eq!(row.args, vec!["--fb".to_string()]);
        assert_eq!(row.pending_ttl_seconds, Some(900));
        assert_eq!(row.expires_at, None);
        assert_eq!(row.source_turn_id.as_deref(), Some("trn_primary"));
        assert_eq!(board.runner_override_rev("director").unwrap(), rev + 1);
        assert_eq!(
            count(
                &board,
                "SELECT COUNT(*) FROM wakes WHERE status = 'pending'"
            ),
            1
        );
        assert!(board.get_active_lease(LEASE).unwrap().is_none());
        assert!(board.director_fallback_hold().unwrap().is_none());
        let msgs = board
            .read_messages(Some("general"), None, None, 10)
            .unwrap();
        assert_eq!(msgs.len(), 2, "human set notice + one failover notice");
        let notice = &msgs[1].body;
        assert!(notice.contains("PRIMARY_DOWN"), "{notice}");
        assert!(
            notice.contains("starts when the fallback turn launches"),
            "{notice}"
        );
        assert!(
            notice.contains("Replaced `sh:human` set by `user`"),
            "{notice}"
        );
        let tr = board.get_turn_run("trn_primary").unwrap().unwrap();
        assert_eq!(tr.exit_code, Some(3));
        assert!(tr.ended_at.is_some());
        // Command hooks: one explicit `director_failover` journal row.
        let events: Vec<_> = board
            .list_events_after(0, 100)
            .unwrap()
            .into_iter()
            .filter(|e| e.source.starts_with("director_"))
            .collect();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].source, "director_failover");
        assert_eq!(events[0].build_id, None);
        let p = &events[0].payload;
        assert_eq!(p["turn_id"], "trn_primary");
        assert_eq!(p["cooldown_seconds"], 900);
        assert!(
            p["fallback"]["runner"]
                .as_str()
                .unwrap()
                .contains("sh:fallback"),
            "{p}"
        );
        assert!(p["fallback"]["args"].is_array(), "{p}");
        assert!(p["runner"]["runner"].is_string(), "{p}");
        assert!(p["status"].is_string());
    }

    #[test]
    fn gave_up_aligns_timer_hold_and_surviving_override_on_one_retry_at() {
        let (_d, mut board) = temp_board();
        let l = fallback_attempt(&mut board);
        let rev = board.runner_override_rev("director").unwrap();
        let out = fail(&mut board, &l, Some(&fallback_cfg()), 60, "FB_DOWN").unwrap();
        let DirectorFailureOutcome::GaveUp { retry_at, timer_id } = out else {
            panic!("{out:?}");
        };
        let timer = board
            .list_timers(Some("pending"))
            .unwrap()
            .into_iter()
            .find(|t| t.id == timer_id)
            .unwrap();
        assert_eq!(timer.target, "director");
        assert_eq!(timer.fire_at, retry_at);
        let hold = board.director_fallback_hold().unwrap().unwrap();
        assert_eq!(hold.expires_at, retry_at);
        assert_eq!(hold.holder, format!("timer:{timer_id}"));
        let row = board.get_runner_override("director").unwrap().unwrap();
        assert_eq!(row.expires_at.as_deref(), Some(retry_at.as_str()));
        assert_eq!(board.runner_override_rev("director").unwrap(), rev);
        assert_eq!(
            count(&board, "SELECT COUNT(*) FROM wakes WHERE status = 'done'"),
            2,
            "fallback attempt completes the requeued primary wake and its own"
        );
        let notices: Vec<_> = board
            .read_messages(Some("general"), None, None, 10)
            .unwrap()
            .into_iter()
            .map(|m| m.body)
            .collect();
        assert_eq!(notices.len(), 2, "failover + give-up notices");
        assert!(notices[1].contains("PRIMARY_SNIPPET") && notices[1].contains("FB_DOWN"));
        assert_eq!(
            count(
                &board,
                "SELECT COUNT(*) FROM wakes WHERE target = 'director' AND status = 'pending'"
            ),
            0,
            "notices never wake director"
        );
        let events: Vec<_> = board
            .list_events_after(0, 100)
            .unwrap()
            .into_iter()
            .filter(|e| e.source == "director_gave_up")
            .collect();
        assert_eq!(events.len(), 1, "{events:?}");
        let p = &events[0].payload;
        assert_eq!(p["retry_at"], retry_at.as_str());
        assert_eq!(p["fallback_attempt"], true);
        assert_eq!(p["cooldown_seconds"], 60);
    }

    #[test]
    fn gave_up_does_not_recreate_a_pruned_system_override() {
        let (_d, mut board) = temp_board();
        let l = fallback_attempt(&mut board);
        board
            .conn()
            .execute("DELETE FROM runner_overrides WHERE scope = 'director'", [])
            .unwrap();
        let out = fail(&mut board, &l, Some(&fallback_cfg()), 60, "FB_DOWN").unwrap();
        assert!(is_gave_up(&out));
        assert!(board.get_runner_override("director").unwrap().is_none());
    }

    #[test]
    fn superseded_requeues_and_never_writes_an_override() {
        for clear in [false, true] {
            let (_d, mut board) = temp_board();
            board
                .conn()
                .execute("UPDATE board_routing SET intake=NULL", [])
                .unwrap();
            let l = launch_director(&mut board, "trn_primary");
            if clear {
                // A clear with nothing to clear is a no-op; seed a row then clear it.
                board
                    .set_runner_override(
                        &NewRunnerOverride {
                            scope: "director".into(),
                            runner: "sh:human".into(),
                            model: None,
                            args: vec![],
                            ttl_seconds: 3600,
                            reason: String::new(),
                        },
                        "user",
                    )
                    .unwrap();
                board
                    .clear_runner_overrides(
                        &ClearOverrides::Scopes(vec!["director".into()]),
                        "user",
                    )
                    .unwrap();
            } else {
                superseded_set(&mut board);
            }
            let out = fail(&mut board, &l, Some(&fallback_cfg()), 60, "X").unwrap();
            assert!(is_superseded(&out));
            let destination: String = board.conn().query_row(
                "SELECT destination_instance_id FROM messages WHERE channel_id='general' ORDER BY id DESC LIMIT 1",
                [], |r| r.get(0)).unwrap();
            assert_eq!(destination, "director");
            let row = board.get_runner_override("director").unwrap();
            if clear {
                assert!(row.is_none());
            } else {
                assert_eq!(row.unwrap().set_by, "user");
            }
            assert_eq!(
                count(
                    &board,
                    "SELECT COUNT(*) FROM wakes WHERE status = 'pending'"
                ),
                1
            );
            assert!(board.director_fallback_hold().unwrap().is_none());
            assert_eq!(count(&board, "SELECT COUNT(*) FROM timers"), 0);
        }
    }

    fn superseded_set(board: &mut Board) {
        board
            .set_runner_override(
                &NewRunnerOverride {
                    scope: "director".into(),
                    runner: "sh:human".into(),
                    model: None,
                    args: vec![],
                    ttl_seconds: 3600,
                    reason: String::new(),
                },
                "user",
            )
            .unwrap();
    }

    fn lead_setup(board: &mut Board, slug: &str) -> (String, Vec<i64>) {
        board
            .create_build("x", None, "main", "ab/x", "/tmp/x", None, 10)
            .unwrap();
        board
            .enqueue_wake(&format!("lead:{slug}"), "mention", None, None)
            .unwrap();
        assert!(board.acquire_lease("turn:lead:x", HOLDER, 3600).unwrap());
        let ids = board
            .claim_wakes_for_target(&format!("lead:{slug}"))
            .unwrap()
            .iter()
            .map(|w| w.id)
            .collect();
        let tr = board
            .start_turn_run(Some("trn_lead"), "lead:x", None, "sh:x", None, None)
            .unwrap();
        (tr.id, ids)
    }

    fn lead_fail(board: &mut Board, turn: &str, ids: &[i64]) -> Result<LeadFailureOutcome> {
        board.lead_turn_failed(&LeadFailure {
            completion: TurnCompletion {
                turn_id: turn,
                exit_code: 7,
                duration_ms: 5,
                transcript_path: None,
                usage: None,
            },
            slug: "x",
            wake_ids: ids,
            lease_key: "turn:lead:x",
            lease_holder: HOLDER,
            body: "@director Lead turn failed @lead:other",
        })
    }

    #[test]
    fn lead_failure_escalates_atomically_and_idempotently() {
        let (_d, mut board) = temp_board();
        let (turn, ids) = lead_setup(&mut board, "x");
        let before = snapshot(&board);
        install_trigger(&board, "INSERT ON messages");
        assert!(lead_fail(&mut board, &turn, &ids).is_err());
        assert_eq!(snapshot(&board), before);
        assert!(
            board
                .get_turn_run(&turn)
                .unwrap()
                .unwrap()
                .ended_at
                .is_none()
        );
        assert!(board.get_active_lease("turn:lead:x").unwrap().is_some());
        drop_trigger(&board);

        let out = lead_fail(&mut board, &turn, &ids).unwrap();
        let LeadFailureOutcome::Escalated { message_id } = out else {
            panic!("{out:?}");
        };
        let msg = board.get_message(message_id).unwrap().unwrap();
        assert_eq!(msg.channel_id, "escalations");
        assert!(msg.mentions.is_empty(), "mentions suppressed");
        let wakes: Vec<(String, String)> = {
            let mut stmt = board
                .conn()
                .prepare("SELECT target, reason FROM wakes WHERE status = 'pending'")
                .unwrap();
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        assert_eq!(
            wakes,
            vec![("director".to_string(), "lead_turn_failed".to_string())]
        );
        assert!(board.get_active_lease("turn:lead:x").unwrap().is_none());
        let after = snapshot(&board);
        assert_eq!(
            lead_fail(&mut board, &turn, &ids).unwrap(),
            LeadFailureOutcome::AlreadyHandled
        );
        assert_eq!(snapshot(&board), after);
    }

    #[test]
    fn shutdown_interruption_requeues_silently_and_idempotently() {
        // Director primary, Director fallback attempt, and lead: each is closed, its wakes
        // requeued and its lease released, with NO override/hold/timer/message/escalation.
        for case in ["director_primary", "director_fallback", "lead"] {
            let (_d, mut board) = temp_board();
            let (turn, ids, lease) = match case {
                "director_primary" => {
                    let l = primary_no_override(&mut board);
                    (l.turn_id, l.wake_ids, LEASE)
                }
                "director_fallback" => {
                    let l = fallback_attempt(&mut board);
                    (l.turn_id, l.wake_ids, LEASE)
                }
                _ => {
                    let (t, ids) = lead_setup(&mut board, "x");
                    (t, ids, "turn:lead:x")
                }
            };
            let overrides_before: Vec<(String, Vec<String>)> = snapshot(&board)
                .into_iter()
                .filter(|(t, _)| {
                    matches!(
                        t.as_str(),
                        "runner_overrides" | "counters" | "timers" | "messages"
                    )
                })
                .collect();
            let c = TurnCompletion {
                turn_id: &turn,
                exit_code: -1,
                duration_ms: 5,
                transcript_path: None,
                usage: None,
            };
            assert!(
                board
                    .turn_interrupted_by_shutdown(&c, &ids, lease, HOLDER)
                    .unwrap(),
                "{case}"
            );
            let tr = board.get_turn_run(&turn).unwrap().unwrap();
            assert!(tr.ended_at.is_some(), "{case}: turn run closed");
            assert_eq!(tr.exit_code, Some(-1), "{case}");
            assert_eq!(
                count(
                    &board,
                    "SELECT COUNT(*) FROM wakes WHERE status = 'pending'"
                ),
                ids.len() as i64,
                "{case}: wakes requeued"
            );
            assert_eq!(
                count(
                    &board,
                    "SELECT COUNT(*) FROM wakes WHERE status <> 'pending'"
                ),
                0,
                "{case}: no wake consumed or added"
            );
            assert!(board.get_active_lease(lease).unwrap().is_none(), "{case}");
            assert!(board.director_fallback_hold().unwrap().is_none(), "{case}");
            let overrides_after: Vec<(String, Vec<String>)> = snapshot(&board)
                .into_iter()
                .filter(|(t, _)| {
                    matches!(
                        t.as_str(),
                        "runner_overrides" | "counters" | "timers" | "messages"
                    )
                })
                .collect();
            assert_eq!(
                overrides_after, overrides_before,
                "{case}: nothing else written"
            );

            let after = snapshot(&board);
            assert!(
                !board
                    .turn_interrupted_by_shutdown(&c, &ids, lease, HOLDER)
                    .unwrap(),
                "{case}: already handled"
            );
            assert_eq!(snapshot(&board), after, "{case}");
        }
    }
}
