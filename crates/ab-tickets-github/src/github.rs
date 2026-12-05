//! A typed wrapper over `GitHubClient` for one repository.

use std::collections::HashSet;
use std::sync::{Mutex, PoisonError};

use ab_github::{Clock, GitHubApiError, GitHubClient, Method, RepoSlug, encode_path_segment};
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

/// One repository on one client. `known_labels` memoizes (lowercased) labels
/// known to exist for the session.
pub struct GitHubRepo<'a> {
    pub client: &'a GitHubClient,
    pub slug: &'a RepoSlug,
    pub clock: &'a dyn Clock,
    pub known_labels: &'a Mutex<HashSet<String>>,
}

fn is_gone(e: &GitHubApiError) -> bool {
    matches!(e, GitHubApiError::Http(h) if matches!(h.status(), 404 | 410))
}

impl GitHubRepo<'_> {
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

    /// `GET /issues/{n}`; `None` on 404/410.
    pub fn get_issue(&self, n: u64) -> Result<Option<Issue>, AdapterError> {
        match self
            .client
            .get_json::<Value>(&format!("{}/issues/{n}", self.base()))
        {
            Ok(v) => self.decode_issue(v).map(Some),
            Err(e) if is_gone(&e) => Ok(None),
            Err(e) => Err(self.map(&e)),
        }
    }

    /// Every issue (and PR) in `state`, oldest first.
    pub fn list_issues(&self, state: &str) -> Result<Vec<Issue>, AdapterError> {
        let path = format!(
            "{}/issues?state={state}&sort=created&direction=asc&per_page=100",
            self.base()
        );
        let page = self
            .client
            .paginate(&path, None)
            .map_err(|e| self.map(&e))?;
        page.items
            .into_iter()
            .map(|v| self.decode_issue(v))
            .collect()
    }

    pub fn create_issue(&self, body: Value) -> Result<Issue, AdapterError> {
        let v: Value = self
            .client
            .send_json(Method::Post, &format!("{}/issues", self.base()), body)
            .map_err(|e| self.map(&e))?;
        self.decode_issue(v)
    }

    /// `PATCH /issues/{n}`; 404/410 → `-32001`.
    pub fn patch_issue(&self, n: u64, body: Value) -> Result<Issue, AdapterError> {
        match self.client.send_json::<Value>(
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
        match self.client.get_json::<Value>(&self.label_path(name)) {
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
            .client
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
        self.client.get_json(&self.base())
    }

    /// The last 100 reopen/label events, in chronological order.
    pub fn reopen_timeline(&self, n: u64) -> Result<Vec<TimelineNode>, AdapterError> {
        let vars = json!({
            "owner": self.slug.owner(),
            "name": self.slug.name(),
            "number": n,
        });
        let data = self
            .client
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
}
