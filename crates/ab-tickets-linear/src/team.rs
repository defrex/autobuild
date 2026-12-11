//! The configured team and the canonical-status ↔ workflow-state mapping
//! (tickets.md §6.2). Resolution is a pure function over the team's states.
//!
//! - **Defaults by type:** `triage` ↔ `triage`, `icebox` ↔ `backlog`,
//!   `ready` ↔ `unstarted`, `in_progress` ↔ `started`, `done` ↔
//!   `completed`, `closed` ↔ `canceled`. Writes go to the lowest-`position`
//!   state of the type; reads map every state by its type.
//! - **`state_map`:** a value names a state (case-insensitive) or, failing
//!   that, a type (its lowest-position state). An entry overrides the write
//!   target and claims that state for reads.
//! - **Triage-less teams:** with no `triage` state and no `state_map.triage`,
//!   `triage` uses the `backlog` type both ways and `icebox` has no default.
//! - Any status may be unresolvable (`None`): writes to it are refused, and
//!   reads always succeed because every state has a type.

use std::collections::{BTreeMap, HashMap};

use serde::Deserialize;

use crate::status::Status;

const TYPES: [&str; 6] = [
    "triage",
    "backlog",
    "unstarted",
    "started",
    "completed",
    "canceled",
];

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct WorkflowState {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub position: f64,
}

/// The resolved mapping.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StateMap {
    targets: BTreeMap<Status, WorkflowState>,
    claims: HashMap<String, Status>,
    triage_fallback: bool,
    /// Unknown / duplicate `state_map` values, unresolvable `triage`.
    pub errors: Vec<String>,
    /// Other unresolvable statuses.
    pub warnings: Vec<String>,
}

/// The configured team.
#[derive(Clone, Debug, PartialEq)]
pub struct Team {
    pub id: String,
    pub key: String,
    pub name: String,
    pub states: Vec<WorkflowState>,
    pub map: StateMap,
}

fn lowest<'a>(states: &'a [WorkflowState], kind: &str) -> Option<&'a WorkflowState> {
    states
        .iter()
        .filter(|s| s.kind == kind)
        .min_by(|a, b| a.position.total_cmp(&b.position))
}

/// Status read for a state of type `kind` when nothing claims it.
fn by_type(kind: &str, triage_fallback: bool) -> Status {
    match kind {
        "triage" => Status::Triage,
        "backlog" if triage_fallback => Status::Triage,
        "backlog" => Status::Icebox,
        "unstarted" => Status::Ready,
        "started" => Status::InProgress,
        "completed" => Status::Done,
        "canceled" => Status::Closed,
        _ => Status::Triage,
    }
}

impl StateMap {
    /// Resolves `state_map` against `states` of team `key`.
    pub fn resolve(
        key: &str,
        states: &[WorkflowState],
        state_map: &BTreeMap<Status, String>,
    ) -> Self {
        let mut m = StateMap {
            triage_fallback: lowest(states, "triage").is_none()
                && !state_map.contains_key(&Status::Triage),
            ..Self::default()
        };
        for status in Status::ALL {
            let s = status.as_str();
            let target = match state_map.get(&status) {
                Some(v) => {
                    let by_name = states
                        .iter()
                        .filter(|st| st.name.eq_ignore_ascii_case(v))
                        .min_by(|a, b| a.position.total_cmp(&b.position));
                    let found = match by_name {
                        Some(st) => Some(st),
                        None => match TYPES.iter().find(|t| t.eq_ignore_ascii_case(v)) {
                            Some(t) => match lowest(states, t) {
                                Some(st) => Some(st),
                                None => {
                                    m.errors.push(format!(
                                        "[tickets.linear].state_map.{s} = \"{v}\": team {key} has no `{t}` workflow state"
                                    ));
                                    continue;
                                }
                            },
                            None => {
                                let names: Vec<&str> =
                                    states.iter().map(|st| st.name.as_str()).collect();
                                m.errors.push(format!(
                                    "[tickets.linear].state_map.{s} = \"{v}\" names no workflow state of team {key} (states: {})",
                                    names.join(", ")
                                ));
                                continue;
                            }
                        },
                    };
                    if let Some(st) = found {
                        m.claims.insert(st.id.clone(), status);
                    }
                    found
                }
                None => {
                    let kind = match status {
                        Status::Triage if m.triage_fallback => Some("backlog"),
                        Status::Icebox if m.triage_fallback => None,
                        _ => Some(status.default_type()),
                    };
                    kind.and_then(|k| lowest(states, k))
                }
            };
            match target {
                Some(st) => {
                    m.targets.insert(status, st.clone());
                }
                None if status == Status::Triage => m.errors.push(format!(
                    "team {key} has no workflow state for `triage` (needed to create tickets); map [tickets.linear].state_map.triage to a state"
                )),
                None if !state_map.contains_key(&status) => m.warnings.push(format!(
                    "team {key} has no default workflow state for `{s}`; writes to `{s}` are refused until [tickets.linear].state_map.{s} maps it to a state"
                )),
                None => {}
            }
        }
        let pairs: Vec<(Status, &WorkflowState)> = m.targets.iter().map(|(k, v)| (*k, v)).collect();
        let mut dups = Vec::new();
        for (i, (a, sa)) in pairs.iter().enumerate() {
            for (b, sb) in &pairs[i + 1..] {
                if sa.id == sb.id {
                    dups.push(format!(
                        "[tickets.linear].state_map: `{}` and `{}` both resolve to workflow state \"{}\"; map them to different states",
                        a.as_str(),
                        b.as_str(),
                        sa.name
                    ));
                }
            }
        }
        m.errors.extend(dups);
        m
    }

    /// The canonical status of a state of this team.
    pub fn read(&self, state_id: &str, kind: &str) -> Status {
        self.claims
            .get(state_id)
            .copied()
            .unwrap_or_else(|| by_type(kind, self.triage_fallback))
    }

    /// The state a write of `status` moves to.
    pub fn target(&self, status: Status) -> Option<&WorkflowState> {
        self.targets.get(&status)
    }

    /// Ids of `states` that read as `status`.
    pub fn ids_reading_as(&self, states: &[WorkflowState], status: Status) -> Vec<String> {
        states
            .iter()
            .filter(|s| self.read(&s.id, &s.kind) == status)
            .map(|s| s.id.clone())
            .collect()
    }
}

impl Team {
    /// The canonical status of one of this team's states.
    pub fn read(&self, state_id: &str, kind: &str) -> Status {
        self.map.read(state_id, kind)
    }

    /// The write target for `status`, or the actionable `-32002`.
    pub fn target(&self, status: Status) -> Result<&WorkflowState, crate::error::AdapterError> {
        self.map.target(status).ok_or_else(|| {
            crate::error::AdapterError::invalid_input(format!(
                "team {} has no workflow state for `{}`; map [tickets.linear].state_map.{} to a state",
                self.key,
                status.as_str(),
                status.as_str()
            ))
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn st(id: &str, name: &str, kind: &str, position: f64) -> WorkflowState {
        WorkflowState {
            id: id.into(),
            name: name.into(),
            kind: kind.into(),
            position,
        }
    }

    pub fn default_states() -> Vec<WorkflowState> {
        vec![
            st("s-triage", "Triage", "triage", 0.0),
            st("s-backlog", "Backlog", "backlog", 0.0),
            st("s-todo", "Todo", "unstarted", 0.0),
            st("s-progress", "In Progress", "started", 0.0),
            st("s-review", "In Review", "started", 1.0),
            st("s-done", "Done", "completed", 0.0),
            st("s-canceled", "Canceled", "canceled", 0.0),
            st("s-dup", "Duplicate", "canceled", 1.0),
        ]
    }

    fn map(states: &[WorkflowState], pairs: &[(Status, &str)]) -> StateMap {
        StateMap::resolve(
            "ENG",
            states,
            &pairs.iter().map(|(k, v)| (*k, v.to_string())).collect(),
        )
    }

    #[test]
    fn type_defaults() {
        let s = default_states();
        let m = map(&s, &[]);
        assert!(m.errors.is_empty() && m.warnings.is_empty(), "{m:?}");
        for (status, id) in [
            (Status::Triage, "s-triage"),
            (Status::Icebox, "s-backlog"),
            (Status::Ready, "s-todo"),
            (Status::InProgress, "s-progress"),
            (Status::Done, "s-done"),
            (Status::Closed, "s-canceled"),
        ] {
            assert_eq!(m.target(status).unwrap().id, id);
        }
        assert_eq!(m.read("s-review", "started"), Status::InProgress);
        assert_eq!(m.read("s-dup", "canceled"), Status::Closed);
        assert_eq!(
            m.ids_reading_as(&s, Status::Closed),
            vec!["s-canceled", "s-dup"]
        );
    }

    #[test]
    fn name_and_type_overrides_claim_reads() {
        let s = default_states();
        let m = map(
            &s,
            &[
                (Status::InProgress, "in review"),
                (Status::Ready, "unstarted"),
            ],
        );
        assert!(m.errors.is_empty(), "{m:?}");
        assert_eq!(m.target(Status::InProgress).unwrap().id, "s-review");
        assert_eq!(m.read("s-review", "started"), Status::InProgress);
        assert_eq!(m.target(Status::Ready).unwrap().id, "s-todo");
    }

    #[test]
    fn duplicates_and_unknown_names_are_errors() {
        let s = default_states();
        let m = map(&s, &[(Status::Ready, "Backlog")]);
        assert_eq!(m.errors.len(), 1, "{m:?}");
        assert!(
            m.errors[0].contains("`icebox` and `ready`"),
            "{:?}",
            m.errors
        );
        let m = map(&s, &[(Status::Done, "Shipped")]);
        assert!(
            m.errors[0].contains("names no workflow state"),
            "{:?}",
            m.errors
        );
    }

    #[test]
    fn triage_less_team_falls_back_to_backlog() {
        let s: Vec<_> = default_states()
            .into_iter()
            .filter(|s| s.kind != "triage")
            .collect();
        let m = map(&s, &[]);
        assert!(m.errors.is_empty(), "{m:?}");
        assert_eq!(m.target(Status::Triage).unwrap().id, "s-backlog");
        assert!(m.target(Status::Icebox).is_none());
        assert_eq!(m.warnings.len(), 1);
        assert_eq!(m.read("s-backlog", "backlog"), Status::Triage);
    }

    #[test]
    fn team_without_triage_or_backlog_does_not_panic() {
        let s: Vec<_> = default_states()
            .into_iter()
            .filter(|s| s.kind != "triage" && s.kind != "backlog")
            .collect();
        let m = map(&s, &[]);
        assert!(m.target(Status::Triage).is_none());
        assert_eq!(m.errors.len(), 1, "{m:?}");
        assert!(m.errors[0].contains("`triage`"));
        let team = Team {
            id: "t".into(),
            key: "ENG".into(),
            name: "Eng".into(),
            states: s,
            map: m,
        };
        let e = team.target(Status::Triage).unwrap_err();
        assert_eq!(e.code, ab_ticket_protocol::ERR_INVALID_INPUT);
        assert_eq!(team.read("x", "backlog"), Status::Triage);
    }
}
