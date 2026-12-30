//! Build worktrees outside the checkout (runtime.md §3, #1627).
//!
//! New builds land under `<XDG_STATE_HOME>/autobuild/worktrees/<name>-<hash12>/<slug>`, and every
//! command keeps working from inside such a worktree. Covered here: placement, the `ab` commands
//! and specialist turns run from inside an external worktree, Case-3 temporary merges, two
//! checkouts with the same basename, legacy in-checkout builds, a missing state home, and lease
//! release when the temporary-merge root cannot be resolved.
//!
//! Every `ab` spawn overrides `XDG_STATE_HOME` with a separate temp directory, so the worktree
//! root is truly outside the checkout and the user's real state home is never touched.
#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;

use autobuild::board::Board;
use autobuild::config::{Config, board_db_path, isolated_worktrees_root};
use autobuild::supervisor::Supervisor;

mod support;

const LOCAL_TOML_WARNING: &str = "unknown role `roles.foo` in .autobuild/local.toml";

fn ab_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ab"))
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[track_caller]
fn assert_ok(out: &Output, context: &str) {
    assert!(
        out.status.success(),
        "{context} failed ({:?}): stdout={} stderr={}",
        out.status.code(),
        stdout(out),
        stderr(out)
    );
}

fn canon(p: &Path) -> PathBuf {
    fs::canonicalize(p).unwrap()
}

/// A checkout with `ab init` run and a private state home outside it.
struct Repo {
    _dirs: Vec<TempDir>,
    root: PathBuf,
    xdg: PathBuf,
}

impl Repo {
    fn new() -> Self {
        Self::with_config("")
    }

    /// A checkout whose `autobuild.toml` has `extra` appended to the base config.
    fn with_config(extra: &str) -> Self {
        let parent = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = canon(parent.path()).join("repo");
        let xdg = canon(state.path());
        let mut repo = Self::at(&root, &xdg, extra);
        repo._dirs = vec![parent, state];
        repo
    }

    /// A checkout at `root` (created) sharing the state home `xdg`; the caller owns both dirs.
    fn at(root: &Path, xdg: &Path, extra: &str) -> Self {
        fs::create_dir_all(root).unwrap();
        git(root, &["init", "-q", "-b", "main"]);
        git(root, &["config", "user.email", "t@example.com"]);
        git(root, &["config", "user.name", "T"]);
        fs::write(root.join("README.md"), "# t\n").unwrap();
        fs::write(root.join(".gitignore"), ".autobuild/\n").unwrap();
        fs::write(
            root.join("autobuild.toml"),
            format!(
                "base_branch = \"main\"\n\n[director]\nmode = \"interactive\"\n\n[verify]\ncommands = [\"test -f hello.txt\"]\n{extra}"
            ),
        )
        .unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-q", "-m", "init"]);
        let repo = Self {
            _dirs: Vec::new(),
            root: root.to_path_buf(),
            xdg: xdg.to_path_buf(),
        };
        assert_ok(&repo.ab(root, &["init"]), "ab init");
        repo
    }

    /// `ab` pinned to this checkout, run from `cwd`, with the private state home.
    fn cmd(&self, cwd: &Path) -> Command {
        let mut cmd = support::ab_command(&ab_bin(), &self.root);
        cmd.current_dir(cwd).env("XDG_STATE_HOME", &self.xdg);
        cmd
    }

    fn ab(&self, cwd: &Path, args: &[&str]) -> Output {
        self.cmd(cwd).args(args).output().unwrap()
    }

    /// The per-checkout worktree root `ab` must use.
    fn worktrees_root(&self) -> PathBuf {
        isolated_worktrees_root(&self.root, &self.xdg)
    }

    fn ticket(&self, title: &str) -> String {
        let out = self.ab(&self.root, &["--json", "ticket", "create", title]);
        assert_ok(&out, "ab ticket create");
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        v["id"].as_str().expect("ticket id").to_string()
    }

    /// Starts a build for a fresh ticket and returns its recorded worktree path.
    fn start(&self, slug: &str) -> PathBuf {
        let id = self.ticket(slug);
        let out = self.ab(&self.root, &["build", "start", &id, "--slug", slug]);
        assert_ok(&out, "ab build start");
        self.worktree_path(slug)
    }

    fn worktree_path(&self, slug: &str) -> PathBuf {
        let out = self.ab(&self.root, &["--json", "build", "show", slug]);
        assert_ok(&out, "ab build show");
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        PathBuf::from(v["build"]["worktree_path"].as_str().expect("worktree_path"))
    }

    fn board(&self) -> Board {
        Board::open_and_init(&board_db_path(&self.root)).unwrap()
    }

    fn branch_exists(&self, branch: &str) -> bool {
        !git(&self.root, &["branch", "--list", branch]).is_empty()
    }

    fn write_local_toml(&self) {
        fs::write(
            self.root.join(".autobuild/local.toml"),
            "[roles.foo]\nrunner = \"claude\"\n",
        )
        .unwrap();
    }

    fn temp_merge_entries(&self) -> Vec<String> {
        fs::read_dir(self.worktrees_root())
            .map(|dir| {
                dir.filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|n| n.starts_with("_merge-"))
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Commits `hello.txt` so the configured verify command passes on a clean worktree.
fn commit_hello(wt: &Path) {
    fs::write(wt.join("hello.txt"), "hello\n").unwrap();
    git(wt, &["add", "hello.txt"]);
    git(wt, &["commit", "-q", "-m", "add hello"]);
}

#[test]
fn new_builds_are_placed_under_the_state_home_not_the_checkout() {
    let repo = Repo::new();
    assert!(
        !repo.root.join(".autobuild/worktrees").exists(),
        "ab init no longer creates .autobuild/worktrees"
    );

    let wt = repo.start("place");
    let iso = repo.worktrees_root();
    assert_eq!(wt, iso.join("place"));
    assert!(wt.is_dir());
    assert!(wt.starts_with(&repo.xdg) && !wt.starts_with(&repo.root));
    assert_eq!(
        iso.parent().unwrap(),
        repo.xdg.join("autobuild").join("worktrees")
    );
    let key = iso.file_name().unwrap().to_str().unwrap();
    let hash = key.strip_prefix("repo-").expect("<name>-<hash12>");
    assert_eq!(hash.len(), 12, "{key}");
    assert!(hash.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));
    assert!(!repo.root.join(".autobuild/worktrees").exists());
    assert_eq!(git(&wt, &["rev-parse", "--abbrev-ref", "HEAD"]), "ab/place");
}

#[derive(Clone, Copy, Debug)]
enum From {
    /// From inside the build's external worktree, with `AB_REPO_ROOT` pinned to the main root.
    InsidePinned,
    /// From inside the build's external worktree, with `AB_REPO_ROOT` unset.
    InsideUnset,
    /// From the main checkout.
    MainCheckout,
}

/// `ab status`, `ab verify`, `ab build abort` and `ab merge approve` work from `from`, and read
/// the main checkout's `.autobuild/local.toml`.
fn exercise_commands(from: From) {
    let repo = Repo::new();
    repo.write_local_toml();
    let wt = repo.start("work");
    let cwd = |wt: &Path| match from {
        From::InsidePinned | From::InsideUnset => wt.to_path_buf(),
        From::MainCheckout => repo.root.clone(),
    };
    let run = |wt: &Path, args: &[&str]| {
        let mut cmd = repo.cmd(&cwd(wt));
        if matches!(from, From::InsideUnset) {
            cmd.env_remove("AB_REPO_ROOT");
        }
        cmd.args(args).output().unwrap()
    };

    let status = run(&wt, &["status"]);
    assert_ok(&status, &format!("ab status ({from:?})"));
    assert!(
        stderr(&status).contains(LOCAL_TOML_WARNING),
        "{from:?}: {}",
        stderr(&status)
    );

    commit_hello(&wt);
    let verify = run(&wt, &["verify", "--build", "work"]);
    assert_ok(&verify, &format!("ab verify ({from:?})"));
    assert!(
        stderr(&verify).contains(LOCAL_TOML_WARNING),
        "{from:?}: {}",
        stderr(&verify)
    );
    let receipt = run(&wt, &["--json", "verify", "--build", "work"]);
    assert_ok(&receipt, &format!("ab --json verify ({from:?})"));
    let receipt: Value = serde_json::from_slice(&receipt.stdout).unwrap();
    let log = repo
        .root
        .join(".autobuild/artifacts/verify")
        .join(format!("{}.log", receipt["id"].as_str().unwrap()));
    assert_eq!(receipt["log_file"], log.to_str().unwrap());
    assert!(log.is_file());
    assert_eq!(receipt["passed"], Value::Bool(true));
    assert_eq!(receipt["clean"], Value::Bool(true));
    if !matches!(from, From::MainCheckout) {
        // Inside the worktree, the build is inferred from cwd.
        assert_ok(
            &run(&wt, &["verify"]),
            &format!("ab verify, no --build ({from:?})"),
        );
    }

    // An inherited AB_REPO_ROOT naming another repository is refused (ADR 012).
    let other = TempDir::new().unwrap();
    git(other.path(), &["init", "-q"]);
    let refused = repo
        .cmd(&cwd(&wt))
        .env("AB_REPO_ROOT", other.path())
        .args(["status"])
        .output()
        .unwrap();
    assert!(!refused.status.success(), "{from:?}");
    assert!(
        stderr(&refused).contains("refusing to run: inherited AB_REPO_ROOT="),
        "{from:?}: {}",
        stderr(&refused)
    );

    // Abort a second build from inside its own worktree (or the main checkout).
    let wt2 = repo.start("drop");
    let abort = run(&wt2, &["build", "abort", "drop", "--reason", "test"]);
    assert_ok(&abort, &format!("ab build abort ({from:?})"));
    assert!(!wt2.exists(), "{from:?}: aborted worktree removed");
    assert!(!repo.branch_exists("ab/drop"), "{from:?}: branch removed");

    let merge = run(&wt, &["merge", "approve", "work"]);
    assert_ok(&merge, &format!("ab merge approve ({from:?})"));
    assert_eq!(
        fs::read_to_string(repo.root.join("hello.txt")).unwrap(),
        "hello\n",
        "{from:?}: merged into the checked-out target"
    );
    assert!(!wt.exists(), "{from:?}: finalization removed the worktree");
    assert!(!repo.branch_exists("ab/work"), "{from:?}: branch removed");
    assert!(!repo.root.join(".autobuild/worktrees").exists());
}

#[test]
fn commands_work_from_inside_an_external_worktree_with_ab_repo_root_pinned() {
    exercise_commands(From::InsidePinned);
}

#[test]
fn commands_work_from_inside_an_external_worktree_with_ab_repo_root_unset() {
    exercise_commands(From::InsideUnset);
}

#[test]
fn commands_work_from_the_main_checkout_for_external_worktrees() {
    exercise_commands(From::MainCheckout);
}

/// A personal-layout checkout (docs/design/setup.md §1): no root `autobuild.toml`, the full
/// primary in the ignored `.autobuild/autobuild.toml`, project-relative verify and adapter
/// commands, and a Board created directly (no `ab init`, so no shared artifacts exist).
fn personal_repo() -> Repo {
    let parent = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let root = canon(parent.path()).join("repo");
    let xdg = canon(state.path());
    fs::create_dir_all(root.join("scripts")).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["config", "user.email", "t@example.com"]);
    git(&root, &["config", "user.name", "T"]);
    fs::write(root.join("README.md"), "# t\n").unwrap();
    fs::write(root.join(".gitignore"), ".autobuild/\n").unwrap();
    fs::write(root.join("scripts/check.sh"), "test -f hello.txt\n").unwrap();
    for script in ["fake_ticket_adapter.py", "fake_forge_adapter.py"] {
        let src = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(script);
        fs::copy(src, root.join("scripts").join(script)).unwrap();
    }
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "init"]);

    let toml_str = |p: &Path| serde_json::to_string(&p.display().to_string()).unwrap();
    fs::create_dir_all(root.join(".autobuild")).unwrap();
    fs::write(
        root.join(".autobuild/autobuild.toml"),
        format!(
            "base_branch = \"main\"\n\n[director]\nmode = \"interactive\"\n\n\
             [verify]\ncommands = [\"sh scripts/check.sh\"]\n\n\
             [tickets]\nsource = \"command\"\n\
             command = [\"python3\", \"scripts/fake_ticket_adapter.py\", \"--state-file\", {}]\n\n\
             [forge]\nprovider = \"command\"\n\
             command = [\"python3\", \"scripts/fake_forge_adapter.py\", \"--state-file\", {}]\n",
            toml_str(&xdg.join("ticket-state.json")),
            toml_str(&xdg.join("forge-state.json")),
        ),
    )
    .unwrap();
    Board::open_and_init(&board_db_path(&root)).unwrap();
    let repo = Repo {
        _dirs: vec![parent, state],
        root,
        xdg,
    };
    repo.write_local_toml();
    assert!(!repo.root.join("autobuild.toml").exists());
    assert!(!repo.root.join(".agents").exists());
    repo
}

/// From inside an external build worktree, every command finds the main checkout's personal
/// primary and local overrides, and runs project-relative commands from the right place.
fn exercise_personal(from: From) {
    let repo = personal_repo();
    let wt = repo.start("work");
    assert!(wt.starts_with(&repo.xdg));
    let run = |args: &[&str]| {
        let mut cmd = repo.cmd(&wt);
        if matches!(from, From::InsideUnset) {
            cmd.env_remove("AB_REPO_ROOT");
        }
        cmd.args(args).output().unwrap()
    };

    let status = run(&["status"]);
    assert_ok(&status, &format!("ab status ({from:?})"));
    assert!(
        stderr(&status).contains(LOCAL_TOML_WARNING),
        "{from:?}: {}",
        stderr(&status)
    );

    commit_hello(&wt);
    let receipt = run(&["--json", "verify", "--build", "work"]);
    assert_ok(&receipt, &format!("ab --json verify ({from:?})"));
    let receipt: Value = serde_json::from_slice(&receipt.stdout).unwrap();
    assert_eq!(receipt["passed"], Value::Bool(true), "{receipt:#}");

    assert_ok(
        &run(&["ticket", "validate"]),
        &format!("ab ticket validate ({from:?})"),
    );

    let doctor = run(&["--json", "doctor"]);
    let json: Value = serde_json::from_slice(&doctor.stdout)
        .unwrap_or_else(|e| panic!("doctor stdout is not JSON ({e}): {}", stdout(&doctor)));
    assert_eq!(json["layout"]["kind"], "personal", "{json:#}");
    assert_eq!(json["layout"]["basis"]["kind"], "personal_primary");
    let check = |id: &str| -> Value {
        json["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == id)
            .cloned()
            .unwrap_or_else(|| panic!("no check `{id}` in {json:#}"))
    };
    assert_eq!(check("config.autobuild_toml")["status"], "ok", "{json:#}");
    assert_eq!(check("forge.validate")["status"], "ok", "{json:#}");
    assert_eq!(check("tickets.validate")["status"], "ok", "{json:#}");

    // An inherited AB_REPO_ROOT naming another repository is still refused.
    let other = TempDir::new().unwrap();
    git(other.path(), &["init", "-q"]);
    let refused = repo
        .cmd(&wt)
        .env("AB_REPO_ROOT", other.path())
        .args(["status"])
        .output()
        .unwrap();
    assert!(!refused.status.success(), "{from:?}");
    assert!(
        stderr(&refused).contains("refusing to run: inherited AB_REPO_ROOT="),
        "{from:?}: {}",
        stderr(&refused)
    );

    // The personal primary lives only in the main checkout, never in a build worktree.
    assert!(!wt.join(".autobuild/autobuild.toml").exists());
    assert!(!wt.join("autobuild.toml").exists());
    assert!(!repo.root.join("autobuild.toml").exists());
}

/// Every file under `dir` (relative path → bytes); empty when `dir` is missing.
fn snapshot(dir: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    fn walk(dir: &Path, rel: &str, out: &mut std::collections::BTreeMap<String, Vec<u8>>) {
        let Ok(rd) = fs::read_dir(dir) else { return };
        for entry in rd {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            let child = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            if entry.file_type().unwrap().is_dir() {
                walk(&entry.path(), &child, out);
            } else {
                out.insert(child, fs::read(entry.path()).unwrap());
            }
        }
    }
    let mut out = std::collections::BTreeMap::new();
    walk(dir, "", &mut out);
    out
}

/// A conflict in `ab-coder/SKILL.md` of `tree`: the baseline gets an older variant of one line and
/// live a local edit of the same line.
fn plant_coder_conflict(tree: &autobuild::skills::SkillTree) {
    let embedded = autobuild::skills::default_skill_content("coder").unwrap();
    let line = embedded
        .lines()
        .find(|l| l.trim().len() > 20 && embedded.matches(*l).count() == 1)
        .unwrap();
    let live = tree.live_dir().join("ab-coder/SKILL.md");
    let pristine = tree
        .root()
        .join(tree.pristine_rel())
        .join("ab-coder/SKILL.md");
    fs::write(&pristine, embedded.replacen(line, "OLD VARIANT", 1)).unwrap();
    fs::write(&live, embedded.replacen(line, "LOCAL EDIT", 1)).unwrap();
}

/// #1667 AC3: runtime cleanup (build worktree teardown and the shared evidence prune) never
/// touches personal config, overrides, skills, baselines or pending personal evidence.
#[test]
fn runtime_cleanup_preserves_personal_data_and_pending_evidence() {
    let repo = personal_repo();
    let personal = autobuild::skills::SkillTree::personal(&repo.root);
    autobuild::skills::install_default_skills(&personal, false).unwrap();
    plant_coder_conflict(&personal);

    // 1. A personal conflict, from inside a build worktree.
    let wt = repo.start("drop");
    let out = repo.ab(&wt, &["--json", "skills", "upgrade"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["layout"], "personal");
    let personal_pending = repo.root.join(".autobuild/skills-upgrade/personal/pending");
    assert_eq!(fs::read_dir(&personal_pending).unwrap().count(), 1);
    let protected = [
        ".autobuild/autobuild.toml",
        ".autobuild/local.toml",
        ".autobuild/skills",
        ".autobuild/skills-upgrade/personal",
    ];
    let snap = |rel: &str| {
        let p = repo.root.join(rel);
        if p.is_dir() {
            snapshot(&p)
        } else {
            std::iter::once((String::new(), fs::read(&p).unwrap())).collect()
        }
    };
    let before: Vec<_> = protected.iter().map(|rel| snap(rel)).collect();

    // 2. Normal teardown removes the build worktree.
    assert_ok(
        &repo.ab(&repo.root, &["build", "abort", "drop", "--reason", "test"]),
        "ab build abort",
    );
    assert!(!wt.exists(), "aborted worktree removed");

    // 3. A shared upgrade elsewhere prunes shared evidence for a vanished root.
    let dist = autobuild::skills::SkillDistribution::embedded();
    let gone = TempDir::new().unwrap();
    let gone_tree = autobuild::skills::SkillTree::shared(gone.path());
    autobuild::skills::install_default_skills(&gone_tree, false).unwrap();
    plant_coder_conflict(&gone_tree);
    let r = autobuild::skill_upgrade::upgrade(&gone_tree, &dist, &repo.root).unwrap();
    assert!(!r.ok);
    let shared_pending = repo.root.join(".autobuild/skills-upgrade/pending");
    assert_eq!(fs::read_dir(&shared_pending).unwrap().count(), 1);
    drop(gone);
    let elsewhere = TempDir::new().unwrap();
    let elsewhere_tree = autobuild::skills::SkillTree::shared(elsewhere.path());
    autobuild::skill_upgrade::upgrade(&elsewhere_tree, &dist, &repo.root).unwrap();
    assert_eq!(
        fs::read_dir(&shared_pending).unwrap().count(),
        0,
        "the shared prune ran"
    );

    // 4. Personal state is byte-identical, and the conflict is still pending.
    let after: Vec<_> = protected.iter().map(|rel| snap(rel)).collect();
    assert_eq!(after, before);
    let out = repo.ab(&repo.root, &["--json", "skills", "upgrade"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let coder = report["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["skill"] == "ab-coder")
        .unwrap();
    assert_eq!(coder["outcome"], "conflicted");
    assert_eq!(coder["evidence"], "carried");
}

#[test]
fn personal_layout_commands_work_from_inside_an_external_worktree_pinned() {
    exercise_personal(From::InsidePinned);
}

#[test]
fn personal_layout_commands_work_from_inside_an_external_worktree_unset() {
    exercise_personal(From::InsideUnset);
}

/// Specialist turns run with their cwd at the recorded worktree, external or legacy, and `ab`
/// commands inside the turn work.
#[cfg(target_os = "linux")]
#[test]
fn specialist_turns_run_inside_external_and_legacy_worktrees() {
    let side = TempDir::new().unwrap();
    let side_dir = canon(side.path());
    let script = side_dir.join("lead.sh");
    support::write_exec(
        &script,
        format!(
            "#!/bin/sh\ncat >/dev/null\nout=\"{dir}/$AB_BUILD\"\npwd -P > \"$out.pwd\"\n\
             \"{ab}\" status >/dev/null 2>\"$out.status.err\"; s=$?\n\
             \"{ab}\" verify >/dev/null 2>\"$out.verify.err\"; v=$?\n\
             echo \"$s $v\" > \"$out.codes.tmp\" && mv \"$out.codes.tmp\" \"$out.codes\"\n",
            dir = side_dir.display(),
            ab = ab_bin().display()
        ),
    );
    let repo = Repo::with_config(&format!(
        "\n[runtime]\nturn_timeout_seconds = 120\npoll_interval_ms = 50\n\n[roles.default]\nrunner = \"cmd:{}\"\n",
        script.display()
    ));

    let ext = repo.start("ext");
    commit_hello(&ext);
    let legacy = make_legacy(&repo, "leg");
    commit_hello(&legacy);

    let mut sup = Supervisor::new(repo.root.clone(), Config::load(&repo.root).unwrap());
    let deadline = Instant::now() + Duration::from_secs(90);
    let codes = |slug: &str| side_dir.join(format!("{slug}.codes"));
    while !(codes("ext").exists() && codes("leg").exists()) {
        assert!(Instant::now() < deadline, "lead turns never ran");
        sup.tick_once().unwrap();
        thread::sleep(Duration::from_millis(50));
    }
    let idle_deadline = Instant::now() + Duration::from_secs(30);
    while sup.active_count() > 0 && Instant::now() < idle_deadline {
        sup.tick_once().unwrap();
        thread::sleep(Duration::from_millis(50));
    }
    drop(sup);

    for (slug, wt) in [("ext", &ext), ("leg", &legacy)] {
        let pwd = fs::read_to_string(side_dir.join(format!("{slug}.pwd"))).unwrap();
        assert_eq!(PathBuf::from(pwd.trim()), canon(wt), "{slug}: turn cwd");
        let codes = fs::read_to_string(codes(slug)).unwrap();
        assert_eq!(
            codes.trim(),
            "0 0",
            "{slug}: ab status / ab verify inside the turn; status: {} verify: {}",
            fs::read_to_string(side_dir.join(format!("{slug}.status.err"))).unwrap_or_default(),
            fs::read_to_string(side_dir.join(format!("{slug}.verify.err"))).unwrap_or_default()
        );
    }
}

/// #1666: in a personal layout, Lead turns in external and legacy (in-checkout) worktrees, a
/// specialist turn and a reactive Director turn all load role text from the main checkout's
/// `.autobuild/skills` (never the committed `.agents/skills` in their worktree), carry
/// `## Autobuild Setup` with main-checkout paths, and nothing private is copied into a worktree.
#[cfg(target_os = "linux")]
#[test]
fn personal_turns_use_main_checkout_skills_in_external_and_legacy_worktrees() {
    let side = TempDir::new().unwrap();
    let side_dir = canon(side.path());
    let script = side_dir.join("agent.sh");
    support::write_exec(
        &script,
        format!(
            "#!/bin/sh\nout=\"{dir}/${{AB_BUILD:-none}}.$AB_ROLE\"\n\
             cat > \"$out.prompt.tmp\" && mv \"$out.prompt.tmp\" \"$out.prompt\"\n\
             if [ \"$AB_ROLE\" = lead ] && [ \"$AB_BUILD\" = ext ] && [ ! -e \"$out.spawned\" ]; then\n\
             touch \"$out.spawned\"\n\
             \"{ab}\" spawn coder --prompt \"do it\" >/dev/null 2>\"$out.spawn.err\"\n\
             fi\n",
            dir = side_dir.display(),
            ab = ab_bin().display()
        ),
    );
    let repo = personal_repo();
    let root = repo.root.clone();
    // Committed shared skills: present in every worktree, never read in personal mode.
    for role in ["lead", "coder", "director"] {
        let dir = root.join(format!(".agents/skills/ab-{role}"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), format!("SHARED {role} SENTINEL\n")).unwrap();
        let dir = root.join(format!(".autobuild/skills/ab-{role}"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), format!("PERSONAL {role} SENTINEL\n")).unwrap();
    }
    git(&root, &["add", ".agents"]);
    git(&root, &["commit", "-q", "-m", "shared skills"]);
    let primary = root.join(".autobuild/autobuild.toml");
    let cfg = fs::read_to_string(&primary).unwrap().replace(
        "mode = \"interactive\"",
        &format!("mode = \"reactive\"\nrunner = \"cmd:{}\"", script.display()),
    );
    fs::write(
        &primary,
        format!(
            "{cfg}\n[runtime]\nturn_timeout_seconds = 120\npoll_interval_ms = 50\n\n\
             [roles.default]\nrunner = \"cmd:{}\"\n",
            script.display()
        ),
    )
    .unwrap();

    let ext = repo.start("ext");
    let legacy = make_legacy(&repo, "leg");
    assert!(ext.join(".agents/skills/ab-lead/SKILL.md").is_file());
    assert!(legacy.join(".agents/skills/ab-lead/SKILL.md").is_file());
    assert_ok(
        &repo.ab(&root, &["msg", "post", "general", "@director hello"]),
        "ab msg post",
    );

    let resolution = autobuild::config::resolve_layout(&root);
    let layout = resolution.layout().unwrap();
    assert_eq!(layout.kind(), autobuild::config::LayoutKind::Personal);
    let mut sup = Supervisor::new(root.clone(), layout.load().unwrap()).with_layout(layout);
    let prompt = |name: &str| side_dir.join(format!("{name}.prompt"));
    let wanted = [
        ("ext.lead", "lead"),
        ("leg.lead", "lead"),
        ("ext.coder", "coder"),
        ("none.director", "director"),
    ];
    let deadline = Instant::now() + Duration::from_secs(90);
    while !wanted.iter().all(|(name, _)| prompt(name).exists()) {
        assert!(
            Instant::now() < deadline,
            "turns never ran: {:?}; spawn: {}",
            fs::read_dir(&side_dir)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect::<Vec<_>>(),
            fs::read_to_string(side_dir.join("ext.lead.spawn.err")).unwrap_or_default()
        );
        sup.tick_once().unwrap();
        thread::sleep(Duration::from_millis(50));
    }
    let idle_deadline = Instant::now() + Duration::from_secs(30);
    while sup.active_count() > 0 && Instant::now() < idle_deadline {
        sup.tick_once().unwrap();
        thread::sleep(Duration::from_millis(50));
    }
    drop(sup);

    for (name, role) in wanted {
        let text = fs::read_to_string(prompt(name)).unwrap();
        assert!(
            text.starts_with(&format!("PERSONAL {role} SENTINEL\n")),
            "{name}: {text}"
        );
        assert!(!text.contains("SHARED"), "{name}: {text}");
        for needle in [
            "## Autobuild Setup\n- Layout: `personal`".to_string(),
            format!("- Main checkout: `{}`\n", root.display()),
            format!("- Primary config: `{}`\n", primary.display()),
            format!("- Skills: `{}`\n", root.join(".autobuild/skills").display()),
            format!(
                "- Guide: `{}` (not installed)\n",
                root.join(".autobuild/skills/ab-guide/SKILL.md").display()
            ),
            format!(
                "- Tickets: `{}` (not installed)",
                root.join(".autobuild/skills/ab-tickets/SKILL.md").display()
            ),
        ] {
            assert!(text.contains(&needle), "{name}: missing {needle}\n{text}");
        }
    }
    for wt in [&ext, &legacy] {
        assert!(!wt.join(".autobuild/skills").exists(), "{}", wt.display());
        assert!(!wt.join(".autobuild/autobuild.toml").exists());
        assert!(!wt.join("autobuild.toml").exists());
    }
}

/// Runs `ab director` from `cwd` with a fake `claude` that records its prompt (the last argv
/// entry), returning the prompt. `pinned`: keep `AB_REPO_ROOT`; otherwise unset it.
fn interactive_director_prompt(repo: &Repo, cwd: &Path, pinned: bool) -> String {
    let bin = TempDir::new().unwrap();
    let out = bin.path().join("prompt.txt");
    support::write_exec(
        &bin.path().join("claude"),
        format!(
            "#!/bin/sh\nfor a in \"$@\"; do last=\"$a\"; done\nprintf '%s' \"$last\" > '{}'\n",
            out.display()
        ),
    );
    let path = std::env::join_paths(std::iter::once(bin.path().to_path_buf()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .unwrap();
    let mut cmd = repo.cmd(cwd);
    if !pinned {
        cmd.env_remove("AB_REPO_ROOT");
    }
    let res = cmd.env("PATH", path).args(["director"]).output().unwrap();
    assert_ok(&res, &format!("ab director from {}", cwd.display()));
    fs::read_to_string(out).unwrap()
}

/// #1666: the interactive Director launched from an external or a linked (in-checkout) build
/// worktree reads the main checkout's personal skill and names main-checkout paths; a shared
/// checkout reads `.agents/skills` from the main checkout.
#[test]
fn interactive_director_from_build_worktrees_uses_the_selected_main_checkout_skills() {
    let repo = personal_repo();
    let root = repo.root.clone();
    let shared_dir = root.join(".agents/skills/ab-director");
    fs::create_dir_all(&shared_dir).unwrap();
    fs::write(shared_dir.join("SKILL.md"), "SHARED director SENTINEL\n").unwrap();
    git(&root, &["add", ".agents"]);
    git(&root, &["commit", "-q", "-m", "shared skills"]);
    let personal_dir = root.join(".autobuild/skills/ab-director");
    fs::create_dir_all(&personal_dir).unwrap();
    fs::write(
        personal_dir.join("SKILL.md"),
        "PERSONAL director SENTINEL\n",
    )
    .unwrap();
    let ext = repo.start("ext");
    let legacy = make_legacy(&repo, "leg");
    for (wt, pinned) in [
        (&ext, true),
        (&ext, false),
        (&legacy, true),
        (&legacy, false),
    ] {
        let ctx = format!("{} pinned={pinned}", wt.display());
        let prompt = interactive_director_prompt(&repo, wt, pinned);
        assert!(
            prompt.starts_with("PERSONAL director SENTINEL\n"),
            "{ctx}: {prompt}"
        );
        assert!(!prompt.contains("SHARED"), "{ctx}");
        let setup = prompt
            .split_once("\n\n---\n\n## Autobuild Setup\n")
            .unwrap_or_else(|| panic!("{ctx}: no setup section\n{prompt}"))
            .1;
        assert!(setup.starts_with("- Layout: `personal`"), "{ctx}: {setup}");
        assert!(
            setup.contains(&format!("- Main checkout: `{}`\n", root.display())),
            "{ctx}: {setup}"
        );
        assert!(setup.contains(&format!(
            "- Skills: `{}`\n",
            root.join(".autobuild/skills").display()
        )));
        assert!(setup.contains("\n\n## Live Session Context\n"), "{ctx}");
        assert!(!wt.join(".autobuild/skills").exists(), "{ctx}");
    }

    // Shared: the main checkout's (uncommitted) `.agents/skills`, even from an external worktree
    // that has no copy of its own.
    let repo = Repo::new();
    let root = repo.root.clone();
    fs::write(
        root.join(".agents/skills/ab-director/SKILL.md"),
        "MAIN SHARED director SENTINEL\n",
    )
    .unwrap();
    let ext = repo.start("ext");
    let prompt = interactive_director_prompt(&repo, &ext, false);
    assert!(
        prompt.starts_with("MAIN SHARED director SENTINEL\n"),
        "{prompt}"
    );
    assert!(prompt.contains("\n\n---\n\n## Autobuild Setup\n- Layout: `shared`"));
    assert!(prompt.contains(&format!(
        "- Skills: `{}`\n",
        root.join(".agents/skills").display()
    )));
    assert!(prompt.contains(&format!(
        "- Primary config: `{}`\n",
        root.join("autobuild.toml").display()
    )));
}

/// Merging into a target checked out nowhere (Case 3) uses a temporary worktree under the
/// per-checkout state root, removes it, and never recreates `.autobuild/worktrees`.
#[test]
fn case3_temp_merge_worktree_lives_under_the_state_root() {
    let repo = Repo::new();
    let wt = repo.start("c3");
    commit_hello(&wt);
    assert_ok(
        &repo.ab(&repo.root, &["verify", "--build", "c3"]),
        "ab verify",
    );
    git(&repo.root, &["checkout", "-q", "-b", "side"]);

    let merge = repo.ab(&repo.root, &["merge", "approve", "c3"]);
    assert_ok(&merge, "ab merge approve (Case 3)");
    assert_eq!(git(&repo.root, &["show", "main:hello.txt"]), "hello");
    assert!(
        !repo.root.join("hello.txt").exists(),
        "side checkout untouched"
    );
    assert!(
        repo.temp_merge_entries().is_empty(),
        "temp worktree removed"
    );
    assert!(!wt.exists());
    assert!(!repo.root.join(".autobuild/worktrees").exists());
    assert!(
        !git(&repo.root, &["worktree", "list"]).contains("_merge-"),
        "temp worktree deregistered"
    );
}

/// Two checkouts with the same basename sharing one state home get distinct roots.
#[test]
fn same_named_checkouts_get_isolated_worktree_roots() {
    let parents = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let xdg = canon(state.path());
    let base = canon(parents.path());
    let a = Repo::at(&base.join("a/proj"), &xdg, "");
    let b = Repo::at(&base.join("b/proj"), &xdg, "");

    let wa = a.start("x");
    let wb = b.start("x");
    assert_ne!(wa, wb);
    assert_ne!(a.worktrees_root(), b.worktrees_root());
    for (repo, wt) in [(&a, &wa), (&b, &wb)] {
        assert_eq!(*wt, repo.worktrees_root().join("x"));
        let key = repo.worktrees_root();
        let key = key.file_name().unwrap().to_str().unwrap();
        assert!(key.starts_with("proj-"), "{key}");
        assert!(wt.is_dir());
    }
    for repo in [&a, &b] {
        assert_ok(
            &repo.ab(&repo.root, &["build", "abort", "x"]),
            "ab build abort",
        );
    }
    assert!(!wa.exists() && !wb.exists());
}

/// Reproduces a build started before the move: its worktree sits at the in-checkout
/// `.autobuild/worktrees/<slug>` and the Board records that path.
fn make_legacy(repo: &Repo, slug: &str) -> PathBuf {
    let ext = repo.start(slug);
    let legacy = repo.root.join(".autobuild/worktrees").join(slug);
    fs::create_dir_all(legacy.parent().unwrap()).unwrap();
    git(
        &repo.root,
        &[
            "worktree",
            "move",
            ext.to_str().unwrap(),
            legacy.to_str().unwrap(),
        ],
    );
    let board = repo.board();
    let updated = board
        .conn()
        .execute(
            "UPDATE changes SET worktree_path = ?1 WHERE build_id=(SELECT id FROM builds WHERE slug = ?2)",
            rusqlite::params![legacy.to_str().unwrap(), slug],
        )
        .unwrap();
    assert_eq!(updated, 1);
    // Emulate a Board upgraded after the move. Both bindings were recorded
    // with the legacy path, before the immutable instance trigger was installed.
    let ddl: String = board
        .conn()
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE name='instance_binding'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    board
        .conn()
        .execute_batch("DROP TRIGGER instance_binding")
        .unwrap();
    assert_eq!(
        board
            .conn()
            .execute(
                "UPDATE instances SET home=? WHERE id=?",
                rusqlite::params![legacy.to_str(), format!("lead:{slug}")]
            )
            .unwrap(),
        1
    );
    board.conn().execute_batch(&ddl).unwrap();
    // Emulate the change origin and directory pin captured on upgrade too.
    let id = board.get_build_by_slug(slug).unwrap().unwrap().id;
    let c = board.single_change(&id).unwrap();
    board.conn().execute("UPDATE change_pins SET pin=json_set(pin,'$.home',?1,'$.requested',?1) WHERE change_id=?2",rusqlite::params![legacy.to_str(),c.id]).unwrap();
    let trigger: String = board
        .conn()
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE name='immutable_origin'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    board
        .conn()
        .execute_batch("DROP TRIGGER immutable_origin")
        .unwrap();
    board
        .conn()
        .execute(
            "UPDATE change_origins SET physical_path=? WHERE change_id=?",
            rusqlite::params![legacy.to_str(), c.id],
        )
        .unwrap();
    board.conn().execute_batch(&trigger).unwrap();
    // Move the fixture's launch pin with its two path records. The move
    // preserves the inode, which dispatch must still check before launching.
    assert_eq!(
        board
            .conn()
            .execute(
                "UPDATE instance_home_pins SET requested=?1,home=?1
             WHERE instance_id=?2 AND requested=?3 AND home=?3",
                rusqlite::params![legacy.to_str(), format!("lead:{slug}"), ext.to_str()],
            )
            .unwrap(),
        1
    );
    assert_eq!(repo.worktree_path(slug), legacy);
    legacy
}

#[test]
fn legacy_in_checkout_builds_keep_working() {
    let repo = Repo::new();
    let legacy = make_legacy(&repo, "old");
    commit_hello(&legacy);
    assert_ok(
        &repo.ab(&legacy, &["verify", "--build", "old"]),
        "ab verify (legacy)",
    );
    let inferred = repo.ab(&legacy, &["--json", "verify"]);
    assert_ok(&inferred, "ab verify, no --build (legacy)");
    let receipt: Value = serde_json::from_slice(&inferred.stdout).unwrap();
    let old_id = repo.board().get_build_by_slug("old").unwrap().unwrap().id;
    assert_eq!(receipt["build_id"], Value::String(old_id));
    assert_ok(&repo.ab(&legacy, &["status"]), "ab status (legacy)");
    assert_ok(
        &repo.ab(&repo.root, &["merge", "approve", "old"]),
        "ab merge approve (legacy)",
    );
    assert!(!legacy.exists(), "finalization removed the legacy worktree");
    assert!(!repo.branch_exists("ab/old"));
    assert_eq!(
        fs::read_to_string(repo.root.join("hello.txt")).unwrap(),
        "hello\n"
    );

    let legacy2 = make_legacy(&repo, "old2");
    assert_ok(
        &repo.ab(&repo.root, &["build", "abort", "old2"]),
        "ab build abort (legacy)",
    );
    assert!(!legacy2.exists(), "abort removed the legacy worktree");
    assert!(!repo.branch_exists("ab/old2"));
}

#[test]
fn build_start_without_a_state_home_fails_before_claiming_anything() {
    let repo = Repo::new();
    let id = repo.ticket("No home");
    let out = repo
        .cmd(&repo.root)
        .env_remove("XDG_STATE_HOME")
        .env_remove("HOME")
        .args(["build", "start", &id, "--slug", "nohome"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains(
            "cannot place build worktrees: set XDG_STATE_HOME to an absolute directory (or HOME)"
        ),
        "{}",
        stderr(&out)
    );
    let board = repo.board();
    assert!(board.get_build_by_slug("nohome").unwrap().is_none());
    assert!(
        board
            .get_active_lease(&format!("ticket:{id}"))
            .unwrap()
            .is_none(),
        "no ticket lease is held"
    );
    assert!(!repo.branch_exists("ab/nohome"));
    assert!(!repo.worktrees_root().exists());
    assert!(!repo.root.join(".autobuild/worktrees").exists());

    // Restoring the state home lets the same ticket start immediately.
    let out = repo.ab(&repo.root, &["build", "start", &id, "--slug", "nohome"]);
    assert_ok(&out, "ab build start (state home restored)");
    assert_eq!(
        repo.worktree_path("nohome"),
        repo.worktrees_root().join("nohome")
    );
}

/// The temporary-merge root is resolved lazily: a merge into a checked-out target (Case 1)
/// needs no state home, and a Case 3 merge without one fails and releases every lease.
#[test]
fn merge_approve_resolves_the_temp_merge_root_only_when_needed() {
    let repo = Repo::new();
    let homeless = |args: &[&str]| {
        repo.cmd(&repo.root)
            .env_remove("XDG_STATE_HOME")
            .env_remove("HOME")
            .args(args)
            .output()
            .unwrap()
    };

    // Case 1: `main` is checked out in the main checkout.
    let wt = repo.start("one");
    commit_hello(&wt);
    assert_ok(
        &repo.ab(&repo.root, &["verify", "--build", "one"]),
        "ab verify",
    );
    assert_ok(
        &homeless(&["merge", "approve", "one"]),
        "Case 1 merge, no state home",
    );
    assert!(!wt.exists());

    // Case 3: `main` is checked out nowhere.
    let wt = repo.start("three");
    fs::write(wt.join("three.txt"), "3\n").unwrap();
    git(&wt, &["add", "three.txt"]);
    git(&wt, &["commit", "-q", "-m", "three"]);
    assert_ok(
        &repo.ab(&repo.root, &["verify", "--build", "three"]),
        "ab verify",
    );
    git(&repo.root, &["checkout", "-q", "-b", "side"]);
    let main_before = git(&repo.root, &["rev-parse", "main"]);

    let failed = homeless(&["merge", "approve", "three"]);
    assert!(!failed.status.success());
    assert!(
        stderr(&failed).contains("cannot create temporary merge worktree"),
        "{}",
        stderr(&failed)
    );
    assert_eq!(git(&repo.root, &["rev-parse", "main"]), main_before);
    assert!(
        repo.board()
            .get_active_lease("merge:main")
            .unwrap()
            .is_none(),
        "merge lease released"
    );
    assert!(repo.temp_merge_entries().is_empty());

    // `#merges` names the environment cause, asks for no rebase, and wakes nobody.
    let board = repo.board();
    let post = board
        .read_messages(Some("merges"), None, None, 500)
        .unwrap()
        .into_iter()
        .rev()
        .find(|m| m.body.contains("Merge of `three`"))
        .expect("#merges post for the failed merge");
    for want in [
        "cannot create temporary merge worktree",
        "XDG_STATE_HOME",
        "no rebase is needed",
    ] {
        assert!(post.body.contains(want), "missing `{want}`: {}", post.body);
    }
    for unwanted in ["please rebase", "@lead:three"] {
        assert!(
            !post.body.contains(unwanted),
            "unexpected `{unwanted}`: {}",
            post.body
        );
    }
    assert!(post.mentions.is_empty(), "{:?}", post.mentions);
    let woken: Vec<_> = board
        .list_pending_wakes(None)
        .unwrap()
        .into_iter()
        .filter(|w| w.message_id == Some(post.id))
        .collect();
    assert!(woken.is_empty(), "the post woke {woken:?}");
    for target in ["lead:three", "director"] {
        assert!(
            board
                .list_pending_wakes(Some(target))
                .unwrap()
                .iter()
                .all(|w| w.message_id != Some(post.id)),
            "{target} woken"
        );
    }
    drop(board);

    // An immediate retry with the state home restored succeeds: no lease was left behind.
    assert_ok(
        &repo.ab(&repo.root, &["merge", "approve", "three"]),
        "Case 3 merge retry",
    );
    assert_eq!(git(&repo.root, &["show", "main:three.txt"]), "3");
    assert!(repo.temp_merge_entries().is_empty());
}

/// B1 regression, in process: a Case 3 merge whose state home cannot hold the temporary
/// worktree (a regular file stands in the way) fails before any Git write and releases the
/// `merge:<target>` lease immediately.
#[test]
fn case3_merge_with_unusable_state_home_releases_the_merge_lease() {
    let repo = Repo::new();
    let wt = repo.start("blocked");
    commit_hello(&wt);
    assert_ok(
        &repo.ab(&repo.root, &["verify", "--build", "blocked"]),
        "ab verify",
    );
    git(&repo.root, &["checkout", "-q", "-b", "side"]);
    let main_before = git(&repo.root, &["rev-parse", "main"]);
    let worktrees_before = git(&repo.root, &["worktree", "list", "--porcelain"]);

    let file_home = repo.xdg.join("not-a-dir");
    fs::write(&file_home, "x").unwrap();
    let svc = autobuild::service::Service::for_repo(repo.root.clone(), "director".into(), None)
        .unwrap()
        .with_state_home(file_home);
    let err = svc.merge_approve("blocked", None, false).unwrap_err();
    assert!(
        err.downcast_ref::<autobuild::git::TempMergeWorktreeError>()
            .is_some(),
        "expected TempMergeWorktreeError, got: {err:#}"
    );
    assert!(
        format!("{err:#}").contains("cannot create temporary merge worktree"),
        "{err:#}"
    );

    let mut board = repo.board();
    assert!(board.get_active_lease("merge:main").unwrap().is_none());
    assert!(
        board
            .acquire_lease("merge:main", "someone-else", 60)
            .unwrap(),
        "another holder can take the merge lease at once"
    );
    board
        .release_lease("merge:main", Some("someone-else"))
        .unwrap();
    assert_eq!(git(&repo.root, &["rev-parse", "main"]), main_before);
    assert_eq!(
        git(&repo.root, &["worktree", "list", "--porcelain"]),
        worktrees_before
    );
    assert!(repo.temp_merge_entries().is_empty());
}

/// `ab verify` from inside an external worktree (or a subdirectory) infers the build, and the
/// printed log path is absolute so it opens from any cwd.
#[test]
fn verify_infers_the_build_from_an_external_worktree_and_prints_an_absolute_log() {
    let repo = Repo::new();
    let wt = repo.start("infer");
    let other_wt = repo.start("other");
    commit_hello(&wt);
    commit_hello(&other_wt);
    let sub = wt.join("sub");
    fs::create_dir_all(&sub).unwrap();
    fs::write(sub.join("keep.txt"), "k\n").unwrap();
    git(&wt, &["add", "sub/keep.txt"]);
    git(&wt, &["commit", "-q", "-m", "sub"]);
    let board = repo.board();
    let infer_id = board.get_build_by_slug("infer").unwrap().unwrap().id;
    let other_id = board.get_build_by_slug("other").unwrap().unwrap().id;
    drop(board);

    for cwd in [&wt, &sub] {
        let out = repo.ab(cwd, &["verify"]);
        assert_ok(&out, &format!("ab verify from {}", cwd.display()));
        let text = stdout(&out);
        let log = text
            .split("log=")
            .nth(1)
            .map(|rest| PathBuf::from(rest.trim()))
            .unwrap_or_else(|| panic!("no log= in {text}"));
        assert!(log.is_absolute(), "{}", log.display());
        assert!(log.is_file(), "{} exists", log.display());

        let out = repo.ab(cwd, &["--json", "verify"]);
        assert_ok(&out, &format!("ab --json verify from {}", cwd.display()));
        let receipt: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(receipt["build_id"], Value::String(infer_id.clone()));
        let log_path = receipt["log_path"].as_str().unwrap();
        assert!(
            log_path.starts_with("verify/") && log_path.ends_with(".log"),
            "log_path stays artifact-relative: {log_path}"
        );
        let log_file = PathBuf::from(receipt["log_file"].as_str().unwrap());
        assert!(log_file.is_absolute(), "{}", log_file.display());
        assert!(log_file.ends_with(log_path));
        assert!(
            fs::read_to_string(&log_file)
                .unwrap()
                .contains("test -f hello.txt"),
            "log holds the verify output"
        );
    }

    // The Board post names the absolute log path too.
    let post = repo
        .board()
        .read_messages(Some("infer"), None, None, 500)
        .unwrap()
        .into_iter()
        .rev()
        .find(|m| m.body.contains("`ab verify`"))
        .expect("verify post");
    let artifacts = repo.root.join(".autobuild/artifacts");
    assert!(
        post.body
            .contains(&format!("Log: `{}", artifacts.display())),
        "{}",
        post.body
    );

    // AB_BUILD wins over cwd.
    let out = repo
        .cmd(&wt)
        .env("AB_BUILD", "other")
        .args(["--json", "verify"])
        .output()
        .unwrap();
    assert_ok(&out, "ab verify with AB_BUILD");
    let receipt: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(receipt["build_id"], Value::String(other_id));

    // The main checkout belongs to no build.
    let out = repo.ab(&repo.root, &["verify"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains(
            "build slug is required: pass `--build <slug>`, set AB_BUILD, or run `ab verify` inside a build worktree"
        ),
        "{}",
        stderr(&out)
    );
}
