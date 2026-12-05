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

#[allow(dead_code)]
fn append_jsonl(path: &Path, value: &Value) {
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    writeln!(f, "{}", serde_json::to_string(value).unwrap()).unwrap();
    f.flush().unwrap();
}

#[allow(dead_code)]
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
