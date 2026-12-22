//! Briefing marker lines shared by the TUI renderer and command-hook classification
//! (`briefing.needs_input`). A briefing has up to three sections: `NEEDS YOUR INPUT`,
//! `FYI`, and the rolling 24-hour `RECENTLY SHIPPED` changelog.

/// The section a briefing marker line starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BriefingMarker {
    /// `NEEDS YOUR INPUT…` / `NEEDS INPUT…`.
    NeedsInput,
    /// `FYI`, `FYI:…`, `FYI …`.
    Fyi,
    /// `RECENTLY SHIPPED` / `RECENT CHANGES` (exact, or followed by `:`, space, or `(`), and
    /// `SHIPPED`, `SHIPPED:…`, `SHIPPED (…`. Bare `SHIPPED <words>` is prose, not a marker.
    Shipped,
}

/// The marker a briefing line is, if any (ASCII case-insensitive, surrounding whitespace
/// ignored).
pub fn briefing_marker(line: &str) -> Option<BriefingMarker> {
    let upper = line.trim().to_ascii_uppercase();
    if upper.starts_with("NEEDS YOUR INPUT") || upper.starts_with("NEEDS INPUT") {
        Some(BriefingMarker::NeedsInput)
    } else if upper == "FYI" || upper.starts_with("FYI:") || upper.starts_with("FYI ") {
        Some(BriefingMarker::Fyi)
    } else if is_shipped_heading(&upper) {
        Some(BriefingMarker::Shipped)
    } else {
        None
    }
}

/// Whether `upper` is `word` alone or followed by `:`, a space, or `(`.
fn heading_with_suffix(upper: &str, word: &str) -> bool {
    upper
        .strip_prefix(word)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with([':', ' ', '(']))
}

fn is_shipped_heading(upper: &str) -> bool {
    heading_with_suffix(upper, "RECENTLY SHIPPED")
        || heading_with_suffix(upper, "RECENT CHANGES")
        || upper == "SHIPPED"
        || upper.starts_with("SHIPPED:")
        || upper.starts_with("SHIPPED (")
}

/// Whether any line of `text` is a `NEEDS YOUR INPUT` / `NEEDS INPUT` marker.
pub fn briefing_needs_input(text: &str) -> bool {
    text.lines()
        .any(|line| briefing_marker(line) == Some(BriefingMarker::NeedsInput))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markers_are_case_and_whitespace_insensitive() {
        assert_eq!(
            briefing_marker("  needs your input: x "),
            Some(BriefingMarker::NeedsInput)
        );
        assert_eq!(
            briefing_marker("NEEDS INPUT"),
            Some(BriefingMarker::NeedsInput)
        );
        assert_eq!(briefing_marker("fyi"), Some(BriefingMarker::Fyi));
        assert_eq!(briefing_marker("FYI: a"), Some(BriefingMarker::Fyi));
        assert_eq!(briefing_marker("FYIs"), None);
        assert_eq!(briefing_marker("we NEEDS INPUT"), None);
        assert!(briefing_needs_input("Status\n\n\tNeeds Your Input\n1. x"));
        assert!(!briefing_needs_input("FYI\n- all good"));
    }

    #[test]
    fn shipped_markers_match_headings_not_prose() {
        for heading in [
            "RECENTLY SHIPPED",
            "  recently shipped  ",
            "Recently Shipped: last 24h",
            "RECENTLY SHIPPED (24h)",
            "RECENTLY SHIPPED(24h)",
            "RECENTLY SHIPPED\r\n",
            "RECENT CHANGES",
            "recent changes: x",
            "RECENT CHANGES (24h)",
            "RECENT CHANGES(x)",
            "SHIPPED",
            "shipped",
            "SHIPPED: x",
            "Shipped (24h)",
        ] {
            assert_eq!(
                briefing_marker(heading),
                Some(BriefingMarker::Shipped),
                "{heading:?}"
            );
        }
        for prose in [
            "Shipped the fix",
            "SHIPPED today",
            "SHIPPEDX",
            "SHIPPED(x)",
            "RECENTLY SHIPPEDX",
            "RECENT CHANGESET",
            "we RECENTLY SHIPPED",
            "- SHIPPED",
        ] {
            assert_eq!(briefing_marker(prose), None, "{prose:?}");
        }
        assert!(!briefing_needs_input("RECENTLY SHIPPED\n- x"));
        assert!(briefing_needs_input(
            "NEEDS INPUT\n1. q\n\nRECENTLY SHIPPED\n- x"
        ));
    }
}
