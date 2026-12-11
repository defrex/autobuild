//! The per-session context and `ticket.list/get/validate`. Writes live in
//! [`crate::writes`] and [`crate::blockers`], search in [`crate::search`].

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use ab_ticket_protocol::{
    DiagnosticLevel, InitializeParams, TicketGetParams, TicketGetResult, TicketListParams,
    TicketListResult, TicketValidateResult, WireTicket,
};
use serde_json::{Value, json};

use crate::client::{GqlResponse, LinearClient, is_not_found};
use crate::config::{AdapterConfig, ConfigReport};
use crate::error::AdapterError;
use crate::ids::{IssueRef, parse_ref, split_identifier};
use crate::labels::{LabelInfo, NodeLabel};
use crate::mapping::{Gone, classify, status_of, to_wire};
use crate::model::{Conn, Issue, LabelRef, Relation, decode_field, decode_page};
use crate::queries;
use crate::status::Status;
use crate::sys::{Clock, EnvSource};
use crate::team::{StateMap, Team, WorkflowState};
use crate::transport::LinearTransport;
use crate::users::UserInfo;

/// Test-only override of the watch poll interval, in milliseconds (at least
/// [`MIN_TEST_POLL_INTERVAL`]). Core strips `AB_*` from adapter children,
/// so only an explicit `env` wrapper in `[tickets].command` sets it.
pub const POLL_INTERVAL_ENV: &str = "AB_LINEAR_POLL_INTERVAL_MS";
pub const MIN_TEST_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// Most pages one listing reads (25 issues each).
pub const MAX_PAGES: usize = 200;
/// Most `ready but unassigned` diagnostics listed before a summary line.
pub const MAX_UNASSIGNED_DIAGNOSTICS: usize = 10;

/// Diagnostic codes of the read path and the watch (tickets.md §3.3, §6.6).
pub mod diag_code {
    pub const OMITTED: &str = "omitted";
    pub const READY_UNASSIGNED: &str = "ready_unassigned";
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn poll_interval(params: &InitializeParams, env: &dyn EnvSource) -> Duration {
    if let Some(ms) = env
        .var(POLL_INTERVAL_ENV)
        .and_then(|v| v.trim().parse::<u64>().ok())
    {
        return Duration::from_millis(ms).max(MIN_TEST_POLL_INTERVAL);
    }
    Duration::from_secs(params.config.poll_interval_seconds.max(1))
}

/// One structured read-path diagnostic.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diag {
    pub level: DiagnosticLevel,
    pub code: &'static str,
    pub message: String,
}

/// A client bound to one call: `proceed` (the watch's cancellation check)
/// is consulted before every request.
#[derive(Clone, Copy)]
pub struct Api<'a> {
    pub client: &'a LinearClient,
    pub proceed: Option<&'a dyn Fn() -> bool>,
}

impl Api<'_> {
    pub fn q(&self, op: &str, query: &str, vars: Value) -> Result<GqlResponse, AdapterError> {
        self.client.query(op, query, vars, self.proceed)
    }
}

/// The viewer (`me`).
#[derive(Clone, Debug, PartialEq)]
pub struct Viewer {
    pub id: String,
    pub display_name: String,
}

/// Per-session state built at `initialize`. Configuration and credential
/// problems are kept and surfaced per call (and by `ticket.validate`).
pub struct Ctx {
    pub cfg: AdapterConfig,
    pub report: ConfigReport,
    pub client: Result<LinearClient, AdapterError>,
    pub clock: Arc<dyn Clock>,
    pub poll_interval: Duration,
    team: Mutex<Option<Arc<Team>>>,
    viewer: Mutex<Option<Viewer>>,
    /// Positive-only memo of resolved labels (lowercased name → label).
    pub(crate) labels: Mutex<HashMap<String, LabelInfo>>,
    /// Positive-only memo of resolved users (lowercased input → user).
    pub(crate) users: Mutex<HashMap<String, UserInfo>>,
}

/// The outcome of reading one issue of ours by reference.
pub(crate) enum Lookup {
    Found(Box<Issue>),
    /// Missing or trashed.
    Missing,
    /// Archived in an open state.
    Archived,
    /// The identifier now resolves to another team's issue.
    Moved(String),
    OutOfScope,
}

impl Ctx {
    pub fn new(
        params: &InitializeParams,
        env: Arc<dyn EnvSource>,
        clock: Arc<dyn Clock>,
        transport: Arc<dyn LinearTransport>,
    ) -> Self {
        let (cfg, report) = crate::config::parse(params);
        let client = LinearClient::from_env(env.as_ref(), transport, clock.clone());
        Self {
            cfg,
            report,
            client,
            poll_interval: poll_interval(params, env.as_ref()),
            clock,
            team: Mutex::new(None),
            viewer: Mutex::new(None),
            labels: Mutex::new(HashMap::new()),
            users: Mutex::new(HashMap::new()),
        }
    }

    pub fn scope(&self) -> Option<&str> {
        self.cfg.scope_label.as_deref()
    }

    pub fn in_scope(&self, issue: &Issue) -> bool {
        self.scope().is_none_or(|s| issue.has_label_ci(s))
    }

    fn config_error(&self) -> Option<AdapterError> {
        (!self.report.errors.is_empty()).then(|| {
            AdapterError::invalid_input(format!(
                "invalid ticket configuration: {}",
                self.report.errors.join("; ")
            ))
        })
    }

    /// Configuration and credential gate, without HTTP.
    pub fn gate(&self) -> Result<Api<'_>, AdapterError> {
        self.gate_with(None)
    }

    pub fn gate_with<'a>(
        &'a self,
        proceed: Option<&'a dyn Fn() -> bool>,
    ) -> Result<Api<'a>, AdapterError> {
        if let Some(e) = self.config_error() {
            return Err(e);
        }
        let client = self.client.as_ref().map_err(Clone::clone)?;
        Ok(Api { client, proceed })
    }

    /// The team with its state mapping, memoized (positive only); errors
    /// in the mapping are configuration errors (`-32002`).
    pub fn team(&self, api: &Api<'_>) -> Result<Arc<Team>, AdapterError> {
        let team = self.team_raw(api)?;
        if !team.map.errors.is_empty() {
            return Err(AdapterError::invalid_input(format!(
                "invalid [tickets.linear].state_map: {}",
                team.map.errors.join("; ")
            )));
        }
        Ok(team)
    }

    pub(crate) fn team_raw(&self, api: &Api<'_>) -> Result<Arc<Team>, AdapterError> {
        if let Some(t) = lock(&self.team).clone() {
            return Ok(t);
        }
        let key = &self.cfg.team_key;
        let r = api.q("AbTeam", queries::TEAM, json!({ "key": key }))?;
        #[derive(serde::Deserialize)]
        struct T {
            id: String,
            key: String,
            #[serde(default)]
            name: String,
            #[serde(default)]
            states: Conn<WorkflowState>,
        }
        let conn: Conn<T> = decode_field(&r.data, "teams", "AbTeam")?.unwrap_or_default();
        let Some(t) = conn
            .nodes
            .into_iter()
            .find(|t| t.key.eq_ignore_ascii_case(key))
        else {
            return Err(AdapterError::auth(format!(
                "Linear team `{key}` not found or not accessible with this API key; check [tickets.linear].team_key"
            )));
        };
        let map = StateMap::resolve(&t.key, &t.states.nodes, &self.cfg.state_map);
        let team = Arc::new(Team {
            id: t.id,
            key: t.key.to_ascii_uppercase(),
            name: t.name,
            states: t.states.nodes,
            map,
        });
        *lock(&self.team) = Some(team.clone());
        Ok(team)
    }

    /// The API key's user, memoized (positive only).
    pub fn viewer(&self, api: &Api<'_>) -> Result<Viewer, AdapterError> {
        if let Some(v) = lock(&self.viewer).clone() {
            return Ok(v);
        }
        let r = api.q("AbViewer", queries::VIEWER, json!({}))?;
        let v = r
            .data
            .get("viewer")
            .and_then(|v| {
                Some(Viewer {
                    id: v.get("id")?.as_str()?.to_string(),
                    display_name: v.get("displayName")?.as_str()?.to_string(),
                })
            })
            .ok_or_else(|| AdapterError::upstream("linear AbViewer: response has no viewer"))?;
        *lock(&self.viewer) = Some(v.clone());
        Ok(v)
    }

    /// Reads every remaining label page of `issue`.
    pub fn complete_labels(&self, api: &Api<'_>, issue: &mut Issue) -> Result<(), AdapterError> {
        if issue.labels.truncated() {
            let all: Vec<LabelRef> = self.follow(
                api,
                &issue.id,
                "AbIssueLabels",
                queries::ISSUE_LABELS,
                "labels",
            )?;
            issue.labels = Conn {
                nodes: all,
                page_info: None,
            };
        }
        Ok(())
    }

    /// Whether `issue` carries the scope label. The first label page can
    /// miss it (more than 20 labels), so a truncated page that does not
    /// show it is completed before deciding.
    pub fn scoped(&self, api: &Api<'_>, issue: &mut Issue) -> Result<bool, AdapterError> {
        if self.in_scope(issue) {
            return Ok(true);
        }
        if !issue.labels.truncated() {
            return Ok(false);
        }
        self.complete_labels(api, issue)?;
        Ok(self.in_scope(issue))
    }

    /// Reads every remaining label / relation page of `issue`.
    pub fn complete(&self, api: &Api<'_>, issue: &mut Issue) -> Result<(), AdapterError> {
        self.complete_labels(api, issue)?;
        if issue.inverse_relations.truncated() {
            let all: Vec<Relation> = self.follow(
                api,
                &issue.id,
                "AbIssueRelations",
                queries::ISSUE_RELATIONS,
                "inverseRelations",
            )?;
            issue.inverse_relations = Conn {
                nodes: all,
                page_info: None,
            };
        }
        Ok(())
    }

    fn follow<T: serde::de::DeserializeOwned>(
        &self,
        api: &Api<'_>,
        id: &str,
        op: &str,
        query: &str,
        field: &str,
    ) -> Result<Vec<T>, AdapterError> {
        let mut out = Vec::new();
        let mut after: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let r = api.q(op, query, json!({ "id": id, "after": after }))?;
            let issue = r
                .data
                .get("issue")
                .ok_or_else(|| AdapterError::upstream(format!("linear {op}: no issue")))?;
            let (nodes, next) = decode_page::<T>(issue, field, op)?;
            out.extend(nodes);
            match next {
                Some(c) if Some(&c) != after.as_ref() => after = Some(c),
                Some(_) => {
                    return Err(AdapterError::upstream(format!(
                        "linear {op}: pagination cursor did not advance"
                    )));
                }
                None => return Ok(out),
            }
        }
        Err(AdapterError::upstream(format!(
            "linear {op}: more than {MAX_PAGES} pages"
        )))
    }

    /// `issue(id:)` by identifier or UUID, completed; `None` when Linear
    /// answers entity-not-found.
    pub fn read_issue(&self, api: &Api<'_>, id: &str) -> Result<Option<Issue>, AdapterError> {
        let r = match api.q("AbIssue", queries::ISSUE, json!({ "id": id })) {
            Ok(r) => r,
            Err(e) if is_not_found(&e) => return Ok(None),
            Err(e) => return Err(e),
        };
        let Some(mut issue) = decode_field::<Issue>(&r.data, "issue", "AbIssue")? else {
            return Ok(None);
        };
        self.complete(api, &mut issue)?;
        Ok(Some(issue))
    }

    /// Reads every page of an issue connection.
    pub(crate) fn list_pages(
        &self,
        api: &Api<'_>,
        op: &str,
        query: &str,
        field: &str,
        vars: Value,
    ) -> Result<(Vec<Issue>, Option<i64>), AdapterError> {
        let mut out = Vec::new();
        let mut first_date = None;
        let mut after: Option<String> = None;
        for page in 0..MAX_PAGES {
            let mut v = vars.clone();
            v["after"] = json!(after);
            let r = api.q(op, query, v)?;
            if page == 0 {
                first_date = r.date_ms;
            }
            let (nodes, next) = decode_page::<Issue>(&r.data, field, op)?;
            out.extend(nodes);
            match next {
                Some(c) if Some(&c) != after.as_ref() => after = Some(c),
                Some(_) => {
                    return Err(AdapterError::upstream(format!(
                        "linear {op}: pagination cursor did not advance"
                    )));
                }
                None => return Ok((out, first_date)),
            }
        }
        Err(AdapterError::upstream(format!(
            "linear {op}: team has more than {} matching issues; a single listing is capped at {MAX_PAGES} pages",
            MAX_PAGES * queries::PAGE_SIZE
        )))
    }

    /// The listing filter: our team, plus the scope label when set.
    pub(crate) fn base_filter(&self, team: &Team) -> Value {
        let mut f = json!({ "team": { "id": { "eq": team.id } } });
        if let Some(s) = self.scope() {
            f["labels"] = json!({ "some": { "name": { "eqIgnoreCase": s } } });
        }
        f
    }

    /// Looks up one of our issues by reference (no scope or team leniency).
    pub(crate) fn lookup(
        &self,
        api: &Api<'_>,
        team: &Team,
        r: &IssueRef,
    ) -> Result<Lookup, AdapterError> {
        let id = r.identifier(&team.key);
        let Some(issue) = self.read_issue(api, &id)? else {
            return Ok(Lookup::Missing);
        };
        match classify(&issue) {
            Err(Gone::Trashed) => return Ok(Lookup::Missing),
            Err(Gone::ArchivedOpen) => return Ok(Lookup::Archived),
            Ok(()) => {}
        }
        if !issue.team.key.eq_ignore_ascii_case(&team.key) {
            return Ok(Lookup::Moved(issue.canonical_id()));
        }
        if !self.in_scope(&issue) {
            return Ok(Lookup::OutOfScope);
        }
        Ok(Lookup::Found(Box::new(issue)))
    }

    pub(crate) fn foreign_error(&self, key: &str, number: u64) -> AdapterError {
        AdapterError::not_found(format!(
            "{} belongs to team {key}; this install manages {}",
            crate::ids::fmt_id(key, number),
            self.cfg.team_key
        ))
    }

    pub(crate) fn out_of_scope_error(&self, id: &str) -> AdapterError {
        AdapterError::not_found(format!(
            "{id} is out of scope: it does not carry the `{}` label ([tickets].scope_label)",
            self.scope().unwrap_or_default()
        ))
    }

    /// A write's target: found, live, ours and in scope, else `-32001`.
    pub(crate) fn resolve_target(
        &self,
        api: &Api<'_>,
        team: &Team,
        raw: &str,
    ) -> Result<Issue, AdapterError> {
        let r = parse_ref(raw, &team.key)?;
        let id = r.identifier(&team.key);
        if let IssueRef::Foreign { key, number } = &r {
            return Err(self.foreign_error(key, *number));
        }
        match self.lookup(api, team, &r)? {
            Lookup::Found(i) => Ok(*i),
            Lookup::Missing => Err(AdapterError::not_found(format!("ticket {id} not found"))),
            Lookup::Archived => Err(AdapterError::not_found(format!(
                "{id} is archived in Linear; unarchive it first"
            ))),
            Lookup::Moved(now) => Err(AdapterError::not_found(format!(
                "{id} moved to another team (now {now})"
            ))),
            Lookup::OutOfScope => Err(self.out_of_scope_error(&id)),
        }
    }

    /// Resolves `ready_assignee` to the display name listings filter by.
    pub(crate) fn ready_name(&self, api: &Api<'_>) -> Result<Option<String>, AdapterError> {
        match self.cfg.ready_assignee.as_deref() {
            None => Ok(None),
            Some("me") => Ok(Some(self.viewer(api)?.display_name)),
            Some(n) => Ok(Some(n.to_string())),
        }
    }

    pub fn list(&self, params: TicketListParams) -> Result<TicketListResult, AdapterError> {
        let api = self.gate()?;
        let team = self.team(&api)?;
        let status = params
            .status
            .as_deref()
            .map(Status::parse_param)
            .transpose()?;
        let include_archived = params.include_closed || status.is_some_and(Status::is_closed);
        let mut filter = self.base_filter(&team);
        match status {
            Some(s) => {
                let ids = team.map.ids_reading_as(&team.states, s);
                if ids.is_empty() {
                    return Ok(TicketListResult::default());
                }
                filter["state"] = json!({ "id": { "in": ids } });
            }
            None if !params.include_closed => {
                filter["state"] = json!({ "type": { "nin": ["completed", "canceled"] } });
            }
            None => {}
        }
        let (issues, _) = self.list_pages(
            &api,
            "AbIssueList",
            queries::ISSUE_LIST,
            "issues",
            json!({ "filter": filter, "includeArchived": include_archived }),
        )?;
        // `ready_assignee` filters only ready listings; unfiltered listings
        // stay complete because they feed the mirror.
        let ready_name = match status {
            Some(Status::Ready) => self.ready_name(&api)?,
            _ => None,
        };
        let mut by_id: HashMap<String, Issue> = HashMap::new();
        for i in issues {
            by_id.insert(i.id.clone(), i);
        }
        let mut issues: Vec<Issue> = by_id.into_values().collect();
        issues.sort_by_key(Issue::number);
        let mut tickets = Vec::new();
        let mut diags = Vec::new();
        // Open ready issues the `ready_assignee` filter drops, kept only
        // for the `ready but unassigned` diagnostic (tickets.md §6.5).
        let mut ready_unassigned: Vec<WireTicket> = Vec::new();
        for mut issue in issues {
            if classify(&issue).is_err() || !issue.team.key.eq_ignore_ascii_case(&team.key) {
                continue;
            }
            match self.scoped(&api, &mut issue) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(e) if e.is_fatal_for_reads() => return Err(e),
                Err(e) => {
                    diags.push(format!(
                        "linear {}: could not read labels: {}; omitted",
                        issue.canonical_id(),
                        e.message
                    ));
                    continue;
                }
            }
            let st = status_of(&issue, &team);
            let keep = match status {
                Some(s) => st == s,
                None => params.include_closed || !st.is_closed(),
            };
            if !keep {
                continue;
            }
            let assigned = ready_name.as_ref().is_none_or(|n| {
                issue
                    .assignee
                    .as_ref()
                    .is_some_and(|a| a.display_name.eq_ignore_ascii_case(n))
            });
            if !assigned {
                if st == Status::Ready && issue.assignee.is_none() {
                    // `ready_labels` matching needs every label.
                    if !self.cfg.ready_labels.is_empty() {
                        match self.complete_labels(&api, &mut issue) {
                            Ok(()) => {}
                            Err(e) if e.is_fatal_for_reads() => return Err(e),
                            Err(_) => continue,
                        }
                    }
                    ready_unassigned.push(to_wire(&issue, &team, self.scope()));
                }
                continue;
            }
            match self.complete(&api, &mut issue) {
                Ok(()) => tickets.push(to_wire(&issue, &team, self.scope())),
                Err(e) if e.is_fatal_for_reads() => return Err(e),
                Err(e) => diags.push(format!(
                    "linear {}: could not read relations: {}; omitted",
                    issue.canonical_id(),
                    e.message
                )),
            }
        }
        if matches!(status, None | Some(Status::Ready))
            && let Some(ra) = &self.cfg.ready_assignee
        {
            let refs: Vec<&WireTicket> = tickets.iter().chain(&ready_unassigned).collect();
            diags.extend(unassigned_ready_diagnostics(
                ra,
                &self.cfg.ready_labels,
                self.scope(),
                &refs,
            ));
        }
        Ok(TicketListResult {
            tickets,
            diagnostics: diags,
        })
    }

    pub fn get(&self, params: TicketGetParams) -> Result<TicketGetResult, AdapterError> {
        let api = self.gate()?;
        let team = self.team(&api)?;
        let r = parse_ref(&params.id, &team.key)?;
        if let IssueRef::Foreign { key, number } = &r {
            return Err(self.foreign_error(key, *number));
        }
        let id = r.identifier(&team.key);
        let none = |diagnostics: Vec<String>| TicketGetResult {
            ticket: None,
            diagnostics,
            resolved_id: Some(id.clone()),
        };
        Ok(match self.lookup(&api, &team, &r)? {
            Lookup::Found(issue) => TicketGetResult {
                ticket: Some(to_wire(&issue, &team, self.scope())),
                diagnostics: Vec::new(),
                resolved_id: Some(id.clone()),
            },
            Lookup::Missing => none(Vec::new()),
            Lookup::Archived => none(vec![format!("{id} is archived in Linear")]),
            Lookup::Moved(now) => none(vec![format!("{id} moved to another team (now {now})")]),
            Lookup::OutOfScope => return Err(self.out_of_scope_error(&id)),
        })
    }

    /// `initialize` warnings: configuration problems, without HTTP.
    pub fn init_warnings(&self) -> Vec<String> {
        let mut w = Vec::new();
        if !self.report.errors.is_empty() {
            w.push(format!(
                "invalid ticket configuration (every operation fails until fixed): {}",
                self.report.errors.join("; ")
            ));
        }
        w.extend(self.report.warnings.iter().cloned());
        w
    }

    /// `authenticated_user` for `ready_assignee = "me"`, or a warning.
    pub fn init_identity(&self) -> (Option<String>, Option<String>) {
        if self.cfg.ready_assignee.as_deref() != Some("me") {
            return (None, None);
        }
        let resolved = self.gate().and_then(|api| self.viewer(&api));
        match resolved {
            Ok(v) => (Some(v.display_name), None),
            Err(e) => (
                None,
                Some(format!(
                    "could not resolve `ready_assignee = \"me\"` to a Linear user: {}",
                    e.message
                )),
            ),
        }
    }

    /// `ticket.validate` (tickets.md §6.1): ordered, read-only checks; later
    /// network checks are skipped once a prerequisite fails.
    pub fn validate(&self) -> TicketValidateResult {
        let mut errors = self.report.errors.clone();
        let mut warnings = self.report.warnings.clone();
        let done = |errors: Vec<String>, warnings: Vec<String>| TicketValidateResult {
            ok: errors.is_empty(),
            errors,
            warnings,
        };
        if !errors.is_empty() {
            return done(errors, warnings);
        }
        let api = match self.gate() {
            Ok(a) => a,
            Err(e) => {
                errors.push(e.message);
                return done(errors, warnings);
            }
        };
        let viewer = match self.viewer(&api) {
            Ok(v) => v,
            Err(e) => {
                errors.push(format!(
                    "the Linear API key was not accepted: {}",
                    e.message
                ));
                return done(errors, warnings);
            }
        };
        let team = match self.team_raw(&api) {
            Ok(t) => t,
            Err(e) => {
                errors.push(e.message);
                return done(errors, warnings);
            }
        };
        errors.extend(team.map.errors.iter().cloned());
        warnings.extend(team.map.warnings.iter().cloned());
        let check = |name: &str| crate::labels::lookup(self, &api, &team, name);
        if let Some(scope) = self.scope() {
            match check(scope) {
                Ok(Some(_)) => {}
                Ok(None) => warnings.push(format!(
                    "scope label `{scope}` does not exist in team {} yet: no issue is in scope until the first `ab ticket create` creates it (or it is added in Linear)",
                    team.key
                )),
                Err(e) => warnings.push(format!("could not check scope label `{scope}`: {}", e.message)),
            }
        }
        for l in &self.cfg.ready_labels {
            match check(l) {
                Ok(Some(_)) => {}
                Ok(None) => warnings.push(format!(
                    "ready label `{l}` does not exist in team {}; no issue can be ready for intake until it is created in Linear",
                    team.key
                )),
                Err(e) => warnings.push(format!("could not check ready label `{l}`: {}", e.message)),
            }
        }
        match crate::labels::node_label(self, &api, &team) {
            Ok(NodeLabel::Exact(_)) => {}
            Ok(NodeLabel::Missing) => warnings.push(format!(
                "the `node` label (integration nodes) does not exist in team {} yet; it is created automatically on first use",
                team.key
            )),
            Err(e) => errors.push(e.message),
        }
        match self.cfg.ready_assignee.as_deref() {
            None | Some("me") => {}
            Some(name) => match crate::users::find(self, &api, name) {
                Ok(users) => {
                    if !users
                        .iter()
                        .any(|u| u.display_name.eq_ignore_ascii_case(name))
                    {
                        match users.iter().find(|u| u.email.eq_ignore_ascii_case(name)) {
                            Some(u) => errors.push(format!(
                                "`ready_assignee = \"{name}\"` is an email; set it to the display name `{}`",
                                u.display_name
                            )),
                            None => errors.push(format!(
                                "`ready_assignee = \"{name}\"` matches no Linear user's display name"
                            )),
                        }
                    }
                }
                Err(e) => warnings.push(format!("could not check ready_assignee: {}", e.message)),
            },
        }
        if let Some(name) = self.cfg.create_assignee.as_deref() {
            match crate::users::resolve(self, &api, name) {
                Ok(_) => {}
                Err(e) if e.code == ab_ticket_protocol::ERR_INVALID_INPUT => errors.push(e.message),
                Err(e) => warnings.push(format!("could not check create_assignee: {}", e.message)),
            }
        }
        let _ = viewer;
        done(errors, warnings)
    }
}

/// Bounded `ready but unassigned` diagnostics over projected tickets.
pub fn unassigned_ready_diagnostics(
    ready_assignee: &str,
    ready_labels: &[String],
    scope: Option<&str>,
    tickets: &[&WireTicket],
) -> Vec<String> {
    let team_key = tickets
        .first()
        .and_then(|t| split_identifier(&t.id))
        .map(|(k, _)| k)
        .unwrap_or_default();
    let mut hits: Vec<&str> = tickets
        .iter()
        .filter(|t| t.status == "ready" && t.assignees.is_empty())
        .filter(|t| {
            ready_labels.iter().all(|r| {
                crate::mapping::is_scope(r, scope)
                    || t.labels.iter().any(|l| l.eq_ignore_ascii_case(r))
            })
        })
        .map(|t| t.id.as_str())
        .collect();
    hits.sort_by(|a, b| crate::ids::cmp_ids(&team_key, a, b));
    hits.dedup();
    let mut out: Vec<String> = hits
        .iter()
        .take(MAX_UNASSIGNED_DIAGNOSTICS)
        .map(|id| {
            format!(
                "linear {id}: ready but unassigned — [tickets].ready_assignee (`{ready_assignee}`) only takes issues assigned to that user; assign it to make it eligible"
            )
        })
        .collect();
    if hits.len() > MAX_UNASSIGNED_DIAGNOSTICS {
        out.push(format!(
            "linear: {} more ready issues are unassigned",
            hits.len() - MAX_UNASSIGNED_DIAGNOSTICS
        ));
    }
    out
}
