//! The Linear issue shape every issue-returning query selects
//! (`IssueFields`, see [`crate::queries`]), decoded leniently.

use serde::Deserialize;
use serde_json::Value;

use crate::error::AdapterError;
use crate::ids::split_identifier;

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PageInfo {
    #[serde(default)]
    pub has_next_page: bool,
    #[serde(default)]
    pub end_cursor: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Conn<T> {
    #[serde(default = "Vec::new")]
    pub nodes: Vec<T>,
    #[serde(default)]
    pub page_info: Option<PageInfo>,
}

impl<T> Default for Conn<T> {
    fn default() -> Self {
        Self {
            nodes: Vec::new(),
            page_info: None,
        }
    }
}

impl<T> Conn<T> {
    /// Whether more nodes exist beyond this page.
    pub fn truncated(&self) -> bool {
        self.page_info.as_ref().is_some_and(|p| p.has_next_page)
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct TeamRef {
    #[serde(default)]
    pub id: String,
    pub key: String,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct StateRef {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UserRef {
    #[serde(default)]
    pub id: String,
    pub display_name: String,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct LabelRef {
    #[serde(default)]
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct NameOnly {
    pub name: String,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct ParentRef {
    pub id: String,
    pub identifier: String,
    pub team: TeamRef,
    /// Only the exact `node` label (filtered server-side, re-checked here).
    #[serde(default)]
    pub labels: Conn<NameOnly>,
}

impl ParentRef {
    pub fn is_node(&self) -> bool {
        self.labels
            .nodes
            .iter()
            .any(|l| l.name == crate::NODE_LABEL)
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct RelIssue {
    pub id: String,
    pub identifier: String,
    pub team: TeamRef,
    pub state: StateRef,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct Relation {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    /// Nullable in practice (hidden or deleted issue).
    #[serde(default)]
    pub issue: Option<RelIssue>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Issue {
    pub id: String,
    pub identifier: String,
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub priority: f64,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub archived_at: Option<String>,
    #[serde(default)]
    pub trashed: Option<bool>,
    pub team: TeamRef,
    pub state: StateRef,
    #[serde(default)]
    pub assignee: Option<UserRef>,
    #[serde(default)]
    pub labels: Conn<LabelRef>,
    #[serde(default)]
    pub parent: Option<ParentRef>,
    #[serde(default)]
    pub inverse_relations: Conn<Relation>,
}

/// Linear state types that end an issue.
pub fn is_terminal_type(kind: &str) -> bool {
    matches!(kind, "completed" | "canceled")
}

impl Issue {
    pub fn number(&self) -> u64 {
        split_identifier(&self.identifier).map_or(0, |(_, n)| n)
    }

    /// The identifier with its key uppercased.
    pub fn canonical_id(&self) -> String {
        split_identifier(&self.identifier)
            .map(|(k, n)| crate::ids::fmt_id(&k, n))
            .unwrap_or_else(|| self.identifier.clone())
    }

    pub fn is_trashed(&self) -> bool {
        self.trashed == Some(true)
    }

    pub fn is_archived(&self) -> bool {
        self.archived_at.is_some()
    }

    pub fn is_terminal(&self) -> bool {
        is_terminal_type(&self.state.kind)
    }

    pub fn label_names(&self) -> Vec<&str> {
        self.labels.nodes.iter().map(|l| l.name.as_str()).collect()
    }

    /// Whether the issue carries `name` (case-insensitive).
    pub fn has_label_ci(&self, name: &str) -> bool {
        self.labels
            .nodes
            .iter()
            .any(|l| l.name.eq_ignore_ascii_case(name))
    }

    /// Whether the issue carries the exact `node` label.
    pub fn is_node(&self) -> bool {
        self.labels
            .nodes
            .iter()
            .any(|l| l.name == crate::NODE_LABEL)
    }

    /// `blocks` relations whose blocker is visible.
    pub fn blockers(&self) -> impl Iterator<Item = (&Relation, &RelIssue)> {
        self.inverse_relations
            .nodes
            .iter()
            .filter(|r| r.kind == "blocks")
            .filter_map(|r| r.issue.as_ref().map(|i| (r, i)))
    }
}

/// Decodes `data.<field>` into `T`; a missing or `null` field is `Ok(None)`.
pub fn decode_field<T: serde::de::DeserializeOwned>(
    data: &Value,
    field: &str,
    op: &str,
) -> Result<Option<T>, AdapterError> {
    match data.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => serde_json::from_value(v.clone()).map(Some).map_err(|e| {
            AdapterError::upstream(format!("linear {op}: unexpected `{field}` shape: {e}"))
        }),
    }
}

/// Decodes a connection page `data.<field>`: its nodes and next cursor.
pub fn decode_page<T: serde::de::DeserializeOwned>(
    data: &Value,
    field: &str,
    op: &str,
) -> Result<(Vec<T>, Option<String>), AdapterError> {
    let conn: Conn<T> = decode_field(data, field, op)?
        .ok_or_else(|| AdapterError::upstream(format!("linear {op}: response has no `{field}`")))?;
    let next = match conn.page_info {
        Some(PageInfo {
            has_next_page: true,
            end_cursor: Some(c),
        }) if !c.is_empty() => Some(c),
        Some(PageInfo {
            has_next_page: true,
            ..
        }) => {
            return Err(AdapterError::upstream(format!(
                "linear {op}: `{field}` has more pages but no cursor"
            )));
        }
        _ => None,
    };
    Ok((conn.nodes, next))
}
