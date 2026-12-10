//! Adapter configuration from `initialize` (`[tickets]` plus the
//! `[tickets.linear]` payload) and its validation (tickets.md §2, §6).
//!
//! Every problem is collected, never thrown: configuration errors block
//! every operation with `-32002` (only `ticket.validate` runs and reports
//! them) so a bad setting never falls back to managing the whole team.

use std::collections::BTreeMap;

use ab_ticket_protocol::{InitializeParams, sanitize_display};
use serde_json::Value;

use crate::NODE_LABEL;
use crate::status::Status;

/// The longest team key accepted (Linear owns the real rule).
pub const MAX_TEAM_KEY_LEN: usize = 10;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AdapterConfig {
    /// Uppercased; empty when missing or invalid (an error is reported).
    pub team_key: String,
    /// `[tickets.linear].state_map`, resolved against the team's states
    /// by [`crate::team`].
    pub state_map: BTreeMap<Status, String>,
    pub scope_label: Option<String>,
    pub create_labels: Vec<String>,
    pub ready_labels: Vec<String>,
    pub create_assignee: Option<String>,
    pub ready_assignee: Option<String>,
    pub base_branch: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ConfigReport {
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

fn is_node(name: &str) -> bool {
    name.trim().eq_ignore_ascii_case(NODE_LABEL)
}

fn check_labels(key: &str, labels: &[String], report: &mut ConfigReport) {
    for l in labels {
        if l.trim().is_empty() || l.trim() != l {
            report.errors.push(format!(
                "[tickets].{key} entries must be non-empty and trimmed"
            ));
        } else if is_node(l) {
            report.errors.push(format!(
                "[tickets].{key} must not name `{NODE_LABEL}` (reserved for integration nodes; use --kind node)"
            ));
        }
    }
}

/// Parses and validates the session configuration.
pub fn parse(params: &InitializeParams) -> (AdapterConfig, ConfigReport) {
    let c = &params.config;
    let mut report = ConfigReport::default();
    let mut cfg = AdapterConfig {
        scope_label: c.scope_label.clone().filter(|s| !s.is_empty()),
        create_labels: c.create_labels.clone(),
        ready_labels: c.ready_labels.clone(),
        create_assignee: c.create_assignee.clone(),
        ready_assignee: c.ready_assignee.clone(),
        base_branch: params.base_branch.clone(),
        ..AdapterConfig::default()
    };
    let adapter = match &c.adapter {
        Value::Object(m) => m.clone(),
        Value::Null => Default::default(),
        _ => {
            report
                .errors
                .push("[tickets.linear] must be a table".to_string());
            Default::default()
        }
    };
    for k in adapter.keys() {
        if k != "team_key" && k != "state_map" {
            report.warnings.push(format!(
                "unknown key `tickets.linear.{}` is ignored",
                sanitize_display(k)
            ));
        }
    }
    match adapter.get("team_key") {
        None | Some(Value::Null) => report.errors.push(
            "[tickets.linear].team_key is required (the Linear team key, e.g. \"ENG\")".to_string(),
        ),
        Some(Value::String(k))
            if !k.is_empty()
                && k.len() <= MAX_TEAM_KEY_LEN
                && k.bytes().all(|b| b.is_ascii_alphanumeric()) =>
        {
            cfg.team_key = k.to_ascii_uppercase();
        }
        Some(_) => report.errors.push(format!(
            "[tickets.linear].team_key must be 1-{MAX_TEAM_KEY_LEN} ASCII letters or digits (the Linear team key, e.g. \"ENG\")"
        )),
    }
    match adapter.get("state_map") {
        None | Some(Value::Null) => {}
        Some(Value::Object(m)) => {
            for (k, v) in m {
                let Some(status) = Status::parse(k) else {
                    report.errors.push(format!(
                        "[tickets.linear].state_map: unknown status `{}` (expected triage, icebox, ready, in_progress, done or closed)",
                        sanitize_display(k)
                    ));
                    continue;
                };
                match v.as_str() {
                    Some(s) if !s.trim().is_empty() && s.trim() == s => {
                        cfg.state_map.insert(status, s.to_string());
                    }
                    _ => report.errors.push(format!(
                        "[tickets.linear].state_map.{k} must be a non-empty, trimmed Linear workflow state name or type"
                    )),
                }
            }
        }
        Some(_) => report
            .errors
            .push("[tickets.linear].state_map must be a table".to_string()),
    }
    if let Some(scope) = &cfg.scope_label {
        if scope.trim() != scope || scope.chars().any(char::is_control) {
            report.errors.push(
                "[tickets].scope_label must be trimmed and free of control characters".into(),
            );
        } else if is_node(scope) {
            report.errors.push(format!(
                "[tickets].scope_label must not be `{NODE_LABEL}` (reserved for integration nodes)"
            ));
        }
    }
    check_labels("create_labels", &cfg.create_labels, &mut report);
    check_labels("ready_labels", &cfg.ready_labels, &mut report);
    for (key, v) in [
        ("create_assignee", &cfg.create_assignee),
        ("ready_assignee", &cfg.ready_assignee),
    ] {
        if let Some(v) = v
            && (v.trim().is_empty() || v.trim() != v)
        {
            report
                .errors
                .push(format!("[tickets].{key} must be non-empty and trimmed"));
        }
    }
    // An emailed `ready_assignee` is refused by core's config check for
    // `source = "linear"`; `ticket.validate` resolves it and names the
    // display name to use instead (tickets.md §6.5).
    (cfg, report)
}

#[cfg(test)]
mod tests {
    use ab_ticket_protocol::AdapterInitConfig;
    use serde_json::json;

    use super::*;

    fn params(adapter: Value, f: impl FnOnce(&mut AdapterInitConfig)) -> InitializeParams {
        let mut config = AdapterInitConfig {
            adapter,
            ..AdapterInitConfig::default()
        };
        f(&mut config);
        InitializeParams {
            protocol_version: 1,
            repo_root: "/r".into(),
            base_branch: "main".into(),
            config,
        }
    }

    #[test]
    fn team_key_is_required_and_uppercased() {
        let (cfg, r) = parse(&params(json!({"team_key": "eng"}), |_| {}));
        assert!(r.errors.is_empty(), "{r:?}");
        assert_eq!(cfg.team_key, "ENG");
        for bad in [
            json!({}),
            json!({"team_key": ""}),
            json!({"team_key": "EN G"}),
            json!({"team_key": "ABCDEFGHIJK"}),
            json!({"team_key": 5}),
        ] {
            let (cfg, r) = parse(&params(bad.clone(), |_| {}));
            assert_eq!(r.errors.len(), 1, "{bad}: {r:?}");
            assert!(r.errors[0].contains("team_key"));
            assert_eq!(cfg.team_key, "");
        }
    }

    #[test]
    fn state_map_keys_and_values() {
        let (cfg, r) = parse(&params(
            json!({"team_key": "ENG", "state_map": {"ready": "Todo", "bogus": "x", "done": " Done", "closed": ""}}),
            |_| {},
        ));
        assert_eq!(
            cfg.state_map.get(&Status::Ready).map(String::as_str),
            Some("Todo")
        );
        assert_eq!(r.errors.len(), 3, "{r:?}");
        assert!(
            r.errors
                .iter()
                .any(|e| e.contains("unknown status `bogus`"))
        );
    }

    #[test]
    fn reserved_node_and_assignees() {
        let (_, r) = parse(&params(json!({"team_key": "ENG", "typo": 1}), |c| {
            c.scope_label = Some("Node".into());
            c.create_labels = vec!["NODE".into()];
            c.ready_labels = vec!["node".into(), " x".into()];
            c.ready_assignee = Some("alice@example.com".into());
            c.create_assignee = Some("bob@example.com".into());
        }));
        assert_eq!(r.errors.len(), 4, "{r:?}");
        assert_eq!(r.warnings.len(), 1);
        assert!(r.warnings[0].contains("tickets.linear.typo"));
    }
}
