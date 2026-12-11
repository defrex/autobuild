//! Canonical ticket statuses.

use crate::error::AdapterError;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Status {
    Triage,
    Icebox,
    Ready,
    InProgress,
    Done,
    Closed,
}

impl Status {
    pub const ALL: [Status; 6] = [
        Status::Triage,
        Status::Icebox,
        Status::Ready,
        Status::InProgress,
        Status::Done,
        Status::Closed,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Triage => "triage",
            Self::Icebox => "icebox",
            Self::Ready => "ready",
            Self::InProgress => "in_progress",
            Self::Done => "done",
            Self::Closed => "closed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|st| st.as_str() == s)
    }

    /// Parses a request parameter (`-32002` when unknown).
    pub fn parse_param(s: &str) -> Result<Self, AdapterError> {
        Self::parse(s).ok_or_else(|| {
            AdapterError::invalid_input(format!(
                "unknown status {:?} (expected triage, icebox, ready, in_progress, done or closed)",
                ab_ticket_protocol::sanitize_display(s)
            ))
        })
    }

    pub fn is_closed(self) -> bool {
        matches!(self, Self::Done | Self::Closed)
    }

    /// The Linear state type this status maps to by default.
    pub fn default_type(self) -> &'static str {
        match self {
            Self::Triage => "triage",
            Self::Icebox => "backlog",
            Self::Ready => "unstarted",
            Self::InProgress => "started",
            Self::Done => "completed",
            Self::Closed => "canceled",
        }
    }
}
