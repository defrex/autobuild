//! `config` checks: both layers, the merged result, `[verify].commands`, and every structured
//! warning and 1.x finding.

use std::collections::HashSet;
use std::path::Path;

use super::{Category, Check, Status};
use crate::config::layout::read_present;
use crate::config::{
    CONFIG_FILE, Config, ConfigSources, DiagnosticSeverity, EITHER_PRIMARY_LABEL,
    LOCAL_CONFIG_LABEL, LayoutResolution, PERSONAL_CONFIG_LABEL, check_local_layer,
    config_diagnostics, local_config_path, resolve_layout,
};

pub(super) struct ConfigOutcome {
    pub checks: Vec<Check>,
    pub config: Option<Config>,
    /// The layout resolution the checks used (docs/design/setup.md §1).
    pub layout: LayoutResolution,
}

const MIGRATE_1X_HINT: &str =
    "see the ab-guide skill's `references/migrate-1x.md` (\"Config Mapping\")";

fn read_layer(path: &Path) -> Result<Option<Vec<u8>>, String> {
    read_present(path).map_err(|err| format!("failed to read {}: {err}", path.display()))
}

fn error_text(err: &anyhow::Error) -> String {
    format!("{err:#}")
}

pub(super) fn checks(root: &Path) -> ConfigOutcome {
    let cat = Category::Config;
    let mut checks = Vec::new();
    let resolution = resolve_layout(root);
    let layout = resolution.layout();
    // On a dual-primary conflict neither file is "the" primary; local-layer messages name both.
    let primary_label = layout
        .as_ref()
        .map_or(EITHER_PRIMARY_LABEL, |l| l.primary_label());

    // 1. The selected primary alone.
    let base = match &layout {
        Ok(layout) => read_layer(&layout.primary_path()),
        Err(_) => Ok(None),
    };
    let base_ok = match (&layout, &base) {
        (Err(conflict), _) => {
            checks.push(
                Check::new(
                    cat,
                    "config.autobuild_toml",
                    Status::Error,
                    format!("two primary configs: {CONFIG_FILE} and {PERSONAL_CONFIG_LABEL}"),
                )
                .detail(format!(
                    "{}\n{}",
                    conflict.shared.display(),
                    conflict.personal.display()
                ))
                .hint(
                    "Autobuild never merges them: review the differences and move the unwanted primary aside",
                ),
            );
            false
        }
        (Ok(_), Err(err)) => {
            checks.push(
                Check::new(
                    cat,
                    "config.autobuild_toml",
                    Status::Error,
                    format!("cannot read {primary_label}"),
                )
                .detail(err.clone()),
            );
            false
        }
        (Ok(_), Ok(None)) => {
            checks.push(
                Check::new(
                    cat,
                    "config.autobuild_toml",
                    Status::Error,
                    format!("{primary_label} is missing"),
                )
                .hint(if super::fresh_non_git(root, &resolution) {
                    super::NON_GIT_INIT_HINT.to_string()
                } else {
                    format!("run `ab init` to write a starter {primary_label}")
                }),
            );
            false
        }
        (Ok(_), Ok(Some(bytes))) => {
            match Config::from_toml_bytes_as(bytes, Path::new(primary_label), primary_label) {
                Ok(_) => {
                    checks.push(Check::new(
                        cat,
                        "config.autobuild_toml",
                        Status::Ok,
                        format!("{primary_label} parses and validates"),
                    ));
                    true
                }
                Err(err) => {
                    checks.push(
                        Check::new(
                            cat,
                            "config.autobuild_toml",
                            Status::Error,
                            format!("{primary_label} does not load"),
                        )
                        .detail(error_text(&err))
                        .hint(format!(
                            "fix {primary_label} (every finding below is listed separately); {MIGRATE_1X_HINT} for 1.x settings"
                        )),
                    );
                    false
                }
            }
        }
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
        Ok(Some(bytes)) => match check_local_layer(bytes, primary_label) {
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
                        "remove or move the listed keys (primary-only settings belong in {primary_label}); {MIGRATE_1X_HINT} for 1.x settings"
                    )),
                );
                false
            }
        },
    };

    let src = ConfigSources {
        base: base.clone().ok().flatten(),
        local: local.clone().ok().flatten(),
        primary_label,
    };

    // 3. The merged result.
    let config = if layout.is_err() {
        checks.push(Check::new(
            cat,
            "config.effective",
            Status::Skipped,
            "resolve the dual-primary conflict first",
        ));
        None
    } else if base_ok && local_ok {
        let primary_path = resolution
            .primary
            .clone()
            .unwrap_or_else(|| root.join(CONFIG_FILE));
        match Config::from_sources_at(&src, &primary_path) {
            Ok(cfg) => {
                checks.push(Check::new(
                    cat,
                    "config.effective",
                    Status::Ok,
                    format!("effective config ({primary_label} + local overrides) is valid"),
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
            format!("{primary_label} or {LOCAL_CONFIG_LABEL} did not load"),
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
                .hint(format!(
                    "set `[verify].commands` in {primary_label} to this repository's build, lint and test commands"
                ))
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

    ConfigOutcome {
        checks,
        config,
        layout: resolution,
    }
}
