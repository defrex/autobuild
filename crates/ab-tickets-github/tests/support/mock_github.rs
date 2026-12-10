//! An offline, stateful mock of the GitHub REST/GraphQL surface the adapter
//! uses. [`MockRepo::handle`] is pure; it backs both an in-process
//! `FakeGitHubTransport` ([`fake_transport`]) and a real loopback axum server
//! ([`MockServer`]) for end-to-end tests of the binary.
//!
//! Every non-forced `200` GET carries a weak `ETag` derived from the body and
//! a per-path salt ([`MockRepo::bump_etag`]); a matching `If-None-Match`
//! answers `304` with an empty body.

#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use ab_github::RawResponse;
use ab_github::testing::FakeGitHubTransport;
use serde_json::{Value, json};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ev {
    Reopened,
    Labeled(String),
}

/// An issue address: `repo: None` is the mock's own repository, otherwise
/// `owner/name` of a foreign repository.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Key {
    pub repo: Option<String>,
    pub number: u64,
}

pub fn local(number: u64) -> Key {
    Key { repo: None, number }
}

pub fn foreign(repo: &str, number: u64) -> Key {
    Key {
        repo: Some(repo.to_string()),
        number,
    }
}

#[derive(Clone, Debug)]
pub struct MockIssue {
    pub number: u64,
    /// `None` = the mock's own repository.
    pub repo: Option<String>,
    pub id: u64,
    pub assignees: Vec<String>,
    pub parent: Option<Key>,
    pub blocked_by: Vec<Key>,
    /// Drop `repository_url` from the JSON.
    pub omit_repository_url: bool,
    /// Drop `repository_url`, `url` and `html_url` from the JSON.
    pub omit_all_repo_urls: bool,
    /// Report this `sub_issues_summary.total` instead of the real count.
    pub sub_total_override: Option<u64>,
    pub title: String,
    pub body: Option<String>,
    pub state: String,
    pub state_reason: Option<String>,
    pub labels: Vec<String>,
    pub is_pr: bool,
    pub created_at: String,
    pub updated_at: String,
    pub timeline: Vec<Ev>,
}

#[derive(Clone, Debug)]
pub struct Logged {
    pub method: String,
    pub path: String,
    pub query: String,
    pub body: Option<Value>,
    /// The request's `If-None-Match`.
    pub if_none_match: Option<String>,
    /// The response status.
    pub status: u16,
    /// For `POST /graphql`, the operation: [`OP_ISSUE_LIST`] or
    /// [`OP_TIMELINE`] (empty for REST).
    pub op: &'static str,
    /// When the request was handled.
    pub at: Instant,
}

#[derive(Clone, Debug)]
pub struct Forced {
    pub method: String,
    pub path_contains: String,
    /// 1-based index among matching requests; 0 = every matching request.
    pub nth: usize,
    pub status: u16,
    pub headers: Vec<(String, String)>,
    /// Match the path exactly instead of by substring.
    pub exact: bool,
    /// The reply body (default `{"message": "forced <status>"}`).
    pub body: Option<Value>,
    hits: usize,
}

/// The adapter's issues-only listing (`query AbIssueList`).
pub const OP_ISSUE_LIST: &str = "AbIssueList";
/// Every other GraphQL query (the reopen timeline).
pub const OP_TIMELINE: &str = "timeline";

/// The GraphQL operation of a `/graphql` request body.
fn graphql_op(body: Option<&Value>) -> &'static str {
    let query = body
        .and_then(|b| b.get("query"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if query.contains("query AbIssueList") {
        OP_ISSUE_LIST
    } else {
        OP_TIMELINE
    }
}

/// A request hook run before the mock handles a request (outside its lock).
pub type Hook = Arc<dyn Fn(&str, &str) + Send + Sync>;

#[derive(Debug, Default)]
struct GateState {
    armed: bool,
    held: bool,
    released: bool,
}

/// Holds the first matching request until [`HoldGate::release`] (bounded:
/// a held request proceeds after 30s so a failing test cannot hang).
pub struct HoldGate {
    method: String,
    path_contains: String,
    st: Mutex<GateState>,
    cv: Condvar,
}

impl HoldGate {
    fn hold_if_match(&self, method: &str, path: &str) {
        let mut st = self.st.lock().unwrap();
        if !(st.armed && method == self.method && path.contains(&self.path_contains)) {
            return;
        }
        st.armed = false;
        st.held = true;
        self.cv.notify_all();
        let _ = self
            .cv
            .wait_timeout_while(st, Duration::from_secs(30), |s| !s.released)
            .unwrap();
    }

    /// Waits until a request is held; false on timeout.
    pub fn wait_held(&self, timeout: Duration) -> bool {
        let st = self.st.lock().unwrap();
        let (st, _) = self
            .cv
            .wait_timeout_while(st, timeout, |s| !s.held)
            .unwrap();
        st.held
    }

    pub fn release(&self) {
        self.st.lock().unwrap().released = true;
        self.cv.notify_all();
    }
}

#[derive(Clone, Debug)]
pub struct MockReply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    /// Sent as JSON, except for a 204 (empty body).
    pub body: Value,
}

fn reply(status: u16, body: Value) -> MockReply {
    MockReply {
        status,
        headers: Vec::new(),
        body,
    }
}

fn not_found() -> MockReply {
    reply(404, json!({"message": "Not Found"}))
}

pub struct MockRepo {
    pub owner: String,
    pub name: String,
    pub issues: BTreeMap<u64, MockIssue>,
    pub next_number: u64,
    pub labels: Vec<String>,
    pub has_issues: bool,
    pub permissions: Option<Value>,
    /// Accept label writes but keep the old labels (insufficient role).
    pub drop_label_writes: bool,
    /// Strip all labels when an issue is closed.
    pub drop_labels_on_close: bool,
    /// `POST /labels` registers the label but answers 422 (a racing creator).
    pub label_create_race: bool,
    pub forced: Vec<Forced>,
    pub log: Vec<Logged>,
    /// Issues of other repositories (blockers, parents, children).
    pub foreign: BTreeMap<(String, u64), MockIssue>,
    /// `GET /user` login; `None` answers 404.
    pub viewer: Option<String>,
    /// Logins `GET /assignees/{login}` accepts (case-insensitive).
    pub assignable: Vec<String>,
    /// Accept assignee writes but ignore them, keeping the issue's existing
    /// assignees (GitHub's silent drop for under-privileged tokens).
    pub drop_assignee_writes: bool,
    /// Dependency POST registers the edge but answers 422.
    pub dependency_post_race: bool,
    /// Sub-issue POST sets the parent but answers 422.
    pub sub_issue_post_race: bool,
    /// `POST /labels` registers this spelling instead and answers 422.
    pub race_label: Option<String>,
    /// Per-path ETag salts ([`Self::bump_etag`]).
    pub etag_salt: HashMap<String, u64>,
    /// Paths answered without an `ETag` (never conditional).
    pub no_etag: Vec<String>,
    /// Open issues the listing omits (GitHub's listing lag).
    pub listing_hidden: Vec<u64>,
    /// Issues the listing serves from a frozen copy (a listing that lags
    /// the issue detail).
    pub listing_frozen: BTreeMap<u64, MockIssue>,
    /// Run (in order, outside the mock lock) before each in-process request.
    pub hooks: Vec<Hook>,
    /// The listing ignores `labels=` (a server-side filter race), so the
    /// adapter's own scope check is exercised.
    pub ignore_label_filter: bool,
    /// Canned replies for `AbIssueList` requests, consumed one per request
    /// (FIFO) before the real handler.
    pub issue_list_replies: VecDeque<MockReply>,
    /// Every `AbIssueList` page claims another page with a fresh cursor.
    pub issue_list_endless: bool,
    /// Re-emits issue `.0` on the second `AbIssueList` page with labels
    /// `.1` (a repeated node whose later copy differs).
    pub issue_list_repeat: Option<(u64, Vec<String>)>,
    /// `(issue, blocker)`: the issue's `AbIssueList` `blockedBy` connection
    /// serves that blocker as a `null` node (one the token cannot see).
    pub null_blocker_nodes: Vec<(u64, Key)>,
    next_foreign_id: u64,
    tick: u64,
    last_forced: bool,
}

fn ci_contains(list: &[String], name: &str) -> bool {
    list.iter().any(|l| l.eq_ignore_ascii_case(name))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(b) = u8::from_str_radix(&s[i + 1..i + 3], 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Splits a search query on whitespace, keeping `"quoted strings"` (also
/// after a qualifier such as `label:"a b"`) in one token.
fn search_tokens(q: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    for c in q.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                cur.push(c);
            }
            c if c.is_whitespace() && !quoted => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// The names in a `label:` qualifier's value: `"a"` or `"a","b",…` (commas
/// outside quotes separate alternatives).
fn label_alternatives(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    for c in value.chars() {
        match c {
            '"' => quoted = !quoted,
            ',' if !quoted => out.push(std::mem::take(&mut cur)),
            c => cur.push(c),
        }
    }
    out.push(cur);
    out
}

fn query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v)
}

impl MockRepo {
    pub fn new() -> Self {
        Self {
            owner: "octo".into(),
            name: "widgets".into(),
            issues: BTreeMap::new(),
            next_number: 1,
            labels: Vec::new(),
            has_issues: true,
            permissions: Some(json!({
                "admin": false, "maintain": false, "push": true, "triage": true, "pull": true
            })),
            drop_label_writes: false,
            drop_labels_on_close: false,
            label_create_race: false,
            forced: Vec::new(),
            log: Vec::new(),
            foreign: BTreeMap::new(),
            viewer: Some("octocat".into()),
            assignable: vec!["octocat".into()],
            drop_assignee_writes: false,
            dependency_post_race: false,
            sub_issue_post_race: false,
            race_label: None,
            etag_salt: HashMap::new(),
            no_etag: Vec::new(),
            listing_hidden: Vec::new(),
            listing_frozen: BTreeMap::new(),
            hooks: Vec::new(),
            ignore_label_filter: false,
            issue_list_replies: VecDeque::new(),
            issue_list_endless: false,
            issue_list_repeat: None,
            null_blocker_nodes: Vec::new(),
            next_foreign_id: 900_001,
            tick: 0,
            last_forced: false,
        }
    }

    /// Changes `path`'s ETag without changing its body: a revision that is
    /// invisible in the listing fields.
    /// Freezes issue `n` as the listing currently shows it.
    pub fn freeze_listing(&mut self, n: u64) {
        let copy = self.issue(n).clone();
        self.listing_frozen.insert(n, copy);
    }

    pub fn bump_etag(&mut self, path: &str) {
        *self.etag_salt.entry(path.to_string()).or_default() += 1;
    }

    /// The weak ETag the mock sends for `path` with `body`.
    pub fn etag_for(&self, path: &str, body: &Value) -> String {
        let mut h = DefaultHasher::new();
        body.to_string().hash(&mut h);
        self.etag_salt.get(path).copied().unwrap_or(0).hash(&mut h);
        format!("W/\"{:016x}\"", h.finish())
    }

    /// The ETag `GET /issues/{n}` currently carries.
    pub fn issue_etag(&self, n: u64) -> String {
        let path = format!("/repos/{}/{}/issues/{n}", self.owner, self.name);
        self.etag_for(&path, &self.issue_json(&self.issues[&n]))
    }

    /// Requests that would cost GitHub primary rate-limit points: every
    /// response except a `304 Not Modified` (GraphQL included).
    pub fn points(&self) -> usize {
        self.log.iter().filter(|l| l.status != 304).count()
    }

    /// GraphQL reopen-timeline requests so far (not the issue listing).
    pub fn timeline_graphql_calls(&self) -> usize {
        self.log.iter().filter(|l| l.op == OP_TIMELINE).count()
    }

    /// GraphQL `AbIssueList` (issues-only listing) requests so far.
    pub fn issue_list_graphql_calls(&self) -> usize {
        self.log.iter().filter(|l| l.op == OP_ISSUE_LIST).count()
    }

    /// Logged `AbIssueList` requests' `variables`, in order.
    pub fn issue_list_variables(&self) -> Vec<Value> {
        self.log
            .iter()
            .filter(|l| l.op == OP_ISSUE_LIST)
            .map(|l| {
                l.body
                    .as_ref()
                    .and_then(|b| b.get("variables"))
                    .cloned()
                    .unwrap_or(Value::Null)
            })
            .collect()
    }

    /// Queues a canned reply for the next `AbIssueList` request.
    pub fn queue_issue_list_reply(&mut self, status: u16, body: Value) {
        self.issue_list_replies.push_back(reply(status, body));
    }

    /// Queues a canned reply with headers for the next `AbIssueList` request.
    pub fn queue_issue_list_reply_with(&mut self, r: MockReply) {
        self.issue_list_replies.push_back(r);
    }

    /// Registers every label Autobuild manages under the default
    /// configuration (state labels, priorities, `node`), so validation
    /// reports none missing.
    pub fn seed_managed_labels(&mut self) {
        let names: Vec<String> = [
            "autobuild:icebox",
            "autobuild:ready",
            "autobuild:in-progress",
            "priority:urgent",
            "priority:high",
            "priority:low",
            "node",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        self.register_labels(&names);
    }

    /// Registers labels (in creation order) without applying them.
    pub fn create_labels(&mut self, names: &[&str]) {
        let names: Vec<String> = names.iter().map(|s| s.to_string()).collect();
        self.register_labels(&names);
    }

    /// Registers a hook run before each in-process (`fake_transport`) request.
    pub fn add_hook(&mut self, hook: impl Fn(&str, &str) + Send + Sync + 'static) {
        self.hooks.push(Arc::new(hook));
    }

    /// Holds the first in-process request matching `method` and a path
    /// containing `path_contains` until the gate is released.
    pub fn add_gate(&mut self, method: &str, path_contains: &str) -> Arc<HoldGate> {
        let gate = Arc::new(HoldGate {
            method: method.into(),
            path_contains: path_contains.into(),
            st: Mutex::new(GateState {
                armed: true,
                ..GateState::default()
            }),
            cv: Condvar::new(),
        });
        let g = gate.clone();
        self.add_hook(move |m, p| g.hold_if_match(m, p));
        gate
    }

    /// Forces `status` with `headers` and `body` for the `nth` matching
    /// request (0 = every one).
    pub fn force_reply(
        &mut self,
        method: &str,
        path_contains: &str,
        nth: usize,
        status: u16,
        headers: Vec<(String, String)>,
        body: Value,
    ) {
        self.force_with_headers(method, path_contains, nth, status, headers);
        self.forced.last_mut().unwrap().body = Some(body);
    }

    fn now(&mut self) -> String {
        self.tick += 1;
        let t = self.tick;
        format!(
            "2026-01-01T{:02}:{:02}:{:02}Z",
            (t / 3600) % 24,
            (t / 60) % 60,
            t % 60
        )
    }

    fn register_labels(&mut self, names: &[String]) {
        for n in names {
            if !ci_contains(&self.labels, n) {
                self.labels.push(n.clone());
            }
        }
    }

    /// Seeds an issue with an explicit timeline; labels are registered.
    pub fn add_issue_with(
        &mut self,
        title: &str,
        state: &str,
        state_reason: Option<&str>,
        labels: &[&str],
        timeline: Vec<Ev>,
    ) -> u64 {
        let n = self.next_number;
        self.next_number += 1;
        let labels: Vec<String> = labels.iter().map(|s| s.to_string()).collect();
        self.register_labels(&labels);
        let now = self.now();
        self.issues.insert(
            n,
            MockIssue {
                number: n,
                repo: None,
                id: 1000 + n,
                assignees: Vec::new(),
                parent: None,
                blocked_by: Vec::new(),
                omit_repository_url: false,
                omit_all_repo_urls: false,
                sub_total_override: None,
                title: title.into(),
                body: Some(format!("body of {title}")),
                state: state.into(),
                state_reason: state_reason.map(Into::into),
                labels,
                is_pr: false,
                created_at: now.clone(),
                updated_at: now,
                timeline,
            },
        );
        n
    }

    /// An open issue whose labels were applied at creation.
    pub fn add_open(&mut self, title: &str, labels: &[&str]) -> u64 {
        let tl = labels.iter().map(|l| Ev::Labeled(l.to_string())).collect();
        self.add_issue_with(title, "open", None, labels, tl)
    }

    pub fn add_closed(&mut self, title: &str, reason: Option<&str>, labels: &[&str]) -> u64 {
        let tl = labels.iter().map(|l| Ev::Labeled(l.to_string())).collect();
        self.add_issue_with(title, "closed", reason, labels, tl)
    }

    pub fn add_pr(&mut self, title: &str) -> u64 {
        let n = self.add_open(title, &[]);
        self.issues.get_mut(&n).unwrap().is_pr = true;
        n
    }

    pub fn issue(&self, n: u64) -> &MockIssue {
        &self.issues[&n]
    }

    pub fn issue_mut(&mut self, n: u64) -> &mut MockIssue {
        self.issues.get_mut(&n).unwrap()
    }

    pub fn get(&self, k: &Key) -> Option<&MockIssue> {
        match &k.repo {
            None => self.issues.get(&k.number),
            Some(r) => self.foreign.get(&(r.clone(), k.number)),
        }
    }

    pub fn get_mut(&mut self, k: &Key) -> Option<&mut MockIssue> {
        match &k.repo {
            None => self.issues.get_mut(&k.number),
            Some(r) => self.foreign.get_mut(&(r.clone(), k.number)),
        }
    }

    fn key_of(i: &MockIssue) -> Key {
        Key {
            repo: i.repo.clone(),
            number: i.number,
        }
    }

    fn all(&self) -> impl Iterator<Item = &MockIssue> {
        self.issues.values().chain(self.foreign.values())
    }

    pub fn key_by_id(&self, id: u64) -> Option<Key> {
        self.all().find(|i| i.id == id).map(Self::key_of)
    }

    /// An open issue carrying the `node` label (plus `labels`).
    pub fn add_node(&mut self, title: &str, labels: &[&str]) -> u64 {
        let mut all: Vec<&str> = labels.to_vec();
        all.push("node");
        self.add_open(title, &all)
    }

    /// Sets a parent without any validation (also builds cycles).
    pub fn set_parent_key(&mut self, child: Key, parent: Key) {
        self.get_mut(&child).unwrap().parent = Some(parent);
    }

    pub fn set_parent(&mut self, child: u64, parent: u64) {
        self.set_parent_key(local(child), local(parent));
    }

    pub fn add_blocker_edge(&mut self, n: u64, blocker: Key) {
        self.issue_mut(n).blocked_by.push(blocker);
    }

    pub fn assign(&mut self, n: u64, logins: &[&str]) {
        self.issue_mut(n).assignees = logins.iter().map(|s| s.to_string()).collect();
    }

    /// An issue in another repository (`repo` = `owner/name`).
    pub fn add_foreign(
        &mut self,
        repo: &str,
        number: u64,
        title: &str,
        state: &str,
        reason: Option<&str>,
    ) -> Key {
        let now = self.now();
        let id = self.next_foreign_id;
        self.next_foreign_id += 1;
        self.foreign.insert(
            (repo.to_string(), number),
            MockIssue {
                number,
                repo: Some(repo.to_string()),
                id,
                assignees: Vec::new(),
                parent: None,
                blocked_by: Vec::new(),
                omit_repository_url: false,
                omit_all_repo_urls: false,
                sub_total_override: None,
                title: title.into(),
                body: None,
                state: state.into(),
                state_reason: reason.map(Into::into),
                labels: Vec::new(),
                is_pr: false,
                created_at: now.clone(),
                updated_at: now,
                timeline: Vec::new(),
            },
        );
        foreign(repo, number)
    }

    fn children_of(&self, k: &Key) -> Vec<&MockIssue> {
        self.all()
            .filter(|i| i.parent.as_ref() == Some(k))
            .collect()
    }

    /// Requests as `METHOD path`, with the repository prefix stripped.
    pub fn request_log(&self) -> Vec<String> {
        let prefix = format!("/repos/{}/{}", self.owner, self.name);
        self.log
            .iter()
            .map(|l| {
                let p = l.path.strip_prefix(&prefix).unwrap_or(&l.path);
                format!("{} {}", l.method, if p.is_empty() { "/" } else { p })
            })
            .collect()
    }

    /// Whether any logged request is exactly `METHOD path` (prefix stripped).
    pub fn logged(&self, entry: &str) -> bool {
        self.request_log().iter().any(|l| l == entry)
    }

    pub fn force(&mut self, method: &str, path_contains: &str, nth: usize, status: u16) {
        self.force_with_headers(method, path_contains, nth, status, Vec::new());
    }

    pub fn force_with_headers(
        &mut self,
        method: &str,
        path_contains: &str,
        nth: usize,
        status: u16,
        headers: Vec<(String, String)>,
    ) {
        self.forced.push(Forced {
            method: method.into(),
            path_contains: path_contains.into(),
            nth,
            status,
            headers,
            exact: false,
            body: None,
            hits: 0,
        });
    }

    /// Forces `status` for requests whose path is exactly `path`.
    pub fn force_exact(&mut self, method: &str, path: &str, nth: usize, status: u16) {
        self.force(method, path, nth, status);
        self.forced.last_mut().unwrap().exact = true;
    }

    /// Logged requests with this method whose path contains `needle`.
    pub fn requests(&self, method: &str, needle: &str) -> Vec<Logged> {
        self.log
            .iter()
            .filter(|l| l.method == method && l.path.contains(needle))
            .cloned()
            .collect()
    }

    /// Every logged `GET /search/issues` as `(decoded q, per_page)`.
    pub fn search_requests(&self) -> Vec<(String, u32)> {
        self.requests("GET", "/search/issues")
            .iter()
            .map(|l| {
                let q = query_param(&l.query, "q")
                    .map(percent_decode)
                    .unwrap_or_default();
                let per_page = query_param(&l.query, "per_page")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                (q, per_page)
            })
            .collect()
    }

    /// Issue `n`'s REST representation (a forced reply item).
    pub fn issue_value(&self, n: u64) -> Value {
        self.issue_json(&self.issues[&n])
    }

    /// Every write (POST/PATCH/DELETE) other than GraphQL queries.
    pub fn writes(&self) -> Vec<Logged> {
        self.log
            .iter()
            .filter(|l| {
                matches!(l.method.as_str(), "POST" | "PATCH" | "DELETE") && l.path != "/graphql"
            })
            .cloned()
            .collect()
    }

    fn repo_name(&self, k: &Key) -> String {
        k.repo
            .clone()
            .unwrap_or_else(|| format!("{}/{}", self.owner, self.name))
    }

    pub fn api_url(&self, k: &Key) -> String {
        format!(
            "https://api.github.com/repos/{}/issues/{}",
            self.repo_name(k),
            k.number
        )
    }

    /// Issue `n`'s REST representation with `labels` substituted (a forced
    /// reply body for a response GitHub might send).
    pub fn issue_value_with_labels(&self, n: u64, labels: &[&str]) -> Value {
        let mut v = self.issue_json(&self.issues[&n]);
        v["labels"] = labels
            .iter()
            .map(|l| json!({"name": l, "color": "ededed"}))
            .collect();
        v
    }

    /// `i`'s labels in the order GitHub serves them on both REST and GraphQL
    /// (`labels(orderBy: CREATED_AT ASC)`): repository label-creation order,
    /// whatever order they were applied in. Labels the registry does not know
    /// (never the case for seeded issues) keep their applied order, last.
    pub fn ordered_labels(&self, i: &MockIssue) -> Vec<String> {
        let mut out = i.labels.clone();
        out.sort_by_key(|l| {
            self.labels
                .iter()
                .position(|r| r.eq_ignore_ascii_case(l))
                .unwrap_or(usize::MAX)
        });
        out
    }

    fn issue_json(&self, i: &MockIssue) -> Value {
        let key = Self::key_of(i);
        let repo = self.repo_name(&key);
        let children = self.children_of(&key);
        let blockers: Vec<&MockIssue> = i.blocked_by.iter().filter_map(|k| self.get(k)).collect();
        let open_blockers = blockers.iter().filter(|b| b.state == "open").count();
        let mut v = json!({
            "id": i.id,
            "number": i.number,
            "title": i.title,
            "body": i.body,
            "state": i.state,
            "state_reason": i.state_reason,
            "labels": self.ordered_labels(i).iter().map(|n| json!({"name": n, "color": "ededed"})).collect::<Vec<_>>(),
            "assignees": i.assignees.iter().map(|l| json!({"login": l})).collect::<Vec<_>>(),
            "html_url": format!("https://github.com/{repo}/issues/{}", i.number),
            "url": self.api_url(&key),
            "repository_url": format!("https://api.github.com/repos/{repo}"),
            "parent_issue_url": i.parent.as_ref().map(|p| self.api_url(p)),
            "sub_issues_summary": {
                "total": i.sub_total_override.unwrap_or(children.len() as u64),
                "completed": children.iter().filter(|c| c.state == "closed").count(),
                "percent_completed": 0,
            },
            "issue_dependencies_summary": {
                "blocked_by": open_blockers,
                "total_blocked_by": blockers.len(),
                "blocking": 0,
                "total_blocking": 0,
            },
            "created_at": i.created_at,
            "updated_at": i.updated_at,
        });
        if i.omit_repository_url || i.omit_all_repo_urls {
            v.as_object_mut().unwrap().remove("repository_url");
        }
        if i.omit_all_repo_urls {
            let o = v.as_object_mut().unwrap();
            o.remove("url");
            o.remove("html_url");
        }
        if i.is_pr {
            v["pull_request"] = json!({"url": "https://api.github.com/pulls/x"});
        }
        v
    }

    /// Handles one unconditional request. `base` is the origin
    /// (`http://127.0.0.1:N`).
    pub fn handle(
        &mut self,
        method: &str,
        base: &str,
        path_and_query: &str,
        body: Option<Value>,
    ) -> MockReply {
        self.handle_conditional(method, base, path_and_query, body, None)
    }

    /// Handles one request, answering `304` when `if_none_match` matches.
    pub fn handle_conditional(
        &mut self,
        method: &str,
        base: &str,
        path_and_query: &str,
        body: Option<Value>,
        if_none_match: Option<&str>,
    ) -> MockReply {
        let path = path_and_query
            .split_once('?')
            .map_or(path_and_query, |(p, _)| p)
            .to_string();
        let mut r = self.handle_inner(method, base, path_and_query, body);
        if method == "GET" && r.status == 200 && !self.last_forced && !self.no_etag.contains(&path)
        {
            let etag = self.etag_for(&path, &r.body);
            if if_none_match == Some(etag.as_str()) {
                r = MockReply {
                    status: 304,
                    headers: Vec::new(),
                    body: Value::Null,
                };
            }
            r.headers.push(("etag".into(), etag));
        }
        let logged = self.log.last_mut().unwrap();
        logged.if_none_match = if_none_match.map(str::to_string);
        logged.status = r.status;
        r
    }

    fn handle_inner(
        &mut self,
        method: &str,
        base: &str,
        path_and_query: &str,
        body: Option<Value>,
    ) -> MockReply {
        let (path, query) = path_and_query
            .split_once('?')
            .unwrap_or((path_and_query, ""));
        self.log.push(Logged {
            method: method.into(),
            path: path.into(),
            query: query.into(),
            body: body.clone(),
            if_none_match: None,
            status: 0,
            at: Instant::now(),
            op: if path == "/graphql" {
                graphql_op(body.as_ref())
            } else {
                ""
            },
        });
        self.last_forced = false;
        for f in &mut self.forced {
            let matches = if f.exact {
                path == f.path_contains
            } else {
                path.contains(&f.path_contains)
            };
            if f.method == method && matches {
                f.hits += 1;
                if f.nth == 0 || f.hits == f.nth {
                    self.last_forced = true;
                    return MockReply {
                        status: f.status,
                        headers: f.headers.clone(),
                        body: f
                            .body
                            .clone()
                            .unwrap_or_else(|| json!({"message": format!("forced {}", f.status)})),
                    };
                }
            }
        }

        if path == "/graphql" && method == "POST" {
            let body = body.unwrap_or(Value::Null);
            if graphql_op(Some(&body)) == OP_ISSUE_LIST {
                if let Some(r) = self.issue_list_replies.pop_front() {
                    self.last_forced = true;
                    return r;
                }
                return self.graphql_issue_list(&body);
            }
            return self.graphql(body);
        }
        if path == "/user" && method == "GET" {
            return match &self.viewer {
                Some(login) => reply(200, json!({"login": login})),
                None => not_found(),
            };
        }
        if path == "/search/issues" && method == "GET" {
            return self.search(query);
        }
        let prefix = format!("/repos/{}/{}", self.owner, self.name);
        let Some(rest) = path.strip_prefix(&prefix) else {
            return not_found();
        };
        let segs: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
        match (method, segs.as_slice()) {
            ("GET", []) => {
                let mut v = json!({
                    "full_name": format!("{}/{}", self.owner, self.name),
                    "has_issues": self.has_issues,
                });
                if let Some(p) = &self.permissions {
                    v["permissions"] = p.clone();
                }
                reply(200, v)
            }
            ("GET", ["issues"]) => self.list(base, path, query),
            ("POST", ["issues"]) => self.create(body.unwrap_or(Value::Null)),
            ("GET", ["issues", n]) => match n.parse::<u64>().ok().and_then(|n| self.issues.get(&n))
            {
                Some(i) => reply(200, self.issue_json(i)),
                None => not_found(),
            },
            ("PATCH", ["issues", n]) => match n.parse::<u64>() {
                Ok(n) if self.issues.contains_key(&n) => self.patch(n, body.unwrap_or(Value::Null)),
                _ => not_found(),
            },
            ("GET", ["assignees", login]) => {
                let login = percent_decode(login);
                if ci_contains(&self.assignable, &login) {
                    reply(204, Value::Null)
                } else {
                    not_found()
                }
            }
            ("GET", ["issues", n, "dependencies", "blocked_by"]) => {
                match n.parse::<u64>().ok().and_then(|n| self.issues.get(&n)) {
                    Some(i) => {
                        let items: Vec<Value> = i
                            .blocked_by
                            .iter()
                            .filter_map(|k| self.get(k))
                            .map(|b| self.issue_json(b))
                            .collect();
                        self.page(base, path, query, items)
                    }
                    None => not_found(),
                }
            }
            ("POST", ["issues", n, "dependencies", "blocked_by"]) => match n.parse::<u64>() {
                Ok(n) if self.issues.contains_key(&n) => {
                    self.add_dependency(n, body.unwrap_or(Value::Null))
                }
                _ => not_found(),
            },
            ("DELETE", ["issues", n, "dependencies", "blocked_by", id]) => {
                match (n.parse::<u64>(), id.parse::<u64>()) {
                    (Ok(n), Ok(id)) if self.issues.contains_key(&n) => {
                        let Some(pos) = self.issues[&n]
                            .blocked_by
                            .iter()
                            .position(|k| self.get(k).is_some_and(|b| b.id == id))
                        else {
                            return not_found();
                        };
                        self.issue_mut(n).blocked_by.remove(pos);
                        reply(200, self.issue_json(&self.issues[&n]))
                    }
                    _ => not_found(),
                }
            }
            ("GET", ["issues", n, "sub_issues"]) => {
                match n
                    .parse::<u64>()
                    .ok()
                    .filter(|n| self.issues.contains_key(n))
                {
                    Some(n) => {
                        let items: Vec<Value> = self
                            .children_of(&local(n))
                            .into_iter()
                            .map(|c| self.issue_json(c))
                            .collect();
                        self.page(base, path, query, items)
                    }
                    None => not_found(),
                }
            }
            ("POST", ["issues", n, "sub_issues"]) => match n.parse::<u64>() {
                Ok(n) if self.issues.contains_key(&n) => {
                    self.add_sub_issue(n, body.unwrap_or(Value::Null))
                }
                _ => not_found(),
            },
            ("DELETE", ["issues", n, "sub_issue"]) => match n.parse::<u64>() {
                Ok(p) if self.issues.contains_key(&p) => {
                    let id = body
                        .as_ref()
                        .and_then(|b| b.get("sub_issue_id"))
                        .and_then(Value::as_u64);
                    let Some(child) = id.and_then(|id| self.key_by_id(id)) else {
                        return not_found();
                    };
                    if self.get(&child).unwrap().parent != Some(local(p)) {
                        return not_found();
                    }
                    self.get_mut(&child).unwrap().parent = None;
                    reply(200, self.issue_json(self.get(&child).unwrap()))
                }
                _ => not_found(),
            },
            ("GET", ["labels"]) => {
                let all: Vec<Value> = self
                    .labels
                    .iter()
                    .map(|n| json!({"name": n, "color": "ededed"}))
                    .collect();
                self.page(base, path, query, all)
            }
            ("GET", ["labels", name]) => {
                let name = percent_decode(name);
                match self.labels.iter().find(|l| l.eq_ignore_ascii_case(&name)) {
                    Some(l) => reply(200, json!({"name": l})),
                    None => not_found(),
                }
            }
            ("POST", ["labels"]) => {
                let name = body
                    .as_ref()
                    .and_then(|b| b.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if let Some(spelling) = self.race_label.clone() {
                    self.register_labels(&[spelling]);
                    return reply(
                        422,
                        json!({"message": "Validation Failed", "errors": [{"code": "already_exists"}]}),
                    );
                }
                if self.label_create_race {
                    self.register_labels(&[name]);
                    return reply(
                        422,
                        json!({"message": "Validation Failed", "errors": [{"code": "already_exists"}]}),
                    );
                }
                if ci_contains(&self.labels, &name) {
                    return reply(422, json!({"message": "Validation Failed"}));
                }
                self.register_labels(std::slice::from_ref(&name));
                reply(201, json!({"name": name}))
            }
            _ => not_found(),
        }
    }

    fn list(&self, base: &str, path: &str, query: &str) -> MockReply {
        let state = query_param(query, "state").unwrap_or("open");
        // `labels=a,b`: every listed label is required (case-insensitive).
        let required: Vec<String> = match query_param(query, "labels") {
            Some(raw) if !self.ignore_label_filter => percent_decode(raw)
                .split(',')
                .map(str::to_lowercase)
                .collect(),
            _ => Vec::new(),
        };
        let all: Vec<Value> = self
            .issues
            .values()
            .map(|i| self.listing_frozen.get(&i.number).unwrap_or(i))
            .filter(|i| state == "all" || i.state == state)
            .filter(|i| !self.listing_hidden.contains(&i.number))
            .filter(|i| {
                required
                    .iter()
                    .all(|r| i.labels.iter().any(|l| l.to_lowercase() == *r))
            })
            .map(|i| self.issue_json(i))
            .collect();
        self.page(base, path, query, all)
    }

    /// `GET /search/issues`: a functional subset of GitHub's issue search.
    /// Honours `is:issue`, `is:open`/`is:closed`, `repo:` (must be this
    /// repository), `label:"x"`/`-label:"x"` (case-insensitive;
    /// `label:"x","y"` matches either) and free-text terms ANDed over title
    /// and body (case-insensitive). Items come back in
    /// descending issue-number order (unlike the listing), so callers that
    /// rely on rank are distinguishable from callers that sort by number.
    fn search(&self, query: &str) -> MockReply {
        let q = query_param(query, "q")
            .map(percent_decode)
            .unwrap_or_default();
        let per_page: usize = query_param(query, "per_page")
            .and_then(|v| v.parse().ok())
            .unwrap_or(30);
        let toks = search_tokens(&q);
        let me = format!("{}/{}", self.owner, self.name);
        let matched: Vec<&MockIssue> = self
            .issues
            .values()
            .rev()
            .filter(|i| {
                toks.iter().all(|t| {
                    let (neg, t) = match t.strip_prefix('-') {
                        Some(rest) => (true, rest),
                        None => (false, t.as_str()),
                    };
                    let hit = if t == "is:issue" {
                        !i.is_pr
                    } else if t == "is:open" || t == "is:closed" {
                        i.state == t[3..]
                    } else if let Some(r) = t.strip_prefix("repo:") {
                        r.eq_ignore_ascii_case(&me)
                    } else if let Some(l) = t.strip_prefix("label:") {
                        // `label:"a","b"`: any of the names (an OR).
                        label_alternatives(l)
                            .iter()
                            .any(|name| ci_contains(&i.labels, name))
                    } else {
                        let t = t.trim_matches('"').to_lowercase();
                        i.title.to_lowercase().contains(&t)
                            || i.body.as_deref().unwrap_or("").to_lowercase().contains(&t)
                    };
                    hit != neg
                })
            })
            .collect();
        let items: Vec<Value> = matched
            .iter()
            .take(per_page)
            .map(|i| self.issue_json(i))
            .collect();
        reply(
            200,
            json!({
                "total_count": matched.len(),
                "incomplete_results": false,
                "items": items,
            }),
        )
    }

    /// One `per_page`/`page` slice of `all`, with a `rel="next"` link.
    fn page(&self, base: &str, path: &str, query: &str, all: Vec<Value>) -> MockReply {
        let per_page: usize = query_param(query, "per_page")
            .and_then(|v| v.parse().ok())
            .unwrap_or(30);
        let page: usize = query_param(query, "page")
            .and_then(|v| v.parse().ok())
            .unwrap_or(1);
        let start = (page - 1) * per_page;
        let total = all.len();
        let items: Vec<Value> = all.into_iter().skip(start).take(per_page).collect();
        let mut r = reply(200, Value::Array(items));
        if start + per_page < total {
            let next_query: Vec<String> = query
                .split('&')
                .filter(|kv| !kv.starts_with("page="))
                .map(str::to_string)
                .chain([format!("page={}", page + 1)])
                .collect();
            r.headers.push((
                "link".into(),
                format!("<{base}{path}?{}>; rel=\"next\"", next_query.join("&")),
            ));
        }
        r
    }

    fn body_labels(body: &Value) -> Option<Vec<String>> {
        body.get("labels").and_then(Value::as_array).map(|a| {
            a.iter()
                .filter_map(|l| {
                    l.as_str()
                        .map(str::to_string)
                        .or_else(|| l.get("name").and_then(Value::as_str).map(str::to_string))
                })
                .collect()
        })
    }

    fn create(&mut self, body: Value) -> MockReply {
        let title = body.get("title").and_then(Value::as_str).unwrap_or("");
        let mut labels = Self::body_labels(&body).unwrap_or_default();
        if self.drop_label_writes {
            labels.clear();
        }
        let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        let tl = labels.iter().map(|l| Ev::Labeled(l.clone())).collect();
        let n = self.add_issue_with(title, "open", None, &refs, tl);
        let b = body.get("body").and_then(Value::as_str).map(str::to_string);
        let assignees = self.accepted_assignees(&body);
        let issue = self.issues.get_mut(&n).unwrap();
        issue.body = b;
        if let Some(a) = assignees {
            issue.assignees = a;
        }
        reply(201, self.issue_json(&self.issues[&n]))
    }

    /// The assignees GitHub keeps from a write: assignable logins only, or
    /// `None` (the write is ignored, existing assignees kept) with
    /// `drop_assignee_writes`.
    fn accepted_assignees(&self, body: &Value) -> Option<Vec<String>> {
        let sent = body.get("assignees").and_then(Value::as_array)?;
        if self.drop_assignee_writes {
            return None;
        }
        Some(
            sent.iter()
                .filter_map(Value::as_str)
                .filter(|l| ci_contains(&self.assignable, l))
                .map(str::to_string)
                .collect(),
        )
    }

    fn add_dependency(&mut self, n: u64, body: Value) -> MockReply {
        let unprocessable = |m: &str| reply(422, json!({"message": m}));
        let Some(blocker) = body
            .get("issue_id")
            .and_then(Value::as_u64)
            .and_then(|id| self.key_by_id(id))
        else {
            return unprocessable("Validation Failed: unknown issue");
        };
        if blocker == local(n) {
            return unprocessable("Validation Failed: an issue cannot block itself");
        }
        if self.issues[&n].blocked_by.contains(&blocker) {
            return unprocessable("Validation Failed: dependency already exists");
        }
        self.issue_mut(n).blocked_by.push(blocker);
        if self.dependency_post_race {
            return unprocessable("Validation Failed: dependency already exists");
        }
        reply(201, self.issue_json(&self.issues[&n]))
    }

    fn add_sub_issue(&mut self, p: u64, body: Value) -> MockReply {
        let unprocessable = |m: &str| reply(422, json!({"message": m}));
        let Some(child) = body
            .get("sub_issue_id")
            .and_then(Value::as_u64)
            .and_then(|id| self.key_by_id(id))
        else {
            return unprocessable("Validation Failed: unknown issue");
        };
        let replace = body
            .get("replace_parent")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let parent = local(p);
        if child == parent {
            return unprocessable("Validation Failed: an issue cannot be its own sub-issue");
        }
        let cur = self.get(&child).unwrap().parent.clone();
        if cur.as_ref() == Some(&parent) {
            return unprocessable("Validation Failed: already a sub-issue");
        }
        if cur.is_some() && !replace {
            return unprocessable("Validation Failed: issue already has a parent");
        }
        // Cycle and depth (GitHub nests at most 8 levels).
        let mut up = Some(parent.clone());
        let mut depth = 0;
        while let Some(k) = up {
            if k == child {
                return unprocessable("Validation Failed: cycle");
            }
            depth += 1;
            if depth >= 8 {
                return unprocessable("Validation Failed: nesting too deep");
            }
            up = self.get(&k).and_then(|i| i.parent.clone());
        }
        self.get_mut(&child).unwrap().parent = Some(parent);
        if self.sub_issue_post_race {
            return unprocessable("Validation Failed: already a sub-issue");
        }
        reply(201, self.issue_json(&self.issues[&p]))
    }

    fn patch(&mut self, n: u64, body: Value) -> MockReply {
        let now = self.now();
        let drop_writes = self.drop_label_writes;
        let drop_on_close = self.drop_labels_on_close;
        let new_labels = Self::body_labels(&body);
        let assignees = self.accepted_assignees(&body);
        if let Some(l) = &new_labels
            && !drop_writes
        {
            self.register_labels(l);
        }
        let issue = self.issues.get_mut(&n).unwrap();
        let mut closing = false;
        match body.get("state").and_then(Value::as_str) {
            Some("open") if issue.state == "closed" => {
                issue.state = "open".into();
                issue.state_reason = Some("reopened".into());
                issue.timeline.push(Ev::Reopened);
            }
            Some("closed") => {
                closing = issue.state == "open";
                issue.state = "closed".into();
                issue.state_reason = Some(
                    body.get("state_reason")
                        .and_then(Value::as_str)
                        .unwrap_or("completed")
                        .into(),
                );
            }
            _ => {}
        }
        if let Some(labels) = new_labels
            && !drop_writes
        {
            for l in &labels {
                if !ci_contains(&issue.labels, l) {
                    issue.timeline.push(Ev::Labeled(l.clone()));
                }
            }
            issue.labels = labels;
        }
        if closing && drop_on_close {
            issue.labels.clear();
        }
        if let Some(t) = body.get("title").and_then(Value::as_str) {
            issue.title = t.into();
        }
        if let Some(b) = body.get("body").and_then(Value::as_str) {
            issue.body = Some(b.into());
        }
        if let Some(a) = assignees {
            issue.assignees = a;
        }
        issue.updated_at = now;
        let issue = issue.clone();
        reply(200, self.issue_json(&issue))
    }

    /// Issue `i` as an `AbIssueList` node with the default
    /// `blockedBy(first: 20)`.
    pub fn issue_graphql_node(&self, i: &MockIssue) -> Value {
        self.issue_graphql_node_first(i, 20)
    }

    /// Issue `i` as an `AbIssueList` node, from the same source as
    /// [`Self::issue_json`] (labels in creation order on both). Its
    /// `blockedBy` connection lists up to `blockers_first` resolvable
    /// blockers in *reverse* edge order (GitHub's GraphQL order differs from
    /// REST's), honouring [`Self::null_blocker_nodes`].
    pub fn issue_graphql_node_first(&self, i: &MockIssue, blockers_first: usize) -> Value {
        let key = Self::key_of(i);
        let rest = self.issue_json(i);
        let labels = self.ordered_labels(i);
        json!({
            "number": i.number,
            "databaseId": i.id,
            "title": i.title,
            "body": i.body.clone().unwrap_or_default(),
            "state": i.state.to_uppercase(),
            "stateReason": i.state_reason.as_ref().map(|r| r.to_uppercase()),
            "createdAt": i.created_at,
            "updatedAt": i.updated_at,
            "url": format!("https://github.com/{}/issues/{}", self.repo_name(&key), i.number),
            "repository": {"nameWithOwner": self.repo_name(&key)},
            "labels": {
                "totalCount": labels.len(),
                "nodes": labels.iter().take(100).map(|n| json!({"name": n})).collect::<Vec<_>>(),
            },
            "assignees": {
                "totalCount": i.assignees.len(),
                "nodes": i.assignees.iter().take(20).map(|l| json!({"login": l})).collect::<Vec<_>>(),
            },
            "parent": i.parent.as_ref().map(|p| json!({
                "number": p.number,
                "repository": {"nameWithOwner": self.repo_name(p)},
            })),
            "subIssuesSummary": {"total": rest["sub_issues_summary"]["total"]},
            "issueDependenciesSummary": {
                "blockedBy": rest["issue_dependencies_summary"]["blocked_by"],
                "totalBlockedBy": rest["issue_dependencies_summary"]["total_blocked_by"],
            },
            "blockedBy": self.blocked_by_connection(i, blockers_first),
        })
    }

    /// The `blockedBy {totalCount nodes {…}}` connection of `i`.
    fn blocked_by_connection(&self, i: &MockIssue, first: usize) -> Value {
        let resolvable: Vec<&Key> = i
            .blocked_by
            .iter()
            .filter(|k| self.get(k).is_some())
            .collect();
        let nodes: Vec<Value> = resolvable
            .iter()
            .rev()
            .take(first)
            .map(|k| {
                if self
                    .null_blocker_nodes
                    .iter()
                    .any(|(n, b)| i.repo.is_none() && *n == i.number && b == *k)
                {
                    return Value::Null;
                }
                let b = self.get(k).unwrap();
                let repo = self.repo_name(k);
                json!({
                    "number": b.number,
                    "databaseId": b.id,
                    "state": b.state.to_uppercase(),
                    "stateReason": b.state_reason.as_ref().map(|r| r.to_uppercase()),
                    "url": format!("https://github.com/{repo}/issues/{}", b.number),
                    "repository": {"nameWithOwner": repo},
                })
            })
            .collect();
        json!({"totalCount": resolvable.len(), "nodes": nodes})
    }

    /// `query AbIssueList`: `repository.issues` over the mock's own issues
    /// (never PRs), honouring `states`, `filterBy.labels` (every label,
    /// case-insensitive, unless [`Self::ignore_label_filter`]),
    /// `listing_frozen`/`listing_hidden`, the query's `first:` and opaque
    /// `c:{offset}` cursors, in ascending creation (= number) order.
    fn graphql_issue_list(&self, body: &Value) -> MockReply {
        let vars = body.get("variables").cloned().unwrap_or(Value::Null);
        let owner = vars.get("owner").and_then(Value::as_str);
        let name = vars.get("name").and_then(Value::as_str);
        if owner != Some(self.owner.as_str()) || name != Some(self.name.as_str()) {
            return reply(
                200,
                json!({"data": {"repository": null}, "errors": [{"type": "NOT_FOUND", "path": ["repository"], "message": "Could not resolve to a Repository"}]}),
            );
        }
        let query = body.get("query").and_then(Value::as_str).unwrap_or("");
        let first: usize = query
            .split_once("issues(first: ")
            .and_then(|(_, rest)| {
                rest.split(|c: char| !c.is_ascii_digit())
                    .next()
                    .and_then(|d| d.parse().ok())
            })
            .unwrap_or(100);
        let blockers_first: usize = query
            .split_once("blockedBy(first: ")
            .and_then(|(_, rest)| {
                rest.split(|c: char| !c.is_ascii_digit())
                    .next()
                    .and_then(|d| d.parse().ok())
            })
            .unwrap_or(0);
        let offset: usize = match vars.get("cursor") {
            Some(Value::String(c)) => match c.strip_prefix("c:").and_then(|o| o.parse().ok()) {
                Some(o) => o,
                None => {
                    return reply(
                        200,
                        json!({"errors": [{"type": "INVALID_CURSOR_ARGUMENTS", "message": "bad cursor"}]}),
                    );
                }
            },
            _ => 0,
        };
        let states: Option<Vec<String>> = vars.get("states").and_then(Value::as_array).map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_lowercase)
                .collect()
        });
        let required: Vec<String> = match vars.get("labels").and_then(Value::as_array) {
            Some(a) if !self.ignore_label_filter => a
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_lowercase)
                .collect(),
            _ => Vec::new(),
        };
        let matched: Vec<&MockIssue> = self
            .issues
            .values()
            .map(|i| self.listing_frozen.get(&i.number).unwrap_or(i))
            .filter(|i| !i.is_pr)
            .filter(|i| states.as_ref().is_none_or(|s| s.contains(&i.state)))
            .filter(|i| !self.listing_hidden.contains(&i.number))
            .filter(|i| {
                required
                    .iter()
                    .all(|r| i.labels.iter().any(|l| l.to_lowercase() == *r))
            })
            .collect();
        let page: Vec<&MockIssue> = matched.iter().skip(offset).take(first).copied().collect();
        let mut nodes: Vec<Value> = page
            .iter()
            .map(|i| self.issue_graphql_node_first(i, blockers_first))
            .collect();
        if offset > 0
            && offset <= first
            && let Some((n, labels)) = &self.issue_list_repeat
            && let Some(i) = self.issues.get(n)
        {
            let mut copy = i.clone();
            copy.labels = labels.clone();
            nodes.push(self.issue_graphql_node_first(&copy, blockers_first));
        }
        let end = offset + page.len();
        let (has_next, end_cursor) = if self.issue_list_endless {
            (true, Value::String(format!("c:{}", end.max(offset + 1))))
        } else {
            (
                end < matched.len(),
                if page.is_empty() {
                    Value::Null
                } else {
                    Value::String(format!("c:{end}"))
                },
            )
        };
        reply(
            200,
            json!({"data": {"repository": {"issues": {
                "pageInfo": {"hasNextPage": has_next, "endCursor": end_cursor},
                "nodes": nodes,
            }}}}),
        )
    }

    fn graphql(&self, body: Value) -> MockReply {
        let number = body.pointer("/variables/number").and_then(Value::as_u64);
        let owner = body.pointer("/variables/owner").and_then(Value::as_str);
        let name = body.pointer("/variables/name").and_then(Value::as_str);
        if owner != Some(self.owner.as_str()) || name != Some(self.name.as_str()) {
            return reply(
                200,
                json!({"data": {"repository": null}, "errors": [{"type": "NOT_FOUND", "message": "Could not resolve to a Repository"}]}),
            );
        }
        let Some(issue) = number.and_then(|n| self.issues.get(&n)) else {
            return reply(
                200,
                json!({"data": {"repository": {"issue": null}}, "errors": [{"type": "NOT_FOUND", "message": "Could not resolve to an Issue"}]}),
            );
        };
        let skip = issue.timeline.len().saturating_sub(100);
        let nodes: Vec<Value> = issue.timeline[skip..]
            .iter()
            .map(|e| match e {
                Ev::Reopened => json!({"__typename": "ReopenedEvent"}),
                Ev::Labeled(l) => json!({"__typename": "LabeledEvent", "label": {"name": l}}),
            })
            .collect();
        reply(
            200,
            json!({"data": {"repository": {"issue": {"timelineItems": {"nodes": nodes}}}}}),
        )
    }
}

pub type Shared = Arc<Mutex<MockRepo>>;

pub fn shared(mock: MockRepo) -> Shared {
    Arc::new(Mutex::new(mock))
}

pub fn lock(s: &Shared) -> MutexGuard<'_, MockRepo> {
    s.lock().unwrap_or_else(|e| e.into_inner())
}

fn to_raw(r: MockReply) -> RawResponse {
    let mut raw = if matches!(r.status, 204 | 304) {
        RawResponse::new(r.status)
    } else {
        RawResponse::new(r.status)
            .with_header("content-type", "application/json")
            .with_body(r.body.to_string())
    };
    for (k, v) in r.headers {
        raw = raw.with_header(&k, v);
    }
    raw
}

/// A `FakeGitHubTransport` answering every request from `mock` (running
/// its hooks first, outside the mock lock).
pub fn fake_transport(mock: Shared) -> Arc<FakeGitHubTransport> {
    let t = Arc::new(FakeGitHubTransport::new());
    t.respond_with(move |req| {
        let pq = req.path_and_query().to_string();
        let base = req.url[..req.url.len() - pq.len()].to_string();
        let path = pq.split('?').next().unwrap_or(&pq).to_string();
        let hooks = lock(&mock).hooks.clone();
        for hook in hooks {
            hook(req.method.as_str(), &path);
        }
        let body = req
            .body
            .as_ref()
            .and_then(|b| serde_json::from_slice::<Value>(b).ok());
        to_raw(lock(&mock).handle_conditional(
            req.method.as_str(),
            &base,
            &pq,
            body,
            req.header("if-none-match"),
        ))
    });
    t
}

/// A loopback HTTP server backed by `mock`.
pub struct MockServer {
    _rt: tokio::runtime::Runtime,
    pub base: String,
    pub state: Shared,
}

impl MockServer {
    pub fn start(mock: MockRepo) -> Self {
        use axum::Router;
        use axum::body::Bytes;
        use axum::extract::State;
        use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};
        use axum::response::{IntoResponse, Response};

        async fn handler(
            State(state): State<Shared>,
            method: Method,
            uri: Uri,
            headers: HeaderMap,
            body: Bytes,
        ) -> Response {
            let host = headers
                .get("host")
                .and_then(|h| h.to_str().ok())
                .unwrap_or("127.0.0.1")
                .to_string();
            let pq = uri
                .path_and_query()
                .map(|p| p.as_str().to_string())
                .unwrap_or_else(|| "/".into());
            let json_body = if body.is_empty() {
                None
            } else {
                serde_json::from_slice::<Value>(&body).ok()
            };
            let inm = headers
                .get("if-none-match")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let r = lock(&state).handle_conditional(
                method.as_str(),
                &format!("http://{host}"),
                &pq,
                json_body,
                inm.as_deref(),
            );
            let status = StatusCode::from_u16(r.status).unwrap();
            let mut resp = if matches!(r.status, 204 | 304) {
                status.into_response()
            } else {
                (status, axum::Json(r.body)).into_response()
            };
            for (k, v) in r.headers {
                resp.headers_mut().insert(
                    HeaderName::from_bytes(k.as_bytes()).unwrap(),
                    HeaderValue::from_str(&v).unwrap(),
                );
            }
            resp
        }

        let state = shared(mock);
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let listener = rt
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().fallback(handler).with_state(state.clone());
        rt.spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            _rt: rt,
            base: format!("http://{addr}"),
            state,
        }
    }

    pub fn mock(&self) -> MutexGuard<'_, MockRepo> {
        lock(&self.state)
    }
}
