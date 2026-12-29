use std::sync::mpsc;

use rusqlite::params;
use tempfile::TempDir;

use super::*;
use crate::board::Board;
use crate::board::lifecycle::SUPERVISOR_LEASE;
use crate::board::restart::RestartMode;
use crate::tui::update::upgrade_ticket_version;

fn repo() -> TempDir {
    let dir = TempDir::new().unwrap();
    svc(&dir).open_board().unwrap();
    dir
}

fn svc(dir: &TempDir) -> Service {
    Service::for_repo(dir.path().to_path_buf(), "user".into(), None).unwrap()
}

fn board(dir: &TempDir) -> Board {
    svc(dir).open_board().unwrap()
}

fn release(version: &str) -> AvailableUpdate {
    AvailableUpdate {
        version: version.to_string(),
        tag: format!("v{version}"),
        html_url: format!("https://github.com/defrex/autobuild/releases/tag/v{version}"),
        name: None,
        body: "notes".to_string(),
        published_at: None,
    }
}

/// The `(id, version)` of an `AlreadyOpen` outcome, after checking it carries the whole ticket.
fn already_open(outcome: &FileOutcome) -> Option<(String, String)> {
    match outcome {
        FileOutcome::AlreadyOpen { ticket, version } => {
            assert_eq!(
                upgrade_ticket_version(&ticket.title).as_deref(),
                Some(version.as_str())
            );
            Some((ticket.id.clone(), version.clone()))
        }
        FileOutcome::Filed(_) => None,
    }
}

fn upgrade_tickets(dir: &TempDir) -> Vec<Ticket> {
    board(dir)
        .list_tickets(None)
        .unwrap()
        .into_iter()
        .filter(|t| t.title.starts_with("Upgrade Autobuild to "))
        .collect()
}

fn intake_count(dir: &TempDir) -> usize {
    svc(dir).msg_read("intake", None, None, 50).unwrap().len()
}

// ---- 4. local filing --------------------------------------------------------------------------

#[test]
fn files_one_ready_ticket_announces_intake_and_dedupes() {
    let dir = repo();
    let up = release("2.0.1");
    let FileOutcome::Filed(t) = file_upgrade_ticket(&svc(&dir), dir.path(), "2.0.0", &up).unwrap()
    else {
        panic!("expected Filed");
    };
    assert_eq!(t.status, "ready");
    assert_eq!(t.title, "Upgrade Autobuild to 2.0.1");
    assert_eq!(t.body, upgrade_ticket_body("2.0.0", &up));
    assert_eq!(upgrade_tickets(&dir).len(), 1);
    assert_eq!(intake_count(&dir), 1);
    assert!(
        !board(&dir)
            .list_pending_wakes(Some("director"))
            .unwrap()
            .is_empty(),
        "#intake wakes the Director"
    );

    // A second call finds it.
    assert_eq!(
        already_open(&file_upgrade_ticket(&svc(&dir), dir.path(), "2.0.0", &up).unwrap()),
        Some((t.id.clone(), "2.0.1".to_string()))
    );
    // An open ticket for another version blocks too (the badge would read Upgrading).
    assert_eq!(
        already_open(
            &file_upgrade_ticket(&svc(&dir), dir.path(), "2.0.0", &release("2.0.2")).unwrap()
        ),
        Some((t.id.clone(), "2.0.1".to_string()))
    );
    assert_eq!(upgrade_tickets(&dir).len(), 1);

    // A done upgrade ticket does not block a new one.
    board(&dir)
        .update_ticket(&t.id, None, None, Some("done"), None)
        .unwrap();
    let FileOutcome::Filed(t2) = file_upgrade_ticket(&svc(&dir), dir.path(), "2.0.0", &up).unwrap()
    else {
        panic!("expected Filed after the old ticket closed");
    };
    assert_ne!(t2.id, t.id);
    assert_eq!(upgrade_tickets(&dir).len(), 2);
}

// ---- 8. restart requests ----------------------------------------------------------------------

#[test]
fn request_restart_now_maps_missing_supervisor_and_writes_now() {
    let dir = repo();
    assert_eq!(
        request_restart_now(&svc(&dir), Some("2.0.1")),
        UpdateJobResult::NoSupervisor
    );
    assert_eq!(board(&dir).restart_request().unwrap(), None);

    board(&dir)
        .conn()
        .execute(
            "INSERT INTO leases (resource, holder, expires_at, acquired_at)
             VALUES (?1, 'h1', '9999-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            params![SUPERVISOR_LEASE],
        )
        .unwrap();
    assert_eq!(
        request_restart_now(&svc(&dir), Some("2.0.1")),
        UpdateJobResult::RestartRequested
    );
    let req = board(&dir).restart_request().unwrap().unwrap();
    assert_eq!(req.mode, RestartMode::Now);
    assert_eq!(req.incarnation, "h1");
    assert_eq!(req.requested_by, "user");
    assert!(req.reason.contains("2.0.1"), "{}", req.reason);

    assert_eq!(
        request_restart_now(&svc(&dir), None),
        UpdateJobResult::RestartRequested
    );
    let req = board(&dir).restart_request().unwrap().unwrap();
    assert_eq!(req.reason, "restart from Mission Control");
}

// ---- worker -----------------------------------------------------------------------------------

fn poll_until_done(worker: &mut UpdateWorker) -> Vec<UpdateJobDone> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let out = worker.poll();
        if !out.is_empty() {
            return out;
        }
        assert!(Instant::now() < deadline, "worker never reported");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn worker_runs_jobs_off_thread_and_reports_by_id() {
    let dir = repo();
    let mut worker = UpdateWorker::new(
        dir.path().to_path_buf(),
        LaunchContext::capture(),
        false,
        None,
    );
    assert!(!worker.busy());
    worker.submit(UpdateJob::RunUpgrade {
        id: 7,
        retry: Some("shared skills require agent review".into()),
        current: "2.0.0".into(),
        update: Arc::new(release("2.0.1")),
    });
    let done = poll_until_done(&mut worker);
    assert_eq!(done.len(), 1);
    assert_eq!(done[0].id, 7);
    assert!(matches!(done[0].result, UpdateJobResult::Filed(ref t) if t.status == "ready"));

    worker.submit(UpdateJob::RequestRestartNow {
        id: 8,
        version: None,
    });
    let done = poll_until_done(&mut worker);
    assert_eq!(
        done,
        vec![UpdateJobDone {
            id: 8,
            result: UpdateJobResult::NoSupervisor
        }]
    );
    // Threads are reaped once finished.
    let deadline = Instant::now() + Duration::from_secs(5);
    while worker.busy() {
        assert!(worker.poll().is_empty());
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn panicked_job_thread_reports_a_failure() {
    let mut worker = UpdateWorker::new(
        PathBuf::from("/nonexistent"),
        LaunchContext::capture(),
        true,
        None,
    );
    worker.threads.push(JobThread {
        handle: thread::spawn(|| panic!("job blew up")),
        job_id: 3,
        failure: UpdateJobResult::UpgradeFailed("the update job ended unexpectedly".into()),
    });
    let done = poll_until_done(&mut worker);
    assert_eq!(
        done,
        vec![UpdateJobDone {
            id: 3,
            result: UpdateJobResult::UpgradeFailed("the update job ended unexpectedly".into())
        }]
    );
    assert!(!worker.busy());
}

// ---- drain ------------------------------------------------------------------------------------

#[test]
fn drain_joins_finished_jobs_and_detaches_stuck_ones_within_the_limit() {
    let mut worker = UpdateWorker::new(
        PathBuf::from("/nonexistent"),
        LaunchContext::capture(),
        true,
        None,
    );
    assert_eq!(worker.drain(Duration::from_millis(100)), DrainOutcome::Idle);

    worker.spawn_for_tests(|| {});
    assert_eq!(worker.drain(Duration::from_secs(5)), DrainOutcome::Finished);
    assert!(!worker.busy());

    let (release_tx, release_rx) = mpsc::channel::<()>();
    worker.spawn_for_tests(move || {
        let _ = release_rx.recv_timeout(Duration::from_secs(20));
    });
    let start = Instant::now();
    assert_eq!(
        worker.drain(Duration::from_millis(100)),
        DrainOutcome::TimedOut { detached: 1 }
    );
    assert!(start.elapsed() < Duration::from_secs(5), "drain is bounded");
    assert!(!worker.busy());
    let _ = release_tx.send(());
}

// ---- 5 / 7. the cross-process filing lock -----------------------------------------------------

#[cfg(unix)]
mod lock_tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    /// Bounds every wait; never used to order events.
    const WATCHDOG: Duration = Duration::from_secs(20);

    /// Two workers on separate `Service`s (separate lock open file descriptions): B is refused
    /// while A holds the lock *before its re-check*, then sees A's ticket.
    #[test]
    fn concurrent_filers_serialize_on_the_lock_and_file_exactly_once() {
        let dir = repo();
        let root = dir.path().to_path_buf();
        let (locked_tx, locked_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (b_refused_tx, b_refused_rx) = mpsc::channel::<u32>();
        let (a_tx, a_rx) = mpsc::channel();
        let (b_tx, b_rx) = mpsc::channel();

        let a_root = root.clone();
        let a = thread::spawn(move || {
            let svc = Service::for_repo(a_root.clone(), "user".into(), None).unwrap();
            let refused = |_: u32| panic!("A must not be refused");
            let after = || {
                locked_tx.send(()).unwrap();
                release_rx.recv_timeout(WATCHDOG).expect("release");
            };
            let hooks = FilingHooks {
                on_lock_refused: &refused,
                after_lock: &after,
            };
            let out = file_upgrade_ticket_for_tests(
                &svc,
                &a_root,
                "2.0.0",
                &release("2.0.1"),
                WATCHDOG,
                &hooks,
            );
            a_tx.send(out.map_err(|e| format!("{e:#}"))).unwrap();
        });
        locked_rx
            .recv_timeout(WATCHDOG)
            .expect("A acquired the lock");

        let b_root = root.clone();
        let b = thread::spawn(move || {
            let svc = Service::for_repo(b_root.clone(), "user".into(), None).unwrap();
            let refused = |n: u32| {
                let _ = b_refused_tx.send(n);
            };
            let hooks = FilingHooks {
                on_lock_refused: &refused,
                after_lock: &|| {},
            };
            let out = file_upgrade_ticket_for_tests(
                &svc,
                &b_root,
                "2.0.0",
                &release("2.0.1"),
                WATCHDOG,
                &hooks,
            );
            b_tx.send(out.map_err(|e| format!("{e:#}"))).unwrap();
        });

        assert_eq!(
            b_refused_rx
                .recv_timeout(WATCHDOG)
                .expect("B must be refused while A holds the lock"),
            0
        );
        assert!(!b.is_finished());
        // A is parked before its re-check: the exclusion covers the re-check, not only create.
        assert!(upgrade_tickets(&dir).is_empty());

        release_tx.send(()).unwrap();
        let a_out = a_rx.recv_timeout(WATCHDOG).expect("A finished").unwrap();
        let b_out = b_rx.recv_timeout(WATCHDOG).expect("B finished").unwrap();
        a.join().unwrap();
        b.join().unwrap();
        let FileOutcome::Filed(t) = a_out else {
            panic!("A must file, got {a_out:?}");
        };
        assert_eq!(
            already_open(&b_out),
            Some((t.id.clone(), "2.0.1".to_string()))
        );
        assert_eq!(upgrade_tickets(&dir).len(), 1);
        assert_eq!(intake_count(&dir), 1);
    }

    /// A held lock times the filer out with no ticket (counting real refusals); once the holder
    /// goes away (fd closed, as on process death) the next filing succeeds.
    #[test]
    fn held_lock_times_out_then_releases_on_close() {
        let dir = repo();
        let held = WorktreeLock::try_acquire_path(&upgrade_ticket_lock_path(dir.path()))
            .unwrap()
            .expect("test holds the lock");
        held.mark_in_process("test-holder");

        let refusals = AtomicU32::new(0);
        let count = |_: u32| {
            refusals.fetch_add(1, Ordering::SeqCst);
        };
        let hooks = FilingHooks {
            on_lock_refused: &count,
            after_lock: &|| panic!("the lock is held"),
        };
        let err = file_upgrade_ticket_for_tests(
            &svc(&dir),
            dir.path(),
            "2.0.0",
            &release("2.0.1"),
            Duration::from_millis(100),
            &hooks,
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("another Autobuild session is filing the upgrade ticket"),
            "{msg}"
        );
        assert!(msg.contains("test-holder"), "{msg}");
        assert!(refusals.load(Ordering::SeqCst) >= 1);
        assert!(upgrade_tickets(&dir).is_empty());

        drop(held);
        assert!(matches!(
            file_upgrade_ticket(&svc(&dir), dir.path(), "2.0.0", &release("2.0.1")).unwrap(),
            FileOutcome::Filed(_)
        ));
    }
}

fn upgrade_job() -> UpdateJob {
    UpdateJob::RunUpgrade {
        id: 1,
        current: "2.2.0".into(),
        update: Arc::new(release("99.0.0")),
        retry: None,
    }
}

fn supervise(b: &mut Board) {
    b.conn()
        .execute(
            "INSERT INTO leases (resource, holder, expires_at, acquired_at)
             VALUES (?1, 'h1', '9999-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            params![SUPERVISOR_LEASE],
        )
        .unwrap();
    b.init_supervisor_runtime(
        "h1",
        &crate::board::restart::SupervisorRuntime::new("h1", "2.2.0", None),
    )
    .unwrap();
}

#[test]
fn idle_request_respects_running_turns_input_and_existing_request() {
    for mode in ["none", "busy", "draft", "pending", "error"] {
        let dir = repo();
        let mut b = board(&dir);
        if mode != "none" {
            supervise(&mut b);
        }
        match mode {
            "busy" => { b.start_turn_run(Some("trn_dir"),"director",None,"claude",None,None).unwrap(); }
            "pending" => { svc(&dir).restart(true,false,Some("existing")).unwrap(); }
            "error" => b.conn().execute_batch("CREATE TRIGGER refuse BEFORE INSERT ON board_settings BEGIN SELECT RAISE(ABORT,'busy'); END;").unwrap(),
            _ => {}
        }
        let before = b.restart_request().unwrap();
        let result = request_when_quiet(&svc(&dir), "99.0.0", &AtomicBool::new(mode == "draft"));
        assert_eq!(result.is_err(), mode == "error", "{mode}");
        assert_eq!(before, b.restart_request().unwrap(), "{mode}");
    }
}

#[test]
fn fixture_never_invokes_installer_or_restart() {
    let dir = repo();
    supervise(&mut board(&dir));
    let mut w = UpdateWorker::new(dir.path().into(), LaunchContext::capture(), true, None);
    w.runner = Arc::new(|_| panic!("fixture ran host installer"));
    w.submit(upgrade_job());
    assert!(matches!(
        poll_until_done(&mut w)[0].result,
        UpdateJobResult::BinaryUpgraded { .. }
    ));
    assert_eq!(board(&dir).restart_request().unwrap(), None);
    assert!(upgrade_tickets(&dir).is_empty());
}

#[cfg(unix)]
mod installs {
    use super::*;
    use crate::tui::{App, parse_key_sequence};
    use std::{fs, os::unix::fs::PermissionsExt, process::Command};

    fn executable(path: &Path, script: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, format!("#!/bin/sh\nset -eu\n{script}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    // Give the real runner an isolated HOME, PATH, launch and Git checkout without
    // changing the test process's environment or calling a host package manager.
    #[test]
    fn disposable_upgrade_paths() {
        const CASE: &str = "AB_TEST_MISSION_CONTROL_INSTALL";
        if let Ok(mode) = std::env::var(CASE) {
            run_case(&mode);
            return;
        }
        for mode in [
            "global",
            "typing",
            "manual",
            "local",
            "dirty",
            "sync_failure",
            "forge",
            "tier2",
            "reserved",
            "recovery",
        ] {
            let tmp = TempDir::new().unwrap();
            let home = tmp.path();
            let root = home.join("repo");
            fs::create_dir(&root).unwrap();
            fs::create_dir(home.join("bin")).unwrap();
            let path = std::env::join_paths(
                std::iter::once(home.join("bin"))
                    .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
            )
            .unwrap();
            let out = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    &format!(
                        "{}::disposable_upgrade_paths",
                        module_path!().split_once("::").unwrap().1
                    ),
                    "--nocapture",
                ])
                .env_clear()
                .env("PATH", path)
                .env("HOME", home)
                .env("AB_REPO_ROOT", &root)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env(CASE, mode)
                .current_dir(&root)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                out.status.success() && stdout.contains("1 passed"),
                "{mode} {stdout} {stderr}"
            );
            assert!(!stdout.contains("INSTALLER_NOISE") && !stderr.contains("INSTALLER_NOISE"));
        }
    }

    fn git(args: &[&str]) {
        let out = Command::new("git").args(args).output().unwrap();
        assert!(out.status.success(), "{args:?} {out:?}");
    }

    fn run_case(mode: &str) {
        let root = std::env::current_dir().unwrap();
        let home = root.parent().unwrap();
        assert_eq!(home, Path::new(&std::env::var_os("HOME").unwrap()));
        assert!(root.read_dir().unwrap().next().is_none());
        let bin = home.join("bin");
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.email", "test@example.test"]);
        git(&["config", "user.name", "Test"]);
        let mut config = "base_branch='main'\n".to_string();
        if matches!(mode, "forge" | "reserved" | "recovery") {
            git(&["init", "-q", "--bare", "../origin"]);
            git(&[
                "remote",
                "add",
                "origin",
                home.join("origin").to_str().unwrap(),
            ]);
            let adapter = concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/fake_forge_adapter.py"
            );
            config.push_str(&format!("[forge]\nprovider='command'\nmerge_policy='human'\ncommand=['python3','{adapter}','--remote-repo','{}/origin','--state-file','{}/state.json']\n",home.display(),home.display()));
            if mode != "forge" {
                executable(&home.join("origin/hooks/pre-receive"), "exit 1");
            }
        }
        fs::write("autobuild.toml", config).unwrap();
        fs::write(".gitignore", "node_modules/\n.autobuild/\ntarget/\n").unwrap();
        fs::write(
            "package.json",
            r#"{"devDependencies":{"@defrex/autobuild":"^2.2.0"}}"#,
        )
        .unwrap();
        fs::write("bun.lock", "{}").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "pin"]);
        if mode == "dirty" {
            fs::write("mine", "keep").unwrap();
        }
        let exe = root.join("target/debug/ab");
        executable(&exe, "echo 'ab 2.2.0'");
        let mut launch = LaunchContext::from_parts(
            vec![exe.clone().into_os_string()],
            root.clone(),
            None,
            &|_| None,
        );
        let global = matches!(mode, "global" | "typing");
        let node = bin.join("node");
        executable(&node, r#"echo "{\"bin\":\"$HOME/repo/target/debug/ab\"}""#);
        if mode != "manual" {
            launch.npm = Some(crate::restart::NpmLaunch {
                node,
                anchor: if global { home.into() } else { root.clone() },
                pkg: "@defrex/autobuild-linux-x64".into(),
            });
        }
        executable(
            &bin.join("npm"),
            r#"
test "$*" = 'install -g @defrex/autobuild@99.0.0'
echo INSTALLER_NOISE >&2
echo INSTALLER_NOISE
touch "$HOME/installing"
while [ ! -f "$HOME/continue" ]; do sleep .02; done
echo '#!/bin/sh
echo ab 99.0.0' > "$HOME/repo/target/debug/ab"
"#,
        );
        let tier = if mode == "tier2" { 2 } else { 1 };
        let script = r#"
test -z "${AB_REPO_ROOT:-}"
echo INSTALLER_NOISE >&2
if [ "$1" = install ] && [ MODE = sync_failure ]; then exit 1; fi
echo '{"devDependencies":{"@defrex/autobuild":"^99.0.0"}}' > package.json
mkdir -p node_modules/.bin
cat > node_modules/.bin/ab <<'EOF'
#!/bin/sh
case "$1" in
--version) echo ab 99.0.0 ;;
skills) echo '{"ok":true,"layout":"shared","fingerprint":"12345678901234567890123456789012","tier":TIER,"tier_name":"mechanical","auto_merged_skills":[],"files":[]}' ;;
esac
EOF
chmod +x node_modules/.bin/ab
"#;
        executable(
            &bin.join("bun"),
            &script
                .replace("TIER", &tier.to_string())
                .replace("MODE", mode),
        );
        let svc = Service::for_repo(root.clone(), "user".into(), None).unwrap();
        let mut b = svc.open_board().unwrap();
        supervise(&mut b);
        let flag = Arc::new(AtomicBool::new(false));
        let mut w = UpdateWorker::new(root.clone(), launch, false, Some(flag.clone()));
        let mut app = App::new(None);
        app.available_update = Some(Arc::new(release("99.0.0")));
        for key in parse_key_sequence("u,Enter").unwrap() {
            app.handle_key(key);
        }
        w.publish_input(&app);
        assert!(flag.load(Ordering::SeqCst) && !w.input.load(Ordering::SeqCst));
        if mode == "recovery" {
            b.conn().execute_batch("CREATE TRIGGER refuse BEFORE UPDATE ON mechanical_upgrade_prs BEGIN SELECT RAISE(ABORT,'interrupted'); END;").unwrap();
            w.submit(upgrade_job());
            let done = poll_until_done(&mut w);
            assert!(
                matches!(done[0].result, UpdateJobResult::BranchReady(_)),
                "{done:?}"
            );
            assert_eq!(b.pending_upgrades().unwrap()[0].status, "opening");
            assert!(b.list_tickets(None).unwrap().is_empty());
            b.conn().execute_batch("DROP TRIGGER refuse").unwrap();
        }
        let real = w.runner.clone();
        let (tx, rx) = mpsc::channel();
        w.runner = Arc::new(move |opts| {
            let report = real(opts)?;
            tx.send(report.clone()).unwrap();
            Ok(report)
        });
        let lock = matches!(mode, "tier2" | "reserved" | "recovery").then(|| {
            WorktreeLock::try_acquire_path_within(&upgrade_ticket_lock_path(&root), Duration::ZERO)
                .unwrap()
                .unwrap()
        });
        w.submit(upgrade_job());
        if global {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !home.join("installing").exists() {
                assert!(Instant::now() < deadline, "{:?}", w.poll());
                thread::sleep(Duration::from_millis(20));
            }
            if mode == "typing" {
                app.close_update_modal();
                app.draft_for_mut("general").insert_str("draft");
                w.publish_input(&app);
            }
            fs::write(home.join("continue"), "").unwrap();
        }
        if lock.is_some() {
            let report = rx
                .recv_timeout(Duration::from_secs(10))
                .unwrap_or_else(|_| panic!("{:?}", w.poll()));
            assert_eq!(report.outcome, Outcome::EscalateTier2, "{report:?}");
            assert!(report.reason.is_some());
            assert!(
                b.read_messages(Some("intake"), None, None, 100)
                    .unwrap()
                    .is_empty()
            );
            assert!(b.list_pending_wakes(Some("director")).unwrap().is_empty());
            assert!(b.list_tickets(None).unwrap().is_empty());
            assert_eq!(
                b.conn()
                    .query_row("SELECT count(*) FROM skill_upgrade_notices", [], |r| r
                        .get::<_, i64>(0))
                    .unwrap(),
                0
            );
            if mode != "tier2" {
                assert_eq!(
                    b.conn()
                        .query_row(
                            "SELECT revision FROM mechanical_upgrade_prs WHERE status='escalated'",
                            [],
                            |r| r.get::<_, i64>(0)
                        )
                        .unwrap(),
                    1
                );
            }
            if mode == "recovery" {
                b.conn().execute_batch("CREATE TRIGGER refuse BEFORE INSERT ON tickets BEGIN SELECT RAISE(ABORT,'adapter unavailable'); END;").unwrap();
            }
            drop(lock);
            if mode == "recovery" {
                let failure = poll_until_done(&mut w).pop().unwrap();
                assert!(matches!(failure.result, UpdateJobResult::FileFailed { .. }));
                app.apply_update_job_result(failure);
                assert!(
                    b.read_messages(Some("intake"), None, None, 100)
                        .unwrap()
                        .is_empty()
                );
                b.conn().execute_batch("DROP TRIGGER refuse").unwrap();
                let retry = app.update_jobs.retry("99.0.0").unwrap();
                assert!(retry.contains(report.reason.as_deref().unwrap()));
                w.runner = Arc::new(|_| panic!("retry repeated the install"));
                w.submit(UpdateJob::RunUpgrade {
                    id: 2,
                    current: "2.2.0".into(),
                    update: Arc::new(release("99.0.0")),
                    retry: Some(retry),
                });
            }
        }
        let done = poll_until_done(&mut w).pop().unwrap();
        use UpdateJobResult as Job;
        match (&done.result, mode) {
            (Job::BinaryUpgraded { version, .. }, "global" | "typing" | "local") => {
                assert_eq!(version, "99.0.0");
                assert!(
                    fs::read_to_string(if global {
                        exe
                    } else {
                        root.join("node_modules/.bin/ab")
                    })
                    .unwrap()
                    .contains(version)
                );
                assert_eq!(
                    b.restart_request().unwrap().map(|r| r.mode),
                    (mode == "global").then_some(RestartMode::WhenIdle)
                );
                assert!(flag.load(Ordering::SeqCst));
                if mode == "global" {
                    w.submit(upgrade_job());
                    assert!(matches!(
                        poll_until_done(&mut w)[0].result,
                        Job::AlreadyCurrent { .. }
                    ));
                    app.draft_for_mut("general").insert_str("late");
                }
                app.apply_update_job_result(done.clone());
                w.publish_input(&app);
                assert_eq!(flag.load(Ordering::SeqCst), global);
            }
            (
                Job::ManualRequired {
                    path, command_hint, ..
                },
                "manual",
            ) => {
                assert_eq!(path, &exe.display().to_string());
                assert_eq!(
                    command_hint.as_deref(),
                    Some("cargo build (or `cargo install --locked --path .`)")
                );
            }
            (Job::BranchReady(s), "dirty") => assert!(s.contains("git merge --ff-only")),
            (Job::ManualRequired { reason, .. }, "sync_failure") => {
                assert!(reason.contains("bun install failed"))
            }
            (Job::MechanicalPrOpened { number, url, .. }, "forge") => {
                assert!(!url.is_empty() && *number > 0);
                w.submit(upgrade_job());
                assert_eq!(poll_until_done(&mut w)[0], done);
                assert_eq!(b.list_open_mechanical_upgrade_prs().unwrap().len(), 1);
                let mut report = rx.recv().unwrap();
                let route = |r| route_report(&svc, "2.2.0", &release("99.0.0"), r, &w.input);
                let mut missing = report.clone();
                missing.mechanical = None;
                assert!(route(missing).is_err());
                report.outcome = Outcome::Planned;
                assert!(route(report.clone()).is_err());
                report.outcome = Outcome::Upgraded;
                let row = report.mechanical.as_mut().unwrap();
                row.status = "merged".into();
                row.sync_status = Some("pending".into());
                let pending = route(report.clone()).unwrap();
                assert!(matches!(pending, Job::SyncPending(_)));
                assert!(app.apply_update_job_result(UpdateJobDone {
                    id: 1,
                    result: pending
                }));
                assert!(!app.status_notice_warn);
                assert!(
                    app.status_notice
                        .as_deref()
                        .unwrap()
                        .contains("sync pending")
                );
                assert!(!app.update_badge().unwrap().is_restart());
                report.mechanical.as_mut().unwrap().sync_status = Some("done".into());
                assert!(matches!(route(report).unwrap(), Job::BinaryUpgraded { .. }));
                assert!(b.restart_request().unwrap().is_none());
            }
            (Job::Filed(ticket), "tier2" | "reserved" | "recovery") => {
                assert_eq!(ticket.status, "ready");
                assert!(
                    ticket.body.contains(if mode == "tier2" {
                        "shared skills require agent review"
                    } else {
                        "Branch ab/upgrade-99.0.0 at"
                    }),
                    "{}",
                    ticket.body
                );
                assert_eq!(
                    b.read_messages(Some("intake"), None, None, 100)
                        .unwrap()
                        .len(),
                    1
                );
                assert_eq!(b.list_pending_wakes(Some("director")).unwrap().len(), 1);
                assert_eq!(b.list_tickets(None).unwrap().len(), 1);
                return;
            }
            _ => panic!("{mode} {done:?}"),
        }
        assert!(b.list_tickets(None).unwrap().is_empty());
        assert!(b.list_builds(true).unwrap().is_empty());
    }
}
