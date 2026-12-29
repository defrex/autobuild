//! A stateful in-memory GitHub for `ab-forge-github` tests.
//!
//! `MockForge::handle` backs both `FakeGitHubTransport::respond_with`
//! (in-process; the handler runs synchronously on the calling thread, so
//! `LogEntry::thread` names the poller thread) and the loopback axum server
//! in `server.rs` (binary e2e; no per-thread assertions there).
//!
//! Std-only so the crate's unit tests can include it with `#[path]`.

#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use ab_github::{Method, RawRequest, RawResponse};
use serde_json::{Value, json};

pub const OWNER: &str = "o";
pub const REPO: &str = "r";
pub const BASE: &str = "/repos/o/r";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn json_resp(status: u16, v: Value) -> RawResponse {
    RawResponse::new(status)
        .with_header("content-type", "application/json")
        .with_body(v.to_string())
}

#[derive(Clone, Debug)]
pub struct LogEntry {
    pub method: Method,
    pub path: String,
    pub if_none_match: Option<String>,
    pub thread: ThreadId,
    pub body: Option<Value>,
}

impl LogEntry {
    pub fn route(&self) -> &str {
        self.path.split('?').next().unwrap_or(&self.path)
    }
}

/// Blocks the first request whose path (without query) equals `path`,
/// signals "entered", and answers with the release-time override (or the
/// normal response computed after release).
pub struct GateCtl {
    path: String,
    state: Mutex<GateState>,
    cv: Condvar,
}

#[derive(Default)]
struct GateState {
    armed: bool,
    entered: bool,
    released: Option<Option<RawResponse>>,
    released_at: Option<Instant>,
}

impl GateCtl {
    pub fn wait_entered(&self, timeout: Duration) {
        let st = lock(&self.state);
        let (st, r) = self
            .cv
            .wait_timeout_while(st, timeout, |s| !s.entered)
            .unwrap_or_else(PoisonError::into_inner);
        assert!(
            !r.timed_out() || st.entered,
            "gate {} never entered",
            self.path
        );
    }

    /// Releases the blocked request, optionally overriding its response.
    pub fn release(&self, response: Option<RawResponse>) -> Instant {
        let mut st = lock(&self.state);
        let now = Instant::now();
        st.released = Some(response);
        st.released_at = Some(now);
        self.cv.notify_all();
        now
    }

    pub fn entered(&self) -> bool {
        lock(&self.state).entered
    }
}

#[derive(Default)]
pub struct State {
    pub repo: Value,
    pub pulls: BTreeMap<u64, Value>,
    /// sha → pages of check runs.
    pub checks: HashMap<String, Vec<Vec<Value>>>,
    /// sha → pages of statuses.
    pub statuses: HashMap<String, Vec<Vec<Value>>>,
    pub reviews: HashMap<u64, Vec<Value>>,
    pub review_comments: HashMap<u64, Vec<Value>>,
    pub issue_comments: HashMap<u64, Vec<Value>>,
    /// Page size for review/comment lists (`None` = one page).
    pub list_page_size: Option<usize>,
    /// Injected responses: (route suffix, queue), consumed first.
    pub inject: Vec<(String, VecDeque<RawResponse>)>,
    pub merge_queue: VecDeque<RawResponse>,
    pub graphql_queue: VecDeque<RawResponse>,
    pub delete_queue: VecDeque<RawResponse>,
    pub deleted_refs: Vec<String>,
    pub no_etag: bool,
    pub log: Vec<LogEntry>,
    pub next_review_id: u64,
}

pub struct MockForge {
    st: Mutex<State>,
    gates: Mutex<Vec<Arc<GateCtl>>>,
}

pub fn repo_meta() -> Value {
    json!({
        "full_name": "o/r", "default_branch": "main",
        "allow_squash_merge": true, "allow_merge_commit": true, "allow_rebase_merge": true,
        "allow_auto_merge": true,
        "permissions": {"admin": false, "push": true, "pull": true}
    })
}

/// An open PR `n` on `branch` at `sha`.
pub fn pull(n: u64, branch: &str, sha: &str) -> Value {
    json!({
        "number": n, "node_id": format!("PR_node_{n}"),
        "html_url": format!("https://github.com/o/r/pull/{n}"),
        "title": format!("PR {n}"), "state": "open", "draft": false,
        "merged": false, "merged_at": null, "merge_commit_sha": "testmerge",
        "mergeable": true, "updated_at": "2026-01-01T00:00:00Z",
        "head": {"ref": branch, "sha": sha, "repo": {"full_name": "o/r"}},
        "base": {"ref": "main"}
    })
}

pub fn merged(mut pr: Value, merge_sha: &str) -> Value {
    pr["state"] = json!("closed");
    pr["merged"] = json!(true);
    pr["merged_at"] = json!("2026-01-02T00:00:00Z");
    pr["merge_commit_sha"] = json!(merge_sha);
    pr["merged_by"] = json!({"login": "alice"});
    pr
}

pub fn check_run(id: u64, name: &str, status: &str, conclusion: Option<&str>) -> Value {
    json!({"id": id, "name": name, "status": status, "conclusion": conclusion,
           "app": {"id": 1}, "html_url": format!("https://ci.example/run/{id}")})
}

pub fn review(id: u64, state: &str, body: &str, login: &str, at: &str) -> Value {
    json!({"id": id, "state": state, "body": body, "submitted_at": at,
           "user": {"login": login, "type": if login.ends_with("[bot]") { "Bot" } else { "User" }},
           "html_url": format!("https://github.com/o/r/pull/1#review-{id}")})
}

pub fn comment(id: u64, body: &str, login: &str, user_type: &str, at: &str) -> Value {
    json!({"id": id, "body": body, "created_at": at,
           "user": {"login": login, "type": user_type},
           "html_url": format!("https://github.com/o/r/pull/1#c-{id}")})
}

fn query(path: &str) -> HashMap<String, String> {
    path.split_once('?')
        .map(|(_, q)| q)
        .unwrap_or("")
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

fn decode(v: &str) -> String {
    let mut out = Vec::new();
    let b = v.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(x) = u8::from_str_radix(&v[i + 1..i + 3], 16)
        {
            out.push(x);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

impl Default for MockForge {
    fn default() -> Self {
        Self::new()
    }
}

impl MockForge {
    pub fn new() -> Self {
        Self {
            st: Mutex::new(State {
                repo: repo_meta(),
                next_review_id: 1000,
                ..State::default()
            }),
            gates: Mutex::new(Vec::new()),
        }
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.st)
    }

    pub fn gate(&self, path: &str) -> Arc<GateCtl> {
        let g = Arc::new(GateCtl {
            path: path.to_owned(),
            state: Mutex::new(GateState {
                armed: true,
                ..GateState::default()
            }),
            cv: Condvar::new(),
        });
        lock(&self.gates).push(g.clone());
        g
    }

    pub fn inject(&self, route_suffix: &str, resp: RawResponse) {
        let mut st = self.state();
        match st.inject.iter_mut().find(|(p, _)| p == route_suffix) {
            Some((_, q)) => q.push_back(resp),
            None => st
                .inject
                .push((route_suffix.to_owned(), VecDeque::from([resp]))),
        }
    }

    pub fn log(&self) -> Vec<LogEntry> {
        self.state().log.clone()
    }

    pub fn clear_log(&self) {
        self.state().log.clear();
    }

    pub fn count(&self, pred: impl Fn(&LogEntry) -> bool) -> usize {
        self.state().log.iter().filter(|e| pred(e)).count()
    }

    pub fn handle(&self, req: &RawRequest) -> RawResponse {
        let path = req.path_and_query().to_owned();
        let route = path.split('?').next().unwrap_or(&path).to_owned();
        let body: Option<Value> = req
            .body
            .as_ref()
            .and_then(|b| serde_json::from_slice(b).ok());
        self.state().log.push(LogEntry {
            method: req.method,
            path: path.clone(),
            if_none_match: req.header("if-none-match").map(str::to_owned),
            thread: std::thread::current().id(),
            body: body.clone(),
        });
        // Gates.
        let gate = lock(&self.gates).iter().find_map(|g| {
            let mut st = lock(&g.state);
            (st.armed && g.path == route).then(|| {
                st.armed = false;
                st.entered = true;
                g.cv.notify_all();
                g.clone()
            })
        });
        if let Some(g) = gate {
            let st = lock(&g.state);
            let (mut st, r) =
                g.cv.wait_timeout_while(st, Duration::from_secs(20), |s| s.released.is_none())
                    .unwrap_or_else(PoisonError::into_inner);
            assert!(
                !r.timed_out() || st.released.is_some(),
                "gate {} never released",
                g.path
            );
            if let Some(Some(resp)) = st.released.take() {
                return resp;
            }
        }
        let mut st = self.state();
        if let Some((_, q)) = st
            .inject
            .iter_mut()
            .find(|(p, q)| !q.is_empty() && route.ends_with(p.as_str()))
        {
            return q.pop_front().expect("non-empty");
        }
        let (status, value, next) = match route_request(&mut st, req.method, &route, &path, body) {
            Routed::Json(status, value, next) => (status, value, next),
            Routed::Raw(resp) => return resp,
        };
        let mut resp = json_resp(status, value.clone());
        if let Some(next) = &next {
            resp = resp.with_header(
                "link",
                format!(
                    "<{}{next}>; rel=\"next\"",
                    req.url.split(BASE).next().unwrap_or("")
                ),
            );
        }
        if status == 200 && req.method == Method::Get && !st.no_etag {
            let mut h = DefaultHasher::new();
            value.to_string().hash(&mut h);
            next.hash(&mut h);
            let etag = format!("W/\"{:x}\"", h.finish());
            if req.header("if-none-match") == Some(etag.as_str()) {
                return RawResponse::new(304).with_header("etag", etag);
            }
            resp = resp.with_header("etag", etag);
        }
        resp
    }
}

enum Routed {
    Json(u16, Value, Option<String>),
    Raw(RawResponse),
}

fn not_found() -> Routed {
    Routed::Json(404, json!({"message": "Not Found"}), None)
}

/// One page of `items` (1-based `page` from the query) and the next path.
fn paged(items: &[Value], size: Option<usize>, route: &str, path: &str) -> (Value, Option<String>) {
    let Some(size) = size else {
        return (Value::Array(items.to_vec()), None);
    };
    let page: usize = query(path)
        .get("page")
        .and_then(|p| p.parse().ok())
        .unwrap_or(1);
    let start = (page - 1) * size;
    let chunk: Vec<Value> = items.iter().skip(start).take(size).cloned().collect();
    let next =
        (start + size < items.len()).then(|| format!("{route}?per_page=100&page={}", page + 1));
    (Value::Array(chunk), next)
}

fn route_request(
    st: &mut State,
    method: Method,
    route: &str,
    path: &str,
    body: Option<Value>,
) -> Routed {
    let Some(rest) = route.strip_prefix(BASE) else {
        if route == "/graphql" && method == Method::Post {
            return Routed::Raw(st.graphql_queue.pop_front().unwrap_or_else(|| {
                json_resp(
                    200,
                    json!({"data": {"enablePullRequestAutoMerge": {"pullRequest": {"number": 1, "autoMergeRequest": {"enabledAt": "t"}}}}}),
                )
            }));
        }
        return not_found();
    };
    let parts: Vec<&str> = rest.split('/').filter(|p| !p.is_empty()).collect();
    match (method, parts.as_slice()) {
        (Method::Get, []) => Routed::Json(200, st.repo.clone(), None),
        (Method::Get, ["pulls"]) => {
            let q = query(path);
            let state = q.get("state").map(String::as_str).unwrap_or("open");
            let head = q.get("head").map(|h| decode(h));
            let base = q.get("base").map(|b| decode(b));
            let mut items: Vec<Value> = st
                .pulls
                .values()
                .filter(|p| {
                    let open = p["state"] == "open";
                    (state == "all" || (state == "open" && open))
                        && head.as_ref().is_none_or(|h| {
                            *h == format!("{OWNER}:{}", p["head"]["ref"].as_str().unwrap_or(""))
                        })
                        && base
                            .as_ref()
                            .is_none_or(|b| p["base"]["ref"].as_str() == Some(b.as_str()))
                })
                .cloned()
                .collect();
            items.reverse(); // newest first
            if let Some(n) = q.get("per_page").and_then(|n| n.parse::<usize>().ok()) {
                items.truncate(n);
            }
            Routed::Json(200, Value::Array(items), None)
        }
        (Method::Post, ["pulls"]) => {
            let body = body.unwrap_or_default();
            let field = |k: &str| body[k].as_str().unwrap_or("").to_owned();
            let (head, base) = (field("head"), field("base"));
            if st.pulls.values().any(|p| {
                p["state"] == "open"
                    && p["head"]["ref"].as_str() == Some(head.as_str())
                    && p["base"]["ref"].as_str() == Some(base.as_str())
            }) {
                return Routed::Json(
                    422,
                    json!({"message": "Validation Failed", "errors": [{
                        "resource": "PullRequest", "code": "custom",
                        "message": format!("A pull request already exists for {OWNER}:{head}.")
                    }]}),
                    None,
                );
            }
            let n = st.pulls.keys().next_back().copied().unwrap_or(0) + 1;
            let mut pr = pull(n, &head, &format!("sha-{head}"));
            pr["title"] = json!(field("title"));
            pr["body"] = json!(field("body"));
            pr["base"]["ref"] = json!(base);
            pr["draft"] = json!(body["draft"].as_bool().unwrap_or(false));
            st.pulls.insert(n, pr.clone());
            Routed::Json(201, pr, None)
        }
        (Method::Get, ["pulls", n]) => match n.parse::<u64>().ok().and_then(|n| st.pulls.get(&n)) {
            Some(p) => Routed::Json(200, p.clone(), None),
            None => not_found(),
        },
        (Method::Put, ["pulls", n, "merge"]) => {
            if let Some(resp) = st.merge_queue.pop_front() {
                return Routed::Raw(resp);
            }
            let n: u64 = n.parse().unwrap_or(0);
            let Some(pr) = st.pulls.get(&n).cloned() else {
                return not_found();
            };
            let sha = body.as_ref().and_then(|b| b["sha"].as_str()).unwrap_or("");
            if pr["head"]["sha"] != sha {
                return Routed::Json(
                    409,
                    json!({"message": "Head branch was modified. Review and try the merge again."}),
                    None,
                );
            }
            st.pulls.insert(n, merged(pr, "merge-sha-1"));
            Routed::Json(
                200,
                json!({"sha": "merge-sha-1", "merged": true, "message": "Pull Request successfully merged"}),
                None,
            )
        }
        (Method::Delete, ["git", "refs", "heads", r @ ..]) => {
            if let Some(resp) = st.delete_queue.pop_front() {
                return Routed::Raw(resp);
            }
            st.deleted_refs.push(r.join("/"));
            Routed::Raw(RawResponse::new(204))
        }
        (Method::Get, ["commits", sha, "check-runs"]) => {
            let pages = st
                .checks
                .get(&decode(sha))
                .cloned()
                .unwrap_or_else(|| vec![vec![]]);
            let page: usize = query(path)
                .get("page")
                .and_then(|p| p.parse().ok())
                .unwrap_or(1);
            let items = pages.get(page - 1).cloned().unwrap_or_default();
            let next =
                (page < pages.len()).then(|| format!("{route}?per_page=100&page={}", page + 1));
            Routed::Json(
                200,
                json!({"total_count": items.len(), "check_runs": items}),
                next,
            )
        }
        (Method::Get, ["commits", sha, "status"]) => {
            let pages = st
                .statuses
                .get(&decode(sha))
                .cloned()
                .unwrap_or_else(|| vec![vec![]]);
            let page: usize = query(path)
                .get("page")
                .and_then(|p| p.parse().ok())
                .unwrap_or(1);
            let items = pages.get(page - 1).cloned().unwrap_or_default();
            let next =
                (page < pages.len()).then(|| format!("{route}?per_page=100&page={}", page + 1));
            Routed::Json(200, json!({"state": "pending", "statuses": items}), next)
        }
        (Method::Get, ["pulls", n, "reviews"]) => {
            let items = st
                .reviews
                .get(&n.parse().unwrap_or(0))
                .cloned()
                .unwrap_or_default();
            let (v, next) = paged(&items, st.list_page_size, route, path);
            Routed::Json(200, v, next)
        }
        (Method::Get, ["pulls", n, "comments"]) => {
            let items = st
                .review_comments
                .get(&n.parse().unwrap_or(0))
                .cloned()
                .unwrap_or_default();
            let (v, next) = paged(&items, st.list_page_size, route, path);
            Routed::Json(200, v, next)
        }
        (Method::Get, ["issues", n, "comments"]) => {
            let items = st
                .issue_comments
                .get(&n.parse().unwrap_or(0))
                .cloned()
                .unwrap_or_default();
            let (v, next) = paged(&items, st.list_page_size, route, path);
            Routed::Json(200, v, next)
        }
        _ => not_found(),
    }
}
