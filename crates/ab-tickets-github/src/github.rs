//! A typed wrapper over `GitHubClient` for one repository.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, PoisonError};

use ab_github::{
    Clock, EtagCache, GitHubApiError, GitHubClient, Guarded, InvalidRequestReason, MAX_PAGES,
    Method, RepoSlug, RestRequest, encode_path_segment,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::config::StateLabels;
use crate::error::AdapterError;
use crate::ids::fmt_id;
use crate::mapping::{Issue, TimelineNode, graphql_issue_to_rest};

/// Color for labels the adapter creates on demand.
pub const STATE_LABEL_COLOR: &str = "5319e7";
pub const PLAIN_LABEL_COLOR: &str = "ededed";
pub const STATE_LABEL_DESCRIPTION: &str = "Autobuild ticket state (managed)";

const REOPEN_TIMELINE_QUERY: &str = "query($owner: String!, $name: String!, $number: Int!) { \
repository(owner: $owner, name: $name) { issue(number: $number) { \
timelineItems(last: 100, itemTypes: [REOPENED_EVENT, LABELED_EVENT]) { \
nodes { __typename ... on LabeledEvent { label { name } } } } } } }";

/// The issues-only listing behind every one-shot `ticket.list` (watch polls
/// stay on conditional REST). `repository.issues` never returns pull
/// requests, unlike REST `GET /issues`. Labels are requested in `CREATED_AT`
/// order, the order REST serves them in (verified empirically; GraphQL's
/// documented default made explicit). Every selected field is validated by
/// [`graphql_issue_to_rest`].
///
/// Blockers come inline (`blockedBy(first: 20)`) instead of one
/// `GET …/dependencies/blocked_by` per issue: about 3 points and 1s per
/// 100-issue page on github.com. Only a complete connection is used; an
/// issue with more than 20 blockers, or a blocker hidden from the token
/// (`null` node), is read over REST as before.
pub const ISSUE_LIST_QUERY: &str = "query AbIssueList($owner: String!, $name: String!, \
$cursor: String, $states: [IssueState!], $labels: [String!]) { \
repository(owner: $owner, name: $name) { \
issues(first: 100, after: $cursor, states: $states, filterBy: {labels: $labels}, \
orderBy: {field: CREATED_AT, direction: ASC}) { \
pageInfo { hasNextPage endCursor } \
nodes { number databaseId title body state stateReason createdAt updatedAt url \
repository { nameWithOwner } \
labels(first: 100, orderBy: {field: CREATED_AT, direction: ASC}) { totalCount nodes { name } } \
assignees(first: 20) { totalCount nodes { login } } \
parent { number repository { nameWithOwner } } \
subIssuesSummary { total } \
issueDependenciesSummary { blockedBy totalBlockedBy } \
blockedBy(first: 20) { totalCount \
nodes { number databaseId state stateReason url repository { nameWithOwner } } } } } } }";

/// GraphQL static-validation codes meaning the server's schema cannot run
/// [`ISSUE_LIST_QUERY`] (e.g. an older GHES without sub-issues or
/// dependencies).
const SCHEMA_UNSUPPORTED_CODES: [&str; 3] =
    ["undefinedField", "argumentNotAccepted", "undefinedType"];

/// The result of [`GitHubRepo::list_issues_graphql`].
#[derive(Clone, Debug, Default)]
pub struct IssueListing {
    /// Every node read, in response order (duplicates included; the caller
    /// keeps the later read).
    pub issues: Vec<Issue>,
    /// Inline blockers by issue number, present only when the *last* read
    /// of that number carried a complete `blockedBy` connection. Absent
    /// numbers fall back to the per-issue REST read.
    pub blocked_by: HashMap<u64, Vec<Issue>>,
}

/// Why [`GitHubRepo::list_issues_graphql`] produced no listing.
#[derive(Debug)]
pub enum IssueListError {
    /// The server's GraphQL schema rejects the query; the caller falls back
    /// to the REST listing.
    Unsupported,
    /// Anything else (rate limit, auth, HTTP, malformed response, …):
    /// propagated, never a fallback.
    Fail(AdapterError),
}

/// Whether `e` is a static schema-validation failure and nothing else: a
/// GraphQL error response with no `data` whose every error has no `type`
/// and an `extensions.code` in [`SCHEMA_UNSUPPORTED_CODES`]. Rate limits,
/// auth and HTTP errors, typed errors (`NOT_FOUND`, `FORBIDDEN`, …),
/// partial data and unclassifiable errors are all `false`.
pub fn is_schema_unsupported(e: &GitHubApiError) -> bool {
    let GitHubApiError::GraphQl(f) = e else {
        return false;
    };
    f.data().is_none()
        && !f.errors().is_empty()
        && f.errors().iter().all(|err| {
            err.kind().is_none()
                && err
                    .code()
                    .is_some_and(|c| SCHEMA_UNSUPPORTED_CODES.contains(&c.as_str()))
        })
}

/// The token's role flags from `GET /repos/{o}/{r}`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Permissions {
    pub admin: bool,
    pub maintain: bool,
    pub push: bool,
    pub triage: bool,
    pub pull: bool,
}

impl Permissions {
    /// Whether the role may modify labels (triage, push, maintain or admin).
    pub fn can_label(&self) -> bool {
        self.admin || self.maintain || self.push || self.triage
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct RepoInfo {
    #[serde(default = "default_true")]
    pub has_issues: bool,
    #[serde(default)]
    pub permissions: Option<Permissions>,
}

fn default_true() -> bool {
    true
}

/// One page of `GET /search/issues`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct SearchPage {
    /// GitHub timed out part of the search; `items` may be missing matches.
    #[serde(default)]
    pub incomplete_results: bool,
    /// Every match, not just this page's `items`.
    #[serde(default)]
    pub total_count: u64,
    #[serde(default)]
    pub items: Vec<Issue>,
}

/// Pages [`GitHubRepo::list_label_names`] reads at most.
pub const MAX_LABEL_LIST_PAGES: u32 = 5;

#[derive(Deserialize)]
struct LabelName {
    name: String,
}

/// One repository on one client. `known_labels` memoizes (lowercased) labels
/// known to exist for the session.
///
/// One-shot RPCs use `etags: None, proceed: None` (unconditional requests,
/// never cancelled). The watch engine passes its own generation-private
/// [`EtagCache`], which makes the recurring GETs (listing pages, issue
/// details, blocker lists, label lookups) conditional, and a guard that
/// cancels the poll before any further HTTP exchange once its generation is
/// stopped.
#[derive(Clone, Copy)]
pub struct GitHubRepo<'a> {
    pub client: &'a GitHubClient,
    pub slug: &'a RepoSlug,
    pub clock: &'a dyn Clock,
    pub known_labels: &'a Mutex<HashSet<String>>,
    pub etags: Option<&'a EtagCache>,
    pub proceed: Option<&'a dyn Fn() -> bool>,
}

/// An issue detail read by [`GitHubRepo::get_issue_detail`].
#[derive(Clone, Debug)]
pub enum IssueDetail {
    /// The issue and the detail response's validator (when cached).
    Found(Box<Issue>, Option<String>),
    /// 404/410: deleted (or never visible to this token).
    Gone,
    /// 301: transferred to another repository.
    Moved,
}

fn is_gone(e: &GitHubApiError) -> bool {
    matches!(e, GitHubApiError::Http(h) if matches!(h.status(), 404 | 410))
}

/// A plain HTTP error with exactly `status` (never a rate limit).
pub fn is_http(e: &GitHubApiError, status: u16) -> bool {
    matches!(e, GitHubApiError::Http(h) if h.status() == status)
}

impl<'a> GitHubRepo<'a> {
    /// The client view every request goes through.
    fn api(&self) -> Guarded<'a> {
        self.client.guarded(self.proceed)
    }

    pub fn map(&self, e: &GitHubApiError) -> AdapterError {
        AdapterError::from_github(e, self.clock.now())
    }

    fn base(&self) -> String {
        format!("/repos/{}/{}", self.slug.owner(), self.slug.name())
    }

    fn decode_issue(&self, v: Value) -> Result<Issue, AdapterError> {
        serde_json::from_value(v)
            .map_err(|e| AdapterError::upstream(format!("unexpected GitHub issue shape: {e}")))
    }

    /// `GET path` (conditional through the cache when present) with the
    /// validator now cached for it.
    fn get_value(&self, path: &str) -> Result<(Value, Option<String>), GitHubApiError> {
        match self.etags {
            Some(cache) => self
                .api()
                .get_json_cached(path, cache)
                .map(|got| (got.body, got.etag)),
            None => self.api().get_json::<Value>(path).map(|v| (v, None)),
        }
    }

    /// `GET /issues/{n}` with its detail validator; `None` on 404/410.
    pub fn get_issue_tagged(
        &self,
        n: u64,
    ) -> Result<Option<(Issue, Option<String>)>, AdapterError> {
        match self.get_value(&format!("{}/issues/{n}", self.base())) {
            Ok((v, tag)) => self.decode_issue(v).map(|i| Some((i, tag))),
            Err(e) if is_gone(&e) => Ok(None),
            Err(e) => Err(self.map(&e)),
        }
    }

    /// `GET /issues/{n}`; `None` on 404/410.
    pub fn get_issue(&self, n: u64) -> Result<Option<Issue>, AdapterError> {
        Ok(self.get_issue_tagged(n)?.map(|(i, _)| i))
    }

    /// `GET /issues/{n}` distinguishing deletion (404/410) from a transfer
    /// (301; the transport never follows redirects).
    pub fn get_issue_detail(&self, n: u64) -> Result<IssueDetail, AdapterError> {
        match self.get_value(&format!("{}/issues/{n}", self.base())) {
            Ok((v, tag)) => Ok(IssueDetail::Found(Box::new(self.decode_issue(v)?), tag)),
            Err(e) if is_gone(&e) => Ok(IssueDetail::Gone),
            Err(e) if is_http(&e, 301) => Ok(IssueDetail::Moved),
            Err(e) => Err(self.map(&e)),
        }
    }

    /// Every issue (and PR) in `state`, oldest first.
    /// Lists issues (and pull requests) in `state`. With `scope`, only those
    /// carrying that label (`labels=`, filtered server-side).
    pub fn list_issues(
        &self,
        state: &str,
        scope: Option<&str>,
    ) -> Result<Vec<Issue>, AdapterError> {
        let mut path = format!(
            "{}/issues?state={state}&sort=created&direction=asc&per_page=100",
            self.base()
        );
        if let Some(sc) = scope {
            path.push_str("&labels=");
            path.push_str(&encode_path_segment(sc));
        }
        let page = self
            .api()
            .paginate(&path, self.etags)
            .map_err(|e| self.map(&e))?;
        page.items
            .into_iter()
            .map(|v| self.decode_issue(v))
            .collect()
    }

    /// The numbers of open issues (never pull requests) carrying **every**
    /// label in `labels`, from one bounded page (`per_page=100`, oldest
    /// first). The flag is `true` when the page was full, i.e. more may exist;
    /// it is computed before pull requests are dropped.
    pub fn open_issue_numbers_labeled(
        &self,
        labels: &[&str],
    ) -> Result<(Vec<u64>, bool), AdapterError> {
        const PER_PAGE: usize = 100;
        let joined: Vec<String> = labels.iter().map(|l| encode_path_segment(l)).collect();
        let path = format!(
            "{}/issues?state=open&labels={}&sort=created&direction=asc&per_page={PER_PAGE}",
            self.base(),
            joined.join(",")
        );
        let (v, _) = self.get_value(&path).map_err(|e| self.map(&e))?;
        let Value::Array(items) = v else {
            return Err(AdapterError::upstream(
                "unexpected GitHub issue list shape (expected an array)",
            ));
        };
        let more = items.len() >= PER_PAGE;
        let mut numbers = Vec::new();
        for item in items {
            let issue = self.decode_issue(item)?;
            if !issue.is_pr() {
                numbers.push(issue.number);
            }
        }
        Ok((numbers, more))
    }

    /// Every issue (never a pull request) in `states` (GraphQL `IssueState`
    /// values), via [`ISSUE_LIST_QUERY`], oldest first. With `scope`, only
    /// issues carrying that label (filtered server-side, case-insensitive).
    ///
    /// Fails closed: a missing repository, a malformed page or node, a
    /// pagination cursor that does not advance and more than
    /// [`MAX_PAGES`] pages are all errors, never a partial listing. A node
    /// with more labels or assignees than returned is re-read over REST
    /// (omitted if that read finds it gone); its complete inline blockers
    /// are kept.
    pub fn list_issues_graphql(
        &self,
        states: &[&str],
        scope: Option<&str>,
    ) -> Result<IssueListing, IssueListError> {
        let bad = |m: String| {
            IssueListError::Fail(AdapterError::upstream(format!(
                "unexpected GitHub GraphQL issue listing for {}: {m}",
                self.slug
            )))
        };
        let mut out = IssueListing::default();
        let mut cursor: Option<String> = None;
        let mut sent: HashSet<String> = HashSet::new();
        for _ in 0..MAX_PAGES {
            let vars = json!({
                "owner": self.slug.owner(),
                "name": self.slug.name(),
                "cursor": cursor,
                "states": states,
                "labels": scope.map(|sc| vec![sc]),
            });
            let data = match self.api().graphql(ISSUE_LIST_QUERY, vars) {
                Ok(d) => d,
                Err(e) if is_schema_unsupported(&e) => return Err(IssueListError::Unsupported),
                Err(e) => return Err(IssueListError::Fail(self.map(&e))),
            };
            let issues = match data.get("repository") {
                Some(Value::Object(repo)) => repo
                    .get("issues")
                    .and_then(Value::as_object)
                    .ok_or_else(|| bad("`repository.issues` is missing or not an object".into()))?,
                _ => return Err(bad("no repository in the response".into())),
            };
            let page_info = issues
                .get("pageInfo")
                .and_then(Value::as_object)
                .ok_or_else(|| bad("`pageInfo` is missing or not an object".into()))?;
            let has_next = page_info
                .get("hasNextPage")
                .and_then(Value::as_bool)
                .ok_or_else(|| bad("`pageInfo.hasNextPage` is missing or not a boolean".into()))?;
            let nodes = issues
                .get("nodes")
                .and_then(Value::as_array)
                .ok_or_else(|| bad("`nodes` is missing or not an array".into()))?;
            for node in nodes {
                if node.is_null() {
                    return Err(bad("a null issue node".into()));
                }
                let g = graphql_issue_to_rest(node).map_err(bad)?;
                let blockers = g
                    .blocked_by
                    .map(|raw| {
                        raw.into_iter()
                            .map(|v| self.decode_issue(v))
                            .collect::<Result<Vec<_>, _>>()
                    })
                    .transpose()
                    .map_err(IssueListError::Fail)?;
                let issue = if g.overflow {
                    self.get_issue(g.number).map_err(IssueListError::Fail)?
                } else {
                    Some(self.decode_issue(g.rest).map_err(IssueListError::Fail)?)
                };
                // The map mirrors the later-read-wins rule of the caller's
                // dedup: this read either supplies the blockers or clears a
                // stale earlier copy's.
                match (issue, blockers) {
                    (Some(i), Some(b)) => {
                        out.blocked_by.insert(g.number, b);
                        out.issues.push(i);
                    }
                    (Some(i), None) => {
                        out.blocked_by.remove(&g.number);
                        out.issues.push(i);
                    }
                    (None, _) => {
                        out.blocked_by.remove(&g.number);
                    }
                }
            }
            if !has_next {
                return Ok(out);
            }
            let next = page_info
                .get("endCursor")
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty())
                .filter(|c| !sent.contains(*c))
                .ok_or_else(|| bad("GitHub GraphQL pagination did not advance".into()))?
                .to_string();
            sent.insert(next.clone());
            cursor = Some(next);
        }
        Err(IssueListError::Fail(self.map(
            &GitHubApiError::InvalidRequest {
                reason: InvalidRequestReason::TooManyPages { limit: MAX_PAGES },
            },
        )))
    }

    /// `GET /search/issues?q=…&per_page=…`: one unconditional page in
    /// GitHub's best-match order (no `sort`). Search requests use the
    /// separate `search` rate-limit scope (30 requests/minute).
    pub fn search_issues(&self, q: &str, per_page: u32) -> Result<SearchPage, AdapterError> {
        let path = format!(
            "/search/issues?q={}&per_page={per_page}",
            encode_path_segment(q)
        );
        let v: Value = self.api().get_json(&path).map_err(|e| self.map(&e))?;
        serde_json::from_value(v).map_err(|e| {
            AdapterError::upstream(format!("unexpected GitHub search response shape: {e}"))
        })
    }

    pub fn create_issue(&self, body: Value) -> Result<Issue, AdapterError> {
        let v: Value = self
            .api()
            .send_json(Method::Post, &format!("{}/issues", self.base()), body)
            .map_err(|e| self.map(&e))?;
        self.decode_issue(v)
    }

    /// `PATCH /issues/{n}`; 404/410 → `-32001`.
    pub fn patch_issue(&self, n: u64, body: Value) -> Result<Issue, AdapterError> {
        match self.api().send_json::<Value>(
            Method::Patch,
            &format!("{}/issues/{n}", self.base()),
            body,
        ) {
            Ok(v) => self.decode_issue(v),
            Err(e) if is_gone(&e) => Err(AdapterError::not_found(format!(
                "ticket {} not found",
                fmt_id(n)
            ))),
            Err(e) => Err(self.map(&e)),
        }
    }

    fn label_path(&self, name: &str) -> String {
        format!("{}/labels/{}", self.base(), encode_path_segment(name))
    }

    /// Whether a label exists (raw error for callers that classify it).
    pub fn label_exists_raw(&self, name: &str) -> Result<bool, GitHubApiError> {
        match self.get_value(&self.label_path(name)) {
            Ok(_) => Ok(true),
            Err(e) if is_gone(&e) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Creates a label. A 422 (already exists, e.g. a concurrent creator)
    /// counts as success only if a re-GET finds the label.
    pub fn create_label(
        &self,
        name: &str,
        color: &str,
        description: &str,
    ) -> Result<(), AdapterError> {
        let body = json!({ "name": name, "color": color, "description": description });
        match self
            .api()
            .send_json::<Value>(Method::Post, &format!("{}/labels", self.base()), body)
        {
            Ok(_) => Ok(()),
            Err(e) if e.status() == Some(422) => match self.label_exists_raw(name) {
                Ok(true) => Ok(()),
                Ok(false) => Err(self.map(&e)),
                Err(e2) => Err(self.map(&e2)),
            },
            Err(e) => Err(self.map(&e)),
        }
    }

    /// Marks labels as known to exist (e.g. labels already on an issue).
    pub fn seed_known<'n>(&self, names: impl IntoIterator<Item = &'n String>) {
        let mut known = self
            .known_labels
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        known.extend(names.into_iter().map(|n| n.to_lowercase()));
    }

    fn is_known(&self, name: &str) -> bool {
        self.known_labels
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&name.to_lowercase())
    }

    /// Ensures every label exists: memo, then `GET /labels/{name}`, then
    /// `POST /labels`.
    pub fn ensure_labels(&self, names: &[String], sl: &StateLabels) -> Result<(), AdapterError> {
        for name in names {
            if self.is_known(name) {
                continue;
            }
            let exists = self.label_exists_raw(name).map_err(|e| self.map(&e))?;
            if !exists {
                let (color, description) = if sl.is_state_label(name) {
                    (STATE_LABEL_COLOR, STATE_LABEL_DESCRIPTION)
                } else {
                    (PLAIN_LABEL_COLOR, "")
                };
                self.create_label(name, color, description)?;
            }
            self.seed_known([name]);
        }
        Ok(())
    }

    /// The repository's label names, in GitHub's order: `GET /labels`, at
    /// most [`MAX_LABEL_LIST_PAGES`] pages of 100 (bounded; a repository
    /// with more labels is listed only partially).
    pub fn list_label_names(&self) -> Result<Vec<String>, GitHubApiError> {
        let mut names = Vec::new();
        for page in 1..=MAX_LABEL_LIST_PAGES {
            let path = format!("{}/labels?per_page=100&page={page}", self.base());
            let labels: Vec<LabelName> = self.api().get_json(&path)?;
            let full = labels.len() >= 100;
            names.extend(labels.into_iter().map(|l| l.name));
            if !full {
                break;
            }
        }
        Ok(names)
    }

    /// `GET /repos/{o}/{r}` (raw error for validate to classify).
    pub fn get_repo(&self) -> Result<RepoInfo, GitHubApiError> {
        self.api().get_json(&self.base())
    }

    /// The last 100 reopen/label events, in chronological order.
    pub fn reopen_timeline(&self, n: u64) -> Result<Vec<TimelineNode>, AdapterError> {
        let vars = json!({
            "owner": self.slug.owner(),
            "name": self.slug.name(),
            "number": n,
        });
        let data = self
            .api()
            .graphql(REOPEN_TIMELINE_QUERY, vars)
            .map_err(|e| self.map(&e))?;
        let nodes = data
            .pointer("/repository/issue/timelineItems/nodes")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                AdapterError::upstream(format!(
                    "GitHub GraphQL returned no timeline for issue {}",
                    fmt_id(n)
                ))
            })?;
        Ok(nodes.iter().map(TimelineNode::from_graphql).collect())
    }

    // --- T-26: users, assignees, dependencies, sub-issues, raw labels ---

    /// `GET /user` (raw error for the caller to classify).
    pub fn get_user_raw(&self) -> Result<Value, GitHubApiError> {
        self.api().get_json("/user")
    }

    /// `GET /assignees/{login}`: 204 → assignable, 404 → not.
    pub fn is_assignable(&self, login: &str) -> Result<bool, AdapterError> {
        let path = format!("{}/assignees/{}", self.base(), encode_path_segment(login));
        match self.api().get_json::<Value>(&path) {
            Ok(_) => Ok(true),
            Err(e) if is_http(&e, 404) => Ok(false),
            Err(e) => Err(self.map(&e)),
        }
    }

    fn blocked_by_path(&self, n: u64) -> String {
        format!("{}/issues/{n}/dependencies/blocked_by", self.base())
    }

    /// Every issue blocking `n` (paginated).
    pub fn blocked_by(&self, n: u64) -> Result<Vec<Issue>, AdapterError> {
        let page = self
            .api()
            .paginate(
                &format!("{}?per_page=100", self.blocked_by_path(n)),
                self.etags,
            )
            .map_err(|e| self.map(&e))?;
        page.items
            .into_iter()
            .map(|v| self.decode_issue(v))
            .collect()
    }

    /// `POST …/dependencies/blocked_by {"issue_id": blocker_db_id}`.
    pub fn add_blocked_by_raw(&self, n: u64, blocker_db_id: u64) -> Result<(), GitHubApiError> {
        self.api()
            .send_json::<Value>(
                Method::Post,
                &self.blocked_by_path(n),
                json!({ "issue_id": blocker_db_id }),
            )
            .map(drop)
    }

    /// `DELETE …/dependencies/blocked_by/{blocker_db_id}`.
    pub fn remove_blocked_by_raw(&self, n: u64, blocker_db_id: u64) -> Result<(), GitHubApiError> {
        self.api()
            .rest(RestRequest::new(
                Method::Delete,
                format!("{}/{blocker_db_id}", self.blocked_by_path(n)),
            ))
            .map(drop)
    }

    /// The first page (up to 100) of `n`'s sub-issues, any repository. Items
    /// that do not decode as issues are kept as `None` (still children).
    pub fn sub_issues_first_page(&self, n: u64) -> Result<Vec<Option<Issue>>, AdapterError> {
        let v: Value = self
            .api()
            .get_json(&format!(
                "{}/issues/{n}/sub_issues?per_page=100",
                self.base()
            ))
            .map_err(|e| self.map(&e))?;
        let Value::Array(items) = v else {
            return Err(AdapterError::upstream(format!(
                "unexpected GitHub sub-issues shape for {}",
                fmt_id(n)
            )));
        };
        Ok(items
            .into_iter()
            .map(|i| serde_json::from_value::<Issue>(i).ok())
            .collect())
    }

    /// `POST /issues/{parent}/sub_issues {"sub_issue_id", "replace_parent": true}`.
    pub fn add_sub_issue_raw(&self, parent: u64, child_db_id: u64) -> Result<(), GitHubApiError> {
        self.api()
            .send_json::<Value>(
                Method::Post,
                &format!("{}/issues/{parent}/sub_issues", self.base()),
                json!({ "sub_issue_id": child_db_id, "replace_parent": true }),
            )
            .map(drop)
    }

    /// `DELETE /issues/{parent}/sub_issue {"sub_issue_id"}` (JSON body).
    pub fn remove_sub_issue_raw(
        &self,
        parent: u64,
        child_db_id: u64,
    ) -> Result<(), GitHubApiError> {
        self.api()
            .rest(
                RestRequest::new(
                    Method::Delete,
                    format!("{}/issues/{parent}/sub_issue", self.base()),
                )
                .json(json!({ "sub_issue_id": child_db_id })),
            )
            .map(drop)
    }

    /// The repository's spelling of label `name` (GitHub matches label
    /// names case-insensitively); `None` if absent.
    pub fn label_name_raw(&self, name: &str) -> Result<Option<String>, GitHubApiError> {
        match self.get_value(&self.label_path(name)) {
            Ok((v, _)) => Ok(Some(
                v.get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            )),
            Err(e) if is_gone(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// `POST /labels` (raw error for the caller to classify).
    pub fn post_label_raw(
        &self,
        name: &str,
        color: &str,
        description: &str,
    ) -> Result<(), GitHubApiError> {
        let body = json!({ "name": name, "color": color, "description": description });
        self.api()
            .send_json::<Value>(Method::Post, &format!("{}/labels", self.base()), body)
            .map(drop)
    }
}
