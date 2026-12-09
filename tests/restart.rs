//! #1608 (ADR 021 §4): `ab restart` authority and output, the Director's `## Restart Ready`
//! section, and (Linux) the real `ab up` on-disk probe and in-place re-exec.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use autobuild::board::Board;
use autobuild::board::lifecycle::SUPERVISOR_LEASE;
use autobuild::board::restart::{RESTART_REQUEST_KEY, SUPERVISOR_RUNTIME_KEY};
use autobuild::config::{Config, board_db_path};
use autobuild::service::Service;
use autobuild::supervisor::Supervisor;
use serde_json::Value;
use tempfile::TempDir;

mod support;

const CONFIG: &str = r#"base_branch = "main-v2"

[director]
runner = "sh:cat >/dev/null"
health_check_interval_seconds = 0

[runtime]
poll_interval_ms = 50

[roles.default]
runner = "sh:cat >/dev/null"
"#;

fn ab_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ab"))
}

fn git(root: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?} failed");
}

/// A committed temp repo initialized by `ab init`.
fn init_repo(config: &str) -> (TempDir, PathBuf) {
    let dir = TempDir::new().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap().join("repo");
    fs::create_dir(&root).unwrap();
    git(&root, &["init", "-b", "main-v2"]);
    git(&root, &["config", "user.name", "Autobuild Test"]);
    git(&root, &["config", "user.email", "test@example.com"]);
    fs::write(root.join("README.md"), "# test\n").unwrap();
    fs::write(root.join(".gitignore"), ".autobuild/\n").unwrap();
    fs::write(root.join("autobuild.toml"), config).unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-m", "initial"]);
    ab_ok(&root, &[], &["init"]);
    (dir, root)
}

fn ab(root: &Path, env: &[(&str, &str)], args: &[&str]) -> Output {
    let mut cmd = support::ab_command(&ab_bin(), root);
    cmd.args(args).stdin(Stdio::null());
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().unwrap()
}

fn ab_ok(root: &Path, env: &[(&str, &str)], args: &[&str]) -> String {
    let out = ab(root, env, args);
    assert!(
        out.status.success(),
        "ab {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn ab_json(root: &Path, env: &[(&str, &str)], args: &[&str]) -> Value {
    let mut full = vec!["--json"];
    full.extend_from_slice(args);
    serde_json::from_str(&ab_ok(root, env, &full)).unwrap()
}

fn board(root: &Path) -> Board {
    Board::open_and_init(&board_db_path(root)).unwrap()
}

/// Installs a live-looking supervisor lease row (no process behind it).
fn fake_lease(root: &Path, holder: &str) {
    board(root)
        .conn()
        .execute(
            "INSERT INTO leases (resource, holder, expires_at, acquired_at)
             VALUES (?1, ?2, '9999-01-01T00:00:00Z', '2026-01-01T00:00:00Z')
             ON CONFLICT(resource) DO UPDATE SET holder = excluded.holder",
            rusqlite::params![SUPERVISOR_LEASE, holder],
        )
        .unwrap();
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn restart_authority_and_no_supervisor_refusal() {
    let (_dir, root) = init_repo(CONFIG);
    for env in [
        &[("AB_ACTOR", "lead:x")][..],
        &[("AB_ACTOR", "coder:x")][..],
        &[("AB_ACTOR", "external:claude")][..],
    ] {
        let out = ab(&root, env, &["restart"]);
        assert!(!out.status.success(), "{env:?} must be refused");
        assert!(
            stderr(&out).contains("not authorized to restart the supervisor"),
            "{env:?}: {}",
            stderr(&out)
        );
        let out = ab(&root, env, &["restart", "--cancel"]);
        assert!(!out.status.success(), "{env:?} --cancel must be refused");
    }

    // No supervisor: refused, nothing written.
    for actor in ["user", "director"] {
        let out = ab(&root, &[("AB_ACTOR", actor)], &["restart"]);
        assert!(!out.status.success());
        assert!(
            stderr(&out).contains("no `ab up` supervisor is running (nothing to restart)"),
            "{}",
            stderr(&out)
        );
    }
    assert!(board(&root).restart_request().unwrap().is_none());

    // `--cancel` works without a supervisor.
    assert_eq!(
        ab_ok(&root, &[], &["restart", "--cancel"]),
        "No restart request pending\n"
    );
    let v = ab_json(&root, &[], &["restart", "--cancel"]);
    assert_eq!(v["action"], "none_pending");
    assert!(v["request"].is_null());

    // Flag conflicts.
    assert!(
        !ab(&root, &[], &["restart", "--now", "--cancel"])
            .status
            .success()
    );
    assert!(
        !ab(&root, &[], &["restart", "--cancel", "--reason", "x"])
            .status
            .success()
    );
}

#[test]
fn restart_requests_supersede_and_report_json() {
    let (_dir, root) = init_repo(CONFIG);
    let holder = autobuild::supervisor::lifecycle::SupervisorHolder::current().encode();
    fake_lease(&root, &holder);

    let v = ab_json(
        &root,
        &[("AB_ACTOR", "director")],
        &["restart", "--reason", "upgraded to 9.9.9"],
    );
    assert_eq!(v["action"], "requested");
    assert_eq!(v["request"]["mode"], "when_idle");
    assert_eq!(v["request"]["incarnation"], holder.as_str());
    assert_eq!(v["request"]["requested_by"], "director");
    assert_eq!(v["request"]["reason"], "upgraded to 9.9.9");
    assert_eq!(v["request"]["v"], 1);
    assert!(v["previous"].is_null());
    assert!(v.get("supervisor_runtime").is_some());

    let text = ab_ok(&root, &[], &["restart", "--now"]);
    assert_eq!(
        text,
        format!(
            "Restart requested (now) for supervisor pid {}: manual restart; superseded pending when_idle request\n",
            std::process::id()
        )
    );
    let req = board(&root).restart_request().unwrap().unwrap();
    assert_eq!(req.mode.as_str(), "now");
    assert_eq!(req.requested_by, "user");

    let status = ab_json(&root, &[], &["status"]);
    assert_eq!(status["restart_request"]["mode"], "now");
    assert!(status["supervisor_runtime"].is_null());
    let text = ab_ok(&root, &[], &["status"]);
    assert!(text.contains("Restart pending (now) by user at "), "{text}");

    let v = ab_json(&root, &[], &["restart", "--cancel"]);
    assert_eq!(v["action"], "cancelled");
    assert_eq!(v["request"]["mode"], "now");
    assert!(board(&root).restart_request().unwrap().is_none());
    assert_eq!(
        ab_ok(&root, &[], &["restart", "--cancel"]),
        "No restart request pending\n"
    );
}

/// The reactive Director's fresh prompt carries `## Restart Ready` while a newer `ab` is on disk
/// (the continuation variant pushes the same snapshot; see `dispatch_reactive_director`).
#[test]
fn fresh_director_prompt_carries_restart_ready() {
    let side = TempDir::new().unwrap();
    let (_dir, root) = init_repo(&CONFIG.replace(
        "runner = \"sh:cat >/dev/null\"\nhealth",
        &format!(
            "runner = \"sh:cat > {}/director-$AB_TURN_ID.prompt.txt\"\nhealth",
            side.path().display()
        ),
    ));
    let mut b = board(&root);
    b.set_setting(
        SUPERVISOR_RUNTIME_KEY,
        r#"{"v":1,"holder":"h","running_version":"1.0.0","on_disk_version":"1.1.0","checked_at":"2026-12-09T00:00:00Z"}"#,
        "user",
    )
    .unwrap();
    b.set_setting(
        RESTART_REQUEST_KEY,
        r#"{"v":1,"incarnation":"h","mode":"when_idle","requested_by":"director","reason":"upgraded to 1.1.0","requested_at":"2026-12-09T00:00:00Z"}"#,
        "director",
    )
    .unwrap();
    drop(b);
    let user = Service::for_repo(root.clone(), "user".into(), None).unwrap();
    user.msg_post("general", "status?", None, &[]).unwrap();
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    let deadline = Instant::now() + Duration::from_secs(20);
    let prompt = loop {
        sup.tick_once().unwrap();
        let found = fs::read_dir(side.path())
            .unwrap()
            .filter_map(Result::ok)
            .find(|e| e.file_name().to_string_lossy().starts_with("director-"));
        if let Some(entry) = found
            && sup.active_count() == 0
        {
            break fs::read_to_string(entry.path()).unwrap();
        }
        assert!(Instant::now() < deadline, "no Director turn ran");
        thread::sleep(Duration::from_millis(50));
    };
    assert!(
        prompt.contains(
            "## Restart Ready\n`ab up` is running 1.0.0, and 1.1.0 is installed on disk."
        ),
        "{prompt}"
    );
    assert!(
        prompt.contains("A when_idle restart is already pending"),
        "{prompt}"
    );
}
