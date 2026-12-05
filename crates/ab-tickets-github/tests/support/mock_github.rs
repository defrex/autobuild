//! An offline, stateful mock of the GitHub REST/GraphQL surface the adapter
//! uses. [`MockRepo::handle`] is pure; it backs both an in-process
//! `FakeGitHubTransport` ([`fake_transport`]) and a real loopback axum server
//! ([`MockServer`]) for end-to-end tests of the binary.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use ab_github::RawResponse;
use ab_github::testing::FakeGitHubTransport;
use serde_json::{Value, json};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ev {
    Reopened,
    Labeled(String),
}

#[derive(Clone, Debug)]
pub struct MockIssue {
    pub number: u64,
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
    hits: usize,
}

pub struct MockReply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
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
    tick: u64,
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
            tick: 0,
        }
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

    /// Every write (POST/PATCH) other than GraphQL queries.
    pub fn writes(&self) -> Vec<Logged> {
        self.log
            .iter()
            .filter(|l| (l.method == "POST" || l.method == "PATCH") && l.path != "/graphql")
            .cloned()
            .collect()
    }

    fn issue_json(&self, i: &MockIssue) -> Value {
        let mut v = json!({
            "number": i.number,
            "title": i.title,
            "body": i.body,
            "state": i.state,
            "state_reason": i.state_reason,
            "labels": i.labels.iter().map(|n| json!({"name": n, "color": "ededed"})).collect::<Vec<_>>(),
            "html_url": format!("https://github.com/{}/{}/issues/{}", self.owner, self.name, i.number),
            "created_at": i.created_at,
            "updated_at": i.updated_at,
        });
        if i.is_pr {
            v["pull_request"] = json!({"url": "https://api.github.com/pulls/x"});
        }
        v
    }

    /// Handles one request. `base` is the origin (`http://127.0.0.1:N`).
    pub fn handle(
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
        });
        for f in &mut self.forced {
            let matches = if f.exact {
                path == f.path_contains
            } else {
                path.contains(&f.path_contains)
            };
            if f.method == method && matches {
                f.hits += 1;
                if f.nth == 0 || f.hits == f.nth {
                    return MockReply {
                        status: f.status,
                        headers: f.headers.clone(),
                        body: json!({"message": format!("forced {}", f.status)}),
                    };
                }
            }
        }

        if path == "/graphql" && method == "POST" {
            return self.graphql(body.unwrap_or(Value::Null));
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
        let per_page: usize = query_param(query, "per_page")
            .and_then(|v| v.parse().ok())
            .unwrap_or(30);
        let page: usize = query_param(query, "page")
            .and_then(|v| v.parse().ok())
            .unwrap_or(1);
        let all: Vec<&MockIssue> = self
            .issues
            .values()
            .filter(|i| state == "all" || i.state == state)
            .collect();
        let start = (page - 1) * per_page;
        let items: Vec<Value> = all
            .iter()
            .skip(start)
            .take(per_page)
            .map(|i| self.issue_json(i))
            .collect();
        let mut r = reply(200, Value::Array(items));
        if start + per_page < all.len() {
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
        self.issues.get_mut(&n).unwrap().body = b;
        reply(201, self.issue_json(&self.issues[&n]))
    }

    fn patch(&mut self, n: u64, body: Value) -> MockReply {
        let now = self.now();
        let drop_writes = self.drop_label_writes;
        let drop_on_close = self.drop_labels_on_close;
        let new_labels = Self::body_labels(&body);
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
        issue.updated_at = now;
        let issue = issue.clone();
        reply(200, self.issue_json(&issue))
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
    let mut raw = RawResponse::new(r.status)
        .with_header("content-type", "application/json")
        .with_body(r.body.to_string());
    for (k, v) in r.headers {
        raw = raw.with_header(&k, v);
    }
    raw
}

/// A `FakeGitHubTransport` answering every request from `mock`.
pub fn fake_transport(mock: Shared) -> Arc<FakeGitHubTransport> {
    let t = Arc::new(FakeGitHubTransport::new());
    t.respond_with(move |req| {
        let pq = req.path_and_query().to_string();
        let base = req.url[..req.url.len() - pq.len()].to_string();
        let body = req
            .body
            .as_ref()
            .and_then(|b| serde_json::from_slice::<Value>(b).ok());
        to_raw(lock(&mock).handle(req.method.as_str(), &base, &pq, body))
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
            let r = lock(&state).handle(method.as_str(), &format!("http://{host}"), &pq, json_body);
            let mut resp =
                (StatusCode::from_u16(r.status).unwrap(), axum::Json(r.body)).into_response();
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
