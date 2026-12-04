use std::collections::BTreeMap;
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

/// Returns a deprecation notice if raw `autobuild.toml` bytes define the legacy `[ui].enabled` key.
pub fn deprecated_ui_enabled_warning_from_bytes(bytes: &[u8]) -> Option<&'static str> {
    let raw = std::str::from_utf8(bytes).ok()?;
    let val: toml::Value = toml::from_str(raw).ok()?;
    val.get("ui")
        .and_then(|u| u.get("enabled"))
        .map(|_| DEPRECATED_UI_ENABLED_NOTICE)
}

/// Returns a deprecation notice if `<repo_root>/autobuild.toml` defines the legacy `[ui].enabled` key.
pub fn deprecated_ui_enabled_warning(repo_root: &Path) -> Option<&'static str> {
    let bytes = fs::read(repo_root.join(CONFIG_FILE)).ok()?;
    deprecated_ui_enabled_warning_from_bytes(&bytes)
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
        assert!(deprecated_ui_enabled_warning_from_bytes(default_raw.as_bytes()).is_none());

        // Legacy `[ui].enabled` is ignored cleanly while producing a deprecation warning.
        let legacy_raw = b"base_branch = \"main\"\n[ui]\nenabled = true\n";
        let parsed_legacy =
            Config::from_toml_bytes(legacy_raw, Path::new("autobuild.toml")).unwrap();
        assert_eq!(parsed_legacy.ui, UiConfig::default());
        assert_eq!(
            deprecated_ui_enabled_warning_from_bytes(legacy_raw),
            Some(DEPRECATED_UI_ENABLED_NOTICE)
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
}
