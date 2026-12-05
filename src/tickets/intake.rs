use anyhow::Result;

use crate::board::{Board, Ticket};
use crate::config::TicketsConfig;

/// Evaluates the pure field-level `#intake` readiness gate for a ticket (`status == "ready"`,
/// `blockers_resolved == true`, all `[tickets].ready_labels` present case-insensitively, and
/// `[tickets].ready_assignee` matched case-insensitively when configured).
///
/// Note: For external sources, `ready_assignee` is compared literally (case-insensitively)
/// against mirrored `assignees` handles.
pub fn is_ticket_ready_eligible_fields(ticket: &Ticket, cfg: &TicketsConfig) -> bool {
    if ticket.status != "ready" || !ticket.blockers_resolved {
        return false;
    }
    for required_label in &cfg.ready_labels {
        let req_lower = required_label.to_lowercase();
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
pub fn format_intake_ready_body(ticket: &Ticket) -> String {
    let safe_title = markdown_inline_code(&ticket.title);
    format!(
        "Ticket {} is ready: {} (target: `{}`)",
        ticket.id, safe_title, ticket.target_branch
    )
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
