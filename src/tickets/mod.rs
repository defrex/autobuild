pub use ab_ticket_protocol as protocol;

pub mod adapter;
pub mod intake;

use anyhow::{Result, bail};

use crate::board::{
    Ticket, validate_ticket_kind, validate_ticket_priority, validate_ticket_status,
};
use crate::config::Config;
use crate::tickets::protocol::{AdapterInitConfig, WireTicket};

/// Builds the `initialize.params.config` payload sent to an external ticket adapter.
pub fn build_init_config(config: &Config) -> AdapterInitConfig {
    let adapter = if config.tickets.source == "github" {
        serde_json::to_value(&config.tickets.github).unwrap_or_else(|_| serde_json::json!({}))
    } else {
        serde_json::json!({})
    };
    AdapterInitConfig {
        create_labels: config.tickets.create_labels.clone(),
        ready_labels: config.tickets.ready_labels.clone(),
        create_assignee: config.tickets.create_assignee.clone(),
        ready_assignee: config.tickets.ready_assignee.clone(),
        poll_interval_seconds: config.tickets.poll_interval_seconds,
        adapter,
    }
}

/// Converts a canonical [`WireTicket`] received from an external adapter into a [`Ticket`]
/// ready to be stored in `.autobuild/board.db`.
///
/// `Ticket.source` is pinned explicitly to `config_source` (`config.tickets.source`, e.g.
/// `"github"` or `"command"`) so mirrored rows remain stable across adapter binary upgrades
/// or renames.
pub fn wire_ticket_to_board(
    wire: WireTicket,
    config_source: &str,
    base_branch: &str,
) -> Result<Ticket> {
    if wire.id.trim().is_empty() {
        bail!("external ticket id must not be empty");
    }
    let source = config_source.trim();
    if source.is_empty() || source == "local" {
        bail!(
            "wire_ticket_to_board requires a non-local config source (got `{config_source}` for `{}`)",
            wire.id
        );
    }
    validate_ticket_status(&wire.status)?;
    validate_ticket_priority(&wire.priority)?;
    validate_ticket_kind(&wire.kind)?;

    let target_branch = wire
        .target_branch
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(base_branch)
        .to_string();

    Ok(Ticket {
        id: wire.id,
        title: wire.title,
        body: wire.body,
        status: wire.status,
        target_branch,
        labels: wire.labels,
        priority: wire.priority,
        assignees: wire.assignees,
        blocked_by: wire.blocked_by,
        blockers_resolved: wire.blockers_resolved,
        unresolved_blockers: wire.unresolved_blockers,
        kind: wire.kind,
        parent_id: wire.parent_id,
        external_url: wire.external_url,
        source: source.to_string(),
        created_at: wire.created_at,
        updated_at: wire.updated_at,
    })
}

/// Result of converting an authoritative `event.snapshot` ticket list.
#[derive(Debug, Default)]
pub struct SnapshotConversion {
    /// Validated projections to apply to the mirror.
    pub tickets: Vec<Ticket>,
    /// IDs present in the raw snapshot whose projections failed validation. They must still be
    /// treated as present so reconciliation never prunes or closes their existing mirrored rows
    /// (an invalid entry is skipped, exactly like an invalid `event.ticket_upserted`).
    pub unapplied_ids: Vec<String>,
    /// `(id, error)` pairs for each rejected entry, for diagnostics.
    pub errors: Vec<(String, String)>,
}

/// Converts every [`WireTicket`] in an `event.snapshot`, partitioning valid projections from
/// rejected entries without losing the rejected entries' IDs.
pub fn convert_snapshot_tickets(
    wires: Vec<WireTicket>,
    config_source: &str,
    base_branch: &str,
) -> SnapshotConversion {
    let mut out = SnapshotConversion {
        tickets: Vec::with_capacity(wires.len()),
        ..SnapshotConversion::default()
    };
    for wire in wires {
        let wid = wire.id.clone();
        match wire_ticket_to_board(wire, config_source, base_branch) {
            Ok(t) => out.tickets.push(t),
            Err(err) => {
                if !wid.trim().is_empty() {
                    out.unapplied_ids.push(wid.clone());
                }
                out.errors.push((wid, format!("{err:#}")));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_wire() -> WireTicket {
        WireTicket {
            id: "#42".to_string(),
            title: "Ship adapter host".to_string(),
            body: "Spec".to_string(),
            status: "ready".to_string(),
            target_branch: None,
            labels: vec!["backend".to_string()],
            priority: "high".to_string(),
            assignees: vec!["alice".to_string()],
            blocked_by: vec![],
            blockers_resolved: true,
            unresolved_blockers: vec![],
            kind: "work".to_string(),
            parent_id: None,
            external_url: Some("https://github.com/org/repo/issues/42".to_string()),
            created_at: "2026-12-01T00:00:00Z".to_string(),
            updated_at: "2026-12-02T00:00:00Z".to_string(),
        }
    }

    #[test]
    fn wire_ticket_to_board_defaults_branch_and_pins_config_source() {
        let board_ticket = wire_ticket_to_board(sample_wire(), "github", "main-v2").unwrap();
        assert_eq!(board_ticket.source, "github");
        assert_eq!(board_ticket.target_branch, "main-v2");
        assert_eq!(board_ticket.id, "#42");

        let mut custom_branch = sample_wire();
        custom_branch.target_branch = Some("release-2.0".to_string());
        let board_ticket2 = wire_ticket_to_board(custom_branch, "command", "main-v2").unwrap();
        assert_eq!(board_ticket2.source, "command");
        assert_eq!(board_ticket2.target_branch, "release-2.0");
    }

    #[test]
    fn wire_ticket_to_board_rejects_invalid_fields() {
        assert!(wire_ticket_to_board(sample_wire(), "local", "main-v2").is_err());

        let mut bad_status = sample_wire();
        bad_status.status = "unknown".to_string();
        assert!(wire_ticket_to_board(bad_status, "github", "main-v2").is_err());

        let mut empty_id = sample_wire();
        empty_id.id = "   ".to_string();
        assert!(wire_ticket_to_board(empty_id, "github", "main-v2").is_err());
    }

    #[test]
    fn convert_snapshot_tickets_keeps_ids_of_invalid_entries() {
        let valid = sample_wire();
        let mut bad_status = sample_wire();
        bad_status.id = "#43".to_string();
        bad_status.status = "bogus".to_string();
        let mut bad_priority = sample_wire();
        bad_priority.id = "#44".to_string();
        bad_priority.priority = "whenever".to_string();
        let mut empty_id = sample_wire();
        empty_id.id = " ".to_string();

        let conv = convert_snapshot_tickets(
            vec![valid, bad_status, bad_priority, empty_id],
            "github",
            "main-v2",
        );
        assert_eq!(
            conv.tickets
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            vec!["#42"]
        );
        assert_eq!(
            conv.unapplied_ids,
            vec!["#43".to_string(), "#44".to_string()]
        );
        assert_eq!(conv.errors.len(), 3);
    }
}
