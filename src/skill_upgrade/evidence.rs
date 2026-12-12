//! Retained merge evidence: the pending record, its fail-closed loader, artifact validation and
//! the per-entry validation `V` (ADR 017 §4.5 "unchanged clean regions"; runtime.md).
//!
//! Each layout has its own [`EvidenceStore`] under `<state_root>` (the main checkout): shared
//! records live in `.autobuild/skills-upgrade/pending/` with artifacts under
//! `.autobuild/artifacts/skills-upgrade/` (unchanged since ADR 017), personal ones in
//! `.autobuild/skills-upgrade/personal/{pending,artifacts}/` (ADR 023, #1667). One record file per
//! root and store holds exactly one entry per `(skill, file)`. A malformed, unreadable or
//! ambiguous record, or a scan error, is an [`EvidenceFault`]; it is never treated as "no
//! evidence".

use std::fmt;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::merge::{Mismatch, Pattern, parse_merged};
use crate::config::LayoutKind;
use crate::skill_fs::{self, Node, PathFault};

/// Where one layout's retained merge evidence and run artifacts live, relative to the main
/// checkout. Shared and personal records for the same root never share a directory, so neither
/// can claim (or collide with) the other's record, and the shared paths stay byte-compatible with
/// older binaries, which scan only `.autobuild/skills-upgrade/pending/*.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EvidenceStore {
    pub pending_rel: &'static str,
    pub artifacts_rel: &'static str,
}

impl EvidenceStore {
    /// The shared store (ADR 017). Run logs here are disposable once no record names them.
    pub(crate) const SHARED: Self = Self {
        pending_rel: ".autobuild/skills-upgrade/pending",
        artifacts_rel: ".autobuild/artifacts/skills-upgrade",
    };

    /// The personal store: everything under `.autobuild/skills-upgrade/personal/`, outside the
    /// disposable `.autobuild/artifacts/`.
    pub(crate) const PERSONAL: Self = Self {
        pending_rel: ".autobuild/skills-upgrade/personal/pending",
        artifacts_rel: ".autobuild/skills-upgrade/personal/artifacts",
    };

    pub(crate) fn of(kind: LayoutKind) -> Self {
        match kind {
            LayoutKind::Shared => Self::SHARED,
            LayoutKind::Personal => Self::PERSONAL,
        }
    }

    pub(crate) fn artifacts_dir(&self, state_root: &Path) -> PathBuf {
        skill_fs::display_path(state_root, self.artifacts_rel)
    }

    pub(crate) fn pending_dir(&self, state_root: &Path) -> PathBuf {
        skill_fs::display_path(state_root, self.pending_rel)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub(crate) enum Obligation {
    /// Live must match the clean-region pattern of `merged` (parsed at `marker_size`).
    Merge {
        run_id: String,
        two_way: bool,
        marker_size: usize,
        local: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base: Option<PathBuf>,
        incoming: PathBuf,
        merged: PathBuf,
        conflict: PathBuf,
    },
    /// Live must equal the bytes of `written`.
    Exact {
        run_id: String,
        written: PathBuf,
        incoming: PathBuf,
    },
}

impl Obligation {
    pub(crate) fn run_id(&self) -> &str {
        match self {
            Obligation::Merge { run_id, .. } | Obligation::Exact { run_id, .. } => run_id,
        }
    }

    pub(crate) fn is_merge(&self) -> bool {
        matches!(self, Obligation::Merge { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PendingWrite {
    pub run_id: String,
    pub written: PathBuf,
    pub incoming: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Entry {
    pub skill: String,
    pub file: String,
    pub obligation: Obligation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_write: Option<PendingWrite>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes: Option<String>,
}

impl Entry {
    /// Every artifact path the entry names, in validation order.
    fn artifact_paths(&self) -> Vec<(&'static str, &Path)> {
        let mut out: Vec<(&'static str, &Path)> = Vec::new();
        match &self.obligation {
            Obligation::Merge {
                local,
                base,
                incoming,
                merged,
                conflict,
                ..
            } => {
                out.push(("merged", merged));
                out.push(("incoming", incoming));
                if let Some(base) = base {
                    out.push(("base", base));
                }
                out.push(("local", local));
                out.push(("conflict", conflict));
            }
            Obligation::Exact {
                written, incoming, ..
            } => {
                out.push(("written", written));
                out.push(("incoming", incoming));
            }
        }
        if let Some(pw) = &self.pending_write {
            out.push(("pending_write.written", &pw.written));
            out.push(("pending_write.incoming", &pw.incoming));
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Record {
    pub version: u32,
    pub record_id: String,
    pub root: PathBuf,
    pub updated_run: String,
    pub entries: Vec<Entry>,
}

impl Record {
    #[cfg(test)]
    pub(crate) fn entry(&self, skill: &str, file: &str) -> Option<&Entry> {
        self.entries
            .iter()
            .find(|e| e.skill == skill && e.file == file)
    }
}

/// A record (or the pending directory) that cannot be trusted. Never "no evidence".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceFault {
    /// `unreadable`, `malformed` or `ambiguous`.
    pub kind: &'static str,
    pub path: PathBuf,
    pub detail: String,
}

impl fmt::Display for EvidenceFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "merge evidence {}: {}: {}",
            self.kind,
            self.path.display(),
            self.detail
        )
    }
}

impl std::error::Error for EvidenceFault {}

/// A parsed record plus where it lives.
#[derive(Debug, Clone)]
pub(crate) struct Loaded {
    pub record: Record,
    pub path: PathBuf,
}

/// All parsed records under `pending/`: this root's (if any) and the others.
#[derive(Debug, Clone, Default)]
pub(crate) struct PendingSet {
    pub mine: Option<Loaded>,
    pub others: Vec<Loaded>,
}

fn fault(kind: &'static str, path: &Path, detail: impl Into<String>) -> EvidenceFault {
    EvidenceFault {
        kind,
        path: path.to_path_buf(),
        detail: detail.into(),
    }
}

fn valid_file_rel(file: &str) -> bool {
    !file.is_empty()
        && !Path::new(file).is_absolute()
        && file
            .split('/')
            .all(|p| !p.is_empty() && p != "." && p != ".." && !p.contains('\\'))
}

fn validate_record(
    store: EvidenceStore,
    record: &Record,
    path: &Path,
    state_root: &Path,
) -> Result<(), EvidenceFault> {
    let malformed = |detail: String| fault("malformed", path, detail);
    if record.version != 1 {
        return Err(malformed(format!("unsupported version {}", record.version)));
    }
    let expected_name = format!("{}.json", record.record_id);
    if path.file_name().and_then(|n| n.to_str()) != Some(expected_name.as_str()) {
        return Err(malformed(format!(
            "file name does not match record_id `{}`",
            record.record_id
        )));
    }
    if !record.root.is_absolute() {
        return Err(malformed("root is not absolute".to_string()));
    }
    let artifacts = store.artifacts_dir(state_root);
    let mut seen = std::collections::BTreeSet::new();
    for entry in &record.entries {
        if !entry.skill.starts_with("ab-") || entry.skill.len() <= 3 || entry.skill.contains('/') {
            return Err(malformed(format!("invalid skill `{}`", entry.skill)));
        }
        if !valid_file_rel(&entry.file) {
            return Err(malformed(format!("invalid file `{}`", entry.file)));
        }
        if !seen.insert((entry.skill.clone(), entry.file.clone())) {
            return Err(malformed(format!(
                "duplicate entry for {}/{}",
                entry.skill, entry.file
            )));
        }
        if let Obligation::Merge { two_way, base, .. } = &entry.obligation
            && *two_way != base.is_none()
        {
            return Err(malformed(format!(
                "{}/{}: two_way is inconsistent with base",
                entry.skill, entry.file
            )));
        }
        for (name, artifact) in entry.artifact_paths() {
            if !skill_fs::is_contained(artifact, &artifacts) {
                return Err(malformed(format!(
                    "{}/{}: artifact `{name}` {} is not under {}",
                    entry.skill,
                    entry.file,
                    artifact.display(),
                    artifacts.display()
                )));
            }
        }
    }
    Ok(())
}

/// Reads and validates every `*.json` record in `store`'s pending directory (fail closed),
/// returning this root's record (by canonical `root`) and all others. Empty only when the pending
/// directory (or an ancestor) does not exist.
pub(crate) fn load_all(
    store: EvidenceStore,
    state_root: &Path,
    root: &Path,
) -> Result<PendingSet, EvidenceFault> {
    let dir = store.pending_dir(state_root);
    // Every component of the pending directory must be a real dir or absent.
    match skill_fs::probe_dir(state_root, store.pending_rel) {
        Ok(skill_fs::DirNode::Absent) => return Ok(PendingSet::default()),
        Ok(skill_fs::DirNode::Dir) => {}
        Err(f) => return Err(fault("unreadable", &dir, f.to_string())),
    }
    let rd = fs::read_dir(&dir).map_err(|e| fault("unreadable", &dir, e.to_string()))?;
    let mut paths = Vec::new();
    for item in rd {
        let item = item.map_err(|e| fault("unreadable", &dir, e.to_string()))?;
        let name = item.file_name();
        let Some(name) = name.to_str() else {
            return Err(fault("unreadable", &item.path(), "non-UTF-8 file name"));
        };
        if !name.ends_with(".json") {
            continue; // writer temp files (`.tmp*`) and anything else are ignored.
        }
        paths.push(name.to_string());
    }
    paths.sort();

    let mut set = PendingSet::default();
    for name in paths {
        let path = dir.join(&name);
        let rel = format!("{}/{name}", store.pending_rel);
        let bytes = match skill_fs::probe(state_root, &rel) {
            Ok(Node::File(bytes)) => bytes,
            Ok(Node::Absent) => return Err(fault("unreadable", &path, "disappeared")),
            Err(f) => return Err(fault("unreadable", &path, f.to_string())),
        };
        let record: Record =
            serde_json::from_slice(&bytes).map_err(|e| fault("malformed", &path, e.to_string()))?;
        validate_record(store, &record, &path, state_root)?;
        let loaded = Loaded { record, path };
        if loaded.record.root == root {
            if let Some(prev) = &set.mine {
                return Err(fault(
                    "ambiguous",
                    &loaded.path,
                    format!(
                        "two records for root {} ({} and {})",
                        root.display(),
                        prev.path.display(),
                        loaded.path.display()
                    ),
                ));
            }
            set.mine = Some(loaded);
        } else {
            set.others.push(loaded);
        }
    }
    Ok(set)
}

/// Atomically (re)writes `record` as `pending/<record_id>.json`.
pub(crate) fn write_record(
    store: EvidenceStore,
    state_root: &Path,
    record: &Record,
) -> std::io::Result<()> {
    let dir = store.pending_dir(state_root);
    fs::create_dir_all(&dir)?;
    let mut bytes = serde_json::to_vec_pretty(record).map_err(std::io::Error::other)?;
    bytes.push(b'\n');
    let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
    tmp.write_all(&bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(dir.join(format!("{}.json", record.record_id)))
        .map_err(|e| e.error)?;
    Ok(())
}

pub(crate) fn delete_record(
    store: EvidenceStore,
    state_root: &Path,
    record_id: &str,
) -> std::io::Result<()> {
    let path = store
        .pending_dir(state_root)
        .join(format!("{record_id}.json"));
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// An artifact path relative to `state_root` (`/`-separated), assuming it passed containment.
fn artifact_rel(state_root: &Path, path: &Path) -> Option<String> {
    let rest = path.strip_prefix(state_root).ok()?;
    let mut parts = Vec::new();
    for c in rest.components() {
        match c {
            Component::Normal(s) => parts.push(s.to_str()?.to_string()),
            _ => return None,
        }
    }
    Some(parts.join("/"))
}

/// Reads one artifact with no-follow, regular-file-only semantics.
pub(crate) fn read_artifact(
    store: EvidenceStore,
    state_root: &Path,
    path: &Path,
) -> Result<Vec<u8>, String> {
    if !skill_fs::is_contained(path, &store.artifacts_dir(state_root)) {
        return Err("not under the skills-upgrade artifact directory".to_string());
    }
    let Some(rel) = artifact_rel(state_root, path) else {
        return Err("not a valid artifact path".to_string());
    };
    match skill_fs::probe(state_root, &rel) {
        Ok(Node::File(bytes)) => Ok(bytes),
        Ok(Node::Absent) => Err("missing".to_string()),
        Err(f) => Err(match f {
            PathFault::Redirected { kind, .. } | PathFault::NotAFile { kind, .. } => {
                format!("is {kind}")
            }
            PathFault::Io { err, .. } => err,
            PathFault::Changed { .. } => "changed while being read".to_string(),
        }),
    }
}

/// The artifacts an entry's lifecycle needs, loaded and validated (`A(entry)`).
#[derive(Debug, Clone)]
pub(crate) struct Artifacts {
    pub pattern: Option<Pattern>,
    pub local: Option<Vec<u8>>,
    pub base: Option<Vec<u8>>,
    pub incoming: Vec<u8>,
    pub written: Option<Vec<u8>>,
    pub pending_written: Option<Vec<u8>>,
}

/// `A(entry)`: reads every artifact the entry names (no symlinks, regular files only) and parses
/// `merged` at its `marker_size`. Returns every failing path, not just the first.
pub(crate) fn validate_artifacts(
    store: EvidenceStore,
    state_root: &Path,
    entry: &Entry,
) -> Result<Artifacts, Vec<(PathBuf, String)>> {
    let mut failures = Vec::new();
    let mut read = |path: &Path| match read_artifact(store, state_root, path) {
        Ok(b) => Some(b),
        Err(e) => {
            failures.push((path.to_path_buf(), e));
            None
        }
    };
    let mut arts = Artifacts {
        pattern: None,
        local: None,
        base: None,
        incoming: Vec::new(),
        written: None,
        pending_written: None,
    };
    let incoming;
    let mut merged_parse: Option<(PathBuf, Vec<u8>, usize)> = None;
    match &entry.obligation {
        Obligation::Merge {
            marker_size,
            local,
            base,
            incoming: inc,
            merged,
            conflict,
            ..
        } => {
            if let Some(m) = read(merged) {
                merged_parse = Some((merged.clone(), m, *marker_size));
            }
            incoming = read(inc);
            if let Some(base) = base {
                arts.base = read(base);
            }
            arts.local = read(local);
            read(conflict);
        }
        Obligation::Exact {
            written,
            incoming: inc,
            ..
        } => {
            arts.written = read(written);
            incoming = read(inc);
        }
    }
    if let Some(pw) = &entry.pending_write {
        arts.pending_written = read(&pw.written);
        read(&pw.incoming);
    }
    if let Some((path, bytes, n)) = merged_parse {
        match parse_merged(&bytes, n, None) {
            Ok(segs) => arts.pattern = Some(Pattern::from_segments(&segs)),
            Err(e) => failures.insert(0, (path, format!("unparseable merge evidence: {e}"))),
        }
    }
    if !failures.is_empty() {
        return Err(failures);
    }
    arts.incoming = incoming.expect("incoming read succeeded");
    Ok(arts)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Via {
    Obligation,
    PendingWrite,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Failure {
    LiveMissing,
    Clean(Mismatch),
    NotWritten,
}

impl Failure {
    pub(crate) fn describe(&self) -> String {
        match self {
            Failure::LiveMissing => "live missing".to_string(),
            Failure::Clean(m) => format!(
                "clean lines {}–{} of the merge were changed",
                m.first_line, m.last_line
            ),
            Failure::NotWritten => {
                "live differs from the bytes the interrupted upgrade wrote".to_string()
            }
        }
    }
}

/// `V(entry, live)`.
pub(crate) fn validate(entry: &Entry, arts: &Artifacts, live: &Node) -> Result<Via, Failure> {
    let obligation = match (&entry.obligation, live) {
        (_, Node::Absent) => Err(Failure::LiveMissing),
        (Obligation::Merge { .. }, Node::File(bytes)) => arts
            .pattern
            .as_ref()
            .expect("merge pattern loaded")
            .matches(bytes)
            .map_err(Failure::Clean),
        (Obligation::Exact { .. }, Node::File(bytes)) => {
            if Some(bytes) == arts.written.as_ref() {
                Ok(())
            } else {
                Err(Failure::NotWritten)
            }
        }
    };
    match obligation {
        Ok(()) => Ok(Via::Obligation),
        Err(fail) => match (&arts.pending_written, live) {
            (Some(pw), Node::File(bytes)) if pw == bytes => Ok(Via::PendingWrite),
            _ => Err(fail),
        },
    }
}

/// D7: an unresolved conflict. The obligation is `merge`, there is no pending write, live is
/// byte-equal to the entry's `local`, and pristine has not been advanced to the entry's
/// `incoming` (the resolution contract's second step). A live equal to `local` can satisfy the
/// clean-region pattern (when every upstream change lies inside a hunk), so this is checked
/// before validation; otherwise a rerun would silently "resolve" the conflict as keep-local.
/// With pristine copied, live == `local` is a deliberate keep-local resolution.
pub(crate) fn is_unresolved(entry: &Entry, arts: &Artifacts, live: &Node, pristine: &Node) -> bool {
    entry.obligation.is_merge()
        && entry.pending_write.is_none()
        && matches!((live, &arts.local), (Node::File(l), Some(local)) if l == local)
        && pristine.bytes() != Some(arts.incoming.as_slice())
}
