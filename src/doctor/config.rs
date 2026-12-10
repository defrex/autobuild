//! `config` checks: both layers, the merged result, `[verify].commands`, and every structured
//! warning and 1.x finding.

use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use super::{Category, Check, Status};
use crate::config::{
    CONFIG_FILE, Config, ConfigSources, DiagnosticSeverity, LOCAL_CONFIG_LABEL, check_local_layer,
    config_diagnostics, local_config_path,
};

pub(super) struct ConfigOutcome {
    pub checks: Vec<Check>,
    pub config: Option<Config>,
}

const MIGRATE_1X_HINT: &str =
    "see the ab-guide skill's `references/migrate-1x.md` (\"Config Mapping\")";

fn read_layer(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("failed to read {}: {err}", path.display())),
    }
}

fn error_text(err: &anyhow::Error) -> String {
    format!("{err:#}")
}

pub(super) fn checks(root: &Path) -> ConfigOutcome {
    let cat = Category::Config;
    let mut checks = Vec::new();

    // 1. `autobuild.toml` alone.
    let base = read_layer(&root.join(CONFIG_FILE));
    let base_ok = match &base {
        Err(err) => {
            checks.push(
                Check::new(
                    cat,
                    "config.autobuild_toml",
                    Status::Error,
                    "cannot read autobuild.toml",
                )
                .detail(err.clone()),
            );
            false
        }
        Ok(None) => {
            checks.push(
                Check::new(
                    cat,
                    "config.autobuild_toml",
                    Status::Error,
                    "autobuild.toml is missing",
                )
                .hint("run `ab init` to write a starter autobuild.toml"),
            );
            false
        }
        Ok(Some(bytes)) => match Config::from_toml_bytes(bytes, Path::new(CONFIG_FILE)) {
            Ok(_) => {
                checks.push(Check::new(
                    cat,
                    "config.autobuild_toml",
                    Status::Ok,
                    "autobuild.toml parses and validates",
                ));
                true
            }
            Err(err) => {
                checks.push(
                    Check::new(
                        cat,
                        "config.autobuild_toml",
                        Status::Error,
                        "autobuild.toml does not load",
                    )
                    .detail(error_text(&err))
                    .hint(format!(
                        "fix autobuild.toml (every finding below is listed separately); {MIGRATE_1X_HINT} for 1.x settings"
                    )),
                );
                false
            }
        },
    };

    // 2. `.autobuild/local.toml` alone (independent of the base).
    let local = read_layer(&local_config_path(root));
    let local_ok = match &local {
        Err(err) => {
            checks.push(
                Check::new(
                    cat,
                    "config.local_toml",
                    Status::Error,
                    format!("cannot read {LOCAL_CONFIG_LABEL}"),
                )
                .detail(err.clone()),
            );
            false
        }
        Ok(None) => {
            checks.push(Check::new(
                cat,
                "config.local_toml",
                Status::Ok,
                format!("no {LOCAL_CONFIG_LABEL} (optional per-checkout overrides)"),
            ));
            true
        }
        Ok(Some(bytes)) => match check_local_layer(bytes) {
            Ok(()) => {
                checks.push(Check::new(
                    cat,
                    "config.local_toml",
                    Status::Ok,
                    format!("{LOCAL_CONFIG_LABEL} parses and uses only local settings"),
                ));
                true
            }
            Err(err) => {
                checks.push(
                    Check::new(
                        cat,
                        "config.local_toml",
                        Status::Error,
                        format!("{LOCAL_CONFIG_LABEL} does not load"),
                    )
                    .detail(error_text(&err))
                    .hint(format!(
                        "remove or move the listed keys (committed settings belong in autobuild.toml); {MIGRATE_1X_HINT} for 1.x settings"
                    )),
                );
                false
            }
        },
    };

    let src = ConfigSources {
        base: base.clone().ok().flatten(),
        local: local.clone().ok().flatten(),
    };

    // 3. The merged result.
    let config = if base_ok && local_ok {
        match Config::from_sources_at(&src, &root.join(CONFIG_FILE)) {
            Ok(cfg) => {
                checks.push(Check::new(
                    cat,
                    "config.effective",
                    Status::Ok,
                    "effective config (autobuild.toml + local overrides) is valid",
                ));
                Some(cfg)
            }
            Err(err) => {
                checks.push(
                    Check::new(
                        cat,
                        "config.effective",
                        Status::Error,
                        "the merged config is invalid",
                    )
                    .detail(error_text(&err)),
                );
                None
            }
        }
    } else {
        checks.push(Check::new(
            cat,
            "config.effective",
            Status::Skipped,
            "autobuild.toml or .autobuild/local.toml did not load",
        ));
        None
    };

    // 4. `[verify].commands`: `ab verify` refuses to run without them.
    checks.push(match &config {
        None => Check::new(
            cat,
            "config.verify_commands",
            Status::Skipped,
            "the effective config did not load",
        ),
        Some(cfg) => {
            let cmds = cfg.verify.resolved_commands();
            if cmds.is_empty() {
                Check::new(
                    cat,
                    "config.verify_commands",
                    Status::Error,
                    "[verify].commands is empty; `ab verify` cannot produce a receipt",
                )
                .hint(
                    "set `[verify].commands` in autobuild.toml to this repository's build, lint and test commands",
                )
            } else {
                Check::new(
                    cat,
                    "config.verify_commands",
                    Status::Ok,
                    format!("{} verify command(s) configured", cmds.len()),
                )
                .detail(cmds.join("\n"))
            }
        }
    });

    // 5. Every structured warning and blocking 1.x finding, one check each.
    let mut seen = HashSet::new();
    for diag in config_diagnostics(&src) {
        let kind = if diag.legacy_1x {
            "legacy_1x"
        } else {
            "warning"
        };
        let base_id = format!("config.{kind}:{}:{}", diag.file, diag.key);
        let mut id = base_id.clone();
        let mut n = 2;
        while !seen.insert(id.clone()) {
            id = format!("{base_id}#{n}");
            n += 1;
        }
        let status = match diag.severity {
            DiagnosticSeverity::Error => Status::Error,
            DiagnosticSeverity::Warn => Status::Warn,
        };
        // Keep `summary` one line; multi-line hints (e.g. a TOML snippet) go to `detail`.
        let (summary, rest) = match diag.message.split_once('\n') {
            Some((first, rest)) => (first.trim_end().to_string(), rest.trim().to_string()),
            None => (diag.message.clone(), String::new()),
        };
        let mut check = Check::new(cat, id, status, summary).detail(rest);
        if diag.legacy_1x {
            check = check.hint(MIGRATE_1X_HINT).legacy();
        }
        checks.push(check);
    }

    ConfigOutcome { checks, config }
}
