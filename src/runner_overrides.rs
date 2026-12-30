//! Runner selection with Director-driven, Board-backed overrides (ADR 009).
//!
//! The Board stores ephemeral `runner_overrides` rows keyed by scope (`director`, `default`, or a
//! build-scoped role), per-build `build_runner_overrides` rows, and per-spawn requests on
//! `specialist_jobs.spawn_override` (ADR 009 amendment). Resolution happens at every turn launch
//! inside the launch-capture transaction (`Board::begin_turn_launch`); this module holds the pure
//! precedence/mapping rules shared by the Board, the supervisor, and the CLI.

use anyhow::{Result, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::board::{BuildRunnerOverride, Lease, RunnerOverride};
use crate::config::{ResolvedRoleRunner, validate_runner_spec};

/// Override scope for the Director (never affected by the `default` scope).
pub const DIRECTOR_SCOPE: &str = "director";
/// Override scope applying to every build-scoped role without a role-specific override.
pub const DEFAULT_SCOPE: &str = "default";
/// `set_by` value for overrides written by the runtime itself (Director auto-failover).
pub const SYSTEM_SET_BY: &str = "system";
/// Lease gating reactive Director dispatch after a give-up until its cooldown elapses.
pub const DIRECTOR_FALLBACK_HOLD_LEASE: &str = "director:fallback-hold";
/// Wake reason enqueued for `director` when a human lifts the fallback hold early.
pub const FALLBACK_HOLD_LIFTED_WAKE_REASON: &str = "fallback_hold_lifted";

/// Returns every valid override scope: `director`, `default`, and each non-Director role.
pub fn override_scopes() -> Vec<&'static str> {
    let mut scopes = vec![DIRECTOR_SCOPE, DEFAULT_SCOPE];
    scopes.extend(
        crate::skills::ALL_ROLES
            .iter()
            .copied()
            .filter(|r| *r != DIRECTOR_SCOPE),
    );
    scopes
}

pub fn valid_override_scope(scope: &str) -> bool {
    override_scopes().contains(&scope)
}

pub fn validate_override_scope(scope: &str) -> Result<()> {
    if valid_override_scope(scope) {
        Ok(())
    } else {
        bail!(
            "invalid override scope `{scope}` (expected one of: {})",
            override_scopes().join(", ")
        )
    }
}

/// Ordered override scopes consulted when launching a turn for `role` (most specific first).
/// Director consults only `director`; every other role consults `<role>` then `default`.
pub fn scopes_for_role(role: &str) -> Vec<String> {
    if role == DIRECTOR_SCOPE {
        vec![DIRECTOR_SCOPE.to_string()]
    } else {
        vec![role.to_string(), DEFAULT_SCOPE.to_string()]
    }
}

/// Valid per-build override scopes: `default` and every non-Director role (the Director is
/// repo-wide, so it has no per-build scope).
pub fn build_override_scopes() -> Vec<&'static str> {
    override_scopes()
        .into_iter()
        .filter(|s| *s != DIRECTOR_SCOPE)
        .collect()
}

pub fn validate_build_override_scope(scope: &str) -> Result<()> {
    if scope == DIRECTOR_SCOPE {
        bail!(
            "the Director is repo-wide; per-build scope `director` is not supported (use `ab runner override director` without `--build`)"
        );
    }
    if build_override_scopes().contains(&scope) {
        Ok(())
    } else {
        bail!(
            "invalid per-build override scope `{scope}` (expected one of: {})",
            build_override_scopes().join(", ")
        )
    }
}

/// A **partial** runner override (ADR 009 amendment): a per-spawn request
/// (`ab spawn --runner/--model/--arg`) or a per-build row (`ab runner override --build`). Each
/// field is optional; [`apply_partial`] folds it over whatever would otherwise resolve.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartialRunnerOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// `None` = no `--arg` passed (inherit when the runner is unchanged); `Some` replaces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
}

impl PartialRunnerOverride {
    /// Builds a request from CLI flags (`args` empty = no `--arg`). `None` when no flag is set.
    pub fn from_flags(runner: Option<&str>, model: Option<&str>, args: &[String]) -> Option<Self> {
        let o = Self {
            runner: runner.map(str::to_string),
            model: model.map(str::to_string),
            args: (!args.is_empty()).then(|| args.to_vec()),
        };
        (!o.is_empty()).then_some(o)
    }

    pub fn is_empty(&self) -> bool {
        self.runner.is_none() && self.model.is_none() && self.args.is_none()
    }

    /// Same `RunnerSpec` rules as `ab runner override`; a model must be non-blank; at least one
    /// field must be set.
    pub fn validate(&self) -> Result<()> {
        if self.is_empty() {
            bail!("an override needs at least one of --runner, --model or --arg");
        }
        if let Some(r) = &self.runner {
            validate_runner_spec(r)?;
        }
        if let Some(m) = &self.model
            && m.trim().is_empty()
        {
            bail!("--model must not be empty");
        }
        Ok(())
    }

    /// Human summary, e.g. ``runner `codex` model `m2` args ["-q"]`` or ``model `m2` ``.
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        if let Some(r) = &self.runner {
            parts.push(format!("runner `{r}`"));
        }
        if let Some(m) = &self.model {
            parts.push(format!("model `{m}`"));
        }
        if let Some(a) = &self.args {
            parts.push(format!("args {a:?}"));
        }
        if parts.is_empty() {
            "(empty)".to_string()
        } else {
            parts.join(" ")
        }
    }
}

/// The partial-vs-wholesale rule (ADR 009 amendment), applied per layer:
///
/// - A `runner` that differs from `base.runner` (exact spec string) replaces the runner and
///   drops **everything** inherited: only this layer's `model` and `args` apply.
/// - Otherwise the runner is kept; `model` replaces the inherited model when set; `args`, when
///   set, **replace** the inherited args (they never append). Inherited args survive only when
///   no `--arg` was passed.
pub fn apply_partial(base: &ResolvedRoleRunner, o: &PartialRunnerOverride) -> ResolvedRoleRunner {
    let runner_changed = o.runner.as_deref().is_some_and(|r| r != base.runner);
    if runner_changed {
        ResolvedRoleRunner {
            runner: o.runner.clone().unwrap_or_default(),
            model: o.model.clone(),
            args: o.args.clone().unwrap_or_default(),
        }
    } else {
        ResolvedRoleRunner {
            runner: base.runner.clone(),
            model: o.model.clone().or_else(|| base.model.clone()),
            args: o.args.clone().unwrap_or_else(|| base.args.clone()),
        }
    }
}

/// The resolution target of one launch: the role plus, for build-scoped roles, the build (per-build
/// layers) and the job's per-spawn request. Built once per dispatch decision and shared by the
/// preview and the in-transaction capture so both resolve the same layers. The Director ignores
/// `build_id` and `spawn` (it is repo-wide).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunnerTarget<'a> {
    pub role: &'a str,
    pub build_id: Option<&'a str>,
    pub spawn: Option<&'a PartialRunnerOverride>,
}

impl<'a> RunnerTarget<'a> {
    /// The reactive or interactive Director (repo-wide layers only).
    pub fn director() -> Self {
        Self {
            role: DIRECTOR_SCOPE,
            build_id: None,
            spawn: None,
        }
    }

    /// `role` with no build or spawn layers (repo-wide resolution only).
    pub fn repo(role: &'a str) -> Self {
        Self {
            role,
            build_id: None,
            spawn: None,
        }
    }

    /// `role` on `build_id`, with an optional per-spawn request.
    pub fn build(
        role: &'a str,
        build_id: &'a str,
        spawn: Option<&'a PartialRunnerOverride>,
    ) -> Self {
        Self {
            role,
            build_id: Some(build_id),
            spawn,
        }
    }
}

/// Which per-build / per-spawn layers contributed to a launch, persisted as
/// `turn_runs.override_layers` (versioned JSON). The repo-wide layer stays in `override_scope`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverrideLayers {
    pub v: u32,
    /// Contributing per-build scopes, lowest precedence first (`default` before the role).
    #[serde(default)]
    pub build: Vec<String>,
    /// The per-spawn request, when one applied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn: Option<PartialRunnerOverride>,
}

pub const OVERRIDE_LAYERS_VERSION: u32 = 1;

impl OverrideLayers {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("OverrideLayers serializes")
    }

    /// Fail-soft parse (malformed or unknown-version JSON reads as `None`).
    pub fn parse(s: &str) -> Option<Self> {
        serde_json::from_str::<Self>(s)
            .ok()
            .filter(|l| l.v == OVERRIDE_LAYERS_VERSION)
    }
}

/// Provenance label for a launch, highest precedence first, e.g.
/// `spawn ← build coder ← build default ← repo default`. `None` when the launch used
/// `autobuild.toml` only.
pub fn override_label(repo_scope: Option<&str>, layers: Option<&OverrideLayers>) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(l) = layers {
        if l.spawn.is_some() {
            parts.push("spawn".to_string());
        }
        for scope in l.build.iter().rev() {
            parts.push(format!("build {scope}"));
        }
    }
    if let Some(s) = repo_scope {
        parts.push(format!("repo {s}"));
    }
    (!parts.is_empty()).then(|| parts.join(" ← "))
}

/// Where an effective runner came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RunnerSource {
    Config,
    Override { scope: String, set_by: String },
}

/// The runner a turn launched with plus full launch-time provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveRunner {
    pub runner: ResolvedRoleRunner,
    pub source: RunnerSource,
    /// The full selected override row (post-activation for a pending Director failover row).
    pub selected_override: Option<RunnerOverride>,
    /// Revision of the primary scope consulted (`director` for Director, `<role>` otherwise),
    /// captured in the same transaction as the selection.
    pub scope_rev: i64,
    /// Per-build rows folded over the repo-wide result, lowest precedence first.
    pub build_overrides: Vec<BuildRunnerOverride>,
    /// The per-spawn request folded last, when one applied.
    pub spawn_override: Option<PartialRunnerOverride>,
}

impl EffectiveRunner {
    /// The repo-wide override scope that applied (per-build / per-spawn layers are in
    /// [`Self::layers`]).
    pub fn override_scope(&self) -> Option<&str> {
        self.selected_override.as_ref().map(|o| o.scope.as_str())
    }

    /// Per-build / per-spawn provenance; `None` when neither layer contributed.
    pub fn layers(&self) -> Option<OverrideLayers> {
        if self.build_overrides.is_empty() && self.spawn_override.is_none() {
            return None;
        }
        Some(OverrideLayers {
            v: OVERRIDE_LAYERS_VERSION,
            build: self
                .build_overrides
                .iter()
                .map(|o| o.scope.clone())
                .collect(),
            spawn: self.spawn_override.clone(),
        })
    }

    /// Provenance label (see [`override_label`]).
    pub fn label(&self) -> Option<String> {
        override_label(self.override_scope(), self.layers().as_ref())
    }

    /// True when this launch runs on the runtime's automatic Director failover override.
    pub fn is_director_fallback(&self) -> bool {
        self.selected_override.as_ref().is_some_and(|o| {
            o.set_by == SYSTEM_SET_BY && (o.scope == DIRECTOR_SCOPE || o.source_turn_id.is_some())
        })
    }
}

/// Maps a selected override (if any) onto the configured runner. An override replaces runner,
/// model, and args **wholesale**: omitted model/args are never inherited from config.
pub fn apply_override(
    config_runner: &ResolvedRoleRunner,
    selected: Option<&RunnerOverride>,
) -> (ResolvedRoleRunner, RunnerSource) {
    match selected {
        Some(o) => (
            ResolvedRoleRunner {
                runner: o.runner.clone(),
                model: o.model.clone(),
                args: o.args.clone(),
            },
            RunnerSource::Override {
                scope: o.scope.clone(),
                set_by: o.set_by.clone(),
            },
        ),
        None => (config_runner.clone(), RunnerSource::Config),
    }
}

/// Human-readable runner description used in notices and status output.
pub fn describe_runner(runner: &str, model: Option<&str>, args: &[String]) -> String {
    let mut out = format!("`{runner}`");
    if let Some(m) = model {
        out.push_str(&format!(" (model `{m}`)"));
    }
    if !args.is_empty() {
        out.push_str(&format!(" args {args:?}"));
    }
    out
}

pub use crate::duration_fmt::format_duration_short;
use crate::duration_fmt::secs_until_ceil;

/// Human expiry fragment for an override relative to `now`. The countdown rounds up to the
/// displayed unit (see [`format_duration_short`]).
pub fn describe_override_expiry(o: &RunnerOverride, now: DateTime<Utc>) -> String {
    if o.is_pending() {
        return format!(
            "pending — cooldown {} starts at first fallback launch",
            format_duration_short(o.pending_ttl_seconds.unwrap_or(0) as i64)
        );
    }
    match o.expires_at.as_deref() {
        // Activated rows without an expiry predate required repo-wide TTLs (ADR 009 amendment
        // 2026-12-21); they stay active until cleared.
        None => "no expiry (legacy)".to_string(),
        Some(e) => match secs_until_ceil(e, now) {
            Some(left) if left <= 0 => "expired".to_string(),
            Some(left) => format!("expires in {}", format_duration_short(left)),
            None => format!("expires {e}"),
        },
    }
}

/// One-line human summary of an override, e.g.
/// `coder → codex (model gpt) by director, expires in 42m — quota reset`.
pub fn format_override_line(o: &RunnerOverride, now: DateTime<Utc>) -> String {
    let mut line = format!("{} → {}", o.scope, o.runner);
    if let Some(m) = &o.model {
        line.push_str(&format!(" (model {m})"));
    }
    if !o.args.is_empty() {
        line.push_str(&format!(" args {:?}", o.args));
    }
    if o.is_pending() {
        line.push_str(&format!(
            " ({}, {})",
            o.set_by,
            describe_override_expiry(o, now)
        ));
    } else {
        line.push_str(&format!(
            " by {}, {}",
            o.set_by,
            describe_override_expiry(o, now)
        ));
    }
    if !o.reason.is_empty() {
        line.push_str(&format!(" — {}", o.reason));
    }
    line
}

/// Where a [`JobRunnerOverride`]'s effective facts come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectiveSource {
    /// Captured at launch (`turn_runs`) for a running job: what is actually running.
    Launch,
    /// A side-effect-free preview of what the job would resolve to now (queued jobs).
    Preview,
}

/// The effective runner of an active job with a per-spawn request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveFacts {
    pub source: EffectiveSource,
    /// The launched turn (`None` for a preview).
    pub turn_id: Option<String>,
    pub runner: String,
    pub model: Option<String>,
    pub args: Vec<String>,
    /// Repo-wide override scope that applied, if any.
    pub override_scope: Option<String>,
    /// Per-build / per-spawn layers that applied, if any.
    pub layers: Option<OverrideLayers>,
}

impl EffectiveFacts {
    pub fn from_turn(turn: &crate::board::TurnRun) -> Self {
        Self {
            source: EffectiveSource::Launch,
            turn_id: Some(turn.id.clone()),
            runner: turn.runner.clone(),
            model: turn.model.clone(),
            args: turn.runner_args.clone(),
            override_scope: turn.override_scope.clone(),
            layers: turn.override_layers.clone(),
        }
    }

    pub fn from_preview(effective: &EffectiveRunner) -> Self {
        Self {
            source: EffectiveSource::Preview,
            turn_id: None,
            runner: effective.runner.runner.clone(),
            model: effective.runner.model.clone(),
            args: effective.runner.args.clone(),
            override_scope: effective.override_scope().map(str::to_string),
            layers: effective.layers(),
        }
    }

    pub fn label(&self) -> Option<String> {
        override_label(self.override_scope.as_deref(), self.layers.as_ref())
    }
}

/// An active (`queued` / `running`) specialist job carrying a per-spawn request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobRunnerOverride {
    /// Build slug.
    pub build: String,
    pub build_id: String,
    pub role: String,
    pub job_id: String,
    pub status: String,
    /// The request as passed to `ab spawn`.
    #[serde(rename = "override")]
    pub requested: PartialRunnerOverride,
    pub effective: EffectiveFacts,
}

/// One `ab runner list` entry; JSON objects carry a `kind` discriminator (`repo` | `build` |
/// `job`). Repo entries keep every [`RunnerOverride`] field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RunnerListEntry {
    Repo(RunnerOverride),
    Build(BuildRunnerOverride),
    Job(JobRunnerOverride),
}

/// Human expiry fragment for a per-build row relative to `now`.
pub fn describe_build_override_expiry(o: &BuildRunnerOverride, now: DateTime<Utc>) -> String {
    match o
        .expires_at
        .as_deref()
        .and_then(|e| secs_until_ceil(e, now))
    {
        Some(left) if left <= 0 => "expired".to_string(),
        Some(left) => format!("expires in {}", format_duration_short(left)),
        None => "no expiry".to_string(),
    }
}

/// e.g. ``foo/coder → model `m2` (set by `director`, expires in 2h) — reason``.
pub fn format_build_override_line(o: &BuildRunnerOverride, now: DateTime<Utc>) -> String {
    let mut line = format!(
        "{}/{} → {} (set by `{}`, {})",
        o.build,
        o.scope,
        o.partial().describe(),
        o.set_by,
        describe_build_override_expiry(o, now)
    );
    if !o.reason.is_empty() {
        line.push_str(&format!(" — {}", o.reason));
    }
    line
}

/// e.g. ``foo/coder job_x [running] requested model `m2`; launched `claude` (model `m2`)
/// (spawn ← repo default)`` or ``…[queued] requested …; would resolve now: `codex` ``.
pub fn format_job_override_line(j: &JobRunnerOverride) -> String {
    let e = &j.effective;
    let verb = match e.source {
        EffectiveSource::Launch => "launched",
        EffectiveSource::Preview => "would resolve now:",
    };
    let mut line = format!(
        "{}/{} {} [{}] requested {}; {verb} {}",
        j.build,
        j.role,
        j.job_id,
        j.status,
        j.requested.describe(),
        describe_runner(&e.runner, e.model.as_deref(), &e.args)
    );
    if let Some(label) = e.label() {
        line.push_str(&format!(" ({label})"));
    }
    line
}

/// Minimal view of an active per-spawn job for compact (TUI) summaries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnOverrideItem {
    pub build: String,
    pub role: String,
    pub job_id: String,
    pub requested: PartialRunnerOverride,
}

/// Compact TUI items for per-build rows and per-spawn jobs, e.g. `foo/coder→codex 42m` and
/// `foo/coder job→m2` (the runner when set, else the model, else `args`).
pub fn compact_build_override_items(
    builds: &[BuildRunnerOverride],
    jobs: &[SpawnOverrideItem],
    now: DateTime<Utc>,
) -> Vec<String> {
    let target = |o: &PartialRunnerOverride| {
        o.runner
            .clone()
            .or_else(|| o.model.clone())
            .unwrap_or_else(|| "args".to_string())
    };
    let mut out: Vec<String> = builds
        .iter()
        .map(|o| {
            let mut p = format!("{}/{}→{}", o.build, o.scope, target(&o.partial()));
            match o
                .expires_at
                .as_deref()
                .and_then(|e| secs_until_ceil(e, now))
            {
                Some(left) if left <= 0 => p.push_str(" expired"),
                Some(left) => p.push_str(&format!(" {}", format_duration_short(left))),
                None => {}
            }
            p
        })
        .collect();
    out.extend(
        jobs.iter()
            .map(|j| format!("{}/{} job→{}", j.build, j.role, target(&j.requested))),
    );
    out
}

/// Active Director fallback hold (give-up cooldown), as surfaced by status, TUI, and Web.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectorFallbackHold {
    /// `retry_at`: when the hold lease, cooldown timer, and any surviving system override expire.
    pub until: String,
    /// Cooldown timer that retries the Director (from the lease holder `timer:<id>`).
    pub timer_id: Option<String>,
}

impl DirectorFallbackHold {
    pub fn from_lease(lease: &Lease) -> Self {
        Self {
            until: lease.expires_at.clone(),
            timer_id: lease.holder.strip_prefix("timer:").map(str::to_string),
        }
    }
}

/// Human hold line, e.g. `Director fallback hold until 2026-… (timer tmr_x), retry in 28m`.
pub fn format_hold_line(h: &DirectorFallbackHold, now: DateTime<Utc>) -> String {
    let mut line = format!("Director fallback hold until {}", h.until);
    if let Some(t) = &h.timer_id {
        line.push_str(&format!(" (timer {t})"));
    }
    if let Some(left) = secs_until_ceil(&h.until, now)
        && left > 0
    {
        line.push_str(&format!(", retry in {}", format_duration_short(left)));
    }
    line
}

/// Compact one-line summary for the TUI, e.g.
/// `coder→codex 42m · director→codex (system, pending)`. `None` when there are no overrides.
pub fn compact_overrides_summary(
    overrides: &[RunnerOverride],
    now: DateTime<Utc>,
) -> Option<String> {
    if overrides.is_empty() {
        return None;
    }
    let parts: Vec<String> = overrides
        .iter()
        .map(|o| {
            let mut p = format!("{}→{}", o.scope, o.runner);
            let system = o.set_by == SYSTEM_SET_BY;
            if o.is_pending() {
                p.push_str(" (system, pending)");
                return p;
            }
            if system {
                p.push_str(" (system)");
            }
            match o
                .expires_at
                .as_deref()
                .and_then(|e| secs_until_ceil(e, now))
            {
                Some(left) if left <= 0 => p.push_str(" expired"),
                Some(left) => p.push_str(&format!(" {}", format_duration_short(left))),
                None => {}
            }
            p
        })
        .collect();
    Some(parts.join(" · "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ovr(scope: &str, runner: &str, set_by: &str) -> RunnerOverride {
        RunnerOverride {
            scope: scope.to_string(),
            runner: runner.to_string(),
            model: None,
            args: Vec::new(),
            expires_at: None,
            set_by: set_by.to_string(),
            reason: String::new(),
            created_at: "2026-01-01T00:00:00+00:00".to_string(),
            source_turn_id: None,
            activated_at: Some("2026-01-01T00:00:00+00:00".to_string()),
            pending_ttl_seconds: None,
        }
    }

    #[test]
    fn scope_validation_and_precedence_order() {
        for s in [
            "director",
            "default",
            "lead",
            "coder",
            "code-reviewer",
            "reconciler",
        ] {
            assert!(valid_override_scope(s), "{s}");
        }
        for s in ["", "lead:foo", "bogus", "Director"] {
            assert!(!valid_override_scope(s), "{s}");
            assert!(validate_override_scope(s).is_err());
        }
        assert_eq!(scopes_for_role("director"), vec!["director"]);
        assert_eq!(scopes_for_role("coder"), vec!["coder", "default"]);
        assert_eq!(scopes_for_role("lead"), vec!["lead", "default"]);
    }

    #[test]
    fn override_replaces_runner_model_and_args_wholesale() {
        let cfg = ResolvedRoleRunner {
            runner: "claude".into(),
            model: Some("m1".into()),
            args: vec!["--x".into()],
        };
        let o = ovr("coder", "codex", "director");
        let (eff, src) = apply_override(&cfg, Some(&o));
        assert_eq!(eff.runner, "codex");
        assert_eq!(eff.model, None);
        assert!(eff.args.is_empty());
        assert_eq!(
            src,
            RunnerSource::Override {
                scope: "coder".into(),
                set_by: "director".into()
            }
        );
        let (eff, src) = apply_override(&cfg, None);
        assert_eq!(eff, cfg);
        assert_eq!(src, RunnerSource::Config);
    }

    #[test]
    fn director_fallback_detection_requires_system_director_row() {
        let mk = |o: Option<RunnerOverride>| EffectiveRunner {
            runner: ResolvedRoleRunner {
                runner: "x".into(),
                model: None,
                args: vec![],
            },
            source: RunnerSource::Config,
            selected_override: o,
            scope_rev: 0,
            build_overrides: Vec::new(),
            spawn_override: None,
        };
        assert!(mk(Some(ovr("director", "codex", "system"))).is_director_fallback());
        assert!(!mk(Some(ovr("director", "codex", "user"))).is_director_fallback());
        assert!(!mk(Some(ovr("lead", "codex", "system"))).is_director_fallback());
        assert!(!mk(None).is_director_fallback());
    }

    #[test]
    fn override_lines_render_expiry_and_pending_state() {
        let now = DateTime::parse_from_rfc3339("2026-01-01T00:00:00+00:00")
            .unwrap()
            .with_timezone(&Utc);
        let mut o = ovr("coder", "codex", "director");
        o.model = Some("gpt".into());
        o.expires_at = Some("2026-01-01T00:42:00+00:00".into());
        o.reason = "quota".into();
        assert_eq!(
            format_override_line(&o, now),
            "coder → codex (model gpt) by director, expires in 42m — quota"
        );
        o.expires_at = None;
        assert_eq!(describe_override_expiry(&o, now), "no expiry (legacy)");
        assert_eq!(
            format_override_line(&o, now),
            "coder → codex (model gpt) by director, no expiry (legacy) — quota"
        );
        o.expires_at = Some("not-a-timestamp".into());
        assert_eq!(describe_override_expiry(&o, now), "expires not-a-timestamp");
        let mut p = ovr("director", "codex", "system");
        p.activated_at = None;
        p.pending_ttl_seconds = Some(1800);
        assert_eq!(
            format_override_line(&p, now),
            "director → codex (system, pending — cooldown 30m starts at first fallback launch)"
        );
        assert_eq!(format_duration_short(3 * 3600 + 5 * 60), "3h05m");
    }

    #[test]
    fn countdowns_round_up_to_the_displayed_unit() {
        let now = DateTime::parse_from_rfc3339("2026-01-01T00:00:00+00:00")
            .unwrap()
            .with_timezone(&Utc);
        let at = |d: chrono::TimeDelta| (now + d).to_rfc3339();
        let ms = chrono::TimeDelta::milliseconds;
        let mut o = ovr("coder", "codex", "director");

        o.expires_at = Some(at(chrono::TimeDelta::minutes(30) - ms(500)));
        assert_eq!(describe_override_expiry(&o, now), "expires in 30m");
        assert_eq!(
            compact_overrides_summary(&[o.clone()], now).unwrap(),
            "coder→codex 30m"
        );
        o.expires_at = Some(at(ms(1500)));
        assert_eq!(describe_override_expiry(&o, now), "expires in 2s");
        o.expires_at = Some(at(chrono::TimeDelta::microseconds(1)));
        assert_eq!(describe_override_expiry(&o, now), "expires in 1s");
        assert_eq!(
            compact_overrides_summary(&[o.clone()], now).unwrap(),
            "coder→codex 1s"
        );
        o.expires_at = Some(at(chrono::TimeDelta::seconds(3599) + ms(1)));
        assert_eq!(describe_override_expiry(&o, now), "expires in 1h00m");

        for past in [
            chrono::TimeDelta::zero(),
            -ms(1),
            -chrono::TimeDelta::minutes(5),
        ] {
            o.expires_at = Some(at(past));
            assert_eq!(describe_override_expiry(&o, now), "expired");
            assert_eq!(
                compact_overrides_summary(&[o.clone()], now).unwrap(),
                "coder→codex expired"
            );
        }

        let mut hold = DirectorFallbackHold {
            until: at(chrono::TimeDelta::minutes(30) - ms(500)),
            timer_id: None,
        };
        assert!(
            format_hold_line(&hold, now).ends_with(", retry in 30m"),
            "{}",
            format_hold_line(&hold, now)
        );
        hold.until = at(-ms(1));
        assert!(!format_hold_line(&hold, now).contains("retry in"));
    }

    #[test]
    fn compact_summary_and_hold_line_render_pending_system_and_expiring_rows() {
        let now = DateTime::parse_from_rfc3339("2026-01-01T00:00:00+00:00")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(compact_overrides_summary(&[], now), None);
        let mut coder = ovr("coder", "codex", "director");
        coder.expires_at = Some("2026-01-01T00:42:00+00:00".into());
        let mut pending = ovr("director", "codex", "system");
        pending.activated_at = None;
        pending.pending_ttl_seconds = Some(1800);
        let mut active_sys = ovr("director", "codex", "system");
        active_sys.expires_at = Some("2026-01-01T00:28:00+00:00".into());
        assert_eq!(
            compact_overrides_summary(&[coder.clone(), pending.clone()], now).unwrap(),
            "coder→codex 42m · director→codex (system, pending)"
        );
        assert_eq!(
            compact_overrides_summary(&[active_sys], now).unwrap(),
            "director→codex (system) 28m"
        );
        assert_eq!(
            format_override_line(&pending, now),
            "director → codex (system, pending — cooldown 30m starts at first fallback launch)"
        );

        let hold = DirectorFallbackHold::from_lease(&Lease {
            resource: DIRECTOR_FALLBACK_HOLD_LEASE.into(),
            holder: "timer:tmr_1".into(),
            expires_at: "2026-01-01T00:30:00+00:00".into(),
            acquired_at: "2026-01-01T00:00:00+00:00".into(),
        });
        assert_eq!(hold.timer_id.as_deref(), Some("tmr_1"));
        assert_eq!(
            format_hold_line(&hold, now),
            "Director fallback hold until 2026-01-01T00:30:00+00:00 (timer tmr_1), retry in 30m"
        );
    }

    fn base() -> ResolvedRoleRunner {
        ResolvedRoleRunner {
            runner: "claude".into(),
            model: Some("m1".into()),
            args: vec!["--cfg".into()],
        }
    }

    fn p(
        runner: Option<&str>,
        model: Option<&str>,
        args: Option<&[&str]>,
    ) -> PartialRunnerOverride {
        PartialRunnerOverride {
            runner: runner.map(str::to_string),
            model: model.map(str::to_string),
            args: args.map(|a| a.iter().map(|s| s.to_string()).collect()),
        }
    }

    fn rr(runner: &str, model: Option<&str>, args: &[&str]) -> ResolvedRoleRunner {
        ResolvedRoleRunner {
            runner: runner.into(),
            model: model.map(str::to_string),
            args: args.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn apply_partial_matrix_keeps_or_drops_inherited_fields() {
        let b = base();
        // No flags: unchanged.
        assert_eq!(apply_partial(&b, &PartialRunnerOverride::default()), b);
        // `--model` only keeps the runner and args.
        assert_eq!(
            apply_partial(&b, &p(None, Some("m2"), None)),
            rr("claude", Some("m2"), &["--cfg"])
        );
        // Same `--runner`, no args: keeps model and args.
        assert_eq!(apply_partial(&b, &p(Some("claude"), None, None)), b);
        // Same `--runner` + `--arg`: args replace (never append); model kept.
        assert_eq!(
            apply_partial(&b, &p(Some("claude"), None, Some(&["-x"]))),
            rr("claude", Some("m1"), &["-x"])
        );
        // `--arg` only: replaces args on the same runner.
        assert_eq!(
            apply_partial(&b, &p(None, None, Some(&["-y", "-z"]))),
            rr("claude", Some("m1"), &["-y", "-z"])
        );
        // Different `--runner`: drops inherited model and args.
        assert_eq!(
            apply_partial(&b, &p(Some("codex"), None, None)),
            rr("codex", None, &[])
        );
        // Different `--runner` + `--model` / `--arg`: only those apply.
        assert_eq!(
            apply_partial(&b, &p(Some("codex"), Some("gpt"), Some(&["-q"]))),
            rr("codex", Some("gpt"), &["-q"])
        );
        // An empty `--arg ""` is one empty argv element, not a clear.
        assert_eq!(
            apply_partial(&b, &p(None, None, Some(&[""]))).args,
            vec![String::new()]
        );
    }

    #[test]
    fn partial_override_flags_validation_and_description() {
        assert_eq!(PartialRunnerOverride::from_flags(None, None, &[]), None);
        let o =
            PartialRunnerOverride::from_flags(Some("codex"), Some("gpt"), &["-q".into()]).unwrap();
        assert_eq!(o, p(Some("codex"), Some("gpt"), Some(&["-q"])));
        assert_eq!(o.describe(), r#"runner `codex` model `gpt` args ["-q"]"#);
        assert_eq!(p(None, Some("m"), None).describe(), "model `m`");
        o.validate().unwrap();
        p(Some("sh:echo hi"), None, None).validate().unwrap();
        for bad in [
            PartialRunnerOverride::default(),
            p(Some("bogus"), None, None),
            p(Some("sh:"), None, None),
            p(None, Some(" "), None),
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
        }
        // Compact JSON (absent fields omitted) round-trips.
        let json = serde_json::to_string(&p(None, Some("m"), None)).unwrap();
        assert_eq!(json, r#"{"model":"m"}"#);
        assert_eq!(
            serde_json::from_str::<PartialRunnerOverride>(&json).unwrap(),
            p(None, Some("m"), None)
        );
    }

    #[test]
    fn build_scopes_exclude_the_director() {
        assert!(validate_build_override_scope("default").is_ok());
        assert!(validate_build_override_scope("lead").is_ok());
        assert!(validate_build_override_scope("coder").is_ok());
        let err = validate_build_override_scope("director").unwrap_err();
        assert!(err.to_string().contains("repo-wide"), "{err}");
        assert!(validate_build_override_scope("bogus").is_err());
        assert!(!build_override_scopes().contains(&"director"));
    }

    #[test]
    fn layers_round_trip_and_label_provenance() {
        let layers = OverrideLayers {
            v: OVERRIDE_LAYERS_VERSION,
            build: vec!["default".into(), "coder".into()],
            spawn: Some(p(None, Some("m2"), None)),
        };
        let json = layers.to_json();
        assert_eq!(
            json,
            r#"{"v":1,"build":["default","coder"],"spawn":{"model":"m2"}}"#
        );
        assert_eq!(OverrideLayers::parse(&json), Some(layers.clone()));
        assert_eq!(OverrideLayers::parse(r#"{"v":2,"build":[]}"#), None);
        assert_eq!(OverrideLayers::parse("not json"), None);
        assert_eq!(
            override_label(Some("default"), Some(&layers)).as_deref(),
            Some("spawn ← build coder ← build default ← repo default")
        );
        assert_eq!(
            override_label(Some("coder"), None).as_deref(),
            Some("repo coder")
        );
        assert_eq!(override_label(None, None), None);
    }

    #[test]
    fn build_and_job_lines_and_compact_items() {
        let now = DateTime::parse_from_rfc3339("2026-01-01T00:00:00+00:00")
            .unwrap()
            .with_timezone(&Utc);
        let row = BuildRunnerOverride {
            build: "foo".into(),
            build_id: "bld_1".into(),
            scope: "coder".into(),
            runner: None,
            model: Some("m2".into()),
            args: None,
            expires_at: Some("2026-01-01T02:00:00+00:00".into()),
            set_by: "director".into(),
            reason: "cheaper".into(),
            created_at: "2026-01-01T00:00:00+00:00".into(),
        };
        assert_eq!(
            format_build_override_line(&row, now),
            "foo/coder → model `m2` (set by `director`, expires in 2h00m) — cheaper"
        );
        let job = JobRunnerOverride {
            build: "foo".into(),
            build_id: "bld_1".into(),
            role: "tester".into(),
            job_id: "job_1".into(),
            status: "queued".into(),
            requested: p(Some("codex"), None, None),
            effective: EffectiveFacts {
                source: EffectiveSource::Preview,
                turn_id: None,
                runner: "codex".into(),
                model: None,
                args: vec![],
                override_scope: None,
                layers: Some(OverrideLayers {
                    v: 1,
                    build: vec![],
                    spawn: Some(p(Some("codex"), None, None)),
                }),
            },
        };
        assert_eq!(
            format_job_override_line(&job),
            "foo/tester job_1 [queued] requested runner `codex`; would resolve now: `codex` (spawn)"
        );
        let mut launched = job.clone();
        launched.status = "running".into();
        launched.effective.source = EffectiveSource::Launch;
        launched.effective.turn_id = Some("trn_1".into());
        assert!(
            format_job_override_line(&launched)
                .contains("[running] requested runner `codex`; launched `codex`")
        );
        let items = compact_build_override_items(
            &[row],
            &[SpawnOverrideItem {
                build: "foo".into(),
                role: "coder".into(),
                job_id: "job_2".into(),
                requested: p(None, Some("m3"), None),
            }],
            now,
        );
        assert_eq!(items, vec!["foo/coder→m2 2h00m", "foo/coder job→m3"]);
        // JSON entries are discriminated by `kind`.
        let v = serde_json::to_value(RunnerListEntry::Job(job)).unwrap();
        assert_eq!(v["kind"], "job");
        assert_eq!(v["override"]["runner"], "codex");
        assert_eq!(v["effective"]["source"], "preview");
    }
}
