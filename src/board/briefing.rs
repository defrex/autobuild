//! Briefing marker lines shared by the TUI renderer and command-hook classification
//! (`briefing.needs_input`).

/// The section a briefing marker line starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BriefingMarker {
    /// `NEEDS YOUR INPUT…` / `NEEDS INPUT…`.
    NeedsInput,
    /// `FYI`, `FYI:…`, `FYI …`.
    Fyi,
}

/// The marker a briefing line is, if any (ASCII case-insensitive, surrounding whitespace
/// ignored).
pub fn briefing_marker(line: &str) -> Option<BriefingMarker> {
    let upper = line.trim().to_ascii_uppercase();
    if upper.starts_with("NEEDS YOUR INPUT") || upper.starts_with("NEEDS INPUT") {
        Some(BriefingMarker::NeedsInput)
    } else if upper == "FYI" || upper.starts_with("FYI:") || upper.starts_with("FYI ") {
        Some(BriefingMarker::Fyi)
    } else {
        None
    }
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
}
