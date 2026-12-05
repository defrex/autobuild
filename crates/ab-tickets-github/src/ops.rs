//! The per-session context and `ticket.list/get/validate` against one
//! repository. Writes live in [`crate::writes`] and [`crate::blockers`].

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

use ab_github::{
    Clock, CommandRunner, EnvSource, GitHubApiError, GitHubClient, GitHubTransport, RepoError,
    RepoSlug, resolve_repo,
};
use ab_ticket_protocol::{
    ERR_RATE_LIMITED, InitializeParams, TicketGetParams, TicketGetResult, TicketListParams,
    TicketListResult, TicketValidateResult,
};
use serde_json::json;

use crate::assignees::{check_login_form, unassigned_ready_diagnostics};
use crate::config::{AdapterConfig, ConfigReport};
use crate::error::AdapterError;
use crate::github::GitHubRepo;
use crate::ids::{fmt_id, parse_id};
use crate::mapping::{
    Classified, Issue, ReopenVerdict, ResolvedState, Status, classify, conflict_message,
    labels_eq_ci, reopen_verdict, to_wire,
};
use crate::relations::RelCache;

/// Per-session state built at `initialize`. Repository and client failures
/// are kept and surfaced per call (and by `ticket.validate`).
pub struct Ctx {
    pub cfg: AdapterConfig,
    pub report: ConfigReport,
    pub slug: Result<RepoSlug, RepoError>,
    pub client: Result<GitHubClient, GitHubApiError>,
    pub clock: Arc<dyn Clock>,
    pub known_labels: Mutex<HashSet<String>>,
    /// Positive-only memo of `GET /user`.
    pub viewer: Mutex<Option<String>>,
    /// Lowercased logins known to be assignable (positive-only).
    pub assignable: Mutex<HashSet<String>>,
    /// The exact `node` label is known to exist.
    pub node_label_ok: Mutex<bool>,
}

/// The outcome of classifying one issue on the read path (relations are
/// hydrated afterwards, only for issues that survive filtering).
pub(crate) enum Read {
    Ticket(Box<Issue>, Status, Option<String>),
    Pr,
    Conflict(String),
    Undecidable(String),
    Failed(AdapterError),
}

fn undecidable_list_message(n: u64, label: &str) -> String {
    let id = fmt_id(n);
    format!(
        "github {id}: reopened issue carries `{label}` but neither the reopen nor the label event is among the last 100 label/reopen events; omitted until repaired — run `ab ticket update {id} --status <state>` to repair"
    )
}

fn undecidable_update_message(n: u64) -> String {
    format!(
        "state of {} cannot be determined (reopened; label history beyond the last 100 events); pass --status to repair",
        fmt_id(n)
    )
}

pub(crate) fn dropped_labels(op: &str, issue: &Issue) -> AdapterError {
    AdapterError::auth(format!(
        "github {op}: token lacks triage/push access; label changes were dropped on {} ({})",
        fmt_id(issue.number),
        issue.html_url
    ))
}

impl Ctx {
    pub fn new(
        params: &InitializeParams,
        env: Arc<dyn EnvSource>,
        runner: Arc<dyn CommandRunner>,
        clock: Arc<dyn Clock>,
        transport: Arc<dyn GitHubTransport>,
    ) -> Self {
        let (cfg, report) = AdapterConfig::from_init(params);
        let slug = resolve_repo(
            cfg.repo.as_deref(),
            Path::new(&params.repo_root),
            runner.as_ref(),
        );
        let client = GitHubClient::from_env(env, runner, clock.clone(), transport)
            .user_agent(format!("ab-tickets-github/{}", crate::VERSION))
            .build();
        Self {
            cfg,
            report,
            slug,
            client,
            clock,
            known_labels: Mutex::new(HashSet::new()),
            viewer: Mutex::new(None),
            assignable: Mutex::new(HashSet::new()),
            node_label_ok: Mutex::new(false),
        }
    }

    /// `initialize` warnings: config warnings plus a summary of config errors.
    pub fn init_warnings(&self) -> Vec<String> {
        let mut out = self.report.warnings.clone();
        if !self.report.errors.is_empty() {
            out.push(format!(
                "github adapter configuration is invalid; ticket operations are refused until fixed (run `ab ticket validate`): {}",
                self.report.errors.join("; ")
            ));
        }
        out
    }

    /// The common pre-request gate: config errors (B1), then repository and
    /// credential resolution. Never performs HTTP.
    pub(crate) fn gate(&self) -> Result<GitHubRepo<'_>, AdapterError> {
        if !self.report.errors.is_empty() {
            return Err(AdapterError::invalid_input(format!(
                "github adapter configuration is invalid (run `ab ticket validate`): {}",
                self.report.errors.join("; ")
            )));
        }
        let slug = self
            .slug
            .as_ref()
            .map_err(|e| AdapterError::invalid_input(e.to_string()))?;
        let client = self
            .client
            .as_ref()
            .map_err(|e| AdapterError::from_github(e, self.clock.now()))?;
        client
            .credentials()
            .current()
            .map_err(|e| AdapterError::auth(e.to_string()))?;
        Ok(GitHubRepo {
            client,
            slug,
            clock: self.clock.as_ref(),
            known_labels: &self.known_labels,
        })
    }

    /// Strips the stale state label and verifies GitHub kept the result.
    fn heal(&self, gh: &GitHubRepo<'_>, issue: &Issue, label: &str) -> Result<Issue, AdapterError> {
        let sent: Vec<String> = issue
            .label_names()
            .into_iter()
            .filter(|l| !l.eq_ignore_ascii_case(label))
            .collect();
        let healed = gh.patch_issue(issue.number, json!({ "labels": sent }))?;
        if !labels_eq_ci(&healed.label_names(), &sent) {
            return Err(dropped_labels("heal", issue));
        }
        Ok(healed)
    }

    pub(crate) fn read_one(&self, gh: &GitHubRepo<'_>, issue: Issue) -> Result<Read, AdapterError> {
        let sl = &self.cfg.state_labels;
        Ok(match classify(&issue, sl) {
            Classified::Pr => Read::Pr,
            Classified::Conflict { labels } => {
                Read::Conflict(conflict_message(issue.number, &labels))
            }
            Classified::Open { state } => Read::Ticket(Box::new(issue), state, None),
            Classified::Closed { state, diagnostic } => {
                Read::Ticket(Box::new(issue), state, diagnostic)
            }
            Classified::NeedsReopenCheck { label, state } => {
                match gh.reopen_timeline(issue.number) {
                    Err(e) if e.code == ERR_RATE_LIMITED => return Err(e),
                    Err(e) => Read::Failed(e.context("could not check reopen history: ")),
                    Ok(nodes) => match reopen_verdict(&nodes, &label) {
                        ReopenVerdict::Fresh => Read::Ticket(Box::new(issue), state, None),
                        ReopenVerdict::Undecidable => {
                            Read::Undecidable(undecidable_list_message(issue.number, &label))
                        }
                        ReopenVerdict::Stale => match self.heal(gh, &issue, &label) {
                            Ok(healed) => Read::Ticket(Box::new(healed), Status::Triage, None),
                            Err(e) if e.is_fatal_for_reads() => return Err(e),
                            Err(e) => Read::Failed(e.context("stale label heal failed: ")),
                        },
                    },
                }
            }
        })
    }

    pub fn list(&self, params: TicketListParams) -> Result<TicketListResult, AdapterError> {
        let gh = self.gate()?;
        let status = params
            .status
            .as_deref()
            .map(Status::parse_param)
            .transpose()?;
        let state = match status {
            Some(s) if s.is_closed() => "closed",
            None if params.include_closed => "all",
            _ => "open",
        };
        let mut issues = gh.list_issues(state)?;
        issues.sort_by_key(|i| i.number);
        let mut cache: RelCache = issues.iter().map(|i| (i.number, Some(i.clone()))).collect();
        // `ready_assignee` filters only ready listings; unfiltered listings
        // stay complete because they feed the mirror.
        let ready_login = match (status, &self.cfg.ready_assignee) {
            (Some(Status::Ready), Some(a)) => {
                self.resolve_logins(&gh, std::slice::from_ref(a))?.pop()
            }
            _ => None,
        };
        let mut out = TicketListResult::default();
        let mut ready_open: Vec<Issue> = Vec::new();
        let mut kept: Vec<(Issue, Status)> = Vec::new();
        for issue in issues {
            let n = issue.number;
            match self.read_one(&gh, issue)? {
                Read::Ticket(i, st, diag) => {
                    out.diagnostics.extend(diag);
                    if st == Status::Ready && i.is_open() {
                        ready_open.push((*i).clone());
                    }
                    let keep = match status {
                        Some(s) => st == s,
                        None => params.include_closed || !st.is_closed(),
                    };
                    let assigned = ready_login.as_ref().is_none_or(|login| {
                        i.assignee_logins()
                            .iter()
                            .any(|a| a.eq_ignore_ascii_case(login))
                    });
                    if keep && assigned {
                        kept.push((*i, st));
                    }
                }
                Read::Pr => {}
                Read::Conflict(msg) | Read::Undecidable(msg) => out.diagnostics.push(msg),
                Read::Failed(e) => {
                    out.diagnostics
                        .push(format!("github {}: {}; omitted", fmt_id(n), e.message))
                }
            }
        }
        if matches!(status, None | Some(Status::Ready))
            && let Some(ra) = &self.cfg.ready_assignee
        {
            let refs: Vec<&Issue> = ready_open.iter().collect();
            out.diagnostics.extend(unassigned_ready_diagnostics(
                ra,
                &self.cfg.ready_labels,
                &refs,
            ));
        }
        for (issue, st) in kept {
            let n = issue.number;
            cache.insert(n, Some(issue.clone()));
            match self.hydrate(&gh, &issue, &mut cache, None) {
                Ok(rel) => out.tickets.push(to_wire(&issue, st, &rel)),
                Err(e) if e.is_fatal_for_reads() => return Err(e),
                Err(e) => out.diagnostics.push(format!(
                    "github {}: could not read relations: {}; omitted",
                    fmt_id(n),
                    e.message
                )),
            }
        }
        Ok(out)
    }

    pub fn get(&self, params: TicketGetParams) -> Result<TicketGetResult, AdapterError> {
        let gh = self.gate()?;
        let n = parse_id(&params.id)?;
        let Some(issue) = gh.get_issue(n)? else {
            return Ok(TicketGetResult {
                ticket: None,
                diagnostics: Vec::new(),
                resolved_id: Some(fmt_id(n)),
            });
        };
        match self.read_one(&gh, issue)? {
            Read::Ticket(i, st, diag) => {
                let mut cache = RelCache::from([(i.number, Some((*i).clone()))]);
                let rel = self.hydrate(&gh, &i, &mut cache, None)?;
                Ok(TicketGetResult {
                    ticket: Some(to_wire(&i, st, &rel)),
                    diagnostics: diag.into_iter().collect(),
                    resolved_id: Some(fmt_id(n)),
                })
            }
            Read::Pr => Ok(TicketGetResult {
                ticket: None,
                diagnostics: vec![format!("{} is a pull request", fmt_id(n))],
                resolved_id: Some(fmt_id(n)),
            }),
            Read::Conflict(msg) | Read::Undecidable(msg) => Err(AdapterError::invalid_input(msg)),
            Read::Failed(e) => Err(e),
        }
    }

    /// Step U1: resolve the current state before planning (B3). Never
    /// writes; a stale label comes back as [`ResolvedState::StaleLabel`] for
    /// the caller's write phase to heal.
    pub(crate) fn resolve_for_update(
        &self,
        gh: &GitHubRepo<'_>,
        issue: &Issue,
        explicit: Option<Status>,
    ) -> Result<ResolvedState, AdapterError> {
        let n = issue.number;
        Ok(match classify(issue, &self.cfg.state_labels) {
            Classified::Pr => {
                return Err(AdapterError::not_found(format!(
                    "{} is a pull request, not an issue",
                    fmt_id(n)
                )));
            }
            Classified::Open { state } | Classified::Closed { state, .. } => {
                ResolvedState::Known(state)
            }
            Classified::Conflict { labels } => match explicit {
                Some(_) => ResolvedState::Repair,
                None => return Err(AdapterError::invalid_input(conflict_message(n, &labels))),
            },
            Classified::NeedsReopenCheck { label, state } => match explicit {
                Some(_) => ResolvedState::ReopenedLabel { label, state },
                None => match reopen_verdict(&gh.reopen_timeline(n)?, &label) {
                    ReopenVerdict::Fresh => ResolvedState::Known(state),
                    ReopenVerdict::Stale => ResolvedState::StaleLabel { label },
                    ReopenVerdict::Undecidable => {
                        return Err(AdapterError::invalid_input(undecidable_update_message(n)));
                    }
                },
            },
        })
    }

    /// Deep validation. Network checks are skipped once a prerequisite
    /// (repository, client, credential) fails.
    pub fn validate(&self) -> TicketValidateResult {
        let mut errors = self.report.errors.clone();
        let mut warnings = self.report.warnings.clone();
        let finish = |errors: Vec<String>, warnings: Vec<String>| TicketValidateResult {
            ok: errors.is_empty(),
            errors,
            warnings,
        };

        let slug = match &self.slug {
            Ok(s) => s,
            Err(e) => {
                errors.push(format!(
                    "{e} (set `[tickets.github].repo` or add a GitHub `origin` remote)"
                ));
                return finish(errors, warnings);
            }
        };
        let client = match &self.client {
            Ok(c) => c,
            Err(e) => {
                errors.push(e.to_string());
                return finish(errors, warnings);
            }
        };
        if let Err(e) = client.credentials().current() {
            errors.push(format!(
                "{e}; set GITHUB_TOKEN / GH_TOKEN or run `gh auth login`"
            ));
            return finish(errors, warnings);
        }
        let gh = GitHubRepo {
            client,
            slug,
            clock: self.clock.as_ref(),
            known_labels: &self.known_labels,
        };

        match gh.get_repo() {
            Err(e) => {
                errors.push(match e.status() {
                    Some(401) if !e.is_rate_limited() => format!(
                        "GitHub rejected the token for {slug} (HTTP 401): it is invalid or expired"
                    ),
                    Some(404) if !e.is_rate_limited() => {
                        format!("repository {slug} not found or not accessible with this token")
                    }
                    _ => format!("could not read repository {slug}: {e}"),
                });
                return finish(errors, warnings);
            }
            Ok(info) => {
                if !info.has_issues {
                    errors.push(format!(
                        "Issues are disabled on {slug}; enable them in the repository settings"
                    ));
                }
                match info.permissions {
                    None => errors.push(format!(
                        "cannot determine the token's role on {slug} (no `permissions` in the repository response); Autobuild requires triage, write, maintain or admin"
                    )),
                    Some(p) if !p.can_label() => errors.push(format!(
                        "the token's role on {slug} cannot modify labels; Autobuild requires triage, write, maintain or admin"
                    )),
                    Some(_) => {}
                }
            }
        }

        for label in &self.cfg.ready_labels {
            if crate::mapping::is_reserved(label) {
                continue;
            }
            match gh.label_exists_raw(label) {
                Ok(true) => {}
                Ok(false) => warnings.push(format!(
                    "[tickets].ready_labels entry `{label}` does not exist on {slug}; no issue can become eligible for intake until it is created (ready labels are never auto-created)"
                )),
                Err(e) => warnings.push(format!(
                    "could not check [tickets].ready_labels entry `{label}` on {slug}: {e}"
                )),
            }
        }

        for (key, value) in [
            ("ready_assignee", &self.cfg.ready_assignee),
            ("create_assignee", &self.cfg.create_assignee),
        ] {
            let Some(v) = value else { continue };
            if check_login_form(v).is_err() {
                continue; // already a configuration error
            }
            let login = match self.resolve_logins(&gh, std::slice::from_ref(v)) {
                Ok(mut l) => l.pop().unwrap_or_default(),
                Err(e) => {
                    errors.push(format!(
                        "[tickets].{key} `{v}` cannot be resolved: {}",
                        e.message
                    ));
                    continue;
                }
            };
            match self.check_assignable(&gh, &login) {
                Ok(true) => {}
                Ok(false) => errors.push(format!(
                    "[tickets].{key} `{login}` cannot be assigned issues in {slug}"
                )),
                Err(e) => warnings.push(format!(
                    "could not check whether [tickets].{key} `{login}` can be assigned issues in {slug}: {}",
                    e.message
                )),
            }
        }
        finish(errors, warnings)
    }
}
