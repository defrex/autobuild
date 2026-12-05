#![cfg(unix)]
//! T-63 review #1526: a stop raised while the finalizer's target refresh is inside a post-fetch
//! ref-resolution (`rev-parse`) or ancestry (`merge-base`) probe must leave `refresh_state`
//! pending with `last_error` untouched, kill the probe's process group, and let the next
//! executor complete the refresh.
//!
//! The probes are paused with a `git` shim placed first on `PATH`. Changing `PATH` is
//! process-wide, so this binary holds exactly one `#[test]`; it sets `PATH` before spawning
//! anything and runs its cases sequentially.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;

use autobuild::board::Board;
use autobuild::board::finalize::{
    ApprovalContext, BuildFinalization, FinalizeCommit, FinalizeSource, ShaKind,
};
use autobuild::config::board_db_path;
use autobuild::finalize::{CliGate, FinalizeCtx, FinalizeEnv, RunStatus, run_finalization};
use autobuild::service::Service;

const LOCAL_TOML: &str = "base_branch = \"main\"\n[verify]\ncommands = [\"true\"]\n";

fn git(dir: &Path, args: &[&str]) -> String {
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

fn board(root: &Path) -> Board {
    Board::open_and_init(&board_db_path(root)).unwrap()
}

fn journal(root: &Path) -> BuildFinalization {
    let b = board(root);
    let build = b.get_build_by_slug("feat").unwrap().unwrap();
    b.get_build_finalization(&build.id).unwrap().unwrap()
}

/// Dead = gone or a zombie (an orphan zombie is reaped by init shortly).
fn pid_dead(pid: i32) -> bool {
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat
            .rsplit_once(')')
            .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z')),
        // SAFETY: signal 0 only probes existence.
        Err(_) => unsafe { libc::kill(pid, 0) != 0 },
    }
}

fn wait_until(within: Duration, mut f: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if f() {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    f()
}

/// The `git` shim: when `<ctl>/pause` holds a pattern contained in the argument list, record
/// the shim pid and a descendant `sleep` pid in `<ctl>/pids` and hang; otherwise exec real Git.
struct Shim {
    _dir: TempDir,
    bin: PathBuf,
    ctl: PathBuf,
}

impl Shim {
    fn install() -> Self {
        let real = String::from_utf8(
            Command::new("sh")
                .args(["-c", "command -v git"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();
        assert!(Path::new(&real).is_absolute(), "real git: {real:?}");
        let dir = TempDir::new().unwrap();
        let bin = dir.path().join("bin");
        let ctl = dir.path().join("ctl");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&ctl).unwrap();
        let shim = bin.join("git");
        fs::write(
            &shim,
            format!(
                r#"#!/bin/sh
pat=$(cat "{ctl}/pause" 2>/dev/null)
if [ -n "$pat" ]; then
  case "$*" in
    *"$pat"*)
      sleep 60 &
      printf '%s\n%s\n' "$$" "$!" >> "{ctl}/pids"
      wait
      exit 1
      ;;
  esac
fi
exec "{real}" "$@"
"#,
                ctl = ctl.display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
        Self {
            _dir: dir,
            bin,
            ctl,
        }
    }

    fn pause_on(&self, pattern: &str) {
        let _ = fs::remove_file(self.ctl.join("pids"));
        fs::write(self.ctl.join("pause"), pattern).unwrap();
    }

    fn release(&self) {
        let _ = fs::remove_file(self.ctl.join("pause"));
    }

    fn pids(&self) -> Vec<i32> {
        fs::read_to_string(self.ctl.join("pids"))
            .unwrap_or_default()
            .split_whitespace()
            .filter_map(|p| p.parse().ok())
            .collect()
    }
}

struct Fx {
    _tmp: TempDir,
    _aux: TempDir,
    root: PathBuf,
    local_before: String,
    tip: String,
}

/// `root` on `main` with a bare `origin`; build `feat` merged remotely (journal committed,
/// `refresh_state = pending`) while `origin/main` moved one commit ahead of local `main`.
fn fixture() -> Fx {
    let tmp = TempDir::new().unwrap();
    let aux = TempDir::new().unwrap();
    let root = tmp.path().to_path_buf();
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["config", "user.name", "T"]);
    git(&root, &["config", "user.email", "t@t"]);
    fs::write(
        root.join(".gitignore"),
        ".autobuild/\n.agents/\n.claude/\nautobuild.toml\n",
    )
    .unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "init"]);
    let bare = aux.path().join("origin.git");
    git(
        aux.path(),
        &[
            "clone",
            "-q",
            "--bare",
            root.to_str().unwrap(),
            "origin.git",
        ],
    );
    git(&root, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(&root, &["fetch", "-q", "origin"]);
    let pusher = aux.path().join("pusher");
    git(
        aux.path(),
        &["clone", "-q", bare.to_str().unwrap(), "pusher"],
    );
    fs::write(root.join("autobuild.toml"), LOCAL_TOML).unwrap();
    let d = Service::for_repo(root.clone(), "director".into(), None).unwrap();
    d.init(false).unwrap();
    let t = d.ticket_create("Feature", "Body", "ready", None).unwrap();
    d.build_start(&t.id, Some("feat"), None).unwrap();

    git(
        &pusher,
        &[
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "landed",
        ],
    );
    git(&pusher, &["push", "-q", "origin", "main"]);
    let tip = git(&pusher, &["rev-parse", "HEAD"]);
    let local_before = git(&root, &["rev-parse", "main"]);
    assert_ne!(tip, local_before);

    let mut b = board(&root);
    let build = b.get_build_by_slug("feat").unwrap().unwrap();
    let commit = FinalizeCommit {
        build_id: build.id.clone(),
        source: FinalizeSource::MergeComplete,
        actor: "director".into(),
        summary: "Merged upstream".into(),
        merged_sha: Some(tip.clone()),
        sha_kind: ShaKind::ForgeMergeCommit,
        approved_sha: None,
        pr_backed: false,
        pr_number: None,
        merged_by: None,
        ticket_external: false,
        refresh_eligible: true,
        approval: ApprovalContext::default(),
    };
    b.commit_build_finalization(None, &commit).unwrap();
    assert_eq!(journal(&root).refresh_state, "pending");
    Fx {
        _tmp: tmp,
        _aux: aux,
        root,
        local_before,
        tip,
    }
}

fn run_exec(root: &Path, stop: Option<Arc<AtomicBool>>) -> autobuild::finalize::FinalizeOutcome {
    let cfg = autobuild::config::Config::load(root).unwrap();
    let gate = CliGate;
    let mut ctx = FinalizeCtx::cli(&gate);
    ctx.stop = stop;
    run_finalization(
        &mut board(root),
        FinalizeEnv {
            repo_root: root,
            config: &cfg,
        },
        "feat",
        &ctx,
    )
    .unwrap()
}

/// Pause the refresh at the probe matching `pattern`, stop the executor there, then resume.
fn stop_during_probe(shim: &Shim, pattern: &str) {
    let fx = fixture();
    let root = fx.root.clone();
    let last_error_before = journal(&root).last_error;
    shim.pause_on(pattern);

    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let r = root.clone();
    let exec = thread::spawn(move || run_exec(&r, Some(flag)));
    assert!(
        wait_until(Duration::from_secs(30), || shim.pids().len() >= 2),
        "[{pattern}] barrier: the refresh entered the paused probe"
    );
    let probe_pids = shim.pids();
    let started = Instant::now();
    stop.store(true, Ordering::SeqCst);
    let out = exec.join().unwrap();
    let took = started.elapsed();
    shim.release();

    assert!(took < Duration::from_secs(4), "[{pattern}] took {took:?}");
    assert_eq!(out.status, RunStatus::Interrupted, "[{pattern}] {out:?}");
    assert!(!out.finalization_complete, "[{pattern}]");
    for p in probe_pids {
        assert!(
            wait_until(Duration::from_secs(5), || pid_dead(p)),
            "[{pattern}] probe pid {p} survived"
        );
    }
    let j = journal(&root);
    assert_eq!(j.refresh_state, "pending", "[{pattern}] {j:?}");
    assert_eq!(j.last_error, last_error_before, "[{pattern}] {j:?}");
    assert!(j.completed_at.is_none(), "[{pattern}]");
    assert_eq!(
        git(&root, &["rev-parse", "main"]),
        fx.local_before,
        "[{pattern}] the cancelled refresh never moved local main"
    );

    // A subsequent executor completes the refresh.
    let out = run_exec(&root, None);
    assert_eq!(out.status, RunStatus::Completed, "[{pattern}] {out:?}");
    let j = journal(&root);
    assert_eq!(j.refresh_state, "done", "[{pattern}] {j:?}");
    assert_eq!(j.last_error, last_error_before, "[{pattern}] {j:?}");
    assert!(j.completed_at.is_some(), "[{pattern}]");
    assert_eq!(git(&root, &["rev-parse", "main"]), fx.tip, "[{pattern}]");
}

#[test]
fn refresh_stopped_during_post_fetch_probes_stays_pending() {
    let shim = Shim::install();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut dirs = vec![shim.bin.clone()];
    dirs.extend(std::env::split_paths(&path));
    // SAFETY: the only test in this binary; nothing else runs or reads the environment yet.
    unsafe { std::env::set_var("PATH", std::env::join_paths(dirs).unwrap()) };

    // Post-fetch local ref resolution.
    stop_during_probe(&shim, "rev-parse --verify --quiet refs/heads/main^{commit}");
    // Ancestry check (the first `merge-base --is-ancestor`).
    stop_during_probe(&shim, "merge-base --is-ancestor");
}
