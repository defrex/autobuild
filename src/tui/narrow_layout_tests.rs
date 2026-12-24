//! Portrait and narrow terminal layouts (interface.md §2, "Narrow terminals").

use crate::fixtures::{FixtureScenario, FixtureWorkspace, fixture_fixed_now};

use super::{parse_input_script, render_script_to_string_at};

fn workspace() -> FixtureWorkspace {
    FixtureWorkspace::create_at(FixtureScenario::Showcase, false, fixture_fixed_now()).unwrap()
}

fn dump(ws: &FixtureWorkspace, w: u16, h: u16, script: &str) -> Vec<String> {
    let events = parse_input_script(script).unwrap();
    render_script_to_string_at(
        ws.repo_root(),
        w,
        h,
        &events,
        Some("showcase"),
        Some(ws.now()),
    )
    .unwrap()
    .lines()
    .map(str::to_string)
    .collect()
}

/// Keys that focus the channel list below the Agents pane, then select `#t-103-…` (after
/// the repo channels and the custom `#user-feedback`).
const OPEN_BUILD_CHANNEL_LIST: &str = "Tab,j,j,j,j,j,j,j";

#[test]
fn narrow_builds_pane_collapses_status_and_keeps_half_the_width_for_the_timeline() {
    let ws = workspace();
    let frame = dump(&ws, 46, 20, "");
    let ruler = &frame[3];
    assert!(!ruler.contains("STATUS"), "{ruler}");
    // The axis starts at `-10m` (the auto window zooms in when narrow; see below) and ends
    // at `NOW` on the right border.
    let axis_start = ruler.find("-10m").expect("axis label");
    let axis_cols = ruler[axis_start..].chars().count() - 1;
    assert!(
        axis_cols >= 21,
        "timeline is only {axis_cols} columns: {ruler}"
    );
    assert!(ruler.trim_end().ends_with("NOW│"), "{ruler}");
    // Each build row carries a one-cell status light right before its timeline.
    assert!(frame[5].contains("… ●"), "{}", frame[5]);

    // At 72 columns and wider the full STATUS column comes back.
    let wide = dump(&ws, 74, 20, "");
    assert!(wide[3].contains("STATUS"), "{}", wide[3]);
    assert!(wide[4].contains("COLLECTING"), "{}", wide[4]);
}

#[test]
fn narrow_channels_tab_shows_the_list_or_the_channel_never_both() {
    let ws = workspace();
    let list = dump(&ws, 46, 30, OPEN_BUILD_CHANNEL_LIST);
    assert!(
        list.iter().any(|l| l.starts_with("┌ Channels ")),
        "{}",
        list.join("\n")
    );
    assert!(
        list.iter()
            .any(|l| l.contains("▸ #t-103-webhook-retry-backoff"))
    );
    assert!(
        !list.iter().any(|l| l.contains("┐┌")),
        "two panes side by side"
    );

    let channel = dump(&ws, 46, 30, &format!("{OPEN_BUILD_CHANNEL_LIST},Enter"));
    assert!(
        channel
            .iter()
            .any(|l| l.starts_with("┌ #t-103-webhook-retry-backoff ")),
        "{}",
        channel.join("\n")
    );
    assert!(!channel.iter().any(|l| l.contains("CHANNELS")));

    // Shift+Tab returns to the list.
    let back = dump(
        &ws,
        46,
        30,
        &format!("{OPEN_BUILD_CHANNEL_LIST},Enter,BackTab"),
    );
    assert!(
        back.iter().any(|l| l.starts_with("┌ Channels ")),
        "{}",
        back.join("\n")
    );

    // Wide enough, both panes share the row again.
    let wide = dump(&ws, 100, 30, &format!("{OPEN_BUILD_CHANNEL_LIST},Enter"));
    assert!(
        wide.iter().any(|l| l.contains("┐┌ #t-103")),
        "{}",
        wide.join("\n")
    );
}

#[test]
fn stacked_pinned_pane_is_only_as_tall_as_its_content() {
    let ws = workspace();
    let frame = dump(&ws, 46, 40, &format!("{OPEN_BUILD_CHANNEL_LIST},Enter"));
    let pinned = frame.iter().position(|l| l.contains("│ Pinned ")).unwrap();
    let divider = frame[pinned..]
        .iter()
        .position(|l| l.starts_with('├'))
        .unwrap();
    // `Pinned`, a blank row, then the two-line BLOCKED summary.
    assert_eq!(divider, 4, "{}", frame.join("\n"));
}

#[test]
fn narrow_footer_drops_whole_hints_instead_of_cutting_one() {
    let ws = workspace();
    let full = "←/→: switch tab  Tab/Enter: focus pane  1-2: jump  q: quit";
    let frame = dump(&ws, 46, 20, "Esc");
    let footer = frame.last().unwrap().trim_end();
    assert_eq!(footer, "←/→: switch tab  Tab/Enter: focus pane");
    assert!(full.starts_with(footer));
}

#[test]
fn auto_gantt_window_zooms_in_on_narrow_timelines_and_keeps_fixed_windows() {
    let ws = workspace();
    // Wide: the auto window fits the whole showcase history.
    let wide = dump(&ws, 141, 20, "");
    assert!(wide[3].contains("-15m"), "{}", wide[3]);
    assert!(!wide[4].contains('◀'), "{}", wide[4]);
    // Phone width: at most 30s per column, so 10m; clipped history is marked.
    let narrow = dump(&ws, 44, 20, "");
    assert!(narrow[3].contains("-10m"), "{}", narrow[3]);
    assert!(
        narrow.iter().any(|l| l.contains('◀')),
        "{}",
        narrow.join("\n")
    );
    // An explicit window from `]` is kept, even when narrow: auto(10m) → 15m.
    let zoomed_out = dump(&ws, 44, 20, "]");
    assert!(zoomed_out[3].contains("-15m"), "{}", zoomed_out[3]);
}
