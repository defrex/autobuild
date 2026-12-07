//! External agent actor identity (ADR 018).
//!
//! AI coding agents running outside an Autobuild-managed turn post on the Board as
//! `external:<name>` (or bare `external`) rather than impersonating the human `user`. These helpers
//! are the single source of truth for classifying, validating and displaying those authors.

use anyhow::{Result, bail};

/// The bare (unnamed) external agent actor; named agents use `external:<name>`.
pub const EXTERNAL_AGENT_ACTOR: &str = "external";

/// Suffix appended after an external agent author in CLI text output.
pub const EXTERNAL_AGENT_MARKER: &str = " [external agent]";

/// Maximum length, in bytes (all ASCII), of an external agent `<name>`.
pub const EXTERNAL_AGENT_NAME_MAX_LEN: usize = 48;

/// True for `external` and `external:<non-empty>`. Classification is lenient about the suffix's
/// characters (raw DB rows and verbatim `AB_ACTOR` values are not validated); only `--as` input is
/// validated strictly via [`validate_external_agent_name`].
pub fn is_external_agent_actor(actor: &str) -> bool {
    actor == EXTERNAL_AGENT_ACTOR || external_agent_name(actor).is_some()
}

/// The `<name>` of an `external:<name>` actor, or `None` for bare `external` and non-external actors.
pub fn external_agent_name(actor: &str) -> Option<&str> {
    actor
        .strip_prefix("external:")
        .filter(|name| !name.is_empty())
}

/// Validates an external agent name against ADR 018's grammar `[a-zA-Z0-9][a-zA-Z0-9._-]{0,47}`
/// and returns it lowercased.
///
/// The ORIGINAL input is validated byte-for-byte before any case folding, and folding uses only
/// [`str::to_ascii_lowercase`]. Unicode lowercasing (`str::to_lowercase`) must never be used here:
/// it maps non-ASCII characters such as U+212A KELVIN SIGN onto ASCII (`k`), which would let
/// out-of-grammar input slip through.
pub fn validate_external_agent_name(raw: &str) -> Result<String> {
    let bytes = raw.as_bytes();
    let valid = !bytes.is_empty()
        && bytes.len() <= EXTERNAL_AGENT_NAME_MAX_LEN
        && raw.is_ascii()
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !valid {
        bail!(
            "invalid external agent name `{}` (expected ASCII [a-zA-Z0-9][a-zA-Z0-9._-]{{0,47}})",
            raw.escape_debug()
        );
    }
    Ok(raw.to_ascii_lowercase())
}

/// [`EXTERNAL_AGENT_MARKER`] for external agent authors, otherwise `""`.
pub fn external_agent_suffix(author: &str) -> &'static str {
    if is_external_agent_actor(author) {
        EXTERNAL_AGENT_MARKER
    } else {
        ""
    }
}

/// Author as shown in CLI text output: `external:x [external agent]`, or the bare author.
pub fn format_author_plain(author: &str) -> String {
    format!("{author}{}", external_agent_suffix(author))
}

/// Author as shown in agent prompts: `` `external:x` [external agent] ``, or `` `author` ``.
pub fn format_author_code(author: &str) -> String {
    format!("`{author}`{}", external_agent_suffix(author))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_external_agent_actors() {
        assert!(is_external_agent_actor("external"));
        assert!(is_external_agent_actor("external:x"));
        assert!(is_external_agent_actor("external:antigravity"));
        assert!(!is_external_agent_actor("external:"));
        assert!(!is_external_agent_actor("externalx"));
        assert!(!is_external_agent_actor("lead:external"));
        assert!(!is_external_agent_actor("user"));
        assert!(!is_external_agent_actor("director"));
        assert!(!is_external_agent_actor(""));
    }

    #[test]
    fn extracts_external_agent_name() {
        assert_eq!(external_agent_name("external:claude"), Some("claude"));
        assert_eq!(external_agent_name("external"), None);
        assert_eq!(external_agent_name("external:"), None);
        assert_eq!(external_agent_name("user"), None);
        assert_eq!(external_agent_name("lead:external"), None);
    }

    #[test]
    fn validates_name_lengths() {
        assert_eq!(validate_external_agent_name("a").unwrap(), "a");
        let max = "a".repeat(48);
        assert_eq!(validate_external_agent_name(&max).unwrap(), max);
        assert!(validate_external_agent_name(&"a".repeat(49)).is_err());
        assert!(validate_external_agent_name("").is_err());
    }

    #[test]
    fn validates_name_characters() {
        assert_eq!(
            validate_external_agent_name("research-bot_2.0").unwrap(),
            "research-bot_2.0"
        );
        assert_eq!(validate_external_agent_name("Claude").unwrap(), "claude");
        assert_eq!(validate_external_agent_name("K").unwrap(), "k");
        assert_eq!(validate_external_agent_name("9lives").unwrap(), "9lives");
        for bad in [
            ".x", "_x", "-x", "a b", "a\tb", "a:b", "a\x1bb", "a`b", "a*b", "a[b", "é", "a\nb",
        ] {
            assert!(
                validate_external_agent_name(bad).is_err(),
                "{bad:?} should be rejected"
            );
        }
    }

    #[test]
    fn rejects_non_ascii_before_folding() {
        // U+212A KELVIN SIGN lowercases (Unicode) to ASCII `k`; it must still be rejected.
        assert!(validate_external_agent_name("\u{212A}").is_err());
        assert!(validate_external_agent_name("\u{212A}laude").is_err());
        assert!(validate_external_agent_name("u\u{017F}er").is_err());
        assert!(validate_external_agent_name("é").is_err());
    }

    #[test]
    fn formats_authors() {
        assert_eq!(
            format_author_plain("external:antigravity"),
            "external:antigravity [external agent]"
        );
        assert_eq!(format_author_plain("external"), "external [external agent]");
        assert_eq!(format_author_plain("user"), "user");
        assert_eq!(format_author_plain("external:"), "external:");
        assert_eq!(
            format_author_code("external:antigravity"),
            "`external:antigravity` [external agent]"
        );
        assert_eq!(
            format_author_code("external"),
            "`external` [external agent]"
        );
        assert_eq!(format_author_code("director"), "`director`");
    }
}
