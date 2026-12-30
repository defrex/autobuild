//! An offline, stateful Linear GraphQL mock. It dispatches on
//! `operationName`, keeps a request log, supports forced responses and
//! rate-limit injection, honours `includeArchived` / `trashed` like Linear,
//! sends a `Date` header, and refuses any query over the complexity budget
//! (`QUERY_COMPLEXITY`), recording the violation so tests fail loudly.
//!
//! Used in-process ([`InProcess`], a `LinearTransport`) and over loopback
//! HTTP ([`MockServer`], for the real binary).

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use ab_tickets_linear::complexity::{BUDGET, estimate};
use ab_tickets_linear::time::{format_rfc3339_ms, parse_rfc3339_ms};
use ab_tickets_linear::transport::{LinearTransport, RawRequest, RawResponse, TransportError};
use serde_json::{Map, Value, json};

pub const KEY: &str = "lin_api_test_key_0123456789";
/// 2025-12-01T00:00:00Z.
pub const T0_MS: i64 = 1_764_547_200_000;

#[derive(Clone, Debug)]
pub struct MState {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub position: f64,
}

#[derive(Clone, Debug)]
pub struct MTeam {
    pub id: String,
    pub key: String,
    pub states: Vec<MState>,
    pub counter: u64,
}

#[derive(Clone, Debug)]
pub struct MUser {
    pub id: String,
    pub display_name: String,
    pub email: String,
}

#[derive(Clone, Debug)]
pub struct MLabel {
    pub id: String,
    pub name: String,
    pub team_id: Option<String>,
    pub is_group: bool,
}

#[derive(Clone, Debug)]
pub struct MIssue {
    pub id: String,
    pub team_id: String,
    pub number: u64,
    pub title: String,
    pub description: Option<String>,
    pub priority: i64,
    pub state_id: String,
    pub assignee_id: Option<String>,
    pub label_ids: Vec<String>,
    pub parent_id: Option<String>,
    pub created_ms: i64,
    pub updated_ms: i64,
    pub archived: bool,
    pub trashed: bool,
    /// Identifiers this issue had before a team move (still resolve).
    pub former: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct MRel {
    pub id: String,
    /// The blocker.
    pub issue_id: String,
    /// The blocked issue.
    pub related_id: String,
    pub kind: String,
}

#[derive(Clone, Debug)]
pub struct Logged {
    pub op: String,
    pub vars: Value,
    pub cost: f64,
    pub at: std::time::Instant,
    /// Whether a forced response answered it.
    pub forced: bool,
}

#[derive(Clone, Debug)]
pub struct Forced {
    reset_after: Option<Duration>,
    pub op: String,
    pub status: u16,
    pub body: Value,
    pub headers: Vec<(String, String)>,
}

#[derive(Debug, Default)]
pub struct State {
    pub teams: Vec<MTeam>,
    pub users: Vec<MUser>,
    pub viewer: String,
    pub labels: Vec<MLabel>,
    pub issues: Vec<MIssue>,
    pub relations: Vec<MRel>,
    pub now_ms: i64,
    pub log: Vec<Logged>,
    pub forced: VecDeque<Forced>,
    pub violations: Vec<String>,
    pub send_date: bool,
    /// The next `issueUpdate` drops every label (a permissions problem).
    pub drop_labels_once: bool,
    /// The next issue mutation response lacks this label (a concurrent
    /// removal), which is also removed from the issue.
    pub strip_label_once: Option<String>,
    next: u64,
}

fn s(v: &str) -> String {
    v.to_string()
}

fn gql_error(code: &str, msg: &str) -> Value {
    json!({ "data": null, "errors": [{ "message": msg, "extensions": { "code": code } }] })
}

fn not_found() -> (u16, Value) {
    (200, gql_error("INPUT_ERROR", "Entity not found: Issue"))
}

const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

pub fn http_date(ms: i64) -> String {
    let iso = format_rfc3339_ms(ms);
    let (y, mo, d) = (&iso[0..4], &iso[5..7], &iso[8..10]);
    let day = DAYS[(ms.div_euclid(86_400_000)).rem_euclid(7) as usize];
    let mon = MONTHS[mo.parse::<usize>().unwrap() - 1];
    format!("{day}, {d} {mon} {y} {} GMT", &iso[11..19])
}

impl State {
    pub fn standard() -> Self {
        let states = |p: &str| {
            vec![
                MState {
                    id: format!("{p}-triage"),
                    name: s("Triage"),
                    kind: s("triage"),
                    position: 0.0,
                },
                MState {
                    id: format!("{p}-backlog"),
                    name: s("Backlog"),
                    kind: s("backlog"),
                    position: 0.0,
                },
                MState {
                    id: format!("{p}-todo"),
                    name: s("Todo"),
                    kind: s("unstarted"),
                    position: 0.0,
                },
                MState {
                    id: format!("{p}-progress"),
                    name: s("In Progress"),
                    kind: s("started"),
                    position: 0.0,
                },
                MState {
                    id: format!("{p}-review"),
                    name: s("In Review"),
                    kind: s("started"),
                    position: 1.0,
                },
                MState {
                    id: format!("{p}-done"),
                    name: s("Done"),
                    kind: s("completed"),
                    position: 0.0,
                },
                MState {
                    id: format!("{p}-canceled"),
                    name: s("Canceled"),
                    kind: s("canceled"),
                    position: 0.0,
                },
                MState {
                    id: format!("{p}-dup"),
                    name: s("Duplicate"),
                    kind: s("canceled"),
                    position: 1.0,
                },
            ]
        };
        State {
            teams: vec![
                MTeam {
                    id: s("team-eng"),
                    key: s("ENG"),
                    states: states("eng"),
                    counter: 0,
                },
                MTeam {
                    id: s("team-ops"),
                    key: s("OPS"),
                    states: states("ops"),
                    counter: 0,
                },
            ],
            users: vec![
                MUser {
                    id: s("user-alice"),
                    display_name: s("alice"),
                    email: s("alice@example.com"),
                },
                MUser {
                    id: s("user-bob"),
                    display_name: s("bob"),
                    email: s("bob@example.com"),
                },
            ],
            viewer: s("user-alice"),
            now_ms: T0_MS,
            send_date: true,
            ..State::default()
        }
    }

    fn id(&mut self, prefix: &str) -> String {
        self.next += 1;
        format!("{prefix}-{}", self.next)
    }

    pub fn tick(&mut self) -> i64 {
        self.now_ms += 1_000;
        self.now_ms
    }

    pub fn team(&self, key: &str) -> &MTeam {
        self.teams.iter().find(|t| t.key == key).expect("team")
    }

    fn team_by_id(&self, id: &str) -> &MTeam {
        self.teams.iter().find(|t| t.id == id).expect("team id")
    }

    fn state(&self, id: &str) -> &MState {
        self.teams
            .iter()
            .flat_map(|t| &t.states)
            .find(|s| s.id == id)
            .expect("state id")
    }

    pub fn state_id(&self, team: &str, name: &str) -> String {
        self.team(team)
            .states
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("no state {name}"))
            .id
            .clone()
    }

    pub fn identifier(&self, i: &MIssue) -> String {
        format!("{}-{}", self.team_by_id(&i.team_id).key, i.number)
    }

    fn find_idx(&self, id: &str) -> Option<usize> {
        self.issues
            .iter()
            .position(|i| i.id == id || self.identifier(i).eq_ignore_ascii_case(id))
            .or_else(|| {
                self.issues
                    .iter()
                    .position(|i| i.former.iter().any(|f| f.eq_ignore_ascii_case(id)))
            })
    }

    pub fn issue(&self, ident: &str) -> &MIssue {
        &self.issues[self.find_idx(ident).expect("issue")]
    }

    pub fn issue_mut(&mut self, ident: &str) -> &mut MIssue {
        let i = self.find_idx(ident).expect("issue");
        let now = self.tick();
        let issue = &mut self.issues[i];
        issue.updated_ms = now;
        issue
    }

    /// The label named `name` usable by `team` (team label first), created
    /// as a team label if missing.
    pub fn label(&mut self, team: &str, name: &str) -> String {
        let tid = self.team(team).id.clone();
        if let Some(l) = self.labels.iter().find(|l| {
            l.name.eq_ignore_ascii_case(name) && l.team_id.as_deref() == Some(tid.as_str())
        }) {
            return l.id.clone();
        }
        if let Some(l) = self
            .labels
            .iter()
            .find(|l| l.name.eq_ignore_ascii_case(name) && l.team_id.is_none())
        {
            return l.id.clone();
        }
        let id = self.id("label");
        self.labels.push(MLabel {
            id: id.clone(),
            name: name.into(),
            team_id: Some(tid),
            is_group: false,
        });
        id
    }

    pub fn label_names(&self, ident: &str) -> Vec<String> {
        let i = self.issue(ident);
        i.label_ids
            .iter()
            .map(|id| {
                self.labels
                    .iter()
                    .find(|l| l.id == *id)
                    .unwrap()
                    .name
                    .clone()
            })
            .collect()
    }

    /// Adds an issue; returns its identifier.
    pub fn add(&mut self, team: &str, title: &str, state: &str, labels: &[&str]) -> String {
        let id = self.id("issue");
        let label_ids: Vec<String> = labels.iter().map(|l| self.label(team, l)).collect();
        let state_id = self.state_id(team, state);
        let now = self.tick();
        let t = self.teams.iter_mut().find(|t| t.key == team).unwrap();
        t.counter += 1;
        let number = t.counter;
        let team_id = t.id.clone();
        self.issues.push(MIssue {
            id,
            team_id,
            number,
            title: title.into(),
            description: Some(format!("{title} body")),
            priority: 0,
            state_id,
            assignee_id: None,
            label_ids,
            parent_id: None,
            created_ms: now,
            updated_ms: now,
            archived: false,
            trashed: false,
            former: Vec::new(),
        });
        format!("{team}-{number}")
    }

    pub fn set_state(&mut self, ident: &str, name: &str) {
        let team = self.team_by_id(&self.issue(ident).team_id).key.clone();
        let sid = self.state_id(&team, name);
        self.issue_mut(ident).state_id = sid;
    }

    pub fn add_label(&mut self, ident: &str, name: &str) {
        let team = self.team_by_id(&self.issue(ident).team_id).key.clone();
        let lid = self.label(&team, name);
        self.issue_mut(ident).label_ids.push(lid);
    }

    pub fn remove_label(&mut self, ident: &str, name: &str) {
        let ids: Vec<String> = self
            .labels
            .iter()
            .filter(|l| l.name.eq_ignore_ascii_case(name))
            .map(|l| l.id.clone())
            .collect();
        self.issue_mut(ident).label_ids.retain(|l| !ids.contains(l));
    }

    pub fn assign(&mut self, ident: &str, display: Option<&str>) {
        let uid = display.map(|d| {
            self.users
                .iter()
                .find(|u| u.display_name == d)
                .unwrap()
                .id
                .clone()
        });
        self.issue_mut(ident).assignee_id = uid;
    }

    pub fn block(&mut self, blocker: &str, blocked: &str) {
        let (b, x) = (
            self.issue(blocker).id.clone(),
            self.issue(blocked).id.clone(),
        );
        let id = self.id("rel");
        self.relations.push(MRel {
            id,
            issue_id: b,
            related_id: x,
            kind: s("blocks"),
        });
    }

    pub fn set_parent(&mut self, child: &str, parent: Option<&str>) {
        let p = parent.map(|p| self.issue(p).id.clone());
        self.issue_mut(child).parent_id = p;
    }

    pub fn move_team(&mut self, ident: &str, team: &str) {
        let t = self.teams.iter_mut().find(|t| t.key == team).unwrap();
        t.counter += 1;
        let (n, tid) = (t.counter, t.id.clone());
        let state_id = self.state_id(team, "Todo");
        let old = self.identifier(self.issue(ident));
        let i = self.issue_mut(ident);
        i.former.push(old);
        i.team_id = tid;
        i.number = n;
        i.state_id = state_id;
    }

    /// Forces the next request of `op` (or any op for `"*"`).
    pub fn force(&mut self, op: &str, status: u16, body: Value, headers: &[(&str, String)]) {
        self.forced.push_back(Forced {
            reset_after: None,
            op: op.into(),
            status,
            body,
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        });
    }

    /// Forces a Linear rate limit on the next request of `op`, resetting
    /// `secs` seconds after the mock's clock.
    pub fn force_rate_limit(&mut self, op: &str, reset_ms: i64) {
        self.force(
            op,
            400,
            gql_error("RATELIMITED", "Rate limit exceeded"),
            &[("x-ratelimit-requests-reset", reset_ms.to_string())],
        );
    }

    /// For real-time watches the next full and delta requests can be many
    /// polls apart. Each injected reset is relative to its own response.
    pub fn force_live_rate_limit(&mut self, op: &str, delay: Duration) {
        self.force(
            op,
            400,
            gql_error("RATELIMITED", "Rate limit exceeded"),
            &[],
        );
        self.forced.back_mut().unwrap().reset_after = Some(delay);
    }

    pub fn ops(&self) -> Vec<String> {
        self.log.iter().map(|l| l.op.clone()).collect()
    }

    pub fn count(&self, op: &str) -> usize {
        self.log.iter().filter(|l| l.op == op).count()
    }

    pub fn last_vars(&self, op: &str) -> Value {
        self.log
            .iter()
            .rev()
            .find(|l| l.op == op)
            .map(|l| l.vars.clone())
            .unwrap_or(Value::Null)
    }

    pub fn mutations(&self) -> Vec<String> {
        self.ops()
            .into_iter()
            .filter(|o| {
                matches!(
                    o.as_str(),
                    "AbIssueCreate"
                        | "AbIssueUpdate"
                        | "AbLabelCreate"
                        | "AbRelationCreate"
                        | "AbRelationDelete"
                )
            })
            .collect()
    }

    // --- rendering ---

    fn label_json(&self, id: &str) -> Value {
        let l = self.labels.iter().find(|l| l.id == id).unwrap();
        json!({ "id": l.id, "name": l.name })
    }

    fn rel_issue(&self, id: &str) -> Value {
        let i = self.issues.iter().find(|i| i.id == id).unwrap();
        json!({
            "id": i.id,
            "identifier": self.identifier(i),
            "team": { "key": self.team_by_id(&i.team_id).key },
            "state": { "type": self.state(&i.state_id).kind },
        })
    }

    fn inverse(&self, i: &MIssue) -> Vec<Value> {
        self.relations
            .iter()
            .filter(|r| r.related_id == i.id)
            .map(|r| json!({ "id": r.id, "type": r.kind, "issue": self.rel_issue(&r.issue_id) }))
            .collect()
    }

    fn page(nodes: Vec<Value>, after: usize, first: usize) -> Value {
        let total = nodes.len();
        let end = (after + first).min(total);
        let slice: Vec<Value> = nodes.into_iter().skip(after).take(first).collect();
        json!({
            "nodes": slice,
            "pageInfo": { "hasNextPage": end < total, "endCursor": if end < total { Some(end.to_string()) } else { None } },
        })
    }

    pub fn render(&self, i: &MIssue) -> Value {
        let team = self.team_by_id(&i.team_id);
        let st = self.state(&i.state_id);
        let labels: Vec<Value> = i.label_ids.iter().map(|l| self.label_json(l)).collect();
        let parent = i
            .parent_id
            .as_ref()
            .and_then(|pid| self.issues.iter().find(|p| p.id == *pid))
            .map(|p| {
                let node: Vec<Value> = p
                    .label_ids
                    .iter()
                    .map(|l| self.label_json(l))
                    .filter(|l| l["name"] == "node")
                    .map(|l| json!({ "name": l["name"] }))
                    .take(1)
                    .collect();
                json!({
                    "id": p.id,
                    "identifier": self.identifier(p),
                    "team": { "key": self.team_by_id(&p.team_id).key },
                    "labels": { "nodes": node },
                })
            });
        json!({
            "id": i.id,
            "identifier": format!("{}-{}", team.key, i.number),
            "title": i.title,
            "description": i.description,
            "url": format!("https://linear.app/acme/issue/{}-{}", team.key.to_lowercase(), i.number),
            "priority": i.priority,
            "createdAt": format_rfc3339_ms(i.created_ms),
            "updatedAt": format_rfc3339_ms(i.updated_ms),
            "archivedAt": if i.archived || i.trashed { Some(format_rfc3339_ms(i.updated_ms)) } else { None },
            "trashed": if i.trashed { Some(true) } else { None },
            "team": { "id": team.id, "key": team.key },
            "state": { "id": st.id, "name": st.name, "type": st.kind },
            "assignee": i.assignee_id.as_ref().map(|u| {
                let u = self.users.iter().find(|x| x.id == *u).unwrap();
                json!({ "id": u.id, "displayName": u.display_name })
            }),
            "labels": Self::page(labels, 0, 20),
            "parent": parent,
            "inverseRelations": Self::page(self.inverse(i), 0, 20),
        })
    }

    // --- filters ---

    fn matches(&self, i: &MIssue, f: &Value) -> bool {
        let obj = f.as_object().expect("filter object");
        for (k, v) in obj {
            let ok = match k.as_str() {
                "team" => v["id"]["eq"].as_str() == Some(i.team_id.as_str()),
                "state" => {
                    let st = self.state(&i.state_id);
                    if let Some(nin) = v.get("type").and_then(|t| t.get("nin")) {
                        !nin.as_array().unwrap().iter().any(|x| x == &json!(st.kind))
                    } else if let Some(ids) = v.get("id").and_then(|t| t.get("in")) {
                        ids.as_array().unwrap().iter().any(|x| x == &json!(st.id))
                    } else {
                        panic!("unsupported state filter {v}")
                    }
                }
                "labels" => {
                    let name = v["some"]["name"]["eqIgnoreCase"]
                        .as_str()
                        .expect("label filter");
                    i.label_ids.iter().any(|l| {
                        self.labels
                            .iter()
                            .any(|x| x.id == *l && x.name.eq_ignore_ascii_case(name))
                    })
                }
                "updatedAt" => {
                    let gte = parse_rfc3339_ms(v["gte"].as_str().expect("gte")).expect("iso");
                    i.updated_ms >= gte
                }
                other => panic!("unsupported filter key {other}"),
            };
            if !ok {
                return false;
            }
        }
        true
    }

    fn listed(&self, filter: &Value, include_archived: bool) -> Vec<&MIssue> {
        self.issues
            .iter()
            .filter(|i| include_archived || !(i.archived || i.trashed))
            .filter(|i| self.matches(i, filter))
            .collect()
    }

    // --- dispatch ---

    pub fn handle_request(
        &mut self,
        auth: Option<&str>,
        body: &[u8],
    ) -> (u16, Value, Vec<(String, String)>) {
        let date = self
            .send_date
            .then(|| ("date".to_string(), http_date(self.now_ms)));
        let mut headers: Vec<(String, String)> = date.into_iter().collect();
        let req: Value = serde_json::from_slice(body).expect("JSON body");
        let op = req["operationName"].as_str().unwrap_or("").to_string();
        let query = req["query"].as_str().unwrap_or("");
        let vars = req.get("variables").cloned().unwrap_or(json!({}));
        let cost = match estimate(query, Some(&op), &vars) {
            Ok(c) => c,
            Err(e) => {
                self.violations
                    .push(format!("{op}: unparseable query: {e}"));
                return (400, gql_error("GRAPHQL_PARSE_FAILED", &e), headers);
            }
        };
        self.log.push(Logged {
            op: op.clone(),
            vars: vars.clone(),
            cost,
            at: std::time::Instant::now(),
            forced: false,
        });
        if cost > BUDGET {
            self.violations.push(format!("{op}: complexity {cost}"));
            return (
                400,
                gql_error("QUERY_COMPLEXITY", "Query too complex"),
                headers,
            );
        }
        if auth != Some(KEY) {
            return (
                400,
                gql_error("AUTHENTICATION_ERROR", "Authentication required"),
                headers,
            );
        }
        if let Some(pos) = self.forced.iter().position(|f| f.op == op || f.op == "*") {
            let f = self.forced.remove(pos).unwrap();
            if let Some(l) = self.log.last_mut() {
                l.forced = true;
            }
            if let Some(delay) = f.reset_after {
                let reset = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    + delay;
                headers.push((
                    "x-ratelimit-requests-reset".into(),
                    reset.as_millis().to_string(),
                ));
            }
            headers.extend(f.headers);
            return (f.status, f.body, headers);
        }
        let (status, body) = self.dispatch(&op, &vars);
        (status, body, headers)
    }

    fn data(v: Value) -> (u16, Value) {
        (200, json!({ "data": v }))
    }

    fn dispatch(&mut self, op: &str, v: &Value) -> (u16, Value) {
        match op {
            "AbViewer" => {
                let u = self.users.iter().find(|u| u.id == self.viewer).unwrap();
                Self::data(json!({ "viewer": { "id": u.id, "displayName": u.display_name } }))
            }
            "AbTeam" => {
                let key = v["key"].as_str().unwrap();
                let nodes: Vec<Value> = self
                    .teams
                    .iter()
                    .filter(|t| t.key == key)
                    .map(|t| {
                        json!({ "id": t.id, "key": t.key, "name": format!("Team {}", t.key), "states": { "nodes": t.states.iter().map(|s| json!({ "id": s.id, "name": s.name, "type": s.kind, "position": s.position })).collect::<Vec<_>>() } })
                    })
                    .collect();
                Self::data(json!({ "teams": { "nodes": nodes } }))
            }
            "AbIssue" => match self.find_idx(v["id"].as_str().unwrap()) {
                Some(i) => Self::data(json!({ "issue": self.render(&self.issues[i]) })),
                None => not_found(),
            },
            "AbIssueList" | "AbIssueDelta" => {
                let include = op == "AbIssueDelta" || v["includeArchived"].as_bool().unwrap();
                let after: usize = v["after"].as_str().map_or(0, |c| c.parse().unwrap());
                let mut hits = self.listed(&v["filter"], include);
                if op == "AbIssueDelta" {
                    hits.sort_by_key(|i| std::cmp::Reverse(i.updated_ms));
                }
                let nodes: Vec<Value> = hits.into_iter().map(|i| self.render(i)).collect();
                Self::data(json!({ "issues": Self::page(nodes, after, 25) }))
            }
            "AbSearch" => {
                let term = v["term"].as_str().unwrap().to_lowercase();
                let after: usize = v["after"].as_str().map_or(0, |c| c.parse().unwrap());
                let filter = v.get("filter").cloned().unwrap_or(json!({}));
                let mut hits: Vec<&MIssue> = self
                    .listed(&filter, true)
                    .into_iter()
                    .filter(|i| {
                        i.title.to_lowercase().contains(&term)
                            || i.description
                                .as_deref()
                                .unwrap_or("")
                                .to_lowercase()
                                .contains(&term)
                    })
                    .collect();
                // Rank: newest first (not by number).
                hits.reverse();
                let nodes: Vec<Value> = hits.into_iter().map(|i| self.render(i)).collect();
                Self::data(json!({ "searchIssues": Self::page(nodes, after, 25) }))
            }
            "AbIssueChildren" => match self.find_idx(v["id"].as_str().unwrap()) {
                Some(i) => {
                    let id = self.issues[i].id.clone();
                    let kids: Vec<Value> = self
                        .issues
                        .iter()
                        .filter(|c| c.parent_id.as_deref() == Some(id.as_str()))
                        .take(1)
                        .map(|c| json!({ "id": c.id }))
                        .collect();
                    Self::data(json!({ "issue": { "id": id, "children": { "nodes": kids } } }))
                }
                None => not_found(),
            },
            "AbIssueLabels" | "AbIssueRelations" => {
                match self.find_idx(v["id"].as_str().unwrap()) {
                    Some(i) => {
                        let after: usize = v["after"].as_str().map_or(0, |c| c.parse().unwrap());
                        let issue = &self.issues[i];
                        if op == "AbIssueLabels" {
                            let nodes =
                                issue.label_ids.iter().map(|l| self.label_json(l)).collect();
                            Self::data(
                                json!({ "issue": { "labels": Self::page(nodes, after, 100) } }),
                            )
                        } else {
                            Self::data(
                                json!({ "issue": { "inverseRelations": Self::page(self.inverse(issue), after, 100) } }),
                            )
                        }
                    }
                    None => not_found(),
                }
            }
            "AbIssueAncestor" => match self.find_idx(v["id"].as_str().unwrap()) {
                Some(i) => {
                    let issue = &self.issues[i];
                    let parent = issue.parent_id.as_ref().and_then(|p| self.issues.iter().find(|x| x.id == *p)).map(|p| {
                        json!({ "id": p.id, "identifier": self.identifier(p), "team": { "key": self.team_by_id(&p.team_id).key } })
                    });
                    Self::data(
                        json!({ "issue": { "id": issue.id, "identifier": self.identifier(issue), "team": { "key": self.team_by_id(&issue.team_id).key }, "parent": parent } }),
                    )
                }
                None => not_found(),
            },
            "AbLabels" => {
                let name = v["name"].as_str().unwrap();
                let team = v["teamId"].as_str().unwrap();
                let nodes: Vec<Value> = self
                    .labels
                    .iter()
                    .filter(|l| l.name.eq_ignore_ascii_case(name))
                    .filter(|l| l.team_id.as_deref().is_none_or(|t| t == team))
                    .map(|l| json!({ "id": l.id, "name": l.name, "isGroup": l.is_group, "team": l.team_id.as_ref().map(|t| json!({ "id": t })) }))
                    .collect();
                Self::data(json!({ "issueLabels": { "nodes": nodes } }))
            }
            "AbUsers" => {
                let name = v["name"].as_str().unwrap();
                let nodes: Vec<Value> = self
                    .users
                    .iter()
                    .filter(|u| u.display_name.eq_ignore_ascii_case(name) || u.email.eq_ignore_ascii_case(name))
                    .map(|u| json!({ "id": u.id, "displayName": u.display_name, "email": u.email, "active": true }))
                    .collect();
                Self::data(json!({ "users": { "nodes": nodes } }))
            }
            "AbLabelCreate" => {
                let input = &v["input"];
                let name = input["name"].as_str().unwrap();
                let team = input["teamId"].as_str().map(str::to_string);
                if self.labels.iter().any(|l| {
                    l.name.eq_ignore_ascii_case(name) && (l.team_id.is_none() || l.team_id == team)
                }) {
                    return (200, gql_error("INPUT_ERROR", "duplicate label name"));
                }
                let id = self.id("label");
                self.labels.push(MLabel {
                    id: id.clone(),
                    name: name.into(),
                    team_id: team.clone(),
                    is_group: false,
                });
                Self::data(
                    json!({ "issueLabelCreate": { "success": true, "issueLabel": { "id": id, "name": name, "isGroup": false, "team": team.map(|t| json!({ "id": t })) } } }),
                )
            }
            "AbIssueCreate" => {
                let input = v["input"].as_object().unwrap().clone();
                let team_id = input["teamId"].as_str().unwrap().to_string();
                let team_key = self.team_by_id(&team_id).key.clone();
                let ident = self.add(&team_key, input["title"].as_str().unwrap(), "Triage", &[]);
                self.apply_input(&ident, &input);
                self.respond_issue("issueCreate", &ident)
            }
            "AbIssueUpdate" => {
                let Some(idx) = self.find_idx(v["id"].as_str().unwrap()) else {
                    return not_found();
                };
                let ident = self.identifier(&self.issues[idx]);
                let input = v["input"].as_object().unwrap().clone();
                if std::mem::take(&mut self.drop_labels_once) {
                    let mut i = input.clone();
                    i.remove("addedLabelIds");
                    i.remove("removedLabelIds");
                    self.apply_input(&ident, &i);
                    let mut r = self.render(self.issue(&ident));
                    r["labels"] = json!({ "nodes": [], "pageInfo": { "hasNextPage": false, "endCursor": null } });
                    return Self::data(json!({ "issueUpdate": { "success": true, "issue": r } }));
                }
                self.apply_input(&ident, &input);
                self.respond_issue("issueUpdate", &ident)
            }
            "AbRelationCreate" => {
                let input = &v["input"];
                let (b, x) = (
                    input["issueId"].as_str().unwrap(),
                    input["relatedIssueId"].as_str().unwrap(),
                );
                let (Some(bi), Some(xi)) = (self.find_idx(b), self.find_idx(x)) else {
                    return not_found();
                };
                let (b, x) = (self.issues[bi].id.clone(), self.issues[xi].id.clone());
                let id = self.id("rel");
                self.relations.push(MRel {
                    id,
                    issue_id: b,
                    related_id: x,
                    kind: input["type"].as_str().unwrap().into(),
                });
                Self::data(json!({ "issueRelationCreate": { "success": true } }))
            }
            "AbRelationDelete" => {
                let id = v["id"].as_str().unwrap();
                let before = self.relations.len();
                self.relations.retain(|r| r.id != id);
                if self.relations.len() == before {
                    return not_found();
                }
                Self::data(json!({ "issueRelationDelete": { "success": true } }))
            }
            other => panic!("mock: unknown operation {other}"),
        }
    }

    fn respond_issue(&mut self, field: &str, ident: &str) -> (u16, Value) {
        if let Some(name) = self.strip_label_once.take() {
            self.remove_label(ident, &name);
        }
        Self::data(json!({ field: { "success": true, "issue": self.render(self.issue(ident)) } }))
    }

    fn apply_input(&mut self, ident: &str, input: &Map<String, Value>) {
        let label_ids = self.labels.iter().map(|l| l.id.clone()).collect::<Vec<_>>();
        let i = self.issue_mut(ident);
        for (k, v) in input {
            match k.as_str() {
                "teamId" => {}
                "title" => i.title = v.as_str().unwrap().into(),
                "description" => i.description = v.as_str().map(str::to_string),
                "stateId" => i.state_id = v.as_str().unwrap().into(),
                "priority" => i.priority = v.as_i64().unwrap(),
                "assigneeId" => i.assignee_id = v.as_str().map(str::to_string),
                "parentId" => i.parent_id = v.as_str().map(str::to_string),
                "labelIds" | "addedLabelIds" => {
                    for l in v.as_array().unwrap() {
                        let l = l.as_str().unwrap().to_string();
                        assert!(label_ids.contains(&l), "unknown label id {l}");
                        if !i.label_ids.contains(&l) {
                            i.label_ids.push(l);
                        }
                    }
                }
                "removedLabelIds" => {
                    let rm: Vec<&str> = v
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|x| x.as_str().unwrap())
                        .collect();
                    i.label_ids.retain(|l| !rm.contains(&l.as_str()));
                }
                other => panic!("mock: unsupported input field {other}"),
            }
        }
    }
}

/// Holds requests of one operation until released.
#[derive(Default)]
pub struct Gate {
    state: Mutex<(bool, bool)>,
    cv: Condvar,
}

impl Gate {
    fn pass(&self) {
        let mut st = self.state.lock().unwrap();
        st.0 = true;
        self.cv.notify_all();
        while !st.1 {
            st = self.cv.wait(st).unwrap();
        }
    }

    /// Waits until a request is held at the gate.
    pub fn wait_held(&self, timeout: Duration) -> bool {
        let st = self.state.lock().unwrap();
        let (st, _) = self.cv.wait_timeout_while(st, timeout, |s| !s.0).unwrap();
        st.0
    }

    pub fn release(&self) {
        self.state.lock().unwrap().1 = true;
        self.cv.notify_all();
    }
}

/// An operation name and its gate.
type GateEntry = (String, Arc<Gate>);

/// A shared mock.
#[derive(Clone, Default)]
pub struct MockLinear {
    pub state: Arc<Mutex<State>>,
    gates: Arc<Mutex<Vec<GateEntry>>>,
    /// (requesting thread name, operation), in arrival order.
    pub threads: Arc<Mutex<Vec<(String, String)>>>,
}

impl MockLinear {
    pub fn new(state: State) -> Self {
        Self {
            state: Arc::new(Mutex::new(state)),
            ..Self::default()
        }
    }

    pub fn standard() -> Self {
        Self::new(State::standard())
    }

    pub fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Holds every request of `op` until the gate is released.
    pub fn gate(&self, op: &str) -> Arc<Gate> {
        let g = Arc::new(Gate::default());
        self.gates.lock().unwrap().push((op.to_string(), g.clone()));
        g
    }

    pub fn requests(&self) -> usize {
        self.threads.lock().unwrap().len()
    }

    /// Asserts no request exceeded the complexity budget.
    pub fn assert_within_budget(&self) {
        let v = self.lock().violations.clone();
        assert!(v.is_empty(), "complexity budget violations: {v:?}");
    }

    fn arrive(&self, body: &[u8]) {
        let op = serde_json::from_slice::<Value>(body)
            .ok()
            .and_then(|v| v["operationName"].as_str().map(str::to_string))
            .unwrap_or_default();
        let name = std::thread::current().name().unwrap_or("?").to_string();
        self.threads.lock().unwrap().push((name, op.clone()));
        let gates: Vec<Arc<Gate>> = self
            .gates
            .lock()
            .unwrap()
            .iter()
            .filter(|(o, _)| *o == op)
            .map(|(_, g)| g.clone())
            .collect();
        for g in gates {
            g.pass();
        }
    }
}

/// The mock as an in-process transport.
pub struct InProcess(pub MockLinear);

impl LinearTransport for InProcess {
    fn post(&self, req: &RawRequest) -> Result<RawResponse, TransportError> {
        self.0.arrive(&req.body);
        let (status, body, headers) = self
            .0
            .lock()
            .handle_request(req.header("authorization"), &req.body);
        let mut r = RawResponse::json(status, &body);
        for (k, v) in headers {
            r = r.with_header(&k, v);
        }
        Ok(r)
    }
}

/// The mock on a loopback HTTP port (`POST /graphql`).
pub struct MockServer {
    _rt: tokio::runtime::Runtime,
    pub url: String,
    pub mock: MockLinear,
}

impl MockServer {
    pub fn start(mock: MockLinear) -> Self {
        use axum::Router;
        use axum::body::Bytes;
        use axum::extract::State as AxState;
        use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
        use axum::response::{IntoResponse, Response};

        async fn handler(
            AxState(mock): AxState<MockLinear>,
            headers: HeaderMap,
            body: Bytes,
        ) -> Response {
            let auth = headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let (status, body, hs) = tokio::task::block_in_place(|| {
                mock.arrive(&body);
                mock.lock().handle_request(auth.as_deref(), &body)
            });
            let mut resp =
                (StatusCode::from_u16(status).unwrap(), axum::Json(body)).into_response();
            for (k, v) in hs {
                resp.headers_mut().insert(
                    HeaderName::from_bytes(k.as_bytes()).unwrap(),
                    HeaderValue::from_str(&v).unwrap(),
                );
            }
            resp
        }

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let listener = rt
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/graphql", axum::routing::post(handler))
            .with_state(mock.clone());
        rt.spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            _rt: rt,
            url: format!("http://{addr}/graphql"),
            mock,
        }
    }
}
