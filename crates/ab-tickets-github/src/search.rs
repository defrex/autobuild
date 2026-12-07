//! `ticket.search` over GitHub's Issue Search API (tickets.md §5.7).
//!
//! The search query is only a coarse candidate prefilter. The authority is
//! the same canonical projection `ticket.list` uses: repository, PR and scope
//! filters run before any per-issue request, then [`Ctx::project`] classifies,
//! checks reopen history and heals stale labels, and the requested status is
//! matched against the canonical result.

use std::collections::HashMap;

use ab_github::RepoSlug;
use ab_ticket_protocol::{
    DEFAULT_SEARCH_LIMIT, ERR_RATE_LIMITED, MAX_SEARCH_LIMIT, TicketSearchParams,
    TicketSearchResult,
};

use crate::config::StateLabels;
use crate::error::AdapterError;
use crate::ids::parse_id;
use crate::mapping::{Issue, Status};
use crate::ops::Ctx;
use crate::refs::from_repository_url;

/// The diagnostic for a search GitHub could not finish.
pub const INCOMPLETE_DIAGNOSTIC: &str =
    "GitHub search results are incomplete (search timed out); retry or narrow the query";

/// The prefix added to a search rate-limit error.
pub const RATE_LIMIT_CONTEXT: &str = "GitHub issue search is rate limited (30 requests/minute): ";

/// Qualifiers that would widen the search beyond this repository.
const WIDENING_QUALIFIERS: [&str; 3] = ["repo:", "org:", "user:"];

/// `label:"…"` for a label we quote, refusing a label containing `"`
/// (GitHub has no escape for it inside a quoted qualifier).
fn quoted_label(label: &str) -> Result<String, AdapterError> {
    if label.contains('"') {
        return Err(AdapterError::invalid_input(format!(
            "cannot search with label `{label}`: labels containing `\"` cannot be quoted in a GitHub search query"
        )));
    }
    Ok(format!("label:\"{label}\""))
}

/// Refuses user terms carrying a scope-widening qualifier (`repo:`, `org:`,
/// `user:`, optionally negated with `-`).
///
/// This is input policy, not the scope guarantee: it is a token-prefix check,
/// not a GitHub query parser. Correctness comes from the repository, scope
/// and status post-filters in [`Ctx::search`].
fn check_terms(terms: &str) -> Result<(), AdapterError> {
    if terms.trim().is_empty() {
        return Err(AdapterError::invalid_input(
            "search query must not be empty",
        ));
    }
    for token in terms.split_whitespace() {
        let bare = token.trim_start_matches(['-', '(']);
        let lower = bare.to_ascii_lowercase();
        if let Some(q) = WIDENING_QUALIFIERS.iter().find(|q| lower.starts_with(**q)) {
            return Err(AdapterError::invalid_input(format!(
                "search query must not contain the `{q}` qualifier (`{token}`); searches are confined to the configured repository"
            )));
        }
    }
    Ok(())
}

/// Builds the GitHub search query: `is:issue repo:{owner}/{name}`, the scope
/// label, a coarse status prefilter, then the user's terms verbatim.
///
/// Status prefilters (each a superset of the canonical status):
/// - none: nothing (open and closed);
/// - `triage`: `is:open` only. A reopened issue with a stale state label
///   heals to triage, so negative state-label filters would drop it;
/// - `icebox`/`ready`/`in_progress`: `is:open label:"{state label}"`;
/// - `done`/`closed`: `is:closed` (split by the close reason afterwards).
pub fn build_search_query(
    slug: &RepoSlug,
    scope: Option<&str>,
    sl: &StateLabels,
    status: Option<Status>,
    terms: &str,
) -> Result<String, AdapterError> {
    check_terms(terms)?;
    let mut parts = vec![
        "is:issue".to_string(),
        format!("repo:{}/{}", slug.owner(), slug.name()),
    ];
    if let Some(sc) = scope {
        parts.push(quoted_label(sc)?);
    }
    match status {
        None => {}
        Some(Status::Triage) => parts.push("is:open".into()),
        Some(s @ (Status::Icebox | Status::Ready | Status::InProgress)) => {
            parts.push("is:open".into());
            let label = sl.for_status(s).unwrap_or_default();
            parts.push(quoted_label(label)?);
        }
        Some(Status::Done | Status::Closed) => parts.push("is:closed".into()),
    }
    parts.push(terms.trim().to_string());
    Ok(parts.join(" "))
}

/// Whether the status prefilter is coarser than the canonical status, so the
/// adapter fetches a full page ([`MAX_SEARCH_LIMIT`]) and filters it:
/// `is:open` covers every open state, `is:closed` both close reasons.
pub(crate) fn over_fetch(status: Option<Status>) -> bool {
    matches!(status, Some(Status::Triage | Status::Done | Status::Closed))
}

/// Whether `issue` belongs to `slug`, judged by its `repository_url`
/// (`…/repos/{owner}/{name}`, compared ASCII-case-insensitively). An issue
/// without `repository_url` is trusted to the `repo:` qualifier; an
/// unparseable one is dropped.
fn in_repository(issue: &Issue, slug: &RepoSlug) -> bool {
    let Some(url) = issue.repository_url.as_deref() else {
        return true;
    };
    from_repository_url(url).is_some_and(|(owner, name)| {
        owner.eq_ignore_ascii_case(slug.owner()) && name.eq_ignore_ascii_case(slug.name())
    })
}

impl Ctx {
    pub fn search(&self, params: TicketSearchParams) -> Result<TicketSearchResult, AdapterError> {
        let gh = self.gate()?;
        let status = params
            .status
            .as_deref()
            .map(Status::parse_param)
            .transpose()?;
        let limit = params
            .limit
            .unwrap_or(DEFAULT_SEARCH_LIMIT)
            .clamp(1, MAX_SEARCH_LIMIT);
        let q = build_search_query(
            gh.slug,
            self.scope(),
            &self.cfg.state_labels,
            status,
            &params.query,
        )?;
        let per_page = if over_fetch(status) {
            MAX_SEARCH_LIMIT
        } else {
            limit
        };
        let page = gh.search_issues(&q, per_page).map_err(|e| {
            if e.code == ERR_RATE_LIMITED {
                e.context(RATE_LIMIT_CONTEXT)
            } else {
                e
            }
        })?;

        // Filter before projection so a widened response never causes reopen
        // timeline reads, heal writes or relation hydration on foreign,
        // pull-request or out-of-scope issues.
        let mut rank: HashMap<u64, usize> = HashMap::new();
        let mut issues = Vec::new();
        for issue in page.items {
            if !in_repository(&issue, gh.slug)
                || issue.is_pr()
                || !self.in_scope(&issue)
                || rank.contains_key(&issue.number)
            {
                continue;
            }
            rank.insert(issue.number, rank.len());
            issues.push(issue);
        }

        let keep = |_: &Issue, st: Status| status.is_none_or(|s| st == s);
        let mut p = self.project(&gh, issues, &keep, false, None, &HashMap::new())?;
        // `project` sorts by number; restore GitHub's best-match order.
        // Adapter-produced ids are `#<n>`; anything unparseable sorts last.
        p.tickets.sort_by_key(|t| {
            parse_id(&t.id)
                .ok()
                .and_then(|n| rank.get(&n).copied())
                .unwrap_or(usize::MAX)
        });
        p.tickets.truncate(limit as usize);

        let mut diagnostics: Vec<String> = p.diags.into_iter().map(|d| d.message).collect();
        if page.incomplete_results {
            diagnostics.push(INCOMPLETE_DIAGNOSTIC.to_string());
        }
        Ok(TicketSearchResult {
            tickets: p.tickets,
            diagnostics,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ab_ticket_protocol::ERR_INVALID_INPUT;

    fn slug() -> RepoSlug {
        "acme/widgets".parse().unwrap()
    }

    fn q(scope: Option<&str>, status: Option<Status>, terms: &str) -> String {
        build_search_query(&slug(), scope, &StateLabels::default(), status, terms).unwrap()
    }

    fn refused(terms: &str) -> AdapterError {
        build_search_query(&slug(), None, &StateLabels::default(), None, terms).unwrap_err()
    }

    #[test]
    fn unscoped_and_scoped_queries() {
        assert_eq!(
            q(None, None, "login bug"),
            "is:issue repo:acme/widgets login bug"
        );
        assert_eq!(
            q(Some("ab-managed"), None, "login"),
            "is:issue repo:acme/widgets label:\"ab-managed\" login"
        );
        assert_eq!(
            q(Some("Auto Build ✓"), None, "x"),
            "is:issue repo:acme/widgets label:\"Auto Build ✓\" x"
        );
    }

    #[test]
    fn status_mappings_with_custom_state_labels() {
        let sl = StateLabels {
            icebox: "state: ice".into(),
            ready: "go".into(),
            in_progress: "doing now".into(),
        };
        let q = |st| build_search_query(&slug(), None, &sl, Some(st), "t").unwrap();
        let triage = q(Status::Triage);
        assert_eq!(triage, "is:issue repo:acme/widgets is:open t");
        assert!(!triage.contains("-label:"), "{triage}");
        assert!(!triage.contains("label:"), "{triage}");
        assert_eq!(
            q(Status::Icebox),
            "is:issue repo:acme/widgets is:open label:\"state: ice\" t"
        );
        assert_eq!(
            q(Status::Ready),
            "is:issue repo:acme/widgets is:open label:\"go\" t"
        );
        assert_eq!(
            q(Status::InProgress),
            "is:issue repo:acme/widgets is:open label:\"doing now\" t"
        );
        assert_eq!(q(Status::Done), "is:issue repo:acme/widgets is:closed t");
        assert_eq!(q(Status::Closed), "is:issue repo:acme/widgets is:closed t");
    }

    #[test]
    fn over_fetch_only_for_coarse_prefilters() {
        for st in [Status::Triage, Status::Done, Status::Closed] {
            assert!(over_fetch(Some(st)), "{st:?}");
        }
        for st in [Status::Icebox, Status::Ready, Status::InProgress] {
            assert!(!over_fetch(Some(st)), "{st:?}");
        }
        assert!(!over_fetch(None));
    }

    #[test]
    fn user_terms_are_appended_verbatim_last() {
        assert_eq!(
            q(
                Some("s"),
                Some(Status::Ready),
                "in:title \"exact phrase\" label:bug"
            ),
            "is:issue repo:acme/widgets label:\"s\" is:open label:\"autobuild:ready\" in:title \"exact phrase\" label:bug"
        );
    }

    #[test]
    fn refusals_are_invalid_input() {
        for terms in [
            "x repo:other/repo",
            "ORG:evil x",
            "-user:someone x",
            "-Repo:a/b",
            "(repo:a/b)",
            "",
            "   ",
        ] {
            let e = refused(terms);
            assert_eq!(e.code, ERR_INVALID_INPUT, "{terms:?}: {e:?}");
        }
        // A qualifier-looking substring that is not a token prefix is fine.
        assert!(q(None, None, "myrepo:thing").contains("myrepo:thing"));
        let e = build_search_query(
            &slug(),
            Some("bad\"label"),
            &StateLabels::default(),
            None,
            "x",
        )
        .unwrap_err();
        assert_eq!(e.code, ERR_INVALID_INPUT);
        let sl = StateLabels {
            ready: "re\"ady".into(),
            ..StateLabels::default()
        };
        let e = build_search_query(&slug(), None, &sl, Some(Status::Ready), "x").unwrap_err();
        assert_eq!(e.code, ERR_INVALID_INPUT);
    }

    #[test]
    fn repository_filter_is_case_insensitive_and_trusts_missing_urls() {
        let s = slug();
        let mut i = Issue::default();
        assert!(in_repository(&i, &s));
        i.repository_url = Some("https://api.github.com/repos/Acme/Widgets".into());
        assert!(in_repository(&i, &s));
        i.repository_url = Some("https://ghe.example/api/v3/repos/acme/widgets".into());
        assert!(in_repository(&i, &s));
        i.repository_url = Some("https://api.github.com/repos/other/widgets".into());
        assert!(!in_repository(&i, &s));
        i.repository_url = Some("garbage".into());
        assert!(!in_repository(&i, &s));
    }
}
