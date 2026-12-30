use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;

use super::*;

const GRACE: Duration = Duration::from_secs(2);
/// Scheduling slack on top of every computed bound. Each bound guards against a 60 s timeout or a
/// 1000 s sleep, so generous slack only delays failure detection.
const SLACK: Duration = Duration::from_secs(5);
/// Hook timeout for tests whose command must get past `sh -l` startup (profile sourcing, ~15 ms
/// idle) and record a pid before the timeout fires; 1 s was exceeded under heavy load (#1680).
const STARTUP_TIMEOUT: Duration = Duration::from_secs(5);

/// SIGKILLs every recorded pid (including escaped descendants) when dropped.
#[derive(Default)]
struct PidGuard(Mutex<Vec<i32>>);

impl PidGuard {
    fn record(&self, pid: i32) {
        self.0.lock().unwrap().push(pid);
    }
}

impl Drop for PidGuard {
    fn drop(&mut self) {
        for pid in self.0.lock().unwrap().iter() {
            // SAFETY: plain kill(2) on a recorded test pid.
            unsafe {
                libc::kill(*pid, libc::SIGKILL);
            }
        }
    }
}

/// Alive = exists and is not a zombie.
fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks existence.
    if unsafe { libc::kill(pid, 0) } != 0 {
        return false;
    }
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => {
            let state = stat
                .rfind(')')
                .and_then(|i| stat[i + 1..].split_whitespace().next());
            state != Some("Z")
        }
        Err(_) => false,
    }
}

fn wait_dead(pid: i32, max: Duration) -> bool {
    let end = Instant::now() + max;
    while Instant::now() < end {
        if !alive(pid) {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    !alive(pid)
}

fn read_pid(path: &Path, max: Duration) -> i32 {
    let end = Instant::now() + max;
    loop {
        if let Ok(raw) = std::fs::read_to_string(path)
            && let Ok(pid) = raw.trim().parse()
        {
            return pid;
        }
        assert!(Instant::now() < end, "no pid in {}", path.display());
        thread::sleep(Duration::from_millis(5));
    }
}

struct Fixture {
    dir: TempDir,
    log: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let log = dir.path().join(".autobuild/hooks/h.log");
        Self { dir, log }
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn spec<'a>(&'a self, command: &'a str) -> HookCommandSpec<'a> {
        HookCommandSpec {
            child: None,
            hook: "h",
            command,
            repo_root: self.dir.path(),
            log_path: &self.log,
            event: "build.merged",
            term_grace: GRACE,
        }
    }
}

fn run_in_thread(
    fx: &Fixture,
    command: String,
    input: Vec<u8>,
    timeout: Duration,
    stop: StopToken,
) -> thread::JoinHandle<HookOutcome> {
    run_in_thread_fenced(fx, command, input, timeout, stop, Arc::default())
}

fn run_in_thread_fenced(
    fx: &Fixture,
    command: String,
    input: Vec<u8>,
    timeout: Duration,
    stop: StopToken,
    fence: Arc<AtomicBool>,
) -> thread::JoinHandle<HookOutcome> {
    let root = fx.root().to_path_buf();
    let log = fx.log.clone();
    thread::spawn(move || {
        let spec = HookCommandSpec {
            child: None,
            hook: "h",
            command: &command,
            repo_root: &root,
            log_path: &log,
            event: "build.merged",
            term_grace: GRACE,
        };
        run_hook_command(&spec, &input, Instant::now() + timeout, &stop, &fence)
    })
}

fn join_within<T>(handle: thread::JoinHandle<T>, start: Instant, max: Duration) -> T {
    while !handle.is_finished() {
        assert!(
            start.elapsed() < max,
            "the call did not return within {max:?}"
        );
        thread::sleep(Duration::from_millis(5));
    }
    handle.join().unwrap()
}

/// The pipe inode a process holds on fd 0.
fn stdin_pipe(pid: i32) -> String {
    std::fs::read_link(format!("/proc/{pid}/fd/0"))
        .unwrap()
        .display()
        .to_string()
}

/// Whether any of our own fds is `link` (e.g. `pipe:[123]`).
fn we_hold(link: &str) -> bool {
    std::fs::read_dir("/proc/self/fd").unwrap().any(|e| {
        std::fs::read_link(e.unwrap().path())
            .map(|l| l.display().to_string() == link)
            .unwrap_or(false)
    })
}

#[test]
fn success_feeds_stdin_env_and_cwd() {
    let fx = Fixture::new();
    let cmd = "cat > in.json; env > env.txt; pwd > pwd.txt";
    let out = run_hook_command(
        &fx.spec(cmd),
        b"{\"v\":1}\n",
        Instant::now() + Duration::from_secs(10),
        &StopToken::new(),
        &AtomicBool::new(false),
    );
    assert_eq!(out, HookOutcome::Success);
    assert_eq!(
        std::fs::read_to_string(fx.root().join("in.json")).unwrap(),
        "{\"v\":1}\n"
    );
    let env = std::fs::read_to_string(fx.root().join("env.txt")).unwrap();
    assert!(env.lines().any(|l| l == "AB_HOOK=h"), "{env}");
    assert!(env.lines().any(|l| l == "AB_EVENT=build.merged"), "{env}");
    assert!(
        env.lines()
            .any(|l| l == format!("AB_REPO_ROOT={}", fx.root().display())),
        "{env}"
    );
    for key in STRIPPED_ENV {
        assert!(
            !env.lines().any(|l| l.starts_with(&format!("{key}="))),
            "{key} leaked"
        );
    }
    let pwd = std::fs::read_to_string(fx.root().join("pwd.txt")).unwrap();
    assert_eq!(
        Path::new(pwd.trim()).canonicalize().unwrap(),
        fx.root().canonicalize().unwrap()
    );
}

#[test]
fn identity_env_is_stripped_and_hook_env_added() {
    let fx = Fixture::new();
    let mut cmd = Command::new("sh");
    configure_env(&mut cmd, &fx.spec("true"));
    let envs: BTreeMap<String, Option<String>> = cmd
        .get_envs()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.map(OsStr::to_string_lossy).map(|s| s.into_owned()),
            )
        })
        .collect();
    for key in STRIPPED_ENV {
        assert_eq!(envs.get(*key), Some(&None), "{key} is removed");
    }
    assert_eq!(envs["AB_HOOK"].as_deref(), Some("h"));
    assert_eq!(envs["AB_EVENT"].as_deref(), Some("build.merged"));
}

#[test]
fn non_zero_exit_fails_with_the_log_tail() {
    let fx = Fixture::new();
    std::fs::create_dir_all(fx.log.parent().unwrap()).unwrap();
    std::fs::write(&fx.log, "earlier run output\n").unwrap();
    let out = run_hook_command(
        &fx.spec("echo out-line; echo boom >&2; exit 3"),
        b"",
        Instant::now() + Duration::from_secs(10),
        &StopToken::new(),
        &AtomicBool::new(false),
    );
    let HookOutcome::Failed { reason, tail } = out else {
        panic!("{out:?}");
    };
    assert_eq!(reason, "exit 3");
    assert!(tail.contains("boom") && tail.contains("out-line"), "{tail}");
    assert!(
        !tail.contains("earlier"),
        "tail covers this run only: {tail}"
    );
}

#[test]
fn oversized_log_is_truncated_at_delivery_start() {
    let fx = Fixture::new();
    std::fs::create_dir_all(fx.log.parent().unwrap()).unwrap();
    std::fs::write(&fx.log, vec![b'x'; (HOOK_LOG_MAX_BYTES + 1) as usize]).unwrap();
    let out = run_hook_command(
        &fx.spec("echo fresh"),
        b"",
        Instant::now() + Duration::from_secs(10),
        &StopToken::new(),
        &AtomicBool::new(false),
    );
    assert_eq!(out, HookOutcome::Success);
    assert_eq!(std::fs::read_to_string(&fx.log).unwrap(), "fresh\n");
}

#[test]
fn spawn_error_fails() {
    let fx = Fixture::new();
    let spec = HookCommandSpec {
        repo_root: Path::new("/nonexistent/dir/for/hook"),
        ..fx.spec("true")
    };
    let out = run_hook_command(
        &spec,
        b"",
        Instant::now() + Duration::from_secs(5),
        &StopToken::new(),
        &AtomicBool::new(false),
    );
    assert!(
        matches!(&out, HookOutcome::Failed { reason, .. } if reason.starts_with("spawn failed")),
        "{out:?}"
    );
}

#[test]
fn timeout_kills_grandchildren() {
    let fx = Fixture::new();
    let guard = PidGuard::default();
    let start = Instant::now();
    let h = run_in_thread(
        &fx,
        "sleep 1000 & echo $! > grandchild; sleep 1000".to_string(),
        Vec::new(),
        STARTUP_TIMEOUT,
        StopToken::new(),
    );
    let gc = read_pid(&fx.root().join("grandchild"), STARTUP_TIMEOUT);
    guard.record(gc);
    let out = join_within(h, start, STARTUP_TIMEOUT + GRACE + SLACK);
    assert!(
        matches!(&out, HookOutcome::Failed { reason, .. } if reason == "timed out"),
        "{out:?}"
    );
    assert!(
        wait_dead(gc, Duration::from_secs(5)),
        "grandchild {gc} survived"
    );
}

#[test]
fn command_that_never_reads_a_large_input_times_out() {
    let fx = Fixture::new();
    let start = Instant::now();
    // No reader: the 64 KiB pipe fills at once whatever the shell's startup time, so the input
    // write blocks until the timeout. The leader is not checked here: `term_kill_and_reap` reaps
    // it before the call returns, and the group kill on timeout is covered by
    // `timeout_kills_grandchildren`. (Recording its pid raced `sh -l` startup under load, #1680.)
    let h = run_in_thread(
        &fx,
        "sleep 1000".to_string(),
        vec![b'x'; 1024 * 1024],
        Duration::from_secs(1),
        StopToken::new(),
    );
    let out = join_within(h, start, Duration::from_secs(1) + GRACE + SLACK);
    assert!(
        matches!(&out, HookOutcome::Failed { reason, .. } if reason == "timed out"),
        "{out:?}"
    );
}

fn escaped_descendant_case(leader_tail: &str, timeout: Duration, expect_success: bool) {
    let fx = Fixture::new();
    let guard = PidGuard::default();
    let start = Instant::now();
    let cmd = format!("setsid sh -c 'echo $$ > desc; exec sleep 1000' 0<&0 & {leader_tail}");
    let h = run_in_thread(&fx, cmd, vec![b'x'; 1024 * 1024], timeout, StopToken::new());
    // Recorded before the join, so the escaped `sleep 1000` is reaped even if the join fails.
    let desc = read_pid(&fx.root().join("desc"), timeout);
    guard.record(desc);
    let out = join_within(h, start, timeout + GRACE + SLACK);
    if expect_success {
        assert_eq!(out, HookOutcome::Success);
    } else {
        assert!(
            matches!(&out, HookOutcome::Failed { reason, .. } if reason == "timed out"),
            "{out:?}"
        );
    }
    // The escaped descendant still holds the stdin pipe, but its write end is closed in this
    // process: no fd of ours refers to that pipe any more.
    assert!(alive(desc), "the setsid descendant escaped the group");
    let pipe = stdin_pipe(desc);
    assert!(pipe.starts_with("pipe:"), "{pipe}");
    assert!(!we_hold(&pipe), "the stdin write end leaked");
}

#[test]
fn escaped_descendant_holding_stdin_does_not_block_exit_zero() {
    // The leader exits only once the descendant has recorded its pid (after `setsid`), so it has
    // left the group before the group is killed.
    escaped_descendant_case(
        "until [ -s desc ]; do sleep 0.05; done; exit 0",
        Duration::from_secs(10),
        true,
    );
}

#[test]
fn escaped_descendant_holding_stdin_does_not_block_the_timeout() {
    escaped_descendant_case("sleep 1000", STARTUP_TIMEOUT, false);
}

#[test]
fn stop_mid_run_cancels_and_kills_the_group() {
    let fx = Fixture::new();
    let stop = StopToken::new();
    let h = run_in_thread(
        &fx,
        "echo $$ > leader; sleep 1000 & sleep 1000".to_string(),
        Vec::new(),
        Duration::from_secs(60),
        stop.clone(),
    );
    let leader = read_pid(&fx.root().join("leader"), Duration::from_secs(5));
    let start = Instant::now();
    stop.request_stop(None);
    let out = join_within(h, start, Duration::from_millis(50) + GRACE + SLACK);
    assert_eq!(out, HookOutcome::Cancelled);
    assert!(wait_dead(leader, Duration::from_secs(5)));
}

#[test]
fn fence_mid_run_kills_the_group_without_a_stop() {
    let fx = Fixture::new();
    let guard = PidGuard::default();
    let stop = StopToken::new();
    let fence = Arc::new(AtomicBool::new(false));
    let h = run_in_thread_fenced(
        &fx,
        "echo $$ > leader; sleep 1000 & echo $! > grandchild; sleep 1000".to_string(),
        Vec::new(),
        Duration::from_secs(60),
        stop.clone(),
        fence.clone(),
    );
    let leader = read_pid(&fx.root().join("leader"), Duration::from_secs(5));
    let gc = read_pid(&fx.root().join("grandchild"), Duration::from_secs(5));
    guard.record(gc);
    let start = Instant::now();
    fence.store(true, Ordering::SeqCst);
    let out = join_within(h, start, Duration::from_millis(50) + GRACE + SLACK);
    assert_eq!(out, HookOutcome::Fenced);
    assert!(!stop.is_set(), "the fence alone ended the run");
    assert!(wait_dead(leader, Duration::from_secs(5)));
    assert!(
        wait_dead(gc, Duration::from_secs(5)),
        "grandchild {gc} survived"
    );
}

#[test]
fn fence_set_before_the_run_spawns_nothing() {
    let fx = Fixture::new();
    let out = run_hook_command(
        &fx.spec("touch ran"),
        b"",
        Instant::now() + Duration::from_secs(10),
        &StopToken::new(),
        &AtomicBool::new(true),
    );
    assert_eq!(out, HookOutcome::Fenced);
    assert!(!fx.root().join("ran").exists());
}

#[test]
fn stop_with_a_hard_deadline_caps_the_grace() {
    let fx = Fixture::new();
    let stop = StopToken::new();
    // The leader ignores TERM, so only the KILL after the (capped) grace ends it.
    let h = run_in_thread(
        &fx,
        "trap '' TERM; echo $$ > leader; while :; do sleep 0.05; done".to_string(),
        Vec::new(),
        Duration::from_secs(60),
        stop.clone(),
    );
    let leader = read_pid(&fx.root().join("leader"), Duration::from_secs(5));
    let start = Instant::now();
    stop.request_stop(Some(Instant::now() + Duration::from_millis(100)));
    let out = join_within(h, start, Duration::from_millis(100) + SLACK);
    assert_eq!(out, HookOutcome::Cancelled);
    assert!(
        start.elapsed() < GRACE,
        "grace was capped by the hard deadline"
    );
    assert!(wait_dead(leader, Duration::from_secs(5)));
}
