//! Real-Board ephemeral fixture workspace generator (`ab ui --fixture`).
//!
//! Populates a temporary workspace exclusively through real [`Board`] and
//! [`Service`] APIs plus real artifact files under `.autobuild/artifacts/` so
//! both the TUI and opt-in Web UI exercise the exact same SQLite queries,
//! transcript file tailing, and unread/attention calculations as live repos
//! without touching any host repository state.

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, Utc};
use clap::ValueEnum;
use rusqlite::params;
use tempfile::TempDir;

use crate::board::{
    Attachment, Board, CommandResultRecord, PostOptions, TurnUsage, build_channel_id,
    turn_transcript_rel_path,
};
use crate::config::{CONFIG_FILE, artifacts_dir, board_db_path, worktrees_dir};
use crate::service::Service;
use crate::stream::{
    FOOTER_MARKER, STDOUT_LINE_PREFIX, STREAM_MARKER, TRANSCRIPT_FORMAT_V2,
    TRANSCRIPT_HEADER_PREFIX,
};

/// Fixed wall-clock instant used for headless `--fixture --dump-frame` renders so dumps
/// from separate processes are byte-identical. The `:30` seconds keep the millisecond
/// offsets applied by [`normalize_generated_timestamps`] from changing any `HH:MM`.
pub const FIXTURE_FIXED_NOW: &str = "2026-01-15T12:00:30Z";

/// [`FIXTURE_FIXED_NOW`] parsed as a UTC instant.
pub fn fixture_fixed_now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(FIXTURE_FIXED_NOW)
        .expect("FIXTURE_FIXED_NOW is valid RFC 3339")
        .with_timezone(&Utc)
}

/// Timestamp columns that hold future deadlines compared against the real clock (lease
/// expiry, timer fire time, runner-override expiry). [`normalize_generated_timestamps`]
/// deliberately leaves them alone so their meaning is preserved.
const DEADLINE_TIMESTAMP_COLUMNS: &[&str] = &["expires_at", "fire_at"];

const DEFAULT_SIM_INTERVAL: Duration = Duration::from_millis(1500);
const MAX_SIM_MESSAGES: usize = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum FixtureScenario {
    /// Rich multi-stage workspace with builds in planning, coding (active live turn),
    /// blocked, ready_to_merge, and merged states, plus open tickets, threads, receipts,
    /// and realistic unread/attention badges.
    Showcase,
    /// Freshly initialized Board with only the 4 default repo channels and zero builds/tickets.
    Empty,
}

impl FixtureScenario {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Showcase => "showcase",
            Self::Empty => "empty",
        }
    }
}

impl fmt::Display for FixtureScenario {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Ephemeral fixture workspace backed by a [`TempDir`] and optional live simulator thread.
///
/// Always bind to a named variable (`let _fixture = ...`), never `let _ = ...`, so the
/// temporary workspace remains alive for the full lifetime of the UI session and cleans up
/// deterministically on `Drop`.
pub struct FixtureWorkspace {
    _temp_dir: TempDir,
    repo_root: PathBuf,
    scenario: FixtureScenario,
    now: DateTime<Utc>,
    sim_stop: Option<Arc<(Mutex<bool>, Condvar)>>,
    sim_handle: Option<JoinHandle<()>>,
}

impl FixtureWorkspace {
    /// Creates a fixture workspace anchored to the real current time (captured once).
    pub fn create(scenario: FixtureScenario, enable_sim: bool) -> Result<Self> {
        Self::create_at(scenario, enable_sim, Utc::now())
    }

    /// Creates a fixture workspace whose generated timestamps are all relative to (and
    /// never later than) `now`. Pass [`fixture_fixed_now`] for reproducible output.
    pub fn create_at(
        scenario: FixtureScenario,
        enable_sim: bool,
        now: DateTime<Utc>,
    ) -> Result<Self> {
        Self::create_with_sim_interval(scenario, enable_sim, DEFAULT_SIM_INTERVAL, now)
    }

    pub(crate) fn create_with_sim_interval(
        scenario: FixtureScenario,
        enable_sim: bool,
        sim_interval: Duration,
        now: DateTime<Utc>,
    ) -> Result<Self> {
        let temp_dir = tempfile::Builder::new()
            .prefix(&format!("autobuild-fixture-{}-", scenario.as_str()))
            .tempdir()
            .context("failed to create temporary fixture workspace")?;
        let repo_root = temp_dir.path().to_path_buf();

        let toml = r#"# Ephemeral Autobuild 2.0 fixture configuration

base_branch = "main-v2"

[director]
mode = "reactive"
runner = "agy"

[runtime]
max_concurrent_turns = 8
default_turns_budget = 25
turn_timeout_seconds = 1800

[ui]
tui = true
web = false
host = "127.0.0.1"
port = 4242

[verify]
commands = [
  "cargo fmt --check",
  "cargo clippy --all-targets -- -D warnings",
  "cargo test",
]

[roles.default]
runner = "agy"

[roles.plan-reviewer]
runner = "codex"

[roles.code-reviewer]
runner = "codex"
"#;
        fs::write(repo_root.join(CONFIG_FILE), toml)
            .context("failed to write fixture autobuild.toml")?;

        let art_dir = artifacts_dir(&repo_root);
        fs::create_dir_all(art_dir.join("runs"))
            .context("failed to create fixture runs artifact directory")?;
        fs::create_dir_all(art_dir.join("verify"))
            .context("failed to create fixture verify artifact directory")?;
        fs::create_dir_all(worktrees_dir(&repo_root))
            .context("failed to create fixture worktrees directory")?;

        let db_path = board_db_path(&repo_root);
        let mut board = Board::open_and_init(&db_path)?;

        // Construct Service with explicit literal `"user"` actor so host AB_ACTOR never leaks.
        let svc = Service::for_repo(repo_root.clone(), "user".to_string(), None)?;

        let sim_target = match scenario {
            FixtureScenario::Empty => None,
            FixtureScenario::Showcase => {
                Some(populate_showcase(&repo_root, &mut board, &svc, now)?)
            }
        };
        drop(board);

        let (sim_stop, sim_handle) = if enable_sim {
            if let Some(target) = sim_target {
                let stop = Arc::new((Mutex::new(false), Condvar::new()));
                let handle = spawn_simulator(
                    db_path,
                    target.transcript_path,
                    target.channel_id,
                    Arc::clone(&stop),
                    sim_interval,
                )?;
                (Some(stop), Some(handle))
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };

        Ok(Self {
            _temp_dir: temp_dir,
            repo_root,
            scenario,
            now,
            sim_stop,
            sim_handle,
        })
    }

    pub fn repo_root(&self) -> &Path {
        &self.repo_root
    }

    pub fn scenario(&self) -> FixtureScenario {
        self.scenario
    }

    /// The anchor instant all generated fixture timestamps are relative to.
    pub fn now(&self) -> DateTime<Utc> {
        self.now
    }
}

impl Drop for FixtureWorkspace {
    fn drop(&mut self) {
        if let Some(pair) = &self.sim_stop {
            let (lock, cvar) = &**pair;
            if let Ok(mut stop) = lock.lock() {
                *stop = true;
                cvar.notify_all();
            }
        }
        if let Some(handle) = self.sim_handle.take() {
            let _ = handle.join();
        }
    }
}

struct SimulatorTarget {
    transcript_path: PathBuf,
    channel_id: String,
}

#[allow(clippy::too_many_arguments)]
fn write_v2_transcript(
    now: DateTime<Utc>,
    path: &Path,
    turn_id: &str,
    actor: &str,
    runner: &str,
    model: &str,
    json_lines: &[&str],
    footer: Option<(i32, i64)>,
) -> Result<()> {
    let mut out = String::new();
    out.push_str(TRANSCRIPT_HEADER_PREFIX);
    out.push('\n');
    out.push_str(TRANSCRIPT_FORMAT_V2);
    out.push('\n');
    out.push_str(&format!("turn_id: {turn_id}\n"));
    out.push_str(&format!("actor: {actor}\n"));
    out.push_str(&format!("runner: {runner}\n"));
    out.push_str(&format!("model: {model}\n"));
    out.push_str(&format!("started: {}\n", now.to_rfc3339()));
    out.push_str(STREAM_MARKER);
    out.push('\n');
    for line in json_lines {
        out.push_str(STDOUT_LINE_PREFIX);
        out.push_str(line);
        out.push('\n');
    }
    if let Some((exit_code, duration_ms)) = footer {
        out.push_str(FOOTER_MARKER);
        out.push('\n');
        out.push_str(&format!("exit_code: {exit_code}\n"));
        out.push_str("timed_out: false\n");
        out.push_str(&format!("duration_ms: {duration_ms}\n"));
        out.push_str(&format!("ended: {}\n", now.to_rfc3339()));
    }
    fs::write(path, out).with_context(|| format!("failed to write transcript {}", path.display()))
}

fn write_verify_log(
    path: &Path,
    slug: &str,
    commit_sha: &str,
    commands: &[CommandResultRecord],
) -> Result<()> {
    let mut content = format!(
        "# Autobuild Verify Log\nbuild: {slug}\ncommit: {commit_sha}\nclean_before: true\n\n"
    );
    for cmd in commands {
        content.push_str(&format!("==> $ {}\n", cmd.cmd));
        if cmd.cmd.contains("cargo test") {
            content.push_str("test result: ok. 142 passed; 0 failed; 0 ignored\n");
        }
        content.push_str(&format!(
            "<== exit_code={} duration_ms={}\n\n",
            cmd.exit_code, cmd.duration_ms
        ));
    }
    let all_passed = commands.iter().all(|c| c.exit_code == 0);
    content.push_str(&format!(
        "summary: passed={all_passed} clean=true commit_after={commit_sha}\n"
    ));
    fs::write(path, content)
        .with_context(|| format!("failed to write verify log {}", path.display()))
}

fn populate_showcase(
    repo_root: &Path,
    board: &mut Board,
    svc: &Service,
    now: DateTime<Utc>,
) -> Result<SimulatorTarget> {
    let art_dir = artifacts_dir(repo_root);
    let wt_root = worktrees_dir(repo_root);

    // Seed a realistic Director Briefing (`pinned_summary` on `#general`) and a short
    // user <-> director conversation so both the Briefing and @director chat panes shine.
    board.set_pinned_summary(
        "general",
        "NEEDS YOUR INPUT\n\
         1. **t-103-webhook-retry-backoff** — Should dead-lettered webhook payloads expire after **7d** or **30d**? (from @lead:t-103-webhook-retry-backoff)\n\
         \n\
         FYI\n\
         • `t-100-bootstrap-config-schema` landed cleanly on integration branch `t-105-observability-v2` (1/3).\n\
         • `t-104-sqlite-wal-checkpoint` passed `ab verify`, code review & acceptance; waiting on merge window.\n\
         • All **8/8** worker slots are full; `t-101-auth-session-refresh` is queued next for plan review.",
    )?;
    let _gen_msg_1 = board.post_message(
        "general",
        None,
        "director",
        "All **8/8** worker slots are active across `t-105-observability-v2` and standalone builds. `t-103-webhook-retry-backoff` is paused on a **7d vs 30d** retention decision — details in the Briefing.",
        &[],
    )?;
    let _gen_msg_2 = board.post_message(
        "general",
        None,
        "user",
        "Probably **30d** unless dead-letter storage blows up SQLite size. How big are typical payloads?",
        &[],
    )?;
    let _gen_msg_3 = board.post_message(
        "general",
        None,
        "director",
        "Roughly **2 KB** average, ~200 failures/day worst case (`<12 MB` over 30d). Want me to tell `lead:t-103` to proceed with **30d**?",
        &[],
    )?;
    // Mark `_gen_msg_2`'s wake as already answered by `_gen_msg_3` so startup starts
    // quiet even while `trn_fix_director_live` runs background work.
    let prior_general_wakes: Vec<i64> = board
        .list_active_wakes("director")?
        .into_iter()
        .filter(|w| w.channel_id.as_deref() == Some("general"))
        .map(|w| w.id)
        .collect();
    board.complete_wakes(&prior_general_wakes)?;

    // --- 0. Integration branch: t-105-observability-v2 (collects t-100, t-101, t-102) ---
    let t_integ = svc.ticket_create(
        "Observability v2 integration branch",
        "Collect config validation, streaming log tailer, and session refresh before landing on main-v2.",
        "ready",
        Some("main-v2"),
    )?;
    let slug_integ = "t-105-observability-v2";
    let integ_branch = format!("ab/{slug_integ}");
    let b_integ = board.create_build(
        slug_integ,
        Some(&t_integ.id),
        "main-v2",
        &integ_branch,
        &wt_root.join(slug_integ).display().to_string(),
        Some("99aabbccddeeff00112233445566778899aabbcc"),
        25,
    )?;
    for _ in 0..2 {
        board.increment_build_turns(&b_integ.id)?;
    }
    board.update_build_fields(
        slug_integ,
        Some("active"),
        Some("collecting"),
        Some("Collecting child branches (1/3 landed) before integration verify"),
        None,
        None,
    )?;
    let ch_integ = build_channel_id(slug_integ);
    board.set_pinned_summary(
        &ch_integ,
        "Integration branch collecting t-100 (merged), t-102 (coding), and t-101 (queued).",
    )?;
    let integ_msg = board.post_message(
        &ch_integ,
        None,
        &format!("lead:{slug_integ}"),
        "Opened integration branch `ab/t-105-observability-v2`. `t-100-bootstrap-config-schema` landed cleanly; waiting on `t-102` and `t-101`.",
        &[Attachment {
            kind: "ticket".to_string(),
            reference: t_integ.id.clone(),
        }],
    )?;
    board.set_cursor("user", &ch_integ, integ_msg.id)?;

    // --- 1. Merged build (landed on integration branch): t-100-bootstrap-config-schema ---
    let t100 = svc.ticket_create(
        "Bootstrap configuration schema validation",
        "Validate runtime limits and bind host addresses on config load.",
        "ready",
        Some(&integ_branch),
    )?;
    let slug_merged = "t-100-bootstrap-config-schema";
    let b_merged = board.create_build(
        slug_merged,
        Some(&t100.id),
        &integ_branch,
        &format!("ab/{slug_merged}"),
        &wt_root.join(slug_merged).display().to_string(),
        Some("a1b2c3d4e5f60718293a4b5c6d7e8f9012345678"),
        25,
    )?;
    for _ in 0..8 {
        board.increment_build_turns(&b_merged.id)?;
    }
    let ch_merged = build_channel_id(slug_merged);
    board.set_pinned_summary(
        &ch_merged,
        "Merged: validated runtime bounds and bind hosts with clean verify receipt.",
    )?;

    let merged_turn_id = "trn_fix_merged_01";
    let merged_rel = turn_transcript_rel_path(merged_turn_id);
    write_v2_transcript(
        now,
        &art_dir.join(&merged_rel),
        merged_turn_id,
        &format!("coder:{slug_merged}"),
        "agy",
        "gemini-2.5-pro",
        &[
            r#"{"event":"init","conversation_id":"conv_fix_100","init":{"model":"gemini-2.5-pro"}}"#,
            r#"{"event":"step_update","step_update":{"step_index":1,"step_type":"agent_response","state":"ACTIVE","text_delta":"Added Config::validate bounds and unit tests."}}"#,
            r#"{"event":"result","result":{"status":"SUCCESS","response":"Implemented and verified config validation.","duration_ms":21400,"usage":{"input_tokens":19400,"output_tokens":2850,"cached_tokens":12100,"total_tokens":22250}}}"#,
        ],
        Some((0, 21400)),
    )?;
    board.start_turn_run(
        Some(merged_turn_id),
        &format!("coder:{slug_merged}"),
        Some(&b_merged.id),
        "agy",
        Some("gemini-2.5-pro"),
        Some(&merged_rel),
    )?;
    board.finish_turn_run(
        merged_turn_id,
        Some(0),
        21400,
        Some(&merged_rel),
        Some(&TurnUsage {
            input_tokens: Some(19400),
            output_tokens: Some(2850),
            cached_tokens: Some(12100),
            total_tokens: Some(22250),
        }),
    )?;

    let merged_vfy_rel = format!("verify/{slug_merged}.log");
    let merged_commands = [
        CommandResultRecord {
            cmd: "cargo fmt --check".to_string(),
            exit_code: 0,
            duration_ms: 180,
        },
        CommandResultRecord {
            cmd: "cargo clippy --all-targets -- -D warnings".to_string(),
            exit_code: 0,
            duration_ms: 2410,
        },
        CommandResultRecord {
            cmd: "cargo test".to_string(),
            exit_code: 0,
            duration_ms: 5120,
        },
    ];
    write_verify_log(
        &art_dir.join(&merged_vfy_rel),
        slug_merged,
        "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678",
        &merged_commands,
    )?;
    let merged_receipt = board.record_verify_receipt(
        &b_merged.id,
        "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678",
        "1111222233334444555566667777888899990000",
        true,
        true,
        &merged_commands,
        &merged_vfy_rel,
    )?;
    board.mark_build_merged(
        &b_merged.id,
        "director",
        "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678",
    )?;
    let merged_post = board.post_message(
        &ch_merged,
        None,
        "director",
        "Merged into `main-v2` with clean Verify Receipt.",
        &[Attachment {
            kind: "receipt".to_string(),
            reference: merged_receipt.id.clone(),
        }],
    )?;
    board.set_cursor("user", &ch_merged, merged_post.id)?;

    // --- 2. Planning build (queued for plan-reviewer, targeting integration branch): t-101-auth-session-refresh ---
    let t101 = svc.ticket_create(
        "Rotate auth session tokens before expiry",
        "Add sliding refresh window and revoke stale tokens cleanly.",
        "ready",
        Some(&integ_branch),
    )?;
    let slug_plan = "t-101-auth-session-refresh";
    let b_plan = board.create_build(
        slug_plan,
        Some(&t101.id),
        &integ_branch,
        &format!("ab/{slug_plan}"),
        &wt_root.join(slug_plan).display().to_string(),
        Some("b2c3d4e5f60718293a4b5c6d7e8f901234567890"),
        25,
    )?;
    for _ in 0..2 {
        board.increment_build_turns(&b_plan.id)?;
    }
    board.update_build_fields(
        slug_plan,
        Some("active"),
        Some("planning"),
        Some("Planner submitted implementation plan; awaiting plan-reviewer"),
        None,
        None,
    )?;
    let ch_plan = build_channel_id(slug_plan);
    board.set_pinned_summary(
        &ch_plan,
        "Stage: planning. Planner proposed dual-token rotation window; plan-reviewer queued.",
    )?;
    let plan_turn_id = "trn_fix_plan_01";
    let plan_rel = turn_transcript_rel_path(plan_turn_id);
    write_v2_transcript(
        now,
        &art_dir.join(&plan_rel),
        plan_turn_id,
        &format!("planner:{slug_plan}"),
        "agy",
        "gemini-2.5-pro",
        &[
            r#"{"event":"init","conversation_id":"conv_fix_101","init":{"model":"gemini-2.5-pro"}}"#,
            r#"{"event":"result","result":{"status":"SUCCESS","response":"Posted concrete plan to #build-t-101-auth-session-refresh.","duration_ms":14200,"usage":{"input_tokens":11200,"output_tokens":1900,"cached_tokens":4500,"total_tokens":13100}}}"#,
        ],
        Some((0, 14200)),
    )?;
    board.start_turn_run(
        Some(plan_turn_id),
        &format!("planner:{slug_plan}"),
        Some(&b_plan.id),
        "agy",
        Some("gemini-2.5-pro"),
        Some(&plan_rel),
    )?;
    board.finish_turn_run(
        plan_turn_id,
        Some(0),
        14200,
        Some(&plan_rel),
        Some(&TurnUsage {
            input_tokens: Some(11200),
            output_tokens: Some(1900),
            cached_tokens: Some(4500),
            total_tokens: Some(13100),
        }),
    )?;
    let plan_root = board.post_message(
        &ch_plan,
        None,
        &format!("planner:{slug_plan}"),
        "## Implementation Plan\n- Add sliding refresh window (15m grace)\n- Persist rotation counter to detect replay\n- Add unit tests for clock skew & revocation",
        &[Attachment {
            kind: "ticket".to_string(),
            reference: t101.id.clone(),
        }],
    )?;
    let _plan_reply = board.post_message(
        &ch_plan,
        Some(plan_root.id),
        &format!("lead:{slug_plan}"),
        "Thanks — queuing `plan-reviewer` to verify edge cases around concurrent refresh calls.",
        &[],
    )?;
    // Enqueue a queued plan-reviewer specialist job so `t-101` surfaces as QUEUED (waiting for a slot).
    let _plan_rev_job = board.enqueue_specialist_job(
        &b_plan.id,
        "plan-reviewer",
        Some(plan_root.id),
        "Review dual-token rotation plan for concurrency edge cases.",
        false,
        false,
    )?;
    // Mark first message read so 1 message remains unread in #build-t-101.
    board.set_cursor("user", &ch_plan, plan_root.id)?;

    // --- 3. Coding build (with active in-flight turn & live transcript, targeting integration branch): t-102-streaming-log-tailer ---
    let t102 = svc.ticket_create(
        "Incremental transcript log tailer with bounded buffer",
        "Tail live v2 framed transcripts across poll boundaries without re-parsing old JSON.",
        "ready",
        Some(&integ_branch),
    )?;
    let slug_code = "t-102-streaming-log-tailer";
    let b_code = board.create_build(
        slug_code,
        Some(&t102.id),
        &integ_branch,
        &format!("ab/{slug_code}"),
        &wt_root.join(slug_code).display().to_string(),
        Some("c3d4e5f60718293a4b5c6d7e8f901234567890ab"),
        25,
    )?;
    for _ in 0..6 {
        board.increment_build_turns(&b_code.id)?;
    }
    board.update_build_fields(
        slug_code,
        Some("active"),
        Some("coding"),
        Some("Coder implementing bounded transcript tailer and offset tests"),
        None,
        None,
    )?;
    let ch_code = build_channel_id(slug_code);
    board.set_pinned_summary(
        &ch_code,
        "Stage: coding. Plan approved; coder actively writing bounded offset tailer in src/stream.rs.",
    )?;

    // Prior completed planner turn for telemetry aggregation.
    let code_prev_turn = "trn_fix_code_01";
    let code_prev_rel = turn_transcript_rel_path(code_prev_turn);
    write_v2_transcript(
        now,
        &art_dir.join(&code_prev_rel),
        code_prev_turn,
        &format!("planner:{slug_code}"),
        "agy",
        "gemini-2.5-pro",
        &[
            r#"{"event":"init","conversation_id":"conv_fix_102_plan","init":{"model":"gemini-2.5-pro"}}"#,
            r#"{"event":"result","result":{"status":"SUCCESS","response":"Plan approved.","duration_ms":9800,"usage":{"input_tokens":9200,"output_tokens":1400,"cached_tokens":5000,"total_tokens":10600}}}"#,
        ],
        Some((0, 9800)),
    )?;
    board.start_turn_run(
        Some(code_prev_turn),
        &format!("planner:{slug_code}"),
        Some(&b_code.id),
        "agy",
        Some("gemini-2.5-pro"),
        Some(&code_prev_rel),
    )?;
    board.finish_turn_run(
        code_prev_turn,
        Some(0),
        9800,
        Some(&code_prev_rel),
        Some(&TurnUsage {
            input_tokens: Some(9200),
            output_tokens: Some(1400),
            cached_tokens: Some(5000),
            total_tokens: Some(10600),
        }),
    )?;

    // Running coder specialist job + active in-flight turn_run (ended_at = None, no footer yet).
    let coder_job = board.enqueue_specialist_job(
        &b_code.id,
        "coder",
        None,
        "Implement bounded transcript tailer with partial-line buffering and unit tests.",
        true,
        false,
    )?;
    board.mark_specialist_running(&coder_job.id)?;

    let active_turn_id = "trn_fix_coding_live";
    let active_rel = turn_transcript_rel_path(active_turn_id);
    let active_transcript_path = art_dir.join(&active_rel);
    write_v2_transcript(
        now,
        &active_transcript_path,
        active_turn_id,
        &format!("coder:{slug_code}"),
        "agy",
        "gemini-2.5-pro",
        &[
            r#"{"event":"init","conversation_id":"conv_fix_102_live","init":{"model":"gemini-2.5-pro"}}"#,
            r#"{"event":"step_update","step_update":{"step_index":1,"step_type":"thinking","state":"DONE","text":"Inspecting framing state transitions in src/stream.rs before updating tailer."}}"#,
            r#"{"event":"step_update","step_update":{"step_index":2,"step_type":"tool","state":"ACTIVE","tool_name":"read_file","tool_info":{"summary":"Read src/stream.rs","parameters":{"path":"src/stream.rs"}}}}"#,
            r#"{"event":"step_update","step_update":{"step_index":2,"step_type":"tool","state":"DONE","tool_name":"read_file","duration_ms":38,"tool_info":{"output":"Loaded 412 lines"}}}"#,
            r#"{"event":"step_update","step_update":{"step_index":3,"step_type":"agent_response","state":"ACTIVE","text_delta":"Implementing incremental offset reader with partial-line deferral and ring-buffer cap..."}}"#,
            r#"{"event":"step_update","step_update":{"step_index":3,"step_type":"agent_response","state":"DONE","usage":{"input_tokens":14800,"output_tokens":1120,"cached_tokens":9200,"total_tokens":15920}}}"#,
        ],
        None,
    )?;
    board.start_turn_run(
        Some(active_turn_id),
        &format!("coder:{slug_code}"),
        Some(&b_code.id),
        "agy",
        Some("gemini-2.5-pro"),
        Some(&active_rel),
    )?;

    let code_m1 = board.post_message(
        &ch_code,
        None,
        &format!("lead:{slug_code}"),
        "Plan approved by `plan-reviewer`. Spawning `coder` to implement bounded offset tailing.",
        &[Attachment {
            kind: "ticket".to_string(),
            reference: t102.id.clone(),
        }],
    )?;
    let _code_m2 = board.post_message_with_options(
        &ch_code,
        Some(code_m1.id),
        &format!("coder:{slug_code}"),
        "Started implementation in `src/stream.rs`; adding partial-chunk boundary tests next.",
        &[],
        PostOptions {
            suppress_lead_wake: true,
            ..PostOptions::default()
        },
    )?;

    // --- 4. Blocked build: t-103-webhook-retry-backoff ---
    let t103 = svc.ticket_create(
        "Exponential backoff for outbound webhook retries",
        "Add jittered retry schedule and dead-letter queue for failed webhooks.",
        "ready",
        Some("main-v2"),
    )?;
    let slug_blocked = "t-103-webhook-retry-backoff";
    let b_blocked = board.create_build(
        slug_blocked,
        Some(&t103.id),
        "main-v2",
        &format!("ab/{slug_blocked}"),
        &wt_root.join(slug_blocked).display().to_string(),
        Some("d4e5f60718293a4b5c6d7e8f901234567890abcd"),
        25,
    )?;
    for _ in 0..4 {
        board.increment_build_turns(&b_blocked.id)?;
    }
    let blocked_reason =
        "Needs user decision: max dead-letter retention window (7d vs 30d) unspecified in ticket";
    board.update_build_fields(
        slug_blocked,
        Some("blocked"),
        Some("coding"),
        Some("Paused pending retention policy decision from user"),
        Some(Some(blocked_reason)),
        None,
    )?;
    let ch_blocked = build_channel_id(slug_blocked);
    board.set_pinned_summary(
        &ch_blocked,
        "BLOCKED: awaiting @user confirmation on webhook dead-letter retention window.",
    )?;
    let _blocked_post = board.post_message(
        &ch_blocked,
        None,
        &format!("lead:{slug_blocked}"),
        "Escalated dead-letter retention question to `#escalations` and paused coding.",
        &[Attachment {
            kind: "ticket".to_string(),
            reference: t103.id.clone(),
        }],
    )?;
    let _esc_post = board.post_message(
        "escalations",
        None,
        &format!("lead:{slug_blocked}"),
        "@user Build `t-103-webhook-retry-backoff` is blocked: should dead-lettered webhook payloads expire after 7 days or 30 days?",
        &[Attachment {
            kind: "ticket".to_string(),
            reference: t103.id.clone(),
        }],
    )?;

    // --- 5. Ready-to-merge build: t-104-sqlite-wal-checkpoint ---
    let t104 = svc.ticket_create(
        "Periodic SQLite WAL checkpoint hygiene",
        "Run passive WAL checkpoints after burst writes to bound -wal file growth.",
        "ready",
        Some("main-v2"),
    )?;
    let slug_ready = "t-104-sqlite-wal-checkpoint";
    let ready_sha = "e5f60718293a4b5c6d7e8f901234567890abcdef";
    // Forge PR linkage (TUI badge / Web link): an open PR on the coding build.
    board.apply_forge_pr_observation(
        None,
        &b_code.id,
        &crate::board::forge::PrObservation {
            url: Some("https://github.com/example/autobuild/pull/42"),
            number: Some(42),
            state: Some("open"),
            head_sha: Some("c3d4e5f60718293a4b5c6d7e8f901234567890ab"),
        },
    )?;

    let b_ready = board.create_build(
        slug_ready,
        Some(&t104.id),
        "main-v2",
        &format!("ab/{slug_ready}"),
        &wt_root.join(slug_ready).display().to_string(),
        Some(ready_sha),
        25,
    )?;
    for _ in 0..9 {
        board.increment_build_turns(&b_ready.id)?;
    }
    board.update_build_fields(
        slug_ready,
        Some("ready_to_merge"),
        Some("merging"),
        Some("Verified, reviewed, and acceptance-tested; awaiting merge approval in #merges"),
        None,
        Some(ready_sha),
    )?;
    board.apply_forge_pr_observation(
        None,
        &b_ready.id,
        &crate::board::forge::PrObservation {
            url: Some("https://github.com/example/autobuild/pull/57"),
            number: Some(57),
            state: Some("draft"),
            head_sha: Some(ready_sha),
        },
    )?;
    let ch_ready = build_channel_id(slug_ready);
    board.set_pinned_summary(
        &ch_ready,
        "READY TO MERGE: clean passing Verify Receipt + code-reviewer & tester approvals.",
    )?;

    let ready_job = board.enqueue_specialist_job(
        &b_ready.id,
        "code-reviewer",
        None,
        "Review SQLite WAL checkpoint diff and Verify Receipt.",
        false,
        false,
    )?;
    board.mark_specialist_running(&ready_job.id)?;
    let ready_turn_id = "trn_fix_ready_rev";
    let ready_turn_rel = turn_transcript_rel_path(ready_turn_id);
    write_v2_transcript(
        now,
        &art_dir.join(&ready_turn_rel),
        ready_turn_id,
        &format!("code-reviewer:{slug_ready}"),
        "codex",
        "gpt-5-codex",
        &[
            r#"{"type":"thread.started","thread_id":"thr_fix_104","model":"gpt-5-codex"}"#,
            r#"{"type":"item.completed","item":{"id":"msg_1","type":"agent_message","text":"LGTM — WAL checkpoint error handling is non-fatal and verified."}}"#,
            r#"{"type":"turn.completed","duration_ms":12600,"usage":{"input_tokens":15600,"output_tokens":1840,"cached_input_tokens":8100}}"#,
        ],
        Some((0, 12600)),
    )?;
    board.start_turn_run(
        Some(ready_turn_id),
        &format!("code-reviewer:{slug_ready}"),
        Some(&b_ready.id),
        "codex",
        Some("gpt-5-codex"),
        Some(&ready_turn_rel),
    )?;
    board.finish_turn_run(
        ready_turn_id,
        Some(0),
        12600,
        Some(&ready_turn_rel),
        Some(&TurnUsage {
            input_tokens: Some(15600),
            output_tokens: Some(1840),
            cached_tokens: Some(8100),
            total_tokens: Some(17440),
        }),
    )?;
    board.finish_specialist_job(
        &ready_job.id,
        true,
        Some(0),
        Some(&ready_turn_rel),
        Some("Code review APPROVED with zero regressions."),
    )?;

    let ready_vfy_rel = format!("verify/{slug_ready}.log");
    let ready_commands = [
        CommandResultRecord {
            cmd: "cargo fmt --check".to_string(),
            exit_code: 0,
            duration_ms: 170,
        },
        CommandResultRecord {
            cmd: "cargo clippy --all-targets -- -D warnings".to_string(),
            exit_code: 0,
            duration_ms: 2290,
        },
        CommandResultRecord {
            cmd: "cargo test".to_string(),
            exit_code: 0,
            duration_ms: 4890,
        },
    ];
    write_verify_log(
        &art_dir.join(&ready_vfy_rel),
        slug_ready,
        ready_sha,
        &ready_commands,
    )?;
    let ready_receipt = board.record_verify_receipt(
        &b_ready.id,
        ready_sha,
        "2222333344445555666677778888999900001111",
        true,
        true,
        &ready_commands,
        &ready_vfy_rel,
    )?;

    let ready_ch_msg = board.post_message(
        &ch_ready,
        None,
        &format!("lead:{slug_ready}"),
        "Verification passed, code review approved, and acceptance testing passed. Requesting merge in `#merges`.",
        &[
            Attachment {
                kind: "receipt".to_string(),
                reference: ready_receipt.id.clone(),
            },
            Attachment {
                kind: "commit".to_string(),
                reference: ready_sha.to_string(),
            },
        ],
    )?;
    board.set_cursor("user", &ch_ready, ready_ch_msg.id)?;

    let _merge_req = board.post_message(
        "merges",
        None,
        &format!("lead:{slug_ready}"),
        &format!(
            "@director Build `{slug_ready}` is ready to merge into `main-v2` (HEAD `{}` verified clean & green).",
            &ready_sha[..10]
        ),
        &[
            Attachment {
                kind: "receipt".to_string(),
                reference: ready_receipt.id.clone(),
            },
            Attachment {
                kind: "commit".to_string(),
                reference: ready_sha.to_string(),
            },
        ],
    )?;

    // --- 6. Seven additional actively running builds (8/8 concurrent slots full) ---
    populate_extra_running_builds(board, now, svc, &wt_root, &art_dir)?;

    // --- 7. Open ready ticket + triage tickets in #intake ---
    let t105 = svc.ticket_create(
        "Add keyboard shortcut overlay to TUI",
        "Display a quick-help modal on `?` listing navigation and panel focus bindings.",
        "ready",
        Some("main-v2"),
    )?;
    let _t_triage_1 = svc.ticket_create(
        "Investigate slow SQLite WAL checkpoint on large diffs",
        "Profile busy_timeout spikes when 8+ builds finish simultaneously.",
        "triage",
        Some("main-v2"),
    )?;
    let _t_triage_2 = svc.ticket_create(
        "Support custom status themes in autobuild.toml",
        "Allow high-contrast and light-terminal color palettes.",
        "triage",
        Some("main-v2"),
    )?;
    let intake_msg = board.post_message(
        "intake",
        None,
        "director",
        &format!(
            "Queued groomed ticket `{}`: **{}** (target `main-v2`). Ready to dispatch when capacity frees up.",
            t105.id, t105.title
        ),
        &[Attachment {
            kind: "ticket".to_string(),
            reference: t105.id.clone(),
        }],
    )?;

    // --- 8. Zero-turn build queued for its first specialist (T-56 Gantt fallback card) ---
    populate_zero_turn_queued_build(board, now, svc, &wt_root)?;

    // Calibrate `user` read cursors so `#general` and `#intake` are caught up while
    // `#escalations` (with @user mention), `#merges` (ready build), `#build-t-102` (live coding),
    // `#build-t-101` (1 unread), and `#build-t-103` (1 unread) surface realistic unread & attention badges.
    let gen_latest = board.latest_message_id("general")?;
    board.set_cursor("user", "general", gen_latest)?;
    board.set_cursor("user", "intake", intake_msg.id)?;

    // Add realistic multi-phase historical turns and backdated timestamps across the last ~15 minutes
    // so the Gantt chart renders distinct phase segments, parallelism, waiting tails, and blocked spans.
    populate_showcase_timeline(
        board,
        now,
        &b_integ.id,
        &b_merged.id,
        &b_plan.id,
        &b_code.id,
        &b_blocked.id,
        &b_ready.id,
    )?;

    // Pin every Board/Service-stamped (real-time) timestamp so nothing is later than `now`.
    normalize_generated_timestamps(board, now)?;

    Ok(SimulatorTarget {
        transcript_path: active_transcript_path,
        channel_id: ch_code,
    })
}

/// A standalone build with no turn history yet: the lead has queued `planner`, but every
/// worker slot is busy, so the build is QUEUED and its Gantt row shows only the fallback
/// `▎plan` stage card (regression fixture for T-56: the idle tail must not paint over it).
///
/// Created after every other ticket so existing ticket IDs stay stable.
fn populate_zero_turn_queued_build(
    board: &mut Board,
    now: DateTime<Utc>,
    svc: &Service,
    wt_root: &Path,
) -> Result<()> {
    let ticket = svc.ticket_create(
        "Retry budget for flaky verify commands",
        "Allow a bounded retry budget for verify commands that fail transiently.",
        "ready",
        Some("main-v2"),
    )?;
    let slug = "t-113-verify-retry-budget";
    let build = board.create_build(
        slug,
        Some(&ticket.id),
        "main-v2",
        &format!("ab/{slug}"),
        &wt_root.join(slug).display().to_string(),
        Some("c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f7"),
        25,
    )?;
    board.update_build_fields(
        slug,
        Some("active"),
        Some("planning"),
        Some("Waiting for a free worker slot to start planning"),
        None,
        None,
    )?;
    let ch_id = build_channel_id(slug);
    board.set_pinned_summary(
        &ch_id,
        "Stage: planning. Planner queued; all worker slots are busy.",
    )?;
    let msg = board.post_message(
        &ch_id,
        None,
        &format!("lead:{slug}"),
        "Queued `planner`; waiting for a free worker slot.",
        &[Attachment {
            kind: "ticket".to_string(),
            reference: ticket.id.clone(),
        }],
    )?;
    board.set_cursor("user", &ch_id, msg.id)?;
    // Queued (not running) so the build surfaces as QUEUED with no turn_runs at all.
    let _planner_job = board.enqueue_specialist_job(
        &build.id,
        "planner",
        Some(msg.id),
        "Plan a bounded retry budget for flaky verify commands.",
        false,
        false,
    )?;
    // Pin timestamps last so no later write bumps `updated_at`. Builds sort by `updated_at
    // DESC`, and 140s ago places this row strictly between t-104 (130s) and t-103 (385s),
    // keeping every existing row index stable.
    set_build_times(board, now, &build.id, 150, 140)?;
    Ok(())
}

fn rfc3339_ago(now: DateTime<Utc>, secs: i64) -> String {
    (now - ChronoDuration::seconds(secs)).to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Pins every non-deadline `*_at` timestamp that is strictly later than `now` to just
/// before `now`, so Board/Service-stamped rows (which carry the real wall clock) never land
/// after the fixture anchor.
///
/// Per column, the affected values are ordered by their parsed instant (ties broken by
/// `rowid`) and rewritten to `now - (k - i) ms`, preserving their relative order *within
/// that column*; ordering across different columns is not preserved. Values at or before
/// `now` (explicit backdates) are untouched. Deadline columns ([`DEADLINE_TIMESTAMP_COLUMNS`])
/// are excluded on purpose: they are compared against the real clock, so rewriting them
/// would change their meaning. This only runs on the ephemeral fixture Board, before any
/// simulator thread starts.
fn normalize_generated_timestamps(board: &Board, now: DateTime<Utc>) -> Result<()> {
    let tx = board.conn().unchecked_transaction()?;
    let tables: Vec<String> = {
        let mut stmt = tx.prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )?;
        stmt.query_map([], |row| row.get(0))?
            .collect::<std::result::Result<_, _>>()?
    };
    for table in tables {
        let columns: Vec<String> = {
            let mut stmt = tx.prepare("SELECT name FROM pragma_table_info(?1) ORDER BY cid")?;
            stmt.query_map([&table], |row| row.get(0))?
                .collect::<std::result::Result<_, _>>()?
        };
        let quoted_table = quote_sql_ident(&table);
        for column in columns {
            if !column.ends_with("_at") || DEADLINE_TIMESTAMP_COLUMNS.contains(&column.as_str()) {
                continue;
            }
            let quoted_col = quote_sql_ident(&column);
            let mut future: Vec<(DateTime<Utc>, i64)> = {
                let mut stmt = tx.prepare(&format!(
                    "SELECT rowid, {quoted_col} FROM {quoted_table} \
                     WHERE {quoted_col} IS NOT NULL AND typeof({quoted_col}) = 'text'"
                ))?;
                let rows = stmt.query_map([], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })?;
                let mut out = Vec::new();
                for row in rows {
                    let (rowid, raw) = row?;
                    if let Ok(parsed) = DateTime::parse_from_rfc3339(&raw) {
                        let parsed = parsed.with_timezone(&Utc);
                        if parsed > now {
                            out.push((parsed, rowid));
                        }
                    }
                }
                out
            };
            future.sort();
            let k = future.len() as i64;
            let mut update = tx.prepare(&format!(
                "UPDATE {quoted_table} SET {quoted_col} = ?1 WHERE rowid = ?2"
            ))?;
            for (i, (_, rowid)) in future.into_iter().enumerate() {
                let pinned = (now - ChronoDuration::milliseconds(k - i as i64))
                    .to_rfc3339_opts(SecondsFormat::Millis, true);
                update.execute(params![pinned, rowid])?;
            }
        }
    }
    tx.commit()?;
    Ok(())
}

fn quote_sql_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

fn set_build_times(
    board: &Board,
    now: DateTime<Utc>,
    build_id: &str,
    created_ago_s: i64,
    updated_ago_s: i64,
) -> Result<()> {
    board.conn().execute(
        "UPDATE builds SET created_at = ?1, updated_at = ?2 WHERE id = ?3",
        params![
            rfc3339_ago(now, created_ago_s),
            rfc3339_ago(now, updated_ago_s),
            build_id
        ],
    )?;
    Ok(())
}

fn set_turn_times(
    board: &Board,
    now: DateTime<Utc>,
    turn_id: &str,
    started_ago_s: i64,
    ended_ago_s: Option<i64>,
) -> Result<()> {
    let started = rfc3339_ago(now, started_ago_s);
    let ended = ended_ago_s.map(|secs| rfc3339_ago(now, secs));
    let dur_ms = ended_ago_s.map(|e| (started_ago_s - e).max(1) * 1000);
    board.conn().execute(
        "UPDATE turn_runs SET started_at = ?1, ended_at = ?2, duration_ms = COALESCE(?3, duration_ms) WHERE id = ?4",
        params![started, ended, dur_ms, turn_id],
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn record_backdated_phase_turn(
    board: &mut Board,
    now: DateTime<Utc>,
    turn_id: &str,
    actor: &str,
    build_id: &str,
    runner: &str,
    model: &str,
    started_ago_s: i64,
    ended_ago_s: i64,
    total_tokens: i64,
) -> Result<()> {
    let duration_ms = (started_ago_s - ended_ago_s).max(1) * 1000;
    board.start_turn_run(
        Some(turn_id),
        actor,
        Some(build_id),
        runner,
        Some(model),
        None,
    )?;
    board.finish_turn_run(
        turn_id,
        Some(0),
        duration_ms,
        None,
        Some(&TurnUsage {
            input_tokens: Some((total_tokens * 8) / 10),
            output_tokens: Some((total_tokens * 2) / 10),
            cached_tokens: Some(total_tokens / 3),
            total_tokens: Some(total_tokens),
        }),
    )?;
    set_turn_times(board, now, turn_id, started_ago_s, Some(ended_ago_s))?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn populate_showcase_timeline(
    board: &mut Board,
    now: DateTime<Utc>,
    b_integ_id: &str,
    b_merged_id: &str,
    b_plan_id: &str,
    b_code_id: &str,
    b_blocked_id: &str,
    b_ready_id: &str,
) -> Result<()> {
    // 0. Integration branch (t-105): opened 14m30s ago, collecting children
    set_build_times(board, now, b_integ_id, 14 * 60 + 30, 30)?;

    // 1. Merged build (t-100): landed on integration branch 10m30s ago (inside the 15m window -> shows ◆)
    set_build_times(board, now, b_merged_id, 14 * 60 + 15, 10 * 60 + 30)?;
    record_backdated_phase_turn(
        board,
        now,
        "trn_fix_merged_plan",
        "planner:t-100-bootstrap-config-schema",
        b_merged_id,
        "agy",
        "gemini-2.5-pro",
        14 * 60 + 15,
        13 * 60 + 15,
        9400,
    )?;
    set_turn_times(board, now, "trn_fix_merged_01", 13 * 60, Some(11 * 60 + 30))?;
    record_backdated_phase_turn(
        board,
        now,
        "trn_fix_merged_test",
        "tester:t-100-bootstrap-config-schema",
        b_merged_id,
        "agy",
        "gemini-2.5-pro",
        11 * 60 + 20,
        10 * 60 + 35,
        7200,
    )?;

    // 2. Ready-to-merge build (t-104): 14m ago -> full plan/review/code/review/test, waiting in #merges for 2m
    set_build_times(board, now, b_ready_id, 14 * 60, 2 * 60 + 10)?;
    record_backdated_phase_turn(
        board,
        now,
        "trn_fix_ready_plan",
        "planner:t-104-sqlite-wal-checkpoint",
        b_ready_id,
        "agy",
        "gemini-2.5-pro",
        14 * 60,
        12 * 60 + 10,
        11200,
    )?;
    record_backdated_phase_turn(
        board,
        now,
        "trn_fix_ready_prev",
        "plan-reviewer:t-104-sqlite-wal-checkpoint",
        b_ready_id,
        "codex",
        "gpt-5-codex",
        11 * 60 + 50,
        10 * 60 + 40,
        8900,
    )?;
    record_backdated_phase_turn(
        board,
        now,
        "trn_fix_ready_code",
        "coder:t-104-sqlite-wal-checkpoint",
        b_ready_id,
        "agy",
        "gemini-2.5-pro",
        10 * 60 + 20,
        6 * 60 + 10,
        24600,
    )?;
    set_turn_times(
        board,
        now,
        "trn_fix_ready_rev",
        5 * 60 + 50,
        Some(4 * 60 + 20),
    )?;
    record_backdated_phase_turn(
        board,
        now,
        "trn_fix_ready_test",
        "tester:t-104-sqlite-wal-checkpoint",
        b_ready_id,
        "agy",
        "gemini-2.5-pro",
        4 * 60,
        2 * 60 + 20,
        12400,
    )?;

    // 3. Blocked build (t-103): 13m ago -> plan/review/code, then blocked for the last 6m30s
    set_build_times(board, now, b_blocked_id, 13 * 60, 6 * 60 + 25)?;
    record_backdated_phase_turn(
        board,
        now,
        "trn_fix_blocked_plan",
        "planner:t-103-webhook-retry-backoff",
        b_blocked_id,
        "agy",
        "gemini-2.5-pro",
        13 * 60,
        11 * 60 + 15,
        10100,
    )?;
    record_backdated_phase_turn(
        board,
        now,
        "trn_fix_blocked_prev",
        "plan-reviewer:t-103-webhook-retry-backoff",
        b_blocked_id,
        "codex",
        "gpt-5-codex",
        11 * 60,
        9 * 60 + 45,
        8200,
    )?;
    record_backdated_phase_turn(
        board,
        now,
        "trn_fix_blocked_code",
        "coder:t-103-webhook-retry-backoff",
        b_blocked_id,
        "agy",
        "gemini-2.5-pro",
        9 * 60 + 30,
        6 * 60 + 30,
        16800,
    )?;

    // 4. Coding build (t-102): 9m30s ago -> plan/plan-review -> currently coding live up to NOW!
    set_build_times(board, now, b_code_id, 9 * 60 + 30, 5)?;
    set_turn_times(
        board,
        now,
        "trn_fix_code_01",
        9 * 60 + 30,
        Some(7 * 60 + 20),
    )?;
    record_backdated_phase_turn(
        board,
        now,
        "trn_fix_code_prev",
        "plan-reviewer:t-102-streaming-log-tailer",
        b_code_id,
        "codex",
        "gpt-5-codex",
        7 * 60 + 5,
        5 * 60 + 45,
        7900,
    )?;
    set_turn_times(board, now, "trn_fix_coding_live", 5 * 60 + 30, None)?;

    // 5. Planning build (t-101): 3m20s ago -> planner finished 1m10s ago, waiting for plan-reviewer
    set_build_times(board, now, b_plan_id, 3 * 60 + 20, 65)?;
    set_turn_times(board, now, "trn_fix_plan_01", 3 * 60 + 20, Some(70))?;

    // Space message timestamps naturally across the last 14 minutes so feed timestamps look authentic.
    let mut stmt = board
        .conn()
        .prepare("SELECT id FROM messages ORDER BY id ASC")?;
    let msg_ids: Vec<i64> = stmt
        .query_map([], |row| row.get(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(stmt);
    let total = msg_ids.len().max(1) as i64;
    for (idx, msg_id) in msg_ids.into_iter().enumerate() {
        let frac_remaining = (total - idx as i64).max(1);
        let ago_secs = (frac_remaining * 14 * 60) / (total + 1);
        board.conn().execute(
            "UPDATE messages SET created_at = ?1 WHERE id = ?2",
            params![rfc3339_ago(now, ago_secs), msg_id],
        )?;
    }

    Ok(())
}

struct ExtraRunningSpec<'a> {
    slug: &'a str,
    title: &'a str,
    stage: &'a str,
    summary: &'a str,
    turns_used: usize,
    created_ago_s: i64,
    prior_phases: &'a [(&'a str, i64, i64)],
    active_role: &'a str,
    active_runner: &'a str,
    active_model: &'a str,
    active_started_ago_s: i64,
    active_note: &'a str,
}

fn populate_extra_running_builds(
    board: &mut Board,
    now: DateTime<Utc>,
    svc: &Service,
    wt_root: &Path,
    art_dir: &Path,
) -> Result<()> {
    let specs: &[ExtraRunningSpec<'_>] = &[
        ExtraRunningSpec {
            slug: "t-106-rate-limit-token-bucket",
            title: "Per-route token bucket rate limiter",
            stage: "code_review",
            summary: "Code reviewer checking burst refill and lock contention",
            turns_used: 7,
            created_ago_s: 12 * 60 + 20,
            prior_phases: &[
                ("planner", 12 * 60 + 20, 10 * 60 + 40),
                ("plan-reviewer", 10 * 60 + 25, 9 * 60 + 15),
                ("coder", 8 * 60 + 55, 3 * 60 + 40),
            ],
            active_role: "code-reviewer",
            active_runner: "codex",
            active_model: "gpt-5-codex",
            active_started_ago_s: 3 * 60 + 10,
            active_note: "Reviewing atomic refill math and clock monotonicity in rate_limit.rs",
        },
        ExtraRunningSpec {
            slug: "t-107-oauth-pkce-callback",
            title: "OAuth PKCE callback state verification",
            stage: "testing",
            summary: "Acceptance tester exercising PKCE happy path and replay rejection",
            turns_used: 8,
            created_ago_s: 11 * 60 + 45,
            prior_phases: &[
                ("planner", 11 * 60 + 45, 10 * 60 + 10),
                ("plan-reviewer", 9 * 60 + 55, 8 * 60 + 50),
                ("coder", 8 * 60 + 30, 4 * 60 + 40),
                ("code-reviewer", 4 * 60 + 20, 2 * 60 + 55),
            ],
            active_role: "tester",
            active_runner: "agy",
            active_model: "gemini-2.5-pro",
            active_started_ago_s: 2 * 60 + 40,
            active_note: "Running end-to-end PKCE callback & state-mismatch tests against local mock IdP",
        },
        ExtraRunningSpec {
            slug: "t-108-diff-viewer-virtualize",
            title: "Virtualize large diff viewport rows",
            stage: "planning",
            summary: "Planner scoping virtual scroll window and line-cache invalidation",
            turns_used: 1,
            created_ago_s: 2 * 60 + 15,
            prior_phases: &[],
            active_role: "planner",
            active_runner: "agy",
            active_model: "gemini-2.5-pro",
            active_started_ago_s: 2 * 60 + 10,
            active_note: "Inspecting diff viewport layout and measuring hunk render hot paths",
        },
        ExtraRunningSpec {
            slug: "t-109-worktree-gc-sweep",
            title: "Prune orphaned build worktrees on startup",
            stage: "coding",
            summary: "Coder implementing stale worktree sweep with active-lease protection",
            turns_used: 5,
            created_ago_s: 8 * 60 + 50,
            prior_phases: &[
                ("planner", 8 * 60 + 50, 7 * 60 + 10),
                ("plan-reviewer", 6 * 60 + 55, 5 * 60 + 40),
            ],
            active_role: "coder",
            active_runner: "agy",
            active_model: "gemini-2.5-pro",
            active_started_ago_s: 4 * 60 + 50,
            active_note: "Writing lease-aware worktree pruning helper and git worktree prune tests",
        },
        ExtraRunningSpec {
            slug: "t-110-cli-json-schema-export",
            title: "Export JSON schema for autobuild.toml",
            stage: "plan_review",
            summary: "Plan reviewer auditing schema coverage for role overrides",
            turns_used: 3,
            created_ago_s: 5 * 60 + 10,
            prior_phases: &[("planner", 5 * 60 + 10, 3 * 60)],
            active_role: "plan-reviewer",
            active_runner: "codex",
            active_model: "gpt-5-codex",
            active_started_ago_s: 2 * 60 + 45,
            active_note: "Checking Config::validate constraints against proposed JSON schema definitions",
        },
        ExtraRunningSpec {
            slug: "t-111-merge-lease-heartbeat",
            title: "Extend merge lease heartbeat during slow merges",
            stage: "coding",
            summary: "Coder wiring lease renewal into local merge verification loop",
            turns_used: 4,
            created_ago_s: 7 * 60 + 20,
            prior_phases: &[
                ("planner", 7 * 60 + 20, 5 * 60 + 45),
                ("plan-reviewer", 5 * 60 + 30, 4 * 60 + 25),
            ],
            active_role: "coder",
            active_runner: "agy",
            active_model: "gemini-2.5-pro",
            active_started_ago_s: 4 * 60 + 5,
            active_note: "Adding periodic lease TTL renewal during merge preflight checks",
        },
        ExtraRunningSpec {
            slug: "t-112-artifact-gzip-retention",
            title: "Compress archived run logs older than 7 days",
            stage: "testing",
            summary: "Acceptance tester verifying transparent gzip decompression on tail",
            turns_used: 7,
            created_ago_s: 10 * 60 + 30,
            prior_phases: &[
                ("planner", 10 * 60 + 30, 9 * 60),
                ("plan-reviewer", 8 * 60 + 45, 7 * 60 + 40),
                ("coder", 7 * 60 + 20, 4 * 60 + 10),
                ("code-reviewer", 3 * 60 + 50, 2 * 60 + 15),
            ],
            active_role: "tester",
            active_runner: "agy",
            active_model: "gemini-2.5-pro",
            active_started_ago_s: 60 + 55,
            active_note: "Testing retention sweep and verifying old compressed transcripts read cleanly",
        },
    ];

    for (idx, spec) in specs.iter().enumerate() {
        let ticket = svc.ticket_create(spec.title, spec.summary, "ready", Some("main-v2"))?;
        let build = board.create_build(
            spec.slug,
            Some(&ticket.id),
            "main-v2",
            &format!("ab/{}", spec.slug),
            &wt_root.join(spec.slug).display().to_string(),
            Some(&format!("f{idx:039x}")),
            25,
        )?;
        for _ in 0..spec.turns_used {
            board.increment_build_turns(&build.id)?;
        }
        board.update_build_fields(
            spec.slug,
            Some("active"),
            Some(spec.stage),
            Some(spec.summary),
            None,
            None,
        )?;
        set_build_times(board, now, &build.id, spec.created_ago_s, 10)?;

        let ch_id = build_channel_id(spec.slug);
        board.set_pinned_summary(&ch_id, &format!("Stage: {}. {}", spec.stage, spec.summary))?;
        let msg = board.post_message(
            &ch_id,
            None,
            &format!("lead:{}", spec.slug),
            &format!("Spawning `{}`: {}", spec.active_role, spec.active_note),
            &[Attachment {
                kind: "ticket".to_string(),
                reference: ticket.id.clone(),
            }],
        )?;
        board.set_cursor("user", &ch_id, msg.id)?;

        // Completed prior phases for realistic multi-colored Gantt bars
        for (p_idx, &(role, start_ago, end_ago)) in spec.prior_phases.iter().enumerate() {
            let tid = format!("trn_fix_ex_{idx}_{p_idx}");
            let runner = if role.contains("reviewer") {
                "codex"
            } else {
                "agy"
            };
            let model = if runner == "codex" {
                "gpt-5-codex"
            } else {
                "gemini-2.5-pro"
            };
            record_backdated_phase_turn(
                board,
                now,
                &tid,
                &format!("{role}:{}", spec.slug),
                &build.id,
                runner,
                model,
                start_ago,
                end_ago,
                11500,
            )?;
        }

        // Active running specialist job + in-flight turn_run + live transcript file
        let job = board.enqueue_specialist_job(
            &build.id,
            spec.active_role,
            None,
            spec.active_note,
            spec.active_role == "coder",
            false,
        )?;
        board.mark_specialist_running(&job.id)?;

        let active_tid = format!("trn_fix_ex_{idx}_live");
        let active_rel = turn_transcript_rel_path(&active_tid);
        let init_line = format!(
            r#"{{"event":"init","conversation_id":"conv_ex_{idx}","init":{{"model":"{}"}}}}"#,
            spec.active_model
        );
        let think_line = format!(
            r#"{{"event":"step_update","step_update":{{"step_index":1,"step_type":"thinking","state":"DONE","text":"{}"}}}}"#,
            spec.active_note
        );
        let text_line = format!(
            r#"{{"event":"step_update","step_update":{{"step_index":2,"step_type":"agent_response","state":"ACTIVE","text_delta":"In progress: {}..."}}}}"#,
            spec.active_note
        );
        write_v2_transcript(
            now,
            &art_dir.join(&active_rel),
            &active_tid,
            &format!("{}:{}", spec.active_role, spec.slug),
            spec.active_runner,
            spec.active_model,
            &[&init_line, &think_line, &text_line],
            None,
        )?;
        board.start_turn_run(
            Some(&active_tid),
            &format!("{}:{}", spec.active_role, spec.slug),
            Some(&build.id),
            spec.active_runner,
            Some(spec.active_model),
            Some(&active_rel),
        )?;
        set_turn_times(board, now, &active_tid, spec.active_started_ago_s, None)?;
    }

    // Keep an active Director turn in flight (started after build workers so `trn_fix_coding_live`
    // stays first in chronological order) so the live `● working` pulse animation is visible.
    let dir_turn_id = "trn_fix_director_live";
    let dir_rel = turn_transcript_rel_path(dir_turn_id);
    write_v2_transcript(
        now,
        &art_dir.join(&dir_rel),
        dir_turn_id,
        "director",
        "agy",
        "gemini-2.5-pro",
        &[
            r#"{"event":"init","conversation_id":"conv_fix_director_live","init":{"model":"gemini-2.5-pro"}}"#,
            r#"{"event":"step_update","step_update":{"step_index":1,"step_type":"thinking","state":"ACTIVE","text":"Reviewing incoming build status and drafting next reply..."}}"#,
        ],
        None,
    )?;
    board.start_turn_run(
        Some(dir_turn_id),
        "director",
        None,
        "agy",
        Some("gemini-2.5-pro"),
        Some(&dir_rel),
    )?;

    Ok(())
}

fn spawn_simulator(
    db_path: PathBuf,
    transcript_path: PathBuf,
    channel_id: String,
    stop: Arc<(Mutex<bool>, Condvar)>,
    interval: Duration,
) -> Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("ab-fixture-sim".to_string())
        .spawn(move || {
            let mut tick: usize = 0;
            let mut step_index: i64 = 10;
            let mut posted_msgs: usize = 0;
            let mut phase_switches: usize = 0;
            let mut replying_general_wakes: Option<(Vec<i64>, usize)> = None;

            loop {
                let (lock, cvar) = &*stop;
                let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                if *guard {
                    break;
                }
                let (guard, _) = cvar
                    .wait_timeout(guard, interval)
                    .unwrap_or_else(|e| e.into_inner());
                if *guard {
                    break;
                }
                drop(guard);

                tick = tick.saturating_add(1);
                step_index = step_index.saturating_add(1);

                let json_line = match tick % 4 {
                    1 => format!(
                        r#"{{"event":"step_update","step_update":{{"step_index":{step_index},"step_type":"thinking","state":"DONE","text":"Checking chunk framing edge case #{tick} for trailing incomplete UTF-8 bytes."}}}}"#
                    ),
                    2 => format!(
                        r#"{{"event":"step_update","step_update":{{"step_index":{step_index},"step_type":"tool","state":"ACTIVE","tool_name":"run_command","tool_info":{{"summary":"cargo test stream::tests (tick {tick})"}}}}}}"#
                    ),
                    3 => format!(
                        r#"{{"event":"step_update","step_update":{{"step_index":{step_index},"step_type":"tool","state":"DONE","tool_name":"run_command","duration_ms":310,"tool_info":{{"output":"18 passed; 0 failed (tick {tick})"}}}}}}"#
                    ),
                    _ => format!(
                        r#"{{"event":"step_update","step_update":{{"step_index":{step_index},"step_type":"agent_response","state":"ACTIVE","text_delta":"Verified poll boundary case #{tick}; zero duplicate events emitted."}}}}"#
                    ),
                };

                // Write each framed transcript record with a single write_all including trailing '\n'.
                if let Ok(mut file) = OpenOptions::new().append(true).open(&transcript_path) {
                    let record = format!("{STDOUT_LINE_PREFIX}{json_line}\n");
                    let _ = file.write_all(record.as_bytes());
                    let _ = file.flush();
                }

                // Periodically transition one active build to the next phase so live
                // Gantt phase transitions are easy to observe in the fixture UI.
                if tick >= 3
                    && (tick - 3).is_multiple_of(5)
                    && let Ok(mut board) = Board::open(&db_path)
                    && let Ok(active) = board.list_active_turn_runs()
                {
                    let build_runs: Vec<_> = active
                        .into_iter()
                        .filter(|t| t.build_id.is_some())
                        .collect();
                    if !build_runs.is_empty() {
                        let chosen = &build_runs[phase_switches % build_runs.len()];
                        phase_switches = phase_switches.saturating_add(1);
                        let (cur_role, slug) = chosen
                            .actor
                            .split_once(':')
                            .unwrap_or((chosen.actor.as_str(), ""));
                        let (next_role, next_stage, next_runner, next_model) = match cur_role {
                            "planner" => ("plan-reviewer", "review", "codex", "gpt-5.4"),
                            "plan-reviewer" => ("coder", "coding", "agy", "gemini-2.5-pro"),
                            "coder" => ("code-reviewer", "review", "codex", "gpt-5.4"),
                            "code-reviewer" => ("tester", "testing", "agy", "gemini-2.5-pro"),
                            "tester" => ("coder", "coding", "agy", "gemini-2.5-pro"),
                            _ => ("coder", "coding", "agy", "gemini-2.5-pro"),
                        };
                        let _ = board.finish_turn_run(&chosen.id, Some(0), 30_000, None, None);
                        let new_tid = format!("trn_fix_sim_{phase_switches}");
                        let new_actor = format!("{next_role}:{slug}");
                        let _ = board.start_turn_run(
                            Some(&new_tid),
                            &new_actor,
                            chosen.build_id.as_deref(),
                            next_runner,
                            Some(next_model),
                            None,
                        );
                        if !slug.is_empty() {
                            let _ = board.update_build_fields(
                                slug,
                                None,
                                Some(next_stage),
                                None,
                                None,
                                None,
                            );
                        }
                    }
                }

                if tick.is_multiple_of(4) && posted_msgs < MAX_SIM_MESSAGES {
                    posted_msgs += 1;
                    if let Ok(mut board) = Board::open(&db_path) {
                        let _ = board.post_message_with_options(
                            &channel_id,
                            None,
                            "coder:t-102-streaming-log-tailer",
                            &format!(
                                "Live progress update #{posted_msgs}: stream tailer checkpoint passed."
                            ),
                            &[],
                            PostOptions {
                                suppress_lead_wake: true,
                                ..PostOptions::default()
                            },
                        );
                    }
                }

                // Simulate the Director claiming and answering any new `#general` message
                // posted interactively during a fixture session:
                // pending (`waiting for director…`) -> running (`director is replying…`) -> reply.
                if let Ok(mut board) = Board::open(&db_path) {
                    if let Some((ref wids, started_tick)) = replying_general_wakes {
                        if tick >= started_tick + 2 {
                            let _ = board.post_message(
                                "general",
                                None,
                                "director",
                                "Got it — noted and routing that now *(fixture reply)*.",
                                &[],
                            );
                            let _ = board.complete_wakes(wids);
                            replying_general_wakes = None;
                        }
                    } else if let Ok(active_wakes) = board.list_active_wakes("director") {
                        let pending_ids: Vec<i64> = active_wakes
                            .into_iter()
                            .filter(|w| {
                                w.status == "pending"
                                    && w.channel_id.as_deref() == Some("general")
                                    && w.message_id.is_some()
                            })
                            .map(|w| w.id)
                            .collect();
                        if !pending_ids.is_empty() {
                            for wid in &pending_ids {
                                let _ = board.conn().execute(
                                    "UPDATE wakes
                                     SET status = 'running', claimed_by_turn_id = 'trn_fix_director_live'
                                     WHERE id = ?1",
                                    params![wid],
                                );
                            }
                            replying_general_wakes = Some((pending_ids, tick));
                        }
                    }
                }
            }
        })
        .context("failed to spawn fixture simulator thread")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::{TurnStreamEvent, read_transcript_events_from_offset};

    #[test]
    fn empty_fixture_has_only_default_channels() {
        let fixture = FixtureWorkspace::create(FixtureScenario::Empty, false).unwrap();
        assert_eq!(fixture.scenario(), FixtureScenario::Empty);

        let board = Board::open(&board_db_path(fixture.repo_root())).unwrap();
        let channels = board.list_channels().unwrap();
        let channel_ids: Vec<&str> = channels.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(channel_ids.len(), 4);
        for expected in ["general", "intake", "merges", "escalations"] {
            assert!(channel_ids.contains(&expected));
        }
        assert!(board.list_builds(true).unwrap().is_empty());
        assert!(board.list_tickets(None).unwrap().is_empty());
        assert!(
            board
                .read_messages(None, None, None, 100)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn showcase_fixture_populates_all_states_artifacts_and_unreads() {
        let fixture = FixtureWorkspace::create(FixtureScenario::Showcase, false).unwrap();
        let board = Board::open(&board_db_path(fixture.repo_root())).unwrap();

        let builds = board.list_builds(true).unwrap();
        assert_eq!(builds.len(), 14);

        let statuses: Vec<(&str, &str, &str)> = builds
            .iter()
            .map(|b| (b.slug.as_str(), b.status.as_str(), b.stage.as_str()))
            .collect();
        assert!(statuses.contains(&("t-105-observability-v2", "active", "collecting")));
        assert!(statuses.contains(&("t-101-auth-session-refresh", "active", "planning")));
        assert!(statuses.contains(&("t-102-streaming-log-tailer", "active", "coding")));
        assert!(statuses.contains(&("t-103-webhook-retry-backoff", "blocked", "coding")));
        assert!(statuses.contains(&("t-104-sqlite-wal-checkpoint", "ready_to_merge", "merging")));
        assert!(statuses.contains(&("t-100-bootstrap-config-schema", "merged", "merged")));
        assert!(statuses.contains(&("t-106-rate-limit-token-bucket", "active", "code_review")));
        assert!(statuses.contains(&("t-112-artifact-gzip-retention", "active", "testing")));
        assert!(statuses.contains(&("t-113-verify-retry-budget", "active", "planning")));

        // Open ready ticket exists.
        let ready_tickets = board.list_tickets(Some("ready")).unwrap();
        assert_eq!(ready_tickets.len(), 1);

        // Ready build has a clean passing VerifyReceipt whose log file exists on disk.
        let ready_build = board
            .get_build_by_slug("t-104-sqlite-wal-checkpoint")
            .unwrap()
            .unwrap();
        let receipt_id = ready_build.verify_receipt_id.as_deref().unwrap();
        let receipt = board.get_verify_receipt(receipt_id).unwrap().unwrap();
        assert!(receipt.clean && receipt.passed);
        let receipt_log = artifacts_dir(fixture.repo_root()).join(&receipt.log_path);
        assert!(receipt_log.is_file());

        // Active in-flight turn runs exist (8/8 build slots + 1 active director) with valid v2 transcripts.
        let active_runs = board.list_active_turn_runs().unwrap();
        assert_eq!(active_runs.len(), 9);
        let active = &active_runs[0];
        assert_eq!(active.id, "trn_fix_coding_live");
        assert!(active.ended_at.is_none());
        let transcript_rel = active.transcript_path.as_deref().unwrap();
        let transcript_full = artifacts_dir(fixture.repo_root()).join(transcript_rel);
        let (events, next_off) =
            read_transcript_events_from_offset(&transcript_full, &active.runner, 0).unwrap();
        assert!(next_off > 0);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, TurnStreamEvent::Init { .. }))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, TurnStreamEvent::ToolCall { .. }))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, TurnStreamEvent::Text { .. }))
        );

        // Realistic unread and @user mention counts exist.
        let unreads = board.list_channel_unreads("user").unwrap();
        let esc = unreads
            .iter()
            .find(|u| u.channel_id == "escalations")
            .unwrap();
        assert!(esc.unread_count >= 1);
        assert!(esc.mention_count >= 1);
        let merges = unreads.iter().find(|u| u.channel_id == "merges").unwrap();
        assert!(merges.unread_count >= 1);
    }

    /// Every non-deadline `*_at` value in the fixture Board, as `(table.column, raw)`.
    fn generated_timestamps(board: &Board) -> Vec<(String, String)> {
        let conn = board.conn();
        let tables: Vec<String> = conn
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        let mut out = Vec::new();
        for table in tables {
            let cols: Vec<String> = conn
                .prepare("SELECT name FROM pragma_table_info(?1)")
                .unwrap()
                .query_map([&table], |r| r.get(0))
                .unwrap()
                .collect::<std::result::Result<_, _>>()
                .unwrap();
            for col in cols {
                if !col.ends_with("_at") || DEADLINE_TIMESTAMP_COLUMNS.contains(&col.as_str()) {
                    continue;
                }
                let sql = format!(
                    "SELECT {c} FROM {t} WHERE {c} IS NOT NULL",
                    c = quote_sql_ident(&col),
                    t = quote_sql_ident(&table)
                );
                let mut stmt = conn.prepare(&sql).unwrap();
                for raw in stmt.query_map([], |r| r.get::<_, String>(0)).unwrap() {
                    out.push((format!("{table}.{col}"), raw.unwrap()));
                }
            }
        }
        out
    }

    fn assert_no_timestamp_after(board: &Board, now: DateTime<Utc>) {
        let stamps = generated_timestamps(board);
        assert!(stamps.len() > 50, "expected many generated timestamps");
        for (col, raw) in stamps {
            let parsed = DateTime::parse_from_rfc3339(&raw)
                .unwrap_or_else(|e| panic!("{col} = {raw:?} is not RFC 3339: {e}"))
                .with_timezone(&Utc);
            assert!(parsed <= now, "{col} = {raw} is later than anchor {now}");
        }
    }

    #[test]
    fn fixed_clock_showcase_renders_identically_and_pins_generated_timestamps() {
        let fixed = fixture_fixed_now();
        assert_eq!(
            fixed.to_rfc3339_opts(SecondsFormat::Secs, true),
            FIXTURE_FIXED_NOW
        );
        let a = FixtureWorkspace::create_at(FixtureScenario::Showcase, false, fixed).unwrap();
        let b = FixtureWorkspace::create_at(FixtureScenario::Showcase, false, fixed).unwrap();
        assert_eq!(a.now(), fixed);

        for ws in [&a, &b] {
            let board = Board::open(&board_db_path(ws.repo_root())).unwrap();
            assert_no_timestamp_after(&board, fixed);
            // Board-stamped rows (no explicit backdate) are pinned just below the anchor,
            // independent of the real clock.
            let latest_ticket: String = board
                .conn()
                .query_row(
                    "SELECT created_at FROM tickets ORDER BY rowid DESC LIMIT 1",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let latest_ticket = DateTime::parse_from_rfc3339(&latest_ticket).unwrap();
            assert!(fixed - latest_ticket.with_timezone(&Utc) < ChronoDuration::seconds(1));
        }

        let render = |ws: &FixtureWorkspace, keys: &str| {
            crate::tui::render_frame_to_string_at(
                ws.repo_root(),
                160,
                50,
                &crate::tui::parse_key_sequence(keys).unwrap(),
                Some("showcase"),
                Some(fixed),
            )
            .unwrap()
        };
        for keys in ["", "[,Left,Left", "]"] {
            assert_eq!(render(&a, keys), render(&b, keys), "keys {keys:?}");
        }
        let agent_keys = format!("f{}", ",j".repeat(17));
        let agent = render(&a, &agent_keys);
        assert!(agent.contains("[RUNNING · 05:30"), "{agent}");
        assert_eq!(agent, render(&b, &agent_keys));
    }

    #[test]
    fn live_anchor_showcase_pins_generated_timestamps_at_or_before_anchor() {
        let ws = FixtureWorkspace::create(FixtureScenario::Showcase, false).unwrap();
        let board = Board::open(&board_db_path(ws.repo_root())).unwrap();
        assert_no_timestamp_after(&board, ws.now());
        assert!(Utc::now() - ws.now() < ChronoDuration::minutes(5));
    }

    #[test]
    fn showcase_simulator_appends_parseable_events_and_stops_cleanly_on_drop() {
        let fixture = FixtureWorkspace::create_with_sim_interval(
            FixtureScenario::Showcase,
            true,
            Duration::from_millis(25),
            Utc::now(),
        )
        .unwrap();

        let board = Board::open(&board_db_path(fixture.repo_root())).unwrap();
        let active = &board.list_active_turn_runs().unwrap()[0];
        let transcript =
            artifacts_dir(fixture.repo_root()).join(active.transcript_path.as_deref().unwrap());
        let (_, initial_offset) =
            read_transcript_events_from_offset(&transcript, &active.runner, 0).unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut saw_new_events = false;
        while std::time::Instant::now() < deadline {
            let (new_events, next_off) =
                read_transcript_events_from_offset(&transcript, &active.runner, initial_offset)
                    .unwrap();
            if next_off > initial_offset && !new_events.is_empty() {
                saw_new_events = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            saw_new_events,
            "expected fixture simulator to append parseable stream events"
        );

        let root_path = fixture.repo_root().to_path_buf();
        drop(fixture);
        assert!(
            !root_path.exists(),
            "expected fixture TempDir to be cleaned up on Drop"
        );
    }
}
