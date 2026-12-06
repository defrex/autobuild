//! Adapter configuration parsed from `initialize.params.config`.
//!
//! Configuration problems never fail `initialize`. They are reported as
//! [`ConfigReport::errors`]; while any exist, every `ticket.list/get/create/
//! update` is refused with `-32002` before any HTTP request, and only
//! `ticket.validate` runs.

use std::collections::BTreeMap;
use std::path::PathBuf;

use ab_ticket_protocol::InitializeParams;
use serde_json::Value;

use crate::assignees::check_login_form;
use crate::mapping::{Status, is_reserved};
use crate::priority::is_priority_label;
use crate::tree::NODE_LABEL;

pub const STATE_LABEL_PREFIX: &str = "autobuild:";
const MAX_LABEL_LEN: usize = 50;

/// The configured state label for each open, labelled status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StateLabels {
    pub icebox: String,
    pub ready: String,
    pub in_progress: String,
}

impl Default for StateLabels {
    fn default() -> Self {
        Self {
            icebox: "autobuild:icebox".into(),
            ready: "autobuild:ready".into(),
            in_progress: "autobuild:in-progress".into(),
        }
    }
}

impl StateLabels {
    /// The label carried by an open issue in `status`; `None` for `triage`
    /// and the closed statuses.
    pub fn for_status(&self, status: Status) -> Option<&str> {
        match status {
            Status::Icebox => Some(&self.icebox),
            Status::Ready => Some(&self.ready),
            Status::InProgress => Some(&self.in_progress),
            Status::Triage | Status::Done | Status::Closed => None,
        }
    }

    /// The status a label maps to (case-insensitive).
    pub fn status_of(&self, label: &str) -> Option<Status> {
        [Status::Icebox, Status::Ready, Status::InProgress]
            .into_iter()
            .find(|s| {
                self.for_status(*s)
                    .is_some_and(|l| l.eq_ignore_ascii_case(label))
            })
    }

    pub fn is_state_label(&self, label: &str) -> bool {
        self.status_of(label).is_some()
    }

    pub fn all(&self) -> [&str; 3] {
        [&self.icebox, &self.ready, &self.in_progress]
    }
}

/// Validated adapter configuration.
#[derive(Clone, Debug, Default)]
pub struct AdapterConfig {
    pub repo: Option<String>,
    pub repo_root: PathBuf,
    pub base_branch: String,
    pub state_labels: StateLabels,
    /// `[tickets].scope_label` (tickets.md §1, Tracker Scope): only issues
    /// carrying it are managed. `None` manages the whole tracker. Invalid
    /// values are config errors, so a bad scope never widens to everything.
    pub scope_label: Option<String>,
    pub create_labels: Vec<String>,
    pub ready_labels: Vec<String>,
    pub create_assignee: Option<String>,
    pub ready_assignee: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConfigReport {
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

impl AdapterConfig {
    pub fn from_init(params: &InitializeParams) -> (Self, ConfigReport) {
        let mut report = ConfigReport::default();
        let cfg = &params.config;
        let adapter = match &cfg.adapter {
            Value::Object(map) => Some(map),
            Value::Null => None,
            _ => {
                report
                    .errors
                    .push("[tickets.github] must be a table".to_string());
                None
            }
        };

        let repo = match adapter.and_then(|m| m.get("repo")) {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => {
                report
                    .errors
                    .push("[tickets.github].repo must be a string `owner/name`".to_string());
                None
            }
        };

        let raw_state_labels = match adapter.and_then(|m| m.get("state_labels")) {
            None | Some(Value::Null) => BTreeMap::new(),
            Some(Value::Object(map)) => {
                let mut out = BTreeMap::new();
                for (k, v) in map {
                    match v {
                        Value::String(s) => {
                            out.insert(k.clone(), s.clone());
                        }
                        _ => report.errors.push(format!(
                            "[tickets.github].state_labels.{k} must be a string"
                        )),
                    }
                }
                out
            }
            Some(_) => {
                report
                    .errors
                    .push("[tickets.github].state_labels must be a table".to_string());
                BTreeMap::new()
            }
        };
        let state_labels = resolve_state_labels(&raw_state_labels, &mut report.errors);

        for (key, labels) in [
            ("create_labels", &cfg.create_labels),
            ("ready_labels", &cfg.ready_labels),
        ] {
            for label in labels {
                if is_reserved(label) {
                    report.errors.push(format!(
                        "[tickets].{key} entry `{label}` uses the reserved `autobuild:` prefix; ticket states are managed by Autobuild (set them with `ab ticket update --status`)"
                    ));
                } else if is_priority_label(label) {
                    report.errors.push(format!(
                        "[tickets].{key} entry `{label}` uses the reserved `priority:` prefix; priority is managed by Autobuild (set it with `--priority`)"
                    ));
                } else if label.eq_ignore_ascii_case(NODE_LABEL) {
                    report.errors.push(format!(
                        "[tickets].{key} entry `{label}` names the managed `node` label; integration nodes are set with `--kind node`"
                    ));
                }
            }
        }

        if let Some(scope) = &cfg.scope_label
            && let Some(problem) = scope_label_problem(scope)
        {
            report
                .errors
                .push(format!("[tickets].scope_label {problem}"));
        }

        for (key, value) in [
            ("create_assignee", &cfg.create_assignee),
            ("ready_assignee", &cfg.ready_assignee),
        ] {
            if let Some(v) = value
                && let Err(e) = check_login_form(v)
            {
                report
                    .errors
                    .push(format!("[tickets].{key}: {}", e.message));
            }
        }

        (
            Self {
                repo,
                repo_root: PathBuf::from(&params.repo_root),
                base_branch: params.base_branch.clone(),
                state_labels,
                scope_label: cfg.scope_label.clone(),
                create_labels: cfg.create_labels.clone(),
                ready_labels: cfg.ready_labels.clone(),
                create_assignee: cfg.create_assignee.clone(),
                ready_assignee: cfg.ready_assignee.clone(),
            },
            report,
        )
    }
}

/// Why `[tickets].scope_label` is unusable on GitHub, if it is: the shared
/// format rules (tickets.md §1) plus the same reserved names as
/// `create_labels`.
fn scope_label_problem(scope: &str) -> Option<String> {
    let problem = if scope.is_empty() {
        "must be non-empty".to_string()
    } else if scope != scope.trim() {
        "must be trimmed".to_string()
    } else if scope.chars().count() > MAX_LABEL_LEN {
        format!("must be at most {MAX_LABEL_LEN} characters (GitHub's label limit)")
    } else if scope.contains(',') || scope.chars().any(char::is_control) {
        "must not contain commas or control characters".to_string()
    } else if is_reserved(scope) {
        format!(
            "`{scope}` uses the reserved `autobuild:` prefix; ticket states are managed by Autobuild"
        )
    } else if is_priority_label(scope) {
        format!("`{scope}` uses the reserved `priority:` prefix; priority is managed by Autobuild")
    } else if scope.eq_ignore_ascii_case(NODE_LABEL) {
        format!("`{scope}` names the managed `node` label")
    } else {
        return None;
    };
    Some(problem)
}

/// Resolves `[tickets.github].state_labels` (OPEN-1): values are suffixes
/// (`ready` → `autobuild:ready`); a value already starting with `autobuild:`
/// (case-insensitive) is taken as the full name.
fn resolve_state_labels(raw: &BTreeMap<String, String>, errors: &mut Vec<String>) -> StateLabels {
    let mut labels = StateLabels::default();
    for (key, value) in raw {
        let slot = match key.as_str() {
            "icebox" => &mut labels.icebox,
            "ready" => &mut labels.ready,
            "in_progress" => &mut labels.in_progress,
            other => {
                errors.push(format!(
                    "[tickets.github].state_labels has unknown key `{other}` (expected icebox, ready, in_progress)"
                ));
                continue;
            }
        };
        let value = value.trim();
        let full = if is_reserved(value) {
            value.to_string()
        } else {
            format!("{STATE_LABEL_PREFIX}{value}")
        };
        let suffix = &full[STATE_LABEL_PREFIX.len()..];
        if suffix.trim().is_empty() {
            errors.push(format!(
                "[tickets.github].state_labels.{key} must name a nonempty label suffix"
            ));
            continue;
        }
        if full.chars().count() > MAX_LABEL_LEN {
            errors.push(format!(
                "[tickets.github].state_labels.{key} resolves to `{full}`, longer than GitHub's {MAX_LABEL_LEN}-character label limit"
            ));
            continue;
        }
        if full.contains(',') || full.chars().any(char::is_control) {
            errors.push(format!(
                "[tickets.github].state_labels.{key} must not contain commas or control characters"
            ));
            continue;
        }
        *slot = full;
    }
    let all = [
        ("icebox", &labels.icebox),
        ("ready", &labels.ready),
        ("in_progress", &labels.in_progress),
    ];
    for i in 0..all.len() {
        for j in i + 1..all.len() {
            if all[i].1.eq_ignore_ascii_case(all[j].1) {
                errors.push(format!(
                    "[tickets.github].state_labels.{} and .{} both resolve to `{}`; state labels must be distinct",
                    all[i].0, all[j].0, all[i].1
                ));
            }
        }
    }
    labels
}

#[cfg(test)]
mod tests {
    use super::*;
    use ab_ticket_protocol::AdapterInitConfig;
    use serde_json::json;

    fn params(config: AdapterInitConfig) -> InitializeParams {
        InitializeParams {
            protocol_version: 1,
            repo_root: "/tmp/repo".into(),
            base_branch: "main".into(),
            config,
        }
    }

    fn with_adapter(adapter: Value) -> (AdapterConfig, ConfigReport) {
        AdapterConfig::from_init(&params(AdapterInitConfig {
            adapter,
            ..Default::default()
        }))
    }

    #[test]
    fn defaults() {
        let (cfg, report) = with_adapter(json!({}));
        assert_eq!(report, ConfigReport::default());
        assert_eq!(cfg.state_labels, StateLabels::default());
        assert_eq!(cfg.repo, None);
        assert_eq!(cfg.base_branch, "main");
        let (cfg, report) = with_adapter(json!({"repo": null, "state_labels": {}}));
        assert!(report.errors.is_empty());
        assert_eq!(cfg.state_labels, StateLabels::default());
    }

    #[test]
    fn repo_and_unknown_keys() {
        let (cfg, report) = with_adapter(json!({"repo": "octo/widgets", "future": 1}));
        assert!(report.errors.is_empty());
        assert_eq!(cfg.repo.as_deref(), Some("octo/widgets"));
        let (_, report) = with_adapter(json!({"repo": 5}));
        assert_eq!(report.errors.len(), 1);
    }

    #[test]
    fn suffix_and_full_name_values() {
        let (cfg, report) = with_adapter(json!({"state_labels": {
            "icebox": "later",
            "ready": "AutoBuild:Go",
            "in_progress": "  doing  ",
        }}));
        assert!(report.errors.is_empty(), "{report:?}");
        assert_eq!(cfg.state_labels.icebox, "autobuild:later");
        assert_eq!(cfg.state_labels.ready, "AutoBuild:Go");
        assert_eq!(cfg.state_labels.in_progress, "autobuild:doing");
        assert_eq!(
            cfg.state_labels.status_of("autobuild:go"),
            Some(Status::Ready)
        );
        assert_eq!(cfg.state_labels.status_of("autobuild:ready"), None);
    }

    #[test]
    fn multibyte_state_labels_never_split_characters() {
        let (cfg, report) = with_adapter(json!({"state_labels": {
            "icebox": "💥",
            "ready": "AUTOBUILD:éé",
            "in_progress": "é",
        }}));
        assert!(report.errors.is_empty(), "{report:?}");
        assert_eq!(cfg.state_labels.icebox, "autobuild:💥");
        assert_eq!(cfg.state_labels.ready, "AUTOBUILD:éé");
        assert_eq!(cfg.state_labels.in_progress, "autobuild:é");
        // A near-miss multibyte prefix is a suffix, not a reserved name.
        let (cfg, report) = with_adapter(json!({"state_labels": {"ready": "autobuilé:x"}}));
        assert!(report.errors.is_empty(), "{report:?}");
        assert_eq!(cfg.state_labels.ready, "autobuild:autobuilé:x");
    }

    #[test]
    fn rejects_bad_state_labels() {
        for (labels, needle) in [
            (json!({"ready": ""}), "nonempty"),
            (json!({"ready": "   "}), "nonempty"),
            (json!({"ready": "autobuild:"}), "nonempty"),
            (json!({"done": "x"}), "unknown key `done`"),
            (json!({"ready": "x", "icebox": "autobuild:X"}), "distinct"),
            (json!({"ready": "a,b"}), "commas"),
            (json!({"ready": "a\u{7}b"}), "control"),
            (json!({"ready": "x".repeat(41)}), "50-character"),
            (json!({"ready": 3}), "must be a string"),
        ] {
            let (_, report) = with_adapter(json!({ "state_labels": labels }));
            assert!(
                report.errors.iter().any(|e| e.contains(needle)),
                "{labels}: {report:?}"
            );
        }
        // Exactly 50 characters is fine.
        let (_, report) = with_adapter(json!({"state_labels": {"ready": "x".repeat(40)}}));
        assert!(report.errors.is_empty(), "{report:?}");
    }

    #[test]
    fn reserved_create_and_ready_labels_are_errors() {
        let (_, report) = AdapterConfig::from_init(&params(AdapterInitConfig {
            create_labels: vec!["autobuild".into(), "AUTOBUILD:ready".into()],
            ready_labels: vec!["autobuild:go".into(), "groomed".into()],
            ..Default::default()
        }));
        assert_eq!(report.errors.len(), 2, "{report:?}");
        assert!(report.errors[0].contains("create_labels entry `AUTOBUILD:ready`"));
        assert!(report.errors[1].contains("ready_labels entry `autobuild:go`"));
    }

    #[test]
    fn managed_labels_in_label_gates_are_errors() {
        let (_, report) = AdapterConfig::from_init(&params(AdapterInitConfig {
            create_labels: vec!["Priority:High".into(), "NODE".into(), "bug".into()],
            ready_labels: vec!["node".into(), "priority:p1".into(), "nodes".into()],
            ..Default::default()
        }));
        assert_eq!(report.errors.len(), 4, "{report:?}");
        assert!(report.errors[0].contains("create_labels entry `Priority:High`"));
        assert!(report.errors[0].contains("`priority:`"));
        assert!(report.errors[1].contains("create_labels entry `NODE`"));
        assert!(report.errors[2].contains("ready_labels entry `node`"));
        assert!(report.errors[3].contains("ready_labels entry `priority:p1`"));
    }

    #[test]
    fn scope_label_settings() {
        let scoped = |scope: &str| {
            AdapterConfig::from_init(&params(AdapterInitConfig {
                scope_label: Some(scope.to_string()),
                ..Default::default()
            }))
        };
        for ok in ["ab-managed", "Auto Build ✓", &"x".repeat(50), "nodes"] {
            let (cfg, report) = scoped(ok);
            assert_eq!(report, ConfigReport::default(), "{ok}");
            assert_eq!(cfg.scope_label.as_deref(), Some(ok));
        }
        let (cfg, report) = with_adapter(json!({}));
        assert_eq!(report, ConfigReport::default());
        assert_eq!(cfg.scope_label, None);

        for (bad, needle) in [
            ("", "non-empty"),
            (" ab", "trimmed"),
            ("ab\t", "trimmed"),
            (&"x".repeat(51), "50 characters"),
            ("a,b", "commas"),
            ("a\u{7}b", "control"),
            ("autobuild:mine", "`autobuild:`"),
            ("AutoBuild:Ready", "`autobuild:`"),
            ("Priority:High", "`priority:`"),
            ("NODE", "`node`"),
        ] {
            let (_, report) = scoped(bad);
            assert_eq!(report.errors.len(), 1, "{bad:?}: {report:?}");
            assert!(
                report.errors[0].starts_with("[tickets].scope_label"),
                "{bad:?}: {report:?}"
            );
            assert!(report.errors[0].contains(needle), "{bad:?}: {report:?}");
        }
    }

    #[test]
    fn assignee_settings() {
        let (cfg, report) = AdapterConfig::from_init(&params(AdapterInitConfig {
            create_assignee: Some("me".into()),
            ready_assignee: Some("octocat".into()),
            ..Default::default()
        }));
        assert_eq!(report, ConfigReport::default());
        assert_eq!(cfg.create_assignee.as_deref(), Some("me"));
        assert_eq!(cfg.ready_assignee.as_deref(), Some("octocat"));

        // `me` is resolved at `initialize` (InitializeResult.authenticated_user), so it is
        // neither an error nor a warning.
        let (cfg, report) = AdapterConfig::from_init(&params(AdapterInitConfig {
            ready_assignee: Some("me".into()),
            ..Default::default()
        }));
        assert_eq!(report, ConfigReport::default());
        assert_eq!(cfg.ready_assignee.as_deref(), Some("me"));

        let (_, report) = AdapterConfig::from_init(&params(AdapterInitConfig {
            create_assignee: Some("-bad".into()),
            ready_assignee: Some("a b".into()),
            ..Default::default()
        }));
        assert_eq!(report.errors.len(), 2, "{report:?}");
        assert!(report.errors[0].starts_with("[tickets].create_assignee"));
        assert!(report.errors[1].starts_with("[tickets].ready_assignee"));
    }
}
