//! The per-session context and `ticket.list/get/validate` against one
//! repository. Writes live in [`crate::writes`] and [`crate::blockers`].

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ab_github::{
    Clock, CommandRunner, EnvSource, EtagCache, GitHubApiError, GitHubClient, GitHubTransport,
    RepoError, RepoSlug, resolve_repo,
};
use ab_ticket_protocol::{
    DiagnosticLevel, ERR_RATE_LIMITED, InitializeParams, TicketGetParams, TicketGetResult,
    TicketListParams, TicketListResult, TicketValidateResult, WireTicket,
};
use serde_json::json;

use crate::assignees::{check_login_form, unassigned_ready_diagnostics};
use crate::config::{AdapterConfig, ConfigReport};
use crate::error::AdapterError;
use crate::github::{
    GitHubRepo, IssueListError, IssueListing, PLAIN_LABEL_COLOR, STATE_LABEL_COLOR,
    STATE_LABEL_DESCRIPTION,
};
use crate::ids::{fmt_id, parse_id};
use crate::mapping::{
    Classified, Issue, ReopenVerdict, ResolvedState, Status, classify, conflict_message,
    has_label_ci, is_scope_label, labels_eq_ci, reopen_verdict, to_wire,
};
use crate::priority::Priority;
use crate::relations::RelCache;
use crate::tree::{NODE_LABEL, NODE_LABEL_COLOR, NODE_LABEL_DESCRIPTION};

/// Test-only override of the watch poll interval, in milliseconds (clamped
/// to at least [`MIN_TEST_POLL_INTERVAL`]). Core strips `AB_*` from adapter
/// children, so only an explicit `env` wrapper in `[tickets].command` sets it.
pub const POLL_INTERVAL_ENV: &str = "AB_GITHUB_POLL_INTERVAL_MS";
pub const MIN_TEST_POLL_INTERVAL: Duration = Duration::from_millis(50);

fn poll_interval(params: &InitializeParams, env: &dyn EnvSource) -> Duration {
    if let Some(ms) = env
        .var(POLL_INTERVAL_ENV)
        .and_then(|v| v.trim().parse::<u64>().ok())
    {
        return Duration::from_millis(ms).max(MIN_TEST_POLL_INTERVAL);
    }
    Duration::from_secs(params.config.poll_interval_seconds.max(1))
}

/// `s` single-quoted for a POSIX shell (`'` becomes `'\''`).
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Autobuild 1.x's default `claimedState` label (tickets.md §5.1).
const LEGACY_IN_PROGRESS_LABEL: &str = "autobuild:doing";

/// How many issue numbers the legacy-label warning lists before eliding.
const LEGACY_LISTED_ISSUES: usize = 10;

/// The issue clause of the legacy `autobuild:doing` warning, from one bounded
/// listing (`more` = the page was full, so the count is a lower bound).
fn legacy_issue_summary(listed: Result<(Vec<u64>, bool), AdapterError>, scoped: bool) -> String {
    let kind = if scoped {
        "open in-scope issue"
    } else {
        "open issue"
    };
    let (numbers, more) = match listed {
        Ok(listed) => listed,
        Err(e) => return format!("could not list open issues carrying it: {}", e.message),
    };
    if numbers.is_empty() {
        return if more {
            format!(
                "its first page of open items holds only pull requests, so some {kind}s may carry it"
            )
        } else {
            format!("no {kind}s carry it")
        };
    }
    let plus = if more { "+" } else { "" };
    let count = numbers.len();
    let shown: Vec<String> = numbers
        .iter()
        .take(LEGACY_LISTED_ISSUES)
        .map(|n| format!("#{n}"))
        .collect();
    let mut list = shown.join(", ");
    if count > LEGACY_LISTED_ISSUES {
        list.push_str(&format!(" and {}{plus} more", count - LEGACY_LISTED_ISSUES));
    } else if more {
        list.push_str(" and more");
    }
    let noun = if count == 1 && !more {
        kind.to_string()
    } else {
        format!("{kind}s")
    };
    let verb = if count == 1 && !more {
        "carries"
    } else {
        "carry"
    };
    format!("{count}{plus} {noun} {verb} it: {list}")
}

/// A ready-to-run `gh label create` matching what the adapter creates on
/// demand (same color and description).
fn gh_label_create(slug: &RepoSlug, name: &str, color: &str, description: &str) -> String {
    let mut cmd = format!(
        "gh label create {} --repo {slug} --color {color}",
        shell_quote(name)
    );
    if !description.is_empty() {
        cmd.push_str(&format!(" --description {}", shell_quote(description)));
    }
    cmd
}

/// A label the adapter creates on demand: name, color, description.
type ManagedLabel = (String, &'static str, &'static str);

fn missing_managed_warning(slug: &RepoSlug, missing: &[ManagedLabel], partial: bool) -> String {
    let names: Vec<String> = missing.iter().map(|(n, _, _)| format!("`{n}`")).collect();
    let cmds: Vec<String> = missing
        .iter()
        .map(|(n, c, d)| gh_label_create(slug, n, c, d))
        .collect();
    format!(
        "Autobuild-managed labels missing{} on {slug}: {}. Each is created automatically on first use; create them now so they can be applied from GitHub's UI: {}",
        if partial { " (checked so far)" } else { "" },
        names.join(", "),
        cmds.join("; ")
    )
}

/// Longest search query (in characters) the legacy-label check sends;
/// GitHub refuses queries over 256.
const LEGACY_QUERY_MAX_CHARS: usize = 200;
/// Searches the legacy-label check runs at most (the `search` scope allows
/// 30 requests a minute).
const LEGACY_MAX_SEARCHES: usize = 5;
/// Legacy label names a warning lists before eliding the rest.
const LEGACY_LIST_MAX: usize = 8;

/// Autobuild 1.x label names among `names` that 2.0 never reads: any
/// `autobuild:` label that is not a configured state label (except
/// `autobuild:doing`, which has its own warning with a specific fix; see
/// `Ctx::legacy_state_label_warning`), then every `autobuild-link:` label
/// (prefixes ASCII case-insensitive). Labels that
/// cannot be quoted in a search `label:"…"` qualifier (`"`, `,`, control
/// characters) are skipped. Deduplicated case-insensitively and sorted by
/// lowercased name within each group.
fn legacy_labels(names: &[String], state_labels: &[&str]) -> Vec<String> {
    fn has_prefix(name: &str, prefix: &str) -> bool {
        name.get(..prefix.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
    }
    let mut seen = HashSet::new();
    let mut found: Vec<(u8, String, String)> = names
        .iter()
        .filter(|n| !n.contains(['"', ',']) && !n.chars().any(char::is_control))
        .filter_map(|n| {
            let group = if has_prefix(n, "autobuild:") {
                if n.eq_ignore_ascii_case(LEGACY_IN_PROGRESS_LABEL)
                    || state_labels.iter().any(|s| s.eq_ignore_ascii_case(n))
                {
                    return None;
                }
                0
            } else if has_prefix(n, "autobuild-link:") {
                1
            } else {
                return None;
            };
            Some((group, n.to_lowercase(), n.clone()))
        })
        .filter(|(_, lower, _)| seen.insert(lower.clone()))
        .collect();
    found.sort();
    found.into_iter().map(|(_, _, n)| n).collect()
}

/// Search queries covering `labels` in order: `{prefix} label:"a","b"…{suffix}`
/// (a comma inside one `label:` qualifier ORs the names), each kept within
/// [`LEGACY_QUERY_MAX_CHARS`] unless a single label alone exceeds it. Each
/// query comes with the number of labels it covers.
fn legacy_label_queries(prefix: &str, suffix: &str, labels: &[String]) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut n = 0;
    for label in labels {
        let base = prefix.chars().count() + suffix.chars().count();
        let len = label.chars().count();
        if n > 0 && base + cur.chars().count() + len + 3 > LEGACY_QUERY_MAX_CHARS {
            out.push((format!("{prefix}{cur}{suffix}"), n));
            cur.clear();
            n = 0;
        }
        if n == 0 {
            cur.push_str(&format!(" label:\"{label}\""));
        } else {
            cur.push_str(&format!(",\"{label}\""));
        }
        n += 1;
    }
    if n > 0 {
        out.push((format!("{prefix}{cur}{suffix}"), n));
    }
    out
}

/// One issue per number, the **later-read** copy winning, in number order.
/// A listing should never repeat an issue, but if one does (e.g. a cursor
/// page boundary moving under a concurrent edit) the projection must see a
/// single, deterministic version so the emitted ticket and the relations
/// resolved from the projection's cache agree.
pub(crate) fn dedup_latest(issues: Vec<Issue>) -> Vec<Issue> {
    let mut by_number: BTreeMap<u64, Issue> = BTreeMap::new();
    for issue in issues {
        by_number.insert(issue.number, issue);
    }
    by_number.into_values().collect()
}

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
    /// The watch poll interval (`poll_interval_seconds`).
    pub poll_interval: Duration,
}

/// One structured read-path diagnostic (also rendered as a `ticket.list`
/// diagnostic string).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diag {
    pub level: DiagnosticLevel,
    pub code: &'static str,
    pub message: String,
}

impl Diag {
    fn warn(code: &'static str, message: String) -> Self {
        Self {
            level: DiagnosticLevel::Warn,
            code,
            message,
        }
    }
}

/// Diagnostic codes of the read path and the watch (tickets.md §3.3/§5.5).
pub mod diag_code {
    pub const QUARANTINED: &str = "quarantined";
    pub const REOPEN_UNDECIDABLE: &str = "reopen_undecidable";
    pub const OMITTED: &str = "omitted";
    pub const READY_UNASSIGNED: &str = "ready_unassigned";
    pub const CLOSED_STATE: &str = "closed_state";
}

/// A classified, hydrated listing.
#[derive(Debug, Default)]
pub struct Projection {
    /// Kept tickets in issue-number order.
    pub tickets: Vec<WireTicket>,
    /// Open issues omitted as conflicting or undecidable, with the message.
    pub quarantined: BTreeMap<u64, String>,
    /// Issues omitted by a transient failure (a failed reopen check, heal or
    /// relation read): their last-known projection must be carried forward.
    pub transient: BTreeSet<u64>,
    /// Listed pull requests (never tickets).
    pub prs: BTreeSet<u64>,
    /// Listed issues observed without `[tickets].scope_label` (omitted
    /// silently; the watch removes them as `out_of_scope`).
    pub out_of_scope: BTreeSet<u64>,
    /// Diagnostics in `ticket.list` order.
    pub diags: Vec<Diag>,
}

/// The watch's reopen-verdict memo for one poll: the committed memo (issue →
/// detail ETag of a `Fresh` verdict) plus this poll's staged changes, applied
/// only when the poll commits.
#[derive(Debug)]
pub struct ReopenMemo<'m> {
    committed: &'m HashMap<u64, String>,
    staged: HashMap<u64, Option<String>>,
}

impl<'m> ReopenMemo<'m> {
    pub fn new(committed: &'m HashMap<u64, String>) -> Self {
        Self {
            committed,
            staged: HashMap::new(),
        }
    }

    /// Whether `n`'s verdict for detail validator `tag` is a memoized Fresh.
    pub fn is_fresh(&self, n: u64, tag: &str) -> bool {
        match self.staged.get(&n) {
            Some(staged) => staged.as_deref() == Some(tag),
            None => self.committed.get(&n).map(String::as_str) == Some(tag),
        }
    }

    /// Stages `Some(tag)` (Fresh for that validator) or `None` (forget).
    fn record(&mut self, n: u64, fresh_tag: Option<String>) {
        self.staged.insert(n, fresh_tag);
    }

    /// The staged changes, for the caller's commit.
    pub fn into_updates(self) -> HashMap<u64, Option<String>> {
        self.staged
    }
}

/// The outcome of classifying one issue on the read path (relations are
/// hydrated afterwards, only for issues that survive filtering).
pub(crate) enum Read {
    Ticket(Box<Issue>, Status, Option<String>),
    /// The issue (as listed, re-read or healed) lacks the scope label.
    OutOfScope,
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

/// How the labels in a write response compare with the labels the write
/// expected (tickets.md §5.3, "Scope during writes").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LabelCheck {
    /// GitHub kept exactly the expected set.
    Kept,
    /// A non-empty response equal to the expected set minus only the scope
    /// label: a concurrent removal of the scope label was observed.
    ScopeLost,
    /// Anything else, including an empty response (a token without
    /// triage/push access drops every label; when the scope label was the
    /// only expected label the two causes are indistinguishable and this is
    /// reported as dropped labels).
    Dropped,
}

/// Classifies a write response's labels `got` against `expected`. Without a
/// scope this is exactly the plain `labels_eq_ci` check.
pub(crate) fn classify_labels(
    scope: Option<&str>,
    got: &[String],
    expected: &[String],
) -> LabelCheck {
    if labels_eq_ci(got, expected) {
        return LabelCheck::Kept;
    }
    if got.is_empty() {
        return LabelCheck::Dropped;
    }
    if let Some(sc) = scope
        && expected.iter().any(|l| is_scope_label(l, sc))
    {
        let rest: Vec<String> = expected
            .iter()
            .filter(|l| !is_scope_label(l, sc))
            .cloned()
            .collect();
        if labels_eq_ci(got, &rest) {
            return LabelCheck::ScopeLost;
        }
    }
    LabelCheck::Dropped
}

/// The read-path heal's outcome.
enum Healed {
    Issue(Box<Issue>),
    /// The heal response kept every label except the scope label.
    ScopeLost,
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
        let poll_interval = poll_interval(params, env.as_ref());
        let client = GitHubClient::from_env(env, runner, clock.clone(), transport)
            .user_agent(format!("ab-tickets-github/{}", crate::VERSION))
            .build();
        Self {
            poll_interval,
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

    /// `initialize` identity resolution (tickets.md §3.1): returns
    /// `(authenticated_user, extra_warning)`.
    ///
    /// Only `ready_assignee = "me"` resolves anything (via the memoized `GET /user`, which later
    /// ready listings and watch polls reuse). Initialize stays lenient: an invalid configuration
    /// makes no HTTP request (its problems are already `initialize` warnings), and a gate or
    /// `GET /user` failure becomes a warning — core turns the missing identity into an actionable
    /// error.
    pub fn init_identity(&self) -> (Option<String>, Option<String>) {
        if self.cfg.ready_assignee.as_deref() != Some("me") || !self.report.errors.is_empty() {
            return (None, None);
        }
        match self.gate().and_then(|gh| self.viewer(&gh)) {
            Ok(login) => (Some(login), None),
            Err(e) => (
                None,
                Some(format!(
                    "[tickets].ready_assignee = \"me\" could not be resolved: {}",
                    e.message
                )),
            ),
        }
    }

    /// The common pre-request gate: config errors (B1), then repository and
    /// credential resolution. Never performs HTTP. One-shot requests are
    /// unconditional and never cancelled.
    pub(crate) fn gate(&self) -> Result<GitHubRepo<'_>, AdapterError> {
        self.gate_with(None, None)
    }

    /// [`Self::gate`] for the watch: requests go through `etags` and every
    /// HTTP exchange first consults `proceed`.
    pub fn gate_with<'a>(
        &'a self,
        etags: Option<&'a EtagCache>,
        proceed: Option<&'a dyn Fn() -> bool>,
    ) -> Result<GitHubRepo<'a>, AdapterError> {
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
            etags,
            proceed,
        })
    }

    /// `[tickets].scope_label`, if configured.
    pub(crate) fn scope(&self) -> Option<&str> {
        self.cfg.scope_label.as_deref()
    }

    /// Whether `issue` is in this tracker's scope (always, when unset).
    pub(crate) fn in_scope(&self, issue: &Issue) -> bool {
        self.scope().is_none_or(|sc| has_label_ci(issue, sc))
    }

    /// `-32001` for an issue first observed outside the scope.
    pub(crate) fn out_of_scope(&self, n: u64) -> AdapterError {
        AdapterError::not_found(format!(
            "ticket {} is outside this tracker's scope (missing label `{}`)",
            fmt_id(n),
            self.scope().unwrap_or_default()
        ))
    }

    /// The pre-write target check: `-32001` unless `issue` is in scope.
    pub(crate) fn require_in_scope(&self, issue: &Issue) -> Result<(), AdapterError> {
        if self.in_scope(issue) {
            Ok(())
        } else {
            Err(self.out_of_scope(issue.number))
        }
    }

    /// `-32001` for an issue whose response (after earlier checks passed)
    /// shows the scope label lost: nothing further is written.
    pub(crate) fn scope_lost(&self, n: u64) -> AdapterError {
        AdapterError::not_found(format!(
            "{} lost the scope label `{}`; it is outside this tracker's scope, so no further writes were made",
            fmt_id(n),
            self.scope().unwrap_or_default()
        ))
    }

    /// Checks one authoritative observation of a managed issue (a PATCH
    /// response, a re-fetch, a read-back) before anything else is written,
    /// hydrated or returned.
    pub(crate) fn guard_scope(&self, issue: &Issue) -> Result<(), AdapterError> {
        if self.in_scope(issue) {
            Ok(())
        } else {
            Err(self.scope_lost(issue.number))
        }
    }

    /// [`classify_labels`] with this session's scope.
    pub(crate) fn classify_labels(&self, got: &[String], expected: &[String]) -> LabelCheck {
        classify_labels(self.scope(), got, expected)
    }

    /// Strips the stale state label and verifies GitHub kept the result.
    fn heal(
        &self,
        gh: &GitHubRepo<'_>,
        issue: &Issue,
        label: &str,
    ) -> Result<Healed, AdapterError> {
        let sent: Vec<String> = issue
            .label_names()
            .into_iter()
            .filter(|l| !l.eq_ignore_ascii_case(label))
            .collect();
        let healed = gh.patch_issue(issue.number, json!({ "labels": sent }))?;
        match self.classify_labels(&healed.label_names(), &sent) {
            LabelCheck::Kept if self.in_scope(&healed) => Ok(Healed::Issue(Box::new(healed))),
            LabelCheck::Kept | LabelCheck::ScopeLost => Ok(Healed::ScopeLost),
            LabelCheck::Dropped => Err(dropped_labels("heal", issue)),
        }
    }

    /// Classifies one issue on the read path. With `memo` (the watch), a
    /// reopened candidate is first re-read through a conditional detail GET;
    /// the detail is authoritative (re-classified) and the timeline check is
    /// skipped when its validator carries a memoized `Fresh` verdict. Only
    /// `Fresh` with a validator is ever memoized.
    pub(crate) fn read_one(
        &self,
        gh: &GitHubRepo<'_>,
        issue: Issue,
        memo: Option<&mut ReopenMemo<'_>>,
    ) -> Result<Read, AdapterError> {
        let sl = &self.cfg.state_labels;
        // A server-side label filter race (or an issue fetched by number):
        // nothing about an out-of-scope issue is classified, checked or healed.
        if !self.in_scope(&issue) {
            return Ok(Read::OutOfScope);
        }
        let mut issue = issue;
        let mut tag: Option<String> = None;
        if memo.is_some() && matches!(classify(&issue, sl), Classified::NeedsReopenCheck { .. }) {
            let n = issue.number;
            match gh.get_issue_tagged(n) {
                Ok(Some((detail, t))) => {
                    issue = detail;
                    tag = t;
                }
                Ok(None) => {
                    return Ok(Read::Failed(AdapterError::upstream(format!(
                        "{} disappeared during the reopen check",
                        fmt_id(n)
                    ))));
                }
                Err(e) if e.is_fatal_for_reads() => return Err(e),
                Err(e) => return Ok(Read::Failed(e.context("could not read issue detail: "))),
            }
            // The detail is authoritative: an observed loss removes it.
            if !self.in_scope(&issue) {
                return Ok(Read::OutOfScope);
            }
        }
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
                let n = issue.number;
                if let (Some(m), Some(t)) = (memo.as_deref(), tag.as_deref())
                    && m.is_fresh(n, t)
                {
                    return Ok(Read::Ticket(Box::new(issue), state, None));
                }
                let watching = memo.is_some();
                let verdict = match gh.reopen_timeline(n) {
                    // A rate limit fails every read. An auth failure fails a
                    // watch poll (it is transactional, §5.5); one-shot reads
                    // keep omitting the issue (§5.2).
                    Err(e) if e.code == ERR_RATE_LIMITED => return Err(e),
                    Err(e) if watching && e.is_fatal_for_reads() => return Err(e),
                    Err(e) => {
                        return Ok(Read::Failed(e.context("could not check reopen history: ")));
                    }
                    Ok(nodes) => reopen_verdict(&nodes, &label),
                };
                if let Some(m) = memo {
                    m.record(n, tag.filter(|_| verdict == ReopenVerdict::Fresh));
                }
                match verdict {
                    ReopenVerdict::Fresh => Read::Ticket(Box::new(issue), state, None),
                    ReopenVerdict::Undecidable => {
                        Read::Undecidable(undecidable_list_message(n, &label))
                    }
                    ReopenVerdict::Stale => match self.heal(gh, &issue, &label) {
                        Ok(Healed::Issue(healed)) => Read::Ticket(healed, Status::Triage, None),
                        Ok(Healed::ScopeLost) => Read::OutOfScope,
                        Err(e) if e.is_fatal_for_reads() => return Err(e),
                        Err(e) => Read::Failed(e.context("stale label heal failed: ")),
                    },
                }
            }
        })
    }

    /// Classifies and hydrates `issues` (sorted by number here). `keep`
    /// selects tickets to hydrate and return; `ready_diags` adds the
    /// `ready_assignee` unassigned diagnostics. `prefetched` holds complete
    /// blocker lists already read (the GraphQL listing's inline `blockedBy`);
    /// any other kept issue reads its blockers per issue. A rate limit or
    /// auth failure aborts the whole projection; anything else omits only
    /// that issue.
    pub(crate) fn project(
        &self,
        gh: &GitHubRepo<'_>,
        mut issues: Vec<Issue>,
        keep: &dyn Fn(&Issue, Status) -> bool,
        ready_diags: bool,
        mut memo: Option<&mut ReopenMemo<'_>>,
        prefetched: &HashMap<u64, Vec<Issue>>,
    ) -> Result<Projection, AdapterError> {
        use diag_code::*;
        issues.sort_by_key(|i| i.number);
        let mut cache: RelCache = issues.iter().map(|i| (i.number, Some(i.clone()))).collect();
        let mut out = Projection::default();
        let mut ready_open: Vec<Issue> = Vec::new();
        let mut kept: Vec<(Issue, Status)> = Vec::new();
        for issue in issues {
            let n = issue.number;
            match self.read_one(gh, issue, memo.as_deref_mut())? {
                Read::Ticket(i, st, diag) => {
                    out.diags.extend(diag.map(|d| Diag::warn(CLOSED_STATE, d)));
                    if st == Status::Ready && i.is_open() {
                        ready_open.push((*i).clone());
                    }
                    if keep(&i, st) {
                        kept.push((*i, st));
                    }
                }
                Read::OutOfScope => {
                    out.out_of_scope.insert(n);
                }
                Read::Pr => {
                    out.prs.insert(n);
                }
                Read::Conflict(msg) => {
                    out.quarantined.insert(n, msg.clone());
                    out.diags.push(Diag::warn(QUARANTINED, msg));
                }
                Read::Undecidable(msg) => {
                    out.quarantined.insert(n, msg.clone());
                    out.diags.push(Diag::warn(REOPEN_UNDECIDABLE, msg));
                }
                Read::Failed(e) => {
                    out.transient.insert(n);
                    out.diags.push(Diag::warn(
                        OMITTED,
                        format!("github {}: {}; omitted", fmt_id(n), e.message),
                    ));
                }
            }
        }
        if ready_diags && let Some(ra) = &self.cfg.ready_assignee {
            let refs: Vec<&Issue> = ready_open.iter().collect();
            out.diags.extend(
                unassigned_ready_diagnostics(ra, &self.cfg.ready_labels, &refs)
                    .into_iter()
                    .map(|d| Diag::warn(READY_UNASSIGNED, d)),
            );
        }
        for (issue, st) in kept {
            let n = issue.number;
            cache.insert(n, Some(issue.clone()));
            // Inline blockers from the listing replace the per-issue read;
            // either way an auth or rate-limit failure (e.g. the REST read
            // of a truncated connection, or a parent lookup) fails the list.
            let rel = match prefetched.get(&n) {
                Some(raw) => self
                    .decode_edges(n, raw.clone())
                    .and_then(|edges| self.hydrate(gh, &issue, &mut cache, Some(&edges))),
                None => self.hydrate(gh, &issue, &mut cache, None),
            };
            match rel {
                Ok(rel) => out.tickets.push(to_wire(&issue, st, &rel, self.scope())),
                Err(e) if e.is_fatal_for_reads() => return Err(e),
                Err(e) => {
                    out.transient.insert(n);
                    out.diags.push(Diag::warn(
                        OMITTED,
                        format!(
                            "github {}: could not read relations: {}; omitted",
                            fmt_id(n),
                            e.message
                        ),
                    ));
                }
            }
        }
        Ok(out)
    }

    pub fn list(&self, params: TicketListParams) -> Result<TicketListResult, AdapterError> {
        let gh = self.gate()?;
        let status = params
            .status
            .as_deref()
            .map(Status::parse_param)
            .transpose()?;
        let (state, graphql_states): (&str, &[&str]) = match status {
            Some(s) if s.is_closed() => ("closed", &["CLOSED"]),
            None if params.include_closed => ("all", &["OPEN", "CLOSED"]),
            _ => ("open", &["OPEN"]),
        };
        // Every one-shot listing uses the issues-only GraphQL connection:
        // REST `GET /issues` also pages through pull requests, and the
        // connection carries each issue's blockers inline instead of one
        // REST read per issue. Watch polls stay on conditional REST.
        let listing = match gh.list_issues_graphql(graphql_states, self.scope()) {
            Ok(listing) => listing,
            Err(IssueListError::Unsupported) => IssueListing {
                issues: gh.list_issues(state, self.scope())?,
                blocked_by: HashMap::new(),
            },
            Err(IssueListError::Fail(e)) => return Err(e),
        };
        let issues = dedup_latest(listing.issues);
        // `ready_assignee` filters only ready listings; unfiltered listings
        // stay complete because they feed the mirror.
        let ready_login = match (status, &self.cfg.ready_assignee) {
            (Some(Status::Ready), Some(a)) => {
                self.resolve_logins(&gh, std::slice::from_ref(a))?.pop()
            }
            _ => None,
        };
        let keep = |i: &Issue, st: Status| {
            let keep = match status {
                Some(s) => st == s,
                None => params.include_closed || !st.is_closed(),
            };
            let assigned = ready_login.as_ref().is_none_or(|login| {
                i.assignee_logins()
                    .iter()
                    .any(|a| a.eq_ignore_ascii_case(login))
            });
            keep && assigned
        };
        let ready_diags = matches!(status, None | Some(Status::Ready));
        let p = self.project(&gh, issues, &keep, ready_diags, None, &listing.blocked_by)?;
        Ok(TicketListResult {
            tickets: p.tickets,
            diagnostics: p.diags.into_iter().map(|d| d.message).collect(),
        })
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
        match self.read_one(&gh, issue, None)? {
            Read::Ticket(i, st, diag) => {
                let mut cache = RelCache::from([(i.number, Some((*i).clone()))]);
                let rel = self.hydrate(&gh, &i, &mut cache, None)?;
                Ok(TicketGetResult {
                    ticket: Some(to_wire(&i, st, &rel, self.scope())),
                    diagnostics: diag.into_iter().collect(),
                    resolved_id: Some(fmt_id(n)),
                })
            }
            Read::OutOfScope => Err(self.out_of_scope(n)),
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

    /// The labels the adapter creates on first use under this configuration,
    /// in a fixed order: state labels, priorities, then `node` (the scope
    /// label has its own check).
    fn managed_labels(&self) -> Vec<ManagedLabel> {
        let mut out: Vec<ManagedLabel> = self
            .cfg
            .state_labels
            .all()
            .iter()
            .map(|l| (l.to_string(), STATE_LABEL_COLOR, STATE_LABEL_DESCRIPTION))
            .collect();
        out.extend(
            [Priority::Urgent, Priority::High, Priority::Low]
                .into_iter()
                .filter_map(Priority::label)
                .map(|l| (l.to_string(), PLAIN_LABEL_COLOR, "")),
        );
        out.push((
            NODE_LABEL.to_string(),
            NODE_LABEL_COLOR,
            NODE_LABEL_DESCRIPTION,
        ));
        out
    }

    /// Warnings for managed labels missing on the repository (at most one
    /// GET each). A lookup failure stops the check, reporting what was
    /// found missing so far and the failure.
    fn managed_label_warnings(&self, gh: &GitHubRepo<'_>, slug: &RepoSlug) -> Vec<String> {
        let mut missing: Vec<ManagedLabel> = Vec::new();
        let mut out = Vec::new();
        for label in self.managed_labels() {
            match gh.label_exists_raw(&label.0) {
                Ok(true) => {}
                Ok(false) => missing.push(label),
                Err(e) => {
                    if !missing.is_empty() {
                        out.push(missing_managed_warning(slug, &missing, true));
                    }
                    out.push(format!(
                        "could not check remaining Autobuild-managed labels on {slug} (stopped at `{}`): {e}",
                        label.0
                    ));
                    return out;
                }
            }
        }
        if !missing.is_empty() {
            out.push(missing_managed_warning(slug, &missing, false));
        }
        out
    }

    /// A read-only warning about Autobuild 1.x's leftover `autobuild:doing`
    /// label (tickets.md §5.1): 2.0 does not read it as a state unless it is
    /// configured as one. At most one label GET and one bounded issue listing.
    fn legacy_state_label_warning(&self, gh: &GitHubRepo<'_>, slug: &RepoSlug) -> Option<String> {
        if self
            .cfg
            .state_labels
            .is_state_label(LEGACY_IN_PROGRESS_LABEL)
        {
            return None;
        }
        match gh.label_name_raw(LEGACY_IN_PROGRESS_LABEL) {
            Ok(None) => return None,
            Ok(Some(_)) => {}
            Err(e) => {
                return Some(format!(
                    "could not check {slug} for Autobuild 1.x's `{LEGACY_IN_PROGRESS_LABEL}` label: {e}"
                ));
            }
        }
        let scope = self.scope();
        let mut labels = vec![LEGACY_IN_PROGRESS_LABEL];
        labels.extend(scope);
        let issues = legacy_issue_summary(gh.open_issue_numbers_labeled(&labels), scope.is_some());
        let in_progress = &self.cfg.state_labels.in_progress;
        Some(format!(
            "{slug} has Autobuild 1.x's `{LEGACY_IN_PROGRESS_LABEL}` label; {issues}. Autobuild 2.0 reads in-progress issues by `{in_progress}` ([tickets.github].state_labels.in_progress), so `{LEGACY_IN_PROGRESS_LABEL}` is ignored as a state. Either keep 1.x's label: set `[tickets.github].state_labels.in_progress = \"doing\"`; or relabel open issues to `{in_progress}`, e.g. `gh issue edit <n> --repo {slug} --remove-label {} --add-label {}` (then `gh label delete {} --repo {slug}` if unused)",
            shell_quote(LEGACY_IN_PROGRESS_LABEL),
            shell_quote(in_progress),
            shell_quote(LEGACY_IN_PROGRESS_LABEL),
        ))
    }

    /// Every Autobuild 1.x leftover-label warning `ticket.validate` emits, in
    /// one place: the `autobuild:doing` warning (with its specific
    /// `state_labels.in_progress = "doing"` fix), then the broader scan over
    /// the repository's other unread `autobuild:*` / `autobuild-link:*`
    /// labels, which excludes `autobuild:doing` so no label is reported twice.
    fn legacy_label_warnings(
        &self,
        gh: &GitHubRepo<'_>,
        slug: &RepoSlug,
        has_issues: bool,
    ) -> Vec<String> {
        let mut out: Vec<String> = self
            .legacy_state_label_warning(gh, slug)
            .into_iter()
            .collect();
        if has_issues {
            out.extend(self.legacy_label_warning(gh, slug));
        }
        out
    }

    /// A warning when open in-scope issues carry Autobuild 1.x labels that
    /// 2.0 never reads (see [`legacy_labels`]; `autobuild:doing` is left to
    /// [`Self::legacy_state_label_warning`]): one bounded label listing,
    /// then at most [`LEGACY_MAX_SEARCHES`] `per_page=1` searches, none when
    /// the repository has no such labels. Failures become one warning.
    fn legacy_label_warning(&self, gh: &GitHubRepo<'_>, slug: &RepoSlug) -> Option<String> {
        self.legacy_label_check(gh, slug).unwrap_or_else(|e| {
            Some(format!(
                "could not check legacy Autobuild 1.x labels on {slug}: {e}"
            ))
        })
    }

    fn legacy_label_check(
        &self,
        gh: &GitHubRepo<'_>,
        slug: &RepoSlug,
    ) -> Result<Option<String>, String> {
        let scope = self.scope();
        if scope.is_some_and(|sc| sc.contains('"')) {
            return Ok(None); // not expressible as a search qualifier
        }
        let names = gh.list_label_names().map_err(|e| e.to_string())?;
        let legacy = legacy_labels(&names, &self.cfg.state_labels.all());
        if legacy.is_empty() {
            return Ok(None);
        }
        let prefix = format!("repo:{}/{} is:issue is:open", slug.owner(), slug.name());
        let suffix = scope
            .map(|sc| format!(" label:\"{sc}\""))
            .unwrap_or_default();
        let queries = legacy_label_queries(&prefix, &suffix, &legacy);
        let ran = queries.len().min(LEGACY_MAX_SEARCHES);
        let mut count = 0;
        let mut checked = 0;
        for (q, n) in queries.iter().take(ran) {
            let page = gh.search_issues(q, 1).map_err(|e| e.message)?;
            count = count.max(page.total_count);
            checked += n;
        }
        if count == 0 {
            return Ok(None);
        }
        let mut shown: Vec<String> = legacy
            .iter()
            .take(LEGACY_LIST_MAX)
            .map(|l| format!("`{l}`"))
            .collect();
        if legacy.len() > LEGACY_LIST_MAX {
            shown.push("…".to_string());
        }
        let unchecked = legacy.len() - checked;
        let sl = &self.cfg.state_labels;
        Ok(Some(format!(
            "{}{count} open in-scope issue(s) on {slug} carry Autobuild 1.x labels ({}){}; 2.0 reads only [tickets.github].state_labels (`{}`, `{}`, `{}`); relabel those issues or map state_labels to them (see the ab-guide skill's references/migrate-1x.md)",
            if ran > 1 { "at least " } else { "" },
            shown.join(", "),
            if unchecked > 0 {
                format!(" (+{unchecked} more legacy labels not checked)")
            } else {
                String::new()
            },
            sl.ready,
            sl.icebox,
            sl.in_progress,
        )))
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
            etags: None,
            proceed: None,
        };

        let has_issues = match gh.get_repo() {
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
                info.has_issues
            }
        };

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

        // Invalid `state_labels` make the managed names meaningless.
        if self.report.errors.is_empty() {
            warnings.extend(self.managed_label_warnings(&gh, slug));
        }

        if let Some(scope) = self.scope()
            && self.report.errors.is_empty()
        {
            match gh.label_exists_raw(scope) {
                Ok(true) => {}
                Ok(false) => warnings.push(format!(
                    "[tickets].scope_label `{scope}` does not exist on {slug}; no issue is in scope until it is created (the first `ab ticket create` creates it) or added on GitHub; create it: {}",
                    gh_label_create(slug, scope, PLAIN_LABEL_COLOR, "")
                )),
                Err(e) => warnings.push(format!(
                    "could not check [tickets].scope_label `{scope}` on {slug}: {e}"
                )),
            }
        }

        if self.report.errors.is_empty() {
            warnings.extend(self.legacy_label_warnings(&gh, slug, has_issues));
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

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn legacy_issue_summary_counts_and_elides() {
        let ok = |n: Vec<u64>, more| Ok((n, more));
        assert_eq!(
            legacy_issue_summary(ok(vec![], false), true),
            "no open in-scope issues carry it"
        );
        assert_eq!(
            legacy_issue_summary(ok(vec![], false), false),
            "no open issues carry it"
        );
        assert_eq!(
            legacy_issue_summary(ok((7..=7).collect(), false), false),
            "1 open issue carries it: #7"
        );
        assert_eq!(
            legacy_issue_summary(ok((1..=2).collect(), false), true),
            "2 open in-scope issues carry it: #1, #2"
        );
        assert_eq!(
            legacy_issue_summary(ok((1..=12).collect(), false), false),
            "12 open issues carry it: #1, #2, #3, #4, #5, #6, #7, #8, #9, #10 and 2 more"
        );
        // A full page: the count is a lower bound.
        assert_eq!(
            legacy_issue_summary(ok((1..=100).collect(), true), false),
            "100+ open issues carry it: #1, #2, #3, #4, #5, #6, #7, #8, #9, #10 and 90+ more"
        );
        assert_eq!(
            legacy_issue_summary(ok((1..=3).collect(), true), false),
            "3+ open issues carry it: #1, #2, #3 and more"
        );
        assert!(legacy_issue_summary(ok(vec![], true), false).contains("only pull requests"));
        assert_eq!(
            legacy_issue_summary(Err(AdapterError::upstream("boom")), false),
            "could not list open issues carrying it: boom"
        );
    }

    #[test]
    fn shell_quote_escapes_single_quotes() {
        assert_eq!(shell_quote("autobuild:ready"), "'autobuild:ready'");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("don't"), "'don'\\''t'");
        let slug: RepoSlug = "octo/widgets".parse().unwrap();
        assert_eq!(
            gh_label_create(&slug, "priority:high", PLAIN_LABEL_COLOR, ""),
            "gh label create 'priority:high' --repo octo/widgets --color ededed"
        );
        assert_eq!(
            gh_label_create(&slug, "node", NODE_LABEL_COLOR, NODE_LABEL_DESCRIPTION),
            "gh label create 'node' --repo octo/widgets --color 0e8a16 --description 'Autobuild integration node'"
        );
    }

    #[test]
    fn dedup_latest_keeps_the_later_read_in_number_order() {
        let issue = |n: u64, title: &str| Issue {
            number: n,
            title: title.into(),
            state: "closed".into(),
            ..Issue::default()
        };
        let got = dedup_latest(vec![
            issue(3, "three"),
            issue(1, "one (first read)"),
            issue(2, "two"),
            issue(1, "one (second read)"),
        ]);
        let got: Vec<(u64, &str)> = got.iter().map(|i| (i.number, i.title.as_str())).collect();
        assert_eq!(got, [(1, "one (second read)"), (2, "two"), (3, "three")]);
        assert!(dedup_latest(Vec::new()).is_empty());
    }

    #[test]
    fn classify_labels_precedence() {
        use LabelCheck::*;
        let sc = Some("ab-managed");
        let cases: &[(&[&str], &[&str], LabelCheck)] = &[
            // Exact (case-insensitive) match first.
            (&["ab-managed", "a"], &["ab-managed", "a"], Kept),
            (&["AB-Managed", "A"], &["ab-managed", "a"], Kept),
            // An empty response is always dropped labels, even when the scope
            // label was the only expected label (the ambiguous case).
            (&[], &["ab-managed"], Dropped),
            (&[], &["ab-managed", "a"], Dropped),
            // Only a non-empty response equal to expected minus scope.
            (&["a"], &["ab-managed", "a"], ScopeLost),
            (&["A"], &["AB-Managed", "a"], ScopeLost),
            // Anything else is dropped.
            (&["a"], &["ab-managed", "a", "b"], Dropped),
            (&["a", "x"], &["ab-managed", "a"], Dropped),
        ];
        for (got, expected, want) in cases {
            assert_eq!(
                classify_labels(sc, &s(got), &s(expected)),
                *want,
                "got {got:?} expected {expected:?}"
            );
        }
        // No scope: exactly the plain equality check.
        assert_eq!(
            classify_labels(None, &s(&["a"]), &s(&["ab-managed", "a"])),
            Dropped
        );
        assert_eq!(classify_labels(None, &[], &[]), Kept);
        assert_eq!(classify_labels(None, &s(&["A"]), &s(&["a"])), Kept);
        assert_eq!(classify_labels(None, &[], &s(&["a"])), Dropped);
        // A scope the expected set does not name never yields ScopeLost.
        assert_eq!(
            classify_labels(sc, &s(&["a"]), &s(&["other", "a"])),
            Dropped
        );
    }
}
