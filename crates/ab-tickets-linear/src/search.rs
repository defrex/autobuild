//! `ticket.search` (tickets.md §6.9) over Linear's native full-text
//! `searchIssues`, filtered to our team, the scope label and (for `status`)
//! the exact states that read as it. Results keep Linear's rank order and
//! are post-filtered for correctness: other teams, out of scope, trashed,
//! archived-open and a non-matching canonical status are dropped.

use ab_ticket_protocol::{
    DEFAULT_SEARCH_LIMIT, MAX_SEARCH_LIMIT, TicketSearchParams, TicketSearchResult,
};
use serde_json::json;

use crate::error::AdapterError;
use crate::mapping::{classify, status_of, to_wire};
use crate::model::{Issue, decode_page};
use crate::ops::Ctx;
use crate::queries::{self, PAGE_SIZE};
use crate::status::Status;

impl Ctx {
    pub fn search(&self, p: TicketSearchParams) -> Result<TicketSearchResult, AdapterError> {
        let term = p.query.trim();
        if term.is_empty() {
            return Err(AdapterError::invalid_input(
                "search query must be non-empty",
            ));
        }
        let status = p.status.as_deref().map(Status::parse_param).transpose()?;
        let limit = p
            .limit
            .unwrap_or(DEFAULT_SEARCH_LIMIT)
            .clamp(1, MAX_SEARCH_LIMIT) as usize;
        let api = self.gate()?;
        let team = self.team(&api)?;
        let mut filter = self.base_filter(&team);
        if let Some(s) = status {
            let ids = team.map.ids_reading_as(&team.states, s);
            if ids.is_empty() {
                return Ok(TicketSearchResult::default());
            }
            filter["state"] = json!({ "id": { "in": ids } });
        }
        let max_pages = limit.div_ceil(PAGE_SIZE) + 1;
        let mut tickets = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        let mut after: Option<String> = None;
        for _ in 0..max_pages {
            let r = api.q(
                "AbSearch",
                queries::SEARCH,
                json!({ "term": term, "filter": filter, "after": after }),
            )?;
            let (nodes, next) = decode_page::<Issue>(&r.data, "searchIssues", "AbSearch")?;
            for mut issue in nodes {
                if tickets.len() >= limit {
                    break;
                }
                if seen.contains(&issue.id)
                    || classify(&issue).is_err()
                    || !issue.team.key.eq_ignore_ascii_case(&team.key)
                    || status.is_some_and(|s| status_of(&issue, &team) != s)
                    || !self.scoped(&api, &mut issue)?
                {
                    continue;
                }
                seen.push(issue.id.clone());
                self.complete(&api, &mut issue)?;
                tickets.push(to_wire(&issue, &team, self.scope()));
            }
            match next {
                Some(c) if tickets.len() < limit && Some(&c) != after.as_ref() => after = Some(c),
                _ => break,
            }
        }
        Ok(TicketSearchResult {
            tickets,
            diagnostics: Vec::new(),
        })
    }
}
