//! Prompts for chat-agent turns (ADR 027 §3): a raw harness session the user started for one DM.
//!
//! A chat agent has no role skill. Its fresh prompt is a short preamble, the setup and timezone
//! sections, the bounded earlier chat history, and the ADR 025 `## Direct Messages` section. A
//! resumed turn (the usual case: one native session per chat) gets only the new DM messages.

use std::path::Path;

use super::{
    DmPromptContext, PROMPT_MESSAGES_MAX_BYTES, channel_entry,
    direct_messages::dm_more_unread_notice, format_bounded_channel_blocks,
    format_direct_messages_section, format_setup_section,
};
use crate::board::lifecycle::{OutcomeCause, TurnOutcome};
use crate::board::{Message, TurnRun};
use crate::config::Layout;
use crate::resume::ChannelDelta;

/// Byte cap on the `## Earlier in this chat` history of a fresh chat-agent prompt.
pub const CHAT_HISTORY_MAX_BYTES: usize = 32 * 1024;

/// Rows read for the earlier-history section (newest first, then capped by bytes).
pub const CHAT_HISTORY_READ_LIMIT: i64 = 200;

/// Everything a chat agent's fresh prompt carries.
pub struct ChatPromptInput<'a> {
    pub layout: &'a Layout,
    pub peer: &'a str,
    /// Pre-rendered `## Display Timezone` section.
    pub display_timezone: &'a str,
    /// Earlier chat messages the agent has already seen (both authors, oldest first).
    pub history: &'a [Message],
    pub dm: DmPromptContext<'a>,
}

fn reply_rule(dm_id: &str) -> String {
    format!(
        "Reply to the user only with `ab msg post {dm_id} \"...\"` (the user sees nothing else you print), then exit cleanly."
    )
}

/// The chat's resume candidate (ADR 027 §3, runtime.md §2): the latest finished turn and its
/// native session, or `None` to start fresh with the bounded history.
///
/// Fresh when there is no finished turn, the turn was reconciled `assumed-dead` (never
/// auto-resumed), a resumed turn failed (the fresh fallback), or no session was captured.
/// Anything else, including a succeeded turn, is resumed.
pub fn chat_resume_candidate(latest: Option<&TurnRun>) -> Option<(&TurnRun, &str)> {
    let turn = latest?;
    if turn.outcome_cause.as_deref() == Some(OutcomeCause::AssumedDead.as_str()) {
        return None;
    }
    if turn.outcome.as_deref() == Some(TurnOutcome::Failed.as_str())
        && turn.resumed_from_turn_id.is_some()
    {
        return None;
    }
    let session = turn
        .runner_session_id
        .as_deref()
        .filter(|s| !s.trim().is_empty())?;
    Some((turn, session))
}

/// Renders the newest `history` messages that fit [`CHAT_HISTORY_MAX_BYTES`], oldest first, with
/// a pointer to `ab msg read` when older ones were dropped. Empty when there is no history.
pub fn format_chat_history_section(dm_id: &str, history: &[Message], repo_root: &Path) -> String {
    if history.is_empty() {
        return String::new();
    }
    let mut budget = CHAT_HISTORY_MAX_BYTES;
    let mut kept: Vec<String> = Vec::new();
    let mut omitted = 0usize;
    for m in history.iter().rev() {
        let entry = channel_entry(m, repo_root);
        if omitted == 0 && entry.len() + 2 <= budget {
            budget -= entry.len() + 2;
            kept.push(entry);
        } else {
            omitted += 1;
        }
    }
    kept.reverse();
    let mut out = String::from("## Earlier in this chat\n");
    if omitted > 0 {
        out.push_str(&format!(
            "({omitted} earlier messages omitted for size; run `ab msg read {dm_id}` to see them)\n\n"
        ));
    }
    out.push_str(&kept.join("\n\n"));
    out
}

/// Fresh prompt for a chat-agent turn: the first turn of a chat, or the fresh fallback when its
/// native session cannot be resumed.
pub fn compose_chat_agent_prompt(input: &ChatPromptInput<'_>) -> String {
    let dm_id = input.dm.channel_id;
    let root = input.layout.repo_root();
    let mut out = format!(
        "# Autobuild chat\n\nYou are `@{peer}`, a general-purpose agent the user started for a direct chat in `{root}`. You have no Autobuild role: help with what the user asks, such as planning, documentation or questions about this repository. The repository's own agent instructions (`AGENTS.md` / `CLAUDE.md`) apply as usual.\n\n{rule}\n\n---\n\n{setup}",
        peer = input.peer,
        root = root.display(),
        rule = reply_rule(dm_id),
        setup = format_setup_section(input.layout),
    );
    let history = format_chat_history_section(dm_id, input.history, root);
    for section in [
        input.display_timezone.trim(),
        history.as_str(),
        format_direct_messages_section(&input.dm, root).as_str(),
    ] {
        if !section.is_empty() {
            out.push_str("\n\n");
            out.push_str(section);
        }
    }
    out.push_str(&format!("\n\n---\n\n{}\n", reply_rule(dm_id)));
    out
}

/// The prompt a resumed chat session receives: the new DM messages (or, after an interruption
/// whose message was already delivered, a note to continue), the reply rule and the refreshed
/// timezone.
pub fn compose_chat_agent_resume_prompt(
    turn_id: &str,
    prev: &TurnRun,
    delta: &ChannelDelta,
    dm_id: &str,
    display_timezone: &str,
    repo_root: &Path,
) -> String {
    let interrupted = matches!(
        prev.outcome.as_deref().and_then(TurnOutcome::parse),
        Some(TurnOutcome::Interrupted | TurnOutcome::TimedOut)
    );
    let mut out =
        format!("# Autobuild: new chat message\n\nThis is a new turn: `AB_TURN_ID={turn_id}`.\n");
    if interrupted {
        out.push_str(&format!(
            "Your previous turn `{}` was interrupted{}.\n",
            prev.id,
            prev.outcome_cause
                .as_deref()
                .map(|c| format!(" ({c})"))
                .unwrap_or_default()
        ));
    }
    if delta.messages.is_empty() {
        if interrupted {
            out.push_str(&format!(
                "\nYour previous turn was interrupted; continue where you left off and reply in `{dm_id}`.\n"
            ));
        } else {
            out.push_str(&format!(
                "\nNo new messages in `#{dm_id}` since your last turn.\n"
            ));
        }
    } else {
        let blocks = [(dm_id.to_string(), delta.messages.clone())];
        out.push('\n');
        out.push_str(&format_bounded_channel_blocks(
            &blocks,
            PROMPT_MESSAGES_MAX_BYTES,
            repo_root,
        ));
        out.push('\n');
    }
    let through = delta.messages.last().map(|m| m.id).unwrap_or_default();
    let notice = dm_more_unread_notice(dm_id, through, delta.more_unread);
    if !notice.is_empty() {
        out.push('\n');
        out.push_str(&notice);
        out.push('\n');
    }
    let tz = display_timezone.trim();
    if !tz.is_empty() {
        out.push('\n');
        out.push_str(tz);
        out.push('\n');
    }
    out.push_str(&format!("\n{}\n", reply_rule(dm_id)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(id: i64, author: &str, body: &str) -> Message {
        Message {
            author_instance_id: None,
            id,
            channel_id: "dm-claude-1".into(),
            thread_id: None,
            author: author.into(),
            body: body.into(),
            mentions: vec![],
            attachments: vec![],
            created_at: "2026-12-23T00:00:00Z".into(),
        }
    }

    fn turn(outcome: &str, cause: Option<&str>, session: Option<&str>, resumed: bool) -> TurnRun {
        let mut t: TurnRun = serde_json::from_value(serde_json::json!({
            "id": "trn_prev", "actor": "claude-1", "build_id": null, "runner": "claude",
            "model": null, "started_at": "2026-12-23T00:00:00Z", "ended_at": "2026-12-23T00:01:00Z",
            "exit_code": 0, "duration_ms": 1, "transcript_path": null, "input_tokens": null,
            "output_tokens": null, "cached_tokens": null, "total_tokens": null,
        }))
        .unwrap();
        t.outcome = Some(outcome.into());
        t.outcome_cause = cause.map(Into::into);
        t.runner_session_id = session.map(Into::into);
        t.resumed_from_turn_id = resumed.then(|| "trn_older".into());
        t
    }

    #[test]
    fn resume_candidate_follows_the_chat_rules() {
        assert!(chat_resume_candidate(None).is_none());
        let ok = turn("succeeded", None, Some("S"), false);
        assert_eq!(chat_resume_candidate(Some(&ok)).unwrap().1, "S");
        let resumed_ok = turn("succeeded", None, Some("S"), true);
        assert!(chat_resume_candidate(Some(&resumed_ok)).is_some());
        let failed_fresh = turn("failed", None, Some("S"), false);
        assert!(chat_resume_candidate(Some(&failed_fresh)).is_some());
        let timed_out = turn("timed_out", Some("timeout"), Some("S"), true);
        assert!(chat_resume_candidate(Some(&timed_out)).is_some());
        let shutdown = turn("interrupted", Some("shutdown"), Some("S"), true);
        assert!(chat_resume_candidate(Some(&shutdown)).is_some());
        // The fresh fallback: a failed resume starts fresh.
        let failed_resume = turn("failed", None, Some("S"), true);
        assert!(chat_resume_candidate(Some(&failed_resume)).is_none());
        // runtime.md §1: an assumed-dead turn is never auto-resumed.
        let dead = turn("interrupted", Some("assumed-dead"), Some("S"), false);
        assert!(chat_resume_candidate(Some(&dead)).is_none());
        for session in [None, Some(""), Some("  ")] {
            let t = turn("succeeded", None, session, false);
            assert!(chat_resume_candidate(Some(&t)).is_none(), "{session:?}");
        }
    }

    fn layout(root: &Path) -> Layout {
        Layout::new(root.to_path_buf(), crate::config::LayoutKind::Shared)
    }

    #[test]
    fn fresh_prompt_has_preamble_reply_rule_history_and_dm_section() {
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(dir.path());
        let unread = [msg(3, "user", "and the docs?")];
        let history = [
            msg(1, "user", "remember kumquat"),
            msg(2, "claude-1", "noted"),
        ];
        let input = ChatPromptInput {
            layout: &layout,
            peer: "claude-1",
            display_timezone: "## Display Timezone\nUTC",
            history: &history,
            dm: DmPromptContext {
                channel_id: "dm-claude-1",
                pinned_summary: None,
                unread: &unread,
                through: 3,
                more_unread: 0,
            },
        };
        let out = compose_chat_agent_prompt(&input);
        assert!(out.starts_with("# Autobuild chat\n"), "{out}");
        assert!(
            out.contains("You are `@claude-1`, a general-purpose agent"),
            "{out}"
        );
        assert!(out.contains("`AGENTS.md` / `CLAUDE.md`"), "{out}");
        assert!(out.contains("## Autobuild Setup"), "{out}");
        assert!(out.contains("## Display Timezone\nUTC"), "{out}");
        let hist = out.find("## Earlier in this chat").unwrap();
        let dms = out.find("## Direct Messages").unwrap();
        assert!(hist < dms, "{out}");
        assert!(out[hist..dms].contains("remember kumquat"), "{out}");
        assert!(out[dms..].contains("and the docs?"), "{out}");
        assert_eq!(
            out.matches("ab msg post dm-claude-1 \"...\"").count(),
            3,
            "{out}"
        );
        assert!(out.trim_end().ends_with("then exit cleanly."), "{out}");
        assert!(!out.contains("model"), "the prompt is model-free: {out}");

        let none = compose_chat_agent_prompt(&ChatPromptInput {
            history: &[],
            ..input
        });
        assert!(!none.contains("## Earlier in this chat"), "{none}");
    }

    #[test]
    fn history_keeps_the_newest_messages_within_the_cap() {
        let body = "x".repeat(4 * 1024);
        let history: Vec<Message> = (1..=20)
            .map(|i| msg(i, "user", &format!("m{i} {body}")))
            .collect();
        let out = format_chat_history_section("dm-claude-1", &history, Path::new("/r"));
        assert!(out.len() <= CHAT_HISTORY_MAX_BYTES + 200, "{}", out.len());
        assert!(out.contains("m20 "), "newest kept");
        assert!(!out.contains("m1 "), "oldest dropped");
        assert!(out.contains("earlier messages omitted for size; run `ab msg read dm-claude-1`"));
        assert!(format_chat_history_section("dm-claude-1", &[], Path::new("/r")).is_empty());
    }

    #[test]
    fn resume_prompt_carries_only_the_new_messages_or_a_continue_note() {
        let ok = turn("succeeded", None, Some("S"), false);
        let delta = ChannelDelta {
            channel: "dm-claude-1".into(),
            messages: vec![msg(5, "user", "what word?")],
            more_unread: 0,
        };
        let out = compose_chat_agent_resume_prompt(
            "trn_new",
            &ok,
            &delta,
            "dm-claude-1",
            "",
            Path::new("/r"),
        );
        assert!(out.starts_with("# Autobuild: new chat message\n"), "{out}");
        assert!(out.contains("AB_TURN_ID=trn_new"), "{out}");
        assert!(out.contains("### #dm-claude-1\n"), "{out}");
        assert!(out.contains("what word?"), "{out}");
        assert!(!out.contains("interrupted"), "{out}");
        assert!(out.contains("ab msg post dm-claude-1 \"...\""), "{out}");

        let shut = turn("interrupted", Some("shutdown"), Some("S"), false);
        let empty = ChannelDelta {
            channel: "dm-claude-1".into(),
            messages: vec![],
            more_unread: 0,
        };
        let out = compose_chat_agent_resume_prompt(
            "trn_new",
            &shut,
            &empty,
            "dm-claude-1",
            "## Display Timezone\nUTC",
            Path::new("/r"),
        );
        assert!(!out.contains("### #dm-"), "{out}");
        assert!(out.contains("was interrupted (shutdown)"), "{out}");
        assert!(
            out.contains("continue where you left off and reply in `dm-claude-1`"),
            "{out}"
        );
        assert!(out.contains("## Display Timezone\nUTC"), "{out}");
    }
}
