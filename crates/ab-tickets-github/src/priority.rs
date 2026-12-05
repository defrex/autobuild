//! Ticket priority stored as `priority:<level>` labels (tickets.md §5.4).
//!
//! The whole case-insensitive `priority:` prefix is reserved and hidden from
//! visible labels; only `priority:urgent|high|low` map to levels. `normal`
//! has no label.

use crate::error::AdapterError;

pub const PRIORITY_PREFIX: &str = "priority:";

/// Ordered lowest to highest so `max` picks the winner.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Priority {
    Low,
    Normal,
    High,
    Urgent,
}

impl Priority {
    pub const ALL: [Priority; 4] = [
        Priority::Urgent,
        Priority::High,
        Priority::Normal,
        Priority::Low,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Urgent => "urgent",
            Self::High => "high",
            Self::Normal => "normal",
            Self::Low => "low",
        }
    }

    /// Parses a caller-supplied priority, refusing unknown values (`-32002`).
    pub fn parse_param(raw: &str) -> Result<Self, AdapterError> {
        Self::ALL
            .into_iter()
            .find(|p| p.as_str() == raw)
            .ok_or_else(|| {
                AdapterError::invalid_input(format!(
                    "unknown ticket priority `{raw}` (expected one of urgent, high, normal, low)"
                ))
            })
    }

    /// The label storing this level; `None` for `normal`.
    pub fn label(self) -> Option<&'static str> {
        match self {
            Self::Urgent => Some("priority:urgent"),
            Self::High => Some("priority:high"),
            Self::Low => Some("priority:low"),
            Self::Normal => None,
        }
    }
}

/// Whether `name` carries the reserved, case-insensitive `priority:` prefix.
pub fn is_priority_label(name: &str) -> bool {
    name.as_bytes()
        .get(..PRIORITY_PREFIX.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(PRIORITY_PREFIX.as_bytes()))
}

/// The highest level among the exact `priority:<level>` labels
/// (case-insensitive); `Normal` when none is present.
pub fn priority_of(labels: &[String]) -> Priority {
    labels
        .iter()
        .filter_map(|l| {
            [Priority::Urgent, Priority::High, Priority::Low]
                .into_iter()
                .find(|p| p.label().is_some_and(|pl| pl.eq_ignore_ascii_case(l)))
        })
        .max()
        .unwrap_or(Priority::Normal)
}

/// Refuses raw label writes naming a `priority:*` label (`-32002`).
pub fn refuse_priority_labels(labels: &[String]) -> Result<(), AdapterError> {
    let bad: Vec<String> = labels
        .iter()
        .filter(|l| is_priority_label(l))
        .map(|l| format!("`{l}`"))
        .collect();
    if bad.is_empty() {
        return Ok(());
    }
    Err(AdapterError::invalid_input(format!(
        "labels {} use the reserved `priority:` prefix; set priority with --priority instead",
        bad.join(", ")
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn parse_and_labels() {
        for p in Priority::ALL {
            assert_eq!(Priority::parse_param(p.as_str()).unwrap(), p);
        }
        assert_eq!(Priority::Normal.label(), None);
        assert_eq!(Priority::High.label(), Some("priority:high"));
        for bad in ["", "HIGH", "p1", "critical"] {
            let e = Priority::parse_param(bad).unwrap_err();
            assert_eq!(e.code, ab_ticket_protocol::ERR_INVALID_INPUT, "{bad}");
        }
    }

    #[test]
    fn prefix_is_case_insensitive_and_byte_safe() {
        assert!(is_priority_label("priority:high"));
        assert!(is_priority_label("Priority:P1"));
        assert!(is_priority_label("PRIORITY:"));
        assert!(!is_priority_label("priority"));
        assert!(!is_priority_label("prio:high"));
        assert!(!is_priority_label("💥💥💥"));
        assert!(!is_priority_label("priorité:x"));
    }

    #[test]
    fn highest_known_level_wins() {
        assert_eq!(priority_of(&s(&[])), Priority::Normal);
        assert_eq!(priority_of(&s(&["bug"])), Priority::Normal);
        assert_eq!(priority_of(&s(&["priority:high"])), Priority::High);
        assert_eq!(priority_of(&s(&["Priority:URGENT"])), Priority::Urgent);
        assert_eq!(priority_of(&s(&["priority:low"])), Priority::Low);
        assert_eq!(
            priority_of(&s(&["priority:low", "priority:urgent", "priority:high"])),
            Priority::Urgent
        );
        assert_eq!(priority_of(&s(&["priority:p1"])), Priority::Normal);
        assert_eq!(
            priority_of(&s(&["priority:p1", "priority:low"])),
            Priority::Low
        );
    }

    #[test]
    fn refusal_names_labels() {
        assert!(refuse_priority_labels(&s(&["bug", "priorities"])).is_ok());
        let e = refuse_priority_labels(&s(&["bug", "Priority:High"])).unwrap_err();
        assert_eq!(e.code, ab_ticket_protocol::ERR_INVALID_INPUT);
        assert!(e.message.contains("`Priority:High`"), "{}", e.message);
        assert!(e.message.contains("--priority"));
    }
}
