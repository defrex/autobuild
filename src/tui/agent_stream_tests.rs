use serde_json::{Value, json};

use super::*;
use crate::tui::selection::{SelPoint, selection_text};

fn render(events: &[TurnStreamEvent], width: usize) -> LinkedLines {
    render_agent_events(events, 0, 0, width, chrono_tz::UTC)
}

fn row_text(line: &Line<'_>) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}

fn texts(ll: &LinkedLines) -> Vec<String> {
    ll.lines.iter().map(row_text).collect()
}

/// What selecting rows `from..=to` in full copies.
fn copy_rows(ll: &LinkedLines, from: usize, to: usize) -> String {
    selection_text(
        &ll.lines,
        &ll.meta,
        SelPoint { row: from, col: 0 },
        SelPoint {
            row: to,
            col: u16::MAX,
        },
    )
}

fn copy_all(ll: &LinkedLines) -> String {
    copy_rows(ll, 0, ll.lines.len() - 1)
}

fn call(name: &str, id: &str, input: Value) -> TurnStreamEvent {
    TurnStreamEvent::ToolCall {
        name: name.to_string(),
        call_id: Some(id.to_string()),
        input: Some(input),
        summary: None,
    }
}

fn result(name: Option<&str>, id: Option<&str>, output: &str, is_error: bool) -> TurnStreamEvent {
    TurnStreamEvent::ToolResult {
        name: name.map(str::to_string),
        call_id: id.map(str::to_string),
        output: Some(output.to_string()),
        exit_code: None,
        is_error,
        duration_ms: None,
    }
}

fn text(t: &str) -> TurnStreamEvent {
    TurnStreamEvent::Text {
        text: t.to_string(),
        delta: true,
    }
}

#[test]
fn tool_calls_show_name_and_summary_with_a_derived_fallback() {
    let wire = TurnStreamEvent::ToolCall {
        name: "Bash".to_string(),
        call_id: None,
        input: Some(json!({"command": "ls"})),
        summary: Some("List files".to_string()),
    };
    let derived = TurnStreamEvent::ToolCall {
        name: "Bash".to_string(),
        call_id: None,
        input: Some(json!({"command": "cargo test --lib"})),
        summary: None,
    };
    let bare = TurnStreamEvent::ToolCall {
        name: "browser".to_string(),
        call_id: None,
        input: None,
        summary: Some("  ".to_string()),
    };
    let ll = render(&[wire, derived, bare], 80);
    assert_eq!(
        texts(&ll),
        vec![
            "● Bash  List files",
            "● Bash  cargo test --lib",
            "● browser",
        ]
    );
}

#[test]
fn tools_finish_in_place_even_when_interleaved() {
    let ll = render(
        &[
            call(
                "Edit",
                "a",
                json!({"file_path":"src/a.rs", "new_string":"hidden"}),
            ),
            call("Bash", "b", json!({"command":"cargo test"})),
            text("Checking **results**."),
            TurnStreamEvent::ToolResult {
                name: None,
                call_id: Some("b".into()),
                output: Some("hidden".into()),
                exit_code: Some(101),
                is_error: true,
                duration_ms: Some(4210),
            },
            result(None, Some("a"), "hidden", false),
            result(None, Some("expired"), "hidden", false),
        ],
        80,
    );
    assert_eq!(
        texts(&ll),
        [
            "✓ Edit  src/a.rs",
            "✗ Bash  cargo test · exit 101 · 4.2s",
            "",
            "Checking results.",
            "",
            "✓ tool"
        ]
    );
    assert!(ll.meta[2].decor && ll.meta[4].decor);
    assert!(
        ll.lines[3]
            .spans
            .iter()
            .any(|s| s.content == "results" && s.style.add_modifier.contains(Modifier::BOLD))
    );
    assert_eq!(ll.meta[0].block, BlockKey::Event(0, 0).id());
}

#[test]
fn compact_tool_preserves_duration_and_clips_wide_summaries() {
    let events = [
        call("Read", "a", json!({"file_path":"文".repeat(200)})),
        TurnStreamEvent::ToolResult {
            name: None,
            call_id: Some("a".into()),
            output: None,
            exit_code: None,
            is_error: false,
            duration_ms: Some(38),
        },
    ];
    for width in 1..60 {
        let ll = render(&events, width);
        assert_eq!(ll.lines.len(), 1);
        assert!(ll.lines[0].width() <= width);
        if width >= 20 {
            assert!(row_text(&ll.lines[0]).ends_with("… · 38ms"));
        }
    }
}

#[test]
fn step_usage_is_omitted_and_final_usage_backfills_its_total() {
    let step = TurnStreamEvent::Usage {
        usage: TurnUsage {
            total_tokens: Some(5),
            ..Default::default()
        },
        final_total: false,
        message_id: None,
    };
    assert!(render(&[step], 80).lines.is_empty());
    let claude_final = TurnStreamEvent::Usage {
        usage: TurnUsage {
            input_tokens: Some(1200),
            output_tokens: Some(300),
            ..Default::default()
        },
        final_total: true,
        message_id: None,
    };
    assert_eq!(
        texts(&render(&[claude_final], 80)),
        vec!["[usage] in=1200 out=300 total=1500"]
    );
}

#[test]
fn results_show_error_text_only() {
    let ok = TurnStreamEvent::Result {
        status: Some("success".to_string()),
        text: Some("the whole answer again".to_string()),
        duration_ms: Some(72_012),
        is_error: false,
    };
    let err = TurnStreamEvent::Result {
        status: Some("error_max_turns".to_string()),
        text: Some("ran out of turns".to_string()),
        duration_ms: None,
        is_error: true,
    };
    assert_eq!(
        texts(&render(&[ok, err], 80)),
        vec![
            "[result] success (72.0s)",
            "[result] error_max_turns",
            "    ran out of turns"
        ]
    );
}

fn long_events() -> Vec<TurnStreamEvent> {
    let words = (0..60)
        .map(|i| format!("w{i}"))
        .collect::<Vec<_>>()
        .join(" ");
    vec![
        TurnStreamEvent::Init {
            runner: "claude".to_string(),
            session_id: None,
            model: Some("claude-opus-5-5-with-a-very-long-model-name".to_string()),
        },
        TurnStreamEvent::Thinking {
            text: words.clone(),
            delta: false,
        },
        text(&words),
        call("Bash", "b1", json!({"command": words.clone()})),
        result(None, Some("b1"), &words, true),
        call(
            "Edit",
            "e1",
            json!({"file_path": "a_really_long_path/that/keeps/going.rs", "old_string": words.clone(), "new_string": format!("    {words}")}),
        ),
        TurnStreamEvent::ToolResult {
            name: Some("a_tool_with_a_long_name".to_string()),
            call_id: None,
            output: None,
            exit_code: Some(2),
            is_error: true,
            duration_ms: Some(123_456),
        },
        TurnStreamEvent::Usage {
            usage: TurnUsage {
                input_tokens: Some(123_456_789),
                output_tokens: Some(987_654_321),
                cached_tokens: Some(555_555),
                total_tokens: None,
            },
            final_total: true,
            message_id: None,
        },
        TurnStreamEvent::Stderr {
            text: words.clone(),
        },
        TurnStreamEvent::Raw { text: words },
    ]
}

#[test]
fn wrapped_prose_uses_the_whole_pane_and_copies_without_tags() {
    for width in [12, 40] {
        let ll = render(&long_events(), width);
        for line in ll.lines {
            assert!(line.width() <= width, "{line:?}");
        }
    }
    let src = words("w", 400);
    let ll = render(&[text(&src)], 40);
    assert!(ll.lines.len() > 30);
    assert!(ll.meta.iter().all(|m| m.gutter == 0));
    assert_eq!(copy_all(&ll), src);
}

#[test]
fn blank_runs_collapse_before_the_line_cap() {
    let src = format!("{}{}", "real\n".repeat(3), "\n".repeat(200));
    let ll = render(
        &[TurnStreamEvent::Stderr {
            text: format!("first\n\n\n\n{src}"),
        }],
        40,
    );
    assert_eq!(
        texts(&ll),
        vec![
            "[stderr] first",
            "",
            "         real",
            "         real",
            "         real"
        ]
    );
}

#[test]
fn huge_sources_are_sliced_with_inexact_markers() {
    let big: String = (0..200_000).map(|i| format!("line {i}\n")).collect();
    assert!(big.len() > 2 * 1024 * 1024 - 1);
    let ll = render(&[text(&big)], 80);
    let rows = texts(&ll);
    assert_eq!(rows[0], "… earlier output truncated");
    assert!(rows.last().unwrap().ends_with("line 199999"));
    assert!(ll.meta[0].decor);
    assert!(ll.lines.iter().all(|l| l.width() <= 80));
}

#[test]
fn rows_carry_their_event_block_ids() {
    let events = vec![text("a"), result(Some("Read"), None, "out", false)];
    let ll = render_agent_events(&events, 41, 3, 80, chrono_tz::UTC);
    assert_eq!(ll.meta[0].block, BlockKey::Event(3, 41).id());
    assert_eq!(ll.meta[1].block, BlockKey::Gap(42).id());
    assert_eq!(ll.meta[2].block, BlockKey::Event(3, 42).id());
}

#[test]
fn metadata_is_not_repeated_and_shell_wrappers_are_compact() {
    let init = TurnStreamEvent::Init {
        runner: "codex".into(),
        model: None,
        session_id: None,
    };
    let cmd = call(
        "command_execution",
        "a",
        json!({"command":"/usr/bin/bash -lc 'git diff'"}),
    );
    assert_eq!(texts(&render(&[init, cmd], 80)), ["● Run  git diff"]);
}

#[test]
fn final_usage_total_saturates_instead_of_overflowing() {
    let usage = TurnStreamEvent::Usage {
        usage: TurnUsage {
            input_tokens: Some(i64::MAX),
            output_tokens: Some(1),
            ..Default::default()
        },
        final_total: true,
        message_id: None,
    };
    let rows = texts(&render(&[usage], 200));
    assert_eq!(
        rows,
        vec![format!("[usage] in={} out=1 total={}", i64::MAX, i64::MAX)]
    );
}

/// `n` space-separated words `{prefix}0 ..`, one source line.
fn words(prefix: &str, n: usize) -> String {
    (0..n)
        .map(|i| format!("{prefix}{i}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// `n` copies of the 2-cell word `w`, one source line.
fn repeat_word(w: &str, n: usize) -> String {
    vec![w; n].join(" ")
}

#[test]
fn tail_markers_count_hidden_lines_and_split_rows_separately() {
    // Width 40 behind the 9-cell `[stderr] ` hang leaves 31 cells: ten 2-cell words per row,
    // so a 30-word line is exactly 3 rows.
    let stderr = |text: String| TurnStreamEvent::Stderr { text };
    let src = ["aa", "bb", "cc", "dd", "ee"]
        .map(|w| repeat_word(w, 30))
        .join("\n");
    let ll = render(&[stderr(src)], 40);
    let rows = texts(&ll);
    // 15 rows, 8 kept: `aa` and `bb` are hidden whole, and one row of `cc` is cut.
    assert_eq!(rows.len(), STDERR_TAIL_ROWS + 1, "{rows:?}");
    assert_eq!(rows[0], "[stderr] … 2 earlier lines (+1 row)");
    assert!(ll.meta[0].decor);
    assert_eq!(rows[1], format!("         {}", repeat_word("cc", 10)));
    assert_eq!(rows[3], format!("         {}", repeat_word("dd", 10)));

    // Rows only, singular: a 9-row line loses its first row.
    let ll = render(&[stderr(repeat_word("xx", 90))], 40);
    assert_eq!(texts(&ll)[0], "[stderr] … 1 earlier row");
    // Rows only, plural.
    let ll = render(&[stderr(repeat_word("xx", 100))], 40);
    assert_eq!(texts(&ll)[0], "[stderr] … 2 earlier rows");

    // Lines only, singular, and the line-only form is unchanged.
    let src = (0..9)
        .map(|i| format!("l{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        texts(&render(&[stderr(src)], 40))[0],
        "[stderr] … 1 earlier line"
    );
}
