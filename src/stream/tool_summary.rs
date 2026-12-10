//! Deterministic one-line `ToolCall.summary` derivation (runtime.md §2).
//!
//! Runners rarely put a human-readable summary on the wire, so [`super::parse_stdout_line`]
//! passes every parsed batch through [`fill_tool_call_summaries`], which derives one from the
//! tool `name` and `input` whenever the summary is absent or blank. Wire summaries win.

use serde_json::{Map, Value};

use super::TurnStreamEvent;

/// Upper bound (in chars) on a derived summary; longer values end in `…`.
const TOOL_SUMMARY_MAX_CHARS: usize = 200;
/// Per-value cap (in chars) in the key/value fallback preview.
const FALLBACK_VALUE_MAX_CHARS: usize = 60;
/// Maximum number of `key=value` fields in the fallback preview.
const FALLBACK_MAX_FIELDS: usize = 4;
/// Number of codex `file_change` entries listed before `+N more`.
const FILE_CHANGE_MAX_LISTED: usize = 3;

const SHELL_TOOLS: &[&str] = &[
    "bash",
    "shell",
    "run_command",
    "command_execution",
    "exec_command",
    "local_shell",
    "run_shell_command",
    "run_terminal_cmd",
];
const FILE_TOOLS: &[&str] = &[
    "read",
    "edit",
    "write",
    "multiedit",
    "notebookedit",
    "read_file",
    "edit_file",
    "write_file",
    "write_to_file",
    "create_file",
    "view_file",
    "replace_file_content",
    "multi_replace_file_content",
    "ls",
    "list_dir",
];
const SEARCH_TOOLS: &[&str] = &[
    "grep",
    "glob",
    "grep_search",
    "find_by_name",
    "search",
    "search_files",
    "codebase_search",
    "file_search",
];

const COMMAND_KEYS: &[&str] = &["command", "CommandLine", "cmd"];
const FILE_PATH_KEYS: &[&str] = &[
    "file_path",
    "notebook_path",
    "path",
    "Path",
    "TargetFile",
    "AbsolutePath",
    "DirectoryPath",
];
const SEARCH_PATTERN_KEYS: &[&str] = &["pattern", "Pattern", "query", "Query", "regex"];
const SEARCH_PATH_KEYS: &[&str] = &[
    "path",
    "Path",
    "SearchPath",
    "SearchDirectory",
    "DirectoryPath",
];

/// Fills `summary` on every [`TurnStreamEvent::ToolCall`] whose summary is absent or blank.
pub(super) fn fill_tool_call_summaries(events: &mut [TurnStreamEvent]) {
    for event in events {
        if let TurnStreamEvent::ToolCall {
            name,
            input,
            summary,
            ..
        } = event
            && summary.as_deref().is_none_or(|s| s.trim().is_empty())
        {
            *summary = derive_tool_summary(name, input.as_ref());
        }
    }
}

/// Derives a concise one-line summary from a tool's `name` and `input`, or `None` when the
/// input carries nothing worth showing.
pub(crate) fn derive_tool_summary(name: &str, input: Option<&Value>) -> Option<String> {
    let lname = name.to_ascii_lowercase();
    let obj = input.and_then(Value::as_object);
    let specific = if lname == "file_change" {
        return file_change_summary(input?);
    } else if SHELL_TOOLS.contains(&lname.as_str()) {
        obj.and_then(shell_summary)
    } else if FILE_TOOLS.contains(&lname.as_str()) {
        obj.and_then(file_summary)
    } else if SEARCH_TOOLS.contains(&lname.as_str()) {
        obj.and_then(search_summary)
    } else {
        None
    };
    specific.or_else(|| fallback_summary(input?))
}

fn shell_summary(obj: &Map<String, Value>) -> Option<String> {
    let value = COMMAND_KEYS.iter().find_map(|k| obj.get(*k))?;
    let command = match value {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .map(|p| p.as_str())
            .collect::<Option<Vec<_>>>()?
            .join(" "),
        _ => return None,
    };
    one_line_summary(&command)
}

fn file_summary(obj: &Map<String, Value>) -> Option<String> {
    let path = first_nonblank_str(obj, FILE_PATH_KEYS)?;
    let range = line_range(obj).map(|r| format!(":{r}")).unwrap_or_default();
    one_line_summary(&format!("{path}{range}"))
}

/// `S-E`, `S-` or `1-E` from `StartLine`/`EndLine` (or `start_line`/`end_line`), else from
/// Claude's 1-based `offset`/`limit`. Only positive integers count.
fn line_range(obj: &Map<String, Value>) -> Option<String> {
    let start = positive_int(obj, &["StartLine", "start_line"]);
    let end = positive_int(obj, &["EndLine", "end_line"]);
    if start.is_some() || end.is_some() {
        return Some(format!(
            "{}-{}",
            start.unwrap_or(1),
            end.map(|e| e.to_string()).unwrap_or_default()
        ));
    }
    let offset = positive_int(obj, &["offset"]);
    let limit = positive_int(obj, &["limit"]);
    match (offset, limit) {
        (Some(o), Some(l)) => Some(format!("{o}-{}", o.saturating_add(l - 1))),
        (Some(o), None) => Some(format!("{o}-")),
        (None, Some(l)) => Some(format!("1-{l}")),
        (None, None) => None,
    }
}

fn positive_int(obj: &Map<String, Value>, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .find_map(|k| obj.get(*k))
        .and_then(Value::as_u64)
        .filter(|n| *n >= 1)
}

fn search_summary(obj: &Map<String, Value>) -> Option<String> {
    let pattern = first_nonblank_str(obj, SEARCH_PATTERN_KEYS);
    let path = first_nonblank_str(obj, SEARCH_PATH_KEYS);
    let text = match (pattern, path) {
        (Some(pat), Some(path)) => format!("{pat} in {path}"),
        (Some(pat), None) => pat.to_string(),
        (None, Some(path)) => path.to_string(),
        (None, None) => return None,
    };
    one_line_summary(&text)
}

/// Codex `file_change`: `<kind> <path>` for the first few valid entries, then `+N more`.
fn file_change_summary(input: &Value) -> Option<String> {
    let changes = match input {
        Value::Array(arr) => arr,
        Value::Object(obj) => obj.get("changes")?.as_array()?,
        _ => return None,
    };
    let rendered: Vec<String> = changes
        .iter()
        .filter_map(|change| {
            let path = change
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|p| !p.is_empty())?;
            let kind = change
                .get("kind")
                .and_then(|k| k.as_str().or_else(|| k.get("type").and_then(Value::as_str)))
                .map(str::trim)
                .filter(|k| !k.is_empty());
            Some(match kind {
                Some(kind) => format!("{kind} {path}"),
                None => path.to_string(),
            })
        })
        .collect();
    if rendered.is_empty() {
        return None;
    }
    let mut text = rendered[..rendered.len().min(FILE_CHANGE_MAX_LISTED)].join(", ");
    if rendered.len() > FILE_CHANGE_MAX_LISTED {
        text.push_str(&format!(
            ", +{} more",
            rendered.len() - FILE_CHANGE_MAX_LISTED
        ));
    }
    one_line_summary(&text)
}

/// A string input verbatim, or a sorted `key=value` preview of an object's non-blank top-level
/// scalar fields.
fn fallback_summary(input: &Value) -> Option<String> {
    match input {
        Value::String(s) => one_line_summary(s),
        Value::Object(obj) => {
            let mut keys: Vec<&String> = obj.keys().collect();
            keys.sort();
            let fields: Vec<String> = keys
                .into_iter()
                .filter_map(|k| {
                    let value = match &obj[k] {
                        Value::String(s) => one_line_summary(s)?,
                        Value::Number(n) => n.to_string(),
                        Value::Bool(b) => b.to_string(),
                        _ => return None,
                    };
                    Some(format!(
                        "{k}={}",
                        truncate_chars(&value, FALLBACK_VALUE_MAX_CHARS)
                    ))
                })
                .take(FALLBACK_MAX_FIELDS)
                .collect();
            if fields.is_empty() {
                None
            } else {
                one_line_summary(&fields.join(" "))
            }
        }
        _ => None,
    }
}

fn first_nonblank_str<'a>(obj: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .filter_map(|k| obj.get(*k).and_then(Value::as_str))
        .map(str::trim)
        .find(|s| !s.is_empty())
}

/// Collapses whitespace runs (including newlines) to one space, trims, and bounds the result to
/// [`TOOL_SUMMARY_MAX_CHARS`]. Empty results are `None`.
fn one_line_summary(s: &str) -> Option<String> {
    let collapsed = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        None
    } else {
        Some(truncate_chars(&collapsed, TOOL_SUMMARY_MAX_CHARS))
    }
}

/// Truncates on a char boundary to at most `max` chars, the last being `…` when cut.
fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::parse_stdout_line;
    use super::*;

    fn summary(name: &str, input: Value) -> Option<String> {
        derive_tool_summary(name, Some(&input))
    }

    /// The `summary` of every `ToolCall` that `runner` parses out of `line`.
    fn parsed_summaries(runner: &str, line: &str) -> Vec<Option<String>> {
        parse_stdout_line(runner, line)
            .into_iter()
            .filter_map(|e| match e {
                TurnStreamEvent::ToolCall { summary, .. } => Some(summary),
                _ => None,
            })
            .collect()
    }

    fn claude_tool_use(name: &str, input: Value) -> String {
        json!({
            "type": "assistant",
            "message": {"content": [{"type": "tool_use", "id": "tu_1", "name": name, "input": input}]}
        })
        .to_string()
    }

    fn s(v: &str) -> Option<String> {
        Some(v.to_string())
    }

    #[test]
    fn tool_summary_claude_shapes() {
        let cases: Vec<(&str, Value, Option<String>)> = vec![
            (
                "Bash",
                json!({"command": "cargo test\n  --all"}),
                s("cargo test --all"),
            ),
            (
                "Read",
                json!({"file_path": "src/a.rs", "offset": 10, "limit": 50}),
                s("src/a.rs:10-59"),
            ),
            ("Read", json!({"file_path": "src/a.rs"}), s("src/a.rs")),
            (
                "Read",
                json!({"file_path": "src/a.rs", "offset": 7}),
                s("src/a.rs:7-"),
            ),
            (
                "Read",
                json!({"file_path": "src/a.rs", "limit": 20}),
                s("src/a.rs:1-20"),
            ),
            // Non-positive or non-integer bounds are ignored, never an inverted range.
            (
                "Read",
                json!({"file_path": "src/a.rs", "offset": 10, "limit": 0}),
                s("src/a.rs:10-"),
            ),
            (
                "Read",
                json!({"file_path": "src/a.rs", "offset": -3, "limit": "x"}),
                s("src/a.rs"),
            ),
            (
                "Read",
                json!({"file_path": "a", "offset": u64::MAX, "limit": u64::MAX}),
                Some(format!("a:{}-{}", u64::MAX, u64::MAX)),
            ),
            (
                "Edit",
                json!({"file_path": "src/b.rs", "old_string": "x", "new_string": "y"}),
                s("src/b.rs"),
            ),
            (
                "Write",
                json!({"file_path": "src/c.rs", "content": "fn x() {}"}),
                s("src/c.rs"),
            ),
            (
                "MultiEdit",
                json!({"file_path": "src/d.rs", "edits": []}),
                s("src/d.rs"),
            ),
            (
                "NotebookEdit",
                json!({"notebook_path": "n.ipynb", "new_source": "x"}),
                s("n.ipynb"),
            ),
            ("LS", json!({"path": "/repo/src"}), s("/repo/src")),
            (
                "Grep",
                json!({"pattern": "fn main", "path": "src"}),
                s("fn main in src"),
            ),
            ("Glob", json!({"pattern": "**/*.rs"}), s("**/*.rs")),
            (
                "WebFetch",
                json!({"url": "https://example.com", "prompt": "summarize\nthis"}),
                s("prompt=summarize this url=https://example.com"),
            ),
            (
                "TodoWrite",
                json!({"todos": [{"content": "a", "status": "pending"}]}),
                None,
            ),
            ("Bash", json!({}), None),
            ("Task", json!({}), None),
            // A shell tool without a command key falls back to the scalar preview.
            (
                "Bash",
                json!({"description": "list"}),
                s("description=list"),
            ),
            // A file tool without a path falls back too.
            ("Read", json!({"offset": 3}), s("offset=3")),
        ];
        for (name, input, expected) in cases {
            assert_eq!(
                parsed_summaries("claude", &claude_tool_use(name, input.clone())),
                vec![expected.clone()],
                "{name} {input}"
            );
            assert_eq!(summary(name, input.clone()), expected, "{name} {input}");
        }

        // No input at all.
        assert_eq!(derive_tool_summary("Bash", None), None);
        assert_eq!(derive_tool_summary("Bash", Some(&Value::Null)), None);

        // Very long commands are bounded to TOOL_SUMMARY_MAX_CHARS, ending in `…`.
        let long = summary("Bash", json!({"command": "x".repeat(1000)})).unwrap();
        assert_eq!(long.chars().count(), TOOL_SUMMARY_MAX_CHARS);
        assert!(long.ends_with('…'));
        // Truncation respects char boundaries for multi-byte input.
        let multi = summary("Bash", json!({"command": "λ".repeat(500)})).unwrap();
        assert_eq!(multi.chars().count(), TOOL_SUMMARY_MAX_CHARS);
    }

    #[test]
    fn tool_summary_agy_shapes() {
        let step = |tool_info: Value| {
            json!({
                "event": "step_update",
                "step_update": {"step_index": 3, "step_type": "tool", "state": "ACTIVE", "tool_info": tool_info}
            })
            .to_string()
        };
        let cases: Vec<(Value, Option<String>)> = vec![
            (
                json!({"name": "run_command", "parameters": {"CommandLine": "cargo build", "Cwd": "/r"}}),
                s("cargo build"),
            ),
            (
                json!({"name": "view_file", "parameters": {"AbsolutePath": "/r/a.rs", "StartLine": 5, "EndLine": 9}}),
                s("/r/a.rs:5-9"),
            ),
            (
                json!({"name": "view_file", "parameters": {"AbsolutePath": "/r/a.rs", "StartLine": 5}}),
                s("/r/a.rs:5-"),
            ),
            (
                json!({"name": "view_file", "parameters": {"AbsolutePath": "/r/a.rs", "EndLine": 9}}),
                s("/r/a.rs:1-9"),
            ),
            (
                json!({"name": "view_file", "parameters": {"AbsolutePath": "/r/a.rs", "StartLine": 0, "EndLine": -1}}),
                s("/r/a.rs"),
            ),
            (
                json!({"name": "replace_file_content", "parameters": {"TargetFile": "/r/b.rs", "ReplacementChunks": []}}),
                s("/r/b.rs"),
            ),
            (
                json!({"name": "multi_replace_file_content", "parameters": {"TargetFile": "/r/c.rs"}}),
                s("/r/c.rs"),
            ),
            (
                json!({"name": "write_to_file", "parameters": {"TargetFile": "/r/d.rs", "CodeContent": "x"}}),
                s("/r/d.rs"),
            ),
            (
                json!({"name": "list_dir", "parameters": {"DirectoryPath": "/r/src"}}),
                s("/r/src"),
            ),
            (
                json!({"name": "grep_search", "parameters": {"Query": "TODO", "SearchPath": "/r"}}),
                s("TODO in /r"),
            ),
            (
                json!({"name": "find_by_name", "parameters": {"Pattern": "*.rs", "SearchDirectory": "/r/src"}}),
                s("*.rs in /r/src"),
            ),
            // A wire summary wins over parameters; a blank one is replaced.
            (
                json!({"name": "run_command", "summary": "Build it", "parameters": {"CommandLine": "cargo build"}}),
                s("Build it"),
            ),
            (
                json!({"name": "run_command", "summary": "  ", "parameters": {"CommandLine": "cargo build"}}),
                s("cargo build"),
            ),
            (json!({"name": "browser"}), None),
        ];
        for (tool_info, expected) in cases {
            assert_eq!(
                parsed_summaries("agy", &step(tool_info.clone())),
                vec![expected],
                "{tool_info}"
            );
        }
    }

    #[test]
    fn tool_summary_codex_shapes() {
        let file_change = |changes: Value| {
            json!({
                "type": "item.started",
                "item": {"id": "item_1", "type": "file_change", "changes": changes, "status": "in_progress"}
            })
            .to_string()
        };
        let cases: Vec<(Value, Option<String>)> = vec![
            (
                json!([{"path": "a.rs", "kind": "update"}, {"path": "b.rs", "kind": "add"}]),
                s("update a.rs, add b.rs"),
            ),
            (
                json!([
                    {"path": "1.rs", "kind": "add"},
                    {"path": "2.rs", "kind": "add"},
                    {"path": "3.rs", "kind": "add"},
                    {"path": "4.rs", "kind": "add"},
                    {"path": "5.rs", "kind": "add"}
                ]),
                s("add 1.rs, add 2.rs, add 3.rs, +2 more"),
            ),
            (
                json!([{"path": "gone.rs", "kind": {"type": "delete"}}, {"path": "bare.rs"}]),
                s("delete gone.rs, bare.rs"),
            ),
            // `+N more` counts only entries with a usable path.
            (
                json!([
                    {"path": "1.rs"},
                    {"path": ""},
                    {"kind": "add"},
                    {"path": "2.rs"},
                    {"path": "3.rs"},
                    {"path": "4.rs"}
                ]),
                s("1.rs, 2.rs, 3.rs, +1 more"),
            ),
            (
                json!([{"path": "1.rs"}, {"path": " "}, {"path": "2.rs"}, {"path": "3.rs"}]),
                s("1.rs, 2.rs, 3.rs"),
            ),
            (json!([]), None),
            (json!([{"kind": "add"}]), None),
        ];
        for (changes, expected) in cases {
            assert_eq!(
                parsed_summaries("codex", &file_change(changes.clone())),
                vec![expected],
                "{changes}"
            );
        }
        // An object wrapping `changes` is accepted too.
        assert_eq!(
            summary(
                "file_change",
                json!({"changes": [{"path": "x.rs", "kind": "update"}]})
            ),
            s("update x.rs")
        );

        // Parser-set summaries are kept.
        assert_eq!(
            parsed_summaries(
                "codex",
                r#"{"type":"item.started","item":{"id":"c1","type":"command_execution","command":"bash -lc 'ls -la'","status":"in_progress"}}"#
            ),
            vec![s("bash -lc 'ls -la'")]
        );
        assert_eq!(
            parsed_summaries(
                "codex",
                r#"{"type":"item.started","item":{"id":"m1","type":"mcp_tool_call","server":"ab","tool":"msg_post","arguments":{"channel":"x"}}}"#
            ),
            vec![s("ab:msg_post")]
        );
        // Without a server, an MCP call falls back to its arguments preview.
        assert_eq!(
            parsed_summaries(
                "codex",
                r#"{"type":"item.started","item":{"id":"m1","type":"mcp_tool_call","tool":"msg_post","arguments":{"channel":"x"}}}"#
            ),
            vec![s("channel=x")]
        );
        // codex `local_shell` style argv arrays are joined.
        assert_eq!(
            summary("local_shell", json!({"command": ["bash", "-lc", "ls"]})),
            s("bash -lc ls")
        );
    }

    #[test]
    fn tool_summary_ab_event() {
        let runner = "cmd+resume:/x";
        assert_eq!(
            parsed_summaries(
                runner,
                r#"{"ab_event":"tool_use","name":"bash","input":{"command":"ls -la"}}"#
            ),
            vec![s("ls -la")]
        );
        assert_eq!(
            parsed_summaries(
                runner,
                r#"{"ab_event":"tool_use","name":"bash","input":{"command":"ls -la"},"summary":"x"}"#
            ),
            vec![s("x")]
        );
        assert_eq!(
            parsed_summaries(
                runner,
                r#"{"ab_event":"tool_use","name":"bash","input":{"command":"ls -la"},"summary":""}"#
            ),
            vec![s("ls -la")]
        );
        assert_eq!(
            parsed_summaries(runner, r#"{"ab_event":"tool_use","name":"read"}"#),
            vec![None]
        );
    }

    #[test]
    fn fallback_preview_is_sorted_bounded_and_skips_blank_values() {
        assert_eq!(
            summary(
                "mcp__x__y",
                json!({
                    "zeta": "z",
                    "alpha": "a\n\n  b",
                    "blank": "   ",
                    "nested": {"k": 1},
                    "list": [1],
                    "none": null,
                    "flag": true,
                    "n": 3,
                    "extra": "e"
                })
            ),
            // Sorted: alpha, blank(skipped), extra, flag, list(skipped), n, ... → first 4 kept.
            s("alpha=a b extra=e flag=true n=3")
        );
        let long = summary("other", json!({"k": "v".repeat(100)})).unwrap();
        assert_eq!(
            long,
            format!("k={}…", "v".repeat(FALLBACK_VALUE_MAX_CHARS - 1))
        );
        assert_eq!(
            summary("other", json!("  a\tplain  string ")),
            s("a plain string")
        );
        assert_eq!(summary("other", json!("   ")), None);
        assert_eq!(summary("other", json!([1, 2])), None);
        assert_eq!(summary("other", json!(42)), None);
    }
}
