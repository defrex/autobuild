//! Headless (`TestBackend` / `--dump-frame`) coverage of the top-bar update badge and the
//! Update modal against fixture Boards (ADR 021 §2).

use rusqlite::params;

use super::*;
use crate::board::Board;
use crate::board::lifecycle::SUPERVISOR_LEASE;
use crate::board::restart::{RestartMode, SupervisorRuntime};
use crate::config::board_db_path;
use crate::fixtures::{FixtureScenario, FixtureWorkspace, fixture_fixed_now, fixture_next_version};
use crate::updates::RUNNING_VERSION;

fn workspace(scenario: FixtureScenario) -> FixtureWorkspace {
    FixtureWorkspace::create_at(scenario, false, fixture_fixed_now()).unwrap()
}

fn dump(ws: &FixtureWorkspace, w: u16, h: u16, script: &str) -> String {
    let events = parse_input_script(script).unwrap();
    render_script_to_string_at(
        ws.repo_root(),
        w,
        h,
        &events,
        Some(ws.scenario().as_str()),
        Some(ws.now()),
    )
    .unwrap()
}

fn header(frame: &str) -> &str {
    frame.lines().next().unwrap()
}

/// Display width in cells, measured the same way as the header layout.
fn cells(s: &str) -> usize {
    ratatui::text::Span::raw(s).width()
}

/// The full header title, `Autobuild <RUNNING_VERSION>`.
fn title() -> String {
    format!("Autobuild {RUNNING_VERSION}")
}

/// The update badge's first column: the title, then the 2-cell badge gap.
fn badge_col() -> usize {
    cells(&title()) + 2
}

/// `click:<badge_col>:0`, a scripted click on the update badge's first cell.
fn click_badge() -> String {
    format!("click:{}:0", badge_col())
}

/// The top-right navigation tabs, whatever their state.
const TABS: &str = " Dashboard   Tickets ";

fn next() -> String {
    fixture_next_version(RUNNING_VERSION)
}

fn board(ws: &FixtureWorkspace) -> Board {
    Board::open(&board_db_path(ws.repo_root())).unwrap()
}

/// `(x, y)` of the first cell of the **last** `needle` in `frame`, in cells (the modal's
/// buttons sit below release notes that may mention them).
fn find_last(frame: &str, needle: &str) -> Option<(u16, u16)> {
    let lines: Vec<&str> = frame.lines().collect();
    lines.iter().enumerate().rev().find_map(|(y, line)| {
        line.rfind(needle)
            .map(|byte| (line[..byte].chars().count() as u16, y as u16))
    })
}

fn seed_supervisor(ws: &FixtureWorkspace, on_disk: &str) {
    let mut b = board(ws);
    b.conn()
        .execute(
            "INSERT INTO leases (resource, holder, expires_at, acquired_at)
             VALUES (?1, 'h1', '9999-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            params![SUPERVISOR_LEASE],
        )
        .unwrap();
    let rt = SupervisorRuntime::new("h1", "2.0.0", Some(on_disk.to_string()));
    b.init_supervisor_runtime("h1", &rt).unwrap();
}

#[test]
fn fixture_next_version_bumps_the_last_numeric_identifier() {
    assert_eq!(fixture_next_version("2.0.0-beta.3"), "2.0.0-beta.4");
    assert_eq!(fixture_next_version("2.1.0"), "2.1.1");
    assert_eq!(fixture_next_version("2.1.9+build.7"), "2.1.10");
    assert!(FixtureScenario::Showcase.mock_update().is_none());
    assert!(FixtureScenario::Empty.mock_update().is_none());
    let up = FixtureScenario::Update.mock_update().unwrap();
    assert_eq!(up.version, next());
    assert_eq!(up.tag, format!("v{}", next()));
    assert!(fixture_update(Some("update")).is_some());
    assert!(fixture_update(Some("showcase")).is_none());
    assert!(fixture_update(None).is_none());
}

#[test]
fn update_fixture_header_shows_the_badge_and_showcase_does_not() {
    let ws = workspace(FixtureScenario::Update);
    let frame = dump(&ws, 120, 40, "");
    let h = header(&frame);
    assert!(
        h.starts_with(&format!("{}  ↑ {} [FIXTURE: update]", title(), next())),
        "{h}"
    );
    assert!(h.ends_with("   Dashboard   Tickets"), "{h}");
    assert!(!h.contains("Issues") && !h.contains("Feeds"), "{h}");

    let show = workspace(FixtureScenario::Showcase);
    let frame = dump(&show, 120, 40, "");
    let h = header(&frame);
    assert!(
        h.starts_with(&format!("{} [FIXTURE: showcase]", title())),
        "{h}"
    );
    assert!(!h.contains('↑') && !h.contains('↻'), "{h}");

    // Narrow frames drop the badge and keep the badge-less layout: at `fixture_w` the
    // whole left side fits beside the tabs and their 2-cell minimum gap.
    let fixture_w = cells(&format!("{} [FIXTURE: update]", title())) + cells(TABS) + 2;
    let frame = dump(&ws, u16::try_from(fixture_w).unwrap(), 20, "");
    let h = header(&frame);
    assert!(
        h.starts_with(&format!("{} [FIXTURE: update]", title())),
        "{h}"
    );
    assert!(!h.contains('↑'), "{h}");

    // Narrower still, the fixture label goes, then the version, and the tabs stay whole.
    let frame = dump(&ws, u16::try_from(fixture_w - 1).unwrap(), 20, "");
    let h = header(&frame);
    assert!(
        h.starts_with(&format!("{} ", title())) && !h.contains("FIXTURE"),
        "{h}"
    );
    assert!(h.ends_with("   Dashboard   Tickets"), "{h}");
    let title_w = cells(&title()) + cells(TABS) + 2;
    let frame = dump(&ws, u16::try_from(title_w).unwrap(), 20, "");
    let h = header(&frame);
    assert!(h.starts_with(&format!("{} ", title())), "{h}");
    assert!(h.ends_with("   Dashboard   Tickets"), "{h}");
    let frame = dump(&ws, u16::try_from(title_w - 1).unwrap(), 20, "");
    let h = header(&frame);
    assert!(
        h.starts_with("Autobuild ") && !h.contains(RUNNING_VERSION),
        "{h}"
    );
    assert!(h.ends_with("   Dashboard   Tickets"), "{h}");
    // Any version-bearing title needs at least 34 columns, so 33 always shows bare `Autobuild`.
    let frame = dump(&ws, 33, 20, "");
    let h = header(&frame);
    assert_eq!(h, "Autobuild    Dashboard   Tickets");

    // The badge needs exactly `Autobuild <version> [FIXTURE: update]` + the 2-cell badge gap +
    // `↑ <next>` + the ` Dashboard   Tickets ` tabs + a 2-cell minimum gap, so it
    // shows at `w` and drops at `w - 1`.
    let w = cells(&format!("{} [FIXTURE: update]", title()))
        + cells("  ")
        + cells(&format!("↑ {}", next()))
        + cells(TABS)
        + 2;
    // At `w - 1` the fixture label still fits (`fixture_w`), so only the badge differs.
    assert!(w > fixture_w, "{w}");
    let w = u16::try_from(w).unwrap();
    let frame = dump(&ws, w, 20, "");
    let h = header(&frame);
    assert!(
        h.starts_with(&format!("{}  ↑ {} [FIXTURE: update]", title(), next())),
        "{w}: {h}"
    );
    assert!(h.ends_with("   Dashboard   Tickets"), "{w}: {h}");
    let frame = dump(&ws, w - 1, 20, "");
    let h = header(&frame);
    assert!(
        h.starts_with(&format!("{} [FIXTURE: update]", title())),
        "{w}: {h}"
    );
    assert!(!h.contains('↑'), "{w}: {h}");
    assert!(h.ends_with("   Dashboard   Tickets"), "{w}: {h}");
}

#[test]
fn upgrading_badge_clicks_through_to_issue_or_build_feed() {
    let ws = workspace(FixtureScenario::Update);
    let ticket_title = format!("Upgrade Autobuild to {}", next());
    let t = board(&ws)
        .create_ticket(&ticket_title, "", "ready", "main-v2")
        .unwrap();
    let frame = dump(&ws, 120, 40, "");
    assert!(
        header(&frame).starts_with(&format!("{}  ↑ Upgrading {}", title(), next())),
        "{}",
        header(&frame)
    );
    // The badge starts at `badge_col()` (after `Autobuild <version>` and two spaces).
    let frame = dump(&ws, 120, 40, &click_badge());
    assert!(header(&frame).contains("Tickets"), "{frame}");
    assert!(
        frame.contains(&ticket_title) && frame.contains(&t.id),
        "Tickets detail shows the ticket:\n{frame}"
    );

    board(&ws)
        .create_build(
            "upgrade-ab",
            Some(&t.id),
            "main-v2",
            "ab/upgrade-ab",
            "/tmp/upgrade-ab",
            None,
            25,
        )
        .unwrap();
    let frame = dump(&ws, 120, 40, &click_badge());
    assert!(frame.contains("#upgrade-ab"), "{frame}");
}

#[test]
fn restart_badge_states_and_headless_click_writes_nothing() {
    let ws = workspace(FixtureScenario::Update);
    seed_supervisor(&ws, "9.0.0");
    let frame = dump(&ws, 120, 40, "");
    assert!(
        header(&frame).starts_with(&format!("{}  ↻ Restart 9.0.0", title())),
        "{}",
        header(&frame)
    );

    // A scripted click only shows the admitted request; no `restart_request` is written.
    let frame = dump(&ws, 120, 40, &click_badge());
    assert!(
        header(&frame).starts_with(&format!("{}  ↻ Restarting…", title())),
        "{}",
        header(&frame)
    );
    assert_eq!(board(&ws).restart_request().unwrap(), None);

    board(&ws)
        .request_restart(RestartMode::Now, "director", "upgrade")
        .unwrap()
        .unwrap();
    let frame = dump(&ws, 120, 40, "");
    assert!(
        header(&frame).starts_with(&format!("{}  ↻ Restarting…", title())),
        "{}",
        header(&frame)
    );
    // Headless is not the foreground `ab up` TUI, so `when_idle` reads as pending.
    board(&ws)
        .request_restart(RestartMode::WhenIdle, "director", "upgrade")
        .unwrap()
        .unwrap();
    let frame = dump(&ws, 120, 40, "");
    assert!(
        header(&frame).starts_with(&format!("{}  ↻ Restart pending", title())),
        "{}",
        header(&frame)
    );
}

#[test]
fn update_modal_renders_scrolls_and_files_read_only_headlessly() {
    let ws = workspace(FixtureScenario::Update);
    let frame = dump(&ws, 120, 40, "u");
    assert!(
        frame.contains(&format!(
            "Autobuild Update · {RUNNING_VERSION} → {}",
            next()
        )),
        "{frame}"
    );
    assert!(frame.contains("Highlights") && !frame.contains("## Highlights"));
    assert!(frame.contains("• Update alerts"), "{frame}");
    assert!(frame.contains("[Upgrade]") && frame.contains("[Cancel]"));
    assert!(
        frame.contains("↓ "),
        "the notes overflow at 120x40:\n{frame}"
    );
    assert!(!frame.contains("Thanks to everyone"), "{frame}");

    let scrolled = dump(&ws, 120, 40, "u,PageDown");
    assert!(scrolled.contains("Thanks to everyone"), "{scrolled}");

    // `[Cancel]` closes; the badge click reopens.
    let (cx, cy) = find_last(&frame, "[Cancel]").unwrap();
    let closed = dump(&ws, 120, 40, &format!("u,click:{cx}:{cy}"));
    assert!(!closed.contains("Autobuild Update ·"), "{closed}");
    assert!(header(&closed).contains(&format!("↑ {}", next())));
    let reopened = dump(
        &ws,
        120,
        40,
        &format!("u,click:{cx}:{cy},{}", click_badge()),
    );
    assert!(reopened.contains("Autobuild Update ·"), "{reopened}");

    // `[Upgrade]` only shows the admitted filing headlessly; the Board is untouched.
    let before = board(&ws).list_tickets(None).unwrap().len();
    let (ux, uy) = find_last(&frame, "[Upgrade]").unwrap();
    let filing = dump(&ws, 120, 40, &format!("u,click:{ux}:{uy}"));
    assert!(filing.contains("[Upgrading…]"), "{filing}");
    assert!(filing.contains("Upgrading Autobuild…"), "{filing}");
    assert_eq!(board(&ws).list_tickets(None).unwrap().len(), before);

    // The filing survives Esc and reopening the modal.
    let reopened = dump(&ws, 120, 40, "u,Enter,Esc,u");
    let (_, row) = find_last(&reopened, "[Cancel]").unwrap();
    let buttons = reopened.lines().nth(row as usize).unwrap();
    assert!(buttons.contains("[Upgrading…]"), "{reopened}");
    assert!(!buttons.contains("[Upgrade]"), "{reopened}");
    assert_eq!(board(&ws).list_tickets(None).unwrap().len(), before);
}

#[test]
fn mechanical_pr_frame_reconciles_even_when_merge_precedes_completion() {
    let ws = workspace(FixtureScenario::Update);
    let b = board(&ws);
    let mut loader = TuiDataLoader::new(ws.repo_root().into());
    loader.load_full(None).unwrap();
    b.conn().execute_batch("INSERT INTO mechanical_upgrade_prs(binding,branch,target_branch,base_sha,head_sha,kind,version,fingerprint,auto_merged_skills_json,pr_number,pr_url,status,created_at,updated_at)
    VALUES ('test','upgrade','main','a','b','skills_only','9.9.9','abc','[]',42,'https://forge.test/pull/42','open','','')").unwrap();
    assert!(
        matches!(loader.poll_updates(None).unwrap(),TuiPollUpdate::Full(s) if s.mechanical_prs.len()==1)
    );
    let frame = dump(&ws, 120, 36, &click_badge());
    assert!(
        header(&frame).contains("↑ PR #42") && frame.contains("https://forge.test/pull/42"),
        "{frame}"
    );
    b.conn()
        .execute_batch("UPDATE mechanical_upgrade_prs SET pr_url='https://forge.test/new'")
        .unwrap();
    assert!(
        matches!(loader.poll_updates(None).unwrap(),TuiPollUpdate::Full(s) if s.mechanical_prs[0].pr_url.as_deref()==Some("https://forge.test/new"))
    );
    b.conn()
        .execute_batch("UPDATE mechanical_upgrade_prs SET status='merged'")
        .unwrap();
    assert!(
        matches!(loader.poll_updates(None).unwrap(),TuiPollUpdate::Full(s) if s.mechanical_prs.is_empty())
    );
    let mut app = App::new(None);
    let id = app
        .update_jobs
        .admit(update::UpdateJobKind::Upgrade {
            version: next(),
            modal_id: 1,
        })
        .unwrap();
    assert!(app.apply_update_job_result(update::UpdateJobDone {
        id,
        result: update::UpdateJobResult::MechanicalPrOpened {
            version: next(),
            number: 42,
            url: "https://forge.test/pull/42".into(),
            warning: None
        }
    }));
    assert!(matches!(
        loader.poll_updates(None).unwrap(),
        TuiPollUpdate::Unchanged
    ));
    app.apply_snapshot(loader.load_full(None).unwrap());
    assert!(app.mechanical_prs.is_empty());
    assert!(header(&dump(&ws, 120, 36, "u,Enter,Esc")).contains("↑ Upgrading"));
}
