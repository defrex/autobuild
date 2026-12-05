//! Phase 8 (T-63): bounded Git subprocesses, the worktree `flock`, and remote target sync.
//! All subprocesses are local and controlled; nothing touches the network.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use autobuild::git::{
    self, BoundedGit, FetchOutcome, FfResult, InheritLock, SyncMode, run_bounded, run_git_bounded,
};
use autobuild::worktree_lock::WorktreeLock;

fn sh(dir: &Path, script: &str) {
    let out = Command::new("sh")
        .arg("-c")
        .arg(script)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{script}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn git_out(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn write_script(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Dead = gone or a zombie (an orphan zombie is reaped by init shortly).
fn pid_dead(pid: i32) -> bool {
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat
            .rsplit_once(')')
            .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z')),
        Err(_) => {
            // Non-Linux fallback.
            // SAFETY: signal 0 only probes existence.
            unsafe { libc::kill(pid, 0) != 0 }
        }
    }
}

fn wait_dead(pid: i32, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if pid_dead(pid) {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    pid_dead(pid)
}

fn wait_for_file(path: &Path, within: Duration) -> String {
    let deadline = Instant::now() + within;
    loop {
        if let Ok(s) = fs::read_to_string(path)
            && s.ends_with('\n')
        {
            return s;
        }
        assert!(
            Instant::now() < deadline,
            "{} never appeared",
            path.display()
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn pids(s: &str) -> Vec<i32> {
    s.split_whitespace().map(|p| p.parse().unwrap()).collect()
}

/// A repo whose `origin` is `ssh://ab-test.invalid/x` with `core.sshCommand` = a script that
/// records its pid and a `sleep 300` child's pid, then waits forever.
fn hanging_ssh_repo(tmp: &Path) -> (PathBuf, PathBuf) {
    let repo = tmp.join("repo");
    fs::create_dir_all(&repo).unwrap();
    sh(
        &repo,
        "git init -q -b main && git commit -q --allow-empty -m init",
    );
    let marker = tmp.join("ssh.pids");
    let script = tmp.join("fake-ssh.sh");
    write_script(
        &script,
        &format!(
            "#!/bin/sh\nsleep 300 &\necho \"$$ $!\" > {}\nwait\n",
            marker.display()
        ),
    );
    sh(
        &repo,
        &format!(
            "git remote add origin ssh://ab-test.invalid/x && git config core.sshCommand {}",
            script.display()
        ),
    );
    (repo, marker)
}

#[test]
fn bounded_fetch_times_out_and_kills_the_process_group() {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, marker) = hanging_ssh_repo(tmp.path());
    let started = Instant::now();
    let out = git::fetch_origin_branch(&repo, "main", BoundedGit::new(Duration::from_secs(1)));
    let elapsed = started.elapsed();
    assert_eq!(out, FetchOutcome::TimedOut);
    assert!(elapsed < Duration::from_millis(3500), "{elapsed:?}");
    let ps = pids(&wait_for_file(&marker, Duration::from_secs(1)));
    assert_eq!(ps.len(), 2);
    for p in ps {
        assert!(wait_dead(p, Duration::from_secs(2)), "pid {p} survived");
    }
}

#[test]
fn bounded_fetch_honours_stop() {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, marker) = hanging_ssh_repo(tmp.path());
    let stop = Arc::new(AtomicBool::new(false));
    let s2 = Arc::clone(&stop);
    let setter = thread::spawn(move || {
        thread::sleep(Duration::from_millis(200));
        s2.store(true, Ordering::SeqCst);
    });
    let started = Instant::now();
    let out = git::fetch_origin_branch(
        &repo,
        "main",
        BoundedGit::new(Duration::from_secs(60)).with_stop(Some(&stop)),
    );
    let elapsed = started.elapsed();
    setter.join().unwrap();
    assert_eq!(out, FetchOutcome::Stopped);
    assert!(elapsed < Duration::from_millis(2500), "{elapsed:?}");
    if let Ok(s) = fs::read_to_string(&marker) {
        for p in pids(&s) {
            assert!(wait_dead(p, Duration::from_secs(2)), "pid {p} survived");
        }
    }
}

#[test]
fn bounded_large_output_does_not_deadlock_and_is_capped() {
    let tmp = tempfile::tempdir().unwrap();
    sh(tmp.path(), "git init -q");
    let out = run_git_bounded(
        tmp.path(),
        &["-c", "alias.x=!yes | head -c 10000000", "x"],
        BoundedGit::new(Duration::from_secs(30)),
    )
    .unwrap();
    assert!(out.success(), "{out:?}");
    assert!(out.stdout.len() <= 64 * 1024, "{}", out.stdout.len());
    assert!(out.stdout.contains("bytes omitted"));
}

/// The lock becomes acquirable within a short window. A concurrent `fork` in another test thread
/// can briefly hold a copy of the (CLOEXEC) fd until its `exec`; contention there fails closed
/// and is retried, exactly as in production.
fn eventually_free(root: &Path) -> bool {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if WorktreeLock::try_acquire(root, "parent").unwrap().is_some() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn lock_with_holder(root: &Path) -> InheritLock {
    InheritLock {
        lock: WorktreeLock::try_acquire(root, "parent").unwrap().unwrap(),
        holder: "test".to_string(),
    }
}

/// R4-2: the lock follows the inherited fd through the production spawn/drop path. The executor
/// drops its own fd (close only, never `LOCK_UN`), so the child and grandchild are the holders.
#[test]
fn worktree_lock_is_held_by_the_inheriting_process_tree() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let pidfile = root.join("grandchild.pid");
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(format!("sleep 30 & echo $! > {}; wait", pidfile.display()));
    let mut child = git::bounded::spawn_with_inherited_lock(cmd, lock_with_holder(root)).unwrap();
    let grandchild: i32 = wait_for_file(&pidfile, Duration::from_secs(5))
        .trim()
        .parse()
        .unwrap();

    // The executor's fd is closed: a fresh open in this process still conflicts.
    assert!(WorktreeLock::try_acquire(root, "parent").unwrap().is_none());
    let diag = WorktreeLock::read_diag(root, "parent").unwrap();
    assert_eq!(diag.pid, child.id());

    // Kill only the leader: the grandchild still holds the description.
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(WorktreeLock::try_acquire(root, "parent").unwrap().is_none());

    // Kill the grandchild: the last holder is gone, the kernel releases the lock.
    // SAFETY: plain signal to a pid we spawned (indirectly).
    unsafe {
        libc::kill(grandchild, libc::SIGKILL);
    }
    assert!(wait_dead(grandchild, Duration::from_secs(5)));
    assert!(eventually_free(root), "lock never released");
}

#[test]
fn bounded_timeout_kills_lock_holding_group_and_frees_the_lock() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg("sleep 30 & sleep 30; wait");
    let started = Instant::now();
    let out = run_bounded(
        cmd,
        BoundedGit::new(Duration::from_secs(1)),
        Some(lock_with_holder(root)),
    )
    .unwrap();
    assert!(out.timed_out);
    assert!(started.elapsed() < Duration::from_millis(3500));
    assert!(
        eventually_free(root),
        "the whole group was killed, so the lock is free once it returns"
    );
}

#[test]
fn spawn_failure_is_propagated_and_releases_the_lock() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let cmd = Command::new(root.join("does-not-exist"));
    let err = run_bounded(
        cmd,
        BoundedGit::new(Duration::from_secs(1)),
        Some(lock_with_holder(root)),
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("failed to spawn"), "{err:#}");
    assert!(eventually_free(root));
}

// --- T-72: sharing the lock with a sequence of children (local merge into a parent) ---------

/// Kills and reaps a test child on every exit path.
struct ChildGuard(Option<std::process::Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// The child inherits the lock fd (in its own process group), the caller keeps its fd, and after
/// the reap the diagnostics name the caller again.
#[cfg(target_os = "linux")]
#[test]
fn sharing_lock_child_inherits_and_executor_keeps_it() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let lock = WorktreeLock::try_acquire(root, "parent").unwrap().unwrap();
    let lock_path = lock.path().canonicalize().unwrap();
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(
            "for f in /proc/$$/fd/*; do [ \"$(readlink \"$f\")\" = \"$1\" ] && echo inherited; done; \
             echo \"$$ $(ps -o pgid= -p $$ | tr -d ' ')\"",
        )
        .arg("sh")
        .arg(&lock_path);
    let out =
        git::run_bounded_sharing_lock(cmd, BoundedGit::new(Duration::from_secs(10)), &lock, "test")
            .unwrap();
    assert!(out.success(), "{out:?}");
    assert!(!out.stdout_overflow && !out.stdout_incomplete);
    let text = String::from_utf8(out.stdout.clone()).unwrap();
    let mut lines = text.lines();
    assert_eq!(lines.next(), Some("inherited"), "{text}");
    let ids = pids(lines.next().unwrap());
    assert_eq!(ids[0] as u32, out.pid);
    assert_eq!(ids[0], ids[1], "the child leads its own process group");

    // The caller kept its fd: still held, and the diagnostics name us again.
    assert!(WorktreeLock::try_acquire(root, "parent").unwrap().is_none());
    let diag = WorktreeLock::read_diag(root, "parent").unwrap();
    assert_eq!(diag.pid, std::process::id());
    assert_eq!(diag.holder, "test");
    drop(lock);
    assert!(eventually_free(root), "lock never released");
}

/// A shared child keeps the lock after the caller's fd is gone (the CLI died mid-child).
#[test]
fn sharing_lock_child_keeps_lock_after_executor_drops() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let started = root.join("started");
    let release = root.join("release");
    let lock = WorktreeLock::try_acquire(root, "parent").unwrap().unwrap();
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(format!(
        "echo $$ > {s}.tmp; mv {s}.tmp {s}; i=0; until [ -e {r} ] || [ $i -ge 1500 ]; do sleep 0.02; i=$((i+1)); done",
        s = started.display(),
        r = release.display()
    ));
    let mut guard = ChildGuard(Some(
        git::bounded::spawn_with_shared_lock(cmd, &lock, "test").unwrap(),
    ));
    let child_pid = guard.0.as_ref().unwrap().id();
    let reported: u32 = wait_for_file(&started, Duration::from_secs(10))
        .trim()
        .parse()
        .unwrap();
    assert_eq!(reported, child_pid);
    let diag = WorktreeLock::read_diag(root, "parent").unwrap();
    assert_eq!((diag.pid, diag.pgid), (child_pid, child_pid));
    assert_eq!(diag.holder, "test");

    // The caller's fd closes (as when the CLI is SIGKILLed): the child still holds the lock.
    drop(lock);
    assert!(WorktreeLock::try_acquire(root, "parent").unwrap().is_none());

    fs::write(&release, "").unwrap();
    let status = guard.0.take().unwrap().wait().unwrap();
    assert!(status.success());
    assert!(eventually_free(root), "lock never released");
}

/// Complete-capture stdout: an overflow is flagged and the bytes are a plain prefix (never a
/// rendered head/tail with an omission marker); under the limit the bytes are exact.
#[test]
fn complete_capture_overflow_is_flagged_not_rendered() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let lock = WorktreeLock::try_acquire(root, "parent").unwrap().unwrap();
    let limit = 4096;
    let mut opts = BoundedGit::new(Duration::from_secs(10));
    opts.capture_limit = limit;

    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(
        "head -c 6000 /dev/zero | tr '\\0' a; printf MIDDLETOKEN; head -c 6000 /dev/zero | tr '\\0' b",
    );
    let out = git::run_bounded_sharing_lock(cmd, opts, &lock, "test").unwrap();
    assert!(out.success(), "{out:?}");
    assert!(out.stdout_overflow);
    assert!(
        !out.stdout_incomplete,
        "read to EOF: the flags are independent"
    );
    assert!(out.stdout.len() <= limit);
    assert!(out.stdout.iter().all(|b| *b == b'a'), "a plain prefix");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(!text.contains("bytes omitted") && !text.contains("MIDDLETOKEN"));

    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg("printf 'a\\377b\\000c'");
    let out = git::run_bounded_sharing_lock(cmd, opts, &lock, "test").unwrap();
    assert!(!out.stdout_overflow && !out.stdout_incomplete);
    assert_eq!(out.stdout, b"a\xffb\0c");
}

/// Releases a detached test writer on every exit path (before its directory is removed), waits
/// for it to exit, and SIGKILLs it (pid-specific) only if it is somehow still alive.
struct DetachedWriter {
    started: PathBuf,
    release: PathBuf,
}

impl DetachedWriter {
    fn pid(&self) -> Option<i32> {
        fs::read_to_string(&self.started).ok()?.trim().parse().ok()
    }
}

impl Drop for DetachedWriter {
    fn drop(&mut self) {
        let _ = fs::write(&self.release, "");
        if let Some(pid) = self.pid()
            && pid > 1
            && !wait_dead(pid, Duration::from_secs(5))
        {
            // SAFETY: a pid-specific SIGKILL of the writer this test started.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
    }
}

/// Complete-capture stdout held open past the bounded drain join (a detached descendant that
/// escaped the group kill keeps the pipe): the child exits 0 and its prefix ends at a clean
/// boundary, yet the result is flagged incomplete (independent of overflow) and never offered as
/// complete. The writer is synchronized (running before the child exits) and bounded (released
/// by the test, with its own watchdog).
#[test]
fn complete_capture_held_open_past_drain_join_is_incomplete() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let started = root.join("writer-started");
    let release = root.join("writer-release");
    let writer = DetachedWriter {
        started: started.clone(),
        release: release.clone(),
    };
    let lock = WorktreeLock::try_acquire(root, "parent").unwrap().unwrap();
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(
            "printf prefix; \
             setsid sh -c 'echo $$ > \"$1.tmp\"; mv \"$1.tmp\" \"$1\"; i=0; \
               until [ -e \"$2\" ] || [ $i -ge 500 ]; do sleep 0.02; i=$((i+1)); done; \
               printf suffix' sh \"$1\" \"$2\" & \
             i=0; until [ -e \"$1\" ] || [ $i -ge 500 ]; do sleep 0.02; i=$((i+1)); done; exit 0",
        )
        .arg("sh")
        .arg(&started)
        .arg(&release);
    let begun = Instant::now();
    let out =
        git::run_bounded_sharing_lock(cmd, BoundedGit::new(Duration::from_secs(10)), &lock, "test")
            .unwrap();
    let elapsed = begun.elapsed();
    let writer_pid: i32 = wait_for_file(&started, Duration::from_secs(1))
        .trim()
        .parse()
        .unwrap();
    assert!(out.success(), "the child itself exited 0: {out:?}");
    assert!(!out.stdout_overflow, "not a size overflow: {out:?}");
    assert!(
        out.stdout_incomplete,
        "a held-open pipe is never complete: {out:?}"
    );
    assert_eq!(out.stdout, b"prefix");
    // The join stays bounded: it did not wait for the writer (released only below).
    assert!(elapsed < Duration::from_secs(8), "{elapsed:?}");
    // The writer was still holding the pipe after the run returned.
    assert!(!pid_dead(writer_pid));
    drop(writer);
    assert!(pid_dead(writer_pid), "the released writer exited");
    drop(lock);
    assert!(eventually_free(root), "lock never released");
}

// --- sync_target_from_origin -------------------------------------------------------------------

struct Origin {
    _tmp: tempfile::TempDir,
    bare: PathBuf,
    repo: PathBuf,
    pusher: PathBuf,
}

/// `repo` (main checkout on `main`) cloned from a bare `origin`; `pusher` is a second clone used
/// to move `origin/main` ahead.
fn origin_repo() -> Origin {
    let tmp = tempfile::tempdir().unwrap();
    let bare = tmp.path().join("origin.git");
    let seed = tmp.path().join("seed");
    fs::create_dir_all(&seed).unwrap();
    sh(
        &seed,
        &format!(
            "git init -q -b main && git -c user.name=t -c user.email=t@t commit -q --allow-empty -m init && git clone -q --bare . {}",
            bare.display()
        ),
    );
    let repo = tmp.path().join("repo");
    let pusher = tmp.path().join("pusher");
    sh(
        tmp.path(),
        &format!(
            "git clone -q {b} {r} && git clone -q {b} {p}",
            b = bare.display(),
            r = repo.display(),
            p = pusher.display()
        ),
    );
    Origin {
        _tmp: tmp,
        bare,
        repo,
        pusher,
    }
}

fn push_ahead(o: &Origin) -> String {
    sh(
        &o.pusher,
        "git -c user.name=t -c user.email=t@t commit -q --allow-empty -m ahead && git push -q origin main",
    );
    git_out(&o.pusher, &["rev-parse", "HEAD"])
}

fn sync(repo: &Path, mode: SyncMode) -> git::TargetSync {
    git::sync_target_from_origin(
        repo,
        "main",
        mode,
        BoundedGit::new(Duration::from_secs(20)),
        &mut || Ok(true),
    )
    .unwrap()
}

#[test]
fn sync_fast_forwards_checked_out_clean_target() {
    let o = origin_repo();
    let tip = push_ahead(&o);
    let s = sync(&o.repo, SyncMode::StartPoint);
    assert_eq!(s.start_point, tip);
    assert!(
        matches!(s.local_ff, FfResult::FastForwarded { .. }),
        "{:?}",
        s.local_ff
    );
    assert!(s.warnings.is_empty(), "{:?}", s.warnings);
    assert_eq!(git_out(&o.repo, &["rev-parse", "main"]), tip);
}

#[test]
fn sync_fast_forwards_target_not_checked_out_with_cas_update_ref() {
    let o = origin_repo();
    sh(&o.repo, "git checkout -q -b other");
    let tip = push_ahead(&o);
    let s = sync(&o.repo, SyncMode::RefreshOnly);
    assert!(
        matches!(s.local_ff, FfResult::FastForwarded { .. }),
        "{:?}",
        s.local_ff
    );
    assert_eq!(git_out(&o.repo, &["rev-parse", "main"]), tip);
}

#[test]
fn sync_dirty_checkout_roots_on_origin_but_leaves_local_behind() {
    let o = origin_repo();
    let before = git_out(&o.repo, &["rev-parse", "main"]);
    fs::write(o.repo.join("dirty.txt"), "x").unwrap();
    let tip = push_ahead(&o);
    let s = sync(&o.repo, SyncMode::StartPoint);
    assert_eq!(s.start_point, tip);
    assert!(
        matches!(s.local_ff, FfResult::LeftBehind(_)),
        "{:?}",
        s.local_ff
    );
    assert_eq!(s.warnings.len(), 1, "{:?}", s.warnings);
    assert_eq!(git_out(&o.repo, &["rev-parse", "main"]), before);
}

#[test]
fn sync_diverged_and_local_ahead_keep_local() {
    let o = origin_repo();
    sh(
        &o.repo,
        "git -c user.name=t -c user.email=t@t commit -q --allow-empty -m local",
    );
    let local = git_out(&o.repo, &["rev-parse", "main"]);
    let s = sync(&o.repo, SyncMode::StartPoint);
    assert_eq!(s.local_ff, FfResult::LocalAhead);
    assert_eq!(s.start_point, "main");
    push_ahead(&o);
    let s = sync(&o.repo, SyncMode::StartPoint);
    assert_eq!(s.local_ff, FfResult::Diverged);
    assert_eq!(s.start_point, "main");
    assert!(s.warnings[0].contains("diverged"), "{:?}", s.warnings);
    assert_eq!(git_out(&o.repo, &["rev-parse", "main"]), local);
}

#[test]
fn sync_unreachable_or_missing_origin_warns_and_uses_local_fast() {
    let o = origin_repo();
    sh(&o.repo, "git remote set-url origin /nonexistent/path");
    let started = Instant::now();
    let s = sync(&o.repo, SyncMode::StartPoint);
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(matches!(s.fetch, FetchOutcome::Failed(_)), "{:?}", s.fetch);
    assert_eq!(s.start_point, "main");
    assert_eq!(s.warnings.len(), 1);

    sh(&o.repo, "git remote remove origin");
    let s = sync(&o.repo, SyncMode::StartPoint);
    assert_eq!(s.fetch, FetchOutcome::NoRemote);
    assert_eq!(s.start_point, "main");
    assert!(
        s.warnings[0].contains("no `origin` remote"),
        "{:?}",
        s.warnings
    );
    let _ = &o.bare;
}

#[test]
fn sync_unauthorized_never_moves_the_local_branch() {
    let o = origin_repo();
    let before = git_out(&o.repo, &["rev-parse", "main"]);
    push_ahead(&o);
    let s = git::sync_target_from_origin(
        &o.repo,
        "main",
        SyncMode::RefreshOnly,
        BoundedGit::new(Duration::from_secs(20)),
        &mut || Ok(false),
    )
    .unwrap();
    assert_eq!(s.local_ff, FfResult::Unauthorized);
    assert_eq!(git_out(&o.repo, &["rev-parse", "main"]), before);
}

// --- Stop propagation (review #1526) ------------------------------------------------------------

#[test]
fn bounded_stop_requested_before_spawn_spawns_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let marker = tmp.path().join("ran");
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(format!("touch {}", marker.display()));
    let stop = AtomicBool::new(true);
    let out = run_bounded(
        cmd,
        BoundedGit::new(Duration::from_secs(5)).with_stop(Some(&stop)),
        None,
    )
    .unwrap();
    assert!(out.stopped && !out.success());
    assert_eq!(out.pid, 0);
    thread::sleep(Duration::from_millis(100));
    assert!(!marker.exists(), "nothing is spawned after a stop");
}

#[test]
fn sync_reports_a_stop_as_git_stopped_never_as_an_outcome() {
    let o = origin_repo();
    let before = git_out(&o.repo, &["rev-parse", "main"]);
    push_ahead(&o);
    let stop = AtomicBool::new(true);
    let err = git::sync_target_from_origin(
        &o.repo,
        "main",
        SyncMode::RefreshOnly,
        BoundedGit::new(Duration::from_secs(20)).with_stop(Some(&stop)),
        &mut || Ok(true),
    )
    .expect_err("a stop is an error, not a TargetSync");
    assert!(git::is_git_stopped(&err), "{err:#}");
    assert_eq!(git_out(&o.repo, &["rev-parse", "main"]), before);
}
