#![cfg(unix)]
//! `ab ticket export` / `ab ticket import` end to end (tickets.md §6.1).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

use autobuild::board::CreateTicketOptions;
use autobuild::service::Service;

mod support;

fn fake_adapter_script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("fake_ticket_adapter.py")
}

fn fixture_dir(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

fn ab_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ab"))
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

fn init_temp_repo() -> TempDir {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    run_git(root, &["init", "-b", "main"]);
    run_git(root, &["config", "user.name", "Test User"]);
    run_git(root, &["config", "user.email", "test@example.com"]);
    fs::write(
        root.join(".gitignore"),
        ".autobuild/\n.agents/\n.claude/\nautobuild.toml\n*.json\n*.jsonl\n*.lock\n*.log\n",
    )
    .unwrap();
    fs::write(root.join("README.md"), "# test\n").unwrap();
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-m", "initial"]);
    tmp
}

fn toml_string_array(items: &[String]) -> String {
    let quoted: Vec<String> = items
        .iter()
        .map(|s| serde_json::to_string(s).unwrap())
        .collect();
    format!("[{}]", quoted.join(", "))
}

fn adapter_cmd(state_file: &Path, extra: &[&str]) -> Vec<String> {
    let mut cmd = vec![
        "python3".to_string(),
        fake_adapter_script().display().to_string(),
        "--state-file".to_string(),
        state_file.display().to_string(),
    ];
    cmd.extend(extra.iter().map(|a| a.to_string()));
    cmd
}

fn write_local_config(root: &Path) {
    fs::write(
        root.join("autobuild.toml"),
        "base_branch = \"main\"\n\n[tickets]\nsource = \"local\"\n",
    )
    .unwrap();
}

fn write_command_config(root: &Path, cmd: &[String]) {
    fs::write(
        root.join("autobuild.toml"),
        format!(
            "base_branch = \"main\"\n\n[tickets]\nsource = \"command\"\ncommand = {}\n",
            toml_string_array(cmd)
        ),
    )
    .unwrap();
}

fn local_repo() -> (TempDir, Service) {
    let tmp = init_temp_repo();
    write_local_config(tmp.path());
    let svc = Service::for_repo(tmp.path().to_path_buf(), "director".into(), None).unwrap();
    svc.init(false).unwrap();
    (tmp, svc)
}

fn command_repo(cmd: &[String]) -> TempDir {
    let tmp = init_temp_repo();
    write_command_config(tmp.path(), cmd);
    let svc = Service::for_repo(tmp.path().to_path_buf(), "director".into(), None).unwrap();
    svc.init(false).unwrap();
    tmp
}

fn ab(root: &Path, args: &[&str]) -> Output {
    support::ab_command(&ab_bin(), root)
        .args(args)
        .output()
        .expect("spawn ab")
}

fn ab_ok(root: &Path, args: &[&str]) -> Output {
    let out = ab(root, args);
    assert!(
        out.status.success(),
        "ab {args:?} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn stdout_json(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout is not JSON ({e}): {}",
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

fn id_map(path: &Path) -> BTreeMap<String, String> {
    serde_json::from_value(read_json(path)["entries"].clone()).unwrap()
}

fn trace_count(trace: &Path, method: &str) -> usize {
    fs::read_to_string(trace)
        .unwrap_or_default()
        .lines()
        .filter(|l| *l == method)
        .count()
}

/// Local tickets by id, via `ab --json ticket list --all`.
fn list_all(root: &Path) -> BTreeMap<String, Value> {
    let out = ab_ok(root, &["--json", "ticket", "list", "--all"]);
    stdout_json(&out)["tickets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| (t["id"].as_str().unwrap().to_string(), t.clone()))
        .collect()
}

fn create(
    svc: &Service,
    title: &str,
    status: &str,
    target: Option<&str>,
    opts: CreateTicketOptions,
) -> String {
    svc.ticket_create_with_options(title, &format!("Body of {title}\n"), status, target, opts)
        .unwrap()
        .id
}

fn strs(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap().to_string())
        .collect()
}

#[test]
fn round_trip_local_to_fake_adapter_preserves_fields() {
    let (src, svc) = local_repo();
    let parent = create(
        &svc,
        "Parent",
        "ready",
        None,
        CreateTicketOptions {
            kind: Some("node".into()),
            priority: Some("urgent".into()),
            labels: vec!["epic".into()],
            ..Default::default()
        },
    );
    let child1 = create(
        &svc,
        "Child one",
        "ready",
        None,
        CreateTicketOptions {
            parent_id: Some(parent.clone()),
            priority: Some("high".into()),
            assignees: vec!["alice".into()],
            ..Default::default()
        },
    );
    let child2 = create(
        &svc,
        "Child two",
        "triage",
        Some("release"),
        CreateTicketOptions {
            parent_id: Some(parent.clone()),
            blocked_by: vec![child1.clone()],
            priority: Some("low".into()),
            ..Default::default()
        },
    );
    let done = create(&svc, "Done", "done", None, Default::default());
    let gated = create(
        &svc,
        "Gated",
        "ready",
        None,
        CreateTicketOptions {
            blocked_by: vec![done.clone()],
            ..Default::default()
        },
    );
    let iced = create(&svc, "Iced", "icebox", None, Default::default());
    let doing = create(&svc, "Doing", "in_progress", None, Default::default());
    let closed = create(&svc, "Closed", "closed", None, Default::default());
    let source_ids = [
        &parent, &child1, &child2, &done, &gated, &iced, &doing, &closed,
    ];

    let work = TempDir::new().unwrap();
    let bundle = work.path().join("bundle");
    let out = ab_ok(
        src.path(),
        &["ticket", "export", bundle.to_str().unwrap(), "--all"],
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("Exported 8 tickets"),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let manifest = read_json(&bundle.join("manifest.json"));
    assert_eq!(manifest["format"], "autobuild-tickets");
    assert_eq!(manifest["source"], "local");
    assert_eq!(manifest["ticket_count"], 8);

    // Import into a command-adapter repo.
    let state = work.path().join("adapter-state.json");
    let dst = command_repo(&adapter_cmd(&state, &[]));
    let out = ab_ok(
        dst.path(),
        &["--json", "ticket", "import", bundle.to_str().unwrap()],
    );
    let report = stdout_json(&out);
    assert_eq!(report["created"], 8, "{report}");
    assert_eq!(report["layout"], "bundle");
    assert_eq!(report["origin"], "local");
    assert!(report["errors"].as_array().unwrap().is_empty());

    let map = id_map(&bundle.join("id-map.json"));
    assert_eq!(map.len(), 8);
    let adapter = read_json(&state);
    let get = |old: &str| adapter["tickets"][&map[old]].clone();
    for old in source_ids {
        let t = get(old);
        let src_t = svc.ticket_show(old).unwrap();
        assert_eq!(t["title"], src_t.title.as_str());
        assert_eq!(
            t["body"].as_str().unwrap(),
            format!("{}\n---\nImported from local:{old}\n", src_t.body),
            "{old}"
        );
        assert_eq!(t["status"], src_t.status.as_str(), "{old}");
        assert_eq!(t["priority"], src_t.priority.as_str(), "{old}");
        assert_eq!(strs(&t["labels"]), src_t.labels, "{old}");
        assert_eq!(strs(&t["assignees"]), src_t.assignees, "{old}");
        assert_eq!(t["kind"], src_t.kind.as_str(), "{old}");
        assert_eq!(t["target_branch"], src_t.target_branch.as_str(), "{old}");
        let want_parent = src_t.parent_id.as_ref().map(|p| map[p].clone());
        assert_eq!(
            t["parent_id"].as_str().map(String::from),
            want_parent,
            "{old}"
        );
        let want_blockers: Vec<String> = src_t.blocked_by.iter().map(|b| map[b].clone()).collect();
        assert_eq!(strs(&t["blocked_by"]), want_blockers, "{old}");
    }
    assert_eq!(get(&child2)["target_branch"], "release");
    assert_eq!(strs(&get(&child1)["assignees"]), vec!["alice".to_string()]);

    // A status filter selects exactly those statuses.
    let filtered = work.path().join("filtered");
    ab_ok(
        src.path(),
        &[
            "ticket",
            "export",
            filtered.to_str().unwrap(),
            "--status",
            "ready,icebox",
        ],
    );
    let manifest = read_json(&filtered.join("manifest.json"));
    assert_eq!(manifest["ticket_count"], 4);
    assert_eq!(strs(&manifest["statuses"]), vec!["ready", "icebox"]);

    // Reverse direction: export from the command repo carries external URLs and surfaces the
    // adapter's list diagnostics on stderr.
    write_command_config(
        dst.path(),
        &adapter_cmd(&state, &["--list-diagnostic", "fake list note"]),
    );
    let back = work.path().join("back");
    let out = ab_ok(dst.path(), &["ticket", "export", back.to_str().unwrap()]);
    assert!(
        stderr(&out).contains("warning: ticket adapter: fake list note"),
        "{}",
        stderr(&out)
    );
    let manifest = read_json(&back.join("manifest.json"));
    assert_eq!(manifest["source"], "command");
    // Default selection: triage, icebox, ready, in_progress.
    assert_eq!(manifest["ticket_count"], 6);
    let new_parent = &map[&parent];
    let file = back
        .join("tickets")
        .join(format!("{}.md", new_parent.trim_start_matches('#')));
    let text = fs::read_to_string(&file).unwrap();
    assert!(
        text.contains(&format!(
            "external_url = \"https://example.test/issues/{}\"",
            new_parent.trim_start_matches('#')
        )),
        "{text}"
    );
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let dest = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &dest);
        } else {
            fs::copy(entry.path(), dest).unwrap();
        }
    }
}

#[test]
fn import_1x_file_directory_fixture() {
    let work = TempDir::new().unwrap();
    let input = work.path().join("tickets");
    copy_dir(&fixture_dir("tickets_1x_file"), &input);
    // A CRLF ticket, written here so no Git EOL setting can normalize it.
    fs::write(
        input.join("ready").join("file-10.md"),
        "+++\r\nid = \"file-10\"\r\ntitle = \"Windows ticket\"\r\n+++\r\nCRLF body\r\n",
    )
    .unwrap();

    let (dst, _svc) = local_repo();
    let out = ab_ok(dst.path(), &["ticket", "import", input.to_str().unwrap()]);
    let err = stderr(&out);
    assert!(
        err.contains("warning: file-6: skipped 1 attachments (not migrated)"),
        "{err}"
    );
    assert_eq!(
        err.matches("attachments (not migrated)").count(),
        1,
        "{err}"
    );
    assert!(err.contains("1 tickets imported as in_progress"), "{err}");

    let map = id_map(&input.join("id-map.json"));
    assert_eq!(map.len(), 9);
    let tickets = list_all(dst.path());
    let get = |old: &str| tickets[&map[old]].clone();
    for (old, status) in [
        ("file-1", "ready"),
        ("file-2", "ready"),
        ("file-3", "done"),
        ("file-4", "closed"),
        ("file-5", "triage"),
        ("file-6", "icebox"),
        ("file-7", "in_progress"),
        ("file-8", "closed"),
        ("file-10", "ready"),
    ] {
        assert_eq!(get(old)["status"], status, "{old}");
    }
    assert_eq!(strs(&get("file-4")["labels"]), vec!["rejected".to_string()]);
    let node = get("file-1");
    assert_eq!(node["kind"], "node");
    assert_eq!(node["priority"], "urgent");
    let child = get("file-2");
    assert_eq!(child["parent_id"].as_str(), Some(map["file-1"].as_str()));
    assert_eq!(strs(&child["blocked_by"]), vec![map["file-3"].clone()]);
    assert_eq!(get("file-6")["priority"], "low");

    assert_eq!(
        node["body"].as_str().unwrap(),
        "The node spec.\n\n## Imported comments\n\n**ann** (2026-01-02T03:04:05.000Z):\nLooks good.\n\n**unknown** (2026-01-03T00:00:00.000Z):\nAnonymous note.\n\n---\nImported from 1.x-file:file-1\n1.x issue links: closes #824, refs #820\n"
    );
    assert_eq!(
        child["body"].as_str().unwrap(),
        "Child body.\n\n---\nImported from 1.x-file:file-2\n"
    );
    assert_eq!(
        get("file-10")["body"].as_str().unwrap(),
        "CRLF body\r\n\n---\nImported from 1.x-file:file-10\n"
    );
    for old in ["file-2", "file-3", "file-5", "file-6", "file-7", "file-8"] {
        let body = get(old)["body"].as_str().unwrap().to_string();
        assert!(!body.contains("Imported comments"), "{old}: {body}");
        assert!(!body.contains("issue links"), "{old}: {body}");
    }
}

#[test]
fn import_1x_export_bundle_fixture() {
    let work = TempDir::new().unwrap();
    let input = work.path().join("export");
    copy_dir(&fixture_dir("tickets_1x_export"), &input);
    let (dst, _svc) = local_repo();
    let out = ab_ok(
        dst.path(),
        &["--json", "ticket", "import", input.to_str().unwrap()],
    );
    let report = stdout_json(&out);
    assert_eq!(report["layout"], "1.x-export");
    assert_eq!(report["origin"], "1.x-github");
    assert_eq!(report["created"], 5);

    let map = id_map(&input.join("id-map.json"));
    let tickets = list_all(dst.path());
    let get = |old: &str| tickets[&map[old]].clone();
    for (old, status) in [
        ("#1", "ready"),
        ("#2", "ready"),
        ("#3", "done"),
        ("#4", "closed"),
        ("#5", "icebox"),
    ] {
        assert_eq!(get(old)["status"], status, "{old}");
    }
    assert_eq!(get("#1")["kind"], "node");
    assert_eq!(get("#2")["parent_id"].as_str(), Some(map["#1"].as_str()));
    assert_eq!(strs(&get("#2")["blocked_by"]), vec![map["#3"].clone()]);
    assert!(
        get("#2")["body"]
            .as_str()
            .unwrap()
            .ends_with("---\nImported from 1.x-github:#2\n")
    );
}

/// A local repo holding node T-1 blocked by its own child T-2, plus a plain T-3, exported to a
/// bundle. Import order is T-3, T-1, T-2 with the (T-1, T-2) blocker deferred.
fn mixed_cycle_bundle(work: &Path) -> PathBuf {
    let (_src, svc) = local_repo();
    let node = create(
        &svc,
        "Node",
        "ready",
        None,
        CreateTicketOptions {
            kind: Some("node".into()),
            ..Default::default()
        },
    );
    let child = create(
        &svc,
        "Child",
        "ready",
        None,
        CreateTicketOptions {
            parent_id: Some(node.clone()),
            ..Default::default()
        },
    );
    create(&svc, "Plain", "ready", None, Default::default());
    svc.ticket_block(&node, &child).unwrap();
    let bundle = work.join("bundle");
    ab_ok(
        &svc.repo_root,
        &["ticket", "export", bundle.to_str().unwrap()],
    );
    bundle
}

#[test]
fn import_resume_skips_already_imported() {
    let work = TempDir::new().unwrap();
    let bundle = mixed_cycle_bundle(work.path());
    let state = work.path().join("adapter-state.json");
    let trace = work.path().join("trace.log");
    let trace_arg = trace.to_str().unwrap();
    let dst = command_repo(&adapter_cmd(
        &state,
        &["--trace-file", trace_arg, "--fail-create-after", "2"],
    ));

    // Run 1: T-3 and the node are created, the child fails.
    let out = ab(dst.path(), &["ticket", "import", bundle.to_str().unwrap()]);
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("importing T-2 \"Child\""), "{err}");
    assert!(err.contains("imported 2 of 3"), "{err}");
    assert!(err.contains("re-run the same command to resume"), "{err}");
    let map = id_map(&bundle.join("id-map.json"));
    assert_eq!(
        map.keys().cloned().collect::<Vec<_>>(),
        vec!["T-1".to_string(), "T-3".to_string()]
    );
    assert_eq!(trace_count(&trace, "ticket.add_blocker"), 0);

    // Run 2: only the child is created, then the deferred edge is attached.
    write_command_config(
        dst.path(),
        &adapter_cmd(&state, &["--trace-file", trace_arg]),
    );
    let creates_before = trace_count(&trace, "ticket.create");
    let out = ab_ok(dst.path(), &["ticket", "import", bundle.to_str().unwrap()]);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(stdout.contains("skip T-1 → "), "{stdout}");
    assert!(stdout.contains("skip T-3 → "), "{stdout}");
    assert_eq!(trace_count(&trace, "ticket.create") - creates_before, 1);
    assert_eq!(trace_count(&trace, "ticket.add_blocker"), 1);
    let map = id_map(&bundle.join("id-map.json"));
    assert_eq!(map.len(), 3);
    let applied = read_json(&bundle.join("id-map.json"))["applied_blocks"].clone();
    assert_eq!(applied, serde_json::json!([["T-1", "T-2"]]));
    let adapter = read_json(&state);
    assert_eq!(
        strs(&adapter["tickets"][&map["T-1"]]["blocked_by"]),
        vec![map["T-2"].clone()]
    );
    assert_eq!(
        adapter["tickets"][&map["T-2"]]["parent_id"].as_str(),
        Some(map["T-1"].as_str())
    );

    // Run 3: nothing is created and no blocker is re-sent.
    let creates_before = trace_count(&trace, "ticket.create");
    ab_ok(dst.path(), &["ticket", "import", bundle.to_str().unwrap()]);
    assert_eq!(trace_count(&trace, "ticket.create"), creates_before);
    assert_eq!(trace_count(&trace, "ticket.add_blocker"), 1);
}

/// Writes a hand-made 2.0 bundle; each ticket is `(id, extra frontmatter lines)`.
fn hand_bundle(dir: &Path, tickets: &[(&str, &str)]) {
    fs::create_dir_all(dir.join("tickets")).unwrap();
    for (id, extra) in tickets {
        fs::write(
            dir.join("tickets").join(format!("{id}.md")),
            format!("+++\nid = \"{id}\"\ntitle = \"Ticket {id}\"\nstatus = \"ready\"\n{extra}+++\nbody\n"),
        )
        .unwrap();
    }
    let manifest = serde_json::json!({
        "format": "autobuild-tickets",
        "version": 1,
        "source": "local",
        "base_branch": "main",
        "exported_at": "2026-12-10T00:00:00Z",
        "autobuild_version": "0.0.0",
        "statuses": ["ready"],
        "ticket_count": tickets.len(),
    });
    fs::write(dir.join("manifest.json"), manifest.to_string()).unwrap();
}

#[test]
fn import_dry_run_writes_nothing() {
    let work = TempDir::new().unwrap();
    // Export only ready tickets so the done blocker is outside the bundle (unmapped).
    let (src, svc) = local_repo();
    let done = create(&svc, "Done", "done", None, Default::default());
    create(
        &svc,
        "Gated",
        "ready",
        None,
        CreateTicketOptions {
            blocked_by: vec![done.clone()],
            ..Default::default()
        },
    );
    create(&svc, "Other", "ready", None, Default::default());
    let bundle = work.path().join("bundle");
    ab_ok(
        src.path(),
        &[
            "ticket",
            "export",
            bundle.to_str().unwrap(),
            "--status",
            "ready",
        ],
    );

    let state = work.path().join("adapter-state.json");
    let trace = work.path().join("trace.log");
    let dst = command_repo(&adapter_cmd(
        &state,
        &["--trace-file", trace.to_str().unwrap()],
    ));
    let _ = fs::remove_file(&trace);
    let repo_before = support::snapshot_tree(dst.path());
    let bundle_before = support::snapshot_tree(&bundle);

    let out = ab_ok(
        dst.path(),
        &[
            "--json",
            "ticket",
            "import",
            bundle.to_str().unwrap(),
            "--dry-run",
        ],
    );
    let report = stdout_json(&out);
    assert_eq!(report["dry_run"], true);
    assert_eq!(report["created"], 0);
    assert_eq!(report["would_create"], 2);
    assert!(
        report["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap().contains(&format!(
                "blocker {done} is not in this import; recorded in the body"
            ))),
        "{report}"
    );
    support::assert_tree_unchanged(dst.path(), &repo_before, "dry-run repo");
    support::assert_tree_unchanged(&bundle, &bundle_before, "dry-run bundle");
    assert_eq!(fs::read_to_string(&trace).unwrap_or_default().trim(), "");

    // With a pre-existing map, the skip shows in the counts and still nothing is written.
    let gated_old = report["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["title"] == "Gated")
        .unwrap()["old_id"]
        .as_str()
        .unwrap()
        .to_string();
    fs::write(
        bundle.join("id-map.json"),
        serde_json::json!({
            "version": 1,
            "origin": "local",
            "target_source": "command",
            "entries": { gated_old.clone(): "#77" },
        })
        .to_string(),
    )
    .unwrap();
    let bundle_before = support::snapshot_tree(&bundle);
    let out = ab_ok(
        dst.path(),
        &[
            "--json",
            "ticket",
            "import",
            bundle.to_str().unwrap(),
            "--dry-run",
        ],
    );
    let report = stdout_json(&out);
    assert_eq!(report["would_create"], 1);
    assert_eq!(report["skipped"], 1);
    support::assert_tree_unchanged(dst.path(), &repo_before, "dry-run repo (map)");
    support::assert_tree_unchanged(&bundle, &bundle_before, "dry-run bundle (map)");
    assert_eq!(fs::read_to_string(&trace).unwrap_or_default().trim(), "");

    // Plan errors: a blocker cycle exits 1 with the cycle in the JSON `errors`.
    let cyclic = work.path().join("cyclic");
    hand_bundle(
        &cyclic,
        &[
            ("A-1", "blocked_by = [\"A-2\"]\n"),
            ("A-2", "blocked_by = [\"A-1\"]\n"),
        ],
    );
    let out = ab(
        dst.path(),
        &[
            "--json",
            "ticket",
            "import",
            cyclic.to_str().unwrap(),
            "--dry-run",
        ],
    );
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let report = stdout_json(&out);
    assert_eq!(
        report["errors"],
        serde_json::json!(["blocker cycle: A-1 → A-2 → A-1"])
    );
    assert!(!cyclic.join("id-map.json").exists());
}

#[test]
fn export_refuses_non_empty_dir_without_force() {
    let work = TempDir::new().unwrap();
    let state = work.path().join("adapter-state.json");
    let trace = work.path().join("trace.log");
    let dst = command_repo(&adapter_cmd(
        &state,
        &["--trace-file", trace.to_str().unwrap()],
    ));
    let _ = fs::remove_file(&trace);
    let dir = work.path().join("out");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("id-map.json"), "{\"keep\":true}").unwrap();

    let out = ab(dst.path(), &["ticket", "export", dir.to_str().unwrap()]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("export destination is not empty"),
        "{}",
        stderr(&out)
    );
    assert!(stderr(&out).contains("--force"), "{}", stderr(&out));
    assert_eq!(
        trace_count(&trace, "ticket.list"),
        0,
        "pre-flight runs first"
    );

    ab_ok(
        dst.path(),
        &["ticket", "export", dir.to_str().unwrap(), "--force"],
    );
    assert!(dir.join("manifest.json").is_file());
    assert_eq!(
        fs::read_to_string(dir.join("id-map.json")).unwrap(),
        "{\"keep\":true}"
    );

    for args in [
        &["ticket", "export", "elsewhere", "--status", ""][..],
        &["ticket", "import", "elsewhere", "--status", ""][..],
    ] {
        let out = ab(dst.path(), args);
        assert!(!out.status.success(), "{args:?}");
        assert!(
            stderr(&out).contains("--status must name at least one status"),
            "{args:?}: {}",
            stderr(&out)
        );
    }
    let out = ab(
        dst.path(),
        &["ticket", "export", "elsewhere", "--status", "ready,bogus"],
    );
    assert!(
        stderr(&out).contains("invalid ticket status `bogus`"),
        "{}",
        stderr(&out)
    );
}
