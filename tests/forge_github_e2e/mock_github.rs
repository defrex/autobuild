//! A stateful loopback mock of the GitHub REST/GraphQL surface `ab-forge-github` uses.
//!
//! A std + `axum` + `tokio` port of `crates/ab-forge-github/tests/support/mock_forge.rs`
//! (which root tests cannot link: it is typed on `ab_github`). JSON shapes, the ETag scheme and
//! the percent-decoded `head=` filter match that mock. Every request is logged with its response
//! status; unknown routes answer `404` and are flagged `unexpected`.

#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde_json::{Value, json};

pub const OWNER: &str = "o";
pub const BASE: &str = "/repos/o/r";
pub const TOKEN: &str = "e2e-token";

/// How `PUT …/pulls/{n}/merge` behaves.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum MergeMode {
    /// Atomic `sha` check: `409` on mismatch, else merged.
    #[default]
    Normal,
    /// Branch protection / merge queue: always `405`.
    Protected,
}

#[derive(Clone, Debug)]
pub struct LogEntry {
    pub method: String,
    /// Path and query.
    pub path: String,
    pub if_none_match: Option<String>,
    pub authorization: Option<String>,
    pub status: u16,
    pub body: Option<Value>,
    pub unexpected: bool,
}

impl LogEntry {
    pub fn route(&self) -> &str {
        self.path.split('?').next().unwrap_or(&self.path)
    }
}

#[derive(Clone, Debug)]
pub struct Canned {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Value,
}

#[derive(Default)]
pub struct State {
    pub repo: Value,
    pub pulls: BTreeMap<u64, Value>,
    /// sha → check runs.
    pub checks: HashMap<String, Vec<Value>>,
    pub reviews: HashMap<u64, Vec<Value>>,
    pub review_comments: HashMap<u64, Vec<Value>>,
    pub issue_comments: HashMap<u64, Vec<Value>>,
    /// One-shot responses: (route suffix, queue), consumed before routing.
    pub inject: Vec<(String, VecDeque<Canned>)>,
    /// Every route answers this status while set.
    pub outage: Option<u16>,
    pub merge_mode: MergeMode,
    /// PR reads (`GET …/pulls`, `GET …/pulls/{n}`) are served from this snapshot while set.
    pub frozen_pulls: Option<BTreeMap<u64, Value>>,
    /// One-shot: on the next merge PUT for PR `.0`, move its head to `.1` *before* the sha check
    /// (a push landing between the adapter's pre-check GET and its PUT).
    pub race_head_on_put: Option<(u64, String)>,
    pub deleted_refs: Vec<String>,
    pub graphql_calls: Vec<Value>,
    pub log: Vec<LogEntry>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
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

pub fn merged(mut pr: Value, merge_sha: &str, by: &str) -> Value {
    pr["state"] = json!("closed");
    pr["merged"] = json!(true);
    pr["merged_at"] = json!("2026-01-02T00:00:00Z");
    pr["merge_commit_sha"] = json!(merge_sha);
    pr["merged_by"] = json!({"login": by});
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

/// A response before ETag handling.
struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Option<Value>,
    unexpected: bool,
}

impl Reply {
    fn json(status: u16, body: Value) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Some(body),
            unexpected: false,
        }
    }

    fn empty(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: None,
            unexpected: false,
        }
    }
}

pub struct MockGitHub {
    _rt: tokio::runtime::Runtime,
    pub base: String,
    st: Arc<Mutex<State>>,
}

impl MockGitHub {
    pub fn start() -> Self {
        use axum::Router;
        use axum::body::Bytes;
        use axum::extract::State as AxState;
        use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};
        use axum::response::{IntoResponse, Response};

        async fn handler(
            AxState(st): AxState<Arc<Mutex<State>>>,
            method: Method,
            uri: Uri,
            headers: HeaderMap,
            body: Bytes,
        ) -> Response {
            let header = |k: &str| {
                headers
                    .get(k)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned)
            };
            let path = uri
                .path_and_query()
                .map(|p| p.as_str().to_owned())
                .unwrap_or_else(|| "/".into());
            let req_body: Option<Value> = serde_json::from_slice(&body).ok();
            let if_none_match = header("if-none-match");
            let reply = handle(
                &mut lock(&st),
                method.as_str(),
                &path,
                req_body.clone(),
                if_none_match.as_deref(),
            );
            lock(&st).log.push(LogEntry {
                method: method.as_str().to_owned(),
                path,
                if_none_match,
                authorization: header("authorization"),
                status: reply.status,
                body: req_body,
                unexpected: reply.unexpected,
            });
            let mut out = (
                StatusCode::from_u16(reply.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                reply.body.map(|b| b.to_string()).unwrap_or_default(),
            )
                .into_response();
            if reply.status != 204 && reply.status != 304 {
                out.headers_mut()
                    .insert("content-type", HeaderValue::from_static("application/json"));
            }
            for (k, v) in reply.headers {
                if let (Ok(k), Ok(v)) = (HeaderName::try_from(k), HeaderValue::try_from(v)) {
                    out.headers_mut().insert(k, v);
                }
            }
            out
        }

        let st = Arc::new(Mutex::new(State {
            repo: repo_meta(),
            ..State::default()
        }));
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let listener = rt
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().fallback(handler).with_state(st.clone());
        rt.spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            _rt: rt,
            base: format!("http://127.0.0.1:{}", addr.port()),
            st,
        }
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.st)
    }

    pub fn inject(&self, route_suffix: &str, status: u16, headers: &[(&str, &str)]) {
        let canned = Canned {
            status,
            headers: headers
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            body: json!({"message": format!("injected {status}")}),
        };
        let mut st = self.state();
        match st.inject.iter_mut().find(|(p, _)| p == route_suffix) {
            Some((_, q)) => q.push_back(canned),
            None => st
                .inject
                .push((route_suffix.to_owned(), VecDeque::from([canned]))),
        }
    }

    pub fn set_outage(&self, status: Option<u16>) {
        self.state().outage = status;
    }

    /// Serves PR reads from a snapshot taken now (`true`) or live state again (`false`).
    pub fn freeze_pull_reads(&self, frozen: bool) {
        let mut st = self.state();
        st.frozen_pulls = frozen.then(|| st.pulls.clone());
    }

    pub fn race_head_on_put(&self, pr: u64, new_sha: &str) {
        self.state().race_head_on_put = Some((pr, new_sha.to_owned()));
    }

    pub fn set_head(&self, pr: u64, sha: &str) {
        let mut st = self.state();
        let p = st.pulls.get_mut(&pr).expect("known PR");
        p["head"]["sha"] = json!(sha);
    }

    /// A human merges PR `n` on the forge.
    pub fn merge_externally(&self, n: u64, by: &str) {
        let mut st = self.state();
        let pr = st.pulls.get(&n).cloned().expect("known PR");
        st.pulls.insert(n, merged(pr, "ext-merge-sha", by));
    }

    pub fn log(&self) -> Vec<LogEntry> {
        self.state().log.clone()
    }

    pub fn log_len(&self) -> usize {
        self.state().log.len()
    }

    /// Entries after `since` (a prior [`Self::log_len`]) matching `pred`.
    pub fn count_since(&self, since: usize, pred: impl Fn(&LogEntry) -> bool) -> usize {
        self.state()
            .log
            .iter()
            .skip(since)
            .filter(|e| pred(e))
            .count()
    }

    pub fn count(&self, pred: impl Fn(&LogEntry) -> bool) -> usize {
        self.count_since(0, pred)
    }

    /// Every request hit a known route and carried the test token (no other credential leaked).
    pub fn assert_clean(&self) {
        let log = self.log();
        assert!(!log.is_empty(), "the adapter never reached the mock");
        let unexpected: Vec<_> = log
            .iter()
            .filter(|e| e.unexpected)
            .map(|e| format!("{} {}", e.method, e.path))
            .collect();
        assert!(unexpected.is_empty(), "unexpected routes: {unexpected:?}");
        let bearer = format!("Bearer {TOKEN}");
        for e in &log {
            assert_eq!(
                e.authorization.as_deref(),
                Some(bearer.as_str()),
                "{} {}",
                e.method,
                e.path
            );
        }
    }
}

fn handle(
    st: &mut State,
    method: &str,
    path: &str,
    body: Option<Value>,
    if_none_match: Option<&str>,
) -> Reply {
    let route = path.split('?').next().unwrap_or(path).to_owned();
    if let Some(status) = st.outage {
        return Reply::json(status, json!({"message": "Service Unavailable"}));
    }
    if let Some((_, q)) = st
        .inject
        .iter_mut()
        .find(|(p, q)| !q.is_empty() && route.ends_with(p.as_str()))
    {
        let c = q.pop_front().expect("non-empty");
        return Reply {
            status: c.status,
            headers: c.headers,
            body: Some(c.body),
            unexpected: false,
        };
    }
    let mut reply = route_request(st, method, &route, path, body);
    if reply.status == 200 && method == "GET" {
        let mut h = DefaultHasher::new();
        reply
            .body
            .as_ref()
            .map(Value::to_string)
            .unwrap_or_default()
            .hash(&mut h);
        let etag = format!("W/\"{:x}\"", h.finish());
        if if_none_match == Some(etag.as_str()) {
            return Reply {
                status: 304,
                headers: vec![("etag".into(), etag)],
                body: None,
                unexpected: false,
            };
        }
        reply.headers.push(("etag".into(), etag));
    }
    reply
}

fn not_found(unexpected: bool) -> Reply {
    Reply {
        unexpected,
        ..Reply::json(404, json!({"message": "Not Found"}))
    }
}

fn route_request(
    st: &mut State,
    method: &str,
    route: &str,
    path: &str,
    body: Option<Value>,
) -> Reply {
    let Some(rest) = route.strip_prefix(BASE) else {
        if route == "/graphql" && method == "POST" {
            let body = body.unwrap_or(Value::Null);
            let number = st
                .pulls
                .values()
                .find(|p| Some(&p["node_id"]) == body["variables"].get("id"))
                .and_then(|p| p["number"].as_u64())
                .unwrap_or(0);
            st.graphql_calls.push(body);
            return Reply::json(
                200,
                json!({"data": {"enablePullRequestAutoMerge": {"pullRequest": {"number": number, "autoMergeRequest": {"enabledAt": "2026-01-01T00:00:00Z"}}}}}),
            );
        }
        return not_found(true);
    };
    let parts: Vec<&str> = rest.split('/').filter(|p| !p.is_empty()).collect();
    let pulls = st.frozen_pulls.clone().unwrap_or_else(|| st.pulls.clone());
    match (method, parts.as_slice()) {
        ("GET", []) => Reply::json(200, st.repo.clone()),
        ("GET", ["pulls"]) => {
            let q = query(path);
            let state = q.get("state").map(String::as_str).unwrap_or("open");
            let head = q.get("head").map(|h| decode(h));
            let mut items: Vec<Value> = pulls
                .values()
                .filter(|p| {
                    let open = p["state"] == "open";
                    (state == "all" || (state == "open" && open))
                        && head.as_ref().is_none_or(|h| {
                            *h == format!("{OWNER}:{}", p["head"]["ref"].as_str().unwrap_or(""))
                        })
                })
                .cloned()
                .collect();
            items.reverse(); // newest first
            Reply::json(200, Value::Array(items))
        }
        ("GET", ["pulls", n]) => match n.parse::<u64>().ok().and_then(|n| pulls.get(&n)) {
            Some(p) => Reply::json(200, p.clone()),
            None => not_found(false),
        },
        ("PUT", ["pulls", n, "merge"]) => {
            let n: u64 = n.parse().unwrap_or(0);
            if st.merge_mode == MergeMode::Protected {
                return Reply::json(
                    405,
                    json!({"message": "Required status checks are expected; use auto-merge"}),
                );
            }
            if st.race_head_on_put.as_ref().is_some_and(|(pr, _)| *pr == n) {
                let (_, sha) = st.race_head_on_put.take().expect("checked");
                if let Some(p) = st.pulls.get_mut(&n) {
                    p["head"]["sha"] = json!(sha);
                }
            }
            let Some(pr) = st.pulls.get(&n).cloned() else {
                return not_found(false);
            };
            let sha = body.as_ref().and_then(|b| b["sha"].as_str()).unwrap_or("");
            if pr["head"]["sha"] != sha {
                return Reply::json(
                    409,
                    json!({"message": "Head branch was modified. Review and try the merge again."}),
                );
            }
            st.pulls
                .insert(n, merged(pr, "merge-sha-1", "director-bot"));
            Reply::json(
                200,
                json!({"sha": "merge-sha-1", "merged": true, "message": "Pull Request successfully merged"}),
            )
        }
        ("DELETE", ["git", "refs", "heads", r @ ..]) => {
            st.deleted_refs.push(decode(&r.join("/")));
            Reply::empty(204)
        }
        ("GET", ["commits", sha, "check-runs"]) => {
            let items = st.checks.get(&decode(sha)).cloned().unwrap_or_default();
            Reply::json(
                200,
                json!({"total_count": items.len(), "check_runs": items}),
            )
        }
        ("GET", ["commits", _sha, "status"]) => {
            Reply::json(200, json!({"state": "pending", "statuses": []}))
        }
        ("GET", ["pulls", n, "reviews"]) => Reply::json(
            200,
            Value::Array(
                st.reviews
                    .get(&n.parse().unwrap_or(0))
                    .cloned()
                    .unwrap_or_default(),
            ),
        ),
        ("GET", ["pulls", n, "comments"]) => Reply::json(
            200,
            Value::Array(
                st.review_comments
                    .get(&n.parse().unwrap_or(0))
                    .cloned()
                    .unwrap_or_default(),
            ),
        ),
        ("GET", ["issues", n, "comments"]) => Reply::json(
            200,
            Value::Array(
                st.issue_comments
                    .get(&n.parse().unwrap_or(0))
                    .cloned()
                    .unwrap_or_default(),
            ),
        ),
        _ => not_found(true),
    }
}
