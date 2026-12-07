//! A typed wrapper over `GitHubClient` for one repository.

use std::collections::HashSet;
use std::sync::{Mutex, PoisonError};

use ab_github::{
    Clock, EtagCache, GitHubApiError, GitHubClient, Guarded, Method, RepoSlug, RestRequest,
    encode_path_segment,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::config::StateLabels;
use crate::error::AdapterError;
use crate::ids::fmt_id;
use crate::mapping::{Issue, TimelineNode};

/// Color for labels the adapter creates on demand.
pub const STATE_LABEL_COLOR: &str = "5319e7";
pub const PLAIN_LABEL_COLOR: &str = "ededed";
pub const STATE_LABEL_DESCRIPTION: &str = "Autobuild ticket state (managed)";

const REOPEN_TIMELINE_QUERY: &str = "query($owner: String!, $name: String!, $number: Int!) { \
repository(owner: $owner, name: $name) { issue(number: $number) { \
timelineItems(last: 100, itemTypes: [REOPENED_EVENT, LABELED_EVENT]) { \
nodes { __typename ... on LabeledEvent { label { name } } } } } } }";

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
    #[serde(default)]
    pub items: Vec<Issue>,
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
