//! `ticket.add_blocker` / `ticket.remove_blocker` over GitHub's native issue
//! dependencies (tickets.md §5.4).
//!
//! Validation (GETs only) refuses before any write: the target's state is
//! resolved without healing, every dependency edge's repository is decoded
//! (an unidentified edge fails closed), and the default heal plan for a
//! stale reopened label is computed. The write phase then heals (if needed),
//! adds or removes the edge, re-reads the target and hydrates it.

use ab_ticket_protocol::{TicketBlockerParams, TicketBlockerResult};

use crate::error::AdapterError;
use crate::github::{GitHubRepo, is_http};
use crate::ids::{fmt_id, parse_id};
use crate::mapping::{
    Classified, Issue, Projection, WriteParams, WritePlan, classify, plan_write, to_wire,
};
use crate::ops::Ctx;
use crate::refs::{IssueRef, parse_ref, require_local};
use crate::relations::{Edge, RelCache};
use crate::writes::has_edge;

enum Action {
    Add(Box<Issue>),
    Remove { blocker: String, db_id: u64 },
}

struct BlockerPlan {
    issue: Issue,
    heal: WritePlan,
    edges: Vec<Edge>,
    action: Option<Action>,
}

impl Ctx {
    /// The target issue (missing/PR/out of scope → `-32001`), its
    /// non-mutating state resolution (conflict/undecidable → `-32002`) and
    /// the heal plan. The blocker itself may be outside the scope: it is only
    /// linked, never written.
    fn blocker_target(
        &self,
        gh: &GitHubRepo<'_>,
        n: u64,
    ) -> Result<(Issue, WritePlan), AdapterError> {
        let issue = gh
            .get_issue(n)?
            .ok_or_else(|| AdapterError::not_found(format!("ticket {} not found", fmt_id(n))))?;
        self.require_in_scope(&issue)?;
        let resolved = self.resolve_for_update(gh, &issue, None)?;
        let heal = plan_write(
            &issue,
            &self.cfg.state_labels,
            &resolved,
            &WriteParams::default(),
            self.scope(),
        )?;
        Ok((issue, heal))
    }

    pub fn add_blocker(&self, p: TicketBlockerParams) -> Result<TicketBlockerResult, AdapterError> {
        let gh = self.gate()?;
        let n = parse_id(&p.id)?;
        let b = require_local(&parse_ref(&p.blocker_id, gh.slug)?, gh.slug, "blockers")?;
        if b == n {
            return Err(AdapterError::invalid_input(format!(
                "{} cannot block itself",
                fmt_id(n)
            )));
        }
        let (issue, heal) = self.blocker_target(&gh, n)?;
        let blocker = match gh.get_issue(b)? {
            Some(i) if !i.is_pr() => i,
            _ => {
                return Err(AdapterError::invalid_input(format!(
                    "unknown blocker {}",
                    fmt_id(b)
                )));
            }
        };
        if blocker.id == 0 {
            return Err(AdapterError::upstream(format!(
                "GitHub returned no database id for blocker {}",
                fmt_id(b)
            )));
        }
        let edges = self.fetch_edges(&gh, n)?;
        let action = (!has_edge(&gh, &edges, &blocker)).then(|| Action::Add(Box::new(blocker)));
        self.execute_blocker(
            &gh,
            BlockerPlan {
                issue,
                heal,
                edges,
                action,
            },
        )
    }

    pub fn remove_blocker(
        &self,
        p: TicketBlockerParams,
    ) -> Result<TicketBlockerResult, AdapterError> {
        let gh = self.gate()?;
        let n = parse_id(&p.id)?;
        let b_ref = parse_ref(&p.blocker_id, gh.slug)?;
        if b_ref.same(&IssueRef::local(gh.slug, n)) {
            return Err(AdapterError::invalid_input(format!(
                "{} cannot block itself",
                fmt_id(n)
            )));
        }
        let (issue, heal) = self.blocker_target(&gh, n)?;
        let edges = self.fetch_edges(&gh, n)?;
        let action = match edges.iter().find(|e| e.r.same(&b_ref)) {
            None => None,
            Some(e) if e.issue.id == 0 => {
                return Err(AdapterError::upstream(format!(
                    "github {}: blocker {} has no database id",
                    fmt_id(n),
                    b_ref.canonical(gh.slug)
                )));
            }
            Some(e) => Some(Action::Remove {
                blocker: e.r.canonical(gh.slug),
                db_id: e.issue.id,
            }),
        };
        self.execute_blocker(
            &gh,
            BlockerPlan {
                issue,
                heal,
                edges,
                action,
            },
        )
    }

    fn execute_blocker(
        &self,
        gh: &GitHubRepo<'_>,
        plan: BlockerPlan,
    ) -> Result<TicketBlockerResult, AdapterError> {
        let BlockerPlan {
            issue,
            heal,
            edges,
            action,
        } = plan;
        let n = issue.number;
        let mut wrote = false;
        let healed = !heal.patches.is_empty();
        for patch in &heal.patches {
            self.run_patch(gh, n, patch, "heal")?;
            wrote = true;
        }
        match &action {
            Some(Action::Add(blocker)) => {
                self.attach_blocker(gh, n, blocker)?;
                wrote = true;
            }
            Some(Action::Remove { db_id, .. }) => {
                match gh.remove_blocked_by_raw(n, *db_id) {
                    Ok(()) => {}
                    Err(e) if is_http(&e, 404) => {}
                    Err(e) => return Err(gh.map(&e)),
                }
                wrote = true;
            }
            None => {}
        }
        let (base, reuse_edges) = if wrote {
            let fresh = gh.get_issue(n)?.ok_or_else(|| {
                AdapterError::not_found(format!("ticket {} not found", fmt_id(n)))
            })?;
            self.guard_scope(&fresh).map_err(|e| {
                let did = match &action {
                    Some(Action::Add(b)) => format!("blocker {} added", fmt_id(b.number)),
                    Some(Action::Remove { blocker, .. }) => format!("blocker {blocker} removed"),
                    None => "stale label healed".to_string(),
                };
                let heal_note = if healed && action.is_some() {
                    " (and stale label healed)"
                } else {
                    ""
                };
                e.context(format!("{}: {did}{heal_note}, but ", fmt_id(n)))
            })?;
            (fresh, None)
        } else {
            (issue, Some(edges))
        };
        let status = match heal.projection {
            Projection::Status(s) => s,
            Projection::ClassifyClosed => match classify(&base, &self.cfg.state_labels) {
                Classified::Closed { state, .. } => state,
                _ => {
                    return Err(AdapterError::upstream(format!(
                        "unexpected state for {}; re-run",
                        fmt_id(n)
                    )));
                }
            },
        };
        let mut cache = RelCache::from([(n, Some(base.clone()))]);
        let rel = self.hydrate(gh, &base, &mut cache, reuse_edges.as_deref())?;
        Ok(TicketBlockerResult {
            ticket: to_wire(&base, status, &rel, self.scope()),
            diagnostics: Vec::new(),
        })
    }
}
