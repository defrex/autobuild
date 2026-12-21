//! Product: direct messages between the user and one agent (ADR 025).
#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use autobuild::board::Board;
use autobuild::config::board_db_path;
use autobuild::service::Service;
use tempfile::TempDir;

mod support;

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
        "base_branch = \"main\"\n\n[runtime]\nmax_concurrent_turns = 1\nturn_timeout_seconds = 300\npoll_interval_ms = 50\n\n[roles.default]\nrunner = \"sh:cat >/dev/null\"\n\n[roles.director]\nrunner = \"{runner}\"\n\n[roles.lead]\nrunner = \"{runner}\"\n\n[channels.user-feedback]\ndescription = \"Feedback inbox\"\nresponder = \"feedback\"\n\n[roles.feedback]\nkind = \"reactive\"\nprompt = \"You triage feedback.\"\nrunner = \"{runner}\"\n{extra}"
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
    assert!(err_text(svc(&root, "director").dm_list()).contains("requires `user`"));
    let listed = user.dm_list().unwrap();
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
    let build_pos = ids.iter().position(|i| *i == "build-x").unwrap();
    assert!(
        ids.iter().position(|i| *i == "dm-director").unwrap() > build_pos,
        "{ids:?}"
    );

    board(&root)
        .mark_build_merged(&build.id, "director", "sha")
        .unwrap();
    let listed = user.dm_list().unwrap();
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
