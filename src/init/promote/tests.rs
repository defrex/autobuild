use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

use super::*;
use crate::config::resolve_layout;
use crate::init::{InitOptions, run_mechanical};

const CODEX_PRIMARY: &str = "base_branch = \"main\"\n\n[director]\nrunner = \"codex\"\n\n[roles.default]\nrunner = \"codex\"\n";
const CODEX_LOCAL: &str =
    "[roles.project-lead]\nrunner = \"codex\"\n\n[roles.default]\nrunner = \"codex\"\n";
const CLAUDE_LOCAL: &str = "[roles.default]\nrunner = \"claude\"\n";
const CUSTOM: &str = "\n## Repository Customizations\n\nAlways run the linter first.\n";

fn git(root: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A Git repository with one commit and a personal setup whose `ab-coder` is customized.
fn personal() -> TempDir {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["config", "user.name", "Test"]);
    git(root, &["config", "user.email", "test@example.com"]);
    git(root, &["config", "commit.gpgsign", "false"]);
    fs::write(root.join("README.md"), "# test\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "initial"]);
    run_mechanical(root, &InitOptions::default()).unwrap();
    append(root, ".autobuild/skills/ab-coder/SKILL.md", CUSTOM);
    tmp
}

fn append(root: &Path, rel: &str, text: &str) {
    let mut body = fs::read_to_string(root.join(rel)).unwrap();
    body.push_str(text);
    fs::write(root.join(rel), body).unwrap();
}

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// Every entry under `root` (never following links), without `.git/` and, unless
/// `with_board`, without `.autobuild/board.db*`.
fn snapshot(root: &Path, with_board: bool) -> BTreeMap<PathBuf, String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let rel = path.strip_prefix(root).unwrap().to_path_buf();
            let ft = fs::symlink_metadata(&path).unwrap().file_type();
            if ft.is_symlink() {
                out.insert(rel, format!("link {:?}", fs::read_link(&path).unwrap()));
            } else if ft.is_dir() {
                out.insert(rel, "dir".into());
                walk(root, &path, out);
            } else {
                out.insert(rel, format!("{:?}", fs::read(&path).unwrap()));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out.retain(|p, _| {
        !p.starts_with(".git")
            && (with_board || !p.to_string_lossy().starts_with(".autobuild/board.db"))
    });
    out
}

/// `plan(root)` refuses and leaves the checkout byte-identical, the Board included.
fn refuses(root: &Path) -> InitRefusal {
    let before = snapshot(root, true);
    let err = plan(root).unwrap_err();
    assert_eq!(snapshot(root, true), before, "plan wrote before {err:?}");
    err
}

fn basis(root: &Path) -> LayoutBasis {
    resolve_layout(root).basis
}

fn lease(root: &Path) -> Option<crate::board::Lease> {
    Board::open(&board_db_path(root))
        .unwrap()
        .observe_supervisor_lease()
        .unwrap()
}

fn faults<'a>(fail: Option<Step>, stop: Option<Step>) -> Faults<'a> {
    Faults {
        fail_before: fail,
        stop_before: stop,
        before: None,
    }
}

fn all_steps(p: &PromotionPlan) -> Vec<Step> {
    let mut steps = vec![Step::Journal, Step::RetireLocal, Step::Dirs];
    steps.extend((0..p.files.len()).map(Step::Write));
    steps.extend([Step::Links, Step::Primary, Step::Retire]);
    steps
}

fn journal_state(root: &Path, journal: &str) -> String {
    let j: serde_json::Value =
        serde_json::from_slice(&fs::read(root.join(journal)).unwrap()).unwrap();
    j["state"].as_str().unwrap().to_string()
}

fn has_byte_array(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::Array(items) => {
            (!items.is_empty() && items.iter().all(|i| i.is_u64()))
                || items.iter().any(has_byte_array)
        }
        serde_json::Value::Object(map) => map.values().any(has_byte_array),
        _ => false,
    }
}

// --- U1 preview -------------------------------------------------------------------------------

#[test]
fn plan_previews_exports_private_paths_and_warnings() {
    let tmp = personal();
    let root = tmp.path();
    write(root, ".autobuild/skills/ab-coder/notes.md", "mine\n");
    write(root, ".autobuild/skills/my-skill/SKILL.md", "mine\n");
    write(root, ".autobuild/local.toml", "");
    fs::remove_file(root.join(".autobuild/skills/.ab-pristine/ab-tester/SKILL.md")).unwrap();
    fs::remove_dir_all(root.join(".autobuild/skills/ab-reconciler")).unwrap();
    fs::remove_dir_all(root.join(".autobuild/skills/.ab-pristine/ab-reconciler")).unwrap();
    let before = snapshot(root, true);
    let p = plan(root).unwrap();
    assert_eq!(snapshot(root, true), before);

    let file = |to: &str| {
        p.files
            .iter()
            .find(|f| f.to == to)
            .unwrap_or_else(|| panic!("{to}"))
    };
    let coder = file(".agents/skills/ab-coder/SKILL.md");
    assert!(coder.customized && coder.kind == FileKind::Skill);
    assert_eq!(coder.from, ".autobuild/skills/ab-coder/SKILL.md");
    let base = file(".agents/skills/.ab-pristine/ab-coder/SKILL.md");
    assert!(!base.customized && base.kind == FileKind::Baseline);
    assert!(!file(".agents/skills/ab-lead/SKILL.md").customized);
    assert!(file(".agents/skills/ab-tester/SKILL.md").customized);
    assert!(
        p.files
            .iter()
            .all(|f| f.to != ".agents/skills/.ab-pristine/ab-tester/SKILL.md")
    );
    assert!(p.files.iter().all(|f| !f.to.contains("notes.md")));
    assert!(!p.skills().contains(&"ab-reconciler".to_string()));
    assert!(p.skills().contains(&"ab-guide".to_string()));
    assert!(
        p.warnings
            .iter()
            .any(|w| w.contains("ab-tester/SKILL.md has no baseline")),
        "{:?}",
        p.warnings
    );
    assert!(
        p.warnings
            .iter()
            .any(|w| w.contains("ab-reconciler is not in the personal setup"))
    );
    for private in [
        ".autobuild/skills/ab-coder/notes.md",
        ".autobuild/skills/my-skill",
        ".autobuild/local.toml",
        ".autobuild/board.db",
        ".autobuild/artifacts",
    ] {
        assert!(
            p.private.contains(&private.to_string()),
            "{private}: {:?}",
            p.private
        );
    }
    // The starter uses `claude`, so links are planned, with their directories.
    assert_eq!(p.claude, ClaudeLinks::Links);
    assert!(p.links.contains(&".claude/skills/ab-coder".to_string()));
    assert!(
        !p.links
            .contains(&".claude/skills/ab-reconciler".to_string())
    );
    assert!(p.kept_links.is_empty());
    for (i, d) in p.dirs_to_create.iter().enumerate() {
        let parent = parent_rel(d);
        assert!(
            parent.is_empty()
                || exists(&root.join(parent))
                || p.dirs_to_create[..i].contains(&parent.to_string()),
            "{d} before its parent: {:?}",
            p.dirs_to_create
        );
    }
    for d in [
        ".agents",
        ".agents/skills",
        ".claude",
        ".claude/skills",
        ".agents/skills/ab-guide/references",
    ] {
        assert!(p.dirs_to_create.contains(&d.to_string()), "{d}");
    }

    let v = serde_json::to_value(&p).unwrap();
    assert!(!has_byte_array(&v), "{v:#}");
    assert!(
        !v.to_string().contains("promoted/2"),
        "no stamp in the plan"
    );
    assert_eq!(v["backup_pattern"], BACKUP_PATTERN);
    let text = p.render();
    assert!(
        text.contains(
            ".agents/skills/ab-coder/SKILL.md  <-  .autobuild/skills/ab-coder/SKILL.md (customized)"
        ),
        "{text}"
    );
    assert!(text.contains(REVIEW_NOTICE) && text.contains(BACKUP_PATTERN));
    assert!(
        text.contains(
            ".agents/skills/.ab-pristine/ab-guide/  <-  .autobuild/skills/.ab-pristine/ab-guide/ ("
        ),
        "{text}"
    );
    assert!(text.contains("new directories: .agents, .claude, .agents/skills, .claude/skills, .agents/skills/.ab-pristine\n"), "{text}");
    assert!(
        !p.warnings.iter().any(|w| w.contains("could not check")),
        "{:?}",
        p.warnings
    );
}

#[test]
fn an_ignored_destination_is_a_preview_warning() {
    let tmp = personal();
    let root = tmp.path();
    write(root, ".gitignore", ".claude/\n");
    git(root, &["add", ".gitignore"]);
    git(root, &["commit", "-q", "-m", "ignore claude"]);
    let p = plan(root).unwrap();
    let warning = p
        .warnings
        .iter()
        .find(|w| w.starts_with("Git ignores"))
        .expect("warning");
    assert!(
        warning.contains(".claude/skills/ab-coder") && !warning.contains("autobuild.toml"),
        "{warning}"
    );
}

// --- U2 hints ---------------------------------------------------------------------------------

#[test]
fn scan_hints_flags_home_paths_and_credentials() {
    let text = "a = 1\npath = \"/home/alice/x\"\nother = \"~/notes\"\napi_token = \"abc\"\nsecret_env = \"GH\"\n# password = \"x\"\nprose with a token = 'x'\n";
    let hints = scan_hints("autobuild.toml", text.as_bytes(), Some("/home/alice"));
    let lines: Vec<(usize, &str)> = hints.iter().map(|h| (h.line, h.reason.as_str())).collect();
    assert_eq!(
        lines,
        vec![
            (2, "contains your home directory path"),
            (3, "contains a home-relative path (`~/`)"),
            (4, "assigns a credential-like key"),
        ]
    );
    assert!(hints.iter().all(|h| h.file == "autobuild.toml"));
    let no_home = scan_hints("x", text.as_bytes(), None);
    assert!(
        no_home
            .iter()
            .all(|h| h.reason != "contains your home directory path")
    );
    assert_eq!(home_for_hints(Some(String::new())), None);
    assert_eq!(home_for_hints(Some("/".into())), None);
    assert_eq!(home_for_hints(None), None);
    assert_eq!(
        home_for_hints(Some("/home/a".into())).as_deref(),
        Some("/home/a")
    );
}

#[test]
fn plan_hints_scan_the_primary_and_customized_skills_only() {
    let tmp = personal();
    let root = tmp.path();
    append(
        root,
        ".autobuild/autobuild.toml",
        "# notes live in ~/notes\n",
    );
    append(
        root,
        ".autobuild/skills/ab-coder/SKILL.md",
        "github_token = \"ghp_x\"\n",
    );
    append(
        root,
        ".autobuild/skills/.ab-pristine/ab-coder/SKILL.md",
        "~/baseline\n",
    );
    append(root, ".autobuild/skills/ab-lead/SKILL.md", "~/lead\n");
    append(
        root,
        ".autobuild/skills/.ab-pristine/ab-lead/SKILL.md",
        "~/lead\n",
    );
    let p = plan(root).unwrap();
    assert!(
        p.hints
            .iter()
            .any(|h| h.file == "autobuild.toml" && h.reason.contains("~/")),
        "{:?}",
        p.hints
    );
    assert!(
        p.hints.iter().any(
            |h| h.file == ".agents/skills/ab-coder/SKILL.md" && h.reason.contains("credential")
        )
    );
    assert!(
        p.hints
            .iter()
            .all(|h| !h.file.contains(".ab-pristine") && !h.file.contains("ab-lead")),
        "{:?}",
        p.hints
    );
    assert!(p.render().contains("personal values to review"));
}

// --- U3 refusals ------------------------------------------------------------------------------

#[test]
fn a_live_or_unrecognised_supervisor_refuses() {
    let tmp = personal();
    let root = tmp.path();
    {
        let mut b = Board::open_and_init(&board_db_path(root)).unwrap();
        b.take_over_supervisor_lease(None, &SupervisorHolder::current().encode(), 30)
            .unwrap();
    }
    match refuses(root) {
        InitRefusal::SupervisorActive { reason } => {
            assert!(
                reason.contains(&format!("pid {}", std::process::id())),
                "{reason}"
            )
        }
        other => panic!("{other:?}"),
    }
    {
        let mut b = Board::open_and_init(&board_db_path(root)).unwrap();
        let holder = b.observe_supervisor_lease().unwrap().unwrap().holder;
        b.release_supervisor_lease(&holder).unwrap();
        b.take_over_supervisor_lease(None, "someone-else", 30)
            .unwrap();
    }
    match refuses(root) {
        InitRefusal::SupervisorActive { reason } => {
            assert!(reason.contains("unrecognised"), "{reason}")
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn the_board_is_read_fail_closed_and_never_written() {
    let tmp = personal();
    let root = tmp.path();
    let db = board_db_path(root);
    // No `leases` table, then no Board at all: no supervisor.
    fs::remove_file(&db).unwrap();
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch("CREATE TABLE other (a INTEGER);")
        .unwrap();
    let before = snapshot(root, true);
    plan(root).unwrap();
    assert_eq!(snapshot(root, true), before);
    fs::remove_file(&db).unwrap();
    plan(root).unwrap();
    assert!(!exists(&db));

    fs::write(
        &db,
        "definitely not a database, just bytes padded out a little longer",
    )
    .unwrap();
    assert!(matches!(refuses(root), InitRefusal::BoardUnreadable { .. }));
    fs::remove_file(&db).unwrap();
    let elsewhere = TempDir::new().unwrap();
    fs::write(elsewhere.path().join("db"), "x").unwrap();
    symlink(elsewhere.path().join("db"), &db).unwrap();
    match refuses(root) {
        InitRefusal::UnsafePath {
            path, expect_file, ..
        } => {
            assert_eq!(path, ".autobuild/board.db");
            assert!(expect_file);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn read_supervisor_lease_is_read_only() {
    let tmp = TempDir::new().unwrap();
    let db = tmp.path().join("board.db");
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch("CREATE TABLE other (a INTEGER);")
        .unwrap();
    assert!(crate::board::read_supervisor_lease(&db).unwrap().is_none());
    fs::remove_file(&db).unwrap();
    {
        let _b = Board::open_and_init(&db).unwrap();
    }
    assert!(crate::board::read_supervisor_lease(&db).unwrap().is_none());
    {
        let mut b = Board::open_and_init(&db).unwrap();
        b.take_over_supervisor_lease(None, "holder-x", 30).unwrap();
    }
    let before: Vec<_> = fs::read_dir(tmp.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    let lease = crate::board::read_supervisor_lease(&db).unwrap().unwrap();
    assert_eq!(lease.holder, "holder-x");
    let after: Vec<_> = fs::read_dir(tmp.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(before, after, "no -wal / -shm created");
}

fn collision(root: &Path) -> Vec<String> {
    match refuses(root) {
        InitRefusal::PromotionCollision { paths } => paths,
        other => panic!("{other:?}"),
    }
}

#[test]
fn existing_or_tracked_destinations_collide() {
    let tmp = personal();
    fs::create_dir_all(tmp.path().join(".agents/skills/ab-coder")).unwrap();
    assert_eq!(
        collision(tmp.path()),
        vec![".agents/skills/ab-coder (already exists)"]
    );

    let tmp = personal();
    fs::create_dir_all(tmp.path().join(".agents/skills/.ab-pristine/ab-coder")).unwrap();
    assert_eq!(
        collision(tmp.path()),
        vec![".agents/skills/.ab-pristine/ab-coder (already exists)"]
    );

    let tmp = personal();
    write(tmp.path(), ".claude/skills/ab-coder", "not a link");
    let paths = collision(tmp.path());
    assert!(
        paths[0].starts_with(".claude/skills/ab-coder (present and not a link"),
        "{paths:?}"
    );

    let tmp = personal();
    fs::create_dir_all(tmp.path().join(".claude/skills")).unwrap();
    symlink(
        "../../elsewhere/ab-coder",
        tmp.path().join(".claude/skills/ab-coder"),
    )
    .unwrap();
    assert!(collision(tmp.path())[0].starts_with(".claude/skills/ab-coder (present"));

    // Tracked but deleted from the working tree.
    let tmp = personal();
    let root = tmp.path();
    write(root, ".agents/skills/ab-guide/SKILL.md", "team guide\n");
    fs::create_dir_all(root.join(".claude/skills")).unwrap();
    symlink(
        "../../.agents/skills/ab-x",
        root.join(".claude/skills/ab-coder"),
    )
    .unwrap();
    git(root, &["add", ".agents", ".claude"]);
    git(root, &["commit", "-q", "-m", "team"]);
    fs::remove_dir_all(root.join(".agents")).unwrap();
    fs::remove_dir_all(root.join(".claude")).unwrap();
    assert_eq!(
        collision(root),
        vec![
            ".agents/skills/ab-guide/SKILL.md (tracked by Git)",
            ".claude/skills/ab-coder (tracked by Git)",
        ]
    );
}

fn unsafe_path(root: &Path) -> String {
    match refuses(root) {
        InitRefusal::UnsafePath { path, .. } => path,
        other => panic!("{other:?}"),
    }
}

#[test]
fn unsafe_sources_and_destinations_refuse() {
    let elsewhere = TempDir::new().unwrap();
    fs::create_dir_all(elsewhere.path().join("d")).unwrap();

    let tmp = personal();
    symlink(elsewhere.path().join("d"), tmp.path().join(".agents")).unwrap();
    assert_eq!(unsafe_path(tmp.path()), ".agents");

    let tmp = personal();
    fs::create_dir_all(tmp.path().join(".agents")).unwrap();
    fs::create_dir_all(tmp.path().join(".claude/skills")).unwrap();
    symlink("../.claude/skills", tmp.path().join(".agents/skills")).unwrap();
    assert_eq!(unsafe_path(tmp.path()), ".agents/skills");

    let tmp = personal();
    write(tmp.path(), ".claude", "file");
    assert_eq!(unsafe_path(tmp.path()), ".claude");

    let tmp = personal();
    write(tmp.path(), ".claude/skills", "file");
    assert_eq!(unsafe_path(tmp.path()), ".claude/skills");

    let tmp = personal();
    let role = tmp.path().join(".autobuild/skills/ab-lead");
    fs::rename(&role, elsewhere.path().join("ab-lead")).unwrap();
    symlink(elsewhere.path().join("ab-lead"), &role).unwrap();
    assert_eq!(unsafe_path(tmp.path()), ".autobuild/skills/ab-lead");

    let tmp = personal();
    let primary = tmp.path().join(".autobuild/autobuild.toml");
    fs::rename(&primary, elsewhere.path().join("autobuild.toml")).unwrap();
    symlink(elsewhere.path().join("autobuild.toml"), &primary).unwrap();
    match refuses(tmp.path()) {
        InitRefusal::UnsafePath {
            path, expect_file, ..
        } => {
            assert_eq!(path, ".autobuild/autobuild.toml");
            assert!(expect_file);
        }
        other => panic!("{other:?}"),
    }
}

fn invalid_file(root: &Path) -> String {
    match refuses(root) {
        InitRefusal::PromotionInvalidConfig { file, .. } => file,
        other => panic!("{other:?}"),
    }
}

#[test]
fn invalid_configs_refuse_naming_the_file() {
    let tmp = personal();
    write(tmp.path(), ".autobuild/autobuild.toml", "base_branch = \n");
    assert_eq!(invalid_file(tmp.path()), ".autobuild/autobuild.toml");

    let tmp = personal();
    append(
        tmp.path(),
        ".autobuild/autobuild.toml",
        "\n[ui]\ntui = \"sometimes\"\n",
    );
    assert_eq!(invalid_file(tmp.path()), ".autobuild/autobuild.toml");

    let tmp = personal();
    write(
        tmp.path(),
        ".autobuild/local.toml",
        "[runtime]\nmax_concurrent_turns = \"many\"\n",
    );
    assert_eq!(invalid_file(tmp.path()), ".autobuild/local.toml");
}

#[test]
fn unresolved_skill_upgrades_refuse() {
    let record = "{\"version\":1,\"record_id\":\"skp_eeeeeeeeeeee\",\"root\":\"/some/worktree\",\"updated_run\":\"sku_eeeeeeeeeeee\",\"entries\":[]}";
    for (dir, kind) in [
        (
            ".autobuild/skills-upgrade/personal/pending",
            LayoutKind::Personal,
        ),
        (".autobuild/skills-upgrade/pending", LayoutKind::Shared),
    ] {
        let tmp = personal();
        write(tmp.path(), &format!("{dir}/skp_eeeeeeeeeeee.json"), record);
        assert_eq!(
            refuses(tmp.path()),
            InitRefusal::UnresolvedUpgrade { kind, err: None }
        );
        let tmp = personal();
        write(tmp.path(), &format!("{dir}/garbage.json"), "not json");
        match refuses(tmp.path()) {
            InitRefusal::UnresolvedUpgrade {
                kind: k,
                err: Some(_),
            } => assert_eq!(k, kind),
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn only_a_personal_basis_is_promoted() {
    let tmp = personal();
    write(tmp.path(), "autobuild.toml", "base_branch = \"main\"\n");
    assert!(matches!(refuses(tmp.path()), InitRefusal::Conflict(_)));

    let tmp = TempDir::new().unwrap();
    git(tmp.path(), &["init", "-q"]);
    run_mechanical(
        tmp.path(),
        &InitOptions {
            shared: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        refuses(tmp.path()),
        InitRefusal::NothingToPromote {
            basis: LayoutBasis::SharedPrimary
        }
    );
}

// --- U4 success -------------------------------------------------------------------------------

fn count(root: &Path, table: &str) -> i64 {
    rusqlite::Connection::open(board_db_path(root))
        .unwrap()
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
        .unwrap()
}

#[test]
fn execute_exports_and_retires_the_personal_primary() {
    for with_board in [true, false] {
        let tmp = personal();
        let root = tmp.path();
        write(root, ".autobuild/local.toml", "# marker-LOCAL\n");
        write(root, ".autobuild/skills/my-skill/SKILL.md", "mine\n");
        if with_board {
            let mut b = Board::open_and_init(&board_db_path(root)).unwrap();
            b.post_message("general", None, "user", "hello", &[])
                .unwrap();
        } else {
            fs::remove_file(board_db_path(root)).unwrap();
        }
        let messages = with_board.then(|| count(root, "messages"));
        let primary = fs::read(root.join(".autobuild/autobuild.toml")).unwrap();
        let personal_before: BTreeMap<_, _> = snapshot(root, false)
            .into_iter()
            .filter(|(p, _)| p.starts_with(".autobuild/skills") || p.ends_with("local.toml"))
            .collect();
        let head = git(root, &["rev-parse", "HEAD"]);

        let p = plan(root).unwrap();
        let seen = Cell::new(false);
        let mut f = Faults {
            before: Some(Box::new(|step, root: &Path| {
                if step == Step::Write(0) {
                    let lease = lease(root).expect("lease held while exporting");
                    let holder = SupervisorHolder::parse(&lease.holder).unwrap();
                    assert_eq!(holder.pid, std::process::id());
                    let mut other = Board::open(&board_db_path(root)).unwrap();
                    let err = crate::supervisor::lifecycle::acquire_supervisor_lease(
                        &mut other,
                        &SupervisorHolder::current(),
                    )
                    .unwrap_err();
                    assert!(
                        err.to_string()
                            .contains(&format!("another process (pid {})", holder.pid))
                    );
                    assert_eq!(
                        other.observe_supervisor_lease().unwrap().unwrap().holder,
                        lease.holder
                    );
                    seen.set(true);
                }
            })),
            ..Default::default()
        };
        let report = execute_with(&p, &mut f).unwrap();
        drop(f);
        assert!(seen.get());

        for file in &p.files {
            assert_eq!(
                fs::read(root.join(&file.to)).unwrap(),
                fs::read(root.join(&file.from)).unwrap(),
                "{}",
                file.to
            );
        }
        assert!(
            fs::read_to_string(root.join(".agents/skills/ab-coder/SKILL.md"))
                .unwrap()
                .ends_with(CUSTOM)
        );
        assert_eq!(fs::read(root.join("autobuild.toml")).unwrap(), primary);
        assert!(!exists(&root.join(".autobuild/autobuild.toml")));
        assert_eq!(fs::read(root.join(&report.backup)).unwrap(), primary);
        assert!(
            report.backup.starts_with(".autobuild/promoted/")
                && report.backup.ends_with("/autobuild.toml")
        );
        let personal_after: BTreeMap<_, _> = snapshot(root, false)
            .into_iter()
            .filter(|(p, _)| p.starts_with(".autobuild/skills") || p.ends_with("local.toml"))
            .collect();
        assert_eq!(personal_after, personal_before);
        for link in &p.links {
            assert_eq!(
                fs::read_link(root.join(link)).unwrap().to_string_lossy(),
                link_target(link)
            );
        }
        assert!(root.join(".claude/skills/ab-coder/SKILL.md").is_file());
        assert!(lease(root).is_none());
        if let Some(messages) = messages {
            assert_eq!(count(root, "messages"), messages);
        } else {
            assert!(
                report
                    .warnings
                    .iter()
                    .any(|w| w.contains("created .autobuild/board.db"))
            );
        }
        assert_eq!(git(root, &["diff", "--cached", "--name-only"]), "");
        assert_eq!(git(root, &["rev-parse", "HEAD"]), head);
        assert_eq!(basis(root), LayoutBasis::SharedPrimary);
        assert_eq!(journal_state(root, &report.journal), STATE_COMPLETE);
        assert_eq!(unfinished(root).unwrap(), None);
        assert!(
            report
                .review
                .contains(&".agents/skills/ab-coder/".to_string())
        );
        assert!(report.render().contains("did not stage, commit or push"));

        // The printed restore commands bring the personal setup back.
        let out = Command::new("sh")
            .args(["-c", &report.restore.join(" && ")])
            .current_dir(root)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(basis(root), LayoutBasis::PersonalPrimary);
        for d in [".agents", ".claude", "autobuild.toml"] {
            assert!(!exists(&root.join(d)), "{d}");
        }
        assert_eq!(fs::read_dir(root.join(PROMOTED_DIR)).unwrap().count(), 0);
    }
}

#[test]
fn claude_links_follow_the_primary_or_effective_config() {
    // Codex everywhere and no `.claude`: no links, no `.claude` directories.
    let tmp = personal();
    write(tmp.path(), ".autobuild/autobuild.toml", CODEX_PRIMARY);
    let p = plan(tmp.path()).unwrap();
    assert_eq!(p.claude, ClaudeLinks::NotUsed);
    assert!(p.links.is_empty() && !p.dirs_to_create.iter().any(|d| d.starts_with(".claude")));

    // The team primary uses codex, but `local.toml` enables claude.
    write(tmp.path(), ".autobuild/local.toml", CLAUDE_LOCAL);
    assert!(!plan(tmp.path()).unwrap().links.is_empty());

    // The team primary uses claude; `local.toml` switches this checkout to codex.
    let tmp = personal();
    write(tmp.path(), ".autobuild/local.toml", CODEX_LOCAL);
    assert!(!plan(tmp.path()).unwrap().links.is_empty());
}

#[test]
fn claude_aliases_skips_and_kept_links() {
    // `.claude/skills -> ../.agents/skills` with `.agents/skills` absent: aliased.
    let tmp = personal();
    let root = tmp.path();
    fs::create_dir_all(root.join(".claude")).unwrap();
    symlink("../.agents/skills", root.join(".claude/skills")).unwrap();
    let p = plan(root).unwrap();
    assert_eq!(p.claude, ClaudeLinks::Aliased);
    assert!(p.links.is_empty());
    execute(&p).unwrap();
    assert!(root.join(".claude/skills/ab-coder/SKILL.md").is_file());

    // A `.claude` link that does not alias `.agents/skills`: skipped with a warning.
    let tmp = personal();
    let elsewhere = TempDir::new().unwrap();
    symlink(elsewhere.path(), tmp.path().join(".claude")).unwrap();
    let p = plan(tmp.path()).unwrap();
    assert!(matches!(p.claude, ClaudeLinks::Skipped { .. }));
    assert!(p.links.is_empty());
    assert!(
        p.warnings
            .iter()
            .any(|w| w.contains(".claude is a symlink not aliasing"))
    );

    // An exact link is kept untouched; the others are created.
    let tmp = personal();
    let root = tmp.path();
    fs::create_dir_all(root.join(".claude/skills")).unwrap();
    symlink(
        "../../.agents/skills/ab-coder",
        root.join(".claude/skills/ab-coder"),
    )
    .unwrap();
    let p = plan(root).unwrap();
    assert_eq!(p.kept_links, vec![".claude/skills/ab-coder"]);
    assert!(!p.links.contains(&".claude/skills/ab-coder".to_string()));
    assert!(!p.dirs_to_create.iter().any(|d| d.starts_with(".claude")));
    let report = execute(&p).unwrap();
    assert!(
        !report
            .claude_links
            .contains(&".claude/skills/ab-coder".to_string())
    );
    assert!(root.join(".claude/skills/ab-lead").exists());
}

// --- U5 failure injection ---------------------------------------------------------------------

#[test]
fn every_failure_before_the_commit_point_rolls_back_exactly() {
    for populated in [false, true] {
        let tmp = personal();
        let root = tmp.path();
        fs::create_dir_all(root.join(".agents/skills")).unwrap();
        fs::create_dir_all(root.join(".claude")).unwrap();
        if populated {
            write(root, ".agents/skills/team-skill/SKILL.md", "team\n");
            write(root, ".claude/settings.json", "{}\n");
            write(root, "README.md", "# edited\n");
            write(root, "notes.txt", "untracked\n");
        }
        let base = snapshot(root, false);
        let p = plan(root).unwrap();
        for step in all_steps(&p) {
            let err = execute_with(&p, &mut faults(Some(step), None)).unwrap_err();
            assert!(
                matches!(err, PromoteError::RolledBack { .. }),
                "{step:?}: {err:?}"
            );
            assert_eq!(snapshot(root, false), base, "{step:?}");
            assert_eq!(basis(root), LayoutBasis::PersonalPrimary);
            assert!(lease(root).is_none());
        }

        // A failure after the commit point only warns.
        let report = execute_with(&p, &mut faults(Some(Step::Finalize), None)).unwrap();
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("not marked complete")),
            "{:?}",
            report.warnings
        );
        assert_eq!(journal_state(root, &report.journal), STATE_EXPORTING);
        assert_eq!(unfinished(root).unwrap(), None);
        let rerun = run_mechanical(root, &InitOptions::default()).unwrap();
        assert_eq!(rerun.layout.basis, LayoutBasis::SharedPrimary);
    }
}

// --- U6 changed during rollback ---------------------------------------------------------------

#[test]
fn a_file_edited_during_the_promotion_is_kept_and_reported() {
    let tmp = personal();
    let root = tmp.path();
    let p = plan(root).unwrap();
    let edited = p.files[0].to.clone();
    let mut f = Faults {
        fail_before: Some(Step::Primary),
        stop_before: None,
        before: Some(Box::new(|step, root: &Path| {
            if step == Step::Primary {
                fs::write(root.join(&edited), "edited by someone\n").unwrap();
            }
        })),
    };
    let err = execute_with(&p, &mut f).unwrap_err();
    drop(f);
    let PromoteError::Incomplete {
        leftovers,
        recovery,
        ..
    } = err
    else {
        panic!("{err:?}");
    };
    assert!(leftovers.iter().any(|l| l.path == edited), "{leftovers:?}");
    assert!(!recovery.is_empty());
    assert_eq!(
        fs::read_to_string(root.join(&edited)).unwrap(),
        "edited by someone\n"
    );
    let i = unfinished(root).unwrap().expect("journal kept");
    assert_eq!(i.changed, vec![edited.clone()]);
    assert!(
        i.matching.is_empty(),
        "the other files were removed: {:?}",
        i.matching
    );
    assert!(matches!(
        plan(root),
        Err(InitRefusal::PromotionInterrupted(_))
    ));
}

// --- U7 interruption --------------------------------------------------------------------------

fn sh(root: &Path, commands: &[String]) {
    let out = Command::new("sh")
        .args(["-c", &commands.join(" && ")])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(out.status.success(), "{commands:?}: {out:?}");
}

fn without_promoted(mut snap: BTreeMap<PathBuf, String>) -> BTreeMap<PathBuf, String> {
    snap.remove(Path::new(PROMOTED_DIR));
    snap
}

#[test]
fn interrupted_promotions_refuse_with_working_recovery_commands() {
    let tmp = personal();
    let root = tmp.path();
    let base = snapshot(root, false);
    let p = plan(root).unwrap();
    let last = p.files.len() - 1;

    let err = execute_with(&p, &mut faults(None, Some(Step::Journal))).unwrap_err();
    assert_eq!(err, PromoteError::Stopped);
    assert_eq!(unfinished(root).unwrap(), None);
    assert_eq!(snapshot(root, false), base);

    for step in [
        Step::Dirs,
        Step::Write(0),
        Step::Write(last),
        Step::Links,
        Step::Primary,
        Step::Retire,
    ] {
        let p = plan(root).unwrap();
        let err = execute_with(&p, &mut faults(None, Some(step))).unwrap_err();
        assert_eq!(err, PromoteError::Stopped, "{step:?}");
        assert!(lease(root).is_none());
        let i = unfinished(root)
            .unwrap()
            .unwrap_or_else(|| panic!("{step:?}"));
        assert!(i.changed.is_empty(), "{step:?}: {i:?}");
        assert_eq!(i.primary_matches, step == Step::Retire, "{step:?}");
        for opts in [
            InitOptions::default(),
            InitOptions {
                shared: true,
                ..Default::default()
            },
        ] {
            let err = run_mechanical(root, &opts).unwrap_err();
            match err.downcast_ref::<InitRefusal>() {
                Some(InitRefusal::PromotionInterrupted(found)) => assert_eq!(**found, i),
                other => panic!("{step:?}: {other:?}"),
            }
        }
        match plan(root) {
            Err(InitRefusal::PromotionInterrupted(found)) => {
                assert_eq!(*found, i);
                let remedy = InitRefusal::PromotionInterrupted(found).remedy();
                assert!(remedy.contains(&i.recovery.join(" && ")), "{remedy}");
            }
            other => panic!("{step:?}: {other:?}"),
        }
        sh(root, &i.recovery);
        assert_eq!(without_promoted(snapshot(root, false)), base, "{step:?}");
        assert_eq!(basis(root), LayoutBasis::PersonalPrimary);
    }

    let p = plan(root).unwrap();
    let err = execute_with(&p, &mut faults(None, Some(Step::Finalize))).unwrap_err();
    assert_eq!(err, PromoteError::Stopped);
    assert_eq!(unfinished(root).unwrap(), None);
    assert_eq!(basis(root), LayoutBasis::SharedPrimary);
}

#[test]
fn unreadable_or_linked_journals_fail_closed() {
    let tmp = personal();
    let root = tmp.path();
    write(root, ".autobuild/promoted/x/promotion.json", "garbage");
    assert!(matches!(
        unfinished(root),
        Err(InitRefusal::PromotionJournalUnreadable { .. })
    ));
    assert!(matches!(
        refuses(root),
        InitRefusal::PromotionJournalUnreadable { .. }
    ));
    let mut j = serde_json::json!({
        "version": 2, "ab_version": "x", "started_at": "x", "state": "exporting",
        "backup": "autobuild.toml",
        "primary": {"path": "autobuild.toml", "sha256": "0".repeat(64)},
        "files": [], "links": [], "dirs": []
    });
    write(root, ".autobuild/promoted/x/promotion.json", &j.to_string());
    assert!(matches!(
        unfinished(root),
        Err(InitRefusal::PromotionJournalUnreadable { .. })
    ));
    j["version"] = 1.into();
    j["files"] = serde_json::json!([{"path": "../outside", "sha256": "0".repeat(64)}]);
    write(root, ".autobuild/promoted/x/promotion.json", &j.to_string());
    assert!(matches!(
        unfinished(root),
        Err(InitRefusal::PromotionJournalUnreadable { .. })
    ));
    j["files"] = serde_json::json!([]);
    j["state"] = "complete".into();
    write(root, ".autobuild/promoted/x/promotion.json", &j.to_string());
    assert_eq!(unfinished(root).unwrap(), None);

    // A symlinked child, then a symlinked `.autobuild/promoted`.
    let elsewhere = TempDir::new().unwrap();
    symlink(elsewhere.path(), root.join(".autobuild/promoted/y")).unwrap();
    assert!(matches!(
        unfinished(root),
        Err(InitRefusal::UnsafePath { .. })
    ));
    fs::remove_dir_all(root.join(PROMOTED_DIR)).unwrap();
    symlink(elsewhere.path(), root.join(PROMOTED_DIR)).unwrap();
    match unfinished(root) {
        Err(InitRefusal::UnsafePath { path, .. }) => assert_eq!(path, PROMOTED_DIR),
        other => panic!("{other:?}"),
    }
}

// --- U8 race ----------------------------------------------------------------------------------

#[test]
fn a_team_primary_that_appears_mid_export_is_never_overwritten() {
    for same in [true, false] {
        let tmp = personal();
        let root = tmp.path();
        let p = plan(root).unwrap();
        let ours = fs::read(root.join(".autobuild/autobuild.toml")).unwrap();
        let theirs = if same {
            ours.clone()
        } else {
            b"base_branch = \"main\"\n".to_vec()
        };
        let theirs_hook = theirs.clone();
        let mut f = Faults {
            fail_before: None,
            stop_before: None,
            before: Some(Box::new(move |step, root: &Path| {
                if step == Step::Primary {
                    fs::write(root.join("autobuild.toml"), &theirs_hook).unwrap();
                }
            })),
        };
        let err = execute_with(&p, &mut f).unwrap_err();
        assert!(matches!(err, PromoteError::RolledBack { .. }), "{err:?}");
        assert_eq!(fs::read(root.join("autobuild.toml")).unwrap(), theirs);
        assert_eq!(
            fs::read(root.join(".autobuild/autobuild.toml")).unwrap(),
            ours
        );
        assert!(!exists(&root.join(".agents")));
    }
}

// --- U9 confirmation --------------------------------------------------------------------------

#[test]
fn confirmation_table_and_answers() {
    for json in [false, true] {
        for interactive in [false, true] {
            assert_eq!(confirmation(true, json, interactive), Confirm::Yes);
        }
    }
    assert_eq!(confirmation(false, false, true), Confirm::Prompt);
    assert_eq!(confirmation(false, true, true), Confirm::Refuse);
    assert_eq!(confirmation(false, false, false), Confirm::Refuse);
    assert_eq!(confirmation(false, true, false), Confirm::Refuse);
    let answer = |s: &str| read_confirmation(&mut s.as_bytes()).unwrap();
    assert!(answer("y\n") && answer("YES\n") && answer(" Yes \n"));
    assert!(!answer("n\n") && !answer("\n") && !answer("") && !answer("yep\n"));
}

// --- U10 refusals and plan identity -----------------------------------------------------------

#[test]
fn every_new_refusal_has_a_message_and_a_remedy() {
    let interrupted = Interrupted {
        journal: ".autobuild/promoted/s/promotion.json".into(),
        dir: ".autobuild/promoted/s".into(),
        matching: vec![],
        changed: vec![".agents/skills/ab-coder/SKILL.md".into()],
        primary_matches: false,
        dirs: vec![],
        recovery: vec!["rm -r -- .autobuild/promoted/s".into()],
        note: None,
    };
    let cases: Vec<(InitRefusal, &str, &str)> = vec![
        (
            InitRefusal::PromotionRequired {
                personal: "/r/.autobuild/autobuild.toml".into(),
            },
            "promotion",
            "ab init --shared",
        ),
        (
            InitRefusal::NothingToPromote {
                basis: LayoutBasis::Fresh,
            },
            "no personal setup",
            "ab init --shared",
        ),
        (
            InitRefusal::PromotionWithOverwrite,
            "--overwrite-skills",
            "without `--overwrite-skills`",
        ),
        (
            InitRefusal::ConfirmationRequired,
            "confirmation",
            "ab init --shared --yes",
        ),
        (
            InitRefusal::SupervisorActive {
                reason: "pid 7".into(),
            },
            "pid 7",
            "stop `ab up`",
        ),
        (
            InitRefusal::BoardUnreadable { err: "bad".into() },
            "bad",
            "board.db*",
        ),
        (
            InitRefusal::PromotionCollision {
                paths: vec!["autobuild.toml (already exists)".into()],
            },
            "autobuild.toml (already exists)",
            "never overwrites",
        ),
        (
            InitRefusal::PromotionInvalidConfig {
                file: ".autobuild/local.toml".into(),
                err: "e".into(),
            },
            ".autobuild/local.toml",
            "fix .autobuild/local.toml",
        ),
        (
            InitRefusal::UnresolvedUpgrade {
                kind: LayoutKind::Personal,
                err: None,
            },
            "personal skill upgrade",
            "ab skills upgrade --check",
        ),
        (
            InitRefusal::UnresolvedUpgrade {
                kind: LayoutKind::Shared,
                err: Some("boom".into()),
            },
            "boom",
            "ab skills upgrade",
        ),
        (InitRefusal::PromotionPlanChanged, "changed", "preview"),
        (
            InitRefusal::PromotionInterrupted(Box::new(interrupted)),
            ".agents/skills/ab-coder/SKILL.md",
            "rm -r -- .autobuild/promoted/s",
        ),
        (
            InitRefusal::PromotionJournalUnreadable {
                path: "j.json".into(),
                err: "x".into(),
            },
            "j.json",
            "inspect j.json",
        ),
        (
            InitRefusal::UnsafePath {
                path: ".agents".into(),
                fault: ".agents is a symlink".into(),
                expect_file: false,
            },
            "unsafe path: .agents is a symlink",
            "real directory",
        ),
    ];
    for (refusal, in_message, in_remedy) in cases {
        assert!(
            refusal.message().contains(in_message),
            "{refusal:?}: {}",
            refusal.message()
        );
        assert!(
            refusal.remedy().contains(in_remedy),
            "{refusal:?}: {}",
            refusal.remedy()
        );
    }
    assert!(
        !InitRefusal::UnsafePath {
            path: "x".into(),
            fault: "f".into(),
            expect_file: true
        }
        .message()
        .contains("personal")
    );
}

#[test]
fn execute_refuses_a_changed_setup_but_not_a_slow_answer() {
    let tmp = personal();
    let root = tmp.path();
    let p = plan(root).unwrap();
    append(root, ".autobuild/skills/ab-coder/SKILL.md", "more\n");
    let before = snapshot(root, false);
    assert_eq!(
        execute(&p).unwrap_err(),
        PromoteError::Refused(InitRefusal::PromotionPlanChanged)
    );
    assert_eq!(snapshot(root, false), before);
    assert!(lease(root).is_none());

    let p = plan(root).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    execute(&p).unwrap();
    assert_eq!(basis(root), LayoutBasis::SharedPrimary);
}

#[test]
fn a_supervisor_started_after_the_preview_refuses_execute() {
    let tmp = personal();
    let root = tmp.path();
    let p = plan(root).unwrap();
    {
        let mut b = Board::open_and_init(&board_db_path(root)).unwrap();
        b.take_over_supervisor_lease(None, "someone-else", 30)
            .unwrap();
    }
    let before = snapshot(root, false);
    assert!(matches!(
        execute(&p).unwrap_err(),
        PromoteError::Refused(InitRefusal::SupervisorActive { .. })
    ));
    assert_eq!(snapshot(root, false), before);
    assert_eq!(lease(root).unwrap().holder, "someone-else");
}

/// Doctor must report the scanner's exact guidance without mutating recovery evidence.
fn doctor_promotion(root: &Path) {
    let before = snapshot(root, true);
    let env = crate::doctor::DoctorEnv {
        path: Some("".into()),
        var: Box::new(|_| None),
    };
    let report = crate::doctor::run(root, &env).report;
    let check = report.checks.iter().find(|c| c.id == "setup.promotion");
    match unfinished(root) {
        Ok(None) => assert!(check.is_none()),
        result => {
            let (refusal, commands) = match result {
                Ok(Some(i)) => {
                    let commands = i.recovery.clone();
                    (InitRefusal::PromotionInterrupted(Box::new(i)), commands)
                }
                Err(r) => (r, Vec::new()),
                _ => unreachable!(),
            };
            let check = check.expect("promotion diagnostic");
            assert_eq!(check.status, crate::doctor::Status::Error);
            assert_eq!(check.summary, refusal.message());
            assert_eq!(check.hint.as_deref(), Some(refusal.remedy().as_str()));
            assert_eq!(check.commands, commands);
            assert!(!report.ok);
            assert_ne!(report.state, crate::doctor::RepoState::Healthy);
        }
    }
    assert_eq!(snapshot(root, true), before);
}

#[test]
fn doctor_reports_interrupted_export_and_changed_paths_read_only() {
    let tmp = personal();
    let root = tmp.path();
    doctor_promotion(root);
    let p = plan(root).unwrap();
    assert_eq!(
        execute_with(&p, &mut faults(None, Some(Step::Write(1)))),
        Err(PromoteError::Stopped)
    );
    assert!(root.join(".autobuild/autobuild.toml").exists());
    doctor_promotion(root);
    write(root, &p.files[0].to, "changed by user");
    let i = unfinished(root).unwrap().unwrap();
    assert!(i.changed.contains(&p.files[0].to));
    assert!(!i.recovery.iter().any(|c| c.contains(&p.files[0].to)));
    doctor_promotion(root);
    // Layout conflicts and invalid configuration must not hide the journal.
    write(root, "autobuild.toml", "invalid = [");
    doctor_promotion(root);
    fs::remove_file(root.join("autobuild.toml")).unwrap();
    write(root, ".autobuild/autobuild.toml", "invalid = [");
    doctor_promotion(root);
}

#[test]
fn doctor_reports_unreadable_journals_and_respects_commit_point() {
    let tmp = personal();
    let root = tmp.path();
    let p = plan(root).unwrap();
    let dir = ".autobuild/promoted/test";
    let rel = format!("{dir}/{JOURNAL_FILE}");
    write(root, &rel, "invalid json");
    doctor_promotion(root);
    let mut journal = Journal::new(&p);
    journal.version += 1;
    fs::write(root.join(&rel), journal.to_bytes()).unwrap();
    doctor_promotion(root);
    journal.version = JOURNAL_VERSION;
    journal.state = STATE_COMPLETE.into();
    fs::write(root.join(&rel), journal.to_bytes()).unwrap();
    doctor_promotion(root);
    journal.state = STATE_EXPORTING.into();
    fs::write(root.join(&rel), journal.to_bytes()).unwrap();
    fs::write(root.join(dir).join(CONFIG_FILE), &p.primary).unwrap();
    assert!(unfinished(root).unwrap().is_none());
    doctor_promotion(root);
    fs::remove_dir_all(root.join(PROMOTED_DIR)).unwrap();
    let external = TempDir::new().unwrap();
    symlink(external.path(), root.join(PROMOTED_DIR)).unwrap();
    doctor_promotion(root);
}

#[test]
fn link_classification_rejects_redirected_ancestors_and_preserves_external_leaf() {
    let rel = ".claude/skills/ab-coder";
    let target = link_target(rel);
    for ancestor in [".claude", ".claude/skills"] {
        let tmp = personal();
        let root = tmp.path();
        let p = plan(root).unwrap();
        assert!(classify_link(root, rel, &target) == Found::Absent);
        fs::create_dir_all(root.join(".claude/skills")).unwrap();
        symlink(&target, root.join(rel)).unwrap();
        assert!(classify_link(root, rel, &target) == Found::Matches);
        assert!(classify_link(root, rel, "wrong") == Found::Changed);

        let external = TempDir::new().unwrap();
        let leaf = if ancestor == ".claude" {
            "skills/ab-coder"
        } else {
            "ab-coder"
        };
        fs::rename(root.join(ancestor), external.path().join("moved")).unwrap();
        symlink(external.path().join("moved"), root.join(ancestor)).unwrap();
        let before = snapshot(external.path(), true);
        assert!(classify_link(root, rel, &target) == Found::Changed);
        let mut journal = Journal::new(&p);
        journal.links = vec![JournalLink {
            path: rel.into(),
            target: target.clone(),
        }];
        let i = interrupted(root, ".autobuild/promoted/test", &journal);
        assert!(i.changed.contains(&rel.to_string()));
        assert!(!i.matching.contains(&rel.to_string()));
        assert!(
            !i.recovery
                .iter()
                .any(|c| c.starts_with("rm --") && c.contains(rel))
        );
        let done = Done {
            created_links: vec![rel.into()],
            ..Default::default()
        };
        assert!(matches!(
            rollback(&p, &done, "test".into()),
            PromoteError::Incomplete { .. }
        ));
        assert_eq!(snapshot(external.path(), true), before);
        assert!(external.path().join("moved").join(leaf).is_symlink());
    }
}

#[test]
fn rollback_cleans_only_created_empty_promoted_parent_without_journal_dir() {
    for (created, nonempty, leftover) in [
        (true, false, false),
        (false, false, false),
        (true, true, false),
        (true, false, true),
    ] {
        let tmp = personal();
        let root = tmp.path();
        let p = plan(root).unwrap();
        fs::create_dir_all(root.join(PROMOTED_DIR)).unwrap();
        if nonempty {
            write(root, ".autobuild/promoted/evidence", "keep");
        }
        let mut done = Done {
            created_promoted_parent: created,
            ..Default::default()
        };
        if leftover {
            write(root, &p.files[0].to, "changed");
            done.written_files.push(0);
        }
        let result = rollback(&p, &done, "test".into());
        assert_eq!(
            matches!(result, PromoteError::Incomplete { .. }),
            nonempty || leftover
        );
        assert_eq!(
            root.join(PROMOTED_DIR).exists(),
            !created || nonempty || leftover
        );
    }
}

#[test]
fn success_report_groups_personal_values_after_review_paths_only_when_present() {
    let tmp = personal();
    let root = tmp.path();
    append(
        root,
        ".autobuild/skills/ab-coder/SKILL.md",
        "\nReview ~/private\n",
    );
    let p = plan(root).unwrap();
    let mut report = execute(&p).unwrap();
    let rendered = report.render();
    let heading = rendered.find("  personal values to review:\n").unwrap();
    for path in &report.review {
        assert!(rendered.find(&format!("  {path}\n")).unwrap() < heading);
    }
    for hint in &report.hints {
        assert!(
            rendered
                .find(&format!(
                    "    {}:{}: {}\n",
                    hint.file, hint.line, hint.reason
                ))
                .unwrap()
                > heading
        );
    }
    report.hints.clear();
    assert!(!report.render().contains("personal values to review:"));
}

// --- Retiring `ab skills install --local` links (setup §5) -----------------------------------

/// A personal setup with `ab skills install --local` links (claude runner: both locations).
fn personal_with_local_links() -> TempDir {
    let tmp = personal();
    crate::external_skills::local::install(tmp.path(), Some(&Config::default()), false).unwrap();
    tmp
}

const LOCAL_LINKS: [&str; 4] = [
    ".agents/skills/ab-guide",
    ".agents/skills/ab-tickets",
    ".claude/skills/ab-guide",
    ".claude/skills/ab-tickets",
];

fn exclude_file(root: &Path) -> String {
    fs::read_to_string(root.join(".git/info/exclude")).unwrap()
}

#[test]
fn plan_retires_local_discovery_links_instead_of_colliding() {
    let tmp = personal_with_local_links();
    let root = tmp.path();
    let p = plan(root).unwrap();
    let retired: Vec<&str> = p.retired_links.iter().map(|l| l.path.as_str()).collect();
    assert_eq!(retired, LOCAL_LINKS);
    assert_eq!(
        p.retired_excludes,
        LOCAL_LINKS
            .iter()
            .map(|l| format!("/{l}"))
            .collect::<Vec<_>>()
    );
    // `ab-guide` has `references/`: both directories are created after the link goes.
    for d in [
        ".agents/skills/ab-guide",
        ".agents/skills/ab-guide/references",
    ] {
        assert!(p.dirs_to_create.contains(&d.to_string()), "{d}: {p:#?}");
    }
    // The retired `.claude` links are replaced by shared ones.
    assert!(p.links.contains(&".claude/skills/ab-guide".to_string()));
    assert!(
        p.warnings
            .iter()
            .all(|w| !w.contains("Git ignores") && !w.contains("could not check")),
        "{:?}",
        p.warnings
    );
    let render = p.render();
    assert!(
        render.contains("retire personal discovery links"),
        "{render}"
    );

    // A `.gitignore` rule for the same path is not ours: the warning stays.
    write(root, ".gitignore", "/.agents/skills/ab-guide\n");
    let p = plan(root).unwrap();
    assert!(
        p.warnings
            .iter()
            .any(|w| w.contains("Git ignores") && w.contains(".agents/skills/ab-guide")),
        "{:?}",
        p.warnings
    );
}

#[test]
fn plan_retires_a_dangling_link_and_refuses_a_tracked_one() {
    let tmp = personal_with_local_links();
    let root = tmp.path();
    // `ab-tickets` is missing from the personal setup: its links dangle and still retire.
    fs::remove_dir_all(root.join(".autobuild/skills/ab-tickets")).unwrap();
    fs::remove_dir_all(root.join(".autobuild/skills/.ab-pristine/ab-tickets")).unwrap();
    let p = plan(root).unwrap();
    assert!(!p.skills().contains(&"ab-tickets".to_string()));
    assert!(
        p.retired_links
            .iter()
            .any(|l| l.path == ".agents/skills/ab-tickets")
    );

    let tmp = personal_with_local_links();
    let root = tmp.path();
    git(root, &["add", "-f", ".agents/skills/ab-tickets"]);
    let paths = collision(root);
    assert!(
        paths.contains(&".agents/skills/ab-tickets (tracked by Git)".to_string()),
        "{paths:?}"
    );
}

#[test]
fn execute_retires_local_links_and_exports_real_files() {
    let tmp = personal_with_local_links();
    let root = tmp.path();
    append(root, ".git/info/exclude", "/mine\n");
    let p = plan(root).unwrap();
    let report = execute(&p).unwrap();
    assert_eq!(report.retired_links, LOCAL_LINKS);
    for rel in [
        ".agents/skills/ab-guide/SKILL.md",
        ".agents/skills/ab-guide/references/cli.md",
        ".agents/skills/ab-tickets/SKILL.md",
    ] {
        let meta = fs::symlink_metadata(root.join(rel)).unwrap();
        assert!(meta.file_type().is_file(), "{rel}");
    }
    for dir in [".agents/skills/ab-guide", ".agents/skills/ab-tickets"] {
        assert!(fs::symlink_metadata(root.join(dir)).unwrap().is_dir());
    }
    assert_eq!(
        fs::read_link(root.join(".claude/skills/ab-guide")).unwrap(),
        Path::new("../../.agents/skills/ab-guide")
    );
    let exclude = exclude_file(root);
    assert!(!exclude.contains("/.agents/skills/ab-"), "{exclude}");
    assert!(!exclude.contains("/.claude/skills/ab-"), "{exclude}");
    assert!(exclude.contains("/mine\n"));
    assert_eq!(basis(root), LayoutBasis::SharedPrimary);
    assert!(
        report
            .restore
            .last()
            .is_some_and(|c| c == "ab skills install --local")
    );
    assert!(report.render().contains("retired personal discovery links"));
}

#[test]
fn rollback_restores_retired_links_and_exclude_lines() {
    for step in [Step::Dirs, Step::Write(0), Step::Primary, Step::Retire] {
        let tmp = personal_with_local_links();
        let root = tmp.path();
        let base = snapshot(root, false);
        let base_exclude = exclude_file(root);
        let p = plan(root).unwrap();
        let err = execute_with(&p, &mut faults(Some(step), None)).unwrap_err();
        assert!(
            matches!(err, PromoteError::RolledBack { .. }),
            "{step:?}: {err:?}"
        );
        assert_eq!(snapshot(root, false), base, "{step:?}");
        for link in LOCAL_LINKS {
            assert!(
                skills::is_local_discovery_link(root, link),
                "{step:?} {link}"
            );
            assert_eq!(git::is_ignored(root, link), Some(true), "{step:?} {link}");
        }
        // The lines were LF lines at the end of the file: restored byte for byte.
        assert_eq!(exclude_file(root), base_exclude, "{step:?}");
        assert_eq!(basis(root), LayoutBasis::PersonalPrimary);
        assert_eq!(git(root, &["status", "--porcelain"]), "");
    }
}

#[test]
fn a_retired_link_changed_before_retirement_rolls_back() {
    let tmp = personal_with_local_links();
    let root = tmp.path();
    let base_exclude = exclude_file(root);
    let p = plan(root).unwrap();
    let mut f = Faults {
        before: Some(Box::new(|step, root: &Path| {
            if step == Step::RetireLocal {
                fs::remove_file(root.join(".claude/skills/ab-tickets")).unwrap();
                symlink("/elsewhere", root.join(".claude/skills/ab-tickets")).unwrap();
            }
        })),
        ..Default::default()
    };
    let err = execute_with(&p, &mut f).unwrap_err();
    drop(f);
    match err {
        PromoteError::RolledBack { cause } => {
            assert!(
                cause.contains(".claude/skills/ab-tickets changed"),
                "{cause}"
            )
        }
        other => panic!("{other:?}"),
    }
    // Nothing was retired: every other link and line is intact.
    for link in &LOCAL_LINKS[..3] {
        assert!(skills::is_local_discovery_link(root, link), "{link}");
    }
    assert_eq!(exclude_file(root), base_exclude);
}

#[test]
fn a_crash_mid_retirement_recovers_without_misreading_paths_under_links() {
    let tmp = personal_with_local_links();
    let root = tmp.path();
    let base = snapshot(root, false);
    let p = plan(root).unwrap();
    assert_eq!(
        execute_with(&p, &mut faults(None, Some(Step::Dirs))),
        Err(PromoteError::Stopped)
    );
    // Simulate a crash after retiring only some links: one is still in place.
    symlink(
        "../../.autobuild/skills/ab-guide",
        root.join(".agents/skills/ab-guide"),
    )
    .unwrap();
    let i = unfinished(root).unwrap().expect("interrupted");
    assert!(i.changed.is_empty(), "{i:#?}");
    assert!(
        i.matching
            .iter()
            .chain(&i.dirs)
            .all(|p| !p.starts_with(".agents/skills/ab-guide")),
        "{i:#?}"
    );
    assert_eq!(
        i.recovery.last().map(String::as_str),
        Some("ab skills install --local")
    );
    assert!(i.recovery.iter().all(|c| !c.contains('#')), "{i:#?}");
    let note = i.note.clone().expect("note");
    let remedy = InitRefusal::PromotionInterrupted(Box::new(i.clone())).remedy();
    assert!(remedy.contains(&note), "{remedy}");
    doctor_promotion(root);

    // Every command but the last is shell; the last is `ab skills install --local`.
    let (last, shell) = i.recovery.split_last().unwrap();
    assert_eq!(last, "ab skills install --local");
    sh(root, shell);
    crate::external_skills::local::install(root, Some(&Config::default()), false).unwrap();
    assert_eq!(without_promoted(snapshot(root, false)), base);
    assert_eq!(git(root, &["status", "--porcelain"]), "");
}

#[test]
fn a_journal_without_retirement_fields_still_parses() {
    let tmp = personal();
    let root = tmp.path();
    let p = plan(root).unwrap();
    let j = Journal::new(&p);
    let bytes = j.to_bytes();
    let text = String::from_utf8(bytes.clone()).unwrap();
    assert!(!text.contains("retired_links") && !text.contains("retired_excludes"));
    let parsed = parse_journal(&bytes).unwrap();
    assert!(parsed.retired_links.is_empty() && parsed.retired_excludes.is_empty());

    let mut v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    v["retired_excludes"] = serde_json::json!(["no-slash"]);
    assert!(parse_journal(&serde_json::to_vec(&v).unwrap()).is_err());
    v["retired_excludes"] = serde_json::json!([]);
    v["retired_links"] = serde_json::json!([{"path": "../x", "target": "t"}]);
    assert!(parse_journal(&serde_json::to_vec(&v).unwrap()).is_err());
}
