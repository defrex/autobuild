//! The Autobuild 2.0 portable bundle: `<dir>/manifest.json` + `<dir>/tickets/<file>.md`.
//!
//! Each ticket file is TOML frontmatter between `+++` fences (snake_case canonical field names)
//! followed by the byte-exact body. The manifest is published last and is the completeness
//! marker: a `tickets/` directory without it is an interrupted export.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use super::{ImportInput, Layout, SourceTicket, list_md_files, natural_cmp, split_frontmatter};
use crate::board::{
    Ticket, validate_ticket_kind, validate_ticket_priority, validate_ticket_status,
};

pub const BUNDLE_FORMAT: &str = "autobuild-tickets";
pub const BUNDLE_VERSION: u32 = 1;
pub const MANIFEST_FILE: &str = "manifest.json";
pub const TICKETS_DIR: &str = "tickets";
const TICKETS_TMP_PREFIX: &str = "tickets.tmp-";
const MANIFEST_TMP_PREFIX: &str = "manifest.json.tmp-";

/// `manifest.json` of a 2.0 bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleManifest {
    pub format: String,
    pub version: u32,
    /// The exporter's `[tickets].source` (`local`, `github`, `linear`, `command`).
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter: Option<String>,
    /// The exporter's `base_branch`; import only sends a ticket's target branch when it differs.
    pub base_branch: String,
    pub exported_at: String,
    pub autobuild_version: String,
    /// The effective status filter of the export.
    pub statuses: Vec<String>,
    /// Number of ticket files; import refuses a bundle whose `tickets/` disagrees.
    pub ticket_count: usize,
}

/// Frontmatter of one 2.0 bundle ticket file (the body is kept separately).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleTicket {
    pub id: String,
    pub title: String,
    pub status: String,
    #[serde(default = "default_priority")]
    pub priority: String,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub assignees: Vec<String>,
    #[serde(default = "default_kind")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub blocked_by: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_url: Option<String>,
    /// Informational only; never imported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    /// Informational only; never imported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

fn default_priority() -> String {
    "normal".to_string()
}

fn default_kind() -> String {
    "work".to_string()
}

impl BundleTicket {
    fn from_ticket(t: &Ticket) -> Self {
        Self {
            id: t.id.clone(),
            title: t.title.clone(),
            status: t.status.clone(),
            priority: t.priority.clone(),
            labels: t.labels.clone(),
            assignees: t.assignees.clone(),
            kind: t.kind.clone(),
            parent_id: t.parent_id.clone(),
            blocked_by: t.blocked_by.clone(),
            target_branch: Some(t.target_branch.clone()),
            external_url: t.external_url.clone(),
            created_at: Some(t.created_at.clone()),
            updated_at: Some(t.updated_at.clone()),
        }
    }
}

/// Renders one bundle ticket file: `+++\n<toml>+++\n<body>`.
pub fn render_ticket_file(t: &Ticket) -> Result<String> {
    let mut front = toml::to_string(&BundleTicket::from_ticket(t))
        .with_context(|| format!("cannot render ticket {}", t.id))?;
    if !front.ends_with('\n') {
        front.push('\n');
    }
    Ok(format!("+++\n{front}+++\n{}", t.body))
}

/// Parses one bundle ticket file, validating its status, priority and kind.
pub fn parse_ticket_file(path: &Path, raw: &str) -> Result<(BundleTicket, String)> {
    let shown = path.display();
    let (front, body) = split_frontmatter(raw).map_err(|e| anyhow!("{shown}: {e}"))?;
    let t: BundleTicket =
        toml::from_str(front).map_err(|e| anyhow!("{shown}: invalid frontmatter: {e}"))?;
    if t.id.trim().is_empty() {
        bail!("{shown}: invalid frontmatter: `id` must not be empty");
    }
    if t.title.trim().is_empty() {
        bail!("{shown}: invalid frontmatter: `title` must not be empty");
    }
    validate_ticket_status(&t.status).map_err(|e| anyhow!("{shown}: {e}"))?;
    validate_ticket_priority(&t.priority).map_err(|e| anyhow!("{shown}: {e}"))?;
    validate_ticket_kind(&t.kind).map_err(|e| anyhow!("{shown}: {e}"))?;
    Ok((t, body.to_string()))
}

/// The file stem for a ticket id: a leading `#` stripped, `/` and `#` replaced by `-`, any other
/// character outside `[A-Za-z0-9._-]` replaced by `_`. The real id lives in the frontmatter.
pub fn bundle_file_name(id: &str) -> String {
    let stripped = id.strip_prefix('#').unwrap_or(id);
    let mut name: String = stripped
        .chars()
        .map(|c| match c {
            '/' | '#' => '-',
            c if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') => c,
            _ => '_',
        })
        .collect();
    if name.is_empty() {
        name = "ticket".to_string();
    }
    if name.starts_with('.') {
        name.insert(0, '_');
    }
    name
}

/// `<stem>.md` per ticket, with `-2`, `-3`, ... on (case-insensitive) collisions.
fn unique_file_names(tickets: &[Ticket]) -> Vec<String> {
    let mut used = BTreeSet::new();
    tickets
        .iter()
        .map(|t| {
            let stem = bundle_file_name(&t.id);
            let mut candidate = format!("{stem}.md");
            let mut n = 2;
            while used.contains(&candidate.to_lowercase()) {
                candidate = format!("{stem}-{n}.md");
                n += 1;
            }
            used.insert(candidate.to_lowercase());
            candidate
        })
        .collect()
}

/// Checks an export destination before any ticket source is read: a missing or empty directory
/// is fine; a non-empty one needs `force`; anything that is not a directory is refused.
pub fn preflight_export_dir(dir: &Path, force: bool) -> Result<()> {
    let meta = match fs::metadata(dir) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", dir.display())),
    };
    if !meta.is_dir() {
        bail!("export destination is not a directory: {}", dir.display());
    }
    let non_empty = fs::read_dir(dir)
        .with_context(|| format!("cannot read {}", dir.display()))?
        .next()
        .is_some();
    if non_empty && !force {
        bail!(
            "export destination is not empty: {} (pass --force)",
            dir.display()
        );
    }
    Ok(())
}

/// Writes a bundle into `dir` (see [`preflight_export_dir`] for the destination rules).
///
/// Ticket files are staged into `tickets.tmp-<token>/` and the manifest into
/// `manifest.json.tmp-<token>`. Only after staging succeeds does `force` remove the old
/// `manifest.json` (first) and `tickets/`; then the staged directory is renamed into place and
/// the manifest is renamed **last**. A staging failure leaves any previous bundle untouched, and
/// nothing but `manifest.json`, `tickets/` and stale `*.tmp-*` staging entries is ever removed.
pub fn write_bundle(
    dir: &Path,
    manifest: &BundleManifest,
    tickets: &[Ticket],
    force: bool,
) -> Result<PathBuf> {
    write_bundle_inner(dir, manifest, tickets, force, None)
}

fn write_bundle_inner(
    dir: &Path,
    manifest: &BundleManifest,
    tickets: &[Ticket],
    force: bool,
    fail_after_files: Option<usize>,
) -> Result<PathBuf> {
    preflight_export_dir(dir, force)?;
    let names = unique_file_names(tickets);
    let mut files = Vec::with_capacity(tickets.len());
    for (t, name) in tickets.iter().zip(names) {
        files.push((name, render_ticket_file(t)?));
    }
    let manifest_json = serde_json::to_string_pretty(manifest)? + "\n";

    fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    if force {
        // Sweep staging leftovers of a crashed export before staging this one, so the sweep can
        // never touch this invocation's own temp entries.
        sweep_stale_staging(dir)?;
    }
    let token = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
    let staged_tickets = dir.join(format!("{TICKETS_TMP_PREFIX}{token}"));
    let staged_manifest = dir.join(format!("{MANIFEST_TMP_PREFIX}{token}"));

    let staged = (|| -> Result<()> {
        fs::create_dir(&staged_tickets)
            .with_context(|| format!("cannot create {}", staged_tickets.display()))?;
        for (i, (name, text)) in files.iter().enumerate() {
            if fail_after_files == Some(i) {
                bail!("injected staging failure");
            }
            let path = staged_tickets.join(name);
            fs::write(&path, text).with_context(|| format!("cannot write {}", path.display()))?;
        }
        if fail_after_files == Some(files.len()) {
            bail!("injected staging failure");
        }
        fs::write(&staged_manifest, &manifest_json)
            .with_context(|| format!("cannot write {}", staged_manifest.display()))?;
        Ok(())
    })();
    if let Err(err) = staged {
        let _ = fs::remove_dir_all(&staged_tickets);
        let _ = fs::remove_file(&staged_manifest);
        return Err(err);
    }

    let manifest_path = dir.join(MANIFEST_FILE);
    let tickets_path = dir.join(TICKETS_DIR);
    if force {
        // Manifest first: a crash from here on leaves "incomplete", never "old manifest + new
        // tickets".
        remove_path_if_exists(&manifest_path)?;
        remove_path_if_exists(&tickets_path)?;
    }
    fs::rename(&staged_tickets, &tickets_path).with_context(|| {
        format!(
            "cannot move {} to {}",
            staged_tickets.display(),
            tickets_path.display()
        )
    })?;
    fs::rename(&staged_manifest, &manifest_path).with_context(|| {
        format!(
            "cannot move {} to {}",
            staged_manifest.display(),
            manifest_path.display()
        )
    })?;
    Ok(manifest_path)
}

fn sweep_stale_staging(dir: &Path) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("cannot read {}", dir.display()))? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(TICKETS_TMP_PREFIX) || name.starts_with(MANIFEST_TMP_PREFIX) {
            remove_path_if_exists(&entry.path())?;
        }
    }
    Ok(())
}

fn remove_path_if_exists(path: &Path) -> Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    if meta.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
    .with_context(|| format!("cannot remove {}", path.display()))
}

/// Reads a 2.0 bundle. A present but invalid manifest is a hard error (no 1.x fallthrough).
pub(super) fn read_bundle(dir: &Path) -> Result<ImportInput> {
    let path = dir.join(MANIFEST_FILE);
    let shown = path.display();
    let text = fs::read_to_string(&path).with_context(|| format!("cannot read {shown}"))?;
    let value: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| anyhow!("invalid bundle manifest {shown}: {e}"))?;
    let format = value.get("format").and_then(|v| v.as_str());
    if format != Some(BUNDLE_FORMAT) {
        let shown_format = match value.get("format") {
            Some(serde_json::Value::String(s)) => format!("\"{s}\""),
            Some(other) => other.to_string(),
            None => "missing".to_string(),
        };
        bail!("{shown} is not an Autobuild ticket bundle manifest (format {shown_format})");
    }
    match value.get("version").and_then(|v| v.as_u64()) {
        Some(v) if v == u64::from(BUNDLE_VERSION) => {}
        other => {
            let v = other.map_or_else(
                || {
                    value
                        .get("version")
                        .map_or("missing".to_string(), |v| v.to_string())
                },
                |v| v.to_string(),
            );
            bail!("unsupported bundle version {v} (this Autobuild reads version {BUNDLE_VERSION})");
        }
    }
    let manifest: BundleManifest = serde_json::from_value(value)
        .map_err(|e| anyhow!("invalid bundle manifest {shown}: {e}"))?;
    if manifest.source.trim().is_empty() {
        bail!("invalid bundle manifest {shown}: `source` must not be empty");
    }

    let tickets_dir = dir.join(TICKETS_DIR);
    let files = if tickets_dir.is_dir() {
        list_md_files(&tickets_dir)?
    } else {
        Vec::new()
    };
    if files.len() != manifest.ticket_count {
        bail!(
            "bundle is truncated: manifest lists {} tickets, found {}",
            manifest.ticket_count,
            files.len()
        );
    }

    let mut errors = Vec::new();
    let mut tickets = Vec::new();
    let mut seen: HashMap<String, PathBuf> = HashMap::new();
    for file in files {
        let raw = match fs::read_to_string(&file) {
            Ok(raw) => raw,
            Err(e) => {
                errors.push(format!("{}: cannot read: {e}", file.display()));
                continue;
            }
        };
        let (t, body) = match parse_ticket_file(&file, &raw) {
            Ok(parsed) => parsed,
            Err(e) => {
                errors.push(format!("{e:#}"));
                continue;
            }
        };
        if let Some(prev) = seen.get(&t.id) {
            errors.push(format!(
                "duplicate ticket id {} in {} and {}",
                t.id,
                prev.display(),
                file.display()
            ));
            continue;
        }
        seen.insert(t.id.clone(), file.clone());
        tickets.push(SourceTicket {
            old_id: t.id,
            title: t.title,
            body,
            status: t.status,
            priority: t.priority,
            labels: t.labels,
            assignees: t.assignees,
            kind: t.kind,
            parent: t.parent_id,
            blocked_by: t.blocked_by,
            target_branch: t.target_branch,
            external_url: t.external_url,
            notes: Vec::new(),
            from: None,
        });
    }
    tickets.sort_by(|a, b| natural_cmp(&a.old_id, &b.old_id));
    Ok(ImportInput {
        layout: Layout::Bundle2,
        origin: manifest.source.clone(),
        base_branch: Some(manifest.base_branch),
        tickets,
        warnings: Vec::new(),
        errors,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tickets::portable::read_input;

    fn ticket(id: &str, body: &str) -> Ticket {
        Ticket {
            id: id.to_string(),
            title: format!("Title {id} ✓ \"quoted\""),
            body: body.to_string(),
            status: "ready".to_string(),
            target_branch: "main".to_string(),
            labels: vec!["a".to_string(), "b c".to_string()],
            priority: "high".to_string(),
            assignees: vec!["alice".to_string()],
            blocked_by: vec!["T-9".to_string()],
            blockers_resolved: false,
            unresolved_blockers: vec!["T-9".to_string()],
            kind: "work".to_string(),
            parent_id: Some("T-1".to_string()),
            external_url: None,
            source: "local".to_string(),
            created_at: "2026-12-01T00:00:00Z".to_string(),
            updated_at: "2026-12-02T00:00:00Z".to_string(),
        }
    }

    fn manifest(count: usize) -> BundleManifest {
        BundleManifest {
            format: BUNDLE_FORMAT.to_string(),
            version: BUNDLE_VERSION,
            source: "local".to_string(),
            adapter: None,
            base_branch: "main".to_string(),
            exported_at: "2026-12-10T00:00:00Z".to_string(),
            autobuild_version: "0.0.0".to_string(),
            statuses: vec!["ready".to_string()],
            ticket_count: count,
        }
    }

    #[test]
    fn render_parse_round_trip_keeps_body_byte_exact() {
        for body in [
            "",
            "plain\n",
            "has +++ inline\n+++\nfence line in body\n",
            "unicode ✓ — 日本語\r\nCRLF body\r\n",
            "no trailing newline",
        ] {
            let t = ticket("T-2", body);
            let text = render_ticket_file(&t).unwrap();
            assert!(text.starts_with("+++\n"), "{text}");
            let (bt, parsed_body) = parse_ticket_file(Path::new("x.md"), &text).unwrap();
            assert_eq!(parsed_body, body);
            assert_eq!(bt.id, "T-2");
            assert_eq!(bt.title, t.title);
            assert_eq!(bt.labels, t.labels);
            assert_eq!(bt.assignees, t.assignees);
            assert_eq!(bt.parent_id.as_deref(), Some("T-1"));
            assert_eq!(bt.blocked_by, vec!["T-9".to_string()]);
            assert_eq!(bt.target_branch.as_deref(), Some("main"));
            assert_eq!(bt.external_url, None);
            assert!(!text.contains("external_url"), "{text}");
        }
    }

    #[test]
    fn parse_ticket_file_rejects_bad_values() {
        let bad = "+++\nid = \"T-1\"\ntitle = \"x\"\nstatus = \"doing\"\n+++\n";
        let err = parse_ticket_file(Path::new("t.md"), bad).unwrap_err();
        assert!(err.to_string().contains("invalid ticket status"), "{err}");
        let bad = "+++\nid = \"T-1\"\ntitle = \"x\"\nstatus = \"ready\"\npriority = \"p0\"\n+++\n";
        assert!(parse_ticket_file(Path::new("t.md"), bad).is_err());
        let bad = "+++\nid = \"T-1\"\ntitle = \"x\"\nstatus = \"ready\"\nkind = \"epic\"\n+++\n";
        assert!(parse_ticket_file(Path::new("t.md"), bad).is_err());
        let bad = "+++\ntitle = \"x\"\nstatus = \"ready\"\n+++\n";
        let err = parse_ticket_file(Path::new("t.md"), bad).unwrap_err();
        assert!(err.to_string().contains("t.md"), "{err}");
    }

    #[test]
    fn file_names_are_sanitized_and_deduplicated() {
        assert_eq!(bundle_file_name("#42"), "42");
        assert_eq!(bundle_file_name("T-7"), "T-7");
        assert_eq!(bundle_file_name("org/repo#3"), "org-repo-3");
        assert_eq!(bundle_file_name("a b:c"), "a_b_c");
        assert_eq!(bundle_file_name(".hidden"), "_.hidden");
        assert_eq!(bundle_file_name("#"), "ticket");
        let names = unique_file_names(&[ticket("#1", ""), ticket("1", ""), ticket("a/b", "")]);
        assert_eq!(names, vec!["1.md", "1-2.md", "a-b.md"]);
        let names = unique_file_names(&[ticket("X-1", ""), ticket("x-1", "")]);
        assert_eq!(names, vec!["X-1.md", "x-1-2.md"]);
    }

    #[test]
    fn preflight_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("missing");
        preflight_export_dir(&missing, false).unwrap();
        let empty = tmp.path().join("empty");
        fs::create_dir(&empty).unwrap();
        preflight_export_dir(&empty, false).unwrap();
        fs::write(empty.join("x"), "x").unwrap();
        let err = preflight_export_dir(&empty, false).unwrap_err().to_string();
        assert!(
            err.contains("not empty") && err.contains("--force"),
            "{err}"
        );
        preflight_export_dir(&empty, true).unwrap();
        let file = tmp.path().join("file");
        fs::write(&file, "x").unwrap();
        let err = preflight_export_dir(&file, true).unwrap_err().to_string();
        assert!(err.contains("not a directory"), "{err}");
    }

    #[test]
    fn write_bundle_force_keeps_unrelated_files_and_replaces_tickets() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("bundle");
        write_bundle(
            &dir,
            &manifest(2),
            &[ticket("T-1", "one"), ticket("T-2", "two")],
            false,
        )
        .unwrap();
        assert!(dir.join("tickets/T-1.md").is_file());
        fs::write(dir.join("id-map.json"), "{}").unwrap();
        // Stale staging from a crashed export.
        fs::create_dir(dir.join("tickets.tmp-dead")).unwrap();
        fs::write(dir.join("manifest.json.tmp-dead"), "x").unwrap();

        let err = write_bundle(&dir, &manifest(1), &[ticket("T-3", "")], false).unwrap_err();
        assert!(err.to_string().contains("not empty"), "{err}");

        write_bundle(&dir, &manifest(1), &[ticket("T-3", "three")], true).unwrap();
        assert!(!dir.join("tickets/T-1.md").exists());
        assert!(dir.join("tickets/T-3.md").is_file());
        assert_eq!(fs::read_to_string(dir.join("id-map.json")).unwrap(), "{}");
        let mut names: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec!["id-map.json", "manifest.json", "tickets"]);
        let input = read_input(&dir).unwrap();
        assert_eq!(input.layout, Layout::Bundle2);
        assert_eq!(input.tickets.len(), 1);
        assert_eq!(input.tickets[0].body, "three");
    }

    #[test]
    fn staging_failure_leaves_previous_bundle_byte_identical() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("bundle");
        write_bundle(&dir, &manifest(1), &[ticket("T-1", "one")], false).unwrap();
        let before_manifest = fs::read(dir.join(MANIFEST_FILE)).unwrap();
        let before_ticket = fs::read(dir.join("tickets/T-1.md")).unwrap();
        for fail_at in [0, 1, 2] {
            let err = write_bundle_inner(
                &dir,
                &manifest(2),
                &[ticket("T-5", "five"), ticket("T-6", "six")],
                true,
                Some(fail_at),
            )
            .unwrap_err();
            assert!(err.to_string().contains("injected"), "{err}");
            assert_eq!(fs::read(dir.join(MANIFEST_FILE)).unwrap(), before_manifest);
            assert_eq!(fs::read(dir.join("tickets/T-1.md")).unwrap(), before_ticket);
            let mut names: Vec<String> = fs::read_dir(&dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            assert_eq!(
                names,
                vec!["manifest.json", "tickets"],
                "temp entries cleaned"
            );
        }
    }

    #[test]
    fn manifest_is_written_last() {
        // A crash after staging but before publication must never leave a manifest without the
        // tickets: the staging dir and manifest temp file exist, but `manifest.json` does not.
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("bundle");
        let err = write_bundle_inner(&dir, &manifest(1), &[ticket("T-1", "")], false, Some(1))
            .unwrap_err();
        assert!(err.to_string().contains("injected"));
        assert!(!dir.join(MANIFEST_FILE).exists());
        write_bundle(&dir, &manifest(1), &[ticket("T-1", "")], false).unwrap();
        let m: BundleManifest =
            serde_json::from_str(&fs::read_to_string(dir.join(MANIFEST_FILE)).unwrap()).unwrap();
        assert_eq!(m, manifest(1));
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn bundle_manifest_errors_are_hard() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        // A 1.x-looking state dir must not be picked up when manifest.json is bad.
        write(
            &dir.join("ready/file-1.md"),
            "+++\nid = \"file-1\"\ntitle = \"x\"\n+++\n",
        );
        write(&dir.join(MANIFEST_FILE), "{not json");
        let err = read_input(dir).unwrap_err().to_string();
        assert!(err.contains("invalid bundle manifest"), "{err}");

        write(
            &dir.join(MANIFEST_FILE),
            r#"{"format":"something-else","version":1}"#,
        );
        let err = read_input(dir).unwrap_err().to_string();
        assert!(
            err.contains("is not an Autobuild ticket bundle manifest (format \"something-else\")"),
            "{err}"
        );

        let mut m = serde_json::to_value(manifest(0)).unwrap();
        m["version"] = 7.into();
        write(&dir.join(MANIFEST_FILE), &m.to_string());
        let err = read_input(dir).unwrap_err().to_string();
        assert!(
            err.contains("unsupported bundle version 7 (this Autobuild reads version 1)"),
            "{err}"
        );

        write(
            &dir.join(MANIFEST_FILE),
            &serde_json::to_string(&manifest(2)).unwrap(),
        );
        let err = read_input(dir).unwrap_err().to_string();
        assert!(
            err.contains("bundle is truncated: manifest lists 2 tickets, found 0"),
            "{err}"
        );
        write(
            &dir.join("tickets/T-1.md"),
            &render_ticket_file(&ticket("T-1", "")).unwrap(),
        );
        let err = read_input(dir).unwrap_err().to_string();
        assert!(err.contains("found 1"), "{err}");
    }

    #[test]
    fn bundle_collects_per_file_errors_and_duplicates() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write(
            &dir.join(MANIFEST_FILE),
            &serde_json::to_string(&manifest(3)).unwrap(),
        );
        write(
            &dir.join("tickets/a.md"),
            &render_ticket_file(&ticket("T-1", "")).unwrap(),
        );
        write(
            &dir.join("tickets/b.md"),
            &render_ticket_file(&ticket("T-1", "")).unwrap(),
        );
        write(&dir.join("tickets/c.md"), "no fence");
        let input = read_input(dir).unwrap();
        assert_eq!(input.errors.len(), 2, "{:?}", input.errors);
        assert!(
            input
                .errors
                .iter()
                .any(|e| e.contains("duplicate ticket id T-1"))
        );
        assert!(input.errors.iter().any(|e| e.contains("c.md")));
    }
}
