use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::net::{IpAddr, Ipv4Addr};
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
}

impl Default for DirectorConfig {
    fn default() -> Self {
        Self {
            mode: DirectorMode::Reactive,
            runner: "claude".to_string(),
            model: None,
            args: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RuntimeConfig {
    pub max_concurrent_turns: usize,
    pub default_turns_budget: i64,
    pub turn_timeout_seconds: u64,
    pub poll_interval_ms: u64,
    pub lease_ttl_seconds: i64,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            max_concurrent_turns: 4,
            default_turns_budget: 25,
            turn_timeout_seconds: 1800,
            poll_interval_ms: 300,
            lease_ttl_seconds: 3600,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    pub tui: bool,
    pub web: bool,
    pub host: String,
    pub port: u16,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            tui: true,
            web: false,
            host: "127.0.0.1".to_string(),
            port: 4242,
        }
    }
}

pub const DEPRECATED_UI_ENABLED_NOTICE: &str =
    "[ui].enabled is deprecated and ignored; use `web = true` to enable the Web UI";

const KNOWN_TOP_LEVEL_KEYS: &[&str] = &[
    "base_branch",
    "director",
    "runtime",
    "ui",
    "commands",
    "verify",
    "roles",
];
const KNOWN_DIRECTOR_KEYS: &[&str] = &["mode", "runner", "model", "args"];
const KNOWN_RUNTIME_KEYS: &[&str] = &[
    "max_concurrent_turns",
    "default_turns_budget",
    "turn_timeout_seconds",
    "poll_interval_ms",
    "lease_ttl_seconds",
];
const KNOWN_UI_KEYS: &[&str] = &["tui", "web", "host", "port"];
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
                "tickets" => {
                    "unknown section `[tickets]` in autobuild.toml (1.x); unused in 2.0 (tickets are stored in `.autobuild/board.db`)"
                        .to_string()
                }
                "finalize" => {
                    "unknown section `[finalize]` in autobuild.toml (1.x); unused in 2.0"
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
                for (subkey, _) in sorted_table_entries(section) {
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
                    } else if !KNOWN_UI_KEYS.contains(&subkey) {
                        push_unique_warning(
                            &mut warnings,
                            &mut seen,
                            format!("unknown key `ui.{subkey}` in autobuild.toml"),
                        );
                    }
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
                                    "unknown key `roles.{role}.alternates` in autobuild.toml (1.x); fallback alternates are not yet supported in 2.0"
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

/// Parses a bind host string into an [`IpAddr`] without performing blocking DNS lookups.
///
/// Accepts `"localhost"` (case-insensitive, resolving to `127.0.0.1`) or any valid IPv4/IPv6
/// address literal. Rejects empty strings, whitespace, URLs, `host:port`, and arbitrary hostnames.
pub fn parse_bind_host(host: &str) -> Result<IpAddr> {
    if host.is_empty() || host.chars().any(char::is_whitespace) {
        bail!("bind host must not be empty or contain whitespace");
    }
    if host.eq_ignore_ascii_case("localhost") {
        return Ok(IpAddr::V4(Ipv4Addr::LOCALHOST));
    }
    host.parse::<IpAddr>().map_err(|_| {
        anyhow::anyhow!("invalid bind host `{host}` (expected an IP address or `localhost`)")
    })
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

#[derive(Debug, Clone)]
pub struct ResolvedRoleRunner {
    pub runner: String,
    pub model: Option<String>,
    pub args: Vec<String>,
}

impl Config {
    pub(crate) fn from_toml_bytes(bytes: &[u8], path: &Path) -> Result<Self> {
        let raw = std::str::from_utf8(bytes)
            .with_context(|| format!("failed to read {} as UTF-8", path.display()))?;
        let cfg: Self =
            toml::from_str(raw).with_context(|| format!("failed to parse {}", path.display()))?;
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
        parse_bind_host(&self.ui.host).context("autobuild.toml: ui.host is invalid")?;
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

[runtime]
max_concurrent_turns = 4
default_turns_budget = 25
turn_timeout_seconds = 1800

[ui]
tui = true
web = false
host = "127.0.0.1"
port = 4242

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
    fn from_toml_bytes_rejects_invalid_utf8() {
        let err = Config::from_toml_bytes(&[0xff, 0xfe], Path::new("autobuild.toml")).unwrap_err();
        assert!(err.to_string().contains("UTF-8"));
    }

    #[test]
    fn ui_config_defaults_parsing_and_validation() {
        // Omitting [ui] preserves defaults: TUI on, Web UI off.
        let cfg = Config::from_toml_bytes(b"base_branch = \"main\"\n", Path::new("autobuild.toml"))
            .unwrap();
        assert!(cfg.ui.tui);
        assert!(!cfg.ui.web);
        assert_eq!(cfg.ui.host, "127.0.0.1");
        assert_eq!(cfg.ui.port, 4242);

        // default_toml includes [ui] and parses cleanly.
        let default_raw = Config::default_toml("main-v2", &["cargo test"]);
        let parsed_default =
            Config::from_toml_bytes(default_raw.as_bytes(), Path::new("autobuild.toml")).unwrap();
        assert_eq!(parsed_default.ui, UiConfig::default());
        assert!(config_warnings_from_bytes(default_raw.as_bytes()).is_empty());

        // Legacy `[ui].enabled` is ignored cleanly while producing a deprecation warning.
        let legacy_raw = b"base_branch = \"main\"\n[ui]\nenabled = true\n";
        let parsed_legacy =
            Config::from_toml_bytes(legacy_raw, Path::new("autobuild.toml")).unwrap();
        assert_eq!(parsed_legacy.ui, UiConfig::default());
        assert_eq!(
            config_warnings_from_bytes(legacy_raw),
            vec![DEPRECATED_UI_ENABLED_NOTICE.to_string()]
        );

        // Explicit tui/web overrides, custom valid hosts, and ephemeral port 0.
        for (host, expected_ip) in [
            ("127.0.0.1", IpAddr::V4(Ipv4Addr::LOCALHOST)),
            ("localhost", IpAddr::V4(Ipv4Addr::LOCALHOST)),
            ("LocalHost", IpAddr::V4(Ipv4Addr::LOCALHOST)),
            ("::1", "::1".parse::<IpAddr>().unwrap()),
            ("0.0.0.0", "0.0.0.0".parse::<IpAddr>().unwrap()),
        ] {
            let raw = format!(
                "base_branch = \"main\"\n[ui]\ntui = false\nweb = true\nhost = \"{host}\"\nport = 0\n"
            );
            let cfg = Config::from_toml_bytes(raw.as_bytes(), Path::new("autobuild.toml")).unwrap();
            assert!(!cfg.ui.tui);
            assert!(cfg.ui.web);
            assert_eq!(cfg.ui.port, 0);
            assert_eq!(parse_bind_host(&cfg.ui.host).unwrap(), expected_ip);
        }

        // Invalid hosts are rejected with autobuild.toml: ui.host context.
        for bad_host in [
            "",
            "   ",
            "127.0.0.1:4242",
            "http://127.0.0.1",
            "example.com",
            "127.0.0.1 ",
        ] {
            let raw = format!("base_branch = \"main\"\n[ui]\nhost = \"{bad_host}\"\n");
            let err =
                Config::from_toml_bytes(raw.as_bytes(), Path::new("autobuild.toml")).unwrap_err();
            let msg = format!("{err:#}");
            assert!(
                msg.contains("ui.host"),
                "expected ui.host context for `{bad_host}`, got: {msg}"
            );
        }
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
        let full = Config {
            base_branch: "main-v2".to_string(),
            director: DirectorConfig {
                mode: DirectorMode::Reactive,
                runner: "claude".to_string(),
                model: Some("claude-opus-4-5".to_string()),
                args: vec!["--flag".to_string()],
            },
            runtime: RuntimeConfig::default(),
            ui: UiConfig::default(),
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
source = "file"
readyState = "ready"

[finalize]
steps = []
"#;
        // Must still load without failing.
        let cfg =
            Config::from_toml_bytes(legacy_1x.as_bytes(), Path::new("autobuild.toml")).unwrap();
        assert_eq!(cfg.commands.setup.as_deref(), Some("npm ci"));

        let warnings = config_warnings_from_bytes(legacy_1x.as_bytes());
        assert_eq!(
            warnings,
            vec![
                "unknown key `baseBranch` in autobuild.toml (1.x); use `base_branch`",
                "unknown key `capacity` in autobuild.toml (1.x); use `[runtime].max_concurrent_turns`",
                "unknown key `commands.lint` in autobuild.toml (only `commands.setup` is supported in 2.0; move check commands to `[verify].commands`)",
                "unknown section `[finalize]` in autobuild.toml (1.x); unused in 2.0",
                "unknown section `merge` in autobuild.toml (1.x); `[[merge]]` is unused in 2.0 (merge authority belongs to the Director)",
                "unknown section `[policy]` in autobuild.toml (1.x); unused in 2.0 (see `[runtime].default_turns_budget`)",
                "unknown role `roles.code-review` in autobuild.toml (1.x); use `[roles.code-reviewer]`",
                "unknown key `roles.default.alternates` in autobuild.toml (1.x); fallback alternates are not yet supported in 2.0",
                "unknown key `roles.default.runtime` in autobuild.toml (1.x); use `runner` (and \"agy\" instead of \"antigravity\")",
                "unknown role `roles.plan-review` in autobuild.toml (1.x); use `[roles.plan-reviewer]`",
                "unknown key `roles.plan-review.runtime` in autobuild.toml (1.x); use `runner` (and \"agy\" instead of \"antigravity\")",
                "unknown section `[tickets]` in autobuild.toml (1.x); unused in 2.0 (tickets are stored in `.autobuild/board.db`)",
                "unknown section `[verify.acceptance]` in autobuild.toml (1.x); use `[verify].commands` (and `ab-tester` for acceptance testing)",
                "unknown key `verify.steps` in autobuild.toml (1.x); use `[verify].commands` (and `ab-tester` for acceptance testing)",
                "unknown section `[verify.unit]` in autobuild.toml (1.x); use `[verify].commands` (and `ab-tester` for acceptance testing)",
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
        let raw = b"base_branch = \"main\"\n[ui]\nenabled = true\nweb = false\n";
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
}
