//! Hook event catalog, classification of journal rows, the event filter, and the v1 envelope
//! (runtime.md §1 "Command hooks").

use serde::Serialize;
use serde_json::Value;

use crate::board::briefing::briefing_needs_input;
use crate::board::hooks::BoardEvent;

/// Every event name a hook can receive (`<noun>.<verb>`).
pub const HOOK_EVENT_CATALOG: &[&str] = &[
    "message.general",
    "message.intake",
    "message.merges",
    "message.escalations",
    "message.build",
    "message.other",
    "briefing.needs_input",
    "briefing.updated",
    "briefing.cleared",
    "build.started",
    "build.active",
    "build.waiting",
    "build.blocked",
    "build.ready_to_merge",
    "build.merged",
    "build.aborted",
    "build.stage_changed",
    "build.orphaned",
    "director.failover",
    "director.gave_up",
];

/// The events a hook without `events` receives.
pub const DEFAULT_EVENT_FILTER: &[&str] = &[
    "message.escalations",
    "briefing.needs_input",
    "build.merged",
    "build.aborted",
    "director.failover",
    "director.gave_up",
    "build.orphaned",
];

/// Glob match: `*` matches any run of characters (dots included), `?` exactly one character;
/// everything else is literal.
pub fn glob_match(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    let (mut pi, mut ni) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    while ni < n.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ni));
            pi += 1;
        } else if let Some((sp, sn)) = star {
            pi = sp + 1;
            ni = sn + 1;
            star = Some((sp, sn + 1));
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Whether `pattern` matches at least one catalog name (config validation).
pub fn glob_matches_catalog(pattern: &str) -> bool {
    HOOK_EVENT_CATALOG.iter().any(|n| glob_match(pattern, n))
}

/// A hook's subscription: its `events` globs, or the default filter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventFilter {
    globs: Option<Vec<String>>,
}

impl EventFilter {
    pub fn new(events: Option<&[String]>) -> Self {
        Self {
            globs: events.map(<[String]>::to_vec),
        }
    }

    pub fn matches(&self, event: &str) -> bool {
        match &self.globs {
            Some(globs) => globs.iter().any(|g| glob_match(g, event)),
            None => DEFAULT_EVENT_FILTER.contains(&event),
        }
    }
}

fn catalog_name(name: &str) -> Option<&'static str> {
    HOOK_EVENT_CATALOG.iter().copied().find(|n| *n == name)
}

fn str_field<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

/// The catalog event a journal row is, or `None` for a row this release does not deliver.
/// `build_id` is the row's `board_events.build_id`; for a message the trigger fills it from the
/// channel's stored build link, so a build channel is recognized under any name (ADR 028).
pub fn classify(source: &str, build_id: Option<&str>, payload: &Value) -> Option<&'static str> {
    match source {
        "message" => {
            let channel = str_field(payload, "channel")?;
            Some(match channel {
                "general" => "message.general",
                "intake" => "message.intake",
                "merges" => "message.merges",
                "escalations" => "message.escalations",
                _ if build_id.is_some() => "message.build",
                _ => "message.other",
            })
        }
        "briefing" => {
            let text = str_field(payload, "text").unwrap_or("");
            Some(if text.trim().is_empty() {
                "briefing.cleared"
            } else if briefing_needs_input(text) {
                "briefing.needs_input"
            } else {
                "briefing.updated"
            })
        }
        "build_insert" => Some("build.started"),
        "build_stage" => Some("build.stage_changed"),
        "build_status" => catalog_name(&format!("build.{}", str_field(payload, "to")?)),
        "build_orphaned" => Some("build.orphaned"),
        "director_failover" => Some("director.failover"),
        "director_gave_up" => Some("director.gave_up"),
        _ => None,
    }
}

/// The envelope's one-line `title`, a pure function of the event name and snapshot.
pub fn title(event: &str, payload: &Value) -> String {
    let slug = payload
        .get("build")
        .and_then(|b| b.get("slug"))
        .and_then(Value::as_str)
        .unwrap_or("?");
    let build = |what: &str| format!("Build `{slug}` {what}");
    match event {
        e if e.starts_with("message.") => format!(
            "{} posted in #{}",
            str_field(payload, "author").unwrap_or("?"),
            str_field(payload, "channel").unwrap_or("?")
        ),
        "briefing.needs_input" => "Briefing needs your input".to_string(),
        "briefing.updated" => "Briefing updated".to_string(),
        "briefing.cleared" => "Briefing cleared".to_string(),
        "build.started" => build("started"),
        "build.stage_changed" => build(&format!(
            "stage {} → {}",
            str_field(payload, "from").unwrap_or("?"),
            str_field(payload, "to").unwrap_or("?")
        )),
        "build.ready_to_merge" => build("is ready to merge"),
        "build.orphaned" => build("looks orphaned"),
        "director.failover" => "Director failing over to its fallback runner".to_string(),
        "director.gave_up" => "Director gave up after failing".to_string(),
        e => match e.strip_prefix("build.") {
            Some(status @ ("merged" | "aborted" | "blocked")) => build(status),
            Some(status) => build(&format!("is {status}")),
            None => e.to_string(),
        },
    }
}

/// Envelope v1, identical for every hook.
#[derive(Debug, Clone, Serialize)]
pub struct Envelope<'a> {
    pub v: u8,
    pub seq: i64,
    pub event: &'a str,
    pub at: &'a str,
    pub title: String,
    pub repo_root: &'a str,
    pub build: Value,
    pub ticket: Value,
    pub data: Value,
}

/// Builds the envelope of `row` (classified as `event`).
pub fn envelope<'a>(row: &'a BoardEvent, event: &'a str, repo_root: &'a str) -> Envelope<'a> {
    let mut data = match &row.payload {
        Value::Object(map) => map.clone(),
        _ => serde_json::Map::new(),
    };
    let build = data.remove("build").unwrap_or(Value::Null);
    let ticket = data.remove("ticket").unwrap_or(Value::Null);
    Envelope {
        v: 1,
        seq: row.id,
        event,
        at: &row.created_at,
        title: title(event, &row.payload),
        repo_root,
        build,
        ticket,
        data: Value::Object(data),
    }
}

/// The envelope as one JSON line (with a trailing newline), as written to a hook's stdin.
pub fn envelope_line(env: &Envelope<'_>) -> Vec<u8> {
    let mut line = serde_json::to_vec(env).unwrap_or_else(|_| b"{}".to_vec());
    line.push(b'\n');
    line
}

pub fn profile_line(env: &Envelope<'_>, child: &crate::context::Child) -> Vec<u8> {
    let mut value = serde_json::json!(env);
    value["board_id"] = serde_json::json!(child.id);
    value["board_state"] = serde_json::json!(child.state);
    value["repo"] = serde_json::json!(child.checkout.as_ref().map(|(name, _)| name));
    value["repo_root"] = serde_json::json!(child.checkout.as_ref().map(|(_, root)| root));
    let mut line = value.to_string().into_bytes();
    line.push(b'\n');
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn glob_cases() {
        assert!(glob_match("*", "build.merged"));
        assert!(glob_match("build.*", "build.stage_changed"));
        assert!(glob_match("*.merged", "build.merged"));
        assert!(glob_match("build.?erged", "build.merged"));
        assert!(glob_match("message.*s", "message.escalations"));
        assert!(glob_match("b*d.m*", "build.merged"));
        assert!(!glob_match("build.merge", "build.merged"));
        assert!(!glob_match("build.?", "build.merged"));
        assert!(!glob_match("build", "build.merged"));
        assert!(glob_match("**", ""));
        assert!(!glob_match("?", ""));
        assert!(glob_match("[x]", "[x]"), "brackets are literal");
        assert!(glob_matches_catalog("build.*"));
        assert!(glob_matches_catalog("*"));
        assert!(!glob_matches_catalog("build.merge"));
        assert!(!glob_matches_catalog("ticket.*"));
    }

    #[test]
    fn default_filter_has_seven_catalog_names() {
        assert_eq!(DEFAULT_EVENT_FILTER.len(), 7);
        for name in DEFAULT_EVENT_FILTER {
            assert!(HOOK_EVENT_CATALOG.contains(name), "{name}");
        }
        let f = EventFilter::new(None);
        assert!(f.matches("build.merged"));
        assert!(!f.matches("message.general"));
        let globs = vec!["message.*".to_string()];
        let f = EventFilter::new(Some(&globs));
        assert!(f.matches("message.general"));
        assert!(!f.matches("build.merged"));
    }

    #[test]
    fn classify_messages_by_channel() {
        for (channel, want) in [
            ("general", "message.general"),
            ("intake", "message.intake"),
            ("merges", "message.merges"),
            ("escalations", "message.escalations"),
            ("random", "message.other"),
            // A `build-` name alone is not a build channel; the stored link decides.
            ("build-foo", "message.other"),
        ] {
            assert_eq!(
                classify("message", None, &json!({ "channel": channel })),
                Some(want)
            );
        }
        // Any name linked to a build is a build channel: new (`<slug>`) and legacy forms.
        for channel in ["fix-login", "build-fix-login"] {
            assert_eq!(
                classify("message", Some("bld_1"), &json!({ "channel": channel })),
                Some("message.build")
            );
        }
        assert_eq!(classify("message", None, &json!({})), None);
    }

    #[test]
    fn classify_build_sources() {
        assert_eq!(
            classify("build_insert", None, &json!({})),
            Some("build.started")
        );
        assert_eq!(
            classify("build_stage", None, &json!({"to": "x"})),
            Some("build.stage_changed")
        );
        for status in [
            "active",
            "waiting",
            "blocked",
            "ready_to_merge",
            "merged",
            "aborted",
        ] {
            let want = format!("build.{status}");
            assert_eq!(
                classify("build_status", None, &json!({ "to": status })),
                Some(want.as_str())
            );
        }
        assert_eq!(
            classify("build_status", None, &json!({"to": "weird"})),
            None
        );
        assert_eq!(
            classify("build_orphaned", None, &json!({})),
            Some("build.orphaned")
        );
        assert_eq!(
            classify("director_failover", None, &json!({})),
            Some("director.failover")
        );
        assert_eq!(
            classify("director_gave_up", None, &json!({})),
            Some("director.gave_up")
        );
        assert_eq!(classify("future_source", None, &json!({})), None);
    }

    #[test]
    fn classify_briefing() {
        let b = |text: Value| {
            classify(
                "briefing",
                None,
                &json!({ "text": text, "had_text": false }),
            )
        };
        assert_eq!(
            b(json!("NEEDS YOUR INPUT\n1. x")),
            Some("briefing.needs_input")
        );
        assert_eq!(
            b(json!("intro\n  needs input:  \n- a")),
            Some("briefing.needs_input")
        );
        assert_eq!(b(json!("Needs Your Input")), Some("briefing.needs_input"));
        assert_eq!(b(json!("FYI\n- merged x")), Some("briefing.updated"));
        assert_eq!(b(json!("we NEEDS INPUT later")), Some("briefing.updated"));
        assert_eq!(b(json!("   \n\t")), Some("briefing.cleared"));
        assert_eq!(b(Value::Null), Some("briefing.cleared"));
    }

    fn row(id: i64, source: &str, payload: Value) -> BoardEvent {
        BoardEvent {
            id,
            source: source.to_string(),
            build_id: None,
            payload,
            created_at: "2026-12-08T10:00:00.000Z".to_string(),
        }
    }

    fn golden(source: &str, payload: Value) -> Value {
        let mut r = row(42, source, payload);
        // Mirror the trigger: a message row carries its channel's linked build id.
        r.build_id = r.payload["build"]["id"].as_str().map(str::to_string);
        let event = classify(&r.source, r.build_id.as_deref(), &r.payload).unwrap();
        let line = envelope_line(&envelope(&r, event, "/repo"));
        assert_eq!(line.last(), Some(&b'\n'));
        assert_eq!(line.iter().filter(|b| **b == b'\n').count(), 1);
        serde_json::from_slice(&line).unwrap()
    }

    fn build_ref() -> (Value, Value) {
        (
            json!({"id": "bld_1", "slug": "s", "ticket_id": "T-1", "branch": "ab/s", "target_branch": "main"}),
            json!({"id": "T-1", "title": "Do it"}),
        )
    }

    #[test]
    fn golden_envelope_per_source() {
        let (b, t) = build_ref();
        let cases: Vec<(&str, Value, Value)> = vec![
            (
                "message",
                json!({"message_id": 7, "channel": "build-s", "thread_id": null, "author": "lead:s",
                       "mentions": [], "created_at": "c", "body": "hi", "body_truncated": false,
                       "build": b, "ticket": t}),
                json!({"v": 1, "seq": 42, "event": "message.build", "at": "2026-12-08T10:00:00.000Z",
                       "title": "lead:s posted in #build-s", "repo_root": "/repo", "build": b, "ticket": t,
                       "data": {"message_id": 7, "channel": "build-s", "thread_id": null, "author": "lead:s",
                                "mentions": [], "created_at": "c", "body": "hi", "body_truncated": false}}),
            ),
            (
                "briefing",
                json!({"text": "NEEDS YOUR INPUT\n1. x", "had_text": true}),
                json!({"v": 1, "seq": 42, "event": "briefing.needs_input", "at": "2026-12-08T10:00:00.000Z",
                       "title": "Briefing needs your input", "repo_root": "/repo", "build": null, "ticket": null,
                       "data": {"text": "NEEDS YOUR INPUT\n1. x", "had_text": true}}),
            ),
            (
                "build_insert",
                json!({"build": b, "ticket": t, "status": "active", "stage": "planning", "summary": "", "blocked_reason": null}),
                json!({"v": 1, "seq": 42, "event": "build.started", "at": "2026-12-08T10:00:00.000Z",
                       "title": "Build `s` started", "repo_root": "/repo", "build": b, "ticket": t,
                       "data": {"status": "active", "stage": "planning", "summary": "", "blocked_reason": null}}),
            ),
            (
                "build_stage",
                json!({"build": b, "ticket": t, "from": "planning", "to": "coding", "status": "active", "prev_status": "active", "summary": "x"}),
                json!({"v": 1, "seq": 42, "event": "build.stage_changed", "at": "2026-12-08T10:00:00.000Z",
                       "title": "Build `s` stage planning → coding", "repo_root": "/repo", "build": b, "ticket": t,
                       "data": {"from": "planning", "to": "coding", "status": "active", "prev_status": "active", "summary": "x"}}),
            ),
            (
                "build_status",
                json!({"build": b, "ticket": t, "from": "ready_to_merge", "to": "merged", "stage": "done", "prev_stage": "merge", "summary": "x", "blocked_reason": null}),
                json!({"v": 1, "seq": 42, "event": "build.merged", "at": "2026-12-08T10:00:00.000Z",
                       "title": "Build `s` merged", "repo_root": "/repo", "build": b, "ticket": t,
                       "data": {"from": "ready_to_merge", "to": "merged", "stage": "done", "prev_stage": "merge", "summary": "x", "blocked_reason": null}}),
            ),
            (
                "build_orphaned",
                json!({"build": b, "ticket": t, "status": "active", "stage": "coding", "last_post_at": null, "last_post_author": null}),
                json!({"v": 1, "seq": 42, "event": "build.orphaned", "at": "2026-12-08T10:00:00.000Z",
                       "title": "Build `s` looks orphaned", "repo_root": "/repo", "build": b, "ticket": t,
                       "data": {"status": "active", "stage": "coding", "last_post_at": null, "last_post_author": null}}),
            ),
            (
                "director_failover",
                json!({"turn_id": "trn_1", "status": "failed", "fallback": {"runner": "codex", "model": null, "args": []}, "cooldown_seconds": 1800}),
                json!({"v": 1, "seq": 42, "event": "director.failover", "at": "2026-12-08T10:00:00.000Z",
                       "title": "Director failing over to its fallback runner", "repo_root": "/repo", "build": null, "ticket": null,
                       "data": {"turn_id": "trn_1", "status": "failed", "fallback": {"runner": "codex", "model": null, "args": []}, "cooldown_seconds": 1800}}),
            ),
            (
                "director_gave_up",
                json!({"turn_id": "trn_1", "status": "failed", "fallback": null, "retry_at": "r"}),
                json!({"v": 1, "seq": 42, "event": "director.gave_up", "at": "2026-12-08T10:00:00.000Z",
                       "title": "Director gave up after failing", "repo_root": "/repo", "build": null, "ticket": null,
                       "data": {"turn_id": "trn_1", "status": "failed", "fallback": null, "retry_at": "r"}}),
            ),
        ];
        for (source, payload, want) in cases {
            assert_eq!(golden(source, payload), want, "{source}");
        }
    }

    #[test]
    fn envelope_field_order_is_stable() {
        let r = row(1, "briefing", json!({"text": "", "had_text": true}));
        let line =
            String::from_utf8(envelope_line(&envelope(&r, "briefing.cleared", "/r"))).unwrap();
        assert!(
            line.starts_with(r#"{"v":1,"seq":1,"event":"briefing.cleared","at":"#),
            "{line}"
        );
    }
}
