//! `runners` checks: every configured runner executable, `gh` for GitHub adapters,
//! `LINEAR_API_KEY` for the Linear ticket adapter, and a repo-root `.env` that 2.0 does not
//! auto-load.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use super::{Category, Check, Ctx, DoctorEnv, Status};
use crate::config::{Config, RunnerSpec};
use crate::skills::ALL_ROLES;

const CAT: Category = Category::Runners;

const CHANGE_RUNNER: &str = "change `runner` in autobuild.toml / .autobuild/local.toml";

/// The executable a runner needs, keyed for deduplication.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Need {
    /// A program looked up on `PATH` (`claude`, `codex`, `agy`, bare `cmd:<name>`).
    OnPath(String),
    /// A `cmd:` / `cmd+resume:` path containing `/` (relative to the repo root).
    File(String),
    /// `sh:` / `sh+resume:`: only `sh` is checked.
    Shell,
}

/// Every (scope, runner) pair the config can launch: each role (including `director`) and the
/// Director fallback.
fn configured_runners(config: &Config) -> Vec<(String, String)> {
    if let Some(rs) = &config.roster {
        let mut out = Vec::new();
        for (n, r) in rs.iter() {
            out.push((n.to_owned(), r.launch.runner.clone()));
            if let Some(f) = r.project_lead.as_ref().and_then(|d| d.fallback.as_ref()) {
                out.push((format!("{n}.fallback"), f.runner.clone()))
            }
        }
        return out;
    }
    let mut out: Vec<(String, String)> = ALL_ROLES
        .iter()
        .map(|role| (role.to_string(), config.resolve_role(role).runner))
        .collect();
    out.extend(
        config
            .roles
            .iter()
            .filter(|(_, r)| r.kind.is_some() && r.enabled.unwrap_or(true))
            .map(|(name, _)| (name.clone(), config.resolve_role(name).runner)),
    );
    if let Some(fb) = &config.director.fallback {
        out.push(("director.fallback".to_string(), fb.runner.clone()));
    }
    out
}

/// Whether `path` is an existing regular file we may execute.
fn is_executable(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// `which`: the first executable `name` on `path`.
pub(crate) fn find_on_path(name: &str, path: Option<&OsStr>) -> Option<PathBuf> {
    let path = path?;
    std::env::split_paths(path)
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable(candidate))
}

pub(super) fn checks(ctx: &Ctx<'_>) -> Vec<Check> {
    let Some(config) = &ctx.config else {
        return vec![Check::new(
            CAT,
            "runners.cli",
            Status::Skipped,
            "the effective config did not load",
        )];
    };
    let mut checks = runner_checks(ctx.root, config, ctx.env);
    checks.extend(github_env_checks(ctx.root, config, ctx.env));
    checks.extend(linear_env_checks(ctx.root, config, ctx.env));
    checks
}

pub(super) fn runner_checks(root: &Path, config: &Config, env: &DoctorEnv) -> Vec<Check> {
    let mut checks = Vec::new();
    let mut needs: BTreeMap<Need, Vec<String>> = BTreeMap::new();
    let mut invalid: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (scope, runner) in configured_runners(config) {
        let need = match RunnerSpec::parse(&runner) {
            Err(_) => {
                invalid.entry(runner).or_default().push(scope);
                continue;
            }
            Ok(RunnerSpec::Claude) => Need::OnPath("claude".into()),
            Ok(RunnerSpec::Codex) => Need::OnPath("codex".into()),
            Ok(RunnerSpec::Agy) => Need::OnPath("agy".into()),
            Ok(RunnerSpec::Shell { .. }) => Need::Shell,
            Ok(RunnerSpec::Exec { path, .. }) => {
                let path = path.trim();
                if path.contains('/') {
                    Need::File(path.to_string())
                } else {
                    Need::OnPath(path.to_string())
                }
            }
        };
        let label = format!("{scope} (`{runner}`)");
        let users = needs.entry(need).or_default();
        if !users.contains(&label) {
            users.push(label);
        }
    }

    for (runner, scopes) in invalid {
        let mut check = Check::new(
            CAT,
            format!("runners.spec:{runner}"),
            Status::Error,
            format!("`{runner}` is not a valid runner"),
        )
        .detail(format!(
            "used by: {}\n{}",
            scopes.join(", "),
            RunnerSpec::parse(&runner)
                .err()
                .map(|e| format!("{e:#}"))
                .unwrap_or_default()
        ));
        check = if runner == "antigravity" {
            check.hint("use `agy` (1.x called the Antigravity CLI `antigravity`)")
        } else {
            check.hint(format!(
                "set `runner` to one of {}",
                crate::config::RUNNER_SPEC_FORMS
            ))
        };
        checks.push(check);
    }

    let path = env.path.as_deref();
    for (need, users) in needs {
        let used_by = format!("used by: {}", users.join(", "));
        checks.push(match need {
            Need::OnPath(name) => match find_on_path(&name, path) {
                Some(found) => Check::new(
                    CAT,
                    format!("runners.cli:{name}"),
                    Status::Ok,
                    format!("`{name}` found at {}", found.display()),
                )
                .detail(used_by),
                None => Check::new(
                    CAT,
                    format!("runners.cli:{name}"),
                    Status::Error,
                    format!("`{name}` is not on PATH"),
                )
                .detail(used_by)
                .hint(format!("install the `{name}` CLI, or {CHANGE_RUNNER}")),
            },
            Need::File(rel) => {
                let full = root.join(&rel);
                let id = format!("runners.cli:{rel}");
                if is_executable(&full) {
                    Check::new(CAT, id, Status::Ok, format!("`{rel}` is executable"))
                        .detail(used_by)
                } else if full.exists() {
                    Check::new(
                        CAT,
                        id,
                        Status::Error,
                        format!("`{rel}` is not an executable file"),
                    )
                    .detail(used_by)
                    .hint(format!("`chmod +x {rel}`, or fix `runner`"))
                } else {
                    Check::new(CAT, id, Status::Error, format!("`{rel}` does not exist"))
                        .detail(format!(
                            "{used_by}\n(relative paths resolve against the repository root)"
                        ))
                        .hint(format!("create it, or {CHANGE_RUNNER}"))
                }
            }
            Need::Shell => match find_on_path("sh", path) {
                Some(_) => Check::new(
                    CAT,
                    "runners.cli:sh",
                    Status::Info,
                    "`sh` found; the `sh:` commands themselves are not checked",
                )
                .detail(used_by),
                None => Check::new(CAT, "runners.cli:sh", Status::Error, "`sh` is not on PATH")
                    .detail(used_by)
                    .hint(format!("install a POSIX `sh`, or {CHANGE_RUNNER}")),
            },
        });
    }
    checks
}

/// Whether any GitHub adapter is configured.
fn uses_github(config: &Config) -> bool {
    config.tickets.source == "github" || config.forge.provider == "github"
}

/// The key names `.env`-style content defines (`KEY=…` / `export KEY=…`). Values are never kept.
pub(super) fn dotenv_keys(content: &str) -> Vec<String> {
    content
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.starts_with('#') {
                return None;
            }
            let line = line.strip_prefix("export ").unwrap_or(line).trim_start();
            let (key, _) = line.split_once('=')?;
            let key = key.trim();
            (!key.is_empty() && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
                .then(|| key.to_string())
        })
        .collect()
}

pub(super) fn github_env_checks(root: &Path, config: &Config, env: &DoctorEnv) -> Vec<Check> {
    if !uses_github(config) {
        return Vec::new();
    }
    let mut checks = vec![match find_on_path("gh", env.path.as_deref()) {
        Some(found) => Check::new(
            CAT,
            "runners.gh",
            Status::Ok,
            format!("`gh` found at {}", found.display()),
        ),
        None => Check::new(
            CAT,
            "runners.gh",
            Status::Warn,
            "`gh` is not on PATH (GitHub adapters fall back to it for credentials; agents use it for PRs)",
        )
        .hint("install the GitHub CLI and run `gh auth login`, or export GITHUB_TOKEN"),
    }];

    let dotenv = root.join(".env");
    let token_set = env.var_set("GITHUB_TOKEN") || env.var_set("GH_TOKEN");
    if dotenv.is_file() && !token_set {
        let keys = fs::read(&dotenv)
            .map(|b| dotenv_keys(&String::from_utf8_lossy(&b)))
            .unwrap_or_default();
        let defined: Vec<&str> = ["GITHUB_TOKEN", "GH_TOKEN"]
            .into_iter()
            .filter(|k| keys.iter().any(|key| key == k))
            .collect();
        let hint = "2.0 does not auto-load `.env`; export the token in your shell (or a direnv `.envrc`), or run `gh auth login`";
        checks.push(if defined.is_empty() {
            Check::new(
                CAT,
                "runners.dotenv",
                Status::Info,
                "a repo-root `.env` exists, GITHUB_TOKEN / GH_TOKEN are not set, and 2.0 does not load `.env`",
            )
            .hint(hint)
        } else {
            Check::new(
                CAT,
                "runners.dotenv",
                Status::Warn,
                format!(
                    "`.env` defines {} but it is not set in this environment; 2.0 does not load `.env`",
                    defined.join(" / ")
                ),
            )
            .hint(hint)
        });
    }
    checks
}

/// Where to create the key `ab-tickets-linear` reads.
const LINEAR_API_KEY_HINT: &str =
    "export LINEAR_API_KEY (Linear → Settings → Security & access → Personal API keys)";

/// `LINEAR_API_KEY` presence for `tickets.source = "linear"`. Only presence: the key's validity
/// is the adapter's `ticket.validate` (the `adapters` checks).
pub(super) fn linear_env_checks(root: &Path, config: &Config, env: &DoctorEnv) -> Vec<Check> {
    if config.tickets.source != "linear" {
        return Vec::new();
    }
    const ID: &str = "runners.linear_api_key";
    if env.var_set("LINEAR_API_KEY") {
        return vec![Check::new(CAT, ID, Status::Ok, "LINEAR_API_KEY is set")];
    }
    let in_dotenv = fs::read(root.join(".env"))
        .map(|b| dotenv_keys(&String::from_utf8_lossy(&b)))
        .unwrap_or_default()
        .iter()
        .any(|key| key == "LINEAR_API_KEY");
    vec![if in_dotenv {
        Check::new(
            CAT,
            ID,
            Status::Warn,
            "`.env` defines LINEAR_API_KEY but it is not set in this environment; 2.0 does not load `.env`",
        )
        .hint("2.0 does not auto-load `.env`; export LINEAR_API_KEY in your shell (or a direnv `.envrc`)")
    } else {
        Check::new(
            CAT,
            ID,
            Status::Warn,
            "LINEAR_API_KEY is not set (the Linear ticket adapter authenticates with it)",
        )
        .hint(LINEAR_API_KEY_HINT)
    }]
}
