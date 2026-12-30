//! Unit tests for `ab skills upgrade` / `--check` (runtime.md "Skill upgrades").
//!
//! Every test uses a temp root plus a separate temp `state_root`, real `git merge-file`, and
//! `SkillDistribution::from_files` OLD/NEW/NEWER fixtures. Restarts after a simulated crash are
//! plain `upgrade` calls; no test edits the evidence record by hand except the fail-closed
//! loader cases, which plant malformed records on purpose.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use tempfile::TempDir;

use super::evidence::{EvidenceStore, Obligation, Record, load_all};
use super::*;

#[cfg(unix)]
use std::os::unix::fs::symlink;

const SKILL: &str = "ab-coder";
const LIVE: &str = ".agents/skills/ab-coder/SKILL.md";
const PRISTINE: &str = ".agents/skills/.ab-pristine/ab-coder/SKILL.md";

/// A 20-line SKILL.md with frontmatter; `changes` replace body lines by index.
fn body(changes: &[(usize, &str)]) -> String {
    let mut lines: Vec<String> = vec![
        "---".into(),
        "name: ab-coder".into(),
        "description: test coder".into(),
        "---".into(),
        "".into(),
        "# Coder".into(),
        "".into(),
    ];
    let mut body: Vec<String> = (1..=12).map(|i| format!("line {i} original")).collect();
    for (idx, text) in changes {
        body[*idx - 1] = text.to_string();
    }
    lines.extend(body);
    lines.extend([
        "".into(),
        "## Repository Customizations".into(),
        "".into(),
        "_None._".into(),
    ]);
    let mut s = lines.join("\n");
    s.push('\n');
    s
}

fn old() -> String {
    body(&[])
}
/// NEW changes line 2.
fn new() -> String {
    body(&[(2, "line 2 NEW")])
}
/// NEWER: NEW plus a non-overlapping change on line 10.
fn newer_clean() -> String {
    body(&[(2, "line 2 NEW"), (10, "line 10 NEWER")])
}
/// NEWER that changes line 2 again (conflicts with a local edit on line 2).
fn newer_conflicting() -> String {
    body(&[(2, "line 2 NEWER")])
}

fn dist_of(content: &str) -> SkillDistribution {
    SkillDistribution::from_files([(SKILL, "SKILL.md", content.as_bytes().to_vec())])
}

struct Fx {
    root: TempDir,
    state: TempDir,
}

impl Fx {
    fn new() -> Self {
        Self {
            root: TempDir::new().unwrap(),
            state: TempDir::new().unwrap(),
        }
    }
    fn root(&self) -> &Path {
        self.root.path()
    }
    fn tree(&self) -> SkillTree {
        SkillTree::shared(self.root())
    }
    fn state(&self) -> &Path {
        self.state.path()
    }
    fn p(&self, rel: &str) -> PathBuf {
        self.root().join(rel)
    }
    fn write(&self, rel: &str, content: &str) {
        let p = self.p(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, content).unwrap();
    }
    fn read(&self, rel: &str) -> Option<String> {
        fs::read_to_string(self.p(rel)).ok()
    }
    /// Live and pristine both at `content` (as if `ab init` ran with that default).
    fn seed(&self, content: &str) {
        self.write(LIVE, content);
        self.write(PRISTINE, content);
    }
    fn up(&self, dist: &SkillDistribution) -> UpgradeReport {
        upgrade(&SkillTree::shared(self.root()), dist, self.state()).unwrap()
    }
    fn up_with(&self, dist: &SkillDistribution, faults: &mut Faults<'_>) -> Result<UpgradeReport> {
        upgrade_with(&SkillTree::shared(self.root()), dist, self.state(), faults)
    }
    fn check(&self, dist: &SkillDistribution) -> CheckReport {
        check(&SkillTree::shared(self.root()), dist, Some(self.state())).unwrap()
    }
    fn record(&self) -> Option<Record> {
        let root = fs::canonicalize(self.root()).unwrap();
        let state = fs::canonicalize(self.state()).unwrap();
        load_all(EvidenceStore::SHARED, &state, &root)
            .unwrap()
            .mine
            .map(|l| l.record)
    }
    fn record_files(&self) -> Vec<PathBuf> {
        match fs::read_dir(EvidenceStore::SHARED.pending_dir(self.state())) {
            Ok(rd) => rd
                .map(|e| e.unwrap().path())
                .filter(|p| p.extension().is_some_and(|e| e == "json"))
                .collect(),
            Err(_) => Vec::new(),
        }
    }
    fn snapshot(&self) -> BTreeMap<String, Snap> {
        let mut out = snapshot_dir(&self.p(".agents/skills"), "agents/");
        out.extend(snapshot_dir(
            &EvidenceStore::SHARED.pending_dir(self.state()),
            "pending/",
        ));
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Snap {
    File(Vec<u8>),
    Link(PathBuf),
    Dir,
}

fn snapshot_dir(dir: &Path, prefix: &str) -> BTreeMap<String, Snap> {
    let mut out = BTreeMap::new();
    fn walk(dir: &Path, rel: &str, out: &mut BTreeMap<String, Snap>) {
        let Ok(rd) = fs::read_dir(dir) else { return };
        for e in rd {
            let e = e.unwrap();
            let name = format!("{rel}{}", e.file_name().to_string_lossy());
            let ft = e.file_type().unwrap();
            if ft.is_symlink() {
                out.insert(name, Snap::Link(fs::read_link(e.path()).unwrap()));
            } else if ft.is_dir() {
                out.insert(name.clone(), Snap::Dir);
                walk(&e.path(), &format!("{name}/"), out);
            } else {
                out.insert(name, Snap::File(fs::read(e.path()).unwrap_or_default()));
            }
        }
    }
    walk(dir, prefix, &mut out);
    out
}

fn file<'a>(report: &'a UpgradeReport, skill: &str, f: &str) -> &'a FileReport {
    report
        .files
        .iter()
        .find(|r| r.skill == skill && r.file == f)
        .unwrap_or_else(|| panic!("no report for {skill}/{f}: {:#?}", report.files))
}

fn coder(report: &UpgradeReport) -> &FileReport {
    file(report, SKILL, "SKILL.md")
}

fn has_violation(report: &CheckReport, rule: &str, needle: &str) -> bool {
    report
        .violations
        .iter()
        .any(|v| v.rule == rule && v.problem.contains(needle))
}

fn running_as_root() -> bool {
    #[cfg(unix)]
    {
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Creates the canonical conflict: local edits line 2, upstream OLD→NEW changes line 2.
fn conflict_fx() -> (Fx, UpgradeReport) {
    let fx = Fx::new();
    fx.seed(&old());
    fx.write(LIVE, &body(&[(2, "line 2 LOCAL")]));
    let report = fx.up(&dist_of(&new()));
    assert_eq!(coder(&report).outcome, Outcome::Conflicted);
    (fx, report)
}

/// Resolves the conflict from `conflict_fx` validly (inside the hunk) and copies incoming.
fn resolve_validly(fx: &Fx, report: &UpgradeReport) {
    fx.write(LIVE, &body(&[(2, "line 2 NEW + LOCAL")]));
    let c = coder(report).conflict.as_ref().unwrap();
    fs::copy(&c.incoming, fx.p(PRISTINE)).unwrap();
}

// ---------------------------------------------------------------------------------------------
// Outcomes
// ---------------------------------------------------------------------------------------------

#[test]
fn installed_then_current_then_adopted() {
    let fx = Fx::new();
    let r = fx.up(&dist_of(&old()));
    assert_eq!(coder(&r).outcome, Outcome::Installed);
    assert!(r.ok);
    assert_eq!(fx.read(LIVE).unwrap(), old());
    assert_eq!(fx.read(PRISTINE).unwrap(), old());
    assert!(r.report_path.is_file());
    assert!(r.report_path.is_absolute());

    let r = fx.up(&dist_of(&old()));
    assert_eq!(coder(&r).outcome, Outcome::Current);

    // P != I, L == P → adopted (live and pristine advance).
    let r = fx.up(&dist_of(&new()));
    assert_eq!(coder(&r).outcome, Outcome::Adopted);
    assert_eq!(fx.read(LIVE).unwrap(), new());
    assert_eq!(fx.read(PRISTINE).unwrap(), new());
    assert!(fx.record().is_none());

    // P == I, L absent → adopted (restore).
    fs::remove_file(fx.p(LIVE)).unwrap();
    let r = fx.up(&dist_of(&new()));
    assert_eq!(coder(&r).outcome, Outcome::Adopted);
    assert_eq!(fx.read(LIVE).unwrap(), new());
}

#[test]
fn merged_advances_pristine_to_incoming_not_the_merge() {
    let fx = Fx::new();
    fx.seed(&old());
    let local = body(&[(8, "line 8 LOCAL")]);
    fx.write(LIVE, &local);
    let r = fx.up(&dist_of(&new()));
    assert_eq!(coder(&r).outcome, Outcome::Merged);
    assert!(r.ok);
    assert_eq!(
        fx.read(LIVE).unwrap(),
        body(&[(2, "line 2 NEW"), (8, "line 8 LOCAL")])
    );
    assert_eq!(fx.read(PRISTINE).unwrap(), new());
    assert!(fx.record().is_none(), "clean merges retain no evidence");
    let r = fx.up(&dist_of(&new()));
    assert_eq!(coder(&r).outcome, Outcome::Current);
    assert!(fx.check(&dist_of(&new())).ok);
}

#[test]
fn conflicted_leaves_both_trees_untouched_and_writes_artifacts() {
    let fx = Fx::new();
    fx.seed(&old());
    fx.write(LIVE, &body(&[(2, "line 2 LOCAL")]));
    // A second role adopts normally in the same run.
    fx.write(".agents/skills/ab-tester/SKILL.md", "tester old\n");
    fx.write(
        ".agents/skills/.ab-pristine/ab-tester/SKILL.md",
        "tester old\n",
    );
    let dist = SkillDistribution::from_files([
        (SKILL, "SKILL.md", new().into_bytes()),
        ("ab-tester", "SKILL.md", b"tester new\n".to_vec()),
    ]);
    let before = fx.snapshot();
    let r = fx.up(&dist);
    assert!(!r.ok);
    let c = coder(&r);
    assert_eq!(c.outcome, Outcome::Conflicted);
    assert_eq!(c.evidence, Some(EvidenceStatus::Recorded));
    assert_eq!(file(&r, "ab-tester", "SKILL.md").outcome, Outcome::Adopted);
    assert_eq!(fx.read(LIVE).unwrap(), body(&[(2, "line 2 LOCAL")]));
    assert_eq!(fx.read(PRISTINE).unwrap(), old());
    for (k, v) in &before {
        if k.contains("ab-coder") {
            assert_eq!(fx.snapshot().get(k), Some(v), "{k}");
        }
    }
    let paths = c.conflict.as_ref().unwrap();
    for p in [
        &paths.local,
        &paths.incoming,
        &paths.conflict,
        paths.base.as_ref().unwrap(),
        paths.diff3.as_ref().unwrap(),
        &paths.evidence,
    ] {
        assert!(p.is_absolute() && p.is_file(), "{}", p.display());
    }
    let conflict = fs::read_to_string(&paths.conflict).unwrap();
    assert!(conflict.contains("<<<<<<< live\n"));
    assert!(conflict.contains(">>>>>>> incoming\n"));
    assert_eq!(fs::read_to_string(&paths.incoming).unwrap(), new());
    assert_eq!(
        fs::read_to_string(paths.base.clone().unwrap()).unwrap(),
        old()
    );
    // Report JSON lists the conflict.
    let json: serde_json::Value =
        serde_json::from_slice(&fs::read(&r.report_path).unwrap()).unwrap();
    assert_eq!(json["files"][0]["outcome"], "conflicted");
    assert_eq!(json["counts"]["conflicted"], 1);
}

#[test]
fn no_baseline_identical_adopts_and_different_conflicts_two_way() {
    let fx = Fx::new();
    fx.write(LIVE, &new());
    let r = fx.up(&dist_of(&new()));
    assert_eq!(coder(&r).outcome, Outcome::Adopted);
    assert_eq!(fx.read(PRISTINE).unwrap(), new());

    let fx = Fx::new();
    fx.write(LIVE, &body(&[(2, "line 2 LOCAL")]));
    let r = fx.up(&dist_of(&new()));
    let c = coder(&r);
    assert_eq!(c.outcome, Outcome::Conflicted);
    let paths = c.conflict.as_ref().unwrap();
    assert!(paths.base.is_none());
    let expected = body(&[(
        2,
        "<<<<<<< live\nline 2 LOCAL\n=======\nline 2 NEW\n>>>>>>> incoming",
    )]);
    assert_eq!(fs::read_to_string(&paths.conflict).unwrap(), expected);
    assert!(
        fs::read_to_string(paths.diff3.as_ref().unwrap())
            .unwrap()
            .contains("||||||| empty")
    );
    assert!(!fx.p(PRISTINE).exists());
    match &fx.record().unwrap().entries[0].obligation {
        Obligation::Merge { two_way, base, .. } => {
            assert!(*two_way);
            assert!(base.is_none());
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn upstream_added_removed_and_released_files() {
    let fx = Fx::new();
    fx.seed(&old());
    fx.write(".agents/skills/ab-coder/gone.md", "gone\n");
    fx.write(".agents/skills/.ab-pristine/ab-coder/gone.md", "gone\n");
    fx.write(".agents/skills/ab-coder/kept.md", "kept LOCAL\n");
    fx.write(".agents/skills/.ab-pristine/ab-coder/kept.md", "kept\n");
    fx.write(".agents/skills/.ab-pristine/ab-coder/absent.md", "absent\n");
    // A live-only extra file is never touched.
    fx.write(".agents/skills/ab-coder/extra.md", "mine\n");
    let dist = SkillDistribution::from_files([
        (SKILL, "SKILL.md", old().into_bytes()),
        (SKILL, "refs/added.md", b"added\n".to_vec()),
    ]);
    let r = fx.up(&dist);
    assert!(r.ok, "{:#?}", r.files);
    assert_eq!(file(&r, SKILL, "refs/added.md").outcome, Outcome::Installed);
    assert_eq!(
        fx.read(".agents/skills/ab-coder/refs/added.md").unwrap(),
        "added\n"
    );
    assert_eq!(file(&r, SKILL, "gone.md").outcome, Outcome::Removed);
    assert!(!fx.p(".agents/skills/ab-coder/gone.md").exists());
    assert!(
        !fx.p(".agents/skills/.ab-pristine/ab-coder/gone.md")
            .exists()
    );
    assert_eq!(file(&r, SKILL, "kept.md").outcome, Outcome::Released);
    assert_eq!(
        fx.read(".agents/skills/ab-coder/kept.md").unwrap(),
        "kept LOCAL\n"
    );
    assert!(
        !fx.p(".agents/skills/.ab-pristine/ab-coder/kept.md")
            .exists()
    );
    assert_eq!(file(&r, SKILL, "absent.md").outcome, Outcome::Removed);
    assert!(
        !fx.p(".agents/skills/.ab-pristine/ab-coder/absent.md")
            .exists()
    );
    assert_eq!(
        fx.read(".agents/skills/ab-coder/extra.md").unwrap(),
        "mine\n"
    );
    assert!(fx.check(&dist).ok, "{:#?}", fx.check(&dist));
}

#[test]
fn non_distributed_skills_and_1x_baselines_are_never_touched() {
    let fx = Fx::new();
    fx.seed(&old());
    fx.write(".agents/skills/ab-custom/SKILL.md", "custom\n");
    fx.write(".agents/skills/.ab-pristine/ab-plan/SKILL.md", "1.x\n");
    fx.write(".agents/skills/other/SKILL.md", "other\n");
    let before = fx.snapshot();
    let r = fx.up(&dist_of(&old()));
    assert!(r.ok);
    assert_eq!(r.files.len(), 1);
    assert_eq!(fx.snapshot(), before);
    assert!(fx.check(&dist_of(&old())).ok);
}

#[test]
fn merge_failure_blocks_without_writes() {
    let fx = Fx::new();
    fx.seed(&old());
    fx.write(LIVE, &body(&[(8, "line 8 LOCAL")]));
    let before = fx.snapshot();
    let mut faults = Faults {
        fail_merge: Some((SKILL.into(), "SKILL.md".into())),
        ..Faults::none()
    };
    let r = fx.up_with(&dist_of(&new()), &mut faults).unwrap();
    assert_eq!(coder(&r).outcome, Outcome::Blocked);
    assert_eq!(coder(&r).kind, Some(BlockKind::MergeFailed));
    assert!(!r.ok);
    assert_eq!(fx.snapshot(), before);
}

#[test]
fn live_changed_between_decision_and_write_blocks() {
    let fx = Fx::new();
    fx.seed(&old());
    let mut faults = Faults {
        before_live_write: Some(Box::new(|p: &Path| fs::write(p, "raced\n").unwrap())),
        ..Faults::none()
    };
    let r = fx.up_with(&dist_of(&new()), &mut faults).unwrap();
    assert_eq!(coder(&r).kind, Some(BlockKind::LiveChanged));
    assert_eq!(fx.read(LIVE).unwrap(), "raced\n");
    assert_eq!(fx.read(PRISTINE).unwrap(), old());
}

// ---------------------------------------------------------------------------------------------
// Path safety
// ---------------------------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn live_leaf_and_role_dir_symlinks_block_without_touching_targets() {
    for case in ["leaf", "dangling", "role_dir"] {
        let fx = Fx::new();
        let outside = TempDir::new().unwrap();
        fx.seed(&old());
        match case {
            "leaf" => {
                fs::write(outside.path().join("f.md"), "OUTSIDE").unwrap();
                fs::remove_file(fx.p(LIVE)).unwrap();
                symlink(outside.path().join("f.md"), fx.p(LIVE)).unwrap();
            }
            "dangling" => {
                fs::remove_file(fx.p(LIVE)).unwrap();
                symlink(outside.path().join("missing.md"), fx.p(LIVE)).unwrap();
            }
            _ => {
                fs::remove_dir_all(fx.p(".agents/skills/ab-coder")).unwrap();
                symlink(outside.path(), fx.p(".agents/skills/ab-coder")).unwrap();
            }
        }
        let outside_before = snapshot_dir(outside.path(), "");
        let r = fx.up(&dist_of(&new()));
        assert_eq!(coder(&r).kind, Some(BlockKind::UnsafePath), "{case}");
        assert_eq!(snapshot_dir(outside.path(), ""), outside_before, "{case}");
        assert!(!outside.path().join("missing.md").exists());
        assert_eq!(fx.read(PRISTINE).unwrap(), old(), "{case}");
        let c = fx.check(&dist_of(&new()));
        assert!(!c.ok);
        assert!(
            c.violations.iter().any(|v| v.rule == "unsafe_path"),
            "{case}"
        );
    }
}

#[cfg(unix)]
#[test]
fn pristine_symlinks_block_and_never_read_as_no_baseline() {
    // Pristine leaf symlink.
    let fx = Fx::new();
    let outside = TempDir::new().unwrap();
    fx.seed(&old());
    fs::write(outside.path().join("p.md"), old()).unwrap();
    fs::remove_file(fx.p(PRISTINE)).unwrap();
    symlink(outside.path().join("p.md"), fx.p(PRISTINE)).unwrap();
    let r = fx.up(&dist_of(&new()));
    assert_eq!(coder(&r).kind, Some(BlockKind::UnsafePath));
    assert_eq!(
        fs::read_to_string(outside.path().join("p.md")).unwrap(),
        old()
    );
    assert_eq!(fx.read(LIVE).unwrap(), old());

    // Pristine role-dir symlink.
    let fx = Fx::new();
    let outside = TempDir::new().unwrap();
    fx.write(LIVE, &old());
    fs::create_dir_all(fx.p(".agents/skills/.ab-pristine")).unwrap();
    fs::write(outside.path().join("SKILL.md"), old()).unwrap();
    symlink(outside.path(), fx.p(".agents/skills/.ab-pristine/ab-coder")).unwrap();
    let r = fx.up(&dist_of(&new()));
    assert_eq!(coder(&r).kind, Some(BlockKind::UnsafePath));
    assert_eq!(snapshot_dir(outside.path(), "").len(), 1);

    // Nested `refs` symlink inside the live role dir.
    let fx = Fx::new();
    let outside = TempDir::new().unwrap();
    fx.seed(&old());
    symlink(outside.path(), fx.p(".agents/skills/ab-coder/refs")).unwrap();
    let dist = SkillDistribution::from_files([
        (SKILL, "SKILL.md", old().into_bytes()),
        (SKILL, "refs/x.md", b"x\n".to_vec()),
    ]);
    let r = fx.up(&dist);
    assert_eq!(
        file(&r, SKILL, "refs/x.md").kind,
        Some(BlockKind::UnsafePath)
    );
    assert!(fs::read_dir(outside.path()).unwrap().next().is_none());
}

#[cfg(unix)]
#[test]
fn shared_parent_symlinks_refuse_the_run() {
    for (link, label) in [
        (".agents/skills/.ab-pristine", "pristine"),
        (".agents/skills", "skills"),
    ] {
        for dangling in [false, true] {
            let fx = Fx::new();
            let outside = TempDir::new().unwrap();
            if label == "pristine" {
                fs::create_dir_all(fx.p(".agents/skills/ab-coder")).unwrap();
                fs::write(fx.p(LIVE), old()).unwrap();
            } else {
                fs::create_dir_all(fx.p(".agents")).unwrap();
            }
            let target = if dangling {
                outside.path().join("missing")
            } else {
                outside.path().to_path_buf()
            };
            symlink(&target, fx.p(link)).unwrap();
            let err = upgrade(&fx.tree(), &dist_of(&new()), fx.state()).unwrap_err();
            assert!(format!("{err:#}").contains("refusing"), "{err:#}");
            assert!(fs::read_dir(outside.path()).unwrap().next().is_none());
            assert!(!outside.path().join("missing").exists());
            assert!(
                !EvidenceStore::SHARED.artifacts_dir(fx.state()).exists(),
                "no run dir"
            );
            let c = fx.check(&dist_of(&new()));
            assert!(
                c.violations.iter().any(|v| v.rule == "unsafe_path"),
                "{label}"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn dir_at_file_fifo_and_unreadable_files_block() {
    // Directory where the live file should be.
    let fx = Fx::new();
    fx.write(PRISTINE, &old());
    fs::create_dir_all(fx.p(LIVE)).unwrap();
    let r = fx.up(&dist_of(&new()));
    assert_eq!(coder(&r).kind, Some(BlockKind::UnsafePath));

    // Directory where the pristine file should be.
    let fx = Fx::new();
    fx.write(LIVE, &old());
    fs::create_dir_all(fx.p(PRISTINE)).unwrap();
    let r = fx.up(&dist_of(&new()));
    assert_eq!(coder(&r).kind, Some(BlockKind::UnsafePath));

    // FIFO leaf.
    let fx = Fx::new();
    fx.write(PRISTINE, &old());
    fs::create_dir_all(fx.p(".agents/skills/ab-coder")).unwrap();
    let c = std::ffi::CString::new(fx.p(LIVE).to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o644) }, 0);
    let r = fx.up(&dist_of(&new()));
    assert_eq!(coder(&r).kind, Some(BlockKind::UnsafePath));

    if running_as_root() {
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let fx = Fx::new();
    fx.seed(&old());
    fs::set_permissions(fx.p(PRISTINE), fs::Permissions::from_mode(0o000)).unwrap();
    let r = fx.up(&dist_of(&new()));
    assert_eq!(coder(&r).kind, Some(BlockKind::IoError));
    fs::set_permissions(fx.p(PRISTINE), fs::Permissions::from_mode(0o644)).unwrap();
}

// ---------------------------------------------------------------------------------------------
// Evidence lifecycle and anti-laundering
// ---------------------------------------------------------------------------------------------

#[test]
fn valid_resolution_passes_check_and_rerun_retires() {
    let (fx, report) = conflict_fx();
    let d = dist_of(&new());
    let c = fx.check(&d);
    assert!(!c.ok);
    assert!(has_violation(&c, "baseline", "differs"));
    assert!(has_violation(&c, "clean_regions", "unresolved conflict"));
    resolve_validly(&fx, &report);
    let c = fx.check(&d);
    assert!(c.ok, "{:#?}", c);
    let r = fx.up(&d);
    assert_eq!(coder(&r).outcome, Outcome::Current);
    assert_eq!(coder(&r).evidence, Some(EvidenceStatus::Retired));
    assert!(fx.record_files().is_empty());
    let c = fx.check(&d);
    assert!(c.ok);
    assert!(
        c.notes
            .iter()
            .any(|n| n.contains("no pending merge evidence"))
    );
}

#[test]
fn unresolved_rerun_reports_conflicted_carried() {
    let (fx, report) = conflict_fx();
    let before = fx.snapshot();
    let r = fx.up(&dist_of(&new()));
    let c = coder(&r);
    assert_eq!(c.outcome, Outcome::Conflicted);
    assert_eq!(c.evidence, Some(EvidenceStatus::Carried));
    assert_eq!(
        c.conflict.as_ref().unwrap().conflict,
        coder(&report).conflict.as_ref().unwrap().conflict,
        "points at the existing entry's artifacts"
    );
    assert!(!r.ok);
    assert_eq!(fx.snapshot(), before);
}

#[test]
fn conflict_marker_and_frontmatter_rules() {
    let (fx, report) = conflict_fx();
    resolve_validly(&fx, &report);
    let d = dist_of(&new());
    // Marker inside the hunk region is still a conflict marker.
    fx.write(LIVE, &body(&[(2, "<<<<<<< live")]));
    let c = fx.check(&d);
    assert!(c.violations.iter().any(|v| v.rule == "conflict_marker"));
    // A bare ======= is not flagged.
    fx.write(LIVE, &body(&[(2, "=======")]));
    assert!(
        !fx.check(&d)
            .violations
            .iter()
            .any(|v| v.rule == "conflict_marker")
    );
    // Frontmatter name changed (outside hunks too, so clean_regions also fires).
    fx.write(LIVE, &new().replace("name: ab-coder", "name: other"));
    assert!(has_violation(
        &fx.check(&d),
        "frontmatter",
        "should be `ab-coder`"
    ));
    fx.write(LIVE, "no frontmatter\n");
    assert!(has_violation(&fx.check(&d), "frontmatter", "does not open"));
    fs::remove_file(fx.p(LIVE)).unwrap();
    let c = fx.check(&d);
    assert!(has_violation(&c, "frontmatter", "missing"));
    assert!(has_violation(&c, "clean_regions", "live missing"));
}

#[test]
fn check_baseline_rules_and_skipped_roles() {
    let fx = Fx::new();
    let d = dist_of(&new());
    // Neither tree: role skipped.
    assert!(fx.check(&d).ok);
    fx.write(LIVE, &new());
    assert!(has_violation(&fx.check(&d), "baseline", "missing baseline"));
    fx.write(PRISTINE, &old());
    assert!(has_violation(&fx.check(&d), "baseline", "differs"));
    fx.write(PRISTINE, &new());
    fx.write(".agents/skills/.ab-pristine/ab-coder/extra.md", "x\n");
    assert!(has_violation(&fx.check(&d), "baseline", "extra file"));
    fs::remove_file(fx.p(".agents/skills/.ab-pristine/ab-coder/extra.md")).unwrap();
    assert!(fx.check(&d).ok);
}

/// #2247: blocked → repair laundering is refused.
#[cfg(unix)]
#[test]
fn blocked_symlink_rerun_never_launders_invalid_resolution() {
    let (fx, report) = conflict_fx();
    let d = dist_of(&new());
    // Resolve the hunk AND edit a clean line, then copy incoming.
    let invalid = body(&[(2, "line 2 NEW + LOCAL"), (6, "line 6 SNEAKY")]);
    fx.write(LIVE, &invalid);
    fs::copy(
        &coder(&report).conflict.as_ref().unwrap().incoming,
        fx.p(PRISTINE),
    )
    .unwrap();
    let rec_before = fx.record().unwrap();

    // Replace live with a symlink to an outside copy and rerun.
    let outside = TempDir::new().unwrap();
    fs::write(outside.path().join("copy.md"), &invalid).unwrap();
    fs::remove_file(fx.p(LIVE)).unwrap();
    symlink(outside.path().join("copy.md"), fx.p(LIVE)).unwrap();
    let r = fx.up(&d);
    assert_eq!(coder(&r).kind, Some(BlockKind::UnsafePath));
    assert_eq!(coder(&r).evidence, Some(EvidenceStatus::Carried));
    assert_eq!(fx.record().unwrap().entries, rec_before.entries);
    assert_eq!(
        fs::read_to_string(outside.path().join("copy.md")).unwrap(),
        invalid
    );

    // Restore the invalid regular file: check fails naming the range.
    fs::remove_file(fx.p(LIVE)).unwrap();
    fx.write(LIVE, &invalid);
    let c = fx.check(&d);
    assert!(has_violation(&c, "clean_regions", "clean lines"), "{c:#?}");
    let before = fx.snapshot();
    let r = fx.up(&d);
    assert_eq!(coder(&r).kind, Some(BlockKind::UnresolvedEvidence));
    assert_eq!(coder(&r).evidence, Some(EvidenceStatus::Carried));
    assert_eq!(fx.snapshot(), before);

    // Repair the clean line: current + retired.
    fx.write(LIVE, &body(&[(2, "line 2 NEW + LOCAL")]));
    let r = fx.up(&d);
    assert_eq!(coder(&r).outcome, Outcome::Current);
    assert_eq!(coder(&r).evidence, Some(EvidenceStatus::Retired));
    assert!(fx.check(&d).ok);
    assert!(fx.record_files().is_empty());
}

#[test]
fn invalid_resolution_is_never_recomputed_with_same_incoming() {
    let (fx, _) = conflict_fx();
    // Invalid: resolve and edit a clean line, pristine NOT copied.
    fx.write(LIVE, &body(&[(2, "line 2 NEW"), (6, "line 6 SNEAKY")]));
    let rec = fx.record().unwrap();
    let before = fx.snapshot();
    let r = fx.up(&dist_of(&new()));
    assert_eq!(coder(&r).kind, Some(BlockKind::UnresolvedEvidence));
    assert_eq!(fx.snapshot(), before);
    assert_eq!(fx.record().unwrap(), rec);
}

#[test]
fn invalid_resolution_blocks_even_when_newer_would_merge_cleanly() {
    let (fx, report) = conflict_fx();
    fx.write(LIVE, &body(&[(2, "line 2 NEW"), (6, "line 6 SNEAKY")]));
    fs::copy(
        &coder(&report).conflict.as_ref().unwrap().incoming,
        fx.p(PRISTINE),
    )
    .unwrap();
    let d = dist_of(&newer_clean());
    let before = fx.snapshot();
    let r = fx.up(&d);
    assert_eq!(coder(&r).kind, Some(BlockKind::UnresolvedEvidence));
    assert_eq!(fx.snapshot(), before);
    let c = fx.check(&d);
    assert!(has_violation(&c, "clean_regions", "stale"));
    assert!(has_violation(&c, "clean_regions", "clean lines"));
}

#[test]
fn valid_resolution_with_newer_clean_merges_and_retires() {
    let (fx, report) = conflict_fx();
    resolve_validly(&fx, &report);
    let r = fx.up(&dist_of(&newer_clean()));
    assert_eq!(coder(&r).outcome, Outcome::Merged);
    assert_eq!(coder(&r).evidence, Some(EvidenceStatus::Retired));
    assert_eq!(
        fx.read(LIVE).unwrap(),
        body(&[(2, "line 2 NEW + LOCAL"), (10, "line 10 NEWER")])
    );
    assert!(fx.record_files().is_empty());
    assert!(fx.check(&dist_of(&newer_clean())).ok);
}

#[test]
fn valid_resolution_with_conflicting_newer_supersedes() {
    let (fx, report) = conflict_fx();
    resolve_validly(&fx, &report);
    let e = fx.record().unwrap().entries[0].clone();
    let r = fx.up(&dist_of(&newer_conflicting()));
    let c = coder(&r);
    assert_eq!(c.outcome, Outcome::Conflicted);
    assert_eq!(c.evidence, Some(EvidenceStatus::Superseded));
    assert_eq!(
        c.evidence_supersedes.as_deref(),
        Some(e.obligation.run_id())
    );
    let rec = fx.record().unwrap();
    assert_eq!(rec.entries.len(), 1);
    assert_eq!(
        rec.entries[0].supersedes.as_deref(),
        Some(e.obligation.run_id())
    );
    assert_ne!(rec.entries[0].obligation.run_id(), e.obligation.run_id());
}

#[test]
fn resolution_completion_copies_pristine_and_retires() {
    let (fx, _) = conflict_fx();
    fx.write(LIVE, &body(&[(2, "line 2 NEW + LOCAL")]));
    let r = fx.up(&dist_of(&new()));
    assert_eq!(coder(&r).outcome, Outcome::Adopted);
    assert_eq!(coder(&r).evidence, Some(EvidenceStatus::Retired));
    assert_eq!(fx.read(PRISTINE).unwrap(), new());
    assert_eq!(fx.read(LIVE).unwrap(), body(&[(2, "line 2 NEW + LOCAL")]));
    assert!(fx.check(&dist_of(&new())).ok);
}

#[test]
fn two_way_resolution_completion() {
    let fx = Fx::new();
    fx.write(LIVE, &body(&[(2, "line 2 LOCAL")]));
    let r = fx.up(&dist_of(&new()));
    assert_eq!(coder(&r).outcome, Outcome::Conflicted);
    fx.write(LIVE, &body(&[(2, "line 2 NEW and LOCAL")]));
    let r = fx.up(&dist_of(&new()));
    assert_eq!(coder(&r).outcome, Outcome::Adopted);
    assert_eq!(coder(&r).evidence, Some(EvidenceStatus::Retired));
    assert_eq!(fx.read(PRISTINE).unwrap(), new());
}

#[test]
fn partial_write_carries_exact_obligation() {
    let (fx, report) = conflict_fx();
    resolve_validly(&fx, &report);
    let d = dist_of(&newer_clean());
    let mut faults = Faults {
        fail_pristine_write: Some((SKILL.into(), "SKILL.md".into())),
        ..Faults::none()
    };
    let r = fx.up_with(&d, &mut faults).unwrap();
    let c = coder(&r);
    assert_eq!(c.kind, Some(BlockKind::IoError));
    assert!(
        c.reason
            .as_deref()
            .unwrap()
            .contains("live already updated")
    );
    assert_eq!(c.evidence, Some(EvidenceStatus::CarriedExact));
    let rec = fx.record().unwrap();
    let written = match &rec.entries[0].obligation {
        Obligation::Exact { written, .. } => written.clone(),
        other => panic!("{other:?}"),
    };
    assert_eq!(fs::read(&written).unwrap(), fs::read(fx.p(LIVE)).unwrap());
    assert!(has_violation(
        &fx.check(&d),
        "clean_regions",
        "interrupted upgrade"
    ));

    // Edit live → blocked.
    let merged = fx.read(LIVE).unwrap();
    fx.write(LIVE, &merged.replace("line 5 original", "line 5 EDIT"));
    let r = fx.up(&d);
    assert_eq!(coder(&r).kind, Some(BlockKind::UnresolvedEvidence));
    // Restore → converges.
    fx.write(LIVE, &merged);
    let r = fx.up(&d);
    assert!(matches!(
        coder(&r).outcome,
        Outcome::Merged | Outcome::Current
    ));
    assert_eq!(coder(&r).evidence, Some(EvidenceStatus::Retired));
    assert!(fx.check(&d).ok, "{:#?}", fx.check(&d));
}

#[cfg(unix)]
#[test]
fn prospective_record_failure_aborts_before_any_tree_write() {
    if running_as_root() {
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let fx = Fx::new();
    fx.seed(&old());
    fx.write(LIVE, &body(&[(2, "line 2 LOCAL")]));
    fx.write(".agents/skills/ab-tester/SKILL.md", "t old\n");
    fx.write(".agents/skills/.ab-pristine/ab-tester/SKILL.md", "t old\n");
    let pending = EvidenceStore::SHARED.pending_dir(fx.state());
    fs::create_dir_all(&pending).unwrap();
    fs::set_permissions(&pending, fs::Permissions::from_mode(0o500)).unwrap();
    let dist = SkillDistribution::from_files([
        (SKILL, "SKILL.md", new().into_bytes()),
        ("ab-tester", "SKILL.md", b"t new\n".to_vec()),
    ]);
    let before = fx.snapshot();
    let err = upgrade(&fx.tree(), &dist, fx.state()).unwrap_err();
    assert!(format!("{err:#}").contains("evidence record"), "{err:#}");
    fs::set_permissions(&pending, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(fx.snapshot(), before);
    assert!(fx.record_files().is_empty());
}

#[test]
fn final_record_failure_leaves_valid_prospective_record() {
    let (fx, report) = conflict_fx();
    resolve_validly(&fx, &report);
    let e = fx.record().unwrap().entries[0].clone();
    let d = dist_of(&newer_clean());
    let mut faults = Faults {
        fail_final_record: true,
        ..Faults::none()
    };
    let r = fx.up_with(&d, &mut faults).unwrap();
    assert!(!r.ok);
    assert!(!r.warnings.is_empty());
    let rec = fx.record().unwrap();
    assert_eq!(rec.entries.len(), 1);
    assert_eq!(rec.entries[0].obligation, e.obligation);
    let pw = rec.entries[0].pending_write.as_ref().unwrap();
    assert_eq!(
        fs::read(&pw.written).unwrap(),
        fs::read(fx.p(LIVE)).unwrap()
    );
    assert!(has_violation(
        &fx.check(&d),
        "clean_regions",
        "interrupted upgrade"
    ));
    let r = fx.up(&d);
    assert_eq!(coder(&r).outcome, Outcome::Current);
    assert_eq!(coder(&r).evidence, Some(EvidenceStatus::Retired));
    assert!(fx.record_files().is_empty());
    assert!(fx.check(&d).ok);
}

#[test]
fn blocked_outcomes_never_retire() {
    // merge_failed with a passing E.
    let (fx, report) = conflict_fx();
    resolve_validly(&fx, &report);
    let rec = fx.record().unwrap();
    let mut faults = Faults {
        fail_merge: Some((SKILL.into(), "SKILL.md".into())),
        ..Faults::none()
    };
    let r = fx.up_with(&dist_of(&newer_clean()), &mut faults).unwrap();
    assert_eq!(coder(&r).kind, Some(BlockKind::MergeFailed));
    assert_eq!(coder(&r).evidence, Some(EvidenceStatus::Carried));
    assert_eq!(fx.record().unwrap().entries, rec.entries);

    // live_changed.
    let mut faults = Faults {
        before_live_write: Some(Box::new(|p: &Path| {
            let s = fs::read_to_string(p).unwrap();
            fs::write(p, s.replace("line 12 original", "line 12 RACE")).unwrap();
        })),
        ..Faults::none()
    };
    let r = fx.up_with(&dist_of(&newer_clean()), &mut faults).unwrap();
    assert_eq!(coder(&r).kind, Some(BlockKind::LiveChanged));
    assert_ne!(coder(&r).evidence, Some(EvidenceStatus::Retired));
    assert_eq!(fx.record().unwrap().entries, rec.entries);

    // Pristine fault on resolution completion (no live write): entry byte-identical.
    let (fx, _) = conflict_fx();
    fx.write(LIVE, &body(&[(2, "line 2 NEW + LOCAL")]));
    let rec = fx.record().unwrap();
    let mut faults = Faults {
        fail_pristine_write: Some((SKILL.into(), "SKILL.md".into())),
        ..Faults::none()
    };
    let r = fx.up_with(&dist_of(&new()), &mut faults).unwrap();
    assert_eq!(coder(&r).kind, Some(BlockKind::IoError));
    assert_eq!(coder(&r).evidence, Some(EvidenceStatus::Carried));
    assert_eq!(fx.record().unwrap().entries, rec.entries);
}

// ---------------------------------------------------------------------------------------------
// Removed upstream (B4)
// ---------------------------------------------------------------------------------------------

fn notes_old() -> String {
    "# Notes\n\none\ntwo\nthree\nfour\nfive\nsix\n".into()
}
fn notes_new() -> String {
    "# Notes\n\none\nTWO-NEW\nthree\nfour\nfive\nsix\n".into()
}
const NOTES: &str = ".agents/skills/ab-coder/notes.md";
const NOTES_P: &str = ".agents/skills/.ab-pristine/ab-coder/notes.md";

fn two_file(skill_md: &str, notes: Option<&str>) -> SkillDistribution {
    let mut files = vec![(SKILL, "SKILL.md", skill_md.as_bytes().to_vec())];
    if let Some(n) = notes {
        files.push((SKILL, "notes.md", n.as_bytes().to_vec()));
    }
    SkillDistribution::from_files(files)
}

/// E on notes.md (local edit conflicts with NEW), P(notes.md) still OLD.
fn notes_conflict_fx() -> (Fx, UpgradeReport) {
    let fx = Fx::new();
    fx.seed(&old());
    fx.write(NOTES, "# Notes\n\none\nTWO-LOCAL\nthree\nfour\nfive\nsix\n");
    fx.write(NOTES_P, &notes_old());
    let r = fx.up(&two_file(&old(), Some(&notes_new())));
    assert_eq!(file(&r, SKILL, "notes.md").outcome, Outcome::Conflicted);
    (fx, r)
}

#[test]
fn removed_upstream_with_live_deleted_and_pristine_present_retires() {
    let (fx, _) = notes_conflict_fx();
    fs::remove_file(fx.p(NOTES)).unwrap();
    let d = two_file(&old(), None);
    let r = fx.up(&d);
    let n = file(&r, SKILL, "notes.md");
    assert_eq!(n.outcome, Outcome::Removed);
    assert_eq!(n.evidence, Some(EvidenceStatus::Retired));
    assert!(!fx.p(NOTES_P).exists());
    assert!(fx.p(PRISTINE).exists());
    assert!(fx.record_files().is_empty());
    assert!(fx.check(&d).ok, "{:#?}", fx.check(&d));
}

#[test]
fn removed_upstream_with_pristine_absent_retires_without_writes() {
    let (fx, _) = notes_conflict_fx();
    fs::remove_file(fx.p(NOTES)).unwrap();
    fs::remove_file(fx.p(NOTES_P)).unwrap();
    let before = fx.snapshot();
    let r = fx.up(&two_file(&old(), None));
    assert_eq!(
        file(&r, SKILL, "notes.md").evidence,
        Some(EvidenceStatus::Retired)
    );
    let after = fx.snapshot();
    let tree = |m: &BTreeMap<String, Snap>| {
        m.iter()
            .filter(|(k, _)| k.starts_with("agents/"))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(tree(&after), tree(&before));
    assert!(fx.record_files().is_empty());
}

#[test]
fn removed_upstream_pristine_delete_failure_carries_then_retires() {
    let (fx, _) = notes_conflict_fx();
    fs::remove_file(fx.p(NOTES)).unwrap();
    let rec = fx.record().unwrap();
    let mut faults = Faults {
        fail_pristine_write: Some((SKILL.into(), "notes.md".into())),
        ..Faults::none()
    };
    let r = fx.up_with(&two_file(&old(), None), &mut faults).unwrap();
    assert_eq!(file(&r, SKILL, "notes.md").kind, Some(BlockKind::IoError));
    assert_eq!(fx.record().unwrap().entries, rec.entries);
    let r = fx.up(&two_file(&old(), None));
    assert_eq!(file(&r, SKILL, "notes.md").outcome, Outcome::Removed);
    assert_eq!(
        file(&r, SKILL, "notes.md").evidence,
        Some(EvidenceStatus::Retired)
    );
}

#[cfg(unix)]
#[test]
fn removed_upstream_pristine_symlink_blocks() {
    let (fx, _) = notes_conflict_fx();
    fs::remove_file(fx.p(NOTES)).unwrap();
    let outside = TempDir::new().unwrap();
    fs::write(outside.path().join("n.md"), notes_old()).unwrap();
    fs::remove_file(fx.p(NOTES_P)).unwrap();
    symlink(outside.path().join("n.md"), fx.p(NOTES_P)).unwrap();
    let r = fx.up(&two_file(&old(), None));
    let n = file(&r, SKILL, "notes.md");
    assert_eq!(n.kind, Some(BlockKind::UnsafePath));
    assert_eq!(n.evidence, Some(EvidenceStatus::Carried));
    assert_eq!(
        fs::read_to_string(outside.path().join("n.md")).unwrap(),
        notes_old()
    );
}

#[test]
fn interrupted_removal_resumes_via_b4() {
    let (fx, r) = notes_conflict_fx();
    // Resolve by taking incoming in the hunk; copy incoming → P, so L == P and E passes.
    fx.write(NOTES, &notes_new());
    let c = file(&r, SKILL, "notes.md").conflict.clone().unwrap();
    fs::copy(&c.incoming, fx.p(NOTES_P)).unwrap();
    let d = two_file(&old(), None);
    let mut faults = Faults {
        stop_after: Some(Stop::LiveWrite {
            skill: SKILL.into(),
            file: "notes.md".into(),
        }),
        ..Faults::none()
    };
    let err = fx.up_with(&d, &mut faults).unwrap_err();
    assert!(err.downcast_ref::<Stopped>().is_some());
    assert!(!fx.p(NOTES).exists());
    assert!(fx.p(NOTES_P).exists());
    assert_eq!(fx.record().unwrap().entries.len(), 1);
    let r = fx.up(&d);
    assert_eq!(file(&r, SKILL, "notes.md").outcome, Outcome::Removed);
    assert_eq!(
        file(&r, SKILL, "notes.md").evidence,
        Some(EvidenceStatus::Retired)
    );
    assert!(!fx.p(NOTES_P).exists());
}

#[test]
fn removed_upstream_with_invalid_live_present_stays_blocked() {
    let (fx, _) = notes_conflict_fx();
    fx.write(NOTES, "# Notes EDIT\n\none\nTWO\nthree\nfour\nfive\nsix\n");
    let r = fx.up(&two_file(&old(), None));
    let n = file(&r, SKILL, "notes.md");
    assert_eq!(n.kind, Some(BlockKind::UnresolvedEvidence));
    assert!(fx.p(NOTES_P).exists(), "released is not applied");
    assert_eq!(n.evidence, Some(EvidenceStatus::Carried));
}

#[test]
fn removed_upstream_with_valid_live_present_releases() {
    let (fx, _) = notes_conflict_fx();
    fx.write(
        NOTES,
        "# Notes\n\none\nTWO-RESOLVED\nthree\nfour\nfive\nsix\n",
    );
    let r = fx.up(&two_file(&old(), None));
    let n = file(&r, SKILL, "notes.md");
    assert_eq!(n.outcome, Outcome::Released);
    assert_eq!(n.evidence, Some(EvidenceStatus::Retired));
    assert!(!fx.p(NOTES_P).exists());
    assert!(fx.p(NOTES).exists());
}

// ---------------------------------------------------------------------------------------------
// Fail-closed evidence loading
// ---------------------------------------------------------------------------------------------

fn assert_fail_closed(fx: &Fx, d: &SkillDistribution, needle: &str) {
    let before = fx.snapshot();
    let arts_before = EvidenceStore::SHARED.artifacts_dir(fx.state()).exists();
    let err = upgrade(&fx.tree(), d, fx.state()).unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("refusing") && msg.contains(needle), "{msg}");
    assert_eq!(fx.snapshot(), before);
    assert_eq!(
        EvidenceStore::SHARED.artifacts_dir(fx.state()).exists(),
        arts_before
    );
    let c = fx.check(d);
    assert!(!c.ok);
    assert!(
        c.violations.iter().any(|v| v.rule == "clean_regions"),
        "{c:#?}"
    );
    assert!(!c.notes.iter().any(|n| n.contains("no pending")));
}

#[test]
fn malformed_records_fail_closed() {
    let d = dist_of(&new());
    let (fx, _) = conflict_fx();
    let rec = fx.record().unwrap();
    let rec_path = EvidenceStore::SHARED
        .pending_dir(fx.state())
        .join(format!("{}.json", rec.record_id));
    let good = fs::read(&rec_path).unwrap();
    let edit = |f: &dyn Fn(&mut serde_json::Value)| {
        let mut v: serde_json::Value = serde_json::from_slice(&good).unwrap();
        f(&mut v);
        fs::write(&rec_path, serde_json::to_vec(&v).unwrap()).unwrap();
    };

    fs::write(
        EvidenceStore::SHARED
            .pending_dir(fx.state())
            .join("garbage.json"),
        "not json",
    )
    .unwrap();
    assert_fail_closed(&fx, &d, "garbage.json");
    fs::remove_file(
        EvidenceStore::SHARED
            .pending_dir(fx.state())
            .join("garbage.json"),
    )
    .unwrap();

    edit(&|v| v["version"] = 2.into());
    assert_fail_closed(&fx, &d, "version");
    edit(&|v| {
        let e = v["entries"][0].clone();
        v["entries"].as_array_mut().unwrap().push(e);
    });
    assert_fail_closed(&fx, &d, "duplicate");
    edit(&|v| v["entries"][0]["obligation"]["merged"] = "relative/x.merged".into());
    assert_fail_closed(&fx, &d, "not under");
    edit(&|v| {
        let m = v["entries"][0]["obligation"]["merged"]
            .as_str()
            .unwrap()
            .to_string();
        let dir = EvidenceStore::SHARED.artifacts_dir(&fs::canonicalize(fx.state()).unwrap());
        assert!(m.starts_with(dir.to_str().unwrap()));
        // Lexically under the artifact dir, but escaping it with `..`.
        v["entries"][0]["obligation"]["merged"] =
            format!("{}/../../../../etc/passwd", dir.display()).into();
    });
    assert_fail_closed(&fx, &d, "not under");
    edit(&|v| v["entries"][0]["file"] = "../x".into());
    assert_fail_closed(&fx, &d, "invalid file");
    edit(&|v| v["unknown_field"] = 1.into());
    assert_fail_closed(&fx, &d, "unknown");
    edit(&|v| v["entries"][0]["obligation"]["two_way"] = true.into());
    assert_fail_closed(&fx, &d, "two_way");
    // Filename / record_id mismatch.
    fs::write(&rec_path, &good).unwrap();
    let moved = EvidenceStore::SHARED
        .pending_dir(fx.state())
        .join("skp_other.json");
    fs::rename(&rec_path, &moved).unwrap();
    assert_fail_closed(&fx, &d, "record_id");
    fs::rename(&moved, &rec_path).unwrap();

    // Two valid records for this root: ambiguous.
    let mut v: serde_json::Value = serde_json::from_slice(&good).unwrap();
    v["record_id"] = "skp_000000000000".into();
    let dup = EvidenceStore::SHARED
        .pending_dir(fx.state())
        .join("skp_000000000000.json");
    fs::write(&dup, serde_json::to_vec(&v).unwrap()).unwrap();
    assert_fail_closed(&fx, &d, "ambiguous");
    fs::remove_file(&dup).unwrap();

    // Controls: a temp file and a valid record for another (existing) root are ignored.
    fs::write(
        EvidenceStore::SHARED
            .pending_dir(fx.state())
            .join(".tmpXYZ"),
        "partial",
    )
    .unwrap();
    let other_root = TempDir::new().unwrap();
    let mut v: serde_json::Value = serde_json::from_slice(&good).unwrap();
    v["record_id"] = "skp_111111111111".into();
    v["root"] = fs::canonicalize(other_root.path())
        .unwrap()
        .to_str()
        .unwrap()
        .into();
    fs::write(
        EvidenceStore::SHARED
            .pending_dir(fx.state())
            .join("skp_111111111111.json"),
        serde_json::to_vec(&v).unwrap(),
    )
    .unwrap();
    let r = fx.up(&d);
    assert_eq!(coder(&r).outcome, Outcome::Conflicted);
    assert!(
        EvidenceStore::SHARED
            .pending_dir(fx.state())
            .join("skp_111111111111.json")
            .exists()
    );
}

#[cfg(unix)]
#[test]
fn unreadable_records_and_pending_dirs_fail_closed() {
    use std::os::unix::fs::PermissionsExt;
    let d = dist_of(&new());
    let (fx, _) = conflict_fx();
    let pending = EvidenceStore::SHARED.pending_dir(fx.state());
    let rec = fx.record().unwrap();
    let rec_path = pending.join(format!("{}.json", rec.record_id));

    // x.json as a directory, then as a symlink.
    fs::create_dir(pending.join("x.json")).unwrap();
    assert_fail_closed(&fx, &d, "x.json");
    fs::remove_dir(pending.join("x.json")).unwrap();
    symlink(&rec_path, pending.join("x.json")).unwrap();
    assert_fail_closed(&fx, &d, "x.json");
    fs::remove_file(pending.join("x.json")).unwrap();

    if !running_as_root() {
        fs::set_permissions(&rec_path, fs::Permissions::from_mode(0o000)).unwrap();
        assert_fail_closed(&fx, &d, &rec.record_id);
        fs::set_permissions(&rec_path, fs::Permissions::from_mode(0o644)).unwrap();
        fs::set_permissions(&pending, fs::Permissions::from_mode(0o000)).unwrap();
        let err = upgrade(&fx.tree(), &d, fx.state()).unwrap_err();
        assert!(format!("{err:#}").contains("unreadable"));
        assert!(!fx.check(&d).ok);
        fs::set_permissions(&pending, fs::Permissions::from_mode(0o755)).unwrap();
    }

    // `pending` as a regular file, then as a symlink.
    let fx = Fx::new();
    fx.seed(&old());
    let pending = EvidenceStore::SHARED.pending_dir(fx.state());
    fs::create_dir_all(pending.parent().unwrap()).unwrap();
    fs::write(&pending, "x").unwrap();
    assert_fail_closed(&fx, &d, "pending");
    fs::remove_file(&pending).unwrap();
    let elsewhere = TempDir::new().unwrap();
    symlink(elsewhere.path(), &pending).unwrap();
    assert_fail_closed(&fx, &d, "pending");
}

#[test]
fn pruning_removes_gone_roots_but_malformed_still_refuses() {
    let (fx, _) = conflict_fx();
    let rec = fx.record().unwrap();
    let rec_path = EvidenceStore::SHARED
        .pending_dir(fx.state())
        .join(format!("{}.json", rec.record_id));
    let mut v: serde_json::Value = serde_json::from_slice(&fs::read(&rec_path).unwrap()).unwrap();
    v["record_id"] = "skp_222222222222".into();
    v["root"] = "/nonexistent/autobuild-test-root".into();
    let gone = EvidenceStore::SHARED
        .pending_dir(fx.state())
        .join("skp_222222222222.json");
    fs::write(&gone, serde_json::to_vec(&v).unwrap()).unwrap();
    fx.up(&dist_of(&new()));
    assert!(!gone.exists(), "record for a removed root is pruned");

    fs::write(&gone, "{").unwrap();
    assert!(upgrade(&fx.tree(), &dist_of(&new()), fx.state()).is_err());
}

// ---------------------------------------------------------------------------------------------
// Artifact validation (D5)
// ---------------------------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn corrupt_artifacts_block_with_exact_paths() {
    let d = dist_of(&new());
    for name in ["merged", "incoming", "base", "local", "conflict"] {
        for mode in ["deleted", "symlink", "dir", "chmod"] {
            if mode == "chmod" && running_as_root() {
                continue;
            }
            let (fx, report) = conflict_fx();
            let paths = coder(&report).conflict.clone().unwrap();
            let target = match name {
                "merged" => paths.evidence.clone(),
                "incoming" => paths.incoming.clone(),
                "base" => paths.base.clone().unwrap(),
                "local" => paths.local.clone(),
                _ => paths.conflict.clone(),
            };
            let copy = fx.state().join("copy");
            fs::copy(&target, &copy).unwrap();
            match mode {
                "deleted" => fs::remove_file(&target).unwrap(),
                "symlink" => {
                    fs::remove_file(&target).unwrap();
                    symlink(&copy, &target).unwrap();
                }
                "dir" => {
                    fs::remove_file(&target).unwrap();
                    fs::create_dir(&target).unwrap();
                }
                _ => {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&target, fs::Permissions::from_mode(0o000)).unwrap();
                }
            }
            let rec = fx.record().unwrap();
            let before = fx.snapshot();
            let r = fx.up(&d);
            let c = coder(&r);
            assert_eq!(c.kind, Some(BlockKind::EvidenceCorrupt), "{name}/{mode}");
            assert!(
                c.reason
                    .as_deref()
                    .unwrap()
                    .contains(target.to_str().unwrap()),
                "{name}/{mode}: {:?}",
                c.reason
            );
            assert_eq!(fx.record().unwrap(), rec);
            assert_eq!(fx.snapshot(), before);
            let ck = fx.check(&d);
            assert!(
                ck.violations
                    .iter()
                    .any(|v| v.problem.contains("missing/corrupt")
                        && v.problem.contains(target.to_str().unwrap())),
                "{name}/{mode}: {ck:#?}"
            );
            if mode == "chmod" {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
            }
        }
    }
}

#[test]
fn every_failing_artifact_is_listed_and_corrupt_markers_are_caught() {
    let (fx, report) = conflict_fx();
    let paths = coder(&report).conflict.clone().unwrap();
    fs::remove_file(&paths.local).unwrap();
    fs::remove_file(&paths.conflict).unwrap();
    let r = fx.up(&dist_of(&new()));
    let reason = coder(&r).reason.clone().unwrap();
    assert!(reason.contains(paths.local.to_str().unwrap()));
    assert!(reason.contains(paths.conflict.to_str().unwrap()));

    let (fx, report) = conflict_fx();
    let paths = coder(&report).conflict.clone().unwrap();
    let merged = fs::read_to_string(&paths.evidence).unwrap();
    let broken = merged.replacen(&format!("{} incoming\n", ">".repeat(32)), "", 1);
    fs::write(&paths.evidence, broken).unwrap();
    let r = fx.up(&dist_of(&new()));
    assert_eq!(coder(&r).kind, Some(BlockKind::EvidenceCorrupt));
    assert!(coder(&r).reason.as_deref().unwrap().contains("unparseable"));
}

#[test]
fn pending_write_artifacts_are_validated() {
    let (fx, report) = conflict_fx();
    resolve_validly(&fx, &report);
    let d = dist_of(&newer_clean());
    let mut faults = Faults {
        fail_final_record: true,
        ..Faults::none()
    };
    fx.up_with(&d, &mut faults).unwrap();
    let pw = fx.record().unwrap().entries[0]
        .pending_write
        .clone()
        .unwrap();
    for target in [&pw.written, &pw.incoming] {
        let saved = fs::read(target).unwrap();
        fs::remove_file(target).unwrap();
        let r = fx.up(&d);
        assert_eq!(coder(&r).kind, Some(BlockKind::EvidenceCorrupt));
        assert!(
            coder(&r)
                .reason
                .as_deref()
                .unwrap()
                .contains(target.to_str().unwrap())
        );
        fs::write(target, saved).unwrap();
    }
}

#[test]
fn check_never_writes() {
    let (fx, _) = conflict_fx();
    let state_before = snapshot_dir(&fx.state().join(".autobuild"), "");
    let tree_before = fx.snapshot();
    fx.check(&dist_of(&new()));
    fx.check(&dist_of(&newer_clean()));
    assert_eq!(
        snapshot_dir(&fx.state().join(".autobuild"), ""),
        state_before
    );
    assert_eq!(fx.snapshot(), tree_before);
}

// ---------------------------------------------------------------------------------------------
// Supersession and crash windows (tests 14–19)
// ---------------------------------------------------------------------------------------------

/// E validated (resolved within hunks, pristine copied); NEWER conflicts with the resolved live.
fn validated_e_fx() -> (Fx, String) {
    let (fx, report) = conflict_fx();
    resolve_validly(&fx, &report);
    let e_run = fx.record().unwrap().entries[0]
        .obligation
        .run_id()
        .to_string();
    (fx, e_run)
}

/// Shared restart/enforcement/legitimacy steps for tests 14–16 after the record holds E2 only.
fn assert_e2_lifecycle(fx: &Fx, e_run: &str, live_untouched: bool) {
    let d = dist_of(&newer_conflicting());
    let rec = fx.record().unwrap();
    assert_eq!(rec.entries.len(), 1);
    let e2 = rec.entries[0].clone();
    assert_eq!(e2.supersedes.as_deref(), Some(e_run));
    assert_ne!(e2.obligation.run_id(), e_run);

    if live_untouched {
        // Restart: live untouched → D7 conflicted, carried, entry identical.
        let r = fx.up(&d);
        let c = coder(&r);
        assert_eq!(c.outcome, Outcome::Conflicted);
        assert_eq!(c.evidence, Some(EvidenceStatus::Carried));
        assert!(!r.ok);
        let paths = conflict_paths_of(&e2).unwrap();
        assert_eq!(c.conflict.as_ref().unwrap().conflict, paths.conflict);
        assert_eq!(fx.record().unwrap().entries, vec![e2.clone()]);
        let ck = fx.check(&d);
        assert!(has_violation(&ck, "clean_regions", "unresolved conflict"));
        assert!(has_violation(&ck, "baseline", "differs"));
    }

    // Enforcement: an edit outside E2's (and E's) hunks.
    let resolved_line2 = "line 2 NEWER + LOCAL";
    fx.write(LIVE, &body(&[(2, resolved_line2), (6, "line 6 SNEAKY")]));
    let r = fx.up(&d);
    assert_eq!(coder(&r).kind, Some(BlockKind::UnresolvedEvidence));
    assert!(has_violation(&fx.check(&d), "clean_regions", "clean lines"));

    // Legitimacy: resolve inside E2's hunk (line 2 was one of E's resolved lines) + copy incoming.
    fx.write(LIVE, &body(&[(2, resolved_line2)]));
    let incoming = match &e2.obligation {
        Obligation::Merge { incoming, .. } => incoming.clone(),
        other => panic!("{other:?}"),
    };
    fs::copy(&incoming, fx.p(PRISTINE)).unwrap();
    assert!(fx.check(&d).ok, "{:#?}", fx.check(&d));
    let r = fx.up(&d);
    assert_eq!(coder(&r).outcome, Outcome::Current);
    assert_eq!(coder(&r).evidence, Some(EvidenceStatus::Retired));
    assert!(fx.record_files().is_empty());
}

#[test]
fn t14_supersession_stop_after_prospective_record() {
    let (fx, e_run) = validated_e_fx();
    let before = fx.snapshot();
    let mut faults = Faults {
        stop_after: Some(Stop::ProspectiveRecord),
        ..Faults::none()
    };
    let err = fx
        .up_with(&dist_of(&newer_conflicting()), &mut faults)
        .unwrap_err();
    assert!(err.downcast_ref::<Stopped>().is_some());
    let tree = |m: BTreeMap<String, Snap>| {
        m.into_iter()
            .filter(|(k, _)| k.starts_with("agents/"))
            .collect::<Vec<_>>()
    };
    assert_eq!(tree(fx.snapshot()), tree(before));
    let rec = fx.record().unwrap();
    match &rec.entries[0].obligation {
        Obligation::Merge { local, .. } => {
            assert_eq!(fs::read(local).unwrap(), fs::read(fx.p(LIVE)).unwrap());
        }
        other => panic!("{other:?}"),
    }
    assert_e2_lifecycle(&fx, &e_run, true);
}

#[test]
fn t15_supersession_final_write_failure() {
    let (fx, e_run) = validated_e_fx();
    let mut faults = Faults {
        fail_final_record: true,
        ..Faults::none()
    };
    let r = fx
        .up_with(&dist_of(&newer_conflicting()), &mut faults)
        .unwrap();
    assert_eq!(coder(&r).outcome, Outcome::Conflicted);
    assert_eq!(coder(&r).evidence, Some(EvidenceStatus::Superseded));
    assert!(!r.ok);
    assert!(!r.warnings.is_empty());
    assert_e2_lifecycle(&fx, &e_run, true);
}

#[test]
fn t16_supersession_reprobe_mismatch_keeps_e2_only() {
    let (fx, e_run) = validated_e_fx();
    // X: E-valid bytes different from L0 (a different resolution inside E's hunk).
    let x = body(&[(2, "line 2 NEW + OTHER")]);
    let x2 = x.clone();
    let mut faults = Faults {
        before_final: Some(Box::new(move |root: &Path| {
            fs::write(root.join(LIVE), &x2).unwrap();
        })),
        ..Faults::none()
    };
    let r = fx
        .up_with(&dist_of(&newer_conflicting()), &mut faults)
        .unwrap();
    assert_eq!(coder(&r).evidence, Some(EvidenceStatus::Superseded));
    assert!(
        r.warnings
            .iter()
            .any(|w| w.contains("live changed during run"))
    );
    let rec = fx.record().unwrap();
    assert_eq!(rec.entries.len(), 1);
    assert_eq!(rec.entries[0].supersedes.as_deref(), Some(e_run.as_str()));
    // Restart: X is judged against E2 — line 2 is inside E2's hunk, so X passes E2; the stale
    // pristine still needs the resolution contract. Enforcement and legitimacy follow.
    assert_e2_lifecycle(&fx, &e_run, false);
}

#[test]
fn t17_validated_e_to_merged_crash_windows() {
    // 1. Stop after the prospective record.
    let (fx, e_run) = validated_e_fx();
    let d = dist_of(&newer_clean());
    let before = fx.snapshot();
    let mut faults = Faults {
        stop_after: Some(Stop::ProspectiveRecord),
        ..Faults::none()
    };
    assert!(fx.up_with(&d, &mut faults).is_err());
    let rec = fx.record().unwrap();
    assert_eq!(rec.entries.len(), 1);
    assert_eq!(rec.entries[0].obligation.run_id(), e_run);
    assert!(rec.entries[0].pending_write.is_some());
    let tree = |m: BTreeMap<String, Snap>| {
        m.into_iter()
            .filter(|(k, _)| k.starts_with("agents/"))
            .collect::<Vec<_>>()
    };
    assert_eq!(tree(fx.snapshot()), tree(before));
    let r = fx.up(&d);
    assert_eq!(coder(&r).outcome, Outcome::Merged);
    assert_eq!(coder(&r).evidence, Some(EvidenceStatus::Retired));
    assert!(fx.record_files().is_empty());

    // 2. Stop after the live write.
    let (fx, _) = validated_e_fx();
    let mut faults = Faults {
        stop_after: Some(Stop::LiveWrite {
            skill: SKILL.into(),
            file: "SKILL.md".into(),
        }),
        ..Faults::none()
    };
    assert!(fx.up_with(&d, &mut faults).is_err());
    let pw = fx.record().unwrap().entries[0]
        .pending_write
        .clone()
        .unwrap();
    assert_eq!(
        fs::read(&pw.written).unwrap(),
        fs::read(fx.p(LIVE)).unwrap()
    );
    assert_eq!(fx.read(PRISTINE).unwrap(), new());
    assert!(has_violation(
        &fx.check(&d),
        "clean_regions",
        "interrupted upgrade"
    ));
    // 4. (before restarting) an out-of-hunk edit to live → neither E nor W passes.
    let merged = fx.read(LIVE).unwrap();
    fx.write(LIVE, &merged.replace("line 5 original", "line 5 EDIT"));
    let r = fx.up(&d);
    assert_eq!(coder(&r).kind, Some(BlockKind::UnresolvedEvidence));
    fx.write(LIVE, &merged);
    let r = fx.up(&d);
    assert!(matches!(
        coder(&r).outcome,
        Outcome::Merged | Outcome::Current
    ));
    assert_eq!(coder(&r).evidence, Some(EvidenceStatus::Retired));
    assert!(fx.check(&d).ok);

    // 3. Stop after apply.
    let (fx, _) = validated_e_fx();
    let mut faults = Faults {
        stop_after: Some(Stop::Applied),
        ..Faults::none()
    };
    assert!(fx.up_with(&d, &mut faults).is_err());
    let r = fx.up(&d);
    assert_eq!(coder(&r).outcome, Outcome::Current);
    assert_eq!(coder(&r).evidence, Some(EvidenceStatus::Retired));
    assert!(fx.check(&d).ok);
}

#[test]
fn t18_class_l_reprobe_mismatch_carries_pending() {
    let d = dist_of(&newer_clean());
    for restore in [true, false] {
        let (fx, e_run) = validated_e_fx();
        let mut faults = Faults {
            before_final: Some(Box::new(|root: &Path| {
                fs::write(root.join(LIVE), "third party\n").unwrap();
            })),
            ..Faults::none()
        };
        let r = fx.up_with(&d, &mut faults).unwrap();
        assert_eq!(coder(&r).evidence, Some(EvidenceStatus::CarriedPending));
        assert!(r.warnings.iter().any(|w| w.contains("live changed")));
        let rec = fx.record().unwrap();
        assert_eq!(rec.entries[0].obligation.run_id(), e_run);
        let pw = rec.entries[0].pending_write.clone().unwrap();
        if restore {
            fs::copy(&pw.written, fx.p(LIVE)).unwrap();
            let r = fx.up(&d);
            assert_eq!(coder(&r).evidence, Some(EvidenceStatus::Retired));
        } else {
            let r = fx.up(&d);
            assert_eq!(coder(&r).kind, Some(BlockKind::UnresolvedEvidence));
        }
    }
}

#[test]
fn t19_records_are_loader_valid_after_every_stop_point() {
    type Scenario = (&'static str, fn() -> String);
    let scenarios: Vec<Scenario> = vec![("conflicting", newer_conflicting), ("clean", newer_clean)];
    let stops = || {
        vec![
            Stop::ArtifactsWritten,
            Stop::ProspectiveRecord,
            Stop::LiveWrite {
                skill: SKILL.into(),
                file: "SKILL.md".into(),
            },
            Stop::Applied,
        ]
    };
    for (label, newer) in scenarios {
        for stop in stops() {
            let (fx, _) = validated_e_fx();
            let mut faults = Faults {
                stop_after: Some(stop.clone()),
                ..Faults::none()
            };
            let _ = fx.up_with(&dist_of(&newer()), &mut faults);
            let root = fs::canonicalize(fx.root()).unwrap();
            let state = fs::canonicalize(fx.state()).unwrap();
            let set = load_all(EvidenceStore::SHARED, &state, &root)
                .unwrap_or_else(|e| panic!("{label}/{stop:?}: {e}"));
            let rec = set.mine.expect("record present").record;
            let mut keys: Vec<_> = rec.entries.iter().map(|e| (&e.skill, &e.file)).collect();
            let n = keys.len();
            keys.dedup();
            assert_eq!(keys.len(), n, "{label}/{stop:?}");
            assert_eq!(n, 1, "{label}/{stop:?}");
            // A plain restart converges to a defined state without errors.
            fx.up(&dist_of(&newer()));
        }
    }
}

#[test]
fn record_entries_roundtrip_with_lookup() {
    let (fx, _) = conflict_fx();
    let rec = fx.record().unwrap();
    assert!(rec.entry(SKILL, "SKILL.md").is_some());
    assert!(rec.entry(SKILL, "other.md").is_none());
}

/// An untouched conflict whose upstream change lies entirely inside the hunk satisfies the
/// clean-region pattern; a rerun must still report it unresolved rather than "complete" it as
/// keep-local. Copying incoming to pristine makes keep-local a deliberate resolution.
#[test]
fn untouched_conflict_is_never_completed_as_keep_local_until_pristine_is_copied() {
    let (fx, report) = conflict_fx();
    let d = dist_of(&new());
    for _ in 0..2 {
        let r = fx.up(&d);
        assert_eq!(coder(&r).outcome, Outcome::Conflicted);
        assert_eq!(coder(&r).evidence, Some(EvidenceStatus::Carried));
        assert_eq!(fx.read(PRISTINE).unwrap(), old());
    }
    assert!(has_violation(
        &fx.check(&d),
        "clean_regions",
        "unresolved conflict"
    ));

    fs::copy(
        &coder(&report).conflict.as_ref().unwrap().incoming,
        fx.p(PRISTINE),
    )
    .unwrap();
    let c = fx.check(&d);
    assert!(c.ok, "{c:#?}");
    let r = fx.up(&d);
    assert_eq!(coder(&r).outcome, Outcome::Current);
    assert_eq!(coder(&r).evidence, Some(EvidenceStatus::Retired));
    assert_eq!(fx.read(LIVE).unwrap(), body(&[(2, "line 2 LOCAL")]));
}

// ---------------------------------------------------------------------------------------------
// pending_upgrade (ab up detection, ADR 017 §4.1)
// ---------------------------------------------------------------------------------------------

fn two_role_dist() -> SkillDistribution {
    SkillDistribution::from_files([
        ("ab-coder", "SKILL.md", old().into_bytes()),
        ("ab-lead", "SKILL.md", b"lead\n".to_vec()),
        ("ab-lead", "refs/x.md", b"ref\n".to_vec()),
    ])
}

fn drift(skill: &str, kind: DriftKind) -> RoleDrift {
    RoleDrift {
        skill: skill.into(),
        kind,
    }
}

#[test]
fn pending_upgrade_reports_baseline_drift_per_role() {
    let d = two_role_dist();
    let fx = Fx::new();
    assert!(
        pending_upgrade(&fx.tree(), &d).unwrap().is_empty(),
        "no tree"
    );

    crate::skills::install_skills(&crate::skills::SkillTree::shared(fx.root()), &d, false).unwrap();
    assert!(pending_upgrade(&fx.tree(), &d).unwrap().is_empty(), "fresh");

    fx.write(".agents/skills/.ab-pristine/ab-lead/SKILL.md", "old lead\n");
    assert_eq!(
        pending_upgrade(&fx.tree(), &d).unwrap(),
        vec![drift("ab-lead", DriftKind::Differs)]
    );

    crate::skills::install_skills(&crate::skills::SkillTree::shared(fx.root()), &d, true).unwrap();
    fx.write(".agents/skills/.ab-pristine/ab-coder/extra.md", "x\n");
    assert_eq!(
        pending_upgrade(&fx.tree(), &d).unwrap(),
        vec![drift("ab-coder", DriftKind::Differs)]
    );

    // A partly missing baseline is `Differs`, an entirely missing one `NoBaseline`.
    fs::remove_file(fx.p(".agents/skills/.ab-pristine/ab-coder/extra.md")).unwrap();
    fs::remove_file(fx.p(".agents/skills/.ab-pristine/ab-lead/refs/x.md")).unwrap();
    assert_eq!(
        pending_upgrade(&fx.tree(), &d).unwrap(),
        vec![drift("ab-lead", DriftKind::Differs)]
    );
    fs::remove_dir_all(fx.p(".agents/skills/.ab-pristine")).unwrap();
    assert_eq!(
        pending_upgrade(&fx.tree(), &d).unwrap(),
        vec![
            drift("ab-coder", DriftKind::NoBaseline),
            drift("ab-lead", DriftKind::NoBaseline)
        ]
    );

    // A skill absent from both trees while another distributed skill is vendored is a newly
    // distributed (or deleted) skill: `NoBaseline`, so `ab skills upgrade` installs it.
    fs::remove_dir_all(fx.p(".agents/skills/ab-lead")).unwrap();
    assert_eq!(
        pending_upgrade(&fx.tree(), &d).unwrap(),
        vec![
            drift("ab-coder", DriftKind::NoBaseline),
            drift("ab-lead", DriftKind::NoBaseline)
        ]
    );
    // With nothing vendored at all, every skill is skipped.
    fs::remove_dir_all(fx.p(".agents/skills/ab-coder")).unwrap();
    assert!(pending_upgrade(&fx.tree(), &d).unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn pending_upgrade_fails_closed_on_path_faults() {
    let d = two_role_dist();
    let faulted = |setup: &dyn Fn(&Fx)| {
        let fx = Fx::new();
        crate::skills::install_skills(&crate::skills::SkillTree::shared(fx.root()), &d, false)
            .unwrap();
        setup(&fx);
        let err = pending_upgrade(&fx.tree(), &d).unwrap_err();
        format!("{err:#}")
    };
    let relink = |fx: &Fx, rel: &str| {
        let target = fx.root().join(format!("moved-{}", rel.replace('/', "_")));
        fs::rename(fx.p(rel), &target).unwrap();
        symlink(&target, fx.p(rel)).unwrap();
    };
    for rel in [
        ".agents",
        ".agents/skills",
        ".agents/skills/.ab-pristine",
        ".agents/skills/.ab-pristine/ab-lead",
        ".agents/skills/.ab-pristine/ab-lead/SKILL.md",
        ".agents/skills/.ab-pristine/ab-lead/refs",
        ".agents/skills/.ab-pristine/ab-lead/refs/x.md",
        ".agents/skills/ab-coder",
        ".agents/skills/ab-coder/SKILL.md",
    ] {
        let err = faulted(&|fx: &Fx| relink(fx, rel));
        assert!(!err.is_empty(), "{rel}");
    }
}

// ---------------------------------------------------------------------------------------------
// Non-role distributed skills (`ab-guide`, #1563)
// ---------------------------------------------------------------------------------------------

/// A distribution with one role skill and a multi-file non-role skill.
fn guide_dist(guide: &str, reference: &str) -> SkillDistribution {
    SkillDistribution::from_files([
        ("ab-coder", "SKILL.md", old().into_bytes()),
        ("ab-guide", "SKILL.md", guide.as_bytes().to_vec()),
        ("ab-guide", "references/x.md", reference.as_bytes().to_vec()),
    ])
}

fn roles_only(dist: &SkillDistribution) -> SkillDistribution {
    SkillDistribution::from_files(
        dist.skills()
            .filter(|s| {
                !crate::skills::NON_ROLE_SKILLS
                    .iter()
                    .any(|n| *s == format!("ab-{n}"))
            })
            .flat_map(|skill| {
                dist.files(skill)
                    .unwrap()
                    .iter()
                    .map(move |(rel, bytes)| (skill.to_string(), rel.clone(), bytes.clone()))
            }),
    )
}

fn outcome_of(r: &UpgradeReport, skill: &str, file: &str) -> Outcome {
    r.files
        .iter()
        .find(|f| f.skill == skill && f.file == file)
        .unwrap_or_else(|| panic!("no report for {skill}/{file}: {:?}", r.files))
        .outcome
}

#[test]
fn upgrade_installs_new_non_role_skill_into_vendored_repo() {
    let dist = SkillDistribution::embedded();
    let fx = Fx::new();
    crate::skills::install_skills(
        &crate::skills::SkillTree::shared(fx.root()),
        &roles_only(&dist),
        false,
    )
    .unwrap();
    assert!(!fx.p(".agents/skills/ab-guide").exists());
    assert!(
        fx.check(&dist).ok,
        "an absent new skill is not a --check violation"
    );
    assert_eq!(
        pending_upgrade(&fx.tree(), &dist).unwrap(),
        vec![
            drift("ab-guide", DriftKind::NoBaseline),
            drift("ab-tickets", DriftKind::NoBaseline)
        ]
    );

    let r = fx.up(&dist);
    assert!(dist.files("ab-guide").unwrap().len() > 1);
    for skill in ["ab-guide", "ab-tickets"] {
        for (rel, bytes) in dist.files(skill).unwrap() {
            assert_eq!(
                outcome_of(&r, skill, rel),
                Outcome::Installed,
                "{skill}/{rel}"
            );
            assert_eq!(
                fs::read(fx.p(&format!(".agents/skills/{skill}/{rel}"))).unwrap(),
                *bytes
            );
            assert_eq!(
                fs::read(fx.p(&format!(".agents/skills/.ab-pristine/{skill}/{rel}"))).unwrap(),
                *bytes
            );
        }
    }
    assert!(r.wrote_live());
    assert!(fx.check(&dist).ok, "{:?}", fx.check(&dist).violations);
    assert!(pending_upgrade(&fx.tree(), &dist).unwrap().is_empty());
}

#[test]
fn upgrade_merges_customized_guide_reference() {
    let old_dist = guide_dist(&old(), "ref line 1\nref line 2\nref line 3\nref line 4\n");
    let new_dist = guide_dist(
        &new(),
        "ref line 1 NEW\nref line 2\nref line 3\nref line 4\n",
    );
    let fx = Fx::new();
    crate::skills::install_skills(
        &crate::skills::SkillTree::shared(fx.root()),
        &old_dist,
        false,
    )
    .unwrap();
    // Local edits away from the upstream changes, in both files.
    fx.write(
        ".agents/skills/ab-guide/references/x.md",
        "ref line 1\nref line 2\nref line 3\nref line 4 LOCAL\n",
    );
    fx.write(
        ".agents/skills/ab-guide/SKILL.md",
        &body(&[(10, "line 10 LOCAL")]),
    );

    let r = fx.up(&new_dist);
    assert_eq!(
        outcome_of(&r, "ab-guide", "references/x.md"),
        Outcome::Merged
    );
    assert_eq!(outcome_of(&r, "ab-guide", "SKILL.md"), Outcome::Merged);
    assert_eq!(
        fx.read(".agents/skills/ab-guide/references/x.md").unwrap(),
        "ref line 1 NEW\nref line 2\nref line 3\nref line 4 LOCAL\n"
    );
    assert_eq!(
        fx.read(".agents/skills/ab-guide/SKILL.md").unwrap(),
        body(&[(2, "line 2 NEW"), (10, "line 10 LOCAL")])
    );
    assert_eq!(
        fx.read(".agents/skills/.ab-pristine/ab-guide/references/x.md")
            .unwrap(),
        "ref line 1 NEW\nref line 2\nref line 3\nref line 4\n"
    );
    assert!(
        fx.check(&new_dist).ok,
        "{:?}",
        fx.check(&new_dist).violations
    );
}

/// ADR 026: `ab-tickets` upgrades like `ab-guide`: an unmodified baseline is adopted, a
/// customized one merged, and a 1.x copy without a baseline conflicts.
#[test]
fn upgrade_adopts_merges_and_conflicts_ab_tickets_like_the_guide() {
    let tickets_dist = |tickets: &str| {
        SkillDistribution::from_files([
            ("ab-coder", "SKILL.md", old().into_bytes()),
            ("ab-tickets", "SKILL.md", tickets.as_bytes().to_vec()),
        ])
    };
    let (old_dist, new_dist) = (tickets_dist(&old()), tickets_dist(&new()));
    let tickets = ".agents/skills/ab-tickets/SKILL.md";

    // Unmodified: adopted.
    let fx = Fx::new();
    crate::skills::install_skills(&fx.tree(), &old_dist, false).unwrap();
    let r = fx.up(&new_dist);
    assert_eq!(outcome_of(&r, "ab-tickets", "SKILL.md"), Outcome::Adopted);
    assert_eq!(fx.read(tickets).unwrap(), new());

    // Customized away from the upstream change: merged.
    let fx = Fx::new();
    crate::skills::install_skills(&fx.tree(), &old_dist, false).unwrap();
    fx.write(tickets, &body(&[(10, "line 10 LOCAL")]));
    let r = fx.up(&new_dist);
    assert_eq!(outcome_of(&r, "ab-tickets", "SKILL.md"), Outcome::Merged);
    assert_eq!(
        fx.read(tickets).unwrap(),
        body(&[(2, "line 2 NEW"), (10, "line 10 LOCAL")])
    );
    assert!(
        fx.check(&new_dist).ok,
        "{:?}",
        fx.check(&new_dist).violations
    );

    // A 1.x copy that `ab init` kept without a baseline: conflicted, never rewritten.
    let fx = Fx::new();
    let legacy = "---\nname: tickets\n---\n\n# /tickets\n";
    fx.write(tickets, legacy);
    crate::skills::install_skills(&fx.tree(), &new_dist, false).unwrap();
    assert_eq!(
        pending_upgrade(&fx.tree(), &new_dist).unwrap(),
        vec![drift("ab-tickets", DriftKind::NoBaseline)]
    );
    let r = fx.up(&new_dist);
    assert_eq!(
        outcome_of(&r, "ab-tickets", "SKILL.md"),
        Outcome::Conflicted
    );
    assert_eq!(fx.read(tickets).unwrap(), legacy);
}

#[test]
fn upgrade_conflicts_on_preexisting_guide_without_baseline() {
    // A 1.x guide: live SKILL.md differs and has no baseline (the 2.0 reference was installed
    // and baselined by `ab init`).
    let dist = guide_dist(&new(), "ref\n");
    let fx = Fx::new();
    fx.write(
        ".agents/skills/ab-guide/SKILL.md",
        "---\nname: ab-guide\n---\n1.x guide\n",
    );
    crate::skills::install_skills(&crate::skills::SkillTree::shared(fx.root()), &dist, false)
        .unwrap();
    assert!(
        !fx.p(".agents/skills/.ab-pristine/ab-guide/SKILL.md")
            .exists()
    );
    assert_eq!(
        pending_upgrade(&fx.tree(), &dist).unwrap(),
        vec![drift("ab-guide", DriftKind::Differs)]
    );

    let r = fx.up(&dist);
    assert_eq!(outcome_of(&r, "ab-guide", "SKILL.md"), Outcome::Conflicted);
    assert_eq!(
        outcome_of(&r, "ab-guide", "references/x.md"),
        Outcome::Current
    );
    assert_eq!(
        fx.read(".agents/skills/ab-guide/SKILL.md").unwrap(),
        "---\nname: ab-guide\n---\n1.x guide\n",
        "a conflict never rewrites the live file"
    );
}

#[test]
fn upgrade_clears_stale_1x_guide_baseline_files() {
    // A 1.x baseline with a reference the 2.0 guide no longer ships: `--check` reports it as a
    // baseline violation, but the upgrade itself removes (unedited) or releases (edited) it.
    let dist = guide_dist(&new(), "ref\n");
    let fx = Fx::new();
    crate::skills::install_skills(&crate::skills::SkillTree::shared(fx.root()), &dist, false)
        .unwrap();
    for (rel, content) in [
        ("references/gone.md", "1.x gone\n"),
        ("references/kept.md", "1.x kept\n"),
    ] {
        fx.write(&format!(".agents/skills/ab-guide/{rel}"), content);
        fx.write(
            &format!(".agents/skills/.ab-pristine/ab-guide/{rel}"),
            content,
        );
    }
    fx.write(
        ".agents/skills/ab-guide/references/kept.md",
        "1.x kept, edited\n",
    );
    let violations = fx.check(&dist).violations;
    assert!(
        violations.iter().any(|v| v.problem == "extra file"),
        "{violations:?}"
    );

    let r = fx.up(&dist);
    assert_eq!(
        outcome_of(&r, "ab-guide", "references/gone.md"),
        Outcome::Removed
    );
    assert_eq!(
        outcome_of(&r, "ab-guide", "references/kept.md"),
        Outcome::Released
    );
    assert!(!fx.p(".agents/skills/ab-guide/references/gone.md").exists());
    assert_eq!(
        fx.read(".agents/skills/ab-guide/references/kept.md")
            .unwrap(),
        "1.x kept, edited\n"
    );
    assert!(fx.check(&dist).ok, "{:?}", fx.check(&dist).violations);
}

#[test]
fn pending_upgrade_flags_new_skill_only_when_repo_vendors_skills() {
    let dist = guide_dist(&old(), "ref\n");
    let fx = Fx::new();
    assert!(
        pending_upgrade(&fx.tree(), &dist).unwrap().is_empty(),
        "empty repo"
    );
    crate::skills::install_skills(
        &crate::skills::SkillTree::shared(fx.root()),
        &roles_only(&dist),
        false,
    )
    .unwrap();
    assert_eq!(
        pending_upgrade(&fx.tree(), &dist).unwrap(),
        vec![drift("ab-guide", DriftKind::NoBaseline)]
    );
    assert!(fx.check(&dist).ok, "check skips the absent new skill");
    fx.up(&dist);
    assert!(pending_upgrade(&fx.tree(), &dist).unwrap().is_empty());
}

#[test]
fn pending_upgrade_is_order_independent() {
    // The absent skill is listed first; the present one later still makes it `NoBaseline`.
    let dist = SkillDistribution::from_files([
        ("ab-guide", "SKILL.md", b"guide\n".to_vec()),
        ("ab-coder", "SKILL.md", old().into_bytes()),
    ]);
    let fx = Fx::new();
    fx.seed(&old());
    assert_eq!(
        pending_upgrade(&fx.tree(), &dist).unwrap(),
        vec![drift("ab-guide", DriftKind::NoBaseline)]
    );
    // Only a baseline (no live dir) also counts as present.
    fs::remove_file(fx.p(LIVE)).unwrap();
    fs::remove_dir(fx.p(".agents/skills/ab-coder")).unwrap();
    assert_eq!(
        pending_upgrade(&fx.tree(), &dist).unwrap(),
        vec![drift("ab-guide", DriftKind::NoBaseline)]
    );
}

#[cfg(unix)]
#[test]
fn pending_upgrade_faults_with_absent_guide() {
    // Fault on a skill ordered before and after the absent guide: always `Err`, never a
    // partial drift list.
    for order in [["ab-coder", "ab-guide"], ["ab-guide", "ab-coder"]] {
        let dist = SkillDistribution::from_files(order.map(|skill| {
            let bytes = if skill == "ab-coder" {
                old().into_bytes()
            } else {
                b"guide\n".to_vec()
            };
            (skill, "SKILL.md", bytes)
        }));
        for faulted in [
            ".agents/skills/.ab-pristine/ab-coder",
            ".agents/skills/ab-coder",
        ] {
            let fx = Fx::new();
            fx.seed(&old());
            let moved = fx.root().join("moved");
            fs::rename(fx.p(faulted), &moved).unwrap();
            symlink(&moved, fx.p(faulted)).unwrap();
            assert!(
                pending_upgrade(&fx.tree(), &dist).is_err(),
                "{order:?} {faulted}"
            );
        }
        // A non-directory where the guide's baseline dir would be is a fault too.
        let fx = Fx::new();
        fx.seed(&old());
        fx.write(".agents/skills/.ab-pristine/ab-guide", "not a dir");
        assert!(pending_upgrade(&fx.tree(), &dist).is_err(), "{order:?}");
    }
}

#[test]
fn fingerprint_is_stable_and_sensitive() {
    let base = || {
        SkillDistribution::from_files([
            ("ab-a", "SKILL.md", b"a".to_vec()),
            ("ab-b", "SKILL.md", b"b".to_vec()),
        ])
    };
    let fp = base().fingerprint();
    assert_eq!(fp.len(), 32);
    assert!(fp.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(fp, base().fingerprint());
    // Golden value: changing the hash input layout must be deliberate (it re-notifies users).
    assert_eq!(fp, "aaf1cc5afc523cb25bb8f3d2ab5b5039");
    for other in [
        SkillDistribution::from_files([
            ("ab-a", "SKILL.md", b"a!".to_vec()),
            ("ab-b", "SKILL.md", b"b".to_vec()),
        ]),
        SkillDistribution::from_files([
            ("ab-a", "SKILL2.md", b"a".to_vec()),
            ("ab-b", "SKILL.md", b"b".to_vec()),
        ]),
        SkillDistribution::from_files([
            ("ab-c", "SKILL.md", b"a".to_vec()),
            ("ab-b", "SKILL.md", b"b".to_vec()),
        ]),
        // Bytes shifted between adjacent fields.
        SkillDistribution::from_files([
            ("ab-a", "SKILL.md", b"ab".to_vec()),
            ("ab-b", "SKILL.md", b"".to_vec()),
        ]),
    ] {
        assert_ne!(other.fingerprint(), fp);
    }
    assert_ne!(SkillDistribution::embedded().fingerprint(), fp);
}

// ---------------------------------------------------------------------------------------------
// Personal tree (docs/design/setup.md §3, #1667)
// ---------------------------------------------------------------------------------------------

const P_LIVE: &str = ".autobuild/skills/ab-coder/SKILL.md";
const P_PRISTINE: &str = ".autobuild/skills/.ab-pristine/ab-coder/SKILL.md";

/// A main checkout whose personal tree and personal evidence store share one root (as in
/// production: `state_root` is always the main checkout).
struct Pfx {
    main: TempDir,
}

impl Pfx {
    fn new() -> Self {
        Self {
            main: TempDir::new().unwrap(),
        }
    }
    fn root(&self) -> &Path {
        self.main.path()
    }
    fn personal(&self) -> SkillTree {
        SkillTree::personal(self.root())
    }
    fn shared(&self) -> SkillTree {
        SkillTree::shared(self.root())
    }
    fn p(&self, rel: &str) -> PathBuf {
        self.root().join(rel)
    }
    fn write(&self, rel: &str, content: &str) {
        let p = self.p(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, content).unwrap();
    }
    fn read(&self, rel: &str) -> Option<String> {
        fs::read_to_string(self.p(rel)).ok()
    }
    fn up(&self, tree: &SkillTree, dist: &SkillDistribution) -> UpgradeReport {
        upgrade(tree, dist, self.root()).unwrap()
    }
    fn check(&self, tree: &SkillTree, dist: &SkillDistribution) -> CheckReport {
        check(tree, dist, Some(self.root())).unwrap()
    }
    fn record(&self, store: EvidenceStore) -> Option<Record> {
        let root = fs::canonicalize(self.root()).unwrap();
        load_all(store, &root, &root)
            .unwrap()
            .mine
            .map(|l| l.record)
    }
}

#[test]
fn personal_tree_upgrade_matrix_and_check() {
    let fx = Pfx::new();
    let tree = fx.personal();
    let canon = fs::canonicalize(fx.root()).unwrap();

    // Clean adopt.
    fx.write(P_LIVE, &old());
    fx.write(P_PRISTINE, &old());
    let r = fx.up(&tree, &dist_of(&new()));
    assert_eq!(coder(&r).outcome, Outcome::Adopted);
    assert_eq!(r.layout, crate::config::LayoutKind::Personal);
    assert_eq!(r.skills_dir, canon.join(".autobuild/skills"));
    assert_eq!(coder(&r).live_path, canon.join(P_LIVE));
    assert_eq!(coder(&r).pristine_path, canon.join(P_PRISTINE));
    assert!(
        r.report_path
            .starts_with(canon.join(".autobuild/skills-upgrade/personal/artifacts")),
        "{}",
        r.report_path.display()
    );
    let json: serde_json::Value =
        serde_json::from_slice(&fs::read(&r.report_path).unwrap()).unwrap();
    assert_eq!(json["layout"], "personal");
    assert_eq!(
        json["skills_dir"],
        canon.join(".autobuild/skills").display().to_string()
    );
    assert_eq!(fx.read(P_LIVE).unwrap(), new());

    // Customized merge.
    fx.write(P_LIVE, &body(&[(2, "line 2 NEW"), (8, "line 8 LOCAL")]));
    let r = fx.up(&tree, &dist_of(&newer_clean()));
    assert_eq!(coder(&r).outcome, Outcome::Merged);
    assert_eq!(fx.read(P_PRISTINE).unwrap(), newer_clean());

    // Conflict: neither tree changes, and evidence lands in the personal store only.
    let fx = Pfx::new();
    fx.write(P_LIVE, &body(&[(2, "line 2 LOCAL")]));
    fx.write(P_PRISTINE, &old());
    let r = fx.up(&fx.personal(), &dist_of(&new()));
    assert_eq!(coder(&r).outcome, Outcome::Conflicted);
    assert_eq!(fx.read(P_LIVE).unwrap(), body(&[(2, "line 2 LOCAL")]));
    assert_eq!(fx.read(P_PRISTINE).unwrap(), old());
    assert!(fx.record(EvidenceStore::PERSONAL).is_some());
    assert!(fx.record(EvidenceStore::SHARED).is_none());
    assert!(!fx.p(".autobuild/skills-upgrade/pending").exists());
    assert!(!fx.p(".autobuild/artifacts").exists());
    assert!(!fx.p(".agents").exists() && !fx.p(".claude").exists());
    let check_before = fx.check(&fx.personal(), &dist_of(&new()));
    assert!(!check_before.ok);
    assert_eq!(check_before.layout, crate::config::LayoutKind::Personal);
    assert!(has_violation(
        &check_before,
        "clean_regions",
        "unresolved conflict"
    ));

    // Untouched rerun: still conflicted, evidence carried.
    let r = fx.up(&fx.personal(), &dist_of(&new()));
    assert_eq!(coder(&r).outcome, Outcome::Conflicted);
    assert_eq!(coder(&r).evidence, Some(EvidenceStatus::Carried));

    // Resolve inside the hunk, rerun: resolution completion retires the evidence.
    fx.write(P_LIVE, &body(&[(2, "line 2 NEW + LOCAL")]));
    let r = fx.up(&fx.personal(), &dist_of(&new()));
    assert_eq!(coder(&r).outcome, Outcome::Adopted);
    assert_eq!(coder(&r).evidence, Some(EvidenceStatus::Retired));
    assert_eq!(fx.read(P_PRISTINE).unwrap(), new());
    assert!(fx.record(EvidenceStore::PERSONAL).is_none());
    assert!(fx.check(&fx.personal(), &dist_of(&new())).ok);
}

#[test]
fn personal_and_shared_records_for_one_root_coexist() {
    let fx = Pfx::new();
    // Conflict in both trees of the same main checkout.
    for (live, pristine) in [(LIVE, PRISTINE), (P_LIVE, P_PRISTINE)] {
        fx.write(live, &body(&[(2, "line 2 LOCAL")]));
        fx.write(pristine, &old());
    }
    let d = dist_of(&new());
    let shared = fx.up(&fx.shared(), &d);
    let personal = fx.up(&fx.personal(), &d);
    assert_eq!(coder(&shared).outcome, Outcome::Conflicted);
    assert_eq!(coder(&personal).outcome, Outcome::Conflicted);
    let s = fx.record(EvidenceStore::SHARED).unwrap();
    let p = fx.record(EvidenceStore::PERSONAL).unwrap();
    assert_ne!(s.record_id, p.record_id);

    // Each rerun sees only its own record: no `ambiguous` fault, evidence carried.
    for tree in [fx.shared(), fx.personal()] {
        let r = fx.up(&tree, &d);
        assert_eq!(
            coder(&r).evidence,
            Some(EvidenceStatus::Carried),
            "{tree:?}"
        );
    }

    // Resolving the shared conflict retires only the shared record.
    fx.write(LIVE, &body(&[(2, "line 2 NEW + LOCAL")]));
    let r = fx.up(&fx.shared(), &d);
    assert_eq!(coder(&r).evidence, Some(EvidenceStatus::Retired));
    assert!(fx.record(EvidenceStore::SHARED).is_none());
    assert_eq!(fx.record(EvidenceStore::PERSONAL).unwrap(), p);
}

#[test]
fn shared_prune_never_deletes_personal_records_and_personal_never_prunes() {
    let fx = Pfx::new();
    let gone = TempDir::new().unwrap();
    let gone_root = fs::canonicalize(gone.path()).unwrap();
    drop(gone);
    let canon = fs::canonicalize(fx.root()).unwrap();
    // A personal record for a moved checkout (its root no longer exists).
    let moved = Record {
        version: 1,
        record_id: "skp_aaaaaaaaaaaa".into(),
        root: gone_root.clone(),
        updated_run: "sku_aaaaaaaaaaaa".into(),
        entries: Vec::new(),
    };
    super::evidence::write_record(EvidenceStore::PERSONAL, &canon, &moved).unwrap();
    let moved_path = EvidenceStore::PERSONAL
        .pending_dir(&canon)
        .join("skp_aaaaaaaaaaaa.json");
    // A shared record for a removed worktree.
    let worktree = Record {
        record_id: "skp_bbbbbbbbbbbb".into(),
        ..moved.clone()
    };
    super::evidence::write_record(EvidenceStore::SHARED, &canon, &worktree).unwrap();
    let worktree_path = EvidenceStore::SHARED
        .pending_dir(&canon)
        .join("skp_bbbbbbbbbbbb.json");

    let d = dist_of(&old());
    fx.up(&fx.personal(), &d);
    assert!(moved_path.is_file(), "personal upgrade never prunes");
    assert!(
        worktree_path.is_file(),
        "personal upgrade never touches shared"
    );
    fx.up(&fx.shared(), &d);
    assert!(
        !worktree_path.exists(),
        "shared prune removes the vanished worktree record"
    );
    assert!(moved_path.is_file(), "shared prune never touches personal");
}

#[test]
fn artifact_containment_is_per_store() {
    let fx = Pfx::new();
    let canon = fs::canonicalize(fx.root()).unwrap();
    fx.write(P_LIVE, &body(&[(2, "line 2 LOCAL")]));
    fx.write(P_PRISTINE, &old());
    fx.up(&fx.personal(), &dist_of(&new()));
    let rec = fx.record(EvidenceStore::PERSONAL).unwrap();
    let merged = match &rec.entries[0].obligation {
        Obligation::Merge { merged, .. } => merged.clone(),
        other => panic!("{other:?}"),
    };
    assert!(merged.starts_with(EvidenceStore::PERSONAL.artifacts_dir(&canon)));
    assert!(super::evidence::read_artifact(EvidenceStore::PERSONAL, &canon, &merged).is_ok());
    assert!(super::evidence::read_artifact(EvidenceStore::SHARED, &canon, &merged).is_err());

    // A shared record pointing into the personal artifacts dir is malformed, and vice versa.
    let mut bad = rec.clone();
    bad.record_id = "skp_cccccccccccc".into();
    super::evidence::write_record(EvidenceStore::SHARED, &canon, &bad).unwrap();
    let err = load_all(EvidenceStore::SHARED, &canon, &canon).unwrap_err();
    assert_eq!(err.kind, "malformed");
    fs::remove_file(
        EvidenceStore::SHARED
            .pending_dir(&canon)
            .join("skp_cccccccccccc.json"),
    )
    .unwrap();

    fx.write(LIVE, &body(&[(2, "line 2 LOCAL")]));
    fx.write(PRISTINE, &old());
    fx.up(&fx.shared(), &dist_of(&new()));
    let mut bad = fx.record(EvidenceStore::SHARED).unwrap();
    bad.record_id = "skp_dddddddddddd".into();
    bad.root = PathBuf::from("/elsewhere");
    super::evidence::write_record(EvidenceStore::PERSONAL, &canon, &bad).unwrap();
    let err = load_all(EvidenceStore::PERSONAL, &canon, &canon).unwrap_err();
    assert_eq!(err.kind, "malformed");
}

#[test]
fn unresolved_evidence_fails_closed_per_kind() {
    use crate::config::LayoutKind;
    let fx = Pfx::new();
    let canon = fs::canonicalize(fx.root()).unwrap();
    for kind in [LayoutKind::Shared, LayoutKind::Personal] {
        assert!(!unresolved_evidence(fx.root(), kind).unwrap(), "{kind}");
    }
    // `mine`: a personal conflict in the main checkout.
    fx.write(P_LIVE, &body(&[(2, "line 2 LOCAL")]));
    fx.write(P_PRISTINE, &old());
    fx.up(&fx.personal(), &dist_of(&new()));
    assert!(unresolved_evidence(fx.root(), LayoutKind::Personal).unwrap());
    assert!(!unresolved_evidence(fx.root(), LayoutKind::Shared).unwrap());

    // `others`: a shared record for another (worktree) root counts too.
    let other = Record {
        version: 1,
        record_id: "skp_eeeeeeeeeeee".into(),
        root: PathBuf::from("/some/worktree"),
        updated_run: "sku_eeeeeeeeeeee".into(),
        entries: Vec::new(),
    };
    super::evidence::write_record(EvidenceStore::SHARED, &canon, &other).unwrap();
    assert!(unresolved_evidence(fx.root(), LayoutKind::Shared).unwrap());

    // A malformed personal record is an error for personal only.
    fs::write(
        EvidenceStore::PERSONAL
            .pending_dir(&canon)
            .join("garbage.json"),
        "not json",
    )
    .unwrap();
    assert!(unresolved_evidence(fx.root(), LayoutKind::Personal).is_err());
    assert!(unresolved_evidence(fx.root(), LayoutKind::Shared).unwrap());
}

#[cfg(unix)]
#[test]
fn personal_tree_refuses_links_in_its_parents() {
    let fx = Pfx::new();
    let elsewhere = TempDir::new().unwrap();
    fs::create_dir_all(elsewhere.path().join("skills")).unwrap();
    fs::create_dir_all(fx.p(".autobuild")).unwrap();
    symlink(elsewhere.path().join("skills"), fx.p(".autobuild/skills")).unwrap();
    let d = dist_of(&old());
    let err = upgrade(&fx.personal(), &d, fx.root()).unwrap_err();
    assert!(
        format!("{err:#}").contains("refusing to upgrade skills"),
        "{err:#}"
    );
    assert!(pending_upgrade(&fx.personal(), &d).is_err());
    let c = fx.check(&fx.personal(), &d);
    assert!(
        c.violations.iter().any(|v| v.rule == "unsafe_path"),
        "{c:#?}"
    );
    assert!(
        fs::read_dir(elsewhere.path().join("skills"))
            .unwrap()
            .next()
            .is_none()
    );
}

// ---------------------------------------------------------------------------------------------
// Plan (`ab skills upgrade --plan`, ADR 030 §2)
// ---------------------------------------------------------------------------------------------

/// `old()` with the customization slot's body replaced (an edit strictly below the heading).
fn customized(content: &str) -> String {
    content.replace("_None._\n", "- Always run the repo linter.\n")
}

/// Everything under the root and the state root, directories included.
fn full_snapshot(root: &Path, state: &Path) -> BTreeMap<String, Snap> {
    let mut out = snapshot_dir(root, "root/");
    out.extend(snapshot_dir(state, "state/"));
    out
}

impl Fx {
    fn plan(&self, dist: &SkillDistribution) -> PlanReport {
        plan(&self.tree(), dist, self.state()).unwrap()
    }
    /// Plans and asserts that nothing under the root or state root changed.
    fn plan_ro(&self, dist: &SkillDistribution) -> PlanReport {
        let before = full_snapshot(self.root(), self.state());
        let report = self.plan(dist);
        assert_eq!(
            full_snapshot(self.root(), self.state()),
            before,
            "plan wrote"
        );
        report
    }
}

fn pf<'a>(report: &'a PlanReport, skill: &str, f: &str) -> &'a PlanFile {
    report
        .files
        .iter()
        .find(|r| r.skill == skill && r.file == f)
        .unwrap_or_else(|| panic!("no plan entry for {skill}/{f}: {:#?}", report.files))
}

fn plan_file(skill: &str, file: &str, outcome: Outcome, co: Option<bool>) -> PlanFile {
    PlanFile {
        skill: skill.into(),
        file: file.into(),
        outcome,
        customization_only: co,
        kind: None,
        reason: None,
        live_path: PathBuf::from("/l"),
        pristine_path: PathBuf::from("/p"),
    }
}

#[test]
fn customization_only_predicate_table() {
    let base = old();
    let co = |local: &str| plan::customization_only("SKILL.md", base.as_bytes(), local.as_bytes());
    assert!(co(&base), "identical");
    assert!(co(&customized(&base)), "edit only below the heading");
    assert!(co(&format!("{base}- appended rule\n")), "append at the end");
    for ws in [" ", "  ", "\t", "\r", " \r"] {
        let local = customized(&base).replace(
            "## Repository Customizations\n",
            &format!("## Repository Customizations{ws}\n"),
        );
        assert!(co(&local), "trailing {ws:?} on local's heading");
        let b = base.replace(
            "## Repository Customizations\n",
            &format!("## Repository Customizations{ws}\n"),
        );
        assert!(
            plan::customization_only("SKILL.md", b.as_bytes(), customized(&base).as_bytes()),
            "trailing {ws:?} on base's heading"
        );
    }
    let crlf_heading = |s: &str| {
        s.replace(
            "## Repository Customizations\n",
            "## Repository Customizations\r\n",
        )
    };
    assert!(
        plan::customization_only(
            "SKILL.md",
            crlf_heading(&base).as_bytes(),
            crlf_heading(&customized(&base)).as_bytes()
        ),
        "CRLF heading on both"
    );
    assert!(
        co(&format!(
            "{}## Repository Customizations\nsecond\n",
            customized(&base)
        )),
        "a second heading lower down"
    );

    assert!(!co(&body(&[(8, "line 8 LOCAL")])), "edit above the heading");
    assert!(
        !co(&base.replacen("line 1 original", "line 1 originaL", 1)),
        "one byte above"
    );
    assert!(
        !co(&customized(&base).replace(
            "## Repository Customizations",
            "## Repository customizations"
        )),
        "renamed heading"
    );
    assert!(
        !co(&customized(&base).replace("## Repository Customizations\n", "")),
        "removed heading"
    );
    assert!(
        !co(&customized(&base).replace(
            "## Repository Customizations",
            " ## Repository Customizations"
        )),
        "leading whitespace on the heading"
    );
    assert!(
        !co(&base.replace("line 1 original\n", "line 1 original\r\n")),
        "CRLF conversion above the heading"
    );
    let no_heading = base.replace("## Repository Customizations\n", "");
    assert!(
        !plan::customization_only(
            "SKILL.md",
            no_heading.as_bytes(),
            customized(&base).as_bytes()
        ),
        "base has no heading"
    );
    for file in ["references/x.md", "README.md", "sub/SKILL.md"] {
        assert!(
            !plan::customization_only(file, base.as_bytes(), customized(&base).as_bytes()),
            "{file} has no slot"
        );
        assert!(
            !plan::customization_only(file, base.as_bytes(), base.as_bytes()),
            "{file} has no slot even unchanged"
        );
    }
}

#[test]
fn classify_table() {
    use Outcome::*;
    let (t, a) = plan::classify(&[]);
    assert_eq!((t, a.len()), (UpgradeTier::None, 0));
    let (t, _) = plan::classify(&[
        plan_file("a", "SKILL.md", Current, None),
        plan_file("b", "SKILL.md", Current, None),
    ]);
    assert_eq!(t, UpgradeTier::None);
    for outcomes in [
        vec![Adopted],
        vec![Installed],
        vec![Removed],
        vec![Adopted, Installed, Removed, Current],
    ] {
        let files: Vec<_> = outcomes
            .iter()
            .enumerate()
            .map(|(i, o)| plan_file(&format!("s{i}"), "SKILL.md", *o, None))
            .collect();
        let (t, a) = plan::classify(&files);
        assert_eq!(t, UpgradeTier::Mechanical, "{outcomes:?}");
        assert!(a.is_empty());
    }
    let (t, a) = plan::classify(&[
        plan_file("ab-z", "SKILL.md", Merged, Some(true)),
        plan_file("ab-a", "SKILL.md", Merged, Some(true)),
        plan_file("ab-z", "SKILL.md", Merged, Some(true)),
        plan_file("ab-m", "SKILL.md", Adopted, None),
    ]);
    assert_eq!(t, UpgradeTier::Mechanical);
    assert_eq!(a, vec!["ab-a".to_string(), "ab-z".to_string()]);

    for bad in [
        plan_file("x", "SKILL.md", Merged, Some(false)),
        plan_file("x", "SKILL.md", Merged, None),
        plan_file("x", "SKILL.md", Conflicted, None),
        plan_file("x", "SKILL.md", Blocked, None),
        plan_file("x", "SKILL.md", Released, None),
    ] {
        let (t, _) = plan::classify(&[plan_file("y", "SKILL.md", Adopted, None), bad.clone()]);
        assert_eq!(t, UpgradeTier::Agent, "{bad:?}");
    }
    // Agent tier still lists the customization-only merges.
    let (t, a) = plan::classify(&[
        plan_file("ab-d", "SKILL.md", Merged, Some(true)),
        plan_file("ab-c", "SKILL.md", Conflicted, None),
    ]);
    assert_eq!(t, UpgradeTier::Agent);
    assert_eq!(a, vec!["ab-d".to_string()]);
    assert_eq!(
        (
            UpgradeTier::None.number(),
            UpgradeTier::Mechanical.number(),
            UpgradeTier::Agent.number()
        ),
        (0, 1, 2)
    );
}

#[test]
fn plan_tiers_on_real_trees_write_nothing() {
    // Tier 0: current.
    let fx = Fx::new();
    fx.seed(&old());
    let r = fx.plan_ro(&dist_of(&old()));
    assert!(r.ok);
    assert_eq!((r.tier, r.tier_name), (0, UpgradeTier::None));
    assert_eq!(pf(&r, SKILL, "SKILL.md").outcome, Outcome::Current);
    assert_eq!(pf(&r, SKILL, "SKILL.md").customization_only, None);
    assert_eq!(r.layout, LayoutKind::Shared);
    assert!(r.live_paths_absolute());

    // Tier 1: adopted.
    let r = fx.plan_ro(&dist_of(&new()));
    assert_eq!(pf(&r, SKILL, "SKILL.md").outcome, Outcome::Adopted);
    assert_eq!((r.tier, r.tier_name), (1, UpgradeTier::Mechanical));
    assert!(r.auto_merged_skills.is_empty());

    // Tier 1: installed on a fresh tree (nothing created, not even `.agents`).
    let fresh = Fx::new();
    let r = fresh.plan_ro(&dist_of(&old()));
    assert_eq!(pf(&r, SKILL, "SKILL.md").outcome, Outcome::Installed);
    assert_eq!(r.tier_name, UpgradeTier::Mechanical);
    assert!(!fresh.p(".agents").exists());

    // Tier 1: removed (upstream drops an unedited file).
    let fx = Fx::new();
    fx.seed(&old());
    fx.write(".agents/skills/ab-coder/gone.md", "gone\n");
    fx.write(".agents/skills/.ab-pristine/ab-coder/gone.md", "gone\n");
    let r = fx.plan_ro(&dist_of(&old()));
    assert_eq!(pf(&r, SKILL, "gone.md").outcome, Outcome::Removed);
    assert_eq!(r.tier_name, UpgradeTier::Mechanical);

    // Tier 2: released (upstream drops a customized file).
    fx.write(".agents/skills/ab-coder/gone.md", "gone LOCAL\n");
    let r = fx.plan_ro(&dist_of(&old()));
    assert_eq!(pf(&r, SKILL, "gone.md").outcome, Outcome::Released);
    assert_eq!(r.tier_name, UpgradeTier::Agent);

    // Tier 1: a customization-only clean merge.
    let fx = Fx::new();
    fx.seed(&old());
    fx.write(LIVE, &customized(&old()));
    let r = fx.plan_ro(&dist_of(&new()));
    let f = pf(&r, SKILL, "SKILL.md");
    assert_eq!(f.outcome, Outcome::Merged);
    assert_eq!(f.customization_only, Some(true));
    assert_eq!((r.tier, r.tier_name), (1, UpgradeTier::Mechanical));
    assert_eq!(r.auto_merged_skills, vec![SKILL.to_string()]);
    assert_eq!(r.counts.get("merged"), Some(&1));

    // Tier 2: a clean merge over edited upstream prose.
    let fx = Fx::new();
    fx.seed(&old());
    fx.write(LIVE, &body(&[(8, "line 8 LOCAL")]));
    let r = fx.plan_ro(&dist_of(&new()));
    let f = pf(&r, SKILL, "SKILL.md");
    assert_eq!(f.outcome, Outcome::Merged);
    assert_eq!(f.customization_only, Some(false));
    assert_eq!((r.tier, r.tier_name), (2, UpgradeTier::Agent));
    assert!(r.auto_merged_skills.is_empty());

    // Tier 2: a clean-merged reference file has no customization slot.
    let fx = Fx::new();
    fx.seed(&old());
    let reference = |s: &str| format!("# Ref\n\na\nb\nc\nd\n{s}\n");
    fx.write(
        ".agents/skills/ab-coder/references/x.md",
        &reference("e LOCAL"),
    );
    fx.write(
        ".agents/skills/.ab-pristine/ab-coder/references/x.md",
        &reference("e"),
    );
    let d = SkillDistribution::from_files([
        (SKILL, "SKILL.md", old().into_bytes()),
        (
            SKILL,
            "references/x.md",
            reference("e").replace("a\n", "a NEW\n").into_bytes(),
        ),
    ]);
    let r = fx.plan_ro(&d);
    let f = pf(&r, SKILL, "references/x.md");
    assert_eq!(f.outcome, Outcome::Merged);
    assert_eq!(f.customization_only, Some(false));
    assert_eq!(r.tier_name, UpgradeTier::Agent);

    // Tier 2: an overlapping edit conflicts.
    let fx = Fx::new();
    fx.seed(&old());
    fx.write(LIVE, &body(&[(2, "line 2 LOCAL")]));
    let r = fx.plan_ro(&dist_of(&new()));
    assert_eq!(pf(&r, SKILL, "SKILL.md").outcome, Outcome::Conflicted);
    assert_eq!(r.tier_name, UpgradeTier::Agent);
    assert!(fx.record_files().is_empty());
    assert!(!EvidenceStore::SHARED.artifacts_dir(fx.state()).exists());

    // Tier 2: the merge tool fails.
    let fx = Fx::new();
    fx.seed(&old());
    fx.write(LIVE, &customized(&old()));
    let before = full_snapshot(fx.root(), fx.state());
    let faults = Faults {
        fail_merge: Some((SKILL.into(), "SKILL.md".into())),
        ..Faults::none()
    };
    let r = plan::plan_with(&fx.tree(), &dist_of(&new()), fx.state(), &faults).unwrap();
    let f = pf(&r, SKILL, "SKILL.md");
    assert_eq!(
        (f.outcome, f.kind),
        (Outcome::Blocked, Some(BlockKind::MergeFailed))
    );
    assert_eq!(f.customization_only, None);
    assert_eq!(r.tier_name, UpgradeTier::Agent);
    assert_eq!(full_snapshot(fx.root(), fx.state()), before);
}

impl PlanReport {
    fn live_paths_absolute(&self) -> bool {
        self.skills_dir.is_absolute()
            && self.root.is_absolute()
            && self
                .files
                .iter()
                .all(|f| f.live_path.is_absolute() && f.pristine_path.is_absolute())
    }
}

#[test]
fn plan_matches_the_following_apply() {
    let fx = Fx::new();
    fx.seed(&old());
    fx.write(LIVE, &customized(&old()));
    fx.write(".agents/skills/ab-tester/SKILL.md", "tester old\n");
    fx.write(
        ".agents/skills/.ab-pristine/ab-tester/SKILL.md",
        "tester old\n",
    );
    let d = SkillDistribution::from_files([
        (SKILL, "SKILL.md", new().into_bytes()),
        ("ab-tester", "SKILL.md", b"tester new\n".to_vec()),
        ("ab-guide", "SKILL.md", b"guide\n".to_vec()),
    ]);
    let p = fx.plan_ro(&d);
    let a = fx.up(&d);
    let plan_outcomes: Vec<_> = p
        .files
        .iter()
        .map(|f| (&f.skill, &f.file, f.outcome))
        .collect();
    let apply_outcomes: Vec<_> = a
        .files
        .iter()
        .map(|f| (&f.skill, &f.file, f.outcome))
        .collect();
    assert_eq!(plan_outcomes, apply_outcomes);
    assert_eq!(p.counts, a.counts);
}

#[test]
fn plan_over_retained_evidence() {
    // A carried, untouched conflict (B5) stays conflicted; the record is not rewritten.
    let (fx, report) = conflict_fx();
    let d = dist_of(&new());
    let rec_files = fx.record_files();
    let rec_bytes: Vec<_> = rec_files.iter().map(|p| fs::read(p).unwrap()).collect();
    let r = fx.plan_ro(&d);
    assert_eq!(pf(&r, SKILL, "SKILL.md").outcome, Outcome::Conflicted);
    assert_eq!(r.tier_name, UpgradeTier::Agent);
    assert_eq!(
        rec_files
            .iter()
            .map(|p| fs::read(p).unwrap())
            .collect::<Vec<_>>(),
        rec_bytes
    );

    // A deleted artifact under the record → blocked evidence_corrupt.
    let paths = coder(&report).conflict.clone().unwrap();
    let saved = fs::read(&paths.incoming).unwrap();
    fs::remove_file(&paths.incoming).unwrap();
    let r = fx.plan_ro(&d);
    let f = pf(&r, SKILL, "SKILL.md");
    assert_eq!(
        (f.outcome, f.kind),
        (Outcome::Blocked, Some(BlockKind::EvidenceCorrupt))
    );
    assert_eq!(r.tier_name, UpgradeTier::Agent);
    fs::write(&paths.incoming, saved).unwrap();

    // Live edited outside the hunk → blocked unresolved_evidence.
    fx.write(
        LIVE,
        &body(&[(2, "line 2 NEW + LOCAL"), (6, "line 6 SNEAKY")]),
    );
    fs::copy(&paths.incoming, fx.p(PRISTINE)).unwrap();
    let r = fx.plan_ro(&d);
    let f = pf(&r, SKILL, "SKILL.md");
    assert_eq!(
        (f.outcome, f.kind),
        (Outcome::Blocked, Some(BlockKind::UnresolvedEvidence))
    );
    assert_eq!(r.tier_name, UpgradeTier::Agent);

    // A valid resolution already finished by hand: current, Tier 0 (apply only retires).
    resolve_validly(&fx, &report);
    let r = fx.plan_ro(&d);
    assert_eq!(pf(&r, SKILL, "SKILL.md").outcome, Outcome::Current);
    assert_eq!(r.tier_name, UpgradeTier::None);
    assert!(!fx.record_files().is_empty(), "plan never retires");

    // Resolution completion (pristine not yet copied): adopted, Tier 1.
    let (fx, _) = conflict_fx();
    fx.write(LIVE, &body(&[(2, "line 2 NEW + LOCAL")]));
    let r = fx.plan_ro(&d);
    assert_eq!(pf(&r, SKILL, "SKILL.md").outcome, Outcome::Adopted);
    assert_eq!(r.tier_name, UpgradeTier::Mechanical);
}

#[test]
fn plan_fails_closed_without_writing() {
    let (fx, _) = conflict_fx();
    let d = dist_of(&new());
    let garbage = EvidenceStore::SHARED
        .pending_dir(fx.state())
        .join("garbage.json");
    fs::write(&garbage, "not json").unwrap();
    let before = full_snapshot(fx.root(), fx.state());
    let err = plan(&fx.tree(), &d, fx.state()).unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("refusing to plan the skill upgrade") && msg.contains("garbage.json"),
        "{msg}"
    );
    assert_eq!(full_snapshot(fx.root(), fx.state()), before);
    // Apply's wording is unchanged.
    let err = upgrade(&fx.tree(), &d, fx.state()).unwrap_err();
    assert!(
        format!("{err:#}").contains("refusing to upgrade skills"),
        "{err:#}"
    );
}

#[cfg(unix)]
#[test]
fn plan_refuses_symlinked_parents() {
    for link in [".agents/skills", ".agents/skills/.ab-pristine"] {
        let fx = Fx::new();
        let outside = TempDir::new().unwrap();
        if link == ".agents/skills" {
            fs::create_dir_all(fx.p(".agents")).unwrap();
        } else {
            fx.write(LIVE, &old());
        }
        symlink(outside.path(), fx.p(link)).unwrap();
        let before = full_snapshot(fx.root(), fx.state());
        let err = plan(&fx.tree(), &dist_of(&new()), fx.state()).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("refusing to plan the skill upgrade") && msg.contains("symlinks"),
            "{msg}"
        );
        assert_eq!(full_snapshot(fx.root(), fx.state()), before);
        assert!(fs::read_dir(outside.path()).unwrap().next().is_none());
    }

    let fx = Pfx::new();
    let elsewhere = TempDir::new().unwrap();
    fs::create_dir_all(fx.p(".autobuild")).unwrap();
    symlink(elsewhere.path(), fx.p(".autobuild/skills")).unwrap();
    let err = plan(&fx.personal(), &dist_of(&old()), fx.root()).unwrap_err();
    assert!(
        format!("{err:#}").contains("refusing to plan the skill upgrade"),
        "{err:#}"
    );
    assert!(fs::read_dir(elsewhere.path()).unwrap().next().is_none());
}

#[test]
fn plan_never_prunes_but_apply_does() {
    let (fx, _) = conflict_fx();
    let rec = fx.record().unwrap();
    let rec_path = EvidenceStore::SHARED
        .pending_dir(fx.state())
        .join(format!("{}.json", rec.record_id));
    let mut v: serde_json::Value = serde_json::from_slice(&fs::read(&rec_path).unwrap()).unwrap();
    v["record_id"] = "skp_333333333333".into();
    v["root"] = "/nonexistent/autobuild-plan-root".into();
    let gone = EvidenceStore::SHARED
        .pending_dir(fx.state())
        .join("skp_333333333333.json");
    fs::write(&gone, serde_json::to_vec(&v).unwrap()).unwrap();
    let r = fx.plan_ro(&dist_of(&new()));
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    assert!(gone.exists(), "plan never prunes");
    fx.up(&dist_of(&new()));
    assert!(!gone.exists(), "apply prunes");
}

#[test]
fn plan_personal_tree_writes_nothing() {
    let fx = Pfx::new();
    fx.write(P_LIVE, &customized(&old()));
    fx.write(P_PRISTINE, &old());
    let before = full_snapshot(fx.root(), fx.root());
    let r = plan(&fx.personal(), &dist_of(&new()), fx.root()).unwrap();
    assert_eq!(full_snapshot(fx.root(), fx.root()), before);
    assert_eq!(r.layout, LayoutKind::Personal);
    assert!(r.skills_dir.ends_with(".autobuild/skills"));
    assert_eq!(r.tier_name, UpgradeTier::Mechanical);
    assert_eq!(r.auto_merged_skills, vec![SKILL.to_string()]);
    assert!(!fx.p(".autobuild/skills-upgrade").exists());

    fx.write(P_LIVE, &body(&[(2, "line 2 LOCAL")]));
    let r = plan(&fx.personal(), &dist_of(&new()), fx.root()).unwrap();
    assert_eq!(pf(&r, SKILL, "SKILL.md").outcome, Outcome::Conflicted);
    assert_eq!(r.tier_name, UpgradeTier::Agent);
    assert!(!fx.p(".autobuild/skills-upgrade").exists());
}

#[test]
fn plan_json_shape() {
    let fx = Fx::new();
    fx.seed(&old());
    fx.write(LIVE, &customized(&old()));
    let r = fx.plan_ro(&dist_of(&new()));
    let v = serde_json::to_value(&r).unwrap();
    let keys: BTreeSet<_> = v.as_object().unwrap().keys().cloned().collect();
    let want: BTreeSet<String> = [
        "ok",
        "fingerprint",
        "layout",
        "skills_dir",
        "root",
        "tier",
        "tier_name",
        "auto_merged_skills",
        "files",
        "counts",
        "warnings",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    assert_eq!(keys, want);
    assert_eq!(v["fingerprint"], dist_of(&new()).fingerprint());
    assert_eq!(v["tier"], 1);
    assert_eq!(v["tier_name"], "mechanical");
    assert_eq!(v["layout"], "shared");
    assert_eq!(v["files"][0]["outcome"], "merged");
    assert_eq!(v["files"][0]["customization_only"], true);
    assert!(v["files"][0].get("kind").is_none());
}

#[test]
fn multi_directory_policy_merges_in_both_layouts_and_keeps_conflict_evidence() {
    let fx = Pfx::new();
    let dist = SkillDistribution::embedded();
    let cases = [
        ("ab-director", "SKILL.md", "The tracker selects"),
        ("ab-lead", "SKILL.md", "Before requesting ordered approvals"),
        ("ab-tickets", "SKILL.md", "Describe one outcome"),
        ("ab-guide", "SKILL.md", "- Share portable roles"),
        ("ab-guide", "references/cookbook.md", "## Shared Shop"),
        (
            "ab-guide",
            "references/system.md",
            "In a [private multi-team Board]",
        ),
    ];
    for tree in [fx.shared(), fx.personal()] {
        crate::skills::install_skills(&tree, &dist, false).unwrap();
        let live = tree.live_dir();
        let pristine = fx.root().join(tree.pristine_rel());
        for (skill, file, marker) in cases {
            let rel = Path::new(skill).join(file);
            let incoming = std::str::from_utf8(dist.file(skill, file).unwrap()).unwrap();
            let line = incoming.lines().find(|l| l.starts_with(marker)).unwrap();
            let old = incoming.replace(line, "Previous instructions");
            fs::write(pristine.join(&rel), &old).unwrap();
            let edited = match file {
                "SKILL.md" => format!("{old}\nLocal acceptance policy\n"),
                "references/cookbook.md" => {
                    old.replace("# Cookbook:", "# Local acceptance policy:")
                }
                _ => old.replace("Previous instructions", "Local acceptance policy"),
            };
            fs::write(live.join(&rel), edited).unwrap();
        }
        let before = snapshot_dir(&live, "");
        plan(&tree, &dist, fx.root()).unwrap();
        assert_eq!(before, snapshot_dir(&live, ""));
        let report = fx.up(&tree, &dist);
        for (skill, path, _) in cases {
            let rel = Path::new(skill).join(path);
            assert!(
                fs::read_to_string(live.join(&rel))
                    .unwrap()
                    .contains("Local acceptance policy")
            );
            if path == "references/system.md" {
                assert_eq!(outcome_of(&report, skill, path), Outcome::Conflicted);
                assert!(
                    fs::read_to_string(pristine.join(&rel))
                        .unwrap()
                        .contains("Previous instructions")
                );
            } else {
                assert_eq!(outcome_of(&report, skill, path), Outcome::Merged);
                assert_eq!(
                    fs::read(pristine.join(&rel)).unwrap(),
                    dist.file(skill, path).unwrap()
                );
            }
        }
        let merged = snapshot_dir(&live, "");
        let repeat = fx.up(&tree, &dist);
        assert_eq!(
            file(&repeat, "ab-guide", "references/system.md").evidence,
            Some(EvidenceStatus::Carried)
        );
        assert_eq!(merged, snapshot_dir(&live, ""));
    }
}
