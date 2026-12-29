pub mod identity;
pub use ab_ticket_protocol as protocol;

pub mod adapter;
pub mod intake;
pub mod portable;

use anyhow::{Result, bail};

use crate::board::{
    Ticket, validate_ticket_kind, validate_ticket_priority, validate_ticket_status,
};
use crate::config::{Config, TicketsConfig};
use crate::tickets::protocol::{AdapterInitConfig, InitializeResult, WireTicket};

/// The `[tickets].ready_assignee` value an external adapter resolves to its credential's login.
pub const READY_ASSIGNEE_ME: &str = "me";

/// Computes the **effective** [`TicketsConfig`] for one external adapter session (tickets.md
/// §2 / §3.1): the single point where `ready_assignee = "me"` is substituted with the
/// adapter's `InitializeResult.authenticated_user`.
///
/// Applies to external sources only — `source = "local"` has no adapter handshake, so callers
/// never invoke this for it (local `ready_assignee`, including `me`, is matched literally).
///
/// - `ready_assignee` other than exactly `"me"` (unset or a literal login): returned unchanged;
///   any `authenticated_user` is ignored.
/// - `"me"` with a non-blank `authenticated_user`: a clone whose `ready_assignee` is that login
///   and whose `ready_assignee_resolved` is `true` (so a login that is itself `me` is still
///   treated as resolved by eligibility).
/// - `"me"` without one: an actionable error asking for a literal login (including the
///   adapter's initialize warnings, which usually name the real cause).
///
/// It is also the scope gate (tickets.md §1, Tracker Scope): with `scope_label` set, an adapter
/// that does not advertise `capabilities.scope` is refused here, before any operation RPC or
/// `watch.start`, so it can never manage the whole tracker.
pub fn effective_tickets_config(
    cfg: &TicketsConfig,
    init: &InitializeResult,
) -> Result<TicketsConfig> {
    if cfg.scope_label.is_some() && !init.capabilities.scope {
        bail!(
            "ticket adapter `{}` does not support [tickets].scope_label (capabilities.scope = false); upgrade the adapter, or set scope_label = \"\" in autobuild.toml to opt out (tickets.source = \"github\" defaults scope_label to \"autobuild\")",
            init.name
        );
    }
    if cfg.ready_assignee.as_deref() != Some(READY_ASSIGNEE_ME) {
        return Ok(cfg.clone());
    }
    let login = init
        .authenticated_user
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let Some(login) = login else {
        let mut msg = format!(
            "ticket adapter `{}` did not resolve [tickets].ready_assignee = \"me\" (initialize returned no authenticated_user); set [tickets].ready_assignee to a literal login in autobuild.toml",
            init.name
        );
        if !init.warnings.is_empty() {
            msg.push_str("; adapter warnings: ");
            msg.push_str(&init.warnings.join("; "));
        }
        bail!(msg);
    };
    let mut effective = cfg.clone();
    effective.ready_assignee = Some(login.to_string());
    effective.ready_assignee_resolved = true;
    Ok(effective)
}

/// Builds the `initialize.params.config` payload sent to an external ticket adapter.
pub fn build_init_config(config: &Config) -> AdapterInitConfig {
    let adapter = match config.tickets.source.as_str() {
        "github" => serde_json::to_value(&config.tickets.github),
        "linear" => serde_json::to_value(&config.tickets.linear),
        _ => Ok(serde_json::json!({})),
    }
    .unwrap_or_else(|_| serde_json::json!({}));
    AdapterInitConfig {
        scope_label: config.tickets.scope_label.clone(),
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

    fn init_with(user: Option<&str>, warnings: &[&str]) -> InitializeResult {
        InitializeResult {
            protocol_version: crate::tickets::protocol::PROTOCOL_VERSION,
            name: "fake".to_string(),
            version: "0".to_string(),
            capabilities: Default::default(),
            warnings: warnings.iter().map(|w| w.to_string()).collect(),
            authenticated_user: user.map(ToString::to_string),
        }
    }

    fn external(ready_assignee: Option<&str>) -> TicketsConfig {
        TicketsConfig {
            source: "github".to_string(),
            ready_labels: vec!["groomed".to_string()],
            ready_assignee: ready_assignee.map(ToString::to_string),
            ..TicketsConfig::default()
        }
    }

    #[test]
    fn effective_tickets_config_matrix() {
        // Unset: unchanged, any authenticated_user ignored.
        let cfg = external(None);
        assert_eq!(
            effective_tickets_config(&cfg, &init_with(Some("bob"), &[])).unwrap(),
            cfg
        );

        // Literal: used as-is even when the adapter (unexpectedly) sends a login.
        let cfg = external(Some("alice"));
        assert_eq!(
            effective_tickets_config(&cfg, &init_with(Some("bob"), &[])).unwrap(),
            cfg
        );

        // `me` + login: substituted, every other field untouched.
        let cfg = external(Some("me"));
        let eff = effective_tickets_config(&cfg, &init_with(Some(" octocat "), &[])).unwrap();
        assert_eq!(eff.ready_assignee.as_deref(), Some("octocat"));
        let mut expected = cfg.clone();
        expected.ready_assignee = Some("octocat".to_string());
        expected.ready_assignee_resolved = true;
        assert_eq!(eff, expected);

        // Only the exact spelling `me` is resolved (matches the GitHub adapter's config).
        let cfg = external(Some("Me"));
        assert_eq!(
            effective_tickets_config(&cfg, &init_with(None, &[])).unwrap(),
            cfg
        );
    }

    #[test]
    fn effective_tickets_config_gates_scope_label_on_capability() {
        let mut init = init_with(Some("octocat"), &[]);
        // Unset scope: the capability is irrelevant either way.
        let cfg = external(None);
        assert_eq!(effective_tickets_config(&cfg, &init).unwrap(), cfg);

        // Set scope without the capability: refused, even when `me` would otherwise resolve.
        let mut scoped = external(Some("me"));
        scoped.scope_label = Some("ab-managed".to_string());
        let err = effective_tickets_config(&scoped, &init)
            .unwrap_err()
            .to_string();
        assert!(err.contains("ticket adapter `fake`"), "{err}");
        assert!(err.contains("capabilities.scope = false"), "{err}");
        assert!(err.contains("scope_label"), "{err}");
        assert!(err.contains("set scope_label = \"\""), "{err}");

        // With the capability: accepted, scope_label preserved, `me` still resolved.
        init.capabilities.scope = true;
        let eff = effective_tickets_config(&scoped, &init).unwrap();
        assert_eq!(eff.scope_label.as_deref(), Some("ab-managed"));
        assert_eq!(eff.ready_assignee.as_deref(), Some("octocat"));
    }

    #[test]
    fn build_init_config_omits_scope_label_when_unset() {
        let mut config = Config {
            tickets: external(None),
            ..Config::default()
        };
        let wire = serde_json::to_value(build_init_config(&config)).unwrap();
        assert!(wire.get("scope_label").is_none(), "{wire}");

        config.tickets.scope_label = Some("ab-managed".to_string());
        let init = build_init_config(&config);
        assert_eq!(init.scope_label.as_deref(), Some("ab-managed"));
        let wire = serde_json::to_value(&init).unwrap();
        assert_eq!(wire["scope_label"], "ab-managed");
    }

    /// tickets.md §1: `source = "github"` without `scope_label` forwards the `autobuild` default;
    /// an explicit `scope_label = ""` opts out and omits the key.
    #[test]
    fn build_init_config_forwards_github_default_scope_and_opt_out() {
        let parse = |raw: &str| {
            crate::config::Config::from_toml_bytes(
                raw.as_bytes(),
                std::path::Path::new("autobuild.toml"),
            )
            .unwrap()
        };
        let config = parse("[tickets]\nsource = \"github\"\n");
        let wire = serde_json::to_value(build_init_config(&config)).unwrap();
        assert_eq!(wire["scope_label"], "autobuild", "{wire}");

        let config = parse("[tickets]\nsource = \"github\"\nscope_label = \"\"\n");
        let wire = serde_json::to_value(build_init_config(&config)).unwrap();
        assert!(wire.get("scope_label").is_none(), "{wire}");
    }

    /// tickets.md §2: `source = "linear"` forwards `[tickets.linear]` verbatim as the adapter
    /// payload, and (unlike GitHub) leaves `scope_label` unset by default (§1: the team is the
    /// tracker boundary).
    #[test]
    fn build_init_config_forwards_linear_payload_without_default_scope() {
        let parse = |raw: &str| {
            crate::config::Config::from_toml_bytes(
                raw.as_bytes(),
                std::path::Path::new("autobuild.toml"),
            )
            .unwrap()
        };
        let config = parse(
            "[tickets]\nsource = \"linear\"\n[tickets.linear]\nteam_key = \"ENG\"\nstate_map = { ready = \"Todo\", icebox = \"backlog\" }\n",
        );
        assert_eq!(config.tickets.scope_label, None);
        let init = build_init_config(&config);
        assert_eq!(init.scope_label, None);
        assert_eq!(
            init.adapter,
            serde_json::json!({
                "team_key": "ENG",
                "state_map": { "icebox": "backlog", "ready": "Todo" },
            })
        );
        let wire = serde_json::to_value(&init).unwrap();
        assert!(wire.get("scope_label").is_none(), "{wire}");

        // Minimal config: an empty `state_map` still serializes, so the adapter sees both keys.
        let config =
            parse("[tickets]\nsource = \"linear\"\n[tickets.linear]\nteam_key = \"ENG\"\n");
        assert_eq!(
            build_init_config(&config).adapter,
            serde_json::json!({ "team_key": "ENG", "state_map": {} })
        );

        // An explicit scope_label is forwarded as-is.
        let config = parse(
            "[tickets]\nsource = \"linear\"\nscope_label = \"ab-managed\"\n[tickets.linear]\nteam_key = \"ENG\"\n",
        );
        assert_eq!(
            build_init_config(&config).scope_label.as_deref(),
            Some("ab-managed")
        );
    }

    #[test]
    fn effective_tickets_config_errors_without_identity() {
        let cfg = external(Some("me"));
        for user in [None, Some(""), Some("   ")] {
            let err = effective_tickets_config(&cfg, &init_with(user, &[]))
                .unwrap_err()
                .to_string();
            assert!(err.contains("ticket adapter `fake`"), "{err}");
            assert!(err.contains("ready_assignee"), "{err}");
            assert!(err.contains("literal login"), "{err}");
            assert!(!err.contains("adapter warnings"), "{err}");
        }
        let err = effective_tickets_config(
            &cfg,
            &init_with(None, &["bad token", "GET /user returned 403"]),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.ends_with("; adapter warnings: bad token; GET /user returned 403"),
            "{err}"
        );
    }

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
