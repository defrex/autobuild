//! `ab upgrade` end to end (ADR 030 §1, docs/design/runtime.md "Binary upgrade").
//!
//! Every run is hermetic: inherited `AB_*` removed, `HOME`, `XDG_CACHE_HOME` and
//! `XDG_STATE_HOME` inside the test's temp tree, and `--version` always passed so nothing reaches
//! the network or the update cache.
#![cfg(unix)]

mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn ab_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ab"))
}

/// A temp tree: `home/`, `cache/`, `state/`, `path/` (git + sh), `work/` (no Git), `repo/`.
struct Env {
    tmp: TempDir,
}

impl Env {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let t = tmp.path();
        for d in ["home", "cache", "state", "path", "work", "repo"] {
            fs::create_dir_all(t.join(d)).unwrap();
        }
        for tool in [
            "git", "sh", "env", "cat", "mkdir", "chmod", "ln", "printf", "pwd",
        ] {
            if let Some(p) = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                .map(|d| d.join(tool))
                .find(|p| p.is_file())
            {
                std::os::unix::fs::symlink(p, t.join("path").join(tool)).unwrap();
            }
        }
        let repo = t.join("repo");
        support::init_quiet_git_repo(&repo);
        support::fixture_git(&repo, &["config", "user.name", "T"]);
        support::fixture_git(&repo, &["config", "user.email", "t@example.com"]);
        fs::write(repo.join("README.md"), "# t\n").unwrap();
        support::fixture_git(&repo, &["add", "."]);
        support::fixture_git(&repo, &["commit", "-q", "-m", "init"]);
        Self { tmp }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.tmp.path().join(rel)
    }

    /// `bin` (copied into the tree unless it is the cargo binary) run from `cwd`.
    fn command(&self, bin: &Path, cwd: &Path) -> Command {
        let mut cmd = support::sanitized_command(bin);
        cmd.current_dir(cwd)
            .env("PATH", self.path("path"))
            .env("HOME", self.path("home"))
            .env("XDG_CACHE_HOME", self.path("cache"))
            .env("XDG_STATE_HOME", self.path("state"))
            .env("AB_NO_UPDATE_CHECK", "1")
            .env_remove("HOMEBREW_PREFIX")
            .env_remove("HOMEBREW_CELLAR")
            .env_remove("HOMEBREW_REPOSITORY")
            .env_remove("CARGO_HOME");
        cmd
    }

    fn install_copy(&self, rel: &str) -> PathBuf {
        let dest = self.path(rel);
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        support::copy_exec(&ab_bin(), &dest);
        dest
    }
}

fn json(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout is not JSON ({e}):\n{}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn standalone_dry_run_inside_and_outside_git_mutates_nothing() {
    let env = Env::new();
    let ab = env.install_copy("bin/ab");
    let baseline = support::snapshot_tree(env.tmp.path());
    for cwd in [env.path("work"), env.path("repo")] {
        let out = env
            .command(&ab, &cwd)
            .args(["--json", "upgrade", "--dry-run", "--version", "99.0.0"])
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let r = json(&out);
        assert_eq!(r["outcome"], "planned");
        assert_eq!(r["ok"], true);
        assert_eq!(r["dry_run"], true);
        assert_eq!(r["install"]["kind"], "standalone");
        assert_eq!(r["running_version"], VERSION);
        assert_eq!(r["installed_version"], VERSION);
        assert_eq!(r["target_version"], "99.0.0");
        assert_eq!(r["target_source"], "flag");
        let actions: Vec<String> = r["actions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_str().unwrap().to_string())
            .collect();
        assert!(
            actions[0].starts_with(
                "download https://github.com/defrex/autobuild/releases/download/v99.0.0/autobuild-v99.0.0-"
            ),
            "{actions:?}"
        );
        assert!(
            actions[1].ends_with(
                "https://github.com/defrex/autobuild/releases/download/v99.0.0/SHA256SUMS.txt"
            ),
            "{actions:?}"
        );
        assert!(actions[2].contains("ab-forge-github"), "{actions:?}");

        let out = env
            .command(&ab, &cwd)
            .args(["upgrade", "--dry-run", "--version", "99.0.0"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0));
        let text = stdout(&out);
        assert!(
            text.starts_with("ab upgrade: dry run: nothing was changed\n"),
            "{text}"
        );
        assert!(
            text.contains("install: standalone release binary"),
            "{text}"
        );
        assert!(text.contains("SHA256SUMS.txt"), "{text}");
    }
    support::assert_tree_unchanged(env.tmp.path(), &baseline, "ab upgrade --dry-run");
}

#[test]
fn dev_build_is_manual_and_dry_run_exits_zero() {
    let env = Env::new();
    let out = env
        .command(&ab_bin(), &env.path("work"))
        .args(["--json", "upgrade", "--dry-run", "--version", "99.0.0"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let r = json(&out);
    assert_eq!(r["outcome"], "manual_required");
    assert_eq!(r["install"]["kind"], "manual");
    assert_eq!(
        r["manual_command"],
        "cargo build (or `cargo install --locked --path .`)"
    );
    assert!(
        r["reason"]
            .as_str()
            .unwrap()
            .contains("development build in a Cargo target directory")
    );
    // A real run that needs a manual upgrade exits 1 and changes nothing.
    let out = env
        .command(&ab_bin(), &env.path("work"))
        .args(["upgrade", "--version", "99.0.0"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(stdout(&out).contains("manual upgrade required"));
}

fn npm_env(cmd: &mut Command, anchor: &Path, node: &Path) {
    cmd.env("AB_NPM_WRAPPER", "1")
        .env("AB_NPM_WRAPPER_NODE", node)
        .env("AB_NPM_WRAPPER_ANCHOR", anchor)
        .env("AB_NPM_WRAPPER_PKG", "@defrex/autobuild-linux-x64");
}

fn pin_dev_dependency(repo: &Path) {
    fs::write(
        repo.join("package.json"),
        r#"{"devDependencies":{"@defrex/autobuild":"^2.2.0"}}"#,
    )
    .unwrap();
    fs::write(repo.join("bun.lock"), "{}\n").unwrap();
    fs::write(repo.join(".gitignore"), "node_modules/\n.autobuild/\n").unwrap();
    fs::write(repo.join("autobuild.toml"), "base_branch = \"main\"\n").unwrap();
    support::fixture_git(repo, &["add", "."]);
    support::fixture_git(repo, &["commit", "-q", "-m", "pin"]);
}

#[test]
fn repo_pinned_dry_run_plans_without_a_worktree() {
    let env = Env::new();
    let repo = env.path("repo");
    pin_dev_dependency(&repo);
    let ab = env.install_copy("repo/node_modules/@defrex/autobuild-linux-x64/bin/ab");
    let baseline = support::snapshot_tree(env.tmp.path());
    let mut cmd = env.command(&ab, &repo);
    npm_env(&mut cmd, &repo, &env.path("no-such-node"));
    let out = cmd
        .args(["--json", "upgrade", "--dry-run", "--version", "99.0.0"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let r = json(&out);
    assert_eq!(r["outcome"], "planned");
    assert_eq!(r["install"]["kind"], "repo_pinned_npm");
    assert_eq!(r["install"]["pm"], "bun");
    assert_eq!(r["install"]["dep_section"], "devDependencies");
    let actions = r["actions"].to_string();
    assert!(actions.contains("ab/upgrade-99.0.0 off main"), "{actions}");
    assert!(
        actions.contains("bun add --dev @defrex/autobuild@99.0.0"),
        "{actions}"
    );
    support::assert_tree_unchanged(env.tmp.path(), &baseline, "repo-pinned dry run");
}

#[test]
fn unattributed_node_modules_is_manual() {
    let env = Env::new();
    let ab = env.install_copy("lib/node_modules/@defrex/autobuild-x/bin/ab");
    let out = env
        .command(&ab, &env.path("work"))
        .args(["--json", "upgrade", "--dry-run", "--version", "99.0.0"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let r = json(&out);
    assert_eq!(r["outcome"], "manual_required");
    assert!(
        r["reason"]
            .as_str()
            .unwrap()
            .contains("JavaScript package directory")
    );
    assert_eq!(
        r["manual_command"],
        "npm install -g @defrex/autobuild@99.0.0"
    );
}

#[test]
fn already_current_and_bad_version() {
    let env = Env::new();
    let ab = env.install_copy("bin/ab");
    let out = env
        .command(&ab, &env.path("work"))
        .args(["--json", "upgrade", "--version", "0.0.1"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let r = json(&out);
    assert_eq!(r["outcome"], "already_current");
    assert_eq!(r["target_version"], "0.0.1");
    let out = env
        .command(&ab, &env.path("work"))
        .args(["upgrade", "--version", "x"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("is not a SemVer version"));
    // `ab --version` still prints the version.
    let out = env
        .command(&ab, &env.path("work"))
        .arg("--version")
        .output()
        .unwrap();
    assert_eq!(stdout(&out).trim(), format!("ab {VERSION}"));
}

/// A repo-pinned real run through a fake `bun`: the worktree plan is reported, the worktree and
/// branch are removed, and the new `ab` never inherits the wrapper variables or `AB_REPO_ROOT`.
#[test]
fn repo_pinned_run_plans_in_a_worktree_and_scrubs_env() {
    for mode in ["shared", "personal", "agent", "unverified", "dirty"] {
        pinned_case(mode)
    }
}

fn pinned_case(mode: &str) {
    let env = Env::new();
    let repo = env.path("repo");
    pin_dev_dependency(&repo);
    if mode == "personal" {
        fs::create_dir_all(repo.join(".autobuild")).unwrap();
        fs::rename(
            repo.join("autobuild.toml"),
            repo.join(".autobuild/autobuild.toml"),
        )
        .unwrap();
        support::fixture_git(&repo, &["commit", "-qam", "personal"]);
    }
    if mode == "dirty" {
        fs::write(repo.join("mine"), "keep").unwrap();
    }
    let db = repo.join(".autobuild/board.db");
    if mode != "shared" {
        let board = autobuild::board::Board::open_and_init(&db).unwrap();
        board.conn().execute_batch("INSERT INTO leases(resource,holder,expires_at,acquired_at) VALUES('supervisor','live','9999-01-01T00:00:00Z','2026-01-01T00:00:00Z')").unwrap();
    }
    let ab = env.install_copy("repo/node_modules/@defrex/autobuild-linux-x64/bin/ab");
    let rec = env.path("record");
    fs::create_dir_all(&rec).unwrap();
    let rec_s = rec.display();
    let plan = r#"{"ok":true,"layout":"shared","fingerprint":"12345678901234567890123456789012","tier":0,"tier_name":"none","auto_merged_skills":[],"files":[]}"#;
    let plan = match mode {
        "personal" => r#"{"ok":true,"layout":"personal","tier":2,"tier_name":"agent","files":[]}"#,
        "unverified" => r#"{"ok":true,"layout":"shared","tier":0,"tier_name":"none","files":[]}"#,
        "agent" => {
            r#"{"ok":true,"layout":"shared","fingerprint":"12345678901234567890123456789012","tier":2,"tier_name":"agent","files":[]}"#
        }
        _ => plan,
    };
    support::write_exec(
        &env.path("path/bun"),
        format!(
            r#"#!/bin/sh
echo "$*" >> "{rec_s}/bun-args"
printf '%s' '{{"devDependencies":{{"@defrex/autobuild":"^99.0.0"}}}}' > package.json
mkdir -p node_modules/.bin
cat > node_modules/.bin/ab <<'EOS'
#!/bin/sh
case "$1" in
  --version) echo "ab 99.0.0" ;;
  skills) echo "$*" >> "{rec_s}/calls"; env > "{rec_s}/child-env"; echo '{plan}' ;;
esac
EOS
chmod +x node_modules/.bin/ab
"#
        ),
    );
    let canonical = fs::canonicalize(&repo).unwrap();
    let mut cmd = env.command(&ab, &repo);
    npm_env(&mut cmd, &repo, &env.path("no-such-node"));
    cmd.env("AB_REPO_ROOT", &canonical);
    let out = cmd
        .args(["--json", "upgrade", "--version", "99.0.0", "--no-restart"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(i32::from(matches!(mode, "agent" | "unverified" | "dirty"))),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let r = json(&out);
    if mode == "shared" {
        assert!(!db.exists());
        assert!(r["warnings"].to_string().contains("No Board"));
    } else {
        let b = autobuild::board::Board::open(&db).unwrap();
        assert!(b.owns_supervisor_lease("live").unwrap());
        if mode == "unverified" {
            let msg = &b.read_messages(Some("intake"), None, None, 50).unwrap()[0].body;
            assert!(msg.contains("ab skills upgrade --check") && !msg.contains("personal skills"));
        }
        assert_eq!(
            b.read_messages(Some("intake"), None, None, 50)
                .unwrap()
                .len(),
            usize::from(matches!(mode, "agent" | "unverified"))
        );
    }
    if matches!(mode, "agent" | "unverified" | "dirty") {
        assert_eq!(
            r["outcome"],
            if matches!(mode, "agent" | "unverified") {
                "escalate_tier2"
            } else {
                "branch_ready"
            },
            "{r}"
        );
        assert!(
            fs::read_to_string(repo.join("package.json"))
                .unwrap()
                .contains("^2.2.0")
        );
        assert_eq!(r["repo_pinned"]["cleaned_up"], true);
        return;
    }
    assert_eq!(r["outcome"], "upgraded", "{r}");
    assert_eq!(
        fs::read_to_string(rec.join("calls"))
            .unwrap()
            .contains("--check"),
        mode == "shared"
    );
    assert_eq!(
        support::fixture_git(&repo, &["diff", "--name-only", "HEAD^", "HEAD"]).trim(),
        "package.json"
    );
    let rp = &r["repo_pinned"];
    assert_eq!(rp["branch"], "ab/upgrade-99.0.0");
    assert_eq!(rp["base_branch"], "main");
    assert_eq!(rp["tier"], if mode == "shared" { 0 } else { 2 });
    assert_eq!(
        rp["tier_name"],
        if mode == "shared" { "none" } else { "agent" }
    );
    assert_eq!(rp["cleaned_up"], true);
    assert_eq!(rp["command"], "bun add --dev @defrex/autobuild@99.0.0");
    assert_eq!(rp["next"], serde_json::json!([]));
    assert_eq!(
        r["mechanical"]["head_sha"],
        support::fixture_git(&repo, &["rev-parse", "HEAD"]).trim()
    );
    assert_eq!(
        fs::read_to_string(rec.join("bun-args")).unwrap().trim(),
        "add --dev @defrex/autobuild@99.0.0\ninstall"
    );
    let wt = PathBuf::from(rp["worktree"].as_str().unwrap());
    assert!(wt.starts_with(env.path("state")), "{}", wt.display());
    assert!(!wt.exists(), "worktree removed");
    let branches = support::fixture_git(&repo, &["branch", "--list", "ab/upgrade-*"]);
    assert!(branches.trim().is_empty(), "{branches}");
    let child = fs::read_to_string(rec.join("child-env")).unwrap();
    for var in ["AB_REPO_ROOT=", "AB_NPM_WRAPPER=", "AB_NPM_WRAPPER_ANCHOR="] {
        assert!(
            !child.lines().any(|l| l.starts_with(var)),
            "{var} leaked:\n{child}"
        );
    }
    // The verified commit reached the main checkout.
    assert!(
        fs::read_to_string(repo.join("package.json"))
            .unwrap()
            .contains("^99.0.0")
    );
}

#[test]
fn merged_pin_retries_sync_only_on_a_clean_matching_checkout() {
    for spec in ["99.0.0", "^99.0.0", "~99.0.0", "failure"] {
        let env = Env::new();
        let repo = env.path("repo");
        pin_dev_dependency(&repo);
        let ab = env.install_copy("repo/node_modules/@defrex/autobuild-linux-x64/bin/ab");
        let board =
            autobuild::board::Board::open_and_init(&repo.join(".autobuild/board.db")).unwrap();
        board.conn().execute_batch("INSERT INTO mechanical_upgrade_prs(binding,branch,target_branch,base_sha,head_sha,kind,version,fingerprint,auto_merged_skills_json,status,pr_number,pr_url,sync_status,created_at,updated_at,pm,package_dir_rel)
        VALUES('forge','ab/upgrade-99.0.0','main','base','head','binary_and_skills','99.0.0','','[]','merged',1,'url','pending','now','now','bun','');").unwrap();
        let log = env.path("installs");
        support::write_exec(
            &env.path("path/bun"),
            format!(
                r#"#!/bin/sh
echo "$*" >> "{}"
{}
mkdir -p node_modules/.bin
printf '#!/bin/sh\necho ab 99.0.0\n' > node_modules/.bin/ab
chmod +x node_modules/.bin/ab
"#,
                log.display(),
                if spec == "failure" { "exit 1" } else { "" }
            ),
        );
        let run = || {
            let mut cmd = env.command(&ab, &repo);
            npm_env(&mut cmd, &repo, &env.path("no-node"));
            let out = cmd
                .args(["--json", "upgrade", "--version", "99.0.0", "--no-restart"])
                .output()
                .unwrap();
            let r = json(&out);
            assert_eq!(out.status.success(), r["ok"] == true, "{r}");
            assert_eq!(r["mechanical"]["status"], "merged", "{r}");
            r
        };
        let pending = |r: Value| {
            assert_eq!(r["outcome"], "manual_required", "{r}");
            assert!(r["reason"].as_str().unwrap().contains("bun install"));
            assert_eq!(r["mechanical"]["sync_status"], "pending");
            assert!(!log.exists());
        };
        pending(run());
        let version = if spec == "failure" { "99.0.0" } else { spec };
        fs::write(
            repo.join("package.json"),
            serde_json::json!({"devDependencies":{"@defrex/autobuild":version}}).to_string(),
        )
        .unwrap();
        pending(run());
        support::fixture_git(&repo, &["commit", "-qam", "merged"]);
        let r = run();
        let failed = spec == "failure";
        assert_eq!(
            r["outcome"],
            if failed {
                "manual_required"
            } else {
                "upgraded"
            },
            "{r}"
        );
        assert_eq!(
            r["mechanical"]["sync_status"],
            if failed { "failed" } else { "done" }
        );
        assert_eq!(fs::read_to_string(log).unwrap(), "install\n");
        assert_eq!(
            board
                .read_messages(Some("general"), None, None, 10)
                .unwrap()
                .len(),
            usize::from(failed)
        );
        assert!(board.list_open_mechanical_upgrade_prs().unwrap().is_empty());
    }
}

#[test]
fn shared_pin_commits_skills_links_and_ancestor_lockfile() {
    let env = Env::new();
    let repo = env.path("repo");
    pin_dev_dependency(&repo);
    let pkg = repo.join("app");
    fs::create_dir(&pkg).unwrap();
    fs::rename(repo.join("package.json"), pkg.join("package.json")).unwrap();
    support::fixture_git(&repo, &["add", "."]);
    support::fixture_git(&repo, &["commit", "-qm", "nested package"]);
    let ab = env.install_copy("repo/app/node_modules/@defrex/autobuild-linux-x64/bin/ab");
    support::write_exec(
        &env.path("path/bun"),
        r#"#!/bin/sh
set -e
if [ "$1" = add ]; then
  echo '{"devDependencies":{"@defrex/autobuild":"99.0.0"}}' > package.json
  echo updated > ../bun.lock
fi
mkdir -p node_modules/.bin
cat > node_modules/.bin/ab <<'EOS'
#!/bin/sh
set -e
case "$*" in
  --version) echo "ab 99.0.0" ;;
  *--plan*) echo '{"ok":true,"layout":"shared","fingerprint":"12345678901234567890123456789012","tier":1,"tier_name":"mechanical","files":[{"skill":"ab-lead","file":"SKILL.md"}]}' ;;
  "skills upgrade")
    mkdir -p .agents/skills/ab-lead .agents/skills/.ab-pristine/ab-lead .claude/skills
    echo new > .agents/skills/ab-lead/SKILL.md
    echo new > .agents/skills/.ab-pristine/ab-lead/SKILL.md
    ln -s ../../.agents/skills/ab-lead .claude/skills/ab-lead ;;
  *--check*) test -L .claude/skills/ab-lead ;;
esac
EOS
chmod +x node_modules/.bin/ab
"#,
    );
    let mut cmd = env.command(&ab, &repo);
    npm_env(&mut cmd, &pkg, &env.path("no-node"));
    let out = cmd
        .args(["--json", "upgrade", "--version", "99.0.0", "--no-restart"])
        .output()
        .unwrap();
    let r = json(&out);
    assert_eq!(r["outcome"], "upgraded", "{r}");
    assert_eq!(
        support::fixture_git(&repo, &["diff", "--name-only", "HEAD^", "HEAD"]).trim(),
        ".agents/skills/.ab-pristine/ab-lead/SKILL.md\n.agents/skills/ab-lead/SKILL.md\n.claude/skills/ab-lead\napp/package.json\nbun.lock"
    );
}
