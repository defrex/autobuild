//! Real-binary coverage for `ab skills upgrade` / `--check` and `ab init` skill path safety
//! (ADR 017; docs/design/runtime.md "Skill upgrades").

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use tempfile::TempDir;

use autobuild::skills::default_skill_content;

mod support;

/// Fixture `git` with no host config and no detached auto-maintenance (`support::fixture_git`).
fn git(dir: &Path, args: &[&str]) {
    support::fixture_git(dir, args);
}

fn temp_repo() -> TempDir {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    // Background maintenance off before the first commit, so it can't race the
    // read-only tree comparisons below (#1654).
    support::init_quiet_git_repo(root);
    git(root, &["config", "user.email", "test@autobuild.local"]);
    git(root, &["config", "user.name", "Autobuild Test"]);
    fs::write(root.join("README.md"), "# Test\n").unwrap();
    fs::write(root.join(".gitignore"), ".autobuild/\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);
    tmp
}

/// `ab` with `AB_REPO_ROOT` set to `main_root`, run from `cwd`.
fn ab(main_root: &Path, cwd: &Path, args: &[&str]) -> Output {
    let mut cmd = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), main_root);
    cmd.env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .current_dir(fs::canonicalize(cwd).unwrap())
        .args(args);
    cmd.output().expect("run ab")
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn json(out: &Output) -> serde_json::Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid JSON ({e}): {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            stderr(out)
        )
    })
}

/// The embedded coder skill with body line `idx` replaced, and two distant editable lines.
struct Coder {
    lines: Vec<String>,
    conflict_line: usize,
    clean_line: usize,
}

impl Coder {
    fn new() -> Self {
        let embedded = default_skill_content("coder").unwrap();
        let lines: Vec<String> = embedded.split_inclusive('\n').map(String::from).collect();
        let heading = lines
            .iter()
            .position(|l| l.starts_with("## Repository Customizations"))
            .unwrap();
        let candidates: Vec<usize> = (6..heading)
            .filter(|&i| {
                lines[i].trim().len() > 10 && lines.iter().filter(|l| **l == lines[i]).count() == 1
            })
            .collect();
        Self {
            conflict_line: candidates[candidates.len() / 2],
            clean_line: candidates[0],
            lines,
        }
    }

    fn with(&self, edits: &[(usize, &str)]) -> String {
        let mut out = self.lines.clone();
        for (i, t) in edits {
            out[*i] = format!("{t}\n");
        }
        out.concat()
    }

    fn embedded(&self) -> String {
        self.lines.concat()
    }
}

const LIVE: &str = ".agents/skills/ab-coder/SKILL.md";
const PRISTINE: &str = ".agents/skills/.ab-pristine/ab-coder/SKILL.md";

#[test]
fn clean_merge_then_conflict_then_check_until_resolved() {
    let tmp = temp_repo();
    let root = fs::canonicalize(tmp.path()).unwrap();
    assert!(ab(&root, &root, &["init", "--shared"]).status.success());
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-q", "-m", "ab init"]);
    let coder = Coder::new();

    // Fresh install: everything current, check passes.
    let out = ab(&root, &root, &["skills", "upgrade"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(String::from_utf8_lossy(&out.stdout).contains("All Autobuild skills are current."));
    assert!(
        ab(&root, &root, &["skills", "upgrade", "--check"])
            .status
            .success()
    );

    // "Bump the embedded default" by rewinding the baseline to OLD; edit a different line.
    let old = coder.with(&[(coder.conflict_line, "OLD VARIANT")]);
    fs::write(root.join(PRISTINE), &old).unwrap();
    fs::write(
        root.join(LIVE),
        coder.with(&[
            (coder.conflict_line, "OLD VARIANT"),
            (coder.clean_line, "LOCAL EDIT"),
        ]),
    )
    .unwrap();
    let out = ab(&root, &root, &["skills", "upgrade"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(String::from_utf8_lossy(&out.stdout).contains("merged"));
    assert_eq!(
        fs::read_to_string(root.join(LIVE)).unwrap(),
        coder.with(&[(coder.clean_line, "LOCAL EDIT")])
    );
    assert_eq!(
        fs::read_to_string(root.join(PRISTINE)).unwrap(),
        coder.embedded()
    );
    assert!(
        ab(&root, &root, &["skills", "upgrade", "--check"])
            .status
            .success()
    );

    // Overlapping edit → conflicted, exit 1, trees untouched; --check fails until resolved.
    fs::write(root.join(PRISTINE), &old).unwrap();
    let local = coder.with(&[(coder.conflict_line, "LOCAL VARIANT")]);
    fs::write(root.join(LIVE), &local).unwrap();
    let out = ab(&root, &root, &["--json", "skills", "upgrade"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let report = json(&out);
    assert_eq!(report["ok"], false);
    let f = report["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["skill"] == "ab-coder")
        .unwrap();
    assert_eq!(f["outcome"], "conflicted");
    assert_eq!(f["evidence"], "recorded");
    assert_eq!(fs::read_to_string(root.join(LIVE)).unwrap(), local);
    assert_eq!(fs::read_to_string(root.join(PRISTINE)).unwrap(), old);
    let incoming = PathBuf::from(f["conflict"]["incoming"].as_str().unwrap());
    assert!(incoming.is_absolute() && incoming.is_file());
    assert!(Path::new(report["report_path"].as_str().unwrap()).is_file());

    let out = ab(&root, &root, &["--json", "skills", "upgrade", "--check"]);
    assert_eq!(out.status.code(), Some(1));
    let check = json(&out);
    assert_eq!(check["ok"], false);
    let rules: Vec<&str> = check["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["rule"].as_str().unwrap())
        .collect();
    assert!(
        rules.contains(&"baseline") && rules.contains(&"clean_regions"),
        "{rules:?}"
    );

    // Resolve inside the hunk and copy incoming: check passes, a rerun retires evidence.
    fs::write(
        root.join(LIVE),
        coder.with(&[(coder.conflict_line, "RESOLVED VARIANT")]),
    )
    .unwrap();
    fs::copy(&incoming, root.join(PRISTINE)).unwrap();
    let out = ab(&root, &root, &["skills", "upgrade", "--check"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let out = ab(&root, &root, &["--json", "skills", "upgrade"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let report = json(&out);
    let f = report["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["skill"] == "ab-coder")
        .unwrap();
    assert_eq!(f["outcome"], "current");
    assert_eq!(f["evidence"], "retired");
}

#[test]
fn linked_worktree_runs_write_the_worktree_and_keep_state_in_the_main_root() {
    let tmp = temp_repo();
    let root = fs::canonicalize(tmp.path()).unwrap();
    assert!(ab(&root, &root, &["init", "--shared"]).status.success());
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-q", "-m", "ab init"]);
    // Build worktrees live outside the checkout (runtime.md §3).
    let outside = tempfile::TempDir::new().unwrap();
    let wt = fs::canonicalize(outside.path()).unwrap().join("upgrade");
    git(
        &root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "upgrade",
            wt.to_str().unwrap(),
        ],
    );
    let coder = Coder::new();
    fs::write(
        wt.join(PRISTINE),
        coder.with(&[(coder.conflict_line, "OLD VARIANT")]),
    )
    .unwrap();
    fs::write(wt.join(LIVE), coder.with(&[(coder.conflict_line, "LOCAL")])).unwrap();
    let main_live_before = fs::read(root.join(LIVE)).unwrap();

    let out = ab(&root, &wt, &["--json", "skills", "upgrade"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let report = json(&out);
    let f = report["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["skill"] == "ab-coder")
        .unwrap();
    assert_eq!(f["outcome"], "conflicted");
    assert!(
        f["live_path"]
            .as_str()
            .unwrap()
            .starts_with(wt.to_str().unwrap())
    );
    let artifacts = root.join(".autobuild/artifacts/skills-upgrade");
    assert!(
        f["conflict"]["conflict"]
            .as_str()
            .unwrap()
            .starts_with(artifacts.to_str().unwrap())
    );
    let pending: Vec<_> = fs::read_dir(root.join(".autobuild/skills-upgrade/pending"))
        .unwrap()
        .collect();
    assert_eq!(pending.len(), 1);
    assert_eq!(fs::read(root.join(LIVE)).unwrap(), main_live_before);
    // Other roles in the worktree were current; the main checkout's check is unaffected.
    assert!(
        ab(&root, &root, &["skills", "upgrade", "--check"])
            .status
            .success()
    );
    assert_eq!(
        ab(&root, &wt, &["skills", "upgrade", "--check"])
            .status
            .code(),
        Some(1)
    );
}

#[cfg(unix)]
#[test]
fn refusals_for_symlinked_skills_tree_and_malformed_evidence() {
    use std::os::unix::fs::symlink;
    // Shared parent symlink: refused, nothing written outside.
    let tmp = temp_repo();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let outside = TempDir::new().unwrap();
    // A shared primary: without one (and with no shared skills behind the link) the checkout
    // resolves fresh/personal, whose upgrades target `.autobuild/skills` and never probe `.agents`.
    fs::write(root.join("autobuild.toml"), "base_branch = \"main\"\n").unwrap();
    fs::create_dir_all(root.join(".agents")).unwrap();
    symlink(outside.path(), root.join(".agents/skills")).unwrap();
    let out = ab(&root, &root, &["skills", "upgrade"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("refusing"), "{}", stderr(&out));
    assert!(fs::read_dir(outside.path()).unwrap().next().is_none());
    let out = ab(&root, &root, &["--json", "skills", "upgrade", "--check"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        json(&out)["violations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["rule"] == "unsafe_path")
    );

    // Malformed pending record: refused, stderr names the file; --check fails.
    let tmp = temp_repo();
    let root = fs::canonicalize(tmp.path()).unwrap();
    assert!(ab(&root, &root, &["init", "--shared"]).status.success());
    let pending = root.join(".autobuild/skills-upgrade/pending");
    fs::create_dir_all(&pending).unwrap();
    fs::write(pending.join("bad.json"), "{").unwrap();
    let out = ab(&root, &root, &["skills", "upgrade"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("bad.json"), "{}", stderr(&out));
    let out = ab(&root, &root, &["skills", "upgrade", "--check"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("malformed"));
}

#[cfg(unix)]
#[test]
fn init_skips_symlinked_skill_leaf_with_warning_in_both_modes() {
    use std::os::unix::fs::symlink;
    let tmp = temp_repo();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let outside = TempDir::new().unwrap();
    let outside_file = outside.path().join("f.md");
    fs::write(&outside_file, "OUTSIDE").unwrap();
    fs::create_dir_all(root.join(".agents/skills/ab-coder")).unwrap();
    symlink(&outside_file, root.join(LIVE)).unwrap();

    let out = ab(&root, &root, &["init"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stderr(&out).contains(
            "warning: skipped installing ab-coder: .agents/skills/ab-coder/SKILL.md is a symlink"
        ),
        "{}",
        stderr(&out)
    );
    let out = ab(&root, &root, &["--json", "init", "--overwrite-skills"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let warnings = json(&out)["warnings"].as_array().unwrap().clone();
    assert!(
        warnings.iter().any(|w| w
            .as_str()
            .unwrap()
            .starts_with("skipped installing ab-coder")),
        "{warnings:?}"
    );
    assert_eq!(fs::read_to_string(&outside_file).unwrap(), "OUTSIDE");
    assert!(!root.join(".agents/skills/.ab-pristine/ab-coder").exists());
    assert!(
        root.join(".agents/skills/.ab-pristine/ab-lead/SKILL.md")
            .is_file()
    );
}

#[cfg(unix)]
#[test]
fn init_with_options_returns_install_warnings_first() {
    use std::os::unix::fs::symlink;
    let tmp = temp_repo();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let outside = TempDir::new().unwrap();
    fs::create_dir_all(root.join(".agents/skills/ab-plan")).unwrap();
    symlink(
        outside.path().join("missing.md"),
        root.join(".agents/skills/ab-coder"),
    )
    .unwrap();
    let svc = support::service_for_repo(root.clone(), "user".into(), None).unwrap();
    let res = svc.init_with_options(false, false).unwrap();
    assert!(
        res.warnings[0].starts_with("skipped installing ab-coder: .agents/skills/ab-coder is a"),
        "{:?}",
        res.warnings
    );
    assert!(
        res.warnings
            .iter()
            .skip(1)
            .any(|w| w.contains(".agents/skills/ab-plan")),
        "legacy warning follows: {:?}",
        res.warnings
    );
    assert!(!res.skills_installed.contains(&"ab-coder".to_string()));
    assert!(!outside.path().join("missing.md").exists());
}

/// Every file under `dir` (relative path → bytes), for read-only assertions.
fn tree(dir: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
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
                out.insert(child, fs::read(entry.path()).unwrap_or_default());
            }
        }
    }
    let mut out = std::collections::BTreeMap::new();
    walk(dir, "", &mut out);
    out
}

/// `ab skills upgrade --ticket-body` (ADR 017 §4): read-only, works with no Board, and prints
/// the full procedure for the drifted roles.
#[test]
fn ticket_body_is_read_only_and_needs_no_board() {
    let tmp = temp_repo();
    let root = fs::canonicalize(tmp.path()).unwrap();
    autobuild::skills::install_default_skills(&autobuild::skills::SkillTree::shared(&root), false)
        .unwrap();
    fs::write(
        root.join(".agents/skills/.ab-pristine/ab-lead/SKILL.md"),
        "old lead\n",
    )
    .unwrap();
    let before = tree(&root);
    assert!(!root.join(".autobuild").exists());

    let out = ab(&root, &root, &["skills", "upgrade", "--ticket-body"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let body = String::from_utf8_lossy(&out.stdout).into_owned();
    let version = env!("CARGO_PKG_VERSION");
    for needle in [
        format!("`ab` {version}"),
        "`lead` (baseline differs)".to_string(),
        "## Lead procedure".to_string(),
        "## Reconciler handoff".to_string(),
        "## Code review".to_string(),
    ] {
        assert!(body.contains(&needle), "missing `{needle}`:\n{body}");
    }

    let out = ab(
        &root,
        &root,
        &["skills", "upgrade", "--ticket-body", "--json"],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let v = json(&out);
    assert_eq!(v["version"], version);
    assert_eq!(
        v["fingerprint"],
        autobuild::skills::SkillDistribution::embedded().fingerprint()
    );
    assert_eq!(v["roles"][0]["skill"], "ab-lead");
    assert_eq!(v["roles"][0]["kind"], "differs");
    assert_eq!(v["roles"].as_array().unwrap().len(), 1);
    assert_eq!(v["body"].as_str().unwrap(), body);

    // Service path too; neither touched the tree nor created a Board.
    let svc = support::service_for_repo(root.clone(), "user".into(), None).unwrap();
    assert_eq!(svc.skills_ticket_body(&root).unwrap().body, body);
    assert_eq!(tree(&root), before);
    assert!(!root.join(".autobuild").exists());

    // `--check` and `--ticket-body` are exclusive.
    let out = ab(
        &root,
        &root,
        &["skills", "upgrade", "--ticket-body", "--check"],
    );
    assert!(!out.status.success());
}

#[cfg(unix)]
#[test]
fn ticket_body_fails_closed_on_a_symlinked_skills_tree() {
    use std::os::unix::fs::symlink;
    let tmp = temp_repo();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let outside = TempDir::new().unwrap();
    autobuild::skills::install_default_skills(
        &autobuild::skills::SkillTree::shared(outside.path()),
        false,
    )
    .unwrap();
    symlink(outside.path().join(".agents"), root.join(".agents")).unwrap();
    let out = ab(&root, &root, &["skills", "upgrade", "--ticket-body"]);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
}

/// #1563: `ab init` vendors the non-role `ab-guide` skill with its references, baseline and
/// Claude link, and never reports it as a 1.x leftover.
#[test]
fn init_installs_guide_and_never_flags_it_legacy() {
    let tmp = temp_repo();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let out = ab(&root, &root, &["--json", "init", "--shared"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let v = json(&out);
    let dist = autobuild::skills::SkillDistribution::embedded();
    assert!(
        dist.files("ab-guide")
            .unwrap()
            .keys()
            .any(|rel| rel.starts_with("references/"))
    );
    // ADR 026: `ab-tickets` is vendored exactly like `ab-guide`.
    for skill in ["ab-guide", "ab-tickets"] {
        for key in ["skills_installed", "claude_skills_synced"] {
            assert!(
                v[key].as_array().unwrap().iter().any(|s| s == skill),
                "{skill} {key}: {v}"
            );
        }
        for (rel, bytes) in dist.files(skill).unwrap() {
            assert_eq!(
                &fs::read(root.join(".agents/skills").join(skill).join(rel)).unwrap(),
                bytes
            );
            assert_eq!(
                &fs::read(
                    root.join(".agents/skills/.ab-pristine")
                        .join(skill)
                        .join(rel)
                )
                .unwrap(),
                bytes
            );
        }
        assert_eq!(
            fs::read_link(root.join(".claude/skills").join(skill)).unwrap(),
            PathBuf::from(format!("../../.agents/skills/{skill}"))
        );
    }
    assert_eq!(v["legacy_skills_detected"], serde_json::json!([]));
    assert_eq!(v["warnings"], serde_json::json!([]));
    let out = ab(&root, &root, &["skills", "upgrade", "--check"]);
    assert!(out.status.success(), "{}", stderr(&out));
}

/// #1563: a repository that vendored only the role skills gets `ab-guide` from
/// `ab skills upgrade` (files `installed`, Claude link re-synced), and `--check` passes before
/// and after.
#[test]
fn skills_upgrade_installs_guide_into_a_roles_only_repo() {
    let tmp = temp_repo();
    let root = fs::canonicalize(tmp.path()).unwrap();
    assert!(ab(&root, &root, &["init", "--shared"]).status.success());
    fs::remove_dir_all(root.join(".agents/skills/ab-guide")).unwrap();
    fs::remove_dir_all(root.join(".agents/skills/.ab-pristine/ab-guide")).unwrap();
    fs::remove_file(root.join(".claude/skills/ab-guide")).unwrap();

    let out = ab(&root, &root, &["skills", "upgrade", "--check"]);
    assert!(
        out.status.success(),
        "an absent new skill is not a violation: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let out = ab(
        &root,
        &root,
        &["--json", "skills", "upgrade", "--ticket-body"],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let body = json(&out);
    assert_eq!(
        body["roles"],
        serde_json::json!([{ "skill": "ab-guide", "kind": "no_baseline" }])
    );
    assert!(
        body["body"]
            .as_str()
            .unwrap()
            .contains("Affected skills: `guide` (no baseline)")
    );

    let out = ab(&root, &root, &["--json", "skills", "upgrade"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let report = json(&out);
    let guide: Vec<&serde_json::Value> = report["files"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["skill"] == "ab-guide")
        .collect();
    let dist = autobuild::skills::SkillDistribution::embedded();
    assert_eq!(guide.len(), dist.files("ab-guide").unwrap().len());
    assert!(
        guide.iter().all(|f| f["outcome"] == "installed"),
        "{guide:?}"
    );
    assert_eq!(
        fs::read_link(root.join(".claude/skills/ab-guide")).unwrap(),
        PathBuf::from("../../.agents/skills/ab-guide")
    );
    let out = ab(&root, &root, &["skills", "upgrade", "--check"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// #1572: the "preserved non-symlink" warning emitted by `ab skills upgrade` must name a
/// command that accepts the flag it suggests (`ab init`), and following it must work.
#[test]
fn skills_upgrade_preserved_claude_skill_warning_names_ab_init() {
    let tmp = temp_repo();
    let root = fs::canonicalize(tmp.path()).unwrap();
    assert!(ab(&root, &root, &["init", "--shared"]).status.success());
    // Make upgrade install the guide (so it writes live files and syncs .claude/skills) while a
    // real, Claude-only directory sits where the guide's symlink belongs.
    fs::remove_dir_all(root.join(".agents/skills/ab-guide")).unwrap();
    fs::remove_dir_all(root.join(".agents/skills/.ab-pristine/ab-guide")).unwrap();
    let claude_guide = root.join(".claude/skills/ab-guide");
    fs::remove_file(&claude_guide).unwrap();
    fs::create_dir_all(&claude_guide).unwrap();
    fs::write(claude_guide.join("SKILL.md"), "claude-only guide\n").unwrap();

    let out = ab(&root, &root, &["--json", "skills", "upgrade"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let report = json(&out);
    let warnings: Vec<&str> = report["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w.as_str().unwrap())
        .collect();
    assert!(
        warnings.contains(
            &"preserved existing non-symlink .claude/skills/ab-guide (to replace it with a symlink, save any Claude-only content you need, delete it, and re-run `ab init`; or run `ab init --overwrite-skills`, which also discards local edits to every vendored skill)"
        ),
        "{warnings:?}"
    );
    for w in warnings.iter().filter(|w| w.contains("--overwrite-skills")) {
        assert!(w.contains("ab init --overwrite-skills"), "{w}");
    }
    assert!(
        !fs::symlink_metadata(&claude_guide)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        fs::read_to_string(claude_guide.join("SKILL.md")).unwrap(),
        "claude-only guide\n"
    );

    // Following the hint (delete, re-run `ab init`) replaces it with the expected symlink.
    fs::remove_dir_all(&claude_guide).unwrap();
    let out = ab(&root, &root, &["init"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(
        fs::read_link(&claude_guide).unwrap(),
        PathBuf::from("../../.agents/skills/ab-guide")
    );
}

/// #1563: `guide` is a distributed skill, never an actor.
#[test]
fn guide_is_rejected_as_a_specialist_role() {
    let tmp = temp_repo();
    let root = fs::canonicalize(tmp.path()).unwrap();
    assert!(ab(&root, &root, &["init"]).status.success());
    // ADR 026: `tickets` is a non-role skill too.
    for name in ["guide", "tickets"] {
        let out = ab(
            &root,
            &root,
            &["spawn", name, "--prompt", "x", "--build", "none"],
        );
        assert!(!out.status.success());
        assert!(
            stderr(&out).contains(&format!("invalid specialist role `{name}`")),
            "{}",
            stderr(&out)
        );
        let out = ab(
            &root,
            &root,
            &[
                "runner", "override", name, "--runner", "claude", "--ttl", "1h",
            ],
        );
        assert!(!out.status.success());
        assert!(
            stderr(&out).contains(&format!("invalid override scope `{name}`")),
            "{}",
            stderr(&out)
        );
    }
}

const P_LIVE: &str = ".autobuild/skills/ab-coder/SKILL.md";
const P_PRISTINE: &str = ".autobuild/skills/.ab-pristine/ab-coder/SKILL.md";
const PERSONAL_PRIMARY: &str = ".autobuild/autobuild.toml";

/// A committed checkout with a personal primary (a `claude` role and a `.claude` dir, so a shared
/// run would sync links) and installed personal skills.
fn personal_repo() -> (TempDir, PathBuf) {
    let tmp = temp_repo();
    let root = fs::canonicalize(tmp.path()).unwrap();
    fs::create_dir_all(root.join(".autobuild")).unwrap();
    fs::write(
        root.join(PERSONAL_PRIMARY),
        "base_branch = \"main\"\n[roles.default]\nrunner = \"claude\"\n",
    )
    .unwrap();
    fs::create_dir_all(root.join(".claude")).unwrap();
    autobuild::skills::install_default_skills(
        &autobuild::skills::SkillTree::personal(&root),
        false,
    )
    .unwrap();
    (tmp, root)
}

fn git_status(dir: &Path) -> String {
    let out = std::process::Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(dir)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn coder_file(report: &serde_json::Value) -> serde_json::Value {
    report["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["skill"] == "ab-coder")
        .unwrap()
        .clone()
}

/// #1667 AC1: personal `ab skills upgrade` / `--check` always target the main checkout's
/// `.autobuild/skills`, from the main checkout or a build worktree, keep evidence in the personal
/// store, never touch `.agents` / `.claude/skills` or the worktree, and leave Git clean.
#[test]
fn personal_upgrade_and_check_target_the_main_personal_tree_from_checkout_and_worktree() {
    let (_tmp, root) = personal_repo();
    let outside = TempDir::new().unwrap();
    let wt = fs::canonicalize(outside.path()).unwrap().join("build");
    git(
        &root,
        &["worktree", "add", "-q", "-b", "build", wt.to_str().unwrap()],
    );
    let wt_before = tree(&wt);
    let skills_dir = root.join(".autobuild/skills");
    let coder = Coder::new();

    for cwd in [&wt, &root] {
        let what = cwd.display().to_string();
        // Conflict: the user edited the line upstream changed.
        fs::write(
            root.join(P_PRISTINE),
            coder.with(&[(coder.conflict_line, "OLD VARIANT")]),
        )
        .unwrap();
        fs::write(
            root.join(P_LIVE),
            coder.with(&[(coder.conflict_line, "LOCAL")]),
        )
        .unwrap();
        let out = ab(&root, cwd, &["--json", "skills", "upgrade"]);
        assert_eq!(out.status.code(), Some(1), "{what}: {}", stderr(&out));
        let report = json(&out);
        assert_eq!(report["layout"], "personal", "{what}");
        assert_eq!(report["skills_dir"], skills_dir.display().to_string());
        let f = coder_file(&report);
        assert_eq!(f["outcome"], "conflicted", "{what}");
        assert_eq!(f["live_path"], root.join(P_LIVE).display().to_string());
        assert_eq!(
            f["pristine_path"],
            root.join(P_PRISTINE).display().to_string()
        );
        let personal_store = root.join(".autobuild/skills-upgrade/personal");
        assert!(
            f["conflict"]["conflict"]
                .as_str()
                .unwrap()
                .starts_with(personal_store.join("artifacts").to_str().unwrap()),
            "{f}"
        );
        assert_eq!(
            fs::read_dir(personal_store.join("pending"))
                .unwrap()
                .count(),
            1
        );
        // Other skills are current; untouched files keep their bytes.
        assert_eq!(
            fs::read_to_string(root.join(P_LIVE)).unwrap(),
            coder.with(&[(coder.conflict_line, "LOCAL")])
        );

        // `--check` fails from either cwd while unresolved.
        for check_cwd in [&wt, &root] {
            let out = ab(
                &root,
                check_cwd,
                &["--json", "skills", "upgrade", "--check"],
            );
            assert_eq!(out.status.code(), Some(1), "{what}");
            assert_eq!(json(&out)["layout"], "personal");
        }
        // Human output names the layout and the skills directory.
        let out = ab(&root, cwd, &["skills", "upgrade", "--check"]);
        assert!(
            String::from_utf8_lossy(&out.stdout).contains(&format!(
                "layout: personal (skills: {})",
                skills_dir.display()
            )),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );

        // Untouched rerun: still conflicted, evidence carried.
        let out = ab(&root, cwd, &["--json", "skills", "upgrade"]);
        assert_eq!(out.status.code(), Some(1));
        assert_eq!(coder_file(&json(&out))["evidence"], "carried");

        // Resolve inside the hunk and rerun: resolution completion retires the evidence.
        fs::write(
            root.join(P_LIVE),
            coder.with(&[(coder.conflict_line, "RESOLVED")]),
        )
        .unwrap();
        let out = ab(&root, cwd, &["--json", "skills", "upgrade"]);
        assert!(out.status.success(), "{what}: {}", stderr(&out));
        let f = coder_file(&json(&out));
        assert_eq!(f["outcome"], "adopted");
        assert_eq!(f["evidence"], "retired");
        assert_eq!(
            fs::read_to_string(root.join(P_PRISTINE)).unwrap(),
            coder.embedded()
        );
        for check_cwd in [&wt, &root] {
            assert!(
                ab(&root, check_cwd, &["skills", "upgrade", "--check"])
                    .status
                    .success(),
                "{what}"
            );
        }

        // Customized merge: a clean edit survives a non-overlapping upstream change.
        fs::write(
            root.join(P_PRISTINE),
            coder.with(&[(coder.conflict_line, "OLD VARIANT")]),
        )
        .unwrap();
        fs::write(
            root.join(P_LIVE),
            coder.with(&[
                (coder.conflict_line, "OLD VARIANT"),
                (coder.clean_line, "MY EDIT"),
            ]),
        )
        .unwrap();
        let out = ab(&root, cwd, &["--json", "skills", "upgrade"]);
        assert!(out.status.success(), "{what}: {}", stderr(&out));
        assert_eq!(coder_file(&json(&out))["outcome"], "merged");
        assert_eq!(
            fs::read_to_string(root.join(P_LIVE)).unwrap(),
            coder.with(&[(coder.clean_line, "MY EDIT")])
        );

        // Nothing shared, nothing in Git, nothing in the worktree.
        assert!(!root.join(".agents").exists(), "{what}");
        assert!(!root.join(".claude/skills").exists(), "{what}");
        assert!(!root.join(".autobuild/skills-upgrade/pending").exists());
        assert!(!root.join(".autobuild/artifacts/skills-upgrade").exists());
        assert_eq!(git_status(&root), "", "{what}");
        assert_eq!(git_status(&wt), "", "{what}");
        assert_eq!(tree(&wt), wt_before, "{what}");
    }
}

/// #1667 AC2: personal `--ticket-body` explains the local procedure on stderr and exits 1 with
/// empty stdout (so `--body "$(…)"` gets nothing), in both output modes, writing nothing.
#[test]
fn personal_ticket_body_explains_local_procedure_and_exits_nonzero() {
    let (_tmp, root) = personal_repo();
    fs::write(
        root.join(".autobuild/skills/.ab-pristine/ab-lead/SKILL.md"),
        "old lead\n",
    )
    .unwrap();
    let before = tree(&root);
    let skills_dir = root.join(".autobuild/skills").display().to_string();
    for args in [
        &["skills", "upgrade", "--ticket-body"][..],
        &["--json", "skills", "upgrade", "--ticket-body"][..],
    ] {
        let out = ab(&root, &root, args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?}: {:?}", out.stdout);
        let err = stderr(&out);
        for needle in [
            "`ab skills upgrade --ticket-body` is for shared setups; personal skills upgrade locally:",
            "Run `ab skills upgrade`",
            "Run `ab skills upgrade --check`",
            "no automatic edit and files no ticket, build, commit or PR",
            "`lead` (baseline differs)",
            skills_dir.as_str(),
        ] {
            assert!(err.contains(needle), "{args:?} lacks `{needle}`: {err}");
        }
        assert!(!err.contains("git log"), "{err}");
        assert!(!err.contains("## Lead procedure"), "{err}");
        assert_eq!(tree(&root), before, "{args:?}");
    }
    // The service fails the same way.
    let svc = support::service_for_repo(root.clone(), "user".into(), None).unwrap();
    let err = svc.skills_ticket_body(&root).unwrap_err();
    assert!(format!("{err:#}").contains("personal skills upgrade locally"));
}

/// #1667: personal `--ticket-body` runs the same fail-closed detection first, so a path fault
/// is the error (exit 1, empty stdout) rather than the local procedure.
#[cfg(unix)]
#[test]
fn personal_ticket_body_fails_closed_on_path_faults() {
    use std::os::unix::fs::symlink;
    let (_tmp, root) = personal_repo();
    let outside = TempDir::new().unwrap();
    let moved = outside.path().join("skills");
    fs::rename(root.join(".autobuild/skills"), &moved).unwrap();
    symlink(&moved, root.join(".autobuild/skills")).unwrap();
    for args in [
        &["skills", "upgrade", "--ticket-body"][..],
        &["--json", "skills", "upgrade", "--ticket-body"][..],
    ] {
        let out = ab(&root, &root, args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?}");
        let err = stderr(&out);
        assert!(err.contains(".autobuild/skills"), "{err}");
        assert!(!err.contains("personal skills upgrade locally"), "{err}");
    }
    // Upgrade refuses and `--check` reports the unsafe path, never writing through the link.
    let before = tree(&moved);
    let out = ab(&root, &root, &["skills", "upgrade"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("refusing"), "{}", stderr(&out));
    let out = ab(&root, &root, &["--json", "skills", "upgrade", "--check"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        json(&out)["violations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["rule"] == "unsafe_path")
    );
    assert_eq!(tree(&moved), before);
}

/// #1667: shared and personal evidence for the same main checkout never mix. A pending shared
/// record survives a personal conflict byte for byte, and the shared `--check` result is
/// unchanged.
#[test]
fn shared_and_personal_evidence_stay_separate() {
    let tmp = temp_repo();
    let root = fs::canonicalize(tmp.path()).unwrap();
    assert!(ab(&root, &root, &["init", "--shared"]).status.success());
    assert!(
        root.join("autobuild.toml").exists(),
        "`ab init --shared` is shared"
    );
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-q", "-m", "ab init"]);
    let coder = Coder::new();
    fs::write(
        root.join(PRISTINE),
        coder.with(&[(coder.conflict_line, "OLD VARIANT")]),
    )
    .unwrap();
    fs::write(
        root.join(LIVE),
        coder.with(&[(coder.conflict_line, "SHARED")]),
    )
    .unwrap();
    assert_eq!(
        ab(&root, &root, &["skills", "upgrade"]).status.code(),
        Some(1)
    );
    let shared_pending = root.join(".autobuild/skills-upgrade/pending");
    let shared_before = tree(&shared_pending);
    assert_eq!(shared_before.len(), 1);
    let check_before = json(&ab(
        &root,
        &root,
        &["--json", "skills", "upgrade", "--check"],
    ));
    assert_eq!(check_before["ok"], false);

    // Switch to personal (rename the primary) and conflict there too.
    fs::rename(root.join("autobuild.toml"), root.join(PERSONAL_PRIMARY)).unwrap();
    autobuild::skills::install_default_skills(
        &autobuild::skills::SkillTree::personal(&root),
        false,
    )
    .unwrap();
    fs::write(
        root.join(P_PRISTINE),
        coder.with(&[(coder.conflict_line, "OLD VARIANT")]),
    )
    .unwrap();
    fs::write(
        root.join(P_LIVE),
        coder.with(&[(coder.conflict_line, "PERSONAL")]),
    )
    .unwrap();
    let out = ab(&root, &root, &["--json", "skills", "upgrade"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert_eq!(coder_file(&json(&out))["outcome"], "conflicted");
    assert_eq!(
        fs::read_dir(root.join(".autobuild/skills-upgrade/personal/pending"))
            .unwrap()
            .count(),
        1
    );
    assert_eq!(tree(&shared_pending), shared_before);

    // Back to shared: its record and `--check` result are unchanged.
    fs::rename(root.join(PERSONAL_PRIMARY), root.join("autobuild.toml")).unwrap();
    assert_eq!(tree(&shared_pending), shared_before);
    let check_after = json(&ab(
        &root,
        &root,
        &["--json", "skills", "upgrade", "--check"],
    ));
    assert_eq!(check_after, check_before);
}
