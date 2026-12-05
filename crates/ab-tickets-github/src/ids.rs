//! Canonical ticket IDs: `#<number>`.

use crate::error::AdapterError;

/// Parses `42`, `#42`, `gh#42` or `GH#42` (after trimming) into an issue
/// number. Anything else, including `owner/repo#42`, is `-32002`.
pub fn parse_id(raw: &str) -> Result<u64, AdapterError> {
    let trimmed = raw.trim();
    let digits = if let Some(rest) = trimmed.strip_prefix('#') {
        rest
    } else if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, "gh#") {
        rest
    } else {
        trimmed
    };
    let invalid = || {
        AdapterError::invalid_input(format!(
            "invalid GitHub ticket id `{trimmed}`: expected `#<number>` (also accepted: `<number>`, `gh#<number>`)"
        ))
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid());
    }
    match digits.parse::<u64>() {
        Ok(n) if n > 0 => Ok(n),
        _ => Err(invalid()),
    }
}

/// Strips an ASCII `prefix` matched case-insensitively. Compares bytes and
/// only slices after a match (which is then on a char boundary), so arbitrary
/// caller-supplied UTF-8 can never panic here.
fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    debug_assert!(prefix.is_ascii());
    let head = s.as_bytes().get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix.as_bytes()) {
        s.get(prefix.len()..)
    } else {
        None
    }
}

/// The canonical ID for issue `n`.
pub fn fmt_id(n: u64) -> String {
    format!("#{n}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_canonical_forms() {
        for (raw, n) in [
            ("42", 42),
            ("#42", 42),
            ("gh#42", 42),
            ("GH#42", 42),
            ("Gh#7", 7),
            ("  #42 \n", 42),
            ("#042", 42),
            ("18446744073709551615", u64::MAX),
        ] {
            assert_eq!(parse_id(raw).unwrap(), n, "{raw}");
        }
    }

    #[test]
    fn rejects_everything_else() {
        for raw in [
            "",
            "#",
            "gh#",
            "#0",
            "0",
            "-1",
            "+1",
            "#+1",
            "#-1",
            "owner/repo#42",
            "o/r#42",
            "##42",
            "#4 2",
            "42a",
            "1.5",
            "T-25",
            "18446744073709551616",
            "gh42",
            // Multibyte input must be rejected, never sliced mid-character.
            "💥",
            "éé",
            "é",
            "ééé",
            "g💥",
            "gh💥",
            "💥42",
            "gh#💥",
            "#💥",
            "#４２",
            "gh#４２",
            "ｇｈ#42",
            "ģh#42",
        ] {
            let err = parse_id(raw).unwrap_err();
            assert_eq!(err.code, ab_ticket_protocol::ERR_INVALID_INPUT, "{raw}");
        }
    }

    #[test]
    fn formats_with_hash() {
        assert_eq!(fmt_id(12), "#12");
    }
}
