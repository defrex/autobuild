use std::fs;
use std::sync::Mutex;

use tempfile::TempDir;

use super::*;
use crate::board::lifecycle::SUPERVISOR_LEASE;

fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let p = dir.join(name);
    crate::test_support::write_exec(&p, format!("#!/bin/sh\n{body}\n"));
    p
}

/// Bounded poll; panics with `what` on timeout.
fn wait_until(what: &str, limit: Duration, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + limit;
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

/// Live (not a zombie) process.
fn alive(pid: i32) -> bool {
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => {
            let state = stat.rsplit_once(')').map(|(_, r)| r.trim_start());
            !state.is_some_and(|s| s.starts_with('Z'))
        }
        Err(_) => false,
    }
}

fn read_pid(path: &Path) -> i32 {
    wait_until("pid file", Duration::from_secs(5), || {
        fs::read_to_string(path).is_ok_and(|s| s.trim().parse::<i32>().is_ok())
    });
    fs::read_to_string(path).unwrap().trim().parse().unwrap()
}

fn native(exe: PathBuf) -> ProbeCommand {
    ProbeCommand::Native { exe }
}

#[test]
fn probe_reads_the_version() {
    let tmp = TempDir::new().unwrap();
    let exe = script(tmp.path(), "ab", "echo 'ab 99.0.0'");
    let stop = StopToken::new();
    assert_eq!(
        probe_once(&native(exe), Duration::from_secs(5), &stop),
        Some(Version::new(99, 0, 0))
    );
    let missing = native(tmp.path().join("missing"));
    assert_eq!(probe_once(&missing, Duration::from_secs(5), &stop), None);
    let failing = script(tmp.path(), "bad", "echo 'ab 99.0.0'; exit 3");
    assert_eq!(
        probe_once(&native(failing), Duration::from_secs(5), &stop),
        None
    );
}

#[test]
fn hanging_probe_times_out_and_is_reaped() {
    let tmp = TempDir::new().unwrap();
    let pidfile = tmp.path().join("pid");
    let exe = script(
        tmp.path(),
        "ab",
        &format!("echo $$ > {}; exec sleep 60", pidfile.display()),
    );
    let stop = StopToken::new();
    let t0 = Instant::now();
    assert_eq!(
        probe_once(&native(exe), Duration::from_millis(500), &stop),
        None
    );
    assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
    // Reaped by us: the pid no longer exists at all.
    let pid = read_pid(&pidfile);
    assert!(!Path::new(&format!("/proc/{pid}")).exists());
}

#[test]
fn descendant_holding_stdout_is_killed_after_a_clean_exit() {
    let tmp = TempDir::new().unwrap();
    let pidfile = tmp.path().join("pid");
    let exe = script(
        tmp.path(),
        "ab",
        &format!(
            "sh -c 'echo $$ > {}; exec sleep 60' &\nwhile [ ! -s {} ]; do sleep 0.01; done\necho 'ab 99.0.0'",
            pidfile.display(),
            pidfile.display()
        ),
    );
    let stop = StopToken::new();
    let t0 = Instant::now();
    assert_eq!(
        probe_once(&native(exe), Duration::from_secs(10), &stop),
        Some(Version::new(99, 0, 0))
    );
    assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
    let pid = read_pid(&pidfile);
    wait_until("descendant killed", Duration::from_secs(5), || !alive(pid));
}

#[test]
fn stop_interrupts_a_probe() {
    let tmp = TempDir::new().unwrap();
    let pidfile = tmp.path().join("pid");
    let exe = script(
        tmp.path(),
        "ab",
        &format!("echo $$ > {}; exec sleep 60", pidfile.display()),
    );
    let stop = StopToken::new();
    let (s2, pf) = (stop.clone(), pidfile.clone());
    let stopper = thread::spawn(move || {
        read_pid(&pf);
        s2.request_stop(None);
    });
    let t0 = Instant::now();
    assert_eq!(
        probe_once(&native(exe), Duration::from_secs(60), &stop),
        None
    );
    assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
    stopper.join().unwrap();
    let pid = read_pid(&pidfile);
    assert!(!Path::new(&format!("/proc/{pid}")).exists());
}

struct Fixture {
    _tmp: TempDir,
    dir: PathBuf,
    db: PathBuf,
    exe: PathBuf,
    count: PathBuf,
    logs: Arc<Mutex<Vec<String>>>,
}

const HOLDER: &str = "holder-1";

impl Fixture {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();
        let db = dir.join("board.db");
        let board = Board::open_and_init(&db).unwrap();
        board
            .conn()
            .execute(
                "INSERT INTO leases (resource, holder, expires_at, acquired_at)
                 VALUES (?1, ?2, '9999-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                rusqlite::params![SUPERVISOR_LEASE, HOLDER],
            )
            .unwrap();
        let count = dir.join("count");
        let version = dir.join("version");
        fs::write(&version, "1.0.0").unwrap();
        let exe = script(
            &dir,
            "ab",
            &format!(
                "echo x >> {}; echo \"ab $(cat {})\"",
                count.display(),
                version.display()
            ),
        );
        Self {
            _tmp: tmp,
            dir,
            db,
            exe,
            count,
            logs: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn set_version(&self, v: &str) {
        fs::write(self.dir.join("version"), v).unwrap();
    }

    fn probes(&self) -> usize {
        fs::read_to_string(&self.count)
            .map(|s| s.lines().count())
            .unwrap_or(0)
    }

    fn spawn(&self, cfg: ProbeConfig) -> VersionProbeWorker {
        let logs = Arc::clone(&self.logs);
        VersionProbeWorker::spawn(ProbeWorkerParams {
            cmd: native(self.exe.clone()),
            db_path: self.db.clone(),
            holder: HOLDER.into(),
            running: Version::new(1, 0, 0),
            recorded: Some(None),
            cfg,
            log: Arc::new(move |l| logs.lock().unwrap().push(l)),
        })
    }

    fn board(&self) -> Board {
        Board::open_and_init(&self.db).unwrap()
    }

    fn runtime(&self) -> Option<SupervisorRuntime> {
        self.board().supervisor_runtime().unwrap()
    }
}

fn fast(interval: Duration) -> ProbeConfig {
    ProbeConfig {
        interval,
        trigger_poll: Duration::from_millis(20),
        timeout: Duration::from_secs(5),
    }
}

#[test]
fn worker_writes_only_on_change() {
    let f = Fixture::new();
    let w = f.spawn(fast(Duration::from_millis(20)));
    // `<= running`: probes run but nothing is written.
    wait_until("probes", Duration::from_secs(10), || f.probes() >= 3);
    assert_eq!(f.runtime(), None);

    f.set_version("2.0.0");
    wait_until("ready recorded", Duration::from_secs(10), || {
        f.runtime().is_some()
    });
    let first = f.runtime().unwrap();
    assert_eq!(first.on_disk_version.as_deref(), Some("2.0.0"));
    assert_eq!(first.holder, HOLDER);
    assert_eq!(first.running_version, "1.0.0");
    let n = f.probes();
    wait_until("more probes", Duration::from_secs(10), || {
        f.probes() >= n + 3
    });
    assert_eq!(
        f.runtime().unwrap(),
        first,
        "unchanged value is not rewritten"
    );

    // Downgrade on disk: back to not-ready, then an older version writes nothing new.
    f.set_version("1.0.0");
    wait_until("cleared", Duration::from_secs(10), || {
        f.runtime().unwrap().on_disk_version.is_none()
    });
    let cleared = f.runtime().unwrap();
    f.set_version("0.5.0");
    let n = f.probes();
    wait_until("more probes", Duration::from_secs(10), || {
        f.probes() >= n + 3
    });
    assert_eq!(f.runtime().unwrap(), cleared);
    w.stop_and_join();
    assert!(
        f.logs
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.contains("newer ab on disk: 2.0.0 (running 1.0.0)")),
        "{:?}",
        f.logs.lock().unwrap()
    );
}

#[test]
fn worker_is_fenced_by_a_foreign_lease() {
    let f = Fixture::new();
    f.board()
        .conn()
        .execute(
            "UPDATE leases SET holder = 'someone-else' WHERE resource = ?1",
            [SUPERVISOR_LEASE],
        )
        .unwrap();
    f.set_version("2.0.0");
    let w = f.spawn(fast(Duration::from_millis(20)));
    wait_until("probe", Duration::from_secs(10), || f.probes() >= 1);
    // Fenced: the thread ends after its first write attempt, so the probe count stops.
    wait_until("thread exit", Duration::from_secs(10), || {
        w.handle.as_ref().is_some_and(|h| h.is_finished())
    });
    assert_eq!(f.runtime(), None);
    w.stop_and_join();
}

#[test]
fn board_triggers_probe_between_backstops() {
    let f = Fixture::new();
    let mut b = f.board();
    let build = b
        .create_build("zero", None, "main", "ab/zero", "/tmp/zero", None, 10)
        .unwrap();
    b.create_build("feat", None, "main", "ab/feat", "/tmp/feat", None, 10)
        .unwrap();
    let ticket = b
        .create_ticket("Upgrade Autobuild to 9.9.9", "", "ready", "main")
        .unwrap();
    let w = f.spawn(fast(Duration::from_secs(3600)));
    // The first probe runs at start; afterwards only triggers probe.
    wait_until("startup probe", Duration::from_secs(10), || f.probes() == 1);

    // Zero-diff completion: aborted without any finalization row.
    b.conn()
        .execute(
            "UPDATE builds SET status = 'aborted' WHERE id = ?1",
            [&build.id],
        )
        .unwrap();
    wait_until("abort probe", Duration::from_secs(10), || f.probes() == 2);

    b.conn()
        .execute(
            "UPDATE builds SET status = 'merged' WHERE slug = 'feat'",
            [],
        )
        .unwrap();
    wait_until("merge probe", Duration::from_secs(10), || f.probes() == 3);

    // An upgrade ticket closed with no build change.
    b.conn()
        .execute(
            "UPDATE tickets SET status = 'done' WHERE id = ?1",
            [&ticket.id],
        )
        .unwrap();
    wait_until("ticket probe", Duration::from_secs(10), || f.probes() == 4);
    assert_eq!(f.probes(), 4);
    b.conn().execute_batch("INSERT INTO mechanical_upgrade_prs(binding,branch,target_branch,base_sha,head_sha,kind,version,fingerprint,auto_merged_skills_json,status,pr_number,pr_url,sync_status,created_at,updated_at)
    VALUES('forge','ab/upgrade-9.9.9','main','base','head','binary_and_skills','9.9.9','','[]','merged',1,'url','pending','now','now');
    UPDATE mechanical_upgrade_prs SET sync_status='done';").unwrap();
    wait_until("mechanical sync probe", Duration::from_secs(10), || {
        f.probes() == 5
    });
    w.stop_and_join();
    assert_eq!(f.probes(), 5);
}

#[test]
fn stop_and_join_is_bounded_under_sqlite_contention() {
    let f = Fixture::new();
    f.set_version("2.0.0");
    // Another connection holds the write lock, so the worker's guarded write keeps hitting busy.
    let locker = f.board();
    locker.conn().execute_batch("BEGIN IMMEDIATE").unwrap();
    let w = f.spawn(fast(Duration::from_millis(20)));
    wait_until("probe", Duration::from_secs(10), || f.probes() >= 2);
    let t0 = Instant::now();
    w.stop_and_join();
    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "join took {:?}",
        t0.elapsed()
    );
    locker.conn().execute_batch("ROLLBACK").unwrap();
    assert_eq!(f.runtime(), None);
    assert!(
        f.logs
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.contains("version probe: record version: database busy")),
        "{:?}",
        f.logs.lock().unwrap()
    );
}
