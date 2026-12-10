//! Readers for Autobuild 1.x ticket stores: `ab ticket export` archives (`.ab-migration.json`
//! plus `<state>/<id>.md`) and `source = "file"` tracker directories (`<state>/<id>.md`).
//!
//! 1.x ticket files are TOML frontmatter between `+++` fences followed by the verbatim body. The
//! state is the directory name; an export manifest may also record which lifecycle roles each
//! state directory held, which wins over the name.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use serde::Deserialize;

use super::{ImportInput, Layout, SourceTicket, append_section, list_md_files, natural_cmp};
use crate::board::{validate_ticket_kind, validate_ticket_priority};

/// The 1.x `ab ticket export` manifest file name.
pub const MANIFEST_1X: &str = ".ab-migration.json";

/// 1.x lifecycle roles in priority order: the first one a state holds decides its 2.0 status.
const ROLE_PRIORITY: &[(&str, &str)] = &[
    ("done", "done"),
    ("rejected", "closed"),
    ("claimed", "in_progress"),
    ("ready", "ready"),
    ("backlog", "icebox"),
    ("triage", "triage"),
    ("proposal", "triage"),
    ("create", "triage"),
];

#[derive(Debug, Default, Deserialize)]
struct Manifest1x {
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    roles: Option<BTreeMap<String, Vec<String>>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Front1x {
    id: String,
    title: String,
    #[serde(default)]
    kind: Option<String>,
    /// The parent node ticket id (not a branch).
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default)]
    blocked_by: Option<Vec<String>>,
    #[serde(default)]
    issue_links: Option<Vec<IssueLink1x>>,
    #[serde(default)]
    priority: Option<String>,
    #[serde(default)]
    comments: Option<Vec<Comment1x>>,
    #[serde(default)]
    attachments: Option<Vec<toml::Value>>,
}

#[derive(Debug, Deserialize)]
struct IssueLink1x {
    issue: i64,
    intent: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Comment1x {
    body: String,
    #[serde(default)]
    created_at: Option<toml::Value>,
    #[serde(default)]
    author: Option<String>,
}

/// The 2.0 status a 1.x ticket lands in, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MappedStatus {
    pub status: String,
    /// The state directory name was not recognized and fell back to `triage`.
    pub unknown: bool,
    /// A `triage` ticket carrying the `rejected` label was mapped to `closed`.
    pub rejected_quirk: bool,
}

/// Maps a 1.x state directory onto a 2.0 status.
///
/// 1. An export manifest's `roles[dir]`: the first role in 1.x priority order wins.
/// 2. Otherwise the directory name (case-insensitive, `_` and spaces folded to `-`); an unknown
///    name falls back to `triage` with `unknown` set.
/// 3. A resulting `triage` plus a `rejected` label (case-insensitive) becomes `closed`.
pub fn map_1x_status(dir: &str, roles: Option<&[String]>, labels: &[String]) -> MappedStatus {
    let by_role = roles.and_then(|roles| {
        ROLE_PRIORITY
            .iter()
            .find(|(role, _)| roles.iter().any(|r| r == role))
            .map(|(_, status)| *status)
    });
    let (status, unknown) = match by_role {
        Some(status) => (status, false),
        None => {
            let folded = dir.trim().to_lowercase().replace(['_', ' '], "-");
            match folded.as_str() {
                "triage" | "proposal" => ("triage", false),
                "backlog" | "icebox" => ("icebox", false),
                "ready" => ("ready", false),
                "doing" | "in-progress" | "claimed" => ("in_progress", false),
                "done" => ("done", false),
                "rejected" | "not-planned" | "canceled" | "cancelled" | "closed" => {
                    ("closed", false)
                }
                _ => ("triage", true),
            }
        }
    };
    let rejected_quirk =
        status == "triage" && labels.iter().any(|l| l.eq_ignore_ascii_case("rejected"));
    MappedStatus {
        status: if rejected_quirk { "closed" } else { status }.to_string(),
        unknown,
        rejected_quirk,
    }
}

/// Immediate non-dot subdirectories of `dir`, sorted by name.
fn state_dirs(dir: &Path) -> Result<Vec<(String, PathBuf)>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).with_context(|| format!("cannot read {}", dir.display()))? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || !entry.file_type()?.is_dir() {
            continue;
        }
        out.push((name, entry.path()));
    }
    out.sort();
    Ok(out)
}

/// True when some immediate subdirectory holds a `*.md` file starting with a `+++` fence.
pub(super) fn looks_like_file_1x(dir: &Path) -> Result<bool> {
    for (_, path) in state_dirs(dir)? {
        for file in list_md_files(&path)? {
            let Ok(bytes) = fs::read(&file) else {
                continue;
            };
            if bytes.starts_with(b"+++") {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Reads a 1.x `ab ticket export` archive.
pub(super) fn read_export_1x(dir: &Path) -> Result<ImportInput> {
    let path = dir.join(MANIFEST_1X);
    let text =
        fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
    let manifest: Manifest1x = serde_json::from_str(&text)
        .map_err(|e| anyhow!("invalid 1.x export manifest {}: {e}", path.display()))?;
    let name = manifest
        .source
        .as_deref()
        .and_then(|s| s.split(':').next())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("export");
    read_1x(
        dir,
        Layout::Export1x,
        format!("1.x-{name}"),
        manifest.roles.as_ref(),
    )
}

/// Reads a 1.x `source = "file"` tracker directory.
pub(super) fn read_file_1x(dir: &Path) -> Result<ImportInput> {
    read_1x(dir, Layout::File1x, "1.x-file".to_string(), None)
}

fn read_1x(
    dir: &Path,
    layout: Layout,
    origin: String,
    roles: Option<&BTreeMap<String, Vec<String>>>,
) -> Result<ImportInput> {
    let mut tickets = Vec::new();
    let mut warnings = Vec::new();
    let mut errors = Vec::new();
    let mut seen: HashMap<String, PathBuf> = HashMap::new();
    for (state, state_path) in state_dirs(dir)? {
        let files = list_md_files(&state_path)?;
        let dir_roles = roles.and_then(|r| r.get(&state)).map(Vec::as_slice);
        let mut unknown_count = 0;
        for file in files {
            let raw = match fs::read_to_string(&file) {
                Ok(raw) => raw,
                Err(e) => {
                    errors.push(format!("{}: cannot read: {e}", file.display()));
                    continue;
                }
            };
            let (ticket, body) = match parse_1x_file(&file, &raw) {
                Ok(parsed) => parsed,
                Err(e) => {
                    errors.push(format!("{e:#}"));
                    continue;
                }
            };
            if let Some(prev) = seen.get(&ticket.id) {
                errors.push(format!(
                    "duplicate ticket id {} in {} and {}",
                    ticket.id,
                    prev.display(),
                    file.display()
                ));
                continue;
            }
            seen.insert(ticket.id.clone(), file.clone());
            let mapped = map_1x_status(&state, dir_roles, &ticket.labels);
            if mapped.unknown {
                unknown_count += 1;
            }
            tickets.push(to_source_ticket(
                ticket,
                body,
                &state,
                &mapped,
                &mut warnings,
            ));
        }
        if unknown_count > 0 {
            warnings.push(format!(
                "unknown 1.x state \"{state}\" ({unknown_count} tickets) mapped to triage"
            ));
        }
    }
    tickets.sort_by(|a, b| natural_cmp(&a.old_id, &b.old_id));
    Ok(ImportInput {
        layout,
        origin,
        base_branch: None,
        tickets,
        warnings,
        errors,
    })
}

fn parse_1x_file(path: &Path, raw: &str) -> Result<(Front1x, String)> {
    let shown = path.display();
    let (front, body) = super::split_frontmatter(raw).map_err(|e| anyhow!("{shown}: {e}"))?;
    let t: Front1x =
        toml::from_str(front).map_err(|e| anyhow!("{shown}: invalid frontmatter: {e}"))?;
    if t.id.trim().is_empty() {
        return Err(anyhow!(
            "{shown}: invalid frontmatter: `id` must not be empty"
        ));
    }
    if t.title.trim().is_empty() {
        return Err(anyhow!(
            "{shown}: invalid frontmatter: `title` must not be empty"
        ));
    }
    if let Some(kind) = &t.kind {
        validate_ticket_kind(kind).map_err(|e| anyhow!("{shown}: {e}"))?;
    }
    if let Some(priority) = &t.priority {
        validate_ticket_priority(priority).map_err(|e| anyhow!("{shown}: {e}"))?;
    }
    Ok((t, body.to_string()))
}

fn to_source_ticket(
    t: Front1x,
    mut body: String,
    state: &str,
    mapped: &MappedStatus,
    warnings: &mut Vec<String>,
) -> SourceTicket {
    // Comments only when non-empty: 1.x writes `comments = []` on every created ticket.
    if let Some(comments) = t.comments.as_ref().filter(|c| !c.is_empty()) {
        append_section(&mut body, &render_comments(comments));
    }
    let mut notes = Vec::new();
    if let Some(links) = t.issue_links.as_ref().filter(|l| !l.is_empty()) {
        let shown: Vec<String> = links
            .iter()
            .map(|l| format!("{} #{}", l.intent, l.issue))
            .collect();
        notes.push(format!("1.x issue links: {}", shown.join(", ")));
    }
    if let Some(n) = t.attachments.as_ref().map(Vec::len).filter(|n| *n > 0) {
        warnings.push(format!("{}: skipped {n} attachments (not migrated)", t.id));
    }
    let from = if mapped.rejected_quirk {
        format!("1.x state \"{state}\" + \"rejected\" label")
    } else {
        format!("1.x state \"{state}\"")
    };
    SourceTicket {
        old_id: t.id,
        title: t.title,
        body,
        status: mapped.status.clone(),
        priority: t.priority.unwrap_or_else(|| "normal".to_string()),
        labels: t.labels,
        assignees: Vec::new(),
        kind: t.kind.unwrap_or_else(|| "work".to_string()),
        parent: t.target,
        blocked_by: t.blocked_by.unwrap_or_default(),
        target_branch: None,
        external_url: None,
        notes,
        from: Some(from),
    }
}

fn render_comments(comments: &[Comment1x]) -> String {
    let mut out = String::from("## Imported comments\n");
    for c in comments {
        let author = c
            .author
            .as_deref()
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .unwrap_or("unknown");
        let at = match &c.created_at {
            Some(toml::Value::String(s)) if !s.trim().is_empty() => s.clone(),
            Some(toml::Value::String(_)) | None => "unknown time".to_string(),
            Some(other) => other.to_string(),
        };
        out.push_str(&format!("\n**{author}** ({at}):\n{}", c.body));
        if !c.body.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tickets::portable::read_input;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn map_1x_status_by_name() {
        for (dir, want) in [
            ("Triage", "triage"),
            ("triage", "triage"),
            ("proposal", "triage"),
            ("backlog", "icebox"),
            ("icebox", "icebox"),
            ("ready", "ready"),
            ("doing", "in_progress"),
            ("in_progress", "in_progress"),
            ("In Progress", "in_progress"),
            ("claimed", "in_progress"),
            ("Done", "done"),
            ("rejected", "closed"),
            ("not_planned", "closed"),
            ("canceled", "closed"),
            ("cancelled", "closed"),
            ("closed", "closed"),
        ] {
            let m = map_1x_status(dir, None, &[]);
            assert_eq!(m.status, want, "{dir}");
            assert!(!m.unknown && !m.rejected_quirk, "{dir}");
        }
        let m = map_1x_status("someday", None, &[]);
        assert_eq!(m.status, "triage");
        assert!(m.unknown);
    }

    #[test]
    fn map_1x_status_roles_take_precedence_in_priority_order() {
        let roles = s(&["ready", "done"]);
        assert_eq!(map_1x_status("ready", Some(&roles), &[]).status, "done");
        let roles = s(&["rejected"]);
        assert_eq!(
            map_1x_status("canceled", Some(&roles), &[]).status,
            "closed"
        );
        let roles = s(&["backlog"]);
        assert_eq!(map_1x_status("later", Some(&roles), &[]).status, "icebox");
        let roles = s(&["claimed", "ready"]);
        assert_eq!(map_1x_status("x", Some(&roles), &[]).status, "in_progress");
        for r in ["triage", "proposal", "create"] {
            let roles = s(&[r]);
            assert_eq!(map_1x_status("q", Some(&roles), &[]).status, "triage");
        }
        // No known role → name mapping.
        let roles = s(&["mystery"]);
        assert_eq!(map_1x_status("Done", Some(&roles), &[]).status, "done");
    }

    #[test]
    fn map_1x_status_rejected_label_quirk() {
        let m = map_1x_status("triage", None, &s(&["Rejected"]));
        assert_eq!(m.status, "closed");
        assert!(m.rejected_quirk);
        let m = map_1x_status("someday", None, &s(&["rejected"]));
        assert_eq!(m.status, "closed");
        assert!(m.unknown && m.rejected_quirk);
        // Only triage is affected.
        assert_eq!(
            map_1x_status("ready", None, &s(&["rejected"])).status,
            "ready"
        );
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn file_1x_empty_comments_and_attachments_are_silent() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            &tmp.path().join("ready/file-1.md"),
            "+++\nid = \"file-1\"\ntitle = \"One\"\ncomments = []\nattachments = []\n+++\nBody\n",
        );
        let input = read_input(tmp.path()).unwrap();
        assert_eq!(input.layout, Layout::File1x);
        assert_eq!(input.origin, "1.x-file");
        assert!(input.warnings.is_empty(), "{:?}", input.warnings);
        assert!(input.errors.is_empty(), "{:?}", input.errors);
        let t = &input.tickets[0];
        assert_eq!(t.body, "Body\n");
        assert!(t.notes.is_empty());
    }

    #[test]
    fn file_1x_comments_attachments_and_issue_links() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            &tmp.path().join("triage/file-2.md"),
            concat!(
                "+++\nid = \"file-2\"\ntitle = \"Two\"\nkind = \"node\"\npriority = \"high\"\n",
                "labels = [\"x\"]\nblockedBy = [\"file-1\"]\ntarget = \"file-9\"\n",
                "issueLinks = [{ issue = 824, intent = \"closes\" }, { issue = 820, intent = \"refs\" }]\n",
                "idempotencyKey = \"k\"\nfutureKey = 1\n",
                "[[comments]]\nbody = \"first\"\ncreatedAt = \"2026-01-01T00:00:00Z\"\nauthor = \"ann\"\n",
                "[[comments]]\nbody = \"second\\n\"\ncreatedAt = \"2026-01-02T00:00:00Z\"\n",
                "[[attachments]]\nkind = \"image\"\nname = \"a.png\"\n",
                "[[attachments]]\nkind = \"file\"\nname = \"b.txt\"\n",
                "+++\nBody",
            ),
        );
        write(
            &tmp.path().join("ready/file-3.md"),
            "+++\nid = \"file-3\"\ntitle = \"Three\"\nattachments = [\"legacy\"]\n+++\n",
        );
        let input = read_input(tmp.path()).unwrap();
        assert!(input.errors.is_empty(), "{:?}", input.errors);
        let t = input.tickets.iter().find(|t| t.old_id == "file-2").unwrap();
        assert_eq!(t.kind, "node");
        assert_eq!(t.priority, "high");
        assert_eq!(t.parent.as_deref(), Some("file-9"));
        assert_eq!(t.blocked_by, vec!["file-1".to_string()]);
        assert_eq!(
            t.body,
            "Body\n\n## Imported comments\n\n**ann** (2026-01-01T00:00:00Z):\nfirst\n\n**unknown** (2026-01-02T00:00:00Z):\nsecond\n"
        );
        assert_eq!(
            t.notes,
            vec!["1.x issue links: closes #824, refs #820".to_string()]
        );
        assert!(
            input
                .warnings
                .contains(&"file-2: skipped 2 attachments (not migrated)".to_string()),
            "{:?}",
            input.warnings
        );
        assert!(
            input
                .warnings
                .contains(&"file-3: skipped 1 attachments (not migrated)".to_string()),
            "{:?}",
            input.warnings
        );
    }

    #[test]
    fn file_1x_crlf_unknown_state_duplicates_and_bad_files() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            &tmp.path().join("Done/file-10.md"),
            "+++\r\nid = \"file-10\"\r\ntitle = \"Ten\"\r\n+++\r\nCRLF body\r\n",
        );
        write(
            &tmp.path().join("someday/file-2.md"),
            "+++\nid = \"file-2\"\ntitle = \"Two\"\n+++\n",
        );
        write(
            &tmp.path().join("ready/file-2.md"),
            "+++\nid = \"file-2\"\ntitle = \"Dup\"\n+++\n",
        );
        write(
            &tmp.path().join("ready/file-5.md"),
            "+++\nid = \"file-5\"\n+++\n",
        );
        write(&tmp.path().join("ready/notes.txt"), "ignored");
        write(&tmp.path().join(".git/x.md"), "+++\n");
        let input = read_input(tmp.path()).unwrap();
        let ids: Vec<&str> = input.tickets.iter().map(|t| t.old_id.as_str()).collect();
        assert_eq!(ids, vec!["file-2", "file-10"]);
        let ten = &input.tickets[1];
        assert_eq!(ten.status, "done");
        assert_eq!(ten.body, "CRLF body\r\n");
        assert_eq!(input.errors.len(), 2, "{:?}", input.errors);
        assert!(
            input
                .errors
                .iter()
                .any(|e| e.contains("duplicate ticket id file-2"))
        );
        assert!(input.errors.iter().any(|e| e.contains("file-5.md")));
    }

    #[test]
    fn export_1x_uses_roles_and_source_origin() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            &tmp.path().join(MANIFEST_1X),
            r#"{"version":1,"identity":"x","source":"github:org/repo","keys":{},"states":{"Canceled":"canceled"},"roles":{"canceled":["rejected"],"icebox":["backlog"]},"extra":true}"#,
        );
        write(
            &tmp.path().join("canceled/#3.md"),
            "+++\nid = \"#3\"\ntitle = \"Three\"\n+++\n",
        );
        write(
            &tmp.path().join("icebox/#4.md"),
            "+++\nid = \"#4\"\ntitle = \"Four\"\n+++\n",
        );
        let input = read_input(tmp.path()).unwrap();
        assert_eq!(input.layout, Layout::Export1x);
        assert_eq!(input.origin, "1.x-github");
        let st: Vec<(&str, &str)> = input
            .tickets
            .iter()
            .map(|t| (t.old_id.as_str(), t.status.as_str()))
            .collect();
        assert_eq!(st, vec![("#3", "closed"), ("#4", "icebox")]);

        write(&tmp.path().join(MANIFEST_1X), "{oops");
        let err = read_input(tmp.path()).unwrap_err().to_string();
        assert!(err.contains("invalid 1.x export manifest"), "{err}");
    }

    #[test]
    fn layout_detection_fail_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let err = read_input(tmp.path()).unwrap_err().to_string();
        assert!(
            err.contains("no Autobuild ticket bundle or 1.x ticket directory found"),
            "{err}"
        );
        // An interrupted 2.0 export is never read as a 1.x store with a `tickets` state.
        write(
            &tmp.path().join("tickets/T-1.md"),
            "+++\nid = \"T-1\"\ntitle = \"x\"\nstatus = \"ready\"\n+++\n",
        );
        write(
            &tmp.path().join("ready/file-1.md"),
            "+++\nid = \"file-1\"\ntitle = \"x\"\n+++\n",
        );
        let err = read_input(tmp.path()).unwrap_err().to_string();
        assert!(err.contains("incomplete Autobuild ticket bundle"), "{err}");
        assert!(err.contains("manifest.json missing"), "{err}");

        let file = tmp.path().join("plain-file");
        fs::write(&file, "x").unwrap();
        assert!(
            read_input(&file)
                .unwrap_err()
                .to_string()
                .contains("not a directory")
        );
    }
}
