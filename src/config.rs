use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

pub mod layout;
pub(crate) mod migration;
pub mod profile;
pub mod roster;

pub use layout::{
    EITHER_PRIMARY_LABEL, Layout, LayoutKind, LayoutResolution, PERSONAL_CONFIG_LABEL,
    resolve_layout,
};

pub const CONFIG_FILE: &str = "autobuild.toml";
pub const STATE_DIR: &str = ".autobuild";
pub const BOARD_DB_FILE: &str = "board.db";

/// Maximum supported `runtime.turn_timeout_seconds` (30 days).
/// Checked arithmetic in the runner and board remains the final safety check
/// for monotonic-clock and timestamp representability across platforms.
pub const MAX_TURN_TIMEOUT_SECONDS: u64 = 30 * 86_400; // 2_592_000

/// Maximum supported `runtime.lease_ttl_seconds` (365 days).
/// Keeps lease expirations within 4-digit RFC3339 years alongside checked
/// timestamp arithmetic in the board.
pub const MAX_LEASE_TTL_SECONDS: i64 = 365 * 86_400; // 31_536_000

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    #[serde(skip)]
    pub roster: Option<roster::ResolvedRoster>,
    pub intake_responder: Option<String>,
    pub base_branch: String,
    pub director: DirectorConfig,
    pub runtime: RuntimeConfig,
    pub ui: UiConfig,
    pub tickets: TicketsConfig,
    pub forge: ForgeConfig,
    pub commands: CommandsConfig,
    pub verify: VerifyConfig,
    pub roles: BTreeMap<String, RoleConfig>,
    /// `[hooks.<name>]` command hooks (runtime.md §1 "Command hooks").
    pub hooks: BTreeMap<String, HookConfig>,
    pub channels: BTreeMap<String, ChannelConfig>,
    pub schedules: BTreeMap<String, ScheduleConfig>,
    /// `[updates]` GitHub Releases update checker (runtime.md §1 "Update checker", ADR 021).
    pub updates: UpdatesConfig,
}

impl Default for Config {
    fn default() -> Self {
        let mut roles = BTreeMap::new();
        roles.insert(
            "default".to_string(),
            RoleConfig {
                runner: Some("claude".to_string()),
                model: None,
                args: None,
                ..Default::default()
            },
        );
        roles.insert(
            "plan-reviewer".to_string(),
            RoleConfig {
                runner: Some("codex".to_string()),
                model: None,
                args: None,
                ..Default::default()
            },
        );
        roles.insert(
            "code-reviewer".to_string(),
            RoleConfig {
                runner: Some("codex".to_string()),
                model: None,
                args: None,
                ..Default::default()
            },
        );
        Self {
            roster: None,
            intake_responder: None,
            base_branch: "main".to_string(),
            director: DirectorConfig::default(),
            runtime: RuntimeConfig::default(),
            ui: UiConfig::default(),
            tickets: TicketsConfig::default(),
            forge: ForgeConfig::default(),
            commands: CommandsConfig::default(),
            verify: VerifyConfig::default(),
            roles,
            hooks: BTreeMap::new(),
            channels: BTreeMap::new(),
            schedules: BTreeMap::new(),
            updates: UpdatesConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MissedPolicy {
    #[default]
    Once,
    Skip,
    Each,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScheduleConfig {
    pub cron: Option<String>,
    pub channel: Option<String>,
    pub message: Option<String>,
    pub timezone: Option<String>,
    pub missed: MissedPolicy,
    pub enabled: bool,
}
impl Default for ScheduleConfig {
    fn default() -> Self {
        Self {
            cron: None,
            channel: None,
            message: None,
            timezone: None,
            missed: MissedPolicy::Once,
            enabled: true,
        }
    }
}

/// Declarative channel metadata; durable history remains on the Board.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChannelConfig {
    pub description: Option<String>,
    pub responder: Option<String>,
    pub enabled: bool,
}
impl Default for ChannelConfig {
    fn default() -> Self {
        Self {
            description: None,
            responder: None,
            enabled: true,
        }
    }
}

/// Maximum number of `[hooks.<name>]` tables.
pub const MAX_HOOKS: usize = 32;
/// Default `[hooks.<name>].timeout_seconds`.
pub const DEFAULT_HOOK_TIMEOUT_SECONDS: u64 = 30;
/// Maximum `[hooks.<name>].timeout_seconds`.
pub const MAX_HOOK_TIMEOUT_SECONDS: u64 = 3600;

/// One `[hooks.<name>]` table: an observe-only command run once per matching Board event, with
/// the event's JSON envelope on stdin (runtime.md §1 "Command hooks").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HookConfig {
    /// Run as `sh -lc <command>` in the main checkout; required when enabled.
    pub command: Option<String>,
    /// Event globs; `None` selects the default attention filter.
    pub events: Option<Vec<String>>,
    pub timeout_seconds: u64,
    pub enabled: bool,
}

impl Default for HookConfig {
    fn default() -> Self {
        Self {
            command: None,
            events: None,
            timeout_seconds: DEFAULT_HOOK_TIMEOUT_SECONDS,
            enabled: true,
        }
    }
}

/// Whether `name` is a valid hook name (`^[A-Za-z0-9_-]{1,64}$`).
pub fn is_valid_hook_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Error for a `url` / `secret_env` hook key (either file).
const URL_HOOKS_UNSUPPORTED: &str = "url hooks are not supported yet";
const URL_HOOKS_HINT: &str = "wrap delivery in a `command` (e.g. `curl …`) or remove the hook";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DirectorMode {
    Interactive,
    Reactive,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DirectorConfig {
    pub mode: DirectorMode,
    pub runner: String,
    pub model: Option<String>,
    pub args: Vec<String>,
    /// Optional deterministic Director fallback runner (ADR 009). Used for reactive headless
    /// Director turns only, after any failure or liveness timeout of the primary runner.
    pub fallback: Option<DirectorFallbackConfig>,
    /// Liveness deadline for EVERY reactive headless Director turn (whether or not a fallback is
    /// configured): such turns run with `min(turn_timeout_seconds, fallback_after_seconds)`.
    pub fallback_after_seconds: u64,
    /// TTL of the automatic `director` failover override, counted from the first fallback turn
    /// launch; also the give-up retry (cooldown timer) delay.
    pub fallback_cooldown_seconds: u64,
    /// Periodic Director health-check wake interval (ADR 016 §2). `0` disables; bounded by
    /// [`MAX_LEASE_TTL_SECONDS`]. Read from the live config each supervisor tick.
    pub health_check_interval_seconds: u64,
}

pub const DEFAULT_FALLBACK_AFTER_SECONDS: u64 = 600;
pub const DEFAULT_FALLBACK_COOLDOWN_SECONDS: u64 = 1800;
pub const DEFAULT_HEALTH_CHECK_INTERVAL_SECONDS: u64 = 1800;

impl Default for DirectorConfig {
    fn default() -> Self {
        Self {
            mode: DirectorMode::Reactive,
            runner: "claude".to_string(),
            model: None,
            args: Vec::new(),
            fallback: None,
            fallback_after_seconds: DEFAULT_FALLBACK_AFTER_SECONDS,
            fallback_cooldown_seconds: DEFAULT_FALLBACK_COOLDOWN_SECONDS,
            health_check_interval_seconds: DEFAULT_HEALTH_CHECK_INTERVAL_SECONDS,
        }
    }
}

/// `[director.fallback]`: the runner/model/args reactive Director turns fail over to.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DirectorFallbackConfig {
    pub runner: String,
    pub model: Option<String>,
    pub args: Vec<String>,
}

impl DirectorFallbackConfig {
    pub fn resolved(&self) -> ResolvedRoleRunner {
        ResolvedRoleRunner {
            runner: self.runner.clone(),
            model: self.model.clone(),
            args: self.args.clone(),
        }
    }
}

/// Prefixes of the shell/test runner forms. Transcript parsing classifies runners by prefix alone
/// (see `stream::is_shell_runner`), independent of payload validation.
pub const SHELL_RUNNER_PREFIXES: [&str; 4] = ["sh:", "cmd:", "sh+resume:", "cmd+resume:"];

/// Every accepted runner form, for "unknown runner" errors.
pub const RUNNER_SPEC_FORMS: &str =
    "`claude`, `codex`, `agy`, `sh:<cmd>`, `cmd:<path>`, `sh+resume:<cmd>`, or `cmd+resume:<path>`";

/// A parsed runner spec. Shell/exec payloads are kept verbatim (everything after the prefix,
/// untrimmed); trimming is only used to reject an empty payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunnerSpec<'a> {
    Claude,
    Codex,
    Agy,
    /// `sh:<cmd>` / `sh+resume:<cmd>`: runs `sh -lc <cmd> sh <args...>` (`$0` is `sh`, so the
    /// configured args arrive as `$1..$N`).
    Shell {
        cmd: &'a str,
        resume: bool,
    },
    /// `cmd:<path>` / `cmd+resume:<path>`: execs `<path>` with the configured args. Use an
    /// absolute path or a bare name found on `PATH`: a relative path containing `/` is resolved
    /// platform-dependently (against the build worktree on Linux, `ab up`'s cwd on macOS).
    Exec {
        path: &'a str,
        resume: bool,
    },
}

impl<'a> RunnerSpec<'a> {
    /// Parses `claude`, `codex`, `agy`, `sh:<cmd>`, `cmd:<path>`, `sh+resume:<cmd>`, or
    /// `cmd+resume:<path>`. Shell/exec payloads must be non-empty.
    pub fn parse(runner: &'a str) -> Result<Self> {
        const SHELL: [(&str, bool); 2] = [("sh:", false), ("sh+resume:", true)];
        const EXEC: [(&str, bool); 2] = [("cmd:", false), ("cmd+resume:", true)];
        for (prefix, resume) in SHELL {
            if let Some(cmd) = runner.strip_prefix(prefix) {
                if cmd.trim().is_empty() {
                    bail!(
                        "invalid runner `{runner}`: `{prefix}` requires a non-empty shell command"
                    );
                }
                return Ok(Self::Shell { cmd, resume });
            }
        }
        for (prefix, resume) in EXEC {
            if let Some(path) = runner.strip_prefix(prefix) {
                if path.trim().is_empty() {
                    bail!(
                        "invalid runner `{runner}`: `{prefix}` requires a non-empty executable path"
                    );
                }
                return Ok(Self::Exec { path, resume });
            }
        }
        match runner {
            "claude" => Ok(Self::Claude),
            "codex" => Ok(Self::Codex),
            "agy" => Ok(Self::Agy),
            other => bail!("unknown runner `{other}` (expected {RUNNER_SPEC_FORMS})"),
        }
    }

    /// Whether this runner can host an interactive `ab director` session.
    pub fn supports_interactive(&self) -> bool {
        matches!(self, Self::Claude | Self::Codex | Self::Agy)
    }
}

/// Validates a runner spec string (see [`RunnerSpec::parse`]). Shared by config validation and
/// `ab runner override`.
pub fn validate_runner_spec(runner: &str) -> Result<()> {
    RunnerSpec::parse(runner).map(|_| ())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RuntimeConfig {
    pub max_concurrent_turns: usize,
    /// Hard runaway backstop per Build (ADR 013); reaching it pauses wakes for the Build.
    pub default_turns_budget: i64,
    /// Soft `@director` review mark every N turns below the hard budget (ADR 013); `0` disables.
    pub review_turns_interval: i64,
    pub turn_timeout_seconds: u64,
    pub poll_interval_ms: u64,
    pub lease_ttl_seconds: i64,
    /// Resume native CLI sessions of timed-out / interrupted turns (ADR 010).
    pub resume_interrupted: bool,
    /// Maximum consecutive resumes in one chain (`0` disables resume).
    pub max_resume_chain: u32,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            max_concurrent_turns: 4,
            default_turns_budget: 75,
            review_turns_interval: 25,
            turn_timeout_seconds: 1800,
            poll_interval_ms: 300,
            lease_ttl_seconds: 3600,
            resume_interrupted: true,
            max_resume_chain: 3,
        }
    }
}

/// Default `[updates].check_interval_seconds` (6 hours).
pub const DEFAULT_UPDATE_CHECK_INTERVAL_SECONDS: u64 = 21_600;
/// Minimum non-zero `[updates].check_interval_seconds` (5 minutes).
pub const MIN_UPDATE_CHECK_INTERVAL_SECONDS: u64 = 300;
/// Maximum `[updates].check_interval_seconds` (7 days).
pub const MAX_UPDATE_CHECK_INTERVAL_SECONDS: u64 = 604_800;

/// `[updates]`: the periodic GitHub Releases update checker (runtime.md §1 "Update checker").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdatesConfig {
    /// Check for newer Autobuild releases (default `true`).
    pub check: bool,
    /// Seconds between re-checks; `0` checks once at startup only.
    pub check_interval_seconds: u64,
}

impl Default for UpdatesConfig {
    fn default() -> Self {
        Self {
            check: true,
            check_interval_seconds: DEFAULT_UPDATE_CHECK_INTERVAL_SECONDS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    /// Run the foreground Terminal UI under `ab up` (default `true`).
    pub tui: bool,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self { tui: true }
    }
}

/// The effective `[tickets].scope_label` when `source = "github"` omits the key (tickets.md §1),
/// matching Autobuild 1.x's `readyLabels = ["autobuild"]`.
pub const DEFAULT_GITHUB_SCOPE_LABEL: &str = "autobuild";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TicketsConfig {
    pub namespace: Option<String>,
    pub project_lead: Option<String>,
    pub source: String,
    pub command: Option<Vec<String>>,
    /// Optional label marking the subset of an external tracker managed by this install
    /// (tickets.md §1, Tracker Scope). Resolved once at load time: omitted on `source = "github"`
    /// means [`DEFAULT_GITHUB_SCOPE_LABEL`], omitted on any other source means `None`, and an
    /// explicit `""` opts out (`None`, the whole tracker) on every source. Ignored, with a
    /// warning, for `source = "local"`.
    pub scope_label: Option<String>,
    pub create_labels: Vec<String>,
    pub ready_labels: Vec<String>,
    pub create_assignee: Option<String>,
    pub ready_assignee: Option<String>,
    /// Runtime-only resolution provenance (never read from or written to `autobuild.toml`):
    /// `true` only on an external session's **effective** config whose `ready_assignee` is the
    /// adapter's `authenticated_user` substituted for `"me"` by
    /// [`crate::tickets::effective_tickets_config`]. Lets eligibility tell a resolved login that
    /// happens to be `me` apart from the unresolved `"me"` sentinel (tickets.md §3.1).
    #[serde(skip)]
    pub ready_assignee_resolved: bool,
    pub intake_wake: bool,
    pub poll_interval_seconds: u64,
    pub github: GitHubTicketsConfig,
    pub linear: LinearTicketsConfig,
}

impl Default for TicketsConfig {
    fn default() -> Self {
        Self {
            namespace: None,
            project_lead: None,
            source: "local".to_string(),
            command: None,
            scope_label: None,
            create_labels: Vec::new(),
            ready_labels: Vec::new(),
            create_assignee: None,
            ready_assignee: None,
            ready_assignee_resolved: false,
            intake_wake: true,
            poll_interval_seconds: 30,
            github: GitHubTicketsConfig::default(),
            linear: LinearTicketsConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GitHubTicketsConfig {
    pub repo: Option<String>,
    pub state_labels: BTreeMap<String, String>,
}

/// `[tickets.linear]`: settings for the first-party `ab-tickets-linear` companion
/// (tickets.md §2, §6). Forwarded verbatim as the adapter's `initialize` payload.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LinearTicketsConfig {
    /// The Linear team key (`ENG`) this install manages; required when `source = "linear"`.
    pub team_key: Option<String>,
    /// Canonical status → Linear workflow state name (or state type) overrides.
    pub state_map: BTreeMap<String, String>,
}

/// `[forge]`: out-of-process forge adapter (PR linkage, events, landing) — `docs/design/forge.md`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ForgeConfig {
    /// `"local"` (default, zero subprocesses) | `"github"` | `"command"`.
    pub provider: String,
    /// Adapter executable + args; required for `"command"`, optional override for `"github"`.
    pub command: Option<Vec<String>>,
    /// Advisory SOP hint surfaced in prompts: `"director"` (default) | `"human"`.
    pub merge_policy: String,
    /// Hint passed to polling adapters; must be `>= 5`.
    pub poll_interval_seconds: u64,
    pub github: GitHubForgeConfig,
}

impl Default for ForgeConfig {
    fn default() -> Self {
        Self {
            provider: "local".to_string(),
            command: None,
            merge_policy: "director".to_string(),
            poll_interval_seconds: 30,
            github: GitHubForgeConfig::default(),
        }
    }
}

impl ForgeConfig {
    /// True when a forge adapter is configured (`provider != "local"`).
    pub fn is_enabled(&self) -> bool {
        self.provider != "local"
    }
}

/// `[forge.github]`: options forwarded to the adapter in `initialize.params.config.adapter`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GitHubForgeConfig {
    pub repo: Option<String>,
    /// `"auto"` (default) | `"merge"` | `"squash"` | `"rebase"`.
    pub merge_method: String,
    pub auto_merge: bool,
    pub delete_branch_on_merge: bool,
    pub ignore_bot_comments: bool,
}

impl Default for GitHubForgeConfig {
    fn default() -> Self {
        Self {
            repo: None,
            merge_method: "auto".to_string(),
            auto_merge: false,
            delete_branch_on_merge: true,
            ignore_bot_comments: true,
        }
    }
}

pub const DEPRECATED_UI_ENABLED_NOTICE: &str = "[ui].enabled is deprecated and ignored: the Web UI is not included in Autobuild 2.0 (deferred to a future release); use [ui].tui to toggle the Terminal UI";

/// Warning for a removed Web UI `[ui]` key (`web`, `host`, `port`). The Web UI is not part of
/// Autobuild 2.0, so these keys are accepted (any value) and ignored.
pub fn removed_web_ui_key_notice(key: &str) -> String {
    removed_web_ui_key_notice_in(key, CONFIG_FILE)
}

/// [`removed_web_ui_key_notice`] for a key found in `file`.
fn removed_web_ui_key_notice_in(key: &str, file: &str) -> String {
    format!(
        "[ui].{key} is no longer supported and ignored: the Web UI is not included in Autobuild 2.0 (deferred to a future release); remove it from {file}"
    )
}

const KNOWN_TOP_LEVEL_KEYS: &[&str] = &[
    "intake_responder",
    "base_branch",
    "director",
    "runtime",
    "ui",
    "tickets",
    "forge",
    "commands",
    "verify",
    "roles",
    "hooks",
    "channels",
    "schedules",
    "updates",
];
const KNOWN_UPDATES_KEYS: &[&str] = &["check", "check_interval_seconds"];
const KNOWN_HOOK_KEYS: &[&str] = &["command", "events", "timeout_seconds", "enabled"];
const KNOWN_DIRECTOR_KEYS: &[&str] = &[
    "mode",
    "runner",
    "model",
    "args",
    "fallback",
    "fallback_after_seconds",
    "fallback_cooldown_seconds",
    "health_check_interval_seconds",
];
const KNOWN_DIRECTOR_FALLBACK_KEYS: &[&str] = &["runner", "model", "args"];
const KNOWN_RUNTIME_KEYS: &[&str] = &[
    "max_concurrent_turns",
    "default_turns_budget",
    "review_turns_interval",
    "turn_timeout_seconds",
    "poll_interval_ms",
    "lease_ttl_seconds",
    "resume_interrupted",
    "max_resume_chain",
];
const KNOWN_UI_KEYS: &[&str] = &["tui"];
const REMOVED_WEB_UI_KEYS: &[&str] = &["web", "host", "port"];
const KNOWN_TICKETS_KEYS: &[&str] = &[
    "namespace",
    "project_lead",
    "source",
    "command",
    "scope_label",
    "create_labels",
    "ready_labels",
    "create_assignee",
    "ready_assignee",
    "intake_wake",
    "poll_interval_seconds",
    "github",
    "linear",
];
const KNOWN_TICKETS_GITHUB_KEYS: &[&str] = &["repo", "state_labels"];
const KNOWN_TICKETS_LINEAR_KEYS: &[&str] = &["team_key", "state_map"];
const KNOWN_FORGE_KEYS: &[&str] = &[
    "provider",
    "command",
    "merge_policy",
    "poll_interval_seconds",
    "github",
];
const KNOWN_FORGE_GITHUB_KEYS: &[&str] = &[
    "repo",
    "merge_method",
    "auto_merge",
    "delete_branch_on_merge",
    "ignore_bot_comments",
];
const KNOWN_COMMANDS_KEYS: &[&str] = &["setup"];
const KNOWN_VERIFY_KEYS: &[&str] = &["command", "commands"];
const KNOWN_ROLE_KEYS: &[&str] = &[
    "default",
    "director",
    "lead",
    "planner",
    "plan-reviewer",
    "coder",
    "code-reviewer",
    "tester",
    "reconciler",
];
const KNOWN_ROLE_FIELD_KEYS: &[&str] = &[
    "runner",
    "model",
    "args",
    "kind",
    "description",
    "skill",
    "prompt",
    "write_access",
    "allow",
    "max_turns_per_hour",
    "enabled",
];

/// 1.x role-field migration hints, shared by the `autobuild.toml` warnings and the
/// `.autobuild/local.toml` rejections.
const ROLE_RUNTIME_1X_HINT: &str = "use `runner` (and \"agy\" instead of \"antigravity\")";
const ROLE_ALTERNATES_1X_HINT: &str = "2.0 has no alternates chain — use `ab runner override <scope>` for temporary swaps and `[director.fallback]` for Director failover (ADR 009)";
const ROLE_SESSION_BUDGET_1X_HINT: &str = "use `[runtime].turn_timeout_seconds` (per turn) and `[runtime].default_turns_budget` (per build)";
const ROLE_ACCOUNT_1X_HINT: &str =
    "unused in 2.0 (runners use the installed CLI's own login or environment credentials)";

fn sorted_table_entries(table: &toml::map::Map<String, toml::Value>) -> Vec<(&str, &toml::Value)> {
    let mut entries: Vec<(&str, &toml::Value)> =
        table.iter().map(|(k, v)| (k.as_str(), v)).collect();
    entries.sort_by_key(|(a, _)| *a);
    entries
}

/// One structured config warning: the file it came from, the TOML key path it concerns, the
/// rendered message, and whether it is an Autobuild 1.x migration finding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigWarning {
    pub file: String,
    pub key: String,
    pub message: String,
    /// Every 1.x migration hint is tagged `(1.x…)` in its text; the flag is derived from that
    /// tag so the two cannot drift.
    pub legacy_1x: bool,
}

/// Deduplicating (by message) warning accumulator for one file.
struct WarningAcc<'f> {
    file: &'f str,
    out: Vec<ConfigWarning>,
    seen: HashSet<String>,
}

impl<'f> WarningAcc<'f> {
    fn new(file: &'f str) -> Self {
        Self {
            file,
            out: Vec::new(),
            seen: HashSet::new(),
        }
    }

    fn push(&mut self, key: impl Into<String>, message: String) {
        if self.seen.insert(message.clone()) {
            let legacy_1x = message.contains("(1.x");
            self.out.push(ConfigWarning {
                file: self.file.to_string(),
                key: key.into(),
                message,
                legacy_1x,
            });
        }
    }
}

/// Inspects raw `autobuild.toml` bytes and returns deterministic, deduplicated warnings for any
/// unknown keys or deprecated Autobuild 1.x configuration entries, with targeted 1.x -> 2.0
/// migration hints where applicable.
///
/// Returns an empty list if the bytes are not valid UTF-8 or valid TOML (parse errors are reported
/// separately by [`Config::load`] / [`Config::from_toml_bytes`]).
pub fn config_warnings_from_bytes(bytes: &[u8]) -> Vec<String> {
    messages(structured_warnings_from_bytes(bytes, CONFIG_FILE))
}

fn messages(warnings: Vec<ConfigWarning>) -> Vec<String> {
    warnings.into_iter().map(|w| w.message).collect()
}

/// [`config_warnings_from_bytes`] attributed to `file`. With [`LOCAL_CONFIG_LABEL`] the bytes are
/// read as a `.autobuild/local.toml` layer: committed-only checks (such as `[tickets].scope_label` advisories) are skipped because those
/// keys are hard errors there.
fn structured_warnings_from_bytes(bytes: &[u8], file: &str) -> Vec<ConfigWarning> {
    layer_warnings(bytes, file, false)
}

fn versioned_primary(base: Option<&[u8]>) -> Option<toml::Table> {
    let table = toml::from_str::<toml::Table>(std::str::from_utf8(base?).ok()?).ok()?;
    (table.get("role_version")?.as_integer() == Some(1)).then_some(table)
}

fn layer_warnings(bytes: &[u8], file: &str, versioned_local: bool) -> Vec<ConfigWarning> {
    let local = file == LOCAL_CONFIG_LABEL;
    let Ok(raw) = std::str::from_utf8(bytes) else {
        return Vec::new();
    };
    let Ok(val) = toml::from_str::<toml::Value>(raw) else {
        return Vec::new();
    };
    let Some(root) = val.as_table() else {
        return Vec::new();
    };

    let mut acc = WarningAcc::new(file);

    for (key, value) in sorted_table_entries(root) {
        if (versioned_local || root.contains_key("role_version"))
            && matches!(key, "role_version" | "roles" | "director_migration")
        {
            continue;
        }
        if !KNOWN_TOP_LEVEL_KEYS.contains(&key) {
            let msg = match key {
                "baseBranch" => {
                    format!("unknown key `baseBranch` in {file} (1.x); use `base_branch`")
                }
                "capacity" => {
                    format!(
                        "unknown key `capacity` in {file} (1.x); use `[runtime].max_concurrent_turns`"
                    )
                }
                "ticketScanIntervalSeconds" => format!(
                    "unknown key `ticketScanIntervalSeconds` in {file} (1.x); use `[tickets].poll_interval_seconds`"
                ),
                "policy" => {
                    format!(
                        "unknown section `[policy]` in {file} (1.x); unused in 2.0 (see `[runtime].default_turns_budget`)"
                    )
                }
                "merge" => {
                    format!(
                        "unknown section `[[merge]]` in {file} (1.x); unused in 2.0 (merge authority belongs to the Director)"
                    )
                }
                "landing" => format!(
                    "unknown section `[[landing]]` in {file} (1.x); unused in 2.0 (landing is the Director's call: put landing policy in the `ab-director` skill's `## Repository Customizations` and set `[forge].merge_policy`)"
                ),
                "finalize" => {
                    format!("unknown section `[finalize]` in {file} (1.x); unused in 2.0")
                }
                "workspace" => {
                    format!(
                        "unknown section `[workspace]` in {file} (1.x); unused in 2.0 (Autobuild runs the installed agent CLIs locally with your shell credentials; there is no sandbox provisioning)"
                    )
                }
                "accounts" => {
                    format!(
                        "unknown section `[accounts]` in {file} (1.x); unused in 2.0 (runners use each installed CLI's own login or environment credentials)"
                    )
                }
                "store" => {
                    format!(
                        "unknown section `[store]` in {file} (1.x hosted store); unused in 2.0 (state lives in the local `.autobuild/board.db`)"
                    )
                }
                "generated" => {
                    format!(
                        "unknown section `[[generated]]` in {file} (1.x); unused in 2.0 (move regeneration steps into the `## Repository Customizations` of the `ab-reconciler` and `ab-coder` skills)"
                    )
                }
                "pr" => {
                    format!(
                        "unknown section `[pr]` in {file} (1.x); unused in 2.0 (agents open PRs with `gh pr create`; put PR conventions in your agent instructions, e.g. AGENTS.md)"
                    )
                }
                "profiles" => format!(
                    "unknown section `[profiles]` in {file} (1.x); unused in 2.0 (choose runners per spawn with `ab spawn --runner/--model`, per build with `ab runner override --build`, or put routing policy in the `ab-lead` / `ab-director` skills' `## Repository Customizations`)"
                ),
                "plugins" => format!(
                    "unknown key `plugins` in {file} (1.x); unused in 2.0 (use `[hooks.<name>]` commands, `cmd:` runners, or `[tickets]` / `[forge]` `command` adapters)"
                ),
                "orchestrator" => format!(
                    "unknown section `[orchestrator]` in {file} (1.x); unused in 2.0 (the Director role replaces it; see `[director]`)"
                ),
                "upgrade" => format!(
                    "unknown section `[upgrade]` in {file} (1.x); unused in 2.0 (run `ab skills upgrade`, and upgrade the `ab` package with your package manager)"
                ),
                "operator" => {
                    format!("unknown section `[operator]` in {file} (1.x); unused in 2.0")
                }
                other => format!("unknown key `{other}` in {file}"),
            };
            acc.push(key, msg);
            continue;
        }

        let Some(section) = value.as_table() else {
            continue;
        };

        match key {
            "director" => {
                for (subkey, subval) in sorted_table_entries(section) {
                    if subkey == "fallback" {
                        if let Some(fb_table) = subval.as_table() {
                            for (fb_key, _) in sorted_table_entries(fb_table) {
                                if !KNOWN_DIRECTOR_FALLBACK_KEYS.contains(&fb_key) {
                                    acc.push(
                                        format!("director.fallback.{fb_key}"),
                                        format!(
                                            "unknown key `director.fallback.{fb_key}` in {file}"
                                        ),
                                    );
                                }
                            }
                        }
                        continue;
                    }
                    if !KNOWN_DIRECTOR_KEYS.contains(&subkey) {
                        acc.push(
                            format!("director.{subkey}"),
                            format!("unknown key `director.{subkey}` in {file}"),
                        );
                    }
                }
            }
            "runtime" => {
                for (subkey, _) in sorted_table_entries(section) {
                    if !KNOWN_RUNTIME_KEYS.contains(&subkey) {
                        acc.push(
                            format!("runtime.{subkey}"),
                            format!("unknown key `runtime.{subkey}` in {file}"),
                        );
                    }
                }
            }
            "ui" => {
                for (subkey, _) in sorted_table_entries(section) {
                    if subkey == "enabled" {
                        acc.push(
                            "ui.enabled",
                            if local {
                                format!("{DEPRECATED_UI_ENABLED_NOTICE} (in {file})")
                            } else {
                                DEPRECATED_UI_ENABLED_NOTICE.to_string()
                            },
                        );
                    } else if REMOVED_WEB_UI_KEYS.contains(&subkey) {
                        acc.push(
                            format!("ui.{subkey}"),
                            removed_web_ui_key_notice_in(subkey, file),
                        );
                    } else if !KNOWN_UI_KEYS.contains(&subkey) {
                        acc.push(
                            format!("ui.{subkey}"),
                            format!("unknown key `ui.{subkey}` in {file}"),
                        );
                    }
                }
            }
            "tickets" => {
                if !local {
                    for msg in scope_label_warnings(section) {
                        acc.push("tickets.scope_label", msg);
                    }
                }
                for (subkey, subval) in sorted_table_entries(section) {
                    if subkey == "github" {
                        if let Some(gh_table) = subval.as_table() {
                            for (gh_key, _) in sorted_table_entries(gh_table) {
                                if !KNOWN_TICKETS_GITHUB_KEYS.contains(&gh_key) {
                                    acc.push(
                                        format!("tickets.github.{gh_key}"),
                                        format!("unknown key `tickets.github.{gh_key}` in {file}"),
                                    );
                                }
                            }
                        }
                        continue;
                    }
                    if subkey == "linear" {
                        if let Some(linear_table) = subval.as_table() {
                            for (linear_key, _) in sorted_table_entries(linear_table) {
                                if !KNOWN_TICKETS_LINEAR_KEYS.contains(&linear_key) {
                                    acc.push(
                                        format!("tickets.linear.{linear_key}"),
                                        format!(
                                            "unknown key `tickets.linear.{linear_key}` in {file}"
                                        ),
                                    );
                                }
                            }
                        }
                        continue;
                    }
                    if KNOWN_TICKETS_KEYS.contains(&subkey) {
                        continue;
                    }
                    let msg = match subkey {
                        "createLabels" => {
                            format!(
                                "unknown key `tickets.createLabels` in {file} (1.x); use `tickets.create_labels`"
                            )
                        }
                        "readyLabels" => {
                            format!(
                                "unknown key `tickets.readyLabels` in {file} (1.x); use `tickets.ready_labels`"
                            )
                        }
                        "createAssignee" => {
                            format!(
                                "unknown key `tickets.createAssignee` in {file} (1.x); use `tickets.create_assignee`"
                            )
                        }
                        "readyAssignee" => {
                            format!(
                                "unknown key `tickets.readyAssignee` in {file} (1.x); use `tickets.ready_assignee`"
                            )
                        }
                        "readyState" | "claimedState" | "doneState" | "triageState"
                        | "proposalState" => format!(
                            "unknown key `tickets.{subkey}` in {file} (1.x); use canonical 2.0 statuses, `[tickets.github].state_labels` or `[tickets.linear].state_map`"
                        ),
                        "teamKey" => {
                            format!(
                                "unknown key `tickets.teamKey` in {file} (1.x); use `[tickets.linear].team_key`"
                            )
                        }
                        "createState" => {
                            format!(
                                "unknown key `tickets.createState` in {file} (1.x); pass `ab ticket create --status <triage|icebox|ready>` (default `ready`)"
                            )
                        }
                        "backlogState" => {
                            format!(
                                "unknown key `tickets.backlogState` in {file} (1.x); use the canonical `icebox` status (`[tickets.github].state_labels.icebox` on GitHub, `[tickets.linear].state_map.icebox` on Linear)"
                            )
                        }
                        "rejectedState" => {
                            format!(
                                "unknown key `tickets.rejectedState` in {file} (1.x); use the canonical `closed` status (a GitHub issue closed as not planned, `[tickets.linear].state_map.closed` on Linear)"
                            )
                        }
                        "url" => format!(
                            "unknown key `tickets.url` in {file} (1.x hosted store); unused in 2.0"
                        ),
                        "dir" => format!(
                            "unknown key `tickets.dir` in {file} (1.x); unused in 2.0 (local tickets live in `.autobuild/board.db`; re-create `.autobuild/tickets/*.md` entries with `ab ticket create`)"
                        ),
                        other => format!("unknown key `tickets.{other}` in {file}"),
                    };
                    acc.push(format!("tickets.{subkey}"), msg);
                }
            }
            "forge" => {
                for (subkey, subval) in sorted_table_entries(section) {
                    if subkey == "github" {
                        if let Some(gh_table) = subval.as_table() {
                            for (gh_key, _) in sorted_table_entries(gh_table) {
                                if !KNOWN_FORGE_GITHUB_KEYS.contains(&gh_key) {
                                    acc.push(
                                        format!("forge.github.{gh_key}"),
                                        format!("unknown key `forge.github.{gh_key}` in {file}"),
                                    );
                                }
                            }
                        }
                        continue;
                    }
                    if KNOWN_FORGE_KEYS.contains(&subkey) {
                        continue;
                    }
                    let msg = if KNOWN_FORGE_GITHUB_KEYS.contains(&subkey) {
                        format!(
                            "unknown key `forge.{subkey}` in {file}; use `[forge.github].{subkey}`"
                        )
                    } else {
                        format!("unknown key `forge.{subkey}` in {file}")
                    };
                    acc.push(format!("forge.{subkey}"), msg);
                }
            }
            "updates" => {
                for (subkey, _) in sorted_table_entries(section) {
                    if !KNOWN_UPDATES_KEYS.contains(&subkey) {
                        acc.push(
                            format!("updates.{subkey}"),
                            format!("unknown key `updates.{subkey}` in {file}"),
                        );
                    }
                }
            }
            "commands" => {
                for (subkey, _) in sorted_table_entries(section) {
                    if !KNOWN_COMMANDS_KEYS.contains(&subkey) {
                        acc.push(
                            format!("commands.{subkey}"),
                            format!(
                                "unknown key `commands.{subkey}` in {file} (only `commands.setup` is supported in 2.0; move check commands to `[verify].commands`)"
                            ),
                        );
                    }
                }
            }
            "verify" => {
                for (subkey, subval) in sorted_table_entries(section) {
                    if KNOWN_VERIFY_KEYS.contains(&subkey) {
                        continue;
                    }
                    let msg = if subkey == "steps" {
                        format!(
                            "unknown key `verify.steps` in {file} (1.x); use `[verify].commands` (and `ab-tester` for acceptance testing)"
                        )
                    } else if subval.is_table() {
                        format!(
                            "unknown section `[verify.{subkey}]` in {file} (1.x); use `[verify].commands` (and `ab-tester` for acceptance testing)"
                        )
                    } else {
                        format!("unknown key `verify.{subkey}` in {file}")
                    };
                    acc.push(format!("verify.{subkey}"), msg);
                }
            }
            "schedules" => {
                for (name, value) in sorted_table_entries(section) {
                    if let Some(table) = value.as_table() {
                        for (field, _) in sorted_table_entries(table) {
                            if ![
                                "cron", "channel", "message", "timezone", "missed", "enabled",
                            ]
                            .contains(&field)
                            {
                                acc.push(
                                    format!("schedules.{name}.{field}"),
                                    format!("unknown key `schedules.{name}.{field}` in {file}"),
                                );
                            }
                        }
                    }
                }
            }
            "channels" => {
                for (name, value) in sorted_table_entries(section) {
                    if let Some(table) = value.as_table() {
                        for (field, _) in sorted_table_entries(table) {
                            if !["description", "responder", "enabled"].contains(&field) {
                                acc.push(
                                    format!("channels.{name}.{field}"),
                                    format!("unknown key `channels.{name}.{field}` in {file}"),
                                );
                            }
                        }
                    }
                }
            }
            "hooks" => {
                for (name, hook_val) in sorted_table_entries(section) {
                    let Some(hook_table) = hook_val.as_table() else {
                        continue;
                    };
                    for (field, _) in sorted_table_entries(hook_table) {
                        if KNOWN_HOOK_KEYS.contains(&field) {
                            continue;
                        }
                        // `url` / `secret_env` are hard errors (see `Config::from_toml_bytes` and
                        // [`legacy_1x_errors_from_bytes`]).
                        let msg = match field {
                            "url" | "secret_env" => continue,
                            "timeoutSeconds" => format!(
                                "unknown key `hooks.{name}.timeoutSeconds` in {file} (1.x); use `timeout_seconds`"
                            ),
                            "secretEnv" => format!(
                                "unknown key `hooks.{name}.secretEnv` in {file} (1.x); {URL_HOOKS_UNSUPPORTED}, {URL_HOOKS_HINT}"
                            ),
                            other => format!("unknown key `hooks.{name}.{other}` in {file}"),
                        };
                        acc.push(format!("hooks.{name}.{field}"), msg);
                    }
                }
            }
            "roles" => {
                for (role, role_val) in sorted_table_entries(section) {
                    if !KNOWN_ROLE_KEYS.contains(&role) && role_val.get("kind").is_none() {
                        let role_msg = match legacy_1x_role_hint(role) {
                            Some(hint) => {
                                format!("unknown role `roles.{role}` in {file} (1.x); {hint}")
                            }
                            None => format!("unknown role `roles.{role}` in {file}"),
                        };
                        acc.push(format!("roles.{role}"), role_msg);
                    }

                    if let Some(role_table) = role_val.as_table() {
                        for (field, _) in sorted_table_entries(role_table) {
                            if KNOWN_ROLE_FIELD_KEYS.contains(&field) {
                                continue;
                            }
                            let field_msg = match field {
                                "runtime" => format!(
                                    "unknown key `roles.{role}.runtime` in {file} (1.x); {ROLE_RUNTIME_1X_HINT}"
                                ),
                                "alternates" => format!(
                                    "unknown key `roles.{role}.alternates` in {file} (1.x); {ROLE_ALTERNATES_1X_HINT}"
                                ),
                                "account" => format!(
                                    "unknown key `roles.{role}.account` in {file} (1.x); {ROLE_ACCOUNT_1X_HINT}"
                                ),
                                "sessionBudgetSeconds" => format!(
                                    "unknown key `roles.{role}.sessionBudgetSeconds` in {file} (1.x); {ROLE_SESSION_BUDGET_1X_HINT}"
                                ),
                                other => {
                                    format!("unknown key `roles.{role}.{other}` in {file}")
                                }
                            };
                            acc.push(format!("roles.{role}.{field}"), field_msg);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    acc.out
}

/// Migration hint for a 1.x role name (`None` for any other unknown role).
fn legacy_1x_role_hint(role: &str) -> Option<&'static str> {
    Some(match role {
        "plan" => "use `[roles.planner]`",
        "plan-review" => "use `[roles.plan-reviewer]`",
        "implement" => "use `[roles.coder]`",
        "code-review" => "use `[roles.code-reviewer]`",
        "reconcile" => "use `[roles.reconciler]`",
        "finalize" => {
            "2.0 has no finalize role (put PR conventions in the `ab-coder` / `ab-lead` skills' `## Repository Customizations`)"
        }
        "propose" | "harvest" | "harvest-review" | "judge" => {
            "2.0 dropped this role (see the ab-guide cookbook, \"Out-of-Scope Observations and Follow-Up Harvesting\")"
        }
        "slug" => "2.0 dropped this role (build slugs come from `ab build start --slug`)",
        "upgrade" => {
            "2.0 dropped this role (`ab skills upgrade` runs as a normal build; see the ab-guide `references/system.md`)"
        }
        _ => return None,
    })
}

/// Blocking 1.x settings found by a raw TOML scan of one layer, reported even when the layer
/// fails to parse into [`Config`] so a single pass names every one: `tickets.source = "file" |
/// "hosted"`, scalar `forge = "…"`, and `[hooks.<name>].url` / `secret_env`.
fn legacy_1x_errors_from_bytes(bytes: &[u8], file: &str) -> Vec<ConfigWarning> {
    let Ok(raw) = std::str::from_utf8(bytes) else {
        return Vec::new();
    };
    let Ok(toml::Value::Table(root)) = raw.parse::<toml::Value>() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut push = |key: String, message: String| {
        out.push(ConfigWarning {
            file: file.to_string(),
            key,
            message,
            legacy_1x: true,
        })
    };
    if let Some(source) = root
        .get("tickets")
        .and_then(toml::Value::as_table)
        .and_then(|t| t.get("source"))
        .and_then(toml::Value::as_str)
        && let Some(msg) = legacy_1x_ticket_source_error(source, file)
    {
        push("tickets.source".to_string(), msg);
    }
    if let Some(toml::Value::String(v)) = root.get("forge") {
        push(
            "forge".to_string(),
            format!("{file}: {}", scalar_forge_hint(v)),
        );
    }
    if let Some(hooks) = root.get("hooks").and_then(toml::Value::as_table) {
        for (name, hook) in sorted_table_entries(hooks) {
            let Some(hook) = hook.as_table() else {
                continue;
            };
            for key in ["url", "secret_env"] {
                if hook.contains_key(key) {
                    push(
                        format!("hooks.{name}.{key}"),
                        format!(
                            "{file}: `hooks.{name}.{key}` (1.x): {URL_HOOKS_UNSUPPORTED}; {URL_HOOKS_HINT}"
                        ),
                    );
                }
            }
        }
    }
    out
}

/// The hard error for a 1.x `tickets.source` value (`None` for any other value).
fn legacy_1x_ticket_source_error(source: &str, file: &str) -> Option<String> {
    Some(match source {
        "file" => format!(
            "{file}: tickets.source = \"file\" is a 1.x setting and is no longer supported in 2.0; remove `source = \"file\"` (or set `source = \"local\"`). 2.0 keeps local tickets in `.autobuild/board.db`; re-create `.autobuild/tickets/*.md` entries with `ab ticket create` (see the `ab-guide` skill's `references/migrate-1x.md`, installed by `ab init` at `{MIGRATE_1X_GUIDE}`)"
        ),
        "hosted" => format!(
            "{file}: tickets.source = \"hosted\" is a 1.x setting (the hosted ticket store) and is not supported in 2.0; set `source = \"local\"` (or omit it), `source = \"github\"` or `source = \"linear\"`. 2.0 cannot read the hosted store: to keep its tickets, export them with your 1.x `ab ticket show <id> --json` (reinstall 1.x temporarily if needed) and re-create them with `ab ticket create`; see the `ab-guide` skill's `references/migrate-1x.md` (installed by `ab init` at `{MIGRATE_1X_GUIDE}`)"
        ),
        _ => return None,
    })
}

/// Severity of a [`ConfigDiagnostic`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticSeverity {
    Warn,
    Error,
}

/// One structured config finding for `ab doctor`: a warning from [`config_warnings`] or a blocking
/// 1.x setting from the raw scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigDiagnostic {
    pub file: String,
    pub key: String,
    pub severity: DiagnosticSeverity,
    pub message: String,
    pub legacy_1x: bool,
}

/// Every structured config finding across both layers, in order: the primary's blocking 1.x
/// settings, its warnings, then the same for `.autobuild/local.toml`. Never fails; an unreadable
/// or unparsable layer contributes only what the raw scan can still see.
pub fn config_diagnostics(src: &ConfigSources) -> Vec<ConfigDiagnostic> {
    let mut out: Vec<ConfigDiagnostic> = Vec::new();
    let layers = [
        (src.base.as_deref(), src.primary_label),
        (src.local.as_deref(), LOCAL_CONFIG_LABEL),
    ];
    for (bytes, file) in layers {
        let Some(bytes) = bytes else { continue };
        let errors = legacy_1x_errors_from_bytes(bytes, file)
            .into_iter()
            .map(|w| (w, DiagnosticSeverity::Error));
        let warnings = layer_warnings(
            bytes,
            file,
            file == LOCAL_CONFIG_LABEL && versioned_primary(src.base.as_deref()).is_some(),
        )
        .into_iter()
        .map(|w| (w, DiagnosticSeverity::Warn));
        for (w, severity) in errors.chain(warnings) {
            if out.iter().any(|d| d.message == w.message) {
                continue;
            }
            out.push(ConfigDiagnostic {
                file: w.file,
                key: w.key,
                severity,
                message: w.message,
                legacy_1x: w.legacy_1x,
            });
        }
    }
    out
}

/// Warnings for both config layers: the primary first (attributed to
/// [`ConfigSources::primary_label`]), then `.autobuild/local.toml` (attributed to that file),
/// deduplicated. A missing layer contributes nothing.
pub fn config_warnings_from_sources(src: &ConfigSources) -> Vec<String> {
    let mut warnings = src
        .base
        .as_deref()
        .map(|bytes| messages(structured_warnings_from_bytes(bytes, src.primary_label)))
        .unwrap_or_default();
    if let Some(local) = &src.local {
        for warning in messages(layer_warnings(
            local,
            LOCAL_CONFIG_LABEL,
            versioned_primary(src.base.as_deref()).is_some(),
        )) {
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
        }
    }
    warnings
}

/// Resolves the layout of `repo_root` (the main checkout; docs/design/setup.md §1) and returns
/// any unknown-key, inert-key or 1.x migration warnings from its primary and
/// `.autobuild/local.toml` (see [`config_warnings_from_sources`]). A conflict or unreadable file
/// yields no warnings: loading the config reports those.
pub fn config_warnings(repo_root: &Path) -> Vec<String> {
    resolve_layout(repo_root)
        .layout()
        .map(|layout| layout.warnings())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------
// Local overrides: `.autobuild/local.toml` (docs/design/runtime.md §6 "Local Overrides").
// ---------------------------------------------------------------------------------------------

/// File name of the untracked per-checkout override layer inside [`STATE_DIR`].
pub const LOCAL_CONFIG_FILE: &str = "local.toml";
/// How every diagnostic derived from the local layer names it.
pub const LOCAL_CONFIG_LABEL: &str = ".autobuild/local.toml";

/// `<repo_root>/.autobuild/local.toml`. `repo_root` is the main checkout (ADR 012), so worktree
/// commands read the main checkout's file, like `board.db`.
pub fn local_config_path(repo_root: &Path) -> PathBuf {
    state_dir(repo_root).join(LOCAL_CONFIG_FILE)
}

/// Raw bytes of both config layers; `None` means the file is missing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigSources {
    /// The selected primary (`autobuild.toml` or `.autobuild/autobuild.toml`).
    pub base: Option<Vec<u8>>,
    pub local: Option<Vec<u8>>,
    /// How diagnostics name the primary ([`CONFIG_FILE`] or [`PERSONAL_CONFIG_LABEL`]).
    pub primary_label: &'static str,
}

impl Default for ConfigSources {
    fn default() -> Self {
        Self {
            base: None,
            local: None,
            primary_label: CONFIG_FILE,
        }
    }
}

impl ConfigSources {
    /// Resolves the layout of `repo_root` and reads its primary and local layer
    /// ([`Layout::read_sources`]). A missing file is `None`; a dual-primary conflict or any other
    /// I/O error is an error naming the path(s).
    pub fn read(repo_root: &Path) -> Result<Self> {
        resolve_layout(repo_root).layout()?.read_sources()
    }
}

/// [`layout::read_present`], with the error naming `path`.
fn read_optional(path: &Path) -> Result<Option<Vec<u8>>> {
    layout::read_present(path).with_context(|| format!("failed to read {}", path.display()))
}

/// One segment of a classified TOML key path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Seg {
    Key(&'static str),
    /// Matches exactly one map-key segment (role names, ticket state names).
    AnyKey,
}

impl Seg {
    fn matches(self, segment: &str) -> bool {
        match self {
            Seg::Key(key) => key == segment,
            Seg::AnyKey => true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyLayer {
    /// Set in `autobuild.toml`, overridable in `.autobuild/local.toml`.
    Local,
    /// The primary config only (`autobuild.toml` or `.autobuild/autobuild.toml`); rejected in
    /// `.autobuild/local.toml`.
    Committed,
    /// Accepted-and-ignored deprecated key. In `.autobuild/local.toml` it warns and is dropped
    /// before the merge.
    Inert,
}

#[derive(Clone, Copy, Debug)]
struct KeyRule {
    path: &'static [Seg],
    layer: KeyLayer,
}

macro_rules! key_seg {
    (*) => {
        Seg::AnyKey
    };
    ($key:literal) => {
        Seg::Key($key)
    };
}

macro_rules! key_rule {
    ($layer:ident, $($seg:tt),+) => {
        KeyRule {
            path: &[$(key_seg!($seg)),+],
            layer: KeyLayer::$layer,
        }
    };
}

/// Every recognized setting, classified per leaf (docs/design/runtime.md §6 "Local Overrides").
///
/// - Adding a field to `Config` fails `key_policy_covers_exact_schema` until it is listed here.
/// - New fields should default to `Committed`. Mark one `Local` only together with the
///   runtime.md §6 allowed list.
/// - If a release removes a `Local` key, reclassify it `Inert` (like `ui.web`) so existing local
///   files keep loading.
const CONFIG_KEY_RULES: &[KeyRule] = &[
    key_rule!(Committed, "intake_responder"),
    key_rule!(Committed, "base_branch"),
    key_rule!(Local, "director", "mode"),
    key_rule!(Local, "director", "runner"),
    key_rule!(Local, "director", "model"),
    key_rule!(Local, "director", "args"),
    key_rule!(Local, "director", "fallback_after_seconds"),
    key_rule!(Local, "director", "fallback_cooldown_seconds"),
    key_rule!(Local, "director", "health_check_interval_seconds"),
    key_rule!(Local, "director", "fallback", "runner"),
    key_rule!(Local, "director", "fallback", "model"),
    key_rule!(Local, "director", "fallback", "args"),
    key_rule!(Local, "runtime", "max_concurrent_turns"),
    key_rule!(Local, "runtime", "default_turns_budget"),
    key_rule!(Local, "runtime", "review_turns_interval"),
    key_rule!(Local, "runtime", "turn_timeout_seconds"),
    key_rule!(Local, "runtime", "poll_interval_ms"),
    key_rule!(Local, "runtime", "lease_ttl_seconds"),
    key_rule!(Local, "runtime", "resume_interrupted"),
    key_rule!(Local, "runtime", "max_resume_chain"),
    key_rule!(Local, "ui", "tui"),
    key_rule!(Inert, "ui", "enabled"),
    key_rule!(Inert, "ui", "web"),
    key_rule!(Inert, "ui", "host"),
    key_rule!(Inert, "ui", "port"),
    key_rule!(Committed, "tickets", "source"),
    key_rule!(Committed, "tickets", "namespace"),
    key_rule!(Committed, "tickets", "project_lead"),
    key_rule!(Committed, "tickets", "command"),
    key_rule!(Committed, "tickets", "scope_label"),
    key_rule!(Committed, "tickets", "create_labels"),
    key_rule!(Committed, "tickets", "ready_labels"),
    key_rule!(Local, "tickets", "create_assignee"),
    key_rule!(Local, "tickets", "ready_assignee"),
    key_rule!(Local, "tickets", "intake_wake"),
    key_rule!(Local, "tickets", "poll_interval_seconds"),
    key_rule!(Committed, "tickets", "github", "repo"),
    key_rule!(Committed, "tickets", "github", "state_labels", *),
    key_rule!(Committed, "tickets", "linear", "team_key"),
    key_rule!(Committed, "tickets", "linear", "state_map", *),
    key_rule!(Committed, "forge", "provider"),
    key_rule!(Committed, "forge", "command"),
    key_rule!(Committed, "forge", "merge_policy"),
    key_rule!(Local, "forge", "poll_interval_seconds"),
    key_rule!(Committed, "forge", "github", "repo"),
    key_rule!(Committed, "forge", "github", "merge_method"),
    key_rule!(Committed, "forge", "github", "auto_merge"),
    key_rule!(Committed, "forge", "github", "delete_branch_on_merge"),
    key_rule!(Committed, "forge", "github", "ignore_bot_comments"),
    key_rule!(Committed, "commands", "setup"),
    key_rule!(Committed, "verify", "command"),
    key_rule!(Committed, "verify", "commands"),
    key_rule!(Local, "roles", *, "runner"),
    key_rule!(Local, "roles", *, "model"),
    key_rule!(Local, "roles", *, "args"),
    key_rule!(Local, "roles", *, "kind"),
    key_rule!(Local, "roles", *, "description"),
    key_rule!(Local, "roles", *, "skill"),
    key_rule!(Local, "roles", *, "prompt"),
    key_rule!(Local, "roles", *, "write_access"),
    key_rule!(Local, "roles", *, "allow"),
    key_rule!(Local, "roles", *, "max_turns_per_hour"),
    key_rule!(Local, "roles", *, "enabled"),
    key_rule!(Local, "channels", *, "description"),
    key_rule!(Local, "channels", *, "responder"),
    key_rule!(Local, "channels", *, "enabled"),
    key_rule!(Local, "schedules", *, "cron"),
    key_rule!(Local, "schedules", *, "channel"),
    key_rule!(Local, "schedules", *, "message"),
    key_rule!(Local, "schedules", *, "timezone"),
    key_rule!(Local, "schedules", *, "missed"),
    key_rule!(Local, "schedules", *, "enabled"),
    key_rule!(Local, "hooks", *, "command"),
    key_rule!(Local, "hooks", *, "events"),
    key_rule!(Local, "hooks", *, "timeout_seconds"),
    key_rule!(Local, "hooks", *, "enabled"),
    key_rule!(Local, "updates", "check"),
    key_rule!(Local, "updates", "check_interval_seconds"),
];

/// 1.x migration hints for rejected local keys, matched by segment prefix (descendants inherit
/// them): `(path, prefix, hint)` renders as ` (<prefix>; <hint>)`.
const LOCAL_1X_HINTS: &[(&[Seg], &str, &str)] = &[
    (
        &[Seg::Key("capacity")],
        "1.x",
        "use `[runtime].max_concurrent_turns`",
    ),
    (
        &[Seg::Key("ticketScanIntervalSeconds")],
        "1.x",
        "use `[tickets].poll_interval_seconds`",
    ),
    (
        &[Seg::Key("accounts")],
        "1.x `[accounts]`",
        "unused in 2.0, remove it",
    ),
    (
        &[Seg::Key("operator")],
        "1.x `[operator]`",
        "unused in 2.0, remove it",
    ),
    (
        &[Seg::Key("upgrade")],
        "1.x `[upgrade]`",
        "unused in 2.0, remove it",
    ),
    (
        &[Seg::Key("roles"), Seg::AnyKey, Seg::Key("runtime")],
        "1.x",
        ROLE_RUNTIME_1X_HINT,
    ),
    (
        &[Seg::Key("roles"), Seg::AnyKey, Seg::Key("alternates")],
        "1.x",
        ROLE_ALTERNATES_1X_HINT,
    ),
    (
        &[Seg::Key("roles"), Seg::AnyKey, Seg::Key("account")],
        "1.x",
        ROLE_ACCOUNT_1X_HINT,
    ),
    (
        &[
            Seg::Key("roles"),
            Seg::AnyKey,
            Seg::Key("sessionBudgetSeconds"),
        ],
        "1.x",
        ROLE_SESSION_BUDGET_1X_HINT,
    ),
    (
        &[Seg::Key("profiles")],
        "1.x `[profiles]`",
        "unused in 2.0; use `ab spawn --runner/--model` or `ab runner override --build`",
    ),
    (
        &[Seg::Key("plugins")],
        "1.x `plugins`",
        "unused in 2.0, remove it",
    ),
    (
        &[Seg::Key("orchestrator")],
        "1.x `[orchestrator]`",
        "unused in 2.0 (the Director role replaces it), remove it",
    ),
    (
        &[Seg::Key("hooks"), Seg::AnyKey, Seg::Key("url")],
        URL_HOOKS_UNSUPPORTED,
        URL_HOOKS_HINT,
    ),
    (
        &[Seg::Key("hooks"), Seg::AnyKey, Seg::Key("secret_env")],
        URL_HOOKS_UNSUPPORTED,
        URL_HOOKS_HINT,
    ),
    (
        &[Seg::Key("hooks"), Seg::AnyKey, Seg::Key("timeoutSeconds")],
        "1.x",
        "use `timeout_seconds`",
    ),
    (
        &[Seg::Key("hooks"), Seg::AnyKey, Seg::Key("secretEnv")],
        "1.x",
        "url hooks are not supported yet; wrap delivery in a `command` (e.g. `curl …`) or remove the hook",
    ),
];

fn rule_matches(rule: &[Seg], path: &[String]) -> bool {
    rule.len() == path.len() && rule.iter().zip(path).all(|(seg, key)| seg.matches(key))
}

/// `path` is a strict segment-prefix of `rule` (an interior table leading to classified leaves).
fn rule_has_strict_prefix(rule: &[Seg], path: &[String]) -> bool {
    path.len() < rule.len() && rule.iter().zip(path).all(|(seg, key)| seg.matches(key))
}

/// Renders a key path, TOML-quoting any segment that is not a bare key (so a quoted
/// `"tickets.ready_assignee"` key is visibly one segment).
fn render_key_path(path: &[String]) -> String {
    path.iter()
        .map(|seg| {
            let bare = !seg.is_empty()
                && seg
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
            if bare {
                seg.clone()
            } else {
                toml::Value::String(seg.clone()).to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(".")
}

fn render_rule_path(path: &[Seg]) -> String {
    path.iter()
        .map(|seg| match seg {
            Seg::Key(key) => (*key).to_string(),
            Seg::AnyKey => "<name>".to_string(),
        })
        .collect::<Vec<_>>()
        .join(".")
}

/// `allowed in .autobuild/local.toml: …`, generated from the `Local` rules so it cannot drift.
fn allowed_local_keys_line(rules: &[KeyRule]) -> String {
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    for rule in rules.iter().filter(|r| r.layer == KeyLayer::Local) {
        let (leaf, parent) = rule.path.split_last().expect("rules are non-empty");
        let parent = render_rule_path(parent);
        let leaf = render_rule_path(std::slice::from_ref(leaf));
        match groups.iter_mut().find(|(p, _)| *p == parent) {
            Some((_, leaves)) => leaves.push(leaf),
            None => groups.push((parent, vec![leaf])),
        }
    }
    let rendered: Vec<String> = groups
        .into_iter()
        .map(|(parent, leaves)| {
            let leaves = if leaves.len() == 1 {
                leaves[0].clone()
            } else {
                format!("{{{}}}", leaves.join(","))
            };
            if parent.is_empty() {
                leaves
            } else {
                format!("{parent}.{leaves}")
            }
        })
        .collect();
    format!(
        "allowed in {LOCAL_CONFIG_LABEL}: {} (see docs/design/runtime.md §6)",
        rendered.join(", ")
    )
}

fn local_1x_hint(path: &[String]) -> String {
    LOCAL_1X_HINTS
        .iter()
        .find(|(prefix, _, _)| {
            path.len() >= prefix.len() && prefix.iter().zip(path).all(|(seg, key)| seg.matches(key))
        })
        .map(|(_, lead, hint)| format!(" ({lead}; {hint})"))
        .unwrap_or_default()
}

/// Validates a parsed `.autobuild/local.toml` against `rules` (default-deny) and returns the
/// overlay to merge: only `Local` leaves and the interior tables leading to them. `Inert` keys
/// are dropped; anything else is a violation, and all violations are
/// reported together, sorted by path.
fn check_local_table(
    local: &toml::Table,
    rules: &[KeyRule],
    primary_label: &str,
) -> Result<toml::Table> {
    let mut violations: Vec<(String, String)> = Vec::new();
    let overlay = walk_local_table(
        local,
        rules,
        primary_label,
        &mut Vec::new(),
        &mut violations,
    );
    if violations.is_empty() {
        return Ok(overlay);
    }
    violations.sort();
    violations.dedup();
    let mut lines: Vec<String> = violations.into_iter().map(|(_, msg)| msg).collect();
    lines.push(allowed_local_keys_line(rules));
    bail!("{}", lines.join("\n"))
}

fn walk_local_table(
    table: &toml::Table,
    rules: &[KeyRule],
    primary_label: &str,
    path: &mut Vec<String>,
    violations: &mut Vec<(String, String)>,
) -> toml::Table {
    let mut overlay = toml::Table::new();
    for (key, value) in sorted_table_entries(table) {
        path.push(key.to_string());
        if let Some(rule) = rules.iter().find(|r| rule_matches(r.path, path)) {
            match rule.layer {
                KeyLayer::Local => {
                    overlay.insert(key.to_string(), value.clone());
                }
                KeyLayer::Committed => {
                    let rendered = render_key_path(path);
                    violations.push((
                        rendered.clone(),
                        format!(
                            "{LOCAL_CONFIG_LABEL}: `{rendered}` can only be set in {primary_label} (the primary config)"
                        ),
                    ));
                }
                KeyLayer::Inert => {}
            }
        } else if rules.iter().any(|r| rule_has_strict_prefix(r.path, path)) {
            match value {
                toml::Value::Table(sub) => {
                    let sub_overlay = walk_local_table(sub, rules, primary_label, path, violations);
                    if !sub_overlay.is_empty()
                        || (path.len() == 2
                            && ["channels", "schedules"].contains(&path[0].as_str())
                            && sub.is_empty())
                    {
                        overlay.insert(key.to_string(), toml::Value::Table(sub_overlay));
                    }
                }
                _ => {
                    let rendered = render_key_path(path);
                    violations.push((
                        rendered.clone(),
                        format!("{LOCAL_CONFIG_LABEL}: `{rendered}` must be a table"),
                    ));
                }
            }
        } else {
            push_unrecognized_local(value, path, violations);
        }
        path.pop();
    }
    overlay
}

/// Reports an unrecognized local key; a non-empty unrecognized table reports each leaf.
fn push_unrecognized_local(
    value: &toml::Value,
    path: &mut Vec<String>,
    violations: &mut Vec<(String, String)>,
) {
    if let Some(table) = value.as_table().filter(|t| !t.is_empty()) {
        for (key, sub) in sorted_table_entries(table) {
            path.push(key.to_string());
            push_unrecognized_local(sub, path, violations);
            path.pop();
        }
        return;
    }
    let rendered = render_key_path(path);
    let hint = local_1x_hint(path);
    violations.push((
        rendered.clone(),
        format!(
            "{LOCAL_CONFIG_LABEL}: `{rendered}` is not a setting {LOCAL_CONFIG_LABEL} accepts{hint}"
        ),
    ));
}

/// The classified leaves present in an overlay, with their values.
fn collect_overlay_leaves(
    table: &toml::Table,
    rules: &[KeyRule],
    path: &mut Vec<String>,
    out: &mut Vec<(Vec<String>, toml::Value)>,
) {
    for (key, value) in sorted_table_entries(table) {
        path.push(key.to_string());
        if rules.iter().any(|r| rule_matches(r.path, path)) {
            out.push((path.clone(), value.clone()));
        } else if let Some(sub) = value.as_table() {
            collect_overlay_leaves(sub, rules, path, out);
        }
        path.pop();
    }
}

fn nest_value(path: &[String], value: toml::Value) -> toml::Table {
    let (leaf, parents) = path.split_last().expect("leaf paths are non-empty");
    let mut table = toml::Table::new();
    table.insert(leaf.clone(), value);
    for parent in parents.iter().rev() {
        let mut outer = toml::Table::new();
        outer.insert(parent.clone(), toml::Value::Table(table));
        table = outer;
    }
    table
}

fn toml_error_text(err: impl std::fmt::Display) -> String {
    err.to_string().trim().to_string()
}

/// Type-checks the overlay alone (no semantic validation, so a partial `[director.fallback]`
/// can still inherit the base's `runner`), naming the full path of the first bad leaf.
fn type_check_local_overlay(overlay: &toml::Table) -> Result<()> {
    let Err(err) = toml::Value::Table(overlay.clone()).try_into::<Config>() else {
        return Ok(());
    };
    let mut leaves = Vec::new();
    collect_overlay_leaves(overlay, CONFIG_KEY_RULES, &mut Vec::new(), &mut leaves);
    for (path, value) in leaves {
        if let Err(leaf_err) = toml::Value::Table(nest_value(&path, value)).try_into::<Config>() {
            let key = render_key_path(&path);
            let text = toml_error_text(leaf_err);
            // The deserializer may already append the path; it is named up front instead.
            let text = text
                .strip_suffix(&format!("in `{key}`"))
                .map_or(text.as_str(), str::trim_end);
            bail!("{LOCAL_CONFIG_LABEL}: invalid value for `{key}`: {text}");
        }
    }
    bail!(
        "{LOCAL_CONFIG_LABEL}: invalid value: {}",
        toml_error_text(err)
    )
}

/// Validates `.autobuild/local.toml` bytes on their own (parse, allowlist, types), independently
/// of the primary, reporting every disallowed key at once. Primary-only keys are told to move to
/// `primary_label`. Used by `ab doctor`.
pub(crate) fn check_local_layer(
    bytes: &[u8],
    primary_label: &str,
    base: Option<&[u8]>,
) -> Result<()> {
    if let Some(primary) = versioned_primary(base) {
        let mut layer = roster::parse(bytes, LOCAL_CONFIG_LABEL)?;
        if let Some(marker) = migration::marker(&primary)? {
            migration::overlay(&mut layer, &marker.project_lead, primary_label)?;
        }
        return roster::local_roles(layer, &primary, primary_label).map(drop);
    }
    local_overlay(bytes, primary_label).map(drop)
}

/// Parses `.autobuild/local.toml` bytes into the overlay to merge (parse → allowlist → types).
fn local_overlay(bytes: &[u8], primary_label: &str) -> Result<toml::Table> {
    let raw = std::str::from_utf8(bytes)
        .map_err(|err| anyhow!("failed to parse {LOCAL_CONFIG_LABEL}: invalid UTF-8 ({err})"))?;
    let table: toml::Table = toml::from_str(raw).map_err(|err| {
        anyhow!(
            "failed to parse {LOCAL_CONFIG_LABEL}: {}",
            toml_error_text(err)
        )
    })?;
    if table.contains_key("director_migration") {
        bail!("director_migration is primary only")
    }
    let overlay = check_local_table(&table, CONFIG_KEY_RULES, primary_label)?;
    type_check_local_overlay(&overlay)?;
    Ok(overlay)
}

/// Recursive table merge: a table over a table recurses; anything else (scalars, arrays, type
/// changes) replaces the whole value.
fn merge_tables(base: &mut toml::Table, overlay: toml::Table) {
    for (key, value) in overlay {
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(base_sub)), toml::Value::Table(overlay_sub)) => {
                merge_tables(base_sub, overlay_sub);
            }
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CommandsConfig {
    pub setup: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VerifyConfig {
    pub command: Option<String>,
    pub commands: Vec<String>,
}

impl VerifyConfig {
    pub fn resolved_commands(&self) -> Vec<String> {
        if !self.commands.is_empty() {
            return self.commands.clone();
        }
        if let Some(cmd) = &self.command {
            let trimmed = cmd.trim();
            if !trimmed.is_empty() {
                return vec![trimmed.to_string()];
            }
        }
        Vec::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RoleKind {
    Reactive,
    Specialist,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RoleConfig {
    pub kind: Option<RoleKind>,
    pub description: Option<String>,
    pub skill: Option<String>,
    pub prompt: Option<String>,
    pub write_access: Option<bool>,
    pub allow: Option<Vec<String>>,
    pub max_turns_per_hour: Option<u16>,
    pub enabled: Option<bool>,
    pub runner: Option<String>,
    pub model: Option<String>,
    pub args: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRoleRunner {
    pub runner: String,
    pub model: Option<String>,
    pub args: Vec<String>,
}

/// `[tickets.github].repo` / `[forge.github].repo` must be a GitHub `owner/name` (optional
/// `.git`), checked before any adapter is spawned. Errors name the key and the classified
/// problem but never echo the value: a misplaced secret must not reach logs or the Board.
/// Format rules for `[tickets].scope_label` (tickets.md §1), checked for every source.
/// Adapter-specific reserved names (e.g. GitHub's `autobuild:` prefix) stay in the adapter.
fn validate_scope_label_format(scope: &str, file: &str) -> Result<()> {
    let problem = if scope.is_empty() {
        Some("must be non-empty")
    } else if scope != scope.trim() {
        Some("must be trimmed")
    } else if scope.chars().count() > 50 {
        Some("must be at most 50 characters")
    } else if scope.contains(',') {
        Some("must not contain `,`")
    } else if scope.chars().any(char::is_control) {
        Some("must not contain control characters")
    } else {
        None
    };
    if let Some(problem) = problem {
        bail!(
            "{file}: tickets.scope_label {problem} (got `{}`)",
            scope.escape_debug()
        );
    }
    Ok(())
}

/// Advisory warnings for `[tickets].scope_label`, read from the raw `[tickets]` table against
/// the **effective** scope (an omitted key on `source = "github"` is [`DEFAULT_GITHUB_SCOPE_LABEL`]).
fn scope_label_warnings(section: &toml::map::Map<String, toml::Value>) -> Vec<String> {
    let source = section
        .get("source")
        .and_then(|v| v.as_str())
        .unwrap_or("local");
    let (scope, implicit) = match section.get("scope_label") {
        // A non-string value is a type error reported elsewhere, not an omitted key.
        Some(value) => match value.as_str() {
            Some(scope) if !scope.is_empty() => (scope, false),
            _ => return Vec::new(),
        },
        None if source == "github" => (DEFAULT_GITHUB_SCOPE_LABEL, true),
        None => return Vec::new(),
    };
    if source == "local" {
        return vec![
            "tickets.scope_label is ignored with tickets.source = \"local\" (every local ticket is already Autobuild's)"
                .to_string(),
        ];
    }
    let listed = section
        .get("ready_labels")
        .and_then(|v| v.as_array())
        .is_some_and(|labels| {
            labels
                .iter()
                .filter_map(|l| l.as_str())
                .any(|l| l.to_lowercase() == scope.to_lowercase())
        });
    if listed {
        let default_note = if implicit {
            " (the default for tickets.source = \"github\")"
        } else {
            ""
        };
        return vec![format!(
            "tickets.scope_label `{scope}`{default_note} is also listed in tickets.ready_labels; every in-scope ticket carries it, so that entry is always satisfied"
        )];
    }
    Vec::new()
}

fn validate_github_repo(file: &str, key: &str, repo: &str) -> Result<()> {
    if repo.is_empty() || repo != repo.trim() {
        bail!("{file}: {key} must be a non-empty, trimmed `owner/name`");
    }
    if let Err(problem) = ab_ticket_protocol::repo_slug::split_repo_slug(repo) {
        bail!("{file}: {key} is not a valid `owner/name` ({problem})");
    }
    Ok(())
}

/// Where `ab init` installs the 1.x migration guide (the `ab-guide` skill).
const MIGRATE_1X_GUIDE: &str = ".agents/skills/ab-guide/references/migrate-1x.md";

/// Self-contained guidance for 1.x's scalar `forge = "<v>"` (2.0's `[forge]` is a table).
fn scalar_forge_hint(v: &str) -> String {
    let lead = format!("1.x scalar `forge = \"{v}\"` is not supported in 2.0");
    match v {
        "github" => format!(
            "{lead}; use a `[forge]` table:\n\n[forge]\nprovider = \"github\"\nmerge_policy = \"director\"   # or \"human\"\n"
        ),
        "local-git" => format!(
            "{lead}; omit `forge` (the default local forge lands builds with `ab merge approve`)"
        ),
        _ => format!(
            "{lead}; use a `[forge]` table, e.g.\n\n[forge]\nprovider = \"github\"\n\nor omit `forge` for the default local forge"
        ),
    }
}

/// `url` / `secret_env` under `[hooks.<name>]` are hard errors: a notification hook must never go
/// missing silently.
fn reject_unsupported_hook_keys(root: &toml::Table, file: &str) -> Result<()> {
    let Some(hooks) = root.get("hooks").and_then(toml::Value::as_table) else {
        return Ok(());
    };
    for (name, hook) in sorted_table_entries(hooks) {
        let Some(hook) = hook.as_table() else {
            continue;
        };
        for key in ["url", "secret_env"] {
            if hook.contains_key(key) {
                bail!("{file}: `hooks.{name}.{key}`: {URL_HOOKS_UNSUPPORTED}; {URL_HOOKS_HINT}");
            }
        }
    }
    Ok(())
}

fn validate_role_name(name: &str, file: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 48
        || !name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        || [
            "user", "system", "external", "schedule", "all", "here", "channel",
        ]
        .contains(&name)
        || crate::skills::NON_ROLE_SKILLS.contains(&name)
        || is_reserved_chat_agent_name(name)
    {
        bail!("{file}: invalid or reserved role name {name}");
    }
    Ok(())
}

fn validate_role_limits(
    max_turns: Option<u16>,
    allow: Option<&[String]>,
    file: &str,
) -> Result<()> {
    if max_turns.is_some_and(|n| n > 1000) {
        bail!("{file}: max_turns_per_hour must be in 0..=1000");
    }
    for token in allow.into_iter().flatten() {
        if ![
            "briefing", "builds", "merge", "spawn", "runners", "restart", "timezone", "*",
        ]
        .contains(&token.as_str())
        {
            bail!("{file}: unknown capability {token}");
        }
    }
    Ok(())
}

fn validate_director_options(director: &DirectorConfig, path: &str) -> Result<()> {
    if director.fallback_after_seconds == 0
        || director.fallback_after_seconds > MAX_TURN_TIMEOUT_SECONDS
    {
        bail!("{path}.fallback_after_seconds must be in 1..={MAX_TURN_TIMEOUT_SECONDS}");
    }
    if director.fallback_cooldown_seconds == 0
        || director.fallback_cooldown_seconds > MAX_LEASE_TTL_SECONDS as u64
    {
        bail!("{path}.fallback_cooldown_seconds must be in 1..={MAX_LEASE_TTL_SECONDS}");
    }
    if director.health_check_interval_seconds > MAX_LEASE_TTL_SECONDS as u64 {
        bail!(
            "{path}.health_check_interval_seconds must be in 0..={MAX_LEASE_TTL_SECONDS} (0 disables)"
        );
    }
    if let Some(fb) = &director.fallback {
        validate_runner_spec(&fb.runner)
            .with_context(|| format!("{path}.fallback.runner is invalid"))?;
    }
    Ok(())
}

fn validate_routes(
    schedules: &BTreeMap<String, ScheduleConfig>,
    channels: &BTreeMap<String, ChannelConfig>,
    file: &str,
    validate_responder: impl Fn(&str, &ChannelConfig) -> Result<()>,
) -> Result<()> {
    if schedules.len() > 64 {
        bail!("{file}: at most 64 schedules are allowed");
    }
    for (name, schedule) in schedules {
        if name.is_empty()
            || name.len() > 64
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
        {
            bail!("{file}: invalid schedule name {name}");
        }
        if schedule.enabled
            && (schedule.cron.is_none() || schedule.channel.is_none() || schedule.message.is_none())
        {
            bail!("{file}: schedules.{name} requires cron, channel and message");
        }
        if let Some(cron) = &schedule.cron {
            crate::schedule::CronSchedule::parse(cron)
                .map_err(|e| anyhow!("{file}: schedules.{name}.cron: {e}"))?;
        }
        if let Some(zone) = &schedule.timezone {
            crate::timezone::parse_zone(zone)
                .map_err(|e| anyhow!("{file}: schedules.{name}.timezone: {e}"))?;
        }
        if let Some(message) = &schedule.message
            && message.trim().is_empty()
        {
            bail!("{file}: schedules.{name}.message must not be blank");
        }
        if let Some(channel) = &schedule.channel
            && (channel.starts_with("build-")
                || (!crate::board::REPO_CHANNELS.contains(&channel.as_str())
                    && !channels.contains_key(channel)))
        {
            bail!("{file}: schedules.{name} has unknown target channel {channel}");
        }
    }
    if channels.len() > 64 {
        bail!("{file}: at most 64 channels are allowed");
    }
    for (name, channel) in channels {
        if name.is_empty()
            || name.len() > 64
            || !name
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            || !name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
            || ["general", "intake", "merges", "escalations"].contains(&name.as_str())
            || name.starts_with("build-")
            || name.starts_with("dm-")
        {
            bail!("{file}: invalid or reserved channel name `{name}`");
        }
        validate_responder(name, channel)?;
    }
    Ok(())
}

impl Config {
    pub fn setup_runner(&self) -> Option<&str> {
        let Some(roles) = &self.roster else {
            return Some(&self.director.runner);
        };
        if let Some(name) = self
            .intake_responder
            .as_ref()
            .or(self.tickets.project_lead.as_ref())
        {
            return roles.get(name).map(|r| r.launch.runner.as_str());
        }
        let mut leads = roles
            .iter()
            .filter(|(_, r)| r.project_lead.is_some() && r.has_bare_instance());
        let (_, role) = leads.next()?;
        leads
            .next()
            .is_none()
            .then_some(role.launch.runner.as_str())
    }

    pub fn lead_modes(&self) -> String {
        let Some(roles) = &self.roster else {
            return format!(
                "director_mode={:?}, health_check_interval_seconds={}",
                self.director.mode, self.director.health_check_interval_seconds
            );
        };
        let modes = roles
            .iter()
            .filter_map(|(name, r)| {
                let lead = r.project_lead.as_ref()?;
                Some(format!(
                    "{name}={:?} (health_check_interval_seconds={})",
                    lead.mode, lead.health_check_interval_seconds
                ))
            })
            .collect::<Vec<_>>();
        format!("project_leads=[{}]", modes.join(", "))
    }

    /// Parses and validates one primary's bytes; validation errors name [`CONFIG_FILE`].
    #[cfg(test)]
    pub(crate) fn from_toml_bytes(bytes: &[u8], path: &Path) -> Result<Self> {
        Self::from_toml_bytes_as(bytes, path, CONFIG_FILE)
    }

    /// [`Config::from_toml_bytes`], naming read and parse errors by `path` and validation errors
    /// by `label` (the primary's repo-relative label).
    pub(crate) fn from_toml_bytes_as(bytes: &[u8], path: &Path, label: &str) -> Result<Self> {
        let raw = std::str::from_utf8(bytes)
            .with_context(|| format!("failed to read {} as UTF-8", path.display()))?;
        let table = raw.parse::<toml::Table>().ok();
        if table
            .as_ref()
            .is_some_and(|t| t.contains_key("role_version") || t.contains_key("director_migration"))
        {
            bail!("{label}: role_version requires the versioned configuration loader");
        }
        let mut cfg: Self = match toml::from_str(raw) {
            Ok(cfg) => cfg,
            Err(err) => {
                // 1.x had a scalar `forge = "github" | "local-git"`; 2.0's `[forge]` is a table, so
                // serde's "invalid type" error would otherwise be opaque.
                if let Some(t) = &table
                    && let Some(toml::Value::String(v)) = t.get("forge")
                {
                    bail!("{}: {}", path.display(), scalar_forge_hint(v));
                }
                return Err(err).with_context(|| format!("failed to parse {}", path.display()));
            }
        };
        if let Some(t) = table {
            reject_unsupported_hook_keys(&t, &path.display().to_string())?;
        }
        cfg.resolve_source_defaults();
        cfg.validate_as(label)?;
        Ok(cfg)
    }

    /// Resolves per-source defaults that depend on whether a key was written (tickets.md §1):
    /// an omitted `[tickets].scope_label` on `source = "github"` becomes
    /// [`DEFAULT_GITHUB_SCOPE_LABEL`], and an explicit `scope_label = ""` opts out (`None`) on
    /// every source. Only exact `""` opts out; whitespace-only values stay and fail validation.
    ///
    /// Runs **once, on freshly deserialized TOML** (before validation): it is not idempotent,
    /// since an opted-out github config's `None` would flip back to the default. For the same
    /// reason a `toml::to_string(&Config)` round-trip drops a github opt-out; no production path
    /// serializes `Config`.
    fn resolve_source_defaults(&mut self) {
        match (
            self.tickets.source.as_str(),
            self.tickets.scope_label.as_deref(),
        ) {
            (_, Some("")) => self.tickets.scope_label = None,
            ("github", None) => {
                self.tickets.scope_label = Some(DEFAULT_GITHUB_SCOPE_LABEL.to_string());
            }
            _ => {}
        }
    }

    /// Loads the effective config of `repo_root` (the main checkout): the selected primary,
    /// `autobuild.toml` or `.autobuild/autobuild.toml` (or defaults), with `.autobuild/local.toml`
    /// layered on top (docs/design/setup.md §1, runtime.md §6 "Local Overrides"). Both primaries
    /// present is an error.
    pub fn load(repo_root: &Path) -> Result<Self> {
        resolve_layout(repo_root).layout()?.load()
    }

    /// Builds the effective config from both layers; `autobuild.toml` errors name it, and every
    /// error the local layer introduces names `.autobuild/local.toml`.
    #[cfg(test)]
    pub(crate) fn from_sources(src: &ConfigSources) -> Result<Self> {
        Self::legacy_sources(src, Path::new(CONFIG_FILE))
    }

    /// [`Config::from_sources`], naming primary read and parse errors by `base_path` and its
    /// validation errors by [`ConfigSources::primary_label`].
    pub(crate) fn from_sources_at(src: &ConfigSources, base_path: &Path) -> Result<Self> {
        if src
            .base
            .as_deref()
            .and_then(|s| std::str::from_utf8(s).ok())
            .and_then(|s| s.parse::<toml::Table>().ok())
            .is_some_and(|t| t.contains_key("role_version") || t.contains_key("director_migration"))
        {
            let root = base_path
                .ancestors()
                .nth(src.primary_label.split('/').count())
                .unwrap_or(Path::new("."));
            // An inherited checkout root may be an alias of the main checkout.
            // Keep role homes stable across such calls without following a role's
            // own home symlink (its requested path is pinned independently).
            let physical = root.canonicalize().ok();
            let snapshot = roster::resolve_sources(src, physical.as_deref().unwrap_or(root))?;
            let mut cfg = snapshot.policy;
            cfg.roles.clear();
            // Disabled responders remain addressable for recovery. The launch
            // roster and capability checks only see enabled declarations.
            if let Some(roles) = snapshot
                .primary
                .get("roles")
                .and_then(toml::Value::as_table)
            {
                for (name, declaration) in roles {
                    if declaration.get("enabled").and_then(toml::Value::as_bool) == Some(false)
                        && matches!(
                            declaration.get("kind").and_then(toml::Value::as_str),
                            Some("reactive" | "project-lead")
                        )
                    {
                        cfg.roles.insert(
                            name.clone(),
                            RoleConfig {
                                enabled: Some(false),
                                kind: Some(RoleKind::Reactive),
                                ..Default::default()
                            },
                        );
                    }
                }
            }
            for (name, r) in snapshot.roster.iter() {
                use roster::Kind::*;
                cfg.roles.insert(
                    name.into(),
                    RoleConfig {
                        kind: match r.kind {
                            Reactive | ProjectLead => Some(RoleKind::Reactive),
                            Specialist => Some(RoleKind::Specialist),
                            BuildLead => None,
                        },
                        description: r.description.clone(),
                        skill: r.skill.clone(),
                        prompt: r.prompt.clone(),
                        allow: Some(r.allow.clone()),
                        write_access: Some(r.write_access),
                        enabled: Some(true),
                        max_turns_per_hour: r.max_turns_per_hour,
                        runner: Some(r.launch.runner.clone()),
                        model: r.launch.model.clone(),
                        args: Some(r.launch.args.clone()),
                    },
                );
            }
            // Legacy display and timeout consumers still read this projection.
            if let Some(n) = &snapshot.roster.migrated
                && let Some(settings) = snapshot.roster.get(n).and_then(|r| r.project_lead.as_ref())
            {
                cfg.director = settings.clone();
            }
            cfg.roster = Some(snapshot.roster);
            return Ok(cfg);
        }
        Self::legacy_sources(src, base_path)
    }

    fn legacy_sources(src: &ConfigSources, base_path: &Path) -> Result<Self> {
        // 1. The base is validated alone, so its errors are attributed to the primary.
        let (base_cfg, mut merged) = match &src.base {
            Some(bytes) => {
                let cfg = Self::from_toml_bytes_as(bytes, base_path, src.primary_label)?;
                let raw = std::str::from_utf8(bytes)
                    .with_context(|| format!("failed to read {} as UTF-8", base_path.display()))?;
                let table: toml::Table = toml::from_str(raw)
                    .with_context(|| format!("failed to parse {}", base_path.display()))?;
                (cfg, table)
            }
            None => (Self::default(), toml::Table::new()),
        };
        // 2. No local layer: exactly the base-only behavior.
        let Some(local) = &src.local else {
            return Ok(base_cfg);
        };
        // 3-5. Parse, allowlist and type-check the local layer.
        let overlay = local_overlay(local, src.primary_label)?;
        if overlay.is_empty() {
            return Ok(base_cfg);
        }
        // 6-8. Merge, then deserialize and validate the result. The base passed alone and the
        // overlay holds only `Local` keys, so any new failure comes from the local layer.
        merge_tables(&mut merged, overlay);
        let mut cfg: Self = toml::Value::Table(merged).try_into().map_err(|err| {
            anyhow!(
                "{LOCAL_CONFIG_LABEL}: invalid value: {}",
                toml_error_text(err)
            )
        })?;
        cfg.resolve_source_defaults();
        cfg.validate_as(LOCAL_CONFIG_LABEL)?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        self.validate_as(CONFIG_FILE)
    }

    /// `[tickets.linear]` checks (tickets.md §2): `team_key` is required on `source = "linear"`
    /// and, when present, a short ASCII-alphanumeric key; `state_map` keys are canonical statuses
    /// with non-empty trimmed values (deep resolution against the team's workflow states happens in
    /// the adapter). On Linear, `ready_assignee` is matched against display names, so an email is
    /// refused here, before any adapter runs.
    fn validate_linear_tickets(&self, file: &str) -> Result<()> {
        let linear = &self.tickets.linear;
        let on_linear = self.tickets.source == "linear";
        match &linear.team_key {
            None if on_linear => bail!(
                "{file}: tickets.linear.team_key is required when tickets.source = \"linear\" (1.x `tickets.teamKey` moved to `[tickets.linear].team_key`)"
            ),
            Some(key)
                if key.is_empty()
                    || key.len() > 10
                    || !key.chars().all(|c| c.is_ascii_alphanumeric()) =>
            {
                bail!(
                    "{file}: tickets.linear.team_key must be 1-10 ASCII letters or digits, the Linear team key such as `ENG` (got `{}`)",
                    key.escape_debug()
                );
            }
            _ => {}
        }
        for (status, state) in &linear.state_map {
            if !crate::board::TICKET_STATUSES.contains(&status.as_str()) {
                bail!(
                    "{file}: tickets.linear.state_map key `{}` is not a ticket status (expected one of: {})",
                    status.escape_debug(),
                    crate::board::TICKET_STATUSES.join(", ")
                );
            }
            if state.is_empty() || state != state.trim() {
                bail!(
                    "{file}: tickets.linear.state_map.{status} must be non-empty and trimmed (got `{state}`)"
                );
            }
        }
        if on_linear
            && let Some(assignee) = &self.tickets.ready_assignee
            && assignee.contains('@')
        {
            bail!(
                "{file}: tickets.ready_assignee = `{assignee}`: Linear matches `ready_assignee` against display names; use `me` or the user's Linear display name (1.x `readyAssignee` emails no longer apply)"
            );
        }
        Ok(())
    }

    /// [`Config::validate`] with errors attributed to `file` (the primary's label, or
    /// `.autobuild/local.toml` when validating the merged layered config).
    pub(crate) fn validate_as(&self, file: &str) -> Result<()> {
        if self.roles.values().filter(|r| r.kind.is_some()).count() > 64 {
            bail!("{file}: at most 64 custom roles are allowed");
        }
        for (name, role) in &self.roles {
            let builtin = KNOWN_ROLE_KEYS.contains(&name.as_str());
            if builtin
                && (role.kind.is_some()
                    || role.description.is_some()
                    || role.skill.is_some()
                    || role.prompt.is_some()
                    || role.write_access.is_some()
                    || role.allow.is_some()
                    || role.max_turns_per_hour.is_some()
                    || role.enabled.is_some())
            {
                bail!("{file}: custom role fields are forbidden on built-in role {name}");
            }
            if let Some(kind) = role.kind {
                validate_role_name(name, file)?;
                if kind == RoleKind::Reactive && role.write_access.is_some()
                    || kind == RoleKind::Specialist && role.max_turns_per_hour.is_some()
                {
                    bail!("{file}: invalid kind-specific fields for role {name}");
                }
                validate_role_limits(role.max_turns_per_hour, role.allow.as_deref(), file)?;
                if let Some(skill) = &role.skill {
                    crate::skills::validate_custom_skill(skill)?;
                }
            }
        }

        validate_routes(&self.schedules, &self.channels, file, |name, channel| {
            if channel.responder.as_deref().is_some_and(|r| {
                r != "director"
                    && !self
                        .custom_role(r.split(':').next().unwrap_or(r))
                        .is_some_and(|role| role.kind == Some(RoleKind::Reactive))
            }) {
                bail!(
                    "{file}: channels.{name}.responder must name director or a configured reactive role"
                );
            }
            Ok(())
        })?;
        self.validate_policy(file)
    }

    pub(crate) fn validate_profile_tracker(&self) -> Result<()> {
        // Profile composition validates routes against the resolved roster.
        self.validate_policy("profile")?;
        self.tickets.validate_identity(true)
    }

    fn validate_policy(&self, file: &str) -> Result<()> {
        self.tickets.validate_identity(false)?;
        if self.base_branch.trim().is_empty() {
            bail!("{file}: base_branch must not be empty");
        }
        if self.runtime.max_concurrent_turns == 0 {
            bail!("{file}: runtime.max_concurrent_turns must be >= 1");
        }
        if self.runtime.default_turns_budget <= 0 {
            bail!("{file}: runtime.default_turns_budget must be >= 1");
        }
        if self.runtime.review_turns_interval < 0 {
            bail!("{file}: runtime.review_turns_interval must be >= 0 (0 disables)");
        }
        if self.runtime.turn_timeout_seconds == 0 {
            bail!("{file}: runtime.turn_timeout_seconds must be >= 1");
        }
        if self.runtime.turn_timeout_seconds > MAX_TURN_TIMEOUT_SECONDS {
            bail!("{file}: runtime.turn_timeout_seconds must be <= {MAX_TURN_TIMEOUT_SECONDS}");
        }
        if self.runtime.lease_ttl_seconds <= 0 {
            bail!("{file}: runtime.lease_ttl_seconds must be >= 1");
        }
        if self.runtime.lease_ttl_seconds > MAX_LEASE_TTL_SECONDS {
            bail!("{file}: runtime.lease_ttl_seconds must be <= {MAX_LEASE_TTL_SECONDS}");
        }

        if let Some(msg) = legacy_1x_ticket_source_error(&self.tickets.source, file) {
            bail!("{msg}");
        }
        if !matches!(
            self.tickets.source.as_str(),
            "local" | "github" | "linear" | "command"
        ) {
            bail!(
                "{file}: invalid tickets.source `{}` (expected \"local\", \"github\", \"linear\", or \"command\")",
                self.tickets.source
            );
        }
        if let Some(cmd) = &self.tickets.command
            && (cmd.is_empty() || cmd[0].trim().is_empty())
        {
            bail!("{file}: tickets.command must contain a non-empty executable in element 0");
        }
        if self.tickets.source == "command" && self.tickets.command.is_none() {
            bail!("{file}: tickets.command is required when tickets.source = \"command\"");
        }
        if let Some(scope) = &self.tickets.scope_label {
            validate_scope_label_format(scope, file)?;
        }
        for label in &self.tickets.create_labels {
            if label.is_empty() || label != label.trim() {
                bail!(
                    "{file}: tickets.create_labels entries must be non-empty and trimmed (got `{label}`)"
                );
            }
        }
        for label in &self.tickets.ready_labels {
            if label.is_empty() || label != label.trim() {
                bail!(
                    "{file}: tickets.ready_labels entries must be non-empty and trimmed (got `{label}`)"
                );
            }
        }
        if let Some(a) = &self.tickets.create_assignee
            && (a.is_empty() || a != a.trim())
        {
            bail!("{file}: tickets.create_assignee must be non-empty and trimmed (got `{a}`)");
        }
        if let Some(a) = &self.tickets.ready_assignee
            && (a.is_empty() || a != a.trim())
        {
            bail!("{file}: tickets.ready_assignee must be non-empty and trimmed (got `{a}`)");
        }
        if let Some(repo) = &self.tickets.github.repo {
            validate_github_repo(file, "tickets.github.repo", repo)?;
        }
        for (state_key, label_val) in &self.tickets.github.state_labels {
            if label_val.is_empty() || label_val != label_val.trim() {
                bail!(
                    "{file}: tickets.github.state_labels.{state_key} must be non-empty and trimmed (got `{label_val}`)"
                );
            }
        }
        self.validate_linear_tickets(file)?;
        validate_director_options(&self.director, &format!("{file}: director"))?;
        if self.tickets.poll_interval_seconds < 5 {
            bail!(
                "{file}: tickets.poll_interval_seconds must be >= 5 (got {})",
                self.tickets.poll_interval_seconds
            );
        }
        let interval = self.updates.check_interval_seconds;
        if interval != 0
            && !(MIN_UPDATE_CHECK_INTERVAL_SECONDS..=MAX_UPDATE_CHECK_INTERVAL_SECONDS)
                .contains(&interval)
        {
            bail!(
                "{file}: updates.check_interval_seconds must be 0 or in {MIN_UPDATE_CHECK_INTERVAL_SECONDS}..={MAX_UPDATE_CHECK_INTERVAL_SECONDS} (0 disables periodic re-checks)"
            );
        }
        self.validate_forge(file)?;
        self.validate_hooks(file)?;

        Ok(())
    }

    fn validate_hooks(&self, file: &str) -> Result<()> {
        if self.hooks.len() > MAX_HOOKS {
            bail!(
                "{file}: at most {MAX_HOOKS} [hooks.<name>] tables are supported (got {})",
                self.hooks.len()
            );
        }
        for (name, hook) in &self.hooks {
            if !is_valid_hook_name(name) {
                bail!(
                    "{file}: invalid hook name `{name}` (use 1-64 ASCII letters, digits, `_` or `-`)"
                );
            }
            if let Some(cmd) = &hook.command
                && cmd.trim().is_empty()
            {
                bail!("{file}: hooks.{name}.command must not be blank");
            }
            if hook.enabled && hook.command.is_none() {
                bail!("{file}: hooks.{name}.command is required (or set `enabled = false`)");
            }
            if hook.timeout_seconds == 0 || hook.timeout_seconds > MAX_HOOK_TIMEOUT_SECONDS {
                bail!(
                    "{file}: hooks.{name}.timeout_seconds must be in 1..={MAX_HOOK_TIMEOUT_SECONDS} (got {})",
                    hook.timeout_seconds
                );
            }
            if let Some(events) = &hook.events {
                if events.is_empty() {
                    bail!(
                        "{file}: hooks.{name}.events must not be empty (omit it for the default filter, or set enabled = false)"
                    );
                }
                for glob in events {
                    if glob.trim().is_empty() {
                        bail!("{file}: hooks.{name}.events entries must not be blank");
                    }
                    if !crate::hooks::events::glob_matches_catalog(glob) {
                        bail!(
                            "{file}: hooks.{name}.events entry `{glob}` matches no event (known events: {})",
                            crate::hooks::events::HOOK_EVENT_CATALOG.join(", ")
                        );
                    }
                }
            }
        }
        Ok(())
    }

    fn validate_forge(&self, file: &str) -> Result<()> {
        let forge = &self.forge;
        if !matches!(forge.provider.as_str(), "local" | "github" | "command") {
            bail!(
                "{file}: forge.provider `{}` is invalid (expected \"local\", \"github\", or \"command\")",
                forge.provider
            );
        }
        if let Some(cmd) = &forge.command
            && (cmd.is_empty() || cmd[0].trim().is_empty())
        {
            bail!("{file}: forge.command must contain a non-empty executable in element 0");
        }
        if forge.provider == "command" && forge.command.is_none() {
            bail!("{file}: forge.command is required when forge.provider = \"command\"");
        }
        if !matches!(forge.merge_policy.as_str(), "director" | "human") {
            bail!(
                "{file}: forge.merge_policy `{}` is invalid (expected \"director\" or \"human\")",
                forge.merge_policy
            );
        }
        if forge.poll_interval_seconds < 5 {
            bail!(
                "{file}: forge.poll_interval_seconds must be >= 5 (got {})",
                forge.poll_interval_seconds
            );
        }
        if !matches!(
            forge.github.merge_method.as_str(),
            "auto" | "merge" | "squash" | "rebase"
        ) {
            bail!(
                "{file}: forge.github.merge_method `{}` is invalid (expected \"auto\", \"merge\", \"squash\", or \"rebase\")",
                forge.github.merge_method
            );
        }
        if let Some(repo) = &forge.github.repo {
            validate_github_repo(file, "forge.github.repo", repo)?;
        }
        Ok(())
    }

    pub fn resolve_role(&self, role: &str) -> ResolvedRoleRunner {
        if let Some(r) = self.roster.as_ref().and_then(|rs| rs.get(role)) {
            return r.launch.clone();
        }
        if role == "director" {
            return ResolvedRoleRunner {
                runner: self.director.runner.clone(),
                model: self.director.model.clone(),
                args: self.director.args.clone(),
            };
        }

        let base = self.roles.get("default");
        let specific = self.roles.get(role);

        let runner = specific
            .and_then(|r| r.runner.clone())
            .or_else(|| base.and_then(|r| r.runner.clone()))
            .unwrap_or_else(|| "claude".to_string());

        let model = specific
            .and_then(|r| r.model.clone())
            .or_else(|| base.and_then(|r| r.model.clone()));

        let args = specific
            .and_then(|r| r.args.clone())
            .or_else(|| base.and_then(|r| r.args.clone()))
            .unwrap_or_default();

        ResolvedRoleRunner {
            runner,
            model,
            args,
        }
    }

    /// Returns `true` if any canonical Autobuild 2.0 role (including `director`)
    /// resolves to the `"claude"` runner.
    pub fn custom_role(&self, name: &str) -> Option<&RoleConfig> {
        self.roles.get(name).filter(|r| r.kind.is_some())
    }

    pub fn custom_reactive(&self, name: &str) -> Option<&RoleConfig> {
        self.custom_role(name)
            .filter(|r| r.kind == Some(RoleKind::Reactive) && r.enabled.unwrap_or(true))
    }

    pub fn active_channel_responder(&self, channel: &str) -> Option<&str> {
        self.channels
            .get(channel.trim().trim_start_matches('#'))
            .filter(|c| c.enabled)
            .and_then(|c| c.responder.as_deref())
            .filter(|r| {
                *r == "director"
                    || self
                        .custom_reactive(r.split(':').next().unwrap_or(r))
                        .is_some()
            })
    }

    pub fn enabled_reactive_names(&self) -> Vec<String> {
        self.roles
            .keys()
            .filter(|n| self.custom_reactive(n).is_some())
            .cloned()
            .collect()
    }

    pub fn custom_specialist(&self, name: &str) -> Option<&RoleConfig> {
        self.custom_role(name)
            .filter(|r| r.kind == Some(RoleKind::Specialist) && r.enabled.unwrap_or(true))
    }

    pub fn actor_has_capability(&self, actor: &str, capability: &str) -> bool {
        let (name, slug) = actor
            .split_once(':')
            .map_or((actor, None), |(n, s)| (n, Some(s)));
        self.custom_role(name).is_some_and(|r| {
            r.enabled.unwrap_or(true)
                && match r.kind {
                    Some(RoleKind::Reactive) => slug.is_none(),
                    Some(RoleKind::Specialist) => {
                        slug.is_some_and(|s| !s.is_empty() && !s.contains(':'))
                    }
                    None => false,
                }
                && r.allow
                    .iter()
                    .flatten()
                    .any(|c| c == capability || c == "*")
        })
    }

    pub fn uses_claude_runner(&self) -> bool {
        if let Some(rs) = &self.roster {
            return rs.iter().any(|(_, r)| {
                r.launch.runner == "claude"
                    || r.project_lead
                        .as_ref()
                        .and_then(|d| d.fallback.as_ref())
                        .is_some_and(|f| f.runner == "claude")
            });
        }
        self.roles.iter().any(|(name, r)| {
            r.kind.is_some()
                && r.enabled.unwrap_or(true)
                && self.resolve_role(name).runner == "claude"
        }) || crate::skills::ALL_ROLES
            .iter()
            .any(|&role| self.resolve_role(role).runner == "claude")
            || self
                .director
                .fallback
                .as_ref()
                .is_some_and(|fb| fb.runner == "claude")
    }

    /// Effective liveness/turn timeout for reactive headless Director turns (ADR 009):
    /// `min(turn_timeout_seconds, fallback_after_seconds)`, regardless of whether a fallback is set.
    pub fn reactive_director_timeout_seconds(&self) -> u64 {
        self.runtime
            .turn_timeout_seconds
            .min(self.director.fallback_after_seconds)
    }

    /// The shared starter `autobuild.toml`; see [`Config::default_toml_for`].
    pub fn default_toml(base_branch: &str, verify_commands: &[&str]) -> String {
        Self::default_toml_for(LayoutKind::Shared, base_branch, verify_commands)
    }

    /// The starter primary config `ab init` writes for `kind` (`autobuild.toml` or
    /// `.autobuild/autobuild.toml`). It names no tickets or forge table: both default to local.
    pub fn default_toml_for(
        kind: LayoutKind,
        base_branch: &str,
        verify_commands: &[&str],
    ) -> String {
        let mut starter = roster::RosterDocument::generated("project-lead")
            .expect("valid built-in roster")
            .0;
        starter.insert("base_branch".into(), base_branch.into());
        let roster = toml::to_string(&starter).expect("serializable starter").replace(
            "[roles.project-lead]\n",
            "[roles.project-lead]\n# fallback_after_seconds = 600\n# fallback_cooldown_seconds = 1800\n# health_check_interval_seconds = 1800\n",
        );
        let personal_note = match kind {
            LayoutKind::Personal => "# Personal setup: Git ignores this file; it is yours alone.\n",
            LayoutKind::Shared => "",
        };
        let verify_block = if verify_commands.is_empty() {
            "commands = []".to_string()
        } else {
            let items: Vec<String> = verify_commands
                .iter()
                .map(|c| format!("  {:?},", c))
                .collect();
            format!("commands = [\n{}\n]", items.join("\n"))
        };

        format!(
            r#"# Autobuild 2.0 configuration
{personal_note}# Tickets and the forge default to local (the `.autobuild` Board and local merges); add a
# tickets or forge section only when you choose an integration.

{roster}
# Optional fallback for the Project Lead
# [roles.project-lead.fallback]
# runner = "codex"

[runtime]
max_concurrent_turns = 4   # IC (specialist) turns only; coordinators are uncapped (ADR 016)
default_turns_budget = 75   # hard runaway backstop (ADR 013)
review_turns_interval = 25  # soft @project-lead review notice, no pause; 0 disables
turn_timeout_seconds = 1800

[ui]
tui = true

[verify]
{verify_block}
"#
        )
    }
}

pub fn state_dir(repo_root: &Path) -> PathBuf {
    repo_root.join(STATE_DIR)
}

pub fn board_db_path(repo_root: &Path) -> PathBuf {
    state_dir(repo_root).join(BOARD_DB_FILE)
}

pub fn artifacts_dir(repo_root: &Path) -> PathBuf {
    state_dir(repo_root).join("artifacts")
}

/// The pre-upgrade in-checkout worktree location, `<repo>/.autobuild/worktrees`. New builds are
/// placed under [`isolated_worktrees_root`] instead (runtime.md §3); builds started before the
/// move keep their recorded `worktree_path` here. Only fixtures still create worktrees here.
pub fn legacy_worktrees_dir(repo_root: &Path) -> PathBuf {
    state_dir(repo_root).join("worktrees")
}

/// The user state home over an injected environment, matching 1.x `hostStateHome`:
/// `$XDG_STATE_HOME` when non-blank and absolute (judged on the untrimmed value), else
/// `$HOME/.local/state` under the same test, else `None`.
pub fn state_home_from(get: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    fn usable(v: std::ffi::OsString) -> Option<PathBuf> {
        let non_blank = v.to_str().is_none_or(|s| !s.trim().is_empty());
        let path = PathBuf::from(v);
        (non_blank && path.is_absolute()).then_some(path)
    }
    if let Some(xdg) = get("XDG_STATE_HOME").and_then(usable) {
        return Some(xdg);
    }
    get("HOME")
        .and_then(usable)
        .map(|home| home.join(".local").join("state"))
}

/// [`state_home_from`] over the process environment, with an actionable error when neither
/// `XDG_STATE_HOME` nor `HOME` is usable.
pub fn state_home() -> Result<PathBuf> {
    state_home_from(|key| std::env::var_os(key)).ok_or_else(|| {
        anyhow!(
            "cannot place build worktrees: set XDG_STATE_HOME to an absolute directory (or HOME)"
        )
    })
}

/// A checkout basename made safe for a path component (1.x `worktreeKey` parity): each run of
/// characters outside ASCII `[A-Za-z0-9._-]` becomes one `-`, leading `.`/`-` are stripped, and an
/// empty result falls back to `repo`.
pub fn sanitize_repo_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut in_run = false;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
            out.push(c);
            in_run = false;
        } else if !in_run {
            out.push('-');
            in_run = true;
        }
    }
    let trimmed = out.trim_start_matches(['.', '-']);
    if trimmed.is_empty() {
        "repo".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Where new build worktrees of the checkout at `repo_root` live (runtime.md §3):
/// `<state_home>/autobuild/worktrees/<name>-<hash12>`, where `<name>` is the sanitized checkout
/// basename and `<hash12>` the first 12 lowercase hex digits of SHA-256 over the canonical
/// checkout's `.autobuild` path. The key matches 1.x, so both share a per-checkout directory.
pub fn isolated_worktrees_root(repo_root: &Path, state_home: &Path) -> PathBuf {
    use sha2::{Digest, Sha256};
    let canon = fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let state = canon.join(STATE_DIR);
    let name = sanitize_repo_name(
        &canon
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
    );
    #[cfg(unix)]
    let bytes: Vec<u8> = {
        use std::os::unix::ffi::OsStrExt;
        state.as_os_str().as_bytes().to_vec()
    };
    #[cfg(not(unix))]
    let bytes: Vec<u8> = state.to_string_lossy().into_owned().into_bytes();
    let digest = Sha256::digest(&bytes);
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    state_home
        .join("autobuild")
        .join("worktrees")
        .join(format!("{name}-{}", &hex[..12]))
}

pub fn supervisor_log_path(repo_root: &Path) -> PathBuf {
    state_dir(repo_root).join("supervisor.log")
}

/// Whether `name` has the chat-agent shape `^(claude|codex|agy)-[0-9]+$` (ADR 027 §2). Only
/// config validation uses this: chat-agent identity always comes from the `chat_agents` table.
pub fn is_reserved_chat_agent_name(name: &str) -> bool {
    name.rsplit_once('-').is_some_and(|(runner, n)| {
        matches!(runner, "claude" | "codex" | "agy")
            && !n.is_empty()
            && n.bytes().all(|b| b.is_ascii_digit())
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn chat_agent_names_are_reserved() {
        for name in ["claude-1", "codex-12", "agy-3"] {
            assert!(super::is_reserved_chat_agent_name(name), "{name}");
        }
        for name in [
            "claude",
            "claude-x",
            "claude-1a",
            "claude-",
            "gemini-1",
            "my-claude-1x",
        ] {
            assert!(!super::is_reserved_chat_agent_name(name), "{name}");
        }
    }

    use super::*;

    fn env_of(pairs: &[(&str, std::ffi::OsString)]) -> impl Fn(&str) -> Option<std::ffi::OsString> {
        let pairs: Vec<(String, std::ffi::OsString)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect();
        move |key| pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }

    #[test]
    fn state_home_from_prefers_absolute_non_blank_xdg_then_home() {
        let os = std::ffi::OsString::from;
        let home = ("HOME", os("/home/u"));
        let fallback = Some(PathBuf::from("/home/u/.local/state"));
        assert_eq!(
            state_home_from(env_of(&[
                ("XDG_STATE_HOME", os("/xdg/state")),
                home.clone()
            ])),
            Some(PathBuf::from("/xdg/state"))
        );
        for xdg in ["", "   ", "rel/state", "  /xdg/state"] {
            assert_eq!(
                state_home_from(env_of(&[("XDG_STATE_HOME", os(xdg)), home.clone()])),
                fallback,
                "XDG_STATE_HOME={xdg:?}"
            );
        }
        assert_eq!(
            state_home_from(env_of(std::slice::from_ref(&home))),
            fallback
        );
        for bad_home in ["", "  ", "rel"] {
            assert_eq!(
                state_home_from(env_of(&[("HOME", os(bad_home))])),
                None,
                "HOME={bad_home:?}"
            );
        }
        assert_eq!(state_home_from(env_of(&[])), None);
        assert_eq!(
            state_home_from(env_of(&[("XDG_STATE_HOME", os("rel"))])),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn state_home_from_accepts_non_utf8_absolute_xdg() {
        use std::os::unix::ffi::OsStrExt;
        let raw = std::ffi::OsStr::from_bytes(b"/st\xffate").to_os_string();
        assert_eq!(
            state_home_from(env_of(&[("XDG_STATE_HOME", raw.clone())])),
            Some(PathBuf::from(raw))
        );
    }

    #[test]
    fn sanitize_repo_name_matches_1x_worktree_key() {
        for (input, expected) in [
            ("autobuild", "autobuild"),
            ("my repo!!", "my-repo-"),
            (".hidden", "hidden"),
            ("--x", "x"),
            ("...", "repo"),
            ("日本", "repo"),
            ("café", "caf-"),
            ("a日本b", "a-b"),
            ("", "repo"),
            ("a.b_c-d", "a.b_c-d"),
        ] {
            assert_eq!(sanitize_repo_name(input), expected, "{input:?}");
        }
    }

    #[test]
    fn isolated_worktrees_root_is_keyed_by_name_and_state_dir_hash() {
        // Golden: sha256("/nonexistent/ab-golden/my repo/.autobuild")[..12], pinning the hash
        // input bytes and lowercase hex.
        let root = isolated_worktrees_root(
            Path::new("/nonexistent/ab-golden/my repo"),
            Path::new("/state"),
        );
        assert_eq!(
            root,
            PathBuf::from("/state/autobuild/worktrees/my-repo-897a9cab8902")
        );
    }

    #[test]
    fn isolated_worktrees_root_separates_same_named_checkouts_and_follows_symlinks() {
        let tmp = tempfile::TempDir::new().unwrap();
        let a = tmp.path().join("a/proj");
        let b = tmp.path().join("b/proj");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let state = Path::new("/state");
        let ra = isolated_worktrees_root(&a, state);
        let rb = isolated_worktrees_root(&b, state);
        assert_ne!(ra, rb);
        for r in [&ra, &rb] {
            assert_eq!(r.parent().unwrap(), Path::new("/state/autobuild/worktrees"));
            let name = r.file_name().unwrap().to_str().unwrap();
            let hash = name
                .strip_prefix("proj-")
                .expect("sanitized basename prefix");
            assert_eq!(hash.len(), 12);
            assert!(hash.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));
        }
        #[cfg(unix)]
        {
            let link = tmp.path().join("link");
            std::os::unix::fs::symlink(&a, &link).unwrap();
            assert_eq!(isolated_worktrees_root(&link, state), ra);
        }
    }

    #[test]
    fn validate_bounds_for_turn_timeout_and_lease_ttl() {
        for bad_timeout in [0, MAX_TURN_TIMEOUT_SECONDS + 1, u64::MAX] {
            let mut cfg = Config::default();
            cfg.runtime.turn_timeout_seconds = bad_timeout;
            assert!(
                cfg.validate().is_err(),
                "expected turn_timeout_seconds={bad_timeout} to fail validation"
            );
        }

        for bad_ttl in [0, -1, MAX_LEASE_TTL_SECONDS + 1, i64::MAX] {
            let mut cfg = Config::default();
            cfg.runtime.lease_ttl_seconds = bad_ttl;
            assert!(
                cfg.validate().is_err(),
                "expected lease_ttl_seconds={bad_ttl} to fail validation"
            );
        }

        for (timeout, ttl) in [
            (1, 1),
            (MAX_TURN_TIMEOUT_SECONDS, MAX_LEASE_TTL_SECONDS),
            (1, MAX_LEASE_TTL_SECONDS),
            (MAX_TURN_TIMEOUT_SECONDS, 1),
        ] {
            let mut cfg = Config::default();
            cfg.runtime.turn_timeout_seconds = timeout;
            cfg.runtime.lease_ttl_seconds = ttl;
            cfg.validate().unwrap_or_else(|e| {
                panic!("expected timeout={timeout}, ttl={ttl} to validate cleanly: {e}")
            });
        }
    }

    #[test]
    fn runtime_defaults_budget_75_and_review_interval_25() {
        let rt = RuntimeConfig::default();
        assert_eq!(rt.default_turns_budget, 75);
        assert_eq!(rt.review_turns_interval, 25);
    }

    #[test]
    fn validate_rejects_negative_review_turns_interval() {
        let mut cfg = Config::default();
        cfg.runtime.review_turns_interval = -1;
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("review_turns_interval"), "{err}");

        let raw = b"[runtime]\nreview_turns_interval = -5\n";
        let err = Config::from_toml_bytes(raw, Path::new("autobuild.toml")).unwrap_err();
        assert!(format!("{err:#}").contains("review_turns_interval must be >= 0"));
    }

    #[test]
    fn review_turns_interval_zero_is_valid() {
        let mut cfg = Config::default();
        cfg.runtime.review_turns_interval = 0;
        cfg.validate().unwrap();
    }

    #[test]
    fn review_turns_interval_parses_from_toml_without_warnings() {
        let raw = b"[runtime]\nreview_turns_interval = 10\n";
        let cfg = Config::from_toml_bytes(raw, Path::new("autobuild.toml")).unwrap();
        assert_eq!(cfg.runtime.review_turns_interval, 10);
        assert_eq!(cfg.runtime.default_turns_budget, 75);
        assert!(config_warnings_from_bytes(raw).is_empty());
    }

    fn load_starter(text: &str) -> Config {
        let src = ConfigSources {
            base: Some(text.as_bytes().to_vec()),
            ..Default::default()
        };
        assert!(config_warnings_from_sources(&src).is_empty());
        Config::from_sources_at(&src, Path::new("./autobuild.toml")).unwrap()
    }

    #[test]
    fn default_toml_template_sets_budget_and_review_interval() {
        let raw = Config::default_toml("main", &[]);
        assert!(raw.contains("default_turns_budget = 75"));
        assert!(raw.contains("review_turns_interval = 25"));
        let cfg = load_starter(&raw);
        assert_eq!(cfg.runtime.default_turns_budget, 75);
        assert_eq!(cfg.runtime.review_turns_interval, 25);
        assert!(config_warnings_from_bytes(raw.as_bytes()).is_empty());
    }

    #[test]
    fn default_toml_documents_ic_only_turn_cap() {
        const LINE: &str = "max_concurrent_turns = 4   # IC (specialist) turns only; coordinators are uncapped (ADR 016)";
        let raw = Config::default_toml("main", &[]);
        assert!(raw.lines().any(|l| l == LINE), "{raw}");
        // Keep the template in sync with the runtime.md config reference.
        assert!(
            include_str!("../docs/design/runtime.md")
                .lines()
                .any(|l| l == LINE)
        );
        let cfg = load_starter(&raw);
        assert_eq!(cfg.runtime.max_concurrent_turns, 4);
        assert!(config_warnings_from_bytes(raw.as_bytes()).is_empty());
    }

    #[test]
    fn from_toml_bytes_hints_1x_scalar_forge() {
        for v in ["github", "local-git"] {
            let raw = format!("base_branch = \"main\"\nforge = \"{v}\"\n");
            let err = Config::from_toml_bytes(raw.as_bytes(), Path::new("autobuild.toml"))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains(&format!("1.x scalar `forge = \"{v}\"`")),
                "{err}"
            );
            assert!(err.contains("not supported in 2.0"), "{err}");
            assert!(!err.contains("docs/notes"), "{err}");
        }
        let hint = |v: &str| {
            Config::from_toml_bytes(
                format!("base_branch = \"main\"\nforge = \"{v}\"\n").as_bytes(),
                Path::new("autobuild.toml"),
            )
            .unwrap_err()
            .to_string()
        };
        // `github`: the exact table to paste, and it parses.
        let err = hint("github");
        let table =
            "[forge]\nprovider = \"github\"\nmerge_policy = \"director\"   # or \"human\"\n";
        assert!(err.ends_with(table), "{err}");
        let cfg = Config::from_toml_bytes(
            format!("base_branch = \"main\"\n{table}").as_bytes(),
            Path::new("autobuild.toml"),
        )
        .unwrap();
        assert_eq!(cfg.forge.provider, "github");
        // `local-git`: omit `forge` entirely.
        let err = hint("local-git");
        assert!(err.contains("omit `forge`"), "{err}");
        assert!(err.contains("ab merge approve"), "{err}");
        // Anything else: generic table syntax.
        let err = hint("gitlab");
        assert!(err.contains("[forge]\nprovider = \"github\""), "{err}");
        assert!(!err.contains("docs/notes"), "{err}");
        // The 2.0 table still parses; other parse errors keep their original message.
        let cfg = Config::from_toml_bytes(
            b"[forge]\nprovider = \"github\"\n",
            Path::new("autobuild.toml"),
        )
        .unwrap();
        assert_eq!(cfg.forge.provider, "github");
        let err =
            Config::from_toml_bytes(b"base_branch = 3\n", Path::new("autobuild.toml")).unwrap_err();
        assert!(!format!("{err:#}").contains("1.x scalar"), "{err:#}");
    }

    #[test]
    fn from_toml_bytes_rejects_invalid_utf8() {
        let err = Config::from_toml_bytes(&[0xff, 0xfe], Path::new("autobuild.toml")).unwrap_err();
        assert!(err.to_string().contains("UTF-8"));
    }

    #[test]
    fn ui_config_defaults_and_removed_web_keys() {
        // Omitting [ui] preserves defaults: TUI on.
        let cfg = Config::from_toml_bytes(b"base_branch = \"main\"\n", Path::new("autobuild.toml"))
            .unwrap();
        assert!(cfg.ui.tui);
        assert_eq!(cfg.ui, UiConfig::default());

        // default_toml includes a TUI-only [ui] section and parses cleanly.
        let default_raw = Config::default_toml("main-v2", &["cargo test"]);
        let parsed_default = load_starter(&default_raw);
        assert_eq!(parsed_default.ui, UiConfig::default());
        assert!(config_warnings_from_bytes(default_raw.as_bytes()).is_empty());
        let ui_section: &str = default_raw
            .split("[ui]")
            .nth(1)
            .and_then(|rest| rest.split("\n[").next())
            .expect("default_toml has a [ui] section");
        for removed in ["web", "host", "port"] {
            assert!(
                !ui_section.contains(removed),
                "default [ui] must not mention `{removed}`: {ui_section}"
            );
        }

        // Legacy `[ui].enabled` alone is ignored with exactly one deprecation warning.
        let legacy_raw = b"base_branch = \"main\"\n[ui]\nenabled = true\n";
        let parsed_legacy =
            Config::from_toml_bytes(legacy_raw, Path::new("autobuild.toml")).unwrap();
        assert_eq!(parsed_legacy.ui, UiConfig::default());
        assert_eq!(
            config_warnings_from_bytes(legacy_raw),
            vec![DEPRECATED_UI_ENABLED_NOTICE.to_string()]
        );

        // Every removed Web UI key parses cleanly and warns, in deterministic order.
        let all_legacy = b"base_branch = \"main\"\n[ui]\ntui = false\nweb = true\nhost = \"0.0.0.0\"\nport = 4242\nenabled = true\n";
        let cfg = Config::from_toml_bytes(all_legacy, Path::new("autobuild.toml")).unwrap();
        assert!(!cfg.ui.tui);
        let warnings = config_warnings_from_bytes(all_legacy);
        assert_eq!(
            warnings,
            vec![
                DEPRECATED_UI_ENABLED_NOTICE.to_string(),
                removed_web_ui_key_notice("host"),
                removed_web_ui_key_notice("port"),
                removed_web_ui_key_notice("web"),
            ]
        );
        for w in &warnings {
            assert!(w.contains("not included in Autobuild 2.0"), "{w}");
        }

        // Values that used to fail validation (or have the wrong type) are now ignored.
        for (key, value) in [
            ("host", "\"example.com\""),
            ("host", "\"127.0.0.1:4242\""),
            ("host", "\"\""),
            ("port", "\"abc\""),
            ("port", "-1"),
            ("web", "\"yes\""),
        ] {
            let raw = format!("base_branch = \"main\"\n[ui]\n{key} = {value}\n");
            let cfg = Config::from_toml_bytes(raw.as_bytes(), Path::new("autobuild.toml"))
                .unwrap_or_else(|e| panic!("`{key} = {value}` should parse: {e:#}"));
            assert_eq!(cfg.ui, UiConfig::default());
            assert_eq!(
                config_warnings_from_bytes(raw.as_bytes()),
                vec![removed_web_ui_key_notice(key)]
            );
        }

        // Genuinely unknown keys still get the generic warning.
        assert_eq!(
            config_warnings_from_bytes(b"base_branch = \"main\"\n[ui]\nfoo = 1\n"),
            vec!["unknown key `ui.foo` in autobuild.toml".to_string()]
        );
    }

    #[test]
    fn director_mode_defaults_to_reactive_and_allows_interactive_override() {
        assert_eq!(Config::default().director.mode, DirectorMode::Reactive);
        assert_eq!(DirectorConfig::default().mode, DirectorMode::Reactive);

        // Omitting [director] defaults to reactive.
        let omitted =
            Config::from_toml_bytes(b"base_branch = \"main\"\n", Path::new("autobuild.toml"))
                .unwrap();
        assert_eq!(omitted.director.mode, DirectorMode::Reactive);

        // default_toml emits mode = "reactive" and parses to Reactive.
        let default_raw = Config::default_toml("main-v2", &["cargo test"]);
        assert!(default_raw.contains("mode = \"reactive\""));
        let parsed_default = load_starter(&default_raw);
        assert_eq!(
            parsed_default
                .roster
                .unwrap()
                .get("project-lead")
                .unwrap()
                .project_lead
                .as_ref()
                .unwrap()
                .mode,
            DirectorMode::Reactive
        );

        // Explicit interactive override still parses cleanly.
        let interactive_raw = b"base_branch = \"main\"\n[director]\nmode = \"interactive\"\n";
        let parsed_interactive =
            Config::from_toml_bytes(interactive_raw, Path::new("autobuild.toml")).unwrap();
        assert_eq!(parsed_interactive.director.mode, DirectorMode::Interactive);
    }

    #[test]
    fn clean_2x_configs_produce_zero_warnings() {
        let default_raw = Config::default_toml("main-v2", &["cargo test"]);
        assert!(config_warnings_from_bytes(default_raw.as_bytes()).is_empty());

        // Fully populated Config with every optional field and every known role set.
        // Guards against future schema drift if new fields are added without updating KNOWN_*_KEYS.
        let mut roles = BTreeMap::new();
        for role in std::iter::once("default").chain(crate::skills::ALL_ROLES.iter().copied()) {
            roles.insert(
                role.to_string(),
                RoleConfig {
                    runner: Some("claude".to_string()),
                    model: Some("claude-opus-4-5".to_string()),
                    args: Some(vec!["--verbose".to_string()]),
                    ..Default::default()
                },
            );
        }
        let mut state_labels = BTreeMap::new();
        state_labels.insert("icebox".to_string(), "autobuild:icebox".to_string());
        state_labels.insert("ready".to_string(), "autobuild:ready".to_string());
        let full = Config {
            roster: None,
            intake_responder: None,
            base_branch: "main-v2".to_string(),
            director: DirectorConfig {
                mode: DirectorMode::Reactive,
                runner: "claude".to_string(),
                model: Some("claude-opus-4-5".to_string()),
                args: vec!["--flag".to_string()],
                ..DirectorConfig::default()
            },
            runtime: RuntimeConfig::default(),
            ui: UiConfig::default(),
            tickets: TicketsConfig {
                namespace: None,
                project_lead: None,
                source: "github".to_string(),
                command: Some(vec!["ab-tickets-github".to_string()]),
                scope_label: Some("ab-managed".to_string()),
                create_labels: vec!["autobuild".to_string()],
                ready_labels: vec!["autobuild-ready".to_string()],
                create_assignee: Some("me".to_string()),
                ready_assignee: Some("me".to_string()),
                ready_assignee_resolved: false,
                intake_wake: true,
                poll_interval_seconds: 30,
                github: GitHubTicketsConfig {
                    repo: Some("owner/name".to_string()),
                    state_labels,
                },
                linear: LinearTicketsConfig {
                    team_key: Some("ENG".to_string()),
                    state_map: BTreeMap::from([("ready".to_string(), "Todo".to_string())]),
                },
            },
            forge: ForgeConfig {
                provider: "github".to_string(),
                command: Some(vec!["ab-forge-github".to_string()]),
                merge_policy: "human".to_string(),
                poll_interval_seconds: 15,
                github: GitHubForgeConfig {
                    repo: Some("owner/name".to_string()),
                    merge_method: "squash".to_string(),
                    auto_merge: true,
                    delete_branch_on_merge: false,
                    ignore_bot_comments: false,
                },
            },
            commands: CommandsConfig {
                setup: Some("echo setup".to_string()),
            },
            verify: VerifyConfig {
                command: Some("cargo test".to_string()),
                commands: vec!["cargo fmt --check".to_string(), "cargo test".to_string()],
            },
            roles,
            schedules: BTreeMap::from([(
                "daily".into(),
                ScheduleConfig {
                    cron: Some("@daily".into()),
                    channel: Some("general".into()),
                    message: Some("hello".into()),
                    timezone: Some("UTC".into()),
                    missed: MissedPolicy::Each,
                    enabled: true,
                },
            )]),
            channels: BTreeMap::from([(
                "feedback".into(),
                ChannelConfig {
                    description: Some("Feedback".into()),
                    responder: Some("director".into()),
                    enabled: true,
                },
            )]),
            hooks: BTreeMap::from([(
                "notify".to_string(),
                HookConfig {
                    command: Some("./notify.sh".to_string()),
                    events: Some(vec!["build.merged".to_string()]),
                    timeout_seconds: 10,
                    enabled: true,
                },
            )]),
            updates: UpdatesConfig {
                check: false,
                check_interval_seconds: 3600,
            },
        };
        let serialized = toml::to_string(&full).expect("serialize full Config");
        assert_eq!(
            config_warnings_from_bytes(serialized.as_bytes()),
            Vec::<String>::new(),
            "serialized full Config produced unexpected warnings:\n{serialized}"
        );
    }

    #[test]
    fn expanded_1x_hints_in_autobuild_toml() {
        let raw = r#"
ticketScanIntervalSeconds = 30
plugins = ["x"]

[profiles.fast]
model = "m"

[orchestrator]
x = 1

[upgrade]
x = 1

[[landing]]
when = "x"

[operator]
x = 1

[tickets]
triageState = "Triage"
proposalState = "Proposal"
url = "https://hosted"
dir = ".autobuild/tickets"

[roles.plan]
runner = "claude"
[roles.implement]
runner = "claude"
sessionBudgetSeconds = 600
[roles.reconcile]
runner = "claude"
[roles.finalize]
runner = "claude"
[roles.propose]
runner = "claude"
[roles.harvest]
runner = "claude"
[roles.harvest-review]
runner = "claude"
[roles.judge]
runner = "claude"
[roles.slug]
runner = "claude"
[roles.upgrade]
runner = "claude"
[roles.mystery]
runner = "claude"
"#;
        let warnings = config_warnings_from_bytes(raw.as_bytes());
        let expect = [
            "unknown key `ticketScanIntervalSeconds` in autobuild.toml (1.x); use `[tickets].poll_interval_seconds`",
            "unknown key `plugins` in autobuild.toml (1.x); unused in 2.0 (use `[hooks.<name>]` commands",
            "unknown section `[profiles]` in autobuild.toml (1.x); unused in 2.0 (choose runners per spawn with `ab spawn --runner/--model`",
            "unknown section `[orchestrator]` in autobuild.toml (1.x); unused in 2.0 (the Director role replaces it",
            "unknown section `[upgrade]` in autobuild.toml (1.x); unused in 2.0 (run `ab skills upgrade`",
            "unknown section `[[landing]]` in autobuild.toml (1.x); unused in 2.0 (landing is the Director's call",
            "unknown section `[operator]` in autobuild.toml (1.x); unused in 2.0",
            "unknown key `tickets.triageState` in autobuild.toml (1.x); use canonical 2.0 statuses",
            "unknown key `tickets.proposalState` in autobuild.toml (1.x); use canonical 2.0 statuses",
            "unknown key `tickets.url` in autobuild.toml (1.x hosted store); unused in 2.0",
            "unknown key `tickets.dir` in autobuild.toml (1.x); unused in 2.0 (local tickets live in `.autobuild/board.db`",
            "unknown role `roles.plan` in autobuild.toml (1.x); use `[roles.planner]`",
            "unknown role `roles.implement` in autobuild.toml (1.x); use `[roles.coder]`",
            "unknown role `roles.reconcile` in autobuild.toml (1.x); use `[roles.reconciler]`",
            "unknown role `roles.finalize` in autobuild.toml (1.x); 2.0 has no finalize role",
            "unknown role `roles.propose` in autobuild.toml (1.x); 2.0 dropped this role (see the ab-guide cookbook",
            "unknown role `roles.harvest` in autobuild.toml (1.x); 2.0 dropped this role",
            "unknown role `roles.harvest-review` in autobuild.toml (1.x); 2.0 dropped this role",
            "unknown role `roles.judge` in autobuild.toml (1.x); 2.0 dropped this role",
            "unknown role `roles.slug` in autobuild.toml (1.x); 2.0 dropped this role (build slugs come from `ab build start --slug`)",
            "unknown role `roles.upgrade` in autobuild.toml (1.x); 2.0 dropped this role (`ab skills upgrade`",
            "unknown key `roles.implement.sessionBudgetSeconds` in autobuild.toml (1.x); use `[runtime].turn_timeout_seconds`",
        ];
        for want in expect {
            assert!(
                warnings.iter().any(|w| w.starts_with(want)),
                "missing `{want}` in {warnings:#?}"
            );
        }
        assert!(warnings.contains(&"unknown role `roles.mystery` in autobuild.toml".to_string()));

        // Structured: every `(1.x…)` warning carries the flag and its key path; others do not.
        let diags = config_diagnostics(&layers(Some(raw), None));
        let find = |key: &str| diags.iter().find(|d| d.key == key).unwrap();
        assert!(find("roles.implement.sessionBudgetSeconds").legacy_1x);
        assert!(find("tickets.url").legacy_1x);
        assert!(find("landing").legacy_1x);
        assert!(!find("roles.mystery").legacy_1x);
        assert!(
            diags
                .iter()
                .all(|d| d.severity == DiagnosticSeverity::Warn && d.file == CONFIG_FILE)
        );
        assert!(
            diags
                .iter()
                .all(|d| d.legacy_1x == d.message.contains("(1.x"))
        );
    }

    #[test]
    fn expanded_1x_hints_in_local_toml() {
        for (local, want) in [
            (
                "[roles.coder]\nsessionBudgetSeconds = 60\n",
                "`roles.coder.sessionBudgetSeconds` is not a setting .autobuild/local.toml accepts (1.x; use `[runtime].turn_timeout_seconds`",
            ),
            (
                "[profiles.fast]\nmodel = \"m\"\n",
                "`profiles.fast.model` is not a setting .autobuild/local.toml accepts (1.x `[profiles]`;",
            ),
            (
                "plugins = []\n",
                "`plugins` is not a setting .autobuild/local.toml accepts (1.x `plugins`;",
            ),
            (
                "[orchestrator]\nx = 1\n",
                "`orchestrator.x` is not a setting .autobuild/local.toml accepts (1.x `[orchestrator]`;",
            ),
        ] {
            let err = local_err(Some(""), local);
            assert!(err.contains(want), "{local}: {err}");
            check_local_layer(local.as_bytes(), CONFIG_FILE, None)
                .expect_err("local layer alone is rejected too");
        }
        check_local_layer(b"[runtime]\nmax_concurrent_turns = 2\n", CONFIG_FILE, None).unwrap();
    }

    #[test]
    fn linear_ticket_source_is_accepted() {
        let cfg = parse_cfg(
            "base_branch = \"main\"\n[tickets]\nsource = \"linear\"\nready_assignee = \"me\"\n[tickets.linear]\nteam_key = \"ENG\"\nstate_map = { ready = \"Todo\", icebox = \"backlog\" }\n",
        )
        .unwrap();
        assert_eq!(cfg.tickets.source, "linear");
        assert_eq!(cfg.tickets.linear.team_key.as_deref(), Some("ENG"));
        assert_eq!(
            cfg.tickets.linear.state_map,
            BTreeMap::from([
                ("icebox".to_string(), "backlog".to_string()),
                ("ready".to_string(), "Todo".to_string()),
            ])
        );
        // Unlike GitHub, Linear has no default scope label (the team is the boundary).
        assert_eq!(cfg.tickets.scope_label, None);
        let raw = "base_branch = \"main\"\n[tickets]\nsource = \"linear\"\n[tickets.linear]\nteam_key = \"ENG\"\n";
        assert!(config_warnings_from_bytes(raw.as_bytes()).is_empty());
    }

    #[test]
    fn linear_requires_team_key() {
        for raw in [
            "base_branch = \"main\"\n[tickets]\nsource = \"linear\"\n",
            // A 1.x config: `teamKey` is an unknown key, so the 2.0 key is still missing.
            "base_branch = \"main\"\n[tickets]\nsource = \"linear\"\nteamKey = \"ENG\"\n",
        ] {
            let err = format!("{:#}", parse_cfg(raw).unwrap_err());
            assert!(
                err.contains(
                    "tickets.linear.team_key is required when tickets.source = \"linear\" (1.x `tickets.teamKey` moved to `[tickets.linear].team_key`)"
                ),
                "{err}"
            );
        }
        // Only `source = "linear"` requires it.
        parse_cfg("base_branch = \"main\"\n[tickets]\nsource = \"github\"\n").unwrap();
    }

    #[test]
    fn linear_team_key_format() {
        let with_key = |key: &str| {
            format!(
                "base_branch = \"main\"\n[tickets]\nsource = \"linear\"\n[tickets.linear]\nteam_key = \"{key}\"\n"
            )
        };
        for good in ["ENG", "eng", "E2", "ABCDEFGHIJ"] {
            parse_cfg(&with_key(good)).unwrap_or_else(|e| panic!("`{good}`: {e:#}"));
        }
        for bad in ["", " ENG", "ENG ", "EN-G", "ENG_1", "ABCDEFGHIJK", "ÉNG"] {
            let err = format!("{:#}", parse_cfg(&with_key(bad)).unwrap_err());
            assert!(
                err.contains("tickets.linear.team_key must be"),
                "`{bad}`: {err}"
            );
        }
    }

    #[test]
    fn linear_state_map_keys_validated() {
        let with_map = |map: &str| {
            format!(
                "base_branch = \"main\"\n[tickets]\nsource = \"linear\"\n[tickets.linear]\nteam_key = \"ENG\"\nstate_map = {{ {map} }}\n"
            )
        };
        parse_cfg(&with_map(
            "triage = \"Triage\", icebox = \"backlog\", ready = \"Todo\", in_progress = \"In Progress\", done = \"Done\", closed = \"Canceled\"",
        ))
        .unwrap();
        for (bad, needle) in [
            (
                "backlog = \"Backlog\"",
                "state_map key `backlog` is not a ticket status",
            ),
            (
                "Ready = \"Todo\"",
                "state_map key `Ready` is not a ticket status",
            ),
            (
                "ready = \"\"",
                "tickets.linear.state_map.ready must be non-empty and trimmed",
            ),
            (
                "done = \" Done\"",
                "tickets.linear.state_map.done must be non-empty and trimmed",
            ),
        ] {
            let err = format!("{:#}", parse_cfg(&with_map(bad)).unwrap_err());
            assert!(err.contains(needle), "{bad}: {err}");
        }
    }

    #[test]
    fn linear_ready_assignee_email_rejected() {
        let with = |extra: &str| {
            format!(
                "base_branch = \"main\"\n[tickets]\nsource = \"linear\"\n{extra}\n[tickets.linear]\nteam_key = \"ENG\"\n"
            )
        };
        let err = format!(
            "{:#}",
            parse_cfg(&with("ready_assignee = \"alice@example.com\"")).unwrap_err()
        );
        assert!(
            err.contains(
                "Linear matches `ready_assignee` against display names; use `me` or the user's Linear display name (1.x `readyAssignee` emails no longer apply)"
            ),
            "{err}"
        );
        // `me` and a display name are fine; an email `create_assignee` resolves in the adapter.
        for ok in [
            "ready_assignee = \"me\"",
            "ready_assignee = \"alice\"",
            "create_assignee = \"alice@example.com\"",
        ] {
            parse_cfg(&with(ok)).unwrap_or_else(|e| panic!("{ok}: {e:#}"));
        }
        // The rule is Linear-only: GitHub logins never contain `@`, but nothing else checks it.
        parse_cfg(
            "base_branch = \"main\"\n[tickets]\nsource = \"command\"\ncommand = [\"x\"]\nready_assignee = \"a@b.co\"\n",
        )
        .unwrap();
        // A local-layer email is caught on the merged config too.
        let err = format!(
            "{:#}",
            load_layers(
                Some(&with("")),
                Some("[tickets]\nready_assignee = \"alice@example.com\"\n")
            )
            .unwrap_err()
        );
        assert!(err.contains("against display names"), "{err}");
    }

    #[test]
    fn unknown_tickets_linear_key_warns() {
        let raw = "base_branch = \"main\"\n[tickets]\nsource = \"linear\"\n[tickets.linear]\nteam_key = \"ENG\"\ntypo = 1\n";
        parse_cfg(raw).unwrap();
        assert_eq!(
            config_warnings_from_bytes(raw.as_bytes()),
            ["unknown key `tickets.linear.typo` in autobuild.toml"]
        );
    }

    #[test]
    fn config_diagnostics_report_every_blocking_1x_setting_in_one_pass() {
        let base = r#"
forge = "github"
baseBranch = "main"

[tickets]
source = "file"

[hooks.n]
url = "https://x"
secret_env = "S"
"#;
        let local = "capacity = 2\n[hooks.m]\nurl = \"https://y\"\n";
        // The loader stops at the first one...
        assert!(load_layers(Some(base), Some(local)).is_err());
        // ...the diagnostics name all of them, per file.
        let diags = config_diagnostics(&layers(Some(base), Some(local)));
        let errors: Vec<(&str, &str)> = diags
            .iter()
            .filter(|d| d.severity == DiagnosticSeverity::Error)
            .map(|d| (d.file.as_str(), d.key.as_str()))
            .collect();
        assert_eq!(
            errors,
            [
                (CONFIG_FILE, "tickets.source"),
                (CONFIG_FILE, "forge"),
                (CONFIG_FILE, "hooks.n.url"),
                (CONFIG_FILE, "hooks.n.secret_env"),
                (LOCAL_CONFIG_LABEL, "hooks.m.url"),
            ]
        );
        assert!(diags.iter().all(|d| d.legacy_1x));
        assert!(
            diags
                .iter()
                .any(|d| d.file == LOCAL_CONFIG_LABEL && d.key == "capacity")
        );
        assert!(diags.iter().any(|d| d.key == "baseBranch"));
        // The hosted source is blocking too; an unparsable file yields nothing.
        let diags = config_diagnostics(&layers(Some("[tickets]\nsource = \"hosted\"\n"), None));
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(diags[0].severity, DiagnosticSeverity::Error);
        assert!(
            diags[0].message.contains("`source = \"linear\"`"),
            "{diags:?}"
        );
        // `linear` is a 2.0 source (the first-party `ab-tickets-linear`): no blocking diagnostic.
        let raw = "[tickets]\nsource = \"linear\"\n[tickets.linear]\nteam_key = \"ENG\"\n";
        assert!(config_diagnostics(&layers(Some(raw), None)).is_empty());
        assert!(
            config_diagnostics(&layers(Some("[tickets]\nsource = \"linear\"\n"), None))
                .iter()
                .all(|d| d.severity != DiagnosticSeverity::Error)
        );
        assert!(config_diagnostics(&layers(Some("not = [toml"), None)).is_empty());
        assert!(
            config_diagnostics(&layers(Some("[tickets]\nsource = \"local\"\n"), None)).is_empty()
        );
    }

    #[test]
    fn legacy_1x_config_emits_targeted_migration_hints() {
        let legacy_1x = r#"
baseBranch = "main"
capacity = 5

[commands]
setup = "npm ci"
lint = "npm run lint"

[roles.default]
runtime = "antigravity"
model = "gemini-pro"
alternates = [{ runtime = "claude" }]
account = "work"

[roles.plan-review]
runtime = "claude"

[roles.code-review]
runner = "codex"

[verify]
steps = [["lint"]]

[verify.unit]
kind = "check"
command = "cargo test"

[verify.acceptance]
kind = "agent"
skill = "verify-acceptance"

[policy]
stallRounds = 3
maxVerifyAttempts = 4

[[merge]]
from = "leaf"
mode = "auto"

[tickets]
source = "local"
createLabels = ["autobuild"]
readyLabels = ["ready"]
createAssignee = "me"
readyAssignee = "me"
readyState = "ready"
claimedState = "in-progress"
doneState = "done"
teamKey = "ENG"
createState = "triage"
backlogState = "backlog"
rejectedState = "rejected"

[finalize]
steps = []

[workspace]
image = "node:20"

[accounts]
claude = "work"

[store]
url = "https://store.example"

[[generated]]
path = "src/gen"
command = "make gen"

[pr]
draft = true
"#;
        // Must still load without failing.
        let cfg =
            Config::from_toml_bytes(legacy_1x.as_bytes(), Path::new("autobuild.toml")).unwrap();
        assert_eq!(cfg.commands.setup.as_deref(), Some("npm ci"));

        let warnings = config_warnings_from_bytes(legacy_1x.as_bytes());
        assert_eq!(
            warnings,
            vec![
                "unknown section `[accounts]` in autobuild.toml (1.x); unused in 2.0 (runners use each installed CLI's own login or environment credentials)",
                "unknown key `baseBranch` in autobuild.toml (1.x); use `base_branch`",
                "unknown key `capacity` in autobuild.toml (1.x); use `[runtime].max_concurrent_turns`",
                "unknown key `commands.lint` in autobuild.toml (only `commands.setup` is supported in 2.0; move check commands to `[verify].commands`)",
                "unknown section `[finalize]` in autobuild.toml (1.x); unused in 2.0",
                "unknown section `[[generated]]` in autobuild.toml (1.x); unused in 2.0 (move regeneration steps into the `## Repository Customizations` of the `ab-reconciler` and `ab-coder` skills)",
                "unknown section `[[merge]]` in autobuild.toml (1.x); unused in 2.0 (merge authority belongs to the Director)",
                "unknown section `[policy]` in autobuild.toml (1.x); unused in 2.0 (see `[runtime].default_turns_budget`)",
                "unknown section `[pr]` in autobuild.toml (1.x); unused in 2.0 (agents open PRs with `gh pr create`; put PR conventions in your agent instructions, e.g. AGENTS.md)",
                "unknown role `roles.code-review` in autobuild.toml (1.x); use `[roles.code-reviewer]`",
                "unknown key `roles.default.account` in autobuild.toml (1.x); unused in 2.0 (runners use the installed CLI's own login or environment credentials)",
                "unknown key `roles.default.alternates` in autobuild.toml (1.x); 2.0 has no alternates chain — use `ab runner override <scope>` for temporary swaps and `[director.fallback]` for Director failover (ADR 009)",
                "unknown key `roles.default.runtime` in autobuild.toml (1.x); use `runner` (and \"agy\" instead of \"antigravity\")",
                "unknown role `roles.plan-review` in autobuild.toml (1.x); use `[roles.plan-reviewer]`",
                "unknown key `roles.plan-review.runtime` in autobuild.toml (1.x); use `runner` (and \"agy\" instead of \"antigravity\")",
                "unknown section `[store]` in autobuild.toml (1.x hosted store); unused in 2.0 (state lives in the local `.autobuild/board.db`)",
                "unknown key `tickets.backlogState` in autobuild.toml (1.x); use the canonical `icebox` status (`[tickets.github].state_labels.icebox` on GitHub, `[tickets.linear].state_map.icebox` on Linear)",
                "unknown key `tickets.claimedState` in autobuild.toml (1.x); use canonical 2.0 statuses, `[tickets.github].state_labels` or `[tickets.linear].state_map`",
                "unknown key `tickets.createAssignee` in autobuild.toml (1.x); use `tickets.create_assignee`",
                "unknown key `tickets.createLabels` in autobuild.toml (1.x); use `tickets.create_labels`",
                "unknown key `tickets.createState` in autobuild.toml (1.x); pass `ab ticket create --status <triage|icebox|ready>` (default `ready`)",
                "unknown key `tickets.doneState` in autobuild.toml (1.x); use canonical 2.0 statuses, `[tickets.github].state_labels` or `[tickets.linear].state_map`",
                "unknown key `tickets.readyAssignee` in autobuild.toml (1.x); use `tickets.ready_assignee`",
                "unknown key `tickets.readyLabels` in autobuild.toml (1.x); use `tickets.ready_labels`",
                "unknown key `tickets.readyState` in autobuild.toml (1.x); use canonical 2.0 statuses, `[tickets.github].state_labels` or `[tickets.linear].state_map`",
                "unknown key `tickets.rejectedState` in autobuild.toml (1.x); use the canonical `closed` status (a GitHub issue closed as not planned, `[tickets.linear].state_map.closed` on Linear)",
                "unknown key `tickets.teamKey` in autobuild.toml (1.x); use `[tickets.linear].team_key`",
                "unknown section `[verify.acceptance]` in autobuild.toml (1.x); use `[verify].commands` (and `ab-tester` for acceptance testing)",
                "unknown key `verify.steps` in autobuild.toml (1.x); use `[verify].commands` (and `ab-tester` for acceptance testing)",
                "unknown section `[verify.unit]` in autobuild.toml (1.x); use `[verify].commands` (and `ab-tester` for acceptance testing)",
                "unknown section `[workspace]` in autobuild.toml (1.x); unused in 2.0 (Autobuild runs the installed agent CLIs locally with your shell credentials; there is no sandbox provisioning)",
            ]
        );
        assert!(
            warnings.iter().all(|w| !w.contains("docs/notes")),
            "{warnings:?}"
        );
    }

    #[test]
    fn scope_label_format_validation_matrix() {
        let parse = |scope: &str, source: &str| {
            let raw = format!(
                "base_branch = \"main\"\n[tickets]\nsource = \"{source}\"\nscope_label = {}\n",
                toml::Value::String(scope.to_string())
            );
            Config::from_toml_bytes(raw.as_bytes(), Path::new("autobuild.toml"))
        };
        assert_eq!(TicketsConfig::default().scope_label, None);
        let fifty = "a".repeat(50);
        for ok in ["ab-managed", "Auto Build ✓", fifty.as_str()] {
            for source in ["github", "local"] {
                let cfg = parse(ok, source).unwrap();
                assert_eq!(cfg.tickets.scope_label.as_deref(), Some(ok));
            }
        }
        // Exact `""` is the explicit opt-out (tickets.md §1), for every source.
        for source in ["github", "local"] {
            assert_eq!(parse("", source).unwrap().tickets.scope_label, None);
        }
        let fifty_one = "é".repeat(51);
        for (bad, problem) in [
            ("   ", "trimmed"),
            (" ab", "trimmed"),
            ("ab ", "trimmed"),
            (fifty_one.as_str(), "at most 50"),
            ("a,b", "`,`"),
            ("a\u{7}b", "control"),
        ] {
            // Format rules apply for every source, including local (where it is ignored).
            for source in ["github", "local"] {
                let err = format!("{:#}", parse(bad, source).unwrap_err());
                assert!(err.contains("tickets.scope_label"), "{bad:?}: {err}");
                assert!(err.contains(problem), "{bad:?}: {err}");
            }
        }
    }

    #[test]
    fn scope_label_source_defaults() {
        let scope = |raw: &str| parse_cfg(raw).unwrap().tickets.scope_label;
        // github: omitted → the `autobuild` default; `""` → opt-out; explicit kept verbatim.
        assert_eq!(
            scope("[tickets]\nsource = \"github\"\n").as_deref(),
            Some(DEFAULT_GITHUB_SCOPE_LABEL)
        );
        assert_eq!(DEFAULT_GITHUB_SCOPE_LABEL, "autobuild");
        assert_eq!(
            scope("[tickets]\nsource = \"github\"\nscope_label = \"\"\n"),
            None
        );
        assert_eq!(
            scope("[tickets]\nsource = \"github\"\nscope_label = \"autobuild-v2\"\n").as_deref(),
            Some("autobuild-v2")
        );
        let err = format!(
            "{:#}",
            parse_cfg("[tickets]\nsource = \"github\"\nscope_label = \"   \"\n").unwrap_err()
        );
        assert!(err.contains("tickets.scope_label"), "{err}");
        assert!(err.contains("must be trimmed"), "{err}");
        // local / command (and the default source): omitted or `""` → unset.
        for source in ["local", "command"] {
            let command = if source == "command" {
                "command = [\"bridge\"]\n"
            } else {
                ""
            };
            assert_eq!(
                scope(&format!("[tickets]\nsource = \"{source}\"\n{command}")),
                None
            );
            assert_eq!(
                scope(&format!(
                    "[tickets]\nsource = \"{source}\"\n{command}scope_label = \"\"\n"
                )),
                None
            );
        }
        assert_eq!(scope("base_branch = \"main\"\n"), None);
        assert_eq!(TicketsConfig::default().scope_label, None);
        assert_eq!(Config::default().tickets.scope_label, None);
    }

    #[test]
    fn scope_label_source_defaults_survive_local_layer() {
        let local = "[director]\nmode = \"reactive\"\n";
        let cfg = load_layers(Some("[tickets]\nsource = \"github\"\n"), Some(local)).unwrap();
        assert_eq!(
            cfg.tickets.scope_label.as_deref(),
            Some(DEFAULT_GITHUB_SCOPE_LABEL)
        );
        let cfg = load_layers(
            Some("[tickets]\nsource = \"github\"\nscope_label = \"\"\n"),
            Some(local),
        )
        .unwrap();
        assert_eq!(cfg.tickets.scope_label, None);
        let cfg = load_layers(
            Some("[tickets]\nsource = \"github\"\nscope_label = \"autobuild-v2\"\n"),
            Some(local),
        )
        .unwrap();
        assert_eq!(cfg.tickets.scope_label.as_deref(), Some("autobuild-v2"));
        // No base: the default local source stays unscoped.
        assert_eq!(
            load_layers(None, Some(local)).unwrap().tickets.scope_label,
            None
        );
    }

    #[test]
    fn scope_label_warnings() {
        let warnings = |raw: &str| config_warnings_from_bytes(raw.as_bytes());
        // Known key: no unknown-key warning; github without overlap is silent.
        assert!(warnings("[tickets]\nsource = \"github\"\nscope_label = \"ab\"\n").is_empty());
        // Ignored for local (explicit or defaulted).
        for raw in [
            "[tickets]\nscope_label = \"ab\"\n",
            "[tickets]\nsource = \"local\"\nscope_label = \"ab\"\n",
        ] {
            assert_eq!(
                warnings(raw),
                vec![
                    "tickets.scope_label is ignored with tickets.source = \"local\" (every local ticket is already Autobuild's)"
                ],
                "{raw}"
            );
        }
        // Listed in ready_labels (case-insensitive) for an external source.
        assert_eq!(
            warnings(
                "[tickets]\nsource = \"github\"\nscope_label = \"AB\"\nready_labels = [\"x\", \"ab\"]\n"
            ),
            vec![
                "tickets.scope_label `AB` is also listed in tickets.ready_labels; every in-scope ticket carries it, so that entry is always satisfied"
            ]
        );
        // Explicit opt-out on local: nothing to ignore, so no warning.
        assert!(warnings("[tickets]\nsource = \"local\"\nscope_label = \"\"\n").is_empty());
        assert!(warnings("[tickets]\nscope_label = \"\"\n").is_empty());
        // github's implicit default is the effective scope for the ready_labels check.
        assert_eq!(
            warnings("[tickets]\nsource = \"github\"\nready_labels = [\"autobuild\"]\n"),
            vec![
                "tickets.scope_label `autobuild` (the default for tickets.source = \"github\") is also listed in tickets.ready_labels; every in-scope ticket carries it, so that entry is always satisfied"
            ]
        );
        // Opted out: no scope, so no overlap.
        assert!(
            warnings(
                "[tickets]\nsource = \"github\"\nscope_label = \"\"\nready_labels = [\"autobuild\"]\n"
            )
            .is_empty()
        );
        // A non-string scope_label is a type error, not an omitted key.
        assert!(
            !warnings("[tickets]\nsource = \"github\"\nscope_label = 123\nready_labels = [\"autobuild\"]\n")
                .iter()
                .any(|w| w.contains("also listed in tickets.ready_labels")),
        );
        // A command source does not default.
        assert!(
            warnings("[tickets]\nsource = \"command\"\ncommand = [\"x\"]\nready_labels = [\"autobuild\"]\n")
                .is_empty()
        );
        // Local + ready_labels overlap: only the local warning.
        assert_eq!(
            warnings("[tickets]\nscope_label = \"ab\"\nready_labels = [\"ab\"]\n").len(),
            1
        );
    }

    #[test]
    fn tickets_config_defaults_and_validation() {
        // Direct TicketsConfig::default() check (NB7).
        let def = TicketsConfig::default();
        assert_eq!(def.source, "local");
        assert_eq!(def.command, None);
        assert!(def.create_labels.is_empty());
        assert!(def.ready_labels.is_empty());
        assert_eq!(def.create_assignee, None);
        assert_eq!(def.ready_assignee, None);
        assert!(def.intake_wake);
        assert_eq!(def.poll_interval_seconds, 30);
        assert_eq!(def.github, GitHubTicketsConfig::default());

        // Omitting [tickets] yields exact defaults.
        let omitted =
            Config::from_toml_bytes(b"base_branch = \"main\"\n", Path::new("autobuild.toml"))
                .unwrap();
        assert_eq!(omitted.tickets, TicketsConfig::default());

        // 1.x source = "file" produces targeted upgrade error pointing to upgrade-1x-to-2x.md (B2).
        let file_err = Config::from_toml_bytes(
            b"base_branch = \"main\"\n[tickets]\nsource = \"file\"\n",
            Path::new("autobuild.toml"),
        )
        .unwrap_err();
        let file_msg = file_err.to_string();
        assert!(file_msg.contains("1.x"), "unexpected error: {file_msg}");
        assert!(
            file_msg.contains("\"local\""),
            "unexpected error: {file_msg}"
        );
        assert!(!file_msg.contains("docs/notes"), "{file_msg}");
        assert!(
            file_msg.contains(".agents/skills/ab-guide/references/migrate-1x.md"),
            "unexpected error: {file_msg}"
        );
        assert!(file_msg.contains("ab ticket create"), "{file_msg}");

        // 1.x source = "hosted": self-contained, never a repo-internal docs path.
        let hosted_msg = Config::from_toml_bytes(
            b"base_branch = \"main\"\n[tickets]\nsource = \"hosted\"\n",
            Path::new("autobuild.toml"),
        )
        .unwrap_err()
        .to_string();
        for needle in [
            "tickets.source = \"hosted\" is a 1.x setting",
            "`source = \"local\"`",
            "`source = \"github\"`",
            "ab ticket show <id> --json",
            ".agents/skills/ab-guide/references/migrate-1x.md",
        ] {
            assert!(hosted_msg.contains(needle), "{needle}: {hosted_msg}");
        }
        assert!(!hosted_msg.contains("docs/notes"), "{hosted_msg}");

        // Unknown source rejected.
        assert!(
            Config::from_toml_bytes(
                b"base_branch = \"main\"\n[tickets]\nsource = \"jira\"\n",
                Path::new("autobuild.toml")
            )
            .is_err()
        );

        // source = "command" requires non-empty command[0].
        for bad_cmd in [
            "base_branch = \"main\"\n[tickets]\nsource = \"command\"\n",
            "base_branch = \"main\"\n[tickets]\nsource = \"command\"\ncommand = []\n",
            "base_branch = \"main\"\n[tickets]\nsource = \"command\"\ncommand = [\"   \"]\n",
            "base_branch = \"main\"\n[tickets]\nsource = \"local\"\ncommand = []\n",
        ] {
            assert!(
                Config::from_toml_bytes(bad_cmd.as_bytes(), Path::new("autobuild.toml")).is_err(),
                "expected command validation failure for:\n{bad_cmd}"
            );
        }

        // Valid source = "command" & source = "github".
        let cmd_cfg = Config::from_toml_bytes(
            b"base_branch = \"main\"\n[tickets]\nsource = \"command\"\ncommand = [\"my-adapter\", \"--stdio\"]\npoll_interval_seconds = 5\n",
            Path::new("autobuild.toml"),
        )
        .unwrap();
        assert_eq!(cmd_cfg.tickets.source, "command");
        assert_eq!(cmd_cfg.tickets.poll_interval_seconds, 5);

        // Blank/untrimmed labels, assignees, repo, state_labels, and poll_interval_seconds < 5 rejected.
        for bad_toml in [
            "base_branch = \"main\"\n[tickets]\ncreate_labels = [\"\"]\n",
            "base_branch = \"main\"\n[tickets]\ncreate_labels = [\" autobuild\"]\n",
            "base_branch = \"main\"\n[tickets]\nready_labels = [\"ready \"]\n",
            "base_branch = \"main\"\n[tickets]\ncreate_assignee = \"\"\n",
            "base_branch = \"main\"\n[tickets]\ncreate_assignee = \" alice\"\n",
            "base_branch = \"main\"\n[tickets]\nready_assignee = \"bob \"\n",
            "base_branch = \"main\"\n[tickets.github]\nrepo = \" owner/repo\"\n",
            "base_branch = \"main\"\n[tickets.github]\nstate_labels = { ready = \"\" }\n",
            "base_branch = \"main\"\n[tickets.github]\nstate_labels = { ready = \" ready\" }\n",
            "base_branch = \"main\"\n[tickets]\npoll_interval_seconds = 4\n",
        ] {
            assert!(
                Config::from_toml_bytes(bad_toml.as_bytes(), Path::new("autobuild.toml")).is_err(),
                "expected validation failure for:\n{bad_toml}"
            );
        }

        // Unknown [tickets] and [tickets.github] typos emit generic warnings.
        let typo_warnings = config_warnings_from_bytes(
            b"base_branch = \"main\"\n[tickets]\nunknown_key = true\n[tickets.github]\nunknown_gh = 1\n",
        );
        assert_eq!(
            typo_warnings,
            vec![
                "unknown key `tickets.github.unknown_gh` in autobuild.toml",
                "unknown key `tickets.unknown_key` in autobuild.toml",
            ]
        );
    }

    #[test]
    fn unknown_typo_keys_emit_generic_warnings() {
        let typos = r#"
base_branch = "main"
base_brnch = "typo"

[director]
mod = "reactive"

[runtime]
max_turns = 4

[ui]
prot = 4242

[verify]
comands = ["cargo test"]

[roles.codr]
runner = "claude"

[roles.coder]
runer = "claude"
"#;
        let warnings = config_warnings_from_bytes(typos.as_bytes());
        assert_eq!(
            warnings,
            vec![
                "unknown key `base_brnch` in autobuild.toml",
                "unknown key `director.mod` in autobuild.toml",
                "unknown key `roles.coder.runer` in autobuild.toml",
                "unknown role `roles.codr` in autobuild.toml",
                "unknown key `runtime.max_turns` in autobuild.toml",
                "unknown key `ui.prot` in autobuild.toml",
                "unknown key `verify.comands` in autobuild.toml",
            ]
        );
    }

    #[test]
    fn ui_enabled_deprecation_is_unified_and_not_duplicated() {
        let raw = b"base_branch = \"main\"\n[ui]\nenabled = true\ntui = false\n";
        let warnings = config_warnings_from_bytes(raw);
        assert_eq!(warnings, vec![DEPRECATED_UI_ENABLED_NOTICE.to_string()]);
    }

    #[test]
    fn invalid_utf8_invalid_toml_non_tables_and_missing_file_return_no_warnings() {
        assert!(config_warnings_from_bytes(&[0xff, 0xfe]).is_empty());
        assert!(config_warnings_from_bytes(b"not = [valid toml").is_empty());
        // Non-table values for known table sections must not panic.
        assert!(config_warnings_from_bytes(b"roles = \"bad\"\nverify = 123\n").is_empty());
        // Non-existent path returns empty Vec.
        let missing = Path::new("/nonexistent/autobuild-config-warnings-test-dir");
        assert!(config_warnings(missing).is_empty());
    }

    #[test]
    fn uses_claude_runner_checks_director_default_and_role_overrides() {
        // Default config sets director and roles.default to "claude".
        assert!(Config::default().uses_claude_runner());

        // Explicit non-claude everywhere -> false.
        let non_claude = Config::from_toml_bytes(
            br#"
base_branch = "main"

[director]
runner = "agy"

[roles.default]
runner = "agy"

[roles.plan-reviewer]
runner = "codex"
"#,
            Path::new("autobuild.toml"),
        )
        .unwrap();
        assert!(!non_claude.uses_claude_runner());

        // Explicit non-claude roles.default with omitted [director] -> director defaults to "claude".
        let default_director = Config::from_toml_bytes(
            br#"
base_branch = "main"

[roles.default]
runner = "agy"
"#,
            Path::new("autobuild.toml"),
        )
        .unwrap();
        assert!(default_director.uses_claude_runner());

        // Explicit non-claude director + roles.default, single specialist override = "claude" -> true.
        let role_override = Config::from_toml_bytes(
            br#"
base_branch = "main"

[director]
runner = "agy"

[roles.default]
runner = "agy"

[roles.code-reviewer]
runner = "claude"
"#,
            Path::new("autobuild.toml"),
        )
        .unwrap();
        assert!(role_override.uses_claude_runner());
    }

    #[test]
    fn director_fallback_defaults_parse_bounds_and_runner_validation() {
        let cfg = Config::default();
        assert_eq!(cfg.director.fallback_after_seconds, 600);
        assert_eq!(cfg.director.fallback_cooldown_seconds, 1800);
        assert!(cfg.director.fallback.is_none());
        assert_eq!(cfg.reactive_director_timeout_seconds(), 600);

        let full = Config::from_toml_bytes(
            br#"
base_branch = "main"

[director]
runner = "claude"
fallback_after_seconds = 120
fallback_cooldown_seconds = 900

[director.fallback]
runner = "codex"
model = "gpt-6.1-sol"
args = ["--x", "-y"]
"#,
            Path::new("autobuild.toml"),
        )
        .unwrap();
        let fb = full.director.fallback.clone().unwrap();
        assert_eq!(fb.runner, "codex");
        assert_eq!(fb.model.as_deref(), Some("gpt-6.1-sol"));
        assert_eq!(fb.args, vec!["--x".to_string(), "-y".to_string()]);
        assert_eq!(full.director.fallback_after_seconds, 120);
        assert_eq!(full.director.fallback_cooldown_seconds, 900);
        assert_eq!(full.reactive_director_timeout_seconds(), 120);

        // The liveness deadline is capped by the global turn timeout.
        let mut capped = Config::default();
        capped.runtime.turn_timeout_seconds = 30;
        assert_eq!(capped.reactive_director_timeout_seconds(), 30);

        for bad in [0, MAX_TURN_TIMEOUT_SECONDS + 1] {
            let mut c = Config::default();
            c.director.fallback_after_seconds = bad;
            assert!(c.validate().is_err(), "fallback_after_seconds={bad}");
        }
        for bad in [0, MAX_LEASE_TTL_SECONDS as u64 + 1] {
            let mut c = Config::default();
            c.director.fallback_cooldown_seconds = bad;
            assert!(c.validate().is_err(), "fallback_cooldown_seconds={bad}");
        }
        let mut ok = Config::default();
        ok.director.fallback_after_seconds = MAX_TURN_TIMEOUT_SECONDS;
        ok.director.fallback_cooldown_seconds = MAX_LEASE_TTL_SECONDS as u64;
        ok.validate().unwrap();

        for bad_runner in [
            "bogus",
            "",
            "sh:",
            "sh:   ",
            "cmd:",
            "sh+resume:",
            "cmd+resume:  ",
            "sh+resum:x",
        ] {
            let mut c = Config::default();
            c.director.fallback = Some(DirectorFallbackConfig {
                runner: bad_runner.to_string(),
                ..Default::default()
            });
            assert!(c.validate().is_err(), "fallback runner `{bad_runner}`");
        }
        for good in [
            "claude",
            "codex",
            "agy",
            "sh:echo hi",
            "cmd:/bin/true",
            "sh+resume:echo",
            "cmd+resume:/bin/true",
        ] {
            validate_runner_spec(good).unwrap();
            let mut c = Config::default();
            c.director.fallback = Some(DirectorFallbackConfig {
                runner: good.to_string(),
                ..Default::default()
            });
            c.validate().unwrap();
        }
    }

    #[test]
    fn runner_spec_parse_covers_every_form_and_keeps_payloads_verbatim() {
        use RunnerSpec::*;
        let cases: &[(&str, RunnerSpec)] = &[
            ("claude", Claude),
            ("codex", Codex),
            ("agy", Agy),
            (
                "sh:echo hi",
                Shell {
                    cmd: "echo hi",
                    resume: false,
                },
            ),
            (
                "sh:  echo hi ",
                Shell {
                    cmd: "  echo hi ",
                    resume: false,
                },
            ),
            (
                "sh+resume:echo",
                Shell {
                    cmd: "echo",
                    resume: true,
                },
            ),
            (
                "cmd:/bin/true",
                Exec {
                    path: "/bin/true",
                    resume: false,
                },
            ),
            (
                "cmd+resume: /x y",
                Exec {
                    path: " /x y",
                    resume: true,
                },
            ),
        ];
        for (raw, want) in cases {
            assert_eq!(RunnerSpec::parse(raw).unwrap(), *want, "{raw}");
        }
        assert!(Claude.supports_interactive());
        assert!(Codex.supports_interactive());
        assert!(Agy.supports_interactive());
        assert!(
            !Shell {
                cmd: "x",
                resume: false
            }
            .supports_interactive()
        );
        assert!(
            !Exec {
                path: "x",
                resume: true
            }
            .supports_interactive()
        );

        for bad in [
            "",
            "Claude",
            "sh+resum:x",
            "sh:",
            "sh+resume: ",
            "cmd:\t",
            "cmd+resume:",
        ] {
            assert!(RunnerSpec::parse(bad).is_err(), "{bad:?}");
        }
        let err = RunnerSpec::parse("bogus").unwrap_err().to_string();
        assert!(err.contains(RUNNER_SPEC_FORMS), "{err}");
        assert!(err.contains("sh+resume:<cmd>") && err.contains("cmd+resume:<path>"));
    }

    #[test]
    fn director_fallback_keys_do_not_warn_but_unknown_fallback_keys_do() {
        let raw = br#"
base_branch = "main"

[director]
runner = "claude"
fallback_after_seconds = 600
fallback_cooldown_seconds = 1800

[director.fallback]
runner = "codex"
model = "m"
args = []
bogus = 1
"#;
        let warnings = config_warnings_from_bytes(raw);
        assert_eq!(
            warnings,
            vec!["unknown key `director.fallback.bogus` in autobuild.toml".to_string()]
        );
    }

    #[test]
    fn uses_claude_runner_considers_director_fallback() {
        let cfg = Config::from_toml_bytes(
            br#"
base_branch = "main"

[director]
runner = "agy"

[director.fallback]
runner = "claude"

[roles.default]
runner = "agy"

[roles.plan-reviewer]
runner = "codex"

[roles.code-reviewer]
runner = "codex"
"#,
            Path::new("autobuild.toml"),
        )
        .unwrap();
        assert!(cfg.uses_claude_runner());
    }

    #[test]
    fn director_health_check_interval_defaults_parses_and_bounds() {
        assert_eq!(
            Config::default().director.health_check_interval_seconds,
            DEFAULT_HEALTH_CHECK_INTERVAL_SECONDS
        );
        assert_eq!(DEFAULT_HEALTH_CHECK_INTERVAL_SECONDS, 1800);

        let raw = br#"
base_branch = "main"

[director]
health_check_interval_seconds = 60
"#;
        let cfg = Config::from_toml_bytes(raw, Path::new("autobuild.toml")).unwrap();
        assert_eq!(cfg.director.health_check_interval_seconds, 60);
        assert!(config_warnings_from_bytes(raw).is_empty());

        let mut zero = Config::default();
        zero.director.health_check_interval_seconds = 0;
        zero.validate().unwrap();
        let mut max = Config::default();
        max.director.health_check_interval_seconds = MAX_LEASE_TTL_SECONDS as u64;
        max.validate().unwrap();
        for bad in [MAX_LEASE_TTL_SECONDS as u64 + 1, u64::MAX] {
            let mut c = Config::default();
            c.director.health_check_interval_seconds = bad;
            let err = c.validate().unwrap_err();
            assert!(
                format!("{err:#}").contains("health_check_interval_seconds"),
                "{err:#}"
            );
        }

        let template = Config::default_toml("main", &[]);
        assert!(template.contains("# health_check_interval_seconds = 1800"));
    }

    #[test]
    fn default_toml_parses_cleanly_with_commented_fallback_example() {
        let raw = Config::default_toml("main", &["cargo test"]);
        let cfg = load_starter(&raw);
        assert!(
            cfg.roster
                .unwrap()
                .get("project-lead")
                .unwrap()
                .project_lead
                .as_ref()
                .unwrap()
                .fallback
                .is_none()
        );
        assert!(config_warnings_from_bytes(raw.as_bytes()).is_empty());
        let enabled = load_starter(
            &raw.replace(
                "# [roles.project-lead.fallback]",
                "[roles.project-lead.fallback]",
            )
            .replace("# runner =", "runner ="),
        );
        assert_eq!(
            enabled
                .roster
                .unwrap()
                .get("project-lead")
                .unwrap()
                .project_lead
                .as_ref()
                .unwrap()
                .fallback
                .as_ref()
                .unwrap()
                .runner,
            "codex"
        );
    }

    fn parse_cfg(raw: &str) -> Result<Config> {
        Config::from_toml_bytes(raw.as_bytes(), Path::new("autobuild.toml"))
    }

    #[test]
    fn forge_defaults_when_section_omitted() {
        let cfg = parse_cfg("base_branch = \"main\"\n").unwrap();
        assert_eq!(cfg.forge, ForgeConfig::default());
        assert_eq!(cfg.forge.provider, "local");
        assert!(!cfg.forge.is_enabled());
        assert_eq!(cfg.forge.merge_policy, "director");
        assert_eq!(cfg.forge.poll_interval_seconds, 30);
        assert_eq!(cfg.forge.github.merge_method, "auto");
        assert!(!cfg.forge.github.auto_merge);
        assert!(cfg.forge.github.delete_branch_on_merge);
        assert!(cfg.forge.github.ignore_bot_comments);
        // The default template stays free of `[forge]` (backward compatible), for both layouts.
        assert!(!Config::default_toml("main", &[]).contains("[forge]"));
        let personal = Config::default_toml_for(LayoutKind::Personal, "main", &[]);
        assert!(!personal.contains("[forge]") && !personal.contains("[tickets]"));
        assert!(personal.contains("Personal setup: Git ignores this file"));
        assert!(!Config::default_toml("main", &[]).contains("Personal setup"));
        let cfg = load_starter(&personal);
        assert_eq!(cfg.forge, ForgeConfig::default());
        assert!(config_warnings_from_bytes(personal.as_bytes()).is_empty());
    }

    #[test]
    fn forge_validation_matrix() {
        let ok = [
            "[forge]\nprovider = \"local\"\n",
            "[forge]\nprovider = \"github\"\n",
            "[forge]\nprovider = \"github\"\ncommand = [\"custom\", \"--x\"]\n",
            "[forge]\nprovider = \"command\"\ncommand = [\"bridge\"]\nmerge_policy = \"human\"\npoll_interval_seconds = 5\n",
            "[forge]\nprovider = \"github\"\n[forge.github]\nmerge_method = \"rebase\"\nrepo = \"o/r\"\n",
        ];
        for raw in ok {
            parse_cfg(raw).unwrap_or_else(|e| panic!("{raw}: {e:#}"));
        }
        let bad = [
            ("[forge]\nprovider = \"gitlab\"\n", "forge.provider"),
            (
                "[forge]\nprovider = \"command\"\n",
                "forge.command is required",
            ),
            (
                "[forge]\nprovider = \"github\"\ncommand = []\n",
                "forge.command must contain",
            ),
            (
                "[forge]\nprovider = \"github\"\ncommand = [\" \"]\n",
                "forge.command must contain",
            ),
            ("[forge]\nmerge_policy = \"anyone\"\n", "forge.merge_policy"),
            (
                "[forge]\npoll_interval_seconds = 4\n",
                "forge.poll_interval_seconds must be >= 5",
            ),
            (
                "[forge.github]\nmerge_method = \"fast\"\n",
                "forge.github.merge_method",
            ),
            ("[forge.github]\nrepo = \" o/r\"\n", "forge.github.repo"),
        ];
        for (raw, needle) in bad {
            let err = format!("{:#}", parse_cfg(raw).unwrap_err());
            assert!(err.contains(needle), "{raw}: {err}");
            assert!(err.contains("autobuild.toml: forge."), "{raw}: {err}");
        }
    }

    #[test]
    fn github_repo_slugs_validated_before_adapter() {
        for (section, key) in [
            ("tickets.github", "tickets.github.repo"),
            ("forge.github", "forge.github.repo"),
        ] {
            let cfg = |repo: &str| parse_cfg(&format!("[{section}]\nrepo = {repo:?}\n"));
            for (repo, problem) in [
                ("o", "missing `/`"),
                ("a/b/c", "more than one `/`"),
                ("o_x/n", "invalid owner"),
                ("o/..", "name cannot be `.` or `..`"),
                ("o/n!", "invalid name"),
            ] {
                let err = format!("{:#}", cfg(repo).unwrap_err());
                assert!(err.contains(key), "{repo}: {err}");
                assert!(err.contains(problem), "{repo}: {err}");
                assert!(err.contains("is not a valid `owner/name`"), "{repo}: {err}");
            }
            for repo in ["o/r", "o/r.git", "my-org/re.po_x"] {
                cfg(repo).unwrap_or_else(|e| panic!("{key}={repo}: {e:#}"));
            }
        }
    }

    #[test]
    fn github_repo_errors_never_echo_value() {
        for (section, key) in [
            ("tickets.github", "tickets.github.repo"),
            ("forge.github", "forge.github.repo"),
        ] {
            for repo in [
                "ghp_Zq9SECRETzq9",
                "o/Zq9SECRETzq9!",
                "a/b/Zq9SECRETzq9",
                " Zq9SECRETzq9/x",
                "",
            ] {
                let raw = format!("[{section}]\nrepo = {repo:?}\n");
                let err = format!("{:#}", parse_cfg(&raw).unwrap_err());
                assert!(!err.contains("Zq9SECRETzq9"), "{key}={repo:?}: {err}");
                assert!(err.contains(key), "{key}={repo:?}: {err}");
                assert!(err.contains("owner/name"), "{key}={repo:?}: {err}");
            }
        }
    }

    #[test]
    fn forge_unknown_key_warnings() {
        let raw = "[forge]\nprovider = \"github\"\nrepo = \"o/r\"\nbogus = 1\n[forge.github]\nmerge_method = \"auto\"\nwat = true\n";
        let warnings = config_warnings_from_bytes(raw.as_bytes());
        assert_eq!(
            warnings,
            vec![
                "unknown key `forge.bogus` in autobuild.toml".to_string(),
                "unknown key `forge.github.wat` in autobuild.toml".to_string(),
                "unknown key `forge.repo` in autobuild.toml; use `[forge.github].repo`".to_string(),
            ]
        );
        let clean = "[forge]\nprovider = \"local\"\nmerge_policy = \"human\"\npoll_interval_seconds = 9\ncommand = [\"x\"]\n[forge.github]\nrepo = \"o/r\"\nmerge_method = \"merge\"\nauto_merge = true\ndelete_branch_on_merge = false\nignore_bot_comments = false\n";
        assert!(config_warnings_from_bytes(clean.as_bytes()).is_empty());
    }

    #[test]
    fn forge_config_toml_round_trip() {
        let cfg = Config {
            forge: ForgeConfig {
                provider: "command".to_string(),
                command: Some(vec!["bridge".to_string(), "--port".to_string()]),
                merge_policy: "human".to_string(),
                poll_interval_seconds: 60,
                github: GitHubForgeConfig {
                    repo: Some("o/r".to_string()),
                    merge_method: "squash".to_string(),
                    auto_merge: true,
                    delete_branch_on_merge: false,
                    ignore_bot_comments: false,
                },
            },
            ..Config::default()
        };
        let raw = toml::to_string(&cfg).unwrap();
        let back = parse_cfg(&raw).unwrap();
        assert_eq!(back.forge, cfg.forge);
    }

    // ---- Local overrides (`.autobuild/local.toml`) ----------------------------------------

    fn layers(base: Option<&str>, local: Option<&str>) -> ConfigSources {
        ConfigSources {
            base: base.map(|b| b.as_bytes().to_vec()),
            local: local.map(|l| l.as_bytes().to_vec()),
            ..ConfigSources::default()
        }
    }

    fn load_layers(base: Option<&str>, local: Option<&str>) -> Result<Config> {
        Config::from_sources(&layers(base, local))
    }

    fn local_err(base: Option<&str>, local: &str) -> String {
        format!(
            "{:#}",
            load_layers(base, Some(local)).expect_err("local layer should be rejected")
        )
    }

    /// Every config struct as a full literal, never `..Default::default()`: adding a field to any
    /// config struct fails to compile here until it is listed, and `key_policy_covers_exact_schema`
    /// then fails until `CONFIG_KEY_RULES` classifies it (a `Local` key also belongs in the
    /// docs/design/runtime.md §6 allowed list). Every `Option` is `Some`, every `Vec`/map is
    /// non-empty, and the value set is valid.
    fn exhaustive_config() -> Config {
        Config {
            roster: None,
            intake_responder: Some("director".into()),
            base_branch: "trunk".to_string(),
            director: DirectorConfig {
                mode: DirectorMode::Interactive,
                runner: "codex".to_string(),
                model: Some("director-model".to_string()),
                args: vec!["--director".to_string()],
                fallback: Some(DirectorFallbackConfig {
                    runner: "claude".to_string(),
                    model: Some("fallback-model".to_string()),
                    args: vec!["--fallback".to_string()],
                }),
                fallback_after_seconds: 60,
                fallback_cooldown_seconds: 120,
                health_check_interval_seconds: 0,
            },
            runtime: RuntimeConfig {
                max_concurrent_turns: 2,
                default_turns_budget: 10,
                review_turns_interval: 5,
                turn_timeout_seconds: 100,
                poll_interval_ms: 50,
                lease_ttl_seconds: 200,
                resume_interrupted: false,
                max_resume_chain: 1,
            },
            ui: UiConfig { tui: false },
            tickets: TicketsConfig {
                namespace: Some("demo".into()),
                project_lead: Some("director".into()),
                source: "github".to_string(),
                command: Some(vec!["tickets-adapter".to_string()]),
                scope_label: Some("autobuild".to_string()),
                create_labels: vec!["created".to_string()],
                ready_labels: vec!["groomed".to_string()],
                create_assignee: Some("me".to_string()),
                ready_assignee: Some("me".to_string()),
                ready_assignee_resolved: false,
                intake_wake: false,
                poll_interval_seconds: 60,
                github: GitHubTicketsConfig {
                    repo: Some("owner/tickets".to_string()),
                    state_labels: BTreeMap::from([(
                        "ready".to_string(),
                        "status:ready".to_string(),
                    )]),
                },
                linear: LinearTicketsConfig {
                    team_key: Some("ENG".to_string()),
                    state_map: BTreeMap::from([("ready".to_string(), "Todo".to_string())]),
                },
            },
            forge: ForgeConfig {
                provider: "github".to_string(),
                command: Some(vec!["forge-adapter".to_string()]),
                merge_policy: "human".to_string(),
                poll_interval_seconds: 45,
                github: GitHubForgeConfig {
                    repo: Some("owner/forge".to_string()),
                    merge_method: "squash".to_string(),
                    auto_merge: true,
                    delete_branch_on_merge: false,
                    ignore_bot_comments: false,
                },
            },
            commands: CommandsConfig {
                setup: Some("make setup".to_string()),
            },
            verify: VerifyConfig {
                command: Some("make check".to_string()),
                commands: vec!["make test".to_string()],
            },
            roles: BTreeMap::from([
                (
                    "audit".into(),
                    RoleConfig {
                        runner: Some("agy".into()),
                        model: Some("role-model".into()),
                        args: Some(vec!["--role".into()]),
                        kind: Some(RoleKind::Reactive),
                        description: Some("Audit".into()),
                        skill: Some("audit".into()),
                        prompt: Some("Inspect".into()),
                        write_access: None,
                        allow: Some(vec!["builds".into()]),
                        max_turns_per_hour: Some(20),
                        enabled: Some(true),
                    },
                ),
                (
                    "writer".into(),
                    RoleConfig {
                        runner: None,
                        model: None,
                        args: None,
                        kind: Some(RoleKind::Specialist),
                        description: None,
                        skill: None,
                        prompt: Some("Write".into()),
                        write_access: Some(true),
                        allow: None,
                        max_turns_per_hour: None,
                        enabled: None,
                    },
                ),
            ]),

            schedules: BTreeMap::from([(
                "daily".into(),
                ScheduleConfig {
                    cron: Some("@daily".into()),
                    channel: Some("general".into()),
                    message: Some("hello".into()),
                    timezone: Some("UTC".into()),
                    missed: MissedPolicy::Each,
                    enabled: true,
                },
            )]),
            channels: BTreeMap::from([(
                "feedback".into(),
                ChannelConfig {
                    description: Some("Feedback".into()),
                    responder: Some("director".into()),
                    enabled: true,
                },
            )]),
            hooks: BTreeMap::from([(
                "notify".to_string(),
                HookConfig {
                    command: Some("./notify.sh".to_string()),
                    events: Some(vec!["build.*".to_string()]),
                    timeout_seconds: 9,
                    enabled: false,
                },
            )]),
            updates: UpdatesConfig {
                check: false,
                check_interval_seconds: 300,
            },
        }
    }

    /// Map-key slots normalized to `*` when comparing schema paths with rule paths.
    const MAP_KEY_SLOTS: &[&[&str]] = &[
        &["roles"],
        &["tickets", "github", "state_labels"],
        &["tickets", "linear", "state_map"],
        &["hooks"],
        &["channels"],
        &["schedules"],
    ];

    /// Leaf paths (real segments) and values of a serialized table; arrays are leaf values.
    fn schema_leaves(
        table: &toml::Table,
        path: &mut Vec<String>,
        out: &mut Vec<(Vec<String>, toml::Value)>,
    ) {
        for (key, value) in table {
            path.push(key.clone());
            match value {
                toml::Value::Table(sub) => schema_leaves(sub, path, out),
                other => out.push((path.clone(), other.clone())),
            }
            path.pop();
        }
    }

    fn normalize_schema_path(path: &[String]) -> Vec<String> {
        let mut out: Vec<String> = path.to_vec();
        for slot in MAP_KEY_SLOTS {
            if out.len() > slot.len() && slot.iter().zip(&out).all(|(a, b)| *a == b.as_str()) {
                out[slot.len()] = "*".to_string();
            }
        }
        out
    }

    fn rule_path_strings(path: &[Seg]) -> Vec<String> {
        path.iter()
            .map(|seg| match seg {
                Seg::Key(key) => (*key).to_string(),
                Seg::AnyKey => "*".to_string(),
            })
            .collect()
    }

    fn exhaustive_leaves() -> Vec<(Vec<String>, toml::Value)> {
        let toml::Value::Table(table) = toml::Value::try_from(exhaustive_config()).unwrap() else {
            panic!("config serializes to a table");
        };
        let mut leaves = Vec::new();
        schema_leaves(&table, &mut Vec::new(), &mut leaves);
        leaves
    }

    /// Exhaustive-config leaves (with real map keys) whose rule has `layer`.
    fn leaves_with_layer(layer: KeyLayer) -> Vec<(Vec<String>, toml::Value)> {
        exhaustive_leaves()
            .into_iter()
            .filter(|(path, _)| {
                CONFIG_KEY_RULES
                    .iter()
                    .any(|r| r.layer == layer && rule_matches(r.path, path))
            })
            .collect()
    }

    fn toml_for_leaves(leaves: &[(Vec<String>, toml::Value)]) -> String {
        let mut table = toml::Table::new();
        for (path, value) in leaves {
            merge_tables(&mut table, nest_value(path, value.clone()));
        }
        toml::to_string(&table).unwrap()
    }

    #[test]
    fn local_missing_is_identical_to_base_only() {
        let bases = [
            "",
            "base_branch = \"trunk\"\n[runtime]\nmax_concurrent_turns = 2\n[roles.coder]\nrunner = \"codex\"\n",
            "[ui]\nweb = true\nfrobnicate = 1\n",
        ];
        for base in bases {
            let layered = load_layers(Some(base), None).unwrap();
            assert_eq!(layered, parse_cfg(base).unwrap());
            assert_eq!(
                config_warnings_from_sources(&layers(Some(base), None)),
                config_warnings_from_bytes(base.as_bytes())
            );
        }
        let bad = "[runtime]\nmax_concurrent_turns = 0\n";
        assert_eq!(
            format!("{:#}", load_layers(Some(bad), None).unwrap_err()),
            format!("{:#}", parse_cfg(bad).unwrap_err())
        );
        assert_eq!(load_layers(None, None).unwrap(), Config::default());
        assert!(config_warnings_from_sources(&layers(None, None)).is_empty());
        // An empty local file is a no-op.
        let base = bases[1];
        assert_eq!(
            load_layers(Some(base), Some("")).unwrap(),
            parse_cfg(base).unwrap()
        );
    }

    #[test]
    fn local_recursive_table_merge() {
        let base = r#"
[director]
runner = "codex"
model = "dm"
fallback_after_seconds = 300

[director.fallback]
runner = "claude"
model = "fm"
args = ["--fb"]

[roles.default]
runner = "claude"
model = "base-model"
"#;
        let local = r#"
[director]
model = "local-dm"

[director.fallback]
model = "local-fm"

[roles.coder]
runner = "codex"
"#;
        let cfg = load_layers(Some(base), Some(local)).unwrap();
        assert_eq!(cfg.director.runner, "codex");
        assert_eq!(cfg.director.model.as_deref(), Some("local-dm"));
        assert_eq!(cfg.director.fallback_after_seconds, 300);
        let fb = cfg.director.fallback.as_ref().unwrap();
        assert_eq!(fb.runner, "claude");
        assert_eq!(fb.model.as_deref(), Some("local-fm"));
        assert_eq!(fb.args, vec!["--fb"]);
        let default = cfg.roles.get("default").unwrap();
        assert_eq!(default.runner.as_deref(), Some("claude"));
        assert_eq!(default.model.as_deref(), Some("base-model"));
        let coder = cfg.resolve_role("coder");
        assert_eq!(coder.runner, "codex");
        assert_eq!(coder.model.as_deref(), Some("base-model"));
    }

    #[test]
    fn local_partial_fallback_inherits_base_runner() {
        // The overlay type-check must not run semantic validation: a model-only local
        // `[director.fallback]` is valid once merged over a base `fallback.runner`.
        let base = "[director.fallback]\nrunner = \"codex\"\n";
        let cfg = load_layers(Some(base), Some("[director.fallback]\nmodel = \"m\"\n")).unwrap();
        let fb = cfg.director.fallback.unwrap();
        assert_eq!(fb.runner, "codex");
        assert_eq!(fb.model.as_deref(), Some("m"));

        // Without a base fallback the merged partial fallback fails validation, attributed to local.
        let err = local_err(None, "[director.fallback]\nmodel = \"m\"\n");
        assert!(
            err.contains(".autobuild/local.toml: director.fallback.runner is invalid"),
            "{err}"
        );
        let err = local_err(Some(base), "[director.fallback]\nrunner = \"bogus:\"\n");
        assert!(
            err.contains(".autobuild/local.toml: director.fallback.runner is invalid"),
            "{err}"
        );
    }

    #[test]
    fn local_scalars_and_arrays_replace_whole() {
        let base = "[roles.default]\nrunner = \"claude\"\nargs = [\"x\", \"y\"]\n[runtime]\nmax_concurrent_turns = 6\n[tickets]\nintake_wake = true\n";
        let local = "[roles.default]\nargs = [\"z\"]\n[runtime]\nmax_concurrent_turns = 2\n[tickets]\nintake_wake = false\n";
        let cfg = load_layers(Some(base), Some(local)).unwrap();
        assert_eq!(
            cfg.roles["default"].args.as_deref(),
            Some(&["z".to_string()][..])
        );
        assert_eq!(cfg.roles["default"].runner.as_deref(), Some("claude"));
        assert_eq!(cfg.runtime.max_concurrent_turns, 2);
        assert!(!cfg.tickets.intake_wake);
        let cfg = load_layers(Some(base), Some("[roles.default]\nargs = []\n")).unwrap();
        assert_eq!(cfg.roles["default"].args.as_deref(), Some(&[][..]));
    }

    #[test]
    fn local_committed_keys_rejected() {
        let committed = leaves_with_layer(KeyLayer::Committed);
        let rendered: Vec<String> = committed.iter().map(|(p, _)| render_key_path(p)).collect();
        for must in [
            "forge.merge_policy",
            "tickets.github.state_labels.ready",
            "base_branch",
        ] {
            assert!(
                rendered.iter().any(|r| r == must),
                "{must} missing: {rendered:?}"
            );
        }
        for (path, value) in &committed {
            let local = toml_for_leaves(&[(path.clone(), value.clone())]);
            let err = local_err(None, &local);
            let key = render_key_path(path);
            assert!(
                err.contains(&format!(
                    ".autobuild/local.toml: `{key}` can only be set in autobuild.toml"
                )),
                "{key}: {err}"
            );
        }
        // Every violation is reported together, sorted by path, with the allowed list last.
        let err = local_err(None, &toml_for_leaves(&committed));
        let lines: Vec<&str> = err.lines().collect();
        assert_eq!(lines.len(), committed.len() + 1, "{err}");
        let mut sorted = rendered.clone();
        sorted.sort();
        for (line, key) in lines.iter().zip(&sorted) {
            assert!(line.contains(&format!("`{key}`")), "{line} vs {key}");
        }
        assert!(
            lines
                .last()
                .unwrap()
                .starts_with("allowed in .autobuild/local.toml: ")
        );
    }

    #[test]
    fn local_allowed_keys_accepted() {
        let local_leaves = leaves_with_layer(KeyLayer::Local);
        let rule_count = CONFIG_KEY_RULES
            .iter()
            .filter(|r| r.layer == KeyLayer::Local)
            .count();
        assert_eq!(
            local_leaves
                .iter()
                .map(|(p, _)| normalize_schema_path(p))
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            rule_count
        );
        let cfg = load_layers(Some(""), Some(&toml_for_leaves(&local_leaves))).unwrap();
        let exhaustive = exhaustive_config();
        assert_eq!(cfg.director, exhaustive.director);
        assert_eq!(cfg.runtime, exhaustive.runtime);
        assert_eq!(cfg.ui, exhaustive.ui);
        assert_eq!(cfg.roles, exhaustive.roles);
        assert_eq!(
            cfg.tickets.ready_assignee,
            exhaustive.tickets.ready_assignee
        );
        assert_eq!(
            cfg.tickets.create_assignee,
            exhaustive.tickets.create_assignee
        );
        assert_eq!(cfg.tickets.intake_wake, exhaustive.tickets.intake_wake);
        assert_eq!(
            cfg.tickets.poll_interval_seconds,
            exhaustive.tickets.poll_interval_seconds
        );
        assert_eq!(
            cfg.forge.poll_interval_seconds,
            exhaustive.forge.poll_interval_seconds
        );
        // Committed settings keep their base values.
        assert_eq!(cfg.forge.merge_policy, "director");
        assert_eq!(cfg.tickets.source, "local");
        assert_eq!(cfg.base_branch, "main");
        // The allowed line names every Local rule.
        let line = allowed_local_keys_line(CONFIG_KEY_RULES);
        for must in [
            "director.{mode,runner,model,args,fallback_after_seconds,fallback_cooldown_seconds,health_check_interval_seconds}",
            "director.fallback.{runner,model,args}",
            "ui.tui",
            "roles.<name>.{runner,model,args,kind,description,skill,prompt,write_access,allow,max_turns_per_hour,enabled}",
            "forge.poll_interval_seconds",
            "updates.{check,check_interval_seconds}",
        ] {
            assert!(line.contains(must), "{must} not in {line}");
        }
    }

    #[test]
    fn local_unrecognized_keys_rejected() {
        for (local, key) in [
            ("[runtime]\ntypo = 1\n", "runtime.typo"),
            ("[roles.coder]\ntypo = 1\n", "roles.coder.typo"),
            ("[director.fallback]\ntypo = 1\n", "director.fallback.typo"),
            ("frobnicate = 1\n", "frobnicate"),
            ("[frobnicate]\n", "frobnicate"),
        ] {
            let err = local_err(None, local);
            assert!(
                err.contains(&format!(
                    ".autobuild/local.toml: `{key}` is not a setting .autobuild/local.toml accepts"
                )),
                "{key}: {err}"
            );
            assert!(err.contains("(see docs/design/runtime.md §6)"), "{err}");
        }
        let err = local_err(None, "director = 5\n");
        assert!(
            err.contains(".autobuild/local.toml: `director` must be a table"),
            "{err}"
        );
        let err = local_err(None, "[roles]\ncoder = \"codex\"\n");
        assert!(
            err.contains(".autobuild/local.toml: `roles.coder` must be a table"),
            "{err}"
        );
    }

    #[test]
    fn local_quoted_dotted_keys_do_not_masquerade() {
        for (local, key) in [
            (
                "\"tickets.ready_assignee\" = \"me\"\n",
                "`\"tickets.ready_assignee\"`",
            ),
            (
                "[tickets]\n\"github.repo\" = \"o/n\"\n",
                "`tickets.\"github.repo\"`",
            ),
            (
                "[runtime]\n\"max_concurrent_turns.x\" = 1\n",
                "`runtime.\"max_concurrent_turns.x\"`",
            ),
        ] {
            let err = local_err(None, local);
            assert!(
                err.contains(&format!(
                    "{key} is not a setting .autobuild/local.toml accepts"
                )),
                "{key}: {err}"
            );
        }
        let cfg = load_layers(None, Some("tickets.ready_assignee = \"me\"\n")).unwrap();
        assert_eq!(cfg.tickets.ready_assignee.as_deref(), Some("me"));
    }

    #[test]
    fn local_1x_keys_get_hints() {
        for (local, key, hint) in [
            (
                "capacity = 3\n",
                "capacity",
                "(1.x; use `[runtime].max_concurrent_turns`)",
            ),
            (
                "ticketScanIntervalSeconds = 30\n",
                "ticketScanIntervalSeconds",
                "(1.x; use `[tickets].poll_interval_seconds`)",
            ),
            (
                "[accounts]\nx = 1\n",
                "accounts.x",
                "(1.x `[accounts]`; unused in 2.0, remove it)",
            ),
            (
                "[operator.a]\nb = 1\n",
                "operator.a.b",
                "(1.x `[operator]`; unused in 2.0, remove it)",
            ),
            (
                "[upgrade]\nchannel = \"beta\"\n",
                "upgrade.channel",
                "(1.x `[upgrade]`; unused in 2.0, remove it)",
            ),
            (
                "[roles.coder]\nalternates = []\n",
                "roles.coder.alternates",
                ROLE_ALTERNATES_1X_HINT,
            ),
            (
                "[roles.coder]\nruntime = \"claude\"\n",
                "roles.coder.runtime",
                ROLE_RUNTIME_1X_HINT,
            ),
        ] {
            let err = local_err(None, local);
            let line = err
                .lines()
                .find(|l| l.contains(&format!("`{key}`")))
                .unwrap_or_else(|| panic!("{key} not reported: {err}"));
            assert!(
                line.contains("is not a setting .autobuild/local.toml accepts"),
                "{line}"
            );
            assert!(line.contains(hint), "{line}");
        }
    }

    #[test]
    fn local_errors_name_local_file() {
        let err = local_err(Some(""), "[runtime]\nmax_concurrent_turns = 0\n");
        assert!(
            err.contains(".autobuild/local.toml: runtime.max_concurrent_turns must be >= 1"),
            "{err}"
        );
        let base_err = format!(
            "{:#}",
            load_layers(Some("[runtime]\nmax_concurrent_turns = 0\n"), Some("")).unwrap_err()
        );
        assert!(
            base_err.contains("autobuild.toml: runtime.max_concurrent_turns must be >= 1")
                && !base_err.contains("local.toml"),
            "{base_err}"
        );
        // A broken base is attributed to the base even when local is valid.
        let base_err = format!(
            "{:#}",
            load_layers(
                Some("[forge]\nprovider = \"bogus\"\n"),
                Some("[ui]\ntui = false\n")
            )
            .unwrap_err()
        );
        assert!(
            base_err.starts_with("autobuild.toml: forge.provider"),
            "{base_err}"
        );

        let err = local_err(None, "[forge]\npoll_interval_seconds = 1\n");
        assert!(
            err.contains(".autobuild/local.toml: forge.poll_interval_seconds must be >= 5"),
            "{err}"
        );
        for (local, key) in [
            (
                "[runtime]\nmax_concurrent_turns = \"two\"\n",
                "runtime.max_concurrent_turns",
            ),
            ("[ui]\ntui = 1\n", "ui.tui"),
            ("[roles.coder]\nargs = \"x\"\n", "roles.coder.args"),
            ("[director.fallback]\nargs = 3\n", "director.fallback.args"),
        ] {
            let err = local_err(None, local);
            assert!(
                err.starts_with(&format!(
                    ".autobuild/local.toml: invalid value for `{key}`: "
                )),
                "{key}: {err}"
            );
        }
        let err = local_err(None, "[runtime\n");
        assert!(
            err.starts_with("failed to parse .autobuild/local.toml: "),
            "{err}"
        );
        let err = format!(
            "{:#}",
            Config::from_sources(&ConfigSources {
                base: None,
                local: Some(vec![0xff, 0xfe]),
                ..ConfigSources::default()
            })
            .unwrap_err()
        );
        assert!(
            err.starts_with("failed to parse .autobuild/local.toml: invalid UTF-8"),
            "{err}"
        );
    }

    #[test]
    fn local_inert_warn_with_attribution() {
        let base = "[roles.default]\nrunner = \"claude\"\n[ui]\nweb = true\n";
        let local = r#"
[roles.foo]
runner = "codex"

[roles.plan-review]
runner = "codex"

[ui]
web = true
enabled = true
"#;
        let src = layers(Some(base), Some(local));
        let cfg = Config::from_sources(&src).unwrap();
        // Inert `[ui]` keys never reach the effective config...
        assert_eq!(cfg.ui, UiConfig::default());
        assert_eq!(cfg, {
            let mut expected = parse_cfg(base).unwrap();
            for role in ["foo", "plan-review"] {
                expected.roles.insert(
                    role.to_string(),
                    RoleConfig {
                        runner: Some("codex".to_string()),
                        model: None,
                        args: None,
                        ..Default::default()
                    },
                );
            }
            expected
        });
        // ...while unknown role entries are accepted map slots and retained.
        assert_eq!(cfg.resolve_role("foo").runner, "codex");

        let warnings = config_warnings_from_sources(&src);
        let base_warnings = config_warnings_from_bytes(base.as_bytes());
        assert_eq!(base_warnings, vec![removed_web_ui_key_notice("web")]);
        assert_eq!(&warnings[..base_warnings.len()], &base_warnings[..]);
        let local_warnings = &warnings[base_warnings.len()..];
        assert_eq!(local_warnings.len(), 4, "{local_warnings:#?}");
        for warning in local_warnings {
            assert!(warning.contains(".autobuild/local.toml"), "{warning}");
            assert!(!warning.contains("in autobuild.toml"), "{warning}");
        }
        for must in [
            "unknown role `roles.foo` in .autobuild/local.toml",
            "unknown role `roles.plan-review` in .autobuild/local.toml (1.x); use `[roles.plan-reviewer]`",
            "remove it from .autobuild/local.toml",
            "(in .autobuild/local.toml)",
        ] {
            assert!(
                local_warnings.iter().any(|w| w.contains(must)),
                "{must}: {local_warnings:#?}"
            );
        }
    }

    #[test]
    fn load_reads_local_from_state_dir() {
        let tmp = tempfile::TempDir::new().unwrap();
        fs::write(
            tmp.path().join(CONFIG_FILE),
            "[runtime]\nmax_concurrent_turns = 6\n",
        )
        .unwrap();
        assert_eq!(
            Config::load(tmp.path())
                .unwrap()
                .runtime
                .max_concurrent_turns,
            6
        );
        fs::create_dir_all(state_dir(tmp.path())).unwrap();
        assert_eq!(
            local_config_path(tmp.path()),
            tmp.path().join(".autobuild").join("local.toml")
        );
        fs::write(
            local_config_path(tmp.path()),
            "[runtime]\nmax_concurrent_turns = 2\n[roles.foo]\nrunner = \"codex\"\n",
        )
        .unwrap();
        assert_eq!(
            Config::load(tmp.path())
                .unwrap()
                .runtime
                .max_concurrent_turns,
            2
        );
        assert_eq!(
            config_warnings(tmp.path()),
            vec!["unknown role `roles.foo` in .autobuild/local.toml".to_string()]
        );
        // Local without a base file layers over the defaults.
        fs::remove_file(tmp.path().join(CONFIG_FILE)).unwrap();
        assert_eq!(
            Config::load(tmp.path())
                .unwrap()
                .runtime
                .max_concurrent_turns,
            2
        );
        // A directory at local.toml is a read error naming the path.
        fs::remove_file(local_config_path(tmp.path())).unwrap();
        fs::create_dir(local_config_path(tmp.path())).unwrap();
        let err = format!("{:#}", Config::load(tmp.path()).unwrap_err());
        assert!(
            err.contains("failed to read") && err.contains(".autobuild/local.toml"),
            "{err}"
        );
        assert!(config_warnings(tmp.path()).is_empty());
    }

    #[test]
    fn key_policy_covers_exact_schema() {
        let schema: std::collections::BTreeSet<Vec<String>> = exhaustive_leaves()
            .iter()
            .map(|(path, _)| normalize_schema_path(path))
            .collect();
        let classified: std::collections::BTreeSet<Vec<String>> = CONFIG_KEY_RULES
            .iter()
            .filter(|r| matches!(r.layer, KeyLayer::Local | KeyLayer::Committed))
            .map(|r| rule_path_strings(r.path))
            .collect();
        let unclassified: Vec<_> = schema.difference(&classified).collect();
        let stale: Vec<_> = classified.difference(&schema).collect();
        assert!(
            unclassified.is_empty(),
            "classify these settings in CONFIG_KEY_RULES (and runtime.md §6 if Local): {unclassified:?}"
        );
        assert!(stale.is_empty(), "rules without a setting: {stale:?}");
        for rule in CONFIG_KEY_RULES
            .iter()
            .filter(|r| r.layer == KeyLayer::Inert)
        {
            let path = rule_path_strings(rule.path);
            assert!(
                !schema.contains(&path),
                "Inert rule is a live setting: {path:?}"
            );
        }
        // Rules are unique.
        let mut all: Vec<Vec<String>> = CONFIG_KEY_RULES
            .iter()
            .map(|r| rule_path_strings(r.path))
            .collect();
        let total = all.len();
        all.sort();
        all.dedup();
        assert_eq!(all.len(), total, "duplicate CONFIG_KEY_RULES entries");
    }

    #[test]
    fn key_policy_covers_known_key_lists() {
        let lists: &[(&[&str], &[&str])] = &[
            (&[], KNOWN_TOP_LEVEL_KEYS),
            (&["director"], KNOWN_DIRECTOR_KEYS),
            (&["director", "fallback"], KNOWN_DIRECTOR_FALLBACK_KEYS),
            (&["runtime"], KNOWN_RUNTIME_KEYS),
            (&["ui"], KNOWN_UI_KEYS),
            (&["ui"], REMOVED_WEB_UI_KEYS),
            (&["ui"], &["enabled"]),
            (&["tickets"], KNOWN_TICKETS_KEYS),
            (&["tickets", "github"], KNOWN_TICKETS_GITHUB_KEYS),
            (&["tickets", "linear"], KNOWN_TICKETS_LINEAR_KEYS),
            (&["forge"], KNOWN_FORGE_KEYS),
            (&["forge", "github"], KNOWN_FORGE_GITHUB_KEYS),
            (&["commands"], KNOWN_COMMANDS_KEYS),
            (&["verify"], KNOWN_VERIFY_KEYS),
            (&["roles"], KNOWN_ROLE_KEYS),
            (&["roles", "coder"], KNOWN_ROLE_FIELD_KEYS),
            (&["hooks", "notify"], KNOWN_HOOK_KEYS),
        ];
        for (parent, keys) in lists {
            for key in *keys {
                let mut path: Vec<String> = parent.iter().map(|s| s.to_string()).collect();
                path.push(key.to_string());
                assert!(
                    CONFIG_KEY_RULES
                        .iter()
                        .any(|r| rule_matches(r.path, &path)
                            || rule_has_strict_prefix(r.path, &path)),
                    "{path:?} is a known key but not classified in CONFIG_KEY_RULES"
                );
            }
        }
    }

    #[test]
    fn unclassified_field_cannot_acquire_local_permission() {
        let local: toml::Table =
            toml::from_str("[runtime]\nmax_concurrent_turns = 2\nnew_field = 1\n").unwrap();
        let base_rules = [key_rule!(Local, "runtime", "max_concurrent_turns")];
        let err = format!(
            "{:#}",
            check_local_table(&local, &base_rules, CONFIG_FILE).unwrap_err()
        );
        assert!(
            err.contains("`runtime.new_field` is not a setting .autobuild/local.toml accepts"),
            "{err}"
        );
        let committed_rules = [
            key_rule!(Local, "runtime", "max_concurrent_turns"),
            key_rule!(Committed, "runtime", "new_field"),
        ];
        let err = format!(
            "{:#}",
            check_local_table(&local, &committed_rules, CONFIG_FILE).unwrap_err()
        );
        assert!(
            err.contains(
                "`runtime.new_field` can only be set in autobuild.toml (the primary config)"
            ),
            "{err}"
        );
        let local_rules = [
            key_rule!(Local, "runtime", "max_concurrent_turns"),
            key_rule!(Local, "runtime", "new_field"),
        ];
        assert_eq!(
            check_local_table(&local, &local_rules, CONFIG_FILE).unwrap(),
            local
        );

        // The overlay never carries a non-Local leaf, so serde never sees one.
        let mixed: toml::Table =
            toml::from_str("[runtime]\nmax_concurrent_turns = 2\nold = 1\n[ui]\nweb = true\n")
                .unwrap();
        let rules = [
            key_rule!(Local, "runtime", "max_concurrent_turns"),
            key_rule!(Inert, "runtime", "old"),
            key_rule!(Inert, "ui", "web"),
        ];
        let overlay = check_local_table(&mixed, &rules, CONFIG_FILE).unwrap();
        let expected: toml::Table =
            toml::from_str("[runtime]\nmax_concurrent_turns = 2\n").unwrap();
        assert_eq!(overlay, expected);
    }

    // ---- Command hooks (`[hooks.<name>]`) -------------------------------------------------

    #[test]
    fn hook_defaults() {
        let cfg = parse_cfg("[hooks.notify]\ncommand = \"./n.sh\"\n").unwrap();
        let hook = &cfg.hooks["notify"];
        assert_eq!(hook.command.as_deref(), Some("./n.sh"));
        assert_eq!(hook.events, None);
        assert_eq!(hook.timeout_seconds, DEFAULT_HOOK_TIMEOUT_SECONDS);
        assert!(hook.enabled);
        assert!(parse_cfg("").unwrap().hooks.is_empty());
        // A disabled hook needs no command.
        let cfg = parse_cfg("[hooks.off]\nenabled = false\n").unwrap();
        assert!(!cfg.hooks["off"].enabled);
        assert!(config_warnings_from_bytes(b"[hooks.n]\ncommand = \"x\"\nevents = [\"*\"]\ntimeout_seconds = 5\nenabled = true\n").is_empty());
    }

    #[test]
    fn hook_validation_errors() {
        let many: String = (0..=MAX_HOOKS)
            .map(|i| format!("[hooks.h{i}]\ncommand = \"x\"\n"))
            .collect();
        for (raw, needle) in [
            (
                "[hooks.n]\ncommand = \"  \"\n",
                "hooks.n.command must not be blank",
            ),
            (
                "[hooks.n]\nevents = [\"*\"]\n",
                "hooks.n.command is required",
            ),
            (
                "[hooks.n]\ncommand = \"x\"\ntimeout_seconds = 0\n",
                "hooks.n.timeout_seconds must be in 1..=3600",
            ),
            (
                "[hooks.n]\ncommand = \"x\"\ntimeout_seconds = 3601\n",
                "hooks.n.timeout_seconds must be in 1..=3600",
            ),
            (
                "[hooks.\"bad name\"]\ncommand = \"x\"\n",
                "invalid hook name `bad name`",
            ),
            (
                &format!("[hooks.{}]\ncommand = \"x\"\n", "a".repeat(65)),
                "invalid hook name",
            ),
            (many.as_str(), "at most 32 [hooks.<name>] tables"),
            (
                "[hooks.n]\ncommand = \"x\"\nevents = []\n",
                "omit it for the default filter, or set enabled = false",
            ),
            (
                "[hooks.n]\ncommand = \"x\"\nevents = [\" \"]\n",
                "hooks.n.events entries must not be blank",
            ),
            (
                "[hooks.n]\ncommand = \"x\"\nevents = [\"build.merge\"]\n",
                "entry `build.merge` matches no event",
            ),
            (
                "[hooks.n]\ncommand = \"x\"\nurl = \"https://x\"\n",
                "`hooks.n.url`: url hooks are not supported yet; wrap delivery in a `command`",
            ),
            (
                "[hooks.n]\ncommand = \"x\"\nsecret_env = \"S\"\n",
                "`hooks.n.secret_env`: url hooks are not supported yet",
            ),
        ] {
            let err = format!("{:#}", parse_cfg(raw).unwrap_err());
            assert!(err.contains(needle), "{raw}: {err}");
            assert!(err.starts_with("autobuild.toml"), "{raw}: {err}");
        }
        assert!(parse_cfg("[hooks.ok-name_1]\ncommand = \"x\"\nevents = [\"build.*\", \"message.escalations\"]\ntimeout_seconds = 3600\n").is_ok());
    }

    #[test]
    fn hook_1x_keys_warn_committed_and_error_local() {
        let raw = "[hooks.n]\ncommand = \"x\"\ntimeoutSeconds = 5\nsecretEnv = \"S\"\nother = 1\n";
        assert!(parse_cfg(raw).is_ok());
        let warnings = config_warnings_from_bytes(raw.as_bytes());
        assert_eq!(
            warnings,
            vec![
                "unknown key `hooks.n.other` in autobuild.toml".to_string(),
                "unknown key `hooks.n.secretEnv` in autobuild.toml (1.x); url hooks are not supported yet, wrap delivery in a `command` (e.g. `curl …`) or remove the hook".to_string(),
                "unknown key `hooks.n.timeoutSeconds` in autobuild.toml (1.x); use `timeout_seconds`".to_string(),
            ]
        );
        let err = local_err(None, raw);
        for needle in [
            ".autobuild/local.toml: `hooks.n.timeoutSeconds` is not a setting .autobuild/local.toml accepts (1.x; use `timeout_seconds`)",
            ".autobuild/local.toml: `hooks.n.secretEnv` is not a setting .autobuild/local.toml accepts (1.x; url hooks are not supported yet",
            ".autobuild/local.toml: `hooks.n.other` is not a setting .autobuild/local.toml accepts",
        ] {
            assert!(err.contains(needle), "{needle}: {err}");
        }
    }

    #[test]
    fn hook_layering() {
        let base =
            "[hooks.notify]\ncommand = \"./notify.sh\"\nevents = [\"build.*\", \"message.*\"]\n";
        // A local add.
        let cfg = load_layers(Some(base), Some("[hooks.mine]\ncommand = \"./mine.sh\"\n")).unwrap();
        assert_eq!(cfg.hooks.len(), 2);
        assert_eq!(cfg.hooks["mine"].command.as_deref(), Some("./mine.sh"));
        // A local-only add with no autobuild.toml.
        let cfg = load_layers(None, Some("[hooks.mine]\ncommand = \"./mine.sh\"\n")).unwrap();
        assert_eq!(cfg.hooks["mine"].command.as_deref(), Some("./mine.sh"));
        // A local override of command and events: keys merge, `events` replaces the array.
        let cfg = load_layers(
            Some(base),
            Some("[hooks.notify]\ncommand = \"./other.sh\"\nevents = [\"build.merged\"]\n"),
        )
        .unwrap();
        let hook = &cfg.hooks["notify"];
        assert_eq!(hook.command.as_deref(), Some("./other.sh"));
        assert_eq!(hook.events, Some(vec!["build.merged".to_string()]));
        // Local `enabled = false` keeps the committed command.
        let cfg = load_layers(Some(base), Some("[hooks.notify]\nenabled = false\n")).unwrap();
        assert!(!cfg.hooks["notify"].enabled);
        assert_eq!(cfg.hooks["notify"].command.as_deref(), Some("./notify.sh"));
        // Local `url` is rejected, naming the local file.
        let err = local_err(Some(base), "[hooks.notify]\nurl = \"https://x\"\n");
        assert!(
            err.contains(".autobuild/local.toml: `hooks.notify.url` is not a setting .autobuild/local.toml accepts (url hooks are not supported yet; wrap delivery in a `command`"),
            "{err}"
        );
        assert!(!err.contains("autobuild.toml:"), "{err}");
        // Unknown hook keys warn in autobuild.toml and error in local.
        assert!(load_layers(Some("[hooks.n]\ncommand = \"x\"\ny = 1\n"), None).is_ok());
        let err = local_err(None, "[hooks.x]\ny = 1\n");
        assert!(
            err.contains("`hooks.x.y` is not a setting .autobuild/local.toml accepts"),
            "{err}"
        );
        // Merged cross-file errors are attributed to the local layer.
        let err = local_err(Some(base), "[hooks.notify]\ntimeout_seconds = 0\n");
        assert!(
            err.starts_with(".autobuild/local.toml: hooks.notify.timeout_seconds must be in"),
            "{err}"
        );
        let err = local_err(None, "[hooks.n]\nenabled = true\n");
        assert!(
            err.starts_with(".autobuild/local.toml: hooks.n.command is required"),
            "{err}"
        );
        let err = local_err(None, "[hooks.n]\ncommand = \"x\"\nevents = [\"nope\"]\n");
        assert!(
            err.starts_with(".autobuild/local.toml: hooks.n.events"),
            "{err}"
        );
        // A base error stays attributed to the base.
        let err = format!(
            "{:#}",
            load_layers(
                Some("[hooks.n]\ncommand = \"\"\n"),
                Some("[ui]\ntui = false\n")
            )
            .unwrap_err()
        );
        assert!(err.starts_with("autobuild.toml: hooks.n.command"), "{err}");
    }

    // ---- `[updates]` ------------------------------------------------------------------------

    #[test]
    fn updates_defaults_and_base_load() {
        let cfg = parse_cfg("base_branch = \"main\"\n").unwrap();
        assert_eq!(cfg.updates, UpdatesConfig::default());
        assert!(cfg.updates.check);
        assert_eq!(
            cfg.updates.check_interval_seconds,
            DEFAULT_UPDATE_CHECK_INTERVAL_SECONDS
        );
        assert_eq!(Config::default().updates, UpdatesConfig::default());

        let raw = "[updates]\ncheck = false\ncheck_interval_seconds = 3600\n";
        let cfg = parse_cfg(raw).unwrap();
        assert_eq!(
            cfg.updates,
            UpdatesConfig {
                check: false,
                check_interval_seconds: 3600
            }
        );
        assert!(config_warnings_from_bytes(raw.as_bytes()).is_empty());
    }

    #[test]
    fn updates_local_override_allowed() {
        let cfg = load_layers(
            Some("[updates]\ncheck_interval_seconds = 3600\n"),
            Some("[updates]\ncheck = false\n"),
        )
        .unwrap();
        assert_eq!(
            cfg.updates,
            UpdatesConfig {
                check: false,
                check_interval_seconds: 3600
            }
        );
        let cfg = load_layers(None, Some("[updates]\ncheck_interval_seconds = 0\n")).unwrap();
        assert!(cfg.updates.check);
        assert_eq!(cfg.updates.check_interval_seconds, 0);
    }

    #[test]
    fn updates_interval_bounds() {
        for ok in [0, 300, 604_800] {
            let raw = format!("[updates]\ncheck_interval_seconds = {ok}\n");
            let cfg = parse_cfg(&raw).unwrap_or_else(|e| panic!("{ok}: {e:#}"));
            assert_eq!(cfg.updates.check_interval_seconds, ok);
        }
        for bad in [1, 299, 604_801] {
            let raw = format!("[updates]\ncheck_interval_seconds = {bad}\n");
            let err = format!("{:#}", parse_cfg(&raw).unwrap_err());
            assert!(
                err.contains(
                    "autobuild.toml: updates.check_interval_seconds must be 0 or in 300..=604800 (0 disables periodic re-checks)"
                ),
                "{bad}: {err}"
            );
            let err = local_err(None, &raw);
            assert!(
                err.starts_with(
                    ".autobuild/local.toml: updates.check_interval_seconds must be 0 or in 300..=604800"
                ),
                "{bad}: {err}"
            );
        }
    }

    #[test]
    fn updates_unknown_key_warns_in_base_and_rejects_in_local() {
        let raw = "[updates]\nfoo = 1\n";
        assert_eq!(
            config_warnings_from_bytes(raw.as_bytes()),
            vec!["unknown key `updates.foo` in autobuild.toml".to_string()]
        );
        parse_cfg(raw).expect("an unknown base key only warns");
        let err = local_err(None, raw);
        assert!(
            err.contains(
                ".autobuild/local.toml: `updates.foo` is not a setting .autobuild/local.toml accepts"
            ),
            "{err}"
        );
    }
}

#[cfg(test)]
mod declarative_channel_tests {
    use super::*;
    #[test]
    fn custom_channel_validation_and_layers() {
        for name in ["a", &"a".repeat(64), "user-feedback", "a_0"] {
            let raw = format!("[channels.{name}]\nresponder = 'director'\n");
            let cfg = Config::from_sources_at(
                &ConfigSources {
                    base: Some(raw.as_bytes().to_vec()),
                    local: Some(b"[channels.personal]\ndescription='mine'\n".to_vec()),
                    primary_label: CONFIG_FILE,
                },
                Path::new(CONFIG_FILE),
            )
            .unwrap();
            assert!(cfg.channels[name].enabled);
            assert!(cfg.channels["personal"].enabled);
            assert!(config_warnings_from_bytes(raw.as_bytes()).is_empty());
        }
        for name in [
            "",
            "A",
            "é",
            "-a",
            "general",
            "intake",
            "merges",
            "escalations",
            "build-a",
            &"a".repeat(65),
        ] {
            let mut cfg = Config::default();
            cfg.channels.insert(name.into(), ChannelConfig::default());
            assert!(cfg.validate().is_err(), "{name}");
        }
        for responder in ["lead", "user", "external:x", "unknown", ""] {
            let mut cfg = Config::default();
            cfg.channels.insert(
                "a".into(),
                ChannelConfig {
                    responder: Some(responder.into()),
                    enabled: false,
                    ..Default::default()
                },
            );
            assert!(cfg.validate().is_err());
        }
        let mut cfg = Config::default();
        for n in 0..64 {
            cfg.channels
                .insert(format!("a{n}"), ChannelConfig::default());
        }
        cfg.validate().unwrap();
        cfg.channels.insert(
            "overflow".into(),
            ChannelConfig {
                enabled: false,
                ..Default::default()
            },
        );
        assert!(cfg.validate().is_err());
        let cfg = Config::from_sources_at(
            &ConfigSources {
                base: Some(
                    b"[channels.feedback]\ndescription='hello'\nresponder='director'\n".to_vec(),
                ),
                local: Some(b"[channels.feedback]\nenabled=false\n".to_vec()),
                primary_label: CONFIG_FILE,
            },
            Path::new(CONFIG_FILE),
        )
        .unwrap();
        assert!(!cfg.channels["feedback"].enabled);
        assert_eq!(
            cfg.channels["feedback"].description.as_deref(),
            Some("hello")
        );
    }
}
