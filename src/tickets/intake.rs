use anyhow::Result;

use crate::board::{Board, Ticket};
use crate::config::TicketsConfig;
use crate::tickets::READY_ASSIGNEE_ME;

/// Evaluates the pure field-level `#intake` readiness gate for a ticket (`status == "ready"`,
/// `blockers_resolved == true`, all `[tickets].ready_labels` present case-insensitively, and
/// `[tickets].ready_assignee` matched case-insensitively when configured).
///
/// For external sources, `cfg` must be the session's **effective** config
/// ([`crate::tickets::effective_tickets_config`]), in which `ready_assignee = "me"` has already
/// been resolved to the adapter's authenticated login (marked by `ready_assignee_resolved`). As
/// defense in depth, an external config that still carries the **unresolved** `"me"` sentinel is
/// never eligible (core never compares the sentinel against external assignees); a resolved
/// login that happens to be `me` is matched like any other. For `source = "local"` the value —
/// including `me` — is matched literally.
pub fn is_ticket_ready_eligible_fields(ticket: &Ticket, cfg: &TicketsConfig) -> bool {
    if ticket.status != "ready" || !ticket.blockers_resolved {
        return false;
    }
    if cfg.source != "local"
        && !cfg.ready_assignee_resolved
        && cfg.ready_assignee.as_deref() == Some(READY_ASSIGNEE_ME)
    {
        return false;
    }
    // An in-scope external ticket always carries `scope_label`, but adapters hide it from
    // visible `labels`, so a `ready_labels` entry naming it is always satisfied (tickets.md §1).
    let scope_lower = cfg
        .scope_label
        .as_deref()
        .filter(|_| cfg.source != "local")
        .map(str::to_lowercase);
    for required_label in &cfg.ready_labels {
        let req_lower = required_label.to_lowercase();
        if scope_lower.as_deref() == Some(req_lower.as_str()) {
            continue;
        }
        if !ticket.labels.iter().any(|l| l.to_lowercase() == req_lower) {
            return false;
        }
    }
    if let Some(required_assignee) = &cfg.ready_assignee {
        let req_lower = required_assignee.to_lowercase();
        if !ticket
            .assignees
            .iter()
            .any(|a| a.to_lowercase() == req_lower)
        {
            return false;
        }
    }
    true
}

/// Evaluates full `#intake` eligibility: field-level readiness gates plus ensuring the ticket
/// does not already hold an active `ticket:<id>` build lease.
pub fn is_ticket_ready_eligible(
    board: &Board,
    ticket: &Ticket,
    cfg: &TicketsConfig,
) -> Result<bool> {
    if !is_ticket_ready_eligible_fields(ticket, cfg) {
        return Ok(false);
    }
    Ok(board
        .get_active_lease(&format!("ticket:{}", ticket.id))?
        .is_none())
}

/// Formats the canonical `#intake` announcement message body for a newly eligible `ready` ticket.
/// The id is an internal ticket link (`[<id>](ticket:<id>)`) unless it contains characters
/// that would break that Markdown, in which case it stays plain text.
pub fn format_intake_ready_body(ticket: &Ticket) -> String {
    let safe_title = markdown_inline_code(&ticket.title);
    let label = super::identity::TicketKey::parse(&ticket.id)
        .ok()
        .flatten()
        .map(|key| key.1);
    let id = ticket_link(label.as_deref().unwrap_or(&ticket.id), &ticket.id);
    format!(
        "Ticket {id} is ready: {safe_title} (target: `{}`)",
        ticket.target_branch
    )
}

pub(crate) fn ticket_link(label: &str, id: &str) -> String {
    if is_ticket_link_safe_id(label) && is_ticket_link_safe_id(id) {
        format!("[{label}](ticket:{id})")
    } else {
        label.to_owned()
    }
}

/// True when `id` can be written verbatim as both the label and destination of a
/// `[<id>](ticket:<id>)` link.
fn is_ticket_link_safe_id(id: &str) -> bool {
    !id.is_empty()
        && !id.chars().any(|c| {
            c.is_whitespace()
                || c.is_control()
                || matches!(c, '[' | ']' | '(' | ')' | '<' | '>' | '\\' | '`')
        })
}

/// Wraps untrusted text as a single-line CommonMark-safe inline code span so backticks,
/// newlines, or `@mentions` inside ticket titles cannot break formatting or trigger visual
/// mention highlighting.
pub fn markdown_inline_code(raw: &str) -> String {
    let single_line: String = raw
        .chars()
        .map(|c| if matches!(c, '\r' | '\n') { ' ' } else { c })
        .collect();
    let mut max_run = 0usize;
    let mut cur_run = 0usize;
    for ch in single_line.chars() {
        if ch == '`' {
            cur_run += 1;
            max_run = max_run.max(cur_run);
        } else {
            cur_run = 0;
        }
    }
    let fence = "`".repeat(max_run + 1);
    let needs_pad = single_line.starts_with('`')
        || single_line.ends_with('`')
        || (single_line.starts_with(' ')
            && single_line.ends_with(' ')
            && !single_line.trim().is_empty());
    if needs_pad {
        format!("{fence} {single_line} {fence}")
    } else {
        format!("{fence}{single_line}{fence}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ticket(id: &str, title: &str) -> Ticket {
        Ticket {
            id: id.to_string(),
            title: title.to_string(),
            body: String::new(),
            status: "ready".to_string(),
            target_branch: "main".to_string(),
            labels: Vec::new(),
            priority: "normal".to_string(),
            assignees: Vec::new(),
            blocked_by: Vec::new(),
            blockers_resolved: true,
            unresolved_blockers: Vec::new(),
            kind: "work".to_string(),
            parent_id: None,
            external_url: None,
            source: "local".to_string(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        }
    }

    fn ready_ticket(assignee: &str) -> Ticket {
        Ticket {
            id: "#1".to_string(),
            title: "t".to_string(),
            body: String::new(),
            status: "ready".to_string(),
            target_branch: "main".to_string(),
            labels: Vec::new(),
            priority: "normal".to_string(),
            assignees: vec![assignee.to_string()],
            blocked_by: Vec::new(),
            blockers_resolved: true,
            unresolved_blockers: Vec::new(),
            kind: "work".to_string(),
            parent_id: None,
            external_url: None,
            source: "github".to_string(),
            created_at: "2026-12-01T00:00:00Z".to_string(),
            updated_at: "2026-12-01T00:00:00Z".to_string(),
        }
    }

    fn cfg(source: &str, ready_assignee: &str) -> TicketsConfig {
        TicketsConfig {
            source: source.to_string(),
            ready_assignee: Some(ready_assignee.to_string()),
            ..TicketsConfig::default()
        }
    }

    #[test]
    fn ready_labels_entry_naming_scope_label_is_satisfied_for_external_sources() {
        let mut t = ticket("#1", "t");
        t.source = "github".to_string();
        let mut c = TicketsConfig {
            source: "github".to_string(),
            scope_label: Some("AB-Managed".to_string()),
            ready_labels: vec!["ab-managed".to_string()],
            ..TicketsConfig::default()
        };
        // The scope label is hidden from visible labels, yet the entry is satisfied.
        assert!(is_ticket_ready_eligible_fields(&t, &c));

        // Mixed list: the scope entry is skipped; every other entry is still required.
        c.ready_labels = vec!["ab-managed".to_string(), "approved".to_string()];
        assert!(!is_ticket_ready_eligible_fields(&t, &c));
        t.labels = vec!["Approved".to_string()];
        assert!(is_ticket_ready_eligible_fields(&t, &c));

        // Without a scope_label the entry is an ordinary required label.
        c.scope_label = None;
        assert!(!is_ticket_ready_eligible_fields(&t, &c));

        // Local sources ignore scope_label: the literal ready_labels rule applies.
        let mut local = ticket("T-1", "t");
        local.labels = vec!["approved".to_string()];
        let lc = TicketsConfig {
            source: "local".to_string(),
            scope_label: Some("ab-managed".to_string()),
            ready_labels: vec!["ab-managed".to_string(), "approved".to_string()],
            ..TicketsConfig::default()
        };
        assert!(!is_ticket_ready_eligible_fields(&local, &lc));
        local.labels.push("ab-managed".to_string());
        assert!(is_ticket_ready_eligible_fields(&local, &lc));
    }

    #[test]
    fn intake_ready_body_links_safe_ids_and_keeps_unsafe_ids_plain() {
        assert_eq!(
            format_intake_ready_body(&ticket("T-42", "Fix login")),
            "Ticket [T-42](ticket:T-42) is ready: `Fix login` (target: `main`)"
        );
        assert_eq!(
            format_intake_ready_body(&ticket("#42", "Fix login")),
            "Ticket [#42](ticket:#42) is ready: `Fix login` (target: `main`)"
        );
        for unsafe_id in ["T 42", "T-[4]", "a(b)", "<x>", "a\\b", "a`b", "a\u{7}b"] {
            assert_eq!(
                format_intake_ready_body(&ticket(unsafe_id, "t")),
                format!("Ticket {unsafe_id} is ready: `t` (target: `main`)"),
                "{unsafe_id:?}"
            );
        }
    }

    #[test]
    fn external_unresolved_me_is_never_eligible() {
        assert!(!is_ticket_ready_eligible_fields(
            &ready_ticket("me"),
            &cfg("github", "me")
        ));
        assert!(!is_ticket_ready_eligible_fields(
            &ready_ticket("me"),
            &cfg("command", "me")
        ));
    }

    #[test]
    fn local_me_is_matched_literally() {
        let mut t = ready_ticket("me");
        t.source = "local".to_string();
        assert!(is_ticket_ready_eligible_fields(&t, &cfg("local", "me")));
        let mut other = ready_ticket("alice");
        other.source = "local".to_string();
        assert!(!is_ticket_ready_eligible_fields(
            &other,
            &cfg("local", "me")
        ));
    }

    #[test]
    fn resolved_external_assignee_matches_case_insensitively() {
        assert!(is_ticket_ready_eligible_fields(
            &ready_ticket("ALICE"),
            &cfg("github", "alice")
        ));
        assert!(!is_ticket_ready_eligible_fields(
            &ready_ticket("me"),
            &cfg("github", "alice")
        ));
    }

    fn resolved(source: &str, authenticated_user: &str) -> TicketsConfig {
        let init = crate::tickets::protocol::InitializeResult {
            protocol_version: crate::tickets::protocol::PROTOCOL_VERSION,
            name: "fake".to_string(),
            version: "0".to_string(),
            capabilities: Default::default(),
            warnings: Vec::new(),
            authenticated_user: Some(authenticated_user.to_string()),
        };
        crate::tickets::effective_tickets_config(&cfg(source, "me"), &init).unwrap()
    }

    /// Regression (#2129): a session whose authenticated login is itself `me` is resolved, so
    /// tickets assigned to that user are eligible; only the unresolved sentinel fails closed.
    #[test]
    fn resolved_login_named_me_is_eligible() {
        for source in ["github", "command"] {
            let eff = resolved(source, "me");
            assert_eq!(eff.ready_assignee.as_deref(), Some("me"));
            assert!(eff.ready_assignee_resolved);
            assert!(is_ticket_ready_eligible_fields(&ready_ticket("me"), &eff));
            assert!(is_ticket_ready_eligible_fields(&ready_ticket("ME"), &eff));
            assert!(!is_ticket_ready_eligible_fields(
                &ready_ticket("alice"),
                &eff
            ));
        }
        // The raw (unresolved) config still fails closed for the same ticket.
        assert!(!is_ticket_ready_eligible_fields(
            &ready_ticket("me"),
            &cfg("github", "me")
        ));
    }

    /// `me` and `ME` as the authenticated login behave identically (case-insensitive match,
    /// provenance-based guard), for tickets assigned either spelling.
    #[test]
    fn resolved_login_me_is_case_consistent() {
        for login in ["me", "ME", "Me"] {
            let eff = resolved("github", login);
            for assignee in ["me", "ME", "Me"] {
                assert!(
                    is_ticket_ready_eligible_fields(&ready_ticket(assignee), &eff),
                    "login {login} vs assignee {assignee}"
                );
            }
            assert!(!is_ticket_ready_eligible_fields(&ready_ticket("bob"), &eff));
        }
    }

    /// Provenance never comes from `autobuild.toml`: a parsed config is always unresolved.
    #[test]
    fn ready_assignee_resolved_is_runtime_only() {
        let parsed: TicketsConfig = toml::from_str(
            "source = \"github\"\nready_assignee = \"me\"\nready_assignee_resolved = true\n",
        )
        .unwrap();
        assert!(!parsed.ready_assignee_resolved);
        let serialized = toml::to_string(&resolved("github", "me")).unwrap();
        assert!(
            !serialized.contains("ready_assignee_resolved"),
            "{serialized}"
        );
    }
}
