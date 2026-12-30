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

fn dead_holder() -> String {
    use autobuild::supervisor::lifecycle::SupervisorHolder;

    let mut child = Command::new("sleep").arg("30").spawn().unwrap();
    let dead = SupervisorHolder {
        pid: child.id(),
        starttime: None,
        ..SupervisorHolder::current()
    }
    .encode();
    child.kill().unwrap();
    child.wait().unwrap();
    dead
}

fn assert_restart_refused(root: &Path, args: &[&str]) {
    let out = ab(root, &[], args);
    assert!(
        !out.status.success(),
        "ab {args:?} unexpectedly succeeded: {out:?}"
    );
    assert_eq!(
        stderr(&out).trim(),
        "Error: no `ab up` supervisor is running (nothing to restart)"
    );
}

#[test]
fn restart_refuses_unexpired_lease_with_dead_holder() {
    let (_dir, root) = init_repo(CONFIG);
    fake_lease(&root, &dead_holder());
    for args in [&["restart"][..], &["restart", "--now"]] {
        assert_restart_refused(&root, args);
        assert!(
            board(&root)
                .get_setting(RESTART_REQUEST_KEY)
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(
        ab_json(&root, &[], &["restart", "--cancel"])["action"],
        "none_pending"
    );
}

/// #1613: `ab status` and the `ab restart` echo show the rows only while the `supervisor` lease
/// names their holder and that holder is live; the raw rows stay untouched.
#[test]
fn status_hides_restart_rows_without_a_live_supervisor() {
    use autobuild::supervisor::lifecycle::SupervisorHolder;

    let (_dir, root) = init_repo(CONFIG);
    let plant = |holder: &str| {
        let mut b = board(&root);
        let rt = format!(
            r#"{{"v":1,"holder":"{holder}","running_version":"1.0.0","on_disk_version":"9.9.9","checked_at":"2026-12-09T00:00:00Z"}}"#
        );
        let req = format!(
            r#"{{"v":1,"incarnation":"{holder}","mode":"now","requested_by":"user","reason":"manual restart","requested_at":"2026-12-09T00:00:00Z"}}"#
        );
        b.set_setting(SUPERVISOR_RUNTIME_KEY, &rt, "detected")
            .unwrap();
        b.set_setting(RESTART_REQUEST_KEY, &req, "set").unwrap();
    };
    let hidden = |what: &str| {
        let status = ab_json(&root, &[], &["status"]);
        assert!(status["supervisor_runtime"].is_null(), "{what}: {status}");
        assert!(status["restart_request"].is_null(), "{what}: {status}");
        let text = ab_ok(&root, &[], &["status"]);
        assert!(!text.contains("Restart "), "{what}: {text}");
        let echo = ab_json(&root, &[], &["restart", "--cancel"]);
        assert_eq!(echo["action"], "cancelled", "{what}: {echo}");
        assert!(
            board(&root)
                .get_setting(RESTART_REQUEST_KEY)
                .unwrap()
                .is_none()
        );
        assert!(echo["supervisor_runtime"].is_null(), "{what}: {echo}");
        // `--cancel` deleted the request (the next case plants it again); the raw runtime row
        // is still there, only hidden.
        assert!(
            board(&root).supervisor_runtime().unwrap().is_some(),
            "{what}: raw row kept"
        );
    };

    // Rows with no supervisor lease at all (e.g. left by an older `ab up`).
    let me = SupervisorHolder::current().encode();
    plant(&me);
    hidden("no lease");

    // The lease names a holder whose process is gone (SIGKILL, crash).
    let dead = dead_holder();
    fake_lease(&root, &dead);
    plant(&dead);
    let pending = board(&root)
        .get_setting(RESTART_REQUEST_KEY)
        .unwrap()
        .unwrap();
    assert_restart_refused(&root, &["restart"]);
    assert_eq!(
        board(&root).get_setting(RESTART_REQUEST_KEY).unwrap(),
        Some(pending)
    );
    hidden("dead holder");

    // A live holder that is not the one the rows name (a successor took over).
    fake_lease(&root, &me);
    plant(&dead);
    hidden("replaced holder");

    // Control: the live holder's own rows are shown.
    plant(&me);
    let status = ab_json(&root, &[], &["status"]);
    assert_eq!(status["supervisor_runtime"]["holder"], me.as_str());
    assert_eq!(status["restart_request"]["incarnation"], me.as_str());
    let text = ab_ok(&root, &[], &["status"]);
    assert!(
        text.contains("Restart ready: running 1.0.0 → 9.9.9 on disk"),
        "{text}"
    );
    assert!(text.contains("Restart pending (now) by user at "), "{text}");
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
    for state in ["opening", "open", "merged", "escalated", "closed"] {
        b.conn().execute("INSERT INTO mechanical_upgrade_prs(binding,branch,target_branch,base_sha,head_sha,kind,version,fingerprint,auto_merged_skills_json,status,pr_number,pr_url,created_at,updated_at)
        VALUES('forge',?1,'main','base','head','skills_only','1.1.0','fp','[]',?2,1,'https://forge/@director','now','now')",
        [&format!("ab/upgrade-{state}"),state]).unwrap();
    }
    let check = |text: &str| {
        assert!(
            text.contains("1.1.0 ab/upgrade-open https://forge/＠director"),
            "{text}"
        );
        assert!(!text.contains("https://forge/@director"));
        assert_eq!(text.matches("ab/upgrade-").count(), 1);
    };
    use autobuild::supervisor::health_check::{
        build_health_check_snapshot, format_health_check_section,
    };
    let snap = build_health_check_snapshot(&b, &Config::load(&root).unwrap(), &[]).unwrap();
    check(&format_health_check_section(&snap, chrono::Utc::now()));
    drop(b);
    let status = ab_json(&root, &[], &["status"]);
    let rows = status["mechanical_upgrade_prs"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["branch"], "ab/upgrade-open");
    check(&ab_ok(&root, &[], &["status"]));
    let user = support::service_for_repo(root.clone(), "user".into(), None).unwrap();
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
    check(&prompt);
    assert!(
        prompt.contains("A when_idle restart is already pending"),
        "{prompt}"
    );
}

#[cfg(target_os = "linux")]
mod live {
    use std::os::unix::process::CommandExt;
    use std::process::Child;

    use autobuild::supervisor::lifecycle::SupervisorHolder;

    use super::*;

    /// A running `ab up --no-ui` launched as bare `ab` from a private copy of the binary on PATH.
    /// Drop kills its process group (the exec'd successor keeps the pid and group).
    struct Up {
        child: Option<Child>,
        bin: PathBuf,
        log: PathBuf,
    }

    impl Drop for Up {
        fn drop(&mut self) {
            if let Some(mut child) = self.child.take() {
                let _ = Command::new("kill")
                    .args(["-KILL", &format!("-{}", child.id())])
                    .status();
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    impl Up {
        fn start(root: &Path, tmp: &Path, env: &[(&str, &str)]) -> Self {
            let bin_dir = tmp.join("bin");
            fs::create_dir_all(&bin_dir).unwrap();
            let bin = bin_dir.join("ab");
            support::copy_exec(&ab_bin(), &bin);
            let log = tmp.join("up.log");
            let path = format!(
                "{}:{}",
                bin_dir.display(),
                std::env::var("PATH").unwrap_or_default()
            );
            let mut cmd = support::sanitized_command(&bin);
            cmd.arg0("ab")
                .args(["up", "--no-ui"])
                .current_dir(root)
                .env("AB_REPO_ROOT", root)
                .env("PATH", path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(fs::File::create(&log).unwrap())
                .process_group(0);
            for (k, v) in env {
                cmd.env(k, v);
            }
            Self {
                child: Some(cmd.spawn().unwrap()),
                bin,
                log,
            }
        }

        fn pid(&self) -> u32 {
            self.child.as_ref().unwrap().id()
        }

        fn log(&self) -> String {
            fs::read_to_string(&self.log).unwrap_or_default()
        }

        /// Atomically replaces the launched binary (the running image becomes `(deleted)`).
        fn replace_bin(&self, from: &Path) {
            let tmp = self.bin.with_extension("new");
            support::copy_exec(from, &tmp);
            fs::rename(&tmp, &self.bin).unwrap();
        }

        fn wait_exit(&mut self, limit: Duration) -> std::process::ExitStatus {
            let deadline = Instant::now() + limit;
            loop {
                if let Some(st) = self.child.as_mut().unwrap().try_wait().unwrap() {
                    self.child = None;
                    return st;
                }
                assert!(
                    Instant::now() < deadline,
                    "ab up did not exit; log:\n{}",
                    self.log()
                );
                thread::sleep(Duration::from_millis(25));
            }
        }

        fn term(&mut self) -> std::process::ExitStatus {
            assert!(
                Command::new("kill")
                    .args(["-TERM", &self.pid().to_string()])
                    .status()
                    .unwrap()
                    .success()
            );
            self.wait_exit(Duration::from_secs(30))
        }
    }

    /// Bounded poll; the message carries the `ab up` log.
    fn wait_until<T>(up: &Up, what: &str, mut f: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(v) = f() {
                return v;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}; ab up log:\n{}",
                up.log()
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn runtime_holder(root: &Path) -> Option<String> {
        board(root)
            .supervisor_runtime()
            .ok()
            .flatten()
            .map(|r| r.holder)
    }

    fn exe_link(pid: u32) -> String {
        fs::read_link(format!("/proc/{pid}/exe"))
            .unwrap()
            .display()
            .to_string()
    }

    #[test]
    fn native_restart_execs_in_place() {
        let (dir, root) = init_repo(CONFIG);
        let mut up = Up::start(&root, dir.path(), &[]);
        let first = wait_until(&up, "first runtime", || runtime_holder(&root));
        let pid = up.pid();
        assert_eq!(SupervisorHolder::parse(&first).unwrap().pid, pid);

        up.replace_bin(&ab_bin());
        assert!(exe_link(pid).ends_with(" (deleted)"), "{}", exe_link(pid));

        ab_ok(&root, &[], &["restart", "--now", "--reason", "test"]);
        let second = wait_until(&up, "successor runtime", || {
            runtime_holder(&root).filter(|h| *h != first)
        });
        assert_eq!(
            SupervisorHolder::parse(&second).unwrap().pid,
            pid,
            "same pid"
        );
        assert!(!exe_link(pid).ends_with(" (deleted)"), "{}", exe_link(pid));
        assert_eq!(exe_link(pid), up.bin.display().to_string());
        let environ = fs::read(format!("/proc/{pid}/environ")).unwrap();
        assert!(
            environ
                .split(|b| *b == 0)
                .any(|kv| kv == b"AB_RESTART_COUNT=1"),
            "successor env lacks AB_RESTART_COUNT=1"
        );
        assert!(board(&root).restart_request().unwrap().is_none());
        assert!(
            up.log()
                .contains("[ab up] restarting (now, requested by user)")
        );

        let st = up.term();
        assert!(st.success(), "{st:?}; log:\n{}", up.log());
        // A clean exit clears both rows with the lease (#1613).
        let b = board(&root);
        assert!(b.supervisor_runtime().unwrap().is_none());
        assert!(b.restart_request().unwrap().is_none());
    }

    #[test]
    fn loop_guard_refuses_a_rapid_restart() {
        let (dir, root) = init_repo(CONFIG);
        let mut up = Up::start(&root, dir.path(), &[("AB_RESTART_COUNT", "3")]);
        wait_until(&up, "runtime", || runtime_holder(&root));
        let pid = up.pid();
        ab_ok(&root, &[], &["restart", "--now"]);
        let st = up.wait_exit(Duration::from_secs(30));
        assert_eq!(st.code(), Some(1), "log:\n{}", up.log());
        assert!(up.log().contains("restart loop detected"), "{}", up.log());
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
    }

    #[test]
    fn npm_wrapper_child_exits_75_after_releasing_the_lease() {
        let (dir, root) = init_repo(CONFIG);
        let mut up = Up::start(&root, dir.path(), &[("AB_NPM_WRAPPER", "1")]);
        wait_until(&up, "runtime", || runtime_holder(&root));
        ab_ok(&root, &[], &["restart", "--now"]);
        let st = up.wait_exit(Duration::from_secs(30));
        assert_eq!(st.code(), Some(75), "log:\n{}", up.log());
        let b = board(&root);
        assert!(b.observe_supervisor_lease().unwrap().is_none());
        // Nothing of ours lingers for the wrapper's successor to show (#1613).
        assert!(b.supervisor_runtime().unwrap().is_none());
        assert!(b.restart_request().unwrap().is_none());
    }

    fn on_disk(root: &Path) -> Option<String> {
        board(root)
            .supervisor_runtime()
            .ok()
            .flatten()
            .and_then(|r| r.on_disk_version)
    }

    #[test]
    fn native_probe_reports_a_newer_binary() {
        let (dir, root) = init_repo(CONFIG);
        let mut up = Up::start(
            &root,
            dir.path(),
            &[("AB_TEST_VERSION_PROBE_INTERVAL_MS", "200")],
        );
        wait_until(&up, "runtime", || runtime_holder(&root));
        let fake = dir.path().join("fake-ab");
        support::write_exec(&fake, "#!/bin/sh\necho 'ab 99.0.0'\n");
        up.replace_bin(&fake);
        wait_until(&up, "on-disk 99.0.0", || {
            on_disk(&root).filter(|v| v == "99.0.0")
        });
        let status = ab_json(&root, &[], &["status"]);
        assert_eq!(status["supervisor_runtime"]["on_disk_version"], "99.0.0");
        let text = ab_ok(&root, &[], &["status"]);
        assert!(
            text.contains(&format!(
                "Restart ready: running {} → 99.0.0 on disk",
                env!("CARGO_PKG_VERSION")
            )),
            "{text}"
        );
        assert!(up.term().success());
    }

    fn host_pkg() -> (&'static str, &'static str) {
        match std::env::consts::ARCH {
            "aarch64" => ("@defrex/autobuild-linux-arm64", "autobuild-linux-arm64"),
            _ => ("@defrex/autobuild-linux-x64", "autobuild-linux-x64"),
        }
    }

    #[test]
    fn npm_probe_resolves_from_the_install_anchor() {
        let node = Command::new("sh")
            .args(["-c", "command -v node"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
        let Some(node) = node.filter(|n| !n.is_empty()) else {
            eprintln!("skipping: node is not on PATH");
            return;
        };
        let (dir, root) = init_repo(CONFIG);
        // pnpm-shaped install whose current platform binary reports 99.0.0, while `ab up` itself
        // runs the real binary from its own PATH copy.
        let (pkg, subdir) = host_pkg();
        let anchor = dir.path().join("proj");
        let nm = anchor.join("node_modules");
        let store = nm.join(".pnpm/@defrex+autobuild@2/node_modules/@defrex");
        fs::create_dir_all(store.join("autobuild/bin")).unwrap();
        fs::write(store.join("autobuild/bin/ab.js"), "").unwrap();
        let plat = nm.join(format!(
            ".pnpm/@defrex+{subdir}@2/node_modules/@defrex/{subdir}/bin"
        ));
        fs::create_dir_all(&plat).unwrap();
        support::write_exec(&plat.join("ab"), "#!/bin/sh\necho 'ab 99.0.0'\n");
        std::os::unix::fs::symlink(
            format!("../../../@defrex+{subdir}@2/node_modules/@defrex/{subdir}"),
            store.join(subdir),
        )
        .unwrap();
        fs::create_dir_all(nm.join("@defrex")).unwrap();
        std::os::unix::fs::symlink(
            "../.pnpm/@defrex+autobuild@2/node_modules/@defrex/autobuild",
            nm.join("@defrex/autobuild"),
        )
        .unwrap();

        let anchor_s = anchor.display().to_string();
        let mut up = Up::start(
            &root,
            dir.path(),
            &[
                ("AB_NPM_WRAPPER_NODE", node.as_str()),
                ("AB_NPM_WRAPPER_ANCHOR", anchor_s.as_str()),
                ("AB_NPM_WRAPPER_PKG", pkg),
            ],
        );
        wait_until(&up, "on-disk 99.0.0 via npm", || {
            on_disk(&root).filter(|v| v == "99.0.0")
        });
        let text = ab_ok(&root, &[], &["status"]);
        assert!(text.contains("→ 99.0.0 on disk"), "{text}");
        assert!(up.term().success());
    }
}
