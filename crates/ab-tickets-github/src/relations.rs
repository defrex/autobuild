//! Relation hydration (blockers and integration parent) and the integration
//! tree's network validations (tickets.md §5.4).
//!
//! Everything here only *reads*. The per-call [`RelCache`] holds issues of
//! our own repository only, keyed by number, and is filled only from
//! `list_issues` / `get_issue`; a foreign reference never triggers a local
//! request.

use std::collections::{HashMap, HashSet};

use ab_github::RepoSlug;

use crate::error::AdapterError;
use crate::github::GitHubRepo;
use crate::ids::fmt_id;
use crate::mapping::{Issue, Relations};
use crate::ops::Ctx;
use crate::refs::{IssueRef, from_issue_api_url, ref_of};
use crate::tree::{MAX_ANCESTOR_HOPS, demotion_message, is_node};

/// Local issues by number (`None` = known missing).
pub type RelCache = HashMap<u64, Option<Issue>>;

/// One decoded `blocked_by` dependency edge.
#[derive(Clone, Debug)]
pub struct Edge {
    pub r: IssueRef,
    pub issue: Issue,
}

/// A planned sub-issue write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParentWrite {
    /// `POST /issues/{parent}/sub_issues` (with `replace_parent`).
    Set { parent: u64 },
    /// `DELETE /issues/{parent}/sub_issue`.
    Clear { parent: u64 },
}

/// The parent of `issue` as a repository-qualified reference.
pub fn current_parent(issue: &Issue) -> Option<IssueRef> {
    issue
        .parent_issue_url
        .as_deref()
        .and_then(from_issue_api_url)
}

/// `(blocked_by, unresolved_blockers)` of decoded edges: local blockers
/// resolve iff closed as `completed`/null; foreign blockers never resolve.
///
/// Both vectors are in canonical order, whatever order the source served
/// (GitHub's REST and GraphQL disagree): local `#n` by number, then foreign
/// references by `owner/repo` (case-insensitive) and number.
/// `unresolved_blockers` is a subsequence of `blocked_by`. Duplicates
/// (case-insensitive canonical id) keep their first occurrence.
pub fn blocker_relations(slug: &RepoSlug, edges: &[Edge]) -> (Vec<String>, Vec<String>) {
    let mut seen = HashSet::new();
    let mut rows: Vec<((bool, String, u64), String, bool)> = Vec::new();
    for e in edges {
        let id = e.r.canonical(slug);
        if !seen.insert(id.to_lowercase()) {
            continue;
        }
        let local = e.r.is_local(slug);
        let resolved = local && e.issue.is_closed_completed();
        let key = if local {
            (false, String::new(), e.r.number)
        } else {
            (
                true,
                format!("{}/{}", e.r.owner, e.r.repo).to_lowercase(),
                e.r.number,
            )
        };
        rows.push((key, id, resolved));
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    let unresolved = rows
        .iter()
        .filter(|(_, _, resolved)| !resolved)
        .map(|(_, id, _)| id.clone())
        .collect();
    let blocked_by = rows.into_iter().map(|(_, id, _)| id).collect();
    (blocked_by, unresolved)
}

impl Ctx {
    /// A local issue from the cache, else `GET /issues/{k}` (cached; 404 →
    /// `None`).
    pub(crate) fn local_issue(
        &self,
        gh: &GitHubRepo<'_>,
        cache: &mut RelCache,
        k: u64,
    ) -> Result<Option<Issue>, AdapterError> {
        if let Some(hit) = cache.get(&k) {
            return Ok(hit.clone());
        }
        let got = gh.get_issue(k)?;
        cache.insert(k, got.clone());
        Ok(got)
    }

    /// Decodes dependency edges, failing closed on an edge whose repository
    /// cannot be determined.
    pub(crate) fn decode_edges(
        &self,
        n: u64,
        edges: Vec<Issue>,
    ) -> Result<Vec<Edge>, AdapterError> {
        edges
            .into_iter()
            .map(|issue| match ref_of(&issue) {
                Some(r) => Ok(Edge { r, issue }),
                None => Err(AdapterError::upstream(format!(
                    "github {}: blocker without a repository reference",
                    fmt_id(n)
                ))),
            })
            .collect()
    }

    /// Paginated `blocked_by` edges of `n`, decoded.
    pub(crate) fn fetch_edges(
        &self,
        gh: &GitHubRepo<'_>,
        n: u64,
    ) -> Result<Vec<Edge>, AdapterError> {
        let raw = gh.blocked_by(n)?;
        self.decode_edges(n, raw)
    }

    /// Projects decoded edges (see [`blocker_relations`]).
    pub(crate) fn blocker_relations(
        &self,
        gh: &GitHubRepo<'_>,
        edges: &[Edge],
    ) -> (Vec<String>, Vec<String>) {
        blocker_relations(gh.slug, edges)
    }

    /// `#p` iff the parent is a same-repository, non-PR node. A foreign
    /// parent is `None` without any request.
    pub(crate) fn parent_id_of(
        &self,
        gh: &GitHubRepo<'_>,
        issue: &Issue,
        cache: &mut RelCache,
    ) -> Result<Option<String>, AdapterError> {
        let Some(r) = current_parent(issue) else {
            return Ok(None);
        };
        if !r.is_local(gh.slug) {
            return Ok(None);
        }
        Ok(self
            .local_issue(gh, cache, r.number)?
            .filter(|p| !p.is_pr() && is_node(p))
            .map(|_| fmt_id(r.number)))
    }

    /// Hydrates blockers and parent. `edges` reuses an already-fetched
    /// dependency list.
    pub(crate) fn hydrate(
        &self,
        gh: &GitHubRepo<'_>,
        issue: &Issue,
        cache: &mut RelCache,
        edges: Option<&[Edge]>,
    ) -> Result<Relations, AdapterError> {
        let fetched;
        let edges: &[Edge] = match edges {
            Some(e) => e,
            None if !issue.is_open() && issue.summary_says_unblocked() => &[],
            None => {
                fetched = self.fetch_edges(gh, issue.number)?;
                &fetched
            }
        };
        let (blocked_by, unresolved_blockers) = self.blocker_relations(gh, edges);
        let parent_id = self.parent_id_of(gh, issue, cache)?;
        Ok(Relations {
            blocked_by,
            unresolved_blockers,
            parent_id,
        })
    }

    /// A parent target must exist, not be a PR and carry the `node` label.
    pub(crate) fn check_parent_target(
        &self,
        gh: &GitHubRepo<'_>,
        cache: &mut RelCache,
        p: u64,
    ) -> Result<Issue, AdapterError> {
        let id = fmt_id(p);
        match self.local_issue(gh, cache, p)? {
            None => Err(AdapterError::invalid_input(format!(
                "parent {id} not found"
            ))),
            Some(i) if i.is_pr() => Err(AdapterError::invalid_input(format!(
                "parent {id} is a pull request, not an issue"
            ))),
            Some(i) if !is_node(&i) => Err(AdapterError::invalid_input(format!(
                "parent {id} is not an integration node; promote it first with `ab ticket update {id} --kind node`"
            ))),
            Some(i) => Ok(i),
        }
    }

    /// Refuses demoting a node that still has any sub-issue (any
    /// repository, PRs included). One page suffices: any child refuses, and
    /// a positive summary count is trusted (fails closed while it lags).
    pub(crate) fn check_demotion(
        &self,
        gh: &GitHubRepo<'_>,
        issue: &Issue,
    ) -> Result<(), AdapterError> {
        let page = gh.sub_issues_first_page(issue.number)?;
        let summary = issue.sub_issues_summary.map(|s| s.total).unwrap_or(0);
        if page.is_empty() && summary == 0 {
            return Ok(());
        }
        let refs: Vec<String> = page
            .iter()
            .map(|c| {
                c.as_ref()
                    .and_then(ref_of)
                    .map(|r| r.canonical(gh.slug))
                    .unwrap_or_else(|| "?".to_string())
            })
            .collect();
        let total = summary.max(page.len() as u64);
        Err(AdapterError::invalid_input(demotion_message(
            issue.number,
            total,
            &refs,
        )))
    }

    /// Plans setting `issue`'s parent to local node `p`.
    pub(crate) fn plan_set_parent(
        &self,
        gh: &GitHubRepo<'_>,
        issue: &Issue,
        p: u64,
        cache: &mut RelCache,
    ) -> Result<Option<ParentWrite>, AdapterError> {
        let n = issue.number;
        if p == n {
            return Err(AdapterError::invalid_input(format!(
                "{} cannot be its own parent",
                fmt_id(n)
            )));
        }
        let parent = self.check_parent_target(gh, cache, p)?;
        if let Some(cur) = current_parent(issue) {
            if cur.is_local(gh.slug) && cur.number == p {
                return Ok(None);
            }
            if !cur.is_local(gh.slug) {
                return Err(AdapterError::invalid_input(format!(
                    "{} is a sub-issue of {}; remove it there first",
                    fmt_id(n),
                    cur.canonical(gh.slug)
                )));
            }
            match self.local_issue(gh, cache, cur.number)? {
                Some(g) if !g.is_pr() && is_node(&g) => {}
                _ => {
                    return Err(AdapterError::invalid_input(format!(
                        "{} is a sub-issue of grouping issue {} (not an integration node); remove it from {} first",
                        fmt_id(n),
                        fmt_id(cur.number),
                        fmt_id(cur.number)
                    )));
                }
            }
        }
        self.ancestor_walk(gh, n, &parent, cache)?;
        Ok(Some(ParentWrite::Set { parent: p }))
    }

    /// Plans clearing `issue`'s parent: only a local node parent is removed
    /// (anything else already reads as `parent_id: null`).
    pub(crate) fn plan_clear_parent(
        &self,
        gh: &GitHubRepo<'_>,
        issue: &Issue,
        cache: &mut RelCache,
    ) -> Result<Option<ParentWrite>, AdapterError> {
        let Some(cur) = current_parent(issue) else {
            return Ok(None);
        };
        if !cur.is_local(gh.slug) {
            return Ok(None);
        }
        Ok(match self.local_issue(gh, cache, cur.number)? {
            Some(g) if !g.is_pr() && is_node(&g) => Some(ParentWrite::Clear { parent: cur.number }),
            _ => None,
        })
    }

    /// Walks `parent`'s local ancestors: reaching `n` is a cycle; a revisit
    /// is a pre-existing loop; more than [`MAX_ANCESTOR_HOPS`] hops is
    /// refused. A foreign ancestor ends the walk (GitHub's own 422 is the
    /// backstop for foreign-routed cycles).
    fn ancestor_walk(
        &self,
        gh: &GitHubRepo<'_>,
        n: u64,
        parent: &Issue,
        cache: &mut RelCache,
    ) -> Result<(), AdapterError> {
        let p = parent.number;
        let mut visited = HashSet::from([p]);
        let mut current = parent.clone();
        let mut hops = 0usize;
        loop {
            let Some(up) = current_parent(&current) else {
                return Ok(());
            };
            if !up.is_local(gh.slug) {
                return Ok(());
            }
            let k = up.number;
            if k == n {
                return Err(AdapterError::invalid_input(format!(
                    "cycle: {} descends from {}",
                    fmt_id(p),
                    fmt_id(n)
                )));
            }
            if !visited.insert(k) {
                return Err(AdapterError::invalid_input(format!(
                    "existing parent cycle at {}; fix it on GitHub",
                    fmt_id(k)
                )));
            }
            hops += 1;
            if hops > MAX_ANCESTOR_HOPS {
                return Err(AdapterError::invalid_input(format!(
                    "parent chain of {} is deeper than {MAX_ANCESTOR_HOPS}",
                    fmt_id(p)
                )));
            }
            match self.local_issue(gh, cache, k)? {
                Some(next) => current = next,
                None => return Ok(()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edge(owner: &str, repo: &str, number: u64, state: &str, reason: Option<&str>) -> Edge {
        Edge {
            r: IssueRef {
                owner: owner.into(),
                repo: repo.into(),
                number,
            },
            issue: Issue {
                number,
                state: state.into(),
                state_reason: reason.map(Into::into),
                ..Issue::default()
            },
        }
    }

    #[test]
    fn blockers_are_canonically_ordered_and_deduplicated() {
        let slug: RepoSlug = "octo/widgets".parse().unwrap();
        let edges = vec![
            edge("zed", "repo", 1, "open", None),
            edge("octo", "widgets", 10, "open", None),
            edge("Alpha", "Repo", 7, "closed", Some("completed")),
            edge("octo", "widgets", 9, "closed", Some("completed")),
            edge("alpha", "repo", 2, "open", None),
            // A case-insensitive duplicate of #10: the first copy is kept.
            edge("OCTO", "Widgets", 10, "closed", Some("completed")),
            edge("octo", "widgets", 3, "closed", Some("not_planned")),
            // A duplicate foreign ref spelled differently.
            edge("ALPHA", "REPO", 7, "open", None),
        ];
        let (blocked_by, unresolved) = blocker_relations(&slug, &edges);
        // Local first, numeric (not lexical: #9 before #10), then foreign by
        // case-insensitive owner/repo, then number.
        assert_eq!(
            blocked_by,
            [
                "#3",
                "#9",
                "#10",
                "alpha/repo#2",
                "Alpha/Repo#7",
                "zed/repo#1"
            ]
        );
        // Same relative order; closed-completed local resolves, not_planned
        // and foreign never do; the kept (first) #10 is open.
        assert_eq!(
            unresolved,
            ["#3", "#10", "alpha/repo#2", "Alpha/Repo#7", "zed/repo#1"]
        );
        // The order is independent of the input order.
        let mut reversed = edges.clone();
        reversed.reverse();
        let (rev_blocked, _) = blocker_relations(&slug, &reversed);
        assert_eq!(rev_blocked.len(), blocked_by.len());
        assert_eq!(
            rev_blocked
                .iter()
                .map(|s| s.to_lowercase())
                .collect::<Vec<_>>(),
            blocked_by
                .iter()
                .map(|s| s.to_lowercase())
                .collect::<Vec<_>>()
        );
        assert_eq!(blocker_relations(&slug, &[]), (vec![], vec![]));
    }
}
