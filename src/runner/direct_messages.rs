//! The `## Direct Messages` prompt section for a DM peer's turns (ADR 025 §5): the Director,
//! reactive custom roles and Leads each get it once the user has opened a DM with them.

use std::path::Path;

use super::{
    PROMPT_BRIEFING_MAX_BYTES, PROMPT_MESSAGES_MAX_BYTES, format_bounded_channel_blocks,
    truncate_utf8_with_notice,
};
use crate::board::Message;

/// Byte cap on a DM's pinned summary in a peer prompt.
pub const DM_SUMMARY_MAX_BYTES: usize = PROMPT_BRIEFING_MAX_BYTES;

/// A peer's DM context for one turn.
#[derive(Debug, Clone, Copy)]
pub struct DmPromptContext<'a> {
    pub channel_id: &'a str,
    pub pinned_summary: Option<&'a str>,
    /// Bounded unread DM messages (oldest first, the peer's own posts filtered out).
    pub unread: &'a [Message],
    /// The last DM message id this read delivered (its `PromptDelivery` `through`).
    pub through: i64,
    /// DM messages beyond the bounded read that remain unread.
    pub more_unread: usize,
}

fn header(dm: &DmPromptContext<'_>) -> String {
    let id = dm.channel_id;
    let summary = dm
        .pinned_summary
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            truncate_utf8_with_notice(
                s,
                DM_SUMMARY_MAX_BYTES,
                &format!(
                    "\n\n[... pinned summary truncated to fit prompt budget; run `ab msg read {id}` and re-pin with `ab msg pin-summary {id}` ...]"
                ),
            )
        })
        .unwrap_or_else(|| "(none)".to_string());
    format!(
        "## Direct Messages\nA one-to-one DM with the user in `#{id}`. Answer DMs in the DM: reply only with `ab msg post {id} \"...\"`. Keep it one-to-one: no other agent sees it, and @mentions here wake nobody. Carry decisions that affect others into the right shared channel (`#general`, the build's channel, `#merges`). You may keep notes with `ab msg pin-summary {id} \"...\"`.\n\nPinned summary:\n{summary}"
    )
}

/// The notice for DM messages beyond the bounded read. DMs are not listed by `ab inbox`, so it
/// points at `ab msg read`.
pub fn dm_more_unread_notice(channel_id: &str, through: i64, more: usize) -> String {
    if more == 0 {
        return String::new();
    }
    format!(
        "({more} more unread in #{channel_id} after #{through}; run `ab msg read {channel_id} --since {through}`)"
    )
}

/// The fresh-turn `## Direct Messages` section: guidance, pinned summary, bounded unread
/// messages and (once) the overflow notice.
pub fn format_direct_messages_section(dm: &DmPromptContext<'_>, repo_root: &Path) -> String {
    let blocks = [(dm.channel_id.to_string(), dm.unread.to_vec())];
    let msgs = format_bounded_channel_blocks(&blocks, PROMPT_MESSAGES_MAX_BYTES, repo_root);
    let msgs = if msgs.is_empty() {
        "(no unread direct messages)".to_string()
    } else {
        msgs
    };
    let mut out = format!("{}\n\nUnread:\n{msgs}", header(dm));
    let notice = dm_more_unread_notice(dm.channel_id, dm.through, dm.more_unread);
    if !notice.is_empty() {
        out.push_str("\n\n");
        out.push_str(&notice);
    }
    out
}

/// The continuation-prompt variant: guidance and pinned summary only, since resumed turns get
/// the DM's new messages as a `### #dm-…` delta.
pub fn direct_messages_refresh_section(dm: &DmPromptContext<'_>) -> String {
    header(dm)
}

pub(crate) fn profile_section(dm: &DmPromptContext<'_>, state: &Path, fresh: bool) -> String {
    let id = dm.channel_id;
    let mut section = format!(
        "## Direct Messages\nReply privately with ab msg post {id}. Mentions in this DM wake nobody."
    );
    if fresh {
        section.push_str(&super::profile_messages(id, dm.unread, state));
        section.push_str(&dm_more_unread_notice(id, dm.through, dm.more_unread));
    }
    section
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(id: i64, author: &str, body: &str) -> Message {
        Message {
            author_instance_id: None,
            id,
            channel_id: "dm-director".into(),
            thread_id: None,
            author: author.into(),
            body: body.into(),
            mentions: vec![],
            attachments: vec![],
            created_at: "2026-12-21T00:00:00Z".into(),
        }
    }

    fn ctx<'a>(
        summary: Option<&'a str>,
        unread: &'a [Message],
        more: usize,
    ) -> DmPromptContext<'a> {
        DmPromptContext {
            channel_id: "dm-director",
            pinned_summary: summary,
            unread,
            through: 7,
            more_unread: more,
        }
    }

    #[test]
    fn section_renders_guidance_reply_command_and_messages() {
        let unread = [msg(5, "user", "is the release ready?")];
        let out = format_direct_messages_section(&ctx(None, &unread, 0), Path::new("/r"));
        assert!(out.starts_with("## Direct Messages\n"), "{out}");
        assert!(out.contains("ab msg post dm-director \"...\""), "{out}");
        assert!(out.contains("Keep it one-to-one"), "{out}");
        assert!(out.contains("Pinned summary:\n(none)"), "{out}");
        assert!(out.contains("### #dm-director\n"), "{out}");
        assert!(out.contains("is the release ready?"), "{out}");
        assert!(!out.contains("more unread"), "{out}");
        let empty = format_direct_messages_section(&ctx(Some("  "), &[], 0), Path::new("/r"));
        assert!(empty.contains("(no unread direct messages)"), "{empty}");
        assert!(empty.contains("Pinned summary:\n(none)"), "{empty}");
    }

    #[test]
    fn summary_is_capped_utf8_safely() {
        let big = "é".repeat(DM_SUMMARY_MAX_BYTES);
        let out = format_direct_messages_section(&ctx(Some(&big), &[], 0), Path::new("/r"));
        let summary = out
            .split("Pinned summary:\n")
            .nth(1)
            .unwrap()
            .split("\n\nUnread:")
            .next()
            .unwrap();
        assert!(summary.len() <= DM_SUMMARY_MAX_BYTES, "{}", summary.len());
        assert!(summary.contains("re-pin with `ab msg pin-summary dm-director`"));
    }

    #[test]
    fn unread_is_bounded_and_the_overflow_notice_renders_once() {
        let body = "x".repeat(4 * 1024);
        let unread: Vec<Message> = (1..=20).map(|i| msg(i, "user", &body)).collect();
        let out = format_direct_messages_section(&ctx(None, &unread, 3), Path::new("/r"));
        assert!(
            out.len() < PROMPT_MESSAGES_MAX_BYTES + 2 * 1024,
            "{}",
            out.len()
        );
        assert!(out.contains("older message(s) omitted"), "{out}");
        assert_eq!(
            out.matches("more unread in #dm-director").count(),
            1,
            "{out}"
        );
        assert!(out.contains(
            "(3 more unread in #dm-director after #7; run `ab msg read dm-director --since 7`)"
        ));
        assert!(!out.contains("ab inbox"), "{out}");
    }

    #[test]
    fn refresh_section_has_no_messages() {
        let unread = [msg(5, "user", "secret body")];
        let out = direct_messages_refresh_section(&ctx(Some("notes"), &unread, 2));
        assert!(out.contains("## Direct Messages"));
        assert!(out.contains("Pinned summary:\nnotes"));
        assert!(!out.contains("secret body"));
        assert!(!out.contains("Unread:"));
    }
}
