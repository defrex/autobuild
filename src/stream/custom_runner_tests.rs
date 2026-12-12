//! Custom runner (`sh:`/`cmd:`/`sh+resume:`/`cmd+resume:`) `ab_event` NDJSON decoding.

use serde_json::json;
use tempfile::TempDir;

use super::*;

const PREFIXES: [&str; 4] = ["sh:x", "cmd:/x", "sh+resume:x", "cmd+resume:/x"];

fn usage(i: i64, o: i64, c: Option<i64>, t: i64) -> TurnUsage {
    TurnUsage {
        input_tokens: Some(i),
        output_tokens: Some(o),
        cached_tokens: c,
        total_tokens: Some(t),
    }
}

fn raw(line: &str) -> Vec<TurnStreamEvent> {
    vec![TurnStreamEvent::Raw {
        text: line.to_string(),
    }]
}

#[test]
fn custom_runner_ab_event_lines_parse_into_stream_events() {
    for runner in PREFIXES {
        let parse = |line: &str| parse_stdout_line(runner, line);

        assert_eq!(
            parse(r#"{"ab_event":"init","session_id":" sess-1 ","model":"p/m"}"#),
            vec![TurnStreamEvent::Init {
                runner: runner.to_string(),
                session_id: Some("sess-1".to_string()),
                model: Some("p/m".to_string()),
            }]
        );
        assert_eq!(
            parse(r#"{"ab_event":"init","session_id":"sess-2"}"#),
            vec![TurnStreamEvent::Init {
                runner: runner.to_string(),
                session_id: Some("sess-2".to_string()),
                model: None,
            }]
        );

        assert_eq!(
            parse(r#"{"ab_event":"text","text":"hello"}"#),
            vec![TurnStreamEvent::Text {
                text: "hello".to_string(),
                delta: false,
            }]
        );
        assert_eq!(
            parse(r#"{"ab_event":"text","text":"he","delta":true}"#),
            vec![TurnStreamEvent::Text {
                text: "he".to_string(),
                delta: true,
            }]
        );
        assert_eq!(parse(r#"{"ab_event":"text","text":""}"#), Vec::new());

        assert_eq!(
            parse(
                r#"{"ab_event":"tool_use","name":"bash","id":"c1","input":{"command":"ls"},"summary":"ls"}"#
            ),
            vec![TurnStreamEvent::ToolCall {
                name: "bash".to_string(),
                call_id: Some("c1".to_string()),
                input: Some(json!({"command": "ls"})),
                summary: Some("ls".to_string()),
            }]
        );
        assert_eq!(
            parse(r#"{"ab_event":"tool_use","name":"read"}"#),
            vec![TurnStreamEvent::ToolCall {
                name: "read".to_string(),
                call_id: None,
                input: None,
                summary: None,
            }]
        );

        assert_eq!(
            parse(
                r#"{"ab_event":"tool_result","name":"bash","id":"c1","output":"a\nb","is_error":true,"exit_code":2,"duration_ms":12}"#
            ),
            vec![TurnStreamEvent::ToolResult {
                name: Some("bash".to_string()),
                call_id: Some("c1".to_string()),
                output: Some("a\nb".to_string()),
                exit_code: Some(2),
                is_error: true,
                duration_ms: Some(12),
            }]
        );
        assert_eq!(
            parse(r#"{"ab_event":"tool_result","output":{"ok":true}}"#),
            vec![TurnStreamEvent::ToolResult {
                name: None,
                call_id: None,
                output: Some(r#"{"ok":true}"#.to_string()),
                exit_code: None,
                is_error: false,
                duration_ms: None,
            }]
        );

        assert_eq!(
            parse(
                r#"{"ab_event":"usage","input_tokens":10,"output_tokens":5,"cached_tokens":3,"total_tokens":15}"#
            ),
            vec![TurnStreamEvent::Usage {
                usage: usage(10, 5, Some(3), 15),
                final_total: false,
                message_id: None,
            }]
        );
        assert_eq!(
            parse(r#"{"ab_event":"usage","input_tokens":10,"output_tokens":5,"final":true}"#),
            vec![TurnStreamEvent::Usage {
                usage: usage(10, 5, None, 15),
                final_total: true,
                message_id: None,
            }]
        );

        // Leading whitespace and a trailing CR are tolerated.
        assert_eq!(
            parse("  {\"ab_event\":\"text\",\"text\":\"x\"}\r"),
            vec![TurnStreamEvent::Text {
                text: "x".to_string(),
                delta: false,
            }]
        );
    }
}

#[test]
fn custom_runner_ab_event_malformed_or_unknown_falls_back_to_raw() {
    let malformed = [
        r#"{"ab_event":"text","text":"unterminated"#,
        r#"[{"ab_event":"text","text":"x"}]"#,
        r#"{"text":"no envelope"}"#,
        r#"{"ab_event":7,"text":"x"}"#,
        r#"{"ab_event":"thinking","text":"x"}"#,
        r#"{"ab_event":"init","session_id":"   "}"#,
        r#"{"ab_event":"init"}"#,
        r#"{"ab_event":"init","session_id":5}"#,
        r#"{"ab_event":"text"}"#,
        r#"{"ab_event":"text","text":5}"#,
        r#"{"ab_event":"text","text":"x","delta":"yes"}"#,
        r#"{"ab_event":"tool_use","input":{}}"#,
        r#"{"ab_event":"tool_use","name":""}"#,
        r#"{"ab_event":"tool_use","name":"bash","summary":5}"#,
        r#"{"ab_event":"tool_result","is_error":"no"}"#,
        r#"{"ab_event":"tool_result","exit_code":"1"}"#,
        r#"{"ab_event":"tool_result","duration_ms":-1}"#,
        r#"{"ab_event":"usage"}"#,
        r#"{"ab_event":"usage","input_tokens":"10"}"#,
        r#"{"ab_event":"usage","input_tokens":1,"final":"yes"}"#,
    ];
    for runner in PREFIXES {
        for line in malformed {
            assert_eq!(
                parse_stdout_line(runner, line),
                raw(line),
                "{runner}: {line}"
            );
        }
        // Plain text and the legacy marker are unchanged.
        assert_eq!(parse_stdout_line(runner, "hello"), raw("hello"));
        assert_eq!(
            parse_stdout_line(runner, "ab-session-id: legacy-1"),
            vec![TurnStreamEvent::Init {
                runner: runner.to_string(),
                session_id: Some("legacy-1".to_string()),
                model: None,
            }]
        );
    }

    // Built-in runners never decode the custom envelope.
    let line = r#"{"ab_event":"text","text":"hello"}"#;
    for builtin in ["claude", "agy", "codex"] {
        assert!(
            !parse_stdout_line(builtin, line)
                .iter()
                .any(|e| matches!(e, TurnStreamEvent::Text { .. })),
            "{builtin} must not decode ab_event"
        );
    }
}

#[test]
fn custom_runner_null_input_and_output_map_to_none() {
    assert_eq!(
        parse_stdout_line(
            "cmd:/x",
            r#"{"ab_event":"tool_use","name":"bash","input":null,"id":null,"summary":null}"#
        ),
        vec![TurnStreamEvent::ToolCall {
            name: "bash".to_string(),
            call_id: None,
            input: None,
            summary: None,
        }]
    );
    assert_eq!(
        parse_stdout_line(
            "cmd:/x",
            r#"{"ab_event":"tool_result","name":null,"output":null,"exit_code":null,"is_error":null,"duration_ms":null}"#
        ),
        vec![TurnStreamEvent::ToolResult {
            name: None,
            call_id: None,
            output: None,
            exit_code: None,
            is_error: false,
            duration_ms: None,
        }]
    );
    assert_eq!(
        parse_stdout_line(
            "sh:x",
            r#"{"ab_event":"init","session_id":"s","model":null}"#
        ),
        vec![TurnStreamEvent::Init {
            runner: "sh:x".to_string(),
            session_id: Some("s".to_string()),
            model: None,
        }]
    );
}

#[test]
fn custom_runner_usage_events_sum_backfill_and_final_overrides() {
    let runner = "cmd+resume:/x";
    let increments = [
        r#"{"ab_event":"usage","input_tokens":100,"output_tokens":20,"cached_tokens":5,"total_tokens":125}"#,
        // No total: backfilled per event to input + output = 33.
        r#"{"ab_event":"usage","input_tokens":30,"output_tokens":3}"#,
    ];
    assert_eq!(
        extract_usage_from_lines(runner, increments),
        usage(130, 23, Some(5), 158)
    );

    let with_final = [
        increments[0],
        increments[1],
        r#"{"ab_event":"usage","input_tokens":1000,"output_tokens":200,"cached_tokens":50,"total_tokens":1200,"final":true}"#,
        r#"{"ab_event":"usage","input_tokens":1,"output_tokens":1}"#,
    ];
    assert_eq!(
        extract_usage_from_lines(runner, with_final),
        usage(1000, 200, Some(50), 1200)
    );
}

#[test]
fn custom_runner_transcript_roundtrip_reads_events_and_usage() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("turn.log");
    let content = concat!(
        "# Autobuild Turn Transcript\n",
        "format: v2\n",
        "turn_id: t1\n",
        "runner: cmd+resume:/x\n",
        "started: 2026-01-01T00:00:00Z\n",
        "=== STREAM ===\n",
        "out| {\"ab_event\":\"init\",\"session_id\":\"pi-sess-1\"}\n",
        "out| {\"ab_event\":\"tool_use\",\"name\":\"bash\",\"id\":\"c1\",\"input\":{\"command\":\"ls\"},\"summary\":\"ls\"}\n",
        "err| some warning\n",
        "out| {\"ab_event\":\"tool_result\",\"name\":\"bash\",\"id\":\"c1\",\"output\":\"ok\",\"duration_ms\":12}\n",
        "out+ {\"ab_event\":\"text\",",
        "\n",
        "out| \"text\":\"done\"}\n",
        "out| {\"ab_event\":\"usage\",\"input_tokens\":10,\"output_tokens\":2,\"cached_tokens\":1,\"total_tokens\":12}\n",
        "out| plain line\n",
        "=== FOOTER ===\n",
        "exit_code: 0 timed_out=false duration_ms=10\n",
        "ended: 2026-01-01T00:00:01Z\n",
    );
    std::fs::write(&path, content).unwrap();

    let (events, _) = read_transcript_events_from_offset(&path, "cmd+resume:/x", 0).unwrap();
    assert_eq!(
        events,
        vec![
            TurnStreamEvent::Init {
                runner: "cmd+resume:/x".to_string(),
                session_id: Some("pi-sess-1".to_string()),
                model: None,
            },
            TurnStreamEvent::ToolCall {
                name: "bash".to_string(),
                call_id: Some("c1".to_string()),
                input: Some(json!({"command": "ls"})),
                summary: Some("ls".to_string()),
            },
            TurnStreamEvent::Stderr {
                text: "some warning".to_string(),
            },
            TurnStreamEvent::ToolResult {
                name: Some("bash".to_string()),
                call_id: Some("c1".to_string()),
                output: Some("ok".to_string()),
                exit_code: None,
                is_error: false,
                duration_ms: Some(12),
            },
            TurnStreamEvent::Text {
                text: "done".to_string(),
                delta: false,
            },
            TurnStreamEvent::Usage {
                usage: usage(10, 2, Some(1), 12),
                final_total: false,
                message_id: None,
            },
            TurnStreamEvent::Raw {
                text: "plain line".to_string(),
            },
        ]
    );
    assert_eq!(
        extract_usage_from_transcript(&path, "cmd+resume:/x").unwrap(),
        usage(10, 2, Some(1), 12)
    );
    assert_eq!(
        read_transcript_session_id(&path, "cmd+resume:/x").unwrap(),
        Some("pi-sess-1".to_string())
    );
}
