//! Synthetic reconcile fixtures (T-41 CP6; plan #724 §4, #736 §B2/§B4, #749 (a)-(c), #935).
//! Process tables come from the `orphan` fixture `ProcFs`; signals go to a `RecordingSignaller`.

use std::fs;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::params;
use tempfile::TempDir;

use super::*;
use crate::board::lifecycle::{
    DirectorFallbackSnapshot, LaunchSpec, ProcessIdentity, PromptDelivery, RunnerCapture,
    SessionSource, SpecialistLaunch,
};
use crate::board::now_rfc3339;
use crate::config::DirectorFallbackConfig;
use crate::supervisor::orphan::RecordingSignaller;
use crate::supervisor::orphan::tests::{Entry, Fixture, ME, TURN, p};

const GUARD: Option<&str> = Some("sup|me");

struct Env {
    dir: TempDir,
    board: Board,
    build_id: String,
    config: Config,
    logs: Arc<Mutex<Vec<String>>>,
}

fn env() -> Env {
    let dir = TempDir::new().unwrap();
    let mut board = Board::open_and_init(&dir.path().join("board.db")).unwrap();
    let wt = dir.path().join("wt");
    fs::create_dir_all(&wt).unwrap();
    let b = board
        .create_build(
            "alpha",
            None,
            "main",
            "ab/alpha",
            wt.to_str().unwrap(),
            None,
            10,
        )
        .unwrap();
    board
        .take_over_supervisor_lease(None, "sup|me", 300)
        .unwrap();
    Env {
        dir,
        board,
        build_id: b.id,
        config: Config::default(),
        logs: Arc::new(Mutex::new(Vec::new())),
    }
}

impl Env {
    fn transcript(&self, turn_id: &str) -> PathBuf {
        artifacts_dir(self.dir.path()).join(format!("runs/{turn_id}.log"))
    }

    /// Launches a running `coder` job on `turn_id` holding the write lease, with a recorded
    /// identity (`pgid`, starttime 1000, boot `boot-a`) and a transcript without a footer.
    fn coder_turn(&mut self, turn_id: &str, pgid: i64, session: Option<&str>) -> String {
        let runner = self.config.resolve_role("coder").runner;
        self.coder_turn_on(turn_id, pgid, session, &runner, None)
    }

    /// [`Env::coder_turn`] launched on an explicit runner/model (e.g. an override's).
    fn coder_turn_on(
        &mut self,
        turn_id: &str,
        pgid: i64,
        session: Option<&str>,
        runner: &str,
        model: Option<&str>,
    ) -> String {
        let job = self
            .board
            .enqueue_specialist_job(&self.build_id, "coder", None, "do it", true, true)
            .unwrap();
        let delivery = PromptDelivery::new();
        let rel = format!("runs/{turn_id}.log");
        let spec = LaunchSpec {
            capture: None,
            review_turns_interval: 0,
            turn_id,
            actor: "coder:alpha",
            build_id: Some(&self.build_id),
            runner,
            model,
            transcript_path: &rel,
            supervisor_holder: GUARD,
            lease_holder: None,
            resumed_from_turn_id: None,
            runner_session_id: session,
            session_source: session.map(|_| SessionSource::Preassigned),
            prompt_delivery: Some(&delivery),
            claimed_wake_ids: &[],
            specialist: Some(SpecialistLaunch {
                job_id: &job.id,
                write_lease: Some(("worktree-write:alpha", 120)),
            }),
            resume: None,
        };
        self.board.launch_turn(&spec).unwrap().unwrap();
        self.board
            .record_turn_process(
                turn_id,
                &ProcessIdentity {
                    pgid,
                    starttime: Some(1000),
                    boot_id: Some("boot-a".into()),
                },
                GUARD,
            )
            .unwrap();
        let path = self.transcript(turn_id);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "# Autobuild Turn Transcript\nturn: x\n=== STREAM ===\nout|partial line without newline").unwrap();
        job.id
    }

    fn startup(&mut self, fx: &Fixture, sig: &dyn Signaller) -> ReconcileReport {
        let logs = Arc::clone(&self.logs);
        let log = move |l: String| logs.lock().unwrap().push(l);
        let dir = self.dir.path().to_path_buf();
        mk(&dir, &self.config.clone(), fx, sig, &log)
            .startup(&mut self.board)
            .unwrap()
    }

    fn tick(&mut self, fx: &Fixture, sig: &dyn Signaller) -> ReconcileReport {
        let log = |_: String| {};
        let dir = self.dir.path().to_path_buf();
        mk(&dir, &self.config.clone(), fx, sig, &log)
            .tick(&mut self.board)
            .unwrap()
    }

    fn turn(&self, id: &str) -> TurnRun {
        self.board.get_turn_run(id).unwrap().unwrap()
    }

    fn count(&self, sql: &str) -> i64 {
        self.board.conn().query_row(sql, [], |r| r.get(0)).unwrap()
    }

    fn job_status(&self, id: &str) -> String {
        self.board.get_specialist_job(id).unwrap().unwrap().status
    }
}

fn mk<'a>(
    dir: &'a Path,
    config: &'a Config,
    fx: &'a Fixture,
    sig: &'a dyn Signaller,
    log: &'a dyn Fn(String),
) -> Reconciler<'a> {
    Reconciler {
        own_live_turns: Vec::new(),
        repo_root: dir,
        config,
        guard: GUARD,
        procfs: fx,
        signaller: sig,
        log,
        reaper_timing: Some((
            Duration::from_millis(20),
            Duration::from_millis(200),
            Duration::from_millis(5),
        )),
    }
}

/// Full-table snapshot (turns, jobs, wakes, leases, builds, requests, messages).
fn snapshot(board: &Board) -> String {
    let mut out = String::new();
    for table in [
        "turn_runs",
        "specialist_jobs",
        "wakes",
        "leases",
        "builds",
        "reconcile_requests",
        "messages",
    ] {
        let mut stmt = board
            .conn()
            .prepare(&format!("SELECT * FROM {table} ORDER BY rowid"))
            .unwrap();
        let cols = stmt.column_count();
        let rows = stmt
            .query_map([], |r| {
                let mut v = Vec::new();
                for i in 0..cols {
                    let val: rusqlite::types::Value = r.get(i)?;
                    v.push(format!("{val:?}"));
                }
                Ok(v.join("|"))
            })
            .unwrap();
        for r in rows {
            out.push_str(&format!("{table}: {}\n", r.unwrap()));
        }
    }
    out
}

/// Only the state tables #749 (a) requires to be byte-identical across a refusal.
fn state_snapshot(board: &Board) -> String {
    snapshot(board)
        .lines()
        .filter(|l| !l.starts_with("reconcile_requests:") && !l.starts_with("messages:"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn unverifiable_member() -> Entry {
    // A pgid member with no tag while the leader is gone: unverifiable.
    p(500, 1001, false)
}

fn escalations(e: &Env) -> i64 {
    e.count("SELECT COUNT(*) FROM messages WHERE channel_id = 'escalations'")
}

// --- R2: proven dead, footer outcomes, holds ---------------------------------------------------

#[test]
fn reconcile_proven_dead_without_footer_is_orphaned_and_appends_footer() {
    let mut e = env();
    let job = e.coder_turn(TURN, 500, Some("sess-1"));
    let fx = Fixture::new();
    let sig = RecordingSignaller::new();
    let report = e.startup(&fx, &sig);
    assert_eq!(report.finalized.len(), 1, "{report:?}");
    let t = e.turn(TURN);
    assert_eq!(t.outcome.as_deref(), Some("interrupted"));
    assert_eq!(t.outcome_cause.as_deref(), Some("orphaned"));
    let text = fs::read_to_string(e.transcript(TURN)).unwrap();
    assert!(text.contains("partial line without newline\n=== FOOTER ===\ninterrupted: orphaned\nexit_code: -1 timed_out=false"), "{text}");
    assert_eq!(e.job_status(&job), "interrupted");
    assert_eq!(
        e.count("SELECT COUNT(*) FROM specialist_jobs WHERE retry_mode = 'resume'"),
        1,
        "auto-resume successor"
    );
    assert_eq!(
        e.count("SELECT COUNT(*) FROM wakes WHERE reason = 'specialist_done'"),
        0
    );
    assert_eq!(
        e.count("SELECT COUNT(*) FROM leases WHERE resource = 'worktree-write:alpha'"),
        0,
        "write lease released"
    );
    assert!(sig.sent().is_empty());
}

/// Moves `turn_id`'s `started_at` back by `secs` (keeps nanosecond RFC 3339 precision).
fn backdate(e: &Env, turn_id: &str, secs: i64) {
    let started = (Utc::now() - chrono::TimeDelta::seconds(secs)).to_rfc3339();
    e.board
        .conn()
        .execute(
            "UPDATE turn_runs SET started_at = ?2 WHERE id = ?1",
            params![turn_id, started],
        )
        .unwrap();
}

/// The reconciliation footer and the finalized `turn_runs` row agree on the wall-clock
/// duration and end time, and `ended_at − started_at == duration_ms`.
fn assert_footer_matches_row(e: &Env, turn_id: &str, min_ms: i64) {
    let t = e.turn(turn_id);
    let footer = read_authoritative_footer(&e.transcript(turn_id))
        .unwrap()
        .expect("reconciliation footer");
    let dur = t.duration_ms.expect("turn_runs.duration_ms written");
    assert!(dur >= min_ms, "duration_ms {dur} < {min_ms}");
    assert_eq!(footer.duration_ms as i64, dur);
    assert_eq!(Some(footer.ended.as_str()), t.ended_at.as_deref());
    let ts = |s: &str| chrono::DateTime::parse_from_rfc3339(s).unwrap();
    assert_eq!(
        (ts(t.ended_at.as_deref().unwrap()) - ts(&t.started_at)).num_milliseconds(),
        dur
    );
    let text = fs::read_to_string(e.transcript(turn_id)).unwrap();
    assert!(!text.contains("duration_ms=0\n"), "{text}");
}

#[test]
fn reconcile_proven_dead_footer_and_row_share_wall_clock_duration() {
    let mut e = env();
    e.coder_turn(TURN, 500, Some("sess-1"));
    backdate(&e, TURN, 90);
    let fx = Fixture::new();
    let report = e.startup(&fx, &RecordingSignaller::new());
    assert_eq!(report.finalized.len(), 1, "{report:?}");
    assert_footer_matches_row(&e, TURN, 90_000);
}

/// Retry after a crash/fence between appending the orphaned footer and the DB commit: the
/// second reconciliation reuses the footer's `ended` (not a fresh timestamp), so the row and
/// footer still agree and `ended_at − started_at == duration_ms`.
#[test]
fn reconcile_retry_reuses_existing_orphaned_footer_end_time() {
    let mut e = env();
    e.coder_turn(TURN, 500, Some("sess-1"));
    backdate(&e, TURN, 90);
    let started = chrono::DateTime::parse_from_rfc3339(&e.turn(TURN).started_at)
        .unwrap()
        .with_timezone(&Utc);
    // The first attempt's footer, stamped 60s after launch (30s before now).
    let first_ended = (started + chrono::TimeDelta::milliseconds(60_000)).to_rfc3339();
    assert!(
        append_footer_if_missing(&e.transcript(TURN), "orphaned", 60_000, &first_ended).unwrap()
    );
    assert!(e.turn(TURN).ended_at.is_none(), "row still unfinished");

    let report = e.startup(&Fixture::new(), &RecordingSignaller::new());
    assert_eq!(report.finalized.len(), 1, "{report:?}");
    let t = e.turn(TURN);
    assert_eq!(t.outcome.as_deref(), Some("interrupted"));
    assert_eq!(t.outcome_cause.as_deref(), Some("orphaned"));
    assert_eq!(t.ended_at.as_deref(), Some(first_ended.as_str()));
    assert_eq!(t.duration_ms, Some(60_000));
    assert_footer_matches_row(&e, TURN, 60_000);
    let text = fs::read_to_string(e.transcript(TURN)).unwrap();
    assert_eq!(text.matches("=== FOOTER ===").count(), 1, "{text}");
}

#[test]
fn append_footer_if_missing_round_trips_duration_and_end() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("t.log");
    fs::write(&path, "# Autobuild Turn Transcript\n=== STREAM ===\nout|x").unwrap();
    let ended = "2026-12-05T01:02:03.456789+00:00";
    assert!(append_footer_if_missing(&path, "orphaned", 90_123, ended).unwrap());
    let f = read_authoritative_footer(&path).unwrap().unwrap();
    assert_eq!(f.interrupted.as_deref(), Some("orphaned"));
    assert_eq!(f.exit_code, -1);
    assert!(!f.timed_out);
    assert_eq!(f.duration_ms, 90_123);
    assert_eq!(f.ended, ended);
    // A complete footer is never appended twice.
    assert!(!append_footer_if_missing(&path, "orphaned", 1, ended).unwrap());
}

/// (name, override now, turn launched on, expected successor mode, expected reason)
type OverrideCase = (
    &'static str,
    (&'static str, Option<&'static str>),
    (&'static str, Option<&'static str>),
    &'static str,
    Option<&'static str>,
);

/// Code-review #1113 (P2): startup recovery's successor pre-check compares against the
/// *effective* runner/model (ADR 009 Board overrides), not config alone. A turn launched on a
/// still-active override gets a `resume` successor; a genuinely changed override does not.
#[test]
fn reconcile_successor_precheck_honours_board_runner_overrides() {
    use crate::board::overrides::NewRunnerOverride;
    let cases: [OverrideCase; 4] = [
        (
            "runner override unchanged",
            ("codex", None),
            ("codex", None),
            "resume",
            None,
        ),
        (
            "model-only override unchanged",
            ("claude", Some("override-model")),
            ("claude", Some("override-model")),
            "resume",
            None,
        ),
        (
            "runner override changed",
            ("codex", None),
            ("claude", None),
            "fresh_continuation",
            Some("the effective runner changed (`claude` -> `codex`)"),
        ),
        (
            "model override changed",
            ("claude", Some("model-b")),
            ("claude", Some("model-a")),
            "fresh_continuation",
            Some("the effective model changed (`model-a` -> `model-b`)"),
        ),
    ];
    for (name, (o_runner, o_model), (t_runner, t_model), mode, reason) in cases {
        let mut e = env();
        e.board
            .set_runner_override(
                &NewRunnerOverride {
                    scope: "coder".into(),
                    runner: o_runner.into(),
                    model: o_model.map(str::to_string),
                    args: Vec::new(),
                    ttl_seconds: None,
                    reason: "test".into(),
                },
                "user",
            )
            .unwrap();
        let job = e.coder_turn_on(TURN, 500, Some("sess-1"), t_runner, t_model);
        e.startup(&Fixture::new(), &RecordingSignaller::new());
        assert_eq!(
            e.turn(TURN).outcome_cause.as_deref(),
            Some("orphaned"),
            "{name}"
        );
        assert_eq!(e.job_status(&job), "interrupted", "{name}");
        assert_eq!(successor_mode(&e, &job).as_deref(), Some(mode), "{name}");
        if let Some(reason) = reason {
            let notes: String = e
                .board
                .conn()
                .query_row("SELECT group_concat(body, '\n') FROM messages", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert!(notes.contains(reason), "{name}: {notes}");
        }
    }
}

#[test]
fn reconcile_footer_before_crash_gets_completion_semantics_and_backfills_session() {
    let mut e = env();
    let job = e.coder_turn(TURN, 500, None);
    let footer = TurnFooter {
        spawn_error: None,
        interrupted: None,
        cancel: None,
        exit_code: 0,
        timed_out: false,
        duration_ms: 42,
        ended: now_rfc3339(),
        ..TurnFooter::default()
    };
    fs::write(
        e.transcript(TURN),
        format!(
            "# Autobuild Turn Transcript\nsession_id: sess-hdr\n=== STREAM ===\nout|done\n{}",
            footer.render()
        ),
    )
    .unwrap();
    e.startup(&Fixture::new(), &RecordingSignaller::new());
    let t = e.turn(TURN);
    assert_eq!(t.outcome.as_deref(), Some("succeeded"));
    assert_eq!(
        t.runner_session_id.as_deref(),
        Some("sess-hdr"),
        "backfilled"
    );
    assert_eq!(e.job_status(&job), "completed");
    assert_eq!(
        e.count("SELECT COUNT(*) FROM wakes WHERE reason = 'specialist_done'"),
        1
    );
    assert_eq!(
        e.count("SELECT COUNT(*) FROM specialist_jobs WHERE retry_of_job_id IS NOT NULL"),
        0,
        "no resume after a completed turn"
    );
    let text = fs::read_to_string(e.transcript(TURN)).unwrap();
    assert_eq!(text.matches("=== FOOTER ===").count(), 1, "no extra footer");
}

#[test]
fn reconcile_kills_verified_orphans_then_finalizes() {
    let mut e = env();
    e.coder_turn(TURN, 500, Some("sess-1"));
    let fx = Fixture::new()
        .with(500, p(500, 1000, false))
        .with(900, p(900, 1500, true));
    let fx2 = Arc::clone(&fx);
    let sig = RecordingSignaller::with_effect(move |m, _| fx2.remove(m.pid));
    let report = e.startup(&fx, &sig);
    assert_eq!(report.killed.len(), 1);
    let mut pids: Vec<u32> = sig.sent().iter().map(|(p, _)| *p).collect();
    pids.sort();
    assert_eq!(pids, vec![500, 900]);
    assert_eq!(e.turn(TURN).outcome_cause.as_deref(), Some("orphaned"));
    assert!(
        e.logs
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.contains("orphan group of turn") && l.contains("killed"))
    );
}

#[test]
fn reconcile_holds_unverifiable_then_resolves_on_tick_and_unblocks() {
    let mut e = env();
    let job = e.coder_turn(TURN, 500, Some("sess-1"));
    let fx = Fixture::new().with(501, unverifiable_member());
    let sig = RecordingSignaller::new();
    let report = e.startup(&fx, &sig);
    assert_eq!(report.held.len(), 1);
    assert!(sig.sent().is_empty(), "never signal an unverifiable turn");
    let t = e.turn(TURN);
    assert!(t.ended_at.is_none() && t.reconcile_hold.is_some());
    let b = e.board.get_build_by_slug("alpha").unwrap().unwrap();
    assert_eq!(b.status, "blocked");
    assert_eq!(
        e.count("SELECT COUNT(*) FROM leases WHERE resource = 'worktree-write:alpha' AND holder = 'orphan-hold:trn_orphan'"),
        1
    );
    assert_eq!(escalations(&e), 1);
    assert_eq!(e.job_status(&job), "running");
    // A tick while still unverifiable changes nothing and does not re-escalate.
    let before = snapshot(&e.board);
    e.tick(&fx, &sig);
    assert_eq!(snapshot(&e.board), before);
    // The member goes away: the next tick resolves through the normal path.
    fx.remove(501);
    let report = e.tick(&fx, &sig);
    assert_eq!(report.finalized.len(), 1);
    let t = e.turn(TURN);
    assert_eq!(t.outcome_cause.as_deref(), Some("orphaned"));
    assert!(t.reconcile_hold.is_none());
    assert_eq!(
        e.count("SELECT COUNT(*) FROM leases WHERE holder LIKE 'orphan-hold:%'"),
        0
    );
    let b = e.board.get_build_by_slug("alpha").unwrap().unwrap();
    assert_eq!(b.status, "active");
    assert_eq!(
        e.count("SELECT COUNT(*) FROM specialist_jobs WHERE retry_mode = 'resume'"),
        1,
        "auto-resume eligible"
    );
}

/// #935: `ab up` restarted mid-job; the child finished and posted after the restart, but its
/// turn row stayed open, its job `running`, and the job kept `worktree-write:<slug>`.
#[test]
fn reconcile_935_closes_stuck_running_row_and_releases_write_lease() {
    let mut e = env();
    let job = e.coder_turn(TURN, 500, Some("sess-1"));
    e.board
        .post_message(
            "build-alpha",
            None,
            "coder:alpha",
            "done: all tests pass",
            &[],
        )
        .unwrap();
    assert_eq!(e.job_status(&job), "running");
    let holder: String = e
        .board
        .conn()
        .query_row(
            "SELECT holder FROM leases WHERE resource = 'worktree-write:alpha'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(holder, job);
    e.startup(&Fixture::new(), &RecordingSignaller::new());
    assert_ne!(e.job_status(&job), "running", "row closed");
    assert!(e.turn(TURN).ended_at.is_some());
    assert_eq!(
        e.count("SELECT COUNT(*) FROM leases WHERE resource = 'worktree-write:alpha'"),
        0,
        "write lease released"
    );
    assert_eq!(
        e.count("SELECT COUNT(*) FROM specialist_jobs WHERE status = 'running'"),
        0
    );
}

/// The synthetic (b) SQL fixture: every startup branch at once, reconciled three times. State
/// after run 1 equals state after run 3.
#[test]
fn reconcile_three_times_is_idempotent_across_every_branch() {
    let mut e = env();
    // (1) proven-dead open coder turn.
    e.coder_turn(TURN, 500, Some("sess-1"));
    // (2) held turn on another build (unverifiable member of pgid 700).
    let b2 = e
        .board
        .create_build("beta", None, "main", "ab/beta", "/tmp/beta", None, 10)
        .unwrap();
    let now = now_rfc3339();
    e.board
        .conn()
        .execute(
            "INSERT INTO turn_runs (id, actor, build_id, runner, started_at, supervisor_holder, proc_pgid, proc_starttime, proc_boot_id)
             VALUES ('trn_held', 'lead:beta', ?1, 'claude', ?2, 'sup|me', 700, 1000, 'boot-a')",
            params![b2.id, now],
        )
        .unwrap();
    // (3) legacy running job with no turn; (4) running job whose turn already succeeded.
    e.board
        .conn()
        .execute(
            "INSERT INTO specialist_jobs (id, build_id, role, prompt, write_access, status, created_at)
             VALUES ('job_legacy', ?1, 'tester', 'p', 0, 'running', ?2)",
            params![e.build_id, now],
        )
        .unwrap();
    e.board
        .conn()
        .execute(
            "INSERT INTO turn_runs (id, actor, build_id, runner, started_at, ended_at, exit_code, outcome)
             VALUES ('trn_done', 'planner:alpha', ?1, 'claude', ?2, ?2, 0, 'succeeded')",
            params![e.build_id, now],
        )
        .unwrap();
    e.board
        .conn()
        .execute(
            "INSERT INTO specialist_jobs (id, build_id, role, prompt, write_access, status, created_at, turn_id)
             VALUES ('job_done', ?1, 'planner', 'p', 0, 'running', ?2, 'trn_done')",
            params![e.build_id, now],
        )
        .unwrap();
    // (5) running wake with no owner; (6) stale turn lease of a dead supervisor.
    e.board
        .conn()
        .execute(
            "INSERT INTO wakes (target, reason, status, created_at) VALUES ('lead:alpha', 'timer', 'running', ?1)",
            params![now],
        )
        .unwrap();
    e.board
        .acquire_lease("turn:lead:gamma", "supervisor:dead", 120)
        .unwrap();
    let fx = Fixture::new().with(701, p(700, 1001, false));
    let sig = RecordingSignaller::new();
    let r1 = e.startup(&fx, &sig);
    assert_eq!(r1.finalized.len(), 1, "{r1:?}");
    assert_eq!(r1.held.len(), 1);
    assert_eq!(r1.jobs_repaired, 2);
    assert!(r1.wakes_requeued >= 1);
    assert_eq!(r1.leases_cleaned, 1);
    let after1 = snapshot(&e.board);
    e.startup(&fx, &sig);
    e.startup(&fx, &sig);
    assert_eq!(snapshot(&e.board), after1, "run 3 == run 1");
    assert_eq!(e.job_status("job_legacy"), "interrupted");
    assert_eq!(e.job_status("job_done"), "completed");
    assert_eq!(
        e.count("SELECT COUNT(*) FROM wakes WHERE reason = 'specialist_done'"),
        2,
        "one wake per finished lineage"
    );
    assert_eq!(
        e.count("SELECT COUNT(*) FROM wakes WHERE status = 'running'"),
        0
    );
    assert!(sig.sent().is_empty());
}

// --- R1: `--assume-dead` requests (#749) -------------------------------------------------------

fn held(e: &mut Env, fx: &Fixture) -> String {
    let job = e.coder_turn(TURN, 500, Some("sess-1"));
    fx.procs.lock().unwrap().insert(501, unverifiable_member());
    e.startup(fx, &RecordingSignaller::new());
    assert!(e.turn(TURN).reconcile_hold.is_some());
    job
}

fn r1_only(e: &mut Env, fx: &Fixture, sig: &dyn Signaller) -> ReconcileReport {
    let log = |_: String| {};
    let dir = e.dir.path().to_path_buf();
    let config = e.config.clone();
    let rec = mk(&dir, &config, fx, sig, &log);
    let mut report = ReconcileReport::default();
    rec.r1(&mut e.board, &mut report).unwrap();
    report
}

#[test]
fn assume_dead_applies_to_unverifiable_without_resume() {
    let mut e = env();
    let fx = Fixture::new();
    let job = held(&mut e, &fx);
    let (_, reqs) = e
        .board
        .insert_reconcile_requests(&[TURN.to_string()], "director", "box was wiped")
        .unwrap();
    let report = e.tick(&fx, &RecordingSignaller::new());
    assert_eq!(report.applied.len(), 1, "{report:?}");
    let r = e.board.get_reconcile_request(&reqs[0].id).unwrap().unwrap();
    assert_eq!(r.status, "applied");
    let t = e.turn(TURN);
    assert_eq!(t.outcome_cause.as_deref(), Some("assumed-dead"));
    assert!(
        t.reconcile_note
            .as_deref()
            .unwrap()
            .contains("box was wiped")
    );
    assert_eq!(e.job_status(&job), "interrupted");
    assert_eq!(
        e.count("SELECT COUNT(*) FROM specialist_jobs WHERE retry_of_job_id IS NOT NULL"),
        0,
        "never auto-resumed"
    );
    assert_eq!(
        e.count("SELECT COUNT(*) FROM wakes WHERE reason = 'specialist_done'"),
        1
    );
    assert_eq!(
        e.count("SELECT COUNT(*) FROM leases WHERE holder LIKE 'orphan-hold:%'"),
        0
    );
    assert_eq!(
        e.board.get_build_by_slug("alpha").unwrap().unwrap().status,
        "active"
    );
    let text = fs::read_to_string(e.transcript(TURN)).unwrap();
    assert!(
        text.contains("interrupted: assumed-dead (manual: director)"),
        "{text}"
    );
}

#[test]
fn assume_dead_writes_wall_clock_duration_to_row_and_footer() {
    let mut e = env();
    let fx = Fixture::new();
    held(&mut e, &fx);
    backdate(&e, TURN, 90);
    e.board
        .insert_reconcile_requests(&[TURN.to_string()], "director", "box was wiped")
        .unwrap();
    let report = e.tick(&fx, &RecordingSignaller::new());
    assert_eq!(report.applied.len(), 1, "{report:?}");
    let t = e.turn(TURN);
    assert_eq!(t.outcome_cause.as_deref(), Some("assumed-dead"));
    assert!(t.duration_ms.is_some_and(|d| d > 0), "{:?}", t.duration_ms);
    assert_footer_matches_row(&e, TURN, 90_000);
}

/// #749 (a), fixture variant: a verified live member that WOULD die on TERM refuses the batch
/// with zero signals and byte-identical state; the full tick then reaps it normally.
#[test]
fn assume_dead_refuses_verified_live_term_killable_fixture() {
    let mut e = env();
    let fx = Fixture::new();
    held(&mut e, &fx);
    // The leader is (now) verifiably alive and would die on TERM.
    fx.procs.lock().unwrap().insert(500, p(500, 1000, false));
    let (batch, reqs) = e
        .board
        .insert_reconcile_requests(&[TURN.to_string()], "director", "looks dead")
        .unwrap();
    let fx2 = Arc::clone(&fx);
    let sig = RecordingSignaller::with_effect(move |m, _| fx2.remove(m.pid));
    let before = state_snapshot(&e.board);
    let esc_before = escalations(&e);
    let footer_before = fs::read_to_string(e.transcript(TURN)).unwrap();
    let report = r1_only(&mut e, &fx, &sig);
    assert_eq!(report.refused_batches, vec![batch.clone()]);
    assert!(sig.sent().is_empty(), "R1 never signals");
    assert!(fx.alive(500));
    assert_eq!(state_snapshot(&e.board), before, "no state change");
    assert_eq!(
        escalations(&e),
        esc_before + 1,
        "exactly one refusal notice"
    );
    assert_eq!(
        fs::read_to_string(e.transcript(TURN)).unwrap(),
        footer_before
    );
    let r = e.board.get_reconcile_request(&reqs[0].id).unwrap().unwrap();
    assert_eq!(r.status, "refused");
    assert!(r.result.as_deref().unwrap().contains("\"pid\":500"));
    // Full tick: R1 has nothing pending; R2 reaps and resolves normally.
    fx.remove(501);
    e.tick(&fx, &sig);
    assert!(!sig.sent().is_empty());
    let r = e.board.get_reconcile_request(&reqs[0].id).unwrap().unwrap();
    assert_eq!(r.status, "refused", "stays refused");
    let t = e.turn(TURN);
    assert_eq!(t.outcome_cause.as_deref(), Some("orphaned"));
    assert_eq!(
        e.count("SELECT COUNT(*) FROM turn_runs WHERE outcome_cause = 'assumed-dead'"),
        0
    );
    assert_eq!(
        e.count("SELECT COUNT(*) FROM specialist_jobs WHERE retry_mode = 'resume'"),
        1
    );
}

/// #749 (b): mixed Unknown + verified live, in one turn and across a two-turn batch.
#[test]
fn assume_dead_refuses_mixed_unknown_and_live() {
    // Case 1: one turn, an EACCES-environ member plus a verified tagged member.
    let mut e = env();
    let fx = Fixture::new();
    held(&mut e, &fx);
    fx.procs.lock().unwrap().insert(
        502,
        Entry::Err {
            stat: None,
            stat_raw: None,
            environ: Some(libc::EACCES),
            pgrp: 500,
            start: 1001,
        },
    );
    fx.procs.lock().unwrap().insert(900, p(900, 1500, true));
    e.board
        .insert_reconcile_requests(&[TURN.to_string()], "user", "r")
        .unwrap();
    let sig = RecordingSignaller::new();
    let before = state_snapshot(&e.board);
    let report = r1_only(&mut e, &fx, &sig);
    assert_eq!(report.refused_batches.len(), 1);
    assert!(sig.sent().is_empty());
    assert_eq!(state_snapshot(&e.board), before);

    // Case 2: turn A is Unknown-only (overridable alone), turn B has a verified live leader.
    let mut e = env();
    let fx = Fixture::new();
    held(&mut e, &fx);
    let b2 = e
        .board
        .create_build("beta", None, "main", "ab/beta", "/tmp/beta", None, 10)
        .unwrap();
    e.board
        .conn()
        .execute(
            "INSERT INTO turn_runs (id, actor, build_id, runner, started_at, supervisor_holder, proc_pgid, proc_starttime, proc_boot_id)
             VALUES ('trn_b', 'lead:beta', ?1, 'claude', ?2, 'sup|me', 700, 1000, 'boot-a')",
            params![b2.id, now_rfc3339()],
        )
        .unwrap();
    e.board.place_hold("trn_b", "seeded", GUARD).unwrap();
    fx.procs.lock().unwrap().insert(700, p(700, 1000, false));
    let (_, reqs) = e
        .board
        .insert_reconcile_requests(&[TURN.to_string(), "trn_b".to_string()], "user", "r")
        .unwrap();
    let before = state_snapshot(&e.board);
    let report = r1_only(&mut e, &fx, &sig);
    assert_eq!(report.refused_batches.len(), 1);
    assert!(sig.sent().is_empty());
    assert_eq!(state_snapshot(&e.board), before, "turn A untouched too");
    for r in reqs {
        assert_eq!(
            e.board
                .get_reconcile_request(&r.id)
                .unwrap()
                .unwrap()
                .status,
            "refused"
        );
    }
}

/// #749 (c): the request is superseded whenever normal reconciliation wins.
#[test]
fn assume_dead_superseded_by_tick() {
    // 1. R2 resolves first.
    let mut e = env();
    let fx = Fixture::new();
    held(&mut e, &fx);
    let (_, reqs) = e
        .board
        .insert_reconcile_requests(&[TURN.to_string()], "user", "r")
        .unwrap();
    fx.remove(501);
    {
        let log = |_: String| {};
        let dir = e.dir.path().to_path_buf();
        let config = e.config.clone();
        let sig = RecordingSignaller::new();
        let rec = mk(&dir, &config, &fx, &sig, &log);
        let turn = e.board.get_turn_run(TURN).unwrap().unwrap();
        rec.r2_turn(&mut e.board, &turn, &mut ReconcileReport::default())
            .unwrap();
    }
    let msgs_before = e.count("SELECT COUNT(*) FROM messages");
    e.tick(&fx, &RecordingSignaller::new());
    let r = e.board.get_reconcile_request(&reqs[0].id).unwrap().unwrap();
    assert_eq!(r.status, "superseded");
    let t = e.turn(TURN);
    assert_eq!(t.outcome_cause.as_deref(), Some("orphaned"));
    assert!(t.reconcile_note.is_none());
    assert_eq!(
        e.count("SELECT COUNT(*) FROM messages"),
        msgs_before,
        "no audit posts"
    );
    assert_eq!(
        e.count("SELECT COUNT(*) FROM specialist_jobs WHERE retry_mode = 'resume'"),
        1,
        "single resolution"
    );

    // 2. CAS race: resolved between classification and the apply tx.
    let mut e = env();
    let fx = Fixture::new();
    held(&mut e, &fx);
    let (batch, reqs) = e
        .board
        .insert_reconcile_requests(&[TURN.to_string()], "user", "r")
        .unwrap();
    let turn = e.board.get_turn_run(TURN).unwrap().unwrap();
    let class = ProcClassifier::new(&*fx).classify_turn(&TurnIdentity::from_turn(&turn));
    assert!(matches!(class, TurnClass::Unverifiable(_)));
    fx.remove(501);
    let msgs_before;
    {
        let log = |_: String| {};
        let dir = e.dir.path().to_path_buf();
        let config = e.config.clone();
        let sig = RecordingSignaller::new();
        let rec = mk(&dir, &config, &fx, &sig, &log);
        let mut report = ReconcileReport::default();
        rec.r2_turn(&mut e.board, &turn, &mut report).unwrap();
        msgs_before = e.count("SELECT COUNT(*) FROM messages");
        rec.r1_batch(
            &mut e.board,
            &batch,
            vec![(reqs[0].clone(), turn.clone(), class)],
            &mut report,
        )
        .unwrap();
        assert!(report.applied.is_empty(), "apply tx rolled back");
    }
    assert_eq!(e.count("SELECT COUNT(*) FROM messages"), msgs_before);
    assert_eq!(
        e.board
            .get_reconcile_request(&reqs[0].id)
            .unwrap()
            .unwrap()
            .status,
        "pending"
    );
    e.tick(&fx, &RecordingSignaller::new());
    assert_eq!(
        e.board
            .get_reconcile_request(&reqs[0].id)
            .unwrap()
            .unwrap()
            .status,
        "superseded"
    );
    assert_eq!(e.turn(TURN).outcome_cause.as_deref(), Some("orphaned"));
    assert_eq!(
        e.count("SELECT COUNT(*) FROM specialist_jobs WHERE retry_mode = 'resume'"),
        1
    );

    // 3. ProvenDead at R1: stays pending through R1, R2 resolves, the sweep supersedes.
    let mut e = env();
    let fx = Fixture::new();
    held(&mut e, &fx);
    let (_, reqs) = e
        .board
        .insert_reconcile_requests(&[TURN.to_string()], "user", "r")
        .unwrap();
    fx.remove(501);
    let report = r1_only(&mut e, &fx, &RecordingSignaller::new());
    assert!(report.applied.is_empty() && report.refused_batches.is_empty());
    assert_eq!(
        e.board
            .get_reconcile_request(&reqs[0].id)
            .unwrap()
            .unwrap()
            .status,
        "pending"
    );
    e.tick(&fx, &RecordingSignaller::new());
    assert_eq!(
        e.board
            .get_reconcile_request(&reqs[0].id)
            .unwrap()
            .unwrap()
            .status,
        "superseded"
    );
    assert_eq!(e.turn(TURN).outcome_cause.as_deref(), Some("orphaned"));
    let _ = ME;
}

// --- job_txn crash boundaries (#724 §4) ------------------------------------------------------

fn no_stuck_rows(e: &Env) {
    assert_eq!(
        e.count("SELECT COUNT(*) FROM specialist_jobs WHERE status = 'running'"),
        0,
        "no stuck running job"
    );
    assert_eq!(
        e.count("SELECT COUNT(*) FROM wakes WHERE status = 'running'"),
        0,
        "no stuck running wake"
    );
    assert_eq!(
        e.count("SELECT COUNT(*) FROM turn_runs WHERE ended_at IS NULL AND reconcile_hold IS NULL"),
        0,
        "no phantom running turn"
    );
}

fn successor_mode(e: &Env, job: &str) -> Option<String> {
    e.board
        .conn()
        .query_row(
            "SELECT retry_mode FROM specialist_jobs WHERE retry_of_job_id = ?1",
            [job],
            |r| r.get(0),
        )
        .ok()
}

#[test]
fn job_txn_crash_after_claim_before_launch_requeues_the_wake() {
    let mut e = env();
    e.board
        .enqueue_wake("lead:alpha", "timer", Some("build-alpha"), None)
        .unwrap();
    e.board
        .conn()
        .execute("UPDATE wakes SET status = 'running'", [])
        .unwrap();
    e.startup(&Fixture::new(), &RecordingSignaller::new());
    assert_eq!(
        e.count(
            "SELECT COUNT(*) FROM wakes WHERE status = 'pending' AND claimed_by_turn_id IS NULL"
        ),
        1
    );
    assert_eq!(e.count("SELECT COUNT(*) FROM turn_runs"), 0);
    no_stuck_rows(&e);
}

#[test]
fn job_txn_crash_after_launch_before_spawn_is_orphaned_and_not_resumable() {
    let mut e = env();
    let job = e.coder_turn(TURN, 500, Some("11111111-2222-4333-8444-555555555555"));
    // Undo the identity write and the transcript: the crash happened before spawn.
    e.board
        .conn()
        .execute(
            "UPDATE turn_runs SET proc_pgid = NULL, proc_starttime = NULL, proc_boot_id = NULL",
            [],
        )
        .unwrap();
    fs::remove_file(e.transcript(TURN)).unwrap();
    e.startup(&Fixture::new(), &RecordingSignaller::new());
    let t = e.turn(TURN);
    assert_eq!(t.outcome_cause.as_deref(), Some("orphaned"));
    assert!(t.runner_session_id.is_none(), "preassigned ID cleared");
    assert_eq!(e.job_status(&job), "interrupted");
    assert_eq!(
        successor_mode(&e, &job).as_deref(),
        Some("fresh_continuation"),
        "no session was ever started, so no resume"
    );
    no_stuck_rows(&e);
}

#[test]
fn job_txn_crash_after_spawn_before_identity_write_kills_by_tag_and_backfills_init() {
    let mut e = env();
    let job = e.coder_turn(TURN, 500, None);
    e.board
        .conn()
        .execute(
            "UPDATE turn_runs SET proc_pgid = NULL, proc_starttime = NULL",
            [],
        )
        .unwrap();
    fs::write(
        e.transcript(TURN),
        "# Autobuild Turn Transcript\n=== STREAM ===\nout| {\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"cl_init\",\"model\":\"m\"}\n",
    )
    .unwrap();
    e.board
        .conn()
        .execute("UPDATE turn_runs SET runner = 'claude'", [])
        .unwrap();
    let fx = Fixture::new().with(900, p(900, 1500, true));
    let fx2 = Arc::clone(&fx);
    let sig = RecordingSignaller::with_effect(move |m, _| fx2.remove(m.pid));
    let report = e.startup(&fx, &sig);
    assert_eq!(report.killed.len(), 1, "tag-only scan found the orphan");
    let t = e.turn(TURN);
    assert_eq!(t.outcome_cause.as_deref(), Some("orphaned"));
    assert_eq!(
        t.runner_session_id.as_deref(),
        Some("cl_init"),
        "Init backfill"
    );
    assert_eq!(e.job_status(&job), "interrupted");
    no_stuck_rows(&e);
}

fn footer(interrupted: Option<&str>, timed_out: bool, exit_code: i32) -> String {
    TurnFooter {
        spawn_error: None,
        interrupted: interrupted.map(str::to_string),
        cancel: None,
        exit_code,
        timed_out,
        duration_ms: 7,
        ended: now_rfc3339(),
        ..TurnFooter::default()
    }
    .render()
}

#[test]
fn job_txn_crash_after_shutdown_footer_before_completion_keeps_interrupted_semantics() {
    let mut e = env();
    let job = e.coder_turn(TURN, 500, Some("sess-1"));
    fs::write(
        e.transcript(TURN),
        format!(
            "# Autobuild Turn Transcript\n=== STREAM ===\nout| x\n{}",
            footer(Some("shutdown"), true, 143)
        ),
    )
    .unwrap();
    e.startup(&Fixture::new(), &RecordingSignaller::new());
    let t = e.turn(TURN);
    assert_eq!(t.outcome.as_deref(), Some("interrupted"));
    assert_eq!(t.outcome_cause.as_deref(), Some("shutdown"));
    assert_eq!(e.job_status(&job), "interrupted");
    assert!(successor_mode(&e, &job).is_some(), "automatic successor");
    assert_eq!(
        e.count("SELECT COUNT(*) FROM wakes WHERE reason = 'specialist_done'"),
        0
    );
    no_stuck_rows(&e);
}

#[test]
fn job_txn_completion_never_committed_after_timeout_footer_keeps_completion_semantics() {
    let mut e = env();
    let job = e.coder_turn(TURN, 500, Some("sess-1"));
    fs::write(
        e.transcript(TURN),
        format!(
            "# Autobuild Turn Transcript\n=== STREAM ===\nout| x\n{}",
            footer(None, true, 124)
        ),
    )
    .unwrap();
    e.startup(&Fixture::new(), &RecordingSignaller::new());
    e.startup(&Fixture::new(), &RecordingSignaller::new());
    let t = e.turn(TURN);
    assert_eq!(t.outcome.as_deref(), Some("timed_out"));
    assert_ne!(e.job_status(&job), "running");
    assert_eq!(
        e.count("SELECT COUNT(*) FROM wakes WHERE reason = 'specialist_done'"),
        1,
        "exactly one wake, even after repeated reconciliation"
    );
    no_stuck_rows(&e);
}

/// #749 (a), real `/proc`: a live `setsid` child tagged with the turn, running plain
/// `sleep 600` (default SIGTERM disposition, so it WOULD die on TERM). R1 refuses the batch,
/// the same pid and starttime stay alive, and nothing but the request rows and one notice change.
#[cfg(target_os = "linux")]
#[test]
fn assume_dead_refuses_verified_live_term_killable_real_proc() {
    use crate::supervisor::orphan::tests::ReapGuard;
    use crate::supervisor::orphan::{PidfdSignaller, RealProcFs};
    // Isolated PID namespace + namespace /proc (#1026): no host process can make the turn
    // unverifiable, so the full-tick variant below must resolve it normally.
    if !crate::test_support::run_in_pid_namespace(
        module_path!(),
        "assume_dead_refuses_verified_live_term_killable_real_proc",
    ) {
        return;
    }
    let mut e = env();
    let turn_id = format!("trn_r1real_{}", std::process::id());
    let mut cmd = std::process::Command::new("sleep");
    cmd.arg("600").env("AB_TURN_ID", &turn_id);
    crate::proc_group::configure_group(&mut cmd, false);
    let _guard = ReapGuard::new(cmd.spawn().expect("spawn sleep"));
    let pid = _guard.pid;
    let start = crate::proc_group::proc_starttime(pid);
    e.coder_turn(&turn_id, i64::from(pid), Some("sess-1"));
    e.board
        .conn()
        .execute(
            "UPDATE turn_runs SET proc_starttime = ?2, proc_boot_id = ?3 WHERE id = ?1",
            params![turn_id, start, crate::proc_group::current_boot_id()],
        )
        .unwrap();
    // Seeded hold (recorded as Unknown when it was created).
    e.board
        .place_hold(&turn_id, "seeded: unknown at hold time", GUARD)
        .unwrap();
    let (_, reqs) = e
        .board
        .insert_reconcile_requests(std::slice::from_ref(&turn_id), "director", "looks dead")
        .unwrap();
    let before = state_snapshot(&e.board);
    let esc_before = escalations(&e);
    let transcript_before = fs::read(e.transcript(&turn_id)).unwrap();
    let real = RealProcFs;
    let sig = RecordingSignaller::new();
    let log = |_: String| {};
    let dir = e.dir.path().to_path_buf();
    let config = e.config.clone();
    let unused = Fixture::new();
    let rec = Reconciler {
        own_live_turns: Vec::new(),
        procfs: &real,
        ..mk(&dir, &config, &unused, &sig, &log)
    };
    let mut report = ReconcileReport::default();
    rec.r1(&mut e.board, &mut report).unwrap();
    assert_eq!(report.refused_batches.len(), 1, "{report:?}");
    assert!(sig.sent().is_empty());
    assert_eq!(
        crate::proc_group::proc_starttime(pid),
        start,
        "same pid and starttime still alive"
    );
    assert_eq!(state_snapshot(&e.board), before);
    assert_eq!(escalations(&e), esc_before + 1);
    assert_eq!(fs::read(e.transcript(&turn_id)).unwrap(), transcript_before);
    let r = e.board.get_reconcile_request(&reqs[0].id).unwrap().unwrap();
    assert_eq!(r.status, "refused");
    assert!(
        r.result
            .as_deref()
            .unwrap()
            .contains(&format!("\"pid\":{pid}"))
    );

    // Independent R2 (full tick, real signaller): R1 has nothing pending; the ordinary reaper
    // kills the live child and resolves the turn through the normal orphaned path.
    let pidfd = PidfdSignaller;
    let rec = Reconciler {
        own_live_turns: Vec::new(),
        procfs: &real,
        signaller: &pidfd,
        ..mk(&dir, &config, &unused, &sig, &log)
    };
    rec.tick(&mut e.board).unwrap();
    let st = crate::proc_group::proc_starttime(pid);
    let state = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    assert!(
        st.is_none()
            || state
                .rsplit_once(')')
                .is_some_and(|(_, r)| r.trim_start().starts_with('Z')),
        "the child was killed by R2: {state}"
    );
    let r = e.board.get_reconcile_request(&reqs[0].id).unwrap().unwrap();
    assert_eq!(r.status, "refused", "the request stays refused");
    let t = e.turn(&turn_id);
    assert!(t.ended_at.is_some(), "{t:?}");
    assert_eq!(t.outcome_cause.as_deref(), Some("orphaned"));
    assert_eq!(t.reconcile_hold, None);
    assert_eq!(
        e.count("SELECT COUNT(*) FROM turn_runs WHERE outcome_cause = 'assumed-dead'"),
        0
    );
    assert_eq!(
        e.count("SELECT COUNT(*) FROM specialist_jobs WHERE retry_mode = 'resume'"),
        1,
        "auto-resume successor"
    );
}

// --- CP6 tail (#1025 items 1-4): coordinator variants ----------------------------------------

impl Env {
    /// Launches an open coordinator turn (`lead:alpha` or `director`) that owns two claimed
    /// wakes (one message-bearing) and its `turn:<actor>` lease, with a recorded identity
    /// (`pgid`, starttime 1000, boot `boot-a`) and a transcript without a footer.
    fn coordinator_turn(
        &mut self,
        actor: &str,
        turn_id: &str,
        pgid: i64,
        session: Option<&str>,
        resumed_from: Option<&str>,
    ) -> Vec<i64> {
        self.coordinator_turn_captured(actor, turn_id, pgid, session, resumed_from, None)
    }

    /// [`Env::coordinator_turn`] for a reactive Director launched through the runner capture with
    /// a persisted `[director.fallback]` / cooldown snapshot (T-58 launch facts).
    fn director_turn_with_facts(
        &mut self,
        turn_id: &str,
        pgid: i64,
        fallback: Option<&DirectorFallbackConfig>,
    ) -> Vec<i64> {
        self.coordinator_turn_captured(
            "director",
            turn_id,
            pgid,
            None,
            None,
            Some(DirectorFallbackSnapshot {
                fallback,
                cooldown_seconds: 1800,
            }),
        )
    }

    fn coordinator_turn_captured(
        &mut self,
        actor: &str,
        turn_id: &str,
        pgid: i64,
        session: Option<&str>,
        resumed_from: Option<&str>,
        director_fallback: Option<DirectorFallbackSnapshot<'_>>,
    ) -> Vec<i64> {
        let (build_id, ch) = if actor == "director" {
            (None, "general".to_string())
        } else {
            (Some(self.build_id.clone()), "build-alpha".to_string())
        };
        let msg = self
            .board
            .post_message(&ch, None, "user", "ping", &[])
            .unwrap();
        // Posting wakes the coordinator (message-bearing); add a non-message wake too.
        self.board.enqueue_wake(actor, "timer", None, None).unwrap();
        let ids: Vec<i64> = self
            .board
            .claim_wakes_for_target(actor)
            .unwrap()
            .iter()
            .map(|w| w.id)
            .collect();
        assert!(ids.len() >= 2, "{ids:?}");
        let holder = format!("supervisor:me:{turn_id}");
        assert!(
            self.board
                .acquire_lease(&format!("turn:{actor}"), &holder, 120)
                .unwrap()
        );
        let mut delivery = PromptDelivery::new();
        delivery.set_through(&ch, msg.id);
        let rel = format!("runs/{turn_id}.log");
        let role = if actor == "director" {
            "director"
        } else {
            "lead"
        };
        let config_runner = self.config.resolve_role(role);
        let expected = self
            .board
            .preview_effective_runner(
                &crate::runner_overrides::RunnerTarget {
                    role,
                    build_id: build_id.as_deref(),
                    spawn: None,
                },
                &config_runner,
            )
            .unwrap()
            .runner;
        let runner = expected.runner.clone();
        let spec = LaunchSpec {
            capture: director_fallback.map(|snap| RunnerCapture {
                target: crate::runner_overrides::RunnerTarget {
                    role,
                    build_id: build_id.as_deref(),
                    spawn: None,
                },
                config_runner: &config_runner,
                expected: &expected,
                director_fallback: Some(snap),
            }),
            review_turns_interval: 0,
            turn_id,
            actor,
            build_id: build_id.as_deref(),
            runner: &runner,
            model: None,
            transcript_path: &rel,
            supervisor_holder: GUARD,
            lease_holder: Some(&holder),
            resumed_from_turn_id: resumed_from,
            runner_session_id: session,
            session_source: session.map(|_| {
                if resumed_from.is_some() {
                    SessionSource::Resumed
                } else {
                    SessionSource::Preassigned
                }
            }),
            prompt_delivery: Some(&delivery),
            claimed_wake_ids: &ids,
            specialist: None,
            resume: None,
        };
        self.board.launch_turn_captured(&spec).unwrap().unwrap();
        self.board
            .record_turn_process(
                turn_id,
                &ProcessIdentity {
                    pgid,
                    starttime: Some(1000),
                    boot_id: Some("boot-a".into()),
                },
                GUARD,
            )
            .unwrap();
        let path = self.transcript(turn_id);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            "# Autobuild Turn Transcript\n=== STREAM ===\nout| working\n",
        )
        .unwrap();
        ids
    }

    fn resume_ctx(&self, actor: &str, cap: u32) -> crate::board::lifecycle::ResumeContext {
        crate::board::lifecycle::ResumeContext {
            runner: self.turn_runner(actor),
            model: None,
            adapter_supports_resume: true,
            workdir_exists: true,
            resume_interrupted: true,
            max_resume_chain: cap,
        }
    }

    fn turn_runner(&self, actor: &str) -> String {
        self.board
            .conn()
            .query_row(
                "SELECT runner FROM turn_runs WHERE actor = ?1 ORDER BY rowid DESC LIMIT 1",
                params![actor],
                |r| r.get(0),
            )
            .unwrap()
    }

    /// The candidate the next coordinator turn of `actor` would resume, if any.
    fn next_resume(&self, actor: &str, cap: u32) -> Option<TurnRun> {
        crate::resume::coordinator_resume_plan(&self.board, actor, &self.resume_ctx(actor, cap))
            .unwrap()
            .ok()
            .map(|p| p.candidate)
    }

    /// Wakes are back to `pending` with no owner.
    fn requeued(&self, ids: &[i64]) -> bool {
        ids.iter().all(|id| {
            self.board
                .conn()
                .query_row(
                    "SELECT status = 'pending' AND claimed_by_turn_id IS NULL FROM wakes WHERE id = ?1",
                    params![id],
                    |r| r.get::<_, bool>(0),
                )
                .unwrap()
        })
    }
}

/// #736 §A test 4, lead variant: `--assume-dead` on a held lead turn requeues its wakes by
/// owner, releases the holds, audits once per channel, and the next lead turn runs **fresh**.
#[test]
fn assume_dead_lead_requeues_wakes_and_next_lead_turn_is_fresh() {
    let mut e = env();
    let wakes = e.coordinator_turn("lead:alpha", TURN, 600, Some("sess-L"), None);
    let fx = Fixture::new().with(601, p(600, 1001, false));
    e.startup(&fx, &RecordingSignaller::new());
    assert!(e.turn(TURN).reconcile_hold.is_some(), "held");
    assert_eq!(
        e.count("SELECT COUNT(*) FROM leases WHERE resource = 'turn:lead:alpha' AND holder = 'orphan-hold:trn_orphan'"),
        1
    );
    let esc0 = escalations(&e);
    let build0 = e.count("SELECT COUNT(*) FROM messages WHERE channel_id = 'build-alpha'");
    e.board
        .insert_reconcile_requests(&[TURN.to_string()], "user", "lead box wiped")
        .unwrap();
    let report = e.tick(&fx, &RecordingSignaller::new());
    assert_eq!(report.applied.len(), 1, "{report:?}");
    let t = e.turn(TURN);
    assert_eq!(t.outcome.as_deref(), Some("interrupted"));
    assert_eq!(t.outcome_cause.as_deref(), Some("assumed-dead"));
    assert!(
        t.reconcile_note
            .as_deref()
            .unwrap()
            .contains("lead box wiped")
    );
    assert!(e.requeued(&wakes), "wakes requeued by owner");
    assert_eq!(
        e.count("SELECT COUNT(*) FROM leases WHERE resource = 'turn:lead:alpha'"),
        0
    );
    assert_eq!(escalations(&e), esc0 + 1);
    assert_eq!(
        e.count("SELECT COUNT(*) FROM messages WHERE channel_id = 'build-alpha'"),
        build0 + 1
    );
    assert_eq!(
        e.board.get_build_by_slug("alpha").unwrap().unwrap().status,
        "active"
    );
    assert!(
        fs::read_to_string(e.transcript(TURN))
            .unwrap()
            .contains("interrupted: assumed-dead")
    );
    assert!(
        e.next_resume("lead:alpha", 3).is_none(),
        "an assumed-dead turn is never resumed: the next lead turn is fresh (no --resume)"
    );
}

/// #736 §A test 5: the `--director` form on a held reactive Director turn.
#[test]
fn assume_dead_director_form_releases_and_next_director_turn_is_fresh() {
    let mut e = env();
    let wakes = e.coordinator_turn("director", TURN, 600, Some("sess-D"), None);
    let fx = Fixture::new().with(601, p(600, 1001, false));
    e.startup(&fx, &RecordingSignaller::new());
    assert!(e.turn(TURN).reconcile_hold.is_some(), "held");
    assert_eq!(
        e.board.get_build_by_slug("alpha").unwrap().unwrap().status,
        "active",
        "a Director hold blocks no build"
    );
    let general = |e: &Env| {
        e.count("SELECT COUNT(*) FROM messages WHERE channel_id = 'general' AND author = 'system'")
    };
    let (esc0, gen0) = (escalations(&e), general(&e));
    e.board
        .insert_reconcile_requests(&[TURN.to_string()], "user", "director host gone")
        .unwrap();
    let report = e.tick(&fx, &RecordingSignaller::new());
    assert_eq!(report.applied.len(), 1, "{report:?}");
    assert_eq!(e.turn(TURN).outcome_cause.as_deref(), Some("assumed-dead"));
    assert!(e.requeued(&wakes));
    assert_eq!(
        e.count("SELECT COUNT(*) FROM leases WHERE holder LIKE 'orphan-hold:%'"),
        0
    );
    assert_eq!(escalations(&e), esc0 + 1, "one audit post in #escalations");
    assert_eq!(general(&e), gen0 + 1, "one audit post in #general");
    let audit = e.count(
        "SELECT COUNT(*) FROM messages WHERE body LIKE '%director host gone%' AND channel_id IN ('escalations', 'general')",
    );
    assert_eq!(audit, 2);
    assert!(
        e.next_resume("director", 3).is_none(),
        "next Director turn is fresh"
    );
}

/// #736 §B4 lead + coder: both orphaned groups are killed before dispatch; the lead's wakes are
/// requeued by owner and the next lead turn resumes the same native session; the coder gets a
/// resume successor.
#[test]
fn crash_restart_lead_and_coder_requeues_lead_wakes_and_lead_resumes_same_session() {
    let mut e = env();
    let wakes = e.coordinator_turn("lead:alpha", "trn_lead", 600, Some("sess-L"), None);
    let job = e.coder_turn(TURN, 500, Some("sess-C"));
    let fx = Fixture::new()
        .with(600, p(600, 1000, false))
        .with(601, p(600, 1100, true))
        .with(500, p(500, 1000, false));
    // 601 is a member of the lead's group; the lead leader (600) is verified alive.
    let fx2 = Arc::clone(&fx);
    let sig = RecordingSignaller::with_effect(move |m, _| fx2.remove(m.pid));
    let report = e.startup(&fx, &sig);
    assert_eq!(report.killed.len(), 2, "{report:?}");
    assert!(fx.procs.lock().unwrap().is_empty(), "every orphan killed");
    let lead = e.turn("trn_lead");
    assert_eq!(lead.outcome_cause.as_deref(), Some("orphaned"));
    assert!(e.requeued(&wakes), "lead wakes requeued by owner");
    assert_eq!(
        e.count("SELECT COUNT(*) FROM leases WHERE resource = 'turn:lead:alpha'"),
        0
    );
    let next = e.next_resume("lead:alpha", 3).expect("the lead resumes");
    assert_eq!(next.id, "trn_lead");
    assert_eq!(
        next.runner_session_id.as_deref(),
        Some("sess-L"),
        "same session"
    );
    assert_eq!(successor_mode(&e, &job).as_deref(), Some("resume"));
    assert_eq!(
        escalations(&e),
        0,
        "no escalation for an orphaned interruption"
    );
    no_stuck_rows(&e);
}

fn shutdown_footer_before_completion(e: &Env, turn_id: &str) {
    fs::write(
        e.transcript(turn_id),
        format!(
            "# Autobuild Turn Transcript\n=== STREAM ===\nout| x\n{}",
            footer(Some("shutdown"), true, 143)
        ),
    )
    .unwrap();
}

/// `crash_after_shutdown_footer_*`, lead: the worker wrote the shutdown footer and died before
/// the completion commit. Reconcile (proven dead) uses the footer: exactly the claimed wakes back
/// to `pending`, cursor unchanged, no ADR 009 escalation, and the next lead turn resumes.
#[test]
fn crash_after_shutdown_footer_lead_requeues_claimed_wakes_and_resumes() {
    let mut e = env();
    let wakes = e.coordinator_turn("lead:alpha", TURN, 600, Some("sess-L"), None);
    // A wake that arrives after the launch is not the turn's.
    let late = e
        .board
        .enqueue_wake("lead:alpha", "timer", None, None)
        .unwrap();
    let cursor0 = e.board.get_cursor("lead:alpha", "build-alpha").unwrap();
    shutdown_footer_before_completion(&e, TURN);
    e.startup(&Fixture::new(), &RecordingSignaller::new());
    let t = e.turn(TURN);
    assert_eq!(t.outcome.as_deref(), Some("interrupted"));
    assert_eq!(t.outcome_cause.as_deref(), Some("shutdown"));
    assert!(e.requeued(&wakes));
    assert!(!wakes.contains(&late.id));
    assert_eq!(
        e.count(&format!(
            "SELECT COUNT(*) FROM wakes WHERE id = {} AND status = 'pending'",
            late.id
        )),
        1
    );
    assert_eq!(
        e.board.get_cursor("lead:alpha", "build-alpha").unwrap(),
        cursor0
    );
    assert_eq!(escalations(&e), 0, "no ADR 009 escalation");
    assert_eq!(
        e.next_resume("lead:alpha", 3).map(|t| t.id).as_deref(),
        Some(TURN)
    );
    no_stuck_rows(&e);
}

/// `crash_after_shutdown_footer_*`, reactive Director: wakes requeued, no failover notice, and
/// the next Director turn resumes.
#[test]
fn crash_after_shutdown_footer_director_requeues_and_resumes_without_failover() {
    let mut e = env();
    let wakes = e.coordinator_turn("director", TURN, 600, Some("sess-D"), None);
    shutdown_footer_before_completion(&e, TURN);
    let general0 =
        e.count("SELECT COUNT(*) FROM messages WHERE channel_id = 'general' AND author = 'system'");
    e.startup(&Fixture::new(), &RecordingSignaller::new());
    let t = e.turn(TURN);
    assert_eq!(t.outcome.as_deref(), Some("interrupted"));
    assert_eq!(t.outcome_cause.as_deref(), Some("shutdown"));
    assert!(e.requeued(&wakes));
    assert_eq!(escalations(&e), 0);
    assert_eq!(
        e.count("SELECT COUNT(*) FROM messages WHERE channel_id = 'general' AND author = 'system'"),
        general0,
        "no failover notice"
    );
    assert_eq!(
        e.next_resume("director", 3).map(|t| t.id).as_deref(),
        Some(TURN)
    );
    no_stuck_rows(&e);
}

// --- T-58: recovered failed Director turns run ADR 009 failover from persisted launch facts ----

fn general_system_notices(e: &Env) -> Vec<String> {
    e.board
        .conn()
        .prepare(
            "SELECT body FROM messages WHERE channel_id = 'general' AND author = 'system' ORDER BY id",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn t58_fallback() -> DirectorFallbackConfig {
    DirectorFallbackConfig {
        runner: "sh:echo ok".into(),
        model: None,
        args: vec![],
    }
}

/// A coordinator (Director or Lead) wrote a failure footer (`exit_code`, optionally timed out)
/// after `line`, then its supervisor died before the completion commit.
fn failed_footer_before_completion(e: &Env, turn_id: &str, line: &str, timed_out: bool) {
    fs::write(
        e.transcript(turn_id),
        format!(
            "# Autobuild Turn Transcript\n=== STREAM ===\nout| {line}\n{}",
            footer(None, timed_out, if timed_out { 124 } else { 3 })
        ),
    )
    .unwrap();
}

/// Startup reconcile of a proven-dead failed (or timed-out) Director turn with persisted launch
/// facts fails over exactly like a live completion: pending system override, wakes requeued,
/// cursor unchanged, and the `#general` notice carries the transcript tail.
#[test]
fn startup_reconcile_failed_director_footer_with_launch_facts_fails_over() {
    for timed_out in [false, true] {
        let mut e = env();
        let fb = t58_fallback();
        let wakes = e.director_turn_with_facts(TURN, 600, Some(&fb));
        let cursor0 = e.board.get_cursor("director", "general").unwrap();
        failed_footer_before_completion(&e, TURN, "PRIMARY BOOM", timed_out);
        e.startup(&Fixture::new(), &RecordingSignaller::new());
        let t = e.turn(TURN);
        let want = if timed_out { "timed_out" } else { "failed" };
        assert_eq!(t.outcome.as_deref(), Some(want));
        let o = e.board.get_runner_override("director").unwrap().unwrap();
        assert_eq!(o.set_by, "system");
        assert_eq!(o.runner, "sh:echo ok");
        assert_eq!(o.source_turn_id.as_deref(), Some(TURN));
        assert!(o.is_pending());
        assert!(e.requeued(&wakes));
        assert_eq!(e.board.get_cursor("director", "general").unwrap(), cursor0);
        let notices = general_system_notices(&e);
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0].contains("failing over"), "{}", notices[0]);
        assert!(notices[0].contains("PRIMARY BOOM"), "{}", notices[0]);
        no_stuck_rows(&e);

        // Rerun: already finalized, nothing duplicated.
        e.startup(&Fixture::new(), &RecordingSignaller::new());
        assert_eq!(general_system_notices(&e).len(), 1);
        assert_eq!(e.count("SELECT COUNT(*) FROM runner_overrides"), 1);
    }
}

/// The recovered fallback attempt gives up, and the notice carries both the fallback's tail and
/// the primary turn's transcript tail (read by reconcile from the override's `source_turn_id`).
#[test]
fn startup_reconcile_failed_fallback_attempt_gives_up_with_primary_tail() {
    let mut e = env();
    let fb = t58_fallback();
    e.director_turn_with_facts("trn_primary", 600, Some(&fb));
    failed_footer_before_completion(&e, "trn_primary", "PRIMARY BOOM", false);
    e.startup(&Fixture::new(), &RecordingSignaller::new());
    assert!(
        e.board
            .get_runner_override("director")
            .unwrap()
            .unwrap()
            .is_pending()
    );

    let wakes = e.director_turn_with_facts("trn_fallback", 601, Some(&fb));
    assert_eq!(e.turn("trn_fallback").runner, "sh:echo ok");
    failed_footer_before_completion(&e, "trn_fallback", "FALLBACK BOOM", false);
    e.startup(&Fixture::new(), &RecordingSignaller::new());
    assert_eq!(e.turn("trn_fallback").outcome.as_deref(), Some("failed"));
    for id in &wakes {
        assert_eq!(
            e.count(&format!(
                "SELECT COUNT(*) FROM wakes WHERE id = {id} AND status = 'done'"
            )),
            1
        );
    }
    assert_eq!(
        e.count("SELECT COUNT(*) FROM timers WHERE target = 'director' AND status = 'pending'"),
        1
    );
    let o = e.board.get_runner_override("director").unwrap().unwrap();
    assert_eq!(o.set_by, "system");
    assert!(o.expires_at.is_some());
    let notices = general_system_notices(&e);
    let last = notices.last().unwrap();
    assert!(last.starts_with("Director is down"), "{last}");
    assert!(last.contains("Primary failure:"), "{last}");
    assert!(last.contains("PRIMARY BOOM"), "{last}");
    assert!(last.contains("FALLBACK BOOM"), "{last}");
    no_stuck_rows(&e);
}

/// A legacy row (no persisted facts) keeps today's behavior: requeue on the current selection,
/// no override, timer or notice. A shutdown footer bypasses failover even with facts.
#[test]
fn startup_reconcile_failed_director_footer_legacy_row_requeues() {
    let mut e = env();
    let wakes = e.coordinator_turn("director", TURN, 600, None, None);
    assert!(e.turn(TURN).director_launch.is_none());
    failed_footer_before_completion(&e, TURN, "PRIMARY BOOM", false);
    e.startup(&Fixture::new(), &RecordingSignaller::new());
    assert_eq!(e.turn(TURN).outcome.as_deref(), Some("failed"));
    assert!(e.requeued(&wakes));
    assert!(e.board.get_runner_override("director").unwrap().is_none());
    assert_eq!(e.count("SELECT COUNT(*) FROM timers"), 0);
    assert!(general_system_notices(&e).is_empty());
    no_stuck_rows(&e);

    let mut e = env();
    let fb = t58_fallback();
    let wakes = e.director_turn_with_facts(TURN, 600, Some(&fb));
    shutdown_footer_before_completion(&e, TURN);
    e.startup(&Fixture::new(), &RecordingSignaller::new());
    assert_eq!(e.turn(TURN).outcome.as_deref(), Some("interrupted"));
    assert!(e.requeued(&wakes));
    assert!(e.board.get_runner_override("director").unwrap().is_none());
    assert!(general_system_notices(&e).is_empty());
    no_stuck_rows(&e);
}

// --- T-85: recovered failed Lead turns escalate with the live transcript-tail snippet --------

fn escalation_bodies(e: &Env) -> Vec<String> {
    e.board
        .conn()
        .prepare("SELECT body FROM messages WHERE channel_id = 'escalations' ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

impl Env {
    /// Wakes are `done` (consumed, not requeued).
    fn completed(&self, ids: &[i64]) -> bool {
        ids.iter().all(|id| {
            self.board
                .conn()
                .query_row(
                    "SELECT status = 'done' FROM wakes WHERE id = ?1",
                    params![id],
                    |r| r.get::<_, bool>(0),
                )
                .unwrap()
        })
    }
}

/// The snippet the live worker would quote for this lead turn's footer: the supervisor's own
/// `coordinator_failure` over the same transcript.
fn live_lead_snippet(e: &Env, turn_id: &str, timed_out: bool) -> String {
    let rel = format!("runs/{turn_id}.log");
    let exit_code = if timed_out { 124 } else { 3 };
    let out = crate::runner::TurnOutput {
        exit_code,
        timed_out,
        duration_ms: 7,
        transcript_rel_path: rel.clone(),
        tail_excerpt: String::new(),
        usage: Default::default(),
        shutdown_interrupted: false,
        classified: Classified::new(
            if timed_out {
                TurnOutcome::TimedOut
            } else {
                TurnOutcome::Failed
            },
            None,
            Some(exit_code),
        ),
    };
    crate::supervisor::coordinator_failure(&Ok(out), 30, e.dir.path(), &rel)
        .expect("a failed turn yields failure facts")
        .snippet
}

/// A Lead turn that crashed between its failure footer and the completion commit recovers with
/// exactly the snippet the live path would post (status from the footer), completes its wakes,
/// acks its cursor, and a second reconcile changes nothing.
#[test]
fn startup_reconcile_failed_lead_footer_escalates_with_live_snippet() {
    for timed_out in [false, true] {
        let mut e = env();
        let wakes = e.coordinator_turn("lead:alpha", TURN, 600, Some("sess-L"), None);
        let cursor0 = e.board.get_cursor("lead:alpha", "build-alpha").unwrap();
        failed_footer_before_completion(&e, TURN, "LEAD BOOM", timed_out);
        e.startup(&Fixture::new(), &RecordingSignaller::new());
        let t = e.turn(TURN);
        let want = if timed_out { "timed_out" } else { "failed" };
        assert_eq!(t.outcome.as_deref(), Some(want));

        let live = live_lead_snippet(&e, TURN, timed_out);
        assert!(live.contains("LEAD BOOM"), "{live}");
        let status = if timed_out {
            "timed out (exit 124)"
        } else {
            "exit 3"
        };
        let expected = crate::board::failover::lead_failure_body(
            "alpha",
            TURN,
            status,
            &format!("runs/{TURN}.log"),
            &live,
        );
        let bodies = escalation_bodies(&e);
        assert_eq!(bodies, vec![expected], "timed_out={timed_out}");
        assert!(e.completed(&wakes));
        assert!(e.board.get_cursor("lead:alpha", "build-alpha").unwrap() > cursor0);
        no_stuck_rows(&e);

        // Rerun: already finalized, nothing duplicated or rewritten.
        e.startup(&Fixture::new(), &RecordingSignaller::new());
        e.tick(&Fixture::new(), &RecordingSignaller::new());
        assert_eq!(escalation_bodies(&e), bodies);
        assert_eq!(e.turn(TURN).outcome.as_deref(), Some(want));
        no_stuck_rows(&e);
    }
}

/// The resume-failure gate is `failed` only: a recovered resumed Lead turn that failed requeues
/// for a fresh retry without escalating, while a resumed Lead turn that timed out still escalates
/// with its transcript tail.
#[test]
fn startup_reconcile_resumed_lead_footer_escalates_only_on_timeout() {
    // An earlier interrupted lead turn whose session the turn under test resumed.
    fn resumed_lead_turn(e: &mut Env) -> Vec<i64> {
        e.coordinator_turn("lead:alpha", "trn_prev", 500, Some("sess-L"), None);
        shutdown_footer_before_completion(e, "trn_prev");
        e.startup(&Fixture::new(), &RecordingSignaller::new());
        e.coordinator_turn("lead:alpha", TURN, 600, Some("sess-L"), Some("trn_prev"))
    }

    let mut e = env();
    let wakes = resumed_lead_turn(&mut e);
    failed_footer_before_completion(&e, TURN, "LEAD BOOM", false);
    e.startup(&Fixture::new(), &RecordingSignaller::new());
    assert_eq!(e.turn(TURN).outcome.as_deref(), Some("failed"));
    assert!(e.requeued(&wakes));
    assert_eq!(
        escalations(&e),
        0,
        "a resume failure is retried, not escalated"
    );
    no_stuck_rows(&e);

    let mut e = env();
    let wakes = resumed_lead_turn(&mut e);
    failed_footer_before_completion(&e, TURN, "LEAD BOOM", true);
    e.startup(&Fixture::new(), &RecordingSignaller::new());
    assert_eq!(e.turn(TURN).outcome.as_deref(), Some("timed_out"));
    let bodies = escalation_bodies(&e);
    assert_eq!(bodies.len(), 1, "{bodies:?}");
    assert!(bodies[0].contains("timed out (exit 124)"), "{}", bodies[0]);
    assert!(bodies[0].contains("LEAD BOOM"), "{}", bodies[0]);
    assert!(e.completed(&wakes));
    no_stuck_rows(&e);
}

/// Empty-stream coverage: a failed Lead footer with no stream output to quote escalates with an
/// empty snippet (no fenced block), the same body the live path would post.
#[test]
fn startup_reconcile_failed_lead_footer_with_empty_stream_escalates_without_snippet() {
    let mut e = env();
    let wakes = e.coordinator_turn("lead:alpha", TURN, 600, Some("sess-L"), None);
    fs::write(
        e.transcript(TURN),
        format!(
            "# Autobuild Turn Transcript\n=== STREAM ===\n{}",
            footer(None, false, 3)
        ),
    )
    .unwrap();
    e.startup(&Fixture::new(), &RecordingSignaller::new());
    assert_eq!(e.turn(TURN).outcome.as_deref(), Some("failed"));
    assert_eq!(live_lead_snippet(&e, TURN, false), "");
    let expected = crate::board::failover::lead_failure_body(
        "alpha",
        TURN,
        "exit 3",
        &format!("runs/{TURN}.log"),
        "",
    );
    assert_eq!(escalation_bodies(&e), vec![expected]);
    assert!(e.completed(&wakes));
    no_stuck_rows(&e);
}

/// `crash_after_shutdown_footer_*`, interrupted resumed turn (r1 of a chain): `interrupted`, not
/// a resume failure (D1). It resumes again while the chain is under the cap, else fresh; there is
/// never a `fresh_retry`.
#[test]
fn crash_after_shutdown_footer_resumed_chain_resumes_under_cap_else_fresh() {
    let mut e = env();
    // r0: an earlier interrupted lead turn whose session r1 resumed.
    let w0 = e.coordinator_turn("lead:alpha", "trn_r0", 600, Some("sess-L"), None);
    shutdown_footer_before_completion(&e, "trn_r0");
    e.startup(&Fixture::new(), &RecordingSignaller::new());
    assert!(e.requeued(&w0));
    let w1 = e.coordinator_turn("lead:alpha", TURN, 700, Some("sess-L"), Some("trn_r0"));
    shutdown_footer_before_completion(&e, TURN);
    e.startup(&Fixture::new(), &RecordingSignaller::new());
    let t = e.turn(TURN);
    assert_eq!(
        t.outcome.as_deref(),
        Some("interrupted"),
        "not a resume failure"
    );
    assert_eq!(t.outcome_cause.as_deref(), Some("shutdown"));
    assert_eq!(t.resumed_from_turn_id.as_deref(), Some("trn_r0"));
    assert!(e.requeued(&w1));
    assert_eq!(escalations(&e), 0, "no escalation");
    assert_eq!(
        e.count("SELECT COUNT(*) FROM specialist_jobs WHERE retry_mode = 'fresh_retry'"),
        0
    );
    let next = e
        .next_resume("lead:alpha", 3)
        .expect("chain 2 < cap 3 resumes");
    assert_eq!(next.id, TURN);
    assert_eq!(next.runner_session_id.as_deref(), Some("sess-L"));
    assert!(
        e.next_resume("lead:alpha", 1).is_none(),
        "at the cap the next turn is fresh"
    );
    no_stuck_rows(&e);
}

/// #724 §3 fail closed, real `/proc` (#1025 item 5), inside an isolated PID namespace: the
/// leader exits and an untagged `env -i` pgid member keeps running. The turn is held (build
/// blocked, one escalation, `orphan-hold:` write lease, nothing dispatched, zero signals). Once
/// the member is killed, the next tick proves the turn dead, resolves it and unblocks the build.
#[cfg(target_os = "linux")]
#[test]
fn fail_closed_real_proc_untagged_member_holds_then_unblocks_after_kill() {
    use crate::supervisor::orphan::RealProcFs;
    if !crate::test_support::run_in_pid_namespace(
        module_path!(),
        "fail_closed_real_proc_untagged_member_holds_then_unblocks_after_kill",
    ) {
        return;
    }
    let mut e = env();
    let mut cmd = std::process::Command::new("sh");
    cmd.args([
        "-c",
        "env -i sleep 600 </dev/null >/dev/null 2>&1 & echo $!",
    ])
    .env("AB_TURN_ID", TURN)
    .stdout(std::process::Stdio::piped());
    crate::proc_group::configure_group(&mut cmd, false);
    let leader = cmd.spawn().expect("spawn leader");
    let pgid = leader.id();
    // Unreaped, the leader's stat stays readable (as a zombie) after it exits.
    let leader_start = crate::proc_group::proc_starttime(pgid);
    assert!(leader_start.is_some());
    let out = leader.wait_with_output().unwrap();
    let member: i32 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
    let kill_member = || unsafe {
        // SAFETY: plain kill(2); the namespace init (this process) adopts and never reaps the
        // member, so its PID cannot be recycled.
        libc::kill(member, libc::SIGKILL);
    };
    struct KillOnDrop<F: Fn()>(F);
    impl<F: Fn()> Drop for KillOnDrop<F> {
        fn drop(&mut self) {
            (self.0)()
        }
    }
    let _guard = KillOnDrop(kill_member);
    // `$!` is the forked subshell; wait until it has exec'd `env -i` -> `sleep`.
    let t0 = std::time::Instant::now();
    while fs::read_to_string(format!("/proc/{member}/comm"))
        .unwrap_or_default()
        .trim()
        != "sleep"
    {
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "member never exec'd sleep"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let environ = fs::read(format!("/proc/{member}/environ")).unwrap();
    assert!(
        !environ.windows(10).any(|w| w == b"AB_TURN_ID"),
        "env -i member is untagged"
    );
    let job = e.coder_turn(TURN, i64::from(pgid), Some("sess-1"));
    e.board
        .conn()
        .execute(
            "UPDATE turn_runs SET proc_starttime = ?2, proc_boot_id = ?3 WHERE id = ?1",
            params![TURN, leader_start, crate::proc_group::current_boot_id()],
        )
        .unwrap();
    let real = RealProcFs;
    let sig = RecordingSignaller::new();
    let logs = Arc::clone(&e.logs);
    let log = move |l: String| logs.lock().unwrap().push(l);
    let dir = e.dir.path().to_path_buf();
    let config = e.config.clone();
    let unused = Fixture::new();
    let rec = Reconciler {
        own_live_turns: Vec::new(),
        procfs: &real,
        ..mk(&dir, &config, &unused, &sig, &log)
    };
    let report = rec.startup(&mut e.board).unwrap();
    assert_eq!(report.held.len(), 1, "{report:?}");
    assert!(
        sig.sent().is_empty(),
        "an unverifiable turn is never signalled"
    );
    let t = e.turn(TURN);
    assert!(t.ended_at.is_none());
    assert!(
        t.reconcile_hold
            .as_deref()
            .unwrap()
            .contains(&format!("pgid member {member}")),
        "{t:?}"
    );
    let b = e.board.get_build_by_slug("alpha").unwrap().unwrap();
    assert_eq!(b.status, "blocked");
    assert_eq!(escalations(&e), 1);
    assert_eq!(
        e.count("SELECT COUNT(*) FROM leases WHERE resource = 'worktree-write:alpha' AND holder = 'orphan-hold:trn_orphan'"),
        1
    );
    assert_eq!(
        e.count("SELECT COUNT(*) FROM turn_runs"),
        1,
        "nothing dispatched"
    );
    assert_eq!(e.job_status(&job), "running");
    // A second tick while the member lives changes nothing (still held, no new escalation).
    rec.tick(&mut e.board).unwrap();
    assert!(e.turn(TURN).reconcile_hold.is_some());
    assert_eq!(escalations(&e), 1, "deduplicated");

    kill_member();
    let t0 = std::time::Instant::now();
    loop {
        let st = fs::read_to_string(format!("/proc/{member}/stat")).unwrap_or_default();
        if st.is_empty()
            || st
                .rsplit_once(')')
                .is_some_and(|(_, r)| r.trim_start().starts_with('Z'))
        {
            break;
        }
        assert!(t0.elapsed() < Duration::from_secs(5), "member never died");
        std::thread::sleep(Duration::from_millis(10));
    }
    rec.tick(&mut e.board).unwrap();
    let t = e.turn(TURN);
    assert!(t.ended_at.is_some(), "{t:?}");
    assert_eq!(t.outcome_cause.as_deref(), Some("orphaned"));
    assert_eq!(t.reconcile_hold, None);
    assert_eq!(
        e.board.get_build_by_slug("alpha").unwrap().unwrap().status,
        "active",
        "build unblocked"
    );
    assert_eq!(
        e.count("SELECT COUNT(*) FROM leases WHERE holder LIKE 'orphan-hold:%'"),
        0
    );
    assert!(sig.sent().is_empty());
    no_stuck_rows(&e);
}
