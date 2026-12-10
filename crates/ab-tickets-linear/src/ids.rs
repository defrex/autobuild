//! Ticket IDs: Linear identifiers `TEAM-n`, the key uppercased.
//!
//! `eng-42`, `ENG-42`, `42`, `042` and `ENG-042` all normalize to `ENG-42`
//! (bare numbers take the configured team). Another team's identifier
//! (`OPS-7`) parses as [`IssueRef::Foreign`]: valid only as a relation
//! reference.

use std::cmp::Ordering;

use crate::error::AdapterError;

/// A parsed ticket reference.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IssueRef {
    /// An issue of the configured team, by number.
    Local(u64),
    /// Another team's issue.
    Foreign { key: String, number: u64 },
}

impl IssueRef {
    /// The canonical identifier (`team_key` for local references).
    pub fn identifier(&self, team_key: &str) -> String {
        match self {
            Self::Local(n) => fmt_id(team_key, *n),
            Self::Foreign { key, number } => fmt_id(key, *number),
        }
    }
}

/// `KEY-n`.
pub fn fmt_id(key: &str, n: u64) -> String {
    format!("{}-{n}", key.to_ascii_uppercase())
}

fn number(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let trimmed = s.trim_start_matches('0');
    if trimmed.is_empty() || trimmed.len() > 18 {
        return None;
    }
    trimmed.parse().ok().filter(|n| *n > 0)
}

/// Splits a Linear identifier (`ENG-42`) into its uppercased key and number.
pub fn split_identifier(s: &str) -> Option<(String, u64)> {
    let (key, n) = s.trim().rsplit_once('-')?;
    if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    Some((key.to_ascii_uppercase(), number(n)?))
}

/// Parses user input against the configured `team_key` (uppercase).
pub fn parse_ref(input: &str, team_key: &str) -> Result<IssueRef, AdapterError> {
    let s = input.trim();
    let bad = || {
        AdapterError::invalid_input(format!(
            "invalid Linear issue id {:?}: expected `{team_key}-<number>` or a bare number",
            ab_ticket_protocol::sanitize_display(input)
        ))
    };
    if let Some(n) = number(s) {
        return Ok(IssueRef::Local(n));
    }
    if s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    let (key, n) = split_identifier(s).ok_or_else(bad)?;
    if key.eq_ignore_ascii_case(team_key) {
        Ok(IssueRef::Local(n))
    } else {
        Ok(IssueRef::Foreign { key, number: n })
    }
}

/// Canonical relation order: `team_key` issues by number, then others by
/// `(key, number)`. Unparseable identifiers sort last, by text.
pub fn cmp_ids(team_key: &str, a: &str, b: &str) -> Ordering {
    let rank = |s: &str| match split_identifier(s) {
        Some((k, n)) if k.eq_ignore_ascii_case(team_key) => (0u8, String::new(), n, String::new()),
        Some((k, n)) => (1, k, n, String::new()),
        None => (2, String::new(), 0, s.to_string()),
    };
    rank(a).cmp(&rank(b))
}

#[cfg(test)]
mod tests {
    use ab_ticket_protocol::ERR_INVALID_INPUT;

    use super::*;

    #[test]
    fn normalizes_local_forms() {
        for input in ["eng-42", "ENG-42", "42", "042", "ENG-042", " Eng-42 "] {
            assert_eq!(
                parse_ref(input, "ENG").unwrap(),
                IssueRef::Local(42),
                "{input}"
            );
        }
        assert_eq!(parse_ref("42", "ENG").unwrap().identifier("ENG"), "ENG-42");
    }

    #[test]
    fn foreign_and_invalid() {
        assert_eq!(
            parse_ref("ops-7", "ENG").unwrap(),
            IssueRef::Foreign {
                key: "OPS".into(),
                number: 7
            }
        );
        for bad in [
            "0", "ENG-0", "ENG-", "-1", "", "garbage", "ENG-4x", "E N-1", "#5",
        ] {
            let e = parse_ref(bad, "ENG").unwrap_err();
            assert_eq!(e.code, ERR_INVALID_INPUT, "{bad}");
        }
    }

    #[test]
    fn relation_order() {
        let mut v = vec!["OPS-2", "ENG-10", "ABC-9", "ENG-2", "OPS-1"];
        v.sort_by(|a, b| cmp_ids("ENG", a, b));
        assert_eq!(v, vec!["ENG-2", "ENG-10", "ABC-9", "OPS-1", "OPS-2"]);
    }
}
