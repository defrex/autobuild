//! Restart handoff after a global npm, Homebrew or standalone upgrade ([ADR 030] §1, ADR 021 §4).
//!
//! Under a live `ab up` supervisor, `ab upgrade` requests a `when_idle` restart only when the
//! caller may restart and no turn on another build is running; otherwise it reports `ready`, and
//! the supervisor's version probe surfaces `↻ Restart` on its own. Errors here never fail the
//! upgrade that already happened.
//!
//! [ADR 030]: ../../docs/decisions/030-tiered-deterministic-upgrades.md

use std::path::Path;

use anyhow::Result;
use serde::Serialize;

use crate::board::{Board, TurnRun};
use crate::service::Service;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RestartStatus {
    /// `--no-restart`.
    Skipped,
    /// No live `ab up` supervisor for this repository.
    NotSupervised,
    /// The new binary is in place; restart from Mission Control or `ab restart`.
    Ready,
    /// A `when_idle` restart was requested.
    Requested,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RestartHandoff {
    pub status: RestartStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

impl RestartHandoff {
    fn new(status: RestartStatus) -> Self {
        Self {
            status,
            note: None,
            warning: None,
        }
    }

    fn ready_with_warning(warning: String) -> Self {
        Self {
            status: RestartStatus::Ready,
            note: None,
            warning: Some(warning),
        }
    }
}

/// The caller's `Build.id` (`bld_…`) from `AB_BUILD` (a build **slug**). An unknown slug is
/// `None`: nothing is excluded, which is conservative.
pub fn caller_build_id(board: &Board, ab_build: Option<&str>) -> Result<Option<String>> {
    let Some(slug) = ab_build.filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    Ok(board.get_build_by_slug(slug)?.map(|b| b.id))
}

/// Running turns other than the caller's own turn and any turn on the caller's own build.
pub fn other_running_turns(
    turns: &[TurnRun],
    caller_turn: Option<&str>,
    caller_build_id: Option<&str>,
) -> usize {
    turns
        .iter()
        .filter(|t| {
            let own_turn = caller_turn == Some(t.id.as_str());
            let own_build = caller_build_id.is_some() && t.build_id.as_deref() == caller_build_id;
            !own_turn && !own_build
        })
        .count()
}

/// Mirrors `Service::require_capability("restart", …, false)`.
pub fn may_restart(svc: &Service) -> bool {
    (svc.actor == "director" && svc.config.roster.is_none())
        || svc.actor == "user"
        || svc.has_capability("restart")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Skipped,
    NotSupervised,
    Ready(String),
    Request,
}

pub fn decide(
    no_restart: bool,
    supervised: bool,
    others: usize,
    may_restart: bool,
    actor: &str,
) -> Decision {
    if no_restart {
        return Decision::Skipped;
    }
    if !supervised {
        return Decision::NotSupervised;
    }
    if !may_restart {
        return Decision::Ready(format!(
            "actor `{actor}` lacks the `restart` capability; restart from Mission Control or `ab restart`"
        ));
    }
    if others > 0 {
        return Decision::Ready(format!(
            "{others} running turn(s) on other builds; restart from Mission Control or `ab restart` when they finish"
        ));
    }
    Decision::Request
}

/// Whether a live `ab up` supervisor owns `main_root`'s Board (never creates a Board).
fn supervised(main_root: &Path) -> Result<bool> {
    let db = crate::config::board_db_path(main_root);
    if !db.is_file() {
        return Ok(false);
    }
    Ok(crate::board::read_supervisor_lease(&db)?
        .as_ref()
        .is_some_and(crate::supervisor::lifecycle::supervisor_lease_live))
}

/// Runs the handoff for an upgrade to `version`.
pub fn handoff(
    main_root: Option<&Path>,
    no_restart: bool,
    version: &str,
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> RestartHandoff {
    if no_restart {
        return RestartHandoff::new(RestartStatus::Skipped);
    }
    let Some(root) = main_root else {
        return RestartHandoff::new(RestartStatus::NotSupervised);
    };
    match supervised(root) {
        Ok(true) => {}
        Ok(false) => return RestartHandoff::new(RestartStatus::NotSupervised),
        Err(e) => {
            return RestartHandoff {
                status: RestartStatus::NotSupervised,
                note: None,
                warning: Some(format!("could not read the supervisor lease: {e:#}")),
            };
        }
    }
    let svc = match Service::from_env(root) {
        Ok(svc) => svc,
        Err(e) => {
            return RestartHandoff::ready_with_warning(format!(
                "could not load this repository's Autobuild setup to request a restart: {e:#}"
            ));
        }
    };
    let get = |k: &str| env(k).and_then(|v| v.into_string().ok());
    let counted = svc.open_board().and_then(|board| {
        let build_id = caller_build_id(&board, get("AB_BUILD").as_deref())?;
        let turns = board.list_running_turns()?;
        Ok(other_running_turns(
            &turns,
            get("AB_TURN_ID").as_deref().filter(|s| !s.is_empty()),
            build_id.as_deref(),
        ))
    });
    let others = match counted {
        Ok(n) => n,
        Err(e) => {
            return RestartHandoff::ready_with_warning(format!(
                "could not read running turns: {e:#}"
            ));
        }
    };
    match decide(false, true, others, may_restart(&svc), &svc.actor) {
        Decision::Skipped => RestartHandoff::new(RestartStatus::Skipped),
        Decision::NotSupervised => RestartHandoff::new(RestartStatus::NotSupervised),
        Decision::Ready(note) => RestartHandoff {
            status: RestartStatus::Ready,
            note: Some(note),
            warning: None,
        },
        Decision::Request => {
            match svc.restart(false, false, Some(&format!("ab upgrade to {version}"))) {
                Ok(_) => RestartHandoff::new(RestartStatus::Requested),
                Err(e) => {
                    RestartHandoff::ready_with_warning(format!("restart request failed: {e:#}"))
                }
            }
        }
    }
}
