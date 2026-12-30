#![cfg(unix)]

use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

use autobuild::board::{CreateTicketOptions, UpdateTicketOptions};
use autobuild::config::supervisor_log_path;
use autobuild::service::Service;
use autobuild::supervisor::{Supervisor, SupervisorLogBuffer, SupervisorLogSink};

mod support;

fn fake_adapter_script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("fake_ticket_adapter.py")
}

/// `[verify].commands` and `sh:` runners, so `ab init --validate` (now an `ab doctor` alias that
/// fails on any error) does not depend on which agent CLIs the host has on `PATH`.
const DOCTOR_READY: &str = "[verify]\ncommands = [\"true\"]\n\n[director]\nrunner = \"sh:true\"\n\n[roles.default]\nrunner = \"sh:true\"\n";

fn ab_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ab"))
}

/// Every `ab` subprocess in this file goes through the shared sanitizer: all inherited `AB_*`
/// removed, cwd + `AB_REPO_ROOT` pinned to the temp repo.
fn ab_cmd(bin: &Path, repo_root: &Path) -> Command {
    support::ab_command(bin, repo_root)
}

fn run_git(dir: &Path, args: &[&str]) {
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
}

fn init_temp_repo(branch: &str) -> TempDir {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    run_git(root, &["init", "-b", branch]);
    run_git(root, &["config", "user.name", "Test User"]);
    run_git(root, &["config", "user.email", "test@example.com"]);
    fs::write(
        root.join(".gitignore"),
        ".autobuild/\n.agents/\n.claude/\nautobuild.toml\n*.json\n*.jsonl\n*.lock\n*.log\n*.sh\ndirector-prompt.txt\n",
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

fn adapter_cmd_args(state_file: &Path, extra_args: &[&str]) -> Vec<String> {
    let mut cmd = vec![
        "python3".to_string(),
        fake_adapter_script().display().to_string(),
        "--state-file".to_string(),
        state_file.display().to_string(),
    ];
    for a in extra_args {
        cmd.push((*a).to_string());
    }
    cmd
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

fn commit_and_verify_build(svc: &Service, slug: &str) {
    let detail = svc.build_show(Some(slug)).unwrap();
    let wt = PathBuf::from(detail.build.worktree_path.as_deref().unwrap());
    fs::write(wt.join(format!("{slug}.txt")), "feature change\n").unwrap();
    run_git(&wt, &["add", "."]);
    run_git(&wt, &["commit", "-m", "implement feature"]);
    let receipt = svc.verify_build(Some(slug)).unwrap();
    assert!(receipt.clean && receipt.passed);
}

#[test]
fn local_source_backward_compatibility_and_intake_dedup() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    write_config(
        &root,
        r#"
base_branch = "main-v2"

[tickets]
source = "local"
ready_labels = ["ready-gate"]
intake_wake = true

[verify]
commands = ["true"]
"#,
    );

    let svc = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    let init = svc.init_with_options(false, true).unwrap();
    let val = init.ticket_validation.unwrap();
    assert!(val.ok);
    assert_eq!(val.source, "local");
    assert_eq!(val.adapter_name, "local");

    let val2 = svc.ticket_validate().unwrap();
    assert!(val2.ok);

    // 1. Create eligible ready ticket -> posts once; subsequent edit MUST NOT re-post!
    let t1 = svc
        .ticket_create_with_options(
            "Local feature",
            "Spec",
            "ready",
            None,
            CreateTicketOptions {
                labels: vec!["ready-gate".into()],
                ..CreateTicketOptions::default()
            },
        )
        .unwrap();
    assert_eq!(svc.msg_read("intake", None, None, 20).unwrap().len(), 1);
    svc.ticket_update(&t1.id, Some("Local feature renamed"), None, None, None)
        .unwrap();
    assert_eq!(svc.msg_read("intake", None, None, 20).unwrap().len(), 1);

    // 2. Create downstream ready ticket blocked by t1 -> does NOT post yet.
    let t2 = svc
        .ticket_create_with_options(
            "Downstream ticket",
            "Depends on t1",
            "ready",
            None,
            CreateTicketOptions {
                labels: vec!["ready-gate".into()],
                blocked_by: vec![t1.id.clone()],
                ..CreateTicketOptions::default()
            },
        )
        .unwrap();
    assert!(!t2.blockers_resolved);
    assert_eq!(svc.msg_read("intake", None, None, 20).unwrap().len(), 1);

    // 3. Start + verify + merge t1 -> unblocks t2 via sync_intake_announcement (posts once);
    // editing t2 afterwards MUST NOT re-post!
    let b1 = svc.build_start(&t1.id, Some("local-1"), None).unwrap();
    commit_and_verify_build(&svc, &b1.slug);
    let merge_res = svc.merge_approve(&b1.slug, None, false).unwrap();
    assert!(merge_res.warnings.is_empty());
    assert_eq!(svc.msg_read("intake", None, None, 20).unwrap().len(), 2);
    svc.ticket_update(&t2.id, Some("Downstream renamed"), None, None, None)
        .unwrap();
    assert_eq!(svc.msg_read("intake", None, None, 20).unwrap().len(), 2);

    // 4. Start + abort t2 -> resets to `ready` WITHOUT auto-re-announcing; editing t2 still
    // does NOT re-post; moving ready -> triage -> ready announces once.
    let b2 = svc.build_start(&t2.id, Some("local-2"), None).unwrap();
    let abort_res = svc.build_abort(&b2.slug, Some("pausing")).unwrap();
    assert!(abort_res.ticket_reset);
    assert_eq!(svc.msg_read("intake", None, None, 20).unwrap().len(), 2);
    svc.ticket_update(
        &t2.id,
        Some("Downstream edited after abort"),
        None,
        None,
        None,
    )
    .unwrap();
    assert_eq!(svc.msg_read("intake", None, None, 20).unwrap().len(), 2);
    svc.ticket_update(&t2.id, None, None, Some("triage"), None)
        .unwrap();
    svc.ticket_update(&t2.id, None, None, Some("ready"), None)
        .unwrap();
    assert_eq!(svc.msg_read("intake", None, None, 20).unwrap().len(), 3);

    // 5. Note 1 test: an aborted ticket missing `ready-gate` that later gains `ready-gate`
    // transitions ineligible -> eligible and MUST announce once!
    let t3 = svc
        .ticket_create("No ready label yet", "Spec", "ready", None)
        .unwrap();
    assert_eq!(svc.msg_read("intake", None, None, 20).unwrap().len(), 3);
    let b3 = svc.build_start(&t3.id, Some("local-3"), None).unwrap();
    svc.build_abort(&b3.slug, Some("abort before ready label"))
        .unwrap();
    assert_eq!(svc.msg_read("intake", None, None, 20).unwrap().len(), 3);
    svc.ticket_update_with_options(
        &t3.id,
        UpdateTicketOptions {
            labels: Some(vec!["ready-gate".into()]),
            ..UpdateTicketOptions::default()
        },
    )
    .unwrap();
    assert_eq!(svc.msg_read("intake", None, None, 20).unwrap().len(), 4);

    // 6. Supervisor tick_once with source="local" runs cleanly with zero watch threads/subprocesses.
    let mut sup = Supervisor::new(root.clone(), svc.config.clone());
    let _ = sup.tick_once().unwrap();
}

#[test]
fn handshake_capability_refusal_and_validate_degradation() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let state_file = root.join("adapter-state.json");
    let cmd = adapter_cmd_args(
        &state_file,
        &[
            "--name",
            "minimal-tracker",
            "--disable-caps",
            "priority,assignees,blockers,integration_tree,validate",
            "--init-warning",
            "minimal mode enabled",
        ],
    );
    write_config(
        &root,
        &format!(
            "base_branch = \"main-v2\"\n\n[tickets]\nsource = \"command\"\ncommand = {}\n\n{DOCTOR_READY}",
            toml_string_array(&cmd)
        ),
    );

    let svc = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    svc.init(false).unwrap();

    // 1. Unsupported mutating capabilities fail cleanly naming adapter without mutating DB.
    let prio_err = svc
        .ticket_create_with_options(
            "Urgent",
            "Body",
            "ready",
            None,
            CreateTicketOptions {
                priority: Some("urgent".into()),
                ..CreateTicketOptions::default()
            },
        )
        .unwrap_err();
    assert!(prio_err.to_string().contains("minimal-tracker"));
    assert!(prio_err.to_string().contains("priority"));

    let assignee_err = svc
        .ticket_create_with_options(
            "Assigned",
            "Body",
            "ready",
            None,
            CreateTicketOptions {
                assignees: vec!["alice".into()],
                ..CreateTicketOptions::default()
            },
        )
        .unwrap_err();
    assert!(assignee_err.to_string().contains("minimal-tracker"));
    assert!(assignee_err.to_string().contains("assignees"));

    let blocker_err = svc
        .ticket_create_with_options(
            "Blocked",
            "Body",
            "ready",
            None,
            CreateTicketOptions {
                blocked_by: vec!["#1".into()],
                ..CreateTicketOptions::default()
            },
        )
        .unwrap_err();
    assert!(blocker_err.to_string().contains("blockers"));

    let tree_err = svc
        .ticket_create_with_options(
            "Node",
            "Body",
            "ready",
            None,
            CreateTicketOptions {
                kind: Some("node".into()),
                ..CreateTicketOptions::default()
            },
        )
        .unwrap_err();
    assert!(tree_err.to_string().contains("integration_tree"));

    assert!(
        svc.open_board()
            .unwrap()
            .list_tickets(None)
            .unwrap()
            .is_empty()
    );

    // 2. Plain CLI `ab ticket create "Plain"` omits priority & kind on the wire and succeeds!
    let create_out = ab_cmd(&ab_bin(), &root)
        .args(["--json", "ticket", "create", "Plain CLI Ticket"])
        .output()
        .unwrap();
    assert!(
        create_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&create_out.stderr)
    );
    let created: Value = serde_json::from_slice(&create_out.stdout).unwrap();
    assert_eq!(created["id"], "#1");
    assert_eq!(created["source"], "command");

    // 3. `validate: false` degrades gracefully to ok: true + warning on both `ab ticket validate`
    // and `ab init --validate`.
    let val_out = ab_cmd(&ab_bin(), &root)
        .args(["--json", "ticket", "validate"])
        .output()
        .unwrap();
    assert!(
        val_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&val_out.stderr)
    );
    let val_json: Value = serde_json::from_slice(&val_out.stdout).unwrap();
    assert_eq!(val_json["ok"], true);
    assert_eq!(val_json["adapter_name"], "minimal-tracker");
    let warnings = val_json["warnings"].as_array().unwrap();
    assert!(warnings.iter().any(|w| {
        w.as_str()
            .unwrap_or("")
            .contains("capabilities.validate = false")
    }));
    assert!(
        warnings
            .iter()
            .any(|w| w.as_str().unwrap_or("").contains("minimal mode enabled"))
    );

    let init_val_out = ab_cmd(&ab_bin(), &root)
        .args(["--json", "init", "--validate"])
        .output()
        .unwrap();
    assert!(init_val_out.status.success());
    let init_json: Value = serde_json::from_slice(&init_val_out.stdout).unwrap();
    assert_eq!(init_json["ticket_validation"]["ok"], true);

    // 4. `validate: true` failing returns ok: false and exits with code 1.
    let fail_cmd = adapter_cmd_args(
        &state_file,
        &["--name", "strict-tracker", "--validate-fail"],
    );
    write_config(
        &root,
        &format!(
            "base_branch = \"main-v2\"\n\n[tickets]\nsource = \"command\"\ncommand = {}\n\n{DOCTOR_READY}",
            toml_string_array(&fail_cmd)
        ),
    );
    let fail_out = ab_cmd(&ab_bin(), &root)
        .args(["--json", "ticket", "validate"])
        .output()
        .unwrap();
    assert_eq!(fail_out.status.code(), Some(1));
    let fail_json: Value = serde_json::from_slice(&fail_out.stdout).unwrap();
    assert_eq!(fail_json["ok"], false);
    assert!(
        fail_json["errors"][0]
            .as_str()
            .unwrap()
            .contains("token missing repo scope")
    );

    let fail_init_out = ab_cmd(&ab_bin(), &root)
        .args(["--json", "init", "--validate"])
        .output()
        .unwrap();
    assert_eq!(fail_init_out.status.code(), Some(1));
}

#[test]
fn external_cli_crud_write_through_mirror_and_local_collision() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let state_file = root.join("adapter-state.json");
    let cmd = adapter_cmd_args(&state_file, &["--name", "custom-tracker"]);
    write_config(
        &root,
        &format!(
            r#"
base_branch = "main-v2"

[tickets]
source = "command"
command = {}
create_labels = ["autobuild"]
create_assignee = "default-dev"
"#,
            toml_string_array(&cmd)
        ),
    );

    let svc = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    svc.init(false).unwrap();

    // 1. Create parent node + child work ticket
    let parent = svc
        .ticket_create_with_options(
            "Integration Epic",
            "Parent spec",
            "triage",
            None,
            CreateTicketOptions {
                kind: Some("node".into()),
                ..CreateTicketOptions::default()
            },
        )
        .unwrap();
    assert_eq!(parent.id, "#1");
    assert_eq!(parent.source, "command"); // NB10: pinned to config.tickets.source
    assert!(parent.labels.contains(&"autobuild".to_string()));
    assert_eq!(parent.assignees, vec!["default-dev".to_string()]);
    assert_eq!(svc.msg_read("intake", None, None, 20).unwrap().len(), 0);

    let child = svc
        .ticket_create_with_options(
            "Child feature",
            "Child spec",
            "ready",
            None,
            CreateTicketOptions {
                labels: vec!["backend".into()],
                priority: Some("high".into()),
                parent_id: Some("1".into()),
                ..CreateTicketOptions::default()
            },
        )
        .unwrap();
    assert_eq!(child.id, "#2");
    assert_eq!(child.parent_id.as_deref(), Some("#1"));
    assert_eq!(child.source, "command");
    // Ready creation mirrored and posted ONCE to #intake
    assert_eq!(svc.msg_read("intake", None, None, 20).unwrap().len(), 1);
    assert_eq!(
        svc.open_board()
            .unwrap()
            .get_ticket("#2")
            .unwrap()
            .unwrap()
            .title,
        "Child feature"
    );

    // 2. Show normalizes ID (`2` -> `#2`)
    let shown = svc.ticket_show("2").unwrap();
    assert_eq!(shown.id, "#2");

    // 3. Update with `--clear-parent` (`parent_id: Some(None)`) does not duplicate #intake post
    let cleared = svc
        .ticket_update_with_options(
            "2",
            UpdateTicketOptions {
                title: Some("Child updated".into()),
                parent_id: Some(None),
                ..UpdateTicketOptions::default()
            },
        )
        .unwrap();
    assert_eq!(cleared.parent_id, None);
    assert_eq!(cleared.title, "Child updated");
    assert_eq!(svc.msg_read("intake", None, None, 20).unwrap().len(), 1);

    // 4. Block + unblock cycle: blocking clears intake announcement, unblocking re-announces once!
    let blocked = svc.ticket_block("2", "1").unwrap();
    assert!(!blocked.blockers_resolved);
    assert_eq!(blocked.unresolved_blockers, vec!["#1".to_string()]);
    let unblocked = svc.ticket_unblock("2", "1").unwrap();
    assert!(unblocked.blockers_resolved);
    assert_eq!(svc.msg_read("intake", None, None, 20).unwrap().len(), 2);

    // 5. NB9: Local-ID collision during `ticket_list` skips colliding mirror row without failing list
    {
        let board = svc.open_board().unwrap();
        // Insert a local row with ID "#99" directly in SQLite
        board
            .conn()
            .execute(
                "INSERT INTO tickets (id, title, body, status, target_branch, source, created_at, updated_at)
                 VALUES ('#99', 'Local colliding', '', 'ready', 'main-v2', 'local', '2026-12-01T00:00:00Z', '2026-12-01T00:00:00Z')",
                [],
            )
            .unwrap();
    }
    // Also inject external ticket "#99" into adapter state
    let mut state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    state["tickets"]["#99"] = json!({
        "id": "#99",
        "title": "External colliding",
        "body": "",
        "status": "ready",
        "target_branch": "main-v2",
        "labels": [],
        "priority": "normal",
        "assignees": [],
        "blocked_by": [],
        "blockers_resolved": true,
        "unresolved_blockers": [],
        "kind": "work",
        "parent_id": null,
        "external_url": "https://example.test/issues/99",
        "created_at": "2026-12-01T00:00:00Z",
        "updated_at": "2026-12-01T01:00:00Z"
    });
    fs::write(&state_file, serde_json::to_string_pretty(&state).unwrap()).unwrap();

    let listed = svc.ticket_list(None, false).unwrap();
    assert!(
        listed
            .iter()
            .any(|t| t.id == "#99" && t.title == "External colliding")
    );
    // Local row in board.db stayed untouched!
    let local_row = svc
        .open_board()
        .unwrap()
        .get_ticket("#99")
        .unwrap()
        .unwrap();
    assert_eq!(local_row.source, "local");
    assert_eq!(local_row.title, "Local colliding");
}

#[test]
fn external_build_lifecycle_sync_and_failure_modes() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let state_file = root.join("adapter-state.json");
    let ok_cmd = adapter_cmd_args(&state_file, &[]);
    write_config(
        &root,
        &format!(
            "base_branch = \"main-v2\"\n\n[tickets]\nsource = \"command\"\ncommand = {}\n\n[verify]\ncommands = [\"true\"]\n",
            toml_string_array(&ok_cmd)
        ),
    );

    let svc = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    svc.init(false).unwrap();

    // Seed a leftover local ticket to test NB7 mixed-source error in build_start.
    let local_ticket = svc
        .open_board()
        .unwrap()
        .create_ticket("Leftover local", "Spec", "ready", "main-v2")
        .unwrap();
    let mixed_err = svc.build_start(&local_ticket.id, None, None).unwrap_err();
    assert!(
        mixed_err.to_string().contains("local Board ticket"),
        "expected mixed-source error, got: {mixed_err}"
    );

    // Create external tickets #1, #2, #3
    let t1 = svc
        .ticket_create("Feature One", "Spec 1", "ready", None)
        .unwrap();
    let t2 = svc
        .ticket_create("Feature Two", "Spec 2", "ready", None)
        .unwrap();
    let t3 = svc
        .ticket_create("Feature Three", "Spec 3", "ready", None)
        .unwrap();
    assert_eq!(t1.id, "#1");
    assert_eq!(t2.id, "#2");
    assert_eq!(t3.id, "#3");

    // 1. Definitive RPC failure during build_start rolls back worktree/branch/lease cleanly.
    let fail_update_cmd = adapter_cmd_args(&state_file, &["--fail-method", "ticket.update"]);
    write_config(
        &root,
        &format!(
            "base_branch = \"main-v2\"\n\n[tickets]\nsource = \"command\"\ncommand = {}\n\n[verify]\ncommands = [\"true\"]\n",
            toml_string_array(&fail_update_cmd)
        ),
    );
    let fail_svc = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    assert!(
        fail_svc
            .build_start("1", Some("rollback-rpc"), None)
            .is_err()
    );
    assert!(
        fail_svc
            .open_board()
            .unwrap()
            .get_build_by_slug("rollback-rpc")
            .unwrap()
            .is_none()
    );
    assert!(
        fail_svc
            .open_board()
            .unwrap()
            .get_active_lease("ticket:#1")
            .unwrap()
            .is_none()
    );
    assert!(
        !fail_svc
            .build_worktrees_root()
            .unwrap()
            .join("rollback-rpc")
            .exists()
    );

    // 2. NB2: Ambiguous transport drop after upstream write triggers best-effort revert to
    // `pre_start_status` (`ready`) and rolls back worktree/branch/lease cleanly!
    let drop_cmd = adapter_cmd_args(
        &state_file,
        &[
            "--timeout-after-write-method",
            "ticket.update",
            "--timeout-after-write-status",
            "in_progress",
        ],
    );
    write_config(
        &root,
        &format!(
            "base_branch = \"main-v2\"\n\n[tickets]\nsource = \"command\"\ncommand = {}\n\n[verify]\ncommands = [\"true\"]\n",
            toml_string_array(&drop_cmd)
        ),
    );
    let drop_svc = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    let drop_err = drop_svc
        .build_start("1", Some("rollback-drop"), None)
        .unwrap_err();
    assert!(
        drop_err
            .to_string()
            .contains("reverted upstream ticket `#1` back to `ready`"),
        "expected best-effort revert message, got: {drop_err:#}"
    );
    assert!(
        drop_svc
            .open_board()
            .unwrap()
            .get_build_by_slug("rollback-drop")
            .unwrap()
            .is_none()
    );
    assert!(
        drop_svc
            .open_board()
            .unwrap()
            .get_active_lease("ticket:#1")
            .unwrap()
            .is_none()
    );
    // Upstream state was reverted back to `ready`!
    let state_after_revert: Value =
        serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    assert_eq!(state_after_revert["tickets"]["#1"]["status"], "ready");

    // Restore working adapter config
    write_config(
        &root,
        &format!(
            "base_branch = \"main-v2\"\n\n[tickets]\nsource = \"command\"\ncommand = {}\n\n[verify]\ncommands = [\"true\"]\n",
            toml_string_array(&ok_cmd)
        ),
    );
    let svc = support::service_for_repo(root.clone(), "director".into(), None).unwrap();

    // 3. Normal build_start (ID normalization `1` -> `#1`) + merge_approve -> upstream `done`
    let b1 = svc.build_start("1", Some("ext-1"), None).unwrap();
    assert_eq!(b1.ticket_id.as_deref(), Some("#1"));
    assert_eq!(svc.ticket_show("#1").unwrap().status, "in_progress");
    commit_and_verify_build(&svc, "ext-1");
    let merge1 = svc.merge_approve("ext-1", None, false).unwrap();
    assert!(merge1.warnings.is_empty());
    assert_eq!(svc.ticket_show("#1").unwrap().status, "done");

    // 4. merge_approve when adapter update fails: merge still lands, warning recorded in
    // MergeApproveResponse.warnings, #merges, and CLI stderr!
    let b2 = svc.build_start("2", Some("ext-2"), None).unwrap();
    commit_and_verify_build(&svc, &b2.slug);
    write_config(
        &root,
        &format!(
            "base_branch = \"main-v2\"\n\n[tickets]\nsource = \"command\"\ncommand = {}\n\n[verify]\ncommands = [\"true\"]\n",
            toml_string_array(&fail_update_cmd)
        ),
    );
    let merge_cli = ab_cmd(&ab_bin(), &root)
        .args(["merge", "approve", "ext-2"])
        .env("AB_ACTOR", "director")
        .output()
        .unwrap();
    assert!(
        merge_cli.status.success(),
        "merge must succeed despite adapter failure; stderr: {}",
        String::from_utf8_lossy(&merge_cli.stderr)
    );
    assert!(
        String::from_utf8_lossy(&merge_cli.stderr)
            .contains("transitioning external ticket `#2` to `done` failed")
    );
    let merges_msgs = svc.msg_read("merges", None, None, 20).unwrap();
    assert!(merges_msgs.iter().any(|m| {
        m.author == "system"
            && m.body
                .contains("transitioning external ticket `#2` to `done` failed")
    }));

    // 5. build_abort resets upstream ticket to `ready` without re-posting to #intake;
    // adapter failure during abort preserves committed abort with warning.
    write_config(
        &root,
        &format!(
            "base_branch = \"main-v2\"\n\n[tickets]\nsource = \"command\"\ncommand = {}\n\n[verify]\ncommands = [\"true\"]\n",
            toml_string_array(&ok_cmd)
        ),
    );
    let svc = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    let intake_before_abort = svc.msg_read("intake", None, None, 50).unwrap().len();
    let b3 = svc.build_start("3", Some("ext-3"), None).unwrap();
    let abort3 = svc.build_abort(&b3.slug, Some("stop")).unwrap();
    assert!(abort3.ticket_reset);
    assert!(abort3.warnings.is_empty());
    assert_eq!(svc.ticket_show("#3").unwrap().status, "ready");
    assert_eq!(
        svc.msg_read("intake", None, None, 50).unwrap().len(),
        intake_before_abort
    );

    // Abort again with failing adapter update -> abort commits, warning recorded!
    let b3_retry = svc.build_start("3", Some("ext-3-retry"), None).unwrap();
    write_config(
        &root,
        &format!(
            "base_branch = \"main-v2\"\n\n[tickets]\nsource = \"command\"\ncommand = {}\n\n[verify]\ncommands = [\"true\"]\n",
            toml_string_array(&fail_update_cmd)
        ),
    );
    let fail_svc = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    let abort_warn = fail_svc.build_abort(&b3_retry.slug, None).unwrap();
    assert!(abort_warn.ticket_reset);
    assert!(
        abort_warn
            .warnings
            .iter()
            .any(|w| w.contains("external ticket `#3` reset to `ready` failed"))
    );
}

#[test]
fn build_start_refuses_blocked_external_ticket_using_fresh_fetch() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let state_file = root.join("adapter-state.json");
    let cmd = adapter_cmd_args(&state_file, &[]);
    write_config(
        &root,
        &format!(
            "base_branch = \"main-v2\"\n\n[tickets]\nsource = \"command\"\ncommand = {}\n",
            toml_string_array(&cmd)
        ),
    );
    let svc = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    svc.init(false).unwrap();

    let t1 = svc.ticket_create("Prereq", "Spec", "ready", None).unwrap();
    let t2 = svc
        .ticket_create("Dependent", "Spec", "ready", None)
        .unwrap();
    let blocked = svc.ticket_block(&t2.id, &t1.id).unwrap();
    assert!(!blocked.blockers_resolved);

    // Make the Board mirror stale: it claims the blockers are resolved.
    svc.open_board()
        .unwrap()
        .conn()
        .execute(
            "UPDATE tickets SET blockers_resolved = 1, unresolved_blockers_json = '[]' WHERE id = ?1",
            [&t2.id],
        )
        .unwrap();

    // The fresh adapter projection wins: still blocked, so the start is refused.
    let err = svc
        .build_start(&t2.id, Some("ext-dependent"), None)
        .unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains(&format!(
            "ticket `{}` has unresolved blocker(s): {}",
            t2.id, t1.id
        )) && msg.contains("--ignore-blockers"),
        "{msg}"
    );
    let board = svc.open_board().unwrap();
    assert!(board.get_build_by_slug("ext-dependent").unwrap().is_none());
    assert!(
        board
            .get_active_lease(&format!("ticket:{}", t2.id))
            .unwrap()
            .is_none()
    );
    // The mirror was refreshed from the fetch.
    assert!(!board.get_ticket(&t2.id).unwrap().unwrap().blockers_resolved);
    assert!(
        !svc.build_worktrees_root()
            .unwrap()
            .join("ext-dependent")
            .exists()
    );
}

#[test]
fn stale_watch_event_protection_after_cli_write_through() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let state_file = root.join("adapter-state.json");
    let events_file = root.join("watch-events.jsonl");
    let cmd = adapter_cmd_args(
        &state_file,
        &["--events-file", &events_file.display().to_string()],
    );
    write_config(
        &root,
        &format!(
            "base_branch = \"main-v2\"\n\n[tickets]\nsource = \"command\"\ncommand = {}\n",
            toml_string_array(&cmd)
        ),
    );

    let svc = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    svc.init(false).unwrap();

    // Create #1 (ready) and #2 (ready)
    let _t1 = svc
        .ticket_create("Abort race", "Spec", "ready", None)
        .unwrap();
    let t2_initial = svc
        .ticket_create("Triage race", "Spec", "ready", None)
        .unwrap();

    // Start supervisor watch loop
    let mut sup = Supervisor::new(root.clone(), svc.config.clone());
    let _ = sup.tick_once().unwrap();
    assert!(wait_until(Duration::from_secs(5), || {
        svc.open_board()
            .unwrap()
            .get_ticket("#1")
            .unwrap()
            .is_some()
    }));
    let intake_baseline = svc.msg_read("intake", None, None, 50).unwrap().len();

    // Scenario A: build_start -> build_abort mirrors `ready` at T2; inject stale `in_progress` at T1 < T2
    // followed by fresh `ready` at T2 -> zero mirror flapping & zero #intake post!
    let b1 = svc.build_start("#1", Some("stale-abort"), None).unwrap();
    let t1_in_prog = svc.open_board().unwrap().get_ticket("#1").unwrap().unwrap();
    assert_eq!(t1_in_prog.status, "in_progress");
    svc.build_abort(&b1.slug, Some("cancel")).unwrap();
    let t1_ready_after_abort = svc.open_board().unwrap().get_ticket("#1").unwrap().unwrap();
    assert_eq!(t1_ready_after_abort.status, "ready");
    assert!(t1_in_prog.updated_at < t1_ready_after_abort.updated_at);

    // Scenario B: ticket_update --status triage mirrors `triage` at T2; inject stale `ready` at T1 < T2
    let t2_triage = svc
        .ticket_update("#2", None, None, Some("triage"), None)
        .unwrap();
    assert!(t2_initial.updated_at < t2_triage.updated_at);

    // Push stale events + fresh event + marker diagnostic to synchronize
    append_jsonl(
        &events_file,
        &json!({
            "method": "event.ticket_upserted",
            "params": {
                "ticket": {
                    "id": "#1",
                    "title": t1_in_prog.title,
                    "body": t1_in_prog.body,
                    "status": "in_progress",
                    "target_branch": "main-v2",
                    "labels": [],
                    "priority": "normal",
                    "assignees": [],
                    "blocked_by": [],
                    "blockers_resolved": true,
                    "unresolved_blockers": [],
                    "kind": "work",
                    "parent_id": null,
                    "external_url": t1_in_prog.external_url,
                    "created_at": t1_in_prog.created_at,
                    "updated_at": t1_in_prog.updated_at
                }
            }
        }),
    );
    append_jsonl(
        &events_file,
        &json!({
            "method": "event.ticket_upserted",
            "params": {
                "ticket": {
                    "id": "#1",
                    "title": t1_ready_after_abort.title,
                    "body": t1_ready_after_abort.body,
                    "status": "ready",
                    "target_branch": "main-v2",
                    "labels": [],
                    "priority": "normal",
                    "assignees": [],
                    "blocked_by": [],
                    "blockers_resolved": true,
                    "unresolved_blockers": [],
                    "kind": "work",
                    "parent_id": null,
                    "external_url": t1_ready_after_abort.external_url,
                    "created_at": t1_ready_after_abort.created_at,
                    "updated_at": t1_ready_after_abort.updated_at
                }
            }
        }),
    );
    append_jsonl(
        &events_file,
        &json!({
            "method": "event.ticket_upserted",
            "params": {
                "ticket": {
                    "id": "#2",
                    "title": t2_initial.title,
                    "body": t2_initial.body,
                    "status": "ready",
                    "target_branch": "main-v2",
                    "labels": [],
                    "priority": "normal",
                    "assignees": [],
                    "blocked_by": [],
                    "blockers_resolved": true,
                    "unresolved_blockers": [],
                    "kind": "work",
                    "parent_id": null,
                    "external_url": t2_initial.external_url,
                    "created_at": t2_initial.created_at,
                    "updated_at": t2_initial.updated_at
                }
            }
        }),
    );
    // Marker ticket #99 to know all prior events have been processed in order
    append_jsonl(
        &events_file,
        &json!({
            "method": "event.ticket_upserted",
            "params": {
                "ticket": {
                    "id": "#99",
                    "title": "Sync marker",
                    "body": "",
                    "status": "triage",
                    "target_branch": "main-v2",
                    "created_at": "2026-12-01T00:00:00Z",
                    "updated_at": "2026-12-01T09:00:00Z"
                }
            }
        }),
    );

    assert!(wait_until(Duration::from_secs(5), || {
        svc.open_board()
            .unwrap()
            .get_ticket("#99")
            .unwrap()
            .is_some()
    }));

    let board = svc.open_board().unwrap();
    assert_eq!(board.get_ticket("#1").unwrap().unwrap().status, "ready");
    assert_eq!(board.get_ticket("#2").unwrap().unwrap().status, "triage");
    assert_eq!(
        board
            .read_messages(Some("intake"), None, None, 50)
            .unwrap()
            .len(),
        intake_baseline
    );
    sup.stop_ticket_watch();
}

#[test]
fn supervisor_watch_push_sync_intake_routing_oversized_recovery_and_lifecycle() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let state_file = root.join("adapter-state.json");
    let events_file = root.join("watch-events.jsonl");
    let trace_file = root.join("trace.log");

    // Seed adapter state with diverse tickets:
    // #10: eligible ready (has ready_label + ready_assignee + unblocked) -> announces ONCE
    // #11: triage -> silent
    // #12: icebox -> silent
    // #13: ready but blocked by #11 -> silent until unblocked
    // #14: ready but missing ready_label -> silent
    // #15: ready but wrong assignee -> silent
    let initial_state = json!({
        "next_id": 20,
        "ts_seq": 500,
        "tickets": {
            "#10": {
                "id": "#10", "title": "Eligible ready", "body": "Spec 10", "status": "ready",
                "target_branch": "main-v2", "labels": ["autobuild-ready"], "priority": "high",
                "assignees": ["alice"], "blocked_by": [], "blockers_resolved": true,
                "unresolved_blockers": [], "kind": "work", "parent_id": null,
                "external_url": "https://example.test/issues/10",
                "created_at": "2026-12-01T00:01:00Z", "updated_at": "2026-12-01T00:01:00Z"
            },
            "#11": {
                "id": "#11", "title": "Triage item", "body": "", "status": "triage",
                "target_branch": "main-v2", "labels": ["autobuild-ready"], "priority": "normal",
                "assignees": ["alice"], "blocked_by": [], "blockers_resolved": true,
                "unresolved_blockers": [], "kind": "work", "parent_id": null,
                "external_url": "https://example.test/issues/11",
                "created_at": "2026-12-01T00:01:00Z", "updated_at": "2026-12-01T00:01:00Z"
            },
            "#12": {
                "id": "#12", "title": "Icebox item", "body": "", "status": "icebox",
                "target_branch": "main-v2", "labels": ["autobuild-ready"], "priority": "low",
                "assignees": ["alice"], "blocked_by": [], "blockers_resolved": true,
                "unresolved_blockers": [], "kind": "work", "parent_id": null,
                "external_url": "https://example.test/issues/12",
                "created_at": "2026-12-01T00:01:00Z", "updated_at": "2026-12-01T00:01:00Z"
            },
            "#13": {
                "id": "#13", "title": "Blocked ready", "body": "", "status": "ready",
                "target_branch": "main-v2", "labels": ["autobuild-ready"], "priority": "normal",
                "assignees": ["alice"], "blocked_by": ["#11"], "blockers_resolved": false,
                "unresolved_blockers": ["#11"], "kind": "work", "parent_id": null,
                "external_url": "https://example.test/issues/13",
                "created_at": "2026-12-01T00:01:00Z", "updated_at": "2026-12-01T00:01:00Z"
            },
            "#14": {
                "id": "#14", "title": "Missing label", "body": "", "status": "ready",
                "target_branch": "main-v2", "labels": [], "priority": "normal",
                "assignees": ["alice"], "blocked_by": [], "blockers_resolved": true,
                "unresolved_blockers": [], "kind": "work", "parent_id": null,
                "external_url": "https://example.test/issues/14",
                "created_at": "2026-12-01T00:01:00Z", "updated_at": "2026-12-01T00:01:00Z"
            },
            "#15": {
                "id": "#15", "title": "Wrong assignee", "body": "", "status": "ready",
                "target_branch": "main-v2", "labels": ["autobuild-ready"], "priority": "normal",
                "assignees": ["bob"], "blocked_by": [], "blockers_resolved": true,
                "unresolved_blockers": [], "kind": "work", "parent_id": null,
                "external_url": "https://example.test/issues/15",
                "created_at": "2026-12-01T00:01:00Z", "updated_at": "2026-12-01T00:01:00Z"
            }
        }
    });
    fs::write(
        &state_file,
        serde_json::to_string_pretty(&initial_state).unwrap(),
    )
    .unwrap();

    // Fake director script that captures its prompt to verify NB7 (local tickets excluded)
    let prompt_capture = root.join("director-prompt.txt");
    let fake_director_runner = root.join("fake-director.sh");
    support::write_exec(
        &fake_director_runner,
        format!(
            "#!/bin/sh\ncat > \"{}\"\nexit 0\n",
            prompt_capture.display()
        ),
    );

    // Consume-once cursor: the restarted adapter must resume after the `crash` event instead of
    // replaying it from offset 0 and racing the hot-reload teardown below.
    let events_cursor_file = root.join("watch-events.cursor");
    let cmd = adapter_cmd_args(
        &state_file,
        &[
            "--events-file",
            &events_file.display().to_string(),
            "--events-cursor-file",
            &events_cursor_file.display().to_string(),
            "--trace-file",
            &trace_file.display().to_string(),
        ],
    );
    write_config(
        &root,
        &format!(
            r#"
base_branch = "main-v2"

[director]
mode = "reactive"
runner = "cmd:{}"

[tickets]
source = "command"
command = {}
ready_labels = ["autobuild-ready"]
ready_assignee = "alice"
intake_wake = true
"#,
            fake_director_runner.display(),
            toml_string_array(&cmd)
        ),
    );

    let svc = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    svc.init(false).unwrap();

    // Seed a leftover local `ready` ticket to verify NB7 prompt source filtering & snapshot preservation.
    let local_ticket = svc
        .open_board()
        .unwrap()
        .create_ticket(
            "Leftover Local Ready",
            "Must not appear in external Director prompt",
            "ready",
            "main-v2",
        )
        .unwrap();

    let log_buf = Arc::new(SupervisorLogBuffer::new(200));
    let log_sink = SupervisorLogSink::buffered(Arc::clone(&log_buf), supervisor_log_path(&root));
    let mut sup = Supervisor::with_log_sink(root.clone(), svc.config.clone(), log_sink.clone());
    sup.set_watch_backoff_for_tests(
        Duration::from_millis(50),
        Duration::from_millis(200),
        Duration::from_secs(10),
    );

    // Tick 1 starts the watch worker; wait for initial snapshot to land.
    let launched_tick1 = sup.tick_once().unwrap();
    assert!(wait_until(Duration::from_secs(5), || {
        svc.open_board()
            .unwrap()
            .get_ticket("#15")
            .unwrap()
            .is_some()
    }));

    // Verify ONLY #10 posted to #intake and enqueued a director wake!
    let intake_msgs = svc.msg_read("intake", None, None, 20).unwrap();
    assert_eq!(intake_msgs.len(), 1);
    assert_eq!(intake_msgs[0].author, "system");
    assert!(intake_msgs[0].body.contains("#10"));
    assert_eq!(intake_msgs[0].attachments[0].reference, "#10");

    // The watch worker may commit before or after Tick 1 scans pending wakes.
    let launched_tick2 = sup.tick_once().unwrap();
    assert_eq!(
        launched_tick1 + launched_tick2,
        1,
        "Director launches on Tick 1: {launched_tick1}, Tick 2: {launched_tick2}"
    );
    assert!(wait_until(Duration::from_secs(5), || {
        prompt_capture.exists() && sup.active_count() == 0
    }));
    let director_prompt = fs::read_to_string(&prompt_capture).unwrap();
    assert!(
        director_prompt.contains("#10"),
        "prompt missing #10:\n{director_prompt}"
    );
    assert!(
        !director_prompt.contains(&local_ticket.id),
        "prompt must exclude leftover local ticket {}:\n{director_prompt}",
        local_ticket.id
    );

    // Include claimed and completed wakes so dispatch cannot hide duplicates.
    let director_wakes = |board: &autobuild::board::Board| -> Vec<(String, Option<i64>)> {
        board
            .conn()
            .prepare("SELECT reason, message_id FROM wakes WHERE coalesce(target_instance_id, target) = 'director' ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    assert_eq!(
        director_wakes(&svc.open_board().unwrap()),
        [("ticket_ready".to_owned(), Some(intake_msgs[0].id))]
    );

    // Push repeated snapshot -> zero duplicate #intake posts; push duplicate diagnostics -> logged once!
    append_jsonl(&events_file, &json!({ "kind": "snapshot_from_state" }));
    append_jsonl(
        &events_file,
        &json!({
            "method": "event.diagnostic",
            "params": { "level": "warn", "code": "rate_limit", "message": "approaching limit" }
        }),
    );
    append_jsonl(
        &events_file,
        &json!({
            "method": "event.diagnostic",
            "params": { "level": "warn", "code": "rate_limit", "message": "approaching limit" }
        }),
    );
    // Unblock #13 via event.ticket_upserted -> announces ONCE
    append_jsonl(
        &events_file,
        &json!({
            "method": "event.ticket_upserted",
            "params": {
                "ticket": {
                    "id": "#13", "title": "Blocked ready", "body": "", "status": "ready",
                    "target_branch": "main-v2", "labels": ["autobuild-ready"], "priority": "normal",
                    "assignees": ["alice"], "blocked_by": ["#11"], "blockers_resolved": true,
                    "unresolved_blockers": [], "kind": "work", "parent_id": null,
                    "external_url": "https://example.test/issues/13",
                    "created_at": "2026-12-01T00:01:00Z", "updated_at": "2026-12-01T00:02:00Z"
                }
            }
        }),
    );
    // NB1: Emit an oversized (>64 MiB) line followed immediately by #16 -> logs ProtocolError
    // AND processes #16 on the exact same watch session without restarting!
    append_jsonl(&events_file, &json!({ "kind": "oversized" }));
    // T-43: a malformed upsert (missing `status`) is logged naming the event and ticket, and
    // the session keeps going.
    append_jsonl(
        &events_file,
        &json!({
            "method": "event.ticket_upserted",
            "params": {
                "ticket": {
                    "id": "#7", "title": "Missing status", "target_branch": "main-v2",
                    "created_at": "2026-12-01T00:01:00Z", "updated_at": "2026-12-01T00:03:00Z"
                }
            }
        }),
    );
    // T-88: an issue that lost `[tickets].scope_label` is removed with reason `out_of_scope`,
    // handled exactly like `transferred` (the unpinned mirror row is deleted).
    append_jsonl(
        &events_file,
        &json!({
            "method": "event.ticket_removed",
            "params": { "id": "#12", "reason": "out_of_scope" }
        }),
    );
    append_jsonl(
        &events_file,
        &json!({
            "method": "event.ticket_upserted",
            "params": {
                "ticket": {
                    "id": "#16", "title": "Survived oversized line", "body": "", "status": "triage",
                    "target_branch": "main-v2", "created_at": "2026-12-01T00:01:00Z",
                    "updated_at": "2026-12-01T00:03:00Z"
                }
            }
        }),
    );

    assert!(wait_until(Duration::from_secs(15), || {
        svc.open_board()
            .unwrap()
            .get_ticket("#16")
            .unwrap()
            .is_some()
    }));

    assert!(
        svc.open_board()
            .unwrap()
            .get_ticket("#12")
            .unwrap()
            .is_none(),
        "out_of_scope removal must delete the unpinned mirror row"
    );
    assert_eq!(svc.msg_read("intake", None, None, 20).unwrap().len(), 2);
    let logs: Vec<String> = log_buf.snapshot().into_iter().map(|e| e.message).collect();
    assert_eq!(
        logs.iter()
            .filter(|l| l.contains("approaching limit"))
            .count(),
        1,
        "duplicate diagnostics should be deduplicated: {logs:?}"
    );
    assert!(
        logs.iter().any(|l| l.contains("oversized NDJSON line")),
        "expected oversized line protocol error in logs: {logs:?}"
    );
    assert!(
        logs.iter().any(|l| l.contains("protocol error")
            && l.contains("`event.ticket_upserted` for ticket \"#7\"")
            && l.contains("status")),
        "expected contextual decode error for #7 in logs: {logs:?}"
    );
    assert!(
        svc.open_board()
            .unwrap()
            .get_ticket("#7")
            .unwrap()
            .is_none()
    );
    // Adapter did NOT restart across the oversized line (still only 1 `watch.start` in trace!)
    let trace_before_crash = fs::read_to_string(&trace_file).unwrap();
    assert_eq!(
        trace_before_crash
            .lines()
            .filter(|l| *l == "watch.start")
            .count(),
        1
    );

    // Trigger simulated crash via queue -> watch worker restarts automatically with backoff!
    append_jsonl(&events_file, &json!({ "kind": "crash" }));
    // Sync point: wait until the restarted session (#2) has completed its handshake, not merely
    // traced `watch.start`, so the hot-reload below tears down a live session.
    assert!(wait_until(Duration::from_secs(5), || {
        fs::read_to_string(&trace_file)
            .unwrap_or_default()
            .lines()
            .filter(|l| *l == "watch.start")
            .count()
            >= 2
            && log_buf
                .snapshot()
                .into_iter()
                .filter(|e| e.message.contains("ticket adapter watch connected"))
                .count()
                >= 2
    }));

    // Hot-reload switch to `source = "local"` -> stops watch cleanly with watch.stop + shutdown
    // and NO spurious crash log!
    let crash_logs_before_stop = log_buf
        .snapshot()
        .into_iter()
        .filter(|e| e.message.contains("exited unexpectedly"))
        .count();
    write_config(
        &root,
        "base_branch = \"main-v2\"\n\n[tickets]\nsource = \"local\"\n",
    );
    let _ = sup.tick_once().unwrap();
    let trace_after_stop = fs::read_to_string(&trace_file).unwrap();
    let trace_lines: Vec<&str> = trace_after_stop.lines().collect();
    let last_watch_start = trace_lines
        .iter()
        .rposition(|l| *l == "watch.start")
        .expect("watch.start in trace");
    assert_eq!(
        &trace_lines[last_watch_start + 1..],
        &["watch.stop", "shutdown"],
        "hot-reload must tear down the live session with watch.stop then shutdown:\n{trace_after_stop}"
    );
    let crash_logs_after_stop = log_buf
        .snapshot()
        .into_iter()
        .filter(|e| e.message.contains("exited unexpectedly"))
        .count();
    assert_eq!(
        crash_logs_before_stop, crash_logs_after_stop,
        "clean shutdown must not log a spurious crash"
    );

    // NB8: Repeated startup failures (missing binary) deduplicate startup error log!
    let failures_before = sup.watch_startup_failure_count_for_tests();
    let missing_bin = root.join("missing-watch-adapter");
    write_config(
        &root,
        &format!(
            "base_branch = \"main-v2\"\n\n[tickets]\nsource = \"command\"\ncommand = [\"{}\"]\n",
            missing_bin.display()
        ),
    );
    let _ = sup.tick_once().unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        log_buf
            .snapshot()
            .into_iter()
            .any(|e| e.message.contains("ticket adapter watch failed to start"))
    }));
    // Wait for at least three startup attempts (two deduplicated retries).
    assert!(
        wait_until(Duration::from_secs(5), || {
            sup.watch_startup_failure_count_for_tests() >= failures_before + 3
        }),
        "expected >=3 watch startup attempts, saw {}",
        sup.watch_startup_failure_count_for_tests() - failures_before
    );
    sup.stop_ticket_watch();
    let startup_err_count = log_buf
        .snapshot()
        .into_iter()
        .filter(|e| e.message.contains("ticket adapter watch failed to start"))
        .count();
    assert_eq!(
        startup_err_count, 1,
        "identical repeated startup errors must be deduplicated"
    );

    // Verify `intake_wake = false` records #intake message without waking director
    let tmp_no_wake = init_temp_repo("main-v2");
    let nw_root = tmp_no_wake.path().to_path_buf();
    let nw_state = nw_root.join("state.json");
    fs::write(
        &nw_state,
        serde_json::to_string_pretty(&json!({
            "next_id": 2,
            "ts_seq": 100,
            "tickets": {
                "#1": {
                    "id": "#1", "title": "Silent wake ticket", "body": "", "status": "ready",
                    "target_branch": "main-v2", "created_at": "2026-12-01T00:00:00Z",
                    "updated_at": "2026-12-01T00:00:00Z"
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let nw_cmd = adapter_cmd_args(&nw_state, &[]);
    write_config(
        &nw_root,
        &format!(
            "base_branch = \"main-v2\"\n\n[tickets]\nsource = \"command\"\ncommand = {}\nintake_wake = false\n",
            toml_string_array(&nw_cmd)
        ),
    );
    let nw_svc = support::service_for_repo(nw_root.clone(), "director".into(), None).unwrap();
    nw_svc.init(false).unwrap();
    let mut nw_sup = Supervisor::new(nw_root.clone(), nw_svc.config.clone());
    let _ = nw_sup.tick_once().unwrap();
    assert!(wait_until(Duration::from_secs(5), || {
        nw_svc.msg_read("intake", None, None, 20).unwrap().len() == 1
    }));
    assert!(
        director_wakes(&nw_svc.open_board().unwrap()).is_empty(),
        "intake_wake = false must not enqueue director wake"
    );
    nw_sup.stop_ticket_watch();
}

#[test]
fn github_source_path_discovery_with_isolated_binary() {
    // NB4: Zero `std::env::set_var` calls; copy `ab` into an isolated temp dir (so no sibling
    // `ab-tickets-github` in target/debug can shadow it) and pass explicit `.env("PATH", ...)`.
    let repo_tmp = init_temp_repo("main-v2");
    let repo_root = repo_tmp.path().to_path_buf();
    // github defaults scope_label to "autobuild" (tickets.md §1); this fake adapter does not
    // advertise capabilities.scope, so opt out with `scope_label = ""` (covered below too).
    write_config(
        &repo_root,
        &format!(
            "base_branch = \"main-v2\"\n\n[tickets]\nsource = \"github\"\nscope_label = \"\"\n\n{DOCTOR_READY}"
        ),
    );

    let ab_dir = TempDir::new().unwrap();
    let isolated_ab = ab_dir.path().join("ab");
    support::copy_exec(&ab_bin(), &isolated_ab);

    let shim_dir = TempDir::new().unwrap();
    let state_file = repo_root.join("gh-shim-state.json");
    let shim_path = shim_dir.path().join("ab-tickets-github");
    support::write_exec(
        &shim_path,
        format!(
            "#!/bin/sh\nexec python3 \"{}\" --name github --state-file \"{}\" \"$@\"\n",
            fake_adapter_script().display(),
            state_file.display()
        ),
    );

    let base_path = std::env::var("PATH").unwrap_or_default();
    let test_path = format!("{}:{base_path}", shim_dir.path().display());

    // Init board first
    let init_out = ab_cmd(&isolated_ab, &repo_root)
        .args(["--json", "init", "--validate"])
        .env("PATH", &test_path)
        .output()
        .unwrap();
    assert!(
        init_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );
    let init_json: Value = serde_json::from_slice(&init_out.stdout).unwrap();
    assert_eq!(init_json["ticket_validation"]["ok"], true);
    assert_eq!(init_json["ticket_validation"]["source"], "github");
    assert_eq!(init_json["ticket_validation"]["adapter_name"], "github");

    // Without the key, the `autobuild` default applies and core refuses an adapter that cannot
    // scope, naming the `scope_label = ""` opt-out.
    let scoped_root = init_temp_repo("main-v2");
    write_config(
        scoped_root.path(),
        "base_branch = \"main-v2\"\n\n[tickets]\nsource = \"github\"\n",
    );
    let scoped_out = ab_cmd(&isolated_ab, scoped_root.path())
        .args(["--json", "init", "--validate"])
        .env("PATH", &test_path)
        .output()
        .unwrap();
    let scoped_text = format!(
        "{}{}",
        String::from_utf8_lossy(&scoped_out.stdout),
        String::from_utf8_lossy(&scoped_out.stderr)
    );
    assert!(
        scoped_text.contains("capabilities.scope = false"),
        "{scoped_text}"
    );
    assert!(
        scoped_text.contains(r#"set scope_label = \"\""#),
        "{scoped_text}"
    );

    // Create + list through PATH-discovered `ab-tickets-github` shim
    let create_out = ab_cmd(&isolated_ab, &repo_root)
        .args(["--json", "ticket", "create", "GitHub Shim Ticket"])
        .env("PATH", &test_path)
        .output()
        .unwrap();
    assert!(
        create_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&create_out.stderr)
    );
    let created: Value = serde_json::from_slice(&create_out.stdout).unwrap();
    assert_eq!(created["id"], "#1");
    assert_eq!(created["source"], "github");
}

#[test]
fn hostile_parent_ab_env_never_reaches_live_board_or_adapter_children() {
    // `decoy` stands in for the live repository a specialist turn's environment points at.
    let decoy = init_temp_repo("main-v2");
    let decoy_root = decoy.path().to_path_buf();
    support::service_for_repo(decoy_root.clone(), "user".into(), None)
        .unwrap()
        .init(false)
        .unwrap();

    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let scratch = TempDir::new().unwrap();
    let state_file = scratch.path().join("adapter-state.json");
    let env_dump = scratch.path().join("adapter-env.jsonl");
    let cmd = adapter_cmd_args(
        &state_file,
        &["--env-dump-file", &env_dump.display().to_string()],
    );
    write_config(
        &root,
        &format!(
            "base_branch = \"main-v2\"\n\n[tickets]\nsource = \"command\"\ncommand = {}\n",
            toml_string_array(&cmd)
        ),
    );

    // 1. Test-helper boundary: a hostile parent env (stale repo root pointing at the decoy board
    // plus stale build/actor/role/turn context) is fully sanitized; writes land in the temp board.
    let hostile = support::env_with_overrides(&[
        ("AB_REPO_ROOT", decoy_root.as_os_str()),
        ("AB_BUILD", OsStr::new("decoy-build")),
        ("AB_BUILD_BRANCH", OsStr::new("ab/decoy-build")),
        ("AB_TARGET_BRANCH", OsStr::new("decoy-target")),
        ("AB_ACTOR", OsStr::new("coder:decoy-build")),
        ("AB_ROLE", OsStr::new("coder")),
        ("AB_TURN_ID", OsStr::new("trn_decoy")),
        ("AB_SOME_FUTURE_VAR", OsStr::new("leak")),
    ]);
    let create_out = support::ab_command_from_env(&ab_bin(), &root, hostile.clone())
        .args(["--json", "ticket", "create", "Hostile Env Ticket"])
        .output()
        .unwrap();
    assert!(
        create_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&create_out.stderr)
    );
    let created: Value = serde_json::from_slice(&create_out.stdout).unwrap();
    let created_id = created["id"].as_str().unwrap().to_string();

    let temp_board = support::service_for_repo(root.clone(), "user".into(), None)
        .unwrap()
        .open_board()
        .unwrap();
    let mirrored = temp_board.get_ticket(&created_id).unwrap().unwrap();
    assert_eq!(mirrored.title, "Hostile Env Ticket");

    // 2. Production boundary: even when `ab` itself runs with stale build/actor/turn context
    // (deliberately re-injected on top of the sanitized baseline), adapter children it spawns
    // receive no `AB_*` variables at all -- not even the pinned AB_REPO_ROOT.
    for args in [
        vec!["--json", "ticket", "list"],
        vec!["--json", "ticket", "show", created_id.as_str()],
        vec!["--json", "ticket", "validate"],
    ] {
        let out = support::ab_command_from_env(&ab_bin(), &root, hostile.clone())
            .env("AB_BUILD", "stale-build")
            .env("AB_BUILD_BRANCH", "ab/stale")
            .env("AB_TARGET_BRANCH", "stale-target")
            .env("AB_ACTOR", "coder:stale")
            .env("AB_ROLE", "coder")
            .env("AB_TURN_ID", "trn_stale")
            .env("AB_SOME_FUTURE_VAR", "leak")
            .args(&args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?} stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let dumps = fs::read_to_string(&env_dump).unwrap();
    let dumps: Vec<Value> = dumps
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(dumps.len() >= 4, "expected one env dump per adapter spawn");
    for dump in &dumps {
        assert_eq!(dump, &json!({}), "adapter child inherited AB_* env");
    }

    // 3. The decoy ("live") board was never touched.
    let decoy_board = support::service_for_repo(decoy_root.clone(), "user".into(), None)
        .unwrap()
        .open_board()
        .unwrap();
    assert!(decoy_board.list_tickets(None).unwrap().is_empty());
    assert!(
        decoy_board
            .read_messages(Some("intake"), None, None, 20)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn cli_validate_returns_promptly_when_adapter_descendant_holds_pipes() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    // Reads initialize, starts a long-lived descendant inheriting stdout/stderr, emits invalid
    // JSON and exits.
    let script = "read line; sleep 60 & printf 'not json\\n'; exit 0";
    let cmd = vec!["sh".to_string(), "-c".to_string(), script.to_string()];
    write_config(
        &root,
        &format!(
            "base_branch = \"main-v2\"\n\n[tickets]\nsource = \"command\"\ncommand = {}\n",
            toml_string_array(&cmd)
        ),
    );
    let started = Instant::now();
    let out = ab_cmd(&ab_bin(), &root)
        .args(["ticket", "validate"])
        .output()
        .unwrap();
    let elapsed = started.elapsed();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("invalid protocol message"),
        "stderr: {stderr}"
    );
    assert!(elapsed < Duration::from_secs(5), "took {elapsed:?}");
}

/// T-43 items 3 + 5: `ab ticket list/show` surface adapter diagnostics on stderr (sanitized,
/// untruncated) and in the `--json` envelope; missing tickets print the structured envelope,
/// name the adapter's canonical id and exit nonzero; real adapter errors stay plain errors.
#[test]
fn cli_ticket_list_show_diagnostics_and_canonical_missing_ids() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let state_file = root.join("adapter-state.json");
    let configure = |extra: &[&str]| {
        let cmd = adapter_cmd_args(&state_file, extra);
        write_config(
            &root,
            &format!(
                "base_branch = \"main-v2\"\n\n[tickets]\nsource = \"command\"\ncommand = {}\n",
                toml_string_array(&cmd)
            ),
        );
    };
    let run = |args: &[&str]| {
        let out = ab_cmd(&ab_bin(), &root).args(args).output().unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let warning_lines = |stderr: &str| -> Vec<String> {
        stderr
            .lines()
            .filter(|l| l.starts_with("warning: ticket adapter: "))
            .map(str::to_string)
            .collect()
    };

    configure(&[]);
    let svc = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    svc.init(false).unwrap();

    // Empty list: human `(no tickets)`, JSON envelope with empty arrays.
    let (code, stdout, stderr) = run(&["ticket", "list"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout.trim(), "(no tickets)");
    assert!(warning_lines(&stderr).is_empty(), "{stderr}");
    let (code, stdout, _) = run(&["--json", "ticket", "list"]);
    assert_eq!(code, Some(0));
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v, json!({"tickets": [], "diagnostics": []}));

    let t1 = svc
        .ticket_create_with_options(
            "First",
            "spec",
            "ready",
            None,
            CreateTicketOptions::default(),
        )
        .unwrap();
    assert_eq!(t1.id, "#1");

    // Successful show without diagnostics: no warning line, `diagnostics == []`.
    let (code, stdout, stderr) = run(&["--json", "ticket", "show", "1"]);
    assert_eq!(code, Some(0), "{stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["ticket"]["id"], "#1");
    assert_eq!(v["diagnostics"], json!([]));
    assert!(warning_lines(&stderr).is_empty(), "{stderr}");

    // Missing ticket (null get): canonical id from `resolved_id`, structured JSON, exit 1.
    let (code, stdout, stderr) = run(&["ticket", "show", "999"]);
    assert_eq!(code, Some(1));
    assert!(stdout.is_empty(), "{stdout}");
    assert!(stderr.contains("ticket not found: #999"), "{stderr}");
    let (code, stdout, stderr) = run(&["--json", "ticket", "show", "999"]);
    assert_eq!(code, Some(1));
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v, json!({"ticket": null, "diagnostics": []}));
    assert!(stderr.contains("ticket not found: #999"), "{stderr}");
    // Service API keeps its error contract.
    let err = svc.ticket_show("999").unwrap_err();
    assert_eq!(err.to_string(), "ticket not found: #999");

    // `build start` names the canonical id too.
    let err = svc.build_start("999", None, None).unwrap_err();
    assert!(
        format!("{err:#}").contains("ticket not found: #999"),
        "{err:#}"
    );

    // Diagnostics: list + get, including a control-char and a long one.
    let long = "L".repeat(300);
    let esc = "bad \u{1b}[31mred\u{1b}[0m";
    configure(&[
        "--list-diagnostic",
        "list one",
        "--list-diagnostic",
        esc,
        "--get-diagnostic",
        &long,
        "--get-null",
        "5",
    ]);
    let (code, stdout, stderr) = run(&["ticket", "list"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stdout.contains("#1"), "{stdout}");
    assert_eq!(
        warning_lines(&stderr),
        vec![
            "warning: ticket adapter: list one".to_string(),
            "warning: ticket adapter: bad [31mred[0m".to_string(),
        ]
    );
    assert!(!stderr.contains('\u{1b}'), "{stderr:?}");
    let (code, stdout, stderr) = run(&["--json", "ticket", "list"]);
    assert_eq!(code, Some(0), "{stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["diagnostics"], json!(["list one", esc]));
    assert!(
        stdout.contains("\\u001b"),
        "JSON keeps ESC escaped: {stdout}"
    );
    assert_eq!(v["tickets"].as_array().unwrap().len(), 1);
    assert_eq!(warning_lines(&stderr).len(), 2, "{stderr}");

    // Successful show with a (long, untruncated) diagnostic.
    let (code, stdout, stderr) = run(&["ticket", "show", "1"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stdout.contains("First"), "{stdout}");
    assert_eq!(
        warning_lines(&stderr),
        vec![format!("warning: ticket adapter: {long}")]
    );
    let (code, stdout, _) = run(&["--json", "ticket", "show", "1"]);
    assert_eq!(code, Some(0));
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["ticket"]["id"], "#1");
    assert_eq!(v["diagnostics"], json!([long]));

    // Null get with two diagnostics (e.g. a GitHub pull request).
    configure(&[
        "--get-null",
        "5",
        "--get-diagnostic",
        "#5 is a pull request",
        "--get-diagnostic",
        "second",
    ]);
    let (code, stdout, stderr) = run(&["ticket", "show", "5"]);
    assert_eq!(code, Some(1));
    assert!(stdout.is_empty(), "{stdout}");
    assert_eq!(
        warning_lines(&stderr),
        vec![
            "warning: ticket adapter: #5 is a pull request".to_string(),
            "warning: ticket adapter: second".to_string(),
        ]
    );
    let warn_at = stderr.find("warning: ticket adapter: second").unwrap();
    let err_at = stderr.find("ticket not found: #5").unwrap();
    assert!(warn_at < err_at, "{stderr}");
    let (code, stdout, stderr) = run(&["--json", "ticket", "show", "5"]);
    assert_eq!(code, Some(1));
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        v,
        json!({"ticket": null, "diagnostics": ["#5 is a pull request", "second"]})
    );
    assert_eq!(warning_lines(&stderr).len(), 2, "{stderr}");

    // Adapter not_found RPC error: raw input id, empty diagnostics envelope.
    configure(&["--get-not-found-error"]);
    let (code, stdout, stderr) = run(&["--json", "ticket", "show", "999"]);
    assert_eq!(code, Some(1));
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v, json!({"ticket": null, "diagnostics": []}));
    assert!(stderr.contains("ticket not found: 999"), "{stderr}");
    assert!(!stderr.contains("#999"), "{stderr}");
    let (code, _, stderr) = run(&["ticket", "show", "999"]);
    assert_eq!(code, Some(1));
    assert!(stderr.contains("ticket not found: 999"), "{stderr}");

    // Other adapter RPC errors propagate as plain errors with no JSON on stdout.
    configure(&["--fail-method", "ticket.get"]);
    let (code, stdout, stderr) = run(&["--json", "ticket", "show", "1"]);
    assert_ne!(code, Some(0));
    assert!(stdout.is_empty(), "{stdout}");
    assert!(stderr.contains("injected failure"), "{stderr}");
    configure(&["--fail-method", "ticket.list"]);
    let (code, stdout, _) = run(&["--json", "ticket", "list"]);
    assert_ne!(code, Some(0));
    assert!(stdout.is_empty(), "{stdout}");
}

/// Zombie-aware liveness probe: a reaped or zombie PID counts as dead.
fn pid_alive(pid: i32) -> bool {
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => !stat
            .rsplit_once(')')
            .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z')),
        // SAFETY: signal 0 only probes existence.
        Err(_) => unsafe { libc::kill(pid, 0) == 0 },
    }
}

/// Every PID (adapter leader + descendant) recorded in a fake-adapter `--pid-log`.
fn read_pid_log(path: &Path) -> Vec<i32> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .split_whitespace()
        .filter_map(|p| p.parse().ok())
        .collect()
}

/// Failure-path cleanup for supervisor tests: on panic, stops the supervisor thread and
/// SIGKILLs every logged adapter process group and PID so nothing leaks past the test.
struct SupervisorTestGuard {
    stop: Arc<std::sync::atomic::AtomicBool>,
    pid_log: PathBuf,
}

impl Drop for SupervisorTestGuard {
    fn drop(&mut self) {
        if !thread::panicking() {
            return;
        }
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        for line in fs::read_to_string(&self.pid_log)
            .unwrap_or_default()
            .lines()
        {
            let pids: Vec<i32> = line
                .split_whitespace()
                .filter_map(|p| p.parse().ok())
                .filter(|p| *p > 0)
                .collect();
            // SAFETY: plain signal delivery; the first PID is the adapter's process-group leader.
            unsafe {
                if let Some(leader) = pids.first() {
                    libc::kill(-leader, libc::SIGKILL);
                }
                for pid in &pids {
                    libc::kill(*pid, libc::SIGKILL);
                }
            }
        }
    }
}

/// T-49: `ab up` shutdown while the ticket watch is hung in the adapter's `initialize` handshake
/// must not wait out the 30s RPC timeout. The stop-aware handshake kills and reaps the adapter
/// group promptly, and a stop is never counted (or logged) as a watch startup failure.
#[test]
fn supervisor_shutdown_during_hung_watch_initialize_is_bounded() {
    let tmp = init_temp_repo("main");
    let root = tmp.path().to_path_buf();
    let state = root.join("tickets.json");
    let trace = root.join("tickets.trace");
    let pid_log = root.join("tickets.pids");
    let runner = root.join("noop.sh");
    support::write_exec(&runner, "#!/bin/sh\nexit 0\n");
    let config_body = |tickets: &str| {
        format!(
            "base_branch = \"main\"\n[director]\nmode = \"interactive\"\n[runtime]\npoll_interval_ms = 50\n[roles.default]\nrunner = \"cmd:{}\"\n{tickets}[verify]\ncommands = [\"true\"]\n",
            runner.display()
        )
    };
    write_config(&root, &config_body(""));
    let svc = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    svc.init(false).unwrap();

    let cmd = adapter_cmd_args(
        &state,
        &[
            "--hang-method",
            "initialize",
            "--spawn-descendant",
            "--pid-log",
            pid_log.to_str().unwrap(),
            "--trace-file",
            trace.to_str().unwrap(),
        ],
    );
    write_config(
        &root,
        &config_body(&format!(
            "[tickets]\nsource = \"command\"\ncommand = {}\n",
            toml_string_array(&cmd)
        )),
    );
    let cfg = autobuild::config::Config::load(&root).unwrap();

    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _guard = SupervisorTestGuard {
        stop: Arc::clone(&stop),
        pid_log: pid_log.clone(),
    };
    let log_path = supervisor_log_path(&root);
    let sup_root = root.clone();
    let sup_stop = Arc::clone(&stop);
    let sup_log = log_path.clone();
    let sup = thread::spawn(move || {
        let mut sup = Supervisor::with_log_sink(
            sup_root,
            cfg,
            SupervisorLogSink::buffered(Arc::new(SupervisorLogBuffer::new(2000)), sup_log),
        );
        sup.set_watch_backoff_for_tests(
            Duration::from_millis(50),
            Duration::from_millis(400),
            Duration::from_secs(2),
        );
        let res = sup.run_until_shutdown(sup_stop);
        (res, sup.watch_startup_failure_count_for_tests())
    });

    // Barrier: the adapter logged its PIDs and received `initialize`. With no pending
    // finalizations this is the ticket watch's handshake, now hung.
    assert!(
        wait_until(Duration::from_secs(20), || {
            fs::read_to_string(&trace)
                .unwrap_or_default()
                .contains("initialize")
                && !read_pid_log(&pid_log).is_empty()
        }),
        "ticket watch never reached its initialize handshake"
    );
    thread::sleep(Duration::from_millis(200));
    let pids = read_pid_log(&pid_log);
    assert!(pids.len() >= 2, "expected leader + descendant: {pids:?}");
    assert!(pids.iter().all(|p| pid_alive(*p)), "adapter must be hung");

    let stopped_at = Instant::now();
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let (res, startup_failures) = sup.join().expect("supervisor thread panicked");
    let elapsed = stopped_at.elapsed();
    res.expect("supervisor run");
    assert!(
        elapsed < Duration::from_secs(5),
        "shutdown during a hung watch handshake took {elapsed:?} (must not wait out the RPC timeout)"
    );

    let pids = read_pid_log(&pid_log);
    assert!(
        wait_until(Duration::from_secs(5), || pids
            .iter()
            .all(|p| !pid_alive(*p))),
        "adapter processes survived shutdown: {pids:?}"
    );
    assert_eq!(startup_failures, 0, "a stop is not a startup failure");
    let log = fs::read_to_string(&log_path).unwrap_or_default();
    assert!(
        !log.contains("ticket adapter watch failed to start"),
        "stop logged as a startup failure:\n{log}"
    );
}

// --- T-81: `ready_assignee = "me"` resolution (tickets.md §2 / §3.1) ---

fn me_ticket(id: &str, assignee: &str, updated_at: &str) -> Value {
    json!({
        "id": id, "title": format!("Ticket {id}"), "body": "", "status": "ready",
        "target_branch": "main-v2", "labels": ["autobuild-ready"], "priority": "normal",
        "assignees": [assignee], "blocked_by": [], "blockers_resolved": true,
        "unresolved_blockers": [], "kind": "work", "parent_id": null,
        "external_url": null,
        "created_at": "2026-12-01T00:01:00Z", "updated_at": updated_at
    })
}

/// Seeds #10 (alice), #15 (bob) and #16 (literal `me`), all otherwise ready-eligible.
fn seed_me_state(state_file: &Path) {
    let ts = "2026-12-01T00:01:00Z";
    fs::write(
        state_file,
        serde_json::to_string_pretty(&json!({
            "next_id": 20,
            "ts_seq": 500,
            "tickets": {
                "#10": me_ticket("#10", "alice", ts),
                "#15": me_ticket("#15", "bob", ts),
                "#16": me_ticket("#16", "me", ts),
            }
        }))
        .unwrap(),
    )
    .unwrap();
}

fn write_me_config(root: &Path, cmd: &[String], ready_assignee: &str) {
    write_config(
        root,
        &format!(
            "base_branch = \"main-v2\"\n\n[tickets]\nsource = \"command\"\ncommand = {}\nready_labels = [\"autobuild-ready\"]\nready_assignee = \"{ready_assignee}\"\n",
            toml_string_array(cmd)
        ),
    );
}

fn trace_lines(trace: &Path) -> Vec<String> {
    fs::read_to_string(trace)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

fn intake_refs(svc: &Service) -> Vec<String> {
    let mut refs: Vec<String> = svc
        .msg_read("intake", None, None, 50)
        .unwrap()
        .into_iter()
        .map(|m| m.attachments[0].reference.clone())
        .collect();
    refs.sort();
    refs
}

/// The CLI (Service adapter path) and the Supervisor watch evaluate the same effective
/// `ready_assignee` resolved from `InitializeResult.authenticated_user`. The fake adapter does no
/// assignee filtering, so the CLI half only proves the CLI succeeds and never posts; filtering
/// itself is proven by the GitHub adapter's `ready_list_after_initialize_uses_memoized_identity`.
#[test]
fn ready_assignee_me_resolves_identically_for_cli_and_watch() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let state_file = root.join("adapter-state.json");
    let events_file = root.join("watch-events.jsonl");
    let trace = root.join("trace.log");
    seed_me_state(&state_file);
    let cmd = adapter_cmd_args(
        &state_file,
        &[
            "--authenticated-user",
            "alice",
            "--events-file",
            events_file.to_str().unwrap(),
            "--trace-file",
            trace.to_str().unwrap(),
        ],
    );
    write_me_config(&root, &cmd, "me");
    let svc = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    svc.init(false).unwrap();

    // (a) CLI ready list: succeeds, passes the adapter's result through, posts nothing.
    let out = ab_cmd(&ab_bin(), &root)
        .args(["--json", "ticket", "list", "--status", "ready"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let mut ids: Vec<&str> = v["tickets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap())
        .collect();
    ids.sort();
    assert_eq!(ids, ["#10", "#15", "#16"]);
    assert!(
        intake_refs(&svc).is_empty(),
        "CLI reads never post to #intake"
    );
    assert_eq!(trace_lines(&trace)[..2], ["initialize", "ticket.list"]);

    // (b) Watch snapshot: exactly one announcement, for #10 (alice). #15 (bob) and #16 (literal
    // `me`) are not eligible, and the CLI's write-through left no suppression for #10.
    let log_buf = Arc::new(SupervisorLogBuffer::new(200));
    let log_sink = SupervisorLogSink::buffered(Arc::clone(&log_buf), supervisor_log_path(&root));
    let mut sup = Supervisor::with_log_sink(root.clone(), svc.config.clone(), log_sink);
    let _ = sup.tick_once().unwrap();
    assert!(
        wait_until(Duration::from_secs(10), || intake_refs(&svc).len() == 1),
        "expected one #intake announcement; logs: {:?}",
        log_buf.snapshot()
    );
    // Give the rest of the snapshot time to (not) announce anything else.
    thread::sleep(Duration::from_millis(300));
    assert_eq!(intake_refs(&svc), ["#10"]);
    assert!(
        log_buf.snapshot().iter().any(|e| e
            .message
            .contains("ready_assignee \"me\" resolved to alice")),
        "{:?}",
        log_buf.snapshot()
    );

    // (c) Push: #17 assigned `ALICE` announces; #18 assigned literal `me` does not.
    for (id, who) in [("#17", "ALICE"), ("#18", "me")] {
        append_jsonl(
            &events_file,
            &json!({
                "method": "event.ticket_upserted",
                "params": { "ticket": me_ticket(id, who, "2026-12-01T00:02:00Z") }
            }),
        );
    }
    assert!(
        wait_until(Duration::from_secs(10), || {
            svc.open_board()
                .unwrap()
                .get_ticket("#18")
                .unwrap()
                .is_some()
        }),
        "push events never mirrored"
    );
    assert!(wait_until(Duration::from_secs(5), || intake_refs(&svc)
        .len()
        == 2));
    thread::sleep(Duration::from_millis(300));
    assert_eq!(intake_refs(&svc), ["#10", "#17"]);
    sup.stop_ticket_watch();
}

/// Regression (#2129): an adapter whose authenticated login is itself `me` resolves
/// successfully, and tickets assigned to that user (any case) are announced by both the watch
/// snapshot and push upserts; only the unresolved sentinel fails closed.
#[test]
fn ready_assignee_me_resolved_to_login_me_is_announced() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let state_file = root.join("adapter-state.json");
    let events_file = root.join("watch-events.jsonl");
    seed_me_state(&state_file);
    let cmd = adapter_cmd_args(
        &state_file,
        &[
            "--authenticated-user",
            "me",
            "--events-file",
            events_file.to_str().unwrap(),
        ],
    );
    write_me_config(&root, &cmd, "me");
    let svc = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    svc.init(false).unwrap();

    // Snapshot: only #16 (assigned `me`) announces; #10 (alice) and #15 (bob) do not.
    let log_buf = Arc::new(SupervisorLogBuffer::new(200));
    let log_sink = SupervisorLogSink::buffered(Arc::clone(&log_buf), supervisor_log_path(&root));
    let mut sup = Supervisor::with_log_sink(root.clone(), svc.config.clone(), log_sink);
    let _ = sup.tick_once().unwrap();
    assert!(
        wait_until(Duration::from_secs(10), || intake_refs(&svc).len() == 1),
        "expected one #intake announcement; logs: {:?}",
        log_buf.snapshot()
    );
    thread::sleep(Duration::from_millis(300));
    assert_eq!(intake_refs(&svc), ["#16"]);
    assert!(
        log_buf
            .snapshot()
            .iter()
            .any(|e| e.message.contains("ready_assignee \"me\" resolved to me")),
        "{:?}",
        log_buf.snapshot()
    );

    // Push: #17 assigned `ME` announces (case-insensitive); #18 assigned `alice` does not.
    for (id, who) in [("#17", "ME"), ("#18", "alice")] {
        append_jsonl(
            &events_file,
            &json!({
                "method": "event.ticket_upserted",
                "params": { "ticket": me_ticket(id, who, "2026-12-01T00:02:00Z") }
            }),
        );
    }
    assert!(
        wait_until(Duration::from_secs(10), || {
            svc.open_board()
                .unwrap()
                .get_ticket("#18")
                .unwrap()
                .is_some()
        }),
        "push events never mirrored"
    );
    assert!(wait_until(Duration::from_secs(5), || intake_refs(&svc)
        .len()
        == 2));
    thread::sleep(Duration::from_millis(300));
    assert_eq!(intake_refs(&svc), ["#16", "#17"]);
    sup.stop_ticket_watch();
}

#[test]
fn ready_assignee_me_without_authenticated_user_fails_initialize() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let state_file = root.join("adapter-state.json");
    let trace = root.join("trace.log");
    seed_me_state(&state_file);
    // No `--authenticated-user`: an older adapter that never fills the field.
    let cmd = adapter_cmd_args(&state_file, &["--trace-file", trace.to_str().unwrap()]);
    write_me_config(&root, &cmd, "me");
    let svc = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    svc.init(false).unwrap();
    let state_before = fs::read_to_string(&state_file).unwrap();
    let run = |args: &[&str]| ab_cmd(&ab_bin(), &root).args(args).output().unwrap();
    let assert_actionable = |stderr: &str| {
        assert!(stderr.contains("ready_assignee"), "{stderr}");
        assert!(stderr.contains("literal login"), "{stderr}");
    };

    let out = run(&["ticket", "list", "--status", "ready"]);
    assert!(!out.status.success());
    assert_actionable(&String::from_utf8_lossy(&out.stderr));

    let out = run(&["ticket", "show", "10"]);
    assert!(!out.status.success());
    assert_actionable(&String::from_utf8_lossy(&out.stderr));

    let out = run(&["--json", "ticket", "validate"]);
    assert_eq!(out.status.code(), Some(1));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["ok"], false, "{v}");
    assert_actionable(&v["errors"].to_string());

    let out = run(&["ticket", "create", "Never written"]);
    assert!(!out.status.success());
    assert_actionable(&String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        fs::read_to_string(&state_file).unwrap(),
        state_before,
        "a refused session must not mutate the ticket source"
    );

    let seen = trace_lines(&trace);
    for op in [
        "ticket.list",
        "ticket.get",
        "ticket.validate",
        "ticket.create",
    ] {
        assert!(!seen.iter().any(|m| m == op), "{op} was sent: {seen:?}");
    }

    // Supervisor watch: fails to start with the same message; nothing mirrored or announced.
    let log_buf = Arc::new(SupervisorLogBuffer::new(200));
    let log_sink = SupervisorLogSink::buffered(Arc::clone(&log_buf), supervisor_log_path(&root));
    let mut sup = Supervisor::with_log_sink(root.clone(), svc.config.clone(), log_sink);
    sup.set_watch_backoff_for_tests(
        Duration::from_millis(50),
        Duration::from_millis(200),
        Duration::from_secs(10),
    );
    let _ = sup.tick_once().unwrap();
    assert!(
        wait_until(Duration::from_secs(10), || {
            log_buf.snapshot().iter().any(|e| {
                e.message.contains("ticket adapter watch failed to start")
                    && e.message.contains("literal login")
            })
        }),
        "{:?}",
        log_buf.snapshot()
    );
    sup.stop_ticket_watch();
    let seen = trace_lines(&trace);
    assert!(!seen.iter().any(|m| m == "watch.start"), "{seen:?}");
    assert!(
        svc.open_board()
            .unwrap()
            .get_ticket("#10")
            .unwrap()
            .is_none()
    );
    assert!(intake_refs(&svc).is_empty());
}

/// A literal `ready_assignee` is used as-is (old adapters omit `authenticated_user`).
#[test]
fn literal_ready_assignee_ignores_authenticated_user() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let state_file = root.join("adapter-state.json");
    seed_me_state(&state_file);
    // The fake only sends `authenticated_user` under `me`, so under a literal value it is absent.
    let cmd = adapter_cmd_args(&state_file, &["--authenticated-user", "bob"]);
    write_me_config(&root, &cmd, "alice");
    let svc = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    svc.init(false).unwrap();

    let mut sup = Supervisor::new(root.clone(), svc.config.clone());
    let _ = sup.tick_once().unwrap();
    assert!(wait_until(Duration::from_secs(10), || {
        svc.open_board()
            .unwrap()
            .get_ticket("#16")
            .unwrap()
            .is_some()
            && !intake_refs(&svc).is_empty()
    }));
    thread::sleep(Duration::from_millis(300));
    assert_eq!(intake_refs(&svc), ["#10"]);
    sup.stop_ticket_watch();
}

#[test]
fn cli_ticket_search_local_and_external() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let run = |args: &[&str]| {
        let out = ab_cmd(&ab_bin(), &root).args(args).output().unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let json_ids = |stdout: &str| -> Vec<String> {
        let v: Value = serde_json::from_str(stdout).unwrap();
        v["tickets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["id"].as_str().unwrap().to_string())
            .collect()
    };

    // (a) Local Board.
    write_config(
        &root,
        "base_branch = \"main-v2\"\n\n[tickets]\nsource = \"local\"\n",
    );
    let svc = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    svc.init(false).unwrap();
    let labelled = |labels: &[&str]| CreateTicketOptions {
        labels: labels.iter().map(ToString::to_string).collect(),
        ..CreateTicketOptions::default()
    };
    let t1 = svc
        .ticket_create_with_options(
            "Login crash",
            "app dies",
            "triage",
            None,
            CreateTicketOptions::default(),
        )
        .unwrap();
    let t2 = svc
        .ticket_create_with_options(
            "Unrelated",
            "nope",
            "ready",
            None,
            labelled(&["login-flow"]),
        )
        .unwrap();
    let t3 = svc
        .ticket_create_with_options(
            "Old login bug",
            "fixed",
            "done",
            None,
            CreateTicketOptions::default(),
        )
        .unwrap();
    let _t4 = svc
        .ticket_create_with_options(
            "Other",
            "nothing",
            "triage",
            None,
            CreateTicketOptions::default(),
        )
        .unwrap();
    // Touch the oldest match so it sorts first (updated_at DESC).
    svc.ticket_update(&t1.id, None, Some("app dies on submit"), None, None)
        .unwrap();

    let (code, stdout, stderr) = run(&["ticket", "search", "LOGIN"]);
    assert_eq!(code, Some(0), "{stderr}");
    let t1 = svc.ticket_show(&t1.id).unwrap();
    let expect_line = |t: &autobuild::board::Ticket| {
        let mut line = format!(
            "{} [{} | {} -> {}] {}",
            t.id, t.status, t.priority, t.target_branch, t.title
        );
        if !t.labels.is_empty() {
            line.push_str(&format!(" [labels: {}]", t.labels.join(", ")));
        }
        line
    };
    assert_eq!(
        stdout.lines().collect::<Vec<_>>(),
        vec![expect_line(&t1), expect_line(&t3), expect_line(&t2)],
        "done included; label match; most recently updated first"
    );
    let (code, stdout, stderr) = run(&["--json", "ticket", "search", "login"]);
    assert_eq!(code, Some(0), "{stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["diagnostics"], json!([]));
    assert_eq!(
        v.as_object().unwrap().keys().collect::<Vec<_>>(),
        vec!["diagnostics", "tickets"]
    );
    assert_eq!(
        json_ids(&stdout),
        vec![t1.id.clone(), t3.id.clone(), t2.id.clone()]
    );
    let (_, stdout, _) = run(&["--json", "ticket", "search", "login", "--status", "done"]);
    assert_eq!(json_ids(&stdout), vec![t3.id.clone()]);
    let (_, stdout, _) = run(&["--json", "ticket", "search", "login", "--limit", "1"]);
    assert_eq!(json_ids(&stdout), vec![t1.id.clone()]);
    let (code, stdout, _) = run(&["ticket", "search", "zzz-no-match"]);
    assert_eq!(code, Some(0));
    assert_eq!(stdout.trim(), "(no tickets)");

    // (d) Validation.
    for bad in ["0", "101"] {
        let (code, _, stderr) = run(&["ticket", "search", "login", "--limit", bad]);
        assert_eq!(code, Some(2), "--limit {bad}: {stderr}");
    }
    let (code, _, stderr) = run(&["ticket", "search", "  "]);
    assert_eq!(code, Some(1));
    assert!(
        stderr.contains("search query must not be empty"),
        "{stderr}"
    );
    let (code, _, stderr) = run(&["ticket", "search", "login", "--status", "doing"]);
    assert_eq!(code, Some(1), "{stderr}");

    // (b) External adapter: seeded directly in its state (never through `ab`, so the Board
    // has no mirror rows until the search writes them through).
    let ext = TempDir::new().unwrap();
    let ext_root = ext.path().join("repo");
    fs::create_dir_all(&ext_root).unwrap();
    for args in [
        &["init", "-b", "main-v2"][..],
        &["config", "user.name", "Test User"],
        &["config", "user.email", "test@example.com"],
        &["commit", "--allow-empty", "-m", "initial"],
    ] {
        run_git(&ext_root, args);
    }
    let state_file = ext.path().join("adapter-state.json");
    let wire = |id: &str, title: &str, status: &str| {
        json!({
            "id": id, "title": title, "body": "", "status": status,
            "target_branch": "main-v2", "labels": [], "priority": "normal",
            "assignees": [], "blocked_by": [], "blockers_resolved": true,
            "unresolved_blockers": [], "kind": "work", "parent_id": null,
            "external_url": null,
            "created_at": "2026-12-01T00:00:00Z", "updated_at": "2026-12-01T00:00:00Z",
        })
    };
    let state = json!({
        "next_id": 4,
        "ts_seq": 100,
        "tickets": {
            "#1": wire("#1", "alpha one", "triage"),
            "#2": wire("#2", "alpha two", "done"),
            "#3": wire("#3", "beta", "ready"),
        },
    });
    fs::write(&state_file, serde_json::to_string_pretty(&state).unwrap()).unwrap();
    let trace = ext.path().join("trace.log");
    let configure = |extra: &[&str]| {
        let mut args = vec!["--trace-file", trace.to_str().unwrap()];
        args.extend_from_slice(extra);
        let cmd = adapter_cmd_args(&state_file, &args);
        write_config(
            &ext_root,
            &format!(
                "base_branch = \"main-v2\"\n\n[tickets]\nsource = \"command\"\ncommand = {}\n",
                toml_string_array(&cmd)
            ),
        );
    };
    let run_ext = |args: &[&str]| {
        let out = ab_cmd(&ab_bin(), &ext_root).args(args).output().unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    configure(&[]);
    let ext_svc = support::service_for_repo(ext_root.clone(), "director".into(), None).unwrap();
    ext_svc.init(false).unwrap();
    assert!(
        ext_svc
            .open_board()
            .unwrap()
            .get_ticket("#1")
            .unwrap()
            .is_none(),
        "no mirror row before the search"
    );

    // The adapter's order (#2 before #1) is kept, in human and JSON output.
    let (code, stdout, stderr) = run_ext(&["ticket", "search", "ALPHA"]);
    assert_eq!(code, Some(0), "{stderr}");
    let ids: Vec<&str> = stdout
        .lines()
        .map(|l| l.split_whitespace().next().unwrap())
        .collect();
    assert_eq!(ids, vec!["#2", "#1"], "{stdout}");
    assert!(
        stdout.contains("#2 [done | normal -> main-v2] alpha two"),
        "{stdout}"
    );
    let (code, stdout, stderr) = run_ext(&["--json", "ticket", "search", "alpha"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(json_ids(&stdout), vec!["#2", "#1"]);
    let (_, stdout, _) = run_ext(&["--json", "ticket", "search", "alpha", "--status", "triage"]);
    assert_eq!(json_ids(&stdout), vec!["#1"]);
    let (_, stdout, _) = run_ext(&["--json", "ticket", "search", "alpha", "--limit", "1"]);
    assert_eq!(json_ids(&stdout), vec!["#2"]);
    let sent: Vec<String> = fs::read_to_string(&trace)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert!(sent.iter().any(|m| m == "ticket.search"), "{sent:?}");
    assert!(!sent.iter().any(|m| m == "ticket.list"), "{sent:?}");

    // Mirror write-through, checked on the Board itself.
    let board = ext_svc.open_board().unwrap();
    for (id, title, status) in [("#1", "alpha one", "triage"), ("#2", "alpha two", "done")] {
        let row = board
            .get_ticket(id)
            .unwrap()
            .unwrap_or_else(|| panic!("{id} mirrored"));
        assert_eq!((row.title.as_str(), row.status.as_str()), (title, status));
    }
    assert!(
        board.get_ticket("#3").unwrap().is_none(),
        "non-matches are not mirrored"
    );
    drop(board);

    // Diagnostics: stderr warning in human mode, `.diagnostics` in JSON mode.
    configure(&["--search-diagnostic", "probe-diag"]);
    let (code, stdout, stderr) = run_ext(&["ticket", "search", "alpha"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stdout.contains("alpha one"), "{stdout}");
    assert!(
        stderr.contains("warning: ticket adapter: probe-diag"),
        "{stderr}"
    );
    assert!(!stdout.contains("probe-diag"), "{stdout}");
    let (code, stdout, stderr) = run_ext(&["--json", "ticket", "search", "alpha"]);
    assert_eq!(code, Some(0), "{stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["diagnostics"], json!(["probe-diag"]));

    // (c) No search capability: actionable error before any `ticket.search`.
    fs::remove_file(&trace).unwrap();
    configure(&["--disable-caps", "search"]);
    let (code, stdout, stderr) = run_ext(&["ticket", "search", "alpha"]);
    assert_eq!(code, Some(1), "{stdout}");
    assert!(
        stderr.contains("ticket adapter `fake` does not support capability `search`"),
        "{stderr}"
    );
    assert!(stderr.contains("ab ticket list --all"), "{stderr}");
    assert!(!stderr.contains("method_not_found"), "{stderr}");
    let sent = fs::read_to_string(&trace).unwrap();
    assert!(!sent.contains("ticket.search"), "{sent}");
}

/// Mission Control upgrade filing (ADR 021 §2) on an external ticket source: B is refused on the
/// filing lock while A is *inside* the gated `ticket.create` RPC, so the lock is held across the
/// RPC and its mirror upsert, not just the initial re-check. Exactly one create reaches the
/// adapter. Every wait is a watchdog bound, never an ordering sleep.
#[cfg(unix)]
#[test]
fn upgrade_ticket_filing_holds_lock_across_external_create() {
    use autobuild::tui::update_worker::{FileOutcome, FilingHooks, file_upgrade_ticket_for_tests};
    use autobuild::updates::AvailableUpdate;
    use std::sync::mpsc;

    const WATCHDOG: Duration = Duration::from_secs(20);
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let state_file = root.join("adapter-state.json");
    let trace = root.join("trace.log");
    let gate_dir = root.join("gate");
    let gate_spec = format!("ticket.create={}", gate_dir.display());
    let cmd = adapter_cmd_args(
        &state_file,
        &[
            "--trace-file",
            &trace.display().to_string(),
            "--gate-method",
            &gate_spec,
        ],
    );
    write_config(
        &root,
        &format!(
            "base_branch = \"main-v2\"\n\n[tickets]\nsource = \"command\"\ncommand = {}\n",
            toml_string_array(&cmd)
        ),
    );
    support::service_for_repo(root.clone(), "director".into(), None)
        .unwrap()
        .init(false)
        .unwrap();

    let update = AvailableUpdate {
        version: "2.0.1".into(),
        tag: "v2.0.1".into(),
        html_url: "https://github.com/defrex/autobuild/releases/tag/v2.0.1".into(),
        name: None,
        body: "notes".into(),
        published_at: None,
    };
    let creates = || {
        trace_lines(&trace)
            .iter()
            .filter(|l| l.as_str() == "ticket.create")
            .count()
    };
    let entered = || {
        fs::read_to_string(gate_dir.join("entered"))
            .unwrap_or_default()
            .lines()
            .count()
    };

    let (a_tx, a_rx) = mpsc::channel();
    let (a_root, a_update) = (root.clone(), update.clone());
    let a = thread::spawn(move || {
        let svc = support::service_for_repo(a_root.clone(), "user".into(), None).unwrap();
        let refused = |_: u32| panic!("A must not be refused");
        let hooks = FilingHooks {
            on_lock_refused: &refused,
            after_lock: &|| {},
        };
        let out =
            file_upgrade_ticket_for_tests(&svc, &a_root, "2.0.0", &a_update, WATCHDOG, &hooks);
        a_tx.send(out.map_err(|e| format!("{e:#}"))).unwrap();
    });

    // A holds the lock and is inside `ticket.create`.
    assert!(
        wait_until(WATCHDOG, || gate_dir.join("entered").exists()),
        "A never reached ticket.create"
    );
    assert_eq!(creates(), 1);

    let (b_refused_tx, b_refused_rx) = mpsc::channel::<u32>();
    let (b_tx, b_rx) = mpsc::channel();
    let (b_root, b_update) = (root.clone(), update.clone());
    let b = thread::spawn(move || {
        let svc = support::service_for_repo(b_root.clone(), "user".into(), None).unwrap();
        let refused = |n: u32| {
            let _ = b_refused_tx.send(n);
        };
        let hooks = FilingHooks {
            on_lock_refused: &refused,
            after_lock: &|| {},
        };
        let out =
            file_upgrade_ticket_for_tests(&svc, &b_root, "2.0.0", &b_update, WATCHDOG, &hooks);
        b_tx.send(out.map_err(|e| format!("{e:#}"))).unwrap();
    });

    assert_eq!(
        b_refused_rx
            .recv_timeout(WATCHDOG)
            .expect("B must be refused while A's create response is gated"),
        0
    );
    assert!(!gate_dir.join("release").exists());
    assert_eq!(entered(), 1);
    assert!(!b.is_finished());

    fs::write(gate_dir.join("release"), "").unwrap();
    let a_out = a_rx.recv_timeout(WATCHDOG).expect("A finished").unwrap();
    let b_out = b_rx.recv_timeout(WATCHDOG).expect("B finished").unwrap();
    a.join().unwrap();
    b.join().unwrap();

    let FileOutcome::Filed(t) = a_out else {
        panic!("A must file, got {a_out:?}");
    };
    assert_eq!(t.status, "ready");
    assert_eq!(
        match &b_out {
            FileOutcome::AlreadyOpen { ticket, version } => {
                assert_eq!(ticket.title, t.title, "AlreadyOpen carries the open ticket");
                Some((ticket.id.clone(), version.clone()))
            }
            FileOutcome::Filed(_) => None,
        },
        Some((t.id.clone(), "2.0.1".to_string()))
    );
    assert_eq!(creates(), 1);
    assert_eq!(entered(), 1);

    // Exactly one upgrade ticket in the Board mirror, the adapter's list, and its state.
    let svc = support::service_for_repo(root.clone(), "user".into(), None).unwrap();
    let is_upgrade = |title: &str| title == "Upgrade Autobuild to 2.0.1";
    let mirrored: Vec<String> = svc
        .open_board()
        .unwrap()
        .list_tickets(None)
        .unwrap()
        .into_iter()
        .filter(|t| is_upgrade(&t.title))
        .map(|t| t.id)
        .collect();
    assert_eq!(mirrored, vec![t.id.clone()]);
    let listed: Vec<String> = svc
        .ticket_list(None, false)
        .unwrap()
        .into_iter()
        .filter(|t| is_upgrade(&t.title))
        .map(|t| t.id)
        .collect();
    assert_eq!(listed, vec![t.id.clone()]);
    let state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let upstream = state["tickets"]
        .as_object()
        .unwrap()
        .values()
        .filter(|v| v["title"].as_str().is_some_and(is_upgrade))
        .count();
    assert_eq!(upstream, 1);
}

#[test]
fn normalized_claim_race_and_rebound_abort() {
    let tmp = init_temp_repo("main");
    let root = tmp.path();
    let trace = root.join("calls");
    let config = |ns: &str| {
        let args = adapter_cmd_args(
            &root.join(format!("{ns}.json")),
            &["--trace-file", trace.to_str().unwrap()],
        );
        write_config(
            root,
            &format!(
                "base_branch='main'\n[tickets]\nsource='command'\nnamespace='{ns}'\ncommand={}\n",
                toml_string_array(&args)
            ),
        );
    };
    config("shop");
    let service = || support::service_for_repo(root.into(), "director".into(), None).unwrap();
    service()
        .ticket_create("First", "body", "ready", None)
        .unwrap();
    let barrier = std::sync::Barrier::new(2);
    let winners = thread::scope(|scope| {
        let threads = ["gh#01", "1"].map(|id| {
            let barrier = &barrier;
            scope.spawn(move || {
                let svc = service();
                barrier.wait();
                svc.build_start(id, None, None)
            })
        });
        threads
            .into_iter()
            .filter_map(|h| h.join().unwrap().ok())
            .collect::<Vec<_>>()
    });
    assert_eq!(winners.len(), 1);
    let updates = || {
        trace_lines(&trace)
            .into_iter()
            .filter(|m| m == "ticket.update")
            .count()
    };
    assert_eq!(updates(), 1);
    config("docs");
    service()
        .ticket_create("Second", "body", "ready", None)
        .unwrap();
    let abort = service().build_abort(&winners[0].slug, None).unwrap();
    assert!(
        abort
            .warnings
            .iter()
            .any(|w| w.contains("different or unresolved tracker"))
    );
    assert_eq!(updates(), 1);
    let board = service().open_board().unwrap();
    assert_eq!(board.list_tickets(None).unwrap().len(), 1);
    assert_eq!(board.list_tickets(None).unwrap()[0].title, "Second");
}

#[test]
fn abort_skips_external_reset_after_lease_or_attempt_loss() {
    for (change, warning) in [
        (
            "UPDATE channels SET build_id=NULL WHERE build_id=NEW.id",
            "superseded ticket attempt",
        ),
        (
            "UPDATE leases SET holder='replacement' WHERE resource='reset:'||NEW.ticket_id",
            "lost ticket reset lease",
        ),
    ] {
        let tmp = init_temp_repo("main");
        let root = tmp.path();
        let trace = root.join("trace");
        let args = adapter_cmd_args(
            &root.join("state.json"),
            &["--trace-file", trace.to_str().unwrap()],
        );
        write_config(
            root,
            &format!(
                "base_branch='main'\n[tickets]\nsource='command'\ncommand={}\n",
                toml_string_array(&args)
            ),
        );
        let svc = support::service_for_repo(root.into(), "director".into(), None).unwrap();
        let t = svc
            .ticket_create("External", "body", "ready", None)
            .unwrap();
        let build = svc.build_start(&t.id, None, None).unwrap();
        let b = svc.open_board().unwrap();
        b.conn().execute_batch(&format!("CREATE TRIGGER supersede AFTER UPDATE OF status ON builds WHEN NEW.status='aborted' BEGIN {change}; END;")).unwrap();
        let abort = svc.build_abort(&build.slug, None).unwrap();
        assert!(
            abort.warnings.iter().any(|w| w.contains(warning)),
            "{:?}",
            abort.warnings
        );
        assert_eq!(
            trace_lines(&trace)
                .iter()
                .filter(|m| *m == "ticket.update")
                .count(),
            1
        );
        assert_eq!(
            b.get_active_lease(&format!("reset:{}", t.id))
                .unwrap()
                .is_some(),
            change.contains("replacement")
        );
    }
}

#[test]
fn watch_cannot_commit_after_fencing_while_waiting_for_writer() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path();
    let events = root.join("events");
    let cursor = root.join("cursor");
    let trace = root.join("trace");
    let args = adapter_cmd_args(
        &root.join("state.json"),
        &[
            "--events-file",
            events.to_str().unwrap(),
            "--events-cursor-file",
            cursor.to_str().unwrap(),
            "--trace-file",
            trace.to_str().unwrap(),
        ],
    );
    write_config(
        root,
        &format!(
            "base_branch='main-v2'\n[tickets]\nsource='command'\ncommand={}\n",
            toml_string_array(&args)
        ),
    );
    let svc = support::service_for_repo(root.into(), "director".into(), None).unwrap();
    svc.init(false).unwrap();
    let mut sup = Supervisor::new(root.into(), svc.config.clone());
    sup.tick_once().unwrap();
    let send = |id| {
        append_jsonl(
            &events,
            &json!({"method":"event.ticket_upserted","params":{"ticket":me_ticket(id,"alice","2026-12-01T00:01:00Z")}}),
        )
    };
    let mut b = svc.open_board().unwrap();
    send("#1");
    assert!(wait_until(Duration::from_secs(5), || b
        .get_ticket("#1")
        .unwrap()
        .is_some()));
    let first = fs::read(&cursor).unwrap();
    let tx = b.write_tx().unwrap();
    send("#2");
    assert!(wait_until(Duration::from_secs(5), || fs::read(&cursor)
        .is_ok_and(|v| v != first)));
    sup.fenced_flag_for_tests()
        .store(true, std::sync::atomic::Ordering::SeqCst);
    tx.commit().unwrap();
    assert!(wait_until(Duration::from_secs(5), || trace_lines(&trace)
        .contains(&"watch.stop".into())));
    sup.tick_once().unwrap();
    assert!(b.get_ticket("#2").unwrap().is_none());
    assert_eq!(
        trace_lines(&trace)
            .iter()
            .filter(|m| *m == "watch.start")
            .count(),
        1
    );
}
