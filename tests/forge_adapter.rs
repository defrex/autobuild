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
