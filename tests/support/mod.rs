//! Shared helpers for integration tests that spawn `ab` (or other) subprocesses.
//!
//! Tests frequently run inside a live Autobuild specialist turn whose environment carries
//! `AB_REPO_ROOT`, `AB_BUILD`, `AB_ACTOR`, `AB_ROLE`, `AB_TURN_ID`, ... for the *real* repository.
//! Every subprocess a test spawns must start from a sanitized baseline with **all** inherited
//! `AB_*` variables removed and (for `ab`) be pinned explicitly to the test's temp repository, or
//! it can resolve and write to the live board. External agent harness variables (e.g.
//! `CLAUDECODE`) are removed too, so `ab msg post` keeps defaulting to `user` under test.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[cfg(target_os = "linux")]
pub mod pty;

/// True for an environment key a sanitized test subprocess must never inherit: every `AB_*` key,
/// plus every external agent harness detector (`autobuild::service::EXTERNAL_AGENT_ENV_DETECTORS`,
/// e.g. `CLAUDECODE`) so a test run from inside an agent harness still posts as `user` by default.
pub fn is_sanitized_env_key(key: &OsStr) -> bool {
    let key = key.to_string_lossy();
    key.starts_with("AB_")
        || key == "AI_AGENT"
        || autobuild::service::EXTERNAL_AGENT_ENV_DETECTORS
            .iter()
            .any(|(var, _)| *var == key)
}

/// Builds a `Command` for `program` whose environment is `parent_env` minus every `AB_*` key and
/// every external agent harness detector key ([`is_sanitized_env_key`]).
///
/// The environment is cleared and rebuilt explicitly so no inherited `AB_*` value can survive,
/// whatever its name.
pub fn sanitized_command_from_env<I, K, V>(program: impl AsRef<OsStr>, parent_env: I) -> Command
where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<OsStr>,
    V: AsRef<OsStr>,
{
    let mut cmd = Command::new(program);
    cmd.env_clear();
    for (k, v) in parent_env {
        if is_sanitized_env_key(k.as_ref()) {
            continue;
        }
        cmd.env(k, v);
    }
    cmd
}

/// [`sanitized_command_from_env`] using the current process environment.
pub fn sanitized_command(program: impl AsRef<OsStr>) -> Command {
    sanitized_command_from_env(program, std::env::vars_os())
}

/// Builds an `ab` command with all inherited `AB_*` removed from `parent_env`, `current_dir` set
/// to `repo_root`, and `AB_REPO_ROOT` pinned explicitly to the canonical `repo_root` (matching
/// what `ab` would resolve from Git on its own). `AB_NO_UPDATE_CHECK=1` disables the update
/// checker.
pub fn ab_command_from_env<I, K, V>(bin: &Path, repo_root: &Path, parent_env: I) -> Command
where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<OsStr>,
    V: AsRef<OsStr>,
{
    let canonical = std::fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let mut cmd = sanitized_command_from_env(bin, parent_env);
    cmd.current_dir(&canonical).env("AB_REPO_ROOT", &canonical);
    // Spawned `ab` never polls GitHub Releases or touches the user's update cache.
    cmd.env("AB_NO_UPDATE_CHECK", "1");
    // Build worktrees land under the test's temp repository, never the user's real
    // `~/.local/state` (runtime.md §3). Tests that need a root truly outside the checkout
    // override this with a later `.env("XDG_STATE_HOME", ..)`.
    cmd.env("XDG_STATE_HOME", test_state_home(repo_root));
    cmd
}

/// The `XDG_STATE_HOME` tests use for `repo_root`: `<canonical repo_root>/.autobuild/test-state`,
/// inside the test's temp directory so it is cleaned up with it and never touches the user's
/// real state home.
pub fn test_state_home(repo_root: &Path) -> PathBuf {
    std::fs::canonicalize(repo_root)
        .unwrap_or_else(|_| repo_root.to_path_buf())
        .join(".autobuild")
        .join("test-state")
}

/// [`autobuild::service::Service::for_repo`] pinned to [`test_state_home`], so in-process
/// `build_start` / `merge_approve` place worktrees under the test's temp repository.
pub fn service_for_repo(
    repo_root: PathBuf,
    actor: String,
    build_context: Option<String>,
) -> anyhow::Result<autobuild::service::Service> {
    let state_home = test_state_home(&repo_root);
    Ok(
        autobuild::service::Service::for_repo(repo_root, actor, build_context)?
            .with_state_home(state_home),
    )
}

/// [`ab_command_from_env`] using the current process environment.
pub fn ab_command(bin: &Path, repo_root: &Path) -> Command {
    ab_command_from_env(bin, repo_root, std::env::vars_os())
}

/// Returns the current process environment with `overrides` applied, simulating a hostile parent
/// (e.g. a stale specialist turn) for regression tests.
pub fn env_with_overrides(overrides: &[(&str, &OsStr)]) -> Vec<(OsString, OsString)> {
    let mut env: Vec<(OsString, OsString)> = std::env::vars_os()
        .filter(|(k, _)| {
            !overrides
                .iter()
                .any(|(ok, _)| OsStr::new(ok) == k.as_os_str())
        })
        .collect();
    for (k, v) in overrides {
        env.push((OsString::from(k), v.to_os_string()));
    }
    env
}

/// A fake Autobuild turn environment rooted at `live_root`, as a specialist turn would export it.
/// Regression tests apply it on top of a sanitized baseline to reproduce an inherited-env leak.
pub fn turn_env(live_root: &Path, slug: &str) -> Vec<(OsString, OsString)> {
    [
        ("AB_REPO_ROOT", live_root.as_os_str().to_os_string()),
        ("AB_ACTOR", OsString::from(format!("planner:{slug}"))),
        ("AB_ROLE", OsString::from("planner")),
        ("AB_TURN_ID", OsString::from(format!("trn_{slug}"))),
        ("AB_BUILD", OsString::from(slug)),
        ("AB_BUILD_BRANCH", OsString::from(format!("ab/{slug}"))),
        ("AB_TARGET_BRANCH", OsString::from("main")),
        ("AB_SOME_FUTURE_VAR", OsString::from("leak")),
    ]
    .into_iter()
    .map(|(k, v)| (OsString::from(k), v))
    .collect()
}

/// Builds an `ab` command that deliberately reproduces an inherited-env leak: a sanitized baseline
/// with `inherited` re-applied and `cwd` set, **without** pinning `AB_REPO_ROOT` to `cwd`.
pub fn leaky_ab_command(bin: &Path, cwd: &Path, inherited: &[(OsString, OsString)]) -> Command {
    let mut cmd = sanitized_command(bin);
    cmd.current_dir(cwd);
    for (k, v) in inherited {
        cmd.env(k, v);
    }
    cmd
}

/// One filesystem entry recorded by [`snapshot_tree`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    Dir,
    File(Vec<u8>),
    Symlink(PathBuf),
    Other,
}

/// Records every entry beneath `root` (relative paths, `root` itself excluded): directories
/// (including empty ones), regular-file bytes, and symlink targets. Symlinks are never followed.
/// Covers `.git` and `.autobuild` like any other directory.
pub fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, Entry> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Entry>) {
        let entries =
            fs::read_dir(dir).unwrap_or_else(|e| panic!("read_dir {}: {e}", dir.display()));
        for entry in entries {
            let path = entry.expect("dir entry").path();
            let rel = path.strip_prefix(root).unwrap().to_path_buf();
            let meta = fs::symlink_metadata(&path)
                .unwrap_or_else(|e| panic!("symlink_metadata {}: {e}", path.display()));
            let ft = meta.file_type();
            if ft.is_symlink() {
                let target = fs::read_link(&path).expect("read_link");
                out.insert(rel, Entry::Symlink(target));
            } else if ft.is_dir() {
                out.insert(rel, Entry::Dir);
                walk(root, &path, out);
            } else if ft.is_file() {
                let bytes =
                    fs::read(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
                out.insert(rel, Entry::File(bytes));
            } else {
                out.insert(rel, Entry::Other);
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

/// Human-readable differences between two [`snapshot_tree`] results (empty when identical).
pub fn snapshot_diff(
    before: &BTreeMap<PathBuf, Entry>,
    after: &BTreeMap<PathBuf, Entry>,
) -> Vec<String> {
    let mut diffs = Vec::new();
    for (path, entry) in before {
        match after.get(path) {
            None => diffs.push(format!("removed: {}", path.display())),
            Some(other) if other != entry => diffs.push(format!(
                "changed: {} ({} -> {})",
                path.display(),
                describe_entry(entry),
                describe_entry(other)
            )),
            Some(_) => {}
        }
    }
    for (path, entry) in after {
        if !before.contains_key(path) {
            diffs.push(format!(
                "added: {} ({})",
                path.display(),
                describe_entry(entry)
            ));
        }
    }
    diffs
}

fn describe_entry(entry: &Entry) -> String {
    match entry {
        Entry::Dir => "dir".to_string(),
        Entry::File(bytes) => format!("file, {} bytes", bytes.len()),
        Entry::Symlink(target) => format!("symlink -> {}", target.display()),
        Entry::Other => "other".to_string(),
    }
}

/// Panics with a readable added/removed/changed listing unless `root` still matches `baseline`.
pub fn assert_tree_unchanged(root: &Path, baseline: &BTreeMap<PathBuf, Entry>, context: &str) {
    let diffs = snapshot_diff(baseline, &snapshot_tree(root));
    assert!(
        diffs.is_empty(),
        "{context}: {} changed:\n  {}",
        root.display(),
        diffs.join("\n  ")
    );
}

/// Leading `-c` overrides for fixture `git`: no detached auto-maintenance and no auto-gc.
///
/// Since git 2.29, `git commit` (and `merge`, `fetch`, ...) spawns a detached
/// `git maintenance run --auto` that takes `.git/objects/maintenance.lock` before deciding whether
/// any task is due. That background writer can outlive the command, so a [`snapshot_tree`]
/// baseline may catch the lock and a later [`assert_tree_unchanged`] then reports it removed.
pub const GIT_NO_AUTO_MAINTENANCE: &[&str] = &["-c", "maintenance.auto=false", "-c", "gc.auto=0"];

/// Repo-local config [`init_quiet_git_repo`] persists so every later `git` in the repo (fixture
/// helpers, `ab` children, linked worktrees sharing the common config) stays quiet, whatever the
/// host's global config says.
pub const QUIET_GIT_REPO_CONFIG: &[(&str, &str)] = &[
    ("maintenance.auto", "false"),
    ("gc.auto", "0"),
    ("core.fsmonitor", "false"),
];

/// A sanitized ([`sanitized_command`]) `git` for building fixtures in `dir`:
/// [`GIT_NO_AUTO_MAINTENANCE`] prepended, host global/system config ignored
/// (`GIT_CONFIG_GLOBAL=/dev/null`, `GIT_CONFIG_NOSYSTEM=1`), and inherited repository overrides
/// (`GIT_DIR`, `GIT_WORK_TREE`, `GIT_INDEX_FILE`) removed.
pub fn fixture_git_command(dir: &Path) -> Command {
    let mut cmd = sanitized_command("git");
    cmd.current_dir(dir)
        .args(GIT_NO_AUTO_MAINTENANCE)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    cmd
}

/// Runs `git <args>` via [`fixture_git_command`] in `dir`, panics with stderr on failure, and
/// returns stdout.
pub fn fixture_git(dir: &Path, args: &[&str]) -> String {
    let out = fixture_git_command(dir)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("spawn git {args:?}: {e}"));
    assert!(
        out.status.success(),
        "git {args:?} failed in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// `git init -q -b main` in `dir`, then persists [`QUIET_GIT_REPO_CONFIG`] in the repo's own
/// `.git/config`. Call it before the first commit so no later `git` in the repo spawns detached
/// maintenance that could race a [`snapshot_tree`] baseline.
pub fn init_quiet_git_repo(dir: &Path) {
    fixture_git(dir, &["init", "-q", "-b", "main"]);
    for (key, value) in QUIET_GIT_REPO_CONFIG {
        fixture_git(dir, &["config", "--local", key, value]);
    }
}

/// Writes `body` to `path` with mode 0755 from a child process (`cat` + `chmod`), so this
/// multi-threaded test process never holds a writable fd to a file it later execs. A test thread
/// forking at the same moment could inherit that fd, and the exec would then fail with ETXTBSY
/// ("Text file busy", rust-lang/rust#114554). Use it for every script or binary a test runs.
pub fn write_exec(path: &Path, body: impl AsRef<[u8]>) {
    let mut child = Command::new("sh")
        .args(["-c", "cat > \"$1\" && chmod 755 -- \"$1\"", "_"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("spawn sh to write {}: {e}", path.display()));
    // Taking the handle out and dropping it at the end of this statement closes the pipe, so
    // `cat` sees EOF before `wait`.
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(body.as_ref())
        .unwrap_or_else(|e| panic!("write {} through sh: {e}", path.display()));
    let status = child
        .wait()
        .unwrap_or_else(|e| panic!("wait for sh writing {}: {e}", path.display()));
    assert!(
        status.success(),
        "writing {} failed: {status}",
        path.display()
    );
}

/// Copies `from` to `to` (creating or overwriting it) and sets mode 0755 from a child process
/// (`cp` + `chmod`), for the same ETXTBSY reason as [`write_exec`]. `to` must not be a running
/// executable; to replace one, copy to a fresh path and `fs::rename` it over the target.
pub fn copy_exec(from: &Path, to: &Path) {
    let status = Command::new("sh")
        .args(["-c", "cp -- \"$1\" \"$2\" && chmod 755 -- \"$2\"", "_"])
        .arg(from)
        .arg(to)
        .stdin(Stdio::null())
        .status()
        .unwrap_or_else(|e| {
            panic!(
                "spawn sh to copy {} to {}: {e}",
                from.display(),
                to.display()
            )
        });
    assert!(
        status.success(),
        "copying {} to {} failed: {status}",
        from.display(),
        to.display()
    );
}

/// What a personal setup must leave alone in a repository's Git view: `git status` (all untracked
/// files listed), the staged names, the root `.gitignore` bytes and the local exclude bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitState {
    pub status: String,
    pub cached: String,
    pub gitignore: Option<Vec<u8>>,
    pub exclude: Option<Vec<u8>>,
}

/// [`GitState`] of the repository at `root`.
pub fn git_state(root: &Path) -> GitState {
    GitState {
        status: fixture_git(
            root,
            &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
        ),
        cached: fixture_git(root, &["diff", "--cached", "--name-only", "-z"]),
        gitignore: fs::read(root.join(".gitignore")).ok(),
        exclude: fs::read(root.join(".git/info/exclude")).ok(),
    }
}

/// [`snapshot_tree`] without `.git/` (Git may refresh its own index while it is inspected).
pub fn snapshot_worktree(root: &Path) -> BTreeMap<PathBuf, Entry> {
    snapshot_tree(root)
        .into_iter()
        .filter(|(p, _)| !p.starts_with(".git"))
        .collect()
}

/// Renames `build_id`'s new-form channel `<slug>` to the legacy `build-<slug>` form (ADR 028),
/// rewriting every row that references it, so a test can exercise a pre-ADR-028 build. Mirrors
/// the crate's `#[cfg(test)]` board helper. Returns the legacy channel id.
pub fn rename_build_channel_to_legacy(db: &Path, build_id: &str) -> String {
    let board = autobuild::board::Board::open(db).unwrap();
    let conn = board.conn();
    let old: String = conn
        .query_row(
            "SELECT id FROM channels WHERE kind = 'build' AND build_id = ?1",
            [build_id],
            |r| r.get(0),
        )
        .expect("build channel");
    let legacy = format!("build-{old}");
    conn.pragma_update(None, "foreign_keys", "OFF").unwrap();
    for sql in [
        "UPDATE channels SET id = ?2 WHERE id = ?1",
        "UPDATE build_channels SET channel_id=?2 WHERE channel_id=?1",
        "UPDATE ticket_channels SET channel_id=?2 WHERE channel_id=?1",
        "UPDATE messages SET channel_id = ?2 WHERE channel_id = ?1",
        "UPDATE wakes SET channel_id = ?2 WHERE channel_id = ?1",
        "UPDATE timers SET channel_id = ?2 WHERE channel_id = ?1",
        "UPDATE actor_cursors SET channel_id = ?2 WHERE channel_id = ?1",
    ] {
        conn.execute(sql, rusqlite::params![old, legacy]).unwrap();
    }
    conn.pragma_update(None, "foreign_keys", "ON").unwrap();
    legacy
}

pub fn running_writer(board: &mut autobuild::board::Board, slug: &str, role: &str) -> String {
    let b = board.get_build_by_slug(slug).unwrap().unwrap();
    let j = board
        .enqueue_specialist_job(&b.id, role, None, "link PR", true, true)
        .unwrap();
    assert!(board.mark_specialist_running(&j.id).unwrap());
    j.id
}

/// Back simulated managed CLI environments with the exact live job and turn.
pub fn managed_turn(root: &Path, role: &str, slug: &str, turn: &str) {
    let mut board =
        autobuild::board::Board::open_and_init(&autobuild::config::board_db_path(root)).unwrap();
    let build = board.get_build_by_slug(slug).unwrap().unwrap_or_else(|| {
        board
            .create_build(
                slug,
                None,
                "main",
                &format!("ab/{slug}"),
                root.to_str().unwrap(),
                None,
                10,
            )
            .unwrap()
    });
    let job = board
        .enqueue_specialist_job(&build.id, role, None, "test", false, true)
        .unwrap();
    board
        .start_turn_run(
            Some(turn),
            &format!("{role}:{slug}"),
            Some(&build.id),
            "sh:true",
            None,
            None,
        )
        .unwrap();
    board
        .conn()
        .execute(
            "UPDATE specialist_jobs SET turn_id=?1,status='running' WHERE id=?2",
            rusqlite::params![turn, job.id],
        )
        .unwrap();
}
