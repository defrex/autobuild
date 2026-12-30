use autobuild::service::inspection;
use std::fmt::Write as _;
use std::io::{IsTerminal, Write as _};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use clap::Parser;
use serde::Serialize;

use autobuild::board::{
    Attachment, Board, CreateTicketOptions, Message, SpecialistJob, Ticket, TurnRun,
    UpdateTicketOptions, Wake, format_attachments_inline, format_author_plain,
};
use autobuild::cli::{
    BriefingCmd, BuildCmd, Cli, Commands, MergeCmd, MsgCmd, RunnerCmd, SkillsCmd, TicketCmd,
    TimerCmd, TimezoneCmd, UpUiFlags, resolve_up_ui,
};
use autobuild::config::{Config, Layout, supervisor_log_path};
use autobuild::context::{self, RuntimeContext};
use autobuild::fixtures::{FixtureWorkspace, fixture_fixed_now};
use autobuild::runner::launch_interactive_director;
use autobuild::runner_overrides::{
    PartialRunnerOverride, RunnerListEntry, describe_runner, format_build_override_line,
    format_hold_line, format_job_override_line, format_override_line,
};
use autobuild::service::{
    BuildStartOptions, InboxChannel, InboxResponse, Service, TicketExportReport,
    TicketImportOptions, TicketImportReport, WaitResponse, parse_duration_seconds,
};
#[cfg(feature = "desktop-launcher")]
use autobuild::supervisor::lifecycle::{SupervisorBusy, supervisor_lease_live};
use autobuild::supervisor::ownership::Admission;
use autobuild::supervisor::{
    DEFAULT_LOG_BUFFER_CAPACITY, ExitAction, Supervisor, SupervisorLogBuffer, SupervisorLogSink,
};
use autobuild::tui::{
    DEFAULT_POLL_INTERVAL, TuiOptions, parse_frame_size, parse_input_script,
    render_script_to_string_at, run_live,
};
use autobuild::updates::UpdateChecker;

/// Error for a repo-wide `ab runner override` without `--ttl` (ADR 009 amendment 2026-12-21).
const MISSING_REPO_OVERRIDE_TTL: &str = "`--ttl <duration>` is required for repo-wide runner overrides (e.g. `--ttl 30m`, `--ttl 2h`); Board overrides are temporary. For a permanent role/model change, edit `autobuild.toml` (shared) or `.autobuild/local.toml` (local); both hot-reload. Per-build overrides (`--build <slug>`) may omit `--ttl`.";

/// Acts on the supervisor's [`ExitAction`] once it returned `Ok` and the TUI (if any) restored
/// the terminal: re-exec for a restart, exit 1 for an aborted one.
fn handle_exit(action: ExitAction, launch: &autobuild::restart::LaunchContext) {
    match action {
        ExitAction::Quit => {}
        ExitAction::Restart => autobuild::restart::restart_process(launch),
        ExitAction::RestartAborted(msg) => {
            eprintln!("{msg}");
            std::process::exit(1);
        }
    }
}

/// Prints ticket adapter diagnostics to stderr, one `warning:` line each, with control
/// characters stripped (not truncated). `--json` output keeps the raw strings.
fn warn_ticket_adapter_diagnostics(diagnostics: &[String]) {
    for diag in diagnostics {
        eprintln!(
            "warning: ticket adapter: {}",
            autobuild::tickets::protocol::sanitize_display(diag)
        );
    }
}

/// The human-output header for a personal tree (shared output is unchanged).
fn print_skills_layout_header(layout: autobuild::config::LayoutKind, skills_dir: &std::path::Path) {
    if layout == autobuild::config::LayoutKind::Personal {
        println!("layout: personal (skills: {})", skills_dir.display());
    }
}

fn print_skills_upgrade(report: &autobuild::skill_upgrade::UpgradeReport) {
    use autobuild::skill_upgrade::Outcome;
    print_skills_layout_header(report.layout, &report.skills_dir);
    let mut shown = 0;
    for f in &report.files {
        if f.outcome == Outcome::Current && f.evidence.is_none() {
            continue;
        }
        shown += 1;
        let mut line = format!("{:<10} {}/{}", f.outcome.as_str(), f.skill, f.file);
        if let Some(kind) = f.kind {
            line.push_str(&format!(" [{}]", kind.as_str()));
        }
        if let Some(evidence) = f.evidence {
            line.push_str(&format!(" (evidence: {})", evidence.as_str()));
        }
        println!("{line}");
        if let Some(reason) = &f.reason {
            println!("    reason: {reason}");
        }
        if let Some(c) = &f.conflict
            && matches!(f.outcome, Outcome::Conflicted | Outcome::Blocked)
        {
            println!("    live:     {}", f.live_path.display());
            println!("    pristine: {}", f.pristine_path.display());
            println!("    conflict: {}", c.conflict.display());
            if let Some(base) = &c.base {
                println!("    base:     {}", base.display());
            }
            println!("    local:    {}", c.local.display());
            println!("    incoming: {}", c.incoming.display());
            if let Some(diff3) = &c.diff3 {
                println!("    diff3:    {}", diff3.display());
            }
        }
    }
    if shown == 0 {
        println!("All Autobuild skills are current.");
    }
    let counts = report
        .counts
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(" ");
    println!("counts: {counts}");
    println!("report: {}", report.report_path.display());
    for warning in &report.warnings {
        eprintln!("warning: {warning}");
    }
    if report
        .files
        .iter()
        .any(|f| f.outcome == Outcome::Conflicted)
    {
        println!(
            "Resolve each conflict: edit the live file from `conflict` (change text only inside its hunks or after `## Repository Customizations`), copy `incoming` to the pristine path, then run `ab skills upgrade --check`."
        );
    }
}

fn print_skills_plan(report: &autobuild::skill_upgrade::PlanReport) {
    use autobuild::skill_upgrade::{Outcome, UpgradeTier};
    print_skills_layout_header(report.layout, &report.skills_dir);
    let mut shown = 0;
    for f in &report.files {
        if f.outcome == Outcome::Current {
            continue;
        }
        shown += 1;
        let mut line = format!("{:<10} {}/{}", f.outcome.as_str(), f.skill, f.file);
        if let Some(kind) = f.kind {
            line.push_str(&format!(" [{}]", kind.as_str()));
        }
        match f.customization_only {
            Some(true) => line.push_str(" (customizations only)"),
            Some(false) if f.file == "SKILL.md" => {
                line.push_str(" (edits above ## Repository Customizations)")
            }
            Some(false) => line.push_str(" (no customization slot)"),
            None => {}
        }
        println!("{line}");
        if let Some(reason) = &f.reason {
            println!("    reason: {reason}");
        }
    }
    if shown == 0 {
        println!("All Autobuild skills are current.");
    }
    let counts = report
        .counts
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(" ");
    println!("counts: {counts}");
    let explain = match report.tier_name {
        UpgradeTier::None => "",
        UpgradeTier::Mechanical => " — `ab skills upgrade` applies every change without an agent",
        UpgradeTier::Agent => {
            " — conflicts, blocked or released files, or merges over edited upstream text need an agent-led upgrade"
        }
    };
    println!(
        "tier: {} ({}){explain}",
        report.tier,
        report.tier_name.as_str()
    );
    if !report.auto_merged_skills.is_empty() {
        println!("auto-merged: {}", report.auto_merged_skills.join(", "));
    }
    for warning in &report.warnings {
        eprintln!("warning: {warning}");
    }
    println!("plan only: nothing was written; run `ab skills upgrade` to apply");
}

fn print_skills_check(report: &autobuild::skill_upgrade::CheckReport) {
    print_skills_layout_header(report.layout, &report.skills_dir);
    for v in &report.violations {
        println!("{} [{}] {}", v.path, v.rule, v.problem);
    }
    for note in &report.notes {
        println!("note: {note}");
    }
    if report.ok {
        println!("ab skills upgrade --check: ok");
    } else {
        println!(
            "ab skills upgrade --check: {} violation(s)",
            report.violations.len()
        );
    }
}

/// `ab status` restart lines (ADR 021 §4): `Restart ready: …` and/or `Restart pending …`.
fn format_restart_status_lines(
    rt: Option<&autobuild::board::restart::SupervisorRuntime>,
    req: Option<&autobuild::board::restart::RestartRequest>,
) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(rt) = rt
        && let Some(on_disk) = rt.restart_ready()
    {
        out.push(format!(
            "Restart ready: running {} → {on_disk} on disk",
            rt.running_version
        ));
    }
    if let Some(req) = req {
        out.push(format!(
            "Restart pending ({}) by {} at {}: {}",
            req.mode, req.requested_by, req.requested_at, req.reason
        ));
    }
    out
}

/// Plain-text `ab restart` output.
fn format_restart_text(res: &autobuild::service::RestartResponse) -> String {
    match (res.action.as_str(), &res.request) {
        ("requested", Some(req)) => {
            let pid = autobuild::supervisor::lifecycle::SupervisorHolder::parse(&req.incarnation)
                .map(|h| h.pid.to_string())
                .unwrap_or_else(|| req.incarnation.clone());
            let superseded = match &res.previous {
                Some(prev) => format!("; superseded pending {} request", prev.mode),
                None => String::new(),
            };
            format!(
                "Restart requested ({}) for supervisor pid {pid}: {}{superseded}\n",
                req.mode, req.reason
            )
        }
        ("cancelled", _) => "Restart request cancelled\n".to_string(),
        _ => "No restart request pending\n".to_string(),
    }
}

/// Plain-text `ab timezone` output.
fn format_timezone_text(res: &autobuild::service::TimezoneResponse) -> String {
    use autobuild::timezone::ZoneSource;
    let head = match res.source {
        ZoneSource::Unset => "UTC (unset; ab up / ab ui seed it on boot)".to_string(),
        ZoneSource::Set => match res.set_by.as_deref() {
            Some(by) => format!("{} (set by {by})", res.zone),
            None => format!("{} (set)", res.zone),
        },
        ZoneSource::Detected => format!("{} (detected)", res.zone),
    };
    let local = chrono::DateTime::parse_from_rfc3339(&res.now_local)
        .map(|d| d.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|_| res.now_local.clone());
    format!(
        "{head}\nnow: {local} {} (UTC{}) · {}\n",
        res.abbreviation, res.utc_offset, res.now_utc
    )
}

fn print_json<T: Serialize>(value: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

/// Pretty JSON plus a trailing newline: the bytes [`print_json`] prints.
fn json_text<T: Serialize>(value: &T) -> Result<String> {
    Ok(serde_json::to_string_pretty(value)? + "\n")
}

/// Writes all of `text` to stdout with one `write_all` and flushes it. A closed reader (EPIPE)
/// or any other I/O error is returned, never a panic (Rust ignores SIGPIPE, so `println!` would
/// panic instead).
fn write_stdout(text: &str) -> std::io::Result<()> {
    let mut out = std::io::stdout().lock();
    out.write_all(text.as_bytes())?;
    out.flush()
}

/// The error for an `ab inbox` / `ab wait` whose output could not be written; with `--ack` it
/// says nothing was acknowledged (the ack only commits after a successful write).
fn output_error(cmd: &str, ack: bool, err: std::io::Error) -> anyhow::Error {
    let tail = if ack {
        "; no wakes were acknowledged and no read cursors moved (they stay pending)"
    } else {
        ""
    };
    anyhow!("could not write `{cmd}` output: {err}{tail}")
}

/// One line per wake that carries no message (e.g. a Director `health_check`), so it is visible
/// in `ab inbox` / `ab wait` text output.
fn write_messageless_wakes(out: &mut String, wakes: &[autobuild::board::Wake]) {
    for w in wakes.iter().filter(|w| w.message_id.is_none()) {
        let _ = writeln!(out, "  wake #{}: {} (no message)", w.id, w.reason);
    }
}

/// Unread messages grouped under `#channel` headers, as in `ab inbox` / `ab wait` text output.
fn write_unread(out: &mut String, unread: &[InboxChannel], state_dir: &Path) {
    for ch in unread {
        let _ = writeln!(out, "\n#{}", ch.channel_id);
        for m in &ch.messages {
            let atts = m
                .attachments
                .iter()
                .map(|a| format!(" [{}]", a.label_in_state(state_dir)))
                .collect::<String>();
            let _ = writeln!(out, "{}", inbox_line(m, &atts));
        }
    }
}

/// `ab inbox` text output.
fn render_inbox_text(res: &InboxResponse, state_dir: &Path) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Inbox for `{}` (pending wakes: {}):",
        res.actor,
        res.pending_wakes.len()
    );
    write_messageless_wakes(&mut out, &res.pending_wakes);
    if res.unread.is_empty() {
        let _ = writeln!(out, "  (no unread messages)");
    }
    write_unread(&mut out, &res.unread, state_dir);
    out
}

/// `ab wait` text output (`timeout` is the requested `--timeout` in seconds).
fn render_wait_text(res: &WaitResponse, timeout: u64, repo_root: &Path) -> String {
    let mut out = String::new();
    if res.timed_out {
        let _ = writeln!(
            out,
            "Timed out waiting for `{}` after {timeout}s.",
            res.actor
        );
        return out;
    }
    let _ = writeln!(
        out,
        "Event for `{}`: {} wake(s), {} channel(s) with unread messages.",
        res.actor,
        res.wakes.len(),
        res.unread.len()
    );
    write_messageless_wakes(&mut out, &res.wakes);
    write_unread(
        &mut out,
        &res.unread,
        &autobuild::config::state_dir(repo_root),
    );
    if !res.acked_wake_ids.is_empty() {
        let _ = writeln!(out, "\n{}", acked_wakes_line(&res.acked_wake_ids));
    }
    out
}

fn emit_config_warnings(layout: &Layout, cli_json: bool) {
    if cli_json {
        return;
    }
    for warning in layout.warnings() {
        eprintln!("warning: {warning}");
    }
}

/// Resolves `--body` / `--body-file` before anything is written. `-` (on
/// either flag) reads stdin to EOF; a path is read as a file. Content is kept
/// byte-exact (no trimming) and must be UTF-8. `None` means no body was given.
fn resolve_body(
    body: Option<String>,
    body_file: Option<std::path::PathBuf>,
    stdin: &mut dyn std::io::Read,
) -> Result<Option<String>> {
    let mut read_stdin = || -> Result<String> {
        let mut buf = String::new();
        stdin
            .read_to_string(&mut buf)
            .context("failed to read ticket body from stdin")?;
        Ok(buf)
    };
    match (body, body_file) {
        (_, Some(path)) if path.as_os_str() == "-" => read_stdin().map(Some),
        (_, Some(path)) => std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read --body-file {}", path.display()))
            .map(Some),
        (Some(body), None) if body == "-" => read_stdin().map(Some),
        (body, None) => Ok(body),
    }
}

fn parse_csv_list(raw: &str, flag: &str) -> Result<Vec<String>> {
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for segment in raw.split(',') {
        let trimmed = segment.trim();
        if trimmed.is_empty() {
            bail!("invalid {flag} list `{raw}`: empty item between commas");
        }
        out.push(trimmed.to_string());
    }
    Ok(out)
}

/// Parses an `ab ticket export|import --status` list: comma-separated, at least one entry, each
/// a canonical status.
fn parse_status_filter(raw: Option<&str>) -> Result<Option<Vec<String>>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let list = parse_csv_list(raw, "--status")?;
    if list.is_empty() {
        bail!("--status must name at least one status");
    }
    for s in &list {
        autobuild::board::validate_ticket_status(s)?;
    }
    Ok(Some(list))
}

fn format_export_summary(report: &TicketExportReport) -> String {
    let counts: Vec<String> = report
        .by_status
        .iter()
        .map(|(status, n)| format!("{status} {n}"))
        .collect();
    let counts = if counts.is_empty() {
        String::new()
    } else {
        format!(" ({})", counts.join(", "))
    };
    format!(
        "Exported {} tickets{counts} to {}",
        report.count,
        report.dir.display()
    )
}

/// Human `ab ticket import` output: one line per step and deferred blocker, then a counts line.
fn format_import_lines(report: &TicketImportReport) -> Vec<String> {
    let mut lines = Vec::new();
    if report.errors.is_empty() && report.steps.is_empty() {
        lines.push("nothing to import".to_string());
        return lines;
    }
    for step in &report.steps {
        let mut detail = format!("[{}", step.status);
        if step.kind == "node" {
            detail.push_str(" | node");
        }
        detail.push(']');
        if let Some(from) = &step.from {
            detail.push_str(&format!(" ({from})"));
        }
        let mut line = match (step.action.as_str(), &step.new_id, report.dry_run) {
            ("skip", Some(new), _) => {
                format!("skip {} → {new} (already imported)", step.old_id)
            }
            (_, _, true) => format!("would create {} {detail} {}", step.old_id, step.title),
            (_, Some(new), false) => {
                format!("created {} → {new} {detail} {}", step.old_id, step.title)
            }
            _ => format!("create {} {detail} {}", step.old_id, step.title),
        };
        if let Some(parent) = &step.parent {
            line.push_str(&format!(" [parent: {parent}]"));
        }
        if !step.blocked_by.is_empty() {
            line.push_str(&format!(" [blocked by: {}]", step.blocked_by.join(", ")));
        }
        lines.push(line);
    }
    for d in &report.deferred_blocks {
        let verb = match (d.applied, report.dry_run) {
            (true, _) => "blocked",
            (false, true) => "would block",
            (false, false) => "block",
        };
        lines.push(format!(
            "{verb} {} by {} (deferred: parent/blocker cycle)",
            d.id_old, d.by_old
        ));
    }
    if report.errors.is_empty() {
        let from = format!("{} {}", report.layout.as_str(), report.origin);
        lines.push(if report.dry_run {
            format!(
                "Dry run: would create {} tickets, skip {} already imported ({from} → {}); nothing written",
                report.would_create, report.skipped, report.source
            )
        } else {
            format!(
                "Imported {} tickets, skipped {} already imported ({from} → {}); id map: {}",
                report.created,
                report.skipped,
                report.source,
                report.map_file.display()
            )
        });
    }
    lines
}

fn format_ticket_list_line(t: &Ticket) -> String {
    let kind_part = if t.kind == "node" { " | node" } else { "" };
    let mut line = format!(
        "{} [{} | {}{} -> {}] {}",
        t.id, t.status, t.priority, kind_part, t.target_branch, t.title
    );
    if !t.labels.is_empty() {
        line.push_str(&format!(" [labels: {}]", t.labels.join(", ")));
    }
    if !t.unresolved_blockers.is_empty() {
        line.push_str(&format!(" [blocked: {}]", t.unresolved_blockers.join(", ")));
    }
    line
}

/// One `ab status` build row: `<slug> [status | stage | verify:… | turns:u/b[ | PR #n state]]
/// <summary>[ BLOCKED: …]`. The PR sits inside the brackets so a summary that names the PR never
/// repeats it next to the label.
fn format_status_build_line(b: &autobuild::board::Build) -> String {
    let blocked = b
        .blocked_reason
        .as_deref()
        .map(|r| format!(" BLOCKED: {r}"))
        .unwrap_or_default();
    if let Some(summary) = b.coordination_summary() {
        return format!(
            "{} [{} | {} | {summary} | {} completion | owner {} | turns:{}/{}] {}{blocked}",
            b.slug,
            b.status,
            b.stage,
            b.completion_mode,
            b.project_lead_instance_id,
            b.turns_used,
            b.turns_budget,
            b.summary
        );
    }
    let pr = b
        .pr_inline_label()
        .map(|l| format!(" | {l}"))
        .unwrap_or_default();
    format!(
        "{} [{} | {} | verify:{} | turns:{}/{}{pr}] {}{blocked}",
        b.slug,
        b.status,
        b.stage,
        b.verify_status.as_deref().unwrap_or("—"),
        b.turns_used,
        b.turns_budget,
        b.summary,
    )
}

/// `ab build show`'s `landing:` line for a merged build: from the finalization journal's
/// `source` when present (authoritative), else the cached-PR heuristic for pre-journal rows.
fn landing_line(b: &autobuild::board::Build, source: Option<&str>) -> String {
    use autobuild::board::finalize::FinalizeSource;
    let local = || {
        if b.has_pr() {
            "local merge (PR not merged on the forge)".to_string()
        } else {
            "local merge".to_string()
        }
    };
    match source {
        Some(src) => match FinalizeSource::parse(src) {
            Some(FinalizeSource::LocalMerge) => local(),
            _ => format!("forge ({src})"),
        },
        None if b.has_pr() && b.pr_state.as_deref() == Some("merged") => {
            "forge (no finalization journal)".to_string()
        }
        None if b.has_pr() => {
            "local merge (PR not merged on the forge; no finalization journal)".to_string()
        }
        None => "local merge (no finalization journal)".to_string(),
    }
}

/// `<id> <actor> <outcome>[ ↻ resumed from X][ runner … (provenance)]` for `ab status` /
/// `ab build show`. The runner suffix appears only when an override (repo-wide, per-build or
/// per-spawn) applied.
fn format_turn_line(t: &TurnRun) -> String {
    let marker = t
        .resume_marker()
        .map(|m| format!(" {m}"))
        .unwrap_or_default();
    let runner = t
        .override_label()
        .map(|label| {
            format!(
                " runner {} ({label})",
                describe_runner(&t.runner, t.model.as_deref(), &t.runner_args)
            )
        })
        .unwrap_or_default();
    format!("{} {} {}{marker}{runner}", t.id, t.actor, t.outcome_label())
}

/// A held turn with its hold reason; a held `director` turn is a repo-wide Director hold.
fn format_held_turn_line(t: &TurnRun) -> String {
    let scope = if t.actor == "director" {
        " [Director hold: reactive Director dispatch blocked]"
    } else {
        ""
    };
    format!(
        "{} {}{scope} reason: {}",
        t.id,
        t.actor,
        t.reconcile_hold.as_deref().unwrap_or("")
    )
}

/// One `ab build reconcile` command per distinct held-turn target, in first-seen order: a build
/// turn names its slug, a `director` turn `--director`, and any other actor (a reactive custom
/// role) `--role <name>`.
fn held_turn_reconcile_hints(held: &[TurnRun], builds: &[autobuild::board::Build]) -> Vec<String> {
    let mut hints: Vec<String> = Vec::new();
    for t in held {
        let target = match &t.build_id {
            Some(id) => builds
                .iter()
                .find(|b| &b.id == id)
                .map(|b| b.slug.clone())
                .unwrap_or_else(|| "<slug>".to_string()),
            None if t.actor == "director" => "--director".to_string(),
            None => format!("--role {}", t.actor),
        };
        let hint = format!("ab build reconcile {target} --assume-dead --reason <text>");
        if !hints.contains(&hint) {
            hints.push(hint);
        }
    }
    hints
}

/// The `[...]` state of a reactive role in `ab status` text: `active`, `disabled`, or the breaker
/// pause, which keeps a `disabled; ` prefix so a paused disabled role shows both states.
fn format_reactive_role_state(r: &serde_json::Value) -> String {
    let enabled = r["enabled"] == true;
    if r["paused"] == true {
        format!(
            "{}PAUSED ({}; run `ab role resume {}`)",
            if enabled { "" } else { "disabled; " },
            r["circuit_breaker"]["reason"].as_str().unwrap_or("paused"),
            r["name"].as_str().unwrap_or_default()
        )
    } else if enabled {
        "active".to_string()
    } else {
        "disabled".to_string()
    }
}

/// `<id> <role> [<status>] exit=..[ <lineage marker>]` for `ab build show`.
fn format_job_line(j: &SpecialistJob) -> String {
    let lineage = j
        .lineage_marker()
        .map(|m| format!(" {m}"))
        .unwrap_or_default();
    let ovr = j
        .spawn_override
        .as_ref()
        .map(|o| format!(" override: {}", o.describe()))
        .unwrap_or_default();
    format!(
        "{} {} [{}] exit={:?}{lineage}{ovr}",
        j.id, j.role, j.status, j.exit_code
    )
}

fn print_ticket_show(t: &Ticket) {
    println!("{} — {}", t.id, t.title);
    println!(
        "  status: {} | priority: {} | kind: {} | target: {}",
        t.status, t.priority, t.kind, t.target_branch
    );
    if let Some(parent_id) = &t.parent_id {
        println!("  parent: {parent_id}");
    }
    if !t.labels.is_empty() {
        println!("  labels: {}", t.labels.join(", "));
    }
    if !t.assignees.is_empty() {
        println!("  assignees: {}", t.assignees.join(", "));
    }
    if !t.blocked_by.is_empty() {
        let state = if t.blockers_resolved {
            "all resolved".to_string()
        } else {
            format!("unresolved: {}", t.unresolved_blockers.join(", "))
        };
        println!("  blocked_by: {} ({state})", t.blocked_by.join(", "));
    }
    if let Some(url) = &t.external_url {
        println!("  url: {url}");
    }
    if !t.body.is_empty() {
        println!("\n{}", t.body);
    }
}

fn print_ticket_validation(res: &autobuild::service::TicketValidateResponse) {
    let status = if res.ok { "OK" } else { "FAILED" };
    let version = res
        .adapter_version
        .as_deref()
        .map(|v| format!(" v{v}"))
        .unwrap_or_default();
    println!(
        "Ticket validation {status} (source={}, adapter={}{version})",
        res.source, res.adapter_name
    );
    for warning in &res.warnings {
        eprintln!("warning: {warning}");
    }
    for err in &res.errors {
        eprintln!("error: {err}");
    }
}

fn parse_attachments(raw: &[String]) -> Result<Vec<Attachment>> {
    let mut out = Vec::new();
    for item in raw {
        let Some((kind, reference)) = item.split_once(':') else {
            bail!("invalid attachment `{item}` (expected `kind:ref`, e.g. `receipt:vfy_abc123`)");
        };
        out.push(Attachment {
            kind: kind.to_string(),
            reference: reference.to_string(),
        });
    }
    Ok(out)
}

/// Parses the command line; an unknown subcommand that 1.x had prints its 2.0 replacement.
fn parse_cli() -> Cli {
    match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) => {
            if err.kind() == clap::error::ErrorKind::InvalidSubcommand {
                let args: Vec<String> = std::env::args().skip(1).collect();
                if let Some(msg) = autobuild::cli::removed_1x_command_hint(&args) {
                    eprintln!("{msg}");
                    std::process::exit(2);
                }
            }
            err.exit()
        }
    }
}

/// `ab doctor`: resolves the main checkout without loading config (a broken or 1.x config is
/// exactly what it reports on), prints the full report, and exits non-zero on any `error`. When the
/// main checkout cannot be resolved, `--json` still prints a structured report (`setup.repo`);
/// human output prints the error.
fn run_doctor(cwd: &Path, json: bool) -> Result<()> {
    let root = match autobuild::git::resolve_main_repo_root(cwd) {
        Ok(root) => root,
        Err(err) if json => {
            print_json(&autobuild::doctor::unresolved_repo_report(&err))?;
            std::io::stdout().flush()?;
            std::process::exit(1);
        }
        Err(err) => return Err(err),
    };
    let run = autobuild::doctor::run(&root, &autobuild::doctor::DoctorEnv::from_process());
    if json {
        print_json(&run.report)?;
    } else {
        print!("{}", autobuild::doctor::render_human(&run.report, &root));
    }
    std::io::stdout().flush()?;
    if !run.report.ok {
        std::process::exit(1);
    }
    Ok(())
}

/// `ab upgrade` (ADR 030 §1, runtime.md "Binary upgrade"): handled before `Service::from_env`,
/// because global, Homebrew and standalone installs upgrade outside any repository. Exits `1`
/// when a real (non-dry) run needs a manual upgrade, or on any error.
fn run_upgrade(cwd: &Path, json: bool, opts: &autobuild::upgrade::UpgradeOptions) -> Result<()> {
    let report = autobuild::upgrade::run_from_cli(cwd, opts)?;
    if json {
        print_json(&report)?;
    } else {
        print!("{}", autobuild::upgrade::render_text(&report));
    }
    std::io::stdout().flush()?;
    if !report.ok {
        std::process::exit(1);
    }
    Ok(())
}

/// `ab skills install|uninstall (--user | --local)` (ADR 026 §2, setup §5): handled before
/// `Service::from_env`, because `--user` works outside any repository and neither needs the Board.
/// `--user` reads the surrounding repository's config only to decide whether Claude Code links
/// are wanted (any failure means "no repository"). Exits `1` when the report is not `ok`.
fn run_external_skills(
    cwd: &Path,
    json: bool,
    scope: autobuild::external_skills::Scope,
    action: autobuild::external_skills::Action,
    force: bool,
) -> Result<()> {
    use autobuild::external_skills::{self, Action, Scope, local, user};
    use autobuild::skills::SkillDistribution;

    let repo_config = |root: &Path| {
        autobuild::config::resolve_layout(root)
            .layout()
            .ok()
            .and_then(|layout| layout.load().ok())
    };
    let report = match scope {
        Scope::User => {
            let home = external_skills::home_dir(std::env::var_os("HOME"))?;
            let dist = SkillDistribution::non_role();
            match action {
                Action::Install => {
                    let claude_wanted = autobuild::git::resolve_main_repo_root(cwd)
                        .ok()
                        .and_then(|root| repo_config(&root))
                        .is_some_and(|c| c.uses_claude_runner());
                    user::install(&home, &dist, claude_wanted, force)?
                }
                Action::Uninstall => user::uninstall(&home, &dist, force)?,
            }
        }
        Scope::Local => {
            let root = autobuild::git::resolve_main_repo_root(cwd)?;
            match action {
                Action::Install => local::install(&root, repo_config(&root).as_ref(), force)?,
                Action::Uninstall => local::uninstall(&root)?,
            }
        }
    };
    if json {
        print_json(&report)?;
    } else {
        print!("{}", report.render());
    }
    std::io::stdout().flush()?;
    if !report.ok {
        std::process::exit(1);
    }
    Ok(())
}

struct InitFlags {
    shared: bool,
    yes: bool,
    overwrite_skills: bool,
    validate: bool,
    no_agent: bool,
}

/// `ab init` (ADR 022 §1, runtime.md §7): handled before `Service::from_env` because that loads
/// the config, and a broken or 1.x config must never stop the mechanical phase. Exits `0` once the
/// mechanical phase succeeds, whatever the doctor state; `--validate` exits `1` iff the report is
/// not `ok`.
fn run_init(cwd: &Path, json: bool, flags: InitFlags) -> Result<()> {
    use autobuild::init::{self, InitMode, InitOptions, ModeInputs};

    let root = autobuild::git::resolve_main_repo_root(cwd)?;
    if flags.validate {
        eprintln!("warning: `ab init --validate` is deprecated; use `ab doctor` (running it now)");
    }
    let basis = autobuild::config::resolve_layout(&root).basis;
    if flags.shared && basis == autobuild::config::layout::LayoutBasis::PersonalPrimary {
        return run_promotion(&root, json, &flags);
    }
    let env_lookup = |key: &str| std::env::var(key).ok();
    let mode = init::resolve_mode(&ModeInputs {
        no_agent: flags.no_agent,
        json,
        validate: flags.validate,
        stdin_tty: std::io::stdin().is_terminal(),
        stdout_tty: std::io::stdout().is_terminal(),
        env: &env_lookup,
    });
    let res = match init::run_with_doctor(
        &root,
        &InitOptions {
            overwrite_skills: flags.overwrite_skills,
            validate: flags.validate,
            shared: flags.shared,
        },
        &autobuild::doctor::DoctorEnv::from_process(),
    ) {
        Ok(res) => res,
        Err(err) => match err.downcast_ref::<init::InitRefusal>() {
            Some(refusal) => {
                print_init_refusal(json, &root, refusal)?;
                exit_flushed(1);
            }
            None => return Err(err),
        },
    };
    let report = res
        .doctor
        .clone()
        .expect("run_with_doctor always sets the report");

    if json {
        print_json(&res)?;
    } else {
        print_init_summary(&res, &report, &root);
        match mode {
            InitMode::Interactive if report.state != autobuild::doctor::RepoState::Healthy => {
                run_setup_agent(&root, &report, res.repair)?;
            }
            _ => {
                for line in init::next_steps(&report) {
                    println!("{line}");
                }
            }
        }
    }
    std::io::stdout().flush()?;
    if flags.validate && !report.ok {
        std::process::exit(1);
    }
    Ok(())
}

/// Prints an `ab init` promotion refusal and exits `1`: `{error, remedy, layout, preview?}` on
/// stdout with `--json` (the only output), else `error:` / `hint:` on stderr.
fn refuse_promotion(
    json: bool,
    root: &Path,
    refusal: &autobuild::init::InitRefusal,
    preview: Option<&autobuild::init::promote::PromotionPlan>,
) -> ! {
    let _ = print_refusal_with_preview(json, root, &refusal.message(), &refusal.remedy(), preview);
    exit_flushed(1)
}

/// `ab init --shared` on a personal setup: promotion (docs/design/setup.md §4). Previews, gets
/// consent (`--yes`, or a prompt in an interactive terminal), executes, then runs `ab doctor`.
/// Never launches the setup agent.
fn run_promotion(root: &Path, json: bool, flags: &InitFlags) -> Result<()> {
    use autobuild::init::promote::{self, Confirm, PromoteError};
    use autobuild::init::{InitMode, InitRefusal, ModeInputs};

    if let Some(interrupted) = promote::unfinished(root)
        .unwrap_or_else(|refusal| refuse_promotion(json, root, &refusal, None))
    {
        refuse_promotion(
            json,
            root,
            &InitRefusal::PromotionInterrupted(Box::new(interrupted)),
            None,
        );
    }
    if flags.overwrite_skills {
        refuse_promotion(json, root, &InitRefusal::PromotionWithOverwrite, None);
    }
    let plan =
        promote::plan(root).unwrap_or_else(|refusal| refuse_promotion(json, root, &refusal, None));
    if !json {
        print!("{}", plan.render());
        std::io::stdout().flush()?;
    }
    let env_lookup = |key: &str| std::env::var(key).ok();
    let interactive = autobuild::init::resolve_mode(&ModeInputs {
        no_agent: false,
        json,
        validate: false,
        stdin_tty: std::io::stdin().is_terminal(),
        stdout_tty: std::io::stdout().is_terminal(),
        env: &env_lookup,
    }) == InitMode::Interactive;
    match promote::confirmation(flags.yes, json, interactive) {
        Confirm::Yes => {}
        Confirm::Refuse => {
            refuse_promotion(json, root, &InitRefusal::ConfirmationRequired, Some(&plan))
        }
        Confirm::Prompt => {
            eprint!("Share this setup? [y/N] ");
            std::io::stderr().flush()?;
            if !promote::read_confirmation(&mut std::io::stdin().lock())? {
                eprintln!("Promotion cancelled; nothing changed.");
                std::process::exit(1);
            }
        }
    }

    let report = match promote::execute(&plan) {
        Ok(report) => report,
        Err(PromoteError::Refused(refusal)) => refuse_promotion(json, root, &refusal, Some(&plan)),
        Err(err) => {
            let (cause, rolled_back, leftovers, recovery) = match &err {
                PromoteError::RolledBack { cause } => (cause.clone(), true, Vec::new(), Vec::new()),
                PromoteError::Incomplete {
                    cause,
                    leftovers,
                    recovery,
                } => (cause.clone(), false, leftovers.clone(), recovery.clone()),
                other => (other.to_string(), false, Vec::new(), Vec::new()),
            };
            if json {
                print_json(&serde_json::json!({
                    "error": err.to_string(),
                    "cause": cause,
                    "rolled_back": rolled_back,
                    "leftovers": leftovers,
                    "recovery": recovery,
                    "layout": autobuild::config::resolve_layout(root),
                }))?;
                std::io::stdout().flush()?;
            } else if rolled_back {
                eprintln!("error: promotion failed: {cause}; rolled back, nothing changed");
            } else {
                eprintln!("error: promotion failed: {cause}; the rollback was incomplete");
                for l in &leftovers {
                    eprintln!("  left: {} ({})", l.path, l.reason);
                }
                if !recovery.is_empty() {
                    eprintln!("hint: review the paths above, then from the repository root run:");
                    for c in &recovery {
                        eprintln!("  {c}");
                    }
                }
            }
            std::process::exit(1);
        }
    };

    let run = autobuild::doctor::run(root, &autobuild::doctor::DoctorEnv::from_process());
    let doctor = run.report;
    if json {
        let config_error = Config::load(root).err().map(|e| format!("{e:#}"));
        let res = autobuild::service::InitResponse {
            repo_root: root.display().to_string(),
            db_path: autobuild::config::board_db_path(root).display().to_string(),
            layout: autobuild::config::resolve_layout(root),
            repair: true,
            config_created: false,
            skills_installed: report.skills.clone(),
            claude_skills_synced: report
                .claude_links
                .iter()
                .map(|l| l.rsplit('/').next().unwrap_or(l).to_string())
                .collect(),
            legacy_skills_detected: Vec::new(),
            git_excludes_added: Vec::new(),
            warnings: report.warnings.clone(),
            config_error,
            guide: autobuild::init::guide_pointers(root, &doctor),
            ticket_validation: None,
            forge_validation: None,
            doctor: Some(doctor.clone()),
            promotion: Some(autobuild::service::PromotionResult {
                preview: plan,
                report,
            }),
        };
        print_json(&res)?;
    } else {
        println!();
        print!("{}", report.render());
        println!();
        print!("{}", autobuild::doctor::render_human(&doctor, root));
    }
    std::io::stdout().flush()?;
    if flags.validate && !doctor.ok {
        std::process::exit(1);
    }
    Ok(())
}

/// Interactive `ab init`: launches the preferred coding CLI as a setup agent, or prints the next
/// steps when none is on `PATH` (or it fails to start).
fn run_setup_agent(
    root: &Path,
    report: &autobuild::doctor::DoctorReport,
    repair: bool,
) -> Result<()> {
    use autobuild::init;

    let Some((cli, exe)) = select_setup_cli(root) else {
        for line in init::next_steps(report) {
            println!("{line}");
        }
        println!(
            "No supported coding CLI (`claude`, `codex`, `agy`) was found on PATH: install one and re-run `ab init`, or ask your coding agent to read {} and get `ab doctor` healthy.",
            init::guide_pointer(report)
        );
        return Ok(());
    };
    println!("Launching {} to finish setup...", cli.as_str());
    std::io::stdout().flush()?;
    let prompt = init::setup_prompt(root, report, repair);
    match init::launch_setup_agent(root, cli, &exe, &prompt, None) {
        Ok(_) => {
            println!("Setup session ended; run `ab doctor` to check the repository.");
        }
        Err(err) => {
            eprintln!("warning: {err:#}");
            for line in init::next_steps(report) {
                println!("{line}");
            }
        }
    }
    Ok(())
}

/// Flushes stdout (so piped callers never lose buffered output) and exits with `code`.
fn exit_flushed(code: i32) -> ! {
    let _ = std::io::stdout().flush();
    std::process::exit(code)
}

/// An [`autobuild::init::InitRefusal`] (refused before writing anything, setup §2): the reason,
/// the remedy, and the unchanged checkout's layout (`{error, remedy, layout}` under `--json`).
fn print_init_refusal(
    json: bool,
    root: &Path,
    refusal: &autobuild::init::InitRefusal,
) -> Result<()> {
    print_refusal(json, root, &refusal.message(), &refusal.remedy())
}

/// `error:` / `hint:` on stderr, or `{error, remedy, layout}` on stdout under `--json`.
fn print_refusal(json: bool, root: &Path, message: &str, remedy: &str) -> Result<()> {
    print_refusal_with_preview(json, root, message, remedy, None)
}

/// [`print_refusal`], plus the promotion `preview` in the `--json` document when there is one.
fn print_refusal_with_preview(
    json: bool,
    root: &Path,
    message: &str,
    remedy: &str,
    preview: Option<&autobuild::init::promote::PromotionPlan>,
) -> Result<()> {
    if json {
        let mut value = serde_json::json!({
            "error": message,
            "remedy": remedy,
            "layout": autobuild::config::resolve_layout(root),
        });
        if let Some(preview) = preview {
            value["preview"] = serde_json::to_value(preview).unwrap_or_default();
        }
        print_json(&value)?;
        std::io::stdout().flush()?;
    } else {
        eprintln!("error: {message}");
        eprintln!("hint: {remedy}");
    }
    Ok(())
}

/// The human `ab init` summary followed by the doctor report (shared by `ab init` and the first
/// `ab up`).
fn print_init_summary(
    res: &autobuild::service::InitResponse,
    report: &autobuild::doctor::DoctorReport,
    root: &Path,
) {
    println!("Initialized Autobuild 2.0 in {}", res.repo_root);
    if let Some(kind) = res.layout.kind {
        let repair = if res.repair { " (repair)" } else { "" };
        println!("  layout: {kind}{repair}");
    }
    println!("  board: {}", res.db_path);
    if res.config_created
        && let Some(primary) = &res.layout.primary
    {
        let shown = primary.strip_prefix(root).unwrap_or(primary);
        println!("  created: {}", shown.display());
    }
    if !res.skills_installed.is_empty() {
        println!("  skills: {}", res.skills_installed.join(", "));
    }
    if !res.claude_skills_synced.is_empty() {
        println!("  claude skills: {}", res.claude_skills_synced.join(", "));
    }
    for pattern in &res.git_excludes_added {
        println!("  git exclude: {pattern}");
    }
    for warning in &res.warnings {
        eprintln!("warning: {warning}");
    }
    println!();
    print!("{}", autobuild::doctor::render_human(report, root));
    println!();
}

/// The coding CLI that hosts an interactive setup session: the intake or Project Lead runner
/// when it is a supported CLI on `PATH`, else the first supported one found.
fn select_setup_cli(root: &Path) -> Option<(autobuild::init::SetupCli, std::path::PathBuf)> {
    let preferred = Config::load(root)
        .ok()
        .and_then(|c| c.setup_runner().map(str::to_owned));
    let path = std::env::var_os("PATH");
    autobuild::init::select_setup_cli(preferred.as_deref(), path.as_deref())
}

/// The first-run gate of `ab up` (setup §2, runtime.md §7): runs before the Board is opened, the
/// supervisor lease is taken or the TUI starts. Returns `Ok` to continue into normal startup;
/// otherwise prints what to do next and exits `1` without dispatching anything.
fn prepare_up(cwd: &Path, json: bool) -> Result<()> {
    use autobuild::doctor::{self, DoctorEnv};
    use autobuild::first_run::{self, UpGate};
    use autobuild::init::{self, InitMode, InitOptions, ModeInputs};

    // The inherited-`AB_REPO_ROOT` guard refuses here, before anything is written.
    let root = autobuild::git::resolve_main_repo_root(cwd)?;
    let resolution = autobuild::config::resolve_layout(&root);
    let resume = match first_run::classify(&resolution, first_run::is_pending(&root)) {
        UpGate::Proceed => return Ok(()),
        UpGate::Conflict => {
            // Doctor-style diagnostics (read-only), then the refusal.
            let run = doctor::run(&root, &DoctorEnv::from_process());
            if json {
                print_json(&run.report)?;
            } else {
                print!("{}", doctor::render_human(&run.report, &root));
            }
            let refusal = init::InitRefusal::Conflict(
                autobuild::config::layout::LayoutConflict::for_root(&root),
            );
            eprintln!("error: {}", refusal.message());
            eprintln!("hint: {}", refusal.remedy());
            exit_flushed(1);
        }
        UpGate::SharedRepair { indicators } => {
            print_refusal(
                json,
                &root,
                &format!(
                    "this checkout has shared Autobuild files ({}) but no autobuild.toml",
                    indicators.join(", ")
                ),
                "run `ab init` to repair the shared setup, then `ab up`",
            )?;
            exit_flushed(1);
        }
        UpGate::FirstRun { resume } => resume,
    };

    if resume {
        eprintln!("[ab up] resuming unfinished Autobuild setup");
    } else {
        eprintln!("[ab up] no Autobuild setup found; preparing a personal setup");
    }
    let res =
        match init::run_with_doctor(&root, &InitOptions::default(), &DoctorEnv::from_process()) {
            Ok(res) => res,
            Err(err) => match err.downcast_ref::<init::InitRefusal>() {
                Some(refusal) => {
                    print_init_refusal(json, &root, refusal)?;
                    exit_flushed(1);
                }
                None => return Err(err),
            },
        };
    // Before any doctor gating, so a later failure (or a crash) leaves setup pending.
    first_run::mark_pending(&root)?;
    let report = res
        .doctor
        .clone()
        .expect("run_with_doctor always sets the report");
    if json {
        print_json(&res)?;
    } else {
        print_init_summary(&res, &report, &root);
    }
    std::io::stdout().flush()?;

    let setup_complete = |root: &Path| -> Result<()> {
        first_run::clear_pending(root)?;
        eprintln!("[ab up] setup complete; starting Autobuild.");
        Ok(())
    };
    if report.ok {
        return setup_complete(&root);
    }

    let env_lookup = |key: &str| std::env::var(key).ok();
    let mode = init::resolve_mode(&ModeInputs {
        no_agent: false,
        json,
        validate: false,
        stdin_tty: std::io::stdin().is_terminal(),
        stdout_tty: std::io::stdout().is_terminal(),
        env: &env_lookup,
    });
    // Next steps (human output only), then exit 1 without starting anything.
    let unfinished = |report: &autobuild::doctor::DoctorReport, extra: &str| -> ! {
        if !json {
            for line in init::next_steps_for(report, init::SetupCommand::Up) {
                println!("{line}");
            }
            println!("{extra}");
        }
        eprintln!("[ab up] setup is not finished; nothing was started");
        exit_flushed(1)
    };
    if let InitMode::Agent(_) = mode {
        unfinished(
            &report,
            "Then run `ab up` again (in a human terminal, `ab up` can finish setup with a coding agent).",
        );
    }

    let Some((cli, exe)) = select_setup_cli(&root) else {
        unfinished(
            &report,
            &format!(
                "No supported coding CLI (`claude`, `codex`, `agy`) was found on PATH: install one and re-run `ab up`, or ask your coding agent to read {} and get `ab doctor` healthy, then re-run `ab up`.",
                init::guide_pointer(&report)
            ),
        );
    };
    println!("Launching {} to finish setup...", cli.as_str());
    std::io::stdout().flush()?;
    let prompt = init::setup_prompt(&root, &report, res.repair);
    let status = match init::launch_setup_agent(&root, cli, &exe, &prompt, None) {
        Ok(status) => status,
        Err(err) => {
            eprintln!("warning: {err:#}");
            unfinished(
                &report,
                "Fix the launch problem, then re-run `ab up` to resume setup.",
            );
        }
    };
    if !status.success() {
        println!(
            "Setup was cancelled; nothing was started. Your edits are kept in .autobuild/; re-run `ab up` to resume."
        );
        exit_flushed(1);
    }
    let run = doctor::run(&root, &DoctorEnv::from_process());
    if !run.report.ok {
        println!();
        print!("{}", doctor::render_human(&run.report, &root));
        println!();
        unfinished(
            &run.report,
            "Setup is not finished; re-run `ab up` to resume setup.",
        );
    }
    setup_complete(&root)
}

#[cfg(feature = "desktop-launcher")]
fn run_attached(
    svc: &Service,
    shutdown: Option<Arc<AtomicBool>>,
    launch: autobuild::restart::LaunchContext,
) -> Result<()> {
    svc.open_board()?;
    svc.seed_display_timezone()?;
    let mut opts = TuiOptions::with_launch(svc.repo_root.clone(), None, launch);
    opts.external_shutdown = shutdown;
    opts.update_checker = UpdateChecker::start(&svc.layout, &svc.config.updates);
    run_live(opts).map(|_| ())
}

fn check_up(ctx: &mut RuntimeContext, grants: &[std::path::PathBuf]) -> Result<()> {
    if !grants.is_empty()
        && (autobuild::service::caller()? != "user"
            || context::managed()
            || std::env::var_os("AB_BUILD").is_some())
    {
        bail!("--handoff-from requires a standalone user")
    }
    autobuild::restart::validate_record(ctx, !grants.is_empty())
}
fn inspect_checkout(ctx: &RuntimeContext, base: &str) -> Result<()> {
    let name = ctx.selected.as_ref().context("missing checkout")?;
    let root = &ctx.identity.checkouts[name].main_root;
    let head = if autobuild::git::ref_exists(root, "HEAD")? {
        Some(autobuild::git::head_sha(root)?)
    } else {
        None
    };
    print_json(
        &serde_json::json!({"board_id":ctx.identity.id,"name":name,"main_root":root,"head":head,"base_branch":base}),
    )
}
fn ticket_input(cmd: &mut TicketCmd) -> Option<&mut String> {
    match cmd {
        TicketCmd::Show { id }
        | TicketCmd::Update { id, .. }
        | TicketCmd::Block { id, .. }
        | TicketCmd::Unblock { id, .. } => Some(id),
        _ => None,
    }
}
fn select_tracker(
    ctx: &RuntimeContext,
    name: Option<&str>,
    id: Option<&mut String>,
    writing: bool,
    actor: String,
) -> Result<Service> {
    use autobuild::tickets::identity::TicketKey;
    let p = ctx.current();
    let mut choices = std::collections::BTreeMap::new();
    let key = id
        .as_deref()
        .map(|s| TicketKey::parse(s))
        .transpose()?
        .flatten();
    for (alias, cfg) in &p.trackers {
        if name.is_some_and(|n| n != alias) || key.as_ref().is_some_and(|k| k.0 != cfg.source_id())
        {
            continue;
        }
        choices.entry(cfg.source_id()).or_insert(alias);
    }
    if choices.is_empty() {
        bail!("unknown or mismatched tracker binding")
    }
    let select = |name: &str| -> Result<Service> {
        let svc = Service::for_tracker(ctx, name, actor.clone())?;
        if writing && svc.config.tickets.project_lead.is_none() {
            bail!("select a tracker project_lead for intake")
        }
        Ok(svc)
    };
    if choices.len() == 1 {
        return select(choices.into_values().next().unwrap());
    }
    let Some(id) = id else {
        bail!(
            "select --source from {:?}",
            choices.values().collect::<Vec<_>>()
        )
    };
    let mut found = Vec::new();
    for name in choices.values() {
        let svc = Service::for_tracker(ctx, name, actor.clone())?;
        if let Some(canonical) = svc
            .probe_ticket(id)
            .with_context(|| format!("incomplete lookup in {name}"))?
        {
            found.push((*name, canonical))
        }
    }
    if found.is_empty() {
        bail!("ticket not found: {id}")
    }
    if found.len() != 1 {
        bail!(
            "ambiguous ticket {id}, select --source from {:?}",
            found.iter().map(|(n, _)| n).collect::<Vec<_>>()
        )
    }
    let (name, canonical) = found.pop().unwrap();
    *id = TicketKey(p.tracker(name)?.source_id(), canonical).link();
    select(name)
}

fn ticket_json(svc: &Service, value: &impl Serialize) -> Result<()> {
    let mut v = serde_json::to_value(value)?;
    if svc.profile_tracker() {
        let source = svc.config.tickets.source_id();
        v["source_id"] = serde_json::json!(source.0);
        if let Some(id) = v
            .get("ticket")
            .unwrap_or(&v)
            .get("id")
            .and_then(|x| x.as_str())
            .map(str::to_owned)
        {
            v["ticket_ref"] =
                serde_json::json!(autobuild::tickets::identity::TicketKey(source, id).link());
        }
    }
    print_json(&v)
}

fn landing_args(cmd: &Commands) -> Result<Option<(Option<&str>, Option<&str>)>> {
    match cmd {
        Commands::Merge {
            cmd: MergeCmd::Approve { slug, change, .. } | MergeCmd::Complete { slug, change, .. },
        } => Ok(Some((Some(slug), change.as_deref()))),
        Commands::Build {
            cmd:
                BuildCmd::Update {
                    build,
                    change,
                    pr,
                    pr_number,
                    clear_pr,
                    ..
                },
        } => {
            let linked = pr.is_some() || pr_number.is_some() || *clear_pr;
            anyhow::ensure!(linked || change.is_none(), "--change requires a PR update");
            Ok(linked.then_some((build.as_deref(), change.as_deref())))
        }
        _ => Ok(None),
    }
}
fn run_profile(mut cli: Cli, path: &Path) -> Result<()> {
    use Commands::*;
    let as_flag = match &cli.command {
        Msg {
            cmd: MsgCmd::Post { as_actor, .. },
        }
        | Inbox { as_actor, .. } => Some(as_actor.as_deref()),
        Up { tui: true, .. } => bail!("profile supervision is headless, omit --tui"),
        #[cfg(feature = "desktop-launcher")]
        Up {
            choose: Some(_), ..
        } => bail!("--choose conflicts with --profile"),
        Up { .. }
        | Ui { .. }
        | Agent { .. }
        | Worktree { .. }
        | Verify { .. }
        | Merge { .. }
        | Build {
            cmd:
                BuildCmd::List { .. }
                | BuildCmd::Show { .. }
                | BuildCmd::Update { .. }
                | BuildCmd::Complete { .. }
                | BuildCmd::Abort { .. },
        }
        | Status { .. }
        | Msg {
            cmd: MsgCmd::Read { .. },
        }
        | Build {
            cmd: BuildCmd::Start { .. },
        }
        | Ticket { .. }
        | Restart { .. }
        | Spawn { .. }
        | Terminate { .. }
        | Dm { .. }
        | Timer { .. }
        | Role {
            cmd: autobuild::cli::RoleCommands::Resume { .. },
        } => None,
        Director { .. }
        | Init { .. }
        | Doctor
        | Role {
            cmd: autobuild::cli::RoleCommands::List { .. },
        }
        | Schedule { .. }
        | Channel { .. }
        | Wait { .. }
        | Build { .. }
        | Msg {
            cmd: MsgCmd::PinSummary { .. },
        }
        | Briefing { .. }
        | Timezone { .. }
        | Runner { .. }
        | Upgrade { .. }
        | Skills { .. }
        | Tail { .. } => bail!("command unavailable for a profile Board"),
    };
    let actor = match as_flag {
        Some(flag) => autobuild::service::message_caller(flag)?,
        None => autobuild::service::caller()?,
    };
    if matches!(cli.command, Restart { .. }) && actor != "user" {
        bail!("permission denied: profile restart requires user")
    }
    let require_user = || -> Result<()> {
        if actor != "user" {
            bail!("user required")
        }
        Ok(())
    };
    if actor != "user"
        && !autobuild::board::is_external_agent_actor(&actor)
        && (!context::managed() || std::env::var_os("AB_TURN_ID").is_none())
    {
        bail!("managed turn required")
    }
    let mut ctx = if matches!(cli.command, Up { .. }) && !context::managed() {
        RuntimeContext::profile_for_up(path)?
    } else {
        RuntimeContext::profile(path)?
    };
    if let Ui {
        fixture,
        dump_frame,
        keys,
        ..
    } = cli.command
    {
        require_user()?;
        anyhow::ensure!(fixture.is_none(), "--fixture conflicts with --profile");
        ctx.validate_launch(&std::env::current_dir()?, None, false, false)?;
        ctx.open_existing()?;
        if let Some(size) = dump_frame {
            let (w, h) = parse_frame_size(&size)?;
            let events = keys
                .as_deref()
                .map(parse_input_script)
                .transpose()?
                .unwrap_or_default();
            println!("{}", autobuild::tui::render_profile(ctx, w, h, &events)?);
            return Ok(());
        }
        anyhow::ensure!(
            std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
            "profile ui requires an interactive TTY or --dump-frame"
        );
        let mut opts = TuiOptions::standalone(ctx.identity.state.clone(), None);
        opts.profile = Some(Arc::new(ctx));
        return run_live(opts).map(|_| ());
    }
    let inspect = matches!(cli.command, Status { checkout, .. } if checkout || cli.repo.is_some());
    if matches!(
        cli.command,
        Build {
            cmd: BuildCmd::Complete { .. }
                | BuildCmd::Abort { .. }
                | BuildCmd::List { .. }
                | BuildCmd::Show { .. }
        } | Agent { .. }
    ) {
        ctx.validate_launch(&std::env::current_dir()?, None, false, false)?;
        let _guard = ctx.writer()?;
        return run_repo_command(
            cli.command,
            cli.json,
            Service::for_profile_spawn(&ctx, actor),
            None,
        );
    }
    if let Some((slug, name)) = landing_args(&cli.command)? {
        ctx.validate_launch(&std::env::current_dir()?, None, false, false)?;
        let _guard = ctx.writer()?;
        let svc = Service::for_profile_spawn(&ctx, actor);
        let svc = if matches!(cli.command, Merge { .. }) {
            svc.select_merge(
                Some(&ctx),
                slug.context("missing merge build")?,
                name,
                cli.repo.as_deref(),
            )?
        } else {
            svc.select_landing(Some(&ctx), slug, name, cli.repo.as_deref())?
        };
        return run_repo_command(cli.command, cli.json, svc, None);
    }
    if matches!(
        cli.command,
        Build {
            cmd: BuildCmd::Update { .. }
        }
    ) {
        bail!("profile build update requires a PR update")
    }
    if let Verify { build, change } = cli.command {
        ctx.validate_launch(&std::env::current_dir()?, None, false, false)?;
        let _guard = ctx.writer()?;
        return render_verify(
            autobuild::service::verification::profile(
                &ctx,
                &actor,
                build,
                change.as_deref(),
                cli.repo.as_deref(),
            )?,
            cli.json,
        );
    }
    if let Worktree { cmd } = cli.command {
        ctx.validate_launch(&std::env::current_dir()?, None, false, false)?;
        let _guard = ctx.writer()?;
        return render_worktrees(
            autobuild::service::worktree::profile(&ctx, &actor, cli.repo.as_deref(), cmd)?,
            cli.json,
        );
    }
    ctx.validate(&std::env::current_dir()?, cli.repo.as_deref(), inspect)?;
    if let Up { handoff_from, .. } = &cli.command {
        let mut launch = autobuild::restart::LaunchContext::capture();
        check_up(&mut ctx, handoff_from)?;
        let admission = ctx.admit(handoff_from)?;
        launch.bind(&ctx.identity)?;
        let shutdown = Arc::new(AtomicBool::new(false));
        let signal = Arc::clone(&shutdown);
        ctrlc::set_handler(move || {
            if signal.swap(true, Ordering::SeqCst) {
                std::process::exit(130)
            }
        })?;
        eprintln!(
            "[ab up] supervising Board {} at {}",
            ctx.identity.id,
            ctx.identity.state.display()
        );
        let mut sup = Supervisor::for_profile(ctx, admission).with_restart(
            Arc::new(AtomicBool::new(false)),
            autobuild::restart::probe_command(&launch),
        );
        sup.run_until_shutdown(shutdown)?;
        let action = sup.exit_action();
        drop(sup);
        handle_exit(action, &launch);
        return Ok(());
    }
    let _guard = ctx.writer()?;
    let p = ctx.current();
    if inspect {
        return inspect_checkout(&ctx, &p.repos[ctx.selected.as_ref().unwrap()].base_branch);
    }
    if let Build {
        cmd: BuildCmd::Start {
            ticket_id, target, ..
        },
    } = &mut cli.command
    {
        ctx.open_existing()?;
        anyhow::ensure!(target.is_none(), "--target requires worktree provisioning");
        let svc = select_tracker(&ctx, cli.source.as_deref(), Some(ticket_id), false, actor)?;
        return run_repo_command(cli.command, cli.json, svc, None);
    }
    if let Ticket { mut cmd } = cli.command {
        let writing = matches!(
            &cmd,
            TicketCmd::Create { .. }
                | TicketCmd::Block { .. }
                | TicketCmd::Unblock { .. }
                | TicketCmd::Update { .. }
                | TicketCmd::Import { dry_run: false, .. }
        );
        let svc = select_tracker(
            &ctx,
            cli.source.as_deref(),
            ticket_input(&mut cmd),
            writing,
            actor,
        )?;
        return run_repo_command(Ticket { cmd }, cli.json, svc, None);
    }
    let mut board = ctx.open_existing()?;
    if let Spawn {
        name: None,
        reply_to: None,
        ref role,
        ..
    } = cli.command
    {
        autobuild::skills::profile_skill(p, role)?;
        return run_repo_command(
            cli.command,
            cli.json,
            Service::for_profile_spawn(&ctx, actor),
            None,
        );
    }
    match cli.command {
        Spawn {
            change,
            role,
            dir,
            name,
            prompt,
            reply_to,
            thread,
            build,
            force,
            fresh,
            runner,
            model,
            args,
        } => {
            if build.is_some()
                || change.is_some()
                || force
                || fresh
                || runner.is_some()
                || model.is_some()
                || !args.is_empty()
            {
                bail!("Build and runner flags are unavailable for standalone assignments")
            }
            let output = board.assign(
                p,
                &actor,
                autobuild::board::assignments::Request {
                    role: &role,
                    dir: dir.as_deref().context("--dir required")?,
                    name: name.as_deref(),
                    prompt: prompt.as_deref().context("--prompt required")?,
                    channel: &autobuild::board::normalize_channel_id(
                        &reply_to.context("--reply-to required")?,
                    ),
                    thread,
                },
            )?;
            if cli.json {
                print_json(&output)
            } else {
                println!(
                    "{} {} {} {}",
                    output.address, output.role, output.home, output.assignment_id
                );
                Ok(())
            }
        }
        Terminate { address } => {
            board.terminate_assignment(p, &actor, &address)?;
            print_json(&serde_json::json!({"termination_requested":address}))
        }
        Role {
            cmd: autobuild::cli::RoleCommands::Resume { name, .. },
        } => {
            require_user()?;
            if !p
                .roster
                .get(&name)
                .is_some_and(|r| r.kind == autobuild::config::roster::Kind::Reactive)
                && board.chat_agent(&name)?.is_none()
            {
                bail!("unknown reactive role")
            }
            print_json(&board.resume_role(&name, &actor)?)
        }
        Dm { cmd } => {
            use autobuild::cli::DmCommands::*;
            require_user()?;
            match cmd {
                New { runner, model, dir } => {
                    let (agent, ch) = Service::chat_at(
                        &mut board,
                        &runner,
                        model.as_deref(),
                        std::env::var_os("PATH").as_deref(),
                        dir.as_deref().context("--dir required")?,
                    )?;
                    if cli.json {
                        print_json(
                            &serde_json::json!({"id":ch.id,"peer":agent.peer,"runner":agent.runner,"model":agent.model}),
                        )
                    } else {
                        println!("{} {}", agent.peer, ch.id);
                        Ok(())
                    }
                }
                Open { peer } => {
                    let peer = board.profile_target(p, peer.trim_start_matches('@'))?;
                    let id = board.ensure_dm_channel(&peer)?;
                    board.unarchive_dm(&peer)?;
                    if cli.json {
                        print_json(&board.get_channel(&id)?)
                    } else {
                        println!("{id}");
                        Ok(())
                    }
                }
                Archive { peer } => {
                    let peer = autobuild::board::instances::recipient(board.conn(), &peer)?;
                    print_json(&board.archive_dm(&peer)?.channel)
                }
                List { archived } => print_json(
                    &board
                        .list_dm_channels()?
                        .into_iter()
                        .map(|(ch, _)| ch)
                        .filter(|ch| ch.archived_at.is_some() == archived)
                        .collect::<Vec<_>>(),
                ),
            }
        }
        Timer { cmd } => match cmd {
            TimerCmd::Set {
                delay,
                note,
                channel,
                target,
            } => {
                let target = board.profile_target(
                    p,
                    target.as_deref().unwrap_or(&actor).trim_start_matches('@'),
                )?;
                if actor != "user" && target != actor {
                    bail!("only self timers allowed")
                }
                let channel =
                    autobuild::board::normalize_channel_id(channel.as_deref().unwrap_or("general"));
                let ch = board.get_channel(&channel)?.context("unknown channel")?;
                if ch.archived_at.is_some()
                    || (ch.kind == "dm" && ch.peer.as_deref() != Some(&target))
                    || (ch.kind == "custom" && !p.channels.get(&channel).is_some_and(|c| c.enabled))
                {
                    bail!("timer channel unavailable")
                }
                let secs = parse_duration_seconds(&delay)?;
                if secs <= 0 {
                    bail!("timer duration must be positive")
                }
                print_json(&board.set_timer(&target, &channel, &note, secs)?)
            }
            TimerCmd::List { status, target } => {
                let filter = autobuild::service::timer_list_target(&actor, target.as_deref());
                let filter = filter
                    .map(|t| autobuild::board::instances::recipient(board.conn(), &t))
                    .transpose()?;
                if actor != "user" && filter.as_deref() != Some(&actor) {
                    bail!("only own timers visible")
                }
                print_json(&board.list_timer_entries(status.as_filter(), filter.as_deref())?)
            }
            TimerCmd::Cancel { id } => {
                if actor != "user"
                    && !board
                        .list_timers(Some("pending"))?
                        .iter()
                        .any(|t| t.id == id && t.target == actor)
                {
                    bail!("not your timer")
                }
                print_json(&board.cancel_timer(&id)?)
            }
        },
        Status { all, .. } => {
            board.refresh_homes()?;
            let restart = board.live_restart_rows()?;
            let hooks = autobuild::hooks::status::statuses_in_state(
                &p.hooks,
                &board.list_hook_cursors()?,
                board.latest_event_id()?,
                &p.state_dir,
            );
            print_json(&serde_json::json!({
                "board_id":ctx.identity.id,
                "state_dir":p.state_dir,
                "instances":board.profile_instances()?, "repos":p.repos.keys().collect::<Vec<_>>(),
                "activity":{
                    "builds":board.inspect_builds(&board.list_builds(all)?)?,
                    "running_turns":board.list_active_turn_runs()?,
                    "latest_event":board.latest_event_id()?
                },
                "hooks":hooks,
                "supervisor_runtime":restart.supervisor_runtime,
                "restart_request":restart.restart_request
            }))
        }
        Msg {
            cmd:
                MsgCmd::Post {
                    channel,
                    body,
                    thread,
                    attachments,
                    ..
                },
        } => {
            let channel = autobuild::board::normalize_channel_id(&channel);
            let m = board.profile_post(
                p,
                &channel,
                thread,
                &actor,
                &body,
                &parse_attachments(&attachments)?,
            )?;
            if cli.json {
                print_json(&m)
            } else {
                println!("Posted [#{}] to #{} as {}", m.id, m.channel_id, m.author);
                Ok(())
            }
        }
        Msg {
            cmd:
                MsgCmd::Read {
                    channel,
                    thread,
                    since,
                    limit,
                },
        } => {
            let channel = autobuild::board::normalize_channel_id(&channel);
            if let Some(ch) = board.get_channel(&channel)?
                && ch.kind == "dm"
                && actor != "user"
                && ch.peer.as_deref() != Some(&actor)
            {
                bail!("private DM")
            }
            let messages = if since.is_some() {
                board.read_messages(Some(&channel), thread, since, limit)?
            } else {
                board.read_recent_messages(Some(&channel), thread, limit)?
            };
            if cli.json {
                return print_json(&messages);
            }
            if messages.is_empty() {
                println!("(no messages)")
            }
            for m in &messages {
                let atts = m
                    .attachments
                    .iter()
                    .map(|a| format!(" [{}]", a.label_in_state(&p.state_dir)))
                    .collect::<String>();
                println!(
                    "{}",
                    read_entry(
                        m,
                        &m.thread_id
                            .map(|id| format!(" (thread #{id})"))
                            .unwrap_or_default(),
                        &atts
                    )
                );
            }
            Ok(())
        }
        Inbox {
            actor: target, ack, ..
        } => {
            Service::profile_inbox(&mut board, &actor, target.as_deref(), ack, p, &mut |res| {
                let text = if cli.json {
                    json_text(res)?
                } else {
                    render_inbox_text(res, &p.state_dir)
                };
                write_stdout(&text).map_err(|e| output_error("ab inbox", ack, e))
            })?;
            Ok(())
        }
        Restart {
            now,
            cancel,
            reason,
        } => {
            let res = Service::restart_board(&mut board, &actor, now, cancel, reason.as_deref())?;
            if cli.json {
                print_json(&res)
            } else {
                print!("{}", format_restart_text(&res));
                Ok(())
            }
        }
        _ => unreachable!("profile command checked before admission"),
    }
}

fn main() -> Result<()> {
    let cli = parse_cli();
    let landing = landing_args(&cli.command)?.is_some();
    let worktree = landing
        || matches!(
            cli.command,
            Commands::Worktree { .. } | Commands::Verify { .. }
        );
    if cli.repo.is_some()
        && !landing
        && !matches!(
            cli.command,
            Commands::Status { .. }
                | Commands::Verify { .. }
                | Commands::Worktree {
                    cmd: autobuild::cli::WorktreeCmd::List { .. }
                        | autobuild::cli::WorktreeCmd::Create { .. }
                        | autobuild::cli::WorktreeCmd::Register { .. }
                }
        )
    {
        bail!(
            "--repo requires status or worktree list/create/register or verify, merge or a PR update"
        )
    }
    if cli.source.is_some()
        && !matches!(
            cli.command,
            Commands::Ticket { .. }
                | Commands::Build {
                    cmd: BuildCmd::Start { .. }
                }
        )
    {
        bail!("--source applies to ticket commands and build start")
    }
    if let (Commands::Doctor, Some(path)) = (&cli.command, &cli.profile) {
        if !autobuild::doctor::profile::run(path, cli.json) {
            std::process::exit(1)
        }
        return Ok(());
    }
    if let Some(path) = context::profile_selector(cli.profile.as_deref())? {
        return run_profile(cli, &path);
    }
    if matches!(cli.command, Commands::Terminate { .. }) {
        bail!("terminate requires --profile")
    }
    if context::managed() {
        let cwd = std::env::current_dir()?;
        RuntimeContext::managed_checkout(&cwd, if worktree { None } else { cli.repo.as_deref() })?;
        autobuild::service::caller()?;
        #[cfg(feature = "desktop-launcher")]
        if matches!(
            cli.command,
            Commands::Up {
                choose: Some(_),
                ..
            }
        ) {
            bail!("--choose cannot change a managed Board")
        }
    }
    #[cfg(feature = "desktop-launcher")]
    let mut cli = cli;
    #[cfg(feature = "desktop-launcher")]
    if let Commands::Up {
        choose: Some(direct),
        tui,
        ..
    } = &mut cli.command
    {
        if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
            bail!("--choose requires an interactive terminal");
        }
        let Some(folder) = autobuild::tui::chooser::select(direct.take())? else {
            return Ok(());
        };
        std::env::set_current_dir(&folder)?;
        *tui = true;
        // Attach before first-run setup. The lease acquisition below remains authoritative
        // when another launch starts between this read and supervisor startup.
        let root = autobuild::git::resolve_main_repo_root(&folder)?;
        let db = autobuild::config::board_db_path(&root);
        if db.is_file()
            && autobuild::board::read_supervisor_lease(&db)?
                .as_ref()
                .is_some_and(supervisor_lease_live)
        {
            return run_attached(
                &Service::from_env(&folder)?,
                None,
                autobuild::restart::LaunchContext::capture(),
            );
        }
    }
    let cwd = std::env::current_dir()?;

    if let Commands::Skills {
        cmd:
            SkillsCmd::Upgrade {
                migrate_roles,
                rollback_roles,
                project_lead,
                plan,
                ..
            },
    } = &cli.command
        && (*migrate_roles || *rollback_roles)
    {
        let report = autobuild::skill_upgrade::migration::run(
            &cwd,
            *plan,
            *rollback_roles,
            project_lead.as_deref(),
        )?;
        print_json(&report)?;
        if report.status == "blocked" {
            exit_flushed(1)
        }
        return Ok(());
    }
    let mut admission = None;
    let mut _writer = None;
    if let Commands::Up { handoff_from, .. } = &cli.command {
        let root = autobuild::git::resolve_main_repo_root(&cwd)?;
        if let Err(refusal) = autobuild::init::check_destinations(&root) {
            print_init_refusal(cli.json, &root, &refusal)?;
            exit_flushed(1);
        }
        let mut ctx = RuntimeContext::legacy_for_up(&root)?;
        use autobuild::first_run::{UpGate, classify, is_pending};
        let gate = classify(&autobuild::config::resolve_layout(&root), is_pending(&root));
        match gate {
            UpGate::Conflict | UpGate::SharedRepair { .. } => return prepare_up(&cwd, cli.json),
            UpGate::Proceed => {
                autobuild::service::caller()?;
            }
            UpGate::FirstRun { .. } => {}
        }
        check_up(&mut ctx, handoff_from)?;
        if matches!(gate, UpGate::FirstRun { .. }) {
            ctx.preflight(handoff_from)?;
            prepare_up(&cwd, cli.json)?;
        }
        let result = ctx.admit(handoff_from);
        #[cfg(feature = "desktop-launcher")]
        if matches!(
            cli.command,
            Commands::Up {
                choose: Some(_),
                ..
            }
        ) && result.as_ref().is_err_and(|e| e.is::<SupervisorBusy>())
        {
            return run_attached(
                &Service::from_env(&cwd)?,
                None,
                autobuild::restart::LaunchContext::capture(),
            );
        }
        admission = Some(result?);
    } else if matches!(
        cli.command,
        Commands::Init { .. }
            | Commands::Upgrade { .. }
            | Commands::Ui { fixture: None, .. }
            | Commands::Skills {
                cmd: SkillsCmd::Install { .. } | SkillsCmd::Uninstall { .. }
            }
            | Commands::Status { checkout: true, .. }
    ) || (matches!(cli.command, Commands::Status { .. }) && cli.repo.is_some())
    {
        // These paths act before Service construction. A user-level install
        // or standalone upgrade can also run outside a Git checkout.
        let root = autobuild::git::resolve_main_repo_root(&cwd);
        if std::env::var_os("AB_REPO_ROOT").is_some()
            && let Err(err) = root.as_ref()
        {
            bail!("{err:#}")
        }
        if let Ok(root) = root {
            if let Commands::Init { shared, .. } = &cli.command {
                use autobuild::config::layout::LayoutBasis;
                let preflight = autobuild::init::check_destinations(&root).and_then(|()| {
                    if !shared
                        && root.join(".git").exists()
                        && matches!(
                            autobuild::config::resolve_layout(&root).basis,
                            LayoutBasis::PersonalPrimary | LayoutBasis::Fresh
                        )
                    {
                        autobuild::init::check_untracked(&root)?;
                    }
                    Ok(())
                });
                if let Err(refusal) = preflight {
                    print_init_refusal(cli.json, &root, &refusal)?;
                    exit_flushed(1);
                }
            }
            let mut ctx = RuntimeContext::legacy(&root)?;
            let inspect = matches!(cli.command, Commands::Status { checkout: true, .. })
                || cli.repo.is_some();
            ctx.validate(&cwd, cli.repo.as_deref(), inspect)?;
            _writer = Some(ctx.writer()?);
            if inspect {
                autobuild::service::caller()?;
                return inspect_checkout(
                    &ctx,
                    &autobuild::board::load_active_config(&root)?.base_branch,
                );
            }
        }
    }
    match cli.command {
        Commands::Doctor => return run_doctor(&cwd, cli.json),
        Commands::Upgrade {
            version,
            dry_run,
            no_restart,
        } => {
            return run_upgrade(
                &cwd,
                cli.json,
                &autobuild::upgrade::UpgradeOptions {
                    version,
                    dry_run,
                    no_restart,
                },
            );
        }
        Commands::Skills {
            cmd: SkillsCmd::Install { user, force, .. } | SkillsCmd::Uninstall { user, force, .. },
        } => {
            use autobuild::external_skills::{Action, Scope};
            let action = match &cli.command {
                Commands::Skills {
                    cmd: SkillsCmd::Install { .. },
                } => Action::Install,
                _ => Action::Uninstall,
            };
            let scope = if user { Scope::User } else { Scope::Local };
            return run_external_skills(&cwd, cli.json, scope, action, force);
        }
        Commands::Init {
            shared,
            yes,
            overwrite_skills,
            validate,
            no_agent,
        } => {
            return run_init(
                &cwd,
                cli.json,
                InitFlags {
                    shared,
                    yes,
                    overwrite_skills,
                    validate,
                    no_agent,
                },
            );
        }
        Commands::Ui {
            tui: _,
            fixture,
            no_sim,
            dump_frame,
            keys,
            record,
            out,
        } => {
            if let (Some(script_path), Some(scenario)) = (record, fixture) {
                let script = autobuild::tui::record::RecordScript::load(&script_path)?;
                let ws = FixtureWorkspace::create_at(scenario, false, fixture_fixed_now())?;
                Config::load(ws.repo_root())?;
                match out {
                    Some(path) => {
                        let file = std::fs::File::create(&path)
                            .with_context(|| format!("failed to create {}", path.display()))?;
                        let mut w = std::io::BufWriter::new(file);
                        autobuild::tui::record::record_cast(&ws, &script, &mut w)?;
                    }
                    None => {
                        let stdout = std::io::stdout();
                        let mut w = stdout.lock();
                        autobuild::tui::record::record_cast(&ws, &script, &mut w)?;
                    }
                }
                return Ok(());
            }
            // Keep `_fixture` bound for the entire command lifetime (never `let _ = ...`
            // and never `std::process::exit`) so Drop stops the simulator and deletes TempDir.
            //
            // Headless fixture dumps use a fixed clock shared by the fixture builder and the
            // renderer so separate processes produce byte-identical frames. Interactive fixture
            // sessions anchor to real time at startup.
            let headless_dump = dump_frame.is_some();
            // `live` carries a non-fixture session's layout and `[updates]` to the update checker.
            let (_fixture, repo_root, fixture_label, fixed_now, live) =
                if let Some(scenario) = fixture {
                    let start_sim = !no_sim && dump_frame.is_none();
                    let ws = if headless_dump {
                        FixtureWorkspace::create_at(scenario, start_sim, fixture_fixed_now())?
                    } else {
                        FixtureWorkspace::create(scenario, start_sim)?
                    };
                    let fixed_now = headless_dump.then(|| ws.now());
                    let root = ws.repo_root().to_path_buf();
                    // Fail fast if the fixture's generated `autobuild.toml` is invalid.
                    Config::load(&root)?;
                    let label = Some(scenario.as_str().to_string());
                    (Some(ws), root, label, fixed_now, None)
                } else {
                    let svc = Service::from_env(&cwd)?;
                    if headless_dump {
                        // A checkout's first UI invocation records its display zone, even
                        // for a dump. Do not synchronize roles or channels to do this.
                        use autobuild::timezone::{DISPLAY_TIMEZONE_KEY, detect_host_zone};
                        let db = autobuild::config::board_db_path(&svc.repo_root);
                        anyhow::ensure!(db.exists(), "missing Board");
                        let mut board = Board::open(&db)?;
                        if board.get_setting(DISPLAY_TIMEZONE_KEY)?.is_none() {
                            board.seed_setting(DISPLAY_TIMEZONE_KEY, &detect_host_zone())?;
                        }
                    } else {
                        svc.seed_display_timezone()?;
                        for warning in svc.layout.warnings() {
                            eprintln!("[ab ui] warning: {warning}");
                        }
                    }
                    let live = Some((svc.layout, svc.config.updates));
                    (None, svc.repo_root, None, None, live)
                };

            let res = if let Some(size_spec) = dump_frame {
                let (width, height) = parse_frame_size(&size_spec)?;
                let script = match keys.as_deref() {
                    Some(seq) => parse_input_script(seq)?,
                    None => Vec::new(),
                };
                let frame = render_script_to_string_at(
                    &repo_root,
                    width,
                    height,
                    &script,
                    fixture_label.as_deref(),
                    fixed_now,
                )?;
                println!("{frame}");
                Ok(())
            } else {
                let is_tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
                if !is_tty {
                    bail!(
                        "`ab ui` requires an interactive TTY (stdin and stdout must be terminals); use `--dump-frame <WxH>` for headless rendering"
                    );
                }
                let mut opts = TuiOptions::standalone(repo_root, fixture_label);
                // Live, non-fixture sessions only; `--fixture` and `--dump-frame` never check.
                if let Some((layout, updates)) = &live {
                    opts.update_checker = UpdateChecker::start(layout, updates);
                }
                run_live(opts).map(|_| ())
            };

            drop(_fixture);
            res?;
            return Ok(());
        }
        other => {
            // `ab msg post`, `ab inbox` and `ab wait` resolve the caller the same way (ADR 018 §2,
            // ADR 019 §3): `--as`, `AB_ACTOR`, then external agent harness auto-detection.
            let svc = match &other {
                Commands::Msg {
                    cmd: MsgCmd::Post { as_actor, .. },
                }
                | Commands::Inbox { as_actor, .. }
                | Commands::Wait { as_actor, .. } => {
                    Service::from_env_for_msg_post(&cwd, as_actor.as_deref())?
                }
                _ => Service::from_env(&cwd)?,
            };
            if let Some(name) = cli.source.as_deref() {
                anyhow::ensure!(
                    name == "default" || name == svc.config.tickets.source_id().0,
                    "unknown tracker binding {name}"
                )
            }
            if let Commands::Verify { build, change } = other {
                emit_config_warnings(&svc.layout, cli.json);
                return render_verify(
                    svc.verify_selected(
                        build.as_deref(),
                        Some(&cwd),
                        change.as_deref(),
                        cli.repo.as_deref(),
                    )?,
                    cli.json,
                );
            }
            if let Commands::Worktree { cmd } = other {
                return render_worktrees(
                    autobuild::service::worktree::checkout(&svc, cli.repo.as_deref(), cmd)?,
                    cli.json,
                );
            }
            let svc = if let Some((slug, name)) = landing_args(&other)? {
                if matches!(other, Commands::Merge { .. }) {
                    svc.select_merge(
                        None,
                        slug.context("missing merge build")?,
                        name,
                        cli.repo.as_deref(),
                    )?
                } else {
                    svc.select_landing(None, slug, name, cli.repo.as_deref())?
                }
            } else {
                svc
            };
            run_repo_command(other, cli.json, svc, admission)?;
        }
    }

    Ok(())
}

fn run_repo_command(
    command: Commands,
    json: bool,
    svc: Service,
    admission: Option<Admission>,
) -> Result<()> {
    let cli_json = json;
    match command {
        Commands::Ui { .. } => unreachable!("Commands::Ui handled before Service::from_env"),
        Commands::Doctor => {
            unreachable!("Commands::Doctor handled before Service::from_env")
        }
        Commands::Upgrade { .. } => {
            unreachable!("Commands::Upgrade handled before Service::from_env")
        }

        Commands::Init { .. } => unreachable!("Commands::Init handled before Service::from_env"),

        Commands::Up {
            handoff_from: _,
            tui,
            no_tui,
            no_ui,
            #[cfg(feature = "desktop-launcher")]
            choose,
        } => {
            #[cfg(feature = "desktop-launcher")]
            let desktop = choose.is_some();
            // Before anything can replace the binary on disk (ADR 021 §4).
            let admission = admission.context("missing admission")?;
            let mut launch = autobuild::restart::LaunchContext::capture();
            launch.bind(&admission.identity)?;
            #[cfg(feature = "desktop-launcher")]
            let launch = {
                let mut launch = launch;
                if desktop {
                    // A restart must return to this repository without reopening the chooser.
                    launch.argv.truncate(1);
                    launch.argv.extend(["up".into(), "--choose=.".into()]);
                }
                launch
            };
            let probe_cmd = autobuild::restart::probe_command(&launch);
            let unsent_draft = Arc::new(AtomicBool::new(false));
            let _ = svc.open_board()?;
            svc.seed_display_timezone()?;
            let is_tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
            let resolved =
                resolve_up_ui(&svc.config.ui, &UpUiFlags { tui, no_tui, no_ui }, is_tty)?;

            if !resolved.run_tui {
                if let Some(notice) = resolved.non_tty_fallback_notice {
                    eprintln!("{notice}");
                }
                let shutdown = Arc::new(AtomicBool::new(false));
                let s_clone = Arc::clone(&shutdown);
                // SIGINT/SIGTERM/SIGHUP (ctrlc `termination`). A second signal exits at once;
                // the next startup reconciles whatever was still running.
                ctrlc::set_handler(move || {
                    if s_clone.swap(true, Ordering::SeqCst) {
                        eprintln!("\n[ab up] second signal; exiting immediately");
                        std::process::exit(130);
                    }
                    eprintln!("\n[ab up] shutting down...");
                })?;
                eprintln!(
                    "[ab up] supervising {} (base_branch={}, {}, max_concurrent_turns={})",
                    svc.repo_root.display(),
                    svc.config.base_branch,
                    svc.config.lead_modes(),
                    svc.config.runtime.max_concurrent_turns
                );
                let mut sup = Supervisor::new(svc.repo_root.clone(), svc.config.clone())
                    .with_admission(admission)
                    .with_layout(svc.layout.clone())
                    .with_restart(unsent_draft, probe_cmd);
                sup.run_until_shutdown(shutdown)?;
                let action = sup.exit_action();
                drop(sup);
                handle_exit(action, &launch);
            } else {
                let log_buffer = Arc::new(SupervisorLogBuffer::new(DEFAULT_LOG_BUFFER_CAPACITY));
                let log_sink = SupervisorLogSink::buffered(
                    Arc::clone(&log_buffer),
                    supervisor_log_path(&svc.repo_root),
                );
                log_sink.log(format!(
                    "[ab up] supervising {} (base_branch={}, {}, max_concurrent_turns={})",
                    svc.repo_root.display(),
                    svc.config.base_branch,
                    svc.config.lead_modes(),
                    svc.config.runtime.max_concurrent_turns
                ));

                let flags = autobuild::restart::foreground::ForegroundFlags::default();
                let (s_clone, signal_clone) =
                    (Arc::clone(&flags.shutdown), Arc::clone(&flags.user_signal));
                // Silent ctrlc handler in TUI mode: never write raw stderr over alt screen. A
                // signal is a user quit (it wins over a restart); the supervisor's own shutdown
                // reaching the TUI is not.
                ctrlc::set_handler(move || {
                    signal_clone.store(true, Ordering::SeqCst);
                    s_clone.store(true, Ordering::SeqCst);
                })?;

                let sup_repo_root = svc.repo_root.clone();
                let sup_config = svc.config.clone();
                let sup_layout = svc.layout.clone();
                let sup_sink = log_sink.clone();
                let sup_unsent_draft = Arc::clone(&unsent_draft);
                let tui_opts = TuiOptions {
                    profile: None,
                    launch: launch.clone(),
                    repo_root: svc.repo_root.clone(),
                    fixture_label: None,
                    supervisor_logs: Some(log_buffer),
                    log_sink: Some(log_sink),
                    external_shutdown: Some(Arc::clone(&flags.shutdown)),
                    supervisor_finished: Some(Arc::clone(&flags.supervisor_finished)),
                    poll_interval: DEFAULT_POLL_INTERVAL,
                    update_checker: UpdateChecker::start(&svc.layout, &svc.config.updates),
                    unsent_draft: Some(unsent_draft),
                };

                let action = autobuild::restart::foreground::run_foreground(
                    &flags,
                    move |shutdown| {
                        let mut sup =
                            Supervisor::with_log_sink(sup_repo_root, sup_config, sup_sink)
                                .with_admission(admission)
                                .with_layout(sup_layout)
                                .with_restart(sup_unsent_draft, probe_cmd);
                        let result = sup.run_until_shutdown(Arc::clone(&shutdown));
                        #[cfg(feature = "desktop-launcher")]
                        if desktop && result.as_ref().is_err_and(|e| e.is::<SupervisorBusy>()) {
                            // Another window won startup. Restore the terminal before
                            // switching this window to a standalone board session.
                            shutdown.store(true, Ordering::SeqCst);
                        }
                        result?;
                        Ok(sup.exit_action())
                    },
                    || run_live(tui_opts),
                    // TerminalGuard has already dropped and restored the terminal here.
                    || eprintln!("[ab up] shutting down..."),
                );
                match action {
                    #[cfg(feature = "desktop-launcher")]
                    Err(err) if desktop && err.is::<SupervisorBusy>() => {
                        return run_attached(&svc, Some(flags.user_signal), launch.clone());
                    }
                    action => handle_exit(action?, &launch),
                }
            }
        }

        Commands::Director { project_lead } => {
            anyhow::ensure!(
                svc.actor == "user",
                "permission denied: interactive session requires user"
            );
            let mut board = svc.open_board()?;
            board.pin_checkout(&svc.repo_root, &svc.config)?;
            let code = if let Some(name) = project_lead {
                autobuild::runner::launch_project_lead(
                    &svc.layout,
                    &svc.config,
                    &mut board,
                    Some(&name),
                    &mut Default::default(),
                )?
            } else {
                launch_interactive_director(&svc.layout, &svc.config, &mut board)?
            };
            if code != 0 {
                std::process::exit(code);
            }
        }

        Commands::Role {
            cmd: autobuild::cli::RoleCommands::Resume { name, json },
        } => {
            let state = svc.role_resume(&name)?;
            if json || cli_json {
                print_json(&state)?;
            } else {
                println!("Resumed reactive role `{name}`");
            }
        }
        Commands::Role {
            cmd: autobuild::cli::RoleCommands::List { json },
        } => {
            let roles = svc.role_list()?;
            if json || cli_json {
                print_json(&roles)?;
            } else {
                for r in roles {
                    println!(
                        "{} {} runner={} enabled={} model={} skill={} inline={} write_access={} allow={} responder_for={} paused={}",
                        r["name"].as_str().unwrap_or_default(),
                        r["kind"].as_str().unwrap_or_default(),
                        r["runner"].as_str().unwrap_or_default(),
                        r["enabled"],
                        r["model"],
                        r["skill"],
                        r["prompt"],
                        r["write_access"],
                        r["allow"],
                        r["responder_for"],
                        r["paused"]
                    );
                }
            }
        }

        Commands::Schedule { cmd } => match cmd {
            autobuild::cli::ScheduleCommands::List => {
                let entries = svc.schedule_list()?;
                if cli_json {
                    print_json(&entries)?;
                } else {
                    for e in entries {
                        println!(
                            "{} [{}] {} #{} timezone={} (configured={}) missed={} next={} last={} count={}",
                            e["name"].as_str().unwrap_or_default(),
                            if e["enabled"] == true {
                                "enabled"
                            } else {
                                "disabled"
                            },
                            e["cron"].as_str().unwrap_or("—"),
                            e["channel"].as_str().unwrap_or("—"),
                            e["effective_timezone"].as_str().unwrap_or("UTC"),
                            e["configured_timezone"].as_str().unwrap_or("inherited"),
                            e["missed"].as_str().unwrap_or("once"),
                            e["next_fire_at"].as_str().unwrap_or("—"),
                            e["last_fired_at"].as_str().unwrap_or("—"),
                            e["fire_count"]
                        );
                    }
                }
            }
            autobuild::cli::ScheduleCommands::Run { name } => {
                let message = svc.schedule_run(&name)?;
                if cli_json {
                    print_json(&message)?;
                } else {
                    println!("Posted schedule:{name} message {}", message.id);
                }
            }
        },
        Commands::Channel {
            cmd: autobuild::cli::ChannelCommands::List { all },
        } => {
            let channels = svc.channel_list(all)?;
            if cli_json {
                print_json(&channels)?;
            } else {
                for c in channels {
                    let dm = c["kind"] == "dm";
                    // A DM shows its peer once and never a responder tag.
                    let tag = if dm {
                        c["peer"]
                            .as_str()
                            .map(|s| format!(" [dm: {s}]"))
                            .unwrap_or_default()
                    } else {
                        c["responder"]
                            .as_str()
                            .map(|s| format!(" [responder: {s}]"))
                            .unwrap_or_default()
                    };
                    println!(
                        "#{}{}{}{}",
                        c["id"].as_str().unwrap_or_default(),
                        match (c["archived"] == true, dm) {
                            (true, true) => " (read-only)",
                            (true, false) => " (archived)",
                            _ => "",
                        },
                        c["description"]
                            .as_str()
                            .map(|s| format!(" — {s}"))
                            .unwrap_or_default(),
                        tag
                    );
                }
            }
        }
        Commands::Dm {
            cmd: autobuild::cli::DmCommands::Open { peer },
        } => {
            let channel = svc.dm_open(&peer)?;
            if cli_json {
                print_json(&serde_json::json!({
                    "id": channel.id,
                    "peer": channel.peer,
                    "kind": channel.kind,
                    "created_at": channel.created_at,
                }))?;
            } else {
                println!("{}", channel.id);
            }
        }
        Commands::Dm {
            cmd: autobuild::cli::DmCommands::New { runner, model, dir },
        } => {
            let (agent, channel) = svc.dm_new_at(
                &runner,
                model.as_deref(),
                dir.as_deref().unwrap_or(&svc.repo_root),
            )?;
            if cli_json {
                print_json(&serde_json::json!({
                    "peer": agent.peer,
                    "runner": agent.runner,
                    "model": agent.model,
                    "id": channel.id,
                    "created_at": agent.created_at,
                }))?;
            } else {
                println!("{} {}", agent.peer, channel.id);
            }
        }
        Commands::Dm {
            cmd: autobuild::cli::DmCommands::Archive { peer },
        } => {
            let out = svc.dm_archive(&peer)?;
            if cli_json {
                print_json(&serde_json::json!({
                    "id": out.channel.id,
                    "peer": out.channel.peer,
                    "archived_at": out.channel.archived_at,
                    "already_archived": out.already_archived,
                    "wakes_dropped": out.wakes_dropped,
                    "timers_cancelled": out.timers_cancelled,
                }))?;
            } else if out.already_archived {
                println!("{} is already archived", out.channel.id);
            } else {
                println!(
                    "archived {} (dropped {} wakes)",
                    out.channel.id, out.wakes_dropped
                );
            }
        }
        Commands::Dm {
            cmd: autobuild::cli::DmCommands::List { archived },
        } => {
            let dms = svc.dm_list(archived)?;
            if cli_json {
                print_json(&dms)?;
            } else if dms.is_empty() {
                if archived {
                    println!("No archived chats.");
                } else {
                    println!("No direct messages. Open one with `ab dm open <peer>`.");
                }
            } else {
                for d in dms {
                    let harness = d["runner"]
                        .as_str()
                        .map(|r| format!("  {r} · {}", d["model"].as_str().unwrap_or("default")))
                        .unwrap_or_default();
                    println!(
                        "{}  @{}{harness}  {}{}  {}",
                        d["id"].as_str().unwrap_or_default(),
                        d["peer"].as_str().unwrap_or_default(),
                        d["state"].as_str().unwrap_or_default(),
                        d["reason"]
                            .as_str()
                            .map(|r| format!(" ({r})"))
                            .unwrap_or_default(),
                        d["last_message_at"]
                            .as_str()
                            .map(|t| format!("last {t}"))
                            .unwrap_or_else(|| "no messages".to_string()),
                    );
                }
            }
        }
        Commands::Agent { cmd } => {
            use autobuild::cli::AgentCmd;
            let board = svc.open_board()?;
            match cmd {
                AgentCmd::List { all } => {
                    let rows = board.agents(all, None)?;
                    if cli_json {
                        print_json(&rows)?
                    } else {
                        for a in rows {
                            println!("{}", inspection::agent_text(&a))
                        }
                    }
                }
                AgentCmd::Show { address } => {
                    let id = autobuild::board::instances::recipient(board.conn(), &address)?;
                    let mut a = board
                        .agents(true, Some(&id))?
                        .pop()
                        .context("unknown instance")?;
                    board.agent_history(&mut a, &svc.actor)?;
                    if cli_json {
                        print_json(&a)?
                    } else {
                        println!("{}", inspection::agent_text(&a))
                    }
                }
            }
        }
        Commands::Status { all, .. } => {
            emit_config_warnings(&svc.layout, cli_json);
            let res = svc.status(all)?;
            let board = svc.open_board()?;
            let views = board.inspect_builds(&res.builds)?;
            if !cli_json {
                let reactive: Vec<_> = res
                    .custom_roles
                    .iter()
                    .filter(|r| r["kind"] == "reactive")
                    .collect();
                if !reactive.is_empty() {
                    println!("Reactive roles:");
                    for r in reactive {
                        let channels: Vec<&str> = r["responder_for"]
                            .as_array()
                            .map(|a| a.iter().filter_map(|c| c.as_str()).collect())
                            .unwrap_or_default();
                        let state = format_reactive_role_state(r);
                        println!(
                            "  {} [{state}] responder_for={}",
                            r["name"].as_str().unwrap_or_default(),
                            if channels.is_empty() {
                                "—".to_string()
                            } else {
                                channels.join(",")
                            }
                        );
                    }
                }
                if !res.schedules.is_empty() {
                    println!("Schedules:");
                    for s in &res.schedules {
                        println!(
                            "  {} [{}] next={} count={}",
                            s["name"].as_str().unwrap_or_default(),
                            if s["enabled"] == true {
                                "enabled"
                            } else {
                                "disabled"
                            },
                            s["next_fire_at"].as_str().unwrap_or("—"),
                            s["fire_count"]
                        );
                    }
                }
                for (name, c) in &res.custom_channels {
                    println!(
                        "#{name}{}{}",
                        if c.enabled { "" } else { " (disabled)" },
                        c.description
                            .as_ref()
                            .map(|s| format!(" — {s}"))
                            .unwrap_or_default()
                    );
                }
            }
            if cli_json {
                let mut status = serde_json::to_value(&res)?;
                status["builds"] = serde_json::Value::Array(views);
                status["instances"] = serde_json::json!(board.profile_instances()?);
                print_json(&status)?;
            } else {
                let legacy_mode = if svc.config.roster.is_none() {
                    format!(" | director={}", res.director_mode)
                } else {
                    String::new()
                };
                println!(
                    "Autobuild 2.0 | repo={} | base={}{legacy_mode}",
                    res.repo_root, res.base_branch
                );
                for p in &res.project_leads {
                    println!("  Project Lead {p} · {}", p.home);
                }
                for line in format_restart_status_lines(
                    res.supervisor_runtime.as_ref(),
                    res.restart_request.as_ref(),
                ) {
                    println!("{line}");
                }
                println!("\nBuilds ({}):", res.builds.len());
                if let Some(text) =
                    autobuild::runner::format_mechanical_upgrades(&res.mechanical_upgrade_prs)
                {
                    println!("{text}")
                }
                if res.builds.is_empty() {
                    println!("  (none)");
                }
                for (b, v) in res.builds.iter().zip(views) {
                    println!(
                        "  - {} · {}",
                        format_status_build_line(b),
                        inspection::summary(&v)
                    );
                }
                let (external_wakes, coordinator_wakes): (Vec<&Wake>, Vec<&Wake>) = res
                    .pending_wakes
                    .iter()
                    .partition(|w| autobuild::board::is_external_agent_actor(&w.target));
                println!(
                    "\nRunning turns: {} | Pending wakes: {} | Open tickets: {}",
                    res.running_turns.len(),
                    coordinator_wakes.len(),
                    res.open_tickets.len()
                );
                if let Some(line) = external_wakes_line(&external_wakes) {
                    println!("{line}");
                }
                for t in res
                    .running_turns
                    .iter()
                    .filter(|t| t.reconcile_hold.is_none())
                {
                    println!("  - {}", format_turn_line(t));
                }
                if !res.held_turns.is_empty() {
                    println!("\nHeld turns ({}):", res.held_turns.len());
                    for t in &res.held_turns {
                        println!("  - {}", format_held_turn_line(t));
                    }
                    for hint in held_turn_reconcile_hints(&res.held_turns, &res.builds) {
                        println!("  (resolve with `{hint}` once no member is alive)");
                    }
                }
                let now = chrono::Utc::now();
                println!("\nRunner overrides ({}):", res.runner_overrides.len());
                if res.runner_overrides.is_empty() {
                    println!("  (none)");
                }
                for o in &res.runner_overrides {
                    println!("  - {}", format_override_line(o, now));
                }
                for o in &res.build_runner_overrides {
                    println!("  - build {}", format_build_override_line(o, now));
                }
                for j in &res.spawn_runner_overrides {
                    println!("  - spawn {}", format_job_override_line(j));
                }
                if svc.config.roster.is_none()
                    && let Some(h) = &res.director_fallback_hold
                {
                    println!("\n{}", format_hold_line(h, now));
                }
                if !res.hooks.is_empty() {
                    println!("\nHooks ({}):", res.hooks.len());
                    for h in &res.hooks {
                        println!(
                            "  - {}",
                            autobuild::hooks::status::format_hook_status_line(h, now)
                        );
                    }
                }
            }
        }

        Commands::Inbox { actor, ack, .. } => {
            // Output is written and flushed before the ack commits (#1579), so a closed reader
            // fails the command without acknowledging anything.
            svc.inbox_then_ack(actor.as_deref(), ack, &mut |res| {
                let text = if cli_json {
                    json_text(res)?
                } else {
                    render_inbox_text(res, &autobuild::config::state_dir(&svc.repo_root))
                };
                write_stdout(&text).map_err(|e| output_error("ab inbox", ack, e))
            })?;
        }

        Commands::Wait {
            target,
            ack,
            timeout,
            ..
        } => {
            let deadline = (timeout > 0).then(|| Duration::from_secs(timeout));
            svc.wait_then_ack(target.as_deref(), deadline, ack, &mut |res| {
                let text = if cli_json {
                    json_text(res)?
                } else {
                    render_wait_text(res, timeout, &svc.repo_root)
                };
                write_stdout(&text).map_err(|e| output_error("ab wait", ack, e))
            })?;
        }

        Commands::Ticket { cmd } => {
            if svc.profile_tracker() && !cli_json {
                println!("Tracker {}", svc.config.tickets.source_id().0);
            }
            match cmd {
                TicketCmd::Create {
                    title,
                    body,
                    body_file,
                    status,
                    target,
                    labels,
                    priority,
                    assignees,
                    kind,
                    parent,
                    blocked_by,
                } => {
                    let body = resolve_body(body, body_file, &mut std::io::stdin().lock())?
                        .unwrap_or_default();
                    let opts = CreateTicketOptions {
                        labels,
                        priority,
                        assignees,
                        blocked_by,
                        kind,
                        parent_id: parent,
                        external_url: None,
                    };
                    let t = svc.ticket_create_with_options(
                        &title,
                        &body,
                        &status,
                        target.as_deref(),
                        opts,
                    )?;
                    if cli_json {
                        ticket_json(&svc, &t)?;
                    } else {
                        println!("Created ticket {}", format_ticket_list_line(&t));
                    }
                }
                TicketCmd::List { status, all } => {
                    let report = svc.ticket_list_report(status.as_deref(), all)?;
                    warn_ticket_adapter_diagnostics(&report.diagnostics);
                    if cli_json {
                        ticket_json(&svc, &report)?;
                    } else if report.tickets.is_empty() {
                        println!("(no tickets)");
                    } else {
                        for t in &report.tickets {
                            println!("{}", format_ticket_list_line(t));
                        }
                    }
                }
                TicketCmd::Search {
                    query,
                    status,
                    limit,
                } => {
                    let report = svc.ticket_search_report(&query, status.as_deref(), limit)?;
                    warn_ticket_adapter_diagnostics(&report.diagnostics);
                    if cli_json {
                        ticket_json(&svc, &report)?;
                    } else if report.tickets.is_empty() {
                        println!("(no tickets)");
                    } else {
                        for t in &report.tickets {
                            println!("{}", format_ticket_list_line(t));
                        }
                    }
                }
                TicketCmd::Show { id } => {
                    let report = svc.ticket_show_report(&id)?;
                    warn_ticket_adapter_diagnostics(&report.diagnostics);
                    if cli_json {
                        ticket_json(&svc, &report)?;
                    }
                    let Some(t) = &report.ticket else {
                        bail!("ticket not found: {}", report.lookup_id);
                    };
                    if !cli_json {
                        print_ticket_show(t);
                    }
                }
                TicketCmd::Update {
                    id,
                    title,
                    body,
                    body_file,
                    status,
                    target,
                    labels,
                    priority,
                    assignees,
                    kind,
                    parent,
                    clear_parent,
                } => {
                    let body = resolve_body(body, body_file, &mut std::io::stdin().lock())?;
                    let parsed_labels = match labels.as_deref() {
                        Some(raw) => Some(parse_csv_list(raw, "--labels")?),
                        None => None,
                    };
                    let parsed_assignees = match assignees.as_deref() {
                        Some(raw) => Some(parse_csv_list(raw, "--assignees")?),
                        None => None,
                    };
                    let parent_opt = if clear_parent {
                        Some(None)
                    } else {
                        parent.map(Some)
                    };
                    let opts = UpdateTicketOptions {
                        title,
                        body,
                        status,
                        target_branch: target,
                        labels: parsed_labels,
                        priority,
                        assignees: parsed_assignees,
                        kind,
                        parent_id: parent_opt,
                        external_url: None,
                    };
                    let t = svc.ticket_update_with_options(&id, opts)?;
                    if cli_json {
                        ticket_json(&svc, &t)?;
                    } else {
                        println!("Updated ticket {}", format_ticket_list_line(&t));
                    }
                }
                TicketCmd::Block { id, by } => {
                    let t = svc.ticket_block(&id, &by)?;
                    if cli_json {
                        ticket_json(&svc, &t)?;
                    } else {
                        println!("Blocked ticket {}", format_ticket_list_line(&t));
                    }
                }
                TicketCmd::Unblock { id, by } => {
                    let t = svc.ticket_unblock(&id, &by)?;
                    if cli_json {
                        ticket_json(&svc, &t)?;
                    } else {
                        println!("Unblocked ticket {}", format_ticket_list_line(&t));
                    }
                }
                TicketCmd::Export {
                    dir,
                    status,
                    all,
                    force,
                } => {
                    let statuses = parse_status_filter(status.as_deref())?;
                    let report = svc.ticket_export(&dir, statuses, all, force)?;
                    warn_ticket_adapter_diagnostics(&report.diagnostics);
                    if cli_json {
                        ticket_json(&svc, &report)?;
                    } else {
                        println!("{}", format_export_summary(&report));
                    }
                }
                TicketCmd::Import {
                    dir,
                    status,
                    dry_run,
                    map_file,
                } => {
                    let statuses = parse_status_filter(status.as_deref())?;
                    let report = svc.ticket_import(
                        &dir,
                        TicketImportOptions {
                            statuses,
                            dry_run,
                            map_file,
                        },
                    )?;
                    if cli_json {
                        ticket_json(&svc, &report)?;
                    } else {
                        for line in format_import_lines(&report) {
                            println!("{line}");
                        }
                        for w in &report.warnings {
                            eprintln!("warning: {w}");
                        }
                        for e in &report.errors {
                            eprintln!("error: {e}");
                        }
                    }
                    if !report.errors.is_empty() {
                        std::process::exit(1);
                    }
                }
                TicketCmd::Validate => {
                    let res = svc.ticket_validate()?;
                    if cli_json {
                        ticket_json(&svc, &res)?;
                    } else {
                        print_ticket_validation(&res);
                    }
                    if !res.ok {
                        std::process::exit(1);
                    }
                }
            }
        }
        Commands::Worktree { .. } => unreachable!("handled with repository selection"),
        Commands::Build { cmd } => match cmd {
            BuildCmd::Start {
                plan_first,
                lead_dir,
                project_lead,
                ticket_id,
                slug,
                target,
                ignore_blockers,
            } => {
                if !svc.profile_tracker() {
                    emit_config_warnings(&svc.layout, cli_json);
                }
                let started = svc.build_start_detailed(
                    &ticket_id,
                    slug.as_deref(),
                    target.as_deref(),
                    &BuildStartOptions {
                        plan_first,
                        lead_dir,
                        ignore_blockers,
                        project_lead,
                    },
                )?;
                for w in &started.warnings {
                    eprintln!("warning: {w}");
                }
                let b = &started.build;
                if cli_json {
                    print_json(&started)?;
                } else if b.change_count == 0 {
                    println!(
                        "Started build `{}` (planning, channel `#{}`, owner {}, explicit completion, home {})",
                        b.slug, started.channel_id, b.project_lead_instance_id, started.lead_home
                    );
                } else {
                    println!(
                        "Started build `{}` (branch `{}`, target `{}`, channel `#{}`)",
                        b.slug,
                        b.branch.as_deref().unwrap_or("—"),
                        b.target_branch.as_deref().unwrap_or("—"),
                        started.channel_id
                    );
                    println!(
                        "  Project Lead: {} | completion: {} | Lead home: {}",
                        b.project_lead_instance_id, b.completion_mode, started.lead_home
                    );
                    println!("  worktree: {}", b.worktree_path.as_deref().unwrap_or("—"));
                }
            }
            BuildCmd::PendingStart { slug } => {
                let p = svc.pending_start(&slug)?;
                if cli_json {
                    print_json(&serde_json::json!({"pending":p}))?;
                } else {
                    println!(
                        "{} · {} · {} · attempt {}",
                        p.ticket_id, p.slug, p.phase, p.attempt
                    );
                    if let (Some(branch), Some(path)) = (&p.branch, &p.worktree_path) {
                        println!(
                            "Inspect {branch} at {path} including ignored and untracked files."
                        );
                    }
                    if p.dismissible_phase() {
                        println!(
                            "Check upstream status and confirm setup has stopped before `ab build dismiss-start {slug} --attempt {}`.",
                            p.attempt
                        );
                    } else {
                        println!("Retry the original start request.");
                    }
                }
            }
            BuildCmd::DismissStart { slug, attempt } => {
                let p = svc.dismiss_start(&slug, &attempt)?;
                let mut warnings =
                    vec!["Reconcile upstream ticket status before retrying.".to_owned()];
                if let (Some(branch), Some(path)) = (&p.branch, &p.worktree_path) {
                    warnings.push(format!("Preserved {branch} at {path}. Inspect files and refs, fix setup and retry with --slug FRESH."));
                }
                if cli_json {
                    print_json(&serde_json::json!({"dismissed":p,"warnings":warnings}))?;
                } else {
                    println!("Dismissed start {slug} ({attempt}) for {}.", p.ticket_id);
                    for warning in warnings {
                        println!("{warning}");
                    }
                }
            }
            BuildCmd::List { all } => {
                let list = svc.build_list(all)?;
                let views = svc.open_board()?.inspect_builds(&list)?;
                if cli_json {
                    print_json(&views)?;
                } else if list.is_empty() {
                    println!("(no builds)");
                } else {
                    for (b, v) in list.iter().zip(views) {
                        println!(
                            "[{} · {}] {} · {}",
                            b.project_lead_instance_id,
                            b.completion_mode,
                            format_status_build_line(b),
                            inspection::summary(&v)
                        );
                    }
                }
            }
            BuildCmd::Show { slug } => {
                let detail = svc.build_show(slug.as_deref())?;
                let view = &detail.inspection;
                if cli_json {
                    let mut out = serde_json::to_value(&detail)?;
                    out["build"] = detail.inspection;
                    print_json(&out)?;
                } else {
                    let b = &detail.build;
                    println!("Build `{}` ({})", b.slug, b.id);
                    println!("  {}", inspection::summary(view));
                    for c in view["changes"].as_array().unwrap() {
                        println!("  {}", inspection::change_text(c))
                    }
                    println!("  Project Lead: {}", b.project_lead_instance_id);
                    println!(
                        "  Lead home: {} | completion: {}",
                        detail.lead_home, b.completion_mode
                    );
                    if let Some(summary) = b.coordination_summary() {
                        println!("  ticket: {:?} | {summary}", b.ticket_id);
                    } else {
                        println!(
                            "  ticket: {:?} | target: {} | branch: {}",
                            b.ticket_id,
                            b.target_branch.as_deref().unwrap_or("—"),
                            b.branch.as_deref().unwrap_or("—")
                        );
                    }
                    println!(
                        "  status: {} | stage: {} | turns: {}/{}",
                        b.status, b.stage, b.turns_used, b.turns_budget
                    );
                    if b.change_count == 1 {
                        println!(
                            "  verify: {} (sha={:?}, receipt={:?})",
                            inspection::field(view, "verify_status"),
                            b.verify_sha,
                            b.verify_receipt_id
                        );
                        println!("  worktree: {}", b.worktree_path.as_deref().unwrap_or("—"));
                    }
                    for row in &detail.evidence {
                        println!("  evidence: {row}");
                    }
                    if let Some(ch) = &detail.channel {
                        println!("  channel: #{}", ch.id);
                    }
                    if b.has_pr() {
                        let ident = b
                            .pr_number
                            .map(|n| format!("#{n}"))
                            .unwrap_or_else(|| "(no number)".to_string());
                        let mut line = format!(
                            "  pr: {ident} [{}]",
                            b.pr_state.as_deref().unwrap_or("unknown")
                        );
                        if let Some(url) = &b.pr_url {
                            line.push_str(&format!(" {url}"));
                        }
                        if let Some(head) = &b.pr_head_sha {
                            line.push_str(&format!(
                                " (head {})",
                                autobuild::forge::short_sha(head, 7)
                            ));
                        }
                        println!("{line}");
                    }
                    if b.status == "merged" {
                        println!(
                            "  landing: {}",
                            landing_line(b, detail.landing_source.as_deref())
                        );
                    }
                    println!("  summary: {}", b.summary);
                    if let Some(reason) = &b.blocked_reason {
                        println!("  blocked: {reason}");
                    }
                    for t in &detail.held_turns {
                        println!("  HELD: {}", format_held_turn_line(t));
                    }
                    let ro = &detail.runner_overrides;
                    if !ro.build.is_empty() || !ro.jobs.is_empty() {
                        let now = chrono::Utc::now();
                        println!("  runner overrides:");
                        for o in &ro.build {
                            println!("    - build {}", format_build_override_line(o, now));
                        }
                        for j in &ro.jobs {
                            println!("    - spawn {}", format_job_override_line(j));
                        }
                    }
                    if !detail.specialist_jobs.is_empty() {
                        println!("  specialists:");
                        for j in &detail.specialist_jobs {
                            println!("    - {}", format_job_line(j));
                        }
                    }
                    if !detail.recent_turns.is_empty() {
                        println!("  recent turns:");
                        for t in &detail.recent_turns {
                            println!("    - {}", format_turn_line(t));
                        }
                    }
                }
            }
            BuildCmd::Update {
                build,
                status,
                stage,
                summary,
                blocked,
                unblock,
                pr,
                pr_number,
                clear_pr,
                change: _,
            } => {
                let blocked_arg = if unblock {
                    Some(None)
                } else {
                    blocked.as_deref().map(Some)
                };
                let pr_set = pr.is_some() || pr_number.is_some();
                let pr_arg = if clear_pr {
                    Some(autobuild::service::PrLinkArg::Clear)
                } else if pr.is_some() || pr_number.is_some() {
                    Some(autobuild::service::PrLinkArg::Set {
                        url: pr,
                        number: pr_number,
                    })
                } else {
                    None
                };
                let b = svc.build_update_detailed(
                    build.as_deref(),
                    status.as_deref(),
                    stage.as_deref(),
                    summary.as_deref(),
                    blocked_arg,
                    pr_arg,
                )?;
                if cli_json {
                    print_json(&svc.landing_json(&b)?)?;
                } else {
                    println!(
                        "Updated `{}` -> [{} | {}] {}",
                        b.slug, b.status, b.stage, b.summary
                    );
                    if clear_pr {
                        println!("  pr: cleared");
                    } else if let Some(label) = b.pr_label().filter(|_| pr_set) {
                        println!("  pr: {label}");
                    }
                }
            }
            BuildCmd::Budget { slug, add } => {
                let b = svc.build_budget(&slug, add)?;
                if cli_json {
                    print_json(&b)?;
                } else {
                    println!(
                        "Budget for `{}` is now {}/{} (status={})",
                        b.slug, b.turns_used, b.turns_budget, b.status
                    );
                }
            }
            BuildCmd::Reconcile {
                slug,
                director,
                role,
                assume_dead: _,
                reason,
            } => {
                use autobuild::service::ReconcileStatus;
                let poll = std::time::Duration::from_secs(20);
                let res = match role.as_deref() {
                    Some(role) => svc.role_reconcile_assume_dead(role, &reason, poll)?,
                    None => {
                        svc.build_reconcile_assume_dead(slug.as_deref(), director, &reason, poll)?
                    }
                };
                if cli_json {
                    print_json(&res)?;
                } else {
                    for t in &res.turns {
                        println!(
                            "held turn {} ({}): host={} pgid={} starttime={} boot_id={} hold=\"{}\" -> {}",
                            t.turn_id,
                            t.actor,
                            t.host.as_deref().unwrap_or("-"),
                            t.pgid.map(|v| v.to_string()).unwrap_or_else(|| "-".into()),
                            t.starttime
                                .map(|v| v.to_string())
                                .unwrap_or_else(|| "-".into()),
                            t.boot_id.as_deref().unwrap_or("-"),
                            t.hold_reason,
                            t.classification
                        );
                        for (pid, start) in &t.live_members {
                            println!("  live pid {pid} (starttime {start})");
                        }
                    }
                    match res.status {
                        ReconcileStatus::NothingToDo => {
                            println!("no held turns for {}; nothing to do", res.target)
                        }
                        ReconcileStatus::RefusedLive => println!(
                            "refused: verified live process(es) still belong to the held turn(s); nothing was written"
                        ),
                        ReconcileStatus::Queued => {
                            println!("queued; will apply when ab up starts")
                        }
                        ReconcileStatus::Applied => println!(
                            "applied: held turn(s) of {} reconciled as assumed-dead",
                            res.target
                        ),
                        ReconcileStatus::Refused => println!(
                            "refused by the supervisor: {}",
                            res.result.as_deref().unwrap_or("")
                        ),
                        ReconcileStatus::Superseded => println!(
                            "resolved by normal reconciliation: {}",
                            res.result.as_deref().unwrap_or("")
                        ),
                        ReconcileStatus::Pending => println!(
                            "still pending after 20s (batch {}); the supervisor will process it",
                            res.batch_id.as_deref().unwrap_or("-")
                        ),
                    }
                }
                if matches!(
                    res.status,
                    ReconcileStatus::RefusedLive | ReconcileStatus::Refused
                ) {
                    std::process::exit(3);
                }
            }
            BuildCmd::Complete { slug, summary } => {
                let res = svc.build_complete(&slug, &summary)?;
                if cli_json {
                    print_json(&res)?
                } else {
                    println!(
                        "Completed build `{}` — {}",
                        res.build.slug, res.build.summary
                    );
                    for c in res.landed {
                        println!("  Landed {c}")
                    }
                    if res.effects_pending {
                        println!("  Terminal effects pending")
                    }
                    for w in res.warnings {
                        eprintln!("warning: {w}")
                    }
                }
            }
            BuildCmd::Abort { slug, reason } => {
                let res = svc.build_abort(&slug, reason.as_deref())?;
                if cli_json {
                    print_json(&res)?;
                } else {
                    println!(
                        "Aborted build `{}` (cancelled: {} job(s), {} wake(s), {} timer(s); worktree_removed={}, branch_deleted={})",
                        res.build.slug,
                        res.cancelled_jobs,
                        res.cancelled_wakes,
                        res.cancelled_timers,
                        res.worktree_removed,
                        res.branch_deleted
                    );
                    for c in res.landed {
                        println!("  Landed {c}")
                    }
                    if res.effects_pending {
                        println!("  Terminal effects pending")
                    }
                    if res.ticket_reset
                        && let Some(tid) = &res.build.ticket_id
                    {
                        println!("  ticket {tid} reset to `ready`");
                    }
                    for w in &res.warnings {
                        eprintln!("warning: {w}");
                    }
                }
            }
        },

        Commands::Msg { cmd } => match cmd {
            MsgCmd::Post {
                channel,
                body,
                thread,
                attachments,
                as_actor: _,
            } => {
                let atts = parse_attachments(&attachments)?;
                let m = svc.msg_post(&channel, &body, thread, &atts)?;
                if cli_json {
                    print_json(&m)?;
                } else {
                    println!("Posted [#{}] to #{} as {}", m.id, m.channel_id, m.author);
                }
            }
            MsgCmd::Read {
                channel,
                thread,
                since,
                limit,
            } => {
                let msgs = svc.msg_read(&channel, thread, since, limit)?;
                if cli_json {
                    print_json(&msgs)?;
                } else if msgs.is_empty() {
                    println!("(no messages)");
                } else {
                    for m in &msgs {
                        let t = m
                            .thread_id
                            .map(|id| format!(" (thread #{id})"))
                            .unwrap_or_default();
                        let atts = format_attachments_inline(&m.attachments, &svc.repo_root);
                        println!("{}", read_entry(m, &t, &atts));
                    }
                }
            }
            MsgCmd::PinSummary { channel, summary } => {
                svc.msg_pin_summary(&channel, &summary)?;
                if cli_json {
                    print_json(&serde_json::json!({"ok": true, "channel": channel}))?;
                } else {
                    println!("Updated pinned summary for #{channel}.");
                }
            }
        },

        Commands::Briefing { cmd, channel } => {
            let svc = svc.with_briefing_channel(&channel);
            match cmd {
                BriefingCmd::Show => {
                    let res = svc.briefing_show()?;
                    if cli_json {
                        print_json(&res)?;
                    } else if let Some(text) = &res.briefing {
                        println!("{text}");
                    } else {
                        println!("(no briefing set)");
                    }
                }
                BriefingCmd::Set {
                    text,
                    file,
                    stdin,
                    clear,
                } => {
                    let res = if clear {
                        svc.briefing_set(None)?
                    } else if let Some(path) = file {
                        svc.briefing_set_from_file(&path)?
                    } else if stdin {
                        svc.briefing_set_from_reader(std::io::stdin().lock())?
                    } else if let Some(inline) = text {
                        svc.briefing_set(Some(&inline))?
                    } else {
                        bail!("one of <text>, --file, --stdin, or --clear is required");
                    };
                    if cli_json {
                        print_json(&res)?;
                    } else if res.briefing.is_some() {
                        println!("Updated Director Briefing.");
                    } else {
                        println!("Cleared Director Briefing.");
                    }
                }
            }
        }

        Commands::Terminate { .. } => bail!("terminate requires --profile"),
        Commands::Spawn {
            change,
            dir,
            name,
            reply_to,
            role,
            prompt,
            thread,
            build,
            force,
            fresh,
            runner,
            model,
            args,
        } => {
            if name.is_some() || reply_to.is_some() {
                bail!("standalone flags require --profile")
            }
            let job = svc.spawn_specialist_opts(
                &role,
                &autobuild::service::SpawnOptions {
                    prompt: prompt.as_deref(),
                    thread_id: thread,
                    build: build.as_deref(),
                    change: change.as_deref(),
                    dir: dir.as_deref(),
                    force,
                    fresh,
                    runner_override: PartialRunnerOverride::from_flags(
                        runner.as_deref(),
                        model.as_deref(),
                        &args,
                    ),
                },
            )?;
            if cli_json {
                print_json(&job)?;
            } else {
                println!(
                    "Queued specialist `{}` ({}) for build {} instance {} change {}",
                    job.role,
                    job.id,
                    job.build_id,
                    job.instance_id,
                    job.change_id.as_deref().unwrap_or("none")
                );
                if let Some(o) = &job.spawn_override {
                    println!("  runner override: {}", o.describe());
                }
            }
        }

        Commands::Timezone { cmd } => {
            let res = match cmd {
                None => svc.timezone_show()?,
                Some(TimezoneCmd::Set { zone }) => svc.timezone_set(&zone)?,
            };
            if cli_json {
                print_json(&res)?;
            } else {
                print!("{}", format_timezone_text(&res));
            }
        }

        Commands::Restart {
            now,
            cancel,
            reason,
        } => {
            let res = svc.restart(now, cancel, reason.as_deref())?;
            if cli_json {
                print_json(&res)?;
            } else {
                print!("{}", format_restart_text(&res));
            }
        }

        Commands::Timer { cmd } => match cmd {
            TimerCmd::Set {
                delay,
                note,
                channel,
                target,
            } => {
                let secs = parse_duration_seconds(&delay)?;
                let t = svc.timer_set(secs, &note, channel.as_deref(), target.as_deref())?;
                if cli_json {
                    print_json(&t)?;
                } else {
                    println!(
                        "Scheduled timer {} for {} at {} ({})",
                        t.id, t.target, t.fire_at, t.note
                    );
                }
            }
            TimerCmd::List { status, target } => {
                let entries = svc.timer_list(status.as_filter(), target.as_deref())?;
                if cli_json {
                    print_json(&entries)?;
                } else if entries.is_empty() {
                    let scope =
                        autobuild::service::timer_list_target(&svc.actor, target.as_deref())
                            .unwrap_or_else(|| "all targets".to_string());
                    println!("No {} timers for {scope}.", status.as_str());
                } else {
                    for e in &entries {
                        println!("{}", autobuild::board::format_timer_list_line(e));
                    }
                }
            }
            TimerCmd::Cancel { id } => {
                let cancelled = svc.timer_cancel(&id)?;
                if cli_json {
                    print_json(&serde_json::json!({"id": id, "cancelled": cancelled}))?;
                } else if cancelled {
                    println!("Cancelled timer {id}.");
                } else {
                    println!("Timer {id} was not pending.");
                }
            }
        },

        Commands::Runner { cmd } => match cmd {
            RunnerCmd::Override {
                scope,
                build: Some(build),
                runner,
                model,
                args,
                ttl,
                reason,
            } => {
                let out = svc.runner_build_override(
                    &build,
                    &scope,
                    runner.as_deref(),
                    model.as_deref(),
                    &args,
                    ttl.as_deref(),
                    reason.as_deref(),
                )?;
                if cli_json {
                    print_json(&out)?;
                } else {
                    let now = chrono::Utc::now();
                    println!(
                        "Set build runner override: {}",
                        format_build_override_line(&out.override_row, now)
                    );
                    if let Some(prev) = &out.previous {
                        println!(
                            "Replaced {} set by `{}`.",
                            prev.partial().describe(),
                            prev.set_by
                        );
                    }
                }
            }
            RunnerCmd::Override {
                scope,
                build: None,
                runner,
                model,
                args,
                ttl,
                reason,
            } => {
                let Some(runner) = runner else {
                    anyhow::bail!(
                        "`--runner` is required for repo-wide overrides (per-build overrides with `--build <slug>` may set only --model or --arg)"
                    );
                };
                let Some(ttl) = ttl else {
                    anyhow::bail!(MISSING_REPO_OVERRIDE_TTL);
                };
                let out = svc.runner_override(
                    &scope,
                    &runner,
                    model.as_deref(),
                    &args,
                    &ttl,
                    reason.as_deref(),
                )?;
                if cli_json {
                    print_json(&out)?;
                } else {
                    println!(
                        "Set runner override: {}",
                        format_override_line(&out.override_row, chrono::Utc::now())
                    );
                    if let Some(prev) = &out.previous {
                        if out.superseded_pending {
                            println!(
                                "Superseded pending Director fallback `{}` (not yet launched).",
                                prev.runner
                            );
                        } else {
                            println!("Replaced `{}` set by `{}`.", prev.runner, prev.set_by);
                        }
                    }
                    if out.hold_lifted {
                        println!("Lifted the Director fallback hold; Director re-woken.");
                    }
                }
            }
            RunnerCmd::Clear { scope, all, build } => {
                let out = svc.runner_clear(scope.as_deref(), all, build.as_deref())?;
                if cli_json {
                    print_json(&out)?;
                } else {
                    if out.cleared.is_empty() && out.cleared_build.is_empty() {
                        println!("No runner overrides to clear.");
                    }
                    for o in &out.cleared_build {
                        println!(
                            "Cleared build override {}/{} (was {}, set by `{}`).",
                            o.build,
                            o.scope,
                            o.partial().describe(),
                            o.set_by
                        );
                    }
                    for o in &out.cleared {
                        let pending = if o.is_pending() {
                            " (superseded pending Director fallback)"
                        } else {
                            ""
                        };
                        println!(
                            "Cleared runner override `{}` (was `{}` set by `{}`){pending}.",
                            o.scope, o.runner, o.set_by
                        );
                    }
                    if out.hold_lifted {
                        println!("Lifted the Director fallback hold; Director re-woken.");
                    }
                }
            }
            RunnerCmd::List { build } => {
                let entries = svc.runner_list(build.as_deref())?;
                if cli_json {
                    print_json(&entries)?;
                } else {
                    let mut repo = Vec::new();
                    let mut builds = Vec::new();
                    let mut jobs = Vec::new();
                    for e in &entries {
                        match e {
                            RunnerListEntry::Repo(o) => repo.push(o),
                            RunnerListEntry::Build(o) => builds.push(o),
                            RunnerListEntry::Job(j) => jobs.push(j),
                        }
                    }
                    println!("Runner overrides ({}):", repo.len());
                    if repo.is_empty() {
                        println!("  (none)");
                    }
                    let now = chrono::Utc::now();
                    for o in &repo {
                        println!("  - {}", format_override_line(o, now));
                    }
                    if !builds.is_empty() {
                        println!("Build overrides ({}):", builds.len());
                        for o in &builds {
                            println!("  - {}", format_build_override_line(o, now));
                        }
                    }
                    if !jobs.is_empty() {
                        println!("Spawn overrides ({}):", jobs.len());
                        for j in &jobs {
                            println!("  - {}", format_job_override_line(j));
                        }
                    }
                }
            }
        },

        Commands::Verify { .. } => unreachable!("handled with repository selection"),
        Commands::Skills {
            cmd: SkillsCmd::Install { .. } | SkillsCmd::Uninstall { .. },
        } => unreachable!("`ab skills install|uninstall` handled before Service::from_env"),

        Commands::Skills {
            cmd:
                SkillsCmd::Upgrade {
                    check,
                    ticket_body,
                    plan,
                    ..
                },
        } => {
            let cwd = std::env::current_dir()?;
            if plan {
                // Every tier is a successful plan (exit 0); a refusal is an `Err`.
                let report = svc.skills_plan(&cwd)?;
                if cli_json {
                    print_json(&report)?;
                } else {
                    print_skills_plan(&report);
                }
            } else if ticket_body {
                let out = svc.skills_ticket_body(&cwd)?;
                if cli_json {
                    print_json(&out)?;
                } else {
                    print!("{}", out.body);
                }
            } else if check {
                let report = svc.skills_check(&cwd)?;
                if cli_json {
                    print_json(&report)?;
                } else {
                    print_skills_check(&report);
                }
                if !report.ok {
                    std::process::exit(1);
                }
            } else {
                let report = svc.skills_upgrade(&cwd)?;
                if cli_json {
                    print_json(&report)?;
                } else {
                    print_skills_upgrade(&report);
                }
                if !report.ok {
                    std::process::exit(1);
                }
            }
        }

        Commands::Merge { cmd } => match cmd {
            MergeCmd::Approve {
                slug,
                waive_verify,
                change: _,
                allow_active_children,
                local,
                method,
                auto,
            } => {
                let opts = autobuild::service::MergeApproveOptions {
                    waive_verify,
                    allow_active_children,
                    local,
                    method: method.map(|m| m.as_str().to_string()),
                    auto,
                };
                let destination = svc.landing_destination()?;
                eprintln!("Approving {destination}");
                let res = svc.merge_approve_with(&slug, &opts)?;
                if !cli_json {
                    println!("{destination}");
                }
                if cli_json {
                    print_json(&svc.landing_json(&res)?)?;
                } else {
                    let pr = res
                        .pr_number
                        .map(|n| format!(" (PR #{n})"))
                        .unwrap_or_default();
                    match res.outcome.as_str() {
                        "queued" => println!(
                            "Queued{pr} `{}` for merge into `{}`; finalization runs when the forge reports the merge",
                            svc.landing_label(&res.build),
                            res.target_branch
                        ),
                        "already_merged" if !res.resumed => {
                            println!(
                                "`{}` is already merged and finalized",
                                svc.landing_label(&res.build)
                            )
                        }
                        _ => println!(
                            "Merged `{}`{pr} into `{}` at {}",
                            svc.landing_label(&res.build),
                            res.target_branch,
                            res.merged_sha.as_deref().unwrap_or("(pending)")
                        ),
                    }
                    if res.cleanup_deferred {
                        println!("  worktree cleanup deferred until running turns exit");
                    }
                    if let Some(parent_slug) = &res.parent_build_slug {
                        if res.parent_verify_invalidated {
                            println!(
                                "  notified parent integration build `{parent_slug}` (previous verify status invalidated)"
                            );
                        } else if res.parent_update_error.is_none() {
                            println!("  notified parent integration build `{parent_slug}`");
                        }
                    }
                    if let Some(err) = &res.parent_update_error {
                        eprintln!("warning: parent integration build update failed: {err}");
                    }
                    for warning in &res.warnings {
                        eprintln!("warning: {warning}");
                    }
                }
            }
            MergeCmd::Complete {
                slug,
                force,
                change: _,
            } => {
                let res = svc.merge_complete(&slug, force)?;
                if cli_json {
                    print_json(&svc.landing_json(&res)?)?;
                } else {
                    if res.already_finalized {
                        println!(
                            "`{}` is already merged and finalized",
                            svc.landing_label(&res.build)
                        );
                    } else {
                        println!(
                            "{} `{}` merged at {} ({})",
                            if res.resumed {
                                "Resumed finalization:"
                            } else {
                                "Completed:"
                            },
                            svc.landing_label(&res.build),
                            res.merged_sha.as_deref().unwrap_or("(unknown)"),
                            res.merged_sha_kind.as_deref().unwrap_or("-")
                        );
                    }
                    if res.cleanup_deferred {
                        println!("  worktree cleanup deferred until running turns exit");
                    }
                    if !res.finalization_complete && !res.already_finalized {
                        println!("  finalization still pending; `ab up` resumes it");
                    }
                    for warning in &res.warnings {
                        eprintln!("warning: {warning}");
                    }
                }
            }
        },

        Commands::Tail { channel, last } => {
            let board = svc.open_board()?;
            let (initial, mut last_id) = tail_initial_window(&board, channel.as_deref(), last)?;
            for m in &initial {
                if !write_tail_entry(m, cli_json)? {
                    return Ok(());
                }
            }

            let shutdown = Arc::new(AtomicBool::new(false));
            let s_clone = Arc::clone(&shutdown);
            let _ = ctrlc::set_handler(move || {
                s_clone.store(true, Ordering::SeqCst);
            });

            while !shutdown.load(Ordering::SeqCst) {
                let b = svc.open_board()?;
                let next = b.read_messages(channel.as_deref(), None, Some(last_id), 100)?;
                for m in next {
                    if !write_tail_entry(&m, cli_json)? {
                        return Ok(());
                    }
                    last_id = last_id.max(m.id);
                }
                thread::sleep(Duration::from_millis(300));
            }
        }
    }

    Ok(())
}

/// Initial `ab tail` window: the newest `last` messages (ascending) plus the id to poll forward
/// from (the newest message's id, or 0 on an empty board/channel). `last = 0` prints nothing but
/// still starts after the current newest message.
fn tail_initial_window(
    board: &Board,
    channel: Option<&str>,
    last: usize,
) -> Result<(Vec<Message>, i64)> {
    let fetch = i64::try_from(last.max(1)).unwrap_or(i64::MAX);
    let mut window = board.read_recent_messages(channel, None, fetch)?;
    let cursor = window.last().map_or(0, |m| m.id);
    window.drain(..window.len().saturating_sub(last));
    Ok((window, cursor))
}

/// One unread message in `ab inbox` / `ab wait` text output. A thread reply carries
/// ` (thread #N)` so the reader can answer with `ab msg post --thread N`.
fn inbox_line(m: &Message, atts: &str) -> String {
    let thread = m
        .thread_id
        .map(|t| format!(" (thread #{t})"))
        .unwrap_or_default();
    format!(
        "  [#{}]{thread} {}{atts}: {}",
        m.id,
        format_author_plain(&m.author),
        m.body
    )
}

/// `ab status` line for pending `external:*` wakes (ADR 019), grouped per external actor in
/// first-seen order; `None` when there are none. They are never dispatched as coordinator work.
fn external_wakes_line(wakes: &[&Wake]) -> Option<String> {
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for w in wakes {
        match counts.iter_mut().find(|(t, _)| *t == w.target) {
            Some((_, n)) => *n += 1,
            None => counts.push((&w.target, 1)),
        }
    }
    if counts.is_empty() {
        return None;
    }
    let parts: Vec<String> = counts.iter().map(|(t, n)| format!("{t} ({n})")).collect();
    Some(format!(
        "External agent wakes (not dispatched): {}",
        parts.join(", ")
    ))
}

/// The `ab wait --ack` footer listing the wakes it completed.
fn acked_wakes_line(ids: &[i64]) -> String {
    let ids: Vec<String> = ids.iter().map(|id| format!("#{id}")).collect();
    format!("Acknowledged wake(s): {}.", ids.join(", "))
}

/// One message in `ab msg read` text output (`thread` is ` (thread #N)` or empty).
fn read_entry(m: &Message, thread: &str, atts: &str) -> String {
    format!(
        "[#{}]{thread} {} ({}){atts}:\n{}\n",
        m.id,
        format_author_plain(&m.author),
        m.created_at,
        m.body
    )
}

/// One message in `ab tail` output.
fn tail_line(m: &Message) -> String {
    format!(
        "[#{}] #{} {}: {}",
        m.id,
        m.channel_id,
        format_author_plain(&m.author),
        m.body
    )
}

/// One message in `ab tail` output: the [`tail_line`] text, or with `--json` one compact JSON
/// object (NDJSON), the same `Message` shape as each `ab --json msg read` element. Serde escapes
/// newlines inside strings, so a multi-line body still yields a single line.
fn tail_entry(m: &Message, json: bool) -> Result<String> {
    Ok(if json {
        serde_json::to_string(m)?
    } else {
        tail_line(m)
    })
}

/// Writes one `ab tail` entry plus a newline and flushes it, so a pipe consumer sees each message
/// immediately. Returns `Ok(false)` when the reader has gone away (EPIPE), so the caller exits
/// cleanly instead of panicking like `println!` would; other I/O errors are returned.
fn write_tail_entry(m: &Message, json: bool) -> Result<bool> {
    let text = tail_entry(m, json)? + "\n";
    match write_stdout(&text) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(false),
        Err(e) => Err(anyhow!("could not write `ab tail` output: {e}")),
    }
}

fn render_verify(out: autobuild::service::verification::Output, json: bool) -> Result<()> {
    let r = &out.receipt;
    if json {
        print_json(&out)?;
    } else {
        let status = if !r.clean {
            "DIRTY"
        } else if r.passed {
            "PASSED"
        } else {
            "FAILED"
        };
        println!(
            "Verify {} | receipt={} | commit={} | clean={} | change={} ({}) | repo={} ({}) | integrity={} | log={}",
            status,
            r.id,
            &r.commit_sha[..r.commit_sha.len().min(10)],
            r.clean,
            out.change,
            r.change_id,
            out.repo,
            r.repository_id,
            out.integrity,
            out.log_file.display()
        );
    }
    if !r.passed || !r.clean {
        exit_flushed(1);
    }
    Ok(())
}

fn render_worktrees(value: serde_json::Value, json: bool) -> Result<()> {
    if json {
        return print_json(&value);
    }
    for key in ["changes", "pending", "change", "dismissed"] {
        if let Some(entry) = value.get(key) {
            println!("{key}");
            for item in entry
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or(std::slice::from_ref(entry))
            {
                if let Some(fields) = item.as_object() {
                    for (name, v) in fields {
                        println!(
                            "  {name}  {}",
                            v.as_str()
                                .map(str::to_string)
                                .unwrap_or_else(|| v.to_string())
                        );
                    }
                } else {
                    println!("{item}")
                }
            }
        }
    }
    if let Some(warnings) = value["warnings"].as_array() {
        for w in warnings {
            eprintln!("warning: {}", w.as_str().unwrap_or("unknown warning"))
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(author: &str) -> Message {
        Message {
            author_instance_id: None,
            id: 7,
            channel_id: "general".into(),
            thread_id: None,
            author: author.into(),
            body: "hello".into(),
            mentions: vec![],
            attachments: vec![],
            created_at: "2026-12-07T00:00:00Z".into(),
        }
    }

    #[test]
    fn text_output_marks_external_agent_authors() {
        let ext = message("external:claude");
        assert_eq!(
            inbox_line(&ext, ""),
            "  [#7] external:claude [external agent]: hello"
        );
        assert_eq!(
            tail_line(&ext),
            "[#7] #general external:claude [external agent]: hello"
        );
        assert!(
            read_entry(&ext, "", "")
                .starts_with("[#7] external:claude [external agent] (2026-12-07T00:00:00Z):")
        );
        assert_eq!(
            tail_line(&message("external")),
            "[#7] #general external [external agent]: hello"
        );
    }

    #[test]
    fn text_output_leaves_other_authors_unmarked() {
        let user = message("user");
        assert_eq!(
            inbox_line(&user, " [receipt:vfy_1]"),
            "  [#7] user [receipt:vfy_1]: hello"
        );
        assert_eq!(tail_line(&user), "[#7] #general user: hello");
        assert_eq!(
            read_entry(&user, " (thread #3)", ""),
            "[#7] (thread #3) user (2026-12-07T00:00:00Z):\nhello\n"
        );
        assert!(!tail_line(&message("director")).contains("[external agent]"));
    }

    #[test]
    fn tail_entry_json_is_one_message_object_per_line() {
        let mut m = message("external:claude");
        m.body = "a\nb".into();
        let json = tail_entry(&m, true).unwrap();
        assert!(!json.contains('\n'), "{json}");
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v, serde_json::to_value(&m).unwrap());
        assert_eq!(v["author"], "external:claude");
        assert_eq!(v["body"], "a\nb");
        assert_eq!(tail_entry(&m, false).unwrap(), tail_line(&m));
    }

    #[test]
    fn status_groups_external_agent_wakes_per_actor() {
        let wake = |id: i64, target: &str| -> Wake {
            serde_json::from_value(serde_json::json!({
                "id": id, "target": target, "reason": "mention", "channel_id": "general",
                "message_id": null, "status": "pending", "created_at": "2026-12-07T00:00:00Z",
                "processed_at": null
            }))
            .unwrap()
        };
        let wakes = [
            wake(1, "external:claude"),
            wake(2, "external:my.bot"),
            wake(3, "external:claude"),
        ];
        let refs: Vec<&Wake> = wakes.iter().collect();
        assert_eq!(
            external_wakes_line(&refs).as_deref(),
            Some("External agent wakes (not dispatched): external:claude (2), external:my.bot (1)")
        );
        assert_eq!(external_wakes_line(&[]), None);
    }

    #[test]
    fn inbox_line_shows_thread_and_ack_footer() {
        let mut reply = message("director");
        reply.thread_id = Some(3);
        assert_eq!(inbox_line(&reply, ""), "  [#7] (thread #3) director: hello");
        assert_eq!(acked_wakes_line(&[12]), "Acknowledged wake(s): #12.");
        assert_eq!(
            acked_wakes_line(&[12, 13]),
            "Acknowledged wake(s): #12, #13."
        );
    }

    #[test]
    fn resolve_body_reads_files_and_stdin_byte_exact() {
        use std::io::Cursor;
        let dir = tempfile::tempdir().unwrap();
        let spec = dir.path().join("spec.md");
        std::fs::write(&spec, "# Spec\n\n  indented `code`\n\n").unwrap();
        let empty = dir.path().join("empty.md");
        std::fs::write(&empty, "").unwrap();
        let bad = dir.path().join("bad.bin");
        std::fs::write(&bad, [0xff, 0xfe, b'x']).unwrap();
        let mut no_stdin = Cursor::new(b"unused".to_vec());

        // A file, byte-exact.
        assert_eq!(
            resolve_body(None, Some(spec.clone()), &mut no_stdin).unwrap(),
            Some("# Spec\n\n  indented `code`\n\n".to_string())
        );
        // An empty file is an explicit empty body (clears on update), not "omitted".
        assert_eq!(
            resolve_body(None, Some(empty), &mut no_stdin).unwrap(),
            Some(String::new())
        );
        // Stdin via either flag.
        for (body, file) in [(Some("-".to_string()), None), (None, Some("-".into()))] {
            let mut stdin = Cursor::new(b"multi\nline\n".to_vec());
            assert_eq!(
                resolve_body(body, file, &mut stdin).unwrap(),
                Some("multi\nline\n".to_string())
            );
        }
        let mut empty_stdin = Cursor::new(Vec::new());
        assert_eq!(
            resolve_body(None, Some("-".into()), &mut empty_stdin).unwrap(),
            Some(String::new())
        );
        // Passthrough, and omitted stays omitted.
        assert_eq!(
            resolve_body(Some("inline".into()), None, &mut no_stdin).unwrap(),
            Some("inline".to_string())
        );
        assert_eq!(resolve_body(None, None, &mut no_stdin).unwrap(), None);
        assert_eq!(no_stdin.position(), 0, "stdin is only read for `-`");

        // Errors name their source.
        let missing = dir.path().join("missing.md");
        let e = resolve_body(None, Some(missing.clone()), &mut no_stdin).unwrap_err();
        assert!(
            format!("{e:#}").starts_with(&format!(
                "failed to read --body-file {}: ",
                missing.display()
            )),
            "{e:#}"
        );
        let e = resolve_body(None, Some(bad.clone()), &mut no_stdin).unwrap_err();
        assert!(
            format!("{e:#}")
                .starts_with(&format!("failed to read --body-file {}: ", bad.display())),
            "{e:#}"
        );
        let mut bad_stdin = Cursor::new(vec![0xff, 0xfe]);
        let e = resolve_body(Some("-".into()), None, &mut bad_stdin).unwrap_err();
        assert!(
            format!("{e:#}").starts_with("failed to read ticket body from stdin: "),
            "{e:#}"
        );
    }

    fn build(status: &str, summary: &str, pr: Option<(i64, &str)>) -> autobuild::board::Build {
        let json = serde_json::json!({
            "id": "bld_1", "slug": "feat", "ticket_id": null, "target_branch": "main",
            "branch": "ab/feat", "worktree_path": "/tmp/feat", "status": status,
            "stage": status, "summary": summary, "head_sha": null, "verify_receipt_id": null,
            "verify_sha": null, "verify_status": "passed", "blocked_reason": null,
            "turns_used": 1, "project_lead_instance_id":"director","turns_budget": 25, "merge_approved_by": null,
            "merge_approved_sha": null, "merge_approved_at": null,
            "pr_url": null, "pr_number": pr.map(|p| p.0), "pr_state": pr.map(|p| p.1),
            "pr_head_sha": null, "created_at": "t", "updated_at": "t",
        });
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn status_line_separates_pr_without_repeating() {
        let b = build(
            "merged",
            "Merged into target branch via the forge",
            Some((77, "merged")),
        );
        let line = format_status_build_line(&b);
        assert_eq!(
            line,
            "feat [merged | merged | verify:passed | turns:1/25 | PR #77 merged] Merged into target branch via the forge"
        );
        assert_eq!(line.matches("PR #77").count(), 1);

        let local = build("merged", "Merged into target branch", Some((99, "open")));
        assert!(
            format_status_build_line(&local).contains("| PR #99 open; landed locally]"),
            "{}",
            format_status_build_line(&local)
        );
        let none = build("active", "Working", None);
        assert_eq!(
            format_status_build_line(&none),
            "feat [active | active | verify:passed | turns:1/25] Working"
        );
    }

    #[test]
    fn held_turn_hints_name_each_target() {
        let b = build("active", "Working", None);
        let turn = |actor: &str, build_id: Option<&str>| TurnRun {
            actor: actor.into(),
            build_id: build_id.map(Into::into),
            ..Default::default()
        };
        let held = vec![
            turn("feedback", None),
            turn("lead:feat", Some(&b.id)),
            turn("director", None),
            turn("feedback", None),
            turn("lead:gone", Some("bld_missing")),
        ];
        assert_eq!(
            held_turn_reconcile_hints(&held, std::slice::from_ref(&b)),
            vec![
                "ab build reconcile --role feedback --assume-dead --reason <text>",
                "ab build reconcile feat --assume-dead --reason <text>",
                "ab build reconcile --director --assume-dead --reason <text>",
                "ab build reconcile <slug> --assume-dead --reason <text>",
            ]
        );
    }

    #[test]
    fn reactive_role_state_shows_disabled_and_paused() {
        let role = |enabled: bool, paused: bool| {
            serde_json::json!({
                "name": "feedback",
                "enabled": enabled,
                "paused": paused,
                "circuit_breaker": {"reason": "3/3 turns in the last hour"},
            })
        };
        let paused = "PAUSED (3/3 turns in the last hour; run `ab role resume feedback`)";
        assert_eq!(format_reactive_role_state(&role(true, true)), paused);
        assert_eq!(
            format_reactive_role_state(&role(false, true)),
            format!("disabled; {paused}")
        );
        assert_eq!(format_reactive_role_state(&role(true, false)), "active");
        assert_eq!(format_reactive_role_state(&role(false, false)), "disabled");
    }

    #[test]
    fn landing_line_prefers_journal() {
        let b = build("merged", "x", Some((99, "open")));
        assert_eq!(
            landing_line(&b, Some("local_merge")),
            "local merge (PR not merged on the forge)"
        );
        assert_eq!(landing_line(&b, Some("forge_event")), "forge (forge_event)");
        let merged = build("merged", "x", Some((99, "merged")));
        assert_eq!(
            landing_line(&merged, None),
            "forge (no finalization journal)"
        );
        let plain = build("merged", "x", None);
        assert_eq!(landing_line(&plain, Some("local_merge")), "local merge");
    }

    #[test]
    fn tail_initial_window_prints_newest_last_beyond_1000() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut board = Board::open_and_init(&dir.path().join("board.db")).unwrap();
        let ids_of = |msgs: &[Message]| msgs.iter().map(|m| m.id).collect::<Vec<_>>();

        let (rows, cursor) = tail_initial_window(&board, None, 5).unwrap();
        assert!(rows.is_empty());
        assert_eq!(cursor, 0, "empty board polls from the start");

        let mut merges = Vec::new();
        for i in 0..1050 {
            let ch = if i % 2 == 0 { "merges" } else { "escalations" };
            let m = board
                .post_message(ch, None, "system", &format!("n{i}"), &[])
                .unwrap();
            if ch == "merges" {
                merges.push(m.id);
            }
        }
        let newest = board.latest_message_id("escalations").unwrap();
        assert!(newest > 1000);

        let (rows, cursor) = tail_initial_window(&board, None, 5).unwrap();
        assert_eq!(ids_of(&rows), ((newest - 4)..=newest).collect::<Vec<_>>());
        assert_eq!(cursor, newest);

        let (rows, cursor) = tail_initial_window(&board, Some("merges"), 3).unwrap();
        assert_eq!(ids_of(&rows), merges[merges.len() - 3..].to_vec());
        assert_eq!(cursor, *merges.last().unwrap());

        let (rows, cursor) = tail_initial_window(&board, None, 0).unwrap();
        assert!(rows.is_empty(), "--last 0 prints nothing");
        assert_eq!(
            cursor, newest,
            "--last 0 still follows after the newest message"
        );
    }

    #[test]
    fn restart_status_and_response_text() {
        use autobuild::board::restart::{RestartMode, RestartRequest, SupervisorRuntime};
        use autobuild::service::RestartResponse;
        let holder = autobuild::supervisor::lifecycle::SupervisorHolder::current().encode();
        let req = |mode| RestartRequest {
            v: 1,
            incarnation: holder.clone(),
            mode,
            requested_by: "user".into(),
            reason: "manual restart".into(),
            requested_at: "2026-12-09T00:00:00Z".into(),
        };
        let ready = SupervisorRuntime::new(&holder, "1.0.0", Some("1.1.0".into()));
        let idle = SupervisorRuntime::new(&holder, "1.0.0", None);
        assert!(format_restart_status_lines(Some(&idle), None).is_empty());
        assert_eq!(
            format_restart_status_lines(Some(&ready), Some(&req(RestartMode::Now))),
            vec![
                "Restart ready: running 1.0.0 → 1.1.0 on disk".to_string(),
                "Restart pending (now) by user at 2026-12-09T00:00:00Z: manual restart".to_string(),
            ]
        );
        let res = |action: &str, request, previous| RestartResponse {
            action: action.into(),
            request,
            previous,
            supervisor_runtime: None,
        };
        let pid = std::process::id();
        assert_eq!(
            format_restart_text(&res("requested", Some(req(RestartMode::WhenIdle)), None)),
            format!("Restart requested (when_idle) for supervisor pid {pid}: manual restart\n")
        );
        assert_eq!(
            format_restart_text(&res(
                "requested",
                Some(req(RestartMode::Now)),
                Some(req(RestartMode::WhenIdle))
            )),
            format!(
                "Restart requested (now) for supervisor pid {pid}: manual restart; superseded pending when_idle request\n"
            )
        );
        assert_eq!(
            format_restart_text(&res("cancelled", Some(req(RestartMode::Now)), None)),
            "Restart request cancelled\n"
        );
        assert_eq!(
            format_restart_text(&res("none_pending", None, None)),
            "No restart request pending\n"
        );
    }
}
