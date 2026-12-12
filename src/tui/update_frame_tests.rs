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
        h.starts_with(&format!("Autobuild 2.0  ↑ {} [FIXTURE: update]", next())),
        "{h}"
    );
    assert!(h.ends_with("   Dashboard   Tickets   Channels"), "{h}");
    assert!(!h.contains("Issues") && !h.contains("Feeds"), "{h}");

    let show = workspace(FixtureScenario::Showcase);
    let frame = dump(&show, 120, 40, "");
    let h = header(&frame);
    assert!(h.starts_with("Autobuild 2.0 [FIXTURE: showcase]"), "{h}");
    assert!(!h.contains('↑') && !h.contains('↻'), "{h}");

    // Narrow frames drop the badge and keep the badge-less layout.
    let frame = dump(&ws, 65, 20, "");
    let h = header(&frame);
    assert!(h.starts_with("Autobuild 2.0 [FIXTURE: update]"), "{h}");
    assert!(!h.contains('↑'), "{h}");

    // Narrower still, the fixture label goes, then the version, and the tabs stay whole.
    let frame = dump(&ws, 64, 20, "");
    let h = header(&frame);
    assert!(
        h.starts_with("Autobuild 2.0 ") && !h.contains("FIXTURE"),
        "{h}"
    );
    assert!(h.ends_with("   Dashboard   Tickets   Channels"), "{h}");
    let frame = dump(&ws, 44, 20, "");
    let h = header(&frame);
    assert_eq!(h, "Autobuild    Dashboard   Tickets   Channels");

    // The badge needs exactly `Autobuild 2.0 [FIXTURE: update]` + the 2-cell badge gap +
    // `↑ <next>` + the ` Dashboard   Tickets   Channels ` tabs + a 2-cell minimum gap (74
    // columns for `2.0.1`, 81 for a 12-char prerelease), so it shows at `w` and drops at `w - 1`.
    let w = cells("Autobuild 2.0 [FIXTURE: update]")
        + cells("  ")
        + cells(&format!("↑ {}", next()))
        + cells(" Dashboard   Tickets   Channels ")
        + 2;
    // At `w - 1` the fixture label still fits (65), so only the badge differs.
    assert!(w > 65, "{w}");
    let w = u16::try_from(w).unwrap();
    let frame = dump(&ws, w, 20, "");
    let h = header(&frame);
    assert!(
        h.starts_with(&format!("Autobuild 2.0  ↑ {} [FIXTURE: update]", next())),
        "{w}: {h}"
    );
    assert!(h.ends_with("   Dashboard   Tickets   Channels"), "{w}: {h}");
    let frame = dump(&ws, w - 1, 20, "");
    let h = header(&frame);
    assert!(h.starts_with("Autobuild 2.0 [FIXTURE: update]"), "{w}: {h}");
    assert!(!h.contains('↑'), "{w}: {h}");
    assert!(h.ends_with("   Dashboard   Tickets   Channels"), "{w}: {h}");
}

#[test]
fn upgrading_badge_clicks_through_to_issue_or_build_feed() {
    let ws = workspace(FixtureScenario::Update);
    let title = format!("Upgrade Autobuild to {}", next());
    let t = board(&ws)
        .create_ticket(&title, "", "ready", "main-v2")
        .unwrap();
    let frame = dump(&ws, 120, 40, "");
    assert!(
        header(&frame).starts_with(&format!("Autobuild 2.0  ↑ Upgrading {}", next())),
        "{}",
        header(&frame)
    );
    // The badge starts at column 15 (after `Autobuild 2.0` and two spaces).
    let frame = dump(&ws, 120, 40, "click:15:0");
    assert!(header(&frame).contains("Tickets"), "{frame}");
    assert!(
        frame.contains(&title) && frame.contains(&t.id),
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
    let frame = dump(&ws, 120, 40, "click:15:0");
    assert!(frame.contains("#build-upgrade-ab"), "{frame}");
}

#[test]
fn restart_badge_states_and_headless_click_writes_nothing() {
    let ws = workspace(FixtureScenario::Update);
    seed_supervisor(&ws, "9.0.0");
    let frame = dump(&ws, 120, 40, "");
    assert!(
        header(&frame).starts_with("Autobuild 2.0  ↻ Restart 9.0.0"),
        "{}",
        header(&frame)
    );

    // A scripted click only shows the admitted request; no `restart_request` is written.
    let frame = dump(&ws, 120, 40, "click:15:0");
    assert!(
        header(&frame).starts_with("Autobuild 2.0  ↻ Restarting…"),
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
        header(&frame).starts_with("Autobuild 2.0  ↻ Restarting…"),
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
        header(&frame).starts_with("Autobuild 2.0  ↻ Restart pending"),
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
    let reopened = dump(&ws, 120, 40, &format!("u,click:{cx}:{cy},click:15:0"));
    assert!(reopened.contains("Autobuild Update ·"), "{reopened}");

    // `[Upgrade]` only shows the admitted filing headlessly; the Board is untouched.
    let before = board(&ws).list_tickets(None).unwrap().len();
    let (ux, uy) = find_last(&frame, "[Upgrade]").unwrap();
    let filing = dump(&ws, 120, 40, &format!("u,click:{ux}:{uy}"));
    assert!(filing.contains("[Filing…]"), "{filing}");
    assert!(filing.contains("Filing upgrade ticket…"), "{filing}");
    assert_eq!(board(&ws).list_tickets(None).unwrap().len(), before);

    // The filing survives Esc and reopening the modal.
    let reopened = dump(&ws, 120, 40, "u,Enter,Esc,u");
    let (_, row) = find_last(&reopened, "[Cancel]").unwrap();
    let buttons = reopened.lines().nth(row as usize).unwrap();
    assert!(buttons.contains("[Filing…]"), "{reopened}");
    assert!(!buttons.contains("[Upgrade]"), "{reopened}");
    assert_eq!(board(&ws).list_tickets(None).unwrap().len(), before);
}
