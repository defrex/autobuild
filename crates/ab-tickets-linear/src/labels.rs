//! Label lookup, on-demand creation and the exact-`node` check
//! (tickets.md §6.4). Lookups cover our team's labels plus workspace labels
//! only (filtered server-side so other teams cannot fill the page); team
//! labels win over workspace labels; label groups are never applied.

use serde::Deserialize;
use serde_json::json;

use crate::NODE_LABEL;
use crate::error::AdapterError;
use crate::ops::{Api, Ctx, lock};
use crate::queries;
use crate::team::Team;

/// A label that can be applied.
#[derive(Clone, Debug, PartialEq)]
pub struct LabelInfo {
    pub id: String,
    pub name: String,
}

/// The state of the `node` label.
#[derive(Clone, Debug, PartialEq)]
pub enum NodeLabel {
    Exact(LabelInfo),
    Missing,
}

#[derive(Deserialize)]
struct TeamId {
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawLabel {
    id: String,
    name: String,
    #[serde(default)]
    is_group: bool,
    #[serde(default)]
    team: Option<TeamId>,
}

/// Finds `name` (case-insensitive) among our team's and workspace labels.
pub fn lookup(
    ctx: &Ctx,
    api: &Api<'_>,
    team: &Team,
    name: &str,
) -> Result<Option<LabelInfo>, AdapterError> {
    let key = name.to_lowercase();
    if let Some(l) = lock(&ctx.labels).get(&key).cloned() {
        return Ok(Some(l));
    }
    let r = api.q(
        "AbLabels",
        queries::LABELS,
        json!({ "name": name, "teamId": team.id }),
    )?;
    let nodes: Vec<RawLabel> = r
        .data
        .get("issueLabels")
        .and_then(|c| c.get("nodes"))
        .map(|n| serde_json::from_value(n.clone()))
        .transpose()
        .map_err(|e| AdapterError::upstream(format!("linear AbLabels: unexpected shape: {e}")))?
        .unwrap_or_default();
    let mut matches: Vec<&RawLabel> = nodes
        .iter()
        .filter(|l| l.name.eq_ignore_ascii_case(name))
        .filter(|l| l.team.as_ref().is_none_or(|t| t.id == team.id))
        .collect();
    // Exact spelling first, then team labels before workspace labels.
    matches.sort_by_key(|l| (l.name != name, l.team.is_none()));
    let usable = matches.iter().find(|l| !l.is_group);
    match usable {
        Some(l) => {
            let info = LabelInfo {
                id: l.id.clone(),
                name: l.name.clone(),
            };
            lock(&ctx.labels).insert(key, info.clone());
            Ok(Some(info))
        }
        None if !matches.is_empty() => Err(AdapterError::invalid_input(format!(
            "`{name}` is a label group in Linear; apply one of its labels instead"
        ))),
        None => Ok(None),
    }
}

/// Finds or creates `name` as a team label. A failed create (e.g. a
/// concurrent duplicate) counts as success only if a re-read finds it.
pub fn ensure(
    ctx: &Ctx,
    api: &Api<'_>,
    team: &Team,
    name: &str,
) -> Result<LabelInfo, AdapterError> {
    if let Some(l) = lookup(ctx, api, team, name)? {
        return Ok(l);
    }
    let created = api.q(
        "AbLabelCreate",
        queries::LABEL_CREATE,
        json!({ "input": { "name": name, "teamId": team.id } }),
    );
    match created {
        Ok(r) => {
            let l = r
                .data
                .get("issueLabelCreate")
                .and_then(|p| p.get("issueLabel"))
                .and_then(|l| {
                    Some(LabelInfo {
                        id: l.get("id")?.as_str()?.to_string(),
                        name: l.get("name")?.as_str()?.to_string(),
                    })
                })
                .ok_or_else(|| {
                    AdapterError::upstream(format!(
                        "linear AbLabelCreate: `{name}` was not created"
                    ))
                })?;
            lock(&ctx.labels).insert(name.to_lowercase(), l.clone());
            Ok(l)
        }
        Err(e) if e.code == ab_ticket_protocol::ERR_INVALID_INPUT => {
            lookup(ctx, api, team, name)?.ok_or(e)
        }
        Err(e) => Err(e),
    }
}

fn misspelled(found: &str) -> AdapterError {
    AdapterError::invalid_input(format!(
        "the team's `{found}` label is spelled differently from `{NODE_LABEL}`; rename it to exactly `{NODE_LABEL}` in Linear (integration nodes are matched by exact spelling)"
    ))
}

/// The `node` label: exact, missing, or refused (`-32002`) when the team's
/// label is spelled differently (Linear label names are case-insensitive
/// unique, so a `Node` label would absorb writes of `node`).
pub fn node_label(ctx: &Ctx, api: &Api<'_>, team: &Team) -> Result<NodeLabel, AdapterError> {
    match lookup(ctx, api, team, NODE_LABEL)? {
        Some(l) if l.name == NODE_LABEL => Ok(NodeLabel::Exact(l)),
        Some(l) => Err(misspelled(&l.name)),
        None => Ok(NodeLabel::Missing),
    }
}

/// The exact `node` label, created when missing (write phase).
pub fn ensure_node(ctx: &Ctx, api: &Api<'_>, team: &Team) -> Result<LabelInfo, AdapterError> {
    let l = ensure(ctx, api, team, NODE_LABEL)?;
    if l.name != NODE_LABEL {
        return Err(misspelled(&l.name));
    }
    Ok(l)
}
