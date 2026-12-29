//! `ab skills upgrade --plan` (ADR 030 §2; `docs/design/runtime.md` "Skill upgrades"): a
//! read-only dry run that classifies the pending upgrade into a deterministic tier.
//!
//! Runs Phases A and B exactly as an apply would (refusals, fail-closed evidence load, probes,
//! gate, and the `git merge-file` simulation in an OS temp dir), then stops: no artifacts, no
//! evidence record, no tree, pristine or `.claude/skills` write, no `report.json`, and no prune of
//! other roots' records.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::Serialize;

use super::merge::is_heading;
use super::{BlockKind, Decided, Faults, Outcome, RunMode, count_outcomes, decide_run};
use crate::config::LayoutKind;
use crate::skill_fs;
use crate::skills::{SkillDistribution, SkillTree};

/// The upgrade tier (ADR 030 §2). Serialized as its snake_case name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UpgradeTier {
    /// Tier 0: every distributed file is `current`.
    None,
    /// Tier 1: every change is `adopted`, `installed`, `removed`, or a `merged` file whose local
    /// edits sit only under `## Repository Customizations`.
    Mechanical,
    /// Tier 2: any `conflicted`, `blocked` or `released` file, or any other `merged` file.
    Agent,
}

impl UpgradeTier {
    pub fn number(self) -> u8 {
        match self {
            UpgradeTier::None => 0,
            UpgradeTier::Mechanical => 1,
            UpgradeTier::Agent => 2,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            UpgradeTier::None => "none",
            UpgradeTier::Mechanical => "mechanical",
            UpgradeTier::Agent => "agent",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlanFile {
    pub skill: String,
    pub file: String,
    pub outcome: Outcome,
    /// Set only for `merged` files: whether local edits are confined to the customization slot.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub customization_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<BlockKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub live_path: PathBuf,
    pub pristine_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlanReport {
    pub fingerprint: String,
    /// Always `true`: a refused plan is an error, not a report.
    pub ok: bool,
    /// The planned tree's layout (`personal` / `shared`).
    pub layout: LayoutKind,
    /// The live skills directory that was planned (absolute).
    pub skills_dir: PathBuf,
    pub root: PathBuf,
    /// The tier number (`0`, `1`, `2`).
    pub tier: u8,
    pub tier_name: UpgradeTier,
    /// Sorted, deduplicated skills with a customization-only clean merge (any tier).
    pub auto_merged_skills: Vec<String>,
    /// Every file in the run, `current` included, in upgrade-report order.
    pub files: Vec<PlanFile>,
    pub counts: BTreeMap<String, usize>,
    pub warnings: Vec<String>,
}

/// Whether a clean `merged` file's local edits are confined to `## Repository Customizations`
/// (ADR 030 §2): only a skill's top-level `SKILL.md` has the slot; both `base` (pristine) and
/// `local` (live) must contain the heading line (first occurrence, trailing whitespace and CR
/// ignored, no leading whitespace), and every byte of `local` before its heading line must equal
/// `base` before its heading line. Bytes after the heading are ignored.
pub(crate) fn customization_only(file: &str, base: &[u8], local: &[u8]) -> bool {
    if file != "SKILL.md" {
        return false;
    }
    match (heading_offset(base), heading_offset(local)) {
        (Some(b), Some(l)) => local[..l] == base[..b],
        _ => false,
    }
}

/// Byte offset where the first `## Repository Customizations` heading line starts.
fn heading_offset(bytes: &[u8]) -> Option<usize> {
    let mut offset = 0;
    for line in bytes.split_inclusive(|&b| b == b'\n') {
        if is_heading(line) {
            return Some(offset);
        }
        offset += line.len();
    }
    None
}

/// The deterministic tier of a plan, plus the sorted, deduplicated skills with a
/// customization-only clean merge (filled in every tier; consumers gate on the tier).
///
/// A retained evidence record whose files are all `current` (a resolution finished by hand,
/// awaiting retirement by the next apply) is Tier 0: no skill content changes, even though
/// `--check` still reports the record until `ab skills upgrade` retires it.
pub(crate) fn classify(files: &[PlanFile]) -> (UpgradeTier, Vec<String>) {
    let auto_merged: BTreeSet<&str> = files
        .iter()
        .filter(|f| f.outcome == Outcome::Merged && f.customization_only == Some(true))
        .map(|f| f.skill.as_str())
        .collect();
    let auto_merged = auto_merged.into_iter().map(str::to_string).collect();
    let agent = files.iter().any(|f| match f.outcome {
        Outcome::Conflicted | Outcome::Blocked | Outcome::Released => true,
        Outcome::Merged => f.customization_only != Some(true),
        _ => false,
    });
    let tier = if agent {
        UpgradeTier::Agent
    } else if files.iter().all(|f| f.outcome == Outcome::Current) {
        UpgradeTier::None
    } else {
        UpgradeTier::Mechanical
    };
    (tier, auto_merged)
}

/// Plans `ab skills upgrade` on `tree` without writing anything (see [`super::upgrade`] for the
/// arguments). Errs only when the run is refused (a symlinked parent or a corrupt evidence store).
pub fn plan(tree: &SkillTree, dist: &SkillDistribution, state_root: &Path) -> Result<PlanReport> {
    plan_with(tree, dist, state_root, &Faults::none())
}

pub(crate) fn plan_with(
    tree: &SkillTree,
    dist: &SkillDistribution,
    state_root: &Path,
    faults: &Faults<'_>,
) -> Result<PlanReport> {
    let Decided {
        root,
        skills_dir,
        pairs,
        warnings,
        ..
    } = decide_run(tree, dist, state_root, faults, RunMode::Plan)?;
    let files: Vec<PlanFile> = pairs
        .iter()
        .map(|p| PlanFile {
            skill: p.skill.clone(),
            file: p.file.clone(),
            outcome: p.outcome,
            customization_only: (p.outcome == Outcome::Merged).then(|| {
                match (p.p0.bytes(), p.l0.bytes()) {
                    (Some(base), Some(local)) => customization_only(&p.file, base, local),
                    _ => false,
                }
            }),
            kind: p.kind,
            reason: p.reason.clone(),
            live_path: skill_fs::display_path(&root, &p.live_rel),
            pristine_path: skill_fs::display_path(&root, &p.pristine_rel),
        })
        .collect();
    let (tier, auto_merged_skills) = classify(&files);
    Ok(PlanReport {
        fingerprint: dist.fingerprint(),
        ok: true,
        layout: tree.kind(),
        skills_dir,
        root,
        tier: tier.number(),
        tier_name: tier,
        auto_merged_skills,
        counts: count_outcomes(files.iter().map(|f| f.outcome)),
        files,
        warnings,
    })
}
