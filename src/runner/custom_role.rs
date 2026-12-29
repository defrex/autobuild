//! Prompt composition for repo-level custom reactive roles (ADR 024 §2) and the Director's
//! discovery section for configured custom channels and roles.

use super::{
    PROMPT_BRIEFING_MAX_BYTES, PROMPT_MESSAGES_MAX_BYTES, TICKET_LINK_REMINDER,
    format_bounded_channel_blocks, format_cross_channel_section, format_pending_timers_section,
    format_setup_section, truncate_utf8_with_notice,
};
use crate::board::{Message, Timer};
use crate::config::{Config, Layout, RoleConfig};
use crate::skills;
use anyhow::Result;

/// Byte cap on each responder channel's pinned summary in a custom role prompt.
pub const CUSTOM_ROLE_SUMMARY_MAX_BYTES: usize = PROMPT_BRIEFING_MAX_BYTES;

/// One responder channel's static context: its configured description and pinned summary.
#[derive(Debug, Clone, Copy)]
pub struct ResponderChannelContext<'a> {
    pub name: &'a str,
    pub description: Option<&'a str>,
    pub pinned_summary: Option<&'a str>,
}

/// Everything a custom reactive role's fresh prompt carries besides its skill.
pub struct CustomRolePromptInput<'a> {
    pub actor: &'a str,
    pub layout: &'a Layout,
    pub name: &'a str,
    pub role: &'a RoleConfig,
    pub channels: &'a [ResponderChannelContext<'a>],
    /// Bounded unread reads of the responder channels (channel, oldest-first messages).
    pub unread_blocks: &'a [(String, Vec<Message>)],
    /// Wake-referenced messages outside the responder channels.
    pub cross_channel_messages: &'a [Message],
    pub pending_timers: &'a [Timer],
    /// Pre-rendered `## Display Timezone` section.
    pub display_timezone: &'a str,
}

fn summary_notice(channel: &str) -> String {
    format!(
        "\n\n[... pinned summary truncated to fit prompt budget; run `ab msg read {channel}` and re-pin with `ab msg pin-summary {channel}` ...]"
    )
}

/// `## Role Capabilities`: the exact actor handle, responder channels and granted `allow` list.
pub fn format_role_capabilities_section(
    name: &str,
    role: &RoleConfig,
    channels: &[ResponderChannelContext<'_>],
) -> String {
    let responder = if channels.is_empty() {
        "none (you wake only on `@".to_string() + name + "` mentions and your own timers)"
    } else {
        channels
            .iter()
            .map(|c| format!("`#{}`", c.name))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let allow = match role.allow.as_deref() {
        Some(list) if !list.is_empty() => list
            .iter()
            .map(|a| format!("`{a}`"))
            .collect::<Vec<_>>()
            .join(", "),
        _ => "none (Director-protected commands are refused)".to_string(),
    };
    format!(
        "## Role Capabilities\n- Actor: `{name}` (reactive custom role; your posts and timers use this handle)\n- Responder for: {responder}\n- Granted `allow` capabilities: {allow}\n- Pin a responder channel's summary with `ab msg pin-summary <channel> \"...\"`; set follow-ups with `ab timer set`."
    )
}

/// `## Responder Channels`: each channel's description and pinned summary (capped, UTF-8 safe).
/// Empty when the role responds on no channel.
pub fn format_responder_channels_section(channels: &[ResponderChannelContext<'_>]) -> String {
    if channels.is_empty() {
        return String::new();
    }
    let mut out = String::from("## Responder Channels");
    for c in channels {
        let description = c
            .description
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .unwrap_or("(no description)");
        let summary = c
            .pinned_summary
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                truncate_utf8_with_notice(s, CUSTOM_ROLE_SUMMARY_MAX_BYTES, &summary_notice(c.name))
            })
            .unwrap_or_else(|| "(none)".to_string());
        out.push_str(&format!(
            "\n\n### #{}\n{description}\n\nPinned summary:\n{summary}",
            c.name
        ));
    }
    out
}

/// Context sections refreshed on every turn, fresh or resumed: capabilities, pending timers,
/// display timezone and responder channel context.
pub fn custom_role_refresh_sections(
    name: &str,
    role: &RoleConfig,
    channels: &[ResponderChannelContext<'_>],
    pending_timers: &[Timer],
    display_timezone: &str,
) -> Vec<String> {
    vec![
        display_timezone.trim().to_string(),
        format_role_capabilities_section(name, role, channels),
        format_pending_timers_section(pending_timers)
            .trim()
            .to_string(),
        format_responder_channels_section(channels),
    ]
}

const CUSTOM_ROLE_FOOTER: &str = "Respond with `ab msg post <channel> \"...\"` (use `--thread <id>` to reply in a thread), keep a responder channel's pinned summary current only when it changes, then exit cleanly.";

/// Fresh prompt for a reactive custom role turn (ADR 024 §2).
pub fn compose_custom_role_prompt(input: &CustomRolePromptInput<'_>) -> Result<String> {
    let skill = skills::load_custom_skill(input.layout, input.name, input.role)?;
    let setup = format_setup_section(input.layout);
    let sections = custom_role_refresh_sections(
        input.actor,
        input.role,
        input.channels,
        input.pending_timers,
        input.display_timezone,
    );
    let msgs = format_bounded_channel_blocks(
        input.unread_blocks,
        PROMPT_MESSAGES_MAX_BYTES,
        input.layout.repo_root(),
    );
    let msgs = if msgs.is_empty() {
        "(no unread messages)".to_string()
    } else {
        msgs
    };
    let cross = format_cross_channel_section(input.cross_channel_messages);
    let mut out = format!("{skill}\n\n---\n\n{setup}");
    for s in sections.iter().filter(|s| !s.is_empty()) {
        out.push_str("\n\n");
        out.push_str(s);
    }
    out.push_str(&format!(
        "\n\n## Unread Messages\n{msgs}{cross}\n\n---\n\n{CUSTOM_ROLE_FOOTER} {TICKET_LINK_REMINDER}\n"
    ));
    Ok(out)
}

/// `## Custom Channels & Roles` for reactive Director prompts: enabled custom channels with their
/// description and active responder, and enabled reactive custom roles. Empty when none.
pub fn custom_channels_and_roles_section(config: &Config) -> String {
    let channels: Vec<String> = config
        .channels
        .iter()
        .filter(|(_, c)| c.enabled)
        .map(|(name, c)| {
            let responder = config
                .active_channel_responder(name)
                .map(|r| format!("responder `{r}`"))
                .unwrap_or_else(|| "no active responder".to_string());
            format!(
                "- `#{name}` ({responder}): {}",
                c.description.as_deref().unwrap_or("").trim()
            )
        })
        .collect();
    let roles: Vec<String> = config
        .enabled_reactive_names()
        .into_iter()
        .map(|name| {
            let description = config
                .custom_reactive(&name)
                .and_then(|r| r.description.as_deref())
                .unwrap_or("")
                .trim()
                .to_string();
            format!("- `@{name}` (reactive): {description}")
        })
        .collect();
    if channels.is_empty() && roles.is_empty() {
        return String::new();
    }
    let mut out = String::from("## Custom Channels & Roles");
    if !channels.is_empty() {
        out.push_str("\nChannels:\n");
        out.push_str(&channels.join("\n"));
    }
    if !roles.is_empty() {
        out.push_str("\nReactive roles (wake with an `@<role>` mention):\n");
        out.push_str(&roles.join("\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LayoutKind;

    fn msg(id: i64, channel: &str, author: &str, body: &str) -> Message {
        serde_json::from_value(serde_json::json!({
            "id": id, "channel_id": channel, "thread_id": null, "author": author,
            "body": body, "mentions": [], "created_at": "2026-12-18T00:00:00Z", "attachments": []
        }))
        .unwrap()
    }

    fn role(prompt: &str, allow: Option<Vec<&str>>) -> RoleConfig {
        RoleConfig {
            kind: Some(crate::config::RoleKind::Reactive),
            prompt: Some(prompt.into()),
            allow: allow.map(|a| a.into_iter().map(String::from).collect()),
            ..RoleConfig::default()
        }
    }

    #[test]
    fn fresh_prompt_has_every_section_and_caps_summaries() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().into(), LayoutKind::Shared);
        let summary = "é".repeat(CUSTOM_ROLE_SUMMARY_MAX_BYTES);
        let channels = [
            ResponderChannelContext {
                name: "user-feedback",
                description: Some("Feedback inbox"),
                pinned_summary: Some(&summary),
            },
            ResponderChannelContext {
                name: "bugs",
                description: None,
                pinned_summary: None,
            },
        ];
        let unread = vec![
            (
                "user-feedback".to_string(),
                vec![msg(7, "user-feedback", "user", "the app is slow")],
            ),
            ("bugs".to_string(), vec![msg(8, "bugs", "user", "crash")]),
        ];
        let cross = [msg(9, "general", "user", "@feedback look here")];
        let role = role("You triage feedback.", Some(vec!["tickets"]));
        let prompt = compose_custom_role_prompt(&CustomRolePromptInput {
            layout: &layout,
            actor: "feedback",
            name: "feedback",
            role: &role,
            channels: &channels,
            unread_blocks: &unread,
            cross_channel_messages: &cross,
            pending_timers: &[],
            display_timezone: "## Display Timezone\nzone",
        })
        .unwrap();
        for needle in [
            "You triage feedback.",
            "## Autobuild Setup",
            "\n- Tickets: `",
            "/ab-tickets/SKILL.md`",
            "## Display Timezone\nzone",
            "## Role Capabilities\n- Actor: `feedback`",
            "Responder for: `#user-feedback`, `#bugs`",
            "Granted `allow` capabilities: `tickets`",
            "### #user-feedback\nFeedback inbox",
            "### #bugs\n(no description)",
            "pinned summary truncated",
            "[#7] `user`: the app is slow",
            "[#8] `user`: crash",
            "## Cross-Channel Mentions / Directives",
            "@feedback look here",
        ] {
            assert!(prompt.contains(needle), "missing {needle:?}:\n{prompt}");
        }
        assert!(!prompt.contains("## Pending Timers"));
        let start = prompt.find("Pinned summary:\n").unwrap();
        let end = prompt.find("### #bugs").unwrap();
        assert!(end - start < CUSTOM_ROLE_SUMMARY_MAX_BYTES + 64);
    }

    #[test]
    fn zero_channel_role_is_mention_only() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().into(), LayoutKind::Shared);
        let role = role("Mention bot.", None);
        let prompt = compose_custom_role_prompt(&CustomRolePromptInput {
            layout: &layout,
            actor: "bot",
            name: "bot",
            role: &role,
            channels: &[],
            unread_blocks: &[],
            cross_channel_messages: &[],
            pending_timers: &[],
            display_timezone: "",
        })
        .unwrap();
        assert!(prompt.contains("Responder for: none (you wake only on `@bot` mentions"));
        assert!(prompt.contains("Director-protected commands are refused"));
        assert!(prompt.contains("(no unread messages)"));
        assert!(!prompt.contains("## Responder Channels"));
    }

    #[test]
    fn director_discovery_section_lists_enabled_only() {
        let mut config = Config::default();
        assert_eq!(custom_channels_and_roles_section(&config), "");
        config.roles.insert(
            "feedback".into(),
            RoleConfig {
                description: Some("Triage".into()),
                ..role("x", None)
            },
        );
        config.roles.insert(
            "off".into(),
            RoleConfig {
                enabled: Some(false),
                ..role("x", None)
            },
        );
        config.roles.insert(
            "spec".into(),
            RoleConfig {
                kind: Some(crate::config::RoleKind::Specialist),
                ..RoleConfig::default()
            },
        );
        for (name, responder, enabled) in [
            ("user-feedback", Some("feedback"), true),
            ("quiet", Some("off"), true),
            ("archived", None, false),
        ] {
            config.channels.insert(
                name.into(),
                crate::config::ChannelConfig {
                    description: Some(format!("{name} desc")),
                    responder: responder.map(String::from),
                    enabled,
                },
            );
        }
        let s = custom_channels_and_roles_section(&config);
        assert!(s.contains("- `#user-feedback` (responder `feedback`): user-feedback desc"));
        assert!(s.contains("- `#quiet` (no active responder): quiet desc"));
        assert!(!s.contains("archived"));
        assert!(s.contains("- `@feedback` (reactive): Triage"));
        assert!(!s.contains("@off") && !s.contains("spec"));
    }
}
