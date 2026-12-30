//! Real-Board ephemeral fixture workspace generator (`ab ui --fixture`).
//!
//! Populates a temporary workspace exclusively through real [`Board`] and
//! [`Service`] APIs plus real artifact files under `.autobuild/artifacts/` so
//! the TUI exercises the exact same SQLite queries,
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

use std::collections::{BTreeMap, VecDeque};

use crate::board::{
    Attachment, Board, CommandResultRecord, CreateTicketOptions, PostOptions, Ticket, TurnRun,
    TurnUsage, new_verify_receipt_id, turn_transcript_rel_path,
};
use crate::config::{CONFIG_FILE, artifacts_dir, board_db_path, legacy_worktrees_dir};
use crate::service::Service;
use crate::stream::{
    FOOTER_MARKER, STDOUT_LINE_PREFIX, STREAM_MARKER, TRANSCRIPT_FORMAT_V2,
    TRANSCRIPT_HEADER_PREFIX,
};
use crate::tui::data::reply_responder_for_channel;
use crate::updates::{AvailableUpdate, RUNNING_VERSION};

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
    /// One ticket with separate API and web deliveries.
    MultiDir,
    /// Freshly initialized Board with only the 4 default repo channels and zero builds/tickets.
    Empty,
    /// The Showcase workspace plus a deterministic mock newer release, so the top-bar `↑ <ver>`
    /// badge and the Update modal can be exercised (ADR 021 §2).
    Update,
}

impl FixtureScenario {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Showcase => "showcase",
            Self::MultiDir => "multi-dir",
            Self::Empty => "empty",
            Self::Update => "update",
        }
    }

    /// The mock release this scenario publishes in place of the update checker (only
    /// `update`): the running version with its last numeric identifier bumped.
    pub fn mock_update(self) -> Option<AvailableUpdate> {
        match self {
            Self::Showcase | Self::Empty | Self::MultiDir => None,
            Self::Update => {
                let version = fixture_next_version(RUNNING_VERSION);
                Some(AvailableUpdate {
                    tag: format!("v{version}"),
                    html_url: format!(
                        "https://github.com/defrex/autobuild/releases/tag/v{version}"
                    ),
                    name: Some(format!("Autobuild {version}")),
                    body: FIXTURE_RELEASE_NOTES.to_string(),
                    published_at: Some("2026-01-15T09:30:00Z".to_string()),
                    version,
                })
            }
        }
    }
}

/// `version` with its last numeric identifier bumped (`2.0.0-beta.3` → `2.0.0-beta.4`,
/// `2.1.0` → `2.1.1`); build metadata is dropped. A deterministic, plausible "next release".
pub fn fixture_next_version(version: &str) -> String {
    let core = version.split('+').next().unwrap_or(version);
    let mut parts: Vec<String> = core.split('.').map(str::to_string).collect();
    if let Some(last) = parts
        .iter_mut()
        .rev()
        .find(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    {
        let n: u64 = last.parse().unwrap_or(0);
        *last = n.saturating_add(1).to_string();
    }
    parts.join(".")
}

/// Release notes of the `update` fixture's mock release: long enough to scroll at 120x40.
const FIXTURE_RELEASE_NOTES: &str = "## Highlights

- **Update alerts:** Mission Control shows a top-bar badge when a newer release is out.
- **Tiered upgrades:** `[Upgrade]` simulates installation here. Only escalations need tickets.
- **Draft-safe restarts:** `ab restart` waits for unsent composer drafts.

## Mission Control

- The Update modal renders these notes with the CommonMark + GFM renderer.
- `Tab`, `←` and `→` switch between `[Upgrade]` and `[Cancel]`.
- `Esc` closes the modal and keeps the badge.

## CLI

```sh
ab restart --now
ab restart --cancel
```

## Fixes

- Channels keeps each channel's draft across switches.
- The Tickets sidebar no longer flickers on refresh.
- Gantt rows keep their colors while a build waits for review.
- Verify Receipts show the command that failed first.
- Long ticket titles ellipsize instead of wrapping.

## Upgrade notes

1. Choose the release in Mission Control.
2. Follow any mechanical PR or manual instructions.
3. Restart `ab up` when the badge reads `↻ Restart`.

See the [full changelog](https://github.com/defrex/autobuild/releases) for every change.

## Thanks

Thanks to everyone who filed issues and tested the betas.
";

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
    sim_target: Option<SimulatorTarget>,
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
model = "gemini-4-neon-high"

[director.fallback]
runner = "claude"
model = "claude-opus-5-5"

[runtime]
max_concurrent_turns = 8
default_turns_budget = 25
turn_timeout_seconds = 1800

[ui]
tui = true

[verify]
commands = [
  "cargo fmt --check",
  "cargo clippy --all-targets -- -D warnings",
  "cargo test",
]

[roles.default]
runner = "agy"
model = "gemini-4-neon-high"

[roles.plan-reviewer]
runner = "codex"
model = "gpt-6.1-sol"

[roles.code-reviewer]
runner = "codex"
"#;
        // Showcase scenarios also demo a reactive custom role answering a custom channel.
        let toml = match scenario {
            FixtureScenario::MultiDir | FixtureScenario::Empty => toml.to_string(),
            FixtureScenario::Showcase | FixtureScenario::Update => {
                format!("{toml}{CUSTOM_ROLE_FIXTURE_TOML}")
            }
        };
        fs::write(repo_root.join(CONFIG_FILE), toml)
            .context("failed to write fixture autobuild.toml")?;

        let art_dir = artifacts_dir(&repo_root);
        fs::create_dir_all(art_dir.join("runs"))
            .context("failed to create fixture runs artifact directory")?;
        fs::create_dir_all(art_dir.join("verify"))
            .context("failed to create fixture verify artifact directory")?;
        fs::create_dir_all(legacy_worktrees_dir(&repo_root))
            .context("failed to create fixture worktrees directory")?;

        let db_path = board_db_path(&repo_root);
        let mut board = Board::open_and_init(&db_path)?;
        // A fixed display zone so fixture frames never depend on the host `TZ` (interface.md §2).
        board.set_setting(crate::timezone::DISPLAY_TIMEZONE_KEY, "UTC", "fixture")?;

        // Construct Service with explicit literal `"user"` actor so host AB_ACTOR never leaks.
        let svc = Service::for_repo(repo_root.clone(), "user".to_string(), None)?;

        let sim_target = match scenario {
            FixtureScenario::Empty => None,
            FixtureScenario::MultiDir => {
                populate_multi_dir(&mut board, &svc)?;
                None
            }
            FixtureScenario::Showcase | FixtureScenario::Update => {
                Some(populate_showcase(&repo_root, &mut board, &svc, now)?)
            }
        };
        drop(board);

        let (sim_stop, sim_handle) = if enable_sim {
            if let Some(target) = &sim_target {
                let stop = Arc::new((Mutex::new(false), Condvar::new()));
                let handle = spawn_simulator(db_path, target, Arc::clone(&stop), sim_interval)?;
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
            sim_target,
            sim_stop,
            sim_handle,
        })
    }

    /// A simulator for this workspace's live activity, to step synchronously (a recording).
    /// `None` for scenarios without live activity. Create the workspace with the background
    /// simulator disabled, or both run.
    pub fn simulator(&self) -> Option<FixtureSimulator> {
        let target = self.sim_target.as_ref()?;
        Some(FixtureSimulator::new(
            board_db_path(&self.repo_root),
            target,
        ))
    }

    /// Pins every Board timestamp written after `now` (rows stamped by the real wall clock
    /// during a recording) to just before `now`, as at generation time.
    pub fn pin_timestamps(&self, now: DateTime<Utc>) -> Result<()> {
        let board = Board::open(&board_db_path(&self.repo_root))?;
        normalize_generated_timestamps(&board, now)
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

fn populate_multi_dir(board: &mut Board, svc: &Service) -> Result<()> {
    use crate::board::{BuildCoordination, NewChange, changes, finalize::FinalizeCommit};
    use crate::context::CheckoutBinding;
    board.create_chat_at("claude", None, Some(Path::new("/")))?;
    let done = svc.ticket_create("Publish handbook", "Documentation", "ready", Some("main"))?;
    let b = board.create_build(
        "handbook",
        Some(&done.id),
        "main",
        "ab/handbook",
        "/shop/handbook",
        Some("abcdef"),
        25,
    )?;
    board.mark_build_merged(&b.id, "user", "abcdef")?;
    for slug in ["research", "shop"] {
        let ticket =
            svc.ticket_create(slug, "Coordinate across directories", "ready", Some("main"))?;
        let b = board.create_build_with_changes(
            BuildCoordination {
                slug,
                ticket_id: Some(&ticket.id),
                lead_home: Path::new("/"),
                turns_budget: 25,
                owner: None,
                inherited: None,
            },
            &[],
        )?;
        if slug == "research" {
            continue;
        }
        for name in ["web", "api"] {
            let checkout = CheckoutBinding {
                main_root: format!("/shop/{name}").into(),
                common_dir: format!("/shop/{name}/.git").into(),
            };
            let tx = board.write_tx()?;
            changes::insert(
                &tx,
                &b.id,
                &NewChange {
                    name,
                    checkout: &checkout,
                    worktree_path: Path::new(&format!("/shop/work/{name}")),
                    owns_worktree: false,
                    branch: "ab/shop",
                    target_branch: "main",
                    head_sha: Some("abc123"),
                    integration_change_id: None,
                },
                (None, None),
            )?;
            tx.commit()?;
            if name == "web" {
                board.record_verify_receipt(
                    &b.id,
                    "web-check",
                    "abc123",
                    "def456",
                    true,
                    false,
                    &[],
                    "verify/web.log",
                )?;
            } else {
                let c = board.get_change(&b.id, name)?.unwrap();
                board.commit_change(
                    None,
                    &FinalizeCommit::local_merge(&b.id, "user", "abc123"),
                    Some(&c),
                )?;
            }
        }
    }
    Ok(())
}

fn populate_showcase(
    repo_root: &Path,
    board: &mut Board,
    svc: &Service,
    now: DateTime<Utc>,
) -> Result<SimulatorTarget> {
    let art_dir = artifacts_dir(repo_root);
    let wt_root = legacy_worktrees_dir(repo_root);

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
    let seed_general_messages: &[(&str, &str)] = &[
        (
            "director",
            "Morning — kicked off the **Observability v2** integration wave (`t-105-observability-v2`) with 3 child builds targeting `ab/t-105-observability-v2`.",
        ),
        (
            "user",
            "Sounds good. Keep an eye on `t-100` first — config schema validation has a bunch of edge cases around bind hosts.",
        ),
        (
            "director",
            "Will do. `lead:t-100` already finished planning and got a clean pass from `plan-reviewer` with zero scope drift. Coder is spinning up now.",
        ),
        (
            "director",
            "Quick update: `t-100-bootstrap-config-schema` passed `ab verify` (142 unit tests + 18 integration tests, 0 warnings) and code review signed off. Acceptance tester is exercising invalid TOML combinations.",
        ),
        (
            "user",
            "Nice. Did we catch the IPv6 bracketed bind-host case too?",
        ),
        (
            "director",
            "Yep — tester verified `[::1]:8080`, `0.0.0.0:0` rejection, and trailing whitespace trimming. Merging `t-100` onto `ab/t-105-observability-v2` now.",
        ),
        (
            "director",
            "`t-100-bootstrap-config-schema` landed cleanly on `ab/t-105-observability-v2` (**1/3** children landed). Next up: `t-102-streaming-log-tailer` is moving into coding and `t-101-auth-session-refresh` is queued for plan review.",
        ),
        (
            "user",
            "What about the standalone queue? Anything blocked on external rate limits or flaky tests?",
        ),
        (
            "director",
            "No flakiness so far. Summary of standalone builds:\n\
             - `t-104-sqlite-wal-checkpoint`: finished coding, review, and acceptance — waiting on merge window.\n\
             - `t-103-webhook-retry-backoff`: hit a product decision during planning around dead-letter retention.\n\
             - Background maintenance builds (`t-7` through `t-13`) are making steady progress across the remaining slots.",
        ),
        (
            "user",
            "Can we hold off merging `t-104` until I glance at the WAL checkpoint interval default? I want to make sure it doesn't stall reads under heavy TUI polling.",
        ),
        (
            "director",
            "Holding `t-104` in `#merges`. Default is `PASSIVE` checkpoint every `30s` with a `1000`-page threshold (`busy_timeout = 5000ms`), so readers never block:\n\
             ```sql\n\
             PRAGMA wal_checkpoint(PASSIVE);\n\
             ```\n\
             Let me know whenever you want me to land it.",
        ),
        (
            "external:ci-watch",
            "Observed 0 regressions across the last 4 `ab verify` runs on `main-v2`; median verify duration is `14.2s`.",
        ),
        (
            "user",
            "Great, `PASSIVE` at 30s sounds safe. Leave it staged for now while we sort out `t-103`.",
        ),
        (
            "director",
            "All **8/8** worker slots are active across `t-105-observability-v2` and standalone builds. `t-103-webhook-retry-backoff` is paused on a **7d vs 30d** retention decision — details in the Briefing.",
        ),
        (
            "user",
            "Probably **30d** unless dead-letter storage blows up SQLite size. How big are typical payloads?",
        ),
        (
            "director",
            "Roughly **2 KB** average, ~200 failures/day worst case (`<12 MB` over 30d). Want me to tell `lead:t-103` to proceed with **30d**?",
        ),
    ];
    for (author, body) in seed_general_messages {
        board.post_message("general", None, author, body, &[])?;
    }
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
    let t_integ = svc.ticket_create_with_options(
        "Observability v2 integration branch",
        "Integration branch collecting the Observability v2 milestone before landing atomically onto `main-v2`.\n\n\
         ## Scope & Child Builds\n\n\
         | Order | Child | Branch | Focus |\n\
         |---|---|---|---|\n\
         | 1 | Config schema validation | `ab/t-100-bootstrap-config-schema` | Strict bounds & bind-host checks on load |\n\
         | 2 | Streaming transcript tailer | `ab/t-102-streaming-log-tailer` | Bounded byte-offset v2 JSON tailing |\n\
         | 3 | Auth session token refresh | `ab/t-101-auth-session-refresh` | Non-blocking token rotation under burst |\n\n\
         ## Integration Strategy\n\
         1. **Independent child builds target `ab/t-105-observability-v2`:**\n\
            - Each child runs its own planner, code review, `ab verify`, and acceptance pass before landing on the integration branch.\n\
            - Integration branch remains in `collecting` stage until all 3 children merge cleanly.\n\
         2. **Final integration verification:**\n\
            - Rebase `ab/t-105-observability-v2` onto latest `main-v2`.\n\
            - Run full `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test` including PTY and streaming integration suites.\n\
            - Verify end-to-end transcript tailing during concurrent session refreshes under simulated burst load.\n\n\
         ## Risks & Mitigations\n\
         - **Schema drift between child branches:** Config fields introduced in `t-100` landed first so `t-101` and `t-102` both consume the settled `Config` struct.\n\
         - **High-water memory growth:** Bounded ring buffers (`MAX_LIVE_EVENTS = 300`) prevent long turns from blowing up TUI heap.\n\n\
         ## Acceptance Criteria\n\
         - [x] `t-100-bootstrap-config-schema` merged into `ab/t-105-observability-v2`\n\
         - [ ] `t-102-streaming-log-tailer` merged into `ab/t-105-observability-v2`\n\
         - [ ] `t-101-auth-session-refresh` merged into `ab/t-105-observability-v2`\n\
         - [ ] Clean `ab verify` receipt recorded on the rebased integration HEAD\n\
         - [ ] Zero regressions in `tests/live_turn_streaming.rs` and `tests/tui_and_fixtures.rs`",
        "ready",
        Some("main-v2"),
        CreateTicketOptions {
            labels: vec!["observability".to_string(), "epic".to_string()],
            priority: Some("high".to_string()),
            assignees: vec!["defrex".to_string()],
            kind: Some("node".to_string()),
            ..CreateTicketOptions::default()
        },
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
    let ch_integ = build_channel_of(board, slug_integ)?;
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
    let ch_merged = build_channel_of(board, slug_merged)?;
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

    let merged_receipt_id = new_verify_receipt_id();
    let merged_vfy_rel = format!("verify/{merged_receipt_id}.log");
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
        &merged_receipt_id,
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
    let ch_plan = build_channel_of(board, slug_plan)?;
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
            r#"{"event":"result","result":{"status":"SUCCESS","response":"Posted concrete plan to #t-101-auth-session-refresh.","duration_ms":14200,"usage":{"input_tokens":11200,"output_tokens":1900,"cached_tokens":4500,"total_tokens":13100}}}"#,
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
    // Mark first message read so 1 message remains unread in #t-101-auth-session-refresh.
    board.set_cursor("user", &ch_plan, plan_root.id)?;

    // --- 3. Coding build (with active in-flight turn & live transcript, targeting integration branch): t-102-streaming-log-tailer ---
    let t102 = svc.ticket_create_with_options(
        "Incremental transcript log tailer with bounded buffer",
        "Implement an incremental byte-offset v2 transcript tailer in `src/stream.rs` and wire it into `TuiDataLoader` so live agent streams stay O(delta) per poll without dropping partial chunks or duplicating events.\n\n\
         ## Background\n\n\
         Every headless turn writes framed records to `.autobuild/artifacts/runs/<turn_id>.log` using the v2 transcript format (`# ab-transcript v2`, `O: <json>`, `E: <stderr>`, and `# ab-footer ...`). Currently, re-scanning the entire file on every 200ms TUI tick causes measurable CPU spikes once a long coding or test turn crosses ~5 MiB of tool output.\n\n\
         ## Requirements\n\n\
         1. **Byte-offset reader (`read_transcript_events_from_offset`):**\n\
            - Seek directly to the caller's last committed byte offset and read at most `MAX_POLL_READ_BYTES` (256 KiB) per call so a runaway tool dump cannot stall the UI thread.\n\
            - Only advance the committed offset through the last complete `\\n`-terminated line; leave any trailing partial line (including mid-UTF-8 multibyte sequences) for the next poll.\n\
            - Detect file truncation or rotation (`file_len < offset`) and reset cleanly to offset `0` without panicking.\n\
         2. **Bounded ring buffers in `TuiDataLoader`:**\n\
            - Cap `live_events` at `MAX_LIVE_EVENTS = 300` and `raw_lines` at `MAX_RAW_LINES = 300` via `VecDeque`.\n\
            - Preserve step-index ordering and coalesce `text_delta` updates on the active `agent_response` step rather than allocating a new row per token.\n\
            - Handle malformed JSON lines gracefully by surfacing a sanitized raw fallback line instead of aborting the tail.\n\
         3. **Sanitization & ANSI hygiene:**\n\
            - Strip raw CSI/OSC escape sequences and NUL/control bytes from stderr and raw fallback lines so untrusted compiler output can never corrupt the ratatui terminal buffer.\n\
            - Expand tabs to 4 spaces consistently across parsed and raw modes.\n\n\
         ## Edge Cases\n\n\
         - **Partial UTF-8 byte boundary:** A 4-byte emoji (`🚀`) split across two writes must not trigger `Utf8Error` or emit replacement characters.\n\
         - **Concurrent turn finish:** When `# ab-footer` arrives in the same chunk as the final `step_update`, emit the step update first and then mark the tail complete.\n\
         - **Deleted or non-regular artifact path:** Validate `metadata.is_file()` before opening (refuse FIFOs/symlinks escaping `.autobuild/artifacts/`).\n\n\
         ```rust\n\
         pub struct TailReadResult {\n\
             pub events: Vec<TurnStreamEvent>,\n\
             pub raw_lines: Vec<String>,\n\
             pub next_offset: u64,\n\
             pub eof_footer_seen: bool,\n\
         }\n\
         ```\n\n\
         ## Acceptance Criteria\n\n\
         - [x] Offset tailer handles mid-line and mid-UTF-8 chunk boundaries cleanly\n\
         - [x] Bounded `VecDeque` caps memory regardless of transcript size\n\
         - [ ] Zero duplicate events emitted across consecutive polls on active turns\n\
         - [ ] Unit tests cover truncation reset, malformed JSON fallback, and ANSI stripping\n\
         - [ ] `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test` pass",
        "ready",
        Some(&integ_branch),
        CreateTicketOptions {
            labels: vec!["runtime".to_string(), "streaming".to_string()],
            priority: Some("high".to_string()),
            assignees: vec!["defrex".to_string()],
            parent_id: Some(t_integ.id.clone()),
            ..CreateTicketOptions::default()
        },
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
    let ch_code = build_channel_of(board, slug_code)?;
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
            // Streamed thinking fragments coalesce into one thinking block.
            r#"{"event":"step_update","step_update":{"step_index":1,"step_type":"thinking","state":"ACTIVE","thinking_delta":"Inspecting framing state transitions in src/stream.rs "}}"#,
            r#"{"event":"step_update","step_update":{"step_index":1,"step_type":"thinking","state":"ACTIVE","thinking_delta":"before updating the tailer: partial `out+` chunks must stay buffered "}}"#,
            r#"{"event":"step_update","step_update":{"step_index":1,"step_type":"thinking","state":"ACTIVE","thinking_delta":"until their `out|` terminator arrives."}}"#,
            r#"{"event":"step_update","step_update":{"step_index":2,"step_type":"tool","state":"ACTIVE","tool_name":"read_file","tool_info":{"summary":"Read src/stream.rs","parameters":{"path":"src/stream.rs"}}}}"#,
            r#"{"event":"step_update","step_update":{"step_index":2,"step_type":"tool","state":"DONE","tool_name":"read_file","duration_ms":38,"tool_info":{"output":"Loaded 412 lines"}}}"#,
            r#"{"event":"step_update","step_update":{"step_index":3,"step_type":"tool","state":"ACTIVE","tool_name":"replace_file_content","tool_info":{"parameters":{"TargetFile":"src/tui/data.rs","ReplacementChunks":[{"TargetContent":"for ev in events {\n    self.live_events.push_back(ev);\n}","ReplacementContent":"for ev in events {\n    while self.live_events.len() >= MAX_LIVE_EVENTS {\n        self.live_events.pop_front();\n    }\n    self.live_events.push_back(ev);\n}"},{"TargetContent":"const MAX_LIVE_EVENTS: usize = 100;","ReplacementContent":"const MAX_LIVE_EVENTS: usize = 300;"}]}}}}"#,
            r#"{"event":"step_update","step_update":{"step_index":3,"step_type":"tool","state":"DONE","tool_name":"replace_file_content","duration_ms":12,"tool_info":{"output":"Applied 2 chunks"}}}"#,
            r#"{"event":"step_update","step_update":{"step_index":4,"step_type":"tool","state":"ACTIVE","tool_name":"run_command","tool_info":{"parameters":{"CommandLine":"cargo test tailer","Cwd":"/repo"}}}}"#,
            r#"{"event":"step_update","step_update":{"step_index":4,"step_type":"tool","state":"ERROR","tool_name":"run_command","duration_ms":4210,"tool_info":{"error":"running 3 tests\ntest tailer::partial_line ... ok\ntest tailer::ring_cap ... FAILED\n\nfailures:\n---- tailer::ring_cap stdout ----\nassertion `left == right` failed\n  left: 301\n right: 300\n\ntest result: FAILED. 2 passed; 1 failed"}}}"#,
            // Chunked `text_delta` frames coalesce into one Markdown reply.
            r#"{"event":"step_update","step_update":{"step_index":5,"step_type":"agent_response","state":"ACTIVE","text_delta":"Implementing incremental offset reader "}}"#,
            r#"{"event":"step_update","step_update":{"step_index":5,"step_type":"agent_response","state":"ACTIVE","text_delta":"with partial-line deferral and ring-buffer cap. "}}"#,
            r#"{"event":"step_update","step_update":{"step_index":5,"step_type":"agent_response","state":"ACTIVE","text_delta":"The ring-cap test caught an off-by-one: "}}"#,
            r#"{"event":"step_update","step_update":{"step_index":5,"step_type":"agent_response","state":"ACTIVE","text_delta":"eviction must run before the push, "}}"#,
            r#"{"event":"step_update","step_update":{"step_index":5,"step_type":"agent_response","state":"ACTIVE","text_delta":"so the window never exceeds 300 events."}}"#,
            r#"{"event":"step_update","step_update":{"step_index":5,"step_type":"agent_response","state":"DONE","usage":{"input_tokens":14800,"output_tokens":1120,"cached_tokens":9200,"total_tokens":15920}}}"#,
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
    // ADR 009 amendment: the coder job was spawned with `--model gemini-2.5-pro`, and the
    // Director routed this build's reviewer with `ab runner override --build ... code-reviewer
    // --runner codex --model gpt-5.5`. Raw rows keep the fixture's message log unchanged.
    board.conn().execute(
        "UPDATE specialist_jobs SET spawn_override = ?2 WHERE id = ?1",
        rusqlite::params![coder_job.id, r#"{"model":"gemini-2.5-pro"}"#],
    )?;
    board.conn().execute(
        "UPDATE turn_runs SET runner_args = ?2, override_layers = ?3 WHERE id = ?1",
        rusqlite::params![
            active_turn_id,
            r#"["--yolo"]"#,
            r#"{"v":1,"build":[],"spawn":{"model":"gemini-2.5-pro"}}"#
        ],
    )?;
    board.conn().execute(
        "INSERT INTO build_runner_overrides
             (build_id, scope, runner, model, args_json, expires_at, set_by, reason, created_at)
         VALUES (?1, 'code-reviewer', 'codex', 'gpt-5.5', NULL, NULL, 'director',
                 'second opinion from another vendor', ?2)",
        rusqlite::params![b_code.id, crate::board::now_rfc3339()],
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
    let t103 = svc.ticket_create_with_options(
        "Exponential backoff for outbound webhook retries",
        "Add durable jittered exponential backoff and a dead-letter queue for outbound webhook deliveries so transient 5xx/network failures never drop build lifecycle events.\n\n\
         ## Requirements\n\n\
         1. **Delivery state machine & schedule (`webhook_deliveries` table):**\n\
            - Persist outbound payloads with `status IN ('pending', 'delivered', 'dead_letter')`, `attempts`, `next_attempt_at`, and `last_error`.\n\
            - Honor `Retry-After` headers on `429` / `503` responses (clamped to `MAX_RETRY_DELAY = 30m`).\n\
            - Apply full-jitter exponential backoff on transport errors and 5xx responses:\n\n\
         | Attempt | Base Delay | Jitter Range |\n\
         |---|---|---|\n\
         | 1 | 5s | 0–5s |\n\
         | 2 | 15s | 0–15s |\n\
         | 3 | 60s | 0–60s |\n\
         | 4 | 5m | 0–5m |\n\
         | 5 | 15m | 0–15m |\n\n\
         2. **Non-retryable errors:**\n\
            - `4xx` responses other than `408` and `429` move straight to `dead_letter` without burning retry attempts.\n\
            - Scrub authorization headers and secret tokens from `last_error` before writing to SQLite.\n\
         3. **Dead-letter queue & retention sweep:**\n\
            - After 5 failed attempts, transition the row to `dead_letter` and post a deduplicated warning to `#escalations`.\n\
            - Prune expired `dead_letter` rows during the supervisor's periodic hygiene pass.\n\n\
         > **Open decision (blocking implementation):** Should dead-lettered webhook payloads expire after **7 days** or **30 days**? Worst-case volume is ~200 failures/day × ~2 KB (<12 MB over 30d). Awaiting confirmation in `#general`.\n\n\
         ## Acceptance Criteria\n\n\
         - [x] Schema migration adds `webhook_deliveries` idempotently\n\
         - [x] Jittered backoff schedule and `Retry-After` clamping unit-tested\n\
         - [ ] Dead-letter retention sweep implemented once 7d vs 30d is decided\n\
         - [ ] Integration test verifies 503 → retry → 200 delivery and 400 → immediate dead-letter",
        "ready",
        Some("main-v2"),
        CreateTicketOptions {
            labels: vec!["webhooks".to_string(), "reliability".to_string()],
            priority: Some("urgent".to_string()),
            ..CreateTicketOptions::default()
        },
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
    let ch_blocked = build_channel_of(board, slug_blocked)?;
    board.set_pinned_summary(
        &ch_blocked,
        "BLOCKED: awaiting @user confirmation on webhook dead-letter retention window.",
    )?;
    let _blocked_post = board.post_message(
        &ch_blocked,
        None,
        &format!("lead:{slug_blocked}"),
        &format!(
            "Escalated the dead-letter retention question for [{id}: {title}](ticket:{id}) to `#escalations` and paused coding.",
            id = t103.id,
            title = t103.title
        ),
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
    let t104 = svc.ticket_create_with_options(
        "Periodic SQLite WAL checkpoint hygiene",
        "Bound `.autobuild/board.db-wal` file growth during long-running `ab up` sessions by scheduling non-blocking passive checkpoints and tracking checkpoint telemetry.\n\n\
         ## Problem\n\n\
         When `ab ui` holds a frequent polling reader open alongside 4–8 concurrent worker turns writing messages, wakes, and turn telemetry, SQLite's automatic WAL checkpoint can stall behind overlapping read transactions, allowing `board.db-wal` to grow past 50 MiB over an overnight run.\n\n\
         ## Requirements\n\n\
         1. **Passive checkpoint cadence:**\n\
            - Run `PRAGMA wal_checkpoint(PASSIVE)` from the supervisor maintenance tick whenever `board.db-wal` exceeds `8 MiB` or 10 minutes have elapsed since the last checkpoint.\n\
            - Never issue `TRUNCATE` or `RESTART` while a UI reader is active so interactive TUI polls stay lock-free.\n\
         2. **Short read transactions in TUI polling:**\n\
            - Ensure `TuiDataLoader::poll_updates` drops its `Board` connection immediately after `change_snapshot` so readers never pin old WAL frames across ticks.\n\
         3. **Observability:**\n\
            - Log `(busy, log_frames, checkpointed_frames)` to `supervisor.log` whenever a checkpoint reclaims >1,000 frames or reports `busy = 1` for 3 consecutive passes.\n\n\
         ## Acceptance Criteria\n\n\
         - [x] Passive checkpoint helper added to `Board` with structured return value\n\
         - [x] Supervisor schedules checkpoints without blocking turn dispatch\n\
         - [x] Stress test confirms WAL stays bounded under concurrent reader + burst writer load\n\
         - [x] `ab verify` passes cleanly (`cargo fmt --check`, `cargo clippy`, `cargo test`)",
        "ready",
        Some("main-v2"),
        CreateTicketOptions {
            labels: vec!["board".to_string(), "sqlite".to_string()],
            priority: Some("normal".to_string()),
            ..CreateTicketOptions::default()
        },
    )?;
    let slug_ready = "t-104-sqlite-wal-checkpoint";
    let ready_sha = "e5f60718293a4b5c6d7e8f901234567890abcdef";
    // Forge PR linkage (TUI badge / `ab build show`): an open PR on the coding build.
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
    let ch_ready = build_channel_of(board, slug_ready)?;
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

    let ready_receipt_id = new_verify_receipt_id();
    let ready_vfy_rel = format!("verify/{ready_receipt_id}.log");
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
        &ready_receipt_id,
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
    let t105 = svc.ticket_create_with_options(
        "Add keyboard shortcut overlay to TUI",
        "Add a clean, centered `?` keybindings overlay to the native TUI (`src/tui/`) so users can discover tab, navigation, scrolling, and composer shortcuts without leaving the terminal.\n\n\
         ## Motivation\n\n\
         The bottom footer intentionally stays concise (1 row of high-frequency keys). Secondary shortcuts — such as `Shift+PageUp`/`Shift+PageDown` for scrolling `#general`'s Pinned column, `Alt+Enter` / `Ctrl+J` newline fallbacks, `Space` to fold integration branches, and `1`/`2`/`3` direct tab jumps — are easy to forget without an in-app reference.\n\n\
         ## Requirements\n\n\
         1. **Trigger & dismissal:**\n\
            - Pressing `?` whenever a text composer is **not** actively capturing input toggles `App::help_open`.\n\
            - Pressing `?` or `Esc` dismisses the overlay and restores the exact prior focus (including `tabs_focused` if opened from the tab bar).\n\
            - Pressing `Ctrl-C` still quits cleanly while the overlay is open; all other keys are absorbed so they cannot accidentally mutate selection underneath.\n\
         2. **Context-aware layout (`src/tui/ui.rs`):**\n\
            - Render a centered `Clear` + bordered `Keybindings` modal sized to fit the terminal (gracefully scrollable with `↑`/`↓`/`j`/`k` on short terminals like `80x24`).\n\
            - Group bindings into crisp two-column sections:\n\
              - **Navigation & Tabs:** `Esc` (focus tabs), `←`/`→` (switch tab), `1`/`2`/`3` (jump tab), `Tab` (switch pane), `q` / `Ctrl-C` (quit)\n\
              - **Active Tab Controls:** tailored to `Dashboard` (Gantt `[`/`]`/`←`/`→`, `Space` fold, `Enter` open build channel), `Channels` (`i` focus channel input, `v` Verify Receipt, `r` raw/parsed agent stream), or `Tickets` (`↑`/`↓` select, `Tab` scroll body, `g` top)\n\
              - **Channel Composer:** `Enter` send, `Shift+Enter` / `Alt+Enter` / `Ctrl+J` newline, `Ctrl+V` paste image, `Ctrl+U` clear, `PgUp`/`PgDn` scroll messages, `Shift+PgUp`/`PgDn` scroll Pinned\n\
         3. **Single source of truth:**\n\
            - Keep keybinding rows in a static table next to the TUI input handlers so docs and UI stay aligned.\n\
            - Update `docs/design/interface.md` §2 to document the `?` overlay.\n\n\
         ## Acceptance Criteria\n\n\
         - [ ] `?` opens the overlay from `Dashboard` (`Builds`), `Channels` (sidebar / `@agent`), `Tickets`, and top-level `Tabs` focus, and types literal `?` inside channel composers.\n\
         - [ ] `Esc` and `?` close the overlay without leaking focus changes.\n\
         - [ ] Renders cleanly with zero overflow or panic at `120x40`, `80x24`, and `40x12`.\n\
         - [ ] Unit tests in `src/tui/app.rs` and `src/tui/ui.rs` cover open/close, key absorption, and narrow-terminal rendering.\n\
         - [ ] `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test` pass.",
        "ready",
        Some("main-v2"),
        CreateTicketOptions {
            labels: vec!["tui".to_string(), "enhancement".to_string()],
            priority: Some("normal".to_string()),
            blocked_by: vec![t102.id.clone()],
            ..CreateTicketOptions::default()
        },
    )?;
    let _t_triage_1 = svc.ticket_create_with_options(
        "Investigate slow SQLite WAL checkpoint on large diffs",
        "## Symptom\n\n\
         Observed occasional `SQLITE_BUSY` latency spikes (`140ms–220ms`) during heavy parallel runs when **8+ builds** finish specialist turns and record verify receipts within the same second.\n\n\
         ## Reproduction Notes\n\n\
         1. Run `ab up` with `max_concurrent_turns = 8` on a repo with large test logs (~2–4 MiB per receipt).\n\
         2. Keep `ab ui` open and actively scrolling build channels.\n\
         3. Watch `supervisor.log` for `board write retry` / slow `wal_checkpoint` warnings.\n\n\
         ## Diagnostic Queries\n\n\
         ```sql\n\
         PRAGMA wal_checkpoint(PASSIVE);\n\
         PRAGMA journal_size_limit;\n\
         SELECT COUNT(*) FROM wakes WHERE status != 'done';\n\
         ```\n\n\
         ## Open Questions for Grooming\n\n\
         - Should `Board::change_snapshot` use `BEGIN DEFERRED` or a dedicated read-only SQLite URI (`?mode=ro`) to avoid contending with `BEGIN IMMEDIATE` writers?\n\
         - Are we indexing `(status, target)` on `wakes` efficiently as `wakes` grows past 10k historical `'done'` rows?\n\
         - Should we set a `journal_size_limit` (e.g. `16 MiB`) alongside `T-6`'s passive checkpoint sweep?\n\n\
         ## Next Steps\n\n\
         - Profile with `sqlite3_profile` / instrumented timing around `Board::open` and `change_snapshot`.\n\
         - Confirm whether a partial index `WHERE status != 'done'` eliminates the full-table scan in `change_snapshot`.",
        "triage",
        Some("main-v2"),
        CreateTicketOptions {
            labels: vec!["board".to_string(), "perf".to_string()],
            priority: Some("high".to_string()),
            ..CreateTicketOptions::default()
        },
    )?;
    let _t_triage_2 = svc.ticket_create_with_options(
        "Support custom status themes in autobuild.toml",
        "## Proposal\n\n\
         Allow users on light terminals, solarized palettes, or high-contrast accessibility setups to customize the TUI's accent, status, and Gantt phase colors under `[ui.theme]` in `autobuild.toml`.\n\n\
         ## Proposed Config Shape\n\n\
         ```toml\n\
         [ui.theme]\n\
         preset = \"default\"   # \"default\" | \"light\" | \"high-contrast\"\n\
         accent = \"cyan\"\n\
         blocked = \"#e06c75\"\n\
         ```\n\n\
         ## Constraints\n\n\
         - Must remain **zero-config** by default and preserve automatic terminal ANSI palette adaptation.\n\
         - Must strictly honor `NO_COLOR` (non-empty disables all color styling and OSC color probes).\n\
         - Invalid color names or hex strings should emit clear `Config::validate` errors with valid examples.\n\n\
         ## Open Questions\n\n\
         - Do we want theme overrides to live in repo-level `autobuild.toml`, user-global `~/.config/autobuild/config.toml`, or both (user-global wins for personal terminal preferences)?\n\
         - Should Gantt phase card dark tints derive automatically from the terminal background probed via OSC 11?",
        "triage",
        Some("main-v2"),
        CreateTicketOptions {
            labels: vec!["tui".to_string(), "config".to_string()],
            priority: Some("low".to_string()),
            ..CreateTicketOptions::default()
        },
    )?;
    let intake_msg = board.post_message(
        "intake",
        None,
        "director",
        &format!(
            "Queued groomed ticket [{id}](ticket:{id}): **{}** (target `main-v2`). Ready to dispatch when capacity frees up.",
            t105.title,
            id = t105.id
        ),
        &[Attachment {
            kind: "ticket".to_string(),
            reference: t105.id.clone(),
        }],
    )?;

    // --- 8. Zero-turn build queued for its first specialist (T-56 Gantt fallback card) ---
    populate_zero_turn_queued_build(board, now, svc, &wt_root)?;

    // --- 9. Internal ticket links (`[label](ticket:<id>)`) across every surface ---
    // Created last so the ids of the tickets above stay stable.
    populate_ticket_links(board, svc, now, &t_integ, &t100, &t102, &t103, &t104, &t105)?;

    // Calibrate `user` read cursors so `#general` and `#intake` are caught up while
    // `#escalations` (with @user mention), `#merges` (ready build), `#t-102-…` (live coding),
    // `#t-101-…` (1 unread), and `#t-103-…` (1 unread) surface realistic unread & attention badges.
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

    populate_custom_reactive_role(repo_root, board, now)?;
    populate_dm_director(board)?;
    populate_channel_activity(board, now)?;

    // Every channel starts with its inline reply indicator quiet (must run after all seed posts).
    complete_unanswered_reply_wakes(board)?;

    // Pin every Board/Service-stamped (real-time) timestamp so nothing is later than `now`.
    normalize_generated_timestamps(board, now)?;

    Ok(SimulatorTarget {
        transcript_path: active_transcript_path,
        channel_id: ch_code,
    })
}

/// Adds a `done` ticket (outside the Tickets sidebar) and clickable `ticket:` links to the
/// `#general` Briefing and chat, and to ticket bodies, using the real generated ids.
#[allow(clippy::too_many_arguments)]
fn populate_ticket_links(
    board: &mut Board,
    svc: &Service,
    now: DateTime<Utc>,
    t_integ: &Ticket,
    t100: &Ticket,
    t102: &Ticket,
    t103: &Ticket,
    t104: &Ticket,
    t105: &Ticket,
) -> Result<()> {
    let link = |t: &Ticket| format!("[{0}](ticket:{0})", t.id);
    let t_done = svc.ticket_create_with_options(
        "Durable webhook delivery log",
        &format!(
            "Persist every outbound webhook delivery attempt so retries can be audited.\n\n\
             ## Follow-ups\n\n\
             - Backoff and dead-lettering: {}\n\
             - Integration milestone: {}",
            link(t103),
            link(t_integ)
        ),
        "done",
        Some("main-v2"),
        CreateTicketOptions {
            labels: vec!["webhooks".to_string()],
            ..CreateTicketOptions::default()
        },
    )?;
    svc.ticket_update(
        &t105.id,
        None,
        Some(&format!(
            "{}\n\n## Related\n\n- Blocked by the streaming tailer: [{}: {}](ticket:{})\n- Related: webhook delivery logging shipped in {} (`done`, so it opens pinned outside the sidebar).",
            t105.body, t102.id, t102.title, t102.id,
            link(&t_done)
        )),
        None,
        None,
    )?;

    // A Briefing FYI and a RECENTLY SHIPPED bullet stamped with `time:` links, rendered in the
    // Board's display zone.
    let held = now - ChronoDuration::minutes(47);
    let shipped = now - ChronoDuration::hours(3);
    board.set_pinned_summary(
        "general",
        &format!(
            "NEEDS YOUR INPUT · {t103_link}\n\
             1. **t-103-webhook-retry-backoff** — Should dead-lettered webhook payloads expire after **7d** or **30d**? (from @lead:t-103-webhook-retry-backoff)\n\
             2. **Merge window for {t104_link}** — `PASSIVE` WAL checkpoint (30s / 1000 pages) passed verify, review & acceptance. Ready to land on `main-v2` on your go-ahead.\n\
             3. **Runner override check** — `T-4` is currently pinned to `codex` for code review and `gemini-2.5-pro` for coding; keep for remaining children of {integ_link}?\n\
             \n\
             FYI\n\
             - [{t100_id}: {t100_title}](ticket:{t100_id}) landed cleanly on integration branch {integ_link} (1/3).\n\
             - {t102_link} is actively coding incremental byte-offset tailing (`ab/t-102-streaming-log-tailer`).\n\
             - {t104_link} passed `ab verify`, code review & acceptance; waiting on merge window.\n\
             - [{held_label}](time:{held_at}) Held t-104 merge until the integration restack finished.\n\
             - Delivery logging already shipped in {done_link}. Link syntax stays literal in code, e.g. `[T-1](ticket:T-1)`:\n\
             \n\
             ```markdown\n\
             [T-1](ticket:T-1)\n\
             ```\n\
             - All **8/8** worker slots are currently saturated; triage backlog has 2 items waiting for grooming.\n\
             - Median `ab verify` duration across the last 4 runs is `14.2s` with zero flaky failures.\n\
             \n\
             RECENTLY SHIPPED\n\
             - [{shipped_label}](time:{shipped_at}) [{done_id}: {done_title}](ticket:{done_id}) — every outbound webhook delivery attempt is now persisted for retry audits.",
            t103_link = link(t103),
            t100_id = t100.id,
            t100_title = t100.title,
            integ_link = link(t_integ),
            t102_link = link(t102),
            t104_link = link(t104),
            held_label = held.format("%m-%d %H:%MZ"),
            held_at = held.format("%Y-%m-%dT%H:%MZ"),
            done_link = link(&t_done),
            shipped_label = shipped.format("%m-%d %H:%MZ"),
            shipped_at = shipped.format("%Y-%m-%dT%H:%MZ"),
            done_id = t_done.id,
            done_title = t_done.title,
        ),
    )?;
    board.post_message(
        "general",
        None,
        "director",
        &format!(
            "For context: {} is the paused build, and its delivery log groundwork already landed in [{}: {}](ticket:{}).",
            link(t103),
            t_done.id,
            t_done.title,
            t_done.id
        ),
        &[],
    )?;
    Ok(())
}

/// A message-bearing wake that targets its channel's reply-indicator responder.
struct ReplyWake {
    id: i64,
    responder: String,
    channel_id: String,
    message_id: i64,
}

/// Wakes with `status` (and `id > min_wake_id`) that the channel reply indicator tracks:
/// message-bearing wakes whose target is the channel's responder (see
/// [`reply_responder_for_channel`]).
fn responder_message_wakes(
    board: &Board,
    status: &str,
    min_wake_id: i64,
) -> Result<Vec<ReplyWake>> {
    let mut stmt = board.conn().prepare(
        "SELECT id, target, channel_id, message_id FROM wakes
         WHERE status = ?1 AND id > ?2 AND channel_id IS NOT NULL AND message_id IS NOT NULL
         ORDER BY id ASC",
    )?;
    let rows = stmt.query_map(params![status, min_wake_id], |r| {
        Ok(ReplyWake {
            id: r.get(0)?,
            responder: r.get(1)?,
            channel_id: r.get(2)?,
            message_id: r.get(3)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        let wake = row?;
        let peer = board.get_channel(&wake.channel_id)?.and_then(|c| c.peer);
        let lead_slug = board.build_for_channel(&wake.channel_id)?.map(|b| b.slug);
        if reply_responder_for_channel(
            Some(&crate::tui::data::ReplyResponder::legacy()),
            &wake.channel_id,
            peer.as_deref(),
            lead_slug.as_deref(),
            &Default::default(),
        )
        .is_some_and(|r| r.actor == wake.responder)
        {
            out.push(wake);
        }
    }
    Ok(out)
}

/// Completes the seeded wakes that would otherwise show `○ waiting for …` on startup (message
/// strictly newer than the responder's latest post in that channel), and the already answered
/// non-Lead ones, which would otherwise read `QUEUED` on the Agents pane (`#intake`'s ready
/// notices, the `@director` chat). Answered `lead:<slug>` wakes stay pending: they drive the
/// build's QUEUED badge.
fn complete_unanswered_reply_wakes(board: &mut Board) -> Result<()> {
    let mut ids = Vec::new();
    for status in ["pending", "running"] {
        for wake in responder_message_wakes(board, status, 0)? {
            let latest =
                board.latest_message_id_by_author_since(&wake.channel_id, &wake.responder, 0)?;
            let unanswered = latest.is_none_or(|l| wake.message_id > l);
            let answered_agent_wake = status == "pending" && !wake.responder.starts_with("lead:");
            if unanswered || answered_agent_wake {
                ids.push(wake.id);
            }
        }
    }
    board.complete_wakes(&ids)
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
    let ch_id = build_channel_of(board, slug)?;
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
    crate::board::evidence::normalize_fixture_dates(&tx, || pin_dates(&tx, now))?;
    tx.commit()?;
    Ok(())
}
fn pin_dates(tx: &rusqlite::Transaction<'_>, now: DateTime<Utc>) -> Result<()> {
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
    Ok(())
}

fn quote_sql_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

/// The channel id of the build `slug` (ADR 028: read from the stored link).
fn build_channel_of(board: &Board, slug: &str) -> Result<String> {
    let build = board
        .get_build_by_slug(slug)?
        .with_context(|| format!("fixture build `{slug}` missing"))?;
    board.build_channel(&build)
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

/// The in-flight transcript of an extra running build, in its runner's own wire format.
fn extra_live_transcript_lines(idx: usize, spec: &ExtraRunningSpec<'_>) -> Vec<String> {
    let note = spec.active_note;
    let model = spec.active_model;
    match spec.active_runner {
        // A `claude` `stream-json` turn still in flight (no `result` frame yet): thinking,
        // text, and `Read` / `Bash` / `Edit` calls answered by `tool_result`s keyed only by
        // `tool_use_id`, so the TUI recovers their names from the calls.
        "claude" => vec![
            format!(
                r#"{{"type":"system","subtype":"init","session_id":"sess_ex_{idx}","model":"{model}","tools":["Read","Bash","Edit"]}}"#
            ),
            format!(
                r#"{{"type":"assistant","message":{{"id":"msg_1","content":[{{"type":"thinking","thinking":"{note}. Leases live in the Board, so the sweep must skip any worktree with a live lease."}}],"usage":{{"input_tokens":9100,"output_tokens":240,"cache_read_input_tokens":6100}}}}}}"#
            ),
            r#"{"type":"assistant","message":{"id":"msg_2","content":[{"type":"text","text":"Reading the current worktree helpers first."}]}}"#.to_string(),
            r#"{"type":"assistant","message":{"id":"msg_3","content":[{"type":"tool_use","id":"toolu_1","name":"Read","input":{"file_path":"src/worktree.rs","offset":120,"limit":40}}]}}"#.to_string(),
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"120  pub fn prune_worktrees(repo: &Path) -> Result<()> {\n121      let out = git(repo, &[\"worktree\", \"prune\"])?;\n122      Ok(())\n123  }"}]}}"#.to_string(),
            r#"{"type":"assistant","message":{"id":"msg_4","content":[{"type":"tool_use","id":"toolu_2","name":"Bash","input":{"command":"cargo test worktree::sweep","description":"Run sweep tests"}}]}}"#.to_string(),
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_2","is_error":true,"content":"error[E0425]: cannot find function `active_leases` in this scope\n  --> src/worktree.rs:131:18\n   |\n131 |     let leased = active_leases(board)?;\n   |                  ^^^^^^^^^^^^^ not found in this scope\n\nerror: could not compile `autobuild` (lib) due to 1 previous error"}]}}"#.to_string(),
            r#"{"type":"assistant","message":{"id":"msg_5","content":[{"type":"tool_use","id":"toolu_3","name":"Edit","input":{"file_path":"src/worktree.rs","old_string":"    let leased = active_leases(board)?;","new_string":"    let leased: HashSet<PathBuf> = board\n        .list_active_leases()?\n        .into_iter()\n        .map(|l| l.worktree)\n        .collect();"}}]}}"#.to_string(),
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_3","content":"The file src/worktree.rs has been updated."}]}}"#.to_string(),
            r#"{"type":"assistant","message":{"id":"msg_6","content":[{"type":"text","text":"Fixed the missing helper; the sweep now skips leased worktrees. Re-running the sweep tests next."}],"usage":{"input_tokens":12400,"output_tokens":610,"cache_read_input_tokens":9800}}}"#.to_string(),
        ],
        // A `codex --json` turn: reasoning, a finished command, then the agent's message.
        "codex" => vec![
            format!(r#"{{"type":"thread.started","thread_id":"thr_ex_{idx}"}}"#),
            r#"{"type":"turn.started"}"#.to_string(),
            format!(
                r#"{{"type":"item.completed","item":{{"id":"item_0","type":"reasoning","text":"{note}"}}}}"#
            ),
            r#"{"type":"item.started","item":{"id":"item_1","type":"command_execution","command":"bash -lc 'cargo test --lib'","status":"in_progress"}}"#.to_string(),
            r#"{"type":"item.completed","item":{"id":"item_1","type":"command_execution","command":"bash -lc 'cargo test --lib'","aggregated_output":"test result: ok. 214 passed; 0 failed","exit_code":0,"status":"completed"}}"#.to_string(),
            format!(
                r#"{{"type":"item.completed","item":{{"id":"item_2","type":"agent_message","text":"In progress: {note}..."}}}}"#
            ),
        ],
        _ => vec![
            format!(
                r#"{{"event":"init","conversation_id":"conv_ex_{idx}","init":{{"model":"{model}"}}}}"#
            ),
            format!(
                r#"{{"event":"step_update","step_update":{{"step_index":1,"step_type":"thinking","state":"DONE","text":"{note}"}}}}"#
            ),
            format!(
                r#"{{"event":"step_update","step_update":{{"step_index":2,"step_type":"agent_response","state":"ACTIVE","text_delta":"In progress: {note}..."}}}}"#
            ),
        ],
    }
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
            active_runner: "claude",
            active_model: "claude-opus-5-5",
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

        let ch_id = build_channel_of(board, spec.slug)?;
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
        let lines = extra_live_transcript_lines(idx, spec);
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        write_v2_transcript(
            now,
            &art_dir.join(&active_rel),
            &active_tid,
            &format!("{}:{}", spec.active_role, spec.slug),
            spec.active_runner,
            spec.active_model,
            &lines,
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
    let dir_turn_id = DIRECTOR_LIVE_TURN_ID;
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

/// `[channels.user-feedback]` answered by the reactive custom role `feedback` (ADR 024).
const CUSTOM_ROLE_FIXTURE_TOML: &str = r#"
[channels.user-feedback]
description = "Product feedback from users"
responder = "feedback"

[roles.feedback]
kind = "reactive"
description = "Triages user feedback into tickets"
prompt = "Triage incoming feedback in #user-feedback into tickets."
runner = "agy"
"#;

/// Seeded, never-finished `feedback` turn streaming live as `@feedback`.
const FEEDBACK_LIVE_TURN_ID: &str = "trn_fix_feedback_live";

/// A short `#user-feedback` exchange already answered by `feedback`, plus its live turn (started
/// after every other seeded turn so earlier turns keep their order).
fn populate_custom_reactive_role(
    repo_root: &Path,
    board: &mut Board,
    now: DateTime<Utc>,
) -> Result<()> {
    let config = crate::config::Config::load(repo_root)?;
    board.ensure_custom_channels(&config.channels)?;
    board.set_pinned_summary(
        "user-feedback",
        "Open themes: Gantt contrast on light terminals (1 report).",
    )?;
    board.post_message(
        "user-feedback",
        None,
        "user",
        "The Gantt bars are hard to read on a light terminal theme.",
        &[],
    )?;
    board.post_message(
        "user-feedback",
        None,
        "feedback",
        "Thanks! Grouped with the theming request and noted it in the pinned summary.",
        &[],
    )?;
    // A newer user report the live `feedback` turn has claimed, so `#user-feedback` shows
    // `● feedback is replying…` like the real Board (custom channels are outside the reply
    // simulator, which never settles this wake).
    let follow_up = board.post_message(
        "user-feedback",
        None,
        "user",
        "Same here, and the selected row is hard to spot too.",
        &[],
    )?;
    board.set_cursor("user", "user-feedback", follow_up.id)?;

    let rel = turn_transcript_rel_path(FEEDBACK_LIVE_TURN_ID);
    write_v2_transcript(
        now,
        &artifacts_dir(repo_root).join(&rel),
        FEEDBACK_LIVE_TURN_ID,
        "feedback",
        "agy",
        "gemini-2.5-pro",
        &[
            r#"{"event":"init","conversation_id":"conv_fix_feedback_live","init":{"model":"gemini-2.5-pro"}}"#,
            r#"{"event":"step_update","step_update":{"step_index":1,"step_type":"thinking","state":"ACTIVE","text":"Checking #user-feedback for themes to file as tickets..."}}"#,
        ],
        None,
    )?;
    board.start_turn_run(
        Some(FEEDBACK_LIVE_TURN_ID),
        "feedback",
        None,
        "agy",
        Some("gemini-2.5-pro"),
        Some(&rel),
    )?;
    let wake = board.enqueue_wake(
        "feedback",
        "user_message",
        Some("user-feedback"),
        Some(follow_up.id),
    )?;
    board.conn().execute(
        "UPDATE wakes SET status = 'running', claimed_by_turn_id = ?1 WHERE id = ?2",
        params![FEEDBACK_LIVE_TURN_ID, wake.id],
    )?;
    Ok(())
}

/// A short, already answered DM with the Director (ADR 025), so the showcase's `CHATS` section
/// has a row.
fn populate_dm_director(board: &mut Board) -> Result<()> {
    let id = board.ensure_dm_channel("director")?;
    board.post_message(
        &id,
        None,
        "user",
        "Quick one: is anything waiting on me besides t-103?",
        &[],
    )?;
    board.post_message(
        &id,
        None,
        "director",
        "Only the T-6 merge window. Everything else is moving on its own.",
        &[],
    )?;
    Ok(())
}

/// Finished non-build turns for the Agents pane's channel rows (ADR 029): `(channel, actor,
/// started ago s, ended ago s)`. `#escalations` is older than the default 15m window, so it shows
/// only once the window is zoomed out to 1h.
const CHANNEL_ACTIVITY_SEEDS: &[(&str, &str, i64, i64)] = &[
    ("intake", "director", 13 * 60 + 20, 11 * 60 + 40),
    ("user-feedback", "feedback", 11 * 60, 9 * 60 + 50),
    ("general", "director", 9 * 60 + 30, 8 * 60),
    ("dm-director", "director", 7 * 60 + 10, 6 * 60 + 20),
    ("merges", "director", 5 * 60 + 40, 4 * 60 + 10),
    ("general", "director", 2 * 60 + 50, 2 * 60),
    ("escalations", "director", 40 * 60, 38 * 60),
];

/// Seeds [`CHANNEL_ACTIVITY_SEEDS`]: each a finished turn that claimed a `done` wake in its
/// channel, as the runtime records it. Posts no messages, so message ids stay stable.
fn populate_channel_activity(board: &mut Board, now: DateTime<Utc>) -> Result<()> {
    for (i, (channel, actor, started_ago_s, ended_ago_s)) in
        CHANNEL_ACTIVITY_SEEDS.iter().enumerate()
    {
        let turn_id = format!("trn_fix_ch_{i}_{channel}");
        board.start_turn_run(
            Some(&turn_id),
            actor,
            None,
            "agy",
            Some("gemini-2.5-pro"),
            None,
        )?;
        board.conn().execute(
            "UPDATE turn_runs SET exit_code = 0, outcome = 'succeeded' WHERE id = ?1",
            params![turn_id],
        )?;
        set_turn_times(board, now, &turn_id, *started_ago_s, Some(*ended_ago_s))?;
        let wake = board.enqueue_wake(actor, "user_message", Some(channel), None)?;
        board.conn().execute(
            "UPDATE wakes SET status = 'done', claimed_by_turn_id = ?1, created_at = ?2,
                              processed_at = ?3
             WHERE id = ?4",
            params![
                turn_id,
                rfc3339_ago(now, *started_ago_s),
                rfc3339_ago(now, *ended_ago_s),
                wake.id
            ],
        )?;
    }
    Ok(())
}

/// Seeded, never-finished Director turn that claims simulated repo-channel replies.
const DIRECTOR_LIVE_TURN_ID: &str = "trn_fix_director_live";
/// Simulator ticks between claiming a reply wake and posting the fixture reply.
const SIM_REPLY_TICKS: usize = 2;

/// Active build turns eligible for the simulated phase rotation. Leads are excluded so a
/// simulated `lead:<slug>` reply turn is never ended (or turned into a coder) mid-reply.
fn phase_switch_candidates(active: Vec<TurnRun>) -> Vec<TurnRun> {
    active
        .into_iter()
        .filter(|t| t.build_id.is_some() && !t.actor.starts_with("lead:"))
        .collect()
}

/// A simulated responder reply in flight on one channel.
#[derive(Debug)]
struct InFlightReply {
    responder: String,
    wake_ids: Vec<i64>,
    /// Lead or reactive-role turn started for this reply (finished with it); `None` for the
    /// Director.
    sim_turn_id: Option<String>,
    /// The reply goes to a DM (answered as its peer).
    dm: bool,
    started_tick: usize,
}

/// Simulates each channel's responder answering messages posted during a fixture session:
/// pending (`○ waiting for …`) → running, claimed by an active responder turn
/// (`● … is replying…`) → fixture reply posted and wake completed.
///
/// Director answers `#general`/`#intake`/`#merges`/`#escalations` via the seeded live
/// Director turn; `lead:<slug>` answers its build channel via a short-lived lead turn. A DM is
/// answered by its peer (ADR 025): the Director via its live turn, a Lead or reactive role via
/// a short-lived turn of its own.
/// Only wakes created after construction are handled, so seeded state stays intact.
#[derive(Debug)]
struct ReplySimulator {
    min_wake_id: i64,
    in_flight: BTreeMap<String, InFlightReply>,
    lead_turn_seq: usize,
    /// Reply bodies queued per channel by a recording script, used before the generic ones.
    scripted: BTreeMap<String, VecDeque<String>>,
}

impl ReplySimulator {
    fn new(board: &Board) -> Result<Self> {
        let min_wake_id =
            board
                .conn()
                .query_row("SELECT COALESCE(MAX(id), 0) FROM wakes", [], |r| r.get(0))?;
        Ok(Self {
            min_wake_id,
            in_flight: BTreeMap::new(),
            lead_turn_seq: 0,
            scripted: BTreeMap::new(),
        })
    }

    fn step(&mut self, board: &mut Board, tick: usize) -> Result<()> {
        // 1. Post replies that are due.
        let due: Vec<String> = self
            .in_flight
            .iter()
            .filter(|(_, r)| tick >= r.started_tick + SIM_REPLY_TICKS)
            .map(|(ch, _)| ch.clone())
            .collect();
        for channel in due {
            let scripted = self
                .scripted
                .get_mut(&channel)
                .and_then(VecDeque::pop_front);
            let reply = &self.in_flight[&channel];
            let body = scripted.as_deref().unwrap_or(if reply.dm {
                "Got it — replying here in our DM *(fixture reply)*."
            } else if reply.responder == "director" {
                "Got it — noted and routing that now *(fixture reply)*."
            } else {
                "Ack — folding that into the build plan *(fixture reply)*."
            });
            // Director posts in repo channels, a lead's posts in its own build channel and a
            // peer's posts in its DM wake no one, so the reply does not re-trigger the simulator.
            board.post_message(&channel, None, &reply.responder, body, &[])?;
            board.complete_wakes(&reply.wake_ids)?;
            if let Some(tid) = reply.sim_turn_id.as_deref() {
                board.finish_turn_run(tid, Some(0), 30_000, None, None)?;
            }
            self.in_flight.remove(&channel);
        }

        // 2. Claim new message wakes, one in-flight reply per channel.
        let mut groups: BTreeMap<String, (String, Vec<i64>, i64)> = BTreeMap::new();
        for wake in responder_message_wakes(board, "pending", self.min_wake_id)? {
            let entry = groups
                .entry(wake.channel_id)
                .or_insert_with(|| (wake.responder, Vec::new(), wake.message_id));
            entry.1.push(wake.id);
            entry.2 = entry.2.max(wake.message_id);
        }
        for (channel, (responder, wake_ids, max_msg_id)) in groups {
            if self.in_flight.contains_key(&channel) {
                continue;
            }
            let latest = board.latest_message_id_by_author_since(&channel, &responder, 0)?;
            if latest.is_some_and(|l| l >= max_msg_id) {
                // Already answered (follow-up race): settle without a second reply.
                board.complete_wakes(&wake_ids)?;
                continue;
            }
            let dm = board.get_channel(&channel)?.is_some_and(|c| c.kind == "dm");
            let (claim_turn_id, sim_turn_id) = if responder == "director" {
                (DIRECTOR_LIVE_TURN_ID.to_string(), None)
            } else if !responder.starts_with("lead:") {
                // A reactive role or chat agent answering its DM: a short-lived repo-level
                // turn, on the chat agent's own runner and model (ADR 027).
                let tid = format!("trn_fix_role_reply_{}", self.lead_turn_seq);
                self.lead_turn_seq += 1;
                let (runner, model) = match board.chat_agent(&responder)? {
                    Some(a) => (a.runner, a.model),
                    None => ("agy".to_string(), Some("gemini-2.5-pro".to_string())),
                };
                board.start_turn_run(
                    Some(&tid),
                    &responder,
                    None,
                    &runner,
                    model.as_deref(),
                    None,
                )?;
                (tid.clone(), Some(tid))
            } else {
                let slug = responder.strip_prefix("lead:").unwrap_or_default();
                let Some(build) = board.get_build_by_slug(slug)? else {
                    continue;
                };
                let tid = format!("trn_fix_lead_reply_{}", self.lead_turn_seq);
                self.lead_turn_seq += 1;
                board.start_turn_run(
                    Some(&tid),
                    &responder,
                    Some(&build.id),
                    "agy",
                    Some("gemini-2.5-pro"),
                    None,
                )?;
                (tid.clone(), Some(tid))
            };
            let placeholders = vec!["?"; wake_ids.len()].join(", ");
            let sql = format!(
                "UPDATE wakes SET status = 'running', claimed_by_turn_id = ?
                 WHERE status = 'pending' AND id IN ({placeholders})"
            );
            let mut values: Vec<rusqlite::types::Value> = vec![claim_turn_id.into()];
            values.extend(wake_ids.iter().map(|&id| id.into()));
            board
                .conn()
                .execute(&sql, rusqlite::params_from_iter(values))?;
            self.in_flight.insert(
                channel,
                InFlightReply {
                    responder,
                    wake_ids,
                    sim_turn_id,
                    dm,
                    started_tick: tick,
                },
            );
        }
        Ok(())
    }
}

/// The fixture's live activity, one tick at a time: transcript lines for the streaming coder,
/// a phase change every five ticks, a progress message every four, and each channel's
/// responder answering messages posted during the session (see [`ReplySimulator`]).
///
/// The interactive session steps it on a background thread every [`DEFAULT_SIM_INTERVAL`];
/// a recording steps it synchronously between frames ([`FixtureWorkspace::simulator`]).
pub struct FixtureSimulator {
    db_path: PathBuf,
    transcript_path: PathBuf,
    channel_id: String,
    tick: usize,
    step_index: i64,
    posted_msgs: usize,
    phase_switches: usize,
    reply_sim: Option<ReplySimulator>,
}

impl FixtureSimulator {
    fn new(db_path: PathBuf, target: &SimulatorTarget) -> Self {
        let reply_sim = Board::open(&db_path)
            .and_then(|board| ReplySimulator::new(&board))
            .ok();
        Self {
            db_path,
            transcript_path: target.transcript_path.clone(),
            channel_id: target.channel_id.clone(),
            tick: 0,
            step_index: 10,
            posted_msgs: 0,
            phase_switches: 0,
            reply_sim,
        }
    }

    /// Queues `body` as the next simulated reply on `channel_id`, in place of the generic
    /// fixture acknowledgement.
    pub fn script_reply(&mut self, channel_id: &str, body: &str) {
        if let Some(sim) = self.reply_sim.as_mut() {
            sim.scripted
                .entry(channel_id.to_string())
                .or_default()
                .push_back(body.to_string());
        }
    }

    /// Advances the simulation by one tick. Failures are ignored: the fixture is best-effort.
    pub fn step(&mut self) {
        self.tick = self.tick.saturating_add(1);
        // The completion on tick 3 belongs to the tool started on tick 2.
        if self.tick % 4 != 3 {
            self.step_index = self.step_index.saturating_add(1);
        }
        let tick = self.tick;
        let step_index = self.step_index;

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
        if let Ok(mut file) = OpenOptions::new().append(true).open(&self.transcript_path) {
            let record = format!("{STDOUT_LINE_PREFIX}{json_line}\n");
            let _ = file.write_all(record.as_bytes());
            let _ = file.flush();
        }

        // Periodically transition one active build to the next phase so live
        // Gantt phase transitions are easy to observe in the fixture UI.
        if tick >= 3
            && (tick - 3).is_multiple_of(5)
            && let Ok(mut board) = Board::open(&self.db_path)
            && let Ok(active) = board.list_active_turn_runs()
        {
            let build_runs = phase_switch_candidates(active);
            if !build_runs.is_empty() {
                let chosen = &build_runs[self.phase_switches % build_runs.len()];
                self.phase_switches = self.phase_switches.saturating_add(1);
                let phase_switches = self.phase_switches;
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
                    let _ =
                        board.update_build_fields(slug, None, Some(next_stage), None, None, None);
                }
            }
        }

        if tick.is_multiple_of(4) && self.posted_msgs < MAX_SIM_MESSAGES {
            self.posted_msgs += 1;
            let posted_msgs = self.posted_msgs;
            if let Ok(mut board) = Board::open(&self.db_path) {
                let _ = board.post_message_with_options(
                    &self.channel_id,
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

        // Simulate each channel's responder answering messages posted interactively.
        if let Some(sim) = self.reply_sim.as_mut()
            && let Ok(mut board) = Board::open(&self.db_path)
        {
            let _ = sim.step(&mut board, tick);
        }
    }
}

fn spawn_simulator(
    db_path: PathBuf,
    target: &SimulatorTarget,
    stop: Arc<(Mutex<bool>, Condvar)>,
    interval: Duration,
) -> Result<JoinHandle<()>> {
    let mut sim = FixtureSimulator::new(db_path, target);
    thread::Builder::new()
        .name("ab-fixture-sim".to_string())
        .spawn(move || {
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
                sim.step();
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

    /// ADR 029: the showcase seeds finished channel turns that claimed `done` wakes in their
    /// channels, so the Agents pane has channel rows; no non-Lead wake is left pending.
    #[test]
    fn showcase_seeds_claimed_channel_activity() {
        let fixture =
            FixtureWorkspace::create_at(FixtureScenario::Showcase, false, fixture_fixed_now())
                .unwrap();
        let board = Board::open(&board_db_path(fixture.repo_root())).unwrap();
        for (i, (channel, actor, started_ago_s, ended_ago_s)) in
            CHANNEL_ACTIVITY_SEEDS.iter().enumerate()
        {
            let turn_id = format!("trn_fix_ch_{i}_{channel}");
            let turn = board.get_turn_run(&turn_id).unwrap().unwrap();
            assert_eq!(turn.actor, *actor);
            assert_eq!(turn.build_id, None);
            assert_eq!(
                turn.started_at,
                rfc3339_ago(fixture_fixed_now(), *started_ago_s)
            );
            assert_eq!(
                turn.ended_at.as_deref(),
                Some(rfc3339_ago(fixture_fixed_now(), *ended_ago_s).as_str())
            );
            let (status, wake_channel): (String, String) = board
                .conn()
                .query_row(
                    "SELECT status, channel_id FROM wakes WHERE claimed_by_turn_id = ?1",
                    params![turn_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!((status.as_str(), wake_channel.as_str()), ("done", *channel));
        }
        let since = rfc3339_ago(fixture_fixed_now(), 3600);
        let turns = board.list_channel_turns(&since, 500).unwrap();
        let claimed: Vec<_> = turns
            .iter()
            .filter(|t| t.turn.id.starts_with("trn_fix_ch_"))
            .map(|t| t.claimed_channels.clone())
            .collect();
        assert_eq!(claimed.len(), CHANNEL_ACTIVITY_SEEDS.len());
        assert!(
            board.list_queued_channels().unwrap().is_empty(),
            "answered non-Lead wakes are settled, so no channel starts QUEUED"
        );
        let lead_pending = board
            .list_pending_wakes(None)
            .unwrap()
            .into_iter()
            .all(|w| w.target.starts_with("lead:"));
        assert!(
            lead_pending,
            "only Lead wakes stay pending (build QUEUED badges)"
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

        // Clickable internal ticket links seeded across surfaces, with a `done` link target.
        let done = board.list_tickets(Some("done")).unwrap();
        let done = done
            .iter()
            .find(|t| t.title == "Durable webhook delivery log")
            .expect("done link target");
        let done_link = format!("[{0}](ticket:{0})", done.id);
        let briefing = board
            .get_channel("general")
            .unwrap()
            .unwrap()
            .pinned_summary
            .unwrap();
        assert!(briefing.starts_with("NEEDS YOUR INPUT · [T-"), "{briefing}");
        assert!(
            briefing.contains(&done_link) && briefing.contains("```"),
            "{briefing}"
        );
        assert!(briefing.contains("](time:"), "{briefing}");
        assert!(briefing.contains("\n\nRECENTLY SHIPPED\n- ["), "{briefing}");
        let ready = &ready_tickets[0];
        assert!(ready.body.contains(&done_link), "{}", ready.body);
        assert!(
            ready
                .body
                .contains(&format!("](ticket:{})", ready.blocked_by[0]))
        );
        let has_link = |channel: &str| {
            board
                .read_messages(Some(channel), None, None, 500)
                .unwrap()
                .iter()
                .any(|m| m.body.contains("](ticket:T-"))
        };
        for channel in ["general", "intake", "t-103-webhook-retry-backoff"] {
            assert!(has_link(channel), "{channel} has no ticket link");
        }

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
        // Fixture logs follow the runtime.md contract: verify/<receipt_id>.log.
        assert_eq!(receipt.log_path, format!("verify/{receipt_id}.log"));

        // Active in-flight turn runs exist (8/8 build slots + active director + `feedback`
        // reactive custom role) with valid v2 transcripts.
        let active_runs = board.list_active_turn_runs().unwrap();
        assert_eq!(active_runs.len(), 10);
        assert!(
            active_runs
                .iter()
                .any(|t| t.actor == "feedback" && t.build_id.is_none())
        );
        // The live `feedback` turn holds the claimed `#user-feedback` wake (reply indicator).
        let feedback_wakes = board.list_active_wakes("feedback").unwrap();
        assert!(
            feedback_wakes.iter().any(|w| w.status == "running"
                && w.channel_id.as_deref() == Some("user-feedback")
                && w.claimed_by_turn_id.as_deref() == Some(FEEDBACK_LIVE_TURN_ID)),
            "{feedback_wakes:?}"
        );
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
        // The agy coder streams chunked `text_delta` and `thinking_delta` frames.
        assert!(
            events
                .iter()
                .any(|e| matches!(e, TurnStreamEvent::Text { delta: true, .. }))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, TurnStreamEvent::Thinking { delta: true, .. }))
        );
        assert!(events.iter().any(|e| matches!(
            e,
            TurnStreamEvent::ToolCall { name, .. } if name == "replace_file_content"
        )));

        // The t-109 coder is a `claude` `stream-json` turn whose `tool_result`s carry only
        // their `tool_use_id`.
        let claude = active_runs
            .iter()
            .find(|t| t.actor == "coder:t-109-worktree-gc-sweep")
            .unwrap();
        assert_eq!(
            (claude.runner.as_str(), claude.model.as_deref()),
            ("claude", Some("claude-opus-5-5"))
        );
        let claude_full =
            artifacts_dir(fixture.repo_root()).join(claude.transcript_path.as_deref().unwrap());
        let (claude_events, _) =
            read_transcript_events_from_offset(&claude_full, &claude.runner, 0).unwrap();
        assert!(claude_events.iter().any(|e| matches!(
            e,
            TurnStreamEvent::ToolResult { name: None, call_id: Some(id), .. } if id == "toolu_1"
        )));
        assert!(
            !claude_events
                .iter()
                .any(|e| matches!(e, TurnStreamEvent::Raw { .. })),
            "{claude_events:?}"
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
        // Agent streams (no longer reachable by keys, ADR 029) are covered at the same fixed
        // clock by `tui::tests::showcase_agent_streams_render_parsed_at_the_fixed_clock`.
    }

    /// The fixture pins its display zone to UTC; changing the stored zone re-renders every
    /// absolute HH:MM in that zone (interface.md §2).
    #[test]
    fn showcase_frame_follows_the_stored_display_timezone() {
        let fixed = fixture_fixed_now();
        let ws = FixtureWorkspace::create_at(FixtureScenario::Showcase, false, fixed).unwrap();
        let render = || {
            crate::tui::render_frame_to_string_at(
                ws.repo_root(),
                160,
                // Tall enough for the whole `#general` Pinned briefing below the Agents pane.
                80,
                &[],
                Some("showcase"),
                Some(fixed),
            )
            .unwrap()
        };
        let utc = render();
        assert!(utc.contains("Pinned · 12:00"), "{utc}");
        assert!(utc.contains("12:00 director"), "{utc}");
        assert!(utc.contains("01-15 11:13 Held t-104 merge"), "{utc}");
        assert!(!utc.contains("(time:"), "{utc}");

        let mut board = Board::open(&board_db_path(ws.repo_root())).unwrap();
        let tz = board.display_timezone().unwrap();
        assert_eq!(tz.tz, chrono_tz::Tz::UTC);
        assert_eq!(tz.set_by.as_deref(), Some("fixture"));
        board
            .set_setting(
                crate::timezone::DISPLAY_TIMEZONE_KEY,
                "Asia/Kolkata",
                "user",
            )
            .unwrap();
        let ist = render();
        assert!(ist.contains("Pinned · 17:30"), "{ist}");
        assert!(ist.contains("17:30 director"), "{ist}");
        assert!(!ist.contains("12:00 director"), "{ist}");
        assert!(ist.contains("01-15 16:43 Held t-104 merge"), "{ist}");
        assert!(!ist.contains("01-15 11:13 Held"), "{ist}");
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

    mod reply_sim {
        use super::*;
        use crate::tui::data::{ChannelReplyState, FeedLoadTarget, TuiDataLoader};

        const BUILD_CH: &str = "t-101-auth-session-refresh";
        const LEAD: &str = "lead:t-101-auth-session-refresh";

        struct Harness {
            fixture: FixtureWorkspace,
            board: Board,
            loader: TuiDataLoader,
            sim: ReplySimulator,
        }

        impl Harness {
            fn new() -> Self {
                let fixture = FixtureWorkspace::create_at(
                    FixtureScenario::Showcase,
                    false,
                    fixture_fixed_now(),
                )
                .unwrap();
                let board = Board::open(&board_db_path(fixture.repo_root())).unwrap();
                let loader = TuiDataLoader::new(fixture.repo_root().to_path_buf());
                let sim = ReplySimulator::new(&board).unwrap();
                Self {
                    fixture,
                    board,
                    loader,
                    sim,
                }
            }

            fn state(&mut self, channel: &str) -> ChannelReplyState {
                self.loader
                    .load_full(Some(&FeedLoadTarget::Channel(channel.to_string())))
                    .unwrap()
                    .loaded_channel_reply_state
            }

            fn token(&self) -> crate::board::BoardChangeSnapshot {
                self.board.change_snapshot("user").unwrap()
            }

            fn wake(&self, id: i64) -> (String, Option<String>) {
                self.board
                    .conn()
                    .query_row(
                        "SELECT status, claimed_by_turn_id FROM wakes WHERE id = ?1",
                        params![id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .unwrap()
            }

            fn wake_for_message(&self, target: &str, msg_id: i64) -> i64 {
                self.board
                    .conn()
                    .query_row(
                        "SELECT id FROM wakes WHERE target = ?1 AND message_id = ?2",
                        params![target, msg_id],
                        |r| r.get(0),
                    )
                    .unwrap()
            }

            fn latest_author(&self, channel: &str) -> String {
                self.board
                    .read_messages(Some(channel), None, None, 1000)
                    .unwrap()
                    .last()
                    .unwrap()
                    .author
                    .clone()
            }
        }

        #[test]
        fn showcase_fixture_starts_with_every_channel_reply_quiet() {
            let mut h = Harness::new();
            assert!(h.fixture.repo_root().exists());
            let channels = h.board.list_channels().unwrap();
            let mut checked = 0;
            for ch in channels {
                let lead_slug = h.board.build_for_channel(&ch.id).unwrap().map(|b| b.slug);
                if reply_responder_for_channel(
                    Some(&crate::tui::data::ReplyResponder::legacy()),
                    &ch.id,
                    None,
                    lead_slug.as_deref(),
                    &Default::default(),
                )
                .is_none()
                {
                    continue;
                }
                let snap = h
                    .loader
                    .load_full(Some(&FeedLoadTarget::Channel(ch.id.clone())))
                    .unwrap();
                assert_eq!(
                    snap.loaded_channel_reply_state,
                    ChannelReplyState::Idle,
                    "#{} starts with a reply indicator",
                    ch.id
                );
                checked += 1;
            }
            assert!(checked > 4, "expected repo + build channels, got {checked}");
            // The answered pending lead wake that drives t-101's QUEUED badge is preserved.
            assert!(
                h.board
                    .list_pending_wakes(Some(LEAD))
                    .unwrap()
                    .iter()
                    .any(|w| w.message_id.is_some())
            );
        }

        #[test]
        fn showcase_seeds_an_answered_director_dm() {
            let h = Harness::new();
            let dm = h.board.get_channel("dm-director").unwrap().unwrap();
            assert_eq!(dm.kind, "dm");
            assert_eq!(dm.peer.as_deref(), Some("director"));
            assert_eq!(h.latest_author("dm-director"), "director");
        }

        #[test]
        fn chat_agent_posts_are_answered_on_the_agents_runner_and_model() {
            let mut h = Harness::new();
            let (agent, ch) = h.board.create_chat_agent("codex", Some("m")).unwrap();
            let msg = h
                .board
                .post_message(&ch.id, None, "user", "hi", &[])
                .unwrap();
            let wid = h.wake_for_message(&agent.peer, msg.id);
            h.sim.step(&mut h.board, 10).unwrap();
            let (status, turn) = h.wake(wid);
            assert_eq!(status, "running");
            let turn = h.board.get_turn_run(&turn.unwrap()).unwrap().unwrap();
            assert_eq!(turn.actor, agent.peer);
            assert_eq!(turn.runner, "codex");
            assert_eq!(turn.model.as_deref(), Some("m"));
            h.sim.step(&mut h.board, 10 + SIM_REPLY_TICKS).unwrap();
            assert_eq!(h.latest_author(&ch.id), agent.peer);
        }

        #[test]
        fn dm_posts_are_answered_by_the_peer() {
            let mut h = Harness::new();
            // The Director answers its DM through its live turn.
            let msg = h
                .board
                .post_message("dm-director", None, "user", "ping", &[])
                .unwrap();
            let wid = h.wake_for_message("director", msg.id);
            assert_eq!(h.state("dm-director"), ChannelReplyState::Queued);
            h.sim.step(&mut h.board, 1).unwrap();
            assert_eq!(h.wake(wid).0, "running");
            assert_eq!(h.state("dm-director"), ChannelReplyState::Replying);
            h.sim.step(&mut h.board, 1 + SIM_REPLY_TICKS).unwrap();
            assert_eq!(h.latest_author("dm-director"), "director");
            assert_eq!(h.wake(wid).0, "done");
            assert_eq!(h.state("dm-director"), ChannelReplyState::Idle);
            let reply = h
                .board
                .read_recent_messages(Some("dm-director"), None, 1)
                .unwrap();
            assert!(reply[0].body.contains("our DM"), "{reply:?}");

            // A reactive role answers its DM through a short-lived turn of its own.
            let id = h.board.ensure_dm_channel("feedback").unwrap();
            let msg = h.board.post_message(&id, None, "user", "hi", &[]).unwrap();
            let wid = h.wake_for_message("feedback", msg.id);
            h.sim.step(&mut h.board, 10).unwrap();
            let (status, turn) = h.wake(wid);
            assert_eq!(status, "running");
            let turn = h.board.get_turn_run(&turn.unwrap()).unwrap().unwrap();
            assert_eq!(turn.actor, "feedback");
            assert!(turn.build_id.is_none());
            h.sim.step(&mut h.board, 10 + SIM_REPLY_TICKS).unwrap();
            assert_eq!(h.latest_author(&id), "feedback");
            assert!(
                h.board
                    .get_turn_run(&turn.id)
                    .unwrap()
                    .unwrap()
                    .ended_at
                    .is_some()
            );
            // The peer's reply wakes nobody, so the simulator settles.
            assert!(
                h.board
                    .list_pending_wakes(Some("feedback"))
                    .unwrap()
                    .iter()
                    .all(|w| w.channel_id.as_deref() != Some(id.as_str()))
            );
        }

        #[test]
        fn build_channel_reply_goes_queued_replying_reply_idle() {
            let mut h = Harness::new();
            let msg = h
                .board
                .post_message(
                    BUILD_CH,
                    None,
                    "user",
                    "Lead, can you prioritise refresh?",
                    &[],
                )
                .unwrap();
            let wid = h.wake_for_message(LEAD, msg.id);
            assert_eq!(h.state(BUILD_CH), ChannelReplyState::Queued);
            let queued_token = h.token();

            h.sim.step(&mut h.board, 1).unwrap();
            assert_eq!(
                h.wake(wid),
                (
                    "running".to_string(),
                    Some("trn_fix_lead_reply_0".to_string())
                )
            );
            let turn = h
                .board
                .get_turn_run("trn_fix_lead_reply_0")
                .unwrap()
                .unwrap();
            assert_eq!(turn.actor, LEAD);
            assert!(turn.ended_at.is_none());
            let build = h
                .board
                .get_build_by_slug("t-101-auth-session-refresh")
                .unwrap()
                .unwrap();
            assert_eq!(turn.build_id.as_deref(), Some(build.id.as_str()));
            assert_eq!(h.state(BUILD_CH), ChannelReplyState::Replying);
            let claimed_token = h.token();
            assert_ne!(queued_token, claimed_token, "claim must invalidate the TUI");

            h.sim.step(&mut h.board, 2).unwrap();
            assert_eq!(h.state(BUILD_CH), ChannelReplyState::Replying);

            h.sim.step(&mut h.board, 3).unwrap();
            assert_eq!(h.latest_author(BUILD_CH), LEAD);
            assert_eq!(h.wake(wid).0, "done");
            let turn = h
                .board
                .get_turn_run("trn_fix_lead_reply_0")
                .unwrap()
                .unwrap();
            assert!(turn.ended_at.is_some());
            assert_eq!(h.state(BUILD_CH), ChannelReplyState::Idle);
            assert_ne!(claimed_token, h.token(), "reply must invalidate the TUI");

            // The lead's reply wakes no one, so the simulator stays settled.
            h.sim.step(&mut h.board, 4).unwrap();
            assert!(h.sim.in_flight.is_empty());
            assert_eq!(h.state(BUILD_CH), ChannelReplyState::Idle);
        }

        #[test]
        fn repo_channel_reply_goes_queued_replying_reply_idle_in_isolation() {
            let mut h = Harness::new();
            let msg = h
                .board
                .post_message("intake", None, "user", "New idea: dark mode", &[])
                .unwrap();
            let wid = h.wake_for_message("director", msg.id);
            assert_eq!(h.state("intake"), ChannelReplyState::Queued);
            let queued_token = h.token();

            h.sim.step(&mut h.board, 1).unwrap();
            assert_eq!(
                h.wake(wid),
                (
                    "running".to_string(),
                    Some(DIRECTOR_LIVE_TURN_ID.to_string())
                )
            );
            assert_eq!(h.state("intake"), ChannelReplyState::Replying);
            let claimed_token = h.token();
            assert_ne!(queued_token, claimed_token, "claim must invalidate the TUI");

            // Isolation: other channels (and Dashboard #general) stay quiet meanwhile.
            assert_eq!(h.state(BUILD_CH), ChannelReplyState::Idle);
            assert_eq!(h.state("merges"), ChannelReplyState::Idle);
            assert_eq!(h.state("general"), ChannelReplyState::Idle);

            h.sim.step(&mut h.board, 2).unwrap();
            assert_eq!(h.state("intake"), ChannelReplyState::Replying);

            h.sim.step(&mut h.board, 3).unwrap();
            assert_eq!(h.latest_author("intake"), "director");
            assert_eq!(h.wake(wid).0, "done");
            assert_eq!(h.state("intake"), ChannelReplyState::Idle);
            assert_ne!(claimed_token, h.token(), "reply must invalidate the TUI");
            // The seeded live Director turn keeps running.
            let dir_turn = h
                .board
                .get_turn_run(DIRECTOR_LIVE_TURN_ID)
                .unwrap()
                .unwrap();
            assert!(dir_turn.ended_at.is_none());
        }

        #[test]
        fn already_answered_wakes_settle_without_a_second_reply() {
            let mut h = Harness::new();
            let first = h
                .board
                .post_message("intake", None, "user", "question one", &[])
                .unwrap();
            let second = h
                .board
                .post_message("intake", None, "user", "question two", &[])
                .unwrap();
            h.board
                .post_message("intake", None, "director", "answered both", &[])
                .unwrap();
            let w1 = h.wake_for_message("director", first.id);
            let w2 = h.wake_for_message("director", second.id);
            let before = h
                .board
                .read_messages(Some("intake"), None, None, 1000)
                .unwrap()
                .len();

            h.sim.step(&mut h.board, 1).unwrap();
            assert_eq!(h.wake(w1), ("done".to_string(), None));
            assert_eq!(h.wake(w2), ("done".to_string(), None));
            assert!(h.sim.in_flight.is_empty());
            h.sim.step(&mut h.board, 5).unwrap();
            let after = h
                .board
                .read_messages(Some("intake"), None, None, 1000)
                .unwrap()
                .len();
            assert_eq!(before, after, "no extra fixture reply");
            assert_eq!(h.state("intake"), ChannelReplyState::Idle);
        }

        #[test]
        fn seeded_wakes_are_left_to_the_fixture() {
            let mut h = Harness::new();
            let seeded = h.board.list_pending_wakes(Some(LEAD)).unwrap();
            assert!(!seeded.is_empty());
            h.sim.step(&mut h.board, 1).unwrap();
            h.sim.step(&mut h.board, 3).unwrap();
            for w in seeded {
                assert_eq!(h.wake(w.id).0, "pending");
            }
            assert!(h.sim.in_flight.is_empty());
        }

        #[test]
        fn phase_switch_candidates_exclude_leads_and_unbuilt_turns() {
            let turn = |id: &str, actor: &str, build: Option<&str>| TurnRun {
                id: id.to_string(),
                actor: actor.to_string(),
                build_id: build.map(str::to_string),
                ..Default::default()
            };
            let picked: Vec<String> = phase_switch_candidates(vec![
                turn("a", "lead:x", Some("bld_x")),
                turn("b", "director", None),
                turn("c", "coder:x", Some("bld_x")),
                turn("d", "planner:y", Some("bld_y")),
            ])
            .into_iter()
            .map(|t| t.actor)
            .collect();
            assert_eq!(picked, vec!["coder:x".to_string(), "planner:y".to_string()]);
        }
    }
}
