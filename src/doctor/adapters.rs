//! `tickets` and `forge` checks: adapter `validate` (read-only RPCs) and leftover 1.x tickets.

use super::{Category, Check, Ctx, Status};
use crate::service::{
    ForgeValidateResponse, Service, TicketValidateResponse, ticket_adapter_validation,
};

pub(super) struct AdapterOutcome {
    pub checks: Vec<Check>,
    pub ticket_validation: Option<TicketValidateResponse>,
    pub forge_validation: Option<ForgeValidateResponse>,
}

const SKIP_NO_CONFIG: &str = "the effective config did not load";

/// Every ready-to-run `gh label create …` command in adapter warnings. A warning lists them after
/// its first `gh label create `, separated by `; ` (label names may themselves contain `: ` or
/// `; `, so the split is on `; gh label create `).
pub(super) fn gh_label_create_commands(warnings: &[String]) -> Vec<String> {
    const CMD: &str = "gh label create ";
    let mut out = Vec::new();
    for warning in warnings {
        let Some(start) = warning.find(CMD) else {
            continue;
        };
        for part in warning[start + CMD.len()..].split(&format!("; {CMD}")) {
            let cmd = format!("{CMD}{}", part.trim_end());
            if !out.contains(&cmd) {
                out.push(cmd);
            }
        }
    }
    out
}

fn warnings_check(id: &str, cat: Category, what: &str, warnings: &[String]) -> Option<Check> {
    if warnings.is_empty() {
        return None;
    }
    Some(
        Check::new(
            cat,
            id,
            Status::Warn,
            format!("{what} reported {} warning(s)", warnings.len()),
        )
        .detail(warnings.join("\n"))
        .commands(gh_label_create_commands(warnings)),
    )
}

pub(super) fn checks(ctx: &Ctx<'_>) -> AdapterOutcome {
    let mut checks = Vec::new();
    let mut ticket_validation = None;
    let mut forge_validation = None;

    // Tickets.
    match &ctx.config {
        None => checks.push(Check::new(
            Category::Tickets,
            "tickets.validate",
            Status::Skipped,
            SKIP_NO_CONFIG,
        )),
        Some(config) if config.tickets.source == "local" => {
            checks.push(if ctx.board_present {
                Check::new(
                    Category::Tickets,
                    "tickets.validate",
                    Status::Ok,
                    "local tickets live in .autobuild/board.db",
                )
            } else {
                Check::new(
                    Category::Tickets,
                    "tickets.validate",
                    Status::Skipped,
                    ".autobuild/board.db does not exist yet",
                )
            });
            ticket_validation = Some(TicketValidateResponse {
                source: "local".to_string(),
                adapter_name: "local".to_string(),
                adapter_version: None,
                ok: true,
                errors: Vec::new(),
                warnings: Vec::new(),
            });
        }
        Some(config) => {
            let res = ticket_adapter_validation(ctx.root, config);
            let name = match &res.adapter_version {
                Some(v) => format!("`{}` {v}", res.adapter_name),
                None => format!("`{}`", res.adapter_name),
            };
            checks.push(if res.ok {
                Check::new(
                    Category::Tickets,
                    "tickets.validate",
                    Status::Ok,
                    format!("ticket adapter {name} validated (source `{}`)", res.source),
                )
            } else {
                Check::new(
                    Category::Tickets,
                    "tickets.validate",
                    Status::Error,
                    format!("ticket adapter {name} failed validation"),
                )
                .detail(res.errors.join("\n"))
                .hint("fix the listed problems, then re-run `ab doctor` (or `ab ticket validate`)")
            });
            checks.extend(warnings_check(
                "tickets.validate_warnings",
                Category::Tickets,
                "the ticket adapter",
                &res.warnings,
            ));
            ticket_validation = Some(res);
        }
    }

    let legacy_dir = crate::config::state_dir(ctx.root).join("tickets");
    if legacy_dir.is_dir() {
        checks.push(
            Check::new(
                Category::Tickets,
                "tickets.legacy_dir",
                Status::Warn,
                ".autobuild/tickets/ holds Autobuild 1.x file tickets, which 2.0 does not read",
            )
            .hint(
                "re-create the tickets you still need with `ab ticket create`, then delete the directory; see the ab-guide skill's `references/migrate-1x.md` (\"Tickets\")",
            )
            .legacy(),
        );
    }

    // Forge.
    match &ctx.config {
        None => checks.push(Check::new(
            Category::Forge,
            "forge.validate",
            Status::Skipped,
            SKIP_NO_CONFIG,
        )),
        Some(config) => match Service::validate_forge_for_config(ctx.root, config) {
            None => checks.push(Check::new(
                Category::Forge,
                "forge.validate",
                Status::Ok,
                "local forge: no adapter (builds land with `ab merge approve`)",
            )),
            Some(res) => {
                let name = match &res.adapter_version {
                    Some(v) => format!("`{}` {v}", res.adapter_name),
                    None => format!("`{}`", res.adapter_name),
                };
                checks.push(if res.ok {
                    Check::new(
                        Category::Forge,
                        "forge.validate",
                        Status::Ok,
                        format!(
                            "forge adapter {name} validated (provider `{}`)",
                            res.provider
                        ),
                    )
                } else {
                    Check::new(
                        Category::Forge,
                        "forge.validate",
                        Status::Error,
                        format!("forge adapter {name} failed validation"),
                    )
                    .detail(res.errors.join("\n"))
                    .hint("fix the listed problems, then re-run `ab doctor`")
                });
                checks.extend(warnings_check(
                    "forge.validate_warnings",
                    Category::Forge,
                    "the forge adapter",
                    &res.warnings,
                ));
                forge_validation = Some(res);
            }
        },
    }

    AdapterOutcome {
        checks,
        ticket_validation,
        forge_validation,
    }
}
