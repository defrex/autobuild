use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

pub const CONFIG_FILE: &str = "autobuild.toml";
pub const STATE_DIR: &str = ".autobuild";
pub const BOARD_DB_FILE: &str = "board.db";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub base_branch: String,
    pub director: DirectorConfig,
    pub runtime: RuntimeConfig,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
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
            mode: DirectorMode::Interactive,
            runner: "claude".to_string(),
            model: None,
            args: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CommandsConfig {
    pub setup: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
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
    pub fn load(repo_root: &Path) -> Result<Self> {
        let path = repo_root.join(CONFIG_FILE);
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let cfg: Self =
            toml::from_str(&raw).with_context(|| format!("failed to parse {}", path.display()))?;
        cfg.validate()?;
        Ok(cfg)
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
mode = "interactive" # "interactive" | "reactive"
runner = "claude"

[runtime]
max_concurrent_turns = 4
default_turns_budget = 25
turn_timeout_seconds = 1800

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
