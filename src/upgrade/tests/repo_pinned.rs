//! The repo-pinned worktree helper against a real Git repository and a fake `bun`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::Result;
use semver::Version;
use tempfile::TempDir;

use crate::restart::ProbeCommand;
use crate::upgrade::detect::{DepSection, PackageManager, RepoPinnedNpm};
use crate::upgrade::exec::{CommandSpec, Exec, ExecStatus, RealExec};
use crate::upgrade::repo_pinned::{PrepareRequest, Prepared, prepare};

const PLAN: &str = r#"{"ok":true,"tier":1,"tier_name":"mechanical","auto_merged_skills":["ab-director"],"files":[]}"#;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("AB_REPO_ROOT")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Runs real processes, with `bun` pointed at the fake.
struct FakeBun {
    bun: PathBuf,
}

impl FakeBun {
    fn rewrite(&self, spec: &CommandSpec) -> CommandSpec {
        let mut s = spec.clone();
        if s.program == Path::new("bun") {
            s.program = self.bun.clone();
        }
        s
    }
}

impl Exec for FakeBun {
    fn run(&self, spec: &CommandSpec) -> Result<ExecStatus> {
        RealExec.run(&self.rewrite(spec))
    }

    fn output(&self, spec: &CommandSpec) -> Result<(ExecStatus, Vec<u8>)> {
        RealExec.output(&self.rewrite(spec))
    }
}

struct Fixture {
    repo: TempDir,
    state: TempDir,
    record: TempDir,
    exec: FakeBun,
}

/// `hoist`: the fake `bun` puts `.bin/ab` at the worktree root. `plan_exit`: the new `ab`'s
/// `skills upgrade --plan` exit code.
fn fixture(package_dir_rel: &str, hoist: bool, plan_exit: i32) -> Fixture {
    let repo = TempDir::new().unwrap();
    let root = repo.path();
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["config", "user.name", "T"]);
    git(root, &["config", "user.email", "t@example.com"]);
    let pkg = root.join(package_dir_rel);
    fs::create_dir_all(&pkg).unwrap();
    fs::write(
        pkg.join("package.json"),
        r#"{"devDependencies":{"@defrex/autobuild":"^2.2.0"}}"#,
    )
    .unwrap();
    fs::write(root.join("bun.lock"), "{}\n").unwrap();
    fs::write(root.join(".gitignore"), "node_modules/\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);

    let record = TempDir::new().unwrap();
    let rec = record.path().display();
    let bin_dir = if hoist {
        "$(git rev-parse --show-toplevel)".to_string()
    } else {
        ".".to_string()
    };
    let script = format!(
        r#"#!/bin/sh
echo "$PWD $*" >> "{rec}/bun-calls"
printf '%s' '{{"devDependencies":{{"@defrex/autobuild":"^2.3.0"}}}}' > package.json
d="{bin_dir}/node_modules/.bin"
mkdir -p "$d"
cat > "$d/ab" <<'EOS'
#!/bin/sh
case "$1" in
  --version) echo "ab 2.3.0" ;;
  skills) env > "{rec}/child-env"; pwd > "{rec}/child-cwd"; echo '{PLAN}'; exit {plan_exit} ;;
esac
EOS
chmod +x "$d/ab"
"#
    );
    let bun = record.path().join("bun");
    write_exec(&bun, &script);
    Fixture {
        repo,
        state: TempDir::new().unwrap(),
        record,
        exec: FakeBun { bun },
    }
}

/// Writes an executable from a child process, so this multi-threaded test process never holds a
/// writable fd to a file it later execs (ETXTBSY, rust-lang/rust#114554).
fn write_exec(path: &Path, body: &str) {
    use std::io::Write;
    let mut child = Command::new("sh")
        .args(["-c", "cat > \"$1\" && chmod 755 -- \"$1\"", "_"])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(body.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success());
}

fn pinned(f: &Fixture, rel: &str) -> RepoPinnedNpm {
    let root = f.repo.path().to_path_buf();
    RepoPinnedNpm {
        pm: PackageManager::Bun,
        anchor: root.join(rel),
        package_dir: root.join(rel),
        package_dir_rel: PathBuf::from(rel),
        package_json: root.join(rel).join("package.json"),
        dep_section: DepSection::DevDependencies,
        exact: false,
        repo_root: root,
    }
}

fn probe(cmd: &ProbeCommand, timeout: Duration) -> Option<Version> {
    crate::restart::probe::probe_once(cmd, timeout, &crate::hooks::StopToken::new())
}

fn run(f: &Fixture, rel: &str) -> Result<Prepared> {
    let m = pinned(f, rel);
    prepare(
        &PrepareRequest {
            main_root: f.repo.path(),
            base_branch: "main",
            pinned: &m,
            version: &Version::new(2, 3, 0),
            worktrees_root: f.state.path(),
        },
        &f.exec,
        &probe,
    )
}

fn branch_exists(root: &Path, b: &str) -> bool {
    crate::git::branch_exists(root, b).unwrap()
}

#[test]
fn prepares_a_worktree_plan_and_cleans_up() {
    let f = fixture("", false, 0);
    let root = f.repo.path();
    let main_head = git(root, &["rev-parse", "HEAD"]);
    let p = run(&f, "").unwrap();
    assert_eq!(p.branch, "ab/upgrade-2.3.0");
    assert_eq!(p.worktree, f.state.path().join("_upgrade-2.3.0"));
    assert_eq!(
        git(&p.worktree, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "ab/upgrade-2.3.0"
    );
    assert_eq!(git(&p.worktree, &["rev-parse", "HEAD"]), main_head);
    assert_eq!(
        git(&p.worktree, &["status", "--porcelain"]),
        "M package.json"
    );
    assert_eq!(
        git(root, &["status", "--porcelain"]),
        "",
        "main checkout untouched"
    );
    assert_eq!(p.command, "bun add --dev @defrex/autobuild@2.3.0");
    assert_eq!(p.summary.tier, 1);
    assert_eq!(p.summary.tier_name, "mechanical");
    assert_eq!(p.summary.auto_merged_skills, ["ab-director"]);
    assert_eq!(p.plan["files"], serde_json::json!([]));
    assert_eq!(p.new_ab, p.worktree.join("node_modules/.bin/ab"));
    // The plan ran in the worktree root, without the launch-only variables or AB_REPO_ROOT.
    let cwd = fs::read_to_string(f.record.path().join("child-cwd")).unwrap();
    assert_eq!(
        fs::canonicalize(cwd.trim()).unwrap(),
        fs::canonicalize(&p.worktree).unwrap()
    );
    let env = fs::read_to_string(f.record.path().join("child-env")).unwrap();
    for var in [
        "AB_REPO_ROOT=",
        "AB_NPM_WRAPPER_ANCHOR=",
        "AB_RESTART_COUNT=",
    ] {
        assert!(!env.lines().any(|l| l.starts_with(var)), "{var} leaked");
    }
    assert!(p.is_armed());
    let wt = p.worktree.clone();
    p.cleanup().unwrap();
    assert!(!wt.exists());
    assert!(!branch_exists(root, "ab/upgrade-2.3.0"));
}

#[test]
fn drop_cleans_up_while_armed() {
    let f = fixture("", false, 0);
    let p = run(&f, "").unwrap();
    let wt = p.worktree.clone();
    drop(p);
    assert!(!wt.exists());
    assert!(!branch_exists(f.repo.path(), "ab/upgrade-2.3.0"));
}

#[test]
fn existing_branch_is_refused() {
    let f = fixture("", false, 0);
    git(f.repo.path(), &["branch", "ab/upgrade-2.3.0"]);
    let err = run(&f, "").unwrap_err().to_string();
    assert!(err.contains("`ab/upgrade-2.3.0` already exists"), "{err}");
    assert!(err.contains("git branch -D ab/upgrade-2.3.0"), "{err}");
    assert!(!f.record.path().join("bun-calls").exists(), "nothing ran");
    assert!(
        branch_exists(f.repo.path(), "ab/upgrade-2.3.0"),
        "never deletes it"
    );
}

#[test]
fn monorepo_package_with_hoisted_bin() {
    let f = fixture("packages/app", true, 0);
    let p = run(&f, "packages/app").unwrap();
    assert_eq!(p.new_ab, p.worktree.join("node_modules/.bin/ab"));
    let calls = fs::read_to_string(f.record.path().join("bun-calls")).unwrap();
    let cwd = calls.split_whitespace().next().unwrap();
    assert_eq!(
        fs::canonicalize(cwd).unwrap(),
        fs::canonicalize(p.worktree.join("packages/app")).unwrap()
    );
    assert_eq!(
        git(&p.worktree, &["status", "--porcelain"]),
        "M packages/app/package.json"
    );
    p.cleanup().unwrap();
}

#[test]
fn failed_plan_cleans_up() {
    let f = fixture("", false, 3);
    let err = run(&f, "").unwrap_err().to_string();
    assert!(
        err.contains("skills upgrade --plan --json` failed"),
        "{err}"
    );
    assert!(err.contains("exit 3"), "{err}");
    assert!(!f.state.path().join("_upgrade-2.3.0").exists());
    assert!(!branch_exists(f.repo.path(), "ab/upgrade-2.3.0"));
}
