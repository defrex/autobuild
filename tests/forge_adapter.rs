#![cfg(unix)]
//! T-63 forge adapter integration tests (`docs/design/forge.md`). Every subprocess is local and
//! controlled: a Python fake forge adapter, local bare repos as `origin`, and `cmd:` runners.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

use autobuild::board::Board;
use autobuild::config::board_db_path;
use autobuild::service::{PrLinkArg, Service};

mod support;

fn fake_forge_script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("fake_forge_adapter.py")
}

fn ab_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ab"))
}

fn ab_cmd(repo_root: &Path) -> Command {
    support::ab_command(&ab_bin(), repo_root)
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git command failed to spawn");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_temp_repo(branch: &str) -> TempDir {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    run_git(root, &["init", "-b", branch]);
    run_git(root, &["config", "user.name", "Test User"]);
    run_git(root, &["config", "user.email", "test@example.com"]);
    fs::write(
        root.join(".gitignore"),
        ".autobuild/\n.agents/\n.claude/\nautobuild.toml\n*.json\n*.jsonl\n*.lock\n*.log\n*.sh\n",
    )
    .unwrap();
    fs::write(root.join("README.md"), "# test\n").unwrap();
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-m", "initial"]);
    tmp
}

fn write_config(root: &Path, toml_body: &str) {
    fs::write(root.join("autobuild.toml"), toml_body).unwrap();
}

fn toml_string_array(items: &[String]) -> String {
    let quoted: Vec<String> = items
        .iter()
        .map(|s| serde_json::to_string(s).unwrap())
        .collect();
    format!("[{}]", quoted.join(", "))
}

fn append_jsonl(path: &Path, value: &Value) {
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    writeln!(f, "{}", serde_json::to_string(value).unwrap()).unwrap();
    f.flush().unwrap();
}

fn wait_until<F: FnMut() -> bool>(timeout: Duration, mut pred: F) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if pred() {
            return true;
        }
        thread::sleep(Duration::from_millis(30));
    }
    pred()
}

fn svc(root: &Path, actor: &str, build: Option<&str>) -> Service {
    Service::for_repo(root.to_path_buf(), actor.into(), build.map(str::to_string)).unwrap()
}

/// A repo with `[forge] provider = "local"` (default), initialized, with one started build.
fn repo_with_build(slug: &str) -> (TempDir, PathBuf) {
    let tmp = init_temp_repo("main");
    let root = tmp.path().to_path_buf();
    write_config(
        &root,
        "base_branch = \"main\"\n[verify]\ncommands = [\"true\"]\n",
    );
    let director = svc(&root, "director", None);
    director.init(false).unwrap();
    let ticket = director
        .ticket_create("Feature", "Body", "ready", None)
        .unwrap();
    director.build_start(&ticket.id, Some(slug), None).unwrap();
    (tmp, root)
}

#[test]
fn status_and_build_show_display_linked_pr() {
    let (_tmp, root) = repo_with_build("feat");
    let out = ab_cmd(&root)
        .args([
            "build",
            "update",
            "--build",
            "feat",
            "--pr",
            "https://github.com/o/r/pull/42",
        ])
        .env("AB_ACTOR", "director")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let status = ab_cmd(&root)
        .arg("status")
        .env("AB_ACTOR", "user")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&status.stdout);
    assert!(text.contains("PR #42 [open]"), "{text}");

    let show = ab_cmd(&root)
        .args(["build", "show", "feat"])
        .env("AB_ACTOR", "user")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&show.stdout);
    assert!(
        text.contains("pr: #42 [open] https://github.com/o/r/pull/42"),
        "{text}"
    );

    let json_out = ab_cmd(&root)
        .args(["--json", "build", "show", "feat"])
        .env("AB_ACTOR", "user")
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(v["build"]["pr_number"], json!(42));
    assert_eq!(
        v["build"]["pr_url"],
        json!("https://github.com/o/r/pull/42")
    );
    assert_eq!(v["build"]["pr_state"], json!("open"));
    assert_eq!(v["build"]["pr_head_sha"], Value::Null);
}

#[test]
fn pr_only_updates_are_allowed_for_own_write_specialists() {
    let (_tmp, root) = repo_with_build("feat");
    let set = |n: i64| PrLinkArg::Set {
        url: Some(format!("https://github.com/o/r/pull/{n}")),
        number: None,
    };

    // Coder on its own build: PR-only succeeds and parses the number.
    let coder = svc(&root, "coder:feat", Some("feat"));
    let b = coder
        .build_update_detailed(None, None, None, None, None, Some(set(7)))
        .unwrap();
    assert_eq!(b.pr_number, Some(7));
    // Mixing PR flags with protected flags is rejected.
    let err = coder
        .build_update_detailed(None, Some("active"), None, None, None, Some(set(8)))
        .unwrap_err();
    assert!(
        err.to_string().contains("may only update PR linkage"),
        "{err}"
    );
    // Protected-only is rejected as before.
    assert!(
        coder
            .build_update_detailed(None, Some("active"), None, None, None, None)
            .is_err()
    );
    // Cross-build PR write is rejected.
    let other = svc(&root, "reconciler:other", None);
    let err = other
        .build_update_detailed(Some("feat"), None, None, None, None, Some(set(9)))
        .unwrap_err();
    assert!(err.to_string().contains("its own build"), "{err}");
    // Reconciler on its own build may clear.
    let rec = svc(&root, "reconciler:feat", Some("feat"));
    let b = rec
        .build_update_detailed(None, None, None, None, None, Some(PrLinkArg::Clear))
        .unwrap();
    assert!(!b.has_pr());
    // Other specialists cannot.
    let tester = svc(&root, "tester:feat", Some("feat"));
    assert!(
        tester
            .build_update_detailed(None, None, None, None, None, Some(set(1)))
            .is_err()
    );
    // Non-http URLs are rejected (they are rendered as Web UI hrefs).
    let lead = svc(&root, "lead:feat", Some("feat"));
    let err = lead
        .build_update_detailed(
            None,
            None,
            None,
            None,
            None,
            Some(PrLinkArg::Set {
                url: Some("javascript:alert(1)".into()),
                number: None,
            }),
        )
        .unwrap_err();
    assert!(err.to_string().contains("http(s)://"), "{err}");
    // Explicit number overrides parsing; number-only links by number.
    let b = lead
        .build_update_detailed(
            None,
            None,
            None,
            None,
            None,
            Some(PrLinkArg::Set {
                url: Some("https://github.com/o/r/pull/5".into()),
                number: Some(6),
            }),
        )
        .unwrap();
    assert_eq!(b.pr_number, Some(6));
    let board = Board::open_and_init(&board_db_path(&root)).unwrap();
    assert_eq!(
        board.get_build_by_slug("feat").unwrap().unwrap().pr_number,
        Some(6)
    );
    let _ = toml_string_array(&[]);
    let _ = fake_forge_script();
}

// --- Phase 4: fake forge adapter, client, watch, init --validate ---

/// `[python3, fake_forge_adapter.py, --state-file S, --trace-file T, extra...]`.
fn forge_cmd(state: &Path, trace: &Path, extra: &[&str]) -> Vec<String> {
    let mut v = vec![
        "python3".to_string(),
        fake_forge_script().display().to_string(),
        "--state-file".to_string(),
        state.display().to_string(),
        "--trace-file".to_string(),
        trace.display().to_string(),
    ];
    v.extend(extra.iter().map(|s| s.to_string()));
    v
}

fn forge_config(cmd: &[String]) -> String {
    format!(
        "base_branch = \"main\"\n[verify]\ncommands = [\"true\"]\n\n[forge]\nprovider = \"command\"\ncommand = {}\n",
        toml_string_array(cmd)
    )
}

fn seed_pr(state: &Path, number: u64, branch: &str, head_sha: &str) {
    let pr = json!({
        "number": number,
        "url": format!("https://forge.example/o/r/pull/{number}"),
        "title": "Feature",
        "state": "open",
        "head_branch": branch,
        "base_branch": "main",
        "head_sha": head_sha,
        "mergeable": true,
        "merged": false,
        "merge_commit_sha": null,
    });
    let mut data: Value = fs::read_to_string(state)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({"prs": {}}));
    data["prs"][number.to_string()] = pr;
    fs::write(state, serde_json::to_string_pretty(&data).unwrap()).unwrap();
}

fn read_trace(trace: &Path) -> Vec<Value> {
    fs::read_to_string(trace)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

fn traced_requests(trace: &Path, method: &str) -> Vec<Value> {
    read_trace(trace)
        .into_iter()
        .filter(|v| v["method"] == method)
        .collect()
}

fn forge_test_config(root: &Path, extra: &[&str]) -> (autobuild::config::Config, PathBuf, PathBuf) {
    let state = root.join("forge-state.json");
    let trace = root.join("forge-trace.jsonl");
    let cmd = forge_cmd(&state, &trace, extra);
    write_config(root, &forge_config(&cmd));
    let cfg = autobuild::config::Config::load(root).unwrap();
    (cfg, state, trace)
}

fn run_init_validate(root: &Path) -> (Option<i32>, Value, String) {
    let out = ab_cmd(root)
        .args(["--json", "init", "--validate"])
        .output()
        .unwrap();
    let json: Value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    (
        out.status.code(),
        json,
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// F17.
#[test]
fn init_validate_includes_forge_validation() {
    let tmp = init_temp_repo("main");
    let root = tmp.path();
    let state = root.join("forge-state.json");
    let trace = root.join("forge-trace.jsonl");

    // ok
    write_config(
        root,
        &forge_config(&forge_cmd(&state, &trace, &["--name", "fake-gh"])),
    );
    let (code, json, stderr) = run_init_validate(root);
    assert_eq!(code, Some(0), "stderr: {stderr}");
    let fv = &json["forge_validation"];
    assert_eq!(fv["ok"], true, "{json}");
    assert_eq!(fv["provider"], "command");
    assert_eq!(fv["adapter_name"], "fake-gh");
    assert_eq!(fv["adapter_version"], "0.1.0");
    assert!(fv["warnings"].to_string().contains("fake forge warning"));
    assert_eq!(traced_requests(&trace, "forge.validate").len(), 1);
    let init = &traced_requests(&trace, "initialize")[0]["params"];
    assert_eq!(init["protocol_version"], 1);
    assert_eq!(init["base_branch"], "main");

    // --validate-fail ⇒ errors, exit 1
    write_config(
        root,
        &forge_config(&forge_cmd(&state, &trace, &["--validate-fail"])),
    );
    let (code, json, _) = run_init_validate(root);
    assert_eq!(code, Some(1));
    assert_eq!(json["forge_validation"]["ok"], false);
    assert!(
        json["forge_validation"]["errors"]
            .to_string()
            .contains("token lacks repo scope")
    );

    // validate capability disabled ⇒ ok + warning
    write_config(
        root,
        &forge_config(&forge_cmd(&state, &trace, &["--disable-caps", "validate"])),
    );
    let (code, json, stderr) = run_init_validate(root);
    assert_eq!(code, Some(0), "stderr: {stderr}");
    assert_eq!(json["forge_validation"]["ok"], true);
    assert!(
        json["forge_validation"]["warnings"]
            .to_string()
            .contains("does not implement forge.validate")
    );

    // missing executable ⇒ error mentioning `[forge].command`
    write_config(
        root,
        &forge_config(&["/nonexistent/ab-forge-missing".to_string()]),
    );
    let (code, json, _) = run_init_validate(root);
    assert_eq!(code, Some(1));
    assert_eq!(json["forge_validation"]["ok"], false);
    assert!(
        json["forge_validation"]["errors"]
            .to_string()
            .contains("[forge].command"),
        "{json}"
    );

    // provider = local ⇒ absent
    write_config(
        root,
        "base_branch = \"main\"\n[verify]\ncommands = [\"true\"]\n",
    );
    let (code, json, stderr) = run_init_validate(root);
    assert_eq!(code, Some(0), "stderr: {stderr}");
    assert!(json.get("forge_validation").is_none(), "{json}");
}

#[test]
fn client_pr_get_and_merge_modes() {
    use ab_forge_protocol::{PrGetParams, PrMergeParams, PrMergeStatus, PrState};
    use autobuild::forge::ForgeRpcError;
    use autobuild::forge::client::ForgeAdapterClient;

    let tmp = init_temp_repo("main");
    let root = tmp.path();
    let (cfg, state, trace) = forge_test_config(root, &[]);
    seed_pr(&state, 42, "ab/feat", "aaaa1111");
    let client = ForgeAdapterClient::for_config(root, &cfg).unwrap();

    let got = client
        .pr_get(&PrGetParams {
            branch: Some("ab/feat".into()),
            ..Default::default()
        })
        .unwrap();
    let pr = got.pr.expect("pr found");
    assert_eq!(pr.number, 42);
    assert_eq!(pr.state, PrState::Open);

    // Stale head ⇒ -32007 with the remote head.
    let err = client
        .pr_merge(&PrMergeParams {
            pr_number: Some(42),
            head_sha: "stale".into(),
            method: Some("squash".into()),
            ..Default::default()
        })
        .unwrap_err();
    let rpc = err.downcast_ref::<ForgeRpcError>().expect("ForgeRpcError");
    assert!(rpc.is_sha_mismatch());
    assert_eq!(rpc.remote_head_sha(), Some("aaaa1111"));

    let merged = client
        .pr_merge(&PrMergeParams {
            pr_number: Some(42),
            head_sha: "aaaa1111".into(),
            method: Some("squash".into()),
            delete_branch: Some(true),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(merged.status, PrMergeStatus::Merged);
    assert!(merged.merge_commit_sha.is_some());
    let merges = traced_requests(&trace, "pr.merge");
    assert_eq!(merges.last().unwrap()["params"]["method"], "squash");
    assert_eq!(merges.last().unwrap()["params"]["delete_branch"], true);

    // pr.get reflects the merge; re-merging is already_merged.
    let after = client
        .pr_get(&PrGetParams {
            pr_number: Some(42),
            ..Default::default()
        })
        .unwrap()
        .pr
        .unwrap();
    assert!(after.merged);
    assert_eq!(after.state, PrState::Merged);
    let again = client
        .pr_merge(&PrMergeParams {
            pr_number: Some(42),
            head_sha: "aaaa1111".into(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(again.status, PrMergeStatus::AlreadyMerged);

    // queued / not_mergeable modes.
    let (cfg, state, _) = forge_test_config(root, &["--merge-mode", "queued"]);
    seed_pr(&state, 7, "ab/q", "bbbb");
    let queued = ForgeAdapterClient::for_config(root, &cfg)
        .unwrap()
        .pr_merge(&PrMergeParams {
            pr_number: Some(7),
            head_sha: "bbbb".into(),
            auto_merge: Some(true),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(queued.status, PrMergeStatus::Queued);

    let (cfg, state, _) = forge_test_config(root, &["--merge-mode", "not_mergeable"]);
    seed_pr(&state, 8, "ab/n", "cccc");
    let err = ForgeAdapterClient::for_config(root, &cfg)
        .unwrap()
        .pr_merge(&PrMergeParams {
            pr_number: Some(8),
            head_sha: "cccc".into(),
            ..Default::default()
        })
        .unwrap_err();
    assert!(
        err.downcast_ref::<ForgeRpcError>()
            .unwrap()
            .is_not_mergeable()
    );
}

#[test]
fn client_merge_without_capability_suggests_local() {
    use ab_forge_protocol::PrMergeParams;
    use autobuild::forge::client::ForgeAdapterClient;

    let tmp = init_temp_repo("main");
    let root = tmp.path();
    let (cfg, state, trace) = forge_test_config(root, &["--disable-caps", "merge"]);
    seed_pr(&state, 42, "ab/feat", "aaaa");
    let err = ForgeAdapterClient::for_config(root, &cfg)
        .unwrap()
        .pr_merge(&PrMergeParams {
            pr_number: Some(42),
            head_sha: "aaaa".into(),
            ..Default::default()
        })
        .unwrap_err();
    assert!(format!("{err:#}").contains("--local"), "{err:#}");
    assert!(traced_requests(&trace, "pr.merge").is_empty());
}

#[test]
fn client_rejects_protocol_version_mismatch() {
    use ab_forge_protocol::PrGetParams;
    use autobuild::forge::client::ForgeAdapterClient;

    let tmp = init_temp_repo("main");
    let root = tmp.path();
    let (cfg, _, trace) = forge_test_config(root, &["--protocol-version", "99"]);
    let err = ForgeAdapterClient::for_config(root, &cfg)
        .unwrap()
        .pr_get(&PrGetParams {
            pr_number: Some(1),
            ..Default::default()
        })
        .unwrap_err();
    assert!(format!("{err:#}").contains("protocol"), "{err:#}");
    assert!(traced_requests(&trace, "pr.get").is_empty());
}

#[test]
fn watch_handle_streams_events_and_acks_set_tracked() {
    use ab_forge_protocol::{ForgeEvent, TrackedBuild};
    use autobuild::forge::watch::{ForgeWatchHandle, ForgeWatchItem};
    use std::sync::atomic::AtomicBool;

    let tmp = init_temp_repo("main");
    let root = tmp.path();
    let events = root.join("forge-events.jsonl");
    let cursor = root.join("forge-events.cursor");
    let (cfg, _, trace) = forge_test_config(
        root,
        &[
            "--events-file",
            events.to_str().unwrap(),
            "--events-cursor-file",
            cursor.to_str().unwrap(),
        ],
    );
    let tracked = |slug: &str| TrackedBuild {
        build_id: format!("id-{slug}"),
        slug: slug.into(),
        branch: format!("ab/{slug}"),
        target_branch: "main".into(),
        pr_number: None,
        pr_url: None,
    };
    let stop = AtomicBool::new(false);
    let handle = ForgeWatchHandle::start(
        root,
        &cfg,
        vec![tracked("a")],
        Duration::from_secs(5),
        None,
        Some(&stop),
    )
    .unwrap();
    assert!(handle.init_info().capabilities.watch);
    let start = traced_requests(&trace, "watch.start");
    assert_eq!(start[0]["params"]["tracked"][0]["slug"], "a");

    append_jsonl(
        &events,
        &json!({"notify": "event.pr_closed", "params": {"build_id": "id-a", "branch": "ab/a", "pr_number": 5, "pr_url": "https://forge.example/o/r/pull/5"}}),
    );
    let ack = handle
        .set_tracked(
            vec![tracked("a"), tracked("b")],
            Duration::from_secs(5),
            &stop,
        )
        .unwrap();
    assert_eq!(ack.tracked_count, 2);

    let item = handle
        .events()
        .recv_timeout(Duration::from_secs(5))
        .expect("event");
    match item {
        ForgeWatchItem::Event(ForgeEvent::PrClosed(ev)) => assert_eq!(ev.branch, "ab/a"),
        other => panic!("unexpected item: {other:?}"),
    }
    handle.stop();
    assert!(wait_until(Duration::from_secs(5), || {
        read_trace(&trace)
            .iter()
            .any(|v| v["method"] == "shutdown" || v["event"] == "stdin_eof")
    }));
}

// --- Phase 5: durable finalization ---

mod finalize_support {
    use super::*;
    use autobuild::board::finalize::BuildFinalization;
    use autobuild::finalize::{FinalizeHooks, FinalizePoint};
    use std::sync::Arc;

    pub const VERIFY_TOML: &str = "base_branch = \"main\"\n[verify]\ncommands = [\"true\"]\n";

    pub fn board(root: &Path) -> Board {
        Board::open_and_init(&board_db_path(root)).unwrap()
    }

    pub fn commit_and_verify(svc: &Service, slug: &str) {
        let detail = svc.build_show(Some(slug)).unwrap();
        let wt = PathBuf::from(&detail.build.worktree_path);
        fs::write(wt.join(format!("{slug}.txt")), "feature change\n").unwrap();
        run_git(&wt, &["add", "."]);
        run_git(&wt, &["commit", "-m", "implement feature"]);
        let receipt = svc.verify_build(Some(slug)).unwrap();
        assert!(receipt.clean && receipt.passed);
    }

    /// Repo with a parent integration build and one verified child targeting it.
    pub fn parent_child_repo() -> (TempDir, PathBuf) {
        let tmp = init_temp_repo("main");
        let root = tmp.path().to_path_buf();
        write_config(&root, VERIFY_TOML);
        let d = svc(&root, "director", None);
        d.init(false).unwrap();
        let tp = d.ticket_create("Parent", "Body", "ready", None).unwrap();
        let parent = d.build_start(&tp.id, Some("parent"), None).unwrap();
        let tc = d
            .ticket_create("Child", "Body", "ready", Some(&parent.branch))
            .unwrap();
        d.build_start(&tc.id, Some("child"), Some(&parent.branch))
            .unwrap();
        commit_and_verify(&d, "child");
        (tmp, root)
    }

    pub fn journal(root: &Path, slug: &str) -> BuildFinalization {
        let b = board(root);
        let build = b.get_build_by_slug(slug).unwrap().unwrap();
        b.get_build_finalization(&build.id).unwrap().unwrap()
    }

    pub fn count_msgs(root: &Path, channel: &str, needle: &str) -> usize {
        svc(root, "director", None)
            .msg_read(channel, None, None, 500)
            .unwrap()
            .iter()
            .filter(|m| m.body.contains(needle))
            .count()
    }

    pub fn crash_at(point: FinalizePoint) -> FinalizeHooks {
        Arc::new(move |p: &FinalizePoint| {
            if *p == point {
                anyhow::bail!("injected crash at {}", p.name());
            }
            Ok(())
        })
    }

    pub fn insert_supervisor_lease(root: &Path, holder: &str) {
        board(root)
            .conn()
            .execute(
                "INSERT OR REPLACE INTO leases (resource, holder, expires_at, acquired_at)
                 VALUES ('supervisor', ?1, '9999-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00')",
                [holder],
            )
            .unwrap();
    }

    pub fn insert_open_turn(root: &Path, build_slug: &str, turn_id: &str, holder: Option<&str>) {
        let b = board(root);
        let build = b.get_build_by_slug(build_slug).unwrap().unwrap();
        b.conn()
            .execute(
                "INSERT INTO turn_runs (id, actor, build_id, runner, started_at, transcript_path, supervisor_holder)
                 VALUES (?1, ?2, ?3, 'cmd:true', '2026-01-01T00:00:00+00:00', 'runs/x.log', ?4)",
                rusqlite::params![turn_id, format!("coder:{build_slug}"), build.id, holder],
            )
            .unwrap();
    }

    pub fn end_turn(root: &Path, turn_id: &str) {
        board(root)
            .conn()
            .execute(
                "UPDATE turn_runs SET ended_at = '2026-01-01T00:01:00+00:00', outcome = 'succeeded' WHERE id = ?1",
                [turn_id],
            )
            .unwrap();
    }
}

use finalize_support::*;

fn run_cli_finalization(root: &Path, slug: &str) -> autobuild::finalize::FinalizeOutcome {
    use autobuild::finalize::{CliGate, FinalizeCtx, FinalizeEnv, run_finalization};
    let cfg = autobuild::config::Config::load(root).unwrap();
    let gate = CliGate;
    let ctx = FinalizeCtx::cli(&gate);
    let mut b = board(root);
    run_finalization(
        &mut b,
        FinalizeEnv {
            repo_root: root,
            config: &cfg,
        },
        slug,
        &ctx,
    )
    .unwrap()
}

fn run_supervisor_pass(root: &Path, holder: &str) -> usize {
    use autobuild::supervisor::finalizer::finalizer_pass;
    use autobuild::supervisor::lifecycle::WorkerRegistry;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    let cfg = autobuild::config::Config::load(root).unwrap();
    insert_supervisor_lease(root, holder);
    let stop = Arc::new(AtomicBool::new(false));
    finalizer_pass(
        root,
        &cfg,
        holder,
        &WorkerRegistry::new(),
        &stop,
        &|_line: String| {},
    )
    .unwrap()
}

/// `merge_approve` through `finalize_merged_build` with an injected hook.
fn merge_with_hooks(
    root: &Path,
    slug: &str,
    hooks: Option<autobuild::finalize::FinalizeHooks>,
) -> anyhow::Result<autobuild::service::MergeApproveResponse> {
    svc(root, "director", None).merge_approve_with_hooks(slug, None, false, hooks)
}

#[test]
fn finalize_commit_is_idempotent_and_drains_work() {
    use autobuild::board::finalize::{CommitOutcome, FinalizeCommit};
    use autobuild::board::forge::Guarded;

    let (_tmp, root) = repo_with_build("feat");
    let mut b = board(&root);
    let build = b.get_build_by_slug("feat").unwrap().unwrap();
    b.post_message(
        "build-feat",
        None,
        "user",
        "@lead:feat please continue",
        &[],
    )
    .unwrap();
    assert!(b.acquire_lease("merge:main", "merge:feat", 300).unwrap());
    // A queued approval (A5) must survive the commit.
    b.record_merge_queued(&build.id, "director", "approvedsha")
        .unwrap();

    let commit = FinalizeCommit::local_merge(&build.id, "someone-else", "mergesha");
    let first = b.commit_build_finalization(None, &commit).unwrap();
    let Guarded::Done(CommitOutcome::Committed {
        build: merged,
        journal,
        ..
    }) = first
    else {
        panic!("expected Committed, got {first:?}");
    };
    assert_eq!(merged.status, "merged");
    assert_eq!(merged.head_sha.as_deref(), Some("mergesha"));
    assert_eq!(merged.merge_approved_by.as_deref(), Some("director"));
    assert_eq!(merged.merge_approved_sha.as_deref(), Some("approvedsha"));
    assert_eq!(journal.cleanup_state, "pending");
    assert_eq!(journal.ticket_state, "not_applicable");
    assert_eq!(journal.refresh_state, "not_applicable");
    assert_eq!(journal.parent_state, "not_applicable");
    assert_eq!(journal.intake_state, "not_applicable");
    assert_eq!(journal.notices_state, "pending");
    assert!(b.get_active_lease("merge:main").unwrap().is_none());
    let pending_wakes: i64 = b
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM wakes WHERE target = 'lead:feat' AND status IN ('pending','running')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(pending_wakes, 0);

    let msgs_before: i64 = b
        .conn()
        .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
        .unwrap();
    let second = b.commit_build_finalization(None, &commit).unwrap();
    assert!(matches!(
        second,
        Guarded::Done(CommitOutcome::AlreadyMerged {
            journal: Some(_),
            ..
        })
    ));
    let msgs_after: i64 = b
        .conn()
        .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
        .unwrap();
    assert_eq!(msgs_before, msgs_after);
}

#[test]
fn finalize_resumes_after_crash_at_every_point_exactly_once() {
    use autobuild::board::finalize::FinalizeStep;
    use autobuild::finalize::FinalizePoint;

    let points = [
        FinalizePoint::AfterCommit,
        FinalizePoint::AfterStep(FinalizeStep::Cleanup),
        FinalizePoint::AfterStep(FinalizeStep::Parent),
        FinalizePoint::BeforeStep(FinalizeStep::Notices),
    ];
    for (i, point) in points.into_iter().enumerate() {
        let (_tmp, root) = parent_child_repo();
        let child_wt = PathBuf::from(
            board(&root)
                .get_build_by_slug("child")
                .unwrap()
                .unwrap()
                .worktree_path,
        );
        let err = merge_with_hooks(&root, "child", Some(crash_at(point.clone())))
            .expect_err("injected crash must surface");
        assert!(format!("{err:#}").contains("injected crash"), "{err:#}");
        assert_eq!(
            board(&root)
                .get_build_by_slug("child")
                .unwrap()
                .unwrap()
                .status,
            "merged"
        );
        assert!(!journal(&root, "child").is_complete());

        // Resume: alternate between a CLI retry and a supervisor pass; then run both again.
        if i % 2 == 0 {
            let out = run_cli_finalization(&root, "child");
            assert!(out.finalization_complete, "{point:?}: {:?}", out.status);
        } else {
            assert_eq!(run_supervisor_pass(&root, "sup-test"), 1, "{point:?}");
        }
        run_cli_finalization(&root, "child");
        run_supervisor_pass(&root, "sup-test");

        let j = journal(&root, "child");
        assert!(j.is_complete(), "{point:?}: {j:?}");
        assert!(!child_wt.exists(), "{point:?}: worktree must be gone");
        assert_eq!(
            count_msgs(&root, "build-parent", "Child build `child` merged"),
            1,
            "{point:?}: parent wake exactly once"
        );
        assert_eq!(
            count_msgs(&root, "merges", "Merged `child`"),
            1,
            "{point:?}: #merges notice exactly once"
        );
        assert_eq!(
            count_msgs(&root, "build-child", "Merged `child`"),
            1,
            "{point:?}: #build notice exactly once"
        );
    }
}

#[test]
fn finalize_durable_inputs_survive_crash_after_commit() {
    use autobuild::finalize::FinalizePoint;

    for leased_before_resume in [false, true] {
        let tmp = init_temp_repo("main");
        let root = tmp.path().to_path_buf();
        write_config(&root, VERIFY_TOML);
        let d = svc(&root, "director", None);
        d.init(false).unwrap();
        let tp = d.ticket_create("Parent", "Body", "ready", None).unwrap();
        let parent = d.build_start(&tp.id, Some("parent"), None).unwrap();
        let tc = d
            .ticket_create("Child", "Body", "ready", Some(&parent.branch))
            .unwrap();
        d.build_start(&tc.id, Some("child"), Some(&parent.branch))
            .unwrap();
        // T-dep is blocked only by the parent's ticket and otherwise ready-eligible.
        let dep = d.ticket_create("Dep", "Body", "ready", None).unwrap();
        d.ticket_block(&dep.id, &tp.id).unwrap();
        let wt = PathBuf::from(&parent.worktree_path);
        fs::write(wt.join("p.txt"), "x\n").unwrap();
        run_git(&wt, &["add", "."]);
        run_git(&wt, &["commit", "-m", "parent"]);
        let intake_before = count_msgs(&root, "intake", &dep.id);

        let err = svc(&root, "director", None)
            .merge_approve_with_hooks(
                "parent",
                Some("flaky"),
                true,
                Some(crash_at(FinalizePoint::AfterCommit)),
            )
            .unwrap_err();
        assert!(format!("{err:#}").contains("injected crash"));
        let j = journal(&root, "parent");
        assert_eq!(j.owed_intake, vec![dep.id.clone()]);
        assert_eq!(j.intake_state, "pending");
        assert_eq!(j.approval.waived_reason.as_deref(), Some("flaky"));
        assert_eq!(
            j.approval.allow_active_children.as_ref().unwrap().remaining,
            vec!["child".to_string()]
        );
        // The false→true flip already committed: recomputing would find nothing.
        assert!(
            board(&root)
                .get_ticket(&dep.id)
                .unwrap()
                .unwrap()
                .blockers_resolved
        );
        if leased_before_resume {
            svc(&root, "director", None)
                .build_start(&dep.id, Some("dep"), None)
                .unwrap();
        }

        // Resume twice: a CLI retry, then a supervisor pass.
        let resumed = svc(&root, "director", None)
            .merge_approve("parent", None, false)
            .unwrap();
        assert!(resumed.resumed);
        assert_eq!(resumed.waived_reason.as_deref(), Some("flaky"));
        assert_eq!(run_supervisor_pass(&root, "sup-x"), 0);

        let expected_intake = if leased_before_resume { 0 } else { 1 };
        assert_eq!(
            count_msgs(&root, "intake", &dep.id) - intake_before,
            expected_intake
        );
        let notice = "(verify waived by `director`: flaky) (merged with `--allow-active-children` by `director`; remaining active children: child)";
        assert_eq!(count_msgs(&root, "merges", notice), 1);
        let j = journal(&root, "parent");
        assert_eq!(j.intake_state, "done");
        assert!(j.is_complete());
    }
}

#[test]
fn finalize_ticket_retry_and_failure_warning() {
    let ticket_script =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_ticket_adapter.py");
    for (fails, expect_failed) in [(2, false), (5, true)] {
        let tmp = init_temp_repo("main");
        let root = tmp.path().to_path_buf();
        let state = root.join("tickets.json");
        let cmd = |extra: &[&str]| {
            let mut v = vec![
                "python3".to_string(),
                ticket_script.display().to_string(),
                "--state-file".to_string(),
                state.display().to_string(),
            ];
            v.extend(extra.iter().map(|s| s.to_string()));
            v
        };
        let cfg = |c: Vec<String>| {
            format!(
                "base_branch = \"main\"\n[tickets]\nsource = \"command\"\ncommand = {}\n[verify]\ncommands = [\"true\"]\n",
                toml_string_array(&c)
            )
        };
        write_config(&root, &cfg(cmd(&[])));
        let d = svc(&root, "director", None);
        d.init(false).unwrap();
        let t = d.ticket_create("Feature", "Spec", "ready", None).unwrap();
        d.build_start(&t.id, Some("ext"), None).unwrap();
        commit_and_verify(&d, "ext");
        let fail_arg = fails.to_string();
        write_config(&root, &cfg(cmd(&["--fail-update-count", &fail_arg])));
        let res = svc(&root, "director", None)
            .merge_approve("ext", None, false)
            .unwrap();
        let j = journal(&root, "ext");
        let state_json: Value = serde_json::from_str(&fs::read_to_string(&state).unwrap()).unwrap();
        let upstream = state_json["tickets"][&t.id]["status"].clone();
        if expect_failed {
            assert_eq!(j.ticket_state, "failed");
            assert_eq!(j.ticket_attempts, 3);
            assert_eq!(res.warnings.len(), 1);
            assert_eq!(
                count_msgs(&root, "merges", "to `done` failed"),
                1,
                "exactly one #merges warning"
            );
        } else {
            assert_eq!(j.ticket_state, "done");
            assert!(res.warnings.is_empty());
            assert_eq!(upstream, "done");
            assert_eq!(count_msgs(&root, "merges", "to `done` failed"), 0);
        }
        assert!(j.is_complete());
    }
}

#[test]
fn finalize_defers_cleanup_while_a_turn_is_open() {
    let (_tmp, root) = repo_with_build("feat");
    let d = svc(&root, "director", None);
    commit_and_verify(&d, "feat");
    insert_open_turn(&root, "feat", "trn_open1", Some("sup-other"));
    let wt = PathBuf::from(&d.build_show(Some("feat")).unwrap().build.worktree_path);

    let res = d.merge_approve("feat", None, false).unwrap();
    assert!(res.cleanup_deferred);
    assert!(wt.exists(), "worktree must survive an open turn");
    assert_eq!(
        count_msgs(&root, "merges", "cleanup deferred: turn `trn_open1`"),
        1
    );
    assert_eq!(journal(&root, "feat").notices_state, "deferred_posted");

    // A supervisor pass with a foreign-held turn defers and takes no action.
    run_supervisor_pass(&root, "sup-mine");
    assert!(wt.exists());

    end_turn(&root, "trn_open1");
    let out = run_cli_finalization(&root, "feat");
    assert!(out.finalization_complete);
    assert!(!wt.exists());
    assert_eq!(
        count_msgs(
            &root,
            "build-feat",
            "Cleanup for `feat`: worktree and branch removed"
        ),
        1
    );
    assert_eq!(count_msgs(&root, "merges", "Merged `feat`"), 1);
}

#[test]
fn finalize_cleanup_warning_is_rendered_not_claimed_removed() {
    let (_tmp, root) = repo_with_build("feat");
    let d = svc(&root, "director", None);
    commit_and_verify(&d, "feat");
    let build = d.build_show(Some("feat")).unwrap().build;
    // Make `git branch -D` fail: the branch stays checked out in a scratch worktree.
    let scratch_dir = TempDir::new().unwrap();
    let scratch = scratch_dir.path().join("scratch-wt");
    let wt = PathBuf::from(&build.worktree_path);
    run_git(&wt, &["checkout", "--detach"]);
    run_git(
        &root,
        &["worktree", "add", scratch.to_str().unwrap(), &build.branch],
    );

    d.merge_approve("feat", None, false).unwrap();
    let j = journal(&root, "feat");
    assert!(
        j.cleanup_result.as_deref().unwrap().starts_with("warn:"),
        "{j:?}"
    );
    assert_eq!(count_msgs(&root, "merges", "finished with warnings"), 1);
    assert_eq!(
        count_msgs(&root, "merges", "worktree and branch removed"),
        0
    );
    let out = run_cli_finalization(&root, "feat");
    assert!(matches!(
        out.cleanup,
        Some(autobuild::finalize::CleanupReport::Failed { .. })
    ));
}

#[test]
fn finalize_refuses_launch_and_retires_claimed_lead_wakes() {
    use autobuild::board::finalize::FinalizeCommit;
    use autobuild::board::lifecycle::{LaunchRefusal, LaunchSpec};

    let (_tmp, root) = repo_with_build("feat");
    let mut b = board(&root);
    let build = b.get_build_by_slug("feat").unwrap().unwrap();
    b.post_message("build-feat", None, "user", "@lead:feat go", &[])
        .unwrap();
    assert!(b.acquire_lease("turn:lead:feat", "sup:lead1", 300).unwrap());
    let claimed = b.claim_wakes_for_target("lead:feat").unwrap();
    assert!(!claimed.is_empty());
    let ids: Vec<i64> = claimed.iter().map(|w| w.id).collect();

    b.commit_build_finalization(
        None,
        &FinalizeCommit::local_merge(&build.id, "director", "sha"),
    )
    .unwrap();
    for id in &ids {
        let status: String = b
            .conn()
            .query_row("SELECT status FROM wakes WHERE id = ?1", [id], |r| r.get(0))
            .unwrap();
        assert_eq!(
            status, "done",
            "the commit drain retires running unstamped wakes"
        );
    }

    let spec = LaunchSpec {
        turn_id: "trn_refused",
        actor: "lead:feat",
        build_id: Some(&build.id),
        runner: "cmd:true",
        model: None,
        transcript_path: "runs/trn_refused.log",
        supervisor_holder: None,
        lease_holder: Some("sup:lead1"),
        resumed_from_turn_id: None,
        runner_session_id: None,
        session_source: None,
        prompt_delivery: None,
        claimed_wake_ids: &ids,
        specialist: None,
        resume: None,
        capture: None,
        review_turns_interval: 0,
    };
    assert_eq!(
        b.launch_turn_captured(&spec).unwrap().err(),
        Some(LaunchRefusal::BuildFinished)
    );
    assert!(b.get_turn_run("trn_refused").unwrap().is_none());
    let released = b
        .release_unlaunched_lead_wakes(&ids, &build.id, "turn:lead:feat", "sup:lead1")
        .unwrap();
    assert_eq!((released.requeued, released.retired), (0, 0));
    assert!(b.get_active_lease("turn:lead:feat").unwrap().is_none());

    // retired = 1: a running unstamped wake the drain did not see.
    b.conn()
        .execute(
            "INSERT INTO wakes (target, reason, status, created_at) VALUES ('lead:feat', 'mention', 'running', '2026-01-01T00:00:00+00:00')",
            [],
        )
        .unwrap();
    let late = b.conn().last_insert_rowid();
    assert!(b.acquire_lease("turn:lead:feat", "sup:lead2", 300).unwrap());
    let released = b
        .release_unlaunched_lead_wakes(&[late], &build.id, "turn:lead:feat", "sup:lead2")
        .unwrap();
    assert_eq!((released.requeued, released.retired), (0, 1));
    assert!(b.get_active_lease("turn:lead:feat").unwrap().is_none());

    // Control: an active build requeues.
    let (_tmp2, root2) = repo_with_build("live");
    let mut b2 = board(&root2);
    let live = b2.get_build_by_slug("live").unwrap().unwrap();
    b2.post_message("build-live", None, "user", "@lead:live go", &[])
        .unwrap();
    let ids2: Vec<i64> = b2
        .claim_wakes_for_target("lead:live")
        .unwrap()
        .iter()
        .map(|w| w.id)
        .collect();
    let released = b2
        .release_unlaunched_lead_wakes(&ids2, &live.id, "turn:lead:live", "x")
        .unwrap();
    assert_eq!((released.requeued, released.retired), (ids2.len(), 0));
}

#[test]
fn finalize_is_fenced_by_supervisor_ownership() {
    use autobuild::board::finalize::FinalizeStep;
    use autobuild::finalize::{
        CliGate, FinalizeCtx, FinalizeEnv, FinalizePoint, RunStatus, run_finalization,
    };
    use std::sync::Arc;

    for point in [
        FinalizePoint::BeforeStep(FinalizeStep::Cleanup),
        FinalizePoint::BeforeDestructiveGit(FinalizeStep::Cleanup),
    ] {
        let (_tmp, root) = repo_with_build("feat");
        let d = svc(&root, "director", None);
        commit_and_verify(&d, "feat");
        let wt = PathBuf::from(&d.build_show(Some("feat")).unwrap().build.worktree_path);
        // Commit through the CLI with a crash right after the commit: the journal is pending.
        merge_with_hooks(&root, "feat", Some(crash_at(FinalizePoint::AfterCommit))).unwrap_err();
        insert_supervisor_lease(&root, "sup-A");
        let root_c = root.clone();
        let swap_at = point.clone();
        let swap: autobuild::finalize::FinalizeHooks = Arc::new(move |p: &FinalizePoint| {
            if *p == swap_at {
                insert_supervisor_lease(&root_c, "sup-B");
            }
            Ok(())
        });
        let cfg = autobuild::config::Config::load(&root).unwrap();
        let gate = CliGate;
        let ctx = FinalizeCtx {
            guard: Some("sup-A".into()),
            claimant: autobuild::finalize::Claimant::Supervisor {
                holder: "sup-A".into(),
            },
            cleaner: &gate,
            stop: None,
            hooks: Some(swap),
            respect_backoff: false,
            ticket_inline_retries: false,
        };
        let mut b = board(&root);
        let out = run_finalization(
            &mut b,
            FinalizeEnv {
                repo_root: &root,
                config: &cfg,
            },
            "feat",
            &ctx,
        )
        .unwrap();
        assert_eq!(out.status, RunStatus::Fenced);
        assert!(wt.exists(), "no destructive git after losing ownership");
        let j = journal(&root, "feat");
        assert_eq!(j.cleanup_state, "pending");
        assert_eq!(j.notices_state, "pending");
        assert_eq!(count_msgs(&root, "merges", "Merged `feat`"), 0);

        // A fresh owner completes the journal.
        assert_eq!(run_supervisor_pass(&root, "sup-B"), 1);
        assert!(!wt.exists());
        assert!(journal(&root, "feat").is_complete());
    }

    // A guarded commit with a foreign lease leaves the build active.
    let (_tmp, root) = repo_with_build("guarded");
    insert_supervisor_lease(&root, "sup-foreign");
    let mut b = board(&root);
    let build = b.get_build_by_slug("guarded").unwrap().unwrap();
    let r = b
        .commit_build_finalization(
            Some("sup-mine"),
            &autobuild::board::finalize::FinalizeCommit::local_merge(&build.id, "director", "s"),
        )
        .unwrap();
    assert!(r.is_fenced());
    assert_ne!(
        b.get_build_by_slug("guarded").unwrap().unwrap().status,
        "merged"
    );
}

#[test]
fn worker_registry_preempt_tombstones_and_cap() {
    use autobuild::runner::{CancelReason, TurnCancel};
    use autobuild::supervisor::lifecycle::{
        PREEMPT_TOMBSTONE_CAP, PreemptOutcome, WorkerKind, WorkerRegistry,
    };

    let reg = WorkerRegistry::new();
    // Registered ⇒ cancelled immediately.
    let live = TurnCancel::new();
    let _g = reg.register("live", live.clone(), WorkerKind::Specialist);
    assert_eq!(
        reg.preempt("live", CancelReason::BuildFinalized),
        PreemptOutcome::Cancelled
    );
    assert_eq!(
        live.requested().map(|c| c.reason),
        Some(CancelReason::BuildFinalized)
    );

    // Unregistered ⇒ tombstone; a later register is cancelled at once.
    assert_eq!(
        reg.preempt("late", CancelReason::BuildFinalized),
        PreemptOutcome::Tombstoned
    );
    let late = TurnCancel::new();
    let _g2 = reg.register("late", late.clone(), WorkerKind::Specialist);
    assert_eq!(
        late.requested().map(|c| c.reason),
        Some(CancelReason::BuildFinalized)
    );
    assert!(reg.tombstones().is_empty());

    // At the cap nothing is evicted; once a tombstone is dropped the retry succeeds.
    for i in 0..PREEMPT_TOMBSTONE_CAP {
        assert_eq!(
            reg.preempt(&format!("t{i}"), CancelReason::BuildFinalized),
            PreemptOutcome::Tombstoned
        );
    }
    assert_eq!(
        reg.preempt("overflow", CancelReason::BuildFinalized),
        PreemptOutcome::Full
    );
    assert_eq!(reg.tombstones().len(), PREEMPT_TOMBSTONE_CAP);
    assert!(reg.drop_tombstone("t0"));
    assert_eq!(
        reg.preempt("overflow", CancelReason::BuildFinalized),
        PreemptOutcome::Tombstoned
    );
}

// --- Phase 6: ab merge approve (forge path) + ab merge complete ---

/// A verified build `feat` with PR #42 linked and seeded in the fake forge state at the
/// verified HEAD. Returns (tmp, root, state, trace, head).
fn forge_build_with_pr(extra: &[&str]) -> (TempDir, PathBuf, PathBuf, PathBuf, String) {
    let tmp = init_temp_repo("main");
    let root = tmp.path().to_path_buf();
    let state = root.join("forge-state.json");
    let trace = root.join("forge-trace.jsonl");
    write_config(&root, &forge_config(&forge_cmd(&state, &trace, extra)));
    let d = svc(&root, "director", None);
    d.init(false).unwrap();
    let t = d.ticket_create("Feature", "Body", "ready", None).unwrap();
    d.build_start(&t.id, Some("feat"), None).unwrap();
    commit_and_verify(&d, "feat");
    let build = d.build_show(Some("feat")).unwrap().build;
    let head = run_git(Path::new(&build.worktree_path), &["rev-parse", "HEAD"]);
    seed_pr(&state, 42, &build.branch, &head);
    d.build_update_detailed(
        Some("feat"),
        None,
        None,
        None,
        None,
        Some(PrLinkArg::Set {
            url: Some("https://forge.example/o/r/pull/42".into()),
            number: Some(42),
        }),
    )
    .unwrap();
    (tmp, root, state, trace, head)
}

fn approve_opts(
    method: Option<&str>,
    auto: bool,
    local: bool,
) -> autobuild::service::MergeApproveOptions {
    autobuild::service::MergeApproveOptions {
        method: method.map(str::to_string),
        auto,
        local,
        ..Default::default()
    }
}

/// F5.
#[test]
fn merge_approve_via_pr_merge_finalizes() {
    let (_tmp, root, _state, trace, head) = forge_build_with_pr(&[]);
    let d = svc(&root, "director", None);
    let wt = PathBuf::from(&d.build_show(Some("feat")).unwrap().build.worktree_path);
    let main_before = run_git(&root, &["rev-parse", "main"]);

    let res = d
        .merge_approve_with("feat", &approve_opts(Some("squash"), false, false))
        .unwrap();
    assert_eq!(res.path, "forge");
    assert_eq!(res.outcome, "merged");
    assert_eq!(res.pr_number, Some(42));
    assert_eq!(res.merged_sha_kind.as_deref(), Some("forge_merge_commit"));
    let merges = traced_requests(&trace, "pr.merge");
    assert_eq!(merges.len(), 1);
    let p = &merges[0]["params"];
    assert_eq!(p["head_sha"], head.as_str());
    assert_eq!(p["delete_branch"], true);
    assert_eq!(p["method"], "squash");

    let b = board(&root);
    let build = b.get_build_by_slug("feat").unwrap().unwrap();
    assert_eq!(build.status, "merged");
    assert_eq!(build.pr_state.as_deref(), Some("merged"));
    assert!(!wt.exists());
    assert_eq!(
        b.get_ticket(build.ticket_id.as_deref().unwrap())
            .unwrap()
            .unwrap()
            .status,
        "done"
    );
    assert!(b.get_active_lease("merge:main").unwrap().is_none());
    assert!(
        b.get_active_lease(&format!("ticket:{}", build.ticket_id.unwrap()))
            .unwrap()
            .is_none()
    );
    assert_eq!(count_msgs(&root, "merges", "Merged `feat` (PR #42)"), 1);
    assert_eq!(count_msgs(&root, "build-feat", "Merged `feat` (PR #42)"), 1);
    assert_eq!(
        run_git(&root, &["rev-parse", "main"]),
        main_before,
        "ab must not git-merge the local target on the forge path"
    );
}

/// F6.
#[test]
fn merge_approve_sha_mismatch_fails_cleanly() {
    let (_tmp, root, state, _trace, head) = forge_build_with_pr(&[]);
    seed_pr(&state, 42, "ab/feat", "0123456789abcdef");
    let d = svc(&root, "director", None);
    let err = d
        .merge_approve_with("feat", &approve_opts(None, false, false))
        .unwrap_err();
    let text = format!("{err:#}");
    assert!(text.contains("git push --force-with-lease"), "{text}");
    assert!(text.contains("0123456"), "{text}");
    let b = board(&root);
    let build = b.get_build_by_slug("feat").unwrap().unwrap();
    assert_ne!(build.status, "merged");
    assert!(Path::new(&build.worktree_path).exists());
    assert!(b.get_active_lease("merge:main").unwrap().is_none());

    seed_pr(&state, 42, "ab/feat", &head);
    let res = d
        .merge_approve_with("feat", &approve_opts(None, false, false))
        .unwrap();
    assert_eq!(res.outcome, "merged");
}

/// F8.
#[test]
fn merge_approve_local_fallback_and_no_pr_child() {
    let (_tmp, root, _state, trace, _head) =
        forge_build_with_pr(&["--fail-method", "pr.merge", "--fail-code", "-32006"]);
    let d = svc(&root, "director", None);
    let err = d
        .merge_approve_with("feat", &approve_opts(None, false, false))
        .unwrap_err();
    assert!(format!("{err:#}").contains("--local"), "{err:#}");
    assert!(
        board(&root)
            .get_active_lease("merge:main")
            .unwrap()
            .is_none()
    );

    let spawns_before = traced_requests(&trace, "initialize").len();
    let res = d
        .merge_approve_with("feat", &approve_opts(None, false, true))
        .unwrap();
    assert_eq!(res.path, "local");
    assert_eq!(res.outcome, "merged");
    assert_eq!(
        traced_requests(&trace, "initialize").len(),
        spawns_before,
        "--local must not spawn the forge adapter"
    );
    assert_eq!(
        run_git(&root, &["rev-parse", "main"]),
        res.merged_sha.clone().unwrap()
    );

    // A build without a linked PR takes the local path implicitly (and warns about --method).
    let t = d.ticket_create("Other", "Body", "ready", None).unwrap();
    d.build_start(&t.id, Some("nopr"), None).unwrap();
    commit_and_verify(&d, "nopr");
    let res = d
        .merge_approve_with("nopr", &approve_opts(Some("squash"), false, false))
        .unwrap();
    assert_eq!(res.path, "local");
    assert!(
        res.warnings
            .iter()
            .any(|w| w.contains("`--method/--auto` ignored: local merge path"))
    );

    let out = ab_cmd(&root)
        .args(["merge", "approve", "feat", "--local", "--auto"])
        .env("AB_ACTOR", "director")
        .output()
        .unwrap();
    assert!(!out.status.success());
}

/// F12.
#[test]
fn merge_complete_confirms_via_pr_get_or_force() {
    let (_tmp, root, state, _trace, _head) = forge_build_with_pr(&[]);
    let d = svc(&root, "director", None);
    let err = d.merge_complete("feat", false).unwrap_err();
    assert!(
        format!("{err:#}").contains("PR #42 is `open`, not merged"),
        "{err:#}"
    );

    // Merge it upstream in the fake state.
    let mut data: Value = serde_json::from_str(&fs::read_to_string(&state).unwrap()).unwrap();
    data["prs"]["42"]["merged"] = json!(true);
    data["prs"]["42"]["state"] = json!("merged");
    data["prs"]["42"]["merge_commit_sha"] = json!("feedfacefeedface");
    fs::write(&state, data.to_string()).unwrap();

    // A non-director actor is refused.
    assert!(
        svc(&root, "coder:feat", Some("feat"))
            .merge_complete("feat", false)
            .is_err()
    );
    let res = d.merge_complete("feat", false).unwrap();
    assert!(!res.already_finalized);
    assert!(res.finalization_complete);
    assert_eq!(res.merged_sha.as_deref(), Some("feedfacefeedface"));
    assert_eq!(res.merged_sha_kind.as_deref(), Some("forge_merge_commit"));
    let again = d.merge_complete("feat", false).unwrap();
    assert!(again.already_finalized);

    // provider = local: refused without --force; --force finalizes with an unknown SHA.
    let (_tmp2, root2) = repo_with_build("loc");
    let d2 = svc(&root2, "director", None);
    let err = d2.merge_complete("loc", false).unwrap_err();
    assert!(format!("{err:#}").contains("pass `--force`"), "{err:#}");
    let head_before = board(&root2)
        .get_build_by_slug("loc")
        .unwrap()
        .unwrap()
        .head_sha;
    let res = d2.merge_complete("loc", true).unwrap();
    assert_eq!(res.merged_sha, None);
    assert_eq!(res.merged_sha_kind.as_deref(), Some("forced"));
    let b = board(&root2).get_build_by_slug("loc").unwrap().unwrap();
    assert_eq!(b.status, "merged");
    assert_eq!(b.head_sha, head_before, "--force keeps builds.head_sha");
}

/// F19.
#[test]
fn finalization_resumes_after_crash_between_effects() {
    for (i, point) in [
        "after_commit",
        "after_cleanup",
        "after_parent",
        "before_notices",
    ]
    .into_iter()
    .enumerate()
    {
        let (_tmp, root) = parent_child_repo();
        let wt = PathBuf::from(
            board(&root)
                .get_build_by_slug("child")
                .unwrap()
                .unwrap()
                .worktree_path,
        );
        let out = ab_cmd(&root)
            .args(["merge", "complete", "child", "--force"])
            .env("AB_ACTOR", "director")
            .env("AB_TEST_FINALIZE_ABORT_AT", point)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{point}: CLI must crash");
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(
                out.status.signal(),
                Some(9),
                "{point}: test-induced crashes use SIGKILL, never abort/SIGABRT"
            );
        }
        assert_eq!(
            board(&root)
                .get_build_by_slug("child")
                .unwrap()
                .unwrap()
                .status,
            "merged",
            "{point}"
        );
        board(&root)
            .expire_lease_for_tests("finalize:child")
            .unwrap();

        if i % 2 == 0 {
            // `ab up` startup (in-process supervisor) completes the journal.
            let cfg = autobuild::config::Config::load(&root).unwrap();
            let mut sup = autobuild::supervisor::Supervisor::new(root.clone(), cfg);
            sup.startup().unwrap();
        } else {
            let res = svc(&root, "director", None)
                .merge_complete("child", false)
                .unwrap();
            assert!(res.resumed, "{point}");
            assert!(res.finalization_complete, "{point}");
        }
        assert!(journal(&root, "child").is_complete(), "{point}");
        assert!(!wt.exists(), "{point}");
        assert_eq!(
            count_msgs(&root, "build-parent", "Child `child` merged"),
            1,
            "{point}"
        );
        assert_eq!(count_msgs(&root, "merges", "Marked `child`"), 1, "{point}");
        assert_eq!(
            count_msgs(&root, "build-child", "Marked `child`"),
            1,
            "{point}"
        );
    }
}

/// F25.
#[test]
fn merge_approve_refuses_held_turns_including_parent() {
    let (_tmp, root) = parent_child_repo();
    let d = svc(&root, "director", None);
    insert_open_turn(&root, "child", "trn_held_child", Some("sup|dead"));
    board(&root)
        .conn()
        .execute(
            "UPDATE turn_runs SET reconcile_hold = 'unverifiable' WHERE id = 'trn_held_child'",
            [],
        )
        .unwrap();
    let err = d.merge_approve("child", None, false).unwrap_err();
    let text = format!("{err:#}");
    assert!(
        text.contains("unreconciled orphaned turn trn_held_child"),
        "{text}"
    );
    assert!(text.contains("ab build reconcile"), "{text}");

    // Held turn on the active parent whose branch is the target.
    board(&root)
        .conn()
        .execute(
            "UPDATE turn_runs SET ended_at = '2026-01-01T00:02:00+00:00' WHERE id = 'trn_held_child'",
            [],
        )
        .unwrap();
    insert_open_turn(&root, "parent", "trn_held_parent", Some("sup|dead"));
    board(&root)
        .conn()
        .execute(
            "UPDATE turn_runs SET reconcile_hold = 'unverifiable' WHERE id = 'trn_held_parent'",
            [],
        )
        .unwrap();
    let err = d.merge_approve("child", None, false).unwrap_err();
    assert!(format!("{err:#}").contains("trn_held_parent"), "{err:#}");

    // `merge complete --force` does not refuse; cleanup defers on the held child turn.
    insert_open_turn(&root, "child", "trn_held2", Some("sup|dead"));
    board(&root)
        .conn()
        .execute(
            "UPDATE turn_runs SET reconcile_hold = 'unverifiable' WHERE id = 'trn_held2'",
            [],
        )
        .unwrap();
    let res = d.merge_complete("child", true).unwrap();
    assert!(res.cleanup_deferred);
    assert_eq!(
        board(&root)
            .get_build_by_slug("child")
            .unwrap()
            .unwrap()
            .status,
        "merged"
    );
}

// --- Phase 7: supervisor forge watch + routing ---

struct RunningSupervisor {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl RunningSupervisor {
    fn start(root: &Path) -> Self {
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let root = root.to_path_buf();
        let handle = thread::spawn(move || {
            let cfg = autobuild::config::Config::load(&root).unwrap();
            let mut sup = autobuild::supervisor::Supervisor::new(root.clone(), cfg);
            sup.set_watch_backoff_for_tests(
                Duration::from_millis(50),
                Duration::from_millis(400),
                Duration::from_secs(2),
            );
            let _ = sup.run_until_shutdown(flag);
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for RunningSupervisor {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Forge config with an events file plus a no-op `cmd:` runner and interactive Director.
fn forge_supervised_config(root: &Path, extra: &[&str]) -> PathBuf {
    let events = root.join("forge-events.jsonl");
    let cursor = root.join("forge-events.cursor");
    let state = root.join("forge-state.json");
    let trace = root.join("forge-trace.jsonl");
    let runner = root.join("noop.sh");
    fs::write(&runner, "#!/bin/sh\nexit 0\n").unwrap();
    run_cmd_chmod(&runner);
    let mut args = vec![
        "--events-file",
        events.to_str().unwrap(),
        "--events-cursor-file",
        cursor.to_str().unwrap(),
    ];
    args.extend_from_slice(extra);
    let cmd = forge_cmd(&state, &trace, &args);
    write_config(
        root,
        &format!(
            "base_branch = \"main\"\n[director]\nmode = \"interactive\"\n[runtime]\npoll_interval_ms = 50\n[roles.default]\nrunner = \"cmd:{}\"\n[verify]\ncommands = [\"true\"]\n\n[forge]\nprovider = \"command\"\ncommand = {}\n",
            runner.display(),
            toml_string_array(&cmd)
        ),
    );
    events
}

fn run_cmd_chmod(p: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut perm = fs::metadata(p).unwrap().permissions();
    perm.set_mode(0o755);
    fs::set_permissions(p, perm).unwrap();
}

fn pr_merged_event(slug_branch: &str, sha: &str) -> Value {
    json!({"notify": "event.pr_merged", "params": {
        "branch": slug_branch, "target_branch": "main", "pr_number": 42,
        "pr_url": "https://forge.example/o/r/pull/42",
        "merge_commit_sha": sha, "merged_by": "octo@director"}})
}

/// F9.
#[test]
fn event_pr_merged_auto_finalizes_idempotently() {
    let (_tmp, root, _state, _trace, _head) = forge_build_with_pr(&[]);
    let events = forge_supervised_config(&root, &[]);
    let wt = PathBuf::from(
        &svc(&root, "director", None)
            .build_show(Some("feat"))
            .unwrap()
            .build
            .worktree_path,
    );
    let sup = RunningSupervisor::start(&root);
    append_jsonl(&events, &pr_merged_event("ab/feat", "abcabcabcabc"));
    assert!(wait_until(Duration::from_secs(20), || {
        board(&root)
            .get_build_by_slug("feat")
            .unwrap()
            .is_some_and(|b| b.status == "merged")
            && journal(&root, "feat").is_complete()
    }));
    assert!(!wt.exists());
    let b = board(&root).get_build_by_slug("feat").unwrap().unwrap();
    assert_eq!(b.merge_approved_by.as_deref(), Some("forge:octo＠director"));
    assert_eq!(count_msgs(&root, "merges", "Merged `feat` (PR #42)"), 1);
    let director_wakes: i64 = board(&root)
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM wakes WHERE target = 'director'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        director_wakes, 0,
        "informational notice must not wake the Director"
    );

    // Duplicates are silent; a sentinel diagnostic proves they were routed.
    append_jsonl(&events, &pr_merged_event("ab/feat", "abcabcabcabc"));
    append_jsonl(&events, &pr_merged_event("ab/feat", "abcabcabcabc"));
    append_jsonl(
        &events,
        &json!({"notify": "event.diagnostic", "params": {"level": "error", "code": "upstream_unreachable", "message": "sentinel"}}),
    );
    assert!(wait_until(Duration::from_secs(20), || count_msgs(
        &root,
        "escalations",
        "sentinel"
    ) == 1));
    drop(sup);
    assert_eq!(count_msgs(&root, "merges", "Merged `feat`"), 1);
    let res = svc(&root, "director", None)
        .merge_complete("feat", false)
        .unwrap();
    assert!(res.already_finalized);
}

/// F7.
#[test]
fn merge_approve_queued_then_event_pr_merged_finalizes() {
    let (_tmp, root, _state, _trace, _head) = forge_build_with_pr(&["--merge-mode", "queued"]);
    let res = svc(&root, "director", None)
        .merge_approve_with("feat", &approve_opts(None, true, false))
        .unwrap();
    assert_eq!(res.outcome, "queued");
    assert_eq!(res.merged_sha, None);
    let b = board(&root).get_build_by_slug("feat").unwrap().unwrap();
    assert_ne!(b.status, "merged");
    assert_eq!(b.merge_approved_by.as_deref(), Some("director"));
    assert!(
        board(&root)
            .get_active_lease("merge:main")
            .unwrap()
            .is_none()
    );

    let events = forge_supervised_config(&root, &["--merge-mode", "queued"]);
    let _sup = RunningSupervisor::start(&root);
    append_jsonl(&events, &pr_merged_event("ab/feat", "f00df00df00d"));
    assert!(wait_until(Duration::from_secs(20), || {
        journal_opt(&root, "feat").is_some_and(|j| j.is_complete())
    }));
    let b = board(&root).get_build_by_slug("feat").unwrap().unwrap();
    assert_eq!(b.status, "merged");
    assert_eq!(b.merge_approved_by.as_deref(), Some("director"));
    assert_eq!(count_msgs(&root, "merges", "Merged `feat` (PR #42)"), 1);
}

fn journal_opt(root: &Path, slug: &str) -> Option<autobuild::board::finalize::BuildFinalization> {
    let b = board(root);
    let build = b.get_build_by_slug(slug).ok()??;
    b.get_build_finalization(&build.id).ok()?
}
