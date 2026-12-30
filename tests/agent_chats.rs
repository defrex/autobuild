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
    let mut loader = autobuild::tui::data::TuiDataLoader::new(root.clone());
    let snapshot = loader.load_full(None).unwrap();
    let history = &snapshot.inspection.conversations["claude-1"];
    assert!(
        history.contains("read-only history")
            && history.contains("archived")
            && history.contains("hi")
    );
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
    let choices = err_text(user.dm_open("claude-9"));
    assert!(choices.contains("claude-1"), "{choices}");
    user.dm_archive("claude-1").unwrap();
    let e = err_text(user.dm_open("claude-1"));
    assert!(e.contains("archives are final"), "{e}");
    assert!(e.contains("ab dm new claude"), "{e}");
    assert!(board(&root).chat_is_archived("claude-1").unwrap());
    let e = err_text(user.dm_open("claude-9"));
    assert!(e.contains("director") && !e.contains("claude-1"), "{e}");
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

// --- Runtime (real `ab up` with fake harnesses) ----------------------------------------------

const WAIT: Duration = Duration::from_secs(60);

/// Fake `claude`, `codex` and `agy`: each records its argv, cwd, `AB_*` env and prompt per
/// `$AB_TURN_ID` in `log`, prints the harness's session event, then replies in the chat.
/// Marker files in `log` switch behaviour: `block` (hang until killed), `fail` (fail every turn)
/// and `fail-resume` (fail resumed turns only).
fn fake_harnesses(log: &Path) -> TempDir {
    let bin = TempDir::new().unwrap();
    for (name, session_line) in [
        ("claude", ""),
        (
            "codex",
            r#"echo '{"type":"thread.started","thread_id":"T1"}'"#,
        ),
        ("agy", r#"echo '{"event":"init","conversation_id":"C1"}'"#),
    ] {
        let prompt = if name == "agy" {
            r#"for a in "$@"; do case "$a" in -p=*) printf '%s' "${a#-p=}" > "$D/$T.prompt";; esac; done"#
        } else {
            r#"cat > "$D/$T.prompt""#
        };
        support::write_exec(
            &bin.path().join(name),
            format!(
                r#"#!/bin/sh
set -u
D='{log}'
T="${{AB_TURN_ID:-none}}"
printf '%s\n' "$@" > "$D/$T.argv"
pwd > "$D/$T.cwd"
env | grep '^AB_' | sort > "$D/$T.env"
{prompt}
echo "$T" >> "$D/turns"
{session_line}
R=0
case " $* " in *" --resume "*|*" resume "*|*--conversation=*) R=1;; esac
if [ -f "$D/block" ]; then while :; do sleep 0.05; done; fi
if [ -f "$D/fail" ]; then echo "boom: model rejected" >&2; exit 3; fi
if [ -f "$D/fail-resume" ] && [ "$R" = 1 ]; then echo "no such session" >&2; exit 4; fi
ab msg post "dm-$AB_ACTOR" "reply from $T" >/dev/null
"#,
                log = log.display()
            ),
        );
    }
    bin
}

struct Up {
    child: std::process::Child,
}

impl Drop for Up {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_up(root: &Path, bin: &TempDir) -> Up {
    let path = format!(
        "{}:{}",
        bin.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let child = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), root)
        .args(["up", "--no-ui"])
        .env("PATH", path)
        .env_remove("CLAUDECODE")
        .env_remove("AI_AGENT")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn ab up");
    Up { child }
}

fn wait_until<F: FnMut() -> bool>(what: &str, mut pred: F) {
    let start = std::time::Instant::now();
    while start.elapsed() < WAIT {
        if pred() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(pred(), "timed out waiting for {what}");
}

/// The chat agent's ended turns, oldest first.
fn ended_turns(root: &Path, actor: &str) -> Vec<autobuild::board::TurnRun> {
    let b = board(root);
    let ids: Vec<String> = b
        .conn()
        .prepare(
            "SELECT id FROM turn_runs WHERE actor = ?1 AND ended_at IS NOT NULL
             ORDER BY started_at, rowid",
        )
        .unwrap()
        .query_map([actor], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    ids.iter()
        .map(|id| b.get_turn_run(id).unwrap().unwrap())
        .collect()
}

fn replies(root: &Path, channel: &str, author: &str) -> Vec<String> {
    board(root)
        .read_messages(Some(channel), None, None, 100)
        .unwrap()
        .into_iter()
        .filter(|m| m.author == author)
        .map(|m| m.body)
        .collect()
}

fn read(log: &Path, turn: &str, ext: &str) -> String {
    fs::read_to_string(log.join(format!("{turn}.{ext}"))).unwrap_or_default()
}

fn setup_up() -> (TempDir, PathBuf, TempDir, TempDir) {
    let (repo, root) = setup();
    run_git(&root, &["add", "-A"]);
    run_git(&root, &["commit", "-q", "-m", "skills"]);
    let log = TempDir::new().unwrap();
    let bin = fake_harnesses(log.path());
    (repo, root, log, bin)
}

/// Posts `body` as the user and waits for the chat agent's `n`-th ended turn.
fn post_and_wait(root: &Path, peer: &str, body: &str, n: usize) {
    svc(root, "user")
        .msg_post(&format!("dm-{peer}"), body, None, &[])
        .unwrap();
    wait_until(&format!("{peer} turn {n}"), || {
        ended_turns(root, peer).len() >= n
    });
}

#[test]
fn claude_chat_resumes_one_native_session_per_chat() {
    let (_repo, root, log, bin) = setup_up();
    let log = log.path();
    let peer = new_chat(&root, &bin, "claude", Some("m"));
    let _up = start_up(&root, &bin);
    post_and_wait(&root, &peer, "remember the word kumquat", 1);
    let t1 = &ended_turns(&root, &peer)[0];
    assert_eq!(t1.outcome.as_deref(), Some("succeeded"));
    let argv1 = read(log, &t1.id, "argv");
    let session = t1.runner_session_id.clone().unwrap();
    assert!(
        argv1.contains(&format!("--session-id\n{session}\n")),
        "{argv1}"
    );
    assert!(argv1.contains("--model\nm\n"), "{argv1}");
    assert_eq!(read(log, &t1.id, "cwd").trim(), root.to_str().unwrap());
    let env1 = read(log, &t1.id, "env");
    assert!(env1.contains("AB_ACTOR=claude-1\n"), "{env1}");
    assert!(env1.contains(&format!("AB_TURN_ID={}\n", t1.id)), "{env1}");
    assert!(env1.contains("AB_REPO_ROOT="), "{env1}");
    let prompt1 = read(log, &t1.id, "prompt");
    assert!(prompt1.contains("You are `@claude-1`"), "{prompt1}");
    assert!(prompt1.contains("remember the word kumquat"), "{prompt1}");
    assert_eq!(
        replies(&root, "dm-claude-1", "claude-1"),
        [format!("reply from {}", t1.id)]
    );
    // The agent's own reply wakes nobody.
    assert!(board(&root).list_pending_wakes(None).unwrap().is_empty());

    post_and_wait(&root, &peer, "what word?", 2);
    let t2 = &ended_turns(&root, &peer)[1];
    assert_eq!(t2.resumed_from_turn_id.as_deref(), Some(t1.id.as_str()));
    assert_eq!(t2.runner_session_id.as_deref(), Some(session.as_str()));
    let argv2 = read(log, &t2.id, "argv");
    assert!(argv2.contains(&format!("--resume\n{session}\n")), "{argv2}");
    let prompt2 = read(log, &t2.id, "prompt");
    assert!(
        prompt2.starts_with("# Autobuild: new chat message"),
        "{prompt2}"
    );
    assert!(prompt2.contains("what word?"), "{prompt2}");
    assert!(!prompt2.contains("kumquat"), "{prompt2}");
}

#[test]
fn codex_and_agy_chats_resume_their_observed_sessions() {
    let (_repo, root, log, bin) = setup_up();
    let log = log.path();
    let codex = new_chat(&root, &bin, "codex", None);
    let agy = new_chat(&root, &bin, "agy", None);
    let _up = start_up(&root, &bin);
    post_and_wait(&root, &codex, "one", 1);
    post_and_wait(&root, &agy, "one", 1);
    post_and_wait(&root, &codex, "two", 2);
    post_and_wait(&root, &agy, "two", 2);

    let c = ended_turns(&root, &codex);
    let argv = read(log, &c[0].id, "argv");
    assert!(
        !argv.contains("-m\n"),
        "default model passes no flag: {argv}"
    );
    assert_eq!(c[0].runner_session_id.as_deref(), Some("T1"));
    let argv = read(log, &c[1].id, "argv");
    assert!(argv.starts_with("exec\nresume\n"), "{argv}");
    assert!(argv.ends_with("T1\n-\n"), "{argv}");

    let a = ended_turns(&root, &agy);
    let argv = read(log, &a[0].id, "argv");
    assert!(!argv.contains("--model"), "{argv}");
    assert_eq!(a[0].runner_session_id.as_deref(), Some("C1"));
    let argv = read(log, &a[1].id, "argv");
    assert!(argv.contains("--conversation=C1\n"), "{argv}");
    assert!(read(log, &a[1].id, "prompt").contains("two"));
}

#[test]
fn a_failed_resume_falls_back_to_a_fresh_turn_with_the_chat_history() {
    let (_repo, root, log, bin) = setup_up();
    let log = log.path();
    let peer = new_chat(&root, &bin, "claude", None);
    let _up = start_up(&root, &bin);
    post_and_wait(&root, &peer, "remember the word kumquat", 1);
    fs::write(log.join("fail-resume"), "").unwrap();
    post_and_wait(&root, &peer, "what word?", 3);
    let turns = ended_turns(&root, &peer);
    assert_eq!(turns[1].outcome.as_deref(), Some("failed"));
    assert!(turns[1].resumed_from_turn_id.is_some());
    let fresh = &turns[2];
    assert_eq!(fresh.outcome.as_deref(), Some("succeeded"));
    assert!(fresh.resumed_from_turn_id.is_none());
    let new_session = fresh.runner_session_id.clone().unwrap();
    assert_ne!(Some(&new_session), turns[0].runner_session_id.as_ref());
    assert!(read(log, &fresh.id, "argv").contains(&format!("--session-id\n{new_session}\n")));
    let prompt = read(log, &fresh.id, "prompt");
    let history = prompt.split("## Earlier in this chat").nth(1).unwrap();
    let history = history.split("## Direct Messages").next().unwrap();
    assert!(history.contains("remember the word kumquat"), "{prompt}");
    assert!(
        history.contains(&format!("reply from {}", turns[0].id)),
        "{prompt}"
    );
    assert!(prompt.contains("what word?"), "{prompt}");
    // A resume failure posts no notice.
    assert!(replies(&root, "dm-claude-1", "system").is_empty());

    fs::remove_file(log.join("fail-resume")).unwrap();
    post_and_wait(&root, &peer, "again", 4);
    let next = &ended_turns(&root, &peer)[3];
    assert_eq!(
        next.resumed_from_turn_id.as_deref(),
        Some(fresh.id.as_str())
    );
    assert!(read(log, &next.id, "argv").contains(&format!("--resume\n{new_session}\n")));
}

#[test]
fn a_failed_turn_posts_a_notice_in_the_chat_not_in_escalations() {
    let (_repo, root, log, bin) = setup_up();
    let peer = new_chat(&root, &bin, "claude", Some("bogus"));
    fs::write(log.path().join("fail"), "").unwrap();
    let escalations = replies(&root, "escalations", "system").len();
    let _up = start_up(&root, &bin);
    post_and_wait(&root, &peer, "hi", 1);
    wait_until("failure notice", || {
        !replies(&root, "dm-claude-1", "system").is_empty()
    });
    let notice = &replies(&root, "dm-claude-1", "system")[0];
    assert!(notice.contains("failed"), "{notice}");
    assert!(notice.contains("boom: model rejected"), "{notice}");
    assert!(
        notice.ends_with("Send another message to retry."),
        "{notice}"
    );
    assert_eq!(replies(&root, "escalations", "system").len(), escalations);
}

#[test]
fn archiving_a_chat_cancels_its_running_turn_and_the_next_chat_is_numbered_after_it() {
    let (_repo, root, log, bin) = setup_up();
    let peer = new_chat(&root, &bin, "claude", None);
    fs::write(log.path().join("block"), "").unwrap();
    let _up = start_up(&root, &bin);
    let user = svc(&root, "user");
    user.msg_post("dm-claude-1", "long task", None, &[])
        .unwrap();
    wait_until("running chat turn", || {
        user.status(false)
            .unwrap()
            .running_turns
            .iter()
            .any(|t| t.actor == peer)
    });
    user.msg_post("dm-claude-1", "and another", None, &[])
        .unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let open: i64 = board(&root)
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM turn_runs WHERE actor = ?1",
            [&peer],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(open, 1, "one turn per chat at a time");

    user.dm_archive(&peer).unwrap();
    wait_until("chat-archived turn", || {
        ended_turns(&root, &peer).len() == 1
    });
    let t = &ended_turns(&root, &peer)[0];
    assert_eq!(t.outcome.as_deref(), Some("interrupted"));
    assert_eq!(t.outcome_cause.as_deref(), Some("chat-archived"));
    let active: i64 = board(&root)
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM wakes WHERE target = ?1 AND status <> 'done'",
            [&peer],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(active, 0);
    assert!(user.msg_post("dm-claude-1", "x", None, &[]).is_err());
    assert_eq!(new_chat(&root, &bin, "claude", None), "claude-2");
}

#[test]
fn explicit_chat_directory_outside_checkout_keeps_its_board() {
    let (_repo, root, log, bin) = setup_up();
    let home = TempDir::new().unwrap();
    let (chat, _) = Service::chat_at(
        &mut board(&root),
        "claude",
        None,
        Some(bin.path().as_os_str()),
        home.path(),
    )
    .unwrap();
    let _up = start_up(&root, &bin);
    post_and_wait(&root, &chat.peer, "inspect", 1);
    let turn = &ended_turns(&root, &chat.peer)[0];
    assert_eq!(
        read(log.path(), &turn.id, "cwd").trim(),
        home.path().canonicalize().unwrap().to_str().unwrap()
    );
    assert_eq!(
        replies(&root, "dm-claude-1", "claude-1"),
        [format!("reply from {}", turn.id)]
    );
    assert!(!home.path().join(".autobuild").exists());
}
