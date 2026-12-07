use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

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
    pub base_branch: String,
    pub director: DirectorConfig,
    pub runtime: RuntimeConfig,
    pub ui: UiConfig,
    pub tickets: TicketsConfig,
    pub forge: ForgeConfig,
    pub commands: CommandsConfig,
    pub verify: VerifyConfig,
    pub roles: BTreeMap<String, RoleConfig>,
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
            },
        );
        roles.insert(
            "plan-reviewer".to_string(),
            RoleConfig {
                runner: Some("codex".to_string()),
                model: None,
                args: None,
            },
        );
        roles.insert(
            "code-reviewer".to_string(),
            RoleConfig {
                runner: Some("codex".to_string()),
                model: None,
                args: None,
            },
        );
        Self {
            base_branch: "main".to_string(),
            director: DirectorConfig::default(),
            runtime: RuntimeConfig::default(),
            ui: UiConfig::default(),
            tickets: TicketsConfig::default(),
            forge: ForgeConfig::default(),
            commands: CommandsConfig::default(),
            verify: VerifyConfig::default(),
            roles,
        }
    }
}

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
    /// `sh:<cmd>` / `sh+resume:<cmd>`: runs `sh -lc <cmd>`.
    Shell {
        cmd: &'a str,
        resume: bool,
    },
    /// `cmd:<path>` / `cmd+resume:<path>`: execs `<path>` with the configured args.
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TicketsConfig {
    pub source: String,
    pub command: Option<Vec<String>>,
    /// Optional label marking the subset of an external tracker managed by this install
    /// (tickets.md §1, Tracker Scope). Ignored, with a warning, for `source = "local"`.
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
}

impl Default for TicketsConfig {
    fn default() -> Self {
        Self {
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
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GitHubTicketsConfig {
    pub repo: Option<String>,
    pub state_labels: BTreeMap<String, String>,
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
    format!(
        "[ui].{key} is no longer supported and ignored: the Web UI is not included in Autobuild 2.0 (deferred to a future release); remove it from autobuild.toml"
    )
}

const KNOWN_TOP_LEVEL_KEYS: &[&str] = &[
    "base_branch",
    "director",
    "runtime",
    "ui",
    "tickets",
    "forge",
    "commands",
    "verify",
    "roles",
];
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
];
const KNOWN_TICKETS_GITHUB_KEYS: &[&str] = &["repo", "state_labels"];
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
const KNOWN_ROLE_FIELD_KEYS: &[&str] = &["runner", "model", "args"];

fn sorted_table_entries(table: &toml::map::Map<String, toml::Value>) -> Vec<(&str, &toml::Value)> {
    let mut entries: Vec<(&str, &toml::Value)> =
        table.iter().map(|(k, v)| (k.as_str(), v)).collect();
    entries.sort_by_key(|(a, _)| *a);
    entries
}

fn push_unique_warning(warnings: &mut Vec<String>, seen: &mut HashSet<String>, warning: String) {
    if seen.insert(warning.clone()) {
        warnings.push(warning);
    }
}

/// Inspects raw `autobuild.toml` bytes and returns deterministic, deduplicated warnings for any
/// unknown keys or deprecated Autobuild 1.x configuration entries, with targeted 1.x -> 2.0
/// migration hints where applicable.
///
/// Returns an empty list if the bytes are not valid UTF-8 or valid TOML (parse errors are reported
/// separately by [`Config::load`] / [`Config::from_toml_bytes`]).
pub fn config_warnings_from_bytes(bytes: &[u8]) -> Vec<String> {
    let Ok(raw) = std::str::from_utf8(bytes) else {
        return Vec::new();
    };
    let Ok(val) = toml::from_str::<toml::Value>(raw) else {
        return Vec::new();
    };
    let Some(root) = val.as_table() else {
        return Vec::new();
    };

    let mut warnings = Vec::new();
    let mut seen = HashSet::new();

    for (key, value) in sorted_table_entries(root) {
        if !KNOWN_TOP_LEVEL_KEYS.contains(&key) {
            let msg = match key {
                "baseBranch" => {
                    "unknown key `baseBranch` in autobuild.toml (1.x); use `base_branch`".to_string()
                }
                "capacity" => {
                    "unknown key `capacity` in autobuild.toml (1.x); use `[runtime].max_concurrent_turns`"
                        .to_string()
                }
                "policy" => {
                    "unknown section `[policy]` in autobuild.toml (1.x); unused in 2.0 (see `[runtime].default_turns_budget`)"
                        .to_string()
                }
                "merge" => {
                    "unknown section `merge` in autobuild.toml (1.x); `[[merge]]` is unused in 2.0 (merge authority belongs to the Director)"
                        .to_string()
                }
                "finalize" => {
                    "unknown section `[finalize]` in autobuild.toml (1.x); unused in 2.0"
                        .to_string()
                }
                "workspace" => {
                    "unknown section `[workspace]` in autobuild.toml (1.x); unused in 2.0 (Autobuild runs the installed agent CLIs locally with your shell credentials; there is no sandbox provisioning)"
                        .to_string()
                }
                "accounts" => {
                    "unknown section `[accounts]` in autobuild.toml (1.x); unused in 2.0 (runners use each installed CLI's own login or environment credentials)"
                        .to_string()
                }
                "store" => {
                    "unknown section `[store]` in autobuild.toml (1.x hosted store); unused in 2.0 (state lives in the local `.autobuild/board.db`)"
                        .to_string()
                }
                "generated" => {
                    "unknown section `generated` in autobuild.toml (1.x); `[[generated]]` is unused in 2.0 (move regeneration steps into the `## Repository Customizations` of the `ab-reconciler` and `ab-coder` skills)"
                        .to_string()
                }
                "pr" => {
                    "unknown section `[pr]` in autobuild.toml (1.x); unused in 2.0 (agents open PRs with `gh pr create`; put PR conventions in your agent instructions, e.g. AGENTS.md)"
                        .to_string()
                }
                other => format!("unknown key `{other}` in autobuild.toml"),
            };
            push_unique_warning(&mut warnings, &mut seen, msg);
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
                                    push_unique_warning(
                                        &mut warnings,
                                        &mut seen,
                                        format!(
                                            "unknown key `director.fallback.{fb_key}` in autobuild.toml"
                                        ),
                                    );
                                }
                            }
                        }
                        continue;
                    }
                    if !KNOWN_DIRECTOR_KEYS.contains(&subkey) {
                        push_unique_warning(
                            &mut warnings,
                            &mut seen,
                            format!("unknown key `director.{subkey}` in autobuild.toml"),
                        );
                    }
                }
            }
            "runtime" => {
                for (subkey, _) in sorted_table_entries(section) {
                    if !KNOWN_RUNTIME_KEYS.contains(&subkey) {
                        push_unique_warning(
                            &mut warnings,
                            &mut seen,
                            format!("unknown key `runtime.{subkey}` in autobuild.toml"),
                        );
                    }
                }
            }
            "ui" => {
                for (subkey, _) in sorted_table_entries(section) {
                    if subkey == "enabled" {
                        push_unique_warning(
                            &mut warnings,
                            &mut seen,
                            DEPRECATED_UI_ENABLED_NOTICE.to_string(),
                        );
                    } else if REMOVED_WEB_UI_KEYS.contains(&subkey) {
                        push_unique_warning(
                            &mut warnings,
                            &mut seen,
                            removed_web_ui_key_notice(subkey),
                        );
                    } else if !KNOWN_UI_KEYS.contains(&subkey) {
                        push_unique_warning(
                            &mut warnings,
                            &mut seen,
                            format!("unknown key `ui.{subkey}` in autobuild.toml"),
                        );
                    }
                }
            }
            "tickets" => {
                for msg in scope_label_warnings(section) {
                    push_unique_warning(&mut warnings, &mut seen, msg);
                }
                for (subkey, subval) in sorted_table_entries(section) {
                    if subkey == "github" {
                        if let Some(gh_table) = subval.as_table() {
                            for (gh_key, _) in sorted_table_entries(gh_table) {
                                if !KNOWN_TICKETS_GITHUB_KEYS.contains(&gh_key) {
                                    push_unique_warning(
                                        &mut warnings,
                                        &mut seen,
                                        format!(
                                            "unknown key `tickets.github.{gh_key}` in autobuild.toml"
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
                            "unknown key `tickets.createLabels` in autobuild.toml (1.x); use `tickets.create_labels`"
                                .to_string()
                        }
                        "readyLabels" => {
                            "unknown key `tickets.readyLabels` in autobuild.toml (1.x); use `tickets.ready_labels`"
                                .to_string()
                        }
                        "createAssignee" => {
                            "unknown key `tickets.createAssignee` in autobuild.toml (1.x); use `tickets.create_assignee`"
                                .to_string()
                        }
                        "readyAssignee" => {
                            "unknown key `tickets.readyAssignee` in autobuild.toml (1.x); use `tickets.ready_assignee`"
                                .to_string()
                        }
                        "readyState" | "claimedState" | "doneState" => format!(
                            "unknown key `tickets.{subkey}` in autobuild.toml (1.x); use canonical 2.0 statuses or `[tickets.github].state_labels`"
                        ),
                        "teamKey" => {
                            "unknown key `tickets.teamKey` in autobuild.toml (1.x); unused in 2.0 (ticket IDs come from the ticket source)"
                                .to_string()
                        }
                        "createState" => {
                            "unknown key `tickets.createState` in autobuild.toml (1.x); pass `ab ticket create --status <triage|icebox|ready>` (default `ready`)"
                                .to_string()
                        }
                        "backlogState" => {
                            "unknown key `tickets.backlogState` in autobuild.toml (1.x); use the canonical `icebox` status (`[tickets.github].state_labels.icebox` on GitHub)"
                                .to_string()
                        }
                        "rejectedState" => {
                            "unknown key `tickets.rejectedState` in autobuild.toml (1.x); use the canonical `closed` status (a GitHub issue closed as not planned)"
                                .to_string()
                        }
                        other => format!("unknown key `tickets.{other}` in autobuild.toml"),
                    };
                    push_unique_warning(&mut warnings, &mut seen, msg);
                }
            }
            "forge" => {
                for (subkey, subval) in sorted_table_entries(section) {
                    if subkey == "github" {
                        if let Some(gh_table) = subval.as_table() {
                            for (gh_key, _) in sorted_table_entries(gh_table) {
                                if !KNOWN_FORGE_GITHUB_KEYS.contains(&gh_key) {
                                    push_unique_warning(
                                        &mut warnings,
                                        &mut seen,
                                        format!(
                                            "unknown key `forge.github.{gh_key}` in autobuild.toml"
                                        ),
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
                            "unknown key `forge.{subkey}` in autobuild.toml; use `[forge.github].{subkey}`"
                        )
                    } else {
                        format!("unknown key `forge.{subkey}` in autobuild.toml")
                    };
                    push_unique_warning(&mut warnings, &mut seen, msg);
                }
            }
            "commands" => {
                for (subkey, _) in sorted_table_entries(section) {
                    if !KNOWN_COMMANDS_KEYS.contains(&subkey) {
                        push_unique_warning(
                            &mut warnings,
                            &mut seen,
                            format!(
                                "unknown key `commands.{subkey}` in autobuild.toml (only `commands.setup` is supported in 2.0; move check commands to `[verify].commands`)"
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
                        "unknown key `verify.steps` in autobuild.toml (1.x); use `[verify].commands` (and `ab-tester` for acceptance testing)".to_string()
                    } else if subval.is_table() {
                        format!(
                            "unknown section `[verify.{subkey}]` in autobuild.toml (1.x); use `[verify].commands` (and `ab-tester` for acceptance testing)"
                        )
                    } else {
                        format!("unknown key `verify.{subkey}` in autobuild.toml")
                    };
                    push_unique_warning(&mut warnings, &mut seen, msg);
                }
            }
            "roles" => {
                for (role, role_val) in sorted_table_entries(section) {
                    if !KNOWN_ROLE_KEYS.contains(&role) {
                        let role_msg = match role {
                            "plan-review" => {
                                "unknown role `roles.plan-review` in autobuild.toml (1.x); use `[roles.plan-reviewer]`".to_string()
                            }
                            "code-review" => {
                                "unknown role `roles.code-review` in autobuild.toml (1.x); use `[roles.code-reviewer]`".to_string()
                            }
                            other => format!("unknown role `roles.{other}` in autobuild.toml"),
                        };
                        push_unique_warning(&mut warnings, &mut seen, role_msg);
                    }

                    if let Some(role_table) = role_val.as_table() {
                        for (field, _) in sorted_table_entries(role_table) {
                            if KNOWN_ROLE_FIELD_KEYS.contains(&field) {
                                continue;
                            }
                            let field_msg = match field {
                                "runtime" => format!(
                                    "unknown key `roles.{role}.runtime` in autobuild.toml (1.x); use `runner` (and \"agy\" instead of \"antigravity\")"
                                ),
                                "alternates" => format!(
                                    "unknown key `roles.{role}.alternates` in autobuild.toml (1.x); 2.0 has no alternates chain — use `ab runner override <scope>` for temporary swaps and `[director.fallback]` for Director failover (ADR 009)"
                                ),
                                "account" => format!(
                                    "unknown key `roles.{role}.account` in autobuild.toml (1.x); unused in 2.0 (runners use the installed CLI's own login or environment credentials)"
                                ),
                                other => {
                                    format!("unknown key `roles.{role}.{other}` in autobuild.toml")
                                }
                            };
                            push_unique_warning(&mut warnings, &mut seen, field_msg);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    warnings
}

/// Reads `<repo_root>/autobuild.toml` (if present) and returns any unknown-key or 1.x migration
/// warnings. Returns an empty list if the file is missing or unreadable.
pub fn config_warnings(repo_root: &Path) -> Vec<String> {
    let Ok(bytes) = fs::read(repo_root.join(CONFIG_FILE)) else {
        return Vec::new();
    };
    config_warnings_from_bytes(&bytes)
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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RoleConfig {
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
fn validate_scope_label_format(scope: &str) -> Result<()> {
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
            "autobuild.toml: tickets.scope_label {problem} (got `{}`)",
            scope.escape_debug()
        );
    }
    Ok(())
}

/// Advisory warnings for `[tickets].scope_label`, read from the raw `[tickets]` table.
fn scope_label_warnings(section: &toml::map::Map<String, toml::Value>) -> Vec<String> {
    let Some(scope) = section.get("scope_label").and_then(|v| v.as_str()) else {
        return Vec::new();
    };
    let source = section
        .get("source")
        .and_then(|v| v.as_str())
        .unwrap_or("local");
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
        return vec![format!(
            "tickets.scope_label `{scope}` is also listed in tickets.ready_labels; every in-scope ticket carries it, so that entry is always satisfied"
        )];
    }
    Vec::new()
}

fn validate_github_repo(key: &str, repo: &str) -> Result<()> {
    if repo.is_empty() || repo != repo.trim() {
        bail!("autobuild.toml: {key} must be a non-empty, trimmed `owner/name`");
    }
    if let Err(problem) = ab_ticket_protocol::repo_slug::split_repo_slug(repo) {
        bail!("autobuild.toml: {key} is not a valid `owner/name` ({problem})");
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

impl Config {
    pub(crate) fn from_toml_bytes(bytes: &[u8], path: &Path) -> Result<Self> {
        let raw = std::str::from_utf8(bytes)
            .with_context(|| format!("failed to read {} as UTF-8", path.display()))?;
        let cfg: Self = match toml::from_str(raw) {
            Ok(cfg) => cfg,
            Err(err) => {
                // 1.x had a scalar `forge = "github" | "local-git"`; 2.0's `[forge]` is a table, so
                // serde's "invalid type" error would otherwise be opaque.
                if let Ok(toml::Value::Table(t)) = raw.parse::<toml::Value>()
                    && let Some(toml::Value::String(v)) = t.get("forge")
                {
                    bail!("{}: {}", path.display(), scalar_forge_hint(v));
                }
                return Err(err).with_context(|| format!("failed to parse {}", path.display()));
            }
        };
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn load(repo_root: &Path) -> Result<Self> {
        let path = repo_root.join(CONFIG_FILE);
        match fs::read(&path) {
            Ok(bytes) => Self::from_toml_bytes(&bytes, &path),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err).with_context(|| format!("failed to read {}", path.display())),
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.base_branch.trim().is_empty() {
            bail!("autobuild.toml: base_branch must not be empty");
        }
        if self.runtime.max_concurrent_turns == 0 {
            bail!("autobuild.toml: runtime.max_concurrent_turns must be >= 1");
        }
        if self.runtime.default_turns_budget <= 0 {
            bail!("autobuild.toml: runtime.default_turns_budget must be >= 1");
        }
        if self.runtime.review_turns_interval < 0 {
            bail!("autobuild.toml: runtime.review_turns_interval must be >= 0 (0 disables)");
        }
        if self.runtime.turn_timeout_seconds == 0 {
            bail!("autobuild.toml: runtime.turn_timeout_seconds must be >= 1");
        }
        if self.runtime.turn_timeout_seconds > MAX_TURN_TIMEOUT_SECONDS {
            bail!(
                "autobuild.toml: runtime.turn_timeout_seconds must be <= {MAX_TURN_TIMEOUT_SECONDS}"
            );
        }
        if self.runtime.lease_ttl_seconds <= 0 {
            bail!("autobuild.toml: runtime.lease_ttl_seconds must be >= 1");
        }
        if self.runtime.lease_ttl_seconds > MAX_LEASE_TTL_SECONDS {
            bail!("autobuild.toml: runtime.lease_ttl_seconds must be <= {MAX_LEASE_TTL_SECONDS}");
        }

        if self.tickets.source == "file" {
            bail!(
                "autobuild.toml: tickets.source = \"file\" is a 1.x setting and is no longer supported in 2.0; remove `source = \"file\"` (or set `source = \"local\"`). 2.0 keeps local tickets in `.autobuild/board.db`; re-create `.autobuild/tickets/*.md` entries with `ab ticket create` (see the `ab-guide` skill's `references/migrate-1x.md`, installed by `ab init` at `{MIGRATE_1X_GUIDE}`)"
            );
        }
        if self.tickets.source == "hosted" {
            bail!(
                "autobuild.toml: tickets.source = \"hosted\" is a 1.x setting (the hosted ticket store) and is not supported in 2.0; set `source = \"local\"` (or omit it) or `source = \"github\"`. 2.0 cannot read the hosted store: to keep its tickets, export them with your 1.x `ab ticket show <id> --json` (reinstall 1.x temporarily if needed) and re-create them with `ab ticket create`; see the `ab-guide` skill's `references/migrate-1x.md` (installed by `ab init` at `{MIGRATE_1X_GUIDE}`)"
            );
        }
        if !matches!(self.tickets.source.as_str(), "local" | "github" | "command") {
            bail!(
                "autobuild.toml: invalid tickets.source `{}` (expected \"local\", \"github\", or \"command\")",
                self.tickets.source
            );
        }
        if let Some(cmd) = &self.tickets.command
            && (cmd.is_empty() || cmd[0].trim().is_empty())
        {
            bail!(
                "autobuild.toml: tickets.command must contain a non-empty executable in element 0"
            );
        }
        if self.tickets.source == "command" && self.tickets.command.is_none() {
            bail!("autobuild.toml: tickets.command is required when tickets.source = \"command\"");
        }
        if let Some(scope) = &self.tickets.scope_label {
            validate_scope_label_format(scope)?;
        }
        for label in &self.tickets.create_labels {
            if label.is_empty() || label != label.trim() {
                bail!(
                    "autobuild.toml: tickets.create_labels entries must be non-empty and trimmed (got `{label}`)"
                );
            }
        }
        for label in &self.tickets.ready_labels {
            if label.is_empty() || label != label.trim() {
                bail!(
                    "autobuild.toml: tickets.ready_labels entries must be non-empty and trimmed (got `{label}`)"
                );
            }
        }
        if let Some(a) = &self.tickets.create_assignee
            && (a.is_empty() || a != a.trim())
        {
            bail!(
                "autobuild.toml: tickets.create_assignee must be non-empty and trimmed (got `{a}`)"
            );
        }
        if let Some(a) = &self.tickets.ready_assignee
            && (a.is_empty() || a != a.trim())
        {
            bail!(
                "autobuild.toml: tickets.ready_assignee must be non-empty and trimmed (got `{a}`)"
            );
        }
        if let Some(repo) = &self.tickets.github.repo {
            validate_github_repo("tickets.github.repo", repo)?;
        }
        for (state_key, label_val) in &self.tickets.github.state_labels {
            if label_val.is_empty() || label_val != label_val.trim() {
                bail!(
                    "autobuild.toml: tickets.github.state_labels.{state_key} must be non-empty and trimmed (got `{label_val}`)"
                );
            }
        }
        if self.director.fallback_after_seconds == 0
            || self.director.fallback_after_seconds > MAX_TURN_TIMEOUT_SECONDS
        {
            bail!(
                "autobuild.toml: director.fallback_after_seconds must be in 1..={MAX_TURN_TIMEOUT_SECONDS}"
            );
        }
        if self.director.fallback_cooldown_seconds == 0
            || self.director.fallback_cooldown_seconds > MAX_LEASE_TTL_SECONDS as u64
        {
            bail!(
                "autobuild.toml: director.fallback_cooldown_seconds must be in 1..={MAX_LEASE_TTL_SECONDS}"
            );
        }
        if self.director.health_check_interval_seconds > MAX_LEASE_TTL_SECONDS as u64 {
            bail!(
                "autobuild.toml: director.health_check_interval_seconds must be in 0..={MAX_LEASE_TTL_SECONDS} (0 disables)"
            );
        }
        if let Some(fb) = &self.director.fallback {
            validate_runner_spec(&fb.runner)
                .context("autobuild.toml: director.fallback.runner is invalid")?;
        }
        if self.tickets.poll_interval_seconds < 5 {
            bail!(
                "autobuild.toml: tickets.poll_interval_seconds must be >= 5 (got {})",
                self.tickets.poll_interval_seconds
            );
        }
        self.validate_forge()?;

        Ok(())
    }

    fn validate_forge(&self) -> Result<()> {
        let forge = &self.forge;
        if !matches!(forge.provider.as_str(), "local" | "github" | "command") {
            bail!(
                "autobuild.toml: forge.provider `{}` is invalid (expected \"local\", \"github\", or \"command\")",
                forge.provider
            );
        }
        if let Some(cmd) = &forge.command
            && (cmd.is_empty() || cmd[0].trim().is_empty())
        {
            bail!("autobuild.toml: forge.command must contain a non-empty executable in element 0");
        }
        if forge.provider == "command" && forge.command.is_none() {
            bail!("autobuild.toml: forge.command is required when forge.provider = \"command\"");
        }
        if !matches!(forge.merge_policy.as_str(), "director" | "human") {
            bail!(
                "autobuild.toml: forge.merge_policy `{}` is invalid (expected \"director\" or \"human\")",
                forge.merge_policy
            );
        }
        if forge.poll_interval_seconds < 5 {
            bail!(
                "autobuild.toml: forge.poll_interval_seconds must be >= 5 (got {})",
                forge.poll_interval_seconds
            );
        }
        if !matches!(
            forge.github.merge_method.as_str(),
            "auto" | "merge" | "squash" | "rebase"
        ) {
            bail!(
                "autobuild.toml: forge.github.merge_method `{}` is invalid (expected \"auto\", \"merge\", \"squash\", or \"rebase\")",
                forge.github.merge_method
            );
        }
        if let Some(repo) = &forge.github.repo {
            validate_github_repo("forge.github.repo", repo)?;
        }
        Ok(())
    }

    pub fn resolve_role(&self, role: &str) -> ResolvedRoleRunner {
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
    pub fn uses_claude_runner(&self) -> bool {
        crate::skills::ALL_ROLES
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

    pub fn default_toml(base_branch: &str, verify_commands: &[&str]) -> String {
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

base_branch = "{base_branch}"

[director]
mode = "reactive" # "reactive" | "interactive"
runner = "claude"
# fallback_after_seconds = 600     # liveness deadline for reactive Director turns
# fallback_cooldown_seconds = 1800 # auto-failover override TTL (from first fallback launch)
# health_check_interval_seconds = 1800 # periodic Director health-check wake while builds are active or unblocked work is queued; 0 disables (ADR 016)

# Optional deterministic Director fallback (ADR 009), ideally on a different provider:
# [director.fallback]
# runner = "codex"

[runtime]
max_concurrent_turns = 4   # IC (specialist) turns only; coordinators are uncapped (ADR 016)
default_turns_budget = 75   # hard runaway backstop (ADR 013)
review_turns_interval = 25  # soft @director review notice, no pause; 0 disables
turn_timeout_seconds = 1800

[ui]
tui = true

[verify]
{verify_block}

[roles.default]
runner = "claude"

[roles.plan-reviewer]
runner = "codex"

[roles.code-reviewer]
runner = "codex"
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

pub fn worktrees_dir(repo_root: &Path) -> PathBuf {
    state_dir(repo_root).join("worktrees")
}

pub fn supervisor_log_path(repo_root: &Path) -> PathBuf {
    state_dir(repo_root).join("supervisor.log")
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn default_toml_template_sets_budget_and_review_interval() {
        let raw = Config::default_toml("main", &[]);
        assert!(raw.contains("default_turns_budget = 75"));
        assert!(raw.contains("review_turns_interval = 25"));
        let cfg = Config::from_toml_bytes(raw.as_bytes(), Path::new("autobuild.toml")).unwrap();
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
        let cfg = Config::from_toml_bytes(raw.as_bytes(), Path::new("autobuild.toml")).unwrap();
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
        let parsed_default =
            Config::from_toml_bytes(default_raw.as_bytes(), Path::new("autobuild.toml")).unwrap();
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
        let parsed_default =
            Config::from_toml_bytes(default_raw.as_bytes(), Path::new("autobuild.toml")).unwrap();
        assert_eq!(parsed_default.director.mode, DirectorMode::Reactive);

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
                },
            );
        }
        let mut state_labels = BTreeMap::new();
        state_labels.insert("icebox".to_string(), "autobuild:icebox".to_string());
        state_labels.insert("ready".to_string(), "autobuild:ready".to_string());
        let full = Config {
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
        };
        let serialized = toml::to_string(&full).expect("serialize full Config");
        assert_eq!(
            config_warnings_from_bytes(serialized.as_bytes()),
            Vec::<String>::new(),
            "serialized full Config produced unexpected warnings:\n{serialized}"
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
                "unknown section `generated` in autobuild.toml (1.x); `[[generated]]` is unused in 2.0 (move regeneration steps into the `## Repository Customizations` of the `ab-reconciler` and `ab-coder` skills)",
                "unknown section `merge` in autobuild.toml (1.x); `[[merge]]` is unused in 2.0 (merge authority belongs to the Director)",
                "unknown section `[policy]` in autobuild.toml (1.x); unused in 2.0 (see `[runtime].default_turns_budget`)",
                "unknown section `[pr]` in autobuild.toml (1.x); unused in 2.0 (agents open PRs with `gh pr create`; put PR conventions in your agent instructions, e.g. AGENTS.md)",
                "unknown role `roles.code-review` in autobuild.toml (1.x); use `[roles.code-reviewer]`",
                "unknown key `roles.default.account` in autobuild.toml (1.x); unused in 2.0 (runners use the installed CLI's own login or environment credentials)",
                "unknown key `roles.default.alternates` in autobuild.toml (1.x); 2.0 has no alternates chain — use `ab runner override <scope>` for temporary swaps and `[director.fallback]` for Director failover (ADR 009)",
                "unknown key `roles.default.runtime` in autobuild.toml (1.x); use `runner` (and \"agy\" instead of \"antigravity\")",
                "unknown role `roles.plan-review` in autobuild.toml (1.x); use `[roles.plan-reviewer]`",
                "unknown key `roles.plan-review.runtime` in autobuild.toml (1.x); use `runner` (and \"agy\" instead of \"antigravity\")",
                "unknown section `[store]` in autobuild.toml (1.x hosted store); unused in 2.0 (state lives in the local `.autobuild/board.db`)",
                "unknown key `tickets.backlogState` in autobuild.toml (1.x); use the canonical `icebox` status (`[tickets.github].state_labels.icebox` on GitHub)",
                "unknown key `tickets.claimedState` in autobuild.toml (1.x); use canonical 2.0 statuses or `[tickets.github].state_labels`",
                "unknown key `tickets.createAssignee` in autobuild.toml (1.x); use `tickets.create_assignee`",
                "unknown key `tickets.createLabels` in autobuild.toml (1.x); use `tickets.create_labels`",
                "unknown key `tickets.createState` in autobuild.toml (1.x); pass `ab ticket create --status <triage|icebox|ready>` (default `ready`)",
                "unknown key `tickets.doneState` in autobuild.toml (1.x); use canonical 2.0 statuses or `[tickets.github].state_labels`",
                "unknown key `tickets.readyAssignee` in autobuild.toml (1.x); use `tickets.ready_assignee`",
                "unknown key `tickets.readyLabels` in autobuild.toml (1.x); use `tickets.ready_labels`",
                "unknown key `tickets.readyState` in autobuild.toml (1.x); use canonical 2.0 statuses or `[tickets.github].state_labels`",
                "unknown key `tickets.rejectedState` in autobuild.toml (1.x); use the canonical `closed` status (a GitHub issue closed as not planned)",
                "unknown key `tickets.teamKey` in autobuild.toml (1.x); unused in 2.0 (ticket IDs come from the ticket source)",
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
        let fifty_one = "é".repeat(51);
        for (bad, problem) in [
            ("", "non-empty"),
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
        let cfg = Config::from_toml_bytes(raw.as_bytes(), Path::new("autobuild.toml")).unwrap();
        assert!(cfg.director.fallback.is_none());
        assert!(config_warnings_from_bytes(raw.as_bytes()).is_empty());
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
        // The default template stays free of `[forge]` (backward compatible).
        assert!(!Config::default_toml("main", &[]).contains("[forge]"));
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
}
