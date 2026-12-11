//! `ticket.add_blocker` / `ticket.remove_blocker` over native Linear
//! `blocks` relations (tickets.md §6.5). B blocks X ⇔ X has an
//! `inverseRelations` node of type `blocks` whose `issue` is B. Blockers may
//! be any team's issue, in scope or not: the relation lives on our issue.

use ab_ticket_protocol::{TicketBlockerParams, TicketBlockerResult};
use serde_json::{Value, json};

use crate::client::is_not_found;
use crate::error::AdapterError;
use crate::ids::parse_ref;
use crate::mapping::to_wire;
use crate::model::Issue;
use crate::ops::{Api, Ctx};
use crate::queries;
use crate::team::Team;

fn canonical(identifier: &str) -> String {
    Issue {
        identifier: identifier.to_string(),
        ..Default::default()
    }
    .canonical_id()
}

impl Ctx {
    fn reread(
        &self,
        api: &Api<'_>,
        team: &Team,
        target: &Issue,
        done: &str,
    ) -> Result<TicketBlockerResult, AdapterError> {
        let id = target.canonical_id();
        let fail = |e: AdapterError| e.context(format!("{id}: {done}, but re-reading it failed: "));
        let issue = self
            .read_issue(api, &target.id)
            .map_err(fail)?
            .ok_or_else(|| fail(AdapterError::not_found("it is gone")))?;
        self.verify_response(&issue, None)
            .map_err(|e| e.context(format!("{id}: {done}, but: ")))?;
        Ok(TicketBlockerResult {
            ticket: to_wire(&issue, team, self.scope()),
            diagnostics: Vec::new(),
        })
    }

    pub fn add_blocker(&self, p: TicketBlockerParams) -> Result<TicketBlockerResult, AdapterError> {
        let api = self.gate()?;
        let team = self.team(&api)?;
        let target = self.resolve_target(&api, &team, &p.id)?;
        let bid = parse_ref(&p.blocker_id, &team.key)?.identifier(&team.key);
        if bid == target.canonical_id() {
            return Err(AdapterError::invalid_input(format!(
                "{bid} cannot block itself"
            )));
        }
        if target
            .blockers()
            .any(|(_, b)| canonical(&b.identifier) == bid)
        {
            return Ok(TicketBlockerResult {
                ticket: to_wire(&target, &team, self.scope()),
                diagnostics: Vec::new(),
            });
        }
        let blocker = self.blocker_issue(&api, &team, &bid)?;
        if blocker.id == target.id {
            return Err(AdapterError::invalid_input(format!(
                "{bid} cannot block itself"
            )));
        }
        self.relation_create(&api, &blocker.id, &target.id)?;
        self.reread(&api, &team, &target, &format!("blocker {bid} was added"))
    }

    pub fn remove_blocker(
        &self,
        p: TicketBlockerParams,
    ) -> Result<TicketBlockerResult, AdapterError> {
        let api = self.gate()?;
        let team = self.team(&api)?;
        let target = self.resolve_target(&api, &team, &p.id)?;
        let bid = parse_ref(&p.blocker_id, &team.key)?.identifier(&team.key);
        let rel = target
            .blockers()
            .find(|(_, b)| canonical(&b.identifier) == bid)
            .map(|(r, _)| r.id.clone());
        let Some(rel) = rel else {
            return Ok(TicketBlockerResult {
                ticket: to_wire(&target, &team, self.scope()),
                diagnostics: Vec::new(),
            });
        };
        match api.q(
            "AbRelationDelete",
            queries::RELATION_DELETE,
            json!({ "id": rel }),
        ) {
            Ok(r) => {
                if r.data
                    .get("issueRelationDelete")
                    .and_then(|p| p.get("success"))
                    .and_then(Value::as_bool)
                    == Some(false)
                {
                    return Err(AdapterError::upstream(
                        "linear AbRelationDelete: Linear reported failure",
                    ));
                }
            }
            Err(e) if is_not_found(&e) => {}
            Err(e) => return Err(e),
        }
        self.reread(&api, &team, &target, &format!("blocker {bid} was removed"))
    }
}
