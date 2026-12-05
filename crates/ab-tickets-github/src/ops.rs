//! `ticket.list/get/create/update/validate` against one repository.

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

use ab_github::{
    Clock, CommandRunner, EnvSource, GitHubApiError, GitHubClient, GitHubTransport, RepoError,
    RepoSlug, resolve_repo,
};
use ab_ticket_protocol::{
    ERR_RATE_LIMITED, InitializeParams, TicketCreateParams, TicketCreateResult, TicketGetParams,
    TicketGetResult, TicketListParams, TicketListResult, TicketUpdateParams, TicketUpdateResult,
    TicketValidateResult, WireTicket,
};
use serde_json::json;

use crate::config::{AdapterConfig, ConfigReport};
use crate::error::AdapterError;
use crate::github::GitHubRepo;
use crate::ids::{fmt_id, parse_id};
use crate::mapping::{
    Classified, Issue, Projection, ReopenVerdict, ResolvedState, Status, WriteParams, classify,
    conflict_message, labels_eq_ci, plan_write, refuse_reserved, reopen_verdict, to_wire,
    union_dedup_ci,
};

/// Per-session state built at `initialize`. Repository and client failures
/// are kept and surfaced per call (and by `ticket.validate`).
pub struct Ctx {
    pub cfg: AdapterConfig,
    pub report: ConfigReport,
    pub slug: Result<RepoSlug, RepoError>,
    pub client: Result<GitHubClient, GitHubApiError>,
    pub clock: Arc<dyn Clock>,
    pub known_labels: Mutex<HashSet<String>>,
}

/// The outcome of mapping one issue on the read path.
enum Read {
    Ticket(Box<WireTicket>, Option<String>),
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

fn dropped_labels(op: &str, issue: &Issue) -> AdapterError {
    AdapterError::auth(format!(
        "github {op}: token lacks triage/push access; label changes were dropped on {} ({})",
        fmt_id(issue.number),
        issue.html_url
    ))
}

fn unsupported_until_t26(field: &str) -> AdapterError {
    AdapterError::unsupported(format!("{field} unsupported by github adapter until T-26"))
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
    fn gate(&self) -> Result<GitHubRepo<'_>, AdapterError> {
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

    fn read_one(&self, gh: &GitHubRepo<'_>, issue: Issue) -> Result<Read, AdapterError> {
        let sl = &self.cfg.state_labels;
        Ok(match classify(&issue, sl) {
            Classified::Pr => Read::Pr,
            Classified::Conflict { labels } => {
                Read::Conflict(conflict_message(issue.number, &labels))
            }
            Classified::Open { state } => Read::Ticket(Box::new(to_wire(&issue, state)), None),
            Classified::Closed { state, diagnostic } => {
                Read::Ticket(Box::new(to_wire(&issue, state)), diagnostic)
            }
            Classified::NeedsReopenCheck { label, state } => {
                match gh.reopen_timeline(issue.number) {
                    Err(e) if e.code == ERR_RATE_LIMITED => return Err(e),
                    Err(e) => Read::Failed(e.context("could not check reopen history: ")),
                    Ok(nodes) => match reopen_verdict(&nodes, &label) {
                        ReopenVerdict::Fresh => {
                            Read::Ticket(Box::new(to_wire(&issue, state)), None)
                        }
                        ReopenVerdict::Undecidable => {
                            Read::Undecidable(undecidable_list_message(issue.number, &label))
                        }
                        ReopenVerdict::Stale => match self.heal(gh, &issue, &label) {
                            Ok(healed) => {
                                Read::Ticket(Box::new(to_wire(&healed, Status::Triage)), None)
                            }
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
        let mut out = TicketListResult::default();
        for issue in issues {
            let n = issue.number;
            match self.read_one(&gh, issue)? {
                Read::Ticket(t, diag) => {
                    out.diagnostics.extend(diag);
                    let keep = match status {
                        Some(s) => t.status == s.as_str(),
                        None => {
                            params.include_closed
                                || !Status::parse(&t.status).is_some_and(Status::is_closed)
                        }
                    };
                    if keep {
                        out.tickets.push(*t);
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
        Ok(out)
    }

    pub fn get(&self, params: TicketGetParams) -> Result<TicketGetResult, AdapterError> {
        let gh = self.gate()?;
        let n = parse_id(&params.id)?;
        let Some(issue) = gh.get_issue(n)? else {
            return Ok(TicketGetResult::default());
        };
        match self.read_one(&gh, issue)? {
            Read::Ticket(t, diag) => Ok(TicketGetResult {
                ticket: Some(*t),
                diagnostics: diag.into_iter().collect(),
            }),
            Read::Pr => Ok(TicketGetResult {
                ticket: None,
                diagnostics: vec![format!("{} is a pull request", fmt_id(n))],
            }),
            Read::Conflict(msg) | Read::Undecidable(msg) => Err(AdapterError::invalid_input(msg)),
            Read::Failed(e) => Err(e),
        }
    }

    fn check_target_branch(&self, branch: Option<&str>) -> Result<(), AdapterError> {
        match branch {
            Some(b) if b != self.cfg.base_branch => Err(AdapterError::unsupported(format!(
                "target_branch `{b}` unsupported by github adapter: tickets always target the base branch `{}`",
                self.cfg.base_branch
            ))),
            _ => Ok(()),
        }
    }

    fn check_create(&self, p: &TicketCreateParams) -> Result<Status, AdapterError> {
        if p.title.trim().is_empty() {
            return Err(AdapterError::invalid_input(
                "ticket title must not be empty",
            ));
        }
        let status = Status::parse_param(&p.status)?;
        refuse_reserved(&p.labels)?;
        if !p.blocked_by.is_empty() {
            return Err(unsupported_until_t26("blockers"));
        }
        if !p.assignees.is_empty() {
            return Err(unsupported_until_t26("assignees"));
        }
        if p.priority.as_deref().is_some_and(|v| v != "normal") {
            return Err(unsupported_until_t26("priority"));
        }
        if p.kind.as_deref().is_some_and(|v| v != "work") {
            return Err(unsupported_until_t26("kind"));
        }
        if p.parent_id.is_some() {
            return Err(unsupported_until_t26("parent_id"));
        }
        self.check_target_branch(p.target_branch.as_deref())?;
        Ok(status)
    }

    pub fn create(&self, p: TicketCreateParams) -> Result<TicketCreateResult, AdapterError> {
        let gh = self.gate()?;
        let status = self.check_create(&p)?;
        let sl = &self.cfg.state_labels;
        let mut labels = union_dedup_ci(&p.labels, &self.cfg.create_labels);
        if let Some(l) = sl.for_status(status) {
            labels = union_dedup_ci(&labels, &[l.to_string()]);
        }
        gh.ensure_labels(&labels, sl)?;
        let created = gh.create_issue(json!({
            "title": p.title.trim(),
            "body": p.body,
            "labels": labels,
        }))?;
        if !labels_eq_ci(&created.label_names(), &labels) {
            return Err(AdapterError::auth(format!(
                "github create: token lacks triage/push access; labels were dropped on created issue {} ({}); it was left open — fix the token's permissions, then update or close it",
                fmt_id(created.number),
                created.html_url
            )));
        }
        let mut issue = created;
        if let Some(reason) = status.close_reason() {
            let n = issue.number;
            let closed = gh
                .patch_issue(n, json!({ "state": "closed", "state_reason": reason }))
                .map_err(|e| e.context(format!("{} created but closing failed: ", fmt_id(n))))?;
            if !labels_eq_ci(&closed.label_names(), &labels) {
                return Err(dropped_labels("create", &closed));
            }
            issue = closed;
        }
        Ok(TicketCreateResult {
            ticket: to_wire(&issue, status),
            diagnostics: Vec::new(),
        })
    }

    fn check_update(&self, p: &TicketUpdateParams) -> Result<(u64, WriteParams), AdapterError> {
        let n = parse_id(&p.id)?;
        if p.title.as_deref().is_some_and(|t| t.trim().is_empty()) {
            return Err(AdapterError::invalid_input(
                "ticket title must not be empty",
            ));
        }
        let status = p.status.as_deref().map(Status::parse_param).transpose()?;
        if let Some(labels) = &p.labels {
            refuse_reserved(labels)?;
        }
        if p.assignees.as_ref().is_some_and(|a| !a.is_empty()) {
            return Err(unsupported_until_t26("assignees"));
        }
        if p.priority.as_deref().is_some_and(|v| v != "normal") {
            return Err(unsupported_until_t26("priority"));
        }
        if p.kind.as_deref().is_some_and(|v| v != "work") {
            return Err(unsupported_until_t26("kind"));
        }
        if matches!(p.parent_id, Some(Some(_))) {
            return Err(unsupported_until_t26("parent_id"));
        }
        self.check_target_branch(p.target_branch.as_deref())?;
        Ok((
            n,
            WriteParams {
                title: p.title.as_deref().map(|t| t.trim().to_string()),
                body: p.body.clone(),
                status,
                labels: p.labels.clone(),
            },
        ))
    }

    /// Step U1: resolve the current state before planning (B3).
    fn resolve_for_update(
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

    pub fn update(&self, p: TicketUpdateParams) -> Result<TicketUpdateResult, AdapterError> {
        let gh = self.gate()?;
        let (n, params) = self.check_update(&p)?;
        let Some(issue) = gh.get_issue(n)? else {
            return Err(AdapterError::not_found(format!(
                "ticket {} not found",
                fmt_id(n)
            )));
        };
        let resolved = self.resolve_for_update(&gh, &issue, params.status)?;
        let sl = &self.cfg.state_labels;
        let plan = plan_write(&issue, sl, &resolved, &params)?;

        if !plan.patches.is_empty() {
            gh.seed_known(issue.label_names().iter());
            let to_send: Vec<String> = plan
                .patches
                .iter()
                .filter_map(|p| p.labels.clone())
                .fold(Vec::new(), |acc, l| union_dedup_ci(&acc, &l));
            gh.ensure_labels(&to_send, sl)?;
        }

        let mut last = issue;
        for patch in &plan.patches {
            let resp =
                gh.patch_issue(n, patch.to_json())
                    .map_err(|e| match patch.failure_context {
                        Some(ctx) => e.context(format!("{} {ctx}: ", fmt_id(n))),
                        None => e,
                    })?;
            if let Some(sent) = &patch.labels
                && !labels_eq_ci(&resp.label_names(), sent)
            {
                return Err(dropped_labels("update", &resp));
            }
            last = resp;
        }

        let status = match plan.projection {
            Projection::Status(s) => s,
            Projection::ClassifyClosed => match classify(&last, sl) {
                Classified::Closed { state, .. } => state,
                _ => {
                    return Err(AdapterError::upstream(format!(
                        "GitHub did not close {}; re-run the update",
                        fmt_id(n)
                    )));
                }
            },
        };
        Ok(TicketUpdateResult {
            ticket: to_wire(&last, status),
            diagnostics: Vec::new(),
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
        finish(errors, warnings)
    }
}
