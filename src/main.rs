use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{Result, bail};
use clap::Parser;
use serde::Serialize;

use autobuild::board::Attachment;
use autobuild::cli::{BuildCmd, Cli, Commands, MergeCmd, MsgCmd, TicketCmd, TimerCmd};
use autobuild::runner::launch_interactive_director;
use autobuild::service::{Service, parse_duration_seconds};
use autobuild::supervisor::Supervisor;
use autobuild::web::{WebServerConfig, spawn_web_server};

fn print_json<T: Serialize>(value: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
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

fn main() -> Result<()> {
    let cli = Cli::parse();
    let cwd = std::env::current_dir()?;
    let svc = Service::from_env(&cwd)?;

    match cli.command {
        Commands::Init { overwrite_skills } => {
            let res = svc.init(overwrite_skills)?;
            if cli.json {
                print_json(&res)?;
            } else {
                println!("Initialized Autobuild 2.0 in {}", res.repo_root);
                println!("  board: {}", res.db_path);
                if res.config_created {
                    println!("  created: autobuild.toml");
                }
                if !res.skills_installed.is_empty() {
                    println!("  skills: {}", res.skills_installed.join(", "));
                }
            }
        }

        Commands::Up {
            no_ui,
            ui_host,
            ui_port,
        } => {
            let _ = svc.open_board()?;
            let ui_enabled = !no_ui && svc.config.ui.enabled;
            let web_server = if ui_enabled {
                let host = ui_host.unwrap_or_else(|| svc.config.ui.host.clone());
                let port = ui_port.unwrap_or(svc.config.ui.port);
                let server = spawn_web_server(WebServerConfig {
                    repo_root: svc.repo_root.clone(),
                    host,
                    port,
                    ui_dir: None,
                })?;
                eprintln!("[ab up] web UI listening on {}", server.url);
                if !server.addr.ip().is_loopback() {
                    eprintln!(
                        "[ab up] warning: web UI is bound to non-loopback address {} without authentication",
                        server.addr
                    );
                }
                Some(server)
            } else {
                None
            };

            let shutdown = Arc::new(AtomicBool::new(false));
            let s_clone = Arc::clone(&shutdown);
            let web_shutdown = web_server.as_ref().map(|s| s.shutdown_trigger());
            ctrlc::set_handler(move || {
                eprintln!("\n[ab up] shutting down...");
                s_clone.store(true, Ordering::SeqCst);
                if let Some(tx) = &web_shutdown {
                    let _ = tx.send(true);
                }
            })?;
            eprintln!(
                "[ab up] supervising {} (base_branch={}, director_mode={:?}, max_concurrent_turns={})",
                svc.repo_root.display(),
                svc.config.base_branch,
                svc.config.director.mode,
                svc.config.runtime.max_concurrent_turns
            );
            let mut sup = Supervisor::new(svc.repo_root.clone(), svc.config.clone());
            let sup_res = sup.run_until_shutdown(shutdown);
            let web_res = match web_server {
                Some(server) => server.shutdown_and_join(),
                None => Ok(()),
            };
            sup_res?;
            web_res?;
        }

        Commands::Ui { host, port, ui_dir } => {
            let _ = svc.open_board()?;
            let host = host.unwrap_or_else(|| svc.config.ui.host.clone());
            let port = port.unwrap_or(svc.config.ui.port);
            let server = spawn_web_server(WebServerConfig {
                repo_root: svc.repo_root.clone(),
                host,
                port,
                ui_dir,
            })?;
            eprintln!("[ab ui] web UI listening on {}", server.url);
            if !server.addr.ip().is_loopback() {
                eprintln!(
                    "[ab ui] warning: web UI is bound to non-loopback address {} without authentication",
                    server.addr
                );
            }

            let pair = Arc::new((Mutex::new(false), Condvar::new()));
            let pair_clone = Arc::clone(&pair);
            let web_shutdown = server.shutdown_trigger();
            ctrlc::set_handler(move || {
                eprintln!("\n[ab ui] shutting down...");
                let _ = web_shutdown.send(true);
                let (lock, cvar) = &*pair_clone;
                if let Ok(mut stopped) = lock.lock() {
                    *stopped = true;
                    cvar.notify_all();
                }
            })?;

            let (lock, cvar) = &*pair;
            let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*stopped {
                stopped = cvar.wait(stopped).unwrap_or_else(|e| e.into_inner());
            }
            drop(stopped);
            server.shutdown_and_join()?;
        }

        Commands::Director => {
            let mut board = svc.open_board()?;
            let code = launch_interactive_director(&svc.repo_root, &svc.config, &mut board)?;
            if code != 0 {
                std::process::exit(code);
            }
        }

        Commands::Status { all } => {
            let res = svc.status(all)?;
            if cli.json {
                print_json(&res)?;
            } else {
                println!(
                    "Autobuild 2.0 | repo={} | base={} | director={}",
                    res.repo_root, res.base_branch, res.director_mode
                );
                println!("\nBuilds ({}):", res.builds.len());
                if res.builds.is_empty() {
                    println!("  (none)");
                }
                for b in &res.builds {
                    let blocked = b
                        .blocked_reason
                        .as_deref()
                        .map(|r| format!(" BLOCKED: {r}"))
                        .unwrap_or_default();
                    println!(
                        "  - {} [{} | {} | verify:{} | turns:{}/{}] {}{}",
                        b.slug,
                        b.status,
                        b.stage,
                        b.verify_status,
                        b.turns_used,
                        b.turns_budget,
                        b.summary,
                        blocked
                    );
                }
                println!(
                    "\nRunning turns: {} | Pending wakes: {} | Open tickets: {}",
                    res.running_turns.len(),
                    res.pending_wakes.len(),
                    res.open_tickets.len()
                );
            }
        }

        Commands::Inbox { actor, ack } => {
            let res = svc.inbox(actor.as_deref(), ack)?;
            if cli.json {
                print_json(&res)?;
            } else {
                println!(
                    "Inbox for `{}` (pending wakes: {}):",
                    res.actor,
                    res.pending_wakes.len()
                );
                if res.unread.is_empty() {
                    println!("  (no unread messages)");
                }
                for ch in &res.unread {
                    println!("\n#{}", ch.channel_id);
                    for m in &ch.messages {
                        println!("  [#{}] {}: {}", m.id, m.author, m.body);
                    }
                }
            }
        }

        Commands::Wait { target, timeout } => {
            let res = svc.wait_for(&target, timeout)?;
            if cli.json {
                print_json(&res)?;
            } else if res.timed_out {
                println!("Timed out waiting for `{}` after {timeout}s.", res.actor);
            } else {
                println!(
                    "Event for `{}`: {} wake(s), {} channel(s) with unread messages.",
                    res.actor,
                    res.wakes.len(),
                    res.unread.len()
                );
                for ch in &res.unread {
                    println!("\n#{}", ch.channel_id);
                    for m in &ch.messages {
                        println!("  [#{}] {}: {}", m.id, m.author, m.body);
                    }
                }
            }
        }

        Commands::Ticket { cmd } => match cmd {
            TicketCmd::Create {
                title,
                body,
                status,
                target,
            } => {
                let t = svc.ticket_create(&title, &body, &status, target.as_deref())?;
                if cli.json {
                    print_json(&t)?;
                } else {
                    println!(
                        "Created ticket {} [{} -> {}]: {}",
                        t.id, t.status, t.target_branch, t.title
                    );
                }
            }
            TicketCmd::List { status } => {
                let list = svc.ticket_list(status.as_deref())?;
                if cli.json {
                    print_json(&list)?;
                } else if list.is_empty() {
                    println!("(no tickets)");
                } else {
                    for t in &list {
                        println!("{} [{} -> {}] {}", t.id, t.status, t.target_branch, t.title);
                    }
                }
            }
            TicketCmd::Show { id } => {
                let t = svc.ticket_show(&id)?;
                if cli.json {
                    print_json(&t)?;
                } else {
                    println!(
                        "{} — {} [{} -> {}]\n\n{}",
                        t.id, t.title, t.status, t.target_branch, t.body
                    );
                }
            }
            TicketCmd::Update {
                id,
                title,
                body,
                status,
                target,
            } => {
                let t = svc.ticket_update(
                    &id,
                    title.as_deref(),
                    body.as_deref(),
                    status.as_deref(),
                    target.as_deref(),
                )?;
                if cli.json {
                    print_json(&t)?;
                } else {
                    println!(
                        "Updated ticket {} [{} -> {}]: {}",
                        t.id, t.status, t.target_branch, t.title
                    );
                }
            }
        },

        Commands::Build { cmd } => match cmd {
            BuildCmd::Start {
                ticket_id,
                slug,
                target,
            } => {
                let b = svc.build_start(&ticket_id, slug.as_deref(), target.as_deref())?;
                if cli.json {
                    print_json(&b)?;
                } else {
                    println!(
                        "Started build `{}` (branch `{}`, target `{}`, channel `#build-{}`)",
                        b.slug, b.branch, b.target_branch, b.slug
                    );
                    println!("  worktree: {}", b.worktree_path);
                }
            }
            BuildCmd::List { all } => {
                let list = svc.build_list(all)?;
                if cli.json {
                    print_json(&list)?;
                } else if list.is_empty() {
                    println!("(no builds)");
                } else {
                    for b in &list {
                        println!(
                            "{} [{} | {} | verify:{} | turns:{}/{}] {}",
                            b.slug,
                            b.status,
                            b.stage,
                            b.verify_status,
                            b.turns_used,
                            b.turns_budget,
                            b.summary
                        );
                    }
                }
            }
            BuildCmd::Show { slug } => {
                let detail = svc.build_show(slug.as_deref())?;
                if cli.json {
                    print_json(&detail)?;
                } else {
                    let b = &detail.build;
                    println!("Build `{}` ({})", b.slug, b.id);
                    println!(
                        "  ticket: {:?} | target: {} | branch: {}",
                        b.ticket_id, b.target_branch, b.branch
                    );
                    println!(
                        "  status: {} | stage: {} | turns: {}/{}",
                        b.status, b.stage, b.turns_used, b.turns_budget
                    );
                    println!(
                        "  verify: {} (sha={:?}, receipt={:?})",
                        b.verify_status, b.verify_sha, b.verify_receipt_id
                    );
                    println!("  worktree: {}", b.worktree_path);
                    println!("  summary: {}", b.summary);
                    if let Some(reason) = &b.blocked_reason {
                        println!("  blocked: {reason}");
                    }
                    if !detail.specialist_jobs.is_empty() {
                        println!("  specialists:");
                        for j in &detail.specialist_jobs {
                            println!(
                                "    - {} {} [{}] exit={:?}",
                                j.id, j.role, j.status, j.exit_code
                            );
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
            } => {
                let blocked_arg = if unblock {
                    Some(None)
                } else {
                    blocked.as_deref().map(Some)
                };
                let b = svc.build_update(
                    build.as_deref(),
                    status.as_deref(),
                    stage.as_deref(),
                    summary.as_deref(),
                    blocked_arg,
                )?;
                if cli.json {
                    print_json(&b)?;
                } else {
                    println!(
                        "Updated `{}` -> [{} | {}] {}",
                        b.slug, b.status, b.stage, b.summary
                    );
                }
            }
            BuildCmd::Budget { slug, add } => {
                let b = svc.build_budget(&slug, add)?;
                if cli.json {
                    print_json(&b)?;
                } else {
                    println!(
                        "Budget for `{}` is now {}/{} (status={})",
                        b.slug, b.turns_used, b.turns_budget, b.status
                    );
                }
            }
            BuildCmd::Abort { slug, reason } => {
                let res = svc.build_abort(&slug, reason.as_deref())?;
                if cli.json {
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
            } => {
                let atts = parse_attachments(&attachments)?;
                let m = svc.msg_post(&channel, &body, thread, &atts)?;
                if cli.json {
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
                if cli.json {
                    print_json(&msgs)?;
                } else if msgs.is_empty() {
                    println!("(no messages)");
                } else {
                    for m in &msgs {
                        let t = m
                            .thread_id
                            .map(|id| format!(" (thread #{id})"))
                            .unwrap_or_default();
                        println!(
                            "[#{}]{} {} ({}):\n{}\n",
                            m.id, t, m.author, m.created_at, m.body
                        );
                    }
                }
            }
            MsgCmd::PinSummary { channel, summary } => {
                svc.msg_pin_summary(&channel, &summary)?;
                if cli.json {
                    print_json(&serde_json::json!({"ok": true, "channel": channel}))?;
                } else {
                    println!("Updated pinned summary for #{channel}.");
                }
            }
        },

        Commands::Spawn {
            role,
            prompt,
            thread,
            build,
            force,
        } => {
            let job = svc.spawn_specialist(&role, &prompt, thread, build.as_deref(), force)?;
            if cli.json {
                print_json(&job)?;
            } else {
                println!(
                    "Queued specialist `{}` ({}) for build {}",
                    job.role, job.id, job.build_id
                );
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
                if cli.json {
                    print_json(&t)?;
                } else {
                    println!(
                        "Scheduled timer {} for {} at {} ({})",
                        t.id, t.target, t.fire_at, t.note
                    );
                }
            }
            TimerCmd::Cancel { id } => {
                let cancelled = svc.timer_cancel(&id)?;
                if cli.json {
                    print_json(&serde_json::json!({"id": id, "cancelled": cancelled}))?;
                } else if cancelled {
                    println!("Cancelled timer {id}.");
                } else {
                    println!("Timer {id} was not pending.");
                }
            }
        },

        Commands::Verify { build } => {
            let receipt = svc.verify_build(build.as_deref())?;
            if cli.json {
                print_json(&receipt)?;
            } else {
                let status = if !receipt.clean {
                    "DIRTY"
                } else if receipt.passed {
                    "PASSED"
                } else {
                    "FAILED"
                };
                println!(
                    "Verify {} | receipt={} | commit={} | clean={} | log=.autobuild/artifacts/{}",
                    status,
                    receipt.id,
                    &receipt.commit_sha[..receipt.commit_sha.len().min(10)],
                    receipt.clean,
                    receipt.log_path
                );
            }
            if !receipt.passed || !receipt.clean {
                std::process::exit(1);
            }
        }

        Commands::Merge { cmd } => match cmd {
            MergeCmd::Approve { slug, waive_verify } => {
                let res = svc.merge_approve(&slug, waive_verify.as_deref())?;
                if cli.json {
                    print_json(&res)?;
                } else {
                    println!(
                        "Merged `{}` into `{}` at {}",
                        res.build.slug, res.target_branch, res.merged_sha
                    );
                }
            }
        },

        Commands::Tail { channel, last } => {
            let board = svc.open_board()?;
            let initial = board.read_messages(channel.as_deref(), None, None, 1000)?;
            let start = initial.len().saturating_sub(last);
            let mut last_id = 0i64;
            for m in &initial[start..] {
                println!("[#{}] #{} {}: {}", m.id, m.channel_id, m.author, m.body);
                last_id = last_id.max(m.id);
            }
            if let Some(m) = initial.last() {
                last_id = last_id.max(m.id);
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
                    println!("[#{}] #{} {}: {}", m.id, m.channel_id, m.author, m.body);
                    last_id = last_id.max(m.id);
                }
                thread::sleep(Duration::from_millis(300));
            }
        }
    }

    Ok(())
}
