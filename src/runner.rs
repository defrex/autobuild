use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::board::{Board, Build, Message, SpecialistJob, build_channel_id};
use crate::config::{Config, ResolvedRoleRunner, artifacts_dir};
use crate::skills;

#[derive(Debug, Clone)]
pub struct TurnRequest {
    pub turn_id: String,
    pub actor: String,
    pub role: String,
    pub build_slug: Option<String>,
    pub workdir: PathBuf,
    pub repo_root: PathBuf,
    pub prompt: String,
    pub runner: ResolvedRoleRunner,
    pub timeout_seconds: u64,
}

#[derive(Debug, Clone)]
pub struct TurnOutput {
    pub exit_code: i32,
    pub timed_out: bool,
    pub duration_ms: i64,
    pub transcript_rel_path: String,
    pub tail_excerpt: String,
}

pub fn prepend_self_to_path() -> String {
    let existing = std::env::var("PATH").unwrap_or_default();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let dir_str = dir.display().to_string();
        if existing.is_empty() {
            return dir_str;
        }
        return format!("{dir_str}:{existing}");
    }
    existing
}

/// Runs a single non-interactive agent turn using the configured local CLI adapter.
pub fn run_headless_turn(req: &TurnRequest) -> Result<TurnOutput> {
    let rel_log = format!("runs/{}.log", req.turn_id);
    let full_log = artifacts_dir(&req.repo_root).join(&rel_log);
    if let Some(parent) = full_log.parent() {
        fs::create_dir_all(parent)?;
    }

    let mut cmd = build_headless_command(&req.runner, &req.prompt)?;
    cmd.current_dir(&req.workdir)
        .env("AB_ACTOR", &req.actor)
        .env("AB_ROLE", &req.role)
        .env("AB_REPO_ROOT", &req.repo_root)
        .env("AB_TURN_ID", &req.turn_id)
        .env("PATH", prepend_self_to_path())
        .stdin(headless_stdin(&req.runner.runner))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if let Some(slug) = &req.build_slug {
        cmd.env("AB_BUILD", slug);
    }

    let started = Instant::now();
    let deadline = started
        .checked_add(Duration::from_secs(req.timeout_seconds))
        .with_context(|| {
            format!(
                "turn timeout_seconds out of range for monotonic clock: {}",
                req.timeout_seconds
            )
        })?;
    let mut child = cmd.spawn().with_context(|| {
        format!(
            "failed to spawn runner `{}` for actor `{}`",
            req.runner.runner, req.actor
        )
    })?;

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(req.prompt.as_bytes());
        let _ = stdin.flush();
    }

    // Drain stdout & stderr concurrently so large outputs never deadlock the child pipe.
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let out_handle = thread::spawn(move || -> Vec<u8> {
        let mut buf = Vec::new();
        if let Some(mut p) = stdout_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });

    let err_handle = thread::spawn(move || -> Vec<u8> {
        let mut buf = Vec::new();
        if let Some(mut p) = stderr_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });

    let mut timed_out = false;
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if Instant::now() >= deadline {
            timed_out = true;
            let _ = child.kill();
            break child.wait()?;
        }
        thread::sleep(Duration::from_millis(50));
    };

    let stdout_bytes = out_handle.join().unwrap_or_default();
    let stderr_bytes = err_handle.join().unwrap_or_default();
    let duration_ms = started.elapsed().as_millis() as i64;
    let exit_code = if timed_out {
        124
    } else {
        status.code().unwrap_or(-1)
    };

    let mut log_file = File::create(&full_log)?;
    writeln!(log_file, "# Autobuild Turn Transcript")?;
    writeln!(log_file, "turn_id: {}", req.turn_id)?;
    writeln!(log_file, "actor: {}", req.actor)?;
    writeln!(log_file, "runner: {}", req.runner.runner)?;
    writeln!(
        log_file,
        "exit_code: {exit_code} timed_out={timed_out} duration_ms={duration_ms}\n"
    )?;
    writeln!(log_file, "=== STDOUT ===")?;
    log_file.write_all(&stdout_bytes)?;
    if !stderr_bytes.is_empty() {
        writeln!(log_file, "\n=== STDERR ===")?;
        log_file.write_all(&stderr_bytes)?;
    }

    let stdout_str = String::from_utf8_lossy(&stdout_bytes);
    let stderr_str = String::from_utf8_lossy(&stderr_bytes);
    let combined = if stdout_str.trim().is_empty() {
        stderr_str.trim().to_string()
    } else {
        stdout_str.trim().to_string()
    };
    let tail_excerpt = truncate_tail(&combined, 600);

    Ok(TurnOutput {
        exit_code,
        timed_out,
        duration_ms,
        transcript_rel_path: rel_log,
        tail_excerpt,
    })
}

fn headless_stdin(adapter: &str) -> Stdio {
    if adapter == "agy" {
        Stdio::null()
    } else {
        Stdio::piped()
    }
}

fn build_headless_command(runner: &ResolvedRoleRunner, prompt: &str) -> Result<Command> {
    if let Some(shell_cmd) = runner.runner.strip_prefix("sh:") {
        let mut c = Command::new("sh");
        c.arg("-lc").arg(shell_cmd);
        return Ok(c);
    }
    if let Some(exec_path) = runner.runner.strip_prefix("cmd:") {
        let mut c = Command::new(exec_path);
        c.args(&runner.args);
        return Ok(c);
    }

    match runner.runner.as_str() {
        "claude" => {
            let mut c = Command::new("claude");
            c.arg("-p").arg("--dangerously-skip-permissions");
            if let Some(model) = &runner.model {
                c.arg("--model").arg(model);
            }
            c.args(&runner.args);
            Ok(c)
        }
        "codex" => {
            let mut c = Command::new("codex");
            c.arg("exec")
                .arg("--dangerously-bypass-approvals-and-sandbox")
                .arg("--json");
            if let Some(model) = &runner.model {
                c.arg("-m").arg(model);
            }
            c.args(&runner.args).arg("-");
            Ok(c)
        }
        "agy" => {
            let mut c = Command::new("agy");
            c.arg("--dangerously-skip-permissions")
                .arg("--output-format")
                .arg("stream-json");
            if let Some(model) = &runner.model {
                c.arg("--model").arg(model);
            }
            c.args(&runner.args).arg(format!("-p={prompt}"));
            Ok(c)
        }
        other => bail!(
            "unknown runner `{other}` (expected `claude`, `codex`, `agy`, `sh:<cmd>`, or `cmd:<path>`)"
        ),
    }
}

/// Launches an interactive native coding CLI in the `director` role.
pub fn launch_interactive_director(
    repo_root: &Path,
    config: &Config,
    board: &mut Board,
) -> Result<i32> {
    let runner = config.resolve_role("director");
    let skill = skills::load_skill(repo_root, "director")?;
    let builds = board.list_builds(false)?;
    let pending_wakes = board.list_pending_wakes(Some("director"))?;

    let mut summary_lines = Vec::new();
    for b in &builds {
        summary_lines.push(format!(
            "- `{}` [status={}, stage={}, verify={}, turns={}/{}] — {}",
            b.slug, b.status, b.stage, b.verify_status, b.turns_used, b.turns_budget, b.summary
        ));
    }
    let builds_block = if summary_lines.is_empty() {
        "(no active builds)".to_string()
    } else {
        summary_lines.join("\n")
    };

    let initial_prompt = format!(
        "{skill}\n\n---\n\n## Live Session Context\n- Repository: `{}`\n- Base branch: `{}`\n- Active builds:\n{builds_block}\n- Pending wakes for director: {}\n\nGreet the user concisely, summarize any pending `#merges` or `#escalations` (check `ab inbox`), and ask what they want to direct next.",
        repo_root.display(),
        config.base_branch,
        pending_wakes.len()
    );

    let _ = board.acquire_lease("director:interactive", "user-session", 86400);

    let mut cmd = match runner.runner.as_str() {
        "claude" => {
            let mut c = Command::new("claude");
            if let Some(model) = &runner.model {
                c.arg("--model").arg(model);
            }
            c.args(&runner.args).arg(&initial_prompt);
            c
        }
        "codex" => {
            let mut c = Command::new("codex");
            if let Some(model) = &runner.model {
                c.arg("-m").arg(model);
            }
            c.args(&runner.args).arg(&initial_prompt);
            c
        }
        "agy" => {
            let mut c = Command::new("agy");
            if let Some(model) = &runner.model {
                c.arg("--model").arg(model);
            }
            c.args(&runner.args).arg("-i").arg(&initial_prompt);
            c
        }
        other => {
            let _ = board.release_lease("director:interactive", Some("user-session"));
            bail!(
                "unsupported interactive director runner `{other}` (expected `claude`, `codex`, or `agy`)"
            );
        }
    };

    let status = cmd
        .current_dir(repo_root)
        .env("AB_ACTOR", "director")
        .env("AB_ROLE", "director")
        .env("AB_REPO_ROOT", repo_root)
        .env("PATH", prepend_self_to_path())
        .status()
        .with_context(|| format!("failed to launch interactive director `{}`", runner.runner));

    let _ = board.release_lease("director:interactive", Some("user-session"));
    Ok(status?.code().unwrap_or(0))
}

pub fn compose_lead_prompt(
    repo_root: &Path,
    build: &Build,
    pinned_summary: Option<&str>,
    unread_messages: &[Message],
    jobs: &[SpecialistJob],
) -> Result<String> {
    let skill = skills::load_skill(repo_root, "lead")?;
    let ch = build_channel_id(&build.slug);

    let pinned_block =
        pinned_summary.unwrap_or("(none yet — use `ab msg pin-summary` after major milestones)");

    let jobs_block = if jobs.is_empty() {
        "(no specialist jobs yet)".to_string()
    } else {
        jobs.iter()
            .rev()
            .take(10)
            .map(|j| {
                format!(
                    "- {} role=`{}` status=`{}` exit={:?}",
                    j.id, j.role, j.status, j.exit_code
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    let msgs_block = if unread_messages.is_empty() {
        "(no new messages)".to_string()
    } else {
        unread_messages
            .iter()
            .map(|m| {
                let thread = m
                    .thread_id
                    .map(|t| format!(" (thread #{t})"))
                    .unwrap_or_default();
                format!(
                    "[#{}]{} `{}` ({}):\n{}",
                    m.id, thread, m.author, m.created_at, m.body
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n---\n\n")
    };

    Ok(format!(
        r#"{skill}

---

## Current Build State
- Build slug: `{slug}` (id: `{id}`)
- Ticket: `{ticket}`
- Channel: `#{ch}`
- Target branch: `{target}` | Build branch: `{branch}`
- Worktree: `{worktree}`
- Status: `{status}` | Stage: `{stage}`
- Summary: {summary}
- HEAD: `{head}` | Verify: `{vstatus}` (sha: `{vsha}`, receipt: `{vrec}`)
- Turns used: {used}/{budget}

## Pinned Rolling Summary
{pinned_block}

## Recent Specialist Jobs
{jobs_block}

## New / Unread Messages in `#{ch}`
{msgs_block}

---

Take the appropriate next action(s) using `ab` CLI commands (`ab build update`, `ab spawn`, `ab msg post`, `ab msg pin-summary`, `ab timer set`), then exit cleanly.
"#,
        slug = build.slug,
        id = build.id,
        ticket = build.ticket_id.as_deref().unwrap_or("none"),
        target = build.target_branch,
        branch = build.branch,
        worktree = build.worktree_path,
        status = build.status,
        stage = build.stage,
        summary = build.summary,
        head = build.head_sha.as_deref().unwrap_or("unknown"),
        vstatus = build.verify_status,
        vsha = build.verify_sha.as_deref().unwrap_or("none"),
        vrec = build.verify_receipt_id.as_deref().unwrap_or("none"),
        used = build.turns_used,
        budget = build.turns_budget,
    ))
}

pub fn compose_specialist_prompt(
    repo_root: &Path,
    build: &Build,
    job: &SpecialistJob,
    pinned_summary: Option<&str>,
    recent_messages: &[Message],
) -> Result<String> {
    let skill = skills::load_skill(repo_root, &job.role)?;
    let ch = build_channel_id(&build.slug);
    let thread_hint = job
        .thread_id
        .map(|t| format!(" --thread {t}"))
        .unwrap_or_default();

    let context_msgs = if recent_messages.is_empty() {
        "(none)".to_string()
    } else {
        recent_messages
            .iter()
            .map(|m| format!("[#{}] `{}`: {}", m.id, m.author, m.body))
            .collect::<Vec<_>>()
            .join("\n\n")
    };

    Ok(format!(
        r#"{skill}

---

## Build Context
- Build slug: `{slug}`
- Channel: `#{ch}` (post your report with `ab msg post {ch}{thread_hint} "..."`)
- Target branch: `{target}` | Build branch: `{branch}`
- Worktree: `{worktree}`
- Verify status: `{vstatus}` (receipt: `{vrec}`)

## Pinned Summary
{pinned}

## Recent Build Messages
{context_msgs}

## Your Assignment (from Build Lead)
{assignment}
"#,
        slug = build.slug,
        target = build.target_branch,
        branch = build.branch,
        worktree = build.worktree_path,
        vstatus = build.verify_status,
        vrec = build.verify_receipt_id.as_deref().unwrap_or("none"),
        pinned = pinned_summary.unwrap_or("(none)"),
        assignment = job.prompt,
    ))
}

pub fn compose_reactive_director_prompt(
    repo_root: &Path,
    builds: &[Build],
    unread_blocks: &[(String, Vec<Message>)],
) -> Result<String> {
    let skill = skills::load_skill(repo_root, "director")?;
    let builds_block = if builds.is_empty() {
        "(no active builds)".to_string()
    } else {
        builds
            .iter()
            .map(|b| {
                format!(
                    "- `{}` [status={}, stage={}, verify={}, turns={}/{}] — {}",
                    b.slug,
                    b.status,
                    b.stage,
                    b.verify_status,
                    b.turns_used,
                    b.turns_budget,
                    b.summary
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    let mut msgs = String::new();
    for (ch, list) in unread_blocks {
        msgs.push_str(&format!("### #{ch}\n"));
        for m in list {
            msgs.push_str(&format!("[#{}] `{}`: {}\n\n", m.id, m.author, m.body));
        }
    }
    if msgs.is_empty() {
        msgs = "(no unread messages)".to_string();
    }

    Ok(format!(
        "{skill}\n\n---\n\n## Active Builds\n{builds_block}\n\n## Unread Messages\n{msgs}\n\n---\n\nRespond to pending requests using `ab` CLI commands (`ab build start`, `ab build abort`, `ab merge approve`, `ab msg post`, `ab build budget`, `ab timer set`), then exit cleanly.\n"
    ))
}

fn truncate_tail(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    let skip = count - max_chars;
    let tail: String = s.chars().skip(skip).collect();
    format!("...{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_command(runner: &ResolvedRoleRunner, prompt: &str, program: &str, args: &[&str]) {
        let command = build_headless_command(runner, prompt).unwrap();
        assert_eq!(command.get_program(), program);
        assert_eq!(command.get_args().collect::<Vec<_>>(), args);
    }

    #[test]
    fn headless_argv_matrix() {
        let cases = [
            (
                None,
                vec![],
                vec!["-p", "--dangerously-skip-permissions"],
                vec![
                    "exec",
                    "--dangerously-bypass-approvals-and-sandbox",
                    "--json",
                    "-",
                ],
                vec![
                    "--dangerously-skip-permissions",
                    "--output-format",
                    "stream-json",
                ],
            ),
            (
                Some("test-model"),
                vec![],
                vec![
                    "-p",
                    "--dangerously-skip-permissions",
                    "--model",
                    "test-model",
                ],
                vec![
                    "exec",
                    "--dangerously-bypass-approvals-and-sandbox",
                    "--json",
                    "-m",
                    "test-model",
                    "-",
                ],
                vec![
                    "--dangerously-skip-permissions",
                    "--output-format",
                    "stream-json",
                    "--model",
                    "test-model",
                ],
            ),
            (
                None,
                vec!["--extra", "two words"],
                vec![
                    "-p",
                    "--dangerously-skip-permissions",
                    "--extra",
                    "two words",
                ],
                vec![
                    "exec",
                    "--dangerously-bypass-approvals-and-sandbox",
                    "--json",
                    "--extra",
                    "two words",
                    "-",
                ],
                vec![
                    "--dangerously-skip-permissions",
                    "--output-format",
                    "stream-json",
                    "--extra",
                    "two words",
                ],
            ),
            (
                Some("test-model"),
                vec!["--extra", "two words"],
                vec![
                    "-p",
                    "--dangerously-skip-permissions",
                    "--model",
                    "test-model",
                    "--extra",
                    "two words",
                ],
                vec![
                    "exec",
                    "--dangerously-bypass-approvals-and-sandbox",
                    "--json",
                    "-m",
                    "test-model",
                    "--extra",
                    "two words",
                    "-",
                ],
                vec![
                    "--dangerously-skip-permissions",
                    "--output-format",
                    "stream-json",
                    "--model",
                    "test-model",
                    "--extra",
                    "two words",
                ],
            ),
        ];
        for (model, args, claude, codex, agy) in cases {
            for prompt in [
                "hello world",
                "--apparent-option",
                "",
                "line one\n\"quoted\" 'text' λ=✓",
            ] {
                for (adapter, expected) in [("claude", &claude), ("codex", &codex), ("agy", &agy)] {
                    let runner = ResolvedRoleRunner {
                        runner: adapter.into(),
                        model: model.map(str::to_owned),
                        args: args.iter().map(|s| (*s).to_owned()).collect(),
                    };
                    let bound = format!("-p={prompt}");
                    let mut expected = expected.clone();
                    if adapter == "agy" {
                        expected.push(&bound);
                    }
                    assert_command(&runner, prompt, adapter, &expected);
                }
            }
        }
    }

    #[test]
    fn only_exact_agy_receives_eof_instead_of_piped_prompt() {
        let prompt = "--prompt\n\"quoted\" λ=✓";
        for adapter in [
            "agy",
            "claude",
            "codex",
            "sh:cat",
            "cmd:/bin/cat",
            "agy-extra",
        ] {
            // A per-command transport probe avoids changing global PATH or environment.
            let mut child = Command::new("sh")
                .args(["-c", "cat"])
                .stdin(headless_stdin(adapter))
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            assert_eq!(child.stdin.is_none(), adapter == "agy", "{adapter}");
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(prompt.as_bytes()).unwrap();
                stdin.flush().unwrap();
            }
            let output = child.wait_with_output().unwrap();
            assert!(output.status.success(), "{adapter}");
            let expected = if adapter == "agy" { "" } else { prompt };
            assert_eq!(output.stdout, expected.as_bytes(), "{adapter}");
        }
    }

    #[test]
    fn script_adapter_dispatch() {
        let mut runner = ResolvedRoleRunner {
            runner: "sh:cat -- -".into(),
            model: Some("ignored".into()),
            args: vec!["--configured".into(), "two words".into()],
        };
        assert_command(&runner, "prompt", "sh", &["-lc", "cat -- -"]);
        runner.runner = "cmd:/some/program".into();
        assert_command(
            &runner,
            "prompt",
            "/some/program",
            &["--configured", "two words"],
        );
    }

    #[test]
    fn run_headless_turn_rejects_overflowing_timeout_before_spawn() {
        let tmp = tempfile::TempDir::new().unwrap();
        let marker = tmp.path().join("spawned.marker");
        let req = TurnRequest {
            turn_id: "trn_overflow".into(),
            actor: "lead:test".into(),
            role: "lead".into(),
            build_slug: Some("test".into()),
            workdir: tmp.path().to_path_buf(),
            repo_root: tmp.path().to_path_buf(),
            prompt: "hello".into(),
            runner: ResolvedRoleRunner {
                runner: format!("sh:touch {}", marker.display()),
                model: None,
                args: Vec::new(),
            },
            timeout_seconds: u64::MAX,
        };

        let err = run_headless_turn(&req).unwrap_err();
        assert!(
            err.to_string().contains("timeout_seconds out of range"),
            "unexpected error: {err:#}"
        );
        assert!(
            !marker.exists(),
            "runner child must not be spawned when timeout overflows monotonic clock"
        );
    }
}
