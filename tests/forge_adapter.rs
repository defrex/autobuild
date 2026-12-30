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
    support::service_for_repo(root.to_path_buf(), actor.into(), build.map(str::to_string)).unwrap()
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
    // T-71: the PR sits inside the bracketed metadata (`| PR #42 open]`).
    assert!(text.contains("| PR #42 open]"), "{text}");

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

    let mut board = svc(&root, "user", None).open_board().unwrap();
    support::running_writer(&mut board, "feat", "coder");
    support::running_writer(&mut board, "feat", "reconciler");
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
    // Non-http URLs are rejected: only http(s) PR links are accepted.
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

/// `sh:` runners, so `ab init --validate` (now an `ab doctor` alias that fails on any error) does
/// not depend on which agent CLIs the host has on `PATH`.
const HERMETIC_RUNNERS: &str =
    "[director]\nrunner = \"sh:true\"\n\n[roles.default]\nrunner = \"sh:true\"\n";

/// [`forge_config`] plus [`HERMETIC_RUNNERS`].
fn hermetic_forge_config(cmd: &[String]) -> String {
    format!("{}\n{HERMETIC_RUNNERS}", forge_config(cmd))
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
        &hermetic_forge_config(&forge_cmd(&state, &trace, &["--name", "fake-gh"])),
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
        &hermetic_forge_config(&forge_cmd(&state, &trace, &["--validate-fail"])),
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
        &hermetic_forge_config(&forge_cmd(&state, &trace, &["--disable-caps", "validate"])),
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
        &hermetic_forge_config(&["/nonexistent/ab-forge-missing".to_string()]),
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
        &format!("base_branch = \"main\"\n[verify]\ncommands = [\"true\"]\n\n{HERMETIC_RUNNERS}"),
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
            include_merge_status: false,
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
            include_merge_status: false,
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
fn client_pr_create_creates_then_reuses() {
    use ab_forge_protocol::{PrCreateParams, PrState};
    use autobuild::forge::client::ForgeAdapterClient;

    let tmp = init_temp_repo("main");
    let root = tmp.path();
    let (cfg, state, trace) = forge_test_config(root, &[]);
    seed_pr(&state, 42, "ab/other", "aaaa");
    let client = ForgeAdapterClient::for_config(root, &cfg).unwrap();
    assert!(client.capabilities().unwrap().create_pr);

    let params = PrCreateParams {
        head: "ab/upgrade".into(),
        base: "main".into(),
        title: "Upgrade skills".into(),
        body: "Mechanical upgrade.".into(),
        draft: false,
    };
    let created = client.pr_create(&params).unwrap();
    assert_eq!(created.number, 43);
    assert_eq!(created.state, PrState::Open);
    assert!(!created.existing);
    assert!(!created.head_sha.is_empty());

    let again = client.pr_create(&params).unwrap();
    assert_eq!(again.number, created.number);
    assert_eq!(again.head_sha, created.head_sha);
    assert!(again.existing);

    // A draft for another base is a new PR.
    let draft = client
        .pr_create(&PrCreateParams {
            base: "release".into(),
            draft: true,
            ..params.clone()
        })
        .unwrap();
    assert_eq!(
        (draft.number, draft.state, draft.existing),
        (44, PrState::Draft, false)
    );

    let creates = traced_requests(&trace, "pr.create");
    assert_eq!(creates.len(), 3);
    assert_eq!(
        creates[0]["params"],
        json!({"head": "ab/upgrade", "base": "main", "title": "Upgrade skills",
               "body": "Mechanical upgrade.", "draft": false})
    );
    assert_eq!(creates[2]["params"]["draft"], true);
}

#[test]
fn client_pr_create_without_capability_is_unsupported() {
    use ab_forge_protocol::PrCreateParams;
    use autobuild::forge::ForgeRpcError;
    use autobuild::forge::client::ForgeAdapterClient;

    let tmp = init_temp_repo("main");
    let root = tmp.path();
    for flag in ["--disable-caps", "--omit-caps"] {
        let (cfg, _, trace) = forge_test_config(root, &[flag, "create_pr"]);
        let client = ForgeAdapterClient::for_config(root, &cfg).unwrap();
        let caps = client.capabilities().unwrap();
        assert!(!caps.create_pr, "{flag}");
        assert!(caps.merge && caps.watch && caps.validate, "{flag}");
        let err = client
            .pr_create(&PrCreateParams {
                head: "ab/upgrade".into(),
                base: "main".into(),
                title: "Upgrade".into(),
                ..Default::default()
            })
            .unwrap_err();
        let rpc = err
            .downcast_ref::<ForgeRpcError>()
            .unwrap_or_else(|| panic!("{flag}: {err:#}"));
        assert!(rpc.is_unsupported_capability(), "{flag}: {rpc}");
        assert_eq!(rpc.adapter, "fake-forge");
        assert!(rpc.to_string().contains("`create_pr`"), "{rpc}");
        assert!(traced_requests(&trace, "pr.create").is_empty(), "{flag}");
        fs::remove_file(&trace).unwrap();
    }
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
            include_merge_status: false,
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
        let wt = PathBuf::from(detail.build.worktree_path.as_deref().unwrap());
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
            .ticket_create("Child", "Body", "ready", parent.branch.as_deref())
            .unwrap();
        d.build_start(&tc.id, Some("child"), parent.branch.as_deref())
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
    b.post_message("feat", None, "user", "@lead:feat please continue", &[])
        .unwrap();
    assert!(b.acquire_lease("merge:main", "merge:feat", 300).unwrap());
    // A queued approval cannot authorize a different local source revision.
    let build = b
        .set_build_pr(
            "feat",
            autobuild::board::forge::PrLinkUpdate::Set {
                url: None,
                number: Some(7),
            },
        )
        .unwrap();
    b.record_verify_receipt(
        &build.id,
        "vfy",
        "approvedsha",
        "tree",
        true,
        true,
        &[],
        "log",
    )
    .unwrap();
    let recorded = b
        .record_merge_queued(&autobuild::board::forge::QueuedMergeRequest {
            build_id: &build.id,
            actor: "director",
            head_sha: "approvedsha",
            approval: &autobuild::board::finalize::ApprovalContext {
                receipt_id: Some("vfy".into()),
                ..Default::default()
            },
            requested: &autobuild::board::forge::PrIdentity::of(&build),
            notices: &[],
        })
        .unwrap();
    assert!(matches!(
        recorded,
        autobuild::board::forge::QueuedMergeOutcome::Recorded(_)
    ));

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
    assert_eq!(merged.merge_approved_by, None);
    assert_eq!(merged.merge_approved_sha, None);
    assert_eq!(journal.approval, Default::default());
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
                .worktree_path
                .unwrap(),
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
            count_msgs(&root, "parent", "Child build `child` merged"),
            1,
            "{point:?}: parent wake exactly once"
        );
        assert_eq!(
            count_msgs(&root, "merges", "Merged `child`"),
            1,
            "{point:?}: #merges notice exactly once"
        );
        assert_eq!(
            count_msgs(&root, "child", "Merged `child`"),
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
            .ticket_create("Child", "Body", "ready", parent.branch.as_deref())
            .unwrap();
        d.build_start(&tc.id, Some("child"), parent.branch.as_deref())
            .unwrap();
        // T-dep is blocked only by the parent's ticket and otherwise ready-eligible.
        let dep = d.ticket_create("Dep", "Body", "ready", None).unwrap();
        d.ticket_block(&dep.id, &tp.id).unwrap();
        let wt = PathBuf::from(parent.worktree_path.as_deref().unwrap());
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

/// External-ticket repo whose `ext` build committed its finalization (crash right after commit),
/// leaving `ticket_state = pending` for the executor under test.
fn external_ticket_build_after_commit() -> (TempDir, PathBuf, String) {
    use autobuild::finalize::FinalizePoint;
    let ticket_script =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_ticket_adapter.py");
    let tmp = init_temp_repo("main");
    let root = tmp.path().to_path_buf();
    let state = root.join("tickets.json");
    let cmd = vec![
        "python3".to_string(),
        ticket_script.display().to_string(),
        "--state-file".to_string(),
        state.display().to_string(),
    ];
    write_config(
        &root,
        &format!(
            "base_branch = \"main\"\n[tickets]\nsource = \"command\"\ncommand = {}\n[verify]\ncommands = [\"true\"]\n",
            toml_string_array(&cmd)
        ),
    );
    let d = svc(&root, "director", None);
    d.init(false).unwrap();
    let t = d.ticket_create("Feature", "Spec", "ready", None).unwrap();
    d.build_start(&t.id, Some("ext"), None).unwrap();
    commit_and_verify(&d, "ext");
    merge_with_hooks(&root, "ext", Some(crash_at(FinalizePoint::AfterCommit))).unwrap_err();
    assert_eq!(journal(&root, "ext").ticket_state, "pending");
    (tmp, root, t.id)
}

fn supervisor_ctx<'a>(
    holder: &str,
    gate: &'a autobuild::finalize::CliGate,
    hooks: autobuild::finalize::FinalizeHooks,
) -> autobuild::finalize::FinalizeCtx<'a> {
    autobuild::finalize::FinalizeCtx {
        guard: Some(holder.into()),
        claimant: autobuild::finalize::Claimant::Supervisor {
            holder: holder.into(),
        },
        cleaner: gate,
        stop: None,
        hooks: Some(hooks),
        respect_backoff: false,
        ticket_inline_retries: false,
    }
}

/// Review #1508 finding 3: the ticket step publishes the adapter's projection in the same fenced,
/// freshness-checked transaction as its CAS. A newer ticket-watch projection that lands while the
/// `ticket.update` response is in flight is never overwritten.
#[test]
fn finalize_ticket_publish_never_overwrites_newer_watch_state() {
    use autobuild::finalize::{CliGate, FinalizeEnv, FinalizePoint, run_finalization};
    use std::sync::Arc;

    let (_tmp, root, tid) = external_ticket_build_after_commit();
    insert_supervisor_lease(&root, "sup-A");
    let root_h = root.clone();
    let tid_h = tid.clone();
    let newer: autobuild::finalize::FinalizeHooks = Arc::new(move |p: &FinalizePoint| {
        if *p == FinalizePoint::BeforeTicketPublish {
            let mut b = board(&root_h);
            let mut t = b.get_ticket(&tid_h).unwrap().unwrap();
            t.title = "Renamed upstream (newer watch event)".into();
            t.updated_at = "2099-01-01T00:00:00Z".into();
            b.upsert_mirrored_ticket(&t).unwrap();
        }
        Ok(())
    });
    let cfg = autobuild::config::Config::load(&root).unwrap();
    let gate = CliGate;
    let ctx = supervisor_ctx("sup-A", &gate, newer);
    let mut b = board(&root);
    run_finalization(
        &mut b,
        FinalizeEnv {
            repo_root: &root,
            config: &cfg,
        },
        "ext",
        &ctx,
    )
    .unwrap();
    let j = journal(&root, "ext");
    assert_eq!(j.ticket_state, "done");
    assert!(j.is_complete());
    let t = board(&root).get_ticket(&tid).unwrap().unwrap();
    assert_eq!(t.title, "Renamed upstream (newer watch event)");
    assert_eq!(t.updated_at, "2099-01-01T00:00:00Z");
}

/// Review #1508 finding 3: a Supervisor takeover between `ticket.update` and publication leaves
/// both the step and the mirrored projection untouched; the new owner publishes once.
#[test]
fn finalize_ticket_publish_is_fenced_by_takeover() {
    use autobuild::finalize::{CliGate, FinalizeEnv, FinalizePoint, RunStatus, run_finalization};
    use std::sync::Arc;

    let (_tmp, root, tid) = external_ticket_build_after_commit();
    insert_supervisor_lease(&root, "sup-A");
    let before = board(&root).get_ticket(&tid).unwrap().unwrap();
    let root_h = root.clone();
    let swap: autobuild::finalize::FinalizeHooks = Arc::new(move |p: &FinalizePoint| {
        if *p == FinalizePoint::BeforeTicketPublish {
            insert_supervisor_lease(&root_h, "sup-B");
        }
        Ok(())
    });
    let cfg = autobuild::config::Config::load(&root).unwrap();
    let gate = CliGate;
    let ctx = supervisor_ctx("sup-A", &gate, swap);
    let mut b = board(&root);
    let out = run_finalization(
        &mut b,
        FinalizeEnv {
            repo_root: &root,
            config: &cfg,
        },
        "ext",
        &ctx,
    )
    .unwrap();
    assert_eq!(out.status, RunStatus::Fenced);
    assert_eq!(journal(&root, "ext").ticket_state, "pending");
    let after = board(&root).get_ticket(&tid).unwrap().unwrap();
    assert_eq!(after, before, "the fenced executor wrote no projection");

    assert_eq!(run_supervisor_pass(&root, "sup-B"), 1);
    let j = journal(&root, "ext");
    assert_eq!(j.ticket_state, "done");
    assert!(j.is_complete());
    let published = board(&root).get_ticket(&tid).unwrap().unwrap();
    assert_eq!(published.status, "done");
    assert_ne!(
        published.updated_at, before.updated_at,
        "the new owner published the adapter projection"
    );
}

/// Review #1508 non-blocking: fence transactions stamp `now` after taking the write lock, so a
/// claim that expires while the executor waits on the lock is judged expired.
#[test]
fn finalize_step_tx_judges_claim_expiry_after_lock_wait() {
    use autobuild::board::finalize::{FinalizeClaim, StepTx};
    let tmp = TempDir::new().unwrap();
    let db = tmp.path().join("board.db");
    let mut b = autobuild::board::Board::open_and_init(&db).unwrap();
    let claim = FinalizeClaim {
        slug: "x".into(),
        token: "tok-1".into(),
    };
    assert!(b.acquire_lease(&claim.resource(), &claim.token, 1).unwrap());

    let blocker = rusqlite::Connection::open(&db).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
    let (tx_started, rx_started) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        tx_started.send(()).unwrap();
        b.finalize_step_tx(None, &claim, |_, _| Ok(())).unwrap()
    });
    rx_started.recv().unwrap();
    // Hold the write lock past the claim's expiry (busy_timeout is 5s).
    thread::sleep(Duration::from_millis(2200));
    blocker.execute_batch("COMMIT").unwrap();
    assert_eq!(worker.join().unwrap(), StepTx::ClaimLost);
}

#[test]
fn finalize_defers_cleanup_while_a_turn_is_open() {
    let (_tmp, root) = repo_with_build("feat");
    let d = svc(&root, "director", None);
    commit_and_verify(&d, "feat");
    insert_open_turn(&root, "feat", "trn_open1", Some("sup-other"));
    let wt = PathBuf::from(
        d.build_show(Some("feat"))
            .unwrap()
            .build
            .worktree_path
            .unwrap(),
    );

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
            "feat",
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
    let wt = PathBuf::from(build.worktree_path.as_deref().unwrap());
    run_git(&wt, &["checkout", "--detach"]);
    assert!(d.merge_approve("feat", None, false).is_err());
    run_git(&wt, &["checkout", build.branch.as_deref().unwrap()]);
    run_git(
        &root,
        &[
            "worktree",
            "add",
            "--force",
            scratch.to_str().unwrap(),
            build.branch.as_deref().unwrap(),
        ],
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
    b.post_message("feat", None, "user", "@lead:feat go", &[])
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
    b2.post_message("live", None, "user", "@lead:live go", &[])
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
        let wt = PathBuf::from(
            d.build_show(Some("feat"))
                .unwrap()
                .build
                .worktree_path
                .unwrap(),
        );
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
    let head = run_git(
        Path::new(build.worktree_path.as_deref().unwrap()),
        &["rev-parse", "HEAD"],
    );
    seed_pr(&state, 42, build.branch.as_deref().unwrap(), &head);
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
    let wt = PathBuf::from(
        d.build_show(Some("feat"))
            .unwrap()
            .build
            .worktree_path
            .unwrap(),
    );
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
    assert_eq!(count_msgs(&root, "feat", "Merged `feat` (PR #42)"), 1);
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
    assert!(
        text.contains("PR #42 head 0123456 does not match"),
        "{text}"
    );
    // T-71: the adapter's own message is included.
    assert!(
        text.contains("Adapter: head 0123456789abcdef does not match"),
        "{text}"
    );
    let b = board(&root);
    let build = b.get_build_by_slug("feat").unwrap().unwrap();
    assert_ne!(build.status, "merged");
    assert!(Path::new(build.worktree_path.as_deref().unwrap()).exists());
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
    assert!(
        board(&root)
            .acquire_lease("merge:main", "other", 60)
            .unwrap()
    );
    let busy = d.merge_complete("feat", false).unwrap_err();
    assert!(format!("{busy:#}").contains("merge lock"));
    board(&root)
        .release_lease("merge:main", Some("other"))
        .unwrap();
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
                .worktree_path
                .unwrap(),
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
            count_msgs(&root, "parent", "Child `child` merged"),
            1,
            "{point}"
        );
        assert_eq!(count_msgs(&root, "merges", "Marked `child`"), 1, "{point}");
        assert_eq!(count_msgs(&root, "child", "Marked `child`"), 1, "{point}");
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
        Self::start_with_log(root, None)
    }

    /// With `log`, supervisor log lines are also appended to that file.
    fn start_with_log(root: &Path, log: Option<PathBuf>) -> Self {
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let root = root.to_path_buf();
        let handle = thread::spawn(move || {
            let cfg = autobuild::config::Config::load(&root).unwrap();
            let mut sup = match log {
                Some(path) => autobuild::supervisor::Supervisor::with_log_sink(
                    root.clone(),
                    cfg,
                    autobuild::supervisor::SupervisorLogSink::buffered(
                        Arc::new(autobuild::supervisor::SupervisorLogBuffer::new(2000)),
                        path,
                    ),
                ),
                None => autobuild::supervisor::Supervisor::new(root.clone(), cfg),
            };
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
    support::write_exec(&runner, "#!/bin/sh\nexit 0\n");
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

fn mark_queued_pr_merged(state: &Path) {
    let mut data: Value = serde_json::from_str(&fs::read_to_string(state).unwrap()).unwrap();
    data["prs"]["42"]["merged"] = json!(true);
    data["prs"]["42"]["state"] = json!("merged");
    data["prs"]["42"]["merge_commit_sha"] = json!("f00df00df00d");
    fs::write(state, data.to_string()).unwrap();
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
            .worktree_path
            .unwrap(),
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
    let (_tmp, root, state, _trace, _head) = forge_build_with_pr(&["--merge-mode", "queued"]);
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

    mark_queued_pr_merged(&state);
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

/// #1739 review: a queued forge merge whose build channel row is gone still records the
/// queued approval, posts to `#merges`, and releases the merge lock.
#[test]
fn merge_approve_queued_without_build_channel_records_and_releases_lease() {
    let (_tmp, root, _state, _trace, _head) = forge_build_with_pr(&["--merge-mode", "queued"]);
    {
        let b = board(&root);
        let build = b.get_build_by_slug("feat").unwrap().unwrap();
        let conn = b.conn();
        conn.pragma_update(None, "foreign_keys", "OFF").unwrap();
        conn.execute(
            "DELETE FROM channels WHERE kind = 'build' AND build_id = ?1",
            [&build.id],
        )
        .unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        assert!(b.channel_for_build(&build.id).unwrap().is_none());
    }
    let res = svc(&root, "director", None)
        .merge_approve_with("feat", &approve_opts(None, true, false))
        .unwrap();
    assert_eq!(res.outcome, "queued");
    let b = board(&root);
    let build = b.get_build_by_slug("feat").unwrap().unwrap();
    assert_eq!(build.merge_approved_by.as_deref(), Some("director"));
    assert!(b.get_active_lease("merge:main").unwrap().is_none());
    assert_eq!(count_msgs(&root, "merges", "queued for merge"), 1);
}

/// Review #1508 finding 1: only an explicit `merged` / `already_merged` confirms a landing.
#[test]
fn merge_approve_unknown_or_missing_status_fails_closed() {
    for mode in ["unknown_status", "omitted_status"] {
        let (_tmp, root, _state, trace, _head) = forge_build_with_pr(&["--merge-mode", mode]);
        let d = svc(&root, "director", None);
        let before = d.build_show(Some("feat")).unwrap().build;
        let wt = PathBuf::from(before.worktree_path.as_deref().unwrap());
        let err = d
            .merge_approve_with("feat", &approve_opts(None, false, false))
            .unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.contains("unrecognized or missing `pr.merge` status"),
            "{mode}: {text}"
        );
        assert_eq!(traced_requests(&trace, "pr.merge").len(), 1, "{mode}");
        let b = board(&root);
        let build = b.get_build_by_slug("feat").unwrap().unwrap();
        assert_eq!(build.status, before.status, "{mode}: build stays active");
        assert_eq!(build.stage, before.stage, "{mode}");
        assert!(
            b.get_build_finalization(&build.id).unwrap().is_none(),
            "{mode}"
        );
        assert!(wt.exists(), "{mode}: worktree preserved");
        assert!(
            !run_git(
                &root,
                &["branch", "--list", build.branch.as_deref().unwrap()]
            )
            .is_empty(),
            "{mode}: branch preserved"
        );
        let tid = build.ticket_id.clone().unwrap();
        assert_ne!(
            b.get_ticket(&tid).unwrap().unwrap().status,
            "done",
            "{mode}"
        );
        assert!(
            b.get_active_lease("merge:main").unwrap().is_none(),
            "{mode}"
        );
        assert_eq!(count_msgs(&root, "merges", "Merged `feat`"), 0, "{mode}");
    }
}

/// Review #1508 finding 4: a queued approval's receipt / waiver / active-children override
/// survives a restart and lands in the journal and the once-only audit notice, via both the
/// `event.pr_merged` and `ab merge complete` paths.
#[test]
fn queued_approval_context_survives_restart_into_journal() {
    for mode in [
        "known-event",
        "known-complete",
        "url-event",
        "url-complete",
        "number-only",
        "branch-only",
    ] {
        let via_event = !mode.ends_with("complete");
        let (_tmp, root, state, _trace, head) = forge_build_with_pr(&["--merge-mode", "queued"]);
        let d = svc(&root, "director", None);
        let feat = d.build_show(Some("feat")).unwrap().build;
        if !mode.starts_with("known") {
            board(&root)
                .set_build_pr(
                    "feat",
                    autobuild::board::forge::PrLinkUpdate::Set {
                        url: feat.pr_url.clone(),
                        number: None,
                    },
                )
                .unwrap();
        }
        let receipt = board(&root)
            .latest_clean_passing_receipt(
                &feat.id,
                &head,
                &run_git(
                    Path::new(feat.worktree_path.as_deref().unwrap()),
                    &["rev-parse", "HEAD^{tree}"],
                ),
            )
            .unwrap()
            .expect("verified receipt")
            .id;
        let tc = d
            .ticket_create("Child", "Body", "ready", feat.branch.as_deref())
            .unwrap();
        d.build_start(&tc.id, Some("kid"), feat.branch.as_deref())
            .unwrap();

        let opts = autobuild::service::MergeApproveOptions {
            waive_verify: Some("review queue waiver".into()),
            allow_active_children: true,
            auto: true,
            ..Default::default()
        };
        let res = d.merge_approve_with("feat", &opts).unwrap();
        assert_eq!(res.outcome, "queued");
        drop(d);

        let queued = board(&root).single_change(&feat.id).unwrap();
        assert_eq!(queued.pr_number, mode.starts_with("known").then_some(42));
        assert_eq!(queued.pr_url, feat.pr_url);
        // "Restart": everything below opens fresh services / a fresh Supervisor.
        mark_queued_pr_merged(&state);
        if via_event {
            let events = forge_supervised_config(&root, &["--merge-mode", "queued"]);
            let _sup = RunningSupervisor::start(&root);
            let mut event = pr_merged_event("ab/feat", "f00df00df00d");
            if mode.ends_with("-only") {
                event["params"]["pr_url"] = Value::Null;
                event["params"]["head_sha"] = json!(head);
                let mut conflict = event.clone();
                conflict["params"]["pr_number"] = json!(43);
                append_jsonl(&events, &conflict);
                if mode == "branch-only" {
                    event["params"]["pr_number"] = Value::Null;
                }
                conflict = event.clone();
                conflict["params"]["head_sha"] = json!("other");
                append_jsonl(&events, &conflict);
                sentinel(&root, &events, "rejected-conflicts");
                assert!(journal_opt(&root, "feat").is_none());
            }
            append_jsonl(&events, &event);
            assert!(wait_until(Duration::from_secs(20), || {
                journal_opt(&root, "feat").is_some_and(|j| j.is_complete())
            }));
        } else {
            let out = svc(&root, "director", None)
                .merge_complete("feat", false)
                .unwrap();
            assert!(out.finalization_complete);
        }
        let j = journal(&root, "feat");
        assert_eq!(j.pr_number, Some(42));
        let landed = board(&root).single_change(&feat.id).unwrap();
        assert_eq!(landed.merge_approved_sha, Some(head));
        assert_eq!(landed.merge_approved_by, queued.merge_approved_by);
        assert_eq!(j.approval.receipt_id.as_deref(), Some(receipt.as_str()));
        assert_eq!(
            j.approval.waived_reason.as_deref(),
            Some("review queue waiver")
        );
        assert_eq!(j.approval.waived_by.as_deref(), Some("director"));
        assert_eq!(
            j.approval.allow_active_children.as_ref().unwrap().remaining,
            vec!["kid".to_string()]
        );
        let notice = "(verify waived by `director`: review queue waiver) (merged with `--allow-active-children` by `director`; remaining active children: kid)";
        assert_eq!(
            count_msgs(&root, "merges", notice),
            1,
            "via_event={via_event}"
        );
        assert_eq!(
            count_msgs(&root, "feat", notice),
            1,
            "via_event={via_event}"
        );
        // A retry is a no-op and posts nothing more.
        let again = svc(&root, "director", None)
            .merge_complete("feat", false)
            .unwrap();
        assert!(again.already_finalized);
        assert_eq!(count_msgs(&root, "merges", notice), 1);
    }
}

fn journal_opt(root: &Path, slug: &str) -> Option<autobuild::board::finalize::BuildFinalization> {
    let b = board(root);
    let build = b.get_build_by_slug(slug).ok()??;
    b.get_build_finalization(&build.id).ok()?
}

// --- Phase 7 routing F-tests ---------------------------------------------------------------------

fn wake_count(root: &Path, target: &str) -> i64 {
    board(root)
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM wakes WHERE target = ?1",
            [target],
            |r| r.get(0),
        )
        .unwrap()
}

/// Wakes for `target` caused by a message whose body contains `needle`.
fn wakes_from(root: &Path, target: &str, needle: &str) -> i64 {
    board(root)
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM wakes w JOIN messages m ON m.id = w.message_id
             WHERE w.target = ?1 AND instr(m.body, ?2) > 0",
            rusqlite::params![target, needle],
            |r| r.get(0),
        )
        .unwrap()
}

fn diag_event(level: &str, code: &str, message: &str) -> Value {
    json!({"notify": "event.diagnostic", "params": {"level": level, "code": code, "message": message}})
}

/// Emits a uniquely tagged `#escalations` diagnostic and waits for it: every event appended
/// before it has been routed.
fn sentinel(root: &Path, events: &Path, tag: &str) {
    // A distinct error code per sentinel so outage dedupe never swallows it.
    append_jsonl(events, &diag_event("error", "rate_limited", tag));
    assert!(
        wait_until(Duration::from_secs(20), || count_msgs(
            root,
            "escalations",
            tag
        ) == 1),
        "sentinel {tag} never routed"
    );
    append_jsonl(events, &diag_event("info", "upstream_recovered", "ok"));
}

fn second_build(root: &Path, slug: &str) -> autobuild::board::Build {
    let d = svc(root, "director", None);
    let t = d.ticket_create("Second", "Body", "ready", None).unwrap();
    d.build_start(&t.id, Some(slug), None).unwrap()
}

fn tracked_of(v: &Value) -> Vec<(String, Option<u64>)> {
    let mut out: Vec<(String, Option<u64>)> = v["params"]["tracked"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            (
                t["slug"].as_str().unwrap().to_string(),
                t["pr_number"].as_u64(),
            )
        })
        .collect();
    out.sort();
    out
}

/// F1.
#[test]
fn handshake_and_set_tracked_follow_board_changes() {
    let (_tmp, root, _state, trace, _head) = forge_build_with_pr(&[]);
    forge_supervised_config(&root, &[]);
    second_build(&root, "two");
    let _sup = RunningSupervisor::start(&root);
    assert!(wait_until(Duration::from_secs(20), || !traced_requests(
        &trace,
        "watch.start"
    )
    .is_empty()));
    let init = traced_requests(&trace, "initialize")
        .into_iter()
        .last()
        .unwrap();
    let p = &init["params"];
    assert_eq!(p["protocol_version"], 1);
    assert_eq!(p["base_branch"], "main");
    assert!(p["repo_root"].as_str().is_some());
    for k in ["merge_policy", "poll_interval_seconds"] {
        assert!(!p["config"][k].is_null(), "{k}: {p}");
    }
    for k in [
        "merge_method",
        "auto_merge",
        "delete_branch_on_merge",
        "ignore_bot_comments",
    ] {
        assert!(!p["config"]["adapter"][k].is_null(), "{k}: {p}");
    }
    let start = traced_requests(&trace, "watch.start")
        .into_iter()
        .last()
        .unwrap();
    assert_eq!(
        tracked_of(&start),
        vec![("feat".into(), Some(42)), ("two".into(), None)]
    );

    let d = svc(&root, "director", None);
    d.build_update_detailed(
        Some("two"),
        None,
        None,
        None,
        None,
        Some(PrLinkArg::Set {
            url: Some("https://forge.example/o/r/pull/7".into()),
            number: Some(7),
        }),
    )
    .unwrap();
    assert!(wait_until(Duration::from_secs(20), || {
        traced_requests(&trace, "watch.set_tracked")
            .iter()
            .any(|v| tracked_of(v).contains(&("two".into(), Some(7))))
    }));
    d.build_abort("two", Some("test")).unwrap();
    assert!(wait_until(Duration::from_secs(20), || {
        traced_requests(&trace, "watch.set_tracked")
            .last()
            .is_some_and(|v| tracked_of(v) == vec![("feat".into(), Some(42))])
    }));

    // provider = local: no adapter process is ever spawned.
    let (_tmp2, root2) = repo_with_build("loc");
    let trace2 = root2.join("forge-trace.jsonl");
    let runner = root2.join("noop.sh");
    support::write_exec(&runner, "#!/bin/sh\nexit 0\n");
    write_config(
        &root2,
        &format!(
            "base_branch = \"main\"\n[director]\nmode = \"interactive\"\n[runtime]\npoll_interval_ms = 50\n[roles.default]\nrunner = \"cmd:{}\"\n[verify]\ncommands = [\"true\"]\n",
            runner.display()
        ),
    );
    let sup2 = RunningSupervisor::start(&root2);
    thread::sleep(Duration::from_millis(600));
    drop(sup2);
    assert!(!trace2.exists(), "provider=local never spawns an adapter");
}

fn pr_updated_event(branch: &str, number: u64, head: &str, base: &str, changes: &[&str]) -> Value {
    json!({"notify": "event.pr_updated", "params": {
        "branch": branch,
        "pr": {"number": number, "url": format!("https://forge.example/o/r/pull/{number}"),
               "title": "T", "state": "open", "head_branch": branch, "base_branch": base,
               "head_sha": head, "mergeable": true, "merged": false},
        "changes": changes}})
}

/// F2.
#[test]
fn pr_updated_auto_attaches_by_branch_and_dedupes_actionable_changes() {
    let (_tmp, root, _state, _trace, _head) = forge_build_with_pr(&[]);
    let events = forge_supervised_config(&root, &[]);
    second_build(&root, "two");
    let wakes0 = wake_count(&root, "lead:two");
    let _sup = RunningSupervisor::start(&root);

    append_jsonl(
        &events,
        &pr_updated_event("ab/two", 7, "aaaa1111", "main", &[]),
    );
    assert!(wait_until(Duration::from_secs(20), || {
        board(&root)
            .get_build_by_slug("two")
            .unwrap()
            .is_some_and(|b| b.pr_number == Some(7))
    }));
    let b = board(&root).get_build_by_slug("two").unwrap().unwrap();
    assert_eq!(
        b.pr_url.as_deref(),
        Some("https://forge.example/o/r/pull/7")
    );
    assert_eq!(b.pr_state.as_deref(), Some("open"));
    assert_eq!(b.pr_head_sha.as_deref(), Some("aaaa1111"));

    for _ in 0..2 {
        append_jsonl(
            &events,
            &pr_updated_event(
                "ab/two",
                7,
                "aaaa1111",
                "main",
                &["merge_conflict_detected"],
            ),
        );
    }
    append_jsonl(
        &events,
        &pr_updated_event("ab/two", 7, "aaaa1111", "develop", &["base_changed"]),
    );
    sentinel(&root, &events, "f2-sentinel");
    assert_eq!(count_msgs(&root, "two", "merge conflict detected"), 1);
    assert_eq!(count_msgs(&root, "two", "@lead:two"), 2);
    assert_eq!(count_msgs(&root, "two", "base branch changed"), 1);
    assert_eq!(
        wake_count(&root, "lead:two") - wakes0,
        2,
        "one wake per actionable post"
    );
}

fn ci_event(state: &str, head: &str, checks: &[(&str, &str)]) -> Value {
    let failed: Vec<Value> = checks
        .iter()
        .map(|(n, u)| json!({"name": n, "url": u, "conclusion": "failure"}))
        .collect();
    json!({"notify": "event.ci_status", "params": {
        "branch": "ab/feat", "pr_number": 42, "head_sha": head, "state": state,
        "summary": "s", "failed_checks": failed}})
}

/// F3.
#[test]
fn ci_status_failed_passed_dedup_and_ready_to_merge_merges_post() {
    let (_tmp, root, _state, _trace, _head) = forge_build_with_pr(&[]);
    let events = forge_supervised_config(&root, &[]);
    let checks = [
        ("lint", "https://ci.example/1"),
        ("test", "https://ci.example/2"),
    ];
    {
        let _sup = RunningSupervisor::start(&root);
        append_jsonl(&events, &ci_event("pending", "head1", &[]));
        append_jsonl(&events, &ci_event("failed", "head1", &checks));
        append_jsonl(&events, &ci_event("failed", "head1", &checks));
        append_jsonl(&events, &ci_event("passed", "head1", &[]));
        sentinel(&root, &events, "f3-a");
        assert_eq!(count_msgs(&root, "feat", "CI failed"), 1);
        let failed = svc(&root, "director", None)
            .msg_read("feat", None, None, 100)
            .unwrap()
            .into_iter()
            .find(|m| m.body.contains("CI failed"))
            .unwrap()
            .body;
        for needle in [
            "lint",
            "https://ci.example/1",
            "test",
            "https://ci.example/2",
        ] {
            assert!(failed.contains(needle), "{failed}");
        }
        assert_eq!(count_msgs(&root, "feat", "CI passed"), 1);
        assert_eq!(count_msgs(&root, "feat", "pending"), 0);
        assert_eq!(count_msgs(&root, "merges", "CI passed"), 0);

        board(&root)
            .conn()
            .execute(
                "UPDATE builds SET status = 'ready_to_merge' WHERE slug = 'feat'",
                [],
            )
            .unwrap();
        append_jsonl(&events, &ci_event("passed", "head2", &[]));
        sentinel(&root, &events, "f3-b");
        assert_eq!(count_msgs(&root, "merges", "@director CI passed"), 1);
    }
    let before = svc(&root, "director", None)
        .msg_read("feat", None, None, 500)
        .unwrap()
        .len();
    let merges_before = count_msgs(&root, "merges", "CI passed");
    // Restart and replay the whole events file (no cursor): persistent dedupe.
    let _ = fs::remove_file(root.join("forge-events.cursor"));
    let _sup = RunningSupervisor::start(&root);
    sentinel(&root, &events, "f3-c");
    assert_eq!(
        svc(&root, "director", None)
            .msg_read("feat", None, None, 500)
            .unwrap()
            .len(),
        before
    );
    assert_eq!(count_msgs(&root, "merges", "CI passed"), merges_before);
}

fn review_event(event_id: &str, author: &str, bot: bool, excerpt: &str, url: &str) -> Value {
    json!({"notify": "event.pr_review", "params": {
        "branch": "ab/feat", "pr_number": 42, "event_id": event_id, "kind": "review",
        "state": "changes_requested", "author": author, "author_is_bot": bot,
        "body_excerpt": excerpt, "url": url}})
}

/// F4.
#[test]
fn pr_review_wakes_lead_suppresses_bots_and_neutralizes_mentions() {
    let (_tmp, root, _state, _trace, _head) = forge_build_with_pr(&[]);
    let events = forge_supervised_config(&root, &[]);
    let lead0 = wake_count(&root, "lead:feat");
    let _sup = RunningSupervisor::start(&root);

    append_jsonl(
        &events,
        &review_event(
            "r1",
            "alice",
            false,
            "please rename",
            "https://forge.example/r1",
        ),
    );
    assert!(wait_until(Duration::from_secs(20), || count_msgs(
        &root,
        "feat",
        "please rename"
    ) == 1));
    let body = svc(&root, "director", None)
        .msg_read("feat", None, None, 100)
        .unwrap()
        .into_iter()
        .find(|m| m.body.contains("please rename"))
        .unwrap()
        .body;
    for needle in ["alice", "changes requested", "https://forge.example/r1"] {
        assert!(body.contains(needle), "{body}");
    }
    assert_eq!(wake_count(&root, "lead:feat") - lead0, 1);

    append_jsonl(
        &events,
        &review_event("r2", "ci-bot", true, "bot noise", "https://x"),
    );
    append_jsonl(
        &events,
        &review_event(
            "r1",
            "alice",
            false,
            "please rename",
            "https://forge.example/r1",
        ),
    );
    append_jsonl(
        &events,
        &review_event(
            "r3",
            "mallory @director",
            false,
            "ping @director @lead:other",
            "https://forge.example/@lead:other",
        ),
    );
    // forge.md §7.1: an agent-tagged post from the human's own login.
    let mut agent = review_event(
        "r4",
        "alice",
        false,
        "agent self-post",
        "https://forge.example/r4",
    );
    agent["params"]["agent_authored"] = json!(true);
    append_jsonl(&events, &agent);
    assert!(wait_until(Duration::from_secs(20), || count_msgs(
        &root, "feat", "mallory"
    ) == 1));
    sentinel(&root, &events, "f4-sentinel");
    for ch in ["feat", "director", "escalations"] {
        assert_eq!(
            count_msgs(&root, ch, "agent self-post"),
            0,
            "agent-authored suppressed in #{ch}"
        );
    }
    // Every Lead wake is attributable to a human post (r1, r3): none from r4.
    assert_eq!(
        wake_count(&root, "lead:feat") - lead0,
        wakes_from(&root, "lead:feat", "please rename") + wakes_from(&root, "lead:feat", "mallory"),
    );
    assert_eq!(wakes_from(&root, "lead:feat", "please rename"), 1);
    assert!(
        board(&root)
            .forge_event_seen(
                &board(&root)
                    .single_change(&board(&root).get_build_by_slug("feat").unwrap().unwrap().id)
                    .unwrap()
                    .id,
                "review:42:r4"
            )
            .unwrap()
    );
    assert_eq!(count_msgs(&root, "feat", "bot noise"), 0, "bots suppressed");
    assert_eq!(count_msgs(&root, "feat", "please rename"), 1, "dedupe");
    assert_eq!(wakes_from(&root, "director", "mallory"), 0);
    assert_eq!(wake_count(&root, "lead:other"), 0);
    let hostile = svc(&root, "director", None)
        .msg_read("feat", None, None, 100)
        .unwrap()
        .into_iter()
        .find(|m| m.body.contains("mallory"))
        .unwrap()
        .body;
    assert_eq!(
        autobuild::board::queries::parse_mentions(&hostile),
        vec!["lead:feat".to_string()],
        "{hostile}"
    );
}

/// F16.
#[test]
fn diagnostics_dedupe_outage_alerts_to_escalations() {
    let (_tmp, root, _state, _trace, _head) = forge_build_with_pr(&[]);
    let events = forge_supervised_config(&root, &[]);
    let log = root.join("sup-test.log");
    let _sup = RunningSupervisor::start_with_log(&root, Some(log.clone()));
    for _ in 0..3 {
        append_jsonl(
            &events,
            &diag_event("error", "upstream_unreachable", "net down"),
        );
    }
    append_jsonl(
        &events,
        &diag_event("error", "auth_error", "token @director expired"),
    );
    append_jsonl(&events, &diag_event("info", "rate_limit_note", "info only"));
    assert!(wait_until(Duration::from_secs(20), || count_msgs(
        &root,
        "escalations",
        "auth_error"
    ) == 1));
    assert_eq!(count_msgs(&root, "escalations", "upstream_unreachable"), 1);
    assert_eq!(count_msgs(&root, "escalations", "info only"), 0);
    let auth = svc(&root, "director", None)
        .msg_read("escalations", None, None, 100)
        .unwrap()
        .into_iter()
        .find(|m| m.body.contains("auth_error"))
        .unwrap()
        .body;
    assert!(
        !autobuild::board::queries::parse_mentions(&auth).contains(&"director".to_string()),
        "@director in a diagnostic is neutralized: {auth}"
    );
    append_jsonl(&events, &diag_event("info", "upstream_recovered", "back"));
    assert!(wait_until(Duration::from_secs(20), || count_msgs(
        &root,
        "escalations",
        "recovered"
    ) == 1));
    let rec = svc(&root, "director", None)
        .msg_read("escalations", None, None, 100)
        .unwrap()
        .into_iter()
        .find(|m| m.body.contains("recovered"))
        .unwrap()
        .body;
    assert!(
        rec.contains("upstream_unreachable") || rec.contains("unreachable"),
        "{rec}"
    );
    assert!(rec.contains("auth"), "{rec}");
    append_jsonl(
        &events,
        &diag_event("error", "upstream_unreachable", "net down again"),
    );
    assert!(wait_until(Duration::from_secs(20), || count_msgs(
        &root,
        "escalations",
        "upstream_unreachable"
    ) == 2));
    assert!(
        wait_until(Duration::from_secs(5), || fs::read_to_string(&log)
            .unwrap_or_default()
            .contains("info only")),
        "info diagnostics are logged"
    );
}

fn link_pr(root: &Path, slug: &str, n: u64) {
    svc(root, "director", None)
        .build_update_detailed(
            Some(slug),
            None,
            None,
            None,
            None,
            Some(PrLinkArg::Set {
                url: Some(format!("https://forge.example/o/r/pull/{n}")),
                number: Some(n as i64),
            }),
        )
        .unwrap();
}

fn watch_starts_with(trace: &Path, slug: &str, n: u64) -> bool {
    traced_requests(trace, "watch.start")
        .iter()
        .any(|v| tracked_of(v).contains(&(slug.to_string(), Some(n))))
}

/// F24.
#[test]
fn set_tracked_rejected_or_unanswered_triggers_resync() {
    // (a) one rejection ⇒ full resync via a new initialize + watch.start.
    let (_tmp, root, _state, trace, _head) = forge_build_with_pr(&[]);
    let events = forge_supervised_config(
        &root,
        &[
            "--fail-method",
            "watch.set_tracked",
            "--fail-code",
            "-32002",
            "--fail-count",
            "1",
        ],
    );
    second_build(&root, "two");
    {
        let _sup = RunningSupervisor::start(&root);
        assert!(wait_until(Duration::from_secs(20), || !traced_requests(
            &trace,
            "watch.start"
        )
        .is_empty()));
        let inits = traced_requests(&trace, "initialize").len();
        link_pr(&root, "two", 7);
        assert!(wait_until(Duration::from_secs(20), || watch_starts_with(
            &trace, "two", 7
        )));
        assert!(!traced_requests(&trace, "watch.set_tracked").is_empty());
        assert!(
            traced_requests(&trace, "initialize").len() > inits,
            "new handshake"
        );
        // The adapter is otherwise live: events are still routed.
        append_jsonl(
            &events,
            &ci_event("failed", "h-a", &[("lint", "https://ci/1")]),
        );
        assert!(wait_until(Duration::from_secs(20), || count_msgs(
            &root,
            "feat",
            "CI failed"
        ) == 1));
    }

    // (b) an unanswered set_tracked ⇒ restart after the ack timeout.
    autobuild::supervisor::forge_watch::set_forge_ack_timeout_for_tests(Duration::from_millis(500));
    let (_tmp2, root2, _s2, trace2, _h2) = forge_build_with_pr(&[]);
    forge_supervised_config(
        &root2,
        &["--hang-method", "watch.set_tracked", "--hang-count", "1"],
    );
    second_build(&root2, "two");
    {
        let _sup = RunningSupervisor::start(&root2);
        assert!(wait_until(Duration::from_secs(20), || !traced_requests(
            &trace2,
            "watch.start"
        )
        .is_empty()));
        link_pr(&root2, "two", 7);
        assert!(wait_until(Duration::from_secs(20), || watch_starts_with(
            &trace2, "two", 7
        )));
    }

    // (c) three consecutive rejections ⇒ exactly one #escalations notice.
    let (_tmp3, root3, _s3, trace3, _h3) = forge_build_with_pr(&[]);
    forge_supervised_config(
        &root3,
        &[
            "--fail-method",
            "watch.set_tracked",
            "--fail-code",
            "-32002",
            "--fail-count",
            "10",
        ],
    );
    second_build(&root3, "two");
    let _sup = RunningSupervisor::start(&root3);
    assert!(wait_until(Duration::from_secs(20), || !traced_requests(
        &trace3,
        "watch.start"
    )
    .is_empty()));
    for n in [7, 8, 9, 10] {
        link_pr(&root3, "two", n);
        assert!(wait_until(Duration::from_secs(20), || watch_starts_with(
            &trace3, "two", n
        )));
    }
    assert_eq!(
        count_msgs(&root3, "escalations", "keeps rejecting `watch.set_tracked`"),
        1
    );
}

/// F23 (routing half; the `BeforeDestructiveGit(cleanup)` takeover is
/// `finalize_is_fenced_by_supervisor_ownership`).
#[cfg(target_os = "linux")]
#[test]
fn forge_routing_and_finalizer_respect_supervisor_ownership() {
    // The second supervisor's startup reconcile classifies the fenced first supervisor's
    // still-open `lead:feat` turn against real /proc: isolate it (#1026, #1623).
    if !autobuild::test_support::run_in_pid_namespace(
        module_path!(),
        "forge_routing_and_finalizer_respect_supervisor_ownership",
    ) {
        return;
    }
    let (_tmp, root, _state, trace, _head) = forge_build_with_pr(&[]);
    let events = forge_supervised_config(&root, &[]);
    let wt = PathBuf::from(
        &svc(&root, "director", None)
            .build_show(Some("feat"))
            .unwrap()
            .build
            .worktree_path
            .unwrap(),
    );
    let log = root.join("sup-f23.log");
    {
        let _sup = RunningSupervisor::start_with_log(&root, Some(log.clone()));
        assert!(wait_until(Duration::from_secs(20), || !traced_requests(
            &trace,
            "watch.start"
        )
        .is_empty()));
        board(&root)
            .conn()
            .execute(
                "UPDATE leases SET holder = 'sup|foreign|1' WHERE resource = 'supervisor'",
                [],
            )
            .unwrap();
        append_jsonl(
            &events,
            &ci_event("failed", "h-f", &[("lint", "https://ci/1")]),
        );
        append_jsonl(&events, &pr_merged_event("ab/feat", "abcabcabcabc"));
        assert!(
            wait_until(Duration::from_secs(20), || fs::read_to_string(&log)
                .unwrap_or_default()
                .contains("fenced: skipped")),
            "{}",
            fs::read_to_string(&log).unwrap_or_default()
        );
        let seen: i64 = board(&root)
            .conn()
            .query_row("SELECT COUNT(*) FROM forge_events_seen", [], |r| r.get(0))
            .unwrap();
        assert_eq!(seen, 0);
        assert_eq!(count_msgs(&root, "feat", "CI failed"), 0);
        let b = board(&root).get_build_by_slug("feat").unwrap().unwrap();
        assert_ne!(b.status, "merged");
        assert!(wt.exists());
    }
    // Restore ownership: a new supervisor replays the stream and completes.
    board(&root)
        .conn()
        .execute("DELETE FROM leases WHERE resource = 'supervisor'", [])
        .unwrap();
    let _ = fs::remove_file(root.join("forge-events.cursor"));
    let log2 = root.join("sup-f23b.log");
    let _sup = RunningSupervisor::start_with_log(&root, Some(log2.clone()));
    assert!(
        wait_until(Duration::from_secs(20), || {
            journal_opt(&root, "feat").is_some_and(|j| j.is_complete())
        }),
        "{}",
        fs::read_to_string(&log2).unwrap_or_default()
    );
    assert!(!wt.exists());
    assert_eq!(count_msgs(&root, "feat", "CI failed"), 1);
}

fn pid_alive(pid: i32) -> bool {
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => !stat
            .rsplit_once(')')
            .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z')),
        // SAFETY: signal 0 only probes existence.
        Err(_) => unsafe { libc::kill(pid, 0) == 0 },
    }
}

/// F15.
#[test]
fn watch_restarts_with_backoff_recovers_from_oversized_line_and_hot_reloads() {
    let (_tmp, root, _state, trace, _head) = forge_build_with_pr(&[]);
    let pid_file = root.join("forge.pid");
    let events = forge_supervised_config(&root, &["--pid-file", pid_file.to_str().unwrap()]);
    let log = root.join("sup-f15.log");
    let _sup = RunningSupervisor::start_with_log(&root, Some(log.clone()));
    assert!(wait_until(Duration::from_secs(20), || !traced_requests(
        &trace,
        "watch.start"
    )
    .is_empty()));

    // Crash ⇒ a second handshake, then routing resumes.
    append_jsonl(&events, &json!({"action": "crash"}));
    append_jsonl(
        &events,
        &ci_event("failed", "h1", &[("lint", "https://ci/1")]),
    );
    assert!(wait_until(Duration::from_secs(20), || traced_requests(
        &trace,
        "initialize"
    )
    .len()
        >= 2));
    assert!(wait_until(Duration::from_secs(20), || count_msgs(
        &root,
        "feat",
        "CI failed on PR #42 at `h1`"
    ) == 1));

    // Oversized line ⇒ protocol error logged, the next event still processed.
    append_jsonl(&events, &json!({"action": "oversized_line"}));
    append_jsonl(
        &events,
        &ci_event("failed", "h2", &[("lint", "https://ci/1")]),
    );
    assert!(wait_until(Duration::from_secs(30), || count_msgs(
        &root, "feat", "at `h2`"
    ) == 1));
    assert!(wait_until(Duration::from_secs(5), || {
        let l = fs::read_to_string(&log).unwrap_or_default();
        l.contains("oversized") || l.contains("protocol error")
    }));

    // Hot reload: a changed poll interval restarts the watch with the new init config.
    let mut cfg = fs::read_to_string(root.join("autobuild.toml")).unwrap();
    cfg.push_str("poll_interval_seconds = 17\n");
    write_config(&root, &cfg);
    assert!(wait_until(Duration::from_secs(20), || {
        traced_requests(&trace, "initialize")
            .iter()
            .any(|v| v["params"]["config"]["poll_interval_seconds"] == 17)
    }));

    // Switch to provider = local ⇒ the adapter is gone.
    let pid: i32 = fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let local = cfg.split("\n[forge]").next().unwrap().to_string();
    write_config(&root, &local);
    assert!(
        wait_until(Duration::from_secs(20), || fs::read_to_string(&log)
            .unwrap_or_default()
            .contains("stopped forge adapter watch")),
        "{local}\n---\n{}",
        fs::read_to_string(&log).unwrap_or_default()
    );
    assert!(wait_until(Duration::from_secs(10), || !pid_alive(pid)));
}

fn read_pids(path: &Path) -> Vec<i32> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .split_whitespace()
        .filter_map(|p| p.parse().ok())
        .collect()
}

/// Stops `sup` and asserts it returned within 8s and every pid in `pids` is dead.
fn assert_prompt_exit(sup: RunningSupervisor, pids: &[i32], tag: &str) {
    let started = Instant::now();
    drop(sup);
    let took = started.elapsed();
    assert!(
        took < Duration::from_secs(8),
        "{tag}: supervisor took {took:?}"
    );
    for p in pids {
        assert!(
            wait_until(Duration::from_secs(5), || !pid_alive(*p)),
            "{tag}: pid {p} survived"
        );
    }
}

/// F14 (a)-(d).
#[test]
fn hung_forge_adapter_does_not_stall_supervisor_exit() {
    // (a) hung teardown after an established watch (ignores SIGTERM, has a descendant).
    {
        let (_tmp, root, _state, trace, _head) = forge_build_with_pr(&[]);
        let pid_file = root.join("forge.pid");
        forge_supervised_config(
            &root,
            &["--hung-teardown", "--pid-file", pid_file.to_str().unwrap()],
        );
        let sup = RunningSupervisor::start(&root);
        assert!(wait_until(Duration::from_secs(20), || read_pids(&pid_file)
            .len()
            == 2
            && !traced_requests(&trace, "watch.start").is_empty()));
        assert_prompt_exit(sup, &read_pids(&pid_file), "a");
    }
    // (b) shutdown during the handshake; (c) while a set_tracked call is pending.
    for (tag, method) in [("b", "initialize"), ("c", "watch.set_tracked")] {
        let (_tmp, root, _state, trace, _head) = forge_build_with_pr(&[]);
        let pid_file = root.join("forge.pid");
        forge_supervised_config(
            &root,
            &[
                "--hang-method",
                method,
                "--spawn-descendant",
                "--pid-file",
                pid_file.to_str().unwrap(),
            ],
        );
        if method == "watch.set_tracked" {
            second_build(&root, "two");
        }
        let sup = RunningSupervisor::start(&root);
        if method == "watch.set_tracked" {
            assert!(wait_until(Duration::from_secs(20), || !traced_requests(
                &trace,
                "watch.start"
            )
            .is_empty()));
            link_pr(&root, "two", 7);
        }
        assert!(
            wait_until(Duration::from_secs(20), || !traced_requests(&trace, method)
                .is_empty()),
            "{tag}: barrier"
        );
        let pids = read_pids(&pid_file);
        assert_eq!(pids.len(), 2, "{tag}");
        assert_prompt_exit(sup, &pids, tag);
    }
    // (d) shutdown while the finalizer's refresh step runs a hung `git fetch`.
    {
        let (_tmp, root, _state, _trace, _head) = forge_build_with_pr(&[]);
        let events = forge_supervised_config(&root, &[]);
        let marker = root.join("ssh.pids");
        let script = root.join("fake-ssh.sh");
        support::write_exec(
            &script,
            format!(
                "#!/bin/sh\nsleep 300 &\necho \"$$ $!\" > {}\nwait\n",
                marker.display()
            ),
        );
        run_git(
            &root,
            &["remote", "add", "origin", "ssh://ab-test.invalid/x"],
        );
        run_git(
            &root,
            &["config", "core.sshCommand", script.to_str().unwrap()],
        );
        let sup = RunningSupervisor::start(&root);
        append_jsonl(&events, &pr_merged_event("ab/feat", "abcabcabcabc"));
        assert!(
            wait_until(Duration::from_secs(30), || read_pids(&marker).len() == 2),
            "d: hung fetch barrier"
        );
        let pids = read_pids(&marker);
        assert_prompt_exit(sup, &pids, "d");
        let j = journal(&root, "feat");
        assert_eq!(
            j.refresh_state, "pending",
            "d: interrupted refresh stays pending"
        );
    }
}

/// F14 (e)/(f): shutdown while the finalizer's ticket step talks to a hung external ticket
/// adapter (during `initialize`, then during `ticket.update`).
#[test]
fn hung_ticket_adapter_in_finalizer_does_not_stall_supervisor_exit() {
    use autobuild::board::finalize::FinalizeStep;
    use autobuild::finalize::FinalizePoint;
    let ticket_script =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_ticket_adapter.py");
    for (tag, method) in [("f", "ticket.update"), ("e", "initialize")] {
        let tmp = init_temp_repo("main");
        let root = tmp.path().to_path_buf();
        let state = root.join("tickets.json");
        let trace = root.join("tickets.trace");
        let pid_log = root.join("tickets.pids");
        let runner = root.join("noop.sh");
        support::write_exec(&runner, "#!/bin/sh\nexit 0\n");
        let cfg = |extra: &[&str]| {
            let mut v = vec![
                "python3".to_string(),
                ticket_script.display().to_string(),
                "--state-file".to_string(),
                state.display().to_string(),
            ];
            v.extend(extra.iter().map(|s| s.to_string()));
            format!(
                "base_branch = \"main\"\n[director]\nmode = \"interactive\"\n[runtime]\npoll_interval_ms = 50\n[roles.default]\nrunner = \"cmd:{}\"\n[tickets]\nsource = \"command\"\ncommand = {}\n[verify]\ncommands = [\"true\"]\n",
                runner.display(),
                toml_string_array(&v)
            )
        };
        write_config(&root, &cfg(&[]));
        let d = svc(&root, "director", None);
        d.init(false).unwrap();
        let t = d.ticket_create("Feature", "Spec", "ready", None).unwrap();
        d.build_start(&t.id, Some("ext"), None).unwrap();
        let res = d.merge_complete_with_hooks(
            "ext",
            true,
            Some(crash_at(FinalizePoint::BeforeStep(FinalizeStep::Ticket))),
        );
        assert!(res.is_err());
        board(&root).expire_lease_for_tests("finalize:ext").unwrap();

        // Every adapter process now hangs on `method` (for (e) the ticket watch's handshake
        // hangs too); each process is logged to `pid_log`.
        write_config(
            &root,
            &cfg(&[
                "--hang-method",
                method,
                "--spawn-descendant",
                "--pid-log",
                pid_log.to_str().unwrap(),
                "--trace-file",
                trace.to_str().unwrap(),
            ]),
        );
        let sup = RunningSupervisor::start(&root);
        assert!(
            wait_until(Duration::from_secs(30), || fs::read_to_string(&trace)
                .unwrap_or_default()
                .contains(method)),
            "{tag}: barrier"
        );
        thread::sleep(Duration::from_millis(200));
        let pids = read_pids(&pid_log);
        assert!(!pids.is_empty());
        assert_prompt_exit(sup, &pids, tag);
        let j = journal(&root, "ext");
        assert_eq!(j.ticket_state, "pending", "{tag}");
        assert_eq!(j.ticket_attempts, 0, "{tag}: a stop is not an attempt");
        assert_eq!(count_msgs(&root, "merges", "to `done` failed"), 0, "{tag}");

        // The next start completes the step.
        write_config(&root, &cfg(&[]));
        let _sup = RunningSupervisor::start(&root);
        assert!(
            wait_until(Duration::from_secs(30), || journal(&root, "ext")
                .is_complete()),
            "{tag}: {:?}",
            journal(&root, "ext")
        );
        assert_eq!(journal(&root, "ext").ticket_state, "done");
    }
}

/// Review #1508 finding 2: Supervisor shutdown while finalization cleanup is inside the
/// repository's `reference-transaction` hook (`branch -D`). The bounded, stop-aware cleanup Git
/// child is killed with its process group (hook + descendant), the Supervisor exits promptly,
/// and the cleanup step stays pending; the next start completes it.
#[test]
fn shutdown_during_cleanup_ref_hook_is_bounded() {
    use autobuild::board::finalize::FinalizeStep;
    use autobuild::finalize::FinalizePoint;
    let (_tmp, root) = repo_with_build("feat");
    let d = svc(&root, "director", None);
    commit_and_verify(&d, "feat");
    merge_with_hooks(
        &root,
        "feat",
        Some(crash_at(FinalizePoint::BeforeStep(FinalizeStep::Cleanup))),
    )
    .unwrap_err();
    board(&root)
        .expire_lease_for_tests("finalize:feat")
        .unwrap();
    assert_eq!(journal(&root, "feat").cleanup_state, "pending");

    let runner = root.join("noop.sh");
    support::write_exec(&runner, "#!/bin/sh\nexit 0\n");
    write_config(
        &root,
        &format!(
            "base_branch = \"main\"\n[director]\nmode = \"interactive\"\n[runtime]\npoll_interval_ms = 50\n[roles.default]\nrunner = \"cmd:{}\"\n[verify]\ncommands = [\"true\"]\n",
            runner.display()
        ),
    );
    // A hook that hangs (with a descendant) only for the deletion of `ab/feat`.
    let pids = root.join("hook.pids");
    let hook = root.join(".git/hooks/reference-transaction");
    support::write_exec(
        &hook,
        format!(
            "#!/bin/sh\ninput=$(cat)\ncase \"$input\" in *refs/heads/ab/feat*) ;; *) exit 0 ;; esac\necho $$ >> {p}\nsleep 60 &\necho $! >> {p}\nwait\n",
            p = pids.display()
        ),
    );

    let sup = RunningSupervisor::start(&root);
    assert!(
        wait_until(Duration::from_secs(30), || read_pids(&pids).len() >= 2),
        "barrier: cleanup entered the ref hook"
    );
    let hook_pids = read_pids(&pids);
    assert_prompt_exit(sup, &hook_pids, "cleanup-ref-hook");
    let j = journal(&root, "feat");
    assert_eq!(
        j.cleanup_state, "pending",
        "an interrupted cleanup stays pending"
    );
    assert!(!j.is_complete());
    assert!(
        !run_git(&root, &["branch", "--list", "ab/feat"]).is_empty(),
        "the killed hook aborted the ref transaction"
    );

    // Without the hang, the next start completes cleanup.
    fs::remove_file(&hook).unwrap();
    let _sup = RunningSupervisor::start(&root);
    assert!(
        wait_until(Duration::from_secs(30), || journal(&root, "feat")
            .is_complete()),
        "{:?}",
        journal(&root, "feat")
    );
    assert_eq!(
        journal(&root, "feat").cleanup_result.as_deref(),
        Some("removed")
    );
    assert!(run_git(&root, &["branch", "--list", "ab/feat"]).is_empty());
}

/// F14 (a) through a real `ab up` subprocess: SIGTERM ⇒ exit within 15s, adapter and its
/// descendant dead.
#[test]
fn ab_up_sigterm_with_hung_forge_adapter_exits_promptly() {
    let (_tmp, root, _state, trace, _head) = forge_build_with_pr(&[]);
    let pid_file = root.join("forge.pid");
    forge_supervised_config(
        &root,
        &["--hung-teardown", "--pid-file", pid_file.to_str().unwrap()],
    );
    let mut child = ab_cmd(&root)
        .args(["up", "--no-ui"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    assert!(wait_until(Duration::from_secs(30), || read_pids(&pid_file)
        .len()
        == 2
        && !traced_requests(&trace, "watch.start").is_empty()));
    let pids = read_pids(&pid_file);
    // SAFETY: plain signal to our own child.
    unsafe {
        libc::kill(child.id() as i32, libc::SIGTERM);
    }
    let t0 = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if t0.elapsed() > Duration::from_secs(15) {
            let _ = child.kill();
            panic!("ab up did not exit within 15s of SIGTERM");
        }
        thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "{status:?}");
    for p in pids {
        assert!(
            wait_until(Duration::from_secs(5), || !pid_alive(p)),
            "pid {p} survived"
        );
    }
}

/// A coder runner that records `<pid> <pgid>` in `<dir>/coder.started`, heartbeats a file into
/// its cwd (the worktree) every 100ms, and touches `<dir>/coder.term` on SIGTERM.
fn heartbeat_runner(dir: &Path) -> PathBuf {
    let script = dir.join("coder-runner.sh");
    support::write_exec(
        &script,
        format!(
            "#!/bin/sh\ntrap 'touch {d}/coder.term; exit 143' TERM\ncat >/dev/null\necho \"$$ $(ps -o pgid= -p $$ | tr -d ' ')\" > {d}/coder.tmp && mv {d}/coder.tmp {d}/coder.started\nwhile true; do date > heartbeat.txt 2>/dev/null; sleep 0.1; done\n",
            d = dir.display()
        ),
    );
    script
}

fn add_coder_runner(root: &Path, script: &Path) {
    let mut cfg = fs::read_to_string(root.join("autobuild.toml")).unwrap();
    cfg.push_str(&format!(
        "\n[roles.coder]\nrunner = \"cmd:{}\"\n",
        script.display()
    ));
    write_config(root, &cfg);
}

/// `(id, ended_at, outcome, outcome_cause)`.
type TurnRow = (String, Option<String>, Option<String>, Option<String>);

fn turn_row(root: &Path, actor: &str) -> Option<TurnRow> {
    board(root)
        .conn()
        .query_row(
            "SELECT id, ended_at, outcome, outcome_cause FROM turn_runs WHERE actor = ?1
             ORDER BY started_at DESC LIMIT 1",
            [actor],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .ok()
}

/// F10.
#[test]
fn event_pr_merged_terminates_active_turn_before_cleanup() {
    let (_tmp, root, _state, _trace, _head) = forge_build_with_pr(&[]);
    let events = forge_supervised_config(&root, &[]);
    let side = TempDir::new().unwrap();
    add_coder_runner(&root, &heartbeat_runner(side.path()));
    let d = svc(&root, "director", None);
    let wt = PathBuf::from(
        d.build_show(Some("feat"))
            .unwrap()
            .build
            .worktree_path
            .unwrap(),
    );
    d.spawn_specialist("coder", "work", None, Some("feat"), false)
        .unwrap();
    let _sup = RunningSupervisor::start(&root);
    let started = side.path().join("coder.started");
    assert!(wait_until(Duration::from_secs(30), || started.exists()));
    let ids = read_pids(&started);

    append_jsonl(&events, &pr_merged_event("ab/feat", "abcabcabcabc"));
    let mut ended_when_removed = None;
    assert!(wait_until(Duration::from_secs(30), || {
        if wt.exists() {
            return false;
        }
        ended_when_removed = Some(turn_row(&root, "coder:feat").and_then(|t| t.1));
        true
    }));
    assert!(
        ended_when_removed.flatten().is_some(),
        "the turn ended before its worktree was removed"
    );
    assert!(side.path().join("coder.term").exists(), "SIGTERM delivered");
    for p in &ids {
        assert!(
            wait_until(Duration::from_secs(5), || !pid_alive(*p)),
            "pid {p}"
        );
    }
    let (_, _, outcome, cause) = turn_row(&root, "coder:feat").unwrap();
    assert_eq!(outcome.as_deref(), Some("interrupted"));
    assert_eq!(cause.as_deref(), Some("build-merged"));
    thread::sleep(Duration::from_millis(300));
    assert!(!wt.exists(), "nothing recreated the removed worktree");
    assert!(wait_until(Duration::from_secs(20), || journal(
        &root, "feat"
    )
    .is_complete()));
    let jobs: i64 = board(&root)
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM specialist_jobs WHERE role = 'coder'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(jobs, 1, "no successor job");
    let done_wakes: i64 = board(&root)
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM wakes WHERE reason = 'specialist_done'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(done_wakes, 0);
    assert_eq!(count_msgs(&root, "feat", "resumes automatically"), 0);
}

/// F11.
#[test]
fn cli_finalize_defers_cleanup_while_turn_active_and_supervisor_completes() {
    let (_tmp, root) = repo_with_build("feat");
    let side = TempDir::new().unwrap();
    let runner = root.join("noop.sh");
    support::write_exec(&runner, "#!/bin/sh\nexit 0\n");
    write_config(
        &root,
        &format!(
            "base_branch = \"main\"\n[director]\nmode = \"interactive\"\n[runtime]\npoll_interval_ms = 50\n[roles.default]\nrunner = \"cmd:{}\"\n[verify]\ncommands = [\"true\"]\n",
            runner.display()
        ),
    );
    add_coder_runner(&root, &heartbeat_runner(side.path()));
    let d = svc(&root, "director", None);
    let wt = PathBuf::from(
        d.build_show(Some("feat"))
            .unwrap()
            .build
            .worktree_path
            .unwrap(),
    );
    d.spawn_specialist("coder", "work", None, Some("feat"), false)
        .unwrap();
    let _sup = RunningSupervisor::start(&root);
    assert!(wait_until(Duration::from_secs(30), || side
        .path()
        .join("coder.started")
        .exists()));
    let turn_id = turn_row(&root, "coder:feat").unwrap().0;

    let out = ab_cmd(&root)
        .args(["--json", "merge", "complete", "feat", "--force"])
        .env("AB_ACTOR", "director")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let res: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(res["cleanup_deferred"], true, "{res}");
    assert_eq!(
        board(&root)
            .get_build_by_slug("feat")
            .unwrap()
            .unwrap()
            .status,
        "merged"
    );
    let deferred = svc(&root, "director", None)
        .msg_read("feat", None, None, 200)
        .unwrap()
        .into_iter()
        .find(|m| m.body.contains("cleanup deferred"))
        .expect("deferred notice")
        .body;
    assert!(deferred.contains(&turn_id), "{deferred}");

    assert!(wait_until(Duration::from_secs(30), || !wt.exists()));
    assert!(side.path().join("coder.term").exists());
    assert!(wait_until(Duration::from_secs(20), || journal(
        &root, "feat"
    )
    .is_complete()));
    assert_eq!(
        count_msgs(
            &root,
            "feat",
            "Cleanup for `feat`: worktree and branch removed"
        ),
        1
    );
}

fn insert_turn_row(root: &Path, id: &str, holder: &str, hold: Option<&str>, pgid: Option<i64>) {
    let b = board(root);
    let build = b.get_build_by_slug("feat").unwrap().unwrap();
    b.conn()
        .execute(
            "INSERT INTO turn_runs (id, actor, build_id, runner, started_at, transcript_path,
                                    supervisor_holder, reconcile_hold, proc_pgid)
             VALUES (?1, 'coder:feat', ?2, 'cmd:true', '2026-01-01T00:00:00+00:00', 'runs/x.log',
                     ?3, ?4, ?5)",
            rusqlite::params![id, build.id, holder, hold, pgid],
        )
        .unwrap();
}

fn close_turn_row(root: &Path, id: &str) {
    board(root)
        .conn()
        .execute(
            "UPDATE turn_runs SET ended_at = '2026-01-01T00:01:00+00:00', outcome = 'interrupted',
             reconcile_hold = NULL WHERE id = ?1",
            [id],
        )
        .unwrap();
}

/// F21.
#[test]
fn cleanup_gate_fails_closed_for_held_and_unowned_turns() {
    for variant in ["held", "unowned"] {
        let (_tmp, root, _state, trace, _head) = forge_build_with_pr(&[]);
        let events = forge_supervised_config(&root, &[]);
        let wt = PathBuf::from(
            &svc(&root, "director", None)
                .build_show(Some("feat"))
                .unwrap()
                .build
                .worktree_path
                .unwrap(),
        );
        let _sup = RunningSupervisor::start(&root);
        assert!(wait_until(Duration::from_secs(20), || !traced_requests(
            &trace,
            "watch.start"
        )
        .is_empty()));
        let mut sleeper = None;
        match variant {
            "held" => insert_turn_row(&root, "trn_held", "sup|other|1", Some("test hold"), None),
            _ => {
                use std::os::unix::process::CommandExt;
                let child = Command::new("sleep")
                    .arg("300")
                    .process_group(0)
                    .spawn()
                    .unwrap();
                insert_turn_row(
                    &root,
                    "trn_foreign",
                    "sup|other|1",
                    None,
                    Some(i64::from(child.id())),
                );
                sleeper = Some(child);
            }
        }
        let turn = if variant == "held" {
            "trn_held"
        } else {
            "trn_foreign"
        };
        append_jsonl(&events, &pr_merged_event("ab/feat", "abcabcabcabc"));
        assert!(wait_until(Duration::from_secs(20), || count_msgs(
            &root,
            "feat",
            "cleanup deferred"
        ) == 1));
        assert_eq!(
            board(&root)
                .get_build_by_slug("feat")
                .unwrap()
                .unwrap()
                .status,
            "merged"
        );
        let notice = svc(&root, "director", None)
            .msg_read("feat", None, None, 200)
            .unwrap()
            .into_iter()
            .find(|m| m.body.contains("cleanup deferred"))
            .unwrap()
            .body;
        assert!(notice.contains(turn), "{variant}: {notice}");
        thread::sleep(Duration::from_millis(1500)); // several finalizer passes
        assert!(wt.exists(), "{variant}: fail closed");
        if let Some(child) = &sleeper {
            assert!(
                pid_alive(child.id() as i32),
                "an unowned turn is never signalled"
            );
        }
        assert_eq!(journal(&root, "feat").cleanup_state, "pending");

        close_turn_row(&root, turn);
        assert!(
            wait_until(Duration::from_secs(20), || !wt.exists()),
            "{variant}: cleanup completes once the turn ends"
        );
        assert!(wait_until(Duration::from_secs(20), || journal(
            &root, "feat"
        )
        .is_complete()));
        assert_eq!(
            count_msgs(
                &root,
                "feat",
                "Cleanup for `feat`: worktree and branch removed"
            ),
            1,
            "{variant}"
        );
        if let Some(mut child) = sleeper {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn launch_coder(
    root: &Path,
    slug: &str,
    job_id: &str,
    turn_id: &str,
) -> Result<(), autobuild::board::lifecycle::LaunchRefusal> {
    use autobuild::board::lifecycle::{LaunchSpec, SpecialistLaunch};
    let mut b = board(root);
    let build = b.get_build_by_slug(slug).unwrap().unwrap();
    let transcript = format!("runs/{turn_id}.log");
    let actor = format!("coder:{slug}");
    let lease = format!("worktree-write:{slug}");
    let spec = LaunchSpec {
        turn_id,
        actor: &actor,
        build_id: Some(&build.id),
        runner: "cmd:true",
        model: None,
        transcript_path: &transcript,
        supervisor_holder: None,
        lease_holder: None,
        resumed_from_turn_id: None,
        runner_session_id: None,
        session_source: None,
        prompt_delivery: None,
        claimed_wake_ids: &[],
        specialist: Some(SpecialistLaunch {
            job_id,
            write_lease: Some((&lease, 300)),
        }),
        resume: None,
        capture: None,
        review_turns_interval: 0,
    };
    b.launch_turn_captured(&spec).unwrap().map(|_| ())
}

/// F22.
#[test]
fn launch_vs_finalize_serialization() {
    use autobuild::board::finalize::FinalizeCommit;
    use autobuild::board::lifecycle::LaunchRefusal;

    // Finalize first ⇒ the launch is refused and the queued job was cancelled by the drain.
    let (_tmp, root) = repo_with_build("feat");
    let mut b = board(&root);
    let build = b.get_build_by_slug("feat").unwrap().unwrap();
    let job = b
        .enqueue_specialist_job(&build.id, "coder", None, "work", true, false)
        .unwrap();
    b.commit_build_finalization(
        None,
        &FinalizeCommit::local_merge(&build.id, "director", "sha"),
    )
    .unwrap();
    drop(b);
    assert_eq!(
        launch_coder(&root, "feat", &job.id, "trn_late"),
        Err(LaunchRefusal::BuildFinished)
    );
    assert!(board(&root).get_turn_run("trn_late").unwrap().is_none());
    let status: String = board(&root)
        .conn()
        .query_row(
            "SELECT status FROM specialist_jobs WHERE id = ?1",
            [&job.id],
            |r| r.get(0),
        )
        .unwrap();
    assert_ne!(status, "queued", "the commit drain cancelled the job");
    assert_ne!(status, "running");

    // Launch first ⇒ cleanup deferred until the turn ends, then completed.
    let (_tmp2, root2) = repo_with_build("feat");
    let wt = PathBuf::from(
        &board(&root2)
            .get_build_by_slug("feat")
            .unwrap()
            .unwrap()
            .worktree_path
            .unwrap(),
    );
    let mut b = board(&root2);
    let build = b.get_build_by_slug("feat").unwrap().unwrap();
    let job = b
        .enqueue_specialist_job(&build.id, "coder", None, "work", true, false)
        .unwrap();
    drop(b);
    launch_coder(&root2, "feat", &job.id, "trn_first").unwrap();
    board(&root2)
        .commit_build_finalization(
            None,
            &FinalizeCommit::local_merge(&build.id, "director", "sha"),
        )
        .unwrap();
    let out = run_cli_finalization(&root2, "feat");
    assert!(matches!(
        out.cleanup,
        Some(autobuild::finalize::CleanupReport::Deferred { .. })
    ));
    assert!(wt.exists());
    end_turn(&root2, "trn_first");
    let out = run_cli_finalization(&root2, "feat");
    assert!(out.finalization_complete, "{:?}", out.status);
    assert!(!wt.exists());

    // Stress (not a deterministic interleaving): a queued job and `event.pr_merged` in the
    // same tick window, 20 builds ⇒ never a turn started after that build's merge commit.
    let (_tmp3, root3, _state, trace, _head) = forge_build_with_pr(&[]);
    let events = forge_supervised_config(&root3, &[]);
    let slugs: Vec<String> = (0..20).map(|i| format!("s{i}")).collect();
    for s in &slugs {
        second_build(&root3, s);
    }
    let _sup = RunningSupervisor::start(&root3);
    assert!(wait_until(Duration::from_secs(20), || !traced_requests(
        &trace,
        "watch.start"
    )
    .is_empty()));
    let d = svc(&root3, "director", None);
    for s in &slugs {
        d.spawn_specialist("coder", "work", None, Some(s), false)
            .unwrap();
        append_jsonl(
            &events,
            &json!({"notify": "event.pr_merged", "params": {
                "branch": format!("ab/{s}"), "target_branch": "main",
                "merge_commit_sha": "abcabcabcabc", "merged_by": "octo"}}),
        );
    }
    assert!(wait_until(Duration::from_secs(60), || slugs.iter().all(
        |s| journal_opt(&root3, s).is_some_and(|j| j.is_complete())
    )));
    let late: i64 = board(&root3)
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM turn_runs t JOIN build_finalizations f ON f.build_id = t.build_id
             WHERE t.started_at > f.created_at",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(late, 0, "no turn launched after its build's merge commit");
}

// --- T-71: forge protocol polish -----------------------------------------------------------------

fn msg_count(root: &Path, channel: &str) -> usize {
    svc(root, "director", None)
        .msg_read(channel, None, None, 500)
        .unwrap()
        .len()
}

fn ab_ok(root: &Path, actor: &str, args: &[&str]) -> String {
    let out = ab_cmd(root)
        .args(args)
        .env("AB_ACTOR", actor)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "ab {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Item 3: a repeat approval of the same PR at the same verified SHA posts no new notice;
/// relinking the PR or a new SHA re-arms it.
#[test]
fn merge_approve_requeue_is_idempotent() {
    let (_tmp, root, state, _trace, head) = forge_build_with_pr(&["--merge-mode", "queued"]);
    let d = svc(&root, "director", None);
    let queued = "queued for merge (auto-merge/merge queue)";

    let first = d
        .merge_approve_with("feat", &approve_opts(None, false, false))
        .unwrap();
    assert_eq!(first.outcome, "queued");
    assert!(first.warnings.is_empty(), "{:?}", first.warnings);
    let second = d
        .merge_approve_with("feat", &approve_opts(None, false, false))
        .unwrap();
    assert_eq!(second.outcome, "queued");
    assert!(
        second
            .warnings
            .iter()
            .any(|w| w.contains("was already queued for merge") && w.contains("PR #42")),
        "{:?}",
        second.warnings
    );
    assert_eq!(count_msgs(&root, "merges", queued), 1);
    assert_eq!(count_msgs(&root, "feat", queued), 1);

    // Relink to another PR (same verified SHA): a fresh notice naming it.
    seed_pr(&state, 43, "ab/feat", &head);
    ab_ok(
        &root,
        "director",
        &[
            "build",
            "update",
            "--build",
            "feat",
            "--pr",
            "https://forge.example/o/r/pull/43",
        ],
    );
    let third = d
        .merge_approve_with("feat", &approve_opts(None, false, false))
        .unwrap();
    assert!(third.warnings.is_empty(), "{:?}", third.warnings);
    assert_eq!(count_msgs(&root, "merges", queued), 2);
    assert_eq!(count_msgs(&root, "feat", queued), 2);
    assert_eq!(
        count_msgs(&root, "merges", &format!("PR #43 for `feat` {queued}")),
        1
    );

    // A new verified SHA re-arms.
    let wt = PathBuf::from(
        d.build_show(Some("feat"))
            .unwrap()
            .build
            .worktree_path
            .unwrap(),
    );
    fs::write(wt.join("second.txt"), "second change\n").unwrap();
    run_git(&wt, &["add", "."]);
    run_git(&wt, &["commit", "-m", "second change"]);
    let receipt = d.verify_build(Some("feat")).unwrap();
    assert!(receipt.clean && receipt.passed);
    let head2 = run_git(&wt, &["rev-parse", "HEAD"]);
    assert_ne!(head2, head);
    seed_pr(&state, 43, "ab/feat", &head2);
    d.merge_approve_with("feat", &approve_opts(None, false, false))
        .unwrap();
    assert_eq!(count_msgs(&root, "merges", queued), 3);
    assert_eq!(count_msgs(&root, "feat", queued), 3);
}

/// Item 3 (#1879): a relink while `pr.merge` is in flight never stamps the new PR with the old
/// PR's queued result; the approval is refused as stale and the new PR's first approval posts.
#[test]
fn merge_approve_relink_during_queued_rpc_is_stale() {
    let (_tmp, root, state, trace, head) = forge_build_with_pr(&["--merge-mode", "queued"]);
    seed_pr(&state, 43, "ab/feat", &head);
    let canonical = fs::canonicalize(&root).unwrap();
    let hook = format!(
        "{} build update --build feat --pr {}",
        shell_quote(&ab_bin().display().to_string()),
        shell_quote("https://forge.example/o/r/pull/43"),
    );
    let pin_root = format!("AB_REPO_ROOT={}", canonical.display());
    let with_hook = forge_cmd(
        &state,
        &trace,
        &[
            "--merge-mode",
            "queued",
            "--pre-merge-exec",
            &hook,
            "--pre-merge-env",
            &pin_root,
            "--pre-merge-env",
            "AB_ACTOR=director",
        ],
    );
    write_config(&root, &forge_config(&with_hook));
    let before = board(&root).get_build_by_slug("feat").unwrap().unwrap();
    assert_ne!(before.stage, "merging");
    let merges_before = msg_count(&root, "merges");

    let err = svc(&root, "director", None)
        .merge_approve_with("feat", &approve_opts(None, false, false))
        .unwrap_err();
    let text = format!("{err:#}");
    assert!(text.contains("forge queued PR #42 for `feat`"), "{text}");
    assert!(text.contains("relinked to PR #43"), "{text}");
    assert!(text.contains("approval was NOT recorded"), "{text}");
    let after = board(&root).get_build_by_slug("feat").unwrap().unwrap();
    assert_eq!(after.pr_number, Some(43), "the hook relinked mid-RPC");
    assert_eq!(after.stage, before.stage);
    assert_eq!(after.merge_approved_sha, before.merge_approved_sha);
    assert_eq!(after.merge_approved_by, before.merge_approved_by);
    assert!(
        board(&root)
            .get_active_lease("merge:main")
            .unwrap()
            .is_none()
    );
    let queued = "queued for merge (auto-merge/merge queue)";
    assert_eq!(count_msgs(&root, "merges", queued), 0);
    assert_eq!(
        count_msgs(&root, "merges", "forge queued PR #42 for `feat`"),
        1
    );
    assert_eq!(msg_count(&root, "merges"), merges_before + 1);

    // Without the hook, approving the currently linked PR posts its first notice (not deduped).
    write_config(
        &root,
        &forge_config(&forge_cmd(&state, &trace, &["--merge-mode", "queued"])),
    );
    let res = svc(&root, "director", None)
        .merge_approve_with("feat", &approve_opts(None, false, false))
        .unwrap();
    assert_eq!(res.outcome, "queued");
    assert!(res.warnings.is_empty(), "{:?}", res.warnings);
    assert_eq!(
        count_msgs(&root, "merges", &format!("PR #43 for `feat` {queued}")),
        1
    );
    assert_eq!(
        count_msgs(&root, "feat", &format!("PR #43 for `feat` {queued}")),
        1
    );
    let b = board(&root).get_build_by_slug("feat").unwrap().unwrap();
    assert_eq!(b.stage, "merging");
    assert_eq!(b.merge_approved_sha.as_deref(), Some(head.as_str()));
}

/// Item 4: `sha_mismatch` without `data` falls back to the cached PR head and keeps the
/// adapter's message.
#[test]
fn merge_approve_sha_mismatch_without_data_uses_cached_head_and_message() {
    let (_tmp, root, _state, _trace, _head) =
        forge_build_with_pr(&["--fail-method", "pr.merge", "--fail-code", "-32007"]);
    let d = svc(&root, "director", None);
    let err = d
        .merge_approve_with("feat", &approve_opts(None, false, false))
        .unwrap_err();
    let text = format!("{err:#}");
    assert!(
        text.contains("PR #42 head unknown does not match"),
        "{text}"
    );
    assert!(
        text.contains("Adapter: injected failure for pr.merge"),
        "{text}"
    );

    let id = board(&root).get_build_by_slug("feat").unwrap().unwrap().id;
    board(&root)
        .apply_forge_pr_observation(
            None,
            &id,
            &autobuild::board::forge::PrObservation {
                head_sha: Some("feedfacecafe0123"),
                ..Default::default()
            },
        )
        .unwrap();
    let err = d
        .merge_approve_with("feat", &approve_opts(None, false, false))
        .unwrap_err();
    let text = format!("{err:#}");
    assert!(
        text.contains("PR #42 head feedfac (last observed) does not match"),
        "{text}"
    );
    assert!(
        text.contains("Adapter: injected failure for pr.merge"),
        "{text}"
    );
    assert!(
        board(&root)
            .get_active_lease("merge:main")
            .unwrap()
            .is_none()
    );
}

/// Item 5: a `--local` landing on a PR-linked build keeps the cached forge state.
#[test]
fn merge_approve_local_on_pr_build_keeps_forge_pr_state() {
    let (_tmp, root, _state, _trace, _head) = forge_build_with_pr(&[]);
    let res = svc(&root, "director", None)
        .merge_approve_with("feat", &approve_opts(None, false, true))
        .unwrap();
    assert_eq!(res.path, "local");
    let b = board(&root).get_build_by_slug("feat").unwrap().unwrap();
    assert_eq!(b.status, "merged");
    assert_eq!(b.pr_state.as_deref(), Some("open"));
    assert_eq!(journal(&root, "feat").source, "local_merge");
    assert_eq!(
        b.pr_label().as_deref(),
        Some("PR #42 [open; landed locally]")
    );
    let show = ab_ok(&root, "user", &["build", "show", "feat"]);
    assert!(
        show.contains("landing: local merge (PR not merged on the forge)"),
        "{show}"
    );
    let status = ab_ok(&root, "user", &["status", "--all"]);
    assert!(
        status.contains("| PR #42 open; landed locally]"),
        "{status}"
    );
}

/// Item 6a/6b: the status line names the PR once; `build update --pr` echoes the link.
#[test]
fn build_update_pr_echoes_link_and_status_names_pr_once() {
    let (_tmp, root, _state, _trace, _head) = forge_build_with_pr(&[]);
    let out = ab_ok(
        &root,
        "director",
        &[
            "build",
            "update",
            "--build",
            "feat",
            "--pr",
            "https://forge.example/o/r/pull/42",
        ],
    );
    assert!(out.contains("  pr: PR #42 [open]"), "{out}");
    let out = ab_ok(
        &root,
        "director",
        &["build", "update", "--build", "feat", "--clear-pr"],
    );
    assert!(out.contains("  pr: cleared"), "{out}");
    let out = ab_ok(
        &root,
        "director",
        &["build", "update", "--build", "feat", "--summary", "x"],
    );
    assert!(!out.contains("pr:"), "{out}");
    ab_ok(
        &root,
        "director",
        &[
            "build",
            "update",
            "--build",
            "feat",
            "--pr",
            "https://forge.example/o/r/pull/42",
        ],
    );

    svc(&root, "director", None)
        .merge_approve_with("feat", &approve_opts(None, false, false))
        .unwrap();
    let status = ab_ok(&root, "user", &["status", "--all"]);
    let line = status
        .lines()
        .find(|l| l.contains("feat ["))
        .unwrap_or_else(|| panic!("{status}"));
    assert_eq!(line.matches("PR #42").count(), 1, "{line}");
    assert!(line.contains("| PR #42 merged]"), "{line}");
    assert!(
        line.contains("Merged into target branch via the forge"),
        "{line}"
    );
}

/// Item 6c: approving an already merged and finalized build is a successful no-op.
#[test]
fn merge_approve_on_finalized_build_is_noop_success() {
    // (a) complete journal.
    let (_tmp, root, _state, trace, _head) = forge_build_with_pr(&[]);
    let d = svc(&root, "director", None);
    let merged = d
        .merge_approve_with("feat", &approve_opts(None, false, false))
        .unwrap();
    let merges = msg_count(&root, "merges");
    let build_msgs = msg_count(&root, "feat");
    let pr_merges = traced_requests(&trace, "pr.merge").len();
    let again = d
        .merge_approve_with("feat", &approve_opts(None, false, false))
        .unwrap();
    assert_eq!(again.outcome, "already_merged");
    assert!(!again.resumed);
    assert_eq!(again.path, "forge");
    assert_eq!(again.merged_sha, merged.merged_sha);
    assert_eq!(again.merged_sha_kind, merged.merged_sha_kind);
    assert_eq!(msg_count(&root, "merges"), merges);
    assert_eq!(msg_count(&root, "feat"), build_msgs);
    assert_eq!(traced_requests(&trace, "pr.merge").len(), pr_merges);
    let out = ab_cmd(&root)
        .args(["merge", "approve", "feat"])
        .env("AB_ACTOR", "director")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("`feat` is already merged and finalized")
    );

    // (c) a non-director/non-user actor is still refused.
    let lead = svc(&root, "lead:feat", Some("feat"));
    assert!(
        lead.merge_approve_with("feat", &approve_opts(None, false, false))
            .is_err()
    );

    // (b) a pre-journal merged row reports no SHA.
    let (_tmp2, root2) = repo_with_build("old");
    board(&root2)
        .conn()
        .execute(
            "UPDATE builds SET status = 'merged', stage = 'merged' WHERE slug = 'old'",
            [],
        )
        .unwrap();
    let res = svc(&root2, "director", None)
        .merge_approve_with("old", &approve_opts(None, false, false))
        .unwrap();
    assert_eq!(res.outcome, "already_merged");
    assert_eq!(res.merged_sha, None);
    assert_eq!(res.path, "local");
    assert!(!res.resumed);
}

// --- T-79: `pr.merge` host timeout ---------------------------------------------------------------
//
// Fast tests scale the bounds through the test seams, keeping session < response delay < merge
// bound. The host uses blocking threads with `Instant` deadlines, so paused time does not apply.

/// B2: the production default (no override) gives `pr.merge` more than the old 30s.
#[test]
fn production_merge_timeout_default_exceeds_30s() {
    use autobuild::forge::client::{DEFAULT_RPC_TIMEOUT, ForgeAdapterClient, PR_MERGE_RPC_TIMEOUT};

    let tmp = init_temp_repo("main");
    let root = tmp.path();
    let (cfg, _, _) = forge_test_config(root, &[]);
    let client = ForgeAdapterClient::for_config(root, &cfg).unwrap();
    assert_eq!(client.merge_timeout(), PR_MERGE_RPC_TIMEOUT);
    assert!(client.merge_timeout() > Duration::from_secs(30));
    assert!(client.merge_timeout() > DEFAULT_RPC_TIMEOUT);
    assert_eq!(PR_MERGE_RPC_TIMEOUT, ab_forge_protocol::PR_MERGE_TIMEOUT);
    // The Service path `ab merge approve` uses does not override it in production.
    let svc_client = svc(root, "director", None).forge_merge_client().unwrap();
    assert_eq!(svc_client.merge_timeout(), PR_MERGE_RPC_TIMEOUT);
}

#[test]
fn client_pr_merge_uses_its_own_timeout_not_the_default() {
    use ab_forge_protocol::{PrGetParams, PrMergeParams, PrMergeStatus};
    use autobuild::forge::client::ForgeAdapterClient;

    let tmp = init_temp_repo("main");
    let root = tmp.path();
    let (cfg, state, _) = forge_test_config(root, &["--merge-respond-delay-ms", "3000"]);
    seed_pr(&state, 42, "ab/feat", "aaaa");
    let merged = ForgeAdapterClient::for_config(root, &cfg)
        .unwrap()
        .with_timeout(Duration::from_secs(2))
        .with_merge_timeout(Duration::from_secs(20))
        .pr_merge(&PrMergeParams {
            pr_number: Some(42),
            head_sha: "aaaa".into(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(merged.status, PrMergeStatus::Merged);

    // Other methods keep the (short) session deadline.
    let (cfg, _, _) = forge_test_config(root, &["--hang-method", "pr.get"]);
    let err = ForgeAdapterClient::for_config(root, &cfg)
        .unwrap()
        .with_timeout(Duration::from_secs(2))
        .with_merge_timeout(Duration::from_secs(20))
        .pr_get(&PrGetParams {
            include_merge_status: false,
            pr_number: Some(42),
            ..Default::default()
        })
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("timed out waiting for forge adapter"),
        "{err:#}"
    );
}

/// Acceptance 1 (scaled): `pr.merge` answering after the session default still lands.
#[test]
fn merge_approve_succeeds_when_pr_merge_outlasts_default_timeout() {
    let (_tmp, root, _state, trace, _head) =
        forge_build_with_pr(&["--merge-respond-delay-ms", "3000"]);
    let res = svc(&root, "director", None)
        .with_forge_rpc_timeouts(Duration::from_secs(2), Duration::from_secs(20))
        .merge_approve_with("feat", &approve_opts(None, false, false))
        .unwrap();
    assert_eq!(res.path, "forge");
    assert_eq!(res.outcome, "merged");
    assert_eq!(traced_requests(&trace, "pr.merge").len(), 1);
    let b = board(&root);
    assert_eq!(
        b.get_build_by_slug("feat").unwrap().unwrap().status,
        "merged"
    );
    assert!(b.get_active_lease("merge:main").unwrap().is_none());
}

/// Acceptance 2: a `pr.merge` that outlives its bound is reported as "may have landed", leaves
/// the build recoverable, and `ab merge complete` then finalizes it.
#[test]
fn merge_approve_pr_merge_timeout_says_may_have_landed_and_stays_recoverable() {
    let (_tmp, root, _state, trace, _head) =
        forge_build_with_pr(&["--merge-respond-delay-ms", "60000"]);
    let before = board(&root).get_build_by_slug("feat").unwrap().unwrap();
    let started = Instant::now();
    let err = svc(&root, "director", None)
        .with_forge_rpc_timeouts(Duration::from_secs(30), Duration::from_secs(1))
        .merge_approve_with("feat", &approve_opts(None, false, false))
        .unwrap_err();
    // The 30s session budget starts after git preflight and process spawn. Allow for
    // both under load, but catch a 1s merge timeout that slips to the session deadline
    // or waits for the fake's 60s reply.
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(25), "{elapsed:?}");
    let text = format!("{err:#}");
    for needle in [
        "may have landed",
        "within 1s",
        "ab merge complete feat",
        "event.pr_merged",
        "This attempt did not finalize",
        "timed out waiting for forge adapter",
        "response to `pr.merge`",
    ] {
        assert!(text.contains(needle), "missing {needle:?}: {text}");
    }
    assert!(!text.contains("--local"), "{text}");
    assert!(!text.contains("forge outage"), "{text}");
    assert_eq!(traced_requests(&trace, "pr.merge").len(), 1);

    let b = board(&root);
    let after = b.get_build_by_slug("feat").unwrap().unwrap();
    assert_eq!(after.status, before.status);
    assert_eq!(after.stage, before.stage);
    assert!(journal_opt(&root, "feat").is_none());
    assert!(Path::new(after.worktree_path.as_deref().unwrap()).exists());
    run_git(
        &root,
        &["rev-parse", "--verify", after.branch.as_deref().unwrap()],
    );
    let ticket_id = after.ticket_id.clone().unwrap();
    assert_ne!(b.get_ticket(&ticket_id).unwrap().unwrap().status, "done");
    assert!(b.get_active_lease("merge:main").unwrap().is_none());
    assert_eq!(count_msgs(&root, "merges", "Merged `feat`"), 0);

    // The fake landed the merge before stalling: `ab merge complete` confirms and finalizes.
    let res = svc(&root, "director", None)
        .merge_complete("feat", false)
        .unwrap();
    assert!(res.finalization_complete);
    let b = board(&root);
    assert_eq!(
        b.get_build_by_slug("feat").unwrap().unwrap().status,
        "merged"
    );
    assert_eq!(b.get_ticket(&ticket_id).unwrap().unwrap().status, "done");
}

/// `pr.merge` was never sent when `initialize` times out: keep the generic outage advice.
#[test]
fn initialize_timeout_during_merge_is_not_reported_as_may_have_landed() {
    let (_tmp, root, _state, trace, _head) = forge_build_with_pr(&["--hang-method", "initialize"]);
    let err = svc(&root, "director", None)
        .with_forge_rpc_timeouts(Duration::from_secs(1), Duration::from_secs(20))
        .merge_approve_with("feat", &approve_opts(None, false, false))
        .unwrap_err();
    let text = format!("{err:#}");
    assert!(!text.contains("may have landed"), "{text}");
    assert!(
        text.contains("use `ab merge approve feat --local` to land locally during a forge outage"),
        "{text}"
    );
    assert!(traced_requests(&trace, "pr.merge").is_empty());
    assert!(
        board(&root)
            .get_active_lease("merge:main")
            .unwrap()
            .is_none()
    );
}

/// Real-bound acceptance regression: the fake answers `pr.merge` after 35s, past the old 30s
/// bound, under the production defaults (no timeout override). Ignored because it takes ~36s;
/// run it with
/// `cargo test --test forge_adapter merge_approve_pr_merge_succeeds_after_35s_under_default_bound -- --ignored --exact --nocapture`.
#[test]
#[ignore = "takes ~36s; exercises the real production pr.merge bound"]
fn merge_approve_pr_merge_succeeds_after_35s_under_default_bound() {
    let (_tmp, root, _state, trace, _head) =
        forge_build_with_pr(&["--merge-respond-delay-ms", "35000"]);
    let started = Instant::now();
    let res = svc(&root, "director", None)
        .merge_approve_with("feat", &approve_opts(None, false, false))
        .unwrap();
    let elapsed = started.elapsed();
    eprintln!("merge approve returned after {elapsed:?}");
    assert!(elapsed >= Duration::from_secs(35), "{elapsed:?}");
    assert_eq!(res.outcome, "merged");
    assert_eq!(traced_requests(&trace, "pr.merge").len(), 1);
    let b = board(&root);
    assert_eq!(
        b.get_build_by_slug("feat").unwrap().unwrap().status,
        "merged"
    );
    assert!(b.get_active_lease("merge:main").unwrap().is_none());
}

#[test]
fn first_writer_update_migrates_and_checks_turn_and_build() {
    let tmp = init_temp_repo("main");
    let root = tmp.path();
    write_config(root, "base_branch='main'\n[verify]\ncommands=['true']\n");
    let path = board_db_path(root);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let legacy = rusqlite::Connection::open(&path).unwrap();
    legacy
        .execute_batch(include_str!("fixtures/board_schema_pre_hooks.sql"))
        .unwrap();
    legacy
        .execute_batch(
            "INSERT INTO turn_runs(id,actor,build_id,runner,started_at)
        VALUES('live','coder:seed','bld_seed','codex','a');
        INSERT INTO specialist_jobs(id,build_id,role,prompt,write_access,status,created_at,turn_id)
        VALUES('job','bld_seed','coder','link',1,'running','a','live');",
        )
        .unwrap();
    drop(legacy);
    let coder = svc(root, "coder:seed", Some("seed"));
    let update = |slug| {
        coder.build_update_detailed(
            Some(slug),
            None,
            None,
            None,
            None,
            Some(PrLinkArg::Set {
                url: Some("https://github.com/o/r/pull/7".into()),
                number: None,
            }),
        )
    };
    assert_eq!(update("seed").unwrap().pr_number, Some(7));
    assert!(
        update("another")
            .unwrap_err()
            .to_string()
            .contains("own build")
    );
    let change = |turn: &str| {
        ab_cmd(root)
            .env("AB_ACTOR", "coder:seed")
            .env("AB_BUILD", "seed")
            .env("AB_TURN_ID", turn)
            .args(["build", "update", "--pr", "https://github.com/o/r/pull/8"])
            .output()
            .unwrap()
    };
    let stale = change("stale");
    assert!(!stale.status.success());
    assert!(String::from_utf8_lossy(&stale.stderr).contains("own build"));
    let valid = change("live");
    assert!(
        valid.status.success(),
        "{}",
        String::from_utf8_lossy(&valid.stderr)
    );
}

#[test]
fn finalize_ticket_refuses_rebound_tracker_or_superseded_attempt() {
    use autobuild::finalize::{CliGate, FinalizeEnv, run_finalization};
    for rebound in [true, false] {
        let (_tmp, root, _) = external_ticket_build_after_commit();
        insert_supervisor_lease(&root, "sup-A");
        let mut b = board(&root);
        let mut cfg = autobuild::config::Config::load(&root).unwrap();
        let expected = if rebound {
            cfg.tickets.namespace = Some("other".into());
            "different or unresolved tracker"
        } else {
            assert_eq!(b.conn().execute("UPDATE channels SET build_id=NULL WHERE build_id=(SELECT id FROM builds WHERE slug='ext')",[]).unwrap(),1);
            "superseded ticket attempt"
        };
        let state = root.join("tickets.json");
        let before = fs::read(&state).unwrap();
        let gate = CliGate;
        let ctx = supervisor_ctx("sup-A", &gate, std::sync::Arc::new(|_| Ok(())));
        run_finalization(
            &mut b,
            FinalizeEnv {
                repo_root: &root,
                config: &cfg,
            },
            "ext",
            &ctx,
        )
        .unwrap();
        let j = journal(&root, "ext");
        assert_eq!(j.ticket_state, "pending");
        assert!(
            j.last_error
                .as_deref()
                .unwrap_or_default()
                .contains(expected),
            "{:?}",
            j.last_error
        );
        assert_eq!(before, fs::read(state).unwrap());
    }
}

#[test]
fn stopped_cleanup_listing_leaves_worktree_for_retry() -> anyhow::Result<()> {
    use autobuild::board::finalize::FinalizeStep;
    use autobuild::finalize::{
        CliGate, FinalizeCtx, FinalizeEnv, FinalizePoint, RunStatus, run_finalization,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let (_tmp, root) = repo_with_build("feat");
    let d = svc(&root, "director", None);
    commit_and_verify(&d, "feat");
    merge_with_hooks(&root, "feat", Some(crash_at(FinalizePoint::AfterCommit))).unwrap_err();
    let mut b = board(&root);
    let wt = PathBuf::from(b.get_build_by_slug("feat")?.unwrap().worktree_path.unwrap());
    let stop = Arc::new(AtomicBool::new(false));
    let mut ctx = FinalizeCtx::cli(&CliGate);
    ctx.stop = Some(stop.clone());
    ctx.hooks = Some(Arc::new(move |point| {
        if *point == FinalizePoint::BeforeDestructiveGit(FinalizeStep::Cleanup) {
            stop.store(true, Ordering::SeqCst);
        }
        Ok(())
    }));
    let config = autobuild::config::Config::load(&root)?;
    let out = run_finalization(
        &mut b,
        FinalizeEnv {
            repo_root: &root,
            config: &config,
        },
        "feat",
        &ctx,
    )?;
    assert_eq!(out.status, RunStatus::Interrupted);
    assert_eq!(journal(&root, "feat").cleanup_state, "pending");
    assert!(wt.exists());
    d.merge_complete("feat", true)?;
    assert!(!wt.exists());
    assert!(journal(&root, "feat").is_complete());
    Ok(())
}

#[test]
fn pending_change_blocks_writer_admission_launch_and_finalization() -> anyhow::Result<()> {
    use autobuild::board::{finalize::FinalizeCommit, lifecycle::LaunchRefusal};
    let (_tmp, root) = repo_with_build("feat");
    let mut b = board(&root);
    let id = b.get_build_by_slug("feat")?.unwrap().id;
    // Simulate a stale queued launch racing a new reservation. Normal admission
    // prevents this combination, but launch must independently refuse it.
    let job = b.enqueue_specialist_job(&id, "coder", None, "work", true, false)?;
    b.conn().execute("INSERT INTO change_intents(attempt,token,build_id,name,repository_id,branch,physical_path,request,phase)
        VALUES('attempt','token',?,'extra','repo','branch','path','{}','reserved')",[&id])?;
    assert_eq!(
        launch_coder(&root, "feat", &job.id, "trn_pending"),
        Err(LaunchRefusal::WriteLeaseBusy)
    );
    assert!(b.get_turn_run("trn_pending")?.is_none());
    assert!(
        b.enqueue_specialist_job(&id, "coder", None, "more", true, false)
            .unwrap_err()
            .to_string()
            .contains("pending worktree")
    );
    b.enqueue_specialist_job(&id, "tester", None, "inspect", false, false)?;
    let commit = FinalizeCommit::local_merge(&id, "director", "sha");
    assert!(
        b.commit_build_finalization(None, &commit)
            .unwrap_err()
            .to_string()
            .contains("pending worktree")
    );
    assert!(b.get_build_finalization(&id)?.is_none());
    Ok(())
}

#[test]
fn extending_automatic_build_preserves_ticket_and_sibling_across_forge_landings()
-> anyhow::Result<()> {
    use autobuild::{board::NewChange, context::CheckoutBinding};
    for queued in [false, true] {
        let (_tmp, root, state, trace, head) = forge_build_with_pr(if queued {
            &["--merge-mode", "queued"]
        } else {
            &[]
        });
        let mut db = board(&root);
        let b = db.get_build_by_slug("feat")?.unwrap();
        let api = db.single_change(&b.id)?;
        let sibling = root.join("web");
        run_git(&root, &["worktree", "add", "-qb", "web", "web", "main"]);
        let checkout = CheckoutBinding::new(&root)?;
        db.add_change(
            &b.id,
            NewChange {
                name: "web",
                checkout: &checkout,
                worktree_path: &sibling,
                owns_worktree: false,
                branch: "web",
                target_branch: "main",
                head_sha: None,
                integration_change_id: None,
            },
        )?;
        let user = svc(&root, "user", None);
        assert!(user.merge_approve("feat", None, false).is_err());
        let selected =
            svc(&root, "user", None).select_landing(None, Some("feat"), Some(&api.name), None)?;
        let result = selected.merge_approve("feat", None, false)?;
        if queued {
            assert_eq!(result.outcome, "queued");
            assert!(user.build_complete("feat", "unresolved").is_err());
            let mut data: Value = serde_json::from_str(&fs::read_to_string(&state)?)?;
            data["prs"]["42"]["merged"] = json!(true);
            data["prs"]["42"]["base_branch"] = json!("wrong");
            fs::write(&state, data.to_string())?;
            assert!(selected.merge_complete("feat", false).is_err());
            assert_eq!(
                db.get_change(&b.id, &api.name)?.unwrap().landing_state,
                "queued"
            );
            data["prs"]["42"]["base_branch"] = json!("main");
            fs::write(&state, data.to_string())?;
            selected.merge_complete("feat", false)?;
        }
        assert_eq!(
            selected.merge_approve("feat", None, false)?.outcome,
            "already_merged"
        );
        let calls = traced_requests(&trace, "pr.merge");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["params"]["expected_base_branch"], "main");
        assert_eq!(calls[0]["params"]["expected_head_branch"], api.branch);
        assert_eq!(
            db.get_change(&b.id, &api.name)?.unwrap().merge_approved_sha,
            Some(head)
        );
        assert_eq!(
            db.get_change(&b.id, "web")?.unwrap().landing_state,
            "active"
        );
        assert!(Path::new(&api.worktree_path).exists() && sibling.exists());
        let ticket = b.ticket_id.unwrap();
        assert_ne!(db.get_ticket(&ticket)?.unwrap().status, "done");
        assert!(db.get_active_lease(&format!("ticket:{ticket}"))?.is_some());
        assert!(db.list_incomplete_finalizations(false)?.is_empty());
        svc(&root, "user", None)
            .select_landing(None, Some("feat"), Some("web"), None)?
            .merge_complete("feat", true)?;
        let result = user.build_complete("feat", "Joint acceptance")?;
        assert_eq!(result.landed.len(), 2);
        assert!(!result.effects_pending && sibling.exists());
        assert!(!Path::new(&api.worktree_path).exists());
        assert_eq!(db.get_ticket(&ticket)?.unwrap().status, "done");
        selected.merge_complete("feat", false)?;
        selected.merge_approve("feat", None, false)?;
        assert_eq!(traced_requests(&trace, "pr.merge").len(), 1);
    }
    Ok(())
}

#[test]
fn automatic_child_invalidates_only_its_bound_parent_change() -> anyhow::Result<()> {
    use autobuild::{board::NewChange, context::CheckoutBinding};
    let (_tmp, root) = parent_child_repo();
    let mut db = board(&root);
    let parent = db.get_build_by_slug("parent")?.unwrap();
    let api = db.single_change(&parent.id)?;
    let web = root.join(".autobuild/web");
    run_git(
        &root,
        &[
            "worktree",
            "add",
            "-qb",
            "integration-web",
            ".autobuild/web",
            "main",
        ],
    );
    let checkout = CheckoutBinding::new(&root)?;
    db.add_change(
        &parent.id,
        NewChange {
            name: "web",
            checkout: &checkout,
            worktree_path: &web,
            owns_worktree: false,
            branch: "integration-web",
            target_branch: "main",
            head_sha: None,
            integration_change_id: None,
        },
    )?;
    let user = svc(&root, "user", None);
    let verify = |name| user.verify_selected(Some("parent"), None, Some(name), None);
    verify(&api.name)?;
    let sibling = verify("web")?.receipt.id;
    let select =
        |name| svc(&root, "user", None).select_landing(None, Some("parent"), Some(name), None);
    let err = select(&api.name)?
        .merge_approve("parent", None, false)
        .unwrap_err();
    assert!(err.to_string().contains("active child"), "{err}");
    let tic = user.ticket_create("Other consumer", "Body", "ready", Some("integration-web"))?;
    user.build_start(&tic.id, Some("other"), Some("integration-web"))?;
    let direct = user.ticket_create("Direct", "Body", "ready", Some("main"))?;
    user.build_start(&direct.id, Some("direct"), Some("main"))?;
    let err = select("web")?
        .merge_approve("parent", None, false)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("other") && !err.contains("direct") && !err.contains("child,"),
        "{err}"
    );
    let before = wake_count(&root, "lead:parent");
    let outcome = user.merge_approve("child", None, false)?;
    assert!(outcome.parent_verify_invalidated);
    assert_eq!(outcome.parent_build_slug.as_deref(), Some("parent"));
    assert_eq!(
        db.get_change(&parent.id, &api.name)?
            .unwrap()
            .verify_receipt_id,
        None
    );
    assert_eq!(
        db.get_change(&parent.id, "web")?.unwrap().verify_receipt_id,
        Some(sibling)
    );
    user.merge_approve("child", None, false)?;
    assert_eq!(wake_count(&root, "lead:parent"), before + 1);
    verify(&api.name)?;
    select(&api.name)?.merge_approve("parent", None, false)?;
    assert_eq!(
        db.get_change(&parent.id, "web")?.unwrap().landing_state,
        "active"
    );
    Ok(())
}

#[test]
fn approval_refuses_an_already_merged_different_or_unknown_head() {
    let (_tmp, root, state, _, _) = forge_build_with_pr(&[]);
    let mut data: Value = serde_json::from_str(&fs::read_to_string(&state).unwrap()).unwrap();
    let d = svc(&root, "director", None);
    for head in ["different", ""] {
        data["prs"]["42"]["merged"] = json!(true);
        data["prs"]["42"]["state"] = json!("merged");
        data["prs"]["42"]["head_sha"] = json!(head);
        data["prs"]["42"]["merge_commit_sha"] = json!("other-landing");
        fs::write(&state, data.to_string()).unwrap();
        let err = d
            .merge_approve_with("feat", &approve_opts(None, false, false))
            .unwrap_err();
        assert!(format!("{err:#}").contains("approved head"), "{err:#}");
        assert!(journal_opt(&root, "feat").is_none());
    }
}
