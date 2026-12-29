//! T-41 CP3 runner tests: launch modes and resume argv, D3 argument detection, process-group
//! teardown, cancellation footers, spawn/session hooks and the resume env contract.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::Path;
use std::sync::mpsc;

use super::*;
use crate::board::lifecycle::{OutcomeCause, TurnOutcome};
use crate::stream::{
    parse_authoritative_footer, parse_transcript_header_session,
    read_transcript_events_from_offset, read_transcript_session_id,
};

fn runner(name: &str, model: Option<&str>, args: &[&str]) -> ResolvedRoleRunner {
    ResolvedRoleRunner {
        runner: name.to_string(),
        model: model.map(str::to_string),
        args: args.iter().map(|a| a.to_string()).collect(),
    }
}

fn argv(cmd: &Command) -> Vec<String> {
    cmd.get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect()
}

fn resume(id: &str) -> LaunchMode {
    LaunchMode::Resume {
        session_id: id.to_string(),
        from_turn_id: "trn_prev".to_string(),
    }
}

fn request(tmp: &Path, turn_id: &str, runner_cmd: &str, timeout_seconds: u64) -> TurnRequest {
    TurnRequest {
        turn_id: turn_id.to_string(),
        actor: "coder:test".to_string(),
        role: "coder".to_string(),
        build_slug: None,
        build_branch: None,
        target_branch: None,
        workdir: tmp.to_path_buf(),
        repo_root: tmp.to_path_buf(),
        prompt: String::new(),
        runner: runner(runner_cmd, None, &[]),
        timeout_seconds,
        override_scope: None,
        process_registry: None,
    }
}

fn transcript(tmp: &Path, out: &TurnOutput) -> String {
    fs::read_to_string(artifacts_dir(tmp).join(&out.transcript_rel_path)).unwrap()
}

fn wait_for_file(path: &Path, limit: Duration) -> String {
    let deadline = Instant::now() + limit;
    loop {
        if let Ok(s) = fs::read_to_string(path)
            && s.ends_with('\n')
        {
            return s;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {}",
            path.display()
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// Dead means gone, or a zombie awaiting a reaper that is not us.
#[cfg(unix)]
fn pid_dead(pid: i32) -> bool {
    // SAFETY: signal 0 only probes existence.
    if unsafe { libc::kill(pid, 0) } != 0 {
        return true;
    }
    fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| {
            s.rfind(')')
                .and_then(|i| s[i + 1..].split_whitespace().next().map(str::to_string))
        })
        .is_some_and(|state| state == "Z" || state == "X")
}

#[cfg(unix)]
fn assert_dead_within(pid: i32, limit: Duration) {
    let deadline = Instant::now() + limit;
    while !pid_dead(pid) {
        assert!(Instant::now() < deadline, "pid {pid} still alive");
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn resume_and_preassigned_argv_matrix() {
    // claude: fresh with preassigned session id; resume replaces it with --resume.
    let claude = runner("claude", Some("opus"), &["--verbose"]);
    let fresh = LaunchMode::Fresh {
        preassigned_session_id: Some("11111111-2222-4333-8444-555555555555".into()),
    };
    assert_eq!(
        argv(&build_headless_command_for(&claude, "p", &fresh).unwrap()),
        [
            "-p",
            "--dangerously-skip-permissions",
            "--output-format",
            "stream-json",
            "--session-id",
            "11111111-2222-4333-8444-555555555555",
            "--model",
            "opus",
            "--verbose"
        ]
    );
    assert_eq!(
        argv(&build_headless_command_for(&claude, "p", &resume("sess-1")).unwrap()),
        [
            "-p",
            "--dangerously-skip-permissions",
            "--output-format",
            "stream-json",
            "--resume",
            "sess-1",
            "--model",
            "opus",
            "--verbose"
        ]
    );

    // codex: `exec resume [opts] <args> <id> -`.
    let codex = runner("codex", Some("gpt"), &["--skip-git-repo-check"]);
    assert_eq!(
        argv(&build_headless_command_for(&codex, "p", &resume("thr-9")).unwrap()),
        [
            "exec",
            "resume",
            "--dangerously-bypass-approvals-and-sandbox",
            "--json",
            "-m",
            "gpt",
            "--skip-git-repo-check",
            "thr-9",
            "-"
        ]
    );
    // A preassigned id is a claude-only concept; codex fresh argv is unchanged.
    assert_eq!(
        argv(&build_headless_command_for(&codex, "p", &fresh).unwrap()),
        [
            "exec",
            "--dangerously-bypass-approvals-and-sandbox",
            "--json",
            "-m",
            "gpt",
            "--skip-git-repo-check",
            "-"
        ]
    );

    // agy: `<args> --conversation=<id> -p=<prompt>`.
    let agy = runner("agy", None, &["--flag"]);
    assert_eq!(
        argv(&build_headless_command_for(&agy, "do it", &resume("conv-3")).unwrap()),
        [
            "--dangerously-skip-permissions",
            "--output-format",
            "stream-json",
            "--flag",
            "--conversation=conv-3",
            "-p=do it"
        ]
    );

    // Custom resumable runners behave exactly like sh:/cmd:.
    let sh = build_headless_command_for(&runner("sh+resume:echo hi", None, &[]), "", &resume("s"))
        .unwrap();
    assert_eq!(sh.get_program(), "sh");
    assert_eq!(argv(&sh), ["-lc", "echo hi", "sh"]);
    let sh = build_headless_command_for(
        &runner("sh+resume:echo hi", None, &["a", "b c"]),
        "",
        &resume("s"),
    )
    .unwrap();
    assert_eq!(argv(&sh), ["-lc", "echo hi", "sh", "a", "b c"]);
    let cmd = build_headless_command_for(
        &runner("cmd+resume:/bin/echo", None, &["a"]),
        "",
        &resume("s"),
    )
    .unwrap();
    assert_eq!(cmd.get_program(), "/bin/echo");
    assert_eq!(argv(&cmd), ["a"]);

    // Plain sh:/cmd: never resume, and neither does an adapter whose args select a session.
    assert!(build_headless_command_for(&runner("sh:echo", None, &[]), "", &resume("s")).is_err());
    assert!(
        build_headless_command_for(&runner("cmd:/bin/echo", None, &[]), "", &resume("s")).is_err()
    );
    assert!(
        build_headless_command_for(&runner("claude", None, &["-c"]), "", &resume("s")).is_err()
    );
}

#[test]
fn d3_session_arg_detection_per_runner() {
    let positives: &[(&str, &[&str])] = &[
        ("claude", &["--session-id=X"]),
        ("claude", &["--session-id", "X"]),
        ("claude", &["-r", "X"]),
        ("claude", &["-rX"]),
        ("claude", &["-c"]),
        ("claude", &["-pc"]),
        ("claude", &["--resume=X"]),
        ("claude", &["--resume"]),
        ("claude", &["--continue"]),
        ("claude", &["--fork-session"]),
        ("claude", &["--no-session-persistence"]),
        ("codex", &["--ephemeral"]),
        ("codex", &["resume"]),
        ("codex", &["--last"]),
        ("agy", &["--conversation=X"]),
        ("agy", &["--conversation", "X"]),
        ("agy", &["-r", "X"]),
        ("agy", &["--resume"]),
    ];
    for (name, args) in positives {
        let r = runner(name, None, args);
        assert!(
            args_select_session(name, &r.args),
            "{name} {args:?} should select a session"
        );
        assert!(!adapter_supports_resume(&r), "{name} {args:?}");
    }

    let negatives: &[(&str, &[&str])] = &[
        ("claude", &["--model=resume-x"]),
        ("claude", &["-p", "please resume the work"]),
        ("claude", &["--verbose", "--output-format", "stream-json"]),
        ("codex", &["--model=resume-x"]),
        ("codex", &["-p", "my-resume-profile"]),
        ("codex", &["--skip-git-repo-check"]),
        ("agy", &["--model=resume-x"]),
        ("agy", &["--verbose"]),
    ];
    for (name, args) in negatives {
        let r = runner(name, None, args);
        assert!(
            !args_select_session(name, &r.args),
            "{name} {args:?} must not match"
        );
        assert!(adapter_supports_resume(&r), "{name} {args:?}");
    }

    // Shell runners: only the `+resume` variants support resume.
    assert!(adapter_supports_resume(&runner(
        "sh+resume:true",
        None,
        &[]
    )));
    assert!(adapter_supports_resume(&runner(
        "cmd+resume:/bin/true",
        None,
        &[]
    )));
    assert!(!adapter_supports_resume(&runner("sh:true", None, &[])));
    assert!(!adapter_supports_resume(&runner(
        "cmd:/bin/true",
        None,
        &[]
    )));
    assert!(!adapter_supports_resume(&runner("other", None, &[])));
}

#[test]
fn fresh_launch_mode_preassigns_only_resumable_claude() {
    match fresh_launch_mode(&runner("claude", None, &[])) {
        LaunchMode::Fresh {
            preassigned_session_id: Some(id),
        } => assert!(uuid::Uuid::parse_str(&id).is_ok(), "{id}"),
        other => panic!("expected preassigned uuid, got {other:?}"),
    }
    for r in [
        runner("claude", None, &["--continue"]),
        runner("codex", None, &[]),
        runner("agy", None, &[]),
        runner("sh+resume:true", None, &[]),
    ] {
        assert_eq!(fresh_launch_mode(&r), LaunchMode::fresh(), "{}", r.runner);
    }
}

#[test]
fn resume_env_is_set_on_resume_and_removed_on_fresh_turns() {
    let tmp = tempfile::TempDir::new().unwrap();
    let req = request(tmp.path(), "trn_env", "sh:true", 5);

    let mut fresh = Command::new("true");
    fresh
        .env("AB_RESUME_SESSION_ID", "stale")
        .env("AB_RESUME_FROM_TURN_ID", "stale");
    apply_turn_env_for(&mut fresh, &req, &LaunchMode::fresh()).unwrap();
    let envs: BTreeMap<&OsStr, Option<&OsStr>> = fresh.get_envs().collect();
    assert_eq!(envs.get(OsStr::new("AB_RESUME_SESSION_ID")), Some(&None));
    assert_eq!(envs.get(OsStr::new("AB_RESUME_FROM_TURN_ID")), Some(&None));

    let mut resumed = Command::new("true");
    apply_turn_env_for(&mut resumed, &req, &resume("sess-42")).unwrap();
    let envs: BTreeMap<&OsStr, Option<&OsStr>> = resumed.get_envs().collect();
    assert_eq!(
        envs.get(OsStr::new("AB_RESUME_SESSION_ID")),
        Some(&Some(OsStr::new("sess-42")))
    );
    assert_eq!(
        envs.get(OsStr::new("AB_RESUME_FROM_TURN_ID")),
        Some(&Some(OsStr::new("trn_prev")))
    );

    let mut director = Command::new("true");
    apply_interactive_director_env(&mut director, tmp.path(), tmp.path()).unwrap();
    let envs: BTreeMap<&OsStr, Option<&OsStr>> = director.get_envs().collect();
    assert_eq!(envs.get(OsStr::new("AB_RESUME_SESSION_ID")), Some(&None));

    // End to end: a resumed fake runner sees the resume context.
    let req = request(
        tmp.path(),
        "trn_env_run",
        "sh+resume:echo \"resume=${AB_RESUME_SESSION_ID:-none}/${AB_RESUME_FROM_TURN_ID:-none}\"",
        10,
    );
    let ctl = TurnControl {
        mode: resume("sess-42"),
        ..TurnControl::default()
    };
    let out = run_headless_turn_with(&req, &ctl).unwrap();
    assert_eq!(out.tail_excerpt, "resume=sess-42/trn_prev");
}

#[test]
fn custom_runner_env_sets_model_and_runner_and_clears_elsewhere() {
    let tmp = tempfile::TempDir::new().unwrap();
    let envs_for = |spec: &str, model: Option<&str>| {
        let mut req = request(tmp.path(), "trn_model_env", spec, 5);
        req.runner = runner(spec, model, &[]);
        let mut cmd = Command::new("true");
        cmd.env("AB_MODEL", "stale-model")
            .env("AB_RUNNER", "stale-runner");
        apply_turn_env_for(&mut cmd, &req, &LaunchMode::fresh()).unwrap();
        cmd.get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect::<BTreeMap<String, Option<String>>>()
    };

    let custom = envs_for("cmd+resume:/opt/pi-runner", Some("p/model-1"));
    assert_eq!(custom["AB_MODEL"].as_deref(), Some("p/model-1"));
    assert_eq!(
        custom["AB_RUNNER"].as_deref(),
        Some("cmd+resume:/opt/pi-runner")
    );

    let no_model = envs_for("sh:exec my-agent", None);
    assert_eq!(no_model["AB_MODEL"], None);
    assert_eq!(no_model["AB_RUNNER"].as_deref(), Some("sh:exec my-agent"));

    for builtin in ["claude", "codex", "agy"] {
        let envs = envs_for(builtin, Some("m"));
        assert_eq!(envs["AB_MODEL"], None, "{builtin}");
        assert_eq!(envs["AB_RUNNER"], None, "{builtin}");
    }

    let mut director = Command::new("true");
    director.env("AB_MODEL", "stale").env("AB_RUNNER", "stale");
    apply_interactive_director_env(&mut director, tmp.path(), tmp.path()).unwrap();
    let envs: BTreeMap<&OsStr, Option<&OsStr>> = director.get_envs().collect();
    assert_eq!(envs.get(OsStr::new("AB_MODEL")), Some(&None));
    assert_eq!(envs.get(OsStr::new("AB_RUNNER")), Some(&None));
}

#[test]
fn run_headless_turn_custom_runner_receives_model_runner_and_args() {
    let tmp = tempfile::TempDir::new().unwrap();
    let spec = concat!(
        r#"sh:printf '%s\n' "${AB_MODEL-<unset>}|$AB_RUNNER|$1|$2"; "#,
        r#"printf '%s\n' '{"ab_event":"init","session_id":"cust-1"}'; "#,
        r#"printf '%s\n' '{"ab_event":"usage","input_tokens":7,"output_tokens":3,"cached_tokens":1}'"#,
    );
    let mut req = request(tmp.path(), "trn_custom_run", spec, 10);
    req.runner = runner(spec, Some("p/m"), &["--flag", "two words"]);
    let (tx, rx) = mpsc::channel::<String>();
    let tx = Mutex::new(tx);
    let ctl = TurnControl {
        session_sink: Some(Arc::new(move |id: &str| {
            let _ = tx.lock().unwrap().send(id.to_string());
        })),
        ..TurnControl::default()
    };
    let out = run_headless_turn_with(&req, &ctl).unwrap();
    assert_eq!(out.exit_code, 0);
    assert_eq!(rx.try_iter().collect::<Vec<_>>(), ["cust-1"]);
    assert_eq!(
        out.usage,
        TurnUsage {
            input_tokens: Some(7),
            output_tokens: Some(3),
            cached_tokens: Some(1),
            total_tokens: Some(10),
        }
    );
    let text = transcript(tmp.path(), &out);
    assert!(
        text.contains(&format!("out| p/m|{spec}|--flag|two words\n")),
        "{text}"
    );
    let path = artifacts_dir(tmp.path()).join(&out.transcript_rel_path);
    assert_eq!(
        read_transcript_session_id(&path, spec).unwrap().as_deref(),
        Some("cust-1")
    );
}

#[test]
fn transcript_header_records_launch_session_and_stays_tailable() {
    let tmp = tempfile::TempDir::new().unwrap();
    let req = request(
        tmp.path(),
        "trn_header",
        "sh+resume:echo line-one; echo 'ab-session-id: sess-new'",
        10,
    );
    let ctl = TurnControl {
        mode: resume("sess-old"),
        ..TurnControl::default()
    };
    let out = run_headless_turn_with(&req, &ctl).unwrap();
    let text = transcript(tmp.path(), &out);
    assert_eq!(
        parse_transcript_header_session(&text),
        (Some("sess-old".into()), Some("trn_prev".into()))
    );

    // Header keys never leak as events; the stream (incl. the session Init) tails normally.
    let path = artifacts_dir(tmp.path()).join(&out.transcript_rel_path);
    let (events, _) = read_transcript_events_from_offset(&path, &req.runner.runner, 0).unwrap();
    assert_eq!(
        events,
        vec![
            TurnStreamEvent::Raw {
                text: "line-one".into()
            },
            TurnStreamEvent::Init {
                runner: req.runner.runner.clone(),
                session_id: Some("sess-new".into()),
                model: None,
            },
        ]
    );
    // The latest observed Init wins over the header for backfill.
    assert_eq!(
        read_transcript_session_id(&path, &req.runner.runner).unwrap(),
        Some("sess-new".into())
    );

    // Fresh, unassigned turns carry neither key (same shape as pre-T-41 headers).
    let out = run_headless_turn(&request(tmp.path(), "trn_header_fresh", "sh:echo x", 10)).unwrap();
    let text = transcript(tmp.path(), &out);
    assert_eq!(parse_transcript_header_session(&text), (None, None));
    assert!(!text.contains("session_id:"));
}

#[test]
fn successful_turn_footer_is_authoritative_and_classified() {
    let tmp = tempfile::TempDir::new().unwrap();
    let out = run_headless_turn(&request(tmp.path(), "trn_ok", "sh:echo done", 10)).unwrap();
    assert_eq!(out.classified.outcome, TurnOutcome::Succeeded);
    let text = transcript(tmp.path(), &out);
    let footer = parse_authoritative_footer(&text).expect("complete footer");
    assert_eq!(footer.exit_code, 0);
    assert!(text.ends_with(&footer.render()));

    let out = run_headless_turn(&request(tmp.path(), "trn_fail", "sh:exit 3", 10)).unwrap();
    assert_eq!(out.classified.outcome, TurnOutcome::Failed);
    assert_eq!(out.classified.exit_code, Some(3));
}

#[cfg(unix)]
#[test]
fn leader_exit_kills_grandchild_holding_the_pipe() {
    let tmp = tempfile::TempDir::new().unwrap();
    let gc = tmp.path().join("gc.pid");
    let started = Instant::now();
    let out = run_headless_turn(&request(
        tmp.path(),
        "trn_gc_exit",
        &format!(
            "sh:sleep 1000 & echo $! > '{}'; echo leader-done; exit 0",
            gc.display()
        ),
        30,
    ))
    .unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "grandchild kept the turn open: {:?}",
        started.elapsed()
    );
    assert_eq!(out.exit_code, 0);
    assert_eq!(out.classified.outcome, TurnOutcome::Succeeded);
    let pid: i32 = wait_for_file(&gc, Duration::from_secs(2))
        .trim()
        .parse()
        .unwrap();
    assert_dead_within(pid, Duration::from_secs(3));
}

#[cfg(unix)]
#[test]
fn wall_clock_timeout_terms_the_whole_group() {
    let tmp = tempfile::TempDir::new().unwrap();
    let gc = tmp.path().join("gc.pid");
    let out = run_headless_turn(&request(
        tmp.path(),
        "trn_gc_timeout",
        &format!("sh:sleep 1000 & echo $! > '{}'; wait", gc.display()),
        1,
    ))
    .unwrap();
    assert!(out.timed_out);
    assert_eq!(out.exit_code, 124);
    assert_eq!(out.classified.outcome, TurnOutcome::TimedOut);
    assert_eq!(out.classified.cause, Some(OutcomeCause::Timeout));
    let text = transcript(tmp.path(), &out);
    assert!(
        !text.contains("cancel:"),
        "wall-clock expiry is not a cancel"
    );
    let pid: i32 = wait_for_file(&gc, Duration::from_secs(2))
        .trim()
        .parse()
        .unwrap();
    assert_dead_within(pid, Duration::from_secs(3));
}

/// Runs `script` on a worker thread, waits for its `ready` file, then applies `cancel`.
#[cfg(unix)]
fn run_and_cancel(
    tmp: &Path,
    turn_id: &str,
    script: &str,
    reason: CancelReason,
    drain: Option<Duration>,
) -> (TurnOutput, Duration) {
    let req = request(tmp, turn_id, &format!("sh:{script}"), 120);
    let ctl = TurnControl::default();
    let worker_ctl = ctl.clone();
    let handle = thread::spawn(move || run_headless_turn_with(&req, &worker_ctl));
    wait_for_file(&tmp.join("ready"), Duration::from_secs(5));
    let cancelled_at = Instant::now();
    assert!(ctl.cancel.cancel(reason, drain.map(|d| cancelled_at + d)));
    let out = handle.join().unwrap().unwrap();
    (out, cancelled_at.elapsed())
}

#[cfg(unix)]
#[test]
fn shutdown_cancel_terms_group_and_writes_interrupted_footer() {
    let tmp = tempfile::TempDir::new().unwrap();
    let script = format!(
        "trap 'echo trapped > \"{dir}/term.txt\"; exit 0' TERM; sleep 1000 & echo $! > \"{dir}/gc.pid\"; echo ready > \"{dir}/ready\"; wait",
        dir = tmp.path().display()
    );
    let (out, elapsed) = run_and_cancel(
        tmp.path(),
        "trn_shutdown",
        &script,
        CancelReason::Shutdown,
        Some(Duration::from_secs(15)),
    );
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
    assert!(!out.timed_out);
    assert_eq!(out.classified.outcome, TurnOutcome::Interrupted);
    assert_eq!(out.classified.cause, Some(OutcomeCause::Shutdown));
    let text = transcript(tmp.path(), &out);
    let footer = parse_authoritative_footer(&text).unwrap();
    assert_eq!(footer.interrupted.as_deref(), Some("shutdown"));
    assert!(text.ends_with(&footer.render()));
    // The leader's TERM trap ran (graceful), and the grandchild got TERM too.
    assert_eq!(
        wait_for_file(&tmp.path().join("term.txt"), Duration::from_secs(2)),
        "trapped\n"
    );
    let pid: i32 = fs::read_to_string(tmp.path().join("gc.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_dead_within(pid, Duration::from_secs(3));
}

#[cfg(unix)]
#[test]
fn term_ignoring_group_is_killed_after_grace() {
    let tmp = tempfile::TempDir::new().unwrap();
    let script = format!(
        "trap '' TERM; sleep 1000 & echo $! > \"{dir}/gc.pid\"; echo ready > \"{dir}/ready\"; wait",
        dir = tmp.path().display()
    );
    // Drain deadline 6s → TERM grace min(5s, 6s − 5s) = 1s.
    let (out, elapsed) = run_and_cancel(
        tmp.path(),
        "trn_liveness",
        &script,
        CancelReason::Liveness,
        Some(Duration::from_secs(6)),
    );
    assert!(
        elapsed >= Duration::from_millis(900) && elapsed < Duration::from_secs(5),
        "{elapsed:?}"
    );
    assert!(out.timed_out);
    assert_eq!(out.classified.outcome, TurnOutcome::TimedOut);
    assert_eq!(out.classified.cause, Some(OutcomeCause::Liveness));
    let footer = parse_authoritative_footer(&transcript(tmp.path(), &out)).unwrap();
    assert_eq!(footer.cancel.as_deref(), Some("liveness"));
    let pid: i32 = fs::read_to_string(tmp.path().join("gc.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_dead_within(pid, Duration::from_secs(3));
}

#[cfg(unix)]
#[test]
fn lease_lost_and_timeout_cancels_map_to_footer_lines() {
    let tmp = tempfile::TempDir::new().unwrap();
    let script = format!(
        "echo ready > \"{}/ready\"; exec sleep 1000",
        tmp.path().display()
    );
    let (out, _) = run_and_cancel(
        tmp.path(),
        "trn_lease_lost",
        &script,
        CancelReason::LeaseLost,
        None,
    );
    assert_eq!(out.classified.outcome, TurnOutcome::Interrupted);
    assert_eq!(out.classified.cause, Some(OutcomeCause::LeaseLost));
    assert!(transcript(tmp.path(), &out).contains("\ninterrupted: lease-lost\n"));

    fs::remove_file(tmp.path().join("ready")).unwrap();
    let (out, _) = run_and_cancel(
        tmp.path(),
        "trn_cancel_timeout",
        &script,
        CancelReason::Timeout,
        None,
    );
    assert!(out.timed_out);
    assert_eq!(out.classified.cause, Some(OutcomeCause::Timeout));
    assert!(transcript(tmp.path(), &out).contains("\ncancel: timeout\n"));
}

#[test]
fn turn_cancel_first_reason_wins_and_deadline_tightens() {
    let cancel = TurnCancel::new();
    assert_eq!(cancel.requested(), None);
    assert_eq!(cancel.wait_timeout(Duration::from_millis(1)), None);
    let now = Instant::now();
    assert!(cancel.cancel(CancelReason::Timeout, None));
    assert!(!cancel.cancel(CancelReason::Shutdown, Some(now + Duration::from_secs(15))));
    assert!(!cancel.cancel(CancelReason::Shutdown, Some(now + Duration::from_secs(20))));
    let req = cancel.requested().unwrap();
    assert_eq!(req.reason, CancelReason::Timeout);
    assert_eq!(req.deadline, Some(now + Duration::from_secs(15)));

    // Grace: min(5s, remaining − 5s), 5s without a deadline, never negative.
    let grace = |d: Option<Duration>| {
        CancelRequest {
            reason: CancelReason::Shutdown,
            deadline: d.map(|d| now + d),
        }
        .term_grace(now)
    };
    assert_eq!(grace(None), Duration::from_secs(5));
    assert_eq!(grace(Some(Duration::from_secs(15))), Duration::from_secs(5));
    assert_eq!(grace(Some(Duration::from_secs(7))), Duration::from_secs(2));
    assert_eq!(grace(Some(Duration::from_secs(3))), Duration::ZERO);

    // A waiter wakes promptly when another thread cancels.
    let cancel = TurnCancel::new();
    let other = cancel.clone();
    let started = Instant::now();
    let waker = thread::spawn(move || {
        thread::sleep(Duration::from_millis(50));
        other.cancel(CancelReason::Shutdown, None);
    });
    while cancel.wait_timeout(Duration::from_secs(5)).is_none() {}
    assert!(started.elapsed() < Duration::from_secs(2));
    waker.join().unwrap();
}

#[test]
fn session_sink_fires_mid_turn_for_new_ids_only() {
    let tmp = tempfile::TempDir::new().unwrap();
    let gate = tmp.path().join("gate");
    let req = request(
        tmp.path(),
        "trn_sink",
        &format!(
            "sh:echo 'ab-session-id: sess-pre'; echo 'ab-session-id: sess-A'; while [ ! -f '{}' ]; do sleep 0.05; done; echo 'ab-session-id: sess-A'; echo 'ab-session-id: sess-B'",
            gate.display()
        ),
        30,
    );
    let (tx, rx) = mpsc::channel::<String>();
    let tx = Mutex::new(tx);
    let ctl = TurnControl {
        mode: LaunchMode::Fresh {
            preassigned_session_id: Some("sess-pre".into()),
        },
        session_sink: Some(Arc::new(move |id: &str| {
            let _ = tx.lock().unwrap().send(id.to_string());
        })),
        ..TurnControl::default()
    };
    let worker = thread::spawn(move || run_headless_turn_with(&req, &ctl));
    // Observed while the turn is still blocked on the gate (and the preassigned id is skipped).
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), "sess-A");
    assert!(!worker.is_finished());
    fs::write(&gate, "go").unwrap();
    let out = worker.join().unwrap().unwrap();
    assert_eq!(out.exit_code, 0);
    let rest: Vec<String> = rx.try_iter().collect();
    assert_eq!(rest, ["sess-B"]);
}

#[cfg(unix)]
#[test]
fn on_spawn_records_leader_identity() {
    let tmp = tempfile::TempDir::new().unwrap();
    let pid_file = tmp.path().join("leader.pid");
    let seen: Arc<Mutex<Option<ProcessIdentity>>> = Arc::default();
    let sink = Arc::clone(&seen);
    let ctl = TurnControl {
        on_spawn: Some(Arc::new(move |id: &ProcessIdentity| {
            *sink.lock().unwrap() = Some(id.clone());
            Ok(())
        })),
        ..TurnControl::default()
    };
    let req = request(
        tmp.path(),
        "trn_identity",
        &format!("sh:echo $$ > '{}'", pid_file.display()),
        10,
    );
    run_headless_turn_with(&req, &ctl).unwrap();
    let identity = seen.lock().unwrap().clone().expect("on_spawn called");
    let leader: i64 = fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(identity.pgid, leader);
    #[cfg(target_os = "linux")]
    {
        assert!(identity.starttime.is_some_and(|t| t > 0));
        assert_eq!(identity.boot_id, proc_group::current_boot_id());
    }
}

#[cfg(unix)]
#[test]
fn on_spawn_failure_kills_the_group_and_records_spawn_error() {
    let tmp = tempfile::TempDir::new().unwrap();
    let leader: Arc<Mutex<Option<i64>>> = Arc::default();
    let sink = Arc::clone(&leader);
    let ctl = TurnControl {
        on_spawn: Some(Arc::new(move |id: &ProcessIdentity| {
            *sink.lock().unwrap() = Some(id.pgid);
            Err(anyhow!("supervisor lease lost"))
        })),
        ..TurnControl::default()
    };
    let marker = tmp.path().join("ran-too-long");
    let req = request(
        tmp.path(),
        "trn_identity_fail",
        &format!("sh:sleep 2; touch '{}'", marker.display()),
        30,
    );
    let started = Instant::now();
    let err = run_headless_turn_with(&req, &ctl).unwrap_err();
    assert!(
        format!("{err:#}").contains("supervisor lease lost"),
        "{err:#}"
    );
    assert!(started.elapsed() < Duration::from_secs(2));
    let pid = leader.lock().unwrap().unwrap() as i32;
    assert_dead_within(pid, Duration::from_secs(2));
    let text = fs::read_to_string(
        artifacts_dir(tmp.path()).join(turn_transcript_rel_path("trn_identity_fail")),
    )
    .unwrap();
    let footer = parse_authoritative_footer(&text).unwrap();
    assert!(
        footer
            .spawn_error
            .as_deref()
            .is_some_and(|e| e.contains("failed to record process identity")),
        "{footer:?}"
    );
    assert_eq!(footer.classify().outcome, TurnOutcome::Failed);
    thread::sleep(Duration::from_millis(2200));
    assert!(
        !marker.exists(),
        "the turn kept running after on_spawn failed"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn escaped_descendant_only_detaches_readers_and_footer_stays_last() {
    if Command::new("setsid").arg("--version").output().is_err() {
        eprintln!("skipping: no setsid binary");
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let pid_file = tmp.path().join("escaped.pid");
    let req = request(
        tmp.path(),
        "trn_escaped",
        &format!(
            "sh:setsid sleep 30 & echo $! > '{}'; echo leader-out; exit 0",
            pid_file.display()
        ),
        60,
    );
    let started = Instant::now();
    let out = run_headless_turn(&req).unwrap();
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(9), "{elapsed:?}");
    assert_eq!(out.classified.outcome, TurnOutcome::Succeeded);
    let pid: i32 = fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // SAFETY: test-owned escaped process.
    unsafe {
        libc::kill(pid, libc::SIGKILL);
    }
    // The detached reader sees EOF now; it must not append after the footer.
    thread::sleep(Duration::from_millis(300));
    let text = transcript(tmp.path(), &out);
    let footer = parse_authoritative_footer(&text).unwrap();
    assert!(text.ends_with(&footer.render()), "{text}");
}

#[test]
fn managed_board_binding_replaces_inherited_launch_context() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(&root)
            .status()
            .unwrap()
            .success()
    );
    let mut ctx = crate::context::RuntimeContext::legacy(&root).unwrap();
    let _admission = ctx.admit(&[]).unwrap();
    let req = request(&root, "trn_board", "sh:true", 5);
    for interactive in [false, true] {
        let mut command = Command::new("true");
        command
            .env("AB_PROFILE", "stale")
            .env("AB_RESTART_RECORD", "stale");
        if interactive {
            apply_interactive_director_env(&mut command, &root, &root).unwrap();
        } else {
            apply_turn_env_for(&mut command, &req, &LaunchMode::fresh()).unwrap();
        }
        let vars: BTreeMap<_, _> = command.get_envs().collect();
        assert_eq!(
            vars[OsStr::new("AB_BOARD_ID")],
            Some(OsStr::new(&ctx.identity.id))
        );
        assert_eq!(
            vars[OsStr::new("AB_BOARD_STATE")],
            Some(ctx.identity.state.as_os_str())
        );
        assert_eq!(vars[OsStr::new("AB_HOME")], Some(root.as_os_str()));
        assert_eq!(vars[OsStr::new("AB_REPO")], Some(OsStr::new("default")));
        assert_eq!(vars[OsStr::new("AB_PROFILE")], None);
        assert_eq!(vars[OsStr::new("AB_RESTART_RECORD")], None);
    }
}
