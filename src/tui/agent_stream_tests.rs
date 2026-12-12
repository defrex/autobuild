use serde_json::json;

use super::*;
use crate::tui::selection::{SelPoint, selection_text};

fn render(events: &[TurnStreamEvent], width: usize) -> LinkedLines {
    render_agent_events(events, 0, 0, width)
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

/// Rows rendered for a single tool call's edit preview (everything after the header).
fn preview(name: &str, input: Value) -> Vec<String> {
    let ll = render(&[call(name, "c1", input)], 100);
    texts(&ll)[1..].to_vec()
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
            "[tool] Bash: List files",
            "[tool] Bash: cargo test --lib",
            "[tool] browser",
        ]
    );
}

#[test]
fn edit_previews_cover_claude_agy_and_codex_shapes() {
    // Claude `Edit` and `Write`.
    assert_eq!(
        preview(
            "Edit",
            json!({"file_path": "a.rs", "old_string": "let a = 1;", "new_string": "let a = 2;\nlet b = 3;"})
        ),
        vec!["    - let a = 1;", "    + let a = 2;", "    + let b = 3;"]
    );
    assert_eq!(
        preview(
            "Write",
            json!({"file_path": "c.rs", "content": "fn x() {}\n"})
        ),
        vec!["    + fn x() {}"]
    );
    // Claude `MultiEdit` (`edits`).
    assert_eq!(
        preview(
            "MultiEdit",
            json!({"file_path": "a.rs", "edits": [{"old_string": "a", "new_string": "b"}]})
        ),
        vec!["    - a", "    + b"]
    );
    // agy `replace_file_content` with `ReplacementChunks`.
    assert_eq!(
        preview(
            "replace_file_content",
            json!({"TargetFile": "/r/b.rs", "ReplacementChunks": [
                {"TargetContent": "x", "ReplacementContent": "y"},
                {"TargetContent": "p", "ReplacementContent": "q"},
                {"TargetContent": "m", "ReplacementContent": "n"},
                {"TargetContent": "k", "ReplacementContent": "l"}
            ]})
        ),
        vec![
            "    - x",
            "    + y",
            "    @@",
            "    - p",
            "    + q",
            "    … +2 more edits"
        ]
    );
    // agy `edit_file` with `Target` / `Replacement`, and with an `Edits` array.
    assert_eq!(
        preview(
            "edit_file",
            json!({"Path": "/r/e.rs", "Target": "old()", "Replacement": "new()"})
        ),
        vec!["    - old()", "    + new()"]
    );
    assert_eq!(
        preview(
            "edit_file",
            json!({"Path": "/r/e.rs", "Edits": [{"Target": "a", "Replacement": "b"}]})
        ),
        vec!["    - a", "    + b"]
    );
    // agy `write_file` (`Content`) and `write_to_file` (`CodeContent`).
    assert_eq!(
        preview(
            "write_file",
            json!({"Path": "/r/w.rs", "Content": "one\ntwo"})
        ),
        vec!["    + one", "    + two"]
    );
    assert_eq!(
        preview(
            "write_to_file",
            json!({"TargetFile": "/r/d.rs", "CodeContent": "x"})
        ),
        vec!["    + x"]
    );
    // Codex `file_change`, including an object `kind`, a missing kind and a diff.
    assert_eq!(
        preview(
            "file_change",
            json!([
                {"path": "a.rs", "kind": "update", "diff": "@@ -1 +1 @@\n-old\n+new"},
                {"path": "gone.rs", "kind": {"type": "delete"}},
                {"path": "bare.rs"},
                {"kind": "add"}
            ])
        ),
        vec![
            "    update a.rs",
            "    @@ -1 +1 @@",
            "    -old",
            "    +new",
            "    delete gone.rs",
            "    bare.rs"
        ]
    );
    let many: Vec<Value> = (0..7)
        .map(|i| json!({"path": format!("{i}.rs"), "kind": "add"}))
        .collect();
    let rows = preview("file_change", json!({ "changes": many }));
    assert_eq!(rows.len(), 6);
    assert_eq!(rows[5], "    … +2 more");
    // Unparseable or empty input shows the header only.
    assert!(preview("Edit", json!("not an object")).is_empty());
    assert!(preview("Edit", json!({"file_path": "a.rs"})).is_empty());
    // Non-edit tools get no preview.
    assert!(preview("Read", json!({"file_path": "a.rs", "content": "x"})).is_empty());
}

#[test]
fn edit_previews_cap_each_side_and_the_whole_preview() {
    let lines = |prefix: &str, n: usize| {
        (0..n)
            .map(|i| format!("{prefix}{i}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let rows = preview(
        "Edit",
        json!({"old_string": lines("o", 7), "new_string": lines("n", 9)}),
    );
    assert_eq!(
        rows,
        vec![
            "    - o0",
            "    - o1",
            "    - o2",
            "    - o3",
            "    … +3 more lines",
            "    + n0",
            "    + n1",
            "    + n2",
            "    + n3",
            "    + n4",
            "    + n5",
            "    … +3 more lines",
        ]
    );
    let rows = preview("Write", json!({"content": lines("w", 20)}));
    assert_eq!(rows.len(), 9);
    assert_eq!(rows[8], "    … +12 more lines");
    // Two full chunks plus the chunk marker exceed the whole-preview cap.
    let chunk = json!({"old_string": lines("o", 7), "new_string": lines("n", 9)});
    let rows = preview(
        "MultiEdit",
        json!({"edits": [chunk.clone(), chunk.clone(), chunk]}),
    );
    // Chunk 1 is 12 rows and the `@@` separator a 13th, so chunk 2 keeps `o0..o2`: `o3` and
    // `n0..n5` are hidden (side markers are decor, not counted).
    assert_eq!(rows.len(), PREVIEW_MAX_ROWS + 1);
    assert_eq!(rows[12], "    @@");
    assert_eq!(rows[PREVIEW_MAX_ROWS], "    … +7 more lines");
    // Markers are decor (never copied).
    let ll = render(
        &[call("Write", "c", json!({"content": lines("w", 20)}))],
        100,
    );
    assert!(ll.meta.last().unwrap().decor);
}

#[test]
fn indented_preview_lines_copy_marker_and_indentation_but_not_the_gutter() {
    let ll = render(
        &[call(
            "Edit",
            "c1",
            json!({"file_path": "a.rs", "old_string": "", "new_string": "    let x = 1;"}),
        )],
        60,
    );
    assert_eq!(texts(&ll)[1], "    +     let x = 1;");
    assert_eq!(ll.meta[1].gutter, 4);
    assert_eq!(&*ll.meta[1].lead, "");
    assert_eq!(copy_rows(&ll, 1, 1), "+     let x = 1;");
}

#[test]
fn tagged_first_lines_never_copy_whitespace_before_the_tag() {
    let ll = render(&[text("  foo\n  bar")], 60);
    assert_eq!(texts(&ll), vec!["[text]   foo", "         bar"]);
    assert_eq!(&*ll.meta[0].lead, "");
    assert_eq!(ll.meta[0].gutter, 0);
    // Later lines hang at the tag width; their own indentation is copied.
    assert_eq!(ll.meta[1].gutter, 7);
    assert_eq!(copy_all(&ll), "[text]   foo\n  bar");
}

#[test]
fn over_wide_indentation_on_a_later_line_is_kept_as_lead() {
    let src = format!("head\n{}deep words", " ".repeat(30));
    let ll = render(&[text(&src)], 20);
    assert!(ll.lines.iter().all(|l| l.width() <= 20), "{:?}", texts(&ll));
    assert!(!ll.meta[1].lead.is_empty(), "{:?}", ll.meta[1]);
    assert_eq!(copy_all(&ll), format!("[text] {src}"));
}

#[test]
fn tool_results_correlate_names_and_bound_their_output() {
    let events = vec![
        call("Read", "toolu_1", json!({"file_path": "a.rs"})),
        call(
            "Edit",
            "toolu_2",
            json!({"file_path": "a.rs", "old_string": "a", "new_string": "b"}),
        ),
        result(
            None,
            Some("toolu_1"),
            "1 one\n2 two\n3 three\n4 four\n5 five\n6 six",
            false,
        ),
        result(None, Some("nope"), "x", false),
        result(Some(" "), Some("toolu_1"), "y", false),
        result(
            None,
            Some("toolu_2"),
            "The file a.rs has been updated.",
            false,
        ),
        result(Some("run_command"), Some("toolu_1"), "z", false),
    ];
    let rows = texts(&render(&events, 80));
    let rows: Vec<&str> = rows.iter().map(String::as_str).collect();
    let results = &rows[rows.iter().position(|r| r.starts_with("[ok]")).unwrap()..];
    assert_eq!(
        results,
        &[
            "[ok] Read",
            "    1 one",
            "    2 two",
            "    3 three",
            "    4 four",
            "    … +2 more lines",
            "[ok] tool",
            "    x",
            "[ok] Read",
            "    y",
            // A correlated edit tool's ok output is omitted.
            "[ok] Edit",
            // An explicit name wins over correlation.
            "[ok] run_command",
            "    z",
        ]
    );
}

#[test]
fn failed_tool_results_show_the_tail_with_exit_code_and_duration() {
    let out: String = (0..15).map(|i| format!("line {i}\n")).collect();
    let ev = TurnStreamEvent::ToolResult {
        name: Some("run_command".to_string()),
        call_id: None,
        output: Some(out),
        exit_code: Some(101),
        is_error: true,
        duration_ms: Some(4210),
    };
    let ll = render(&[ev], 80);
    let rows = texts(&ll);
    assert_eq!(rows[0], "[err] run_command · 4.2s · exit 101");
    assert_eq!(rows[1], "    … 5 earlier lines");
    assert!(ll.meta[1].decor);
    assert_eq!(rows[2], "    line 5");
    assert_eq!(rows.last().unwrap(), "    line 14");
    assert_eq!(rows.len(), 2 + ERR_OUTPUT_TAIL_ROWS);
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
fn every_row_fits_the_width_and_tags_appear_once() {
    for width in [40, 12] {
        let ll = render(&long_events(), width);
        for (line, meta) in ll.lines.iter().zip(&ll.meta) {
            assert!(
                line.width() <= width,
                "width {width}: {:?} is {} wide",
                row_text(line),
                line.width()
            );
            if meta.join == RowJoin::Soft {
                assert!(meta.gutter > 0, "{:?}", row_text(line));
            }
        }
    }
    // At a comfortable width, continuation rows hang at the block's indent and the tag only
    // starts the block.
    let words = (0..60)
        .map(|i| format!("w{i}"))
        .collect::<Vec<_>>()
        .join(" ");
    let ll = render(&[text(&words)], 40);
    assert!(ll.lines.len() > 3);
    assert!(texts(&ll)[0].starts_with("[text] "));
    for (i, (line, meta)) in ll.lines.iter().zip(&ll.meta).enumerate().skip(1) {
        assert_eq!(meta.join, RowJoin::Soft);
        assert_eq!(meta.gutter, 7, "row {i}");
        assert!(!row_text(line).contains("[text]"));
    }
    assert_eq!(copy_all(&ll), format!("[text] {words}"));
}

#[test]
fn tail_caps_keep_a_tagged_decor_marker_and_a_hard_first_row() {
    // One long wrapped line: the first kept row was a continuation.
    let words = (0..400)
        .map(|i| format!("w{i}"))
        .collect::<Vec<_>>()
        .join(" ");
    let ll = render(&[text(&words)], 40);
    assert_eq!(ll.lines.len(), TEXT_TAIL_ROWS + 1);
    // The marker counts the split line's hidden rows, not one hidden line.
    let all_rows = wrap_rows(
        vec![Span::raw("[text] "), Span::raw(words.clone())],
        0,
        7,
        40,
    )
    .len();
    assert_eq!(
        texts(&ll)[0],
        format!("[text] … {} earlier rows", all_rows - TEXT_TAIL_ROWS)
    );
    assert!(ll.meta[0].decor);
    assert_eq!(ll.meta[1].join, RowJoin::Hard);
    assert_eq!(&*ll.meta[1].sep, "");
    assert_eq!(ll.meta[1].gutter, 7);
    // The last row still ends the source.
    assert!(texts(&ll).last().unwrap().ends_with("w399"));

    // At a narrow width the converted row keeps its clamped gutter.
    let ll = render(
        &[TurnStreamEvent::Stderr {
            text: words.clone(),
        }],
        12,
    );
    assert_eq!(ll.lines.len(), STDERR_TAIL_ROWS + 1);
    assert!(ll.meta[0].decor);
    assert!(texts(&ll)[0].starts_with("[stderr]"));
    assert_eq!(ll.meta[1].join, RowJoin::Hard);
    assert_eq!(ll.meta[1].gutter, 8);

    // Many source lines: the head lines are hidden and counted.
    let src: String = (0..50).map(|i| format!("t{i}\n")).collect();
    let ll = render(
        &[TurnStreamEvent::Thinking {
            text: src,
            delta: false,
        }],
        40,
    );
    let rows = texts(&ll);
    assert_eq!(rows.len(), THINK_TAIL_ROWS + 1);
    assert_eq!(rows[0], "[think] … 38 earlier lines");
    assert_eq!(rows[1], "        t38");
    assert_eq!(rows.last().unwrap(), "        t49");
    // Copying skips the marker and the hanging indent.
    assert!(copy_all(&ll).starts_with("t38\nt39"));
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
    let ll = render(
        &[call(
            "Write",
            "w",
            json!({"file_path": "big.txt", "content": big}),
        )],
        80,
    );
    let rows = texts(&ll);
    assert_eq!(rows.len(), 1 + PREVIEW_WRITE_ROWS + 1);
    assert_eq!(rows[1], "    + line 0");
    assert_eq!(rows.last().unwrap(), "    … more output truncated");

    let ll = render(&[text(&big)], 80);
    let rows = texts(&ll);
    assert_eq!(rows.len(), TEXT_TAIL_ROWS + 1);
    assert_eq!(rows[0], "[text] … earlier output truncated");
    assert_eq!(rows.last().unwrap(), "       line 199999");

    // A single huge line keeps its sliced tail rather than vanishing.
    let one_line = "x".repeat(3 * 1024 * 1024);
    let ll = render(&[text(&one_line)], 80);
    assert_eq!(ll.lines.len(), TEXT_TAIL_ROWS + 1);
    assert!(ll.lines.iter().all(|l| l.width() <= 80));
}

#[test]
fn rows_carry_their_event_block_ids() {
    let events = vec![text("a"), result(Some("Read"), None, "out", false)];
    let ll = render_agent_events(&events, 41, 3, 80);
    assert_eq!(ll.meta[0].block, BlockKey::Event(3, 41).id());
    assert_eq!(ll.meta[1].block, BlockKey::Event(3, 42).id());
    assert_eq!(ll.meta[2].block, BlockKey::Event(3, 42).id());
}

#[test]
fn init_cleans_its_parts_and_omits_an_unknown_model() {
    let init = |runner: &str, model: Option<&str>| TurnStreamEvent::Init {
        runner: runner.to_string(),
        session_id: None,
        model: model.map(str::to_string),
    };
    // Codex's `thread.started` carries no model.
    assert_eq!(
        texts(&render(&[init("codex", None)], 80)),
        vec!["[init] runner=codex"]
    );
    assert_eq!(
        texts(&render(&[init("codex", Some("  "))], 80)),
        vec!["[init] runner=codex"]
    );
    assert_eq!(
        texts(&render(&[init("codex", Some("gpt-6"))], 80)),
        vec!["[init] runner=codex model=gpt-6"]
    );
    // ANSI, control characters and later lines never reach the header.
    let rows = texts(&render(
        &[init("\x1b[31mcodex\nzzz", Some("gpt\tx\x07"))],
        80,
    ));
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(
        rows[0].starts_with("[init] runner=codex model=gpt"),
        "{rows:?}"
    );
    assert!(!rows[0].contains(['\x1b', '\x07', '\n', '\t']), "{rows:?}");
    assert!(!rows[0].contains("zzz"), "{rows:?}");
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

#[test]
fn head_markers_count_hidden_lines_and_split_rows_separately() {
    // Width 40 behind the 4-cell body gutter leaves 36 cells: twelve 2-cell words per row, so
    // a 36-word line is exactly 3 rows.
    let ok = |output: String| result(Some("run"), None, &output, false);
    let long = repeat_word("ww", 36);
    let src = format!("a\nb\nc\n{long}\ne\nf");
    let rows = texts(&render(&[ok(src)], 40));
    // `a b c` and the first row of the long line fill the 4-row cap.
    assert_eq!(
        rows,
        vec![
            "[ok] run".to_string(),
            "    a".to_string(),
            "    b".to_string(),
            "    c".to_string(),
            format!("    {}", repeat_word("ww", 12)),
            "    … +2 more lines (+2 rows)".to_string(),
        ]
    );
    // Rows only: one 6-row line keeps 4.
    let rows = texts(&render(&[ok(repeat_word("ww", 72))], 40));
    assert_eq!(rows.len(), 1 + OK_OUTPUT_HEAD_ROWS + 1);
    assert_eq!(rows.last().unwrap(), "    … +2 more rows");
    // Singular row: one 5-row line keeps 4.
    let rows = texts(&render(&[ok(repeat_word("ww", 60))], 40));
    assert_eq!(rows.last().unwrap(), "    … +1 more row");
}

#[test]
fn edit_preview_overall_cap_counts_a_split_line_in_rows() {
    let lines = |prefix: &str, n: usize| {
        (0..n)
            .map(|i| format!("{prefix}{i}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    // Chunk 1 is 12 rows and `@@` the 13th. Chunk 2's 3-row old line is split by the overall
    // cap after 2 rows (at width 30, a preview row holds 24 cells: `wN wN wN wN wN wN`, so 18
    // words are 3 rows), and its new side is hidden whole.
    let chunk1 = json!({"old_string": lines("o", 5), "new_string": lines("n", 7)});
    let chunk2 = json!({"old_string": format!("a\n{}", words("w", 18)), "new_string": "z"});
    let ll = render(
        &[call("MultiEdit", "m", json!({"edits": [chunk1, chunk2]}))],
        30,
    );
    let rows = texts(&ll)[1..].to_vec();
    assert_eq!(rows.len(), PREVIEW_MAX_ROWS + 1, "{rows:?}");
    assert_eq!(rows[12], "    @@");
    assert_eq!(rows[13], "    - a");
    assert_eq!(rows[PREVIEW_MAX_ROWS], "    … +1 more line (+1 row)");
}

#[test]
fn chunk_separators_are_decor_and_only_sit_between_rendered_chunks() {
    let ll = render(
        &[call(
            "MultiEdit",
            "m",
            json!({"edits": [
                {"old_string": "a", "new_string": "b"},
                {"old_string": "c", "new_string": "d"}
            ]}),
        )],
        80,
    );
    let rows = texts(&ll);
    assert_eq!(
        rows[1..],
        ["    - a", "    + b", "    @@", "    - c", "    + d"]
    );
    assert!(ll.meta[3].decor);
    assert!(!copy_all(&ll).contains("@@"), "{:?}", copy_all(&ll));

    // An invalid or empty chunk renders nothing, and gets no separator before or after it.
    let ok = json!({"old_string": "a", "new_string": "b"});
    for edits in [
        json!(["not an object", ok.clone()]),
        json!([{}, ok.clone()]),
        json!([ok.clone(), {"file_path": "x"}]),
        json!([ok.clone(), 7]),
    ] {
        assert_eq!(
            preview("MultiEdit", json!({ "edits": edits })),
            vec!["    - a", "    + b"]
        );
    }
}
