//! Portable ticket export and import (`ab ticket export` / `ab ticket import`, tickets.md §6.1).
//!
//! Everything here is pure and filesystem-only: it reads and writes bundles and plans an import,
//! but never talks to a ticket source. [`crate::service::Service`] supplies the tickets to export
//! and a [`TicketSink`] that creates tickets through the normal ticket API, so every
//! `[tickets].source` behaves the same.
//!
//! - [`bundle`]: the 2.0 bundle (`manifest.json` + `tickets/<file>.md`), written by export.
//! - [`legacy`]: the two Autobuild 1.x layouts (`ab ticket export` archives and `source = "file"`
//!   directories).
//! - [`plan`]: relation resolution, cycle checks, topological order, `id-map.json` and execution.

use std::cmp::Ordering;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Serialize;

mod bundle;
mod legacy;
mod plan;

pub use bundle::{
    BUNDLE_FORMAT, BUNDLE_VERSION, BundleManifest, BundleTicket, MANIFEST_FILE, TICKETS_DIR,
    bundle_file_name, parse_ticket_file, preflight_export_dir, render_ticket_file, write_bundle,
};
pub use legacy::{MANIFEST_1X, MappedStatus, map_1x_status};
pub use plan::{
    DeferredBlock, ExecOutcome, ID_MAP_FILE, IdMap, ImportCreate, ImportPlan, PlanStep, StepAction,
    TicketSink, execute_plan, plan_import,
};

/// Which input layout [`read_input`] detected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Layout {
    /// An Autobuild 2.0 bundle written by `ab ticket export`.
    #[serde(rename = "bundle")]
    Bundle2,
    /// An Autobuild 1.x `ab ticket export` archive (`.ab-migration.json` + `<state>/<id>.md`).
    #[serde(rename = "1.x-export")]
    Export1x,
    /// An Autobuild 1.x `source = "file"` tracker directory (`<state>/<id>.md`).
    #[serde(rename = "1.x-file")]
    File1x,
}

impl Layout {
    pub fn as_str(self) -> &'static str {
        match self {
            Layout::Bundle2 => "bundle",
            Layout::Export1x => "1.x-export",
            Layout::File1x => "1.x-file",
        }
    }
}

/// One ticket read from an import input, already mapped onto 2.0 canonical values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceTicket {
    pub old_id: String,
    pub title: String,
    /// Body as it will be written, before the origin footer (1.x comments already appended).
    pub body: String,
    pub status: String,
    pub priority: String,
    pub labels: Vec<String>,
    pub assignees: Vec<String>,
    pub kind: String,
    pub parent: Option<String>,
    pub blocked_by: Vec<String>,
    pub target_branch: Option<String>,
    pub external_url: Option<String>,
    /// Extra footer lines (e.g. 1.x issue links).
    pub notes: Vec<String>,
    /// How the status was derived, for display (1.x layouts only).
    pub from: Option<String>,
}

/// Everything [`read_input`] found in an import directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportInput {
    pub layout: Layout,
    /// Origin label used in the footer and the id-map (`<source>`, `1.x-<source>`, `1.x-file`).
    pub origin: String,
    /// The exporter's `base_branch` (2.0 bundles only).
    pub base_branch: Option<String>,
    /// Tickets in input order (natural id order).
    pub tickets: Vec<SourceTicket>,
    pub warnings: Vec<String>,
    /// Per-file problems; when non-empty nothing may be imported.
    pub errors: Vec<String>,
}

/// Detects the layout of `dir` and reads every ticket in it (tickets.md §6.1).
///
/// Detection is fail-closed and ordered: a present `manifest.json` must be a valid 2.0 manifest;
/// then `.ab-migration.json` means a 1.x export; a `tickets/` directory without either manifest is
/// an interrupted 2.0 export (never read as 1.x); otherwise state directories holding `+++`
/// ticket files are a 1.x file tracker. Layout and manifest problems are a hard `Err`; per-file
/// problems are collected in [`ImportInput::errors`] so every bad file is reported together.
pub fn read_input(dir: &Path) -> Result<ImportInput> {
    let meta = std::fs::metadata(dir)
        .with_context(|| format!("cannot read import directory {}", dir.display()))?;
    if !meta.is_dir() {
        bail!("import source is not a directory: {}", dir.display());
    }
    if dir.join(MANIFEST_FILE).exists() {
        return bundle::read_bundle(dir);
    }
    if dir.join(MANIFEST_1X).exists() {
        return legacy::read_export_1x(dir);
    }
    if dir.join(TICKETS_DIR).is_dir() {
        bail!(
            "incomplete Autobuild ticket bundle in {}: {TICKETS_DIR}/ present but {MANIFEST_FILE} missing (the export was interrupted; re-run ab ticket export)",
            dir.display()
        );
    }
    if legacy::looks_like_file_1x(dir)? {
        return legacy::read_file_1x(dir);
    }
    bail!(
        "no Autobuild ticket bundle or 1.x ticket directory found in {} (expected {MANIFEST_FILE}, {MANIFEST_1X}, or <state>/<id>.md files; e.g. .autobuild/tickets)",
        dir.display()
    )
}

/// Splits a `+++`-fenced ticket file into `(frontmatter, body)`.
///
/// The opening fence is `+++\n` or `+++\r\n`. The first later line that is exactly `+++`
/// (optionally `\r`-terminated, or at EOF) closes the frontmatter, so `+++` lines in the body are
/// harmless. The body after the closing fence is returned byte-exact.
pub(crate) fn split_frontmatter(raw: &str) -> Result<(&str, &str)> {
    let open_len = if raw.starts_with("+++\n") {
        4
    } else if raw.starts_with("+++\r\n") {
        5
    } else {
        bail!("malformed ticket file: missing opening `+++` fence");
    };
    let rest = &raw[open_len..];
    let mut line_start = 0;
    loop {
        let line_end = rest[line_start..].find('\n').map(|i| line_start + i);
        let line = match line_end {
            Some(end) => &rest[line_start..end],
            None => &rest[line_start..],
        };
        if line.strip_suffix('\r').unwrap_or(line) == "+++" {
            let body = match line_end {
                Some(end) => &rest[end + 1..],
                None => "",
            };
            return Ok((&rest[..line_start], body));
        }
        match line_end {
            Some(end) => line_start = end + 1,
            None => bail!("malformed ticket file: missing closing `+++` fence"),
        }
    }
}

/// Natural ordering for ticket ids: digit runs compare numerically (`file-2` < `file-10`).
/// Ties fall back to plain byte order so the ordering is total.
pub(crate) fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    let (mut i, mut j) = (0, 0);
    while i < ab.len() && j < bb.len() {
        if ab[i].is_ascii_digit() && bb[j].is_ascii_digit() {
            let si = i;
            while i < ab.len() && ab[i].is_ascii_digit() {
                i += 1;
            }
            let sj = j;
            while j < bb.len() && bb[j].is_ascii_digit() {
                j += 1;
            }
            let da = a[si..i].trim_start_matches('0');
            let db = b[sj..j].trim_start_matches('0');
            let ord = da.len().cmp(&db.len()).then_with(|| da.cmp(db));
            if ord != Ordering::Equal {
                return ord;
            }
        } else {
            if ab[i] != bb[j] {
                return ab[i].cmp(&bb[j]);
            }
            i += 1;
            j += 1;
        }
    }
    (ab.len() - i).cmp(&(bb.len() - j)).then_with(|| a.cmp(b))
}

/// Appends a markdown section to `body`, separated by one blank line (no leading blank lines
/// when `body` is empty).
pub(crate) fn append_section(body: &mut String, section: &str) {
    if !body.is_empty() {
        if !body.ends_with('\n') {
            body.push('\n');
        }
        body.push('\n');
    }
    body.push_str(section);
}

/// Lists the `*.md` regular files directly inside `dir`, skipping dot entries, sorted by name.
pub(crate) fn list_md_files(dir: &Path) -> Result<Vec<std::path::PathBuf>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(|| format!("cannot read {}", dir.display()))? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') || !name.ends_with(".md") {
            continue;
        }
        if entry.file_type()?.is_file() {
            out.push(entry.path());
        }
    }
    out.sort();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_frontmatter_handles_lf_crlf_eof_and_body_fences() {
        let (fm, body) = split_frontmatter("+++\nid = \"a\"\n+++\nbody\n+++\nmore\n").unwrap();
        assert_eq!(fm, "id = \"a\"\n");
        assert_eq!(body, "body\n+++\nmore\n");

        let (fm, body) = split_frontmatter("+++\r\nid = \"a\"\r\n+++\r\nline\r\n").unwrap();
        assert_eq!(fm, "id = \"a\"\r\n");
        assert_eq!(body, "line\r\n");

        let (fm, body) = split_frontmatter("+++\nid = \"a\"\n+++").unwrap();
        assert_eq!(fm, "id = \"a\"\n");
        assert_eq!(body, "");

        let (fm, body) = split_frontmatter("+++\n+++\n").unwrap();
        assert_eq!((fm, body), ("", ""));

        assert!(
            split_frontmatter("id = 1\n")
                .unwrap_err()
                .to_string()
                .contains("opening")
        );
        assert!(
            split_frontmatter("+++\nid = 1\n")
                .unwrap_err()
                .to_string()
                .contains("closing")
        );
        // `++++` is not a fence.
        assert!(split_frontmatter("+++\nid = 1\n++++\n").is_err());
    }

    #[test]
    fn natural_cmp_orders_digit_runs_numerically() {
        let mut ids = vec!["file-10", "file-2", "file-1", "T-3", "#12", "#2", "file-02"];
        ids.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(
            ids,
            vec!["#2", "#12", "T-3", "file-1", "file-02", "file-2", "file-10"]
        );
    }

    #[test]
    fn append_section_separates_with_one_blank_line() {
        let mut b = String::new();
        append_section(&mut b, "x\n");
        assert_eq!(b, "x\n");
        let mut b = "body".to_string();
        append_section(&mut b, "x\n");
        assert_eq!(b, "body\n\nx\n");
        let mut b = "body\n".to_string();
        append_section(&mut b, "x\n");
        assert_eq!(b, "body\n\nx\n");
    }
}
