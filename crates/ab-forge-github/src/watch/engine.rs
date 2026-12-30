//! The per-build watch engine: `apply_tracked` + `poll_cycle`
//! (forge.md §6.2).
//!
//! Every adapter-level request for a build is preceded by `admit` (F1).
//! Each build's events are pre-encoded, then published through the fence
//! (F2), and engine state commits only when publication succeeds. Lifecycle
//! events plus `ci_status` form one batch (≤4 lines, so `pr_updated(merged)`
//! and `pr_merged` are atomic); review/comment events follow in chunks of at
//! most [`REVIEW_CHUNK`], each re-admitted and committed on its own.
//!
//! Cache-URL ownership (`BuildWatch::owned`) lives outside the draft: every
//! touched URL is recorded even when a chain fails or is fenced, so pruning
//! on head change, PR replacement, untrack or session end always reaches it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use ab_forge_protocol::{
    CiState, DiagnosticLevel, EVENT_CI_STATUS, EVENT_DIAGNOSTIC, EVENT_PR_CLOSED, EVENT_PR_MERGED,
    EVENT_PR_REVIEW, EVENT_PR_UPDATED, EventCiStatus, EventDiagnostic, EventPrClosed,
    EventPrMerged, EventPrUpdated, JsonRpcNotification, PrState, TrackedBuild, encode_ndjson_line,
};
use ab_github::{
    Clock, EtagCache, GitHubApiError, GitHubClient, RateLimitTransition, RepoSlug,
    encode_path_segment,
};
use serde::Serialize;
use serde_json::Value;

use crate::ci::aggregate;
use crate::ctx::repo_base;
use crate::model::{
    Item, ItemCtx, ListKind, PullInfo, materially_changed, pr_changes, pull_from_json, review_item,
};
use crate::pages::{Chain, PageError, RETAINED_URL_CAP, Shape, fetch_chain, settle_owned};
use crate::watch::diag::{CycleSignals, Diag, Episode, schedule};
use crate::watch::shared::{Binding, Publisher, SessionToken};

/// Maximum review/comment lines per publication.
pub const REVIEW_CHUNK: usize = 50;

/// Encodes one notification line (newline-terminated).
pub fn note<P: Serialize>(method: &str, params: &P) -> Vec<u8> {
    let n = JsonRpcNotification::new(method, params).expect("event params always serialize");
    encode_ndjson_line(&n)
        .expect("event lines are single-line and far below the cap")
        .into_bytes()
}

fn diagnostic(level: DiagnosticLevel, code: &str, message: String) -> Vec<u8> {
    note(
        EVENT_DIAGNOSTIC,
        &EventDiagnostic {
            level,
            code: code.into(),
            message,
        },
    )
}

/// What the watcher needs from a valid session context.
#[derive(Clone)]
pub struct WatchCtx {
    pub client: Arc<GitHubClient>,
    pub slug: RepoSlug,
    pub clock: Arc<dyn Clock>,
}

/// A logical cached resource (its page chain's URLs are owned per key).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ResourceKey {
    Discovery,
    Pull(u64),
    Checks(String),
    Status(String),
    Reviews(u64),
    ReviewComments(u64),
    IssueComments(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Terminal {
    Merged,
    Closed,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ReviewTrack {
    /// The next successful all-three-lists fetch seeds `seen` silently.
    pub baseline: bool,
    pub seen: HashSet<String>,
}

/// The draft-able per-build state (committed only after publication).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BuildState {
    pub pr: Option<u64>,
    /// `pr` came from our discovery, not from the host.
    pub discovered: bool,
    /// A discovery request has succeeded in this session.
    pub discovery_done: bool,
    pub last: Option<PullInfo>,
    pub terminal: Option<Terminal>,
    pub ci_emitted: Option<(String, CiState, Vec<String>)>,
    pub review: ReviewTrack,
    /// Per-build warning dedupe keys.
    pub warned: HashSet<String>,
}

#[derive(Clone, Debug)]
pub struct BuildWatch {
    pub binding: Binding,
    pub entry: TrackedBuild,
    pub state: BuildState,
    /// Cache URLs per resource (ownership bookkeeping, outside the draft).
    pub owned: HashMap<ResourceKey, Vec<String>>,
}

impl BuildWatch {
    fn new(entry: TrackedBuild, inc: u64, initial: bool) -> Self {
        let state = BuildState {
            pr: entry.pr_number,
            review: ReviewTrack {
                baseline: initial,
                seen: HashSet::new(),
            },
            ..BuildState::default()
        };
        Self {
            binding: Binding::of(&entry, inc),
            entry,
            state,
            owned: HashMap::new(),
        }
    }

    fn prune_all(&mut self, cache: &EtagCache) {
        for (_, urls) in self.owned.drain() {
            for u in urls {
                cache.remove(&u);
            }
        }
    }

    /// Drops owned resources inconsistent with the committed state: discovery
    /// once a PR is known, other PRs' resources, and other heads' CI.
    fn sweep(&mut self, cache: &EtagCache) {
        let pr = self.state.pr;
        let sha = self.state.last.as_ref().map(|l| l.wire.head_sha.clone());
        self.owned.retain(|key, urls| {
            let keep = match key {
                ResourceKey::Discovery => pr.is_none(),
                ResourceKey::Pull(n)
                | ResourceKey::Reviews(n)
                | ResourceKey::ReviewComments(n)
                | ResourceKey::IssueComments(n) => Some(*n) == pr,
                ResourceKey::Checks(s) | ResourceKey::Status(s) => sha.as_deref() == Some(s),
            };
            if !keep {
                for u in urls.drain(..) {
                    cache.remove(&u);
                }
            }
            keep
        });
    }

    /// A same-incarnation update: only `None → Some(n)` links and
    /// metadata/target edits are possible.
    fn update(&mut self, entry: TrackedBuild, cache: &EtagCache) {
        if let (None, Some(n)) = (self.binding.pr, entry.pr_number) {
            match (self.state.pr, self.state.discovered) {
                (Some(m), true) if m == n => self.state.discovered = false,
                (Some(_), true) => {
                    // The host linked a different PR than we discovered.
                    self.prune_all(cache);
                    self.state = BuildState {
                        pr: Some(n),
                        discovery_done: self.state.discovery_done,
                        ..BuildState::default()
                    };
                }
                (None, _) => self.state.pr = Some(n),
                (Some(_), false) => {}
            }
            self.binding.pr = Some(n);
        }
        self.entry = entry;
    }
}

/// When to poll next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CycleOutcome {
    pub next_delay: Duration,
    pub min_delay: Duration,
    /// The session ended; the poller exits.
    pub stop: bool,
}

enum Flow {
    Next,
    Fenced,
    Abort,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Res {
    Discovery,
    Pull(u64),
    Ci(u64),
    Lists(u64),
}

impl Res {
    /// The PR a request for this resource polls.
    fn polled(self) -> Option<u64> {
        match self {
            Self::Discovery => None,
            Self::Pull(n) | Self::Ci(n) | Self::Lists(n) => Some(n),
        }
    }
}

enum Class {
    Fenced,
    Episode(Episode, String),
    PerBuild(&'static str, String),
}

fn classify(e: &PageError, res: Res) -> Class {
    let unavailable = match res {
        Res::Discovery | Res::Lists(_) => "list_unavailable",
        Res::Pull(_) => "pr_unavailable",
        Res::Ci(_) => "ci_unavailable",
    };
    let api = match e {
        PageError::Fenced => return Class::Fenced,
        PageError::Malformed { .. } | PageError::PageCap { .. } => {
            return Class::PerBuild(unavailable, e.to_string());
        }
        PageError::Api(api) => api,
    };
    let text = api.to_string();
    if api.is_rate_limited() {
        return Class::Episode(Episode::RateLimited, text);
    }
    match api {
        // A pre-send guard refusal: in the watch, that guard is the fence.
        GitHubApiError::Cancelled => Class::Fenced,
        GitHubApiError::Auth(_) => Class::Episode(Episode::Auth, text),
        GitHubApiError::Transport(_)
        | GitHubApiError::Decode { .. }
        | GitHubApiError::GraphQl(_) => Class::Episode(Episode::Unreachable, text),
        GitHubApiError::InvalidRequest { .. } => Class::PerBuild(unavailable, text),
        GitHubApiError::Http(h) => match h.status() {
            401 | 403 => Class::Episode(Episode::Auth, text),
            404 if res == Res::Discovery => Class::Episode(Episode::Auth, text),
            404 | 410 if matches!(res, Res::Pull(_)) => Class::PerBuild("pr_not_found", text),
            s if s >= 500 => Class::Episode(Episode::Unreachable, text),
            _ => Class::PerBuild(unavailable, text),
        },
        GitHubApiError::RateLimited(_) => Class::Episode(Episode::RateLimited, text),
    }
}

struct Poll<'a> {
    ctx: &'a WatchCtx,
    cache: &'a EtagCache,
    token: &'a SessionToken,
    publ: &'a dyn Publisher,
    base: String,
}

impl Poll<'_> {
    fn fetch(
        &self,
        bw: &mut BuildWatch,
        key: ResourceKey,
        path: &str,
        shape: Shape,
        polled: Option<u64>,
    ) -> Result<Chain, PageError> {
        let binding = bw.binding.clone();
        let mut touched = Vec::new();
        let result = fetch_chain(
            &self.ctx.client,
            self.cache,
            path,
            shape,
            &mut || self.publ.admit(self.token, &binding, polled),
            &mut touched,
        );
        let owned = bw.owned.entry(key).or_default();
        settle_owned(
            self.cache,
            owned,
            touched,
            result.as_ref().ok().map(|c| c.urls.as_slice()),
            RETAINED_URL_CAP,
        );
        result
    }

    fn commit(
        &self,
        bw: &mut BuildWatch,
        draft: BuildState,
        lines: &[Vec<u8>],
        polled: Option<u64>,
    ) -> Flow {
        if self.publ.publish(self.token, &bw.binding, polled, lines) {
            bw.state = draft;
            bw.sweep(self.cache);
            Flow::Next
        } else {
            Flow::Fenced
        }
    }

    /// A per-build warning (deduplicated per build, resource and reason).
    fn warning(
        draft: &mut BuildState,
        code: &str,
        scope: &str,
        message: String,
    ) -> Option<Vec<u8>> {
        let key = format!("{code}:{scope}:{message}");
        draft
            .warned
            .insert(key)
            .then(|| diagnostic(DiagnosticLevel::Warn, code, message))
    }

    fn fail(
        &self,
        bw: &mut BuildWatch,
        mut draft: BuildState,
        mut lines: Vec<Vec<u8>>,
        e: PageError,
        res: Res,
        sig: &mut CycleSignals,
    ) -> Flow {
        let polled = res.polled();
        match classify(&e, res) {
            Class::Fenced => Flow::Fenced,
            Class::Episode(ep, detail) => {
                if sig.error.is_none() {
                    sig.error = Some(ep);
                    sig.detail = Some(detail);
                }
                // Publish what this build already has (lifecycle), then abort.
                if !lines.is_empty() {
                    let _ = self.commit(bw, draft, &lines, polled);
                }
                Flow::Abort
            }
            Class::PerBuild(code, detail) => {
                let scope = match res {
                    Res::Pull(n) => format!("pr {n}"),
                    Res::Discovery => "discovery".into(),
                    Res::Ci(_) => "ci".into(),
                    Res::Lists(_) => "reviews".into(),
                };
                let message = format!(
                    "build {} ({}) {scope}: {detail}",
                    bw.entry.slug, bw.entry.branch
                );
                lines.extend(Self::warning(&mut draft, code, &scope, message));
                match self.commit(bw, draft, &lines, polled) {
                    Flow::Fenced => Flow::Fenced,
                    _ => Flow::Next,
                }
            }
        }
    }

    fn build(&self, bw: &mut BuildWatch, sig: &mut CycleSignals) -> Flow {
        let mut draft = bw.state.clone();
        if draft.terminal == Some(Terminal::Merged) {
            return Flow::Next;
        }
        let base = self.base.clone();
        // a. Discovery by branch.
        if draft.pr.is_none() {
            if bw.binding.branch.is_empty() {
                return Flow::Next;
            }
            let head =
                encode_path_segment(&format!("{}:{}", self.ctx.slug.owner(), bw.binding.branch));
            let path = format!("{base}/pulls?state=open&head={head}&per_page=100");
            match self.fetch(bw, ResourceKey::Discovery, &path, Shape::Array, None) {
                Ok(chain) => {
                    sig.success = true;
                    let first_success = !draft.discovery_done;
                    draft.discovery_done = true;
                    let found = chain
                        .items
                        .iter()
                        .find_map(|v| v.get("number").and_then(Value::as_u64));
                    match found {
                        Some(n) => {
                            draft.pr = Some(n);
                            draft.discovered = true;
                            if !first_success {
                                draft.review.baseline = false;
                            }
                        }
                        None => {
                            // Any PR first seen later was created after start.
                            draft.review.baseline = false;
                            return self.commit(bw, draft, &[], None);
                        }
                    }
                }
                Err(e) => return self.fail(bw, draft, Vec::new(), e, Res::Discovery, sig),
            }
        }
        let n = draft.pr.expect("PR known");
        let polled = Some(n);
        // b. The PR.
        let pull = match self.fetch(
            bw,
            ResourceKey::Pull(n),
            &format!("{base}/pulls/{n}"),
            Shape::Single,
            polled,
        ) {
            Ok(chain) => {
                sig.success = true;
                match pull_from_json(&chain.items[0]) {
                    Ok(p) => p,
                    Err(_) => {
                        return self.fail(
                            bw,
                            draft,
                            Vec::new(),
                            PageError::Malformed {
                                url_idx: 0,
                                key: Some("number"),
                            },
                            Res::Pull(n),
                            sig,
                        );
                    }
                }
            }
            Err(e) => return self.fail(bw, draft, Vec::new(), e, Res::Pull(n), sig),
        };
        let mut batch = self.lifecycle(bw, &mut draft, &pull);
        draft.last = Some(pull.clone());
        if draft.terminal.is_some() {
            return self.commit(bw, draft, &batch, polled);
        }
        // c. CI for the head commit.
        let sha = pull.wire.head_sha.clone();
        if !sha.is_empty() {
            let enc = encode_path_segment(&sha);
            let checks = self.fetch(
                bw,
                ResourceKey::Checks(sha.clone()),
                &format!("{base}/commits/{enc}/check-runs?per_page=100"),
                Shape::Object("check_runs"),
                polled,
            );
            let both = checks.and_then(|c| {
                self.fetch(
                    bw,
                    ResourceKey::Status(sha.clone()),
                    &format!("{base}/commits/{enc}/status?per_page=100"),
                    Shape::Object("statuses"),
                    polled,
                )
                .map(|s| (c, s))
            });
            match both {
                Ok((checks, statuses)) => {
                    sig.success = true;
                    if let Some(res) = aggregate(&checks.items, &statuses.items) {
                        let key = (sha.clone(), res.state, res.failed_names());
                        if draft.ci_emitted.as_ref() != Some(&key) {
                            batch.push(note(
                                EVENT_CI_STATUS,
                                &EventCiStatus {
                                    build_id: Some(bw.binding.build_id.clone()),
                                    branch: bw.binding.branch.clone(),
                                    pr_number: Some(n),
                                    pr_url: Some(pull.wire.url.clone()).filter(|u| !u.is_empty()),
                                    head_sha: sha.clone(),
                                    state: res.state,
                                    summary: res.summary.clone(),
                                    failed_checks: res.failed.clone(),
                                },
                            ));
                            draft.ci_emitted = Some(key);
                        }
                    }
                }
                Err(e) => match classify(&e, Res::Ci(n)) {
                    Class::PerBuild(..) => {
                        let message = format!(
                            "build {} ({}) ci: {e}; no CI status is reported from a partial result",
                            bw.entry.slug, bw.entry.branch
                        );
                        batch.extend(Self::warning(&mut draft, "ci_unavailable", "ci", message));
                    }
                    _ => return self.fail(bw, draft, batch, e, Res::Ci(n), sig),
                },
            }
        }
        if let Flow::Fenced = self.commit(bw, draft, &batch, polled) {
            return Flow::Fenced;
        }
        // d. Reviews and comments.
        self.reviews(bw, n, &pull, sig)
    }

    /// `pr_updated` (+ `pr_merged` / `pr_closed`) for a material change.
    fn lifecycle(&self, bw: &BuildWatch, draft: &mut BuildState, pull: &PullInfo) -> Vec<Vec<u8>> {
        let mut batch = Vec::new();
        let prev = draft.last.as_ref().map(|p| &p.wire);
        let cur = &pull.wire;
        if prev.is_none_or(|p| materially_changed(p, cur)) {
            let changes = pr_changes(prev, cur, &bw.entry.target_branch);
            batch.push(note(
                EVENT_PR_UPDATED,
                &EventPrUpdated {
                    build_id: Some(bw.binding.build_id.clone()),
                    branch: bw.binding.branch.clone(),
                    pr: cur.clone(),
                    changes,
                },
            ));
            let url = Some(cur.url.clone()).filter(|u| !u.is_empty());
            if cur.merged && !prev.is_some_and(|p| p.merged) {
                batch.push(note(
                    EVENT_PR_MERGED,
                    &EventPrMerged {
                        head_sha: Some(cur.head_sha.clone()),
                        build_id: Some(bw.binding.build_id.clone()),
                        branch: cur.head_branch.clone(),
                        target_branch: cur.base_branch.clone(),
                        pr_number: Some(cur.number),
                        pr_url: url,
                        merge_commit_sha: cur.merge_commit_sha.clone(),
                        merged_by: pull.merged_by.clone(),
                        merged_at: pull.merged_at.clone(),
                    },
                ));
            } else if cur.state == PrState::Closed
                && !prev.is_some_and(|p| p.state == PrState::Closed)
            {
                batch.push(note(
                    EVENT_PR_CLOSED,
                    &EventPrClosed {
                        build_id: Some(bw.binding.build_id.clone()),
                        branch: bw.binding.branch.clone(),
                        pr_number: Some(cur.number),
                        pr_url: url,
                        closed_by: None,
                        closed_at: pull.closed_at.clone(),
                    },
                ));
            }
        }
        draft.terminal = match cur.state {
            PrState::Merged => Some(Terminal::Merged),
            PrState::Closed => Some(Terminal::Closed),
            _ => None,
        };
        batch
    }

    fn reviews(
        &self,
        bw: &mut BuildWatch,
        n: u64,
        pull: &PullInfo,
        sig: &mut CycleSignals,
    ) -> Flow {
        let polled = Some(n);
        let base = &self.base;
        let lists = [
            (
                ListKind::Reviews,
                ResourceKey::Reviews(n),
                format!("{base}/pulls/{n}/reviews?per_page=100"),
            ),
            (
                ListKind::ReviewComments,
                ResourceKey::ReviewComments(n),
                format!("{base}/pulls/{n}/comments?per_page=100"),
            ),
            (
                ListKind::IssueComments,
                ResourceKey::IssueComments(n),
                format!("{base}/issues/{n}/comments?per_page=100"),
            ),
        ];
        let mut fetched = Vec::new();
        for (kind, key, path) in lists {
            match self.fetch(bw, key, &path, Shape::Array, polled) {
                Ok(chain) => {
                    sig.success = true;
                    fetched.push((kind, chain.items));
                }
                // Nothing from this cycle is recorded; a baseline stays pending.
                Err(e) => {
                    let draft = bw.state.clone();
                    return self.fail(bw, draft, Vec::new(), e, Res::Lists(n), sig);
                }
            }
        }
        let cx = ItemCtx {
            build_id: &bw.binding.build_id,
            branch: &bw.binding.branch,
            pr_number: n,
            pr_url: &pull.wire.url,
        };
        let mut emits = Vec::new();
        let mut silent = Vec::new();
        for (kind, items) in &fetched {
            for v in items {
                match review_item(*kind, v, &cx) {
                    Some(Item::Emit { id, order, event }) => emits.push((order, id, event)),
                    Some(Item::SeenOnly(id)) => silent.push(id),
                    Some(Item::Pending) | None => {}
                }
            }
        }
        if bw.state.review.baseline {
            let mut draft = bw.state.clone();
            draft.review.seen.extend(silent);
            draft
                .review
                .seen
                .extend(emits.into_iter().map(|(_, id, _)| id));
            draft.review.baseline = false;
            return self.commit(bw, draft, &[], polled);
        }
        // Dismissed reviews and empty wrappers are marked seen without being
        // emitted, through an empty (but still admitted) publication, so a
        // wrapper edited to gain text later is never surfaced as new.
        silent.retain(|id| !bw.state.review.seen.contains(id));
        if !silent.is_empty() {
            let mut draft = bw.state.clone();
            draft.review.seen.extend(silent);
            if let Flow::Fenced = self.commit(bw, draft, &[], polled) {
                return Flow::Fenced;
            }
        }
        emits.retain(|(_, id, _)| !bw.state.review.seen.contains(id));
        emits.sort_by(|a, b| a.0.cmp(&b.0));
        for chunk in emits.chunks(REVIEW_CHUNK) {
            let lines: Vec<Vec<u8>> = chunk
                .iter()
                .map(|(_, _, ev)| note(EVENT_PR_REVIEW, ev.as_ref()))
                .collect();
            if !self.publ.publish(self.token, &bw.binding, polled, &lines) {
                return Flow::Fenced;
            }
            bw.state
                .review
                .seen
                .extend(chunk.iter().map(|(_, id, _)| id.clone()));
        }
        Flow::Next
    }
}

/// One session's watcher: owns its [`EtagCache`] and per-build state.
pub struct Watcher {
    ctx: Result<WatchCtx, String>,
    token: SessionToken,
    interval: Duration,
    initial: Range<u64>,
    cache: EtagCache,
    builds: BTreeMap<String, BuildWatch>,
    diag: Diag,
    config_reported: bool,
}

impl Watcher {
    /// `ctx` is `Err(message)` when the repository or client could not be
    /// resolved (reported once as `config_error` while builds are tracked).
    pub fn new(
        ctx: Result<WatchCtx, String>,
        token: SessionToken,
        interval: Duration,
        initial: Range<u64>,
    ) -> Self {
        Self {
            ctx,
            token,
            interval,
            initial,
            cache: EtagCache::new(),
            builds: BTreeMap::new(),
            diag: Diag::default(),
            config_reported: false,
        }
    }

    pub fn token(&self) -> &SessionToken {
        &self.token
    }

    pub fn cache(&self) -> &EtagCache {
        &self.cache
    }

    pub fn build(&self, build_id: &str) -> Option<&BuildWatch> {
        self.builds.get(build_id)
    }

    pub fn diag(&self) -> &Diag {
        &self.diag
    }

    /// Applies a tracked snapshot `(entry, incarnation)`: removed builds and
    /// replaced incarnations drop all state and owned cache URLs; a new
    /// incarnation always starts fresh (`Live`, nothing seen).
    pub fn apply_tracked(&mut self, snapshot: Vec<(TrackedBuild, u64)>) {
        let mut next = BTreeMap::new();
        for (entry, inc) in snapshot {
            let id = entry.build_id.clone();
            let bw = match self.builds.remove(&id) {
                Some(mut bw) if bw.binding.inc == inc => {
                    bw.update(entry, &self.cache);
                    bw
                }
                Some(mut old) => {
                    old.prune_all(&self.cache);
                    BuildWatch::new(entry, inc, false)
                }
                None => BuildWatch::new(entry, inc, self.initial.contains(&inc)),
            };
            next.insert(id, bw);
        }
        for (_, mut removed) in std::mem::take(&mut self.builds) {
            removed.prune_all(&self.cache);
        }
        self.builds = next;
    }

    /// One polling cycle. Returns before touching the client when nothing
    /// is tracked.
    pub fn poll_cycle(&mut self, publ: &dyn Publisher) -> CycleOutcome {
        let stop = CycleOutcome {
            next_delay: Duration::ZERO,
            min_delay: Duration::ZERO,
            stop: true,
        };
        let (idle_next, idle_min) = schedule(self.interval, 0, None);
        let idle = CycleOutcome {
            next_delay: idle_next,
            min_delay: idle_min,
            stop: false,
        };
        if self.builds.is_empty() {
            return if publ.active(&self.token) { idle } else { stop };
        }
        let ctx = match &self.ctx {
            Ok(ctx) => ctx.clone(),
            Err(message) => {
                if !self.config_reported {
                    let line = diagnostic(DiagnosticLevel::Error, "config_error", message.clone());
                    if !publ.publish_session(&self.token, &[line]) {
                        return stop;
                    }
                    self.config_reported = true;
                }
                return idle;
            }
        };
        let poll = Poll {
            ctx: &ctx,
            cache: &self.cache,
            token: &self.token,
            publ,
            base: repo_base(&ctx.slug),
        };
        let mut sig = CycleSignals::default();
        let mut fenced = false;
        for bw in self.builds.values_mut() {
            if !publ.active(&self.token) {
                return stop;
            }
            match poll.build(bw, &mut sig) {
                Flow::Next => {}
                Flow::Fenced => fenced = true,
                Flow::Abort => break,
            }
        }
        sig.rate_transition = ctx.client.take_rate_limit_transitions().iter().any(|t| {
            matches!(
                t,
                RateLimitTransition::Entered(_) | RateLimitTransition::Extended(_)
            )
        });
        let now = ctx.clock.now();
        sig.retry_after = ctx
            .client
            .rate_limit_cooldown()
            .map(|c| c.retry_after(now))
            .filter(|d| !d.is_zero());
        let (diag, events) = self.diag.step(&sig);
        let lines: Vec<Vec<u8>> = events.iter().map(|d| note(EVENT_DIAGNOSTIC, d)).collect();
        if !publ.publish_session(&self.token, &lines) {
            return stop;
        }
        self.diag = diag;
        let (mut next, min) = schedule(self.interval, self.diag.streak, sig.retry_after);
        if fenced {
            next = min;
        }
        CycleOutcome {
            next_delay: next,
            min_delay: min.min(next),
            stop: false,
        }
    }
}

#[cfg(test)]
mod tests;
