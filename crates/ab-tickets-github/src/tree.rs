//! The integration tree's pure model (tickets.md §5.4): `kind = "node"` is
//! the exact, case-sensitive `node` label; `parent_id` is GitHub's native
//! sub-issue parent when that parent is a same-repository node.

use crate::error::AdapterError;
use crate::mapping::Issue;

pub const NODE_LABEL: &str = "node";
pub const NODE_LABEL_DESCRIPTION: &str = "Autobuild integration node";
pub const NODE_LABEL_COLOR: &str = "0e8a16";
/// The ancestor walk's hop bound (GitHub itself caps nesting at 8 levels).
pub const MAX_ANCESTOR_HOPS: usize = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Work,
    Node,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Work => "work",
            Self::Node => "node",
        }
    }

    pub fn parse_param(raw: &str) -> Result<Self, AdapterError> {
        match raw {
            "work" => Ok(Self::Work),
            "node" => Ok(Self::Node),
            other => Err(AdapterError::invalid_input(format!(
                "unknown ticket kind `{other}` (expected work or node)"
            ))),
        }
    }
}

/// Whether `name` is exactly the managed `node` label.
pub fn is_node_label(name: &str) -> bool {
    name == NODE_LABEL
}

/// Whether the issue carries the exact `node` label.
pub fn is_node(issue: &Issue) -> bool {
    issue.labels.iter().any(|l| is_node_label(&l.name))
}

pub fn kind_of(issue: &Issue) -> Kind {
    if is_node(issue) {
        Kind::Node
    } else {
        Kind::Work
    }
}

/// Refuses raw labels naming `node` in any case (`-32002`): GitHub label
/// names are case-insensitive, so writing `NODE` would attach the managed
/// label. When the same request sets `kind: node` the entry is redundant and
/// dropped instead.
pub fn refuse_node_label(
    labels: &[String],
    kind: Option<Kind>,
) -> Result<Vec<String>, AdapterError> {
    let hits: Vec<&String> = labels
        .iter()
        .filter(|l| l.eq_ignore_ascii_case(NODE_LABEL))
        .collect();
    if hits.is_empty() {
        return Ok(labels.to_vec());
    }
    if kind == Some(Kind::Node) {
        return Ok(labels
            .iter()
            .filter(|l| !l.eq_ignore_ascii_case(NODE_LABEL))
            .cloned()
            .collect());
    }
    Err(AdapterError::invalid_input(format!(
        "label `{}` is managed by Autobuild; set --kind node (or work) instead",
        hits[0]
    )))
}

/// The demotion refusal message, listing at most three child refs.
pub fn demotion_message(n: u64, total: u64, children: &[String]) -> String {
    let mut shown: Vec<String> = children.iter().take(3).cloned().collect();
    if children.len() > 3 {
        shown.push("…".into());
    }
    let list = if shown.is_empty() {
        String::new()
    } else {
        format!(" ({})", shown.join(", "))
    };
    format!(
        "cannot change node #{n} to work: it still has {total} sub-issue(s){list}; remove them first"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mapping::Label;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    fn with_labels(labels: &[&str]) -> Issue {
        Issue {
            number: 1,
            state: "open".into(),
            labels: labels
                .iter()
                .map(|n| Label {
                    name: n.to_string(),
                })
                .collect(),
            ..Issue::default()
        }
    }

    #[test]
    fn node_is_exact() {
        assert!(is_node(&with_labels(&["bug", "node"])));
        assert!(!is_node(&with_labels(&["Node"])));
        assert!(!is_node(&with_labels(&["NODE", "nodes"])));
        assert_eq!(kind_of(&with_labels(&["node"])), Kind::Node);
        assert_eq!(kind_of(&with_labels(&[])), Kind::Work);
    }

    #[test]
    fn kind_parse() {
        assert_eq!(Kind::parse_param("node").unwrap(), Kind::Node);
        assert_eq!(Kind::parse_param("work").unwrap(), Kind::Work);
        assert!(Kind::parse_param("epic").is_err());
        assert!(Kind::parse_param("Node").is_err());
    }

    #[test]
    fn raw_node_labels() {
        assert_eq!(refuse_node_label(&s(&["bug"]), None).unwrap(), s(&["bug"]));
        for bad in ["node", "NODE", "Node"] {
            let e = refuse_node_label(&s(&["bug", bad]), None).unwrap_err();
            assert_eq!(e.code, ab_ticket_protocol::ERR_INVALID_INPUT);
            assert!(e.message.contains(bad), "{}", e.message);
            assert!(refuse_node_label(&s(&[bad]), Some(Kind::Work)).is_err());
            assert_eq!(
                refuse_node_label(&s(&["bug", bad]), Some(Kind::Node)).unwrap(),
                s(&["bug"])
            );
        }
    }

    #[test]
    fn demotion_lists_three() {
        let m = demotion_message(1, 2, &s(&["#4", "other/repo#9"]));
        assert_eq!(
            m,
            "cannot change node #1 to work: it still has 2 sub-issue(s) (#4, other/repo#9); remove them first"
        );
        let m = demotion_message(1, 5, &s(&["#2", "#3", "#4", "#5", "#6"]));
        assert!(m.contains("(#2, #3, #4, …)"), "{m}");
        let m = demotion_message(1, 2, &[]);
        assert!(m.contains("2 sub-issue(s); remove"), "{m}");
    }
}
