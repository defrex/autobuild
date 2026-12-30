//! Product: direct messages between the user and one agent (ADR 025).
#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use autobuild::board::Board;
use autobuild::config::{Config, board_db_path};
use autobuild::runner::CancelReason;
use autobuild::service::Service;
use autobuild::supervisor::Supervisor;
use tempfile::TempDir;

mod support;

const WAIT: Duration = Duration::from_secs(60);

fn run_git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?} failed");
}

fn init_repo(root: &Path, config: &str) {
    run_git(root, &["init", "-q", "-b", "main"]);
    run_git(root, &["config", "user.email", "t@example.com"]);
    run_git(root, &["config", "user.name", "T"]);
    fs::write(root.join("README.md"), "# t\n").unwrap();
    fs::write(root.join(".gitignore"), ".autobuild/\n").unwrap();
    fs::write(root.join("autobuild.toml"), config).unwrap();
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-q", "-m", "init"]);
}

fn svc(root: &Path, actor: &str) -> Service {
    support::service_for_repo(root.to_path_buf(), actor.into(), None).unwrap()
}

fn board(root: &Path) -> Board {
    Board::open_and_init(&board_db_path(root)).unwrap()
}

fn base_config(runner: &str, extra: &str) -> String {
    format!(
        "base_branch = \"main\"\n\n[director]\nmode = \"reactive\"\nhealth_check_interval_seconds = 0\nrunner = \"{runner}\"\n\n[runtime]\nmax_concurrent_turns = 1\nturn_timeout_seconds = 300\npoll_interval_ms = 50\n\n[roles.default]\nrunner = \"sh:cat >/dev/null\"\n\n[roles.lead]\nrunner = \"{runner}\"\n\n[channels.user-feedback]\ndescription = \"Feedback inbox\"\nresponder = \"feedback\"\n\n[roles.feedback]\nkind = \"reactive\"\nprompt = \"You triage feedback.\"\nrunner = \"{runner}\"\n{extra}"
    )
}

fn setup(runner: &str, extra: &str) -> (TempDir, PathBuf) {
    let repo = TempDir::new().unwrap();
    let root = repo.path().canonicalize().unwrap();
    init_repo(&root, &base_config(runner, extra));
    svc(&root, "director").init(false).unwrap();
    (repo, root)
}

fn err_text<T: std::fmt::Debug>(r: anyhow::Result<T>) -> String {
    format!("{:#}", r.unwrap_err())
}

// --- Service / CLI ---------------------------------------------------------------------------

#[test]
fn dm_open_is_user_only_and_accepts_only_dm_able_peers() {
    let (_repo, root) = setup(
        "sh:cat >/dev/null",
        "\n[roles.quiet]\nkind = \"reactive\"\nprompt = \"q\"\nenabled = false\n",
    );
    {
        let mut b = board(&root);
        b.create_build("live", None, "main", "ab/live", "/tmp/live", None, 10)
            .unwrap();
        let done = b
            .create_build("done", None, "main", "ab/done", "/tmp/done", None, 10)
            .unwrap();
        b.mark_build_merged(&done.id, "director", "sha").unwrap();
    }
    for actor in ["director", "feedback", "lead:live", "external"] {
        let e = err_text(svc(&root, actor).dm_open("director"));
        assert!(e.contains("requires `user`"), "{actor}: {e}");
    }
    let user = svc(&root, "user");
    assert_eq!(user.dm_open("director").unwrap().id, "dm-director");
    assert_eq!(user.dm_open("@director").unwrap().id, "dm-director");
    let fb = user.dm_open("feedback").unwrap();
    assert_eq!((fb.id.as_str(), fb.kind.as_str()), ("dm-feedback", "dm"));
    assert_eq!(fb.peer.as_deref(), Some("feedback"));
    assert_eq!(user.dm_open("lead:live").unwrap().id, "dm-lead-live");
    for peer in [
        "quiet",
        "nobody",
        "lead:done",
        "lead:missing",
        "coder:live",
        "user",
    ] {
        let e = err_text(user.dm_open(peer));
        assert!(e.contains("cannot open a DM"), "{peer}: {e}");
        assert!(
            e.ends_with("valid peers: director, feedback, lead:live"),
            "{e}"
        );
    }
    assert!(board(&root).get_channel("dm-quiet").unwrap().is_none());
}

#[test]
fn dm_list_and_channel_list_show_peer_and_read_only_state() {
    let (_repo, root) = setup("sh:cat >/dev/null", "");
    let build = board(&root)
        .create_build("x", None, "main", "ab/x", "/tmp/x", None, 10)
        .unwrap();
    let user = svc(&root, "user");
    user.dm_open("director").unwrap();
    user.dm_open("lead:x").unwrap();
    user.msg_post("dm-director", "hi", None, &[]).unwrap();
    assert!(err_text(svc(&root, "director").dm_list(false)).contains("requires `user`"));
    let listed = user.dm_list(false).unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0]["id"], "dm-director");
    assert_eq!(listed[0]["state"], "active");
    assert!(listed[0]["last_message_at"].is_string());
    assert_eq!(listed[1]["peer"], "lead:x");
    assert!(listed[1]["last_message_at"].is_null());

    let channels = user.channel_list(false).unwrap();
    let dm = channels.iter().find(|c| c["id"] == "dm-director").unwrap();
    assert_eq!(dm["kind"], "dm");
    assert_eq!(dm["peer"], "director");
    assert!(dm.get("responder").is_none(), "{dm}");
    // DMs sort after build channels.
    let ids: Vec<&str> = channels.iter().map(|c| c["id"].as_str().unwrap()).collect();
    let build_pos = ids.iter().position(|i| *i == "x").unwrap();
    assert!(
        ids.iter().position(|i| *i == "dm-director").unwrap() > build_pos,
        "{ids:?}"
    );

    board(&root)
        .mark_build_merged(&build.id, "director", "sha")
        .unwrap();
    let listed = user.dm_list(false).unwrap();
    assert_eq!(listed[1]["state"], "read-only");
    assert_eq!(listed[1]["reason"], "build ended");
    assert!(
        !user
            .channel_list(false)
            .unwrap()
            .iter()
            .any(|c| c["id"] == "dm-lead-x")
    );
    let all = user.channel_list(true).unwrap();
    let ro = all.iter().find(|c| c["id"] == "dm-lead-x").unwrap();
    assert_eq!(ro["archived"], true);
    assert_eq!(ro["enabled"], false);

    // CLI text: the peer shows once, never a responder tag.
    let out = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), &root)
        .env("AB_ACTOR", "user")
        .args(["channel", "list", "--all"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).unwrap();
    let line = text
        .lines()
        .find(|l| l.starts_with("#dm-director"))
        .unwrap();
    assert_eq!(line, "#dm-director [dm: director]");
    assert!(
        text.contains("#dm-lead-x (read-only) [dm: lead:x]"),
        "{text}"
    );
    assert!(!text.contains("[responder: director]"), "{text}");
}

#[test]
fn posting_is_peer_only_and_read_only_after_the_peer_is_gone() {
    let (_repo, root) = setup("sh:cat >/dev/null", "");
    let build = board(&root)
        .create_build("x", None, "main", "ab/x", "/tmp/x", None, 10)
        .unwrap();
    let user = svc(&root, "user");
    user.dm_open("feedback").unwrap();
    user.dm_open("lead:x").unwrap();
    user.msg_post("dm-feedback", "hello", None, &[]).unwrap();
    svc(&root, "feedback")
        .msg_post("dm-feedback", "hi back", None, &[])
        .unwrap();
    for actor in ["director", "lead:x", "coder:x", "external:bot"] {
        let e = err_text(svc(&root, actor).msg_post("dm-feedback", "x", None, &[]));
        assert!(
            e.contains("only `user` and `feedback` may post"),
            "{actor}: {e}"
        );
    }

    board(&root)
        .mark_build_merged(&build.id, "director", "sha")
        .unwrap();
    let e = err_text(user.msg_post("dm-lead-x", "after merge", None, &[]));
    assert!(e.contains("read-only (build ended)"), "{e}");

    // Disabling the role makes its DM read-only; history stays readable.
    let cfg = fs::read_to_string(root.join("autobuild.toml"))
        .unwrap()
        .replace(
            "prompt = \"You triage feedback.\"",
            "prompt = \"You triage feedback.\"\nenabled = false",
        );
    fs::write(root.join("autobuild.toml"), cfg).unwrap();
    let user = svc(&root, "user");
    let e = err_text(user.msg_post("dm-feedback", "still there?", None, &[]));
    assert!(e.contains("read-only (role removed or disabled)"), "{e}");
    assert_eq!(
        user.msg_read("dm-feedback", None, None, 10).unwrap().len(),
        2
    );
}

#[test]
fn pin_summary_on_a_dm_is_user_and_peer_only() {
    let (_repo, root) = setup("sh:cat >/dev/null", "");
    board(&root)
        .create_build("x", None, "main", "ab/x", "/tmp/x", None, 10)
        .unwrap();
    let user = svc(&root, "user");
    user.dm_open("feedback").unwrap();
    user.dm_open("director").unwrap();
    // A reactive-role peer pins its own DM (it is not the responder of `dm-feedback`).
    svc(&root, "feedback")
        .msg_pin_summary("dm-feedback", "role notes")
        .unwrap();
    user.msg_pin_summary("dm-feedback", "user notes").unwrap();
    svc(&root, "director")
        .msg_pin_summary("dm-director", "director notes")
        .unwrap();
    let e = err_text(svc(&root, "director").msg_pin_summary("dm-feedback", "x"));
    assert!(e.contains("only `user` and `feedback` may pin"), "{e}");
    let e = err_text(svc(&root, "lead:x").msg_pin_summary("dm-director", "x"));
    assert!(e.contains("only `user` and `director` may pin"), "{e}");
    let b = board(&root);
    assert_eq!(
        b.get_channel("dm-feedback")
            .unwrap()
            .unwrap()
            .pinned_summary
            .as_deref(),
        Some("user notes")
    );
}

// --- Dispatch (fake runners) ---------------------------------------------------------------

fn wait_until(desc: &str, mut pred: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !pred() {
        assert!(t0.elapsed() < WAIT, "timed out waiting for {desc}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_idle(sup: &mut Supervisor) {
    let mut streak = 0;
    for _ in 0..1000 {
        if sup.tick_once().unwrap() == 0 && sup.active_count() == 0 {
            streak += 1;
            if streak >= 3 {
                return;
            }
        } else {
            streak = 0;
        }
        thread::sleep(Duration::from_millis(30));
    }
    panic!("supervisor never became idle");
}

fn count(root: &Path, sql: &str) -> i64 {
    board(root).conn().query_row(sql, [], |r| r.get(0)).unwrap()
}

/// Every recorded prompt (one file per turn) that contains `needle`.
fn prompts_with(side: &Path, needle: &str) -> Vec<String> {
    let mut out: Vec<(std::time::SystemTime, String)> = fs::read_dir(side)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|x| x == "prompt"))
        .filter_map(|e| {
            let body = fs::read_to_string(e.path()).ok()?;
            let t = e.metadata().ok()?.modified().ok()?;
            body.contains(needle).then_some((t, body))
        })
        .collect();
    out.sort_by_key(|(t, _)| *t);
    out.into_iter().map(|(_, b)| b).collect()
}

/// A runner that records its prompt and, when the prompt carries unread messages from its own
/// DM, replies there with the real `ab msg post` as the peer.
fn replying_runner(side: &Path) -> PathBuf {
    let d = side.display();
    let bin = env!("CARGO_BIN_EXE_ab");
    let script = side.join("fake-peer.sh");
    support::write_exec(
        &script,
        format!(
            "#!/bin/sh\n\
             p={d}/$AB_TURN_ID.prompt\n\
             cat > $p.tmp && mv $p.tmp $p\n\
             dm=dm-$(printf %s \"$AB_ACTOR\" | tr : -)\n\
             if grep -q \"^### #$dm\\$\" $p; then\n\
               \"{bin}\" msg post \"$dm\" \"reply from $AB_ACTOR\" >/dev/null || exit 3\n\
             fi\n"
        ),
    );
    script
}

/// A runner that records its prompt, then blocks until `release-<turn>` exists.
fn blocking_runner(side: &Path) -> PathBuf {
    let d = side.display();
    let script = side.join("fake-block.sh");
    support::write_exec(
        &script,
        format!(
            "#!/bin/sh\ntrap 'exit 143' TERM\n\
             p={d}/$AB_TURN_ID.prompt\n\
             cat > $p.tmp && mv $p.tmp $p\n\
             echo \"$AB_TURN_ID\" > {d}/running.tmp && mv {d}/running.tmp {d}/running\n\
             while [ ! -e {d}/release-$AB_TURN_ID ]; do sleep 0.05; done\n"
        ),
    );
    script
}

fn assert_reply_landed_without_wakes(root: &Path, dm: &str, peer: &str) {
    let b = board(root);
    let msgs = b.read_recent_messages(Some(dm), None, 50).unwrap();
    let reply = msgs
        .iter()
        .find(|m| m.author == peer)
        .unwrap_or_else(|| panic!("no reply from {peer} in #{dm}: {msgs:?}"));
    assert_eq!(reply.body, format!("reply from {peer}"));
    assert!(
        b.list_pending_wakes(None)
            .unwrap()
            .iter()
            .all(|w| w.message_id != Some(reply.id)),
        "a peer reply wakes nobody"
    );
}

#[test]
fn director_dm_wakes_the_director_who_replies_in_the_dm() {
    let side = TempDir::new().unwrap();
    let script = replying_runner(side.path());
    let (_repo, root) = setup(&format!("cmd:{}", script.display()), "");
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    wait_idle(&mut sup);
    let user = svc(&root, "user");
    user.dm_open("director").unwrap();
    user.msg_post("general", "general chatter", None, &[])
        .unwrap();
    user.msg_post("dm-director", "dm body alpha @director", None, &[])
        .unwrap();
    wait_idle(&mut sup);

    let prompts = prompts_with(side.path(), "dm body alpha");
    assert_eq!(prompts.len(), 1, "one turn delivers the DM");
    let prompt = &prompts[0];
    for needle in [
        "## Direct Messages\n",
        "ab msg post dm-director \"...\"",
        "### #dm-director\n",
        "general chatter",
    ] {
        assert!(prompt.contains(needle), "missing {needle:?}:\n{prompt}");
    }
    assert_eq!(prompt.matches("dm body alpha").count(), 1, "{prompt}");
    let dm_at = prompt.find("## Direct Messages").unwrap();
    assert!(prompt.find("dm body alpha").unwrap() > dm_at, "{prompt}");
    assert!(!prompt.contains("## Cross-Channel Mentions"), "{prompt}");
    assert_reply_landed_without_wakes(&root, "dm-director", "director");
    assert!(
        board(&root).get_cursor("director", "dm-director").unwrap() > 0,
        "the delivered DM advances the Director's cursor"
    );
}

#[test]
fn reactive_role_dm_is_delivered_once_beside_its_responder_channel() {
    let side = TempDir::new().unwrap();
    let script = replying_runner(side.path());
    let (_repo, root) = setup(&format!("cmd:{}", script.display()), "");
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    wait_idle(&mut sup);
    let user = svc(&root, "user");
    user.dm_open("feedback").unwrap();
    user.msg_post("user-feedback", "channel body", None, &[])
        .unwrap();
    user.msg_post("dm-feedback", "dm body beta", None, &[])
        .unwrap();
    wait_idle(&mut sup);

    let prompts = prompts_with(side.path(), "dm body beta");
    assert_eq!(prompts.len(), 1);
    let prompt = &prompts[0];
    assert!(prompt.contains("You triage feedback."), "{prompt}");
    assert!(prompt.contains("channel body"), "{prompt}");
    assert!(prompt.contains("## Direct Messages\n"), "{prompt}");
    assert!(prompt.contains("ab msg post dm-feedback"), "{prompt}");
    assert_eq!(prompt.matches("dm body beta").count(), 1, "{prompt}");
    let unread = prompt.split("## Unread Messages").nth(1).unwrap();
    let unread = unread.split("## Direct Messages").next().unwrap();
    assert!(!unread.contains("dm body beta"), "{prompt}");
    assert_reply_landed_without_wakes(&root, "dm-feedback", "feedback");
}

#[test]
fn active_lead_dm_carries_both_the_dm_and_its_build_channel() {
    let side = TempDir::new().unwrap();
    let script = replying_runner(side.path());
    let (_repo, root) = setup(&format!("cmd:{}", script.display()), "");
    let director = svc(&root, "director");
    let ticket = director
        .ticket_create("DM lead", "Talk to the Lead", "ready", None)
        .unwrap();
    director.build_start(&ticket.id, Some("dmx"), None).unwrap();
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    wait_idle(&mut sup);
    let user = svc(&root, "user");
    assert_eq!(user.dm_open("lead:dmx").unwrap().id, "dm-lead-dmx");
    user.msg_post("dm-lead-dmx", "dm body gamma", None, &[])
        .unwrap();
    wait_idle(&mut sup);

    let prompts = prompts_with(side.path(), "dm body gamma");
    assert_eq!(prompts.len(), 1);
    let prompt = &prompts[0];
    assert!(prompt.contains("## Direct Messages\n"), "{prompt}");
    assert!(prompt.contains("ab msg post dm-lead-dmx"), "{prompt}");
    assert!(prompt.contains("dmx"), "{prompt}");
    assert_eq!(prompt.matches("dm body gamma").count(), 1, "{prompt}");
    assert_reply_landed_without_wakes(&root, "dm-lead-dmx", "lead:dmx");
}

#[test]
fn dm_overflow_points_at_msg_read_exactly_once() {
    let side = TempDir::new().unwrap();
    let script = replying_runner(side.path());
    let (_repo, root) = setup(&format!("cmd:{}", script.display()), "");
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    wait_idle(&mut sup);
    let user = svc(&root, "user");
    user.dm_open("director").unwrap();
    for i in 0..105 {
        user.msg_post("dm-director", &format!("flood {i}"), None, &[])
            .unwrap();
    }
    wait_idle(&mut sup);
    let prompts = prompts_with(side.path(), "flood 0");
    assert_eq!(prompts.len(), 1);
    let prompt = &prompts[0];
    assert_eq!(
        prompt.matches("more unread in #dm-director").count(),
        1,
        "{prompt}"
    );
    assert!(
        prompt.contains("ab msg read dm-director --since"),
        "{prompt}"
    );
    let notice = prompt
        .lines()
        .find(|l| l.contains("more unread in #dm-director"))
        .unwrap();
    assert!(!notice.contains("ab inbox"), "{notice}");
}

#[test]
fn reactive_role_dm_turns_count_toward_max_turns_per_hour() {
    let (_repo, root) = setup("sh:cat >/dev/null", "");
    let cfg = fs::read_to_string(root.join("autobuild.toml"))
        .unwrap()
        .replace(
            "prompt = \"You triage feedback.\"",
            "prompt = \"You triage feedback.\"\nmax_turns_per_hour = 1",
        );
    fs::write(root.join("autobuild.toml"), cfg).unwrap();
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    wait_idle(&mut sup);
    let user = svc(&root, "user");
    user.dm_open("feedback").unwrap();
    user.msg_post("dm-feedback", "one", None, &[]).unwrap();
    wait_idle(&mut sup);
    assert_eq!(
        count(
            &root,
            "SELECT COUNT(*) FROM turn_runs WHERE actor = 'feedback'"
        ),
        1
    );
    user.msg_post("dm-feedback", "two", None, &[]).unwrap();
    wait_idle(&mut sup);
    assert_eq!(
        count(
            &root,
            "SELECT COUNT(*) FROM turn_runs WHERE actor = 'feedback'"
        ),
        1,
        "the breaker refuses the second DM turn"
    );
    let b = board(&root);
    assert!(b.role_circuit_breaker("feedback").unwrap().unwrap().paused);
    assert_eq!(b.list_pending_wakes(Some("feedback")).unwrap().len(), 1);
}

#[test]
fn a_dm_posted_mid_turn_is_delivered_in_the_next_turn() {
    let side = TempDir::new().unwrap();
    let script = blocking_runner(side.path());
    let (_repo, root) = setup(&format!("cmd:{}", script.display()), "");
    let user = svc(&root, "user");
    // Drain init-time Director wakes so the first launch is the DM turn.
    board(&root)
        .conn()
        .execute("UPDATE wakes SET status = 'done'", [])
        .unwrap();
    user.dm_open("director").unwrap();
    user.msg_post("dm-director", "first dm", None, &[]).unwrap();
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    assert_eq!(sup.tick_once().unwrap(), 1);
    let running = side.path().join("running");
    wait_until("first turn", || running.exists());
    let first = fs::read_to_string(&running).unwrap().trim().to_string();
    user.msg_post("dm-director", "second dm", None, &[])
        .unwrap();
    assert_eq!(sup.tick_once().unwrap(), 0, "no overlapping Director turn");
    fs::remove_file(&running).unwrap();
    fs::write(side.path().join(format!("release-{first}")), "").unwrap();
    wait_until("follow-up turn", || {
        sup.tick_once().unwrap();
        running.exists()
    });
    let second = fs::read_to_string(&running).unwrap().trim().to_string();
    assert_ne!(first, second);
    let prompt = fs::read_to_string(side.path().join(format!("{second}.prompt"))).unwrap();
    assert!(prompt.contains("second dm"), "{prompt}");
    assert!(!prompt.contains("first dm"), "already delivered:\n{prompt}");
    fs::write(side.path().join(format!("release-{second}")), "").unwrap();
    wait_idle(&mut sup);
}

#[test]
fn an_interrupted_dm_turn_resumes_with_the_dm_delta_once() {
    let repo = TempDir::new().unwrap();
    let side = TempDir::new().unwrap();
    let root = repo.path().canonicalize().unwrap();
    let d = side.path().display().to_string();
    let script = side.path().join("fake-resume.sh");
    support::write_exec(
        &script,
        format!(
            "#!/bin/sh\ntrap 'exit 143' TERM\n\
             if [ -n \"$AB_RESUME_SESSION_ID\" ]; then\n\
               cat > {d}/r.prompt && mv {d}/r.prompt {d}/resumed.prompt\n\
               exit 0\n\
             fi\n\
             cat > {d}/f.prompt\n\
             if ! grep -q 'first dm' {d}/f.prompt; then exit 0; fi\n\
             echo 'ab-session-id: D1'\n\
             echo go > {d}/r.tmp && mv {d}/r.tmp {d}/first.ready\n\
             sleep 1000 &\nwait\n"
        ),
    );
    init_repo(
        &root,
        &base_config(&format!("cmd+resume:{}", script.display()), ""),
    );
    svc(&root, "director").init(false).unwrap();
    board(&root)
        .conn()
        .execute("UPDATE wakes SET status = 'done'", [])
        .unwrap();
    let user = svc(&root, "user");
    user.dm_open("director").unwrap();
    user.msg_post("dm-director", "first dm", None, &[]).unwrap();
    let run = |root: PathBuf| {
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
            tx.send(sup.shutdown_signal()).unwrap();
            sup.run()
        });
        (rx.recv().unwrap(), handle)
    };
    let (signal, handle) = run(root.clone());
    wait_until("first turn", || side.path().join("first.ready").exists());
    wait_until("session capture", || {
        count(
            &root,
            "SELECT COUNT(*) FROM turn_runs WHERE actor = 'director' AND runner_session_id = 'D1'",
        ) == 1
    });
    signal.trigger(CancelReason::Shutdown);
    handle.join().unwrap().unwrap();
    user.msg_post("dm-director", "posted while stopped", None, &[])
        .unwrap();

    let (signal, handle) = run(root.clone());
    let resumed = side.path().join("resumed.prompt");
    wait_until("resumed turn", || resumed.exists());
    let prompt = fs::read_to_string(&resumed).unwrap();
    assert!(prompt.contains("session resumed"), "{prompt}");
    assert_eq!(prompt.matches("### #dm-director").count(), 1, "{prompt}");
    assert_eq!(
        prompt.matches("posted while stopped").count(),
        1,
        "{prompt}"
    );
    assert!(prompt.contains("## Direct Messages\n"), "{prompt}");
    assert!(!prompt.contains("first dm"), "already delivered:\n{prompt}");
    signal.trigger(CancelReason::Shutdown);
    handle.join().unwrap().unwrap();
}

#[test]
fn agent_history_keeps_default_routing_and_filters_private_channels() -> anyhow::Result<()> {
    let (_repo, root) = setup("sh:cat >/dev/null", "");
    let user = svc(&root, "user");
    let mut b = user.open_board()?;
    let named = b.create_reactive_instance("feedback", "audit", &root)?;
    let default = user.dm_open("feedback")?;
    let other = user.dm_open(&named)?;
    assert_ne!(default.id, other.id);
    user.msg_post(&default.id, "private text", None, &[])?;
    let turn = b.start_turn_run(None, "feedback", None, "sh:true", None, None)?;
    b.conn().execute(
        "UPDATE wakes SET claimed_by_turn_id=? WHERE channel_id=?",
        [&turn.id, &default.id],
    )?;
    let mut a = b.agents(true, Some("feedback"))?.pop().unwrap();
    b.agent_history(&mut a, "user")?;
    assert_eq!(a["recent_turns"][0]["channel"], default.id);
    assert!(!a.to_string().contains("private text"));
    b.agent_history(&mut a, &named)?;
    assert!(a["recent_turns"][0]["channel"].is_null());
    Ok(())
}
