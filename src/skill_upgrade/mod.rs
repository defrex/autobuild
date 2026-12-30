//! `ab skills upgrade` and `ab skills upgrade --check` (ADR 017 §2, §4.5; `docs/design/runtime.md`
//! "Skill upgrades").
//!
//! Operates on one [`SkillTree`]: the shared `.agents/skills` of a checkout or worktree, or the
//! personal `.autobuild/skills` of the main checkout (docs/design/setup.md §3).
//!
//! Per distributed file: base = pristine (`<live>/.ab-pristine/ab-<role>/<file>`),
//! local = live (`<live>/ab-<role>/<file>`), incoming = the distribution. Outcomes are
//! decided for every file first, then applied live-first. Conflicts never touch either tree;
//! their inputs go to the tree kind's [`EvidenceStore`] under `<state_root>` (the main checkout):
//!
//! - shared: artifacts in `.autobuild/artifacts/skills-upgrade/<run_id>/`, records in
//!   `.autobuild/skills-upgrade/pending/`;
//! - personal: artifacts in `.autobuild/skills-upgrade/personal/artifacts/<run_id>/`, records in
//!   `.autobuild/skills-upgrade/personal/pending/`.
//!
//! Never invokes an agent.

mod evidence;
mod merge;
pub mod migration;
mod plan;
pub mod procedure;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use uuid::Uuid;

use self::evidence::{
    Artifacts, Entry, EvidenceStore, Failure, Obligation, PendingWrite, Record, Via, delete_record,
    is_unresolved, load_all, validate, validate_artifacts, write_record,
};
use self::merge::{Style, choose_marker_size, git_merge_file, parse_merged};
use crate::config::LayoutKind;
use crate::skill_fs::{self, DirNode, Expect, Node, PathFault};
use crate::skills::{SkillDistribution, SkillTree};

pub use self::evidence::EvidenceFault;
pub use self::plan::{PlanFile, PlanReport, UpgradeTier, plan};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Current,
    Adopted,
    Merged,
    Conflicted,
    Installed,
    Removed,
    Released,
    Blocked,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Current => "current",
            Outcome::Adopted => "adopted",
            Outcome::Merged => "merged",
            Outcome::Conflicted => "conflicted",
            Outcome::Installed => "installed",
            Outcome::Removed => "removed",
            Outcome::Released => "released",
            Outcome::Blocked => "blocked",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockKind {
    UnsafePath,
    IoError,
    MergeFailed,
    LiveChanged,
    UnresolvedEvidence,
    EvidenceCorrupt,
}

impl BlockKind {
    pub fn as_str(self) -> &'static str {
        match self {
            BlockKind::UnsafePath => "unsafe_path",
            BlockKind::IoError => "io_error",
            BlockKind::MergeFailed => "merge_failed",
            BlockKind::LiveChanged => "live_changed",
            BlockKind::UnresolvedEvidence => "unresolved_evidence",
            BlockKind::EvidenceCorrupt => "evidence_corrupt",
        }
    }

    fn of_fault(fault: &PathFault) -> Self {
        match fault {
            PathFault::Redirected { .. } | PathFault::NotAFile { .. } => BlockKind::UnsafePath,
            PathFault::Io { .. } => BlockKind::IoError,
            PathFault::Changed { .. } => BlockKind::LiveChanged,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceStatus {
    Recorded,
    Superseded,
    Carried,
    CarriedExact,
    CarriedPending,
    Retired,
}

impl EvidenceStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            EvidenceStatus::Recorded => "recorded",
            EvidenceStatus::Superseded => "superseded",
            EvidenceStatus::Carried => "carried",
            EvidenceStatus::CarriedExact => "carried_exact",
            EvidenceStatus::CarriedPending => "carried_pending",
            EvidenceStatus::Retired => "retired",
        }
    }
}

/// Absolute paths to a conflict's inputs and views (resolution contract: edit `live_path` from
/// `conflict`, then copy `incoming` to `pristine_path`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConflictPaths {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base: Option<PathBuf>,
    pub local: PathBuf,
    pub incoming: PathBuf,
    pub conflict: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff3: Option<PathBuf>,
    /// Internal merge evidence (marker-size-N output).
    pub evidence: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileReport {
    pub skill: String,
    pub file: String,
    pub outcome: Outcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<BlockKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub live_path: PathBuf,
    pub pristine_path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conflict: Option<ConflictPaths>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<EvidenceStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence_run: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence_supersedes: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UpgradeReport {
    pub ok: bool,
    /// The upgraded tree's layout (`personal` / `shared`).
    pub layout: LayoutKind,
    /// The live skills directory that was upgraded (absolute).
    pub skills_dir: PathBuf,
    pub root: PathBuf,
    pub state_root: PathBuf,
    pub run_id: String,
    pub report_path: PathBuf,
    pub files: Vec<FileReport>,
    pub counts: BTreeMap<String, usize>,
    pub warnings: Vec<String>,
}

impl UpgradeReport {
    /// `true` when anything was installed or adopted (callers may re-sync `.claude/skills`).
    pub fn wrote_live(&self) -> bool {
        self.files.iter().any(|f| {
            matches!(
                f.outcome,
                Outcome::Installed | Outcome::Adopted | Outcome::Merged
            )
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Violation {
    pub path: String,
    pub rule: &'static str,
    pub problem: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckReport {
    pub ok: bool,
    /// The checked tree's layout (`personal` / `shared`).
    pub layout: LayoutKind,
    /// The live skills directory that was checked (absolute).
    pub skills_dir: PathBuf,
    pub root: PathBuf,
    pub violations: Vec<Violation>,
    pub notes: Vec<String>,
}

// ---------------------------------------------------------------------------------------------
// Test seam
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum Stop {
    ArtifactsWritten,
    ProspectiveRecord,
    /// After that pair's live write or delete, before its pristine step.
    LiveWrite {
        skill: String,
        file: String,
    },
    Applied,
}

/// Returned (as an `anyhow` error) when [`Faults::stop_after`] halts a run, reproducing the
/// on-disk state of a crash at that point.
#[derive(Debug)]
pub(crate) struct Stopped;

impl std::fmt::Display for Stopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("upgrade stopped by test fault")
    }
}

impl std::error::Error for Stopped {}

type Hook<'a> = Box<dyn FnMut(&Path) + 'a>;

#[derive(Default)]
pub(crate) struct Faults<'a> {
    pub stop_after: Option<Stop>,
    /// Fails that pair's pristine write or delete with an I/O error.
    pub fail_pristine_write: Option<(String, String)>,
    pub fail_final_record: bool,
    /// Makes the merge tool fail for that pair (`blocked merge_failed`).
    pub fail_merge: Option<(String, String)>,
    /// Called with the live path right before each live write/delete.
    pub before_live_write: Option<Hook<'a>>,
    /// Called with the root right before the final re-probes.
    pub before_final: Option<Hook<'a>>,
}

impl Faults<'_> {
    pub(crate) fn none() -> Self {
        Self::default()
    }

    fn hits(target: &Option<(String, String)>, skill: &str, file: &str) -> bool {
        target
            .as_ref()
            .is_some_and(|(s, f)| s == skill && f == file)
    }
}

// ---------------------------------------------------------------------------------------------
// Upgrade
// ---------------------------------------------------------------------------------------------

/// The directories that must be real (never links) before anything in `tree` is read or written:
/// the live tree's parent, the live tree and its `.ab-pristine` baseline.
fn parent_dirs(tree: &SkillTree) -> [String; 3] {
    let [parent, live] = tree.parent_rels();
    [parent.to_string(), live.to_string(), tree.pristine_rel()]
}

/// Runs `ab skills upgrade` on `tree` (shared: a repository or worktree toplevel's
/// `.agents/skills`; personal: the main checkout's `.autobuild/skills`). `state_root` is the main
/// checkout whose `.autobuild/` holds the tree kind's artifacts and retained evidence.
pub fn upgrade(
    tree: &SkillTree,
    dist: &SkillDistribution,
    state_root: &Path,
) -> Result<UpgradeReport> {
    upgrade_with(tree, dist, state_root, &mut Faults::none())
}

/// Whether `kind`'s evidence store under the main checkout `main_root` holds any pending merge
/// evidence: a record for `main_root` itself **or for any other root** (a moved checkout's
/// personal record, a shared build worktree's record).
///
/// Fails closed on purpose: callers that must refuse while an upgrade is unresolved (promotion,
/// docs/design/setup.md §4) get `Ok(true)` for any record and `Err` for any store fault
/// (unreadable, malformed, ambiguous or an unsafe path), never "no evidence". Personal-to-shared
/// promotion (#1670) consumes it.
pub fn unresolved_evidence(main_root: &Path, kind: LayoutKind) -> Result<bool> {
    let main_root = canonical(main_root, "main checkout")?;
    let set = load_all(EvidenceStore::of(kind), &main_root, &main_root)
        .map_err(|f| anyhow::anyhow!("{f}"))?;
    Ok(set.mine.is_some() || !set.others.is_empty())
}

#[derive(Debug, Clone)]
enum TreeOp {
    Write(Vec<u8>),
    Delete,
}

#[derive(Debug, Clone)]
struct NewConflict {
    two_way: bool,
    marker_size: usize,
    local: Vec<u8>,
    base: Option<Vec<u8>>,
    incoming: Vec<u8>,
    merged: Vec<u8>,
    conflict: Vec<u8>,
    diff3: Vec<u8>,
}

/// How a file's evidence entry evolves (runtime.md "Supersession").
#[derive(Debug, Clone)]
enum Class {
    /// Blocked or unresolved: the old entry is carried byte-identical.
    X,
    /// No tree writes: retire iff live is unchanged at the end.
    N { keep: Entry },
    /// Pristine-only writes: retire iff live unchanged and pristine as intended.
    P { keep: Entry, intended: Node },
    /// Live write: prospective `{Eff, pending_write: W}`.
    L {
        eff: Entry,
        w: PendingWrite,
        written: Vec<u8>,
        incoming: Vec<u8>,
    },
    /// Live delete: retire iff both trees absent at the end.
    R { keep: Entry },
    /// A new conflict superseding a validated old entry.
    C { e2: Entry, supersedes: String },
    /// A new conflict with no prior entry.
    New { e2: Entry },
}

#[derive(Debug, Clone)]
struct Pair {
    skill: String,
    file: String,
    live_rel: String,
    pristine_rel: String,
    distributed: bool,
    incoming: Option<Vec<u8>>,
    l0: Node,
    p0: Node,
    old: Option<Entry>,
    old_arts: Option<Artifacts>,

    outcome: Outcome,
    kind: Option<BlockKind>,
    reason: Option<String>,
    live_op: Option<TreeOp>,
    pristine_op: Option<TreeOp>,
    new_conflict: Option<NewConflict>,
    conflict_paths: Option<ConflictPaths>,
    class: Option<Class>,

    live_landed: bool,
    live_failed: bool,
    evidence: Option<EvidenceStatus>,
    evidence_run: Option<String>,
    evidence_supersedes: Option<String>,
}

impl Pair {
    fn block(&mut self, kind: BlockKind, reason: impl Into<String>) {
        self.outcome = Outcome::Blocked;
        self.kind = Some(kind);
        self.reason = Some(reason.into());
        self.live_op = None;
        self.pristine_op = None;
        self.new_conflict = None;
    }
}

fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", &Uuid::new_v4().simple().to_string()[..12])
}

fn canonical(path: &Path, what: &str) -> Result<PathBuf> {
    fs::canonicalize(path).with_context(|| format!("failed to resolve {what} {}", path.display()))
}

/// The effective obligation entry after a pass (`Eff`).
fn eff_entry(old: &Entry, via: Via) -> Entry {
    let supersedes = match via {
        Via::Obligation => old.supersedes.clone(),
        Via::PendingWrite => None,
    };
    let obligation = match via {
        Via::Obligation => old.obligation.clone(),
        Via::PendingWrite => {
            let pw = old
                .pending_write
                .as_ref()
                .expect("passed via pending write");
            Obligation::Exact {
                run_id: pw.run_id.clone(),
                written: pw.written.clone(),
                incoming: pw.incoming.clone(),
            }
        }
    };
    Entry {
        skill: old.skill.clone(),
        file: old.file.clone(),
        obligation,
        pending_write: None,
        supersedes,
    }
}

fn conflict_paths_of(entry: &Entry) -> Option<ConflictPaths> {
    match &entry.obligation {
        Obligation::Merge {
            local,
            base,
            incoming,
            merged,
            conflict,
            ..
        } => {
            let diff3 = conflict
                .to_str()
                .and_then(|s| s.strip_suffix(".conflict"))
                .map(|s| PathBuf::from(format!("{s}.diff3")));
            Some(ConflictPaths {
                base: base.clone(),
                local: local.clone(),
                incoming: incoming.clone(),
                conflict: conflict.clone(),
                diff3,
                evidence: merged.clone(),
            })
        }
        Obligation::Exact { .. } => None,
    }
}

enum MergeResult {
    Clean(Vec<u8>),
    Conflicted(NewConflict),
    Failed(String),
}

fn three_way(local: &[u8], base: Option<&[u8]>, incoming: &[u8]) -> MergeResult {
    let inputs: Vec<&[u8]> = [Some(local), base, Some(incoming)]
        .into_iter()
        .flatten()
        .collect();
    let Some(n) = choose_marker_size(&inputs) else {
        return MergeResult::Failed(
            "every marker size up to 1024 collides with an input line".to_string(),
        );
    };
    let raw = match git_merge_file(local, base, incoming, n, Style::Merge) {
        Ok(raw) => raw,
        Err(e) => return MergeResult::Failed(e),
    };
    if let Err(e) = parse_merged(&raw.output, n, Some(raw.conflicts)) {
        return MergeResult::Failed(e);
    }
    if raw.conflicts == 0 && base.is_some() {
        return MergeResult::Clean(raw.output);
    }
    let conflict = match git_merge_file(local, base, incoming, 7, Style::Merge) {
        Ok(r) => r.output,
        Err(e) => return MergeResult::Failed(e),
    };
    let diff3 = match git_merge_file(local, base, incoming, 7, Style::Diff3) {
        Ok(r) => r.output,
        Err(e) => return MergeResult::Failed(e),
    };
    MergeResult::Conflicted(NewConflict {
        two_way: base.is_none(),
        marker_size: n,
        local: local.to_vec(),
        base: base.map(<[u8]>::to_vec),
        incoming: incoming.to_vec(),
        merged: raw.output,
        conflict,
        diff3,
    })
}

/// The §3.1 outcome table for a pair whose evidence (if any) has passed the gate.
fn decide(pair: &mut Pair, faults: &Faults<'_>, eff: Option<(&Entry, Via)>) {
    let l0 = pair.l0.clone();
    let p0 = pair.p0.clone();

    // Resolution completion: a validated merge resolution whose pristine was not yet copied.
    if let (Some((entry, Via::Obligation)), Some(i), Some(arts)) =
        (eff, &pair.incoming, &pair.old_arts)
        && let Obligation::Merge { two_way, .. } = &entry.obligation
        && arts.incoming == *i
        && p0.bytes() != Some(i.as_slice())
    {
        let base_ok = if *two_way {
            p0.is_absent()
        } else {
            p0.bytes() == arts.base.as_deref()
        };
        if base_ok {
            pair.outcome = Outcome::Adopted;
            pair.pristine_op = Some(TreeOp::Write(i.clone()));
            return;
        }
    }

    let Some(i) = pair.incoming.clone() else {
        // Upstream removed (file in the pristine tree only).
        match (&p0, &l0) {
            (Node::File(_), Node::Absent) => {
                pair.outcome = Outcome::Removed;
                pair.pristine_op = Some(TreeOp::Delete);
            }
            (Node::File(p), Node::File(l)) if p == l => {
                pair.outcome = Outcome::Removed;
                pair.live_op = Some(TreeOp::Delete);
                pair.pristine_op = Some(TreeOp::Delete);
            }
            (Node::File(_), Node::File(_)) => {
                pair.outcome = Outcome::Released;
                pair.pristine_op = Some(TreeOp::Delete);
            }
            (Node::Absent, _) => pair.outcome = Outcome::Current,
        }
        return;
    };

    match (&p0, &l0) {
        (Node::File(p), l) if *p == i => {
            if l.is_absent() {
                pair.outcome = Outcome::Adopted;
                pair.live_op = Some(TreeOp::Write(i));
            } else {
                pair.outcome = Outcome::Current;
            }
        }
        (Node::File(p), l) => match l {
            Node::Absent => {
                pair.outcome = Outcome::Adopted;
                pair.live_op = Some(TreeOp::Write(i.clone()));
                pair.pristine_op = Some(TreeOp::Write(i));
            }
            Node::File(l) if l == p => {
                pair.outcome = Outcome::Adopted;
                pair.live_op = Some(TreeOp::Write(i.clone()));
                pair.pristine_op = Some(TreeOp::Write(i));
            }
            Node::File(l) => {
                if Faults::hits(&faults.fail_merge, &pair.skill, &pair.file) {
                    pair.block(BlockKind::MergeFailed, "merge tool failed (test fault)");
                    return;
                }
                match three_way(l, Some(p), &i) {
                    MergeResult::Clean(merged) => {
                        pair.outcome = Outcome::Merged;
                        pair.live_op = Some(TreeOp::Write(merged));
                        pair.pristine_op = Some(TreeOp::Write(i));
                    }
                    MergeResult::Conflicted(c) => {
                        pair.outcome = Outcome::Conflicted;
                        pair.new_conflict = Some(c);
                    }
                    MergeResult::Failed(e) => pair.block(BlockKind::MergeFailed, e),
                }
            }
        },
        (Node::Absent, Node::Absent) => {
            pair.outcome = Outcome::Installed;
            pair.live_op = Some(TreeOp::Write(i.clone()));
            pair.pristine_op = Some(TreeOp::Write(i));
        }
        (Node::Absent, Node::File(l)) if *l == i => {
            pair.outcome = Outcome::Adopted;
            pair.pristine_op = Some(TreeOp::Write(i));
        }
        (Node::Absent, Node::File(l)) => {
            if Faults::hits(&faults.fail_merge, &pair.skill, &pair.file) {
                pair.block(BlockKind::MergeFailed, "merge tool failed (test fault)");
                return;
            }
            match three_way(l, None, &i) {
                MergeResult::Conflicted(c) => {
                    pair.outcome = Outcome::Conflicted;
                    pair.new_conflict = Some(c);
                }
                MergeResult::Clean(_) => unreachable!("two-way merges always conflict"),
                MergeResult::Failed(e) => pair.block(BlockKind::MergeFailed, e),
            }
        }
    }
}

/// Phase B gate (rules B2–B7 in runtime.md; B1 path faults are handled by the caller) for a pair
/// with an old entry. Sets the pair's outcome and evidence class; B6 continues into the outcome
/// table.
fn gate(
    pair: &mut Pair,
    store: EvidenceStore,
    state_root: &Path,
    faults: &Faults<'_>,
    in_run: bool,
) {
    let old = pair.old.clone().expect("gated pair has an entry");

    // B2. Artifacts.
    let arts = match validate_artifacts(store, state_root, &old) {
        Ok(arts) => arts,
        Err(failures) => {
            let listed = failures
                .iter()
                .map(|(p, e)| format!("{}: {e}", p.display()))
                .collect::<Vec<_>>()
                .join("; ");
            pair.block(
                BlockKind::EvidenceCorrupt,
                format!("merge evidence missing/corrupt: {listed}"),
            );
            pair.conflict_paths = conflict_paths_of(&old);
            pair.class = Some(Class::X);
            return;
        }
    };
    pair.old_arts = Some(arts.clone());

    // B3. Outside the run, live present.
    if !in_run && !pair.l0.is_absent() {
        match validate(&old, &arts, &pair.l0) {
            Ok(via) => {
                pair.outcome = Outcome::Current;
                pair.class = Some(Class::N {
                    keep: eff_entry(&old, via),
                });
            }
            Err(fail) => {
                pair.block(BlockKind::UnresolvedEvidence, fail.describe());
                pair.conflict_paths = conflict_paths_of(&old);
                pair.class = Some(Class::X);
            }
        }
        return;
    }

    // B4. Removal: upstream no longer ships the file and live is gone.
    if pair.incoming.is_none() && pair.l0.is_absent() {
        if pair.distributed && !pair.p0.is_absent() {
            pair.outcome = Outcome::Removed;
            pair.pristine_op = Some(TreeOp::Delete);
            pair.class = Some(Class::P {
                keep: old.clone(),
                intended: Node::Absent,
            });
        } else {
            pair.outcome = Outcome::Current;
            pair.class = Some(Class::N { keep: old.clone() });
        }
        return;
    }

    // B5 (D7), checked before validation: an unresolved conflict stays `conflicted`.
    if is_unresolved(&old, &arts, &pair.l0, &pair.p0) {
        pair.conflict_paths = conflict_paths_of(&old);
        pair.class = Some(Class::X);
        pair.outcome = Outcome::Conflicted;
        pair.reason = Some("unresolved conflict; resolve it from `conflict`".to_string());
        return;
    }

    match validate(&old, &arts, &pair.l0) {
        // B6.
        Ok(via) => {
            let eff = eff_entry(&old, via);
            decide(pair, faults, Some((&old, via)));
            pair.class = Some(match pair.outcome {
                Outcome::Blocked => Class::X,
                Outcome::Conflicted => Class::X, // replaced in phase C (class C)
                _ if pair.live_op.is_some() => match &pair.live_op {
                    Some(TreeOp::Delete) => Class::R { keep: eff },
                    _ => Class::X, // finalized to class L in phase C
                },
                _ if pair.pristine_op.is_some() => Class::P {
                    keep: eff,
                    intended: match &pair.pristine_op {
                        Some(TreeOp::Write(b)) => Node::File(b.clone()),
                        _ => Node::Absent,
                    },
                },
                _ => Class::N { keep: eff },
            });
        }
        // B7.
        Err(fail) => {
            pair.block(BlockKind::UnresolvedEvidence, fail.describe());
            pair.conflict_paths = conflict_paths_of(&old);
            pair.class = Some(Class::X);
        }
    }
}

fn op_fault_to_block(pair: &mut Pair, fault: &PathFault, live_landed: bool) {
    let mut reason = fault.to_string();
    if live_landed {
        reason.push_str(" (live already updated; rerun `ab skills upgrade`)");
    }
    let kind = BlockKind::of_fault(fault);
    pair.outcome = Outcome::Blocked;
    pair.kind = Some(kind);
    pair.reason = Some(reason);
}

fn rel_artifact(run_dir: &Path, skill: &str, file: &str, ext: &str) -> PathBuf {
    let mut p = run_dir.join(skill);
    for part in file.split('/') {
        p.push(part);
    }
    let name = format!(
        "{}.{ext}",
        p.file_name().and_then(|n| n.to_str()).unwrap_or("file")
    );
    p.set_file_name(name);
    p
}

fn write_artifact(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    fs::write(path, bytes).with_context(|| format!("failed to write {}", path.display()))
}

fn count_outcomes(outcomes: impl IntoIterator<Item = Outcome>) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for outcome in outcomes {
        *counts.entry(outcome.as_str().to_string()).or_insert(0) += 1;
    }
    counts
}

fn file_reports(root: &Path, pairs: &[Pair]) -> Vec<FileReport> {
    pairs
        .iter()
        .map(|p| FileReport {
            skill: p.skill.clone(),
            file: p.file.clone(),
            outcome: p.outcome,
            kind: p.kind,
            reason: p.reason.clone(),
            live_path: skill_fs::display_path(root, &p.live_rel),
            pristine_path: skill_fs::display_path(root, &p.pristine_rel),
            conflict: p.conflict_paths.clone(),
            evidence: p.evidence,
            evidence_run: p.evidence_run.clone(),
            evidence_supersedes: p.evidence_supersedes.clone(),
        })
        .collect()
}

fn write_report(report: &UpgradeReport, warnings: &mut Vec<String>) {
    match serde_json::to_vec_pretty(report) {
        Ok(mut bytes) => {
            bytes.push(b'\n');
            if let Err(e) = fs::write(&report.report_path, bytes) {
                warnings.push(format!(
                    "could not write {}: {e}",
                    report.report_path.display()
                ));
            }
        }
        Err(e) => warnings.push(format!("could not serialize the report: {e}")),
    }
}

/// Whether a run applies the upgrade or only plans it (`ab skills upgrade --plan`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunMode {
    Apply,
    Plan,
}

impl RunMode {
    fn refusal(self) -> &'static str {
        match self {
            RunMode::Apply => "refusing to upgrade skills",
            RunMode::Plan => "refusing to plan the skill upgrade",
        }
    }
}

/// Phases A and B of a run: the refusal checks, the fail-closed evidence load, and every pair
/// probed, gated and decided. Writes nothing under [`RunMode::Plan`]; under [`RunMode::Apply`]
/// it may prune shared records for removed roots.
struct Decided {
    root: PathBuf,
    state_root: PathBuf,
    store: EvidenceStore,
    skills_dir: PathBuf,
    old_record: Option<Record>,
    pairs: Vec<Pair>,
    warnings: Vec<String>,
}

fn decide_run(
    tree: &SkillTree,
    dist: &SkillDistribution,
    state_root: &Path,
    faults: &Faults<'_>,
    mode: RunMode,
) -> Result<Decided> {
    let root = canonical(tree.root(), "root")?;
    let state_root = canonical(state_root, "state root")?;
    let store = EvidenceStore::of(tree.kind());
    let live_root = tree.live_rel();
    let pristine_root = tree.pristine_rel();
    let skills_dir = skill_fs::display_path(&root, live_root);

    // ---- A. Refusal checks ----
    for parent in parent_dirs(tree) {
        if let Err(fault) = skill_fs::probe_dir(&root, &parent) {
            bail!(
                "{}: {fault}; Autobuild never reads or writes skills through symlinks",
                mode.refusal()
            );
        }
    }
    let pending = load_all(store, &state_root, &root).map_err(|f| {
        anyhow::anyhow!(
            "{}: {f}; repair or remove it (see docs/design/runtime.md, \"Skill upgrades\")",
            mode.refusal()
        )
    })?;
    let mut warnings = Vec::new();
    // Shared build worktrees come and go, so their records are pruned once the worktree is gone.
    // Personal records are always rooted at the main checkout; one for another root means the
    // checkout moved, and only the operator may decide to drop it. A plan never prunes.
    if mode == RunMode::Apply && tree.kind() == LayoutKind::Shared {
        for other in &pending.others {
            if matches!(fs::symlink_metadata(&other.record.root), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
                && let Err(e) = fs::remove_file(&other.path)
            {
                warnings.push(format!(
                    "could not prune merge evidence for removed root {}: {e}",
                    other.record.root.display()
                ));
            }
        }
    }
    let old_record = pending.mine.map(|l| l.record);

    // ---- Build pairs ----
    let mut pairs: Vec<Pair> = Vec::new();
    let mut role_faults: BTreeMap<String, PathFault> = BTreeMap::new();
    let mut in_run: BTreeSet<(String, String)> = BTreeSet::new();
    let new_pair = |skill: &str, file: &str, distributed: bool, incoming: Option<Vec<u8>>| Pair {
        skill: skill.to_string(),
        file: file.to_string(),
        live_rel: format!("{live_root}/{skill}/{file}"),
        pristine_rel: format!("{pristine_root}/{skill}/{file}"),
        distributed,
        incoming,
        l0: Node::Absent,
        p0: Node::Absent,
        old: None,
        old_arts: None,
        outcome: Outcome::Current,
        kind: None,
        reason: None,
        live_op: None,
        pristine_op: None,
        new_conflict: None,
        conflict_paths: None,
        class: None,
        live_landed: false,
        live_failed: false,
        evidence: None,
        evidence_run: None,
        evidence_supersedes: None,
    };
    for skill in dist.skills() {
        let files = dist.files(skill).expect("distributed skill");
        let mut set: BTreeSet<String> = files.keys().cloned().collect();
        match skill_fs::walk_files(&root, &format!("{pristine_root}/{skill}")) {
            Ok(found) => set.extend(found.into_iter().map(|(rel, _)| rel)),
            Err(fault) => {
                role_faults.insert(skill.to_string(), fault);
            }
        }
        for file in set {
            in_run.insert((skill.to_string(), file.clone()));
            pairs.push(new_pair(skill, &file, true, files.get(&file).cloned()));
        }
    }
    if let Some(record) = &old_record {
        for entry in &record.entries {
            match pairs
                .iter_mut()
                .find(|p| p.skill == entry.skill && p.file == entry.file)
            {
                Some(pair) => pair.old = Some(entry.clone()),
                None => {
                    let distributed = dist.contains_skill(&entry.skill);
                    let mut pair = new_pair(&entry.skill, &entry.file, distributed, None);
                    pair.old = Some(entry.clone());
                    pairs.push(pair);
                }
            }
        }
    }

    // ---- B. Probe and gate (read-only) ----
    for pair in &mut pairs {
        let in_run_set = in_run.contains(&(pair.skill.clone(), pair.file.clone()));
        // B1. Path faults.
        let mut fault = None;
        if pair.distributed
            && let Some(f) = role_faults.get(&pair.skill)
        {
            fault = Some(f.clone());
        }
        if fault.is_none() {
            match skill_fs::probe(&root, &pair.live_rel) {
                Ok(node) => pair.l0 = node,
                Err(f) => fault = Some(f),
            }
        }
        if fault.is_none() && pair.distributed {
            match skill_fs::probe(&root, &pair.pristine_rel) {
                Ok(node) => pair.p0 = node,
                Err(f) => fault = Some(f),
            }
        }
        if let Some(fault) = fault {
            pair.block(BlockKind::of_fault(&fault), fault.to_string());
            if let Some(old) = &pair.old {
                pair.conflict_paths = conflict_paths_of(old);
                pair.class = Some(Class::X);
            }
            continue;
        }
        if pair.old.is_some() {
            gate(pair, store, &state_root, faults, in_run_set);
        } else {
            decide(pair, faults, None);
        }
    }

    Ok(Decided {
        root,
        state_root,
        store,
        skills_dir,
        old_record,
        pairs,
        warnings,
    })
}

pub(crate) fn upgrade_with(
    tree: &SkillTree,
    dist: &SkillDistribution,
    state_root: &Path,
    faults: &mut Faults<'_>,
) -> Result<UpgradeReport> {
    let Decided {
        root,
        state_root,
        store,
        skills_dir,
        old_record,
        mut pairs,
        mut warnings,
    } = decide_run(tree, dist, state_root, faults, RunMode::Apply)?;
    let live_root = tree.live_rel();
    let pristine_root = tree.pristine_rel();

    // ---- C. Artifacts ----
    let run_id = new_id("sku");
    let art_root = store.artifacts_dir(&state_root);
    fs::create_dir_all(&art_root)
        .with_context(|| format!("failed to create {}", art_root.display()))?;
    let run_dir = art_root.join(&run_id);
    fs::create_dir(&run_dir).with_context(|| format!("failed to create {}", run_dir.display()))?;
    let report_path = run_dir.join("report.json");

    for pair in &mut pairs {
        if let Some(c) = pair.new_conflict.clone() {
            let path = |ext: &str| rel_artifact(&run_dir, &pair.skill, &pair.file, ext);
            let (local, base, incoming, conflict, diff3, merged) = (
                path("local"),
                path("base"),
                path("incoming"),
                path("conflict"),
                path("diff3"),
                path("merged"),
            );
            write_artifact(&local, &c.local)?;
            if let Some(b) = &c.base {
                write_artifact(&base, b)?;
            }
            write_artifact(&incoming, &c.incoming)?;
            write_artifact(&conflict, &c.conflict)?;
            write_artifact(&diff3, &c.diff3)?;
            write_artifact(&merged, &c.merged)?;
            let e2 = Entry {
                skill: pair.skill.clone(),
                file: pair.file.clone(),
                obligation: Obligation::Merge {
                    run_id: run_id.clone(),
                    two_way: c.two_way,
                    marker_size: c.marker_size,
                    local: local.clone(),
                    base: c.base.as_ref().map(|_| base.clone()),
                    incoming: incoming.clone(),
                    merged: merged.clone(),
                    conflict: conflict.clone(),
                },
                pending_write: None,
                supersedes: None,
            };
            pair.conflict_paths = conflict_paths_of(&e2);
            pair.class = Some(match &pair.old {
                Some(old) => {
                    let supersedes = old.obligation.run_id().to_string();
                    Class::C {
                        e2: Entry {
                            supersedes: Some(supersedes.clone()),
                            ..e2
                        },
                        supersedes,
                    }
                }
                None => Class::New { e2 },
            });
        } else if pair.old.is_some()
            && let Some(TreeOp::Write(written)) = pair.live_op.clone()
            && matches!(pair.class, Some(Class::X))
            && pair.outcome != Outcome::Blocked
            && pair.outcome != Outcome::Conflicted
        {
            // Class L: a live write while carrying evidence that passed the gate.
            let incoming = pair
                .incoming
                .clone()
                .expect("live writes only happen when incoming is present");
            let wpath = rel_artifact(&run_dir, &pair.skill, &pair.file, "written");
            let ipath = rel_artifact(&run_dir, &pair.skill, &pair.file, "incoming");
            write_artifact(&wpath, &written)?;
            write_artifact(&ipath, &incoming)?;
            let old = pair.old.as_ref().unwrap();
            let via = validate(old, pair.old_arts.as_ref().unwrap(), &pair.l0)
                .expect("class L passed the gate");
            pair.class = Some(Class::L {
                eff: eff_entry(old, via),
                w: PendingWrite {
                    run_id: run_id.clone(),
                    written: wpath,
                    incoming: ipath,
                },
                written,
                incoming,
            });
        }
    }
    if faults.stop_after == Some(Stop::ArtifactsWritten) {
        return Err(Stopped.into());
    }
    // R3: every new conflict entry's artifacts must validate before it enters a record.
    for pair in &pairs {
        if let Some(Class::C { e2, .. } | Class::New { e2 }) = &pair.class
            && let Err(failures) = validate_artifacts(store, &state_root, e2)
        {
            bail!(
                "conflict artifacts for {}/{} failed validation: {:?}",
                pair.skill,
                pair.file,
                failures
            );
        }
    }

    // ---- D. Prospective record ----
    let has_new = pairs
        .iter()
        .any(|p| matches!(p.class, Some(Class::New { .. })));
    let record_id = old_record
        .as_ref()
        .map(|r| r.record_id.clone())
        .unwrap_or_else(|| new_id("skp"));
    let prospective_entries: Vec<Entry> = pairs
        .iter()
        .filter_map(|p| {
            Some(match p.class.as_ref()? {
                Class::X => p.old.clone().expect("class X carries an entry"),
                Class::N { keep } | Class::P { keep, .. } | Class::R { keep } => keep.clone(),
                Class::L { eff, w, .. } => Entry {
                    pending_write: Some(w.clone()),
                    ..eff.clone()
                },
                Class::C { e2, .. } | Class::New { e2 } => e2.clone(),
            })
        })
        .collect();
    // The entries on disk after phase D (an unchanged record is not rewritten).
    let mut on_disk: Option<Vec<Entry>> = old_record.as_ref().map(|r| r.entries.clone());
    if (old_record.is_some() || has_new) && on_disk.as_ref() != Some(&prospective_entries) {
        let record = Record {
            version: 1,
            record_id: record_id.clone(),
            root: root.clone(),
            updated_run: run_id.clone(),
            entries: prospective_entries.clone(),
        };
        on_disk = Some(prospective_entries);
        if let Err(e) = write_record(store, &state_root, &record) {
            for pair in &mut pairs {
                pair.block(BlockKind::IoError, "evidence record not written");
            }
            let files = file_reports(&root, &pairs);
            let report = UpgradeReport {
                ok: false,
                layout: tree.kind(),
                skills_dir: skills_dir.clone(),
                root: root.clone(),
                state_root: state_root.clone(),
                run_id: run_id.clone(),
                report_path: report_path.clone(),
                counts: count_outcomes(files.iter().map(|f| f.outcome)),
                files,
                warnings: warnings.clone(),
            };
            write_report(&report, &mut warnings);
            bail!(
                "failed to write the merge evidence record under {}: {e}; no skill files were changed",
                store.pending_dir(&state_root).display()
            );
        }
    }
    if faults.stop_after == Some(Stop::ProspectiveRecord) {
        return Err(Stopped.into());
    }

    // ---- E. Apply (live first, then pristine) ----
    for pair in &mut pairs {
        if pair.outcome == Outcome::Blocked || pair.outcome == Outcome::Conflicted {
            continue;
        }
        if let Some(op) = pair.live_op.clone() {
            if let Some(hook) = faults.before_live_write.as_mut() {
                hook(&skill_fs::display_path(&root, &pair.live_rel));
            }
            let result = match &op {
                TreeOp::Write(bytes) => {
                    skill_fs::write_file(&root, &pair.live_rel, bytes, Expect::from_node(&pair.l0))
                }
                TreeOp::Delete => skill_fs::remove_file(
                    &root,
                    &pair.live_rel,
                    Expect::from_node(&pair.l0),
                    live_root,
                ),
            };
            if let Err(fault) = result {
                pair.live_failed = true;
                op_fault_to_block(pair, &fault, false);
                continue;
            }
            pair.live_landed = true;
            if faults.stop_after
                == Some(Stop::LiveWrite {
                    skill: pair.skill.clone(),
                    file: pair.file.clone(),
                })
            {
                return Err(Stopped.into());
            }
        }
        if let Some(op) = pair.pristine_op.clone() {
            let result = if Faults::hits(&faults.fail_pristine_write, &pair.skill, &pair.file) {
                Err(PathFault::Io {
                    path: pair.pristine_rel.clone(),
                    err: "simulated write failure".to_string(),
                })
            } else {
                match &op {
                    TreeOp::Write(bytes) => skill_fs::write_file(
                        &root,
                        &pair.pristine_rel,
                        bytes,
                        Expect::from_node(&pair.p0),
                    ),
                    TreeOp::Delete => skill_fs::remove_file(
                        &root,
                        &pair.pristine_rel,
                        Expect::from_node(&pair.p0),
                        &pristine_root,
                    ),
                }
            };
            if let Err(fault) = result {
                let landed = pair.live_landed;
                op_fault_to_block(pair, &fault, landed);
            }
        }
    }
    if faults.stop_after == Some(Stop::Applied) {
        return Err(Stopped.into());
    }

    // ---- F. Final record ----
    if let Some(hook) = faults.before_final.as_mut() {
        hook(&root);
    }
    let mut final_entries = Vec::new();
    for pair in &mut pairs {
        let Some(class) = pair.class.clone() else {
            continue;
        };
        let lf = skill_fs::probe(&root, &pair.live_rel).ok();
        let pf = if pair.distributed {
            skill_fs::probe(&root, &pair.pristine_rel).ok()
        } else {
            Some(Node::Absent)
        };
        let live_same = lf.as_ref() == Some(&pair.l0);
        let mut changed_warning = false;
        let kept: Option<(Entry, EvidenceStatus)> = match class {
            Class::X => Some((pair.old.clone().unwrap(), EvidenceStatus::Carried)),
            Class::N { keep } => {
                if live_same {
                    None
                } else {
                    changed_warning = true;
                    Some((keep, EvidenceStatus::Carried))
                }
            }
            Class::P { keep, intended } => {
                if live_same && pf.as_ref() == Some(&intended) {
                    None
                } else {
                    if !live_same {
                        changed_warning = true;
                    }
                    Some((keep, EvidenceStatus::Carried))
                }
            }
            Class::R { keep } => {
                if lf == Some(Node::Absent) && pf == Some(Node::Absent) {
                    None
                } else {
                    Some((keep, EvidenceStatus::Carried))
                }
            }
            Class::L {
                eff,
                w,
                written,
                incoming,
            } => {
                if pair.live_failed {
                    Some((pair.old.clone().unwrap(), EvidenceStatus::Carried))
                } else if lf.as_ref().and_then(Node::bytes) == Some(written.as_slice()) {
                    if pf.as_ref().and_then(Node::bytes) == Some(incoming.as_slice()) {
                        None
                    } else {
                        Some((
                            Entry {
                                obligation: Obligation::Exact {
                                    run_id: w.run_id.clone(),
                                    written: w.written.clone(),
                                    incoming: w.incoming.clone(),
                                },
                                pending_write: None,
                                supersedes: None,
                                ..eff
                            },
                            EvidenceStatus::CarriedExact,
                        ))
                    }
                } else if live_same {
                    Some((eff, EvidenceStatus::Carried))
                } else {
                    changed_warning = true;
                    Some((
                        Entry {
                            pending_write: Some(w),
                            ..eff
                        },
                        EvidenceStatus::CarriedPending,
                    ))
                }
            }
            Class::C { e2, supersedes } => {
                if !live_same {
                    warnings.push(format!(
                        "{}/{}: live changed during run; the conflict artifacts were computed from the bytes read at decision time",
                        pair.skill, pair.file
                    ));
                }
                pair.evidence_supersedes = Some(supersedes);
                Some((e2, EvidenceStatus::Superseded))
            }
            Class::New { e2 } => Some((e2, EvidenceStatus::Recorded)),
        };
        if changed_warning {
            warnings.push(format!(
                "{}/{}: live changed during run; merge evidence carried",
                pair.skill, pair.file
            ));
        }
        match kept {
            None => {
                pair.evidence = Some(EvidenceStatus::Retired);
                pair.evidence_run = pair.old.as_ref().map(|o| o.obligation.run_id().to_string());
            }
            Some((entry, status)) => {
                pair.evidence = Some(status);
                pair.evidence_run = Some(entry.obligation.run_id().to_string());
                final_entries.push(entry);
            }
        }
    }

    let mut final_failed = false;
    // The fault seam fails F even when the record would be unchanged.
    if on_disk.is_some() && (faults.fail_final_record || on_disk.as_ref() != Some(&final_entries)) {
        let result = if faults.fail_final_record {
            Err(std::io::Error::other("simulated final record failure"))
        } else if final_entries.is_empty() {
            delete_record(store, &state_root, &record_id)
        } else {
            write_record(
                store,
                &state_root,
                &Record {
                    version: 1,
                    record_id: record_id.clone(),
                    root: root.clone(),
                    updated_run: run_id.clone(),
                    entries: final_entries,
                },
            )
        };
        if let Err(e) = result {
            final_failed = true;
            warnings.push(format!(
                "could not update the merge evidence record ({e}); the record written before applying changes remains valid; rerun `ab skills upgrade`"
            ));
        }
    }

    let files = file_reports(&root, &pairs);
    let ok = !final_failed
        && !files
            .iter()
            .any(|f| matches!(f.outcome, Outcome::Conflicted | Outcome::Blocked));
    let mut report = UpgradeReport {
        ok,
        layout: tree.kind(),
        skills_dir,
        root,
        state_root,
        run_id,
        report_path,
        counts: count_outcomes(files.iter().map(|f| f.outcome)),
        files,
        warnings: Vec::new(),
    };
    report.warnings = warnings.clone();
    let mut extra = Vec::new();
    write_report(&report, &mut extra);
    report.warnings.extend(extra);
    Ok(report)
}

// ---------------------------------------------------------------------------------------------
// Check
// ---------------------------------------------------------------------------------------------

fn fault_violation(fault: &PathFault) -> Violation {
    Violation {
        path: fault.path().to_string(),
        rule: if fault.is_unsafe_path() {
            "unsafe_path"
        } else {
            "io_error"
        },
        problem: fault.to_string(),
    }
}

fn is_marker_line(line: &[u8]) -> bool {
    b"<|>".iter().any(|&c| {
        line.len() >= 7
            && line[..7].iter().all(|&b| b == c)
            && matches!(line.get(7), None | Some(b' ') | Some(b'\n') | Some(b'\r'))
    })
}

/// The frontmatter `name:` of a `SKILL.md`, or `None` if the frontmatter is missing/unclosed.
fn frontmatter_name(bytes: &[u8]) -> Result<Option<String>, &'static str> {
    let text = String::from_utf8_lossy(bytes);
    let mut lines = text.lines();
    if lines.next().map(str::trim_end) != Some("---") {
        return Err("does not open with `---` frontmatter");
    }
    let mut name = None;
    for line in lines {
        if line.trim_end() == "---" {
            return Ok(name);
        }
        if name.is_none()
            && let Some(value) = line.strip_prefix("name:")
        {
            name = Some(value.trim().trim_matches(['"', '\'']).to_string());
        }
    }
    Err("frontmatter is not closed with `---`")
}

/// Check rule 3: the baseline files under `base_dir` (`found`) equal the distributed `files`.
fn baseline_violations(
    base_dir: &str,
    files: &BTreeMap<String, Vec<u8>>,
    found: &[(String, Vec<u8>)],
) -> Vec<Violation> {
    let mut violations = Vec::new();
    let found: BTreeMap<&str, &[u8]> = found
        .iter()
        .map(|(rel, b)| (rel.as_str(), b.as_slice()))
        .collect();
    for (rel, bytes) in files {
        let path = format!("{base_dir}/{rel}");
        match found.get(rel.as_str()) {
            None => violations.push(Violation {
                path,
                rule: "baseline",
                problem: "missing baseline".to_string(),
            }),
            Some(b) if *b != bytes.as_slice() => violations.push(Violation {
                path,
                rule: "baseline",
                problem: "differs from embedded default".to_string(),
            }),
            Some(_) => {}
        }
    }
    for rel in found.keys() {
        if !files.contains_key(*rel) {
            violations.push(Violation {
                path: format!("{base_dir}/{rel}"),
                rule: "baseline",
                problem: "extra file".to_string(),
            });
        }
    }
    violations
}

/// How a distributed skill's pristine baseline differs from the distribution
/// ([`pending_upgrade`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DriftKind {
    /// No baseline file exists for the role (e.g. skills vendored before ADR 017).
    NoBaseline,
    /// The baseline differs from the distribution (changed, missing or extra files).
    Differs,
}

impl DriftKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoBaseline => "no_baseline",
            Self::Differs => "differs",
        }
    }

    /// Prose label for notices and ticket bodies.
    pub fn label(self) -> &'static str {
        match self {
            Self::NoBaseline => "no baseline",
            Self::Differs => "baseline differs",
        }
    }
}

/// A distributed skill whose baseline does not match the distribution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RoleDrift {
    /// `ab-<name>` (a role or a non-role skill such as `ab-guide`).
    pub skill: String,
    pub kind: DriftKind,
}

impl RoleDrift {
    /// The skill name without the `ab-` prefix (e.g. `coder`, `guide`).
    pub fn role(&self) -> &str {
        self.skill.strip_prefix("ab-").unwrap_or(&self.skill)
    }
}

/// Read-only skill-upgrade detection (ADR 017 §4.1): the distributed skills whose pristine
/// baseline under `root` differs from `dist` (check rule 3). An empty result means current.
///
/// Two passes, so the result never depends on distribution order:
///
/// 1. Probe the shared directories and the live and baseline directories of **every**
///    distributed skill. Any fault is an `Err`.
/// 2. Decide per skill. A skill present in either tree is compared as usual (fail-closed walks of
///    both trees). A skill absent from both trees is [`DriftKind::NoBaseline`] when some other
///    distributed skill is present (a skill newly added to the distribution, e.g. `ab-guide`
///    in a repository that vendored only the roles), and skipped otherwise, so a repository that
///    never vendored skills is never flagged.
///
/// - [`DriftKind::NoBaseline`] when the skill has no baseline file at all; anything else
///   (changed, partly missing, extra) is [`DriftKind::Differs`].
/// - Fails closed: any [`PathFault`] (a symlinked tree parent such as `.agents` or `.autobuild`,
///   the live tree, `.ab-pristine`, a skill directory, nested directory or leaf, or an I/O error)
///   is an `Err`, never "current".
pub fn pending_upgrade(tree: &SkillTree, dist: &SkillDistribution) -> Result<Vec<RoleDrift>> {
    let root = canonical(tree.root(), "root")?;
    let live_root = tree.live_rel();
    let pristine_root = tree.pristine_rel();
    let fault = |fault: PathFault| anyhow::anyhow!("{fault}");
    for parent in parent_dirs(tree) {
        skill_fs::probe_dir(&root, &parent).map_err(fault)?;
    }

    // Pass 1: probe every distributed skill's live and baseline directories.
    let mut present = Vec::new();
    for skill in dist.skills() {
        let live_state =
            skill_fs::probe_dir(&root, &format!("{live_root}/{skill}")).map_err(fault)?;
        let base_state =
            skill_fs::probe_dir(&root, &format!("{pristine_root}/{skill}")).map_err(fault)?;
        present.push((
            skill,
            live_state != DirNode::Absent || base_state != DirNode::Absent,
        ));
    }
    let any_present = present.iter().any(|(_, p)| *p);

    // Pass 2: decide.
    let mut drift = Vec::new();
    for (skill, is_present) in present {
        if !is_present {
            if any_present {
                drift.push(RoleDrift {
                    skill: skill.to_string(),
                    kind: DriftKind::NoBaseline,
                });
            }
            continue;
        }
        let files = dist.files(skill).expect("distributed skill");
        let live_dir = format!("{live_root}/{skill}");
        let base_dir = format!("{pristine_root}/{skill}");
        skill_fs::walk_files(&root, &live_dir).map_err(fault)?;
        let found = skill_fs::walk_files(&root, &base_dir).map_err(fault)?;
        let violations = baseline_violations(&base_dir, files, &found);
        if violations.is_empty() {
            continue;
        }
        let kind = if found.is_empty() {
            DriftKind::NoBaseline
        } else {
            DriftKind::Differs
        };
        drift.push(RoleDrift {
            skill: skill.to_string(),
            kind,
        });
    }
    Ok(drift)
}

/// Runs `ab skills upgrade --check` on `tree` (read-only). `state_root` (the main checkout)
/// enables the clean-region rule against the tree kind's retained merge evidence.
pub fn check(
    tree: &SkillTree,
    dist: &SkillDistribution,
    state_root: Option<&Path>,
) -> Result<CheckReport> {
    let root = canonical(tree.root(), "root")?;
    let live_root = tree.live_rel();
    let pristine_root = tree.pristine_rel();
    let mut violations = Vec::new();
    let mut notes = Vec::new();

    let mut tree_ok = true;
    for parent in parent_dirs(tree) {
        if let Err(fault) = skill_fs::probe_dir(&root, &parent) {
            violations.push(fault_violation(&fault));
            tree_ok = false;
            break;
        }
    }

    if tree_ok {
        for skill in dist.skills() {
            let files = dist.files(skill).expect("distributed skill");
            let live_dir = format!("{live_root}/{skill}");
            let base_dir = format!("{pristine_root}/{skill}");
            let live_state = skill_fs::probe_dir(&root, &live_dir);
            let base_state = skill_fs::probe_dir(&root, &base_dir);
            if matches!(
                (&live_state, &base_state),
                (Ok(DirNode::Absent), Ok(DirNode::Absent))
            ) {
                continue;
            }
            let mut walks = Vec::new();
            for (dir, state) in [(&live_dir, live_state), (&base_dir, base_state)] {
                match state.and_then(|_| skill_fs::walk_files(&root, dir)) {
                    Ok(found) => walks.push(Some(found)),
                    Err(fault) => {
                        violations.push(fault_violation(&fault));
                        walks.push(None);
                    }
                }
            }
            // 1. Conflict markers in either tree.
            for (dir, found) in [(&live_dir, &walks[0]), (&base_dir, &walks[1])] {
                for (rel, bytes) in found.iter().flatten() {
                    for (idx, line) in merge::split_lines(bytes).iter().enumerate() {
                        if is_marker_line(line) {
                            violations.push(Violation {
                                path: format!("{dir}/{rel}"),
                                rule: "conflict_marker",
                                problem: format!("conflict marker at line {}", idx + 1),
                            });
                        }
                    }
                }
            }
            // 2. Frontmatter name.
            if let Some(incoming) = files.get("SKILL.md")
                && let Ok(expected) = frontmatter_name(incoming)
            {
                let path = format!("{live_dir}/SKILL.md");
                match skill_fs::probe(&root, &path) {
                    Ok(Node::Absent) => violations.push(Violation {
                        path,
                        rule: "frontmatter",
                        problem: "live SKILL.md is missing".to_string(),
                    }),
                    Ok(Node::File(bytes)) => match frontmatter_name(&bytes) {
                        Err(problem) => violations.push(Violation {
                            path,
                            rule: "frontmatter",
                            problem: problem.to_string(),
                        }),
                        Ok(found) => {
                            if let Some(expected) = expected
                                && found.as_deref() != Some(expected.as_str())
                            {
                                violations.push(Violation {
                                    path,
                                    rule: "frontmatter",
                                    problem: match found {
                                        Some(found) => format!(
                                            "frontmatter name `{found}` should be `{expected}`"
                                        ),
                                        None => {
                                            format!("frontmatter is missing `name: {expected}`")
                                        }
                                    },
                                });
                            }
                        }
                    },
                    Err(fault) => violations.push(fault_violation(&fault)),
                }
            }
            // 3. Baseline equals the distribution.
            if let Some(found) = &walks[1] {
                violations.extend(baseline_violations(&base_dir, files, found));
            }
        }
    }

    // 4. Clean regions against retained evidence.
    if let Some(state_root) = state_root {
        check_clean_regions(tree, &root, dist, state_root, &mut violations, &mut notes)?;
    }

    Ok(CheckReport {
        ok: violations.is_empty(),
        layout: tree.kind(),
        skills_dir: skill_fs::display_path(&root, live_root),
        root,
        violations,
        notes,
    })
}

fn check_clean_regions(
    tree: &SkillTree,
    root: &Path,
    dist: &SkillDistribution,
    state_root: &Path,
    violations: &mut Vec<Violation>,
    notes: &mut Vec<String>,
) -> Result<()> {
    let state_root = canonical(state_root, "state root")?;
    let store = EvidenceStore::of(tree.kind());
    let pending = match load_all(store, &state_root, root) {
        Ok(p) => p,
        Err(f) => {
            violations.push(Violation {
                path: f.path.display().to_string(),
                rule: "clean_regions",
                problem: f.to_string(),
            });
            return Ok(());
        }
    };
    let Some(loaded) = pending.mine else {
        notes.push("clean_regions: no pending merge evidence".to_string());
        return Ok(());
    };
    for entry in &loaded.record.entries {
        let live_rel = format!("{}/{}/{}", tree.live_rel(), entry.skill, entry.file);
        let run = entry.obligation.run_id();
        let arts = match validate_artifacts(store, &state_root, entry) {
            Ok(arts) => arts,
            Err(failures) => {
                for (path, err) in failures {
                    violations.push(Violation {
                        path: live_rel.clone(),
                        rule: "clean_regions",
                        problem: format!(
                            "merge evidence missing/corrupt ({}): {err}",
                            path.display()
                        ),
                    });
                }
                continue;
            }
        };
        if entry.pending_write.is_some() || !entry.obligation.is_merge() {
            violations.push(Violation {
                path: live_rel.clone(),
                rule: "clean_regions",
                problem: format!("interrupted upgrade (run {run}); rerun ab skills upgrade"),
            });
        }
        if dist.file(&entry.skill, &entry.file) != Some(arts.incoming.as_slice()) {
            violations.push(Violation {
                path: live_rel.clone(),
                rule: "clean_regions",
                problem: format!(
                    "stale merge evidence (incoming changed since run {run}); rerun ab skills upgrade"
                ),
            });
        }
        let live = match skill_fs::probe(root, &live_rel) {
            Ok(node) => node,
            Err(fault) => {
                violations.push(fault_violation(&fault));
                continue;
            }
        };
        let pristine_rel = format!("{}/{}/{}", tree.pristine_rel(), entry.skill, entry.file);
        let pristine = skill_fs::probe(root, &pristine_rel).unwrap_or(Node::Absent);
        let problem = if is_unresolved(entry, &arts, &live, &pristine) {
            let conflict = conflict_paths_of(entry)
                .map(|c| c.conflict.display().to_string())
                .unwrap_or_default();
            Some(format!(
                "unresolved conflict (run {run}): resolve {conflict}"
            ))
        } else {
            match validate(entry, &arts, &live) {
                Ok(_) => None,
                Err(fail @ Failure::Clean(_)) => Some(format!(
                    "{}/{}: {}",
                    entry.skill,
                    entry.file,
                    fail.describe()
                )),
                Err(other) => Some(other.describe()),
            }
        };
        if let Some(problem) = problem {
            violations.push(Violation {
                path: live_rel.clone(),
                rule: "clean_regions",
                problem,
            });
        }
    }
    Ok(())
}
