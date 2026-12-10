#![cfg(target_os = "linux")]
//! T-72: every Git child of a locked local merge inherits the parent worktree lock.
//!
//! A `git` shim first on `PATH` records, for every Git process the merge spawns, whether the lock
//! file is among its open fds, then execs the real Git with the **original** argv (so the
//! gc/maintenance/fsmonitor `-c` policy is still exercised). This is its own test binary with a
//! single test, so mutating `PATH` cannot race another test.

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use autobuild::git::merge_branch_locally_with_lock;
use autobuild::worktree_lock::WorktreeLock;

const VARS: [&str; 4] = ["PATH", "AB_AUDIT_LOG", "AB_AUDIT_LOCK", "AB_REAL_GIT"];

/// Restores the audited environment variables on drop, including on panic.
struct EnvGuard(Vec<(&'static str, Option<OsString>)>);

impl EnvGuard {
    fn capture() -> Self {
        Self(VARS.iter().map(|k| (*k, std::env::var_os(k))).collect())
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, v) in &self.0 {
            // SAFETY: this binary has a single test; no other thread reads the environment.
            unsafe {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
    }
}

/// The first executable `git` on `PATH`, resolved before `PATH` is changed.
fn real_git() -> PathBuf {
    let path = std::env::var_os("PATH").expect("PATH");
    std::env::split_paths(&path)
        .map(|d| d.join("git"))
        .find(|p| fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
        .expect("git on PATH")
}

fn git(git_bin: &Path, dir: &Path, args: &[&str]) {
    let out = Command::new(git_bin)
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn commit_file(g: &Path, dir: &Path, name: &str, body: &str) {
    fs::write(dir.join(name), body).unwrap();
    git(g, dir, &["add", name]);
    git(g, dir, &["commit", "-q", "-m", name]);
}

#[test]
fn every_locked_local_merge_child_inherits_the_lock() {
    let g = real_git();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    git(&g, &root, &["init", "-q", "-b", "main-v2"]);
    git(&g, &root, &["config", "user.name", "Audit"]);
    git(&g, &root, &["config", "user.email", "audit@example.com"]);
    commit_file(&g, &root, "shared.txt", "base\n");

    // Source branches, all from main-v2.
    for (branch, file, body) in [
        ("fa", "fa.txt", "a\n"),
        ("fb", "fb.txt", "b\n"),
        ("fc", "shared.txt", "fc edit\n"),
    ] {
        git(&g, &root, &["switch", "-q", "-c", branch, "main-v2"]);
        commit_file(&g, &root, file, body);
    }
    git(&g, &root, &["switch", "-q", "main-v2"]);
    git(&g, &root, &["branch", "rel"]);

    // `lp` in a linked worktree with its own commits (non-ff for fb, conflicting for fc).
    let lp = root.join(".autobuild/worktrees/lp");
    git(
        &g,
        &root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "lp",
            lp.to_str().unwrap(),
            "main-v2",
        ],
    );
    commit_file(&g, &lp, "p.txt", "p\n");
    commit_file(&g, &lp, "shared.txt", "lp edit\n");

    // `st` registered in a worktree whose directory has vanished (prunable).
    let st = root.join(".autobuild/worktrees/st");
    git(
        &g,
        &root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "st",
            st.to_str().unwrap(),
            "main-v2",
        ],
    );
    fs::remove_dir_all(&st).unwrap();

    let aux = tempfile::tempdir().unwrap();
    let lock = WorktreeLock::try_acquire_path(&aux.path().join("parent.lock"))
        .unwrap()
        .expect("fresh lock");
    let lock_path = lock.path().canonicalize().unwrap();
    let log = aux.path().join("audit.log");
    let shim_dir = aux.path().join("bin");
    fs::create_dir_all(&shim_dir).unwrap();
    let shim = shim_dir.join("git");
    fs::write(
        &shim,
        "#!/bin/sh\n\
         sub=$(while [ \"$1\" = -c ]; do shift 2; done; printf '%s' \"$*\")\n\
         fd=no\n\
         for f in /proc/$$/fd/*; do [ \"$(readlink \"$f\")\" = \"$AB_AUDIT_LOCK\" ] && fd=yes; done\n\
         printf '%s %s | raw: %s\\n' \"$fd\" \"$sub\" \"$*\" >> \"$AB_AUDIT_LOG\"\n\
         exec \"$AB_REAL_GIT\" \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();

    let results = {
        let _env = EnvGuard::capture();
        let orig_path = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![shim_dir.clone()];
        paths.extend(std::env::split_paths(&orig_path));
        // SAFETY: this binary has a single test; no other thread reads the environment.
        unsafe {
            std::env::set_var("PATH", std::env::join_paths(paths).unwrap());
            std::env::set_var("AB_AUDIT_LOG", &log);
            std::env::set_var("AB_AUDIT_LOCK", &lock_path);
            std::env::set_var("AB_REAL_GIT", &g);
        }
        // Temporary merge worktrees go outside the checkout, as in production.
        let temp_root = tmp.path().join("merge-tmp");
        let m = |target: &str, source: &str| {
            merge_branch_locally_with_lock(&root, target, source, "Merge", Some(&lock), &|| {
                Ok(temp_root.clone())
            })
        };
        vec![
            ("a: root checkout", m("main-v2", "fa")),
            ("b: linked worktree, non-ff", m("lp", "fb")),
            ("c: temp worktree", m("rel", "fa")),
            ("d: conflict + abort", m("lp", "fc")),
            ("e: prunable worktree", m("st", "fa")),
        ]
    };

    for (case, res) in &results {
        let expect_ok = !case.starts_with("d:");
        assert_eq!(res.is_ok(), expect_ok, "{case}: {res:?}");
    }
    let d = results[3].1.as_ref().unwrap_err();
    assert!(format!("{d:#}").contains("aborted cleanly"), "{d:#}");

    let text = fs::read_to_string(&log).unwrap();
    assert!(!text.is_empty());
    for line in text.lines() {
        assert!(
            line.starts_with("yes "),
            "a Git child without the lock: {line}\n{text}"
        );
        assert!(
            !line.contains("core.sshCommand"),
            "no hidden sshCommand probe: {line}"
        );
        if !line.contains("| raw: config") {
            assert!(
                line.contains("gc.auto=0")
                    && line.contains("maintenance.auto=false")
                    && line.contains("core.fsmonitor=false"),
                "auto children disabled: {line}"
            );
        }
    }
    let subs: Vec<&str> = text
        .lines()
        .map(|l| {
            l.split(" | raw: ")
                .next()
                .unwrap()
                .trim_start_matches("yes ")
        })
        .collect();
    for needle in [
        "show-ref",
        "rev-parse",
        "status",
        "worktree list",
        "worktree add",
        "worktree remove",
        "worktree prune",
        "merge --no-edit",
        "merge --abort",
    ] {
        assert!(
            subs.iter().any(|s| s.starts_with(needle)),
            "no `{needle}` child audited:\n{text}"
        );
    }
    // The audit leaves the caller holding its own fd.
    assert!(
        WorktreeLock::try_acquire_path(&lock_path)
            .unwrap()
            .is_none()
    );
}
