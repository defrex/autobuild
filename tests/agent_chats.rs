//! Product: chats with raw agent harnesses and chat archiving (ADR 027).
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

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

const CONFIG: &str = "base_branch = \"main\"\n\n[director]\nmode = \"reactive\"\nhealth_check_interval_seconds = 0\nrunner = \"sh:cat >/dev/null\"\n\n[runtime]\nmax_concurrent_turns = 1\nturn_timeout_seconds = 300\npoll_interval_ms = 50\n\n[roles.default]\nrunner = \"sh:cat >/dev/null\"\n";

fn setup() -> (TempDir, PathBuf) {
    let repo = TempDir::new().unwrap();
    let root = repo.path().canonicalize().unwrap();
    init_repo(&root, CONFIG);
    svc(&root, "director").init(false).unwrap();
    (repo, root)
}

/// A directory holding executable stand-ins for `names`, usable as a `PATH`.
fn fake_bin(names: &[&str]) -> TempDir {
    let dir = TempDir::new().unwrap();
    for name in names {
        let p = dir.path().join(name);
        fs::write(&p, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    }
    dir
}

fn err_text<T: std::fmt::Debug>(r: anyhow::Result<T>) -> String {
    format!("{:#}", r.unwrap_err())
}

fn new_chat(root: &Path, bin: &TempDir, runner: &str, model: Option<&str>) -> String {
    svc(root, "user")
        .dm_new_with_path(runner, model, Some(bin.path().as_os_str()))
        .unwrap()
        .0
        .peer
}

fn pending_wakes(root: &Path, target: &str) -> Vec<(String, Option<String>)> {
    board(root)
        .list_pending_wakes(Some(target))
        .unwrap()
        .into_iter()
        .map(|w| (w.reason, w.channel_id))
        .collect()
}

// --- Service / CLI ---------------------------------------------------------------------------

#[test]
fn dm_new_is_user_only_checks_the_harness_and_numbers_per_runner() {
    let (_repo, root) = setup();
    let bin = fake_bin(&["claude", "codex"]);
    let path = Some(bin.path().as_os_str());
    for actor in ["director", "lead:x", "external"] {
        let e = err_text(svc(&root, actor).dm_new_with_path("claude", None, path));
        assert!(e.contains("requires `user`"), "{actor}: {e}");
    }
    let user = svc(&root, "user");
    let e = err_text(user.dm_new_with_path("gemini", None, path));
    assert!(e.contains("unknown chat harness `gemini`"), "{e}");
    assert!(e.contains("claude, codex, agy"), "{e}");
    let e = err_text(user.dm_new_with_path("agy", None, path));
    assert!(e.contains("`agy` is not on PATH"), "{e}");

    let (a, ch) = user
        .dm_new_with_path("claude", Some(" opus "), path)
        .unwrap();
    assert_eq!(
        (a.peer.as_str(), ch.id.as_str()),
        ("claude-1", "dm-claude-1")
    );
    assert_eq!(a.model.as_deref(), Some("opus"));
    assert_eq!(new_chat(&root, &bin, "claude", Some("")), "claude-2");
    assert_eq!(new_chat(&root, &bin, "codex", None), "codex-1");
    user.dm_archive("claude-2").unwrap();
    assert_eq!(new_chat(&root, &bin, "claude", None), "claude-3");

    let listed = user.dm_list(false).unwrap();
    let c1 = listed.iter().find(|d| d["peer"] == "claude-1").unwrap();
    assert_eq!(c1["state"], "active");
    assert_eq!(c1["runner"], "claude");
    assert_eq!(c1["model"], "opus");
    let x1 = listed.iter().find(|d| d["peer"] == "codex-1").unwrap();
    assert!(x1["model"].is_null());
}

#[test]
fn only_the_user_and_the_chat_agent_may_post_and_a_user_post_wakes_it_once() {
    let (_repo, root) = setup();
    let bin = fake_bin(&["claude"]);
    new_chat(&root, &bin, "claude", None);
    new_chat(&root, &bin, "claude", None);
    svc(&root, "user")
        .msg_post("dm-claude-1", "hi", None, &[])
        .unwrap();
    assert_eq!(
        pending_wakes(&root, "claude-1"),
        [("user_message".to_string(), Some("dm-claude-1".to_string()))]
    );
    svc(&root, "claude-1")
        .msg_post("dm-claude-1", "hello @director", None, &[])
        .unwrap();
    assert_eq!(pending_wakes(&root, "claude-1").len(), 1);
    assert!(pending_wakes(&root, "director").is_empty());
    for actor in ["claude-2", "director"] {
        let e = err_text(svc(&root, actor).msg_post("dm-claude-1", "x", None, &[]));
        assert!(e.contains("permission denied"), "{actor}: {e}");
    }
}

#[test]
fn chat_agents_get_only_the_open_capabilities() {
    let (_repo, root) = setup();
    let bin = fake_bin(&["claude"]);
    new_chat(&root, &bin, "claude", None);
    board(&root)
        .create_build("x", None, "main", "ab/x", "/tmp/x", None, 10)
        .unwrap();
    let agent = svc(&root, "claude-1");
    assert!(err_text(agent.build_abort("x", None)).contains("permission denied"));
    assert!(
        err_text(agent.dm_new_with_path("claude", None, Some(bin.path().as_os_str())))
            .contains("requires `user`")
    );
    agent.msg_post("general", "hello", None, &[]).unwrap();
}

#[test]
fn archived_chats_are_read_only_hidden_and_drop_their_wakes() {
    let (_repo, root) = setup();
    let bin = fake_bin(&["claude"]);
    new_chat(&root, &bin, "claude", None);
    let user = svc(&root, "user");
    user.msg_post("dm-claude-1", "hi", None, &[]).unwrap();
    assert!(err_text(svc(&root, "director").dm_archive("claude-1")).contains("requires `user`"));
    let out = user.dm_archive("@claude-1").unwrap();
    assert_eq!(out.wakes_dropped, 1);
    assert!(out.channel.archived_at.is_some());
    assert!(pending_wakes(&root, "claude-1").is_empty());
    assert!(user.dm_archive("claude-1").unwrap().already_archived);
    assert!(err_text(user.dm_archive("nobody")).contains("no chat with `nobody`"));

    for actor in ["user", "claude-1"] {
        let e = err_text(svc(&root, actor).msg_post("dm-claude-1", "x", None, &[]));
        assert!(e.contains("read-only (archived)"), "{actor}: {e}");
    }
    let e = err_text(user.msg_pin_summary("dm-claude-1", "x"));
    assert!(e.contains("read-only (archived)"), "{e}");

    assert!(user.dm_list(false).unwrap().is_empty());
    let archived = user.dm_list(true).unwrap();
    assert_eq!(archived.len(), 1);
    assert_eq!(archived[0]["state"], "archived");
    assert!(archived[0]["archived_at"].is_string());
    assert!(
        !user
            .channel_list(false)
            .unwrap()
            .iter()
            .any(|c| c["id"] == "dm-claude-1")
    );
    let all = user.channel_list(true).unwrap();
    let ch = all.iter().find(|c| c["id"] == "dm-claude-1").unwrap();
    assert_eq!(ch["archived"], true);
}

#[test]
fn dm_open_reopens_role_chats_but_a_chat_agent_archive_is_final() {
    let (_repo, root) = setup();
    let bin = fake_bin(&["claude"]);
    let user = svc(&root, "user");
    user.dm_open("director").unwrap();
    user.msg_post("dm-director", "before", None, &[]).unwrap();
    user.dm_archive("director").unwrap();
    assert!(user.msg_post("dm-director", "x", None, &[]).is_err());
    let reopened = user.dm_open("director").unwrap();
    assert!(reopened.archived_at.is_none());
    user.msg_post("dm-director", "after", None, &[]).unwrap();
    assert_eq!(
        board(&root)
            .read_recent_messages(Some("dm-director"), None, 10)
            .unwrap()
            .len(),
        2
    );

    new_chat(&root, &bin, "claude", None);
    assert_eq!(user.dm_open("claude-1").unwrap().id, "dm-claude-1");
    user.dm_archive("claude-1").unwrap();
    let e = err_text(user.dm_open("claude-1"));
    assert!(e.contains("archives are final"), "{e}");
    assert!(e.contains("ab dm new claude"), "{e}");
    assert!(board(&root).chat_is_archived("claude-1").unwrap());
    let e = err_text(user.dm_open("claude-9"));
    assert!(e.contains("or a chat agent"), "{e}");
}

#[test]
fn dm_open_does_not_unarchive_a_peer_that_is_no_longer_dm_able() {
    let (_repo, root) = setup();
    let build = board(&root)
        .create_build("x", None, "main", "ab/x", "/tmp/x", None, 10)
        .unwrap();
    let user = svc(&root, "user");
    user.dm_open("lead:x").unwrap();
    user.dm_archive("lead:x").unwrap();
    board(&root)
        .mark_build_merged(&build.id, "director", "sha")
        .unwrap();
    assert!(err_text(user.dm_open("lead:x")).contains("build ended"));
    assert!(
        board(&root)
            .get_channel("dm-lead-x")
            .unwrap()
            .unwrap()
            .archived_at
            .is_some()
    );
}

#[test]
fn role_resume_and_reconcile_accept_chat_agents() {
    let (_repo, root) = setup();
    let bin = fake_bin(&["claude"]);
    new_chat(&root, &bin, "claude", None);
    let user = svc(&root, "user");
    let resumed = user.role_resume("claude-1").unwrap();
    assert!(!resumed.paused);
    let e = err_text(user.role_resume("claude-9"));
    assert!(e.contains("unknown reactive role or chat agent"), "{e}");
    user.dm_archive("claude-1").unwrap();
    // Archived chat agents still reconcile, so a held turn can always be cleaned up.
    svc(&root, "director")
        .role_reconcile_assume_dead("claude-1", "gone", Duration::from_millis(10))
        .unwrap();
    let e = err_text(svc(&root, "director").role_reconcile_assume_dead(
        "claude-9",
        "gone",
        Duration::from_millis(10),
    ));
    assert!(e.contains("unknown reactive role or chat agent"), "{e}");
}

#[test]
fn cli_dm_new_archive_and_list() {
    let (_repo, root) = setup();
    let bin = fake_bin(&["claude"]);
    let ab = |args: &[&str]| {
        let path = format!(
            "{}:{}",
            bin.path().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let out = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), &root)
            .env("AB_ACTOR", "user")
            .env("PATH", path)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    assert_eq!(ab(&["dm", "new", "claude"]), "claude-1 dm-claude-1\n");
    let json: serde_json::Value =
        serde_json::from_str(&ab(&["--json", "dm", "new", "claude", "--model", "m"])).unwrap();
    assert_eq!(json["peer"], "claude-2");
    assert_eq!(json["id"], "dm-claude-2");
    assert_eq!(json["model"], "m");
    let list = ab(&["dm", "list"]);
    assert!(list.contains("@claude-1  claude · default"), "{list}");
    assert!(list.contains("@claude-2  claude · m"), "{list}");
    assert_eq!(
        ab(&["dm", "archive", "claude-1"]),
        "archived dm-claude-1 (dropped 0 wakes)\n"
    );
    assert!(!ab(&["dm", "list"]).contains("claude-1"));
    assert!(ab(&["dm", "list", "--archived"]).contains("@claude-1"));
}
