use std::process::Command;

use tempfile::TempDir;

use super::*;
use crate::config::{LOCAL_CONFIG_LABEL, board_db_path};

const PERSONAL: &str = ".autobuild/autobuild.toml";
const SHARED: &str = "autobuild.toml";
const LOCAL: &str = ".autobuild/local.toml";
const BASE: &str = "base_branch = \"trunk\"\n[runtime]\nmax_concurrent_turns = 3\n";

fn write(root: &Path, rel: &str, contents: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn mkdir(root: &Path, rel: &str) {
    fs::create_dir_all(root.join(rel)).unwrap();
}

/// A symlink at `rel` whose target does not exist.
fn dangling(root: &Path, rel: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(root.join("does-not-exist"), path).unwrap();
}

fn load_err(root: &Path) -> String {
    format!(
        "{:#}",
        Config::load(root).expect_err("config load should fail")
    )
}

fn assert_selected(res: &LayoutResolution, kind: LayoutKind, basis: LayoutBasis) {
    assert_eq!(res.kind, Some(kind), "{res:?}");
    assert_eq!(res.basis, basis, "{res:?}");
    let layout = res.layout().unwrap();
    assert_eq!(res.primary, Some(layout.primary_path()));
    assert_eq!(res.skills_dir, Some(layout.skills_dir()));
    assert_eq!(res.pristine_dir, Some(layout.pristine_dir()));
    assert_eq!(res.guide, Some(layout.guide_path()));
    assert_eq!(res.tickets, Some(layout.tickets_path()));
    assert_eq!(res.claude_links, Some(kind == LayoutKind::Shared));
}

fn candidates_present(res: &LayoutResolution) -> (bool, bool) {
    assert_eq!(res.candidates[0].layout, LayoutKind::Personal);
    assert_eq!(res.candidates[1].layout, LayoutKind::Shared);
    (res.candidates[0].present, res.candidates[1].present)
}

// ---- AC1: resolution matrix -------------------------------------------------------------------

#[test]
fn fresh_board_only_and_overrides_only_resolve_personal() {
    // Fresh.
    let tmp = TempDir::new().unwrap();
    let res = resolve_layout(tmp.path());
    assert_selected(&res, LayoutKind::Personal, LayoutBasis::Fresh);
    assert!(!res.primary_present);
    assert_eq!(res.primary, Some(tmp.path().join(PERSONAL)));
    assert_eq!(candidates_present(&res), (false, false));
    assert!(!res.local.present);
    assert_eq!(Config::load(tmp.path()).unwrap(), Config::default());

    // A Board alone does not establish a shared installation.
    let tmp = TempDir::new().unwrap();
    crate::board::Board::open_and_init(&board_db_path(tmp.path())).unwrap();
    let res = resolve_layout(tmp.path());
    assert_selected(&res, LayoutKind::Personal, LayoutBasis::Fresh);
    assert_eq!(Config::load(tmp.path()).unwrap(), Config::default());

    // Neither do local overrides alone: defaults plus the local layer.
    let tmp = TempDir::new().unwrap();
    write(tmp.path(), LOCAL, "[runtime]\nmax_concurrent_turns = 7\n");
    let res = resolve_layout(tmp.path());
    assert_selected(&res, LayoutKind::Personal, LayoutBasis::Fresh);
    assert!(res.local.present);
    assert_eq!(res.local.path, tmp.path().join(LOCAL));
    let cfg = Config::load(tmp.path()).unwrap();
    assert_eq!(cfg.runtime.max_concurrent_turns, 7);
    assert_eq!(cfg.base_branch, Config::default().base_branch);
}

#[test]
fn existing_shared_primary_resolves_shared() {
    let tmp = TempDir::new().unwrap();
    write(tmp.path(), SHARED, BASE);
    let res = resolve_layout(tmp.path());
    assert_selected(&res, LayoutKind::Shared, LayoutBasis::SharedPrimary);
    assert!(res.primary_present);
    assert_eq!(res.primary, Some(tmp.path().join(SHARED)));
    assert_eq!(res.skills_dir, Some(tmp.path().join(".agents/skills")));
    assert_eq!(
        res.pristine_dir,
        Some(tmp.path().join(".agents/skills/.ab-pristine"))
    );
    assert_eq!(
        res.guide,
        Some(tmp.path().join(".agents/skills/ab-guide/SKILL.md"))
    );
    assert_eq!(
        res.tickets,
        Some(tmp.path().join(".agents/skills/ab-tickets/SKILL.md"))
    );
    assert_eq!(candidates_present(&res), (false, true));
    assert_eq!(Config::load(tmp.path()).unwrap().base_branch, "trunk");
}

#[test]
fn personal_primary_resolves_personal_paths() {
    let tmp = TempDir::new().unwrap();
    write(tmp.path(), PERSONAL, BASE);
    let res = resolve_layout(tmp.path());
    assert_selected(&res, LayoutKind::Personal, LayoutBasis::PersonalPrimary);
    assert!(res.primary_present);
    assert_eq!(res.primary, Some(tmp.path().join(PERSONAL)));
    assert_eq!(res.skills_dir, Some(tmp.path().join(".autobuild/skills")));
    assert_eq!(
        res.pristine_dir,
        Some(tmp.path().join(".autobuild/skills/.ab-pristine"))
    );
    assert_eq!(
        res.guide,
        Some(tmp.path().join(".autobuild/skills/ab-guide/SKILL.md"))
    );
    assert_eq!(
        res.tickets,
        Some(tmp.path().join(".autobuild/skills/ab-tickets/SKILL.md"))
    );
    assert_eq!(res.claude_links, Some(false));
    assert_eq!(candidates_present(&res), (true, false));
    let cfg = Config::load(tmp.path()).unwrap();
    assert_eq!(cfg.base_branch, "trunk");
    assert_eq!(cfg.runtime.max_concurrent_turns, 3);
}

#[test]
fn each_shared_indicator_alone_selects_shared_repair() {
    type Setup = fn(&Path);
    let cases: &[(&str, Setup)] = &[
        (".agents/skills/ab-coder", |r| {
            mkdir(r, ".agents/skills/ab-coder")
        }),
        (".agents/skills/ab-guide", |r| {
            write(r, ".agents/skills/ab-guide/SKILL.md", "# guide\n")
        }),
        (".agents/skills/.ab-pristine", |r| {
            mkdir(r, ".agents/skills/.ab-pristine")
        }),
        (".claude/skills/ab-lead", |r| {
            dangling(r, ".claude/skills/ab-lead")
        }),
        (".agents/skills/ab-plan", |r| {
            mkdir(r, ".agents/skills/ab-plan")
        }),
        (".claude/skills/ab-implement", |r| {
            mkdir(r, ".claude/skills/ab-implement")
        }),
    ];
    for (indicator, setup) in cases {
        let tmp = TempDir::new().unwrap();
        setup(tmp.path());
        let res = resolve_layout(tmp.path());
        assert_selected(
            &res,
            LayoutKind::Shared,
            LayoutBasis::SharedRepair {
                indicators: vec![indicator.to_string()],
            },
        );
        assert!(!res.primary_present, "{indicator}");
        assert_eq!(res.primary, Some(tmp.path().join(SHARED)), "{indicator}");
        assert_eq!(Config::load(tmp.path()).unwrap(), Config::default());
    }
}

#[test]
fn shared_repair_lists_every_indicator_sorted() {
    let tmp = TempDir::new().unwrap();
    mkdir(tmp.path(), ".claude/skills/ab-lead");
    mkdir(tmp.path(), ".agents/skills/ab-guide");
    mkdir(tmp.path(), ".agents/skills/.ab-pristine");
    mkdir(tmp.path(), ".agents/skills/ab-coder");
    let res = resolve_layout(tmp.path());
    assert_eq!(
        res.basis,
        LayoutBasis::SharedRepair {
            indicators: vec![
                ".agents/skills/.ab-pristine".to_string(),
                ".agents/skills/ab-coder".to_string(),
                ".agents/skills/ab-guide".to_string(),
                ".claude/skills/ab-lead".to_string(),
            ]
        }
    );
}

#[test]
fn aliased_claude_skills_lists_each_indicator_once() {
    let tmp = TempDir::new().unwrap();
    mkdir(tmp.path(), ".agents/skills/ab-coder");
    mkdir(tmp.path(), ".claude");
    std::os::unix::fs::symlink("../.agents/skills", tmp.path().join(".claude/skills")).unwrap();
    assert!(tmp.path().join(".claude/skills/ab-coder").exists());
    let res = resolve_layout(tmp.path());
    assert_eq!(
        res.basis,
        LayoutBasis::SharedRepair {
            indicators: vec![".agents/skills/ab-coder".to_string()]
        }
    );
}

#[test]
fn unrelated_skills_and_private_state_are_not_shared_indicators() {
    for rel in [
        ".agents/skills/foo",
        ".claude/skills/review",
        ".agents/skills/ab-mything",
        ".autobuild/autobuild.sqlite",
        ".autobuild/tickets",
    ] {
        let tmp = TempDir::new().unwrap();
        mkdir(tmp.path(), rel);
        let res = resolve_layout(tmp.path());
        assert_selected(&res, LayoutKind::Personal, LayoutBasis::Fresh);
    }
}

#[test]
fn exact_local_discovery_links_are_not_shared_indicators() {
    use std::os::unix::fs::symlink;
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    mkdir(root, ".autobuild/skills/ab-guide");
    mkdir(root, ".agents/skills");
    mkdir(root, ".claude/skills");
    for dir in [".agents/skills", ".claude/skills"] {
        for name in ["ab-guide", "ab-tickets"] {
            symlink(
                format!("../../.autobuild/skills/{name}"),
                root.join(dir).join(name),
            )
            .unwrap();
        }
    }
    // Fresh without a primary; personal with one.
    assert_selected(
        &resolve_layout(root),
        LayoutKind::Personal,
        LayoutBasis::Fresh,
    );
    write(root, PERSONAL, BASE);
    assert_selected(
        &resolve_layout(root),
        LayoutKind::Personal,
        LayoutBasis::PersonalPrimary,
    );

    // A wrong target still counts.
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    mkdir(root, ".agents/skills");
    symlink(
        "../../.autobuild/skills/ab-guide/",
        root.join(".agents/skills/ab-guide"),
    )
    .unwrap();
    assert_eq!(
        resolve_layout(root).basis,
        LayoutBasis::SharedRepair {
            indicators: vec![".agents/skills/ab-guide".to_string()]
        }
    );

    // So does an exact target reached through a symlinked `.agents`.
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    mkdir(root, "real/skills");
    symlink(
        "../../.autobuild/skills/ab-guide",
        root.join("real/skills/ab-guide"),
    )
    .unwrap();
    symlink("real", root.join(".agents")).unwrap();
    assert_eq!(
        resolve_layout(root).basis,
        LayoutBasis::SharedRepair {
            indicators: vec![".agents/skills/ab-guide".to_string()]
        }
    );
}

#[test]
fn personal_primary_wins_over_shared_indicators() {
    let tmp = TempDir::new().unwrap();
    write(tmp.path(), PERSONAL, BASE);
    mkdir(tmp.path(), ".agents/skills/ab-coder");
    mkdir(tmp.path(), ".agents/skills/.ab-pristine");
    let res = resolve_layout(tmp.path());
    assert_selected(&res, LayoutKind::Personal, LayoutBasis::PersonalPrimary);
}

#[test]
fn malformed_unreadable_or_dangling_primary_still_selects_its_layout() {
    type Setup = fn(&Path, &str);
    let shapes: &[(&str, Setup)] = &[
        ("invalid toml", |r, rel| write(r, rel, "base_branch = [\n")),
        ("invalid value", |r, rel| {
            write(r, rel, "[runtime]\nmax_concurrent_turns = 0\n")
        }),
        ("directory", |r, rel| mkdir(r, rel)),
        ("dangling symlink", |r, rel| dangling(r, rel)),
    ];
    for (rel, kind, basis) in [
        (PERSONAL, LayoutKind::Personal, LayoutBasis::PersonalPrimary),
        (SHARED, LayoutKind::Shared, LayoutBasis::SharedPrimary),
    ] {
        for (shape, setup) in shapes {
            let tmp = TempDir::new().unwrap();
            setup(tmp.path(), rel);
            let res = resolve_layout(tmp.path());
            assert_selected(&res, kind, basis.clone());
            assert!(res.primary_present, "{rel} {shape}");
            let err = load_err(tmp.path());
            let named = err.contains(&tmp.path().join(rel).display().to_string())
                || err.starts_with(&format!("{rel}: "));
            assert!(named, "{rel} {shape}: {err}");
        }
    }
    // The dangling case never falls back to defaults.
    let tmp = TempDir::new().unwrap();
    dangling(tmp.path(), PERSONAL);
    let err = load_err(tmp.path());
    assert!(err.contains("symlink target does not exist"), "{err}");
}

#[test]
fn regular_file_state_dir_reads_personal_paths_as_absent() {
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join(".autobuild"), "not a directory").unwrap();
    let res = resolve_layout(tmp.path());
    assert_selected(&res, LayoutKind::Personal, LayoutBasis::Fresh);
    assert!(!res.local.present);
    assert_eq!(Config::load(tmp.path()).unwrap(), Config::default());

    write(tmp.path(), SHARED, BASE);
    let res = resolve_layout(tmp.path());
    assert_selected(&res, LayoutKind::Shared, LayoutBasis::SharedPrimary);
    assert_eq!(Config::load(tmp.path()).unwrap().base_branch, "trunk");
}

#[test]
fn dual_primary_is_a_conflict_in_every_shape() {
    type Setup = fn(&Path, &str);
    let shapes: &[(&str, Setup)] = &[
        ("file", |r, rel| write(r, rel, BASE)),
        ("directory", |r, rel| mkdir(r, rel)),
        ("dangling symlink", |r, rel| dangling(r, rel)),
    ];
    for (shape, setup) in shapes {
        for other in [PERSONAL, SHARED] {
            let tmp = TempDir::new().unwrap();
            write(tmp.path(), PERSONAL, BASE);
            write(tmp.path(), SHARED, BASE);
            // Replace one side with the shape under test.
            let path = tmp.path().join(other);
            fs::remove_file(&path).unwrap();
            setup(tmp.path(), other);

            let res = resolve_layout(tmp.path());
            assert!(res.is_conflict(), "{shape} {other}");
            assert_eq!(res.kind, None);
            assert_eq!(res.basis, LayoutBasis::Conflict);
            assert_eq!(res.primary, None);
            assert!(!res.primary_present);
            assert_eq!(res.skills_dir, None);
            assert_eq!(res.pristine_dir, None);
            assert_eq!(res.guide, None);
            assert_eq!(res.tickets, None);
            assert_eq!(res.claude_links, None);
            assert_eq!(candidates_present(&res), (true, true));

            let conflict = res.layout().unwrap_err();
            assert_eq!(conflict.personal, tmp.path().join(PERSONAL));
            assert_eq!(conflict.shared, tmp.path().join(SHARED));
            let text = conflict.to_string();
            assert!(
                text.contains(&tmp.path().join(PERSONAL).display().to_string()),
                "{text}"
            );
            assert!(
                text.contains(&tmp.path().join(SHARED).display().to_string()),
                "{text}"
            );
            assert!(text.contains("never merges"), "{text}");

            let err = load_err(tmp.path());
            assert!(err.contains("never merges"), "{err}");
            assert!(ConfigSources::read(tmp.path()).is_err());
            assert!(crate::config::config_warnings(tmp.path()).is_empty());
        }
    }
}

#[test]
fn pinned_layout_reports_conflict_and_layout_change_on_read() {
    let tmp = TempDir::new().unwrap();
    write(tmp.path(), PERSONAL, BASE);
    let shared = Layout::new(tmp.path().to_path_buf(), LayoutKind::Shared);
    let err = format!("{:#}", shared.read_sources().unwrap_err());
    assert!(
        err.contains("now resolves to the personal layout")
            && err.contains("keeps the shared layout")
            && err.contains("restart"),
        "{err}"
    );
    assert!(shared.warnings().is_empty());

    write(tmp.path(), SHARED, BASE);
    let err = format!("{:#}", shared.read_sources().unwrap_err());
    assert!(err.contains("never merges"), "{err}");
}

#[test]
fn resolution_serializes_for_doctor_json() {
    let tmp = TempDir::new().unwrap();
    let json = serde_json::to_value(resolve_layout(tmp.path())).unwrap();
    assert_eq!(json["kind"], "personal");
    assert_eq!(json["basis"]["kind"], "fresh");
    assert_eq!(json["candidates"][0]["layout"], "personal");
    assert_eq!(json["candidates"][1]["layout"], "shared");

    mkdir(tmp.path(), ".agents/skills/ab-guide");
    let json = serde_json::to_value(resolve_layout(tmp.path())).unwrap();
    assert_eq!(json["kind"], "shared");
    assert_eq!(json["basis"]["kind"], "shared_repair");
    assert_eq!(json["basis"]["indicators"][0], ".agents/skills/ab-guide");

    write(tmp.path(), PERSONAL, BASE);
    write(tmp.path(), SHARED, BASE);
    let json = serde_json::to_value(resolve_layout(tmp.path())).unwrap();
    assert!(json["kind"].is_null());
    assert_eq!(json["basis"]["kind"], "conflict");
    assert_eq!(json["candidates"][0]["present"], true);
    assert_eq!(json["candidates"][1]["present"], true);
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

#[test]
fn linked_worktree_resolves_main_checkout_personal_primary() {
    let tmp = TempDir::new().unwrap();
    let main = tmp.path().join("main");
    fs::create_dir(&main).unwrap();
    git(&main, &["init", "-q", "-b", "main"]);
    git(
        &main,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ],
    );
    write(&main, PERSONAL, BASE);
    let linked = tmp.path().join("linked");
    git(
        &main,
        &["worktree", "add", "-q", linked.to_str().unwrap(), "-b", "b"],
    );
    assert!(!linked.join(PERSONAL).exists());

    let root = crate::git::resolve_main_repo_root_with(&linked, None).unwrap();
    assert_eq!(
        fs::canonicalize(&root).unwrap(),
        fs::canonicalize(&main).unwrap()
    );
    let res = resolve_layout(&root);
    assert_selected(&res, LayoutKind::Personal, LayoutBasis::PersonalPrimary);
    assert_eq!(Config::load(&root).unwrap().base_branch, "trunk");
}

// ---- read_present -----------------------------------------------------------------------------

#[test]
fn read_present_distinguishes_absent_from_unreadable() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    write(root, "file.toml", "x = 1\n");
    assert_eq!(
        read_present(&root.join("file.toml")).unwrap(),
        Some(b"x = 1\n".to_vec())
    );
    assert!(is_present(&root.join("file.toml")));

    // Missing file and missing parent.
    assert_eq!(read_present(&root.join("missing.toml")).unwrap(), None);
    assert_eq!(read_present(&root.join("no/such/file.toml")).unwrap(), None);
    assert!(!is_present(&root.join("no/such/file.toml")));

    // A non-directory parent.
    assert_eq!(read_present(&root.join("file.toml/child")).unwrap(), None);
    assert!(!is_present(&root.join("file.toml/child")));

    // A directory is present and unreadable.
    mkdir(root, "dir.toml");
    assert!(is_present(&root.join("dir.toml")));
    assert!(read_present(&root.join("dir.toml")).is_err());

    // A dangling symlink is present and unreadable.
    dangling(root, "link.toml");
    assert!(is_present(&root.join("link.toml")));
    let err = read_present(&root.join("link.toml")).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::NotFound);
    assert_eq!(err.to_string(), "symlink target does not exist");

    // A symlink to a real file reads through.
    std::os::unix::fs::symlink(root.join("file.toml"), root.join("good-link.toml")).unwrap();
    assert_eq!(
        read_present(&root.join("good-link.toml")).unwrap(),
        Some(b"x = 1\n".to_vec())
    );
}

// ---- AC2: load order and attribution ----------------------------------------------------------

#[test]
fn either_primary_loads_the_same_config() {
    let raw = "base_branch = \"trunk\"\n[verify]\ncommands = [\"sh scripts/check.sh\"]\n[roles.coder]\nrunner = \"codex\"\n";
    let personal = TempDir::new().unwrap();
    write(personal.path(), PERSONAL, raw);
    let shared = TempDir::new().unwrap();
    write(shared.path(), SHARED, raw);
    let cfg = Config::load(personal.path()).unwrap();
    assert_eq!(cfg, Config::load(shared.path()).unwrap());
    // Project-relative paths stay relative to the checkout, never rebased to `.autobuild/`.
    assert_eq!(cfg.verify.resolved_commands(), vec!["sh scripts/check.sh"]);
}

#[test]
fn personal_primary_layers_local_overrides() {
    let tmp = TempDir::new().unwrap();
    write(tmp.path(), PERSONAL, BASE);
    write(
        tmp.path(),
        LOCAL,
        "[runtime]\nmax_concurrent_turns = 9\n[roles.coder]\nmodel = \"m\"\n",
    );
    let cfg = Config::load(tmp.path()).unwrap();
    assert_eq!(cfg.base_branch, "trunk");
    assert_eq!(cfg.runtime.max_concurrent_turns, 9);
    assert_eq!(cfg.resolve_role("coder").model.as_deref(), Some("m"));
}

#[test]
fn personal_diagnostics_name_the_personal_primary() {
    // A primary-only key in the local layer points at the personal primary.
    let tmp = TempDir::new().unwrap();
    write(tmp.path(), PERSONAL, BASE);
    write(tmp.path(), LOCAL, "base_branch = \"other\"\n");
    let err = load_err(tmp.path());
    assert!(
        err.contains(&format!(
            "{LOCAL_CONFIG_LABEL}: `base_branch` can only be set in {PERSONAL_CONFIG_LABEL} (the primary config)"
        )),
        "{err}"
    );

    // Warnings name the personal primary.
    let tmp = TempDir::new().unwrap();
    write(tmp.path(), PERSONAL, "baseBranch = \"main\"\n");
    let layout = resolve_layout(tmp.path()).layout().unwrap();
    let warnings = layout.warnings();
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("unknown key `baseBranch` in .autobuild/autobuild.toml")),
        "{warnings:?}"
    );
    assert_eq!(crate::config::config_warnings(tmp.path()), warnings);

    // Validation errors name the personal primary, including the formerly hardcoded ones.
    for (raw, want) in [
        (
            "[runtime]\nmax_concurrent_turns = 0\n",
            ".autobuild/autobuild.toml: runtime.max_concurrent_turns must be >= 1",
        ),
        (
            "[forge]\nprovider = \"github\"\n[forge.github]\nrepo = \"not a slug\"\n",
            ".autobuild/autobuild.toml: forge.github.repo is not a valid `owner/name`",
        ),
        (
            "[tickets]\nsource = \"github\"\nscope_label = \" x\"\n",
            ".autobuild/autobuild.toml: tickets.scope_label must be trimmed",
        ),
    ] {
        let tmp = TempDir::new().unwrap();
        write(tmp.path(), PERSONAL, raw);
        let err = load_err(tmp.path());
        assert!(err.contains(want), "{raw}: {err}");
    }

    // The shared layout keeps today's attribution.
    let tmp = TempDir::new().unwrap();
    write(tmp.path(), SHARED, BASE);
    write(tmp.path(), LOCAL, "base_branch = \"other\"\n");
    let err = load_err(tmp.path());
    assert!(
        err.contains("`base_branch` can only be set in autobuild.toml (the primary config)"),
        "{err}"
    );
}
