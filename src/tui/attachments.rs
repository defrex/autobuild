//! Pending image attachments for the `@director` composer: pure dropped-path parsing, image
//! sniffing, bounded regular-file loading, containment-checked artifact persistence, and the
//! chip-strip layout.
//!
//! Everything that touches the filesystem here (`load_image_file`, `persist_attachments`) is
//! only ever called off the UI event loop (from the ingest worker) or from the synchronous,
//! repo-local send path. `App` only calls the pure [`lexical_image_path`].

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use ratatui::text::Span;

use crate::board::Attachment;

use super::composer::PendingAttachment;

/// Maximum size of a single pasted image (bytes actually read, not the stat'd length).
pub const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
/// Maximum number of pending images in one draft.
pub const MAX_PENDING_ATTACHMENTS: usize = 8;
/// Maximum combined size of all pending images in one draft.
pub const MAX_DRAFT_ATTACHMENT_BYTES: usize = 32 * 1024 * 1024;
/// Maximum display columns of one chip label before ellipsis truncation.
pub const CHIP_LABEL_MAX_COLS: usize = 24;

const IMAGE_EXTENSIONS: [&str; 5] = ["png", "jpg", "jpeg", "webp", "gif"];

/// Result of one asynchronous clipboard/dropped-path ingest request.
#[derive(Clone, PartialEq, Eq)]
pub enum IngestOutcome {
    /// An image to attach. `name` is the source file name for dropped/pasted paths and `None`
    /// for raw clipboard image data (the composer then assigns `image-N.<ext>`).
    Image {
        bytes: Vec<u8>,
        ext: &'static str,
        name: Option<String>,
    },
    /// Text to insert verbatim at the cursor (clipboard text, or the raw dropped text when the
    /// path turned out not to be a readable image).
    Text(String),
    Empty,
    TooLarge,
    Unavailable(String),
}

impl fmt::Debug for IngestOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Image { bytes, ext, name } => f
                .debug_struct("Image")
                .field("len", &bytes.len())
                .field("ext", ext)
                .field("name", name)
                .finish(),
            Self::Text(s) => f.debug_tuple("Text").field(s).finish(),
            Self::Empty => f.write_str("Empty"),
            Self::TooLarge => f.write_str("TooLarge"),
            Self::Unavailable(m) => f.debug_tuple("Unavailable").field(m).finish(),
        }
    }
}

/// Parses a pasted payload as a single local image file path **without touching the
/// filesystem**. Accepts absolute paths, one pair of matching outer quotes, `file://` URIs
/// (optionally with a `localhost` host, percent-decoded), backslash-escaped drag-and-drop paths,
/// and a leading `~/`. The path must end in a known image extension (case-insensitive).
pub fn lexical_image_path(text: &str) -> Option<PathBuf> {
    let trimmed = text.trim_matches(|c: char| c.is_whitespace());
    if trimmed.is_empty() || trimmed.contains('\n') || trimmed.contains('\r') {
        return None;
    }
    let unquoted = strip_outer_quotes(trimmed);
    if unquoted.is_empty() || unquoted.contains('\0') {
        return None;
    }

    let path_str = if let Some(rest) = unquoted.strip_prefix("file://") {
        let rest = rest.strip_prefix("localhost").unwrap_or(rest);
        if !rest.starts_with('/') {
            return None;
        }
        percent_decode(rest)?
    } else {
        unescape_backslashes(unquoted)
    };

    let expanded = if let Some(rest) = path_str.strip_prefix("~/") {
        let home = std::env::var_os("HOME")?;
        PathBuf::from(home).join(rest)
    } else {
        PathBuf::from(path_str)
    };

    if !expanded.is_absolute() {
        return None;
    }
    let ext = expanded.extension()?.to_str()?.to_ascii_lowercase();
    IMAGE_EXTENSIONS.contains(&ext.as_str()).then_some(expanded)
}

fn strip_outer_quotes(s: &str) -> &str {
    for q in ['\'', '"'] {
        if s.len() >= 2 && s.starts_with(q) && s.ends_with(q) {
            return &s[1..s.len() - 1];
        }
    }
    s
}

fn unescape_backslashes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = bytes.get(i + 1..i + 3)?;
            let hex = std::str::from_utf8(hex).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    let decoded = String::from_utf8(out).ok()?;
    (!decoded.contains('\0')).then_some(decoded)
}

/// Recognizes PNG, JPEG, GIF, and WEBP by magic bytes, returning the canonical extension.
pub fn sniff_image_ext(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("jpg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("gif")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("webp")
    } else {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedImage {
    pub bytes: Vec<u8>,
    pub ext: &'static str,
    /// Source file name (display only; never used in the persisted path).
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadError {
    NotFound,
    NotRegular,
    TooLarge,
    NotImage,
    Io(String),
}

/// Loads an image from a dropped/pasted path, reading at most `cap + 1` bytes from an opened
/// regular file. Must only run on the ingest worker (a stalled mount can block it).
pub fn load_image_file(path: &Path, cap: usize) -> Result<LoadedImage, LoadError> {
    load_image_file_inner(path, cap, || {})
}

fn load_image_file_inner(
    path: &Path,
    cap: usize,
    after_metadata: impl FnOnce(),
) -> Result<LoadedImage, LoadError> {
    let (file, len) = open_regular(path)?;
    // The stat'd length is only an early reject; the cap is enforced on bytes actually read.
    if len > cap as u64 {
        return Err(LoadError::TooLarge);
    }
    after_metadata();
    let bytes = read_capped(file, cap)?;
    let ext = sniff_image_ext(&bytes).ok_or(LoadError::NotImage)?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| format!("image.{ext}"));
    Ok(LoadedImage { bytes, ext, name })
}

/// Opens `path` without blocking on FIFOs (`O_NONBLOCK` on Unix) and checks the **opened
/// handle** is a regular file, returning it with its current length.
fn open_regular(path: &Path) -> Result<(File, u64), LoadError> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NONBLOCK);
    }
    let file = opts.open(path).map_err(|e| match e.kind() {
        ErrorKind::NotFound => LoadError::NotFound,
        _ => LoadError::Io(e.to_string()),
    })?;
    let meta = file.metadata().map_err(|e| LoadError::Io(e.to_string()))?;
    if !meta.is_file() {
        return Err(LoadError::NotRegular);
    }
    Ok((file, meta.len()))
}

/// Reads at most `cap + 1` bytes; more than `cap` bytes is `TooLarge`.
fn read_capped<R: Read>(r: R, cap: usize) -> Result<Vec<u8>, LoadError> {
    let mut buf = Vec::new();
    r.take(cap as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| LoadError::Io(e.to_string()))?;
    if buf.len() > cap {
        return Err(LoadError::TooLarge);
    }
    Ok(buf)
}

/// Creates (if needed) and returns the canonical `.autobuild/artifacts/attachments` directory,
/// checking containment of every level **before** creating anything inside it.
pub fn prepare_attachments_dir(repo_root: &Path) -> Result<PathBuf> {
    prepare_dir(repo_root, false)
}
fn prepare_dir(repo_root: &Path, profile: bool) -> Result<PathBuf> {
    let canon_repo = fs::canonicalize(repo_root).context("failed to canonicalize repo root")?;
    let mut cur = canon_repo.clone();
    let mut canon_artifacts: Option<PathBuf> = None;
    let mut rel = PathBuf::new();
    for seg in [".autobuild", "artifacts", "attachments"]
        .into_iter()
        .skip(usize::from(profile))
    {
        rel.push(seg);
        let candidate = cur.join(seg);
        match fs::symlink_metadata(&candidate) {
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => match fs::create_dir(&candidate) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(e) => {
                    return Err(e).with_context(|| format!("failed to create {}", rel.display()));
                }
            },
            Err(e) => return Err(e).with_context(|| format!("failed to stat {}", rel.display())),
        }
        let canon = fs::canonicalize(&candidate)
            .with_context(|| format!("failed to resolve {}", rel.display()))?;
        let escapes = !canon.starts_with(&canon_repo)
            || canon_artifacts
                .as_ref()
                .is_some_and(|arts| !canon.starts_with(arts));
        if escapes {
            bail!(
                "{} escapes repository (resolves to {})",
                rel.display(),
                canon.display()
            );
        }
        if !fs::metadata(&canon).map(|m| m.is_dir()).unwrap_or(false) {
            bail!("{} is not a directory", rel.display());
        }
        if seg == "artifacts" {
            canon_artifacts = Some(canon.clone());
        }
        cur = canon;
    }
    Ok(cur)
}

#[cfg(test)]
thread_local! {
    /// Test-only queue of overrides for the next persisted file names (exercises final-name
    /// symlinks). Each persisted file pops one entry; an empty queue means random names.
    static FORCED_NAMES: std::cell::RefCell<std::collections::VecDeque<String>> =
        const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
}

#[cfg(test)]
pub(crate) fn force_next_attachment_name(name: Option<&str>) {
    force_next_attachment_names(name.as_slice());
}

/// Replaces the forced-name queue: the next `names.len()` persisted files use these names in
/// order (an empty slice clears the queue).
#[cfg(test)]
pub(crate) fn force_next_attachment_names(names: &[&str]) {
    FORCED_NAMES.with(|f| *f.borrow_mut() = names.iter().map(|n| n.to_string()).collect());
}

fn next_attachment_file_name(ext: &str) -> String {
    #[cfg(test)]
    if let Some(name) = FORCED_NAMES.with(|f| f.borrow_mut().pop_front()) {
        return name;
    }
    let id = uuid::Uuid::new_v4().simple().to_string();
    format!("img_{}.{ext}", &id[..16])
}

/// Persists pending images under `.autobuild/artifacts/attachments/img_<id>.<ext>` and returns
/// the Board attachments plus the files written. On any failure, files written by this call are
/// removed (best effort).
///
/// Containment guarantee and its accepted limit: [`prepare_attachments_dir`] canonicalizes every
/// ancestor level before creating anything in it, and each file is created with
/// `O_EXCL` + `O_NOFOLLOW`, so a statically escaping ancestor symlink or a symlink at the final
/// name is refused. A concurrent writer inside the repository that swaps an ancestor directory
/// for a symlink *after* validation (directory-swap TOCTOU) is out of scope; closing that race
/// would need `openat`-style dirfd traversal, which was deliberately not adopted.
pub fn persist_attachments(
    repo_root: &Path,
    pending: &[PendingAttachment],
) -> Result<(Vec<Attachment>, Vec<PathBuf>)> {
    persist_in(repo_root, pending, false)
}
pub(super) fn persist_in(
    repo_root: &Path,
    pending: &[PendingAttachment],
    profile: bool,
) -> Result<(Vec<Attachment>, Vec<PathBuf>)> {
    if pending.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let dir = prepare_dir(repo_root, profile)?;
    let mut atts = Vec::with_capacity(pending.len());
    let mut written: Vec<PathBuf> = Vec::with_capacity(pending.len());
    for p in pending {
        let ext = sniff_image_ext(&p.bytes).unwrap_or(p.ext);
        let name = next_attachment_file_name(ext);
        let path = dir.join(&name);
        if let Err(e) = write_new_file(&path, &p.bytes) {
            remove_written(&written);
            return Err(e).with_context(|| {
                format!("failed to write .autobuild/artifacts/attachments/{name}")
            });
        }
        written.push(path);
        atts.push(Attachment {
            kind: "image".to_string(),
            reference: format!("attachments/{name}"),
        });
    }
    Ok((atts, written))
}

fn write_new_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut f = opts.open(path)?;
    if let Err(e) = f.write_all(bytes).and_then(|_| f.flush()) {
        drop(f);
        let _ = fs::remove_file(path);
        return Err(e);
    }
    Ok(())
}

/// Best-effort removal of files written for a failed send.
pub fn remove_written(paths: &[PathBuf]) {
    for p in paths {
        let _ = fs::remove_file(p);
    }
}

/// Formats a byte count compactly for notices (`245 KB`, `1.2 MB`).
pub fn human_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{} KB", bytes.div_ceil(1024))
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// One rendered attachment chip on the composer's strip row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chip {
    /// Index into the pending attachment list.
    pub idx: usize,
    /// Column offset of the chip's `[` relative to the strip start.
    pub x: u16,
    /// Truncated label (without brackets or `×`).
    pub label: String,
    /// Column offset of the 2-cell `×]` remove hit region.
    pub remove_x: u16,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChipLayout {
    pub chips: Vec<Chip>,
    /// `(x, text)` of a trailing `+N more` marker when not every chip fits.
    pub overflow: Option<(u16, String)>,
}

/// Width of the `[label ×]` chip for a label of `label_w` display columns.
fn chip_width(label_w: usize) -> usize {
    label_w + 4
}

fn truncate_label(name: &str, max_cols: usize) -> String {
    if Span::raw(name).width() <= max_cols {
        return name.to_string();
    }
    let mut out = String::new();
    let mut w = 0usize;
    for ch in name.chars() {
        let mut buf = [0u8; 4];
        let cw = Span::raw(&*ch.encode_utf8(&mut buf)).width();
        if w + cw + 1 > max_cols {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out.push('…');
    out
}

/// Lays out `[name ×]` chips first-fit across `width` columns, reserving room for a
/// `+N more` marker when not every chip fits.
pub fn layout_chips(names: &[&str], width: u16) -> ChipLayout {
    let width = width as usize;
    let labels: Vec<String> = names
        .iter()
        .map(|n| truncate_label(n, CHIP_LABEL_MAX_COLS))
        .collect();
    let widths: Vec<usize> = labels
        .iter()
        .map(|l| chip_width(Span::raw(l.as_str()).width()))
        .collect();

    // Greedy placement: (start x, index) for each chip that fits.
    let mut placed: Vec<(usize, usize)> = Vec::new();
    let mut used = 0usize;
    for (i, &w) in widths.iter().enumerate() {
        let start = if placed.is_empty() { 0 } else { used + 1 };
        if start + w > width {
            break;
        }
        placed.push((start, i));
        used = start + w;
    }

    let mut overflow = None;
    if placed.len() < names.len() {
        loop {
            let hidden = names.len() - placed.len();
            let marker = format!("+{hidden} more");
            let marker_w = marker.chars().count();
            let start = if placed.is_empty() { 0 } else { used + 1 };
            if start + marker_w <= width || placed.is_empty() {
                let text: String = marker.chars().take(width.saturating_sub(start)).collect();
                if !text.is_empty() {
                    overflow = Some((start as u16, text));
                }
                break;
            }
            placed.pop();
            used = placed.last().map(|&(x, i)| x + widths[i]).unwrap_or(0);
        }
    }

    let chips = placed
        .into_iter()
        .map(|(x, i)| {
            let label_w = Span::raw(labels[i].as_str()).width();
            Chip {
                idx: i,
                x: x as u16,
                label: labels[i].clone(),
                remove_x: (x + 2 + label_w) as u16,
            }
        })
        .collect();
    ChipLayout { chips, overflow }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const PNG_HEADER: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

    fn png_bytes(len: usize) -> Vec<u8> {
        let mut v = PNG_HEADER.to_vec();
        v.resize(len.max(PNG_HEADER.len()), 7);
        v
    }

    #[test]
    fn lexical_image_path_accepts_drag_and_drop_forms() {
        let cases = [
            ("/tmp/a.png", "/tmp/a.png"),
            ("'/tmp/a b.png'", "/tmp/a b.png"),
            ("\"/tmp/a b.jpg\"", "/tmp/a b.jpg"),
            ("/tmp/a\\ b.webp", "/tmp/a b.webp"),
            ("file:///tmp/a%20b.png", "/tmp/a b.png"),
            ("file://localhost/tmp/x.gif", "/tmp/x.gif"),
            ("/tmp/a.png\n", "/tmp/a.png"),
            ("  /tmp/shot.PNG  ", "/tmp/shot.PNG"),
            ("/tmp/photo.JPEG", "/tmp/photo.JPEG"),
        ];
        for (input, want) in cases {
            assert_eq!(
                lexical_image_path(input),
                Some(PathBuf::from(want)),
                "input {input:?}"
            );
        }
        if let Some(home) = std::env::var_os("HOME") {
            assert_eq!(
                lexical_image_path("~/Desktop/s.png"),
                Some(PathBuf::from(home).join("Desktop/s.png"))
            );
        }
    }

    #[test]
    fn lexical_image_path_rejects_non_paths() {
        for input in [
            "",
            "relative/a.png",
            "/tmp/a.txt",
            "/tmp/a.png\n/tmp/b.png",
            "look at /tmp/a.png please",
            "file:///tmp/a%2.png",
            "file:///tmp/a%zz.png",
            "file://host/tmp/a.png",
            "/tmp/noext",
            "   ",
        ] {
            assert_eq!(lexical_image_path(input), None, "input {input:?}");
        }
    }

    #[test]
    fn sniff_recognizes_magic_numbers() {
        assert_eq!(sniff_image_ext(&png_bytes(32)), Some("png"));
        assert_eq!(sniff_image_ext(&[0xFF, 0xD8, 0xFF, 0xE0, 0]), Some("jpg"));
        assert_eq!(sniff_image_ext(b"GIF89a....."), Some("gif"));
        assert_eq!(sniff_image_ext(b"GIF87a....."), Some("gif"));
        assert_eq!(sniff_image_ext(b"RIFF\0\0\0\0WEBPVP8 "), Some("webp"));
        assert_eq!(sniff_image_ext(b"hello world"), None);
        assert_eq!(sniff_image_ext(b""), None);
        assert_eq!(sniff_image_ext(b"RIFF\0\0\0\0WAVE"), None);
    }

    #[test]
    fn read_capped_enforces_cap_on_bytes_read() {
        assert_eq!(
            read_capped(Cursor::new(vec![1u8; 64]), 64).unwrap().len(),
            64
        );
        assert_eq!(
            read_capped(Cursor::new(vec![1u8; 65]), 64),
            Err(LoadError::TooLarge)
        );

        /// Yields exactly `cap` bytes first, then more bytes in later reads (a file that grew
        /// after it was stat'd).
        struct Growing {
            delivered: usize,
        }
        impl Read for Growing {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let limit = if self.delivered < 64 { 64 } else { 72 };
                let n = (limit - self.delivered.min(limit)).min(buf.len());
                buf[..n].fill(1);
                self.delivered += n;
                Ok(n)
            }
        }
        assert_eq!(
            read_capped(Growing { delivered: 0 }, 64),
            Err(LoadError::TooLarge)
        );
    }

    #[test]
    fn load_image_file_accepts_regular_png_and_rejects_bad_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("shot.png");
        fs::write(&png, png_bytes(100)).unwrap();
        let img = load_image_file(&png, 1024).unwrap();
        assert_eq!(img.ext, "png");
        assert_eq!(img.name, "shot.png");
        assert_eq!(img.bytes.len(), 100);

        // Sparse oversized file: rejected by the early stat check without reading.
        let sparse = dir.path().join("huge.png");
        let f = File::create(&sparse).unwrap();
        f.set_len(MAX_IMAGE_BYTES as u64 * 4).unwrap();
        drop(f);
        assert_eq!(
            load_image_file(&sparse, MAX_IMAGE_BYTES),
            Err(LoadError::TooLarge)
        );

        let txt = dir.path().join("notes.png");
        fs::write(&txt, "just text").unwrap();
        assert_eq!(load_image_file(&txt, 1024), Err(LoadError::NotImage));

        let sub = dir.path().join("dir.png");
        fs::create_dir(&sub).unwrap();
        assert_eq!(load_image_file(&sub, 1024), Err(LoadError::NotRegular));

        assert_eq!(
            load_image_file(&dir.path().join("missing.png"), 1024),
            Err(LoadError::NotFound)
        );
    }

    #[test]
    fn load_image_file_enforces_cap_when_file_grows_after_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("grow.png");
        fs::write(&png, png_bytes(100)).unwrap();
        let grow_path = png.clone();
        let res = load_image_file_inner(&png, 1024, move || {
            let mut f = OpenOptions::new().append(true).open(&grow_path).unwrap();
            f.write_all(&[9u8; 4096]).unwrap();
        });
        assert_eq!(res, Err(LoadError::TooLarge));
    }

    #[cfg(unix)]
    #[test]
    fn load_image_file_rejects_fifo_without_blocking() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe.png");
        let c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        let fifo_path = fifo.clone();
        std::thread::spawn(move || {
            let _ = tx.send(load_image_file(&fifo_path, 1024));
        });
        let res = rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("FIFO load must not block");
        assert_eq!(res, Err(LoadError::NotRegular));
    }

    fn pending(bytes: Vec<u8>) -> PendingAttachment {
        PendingAttachment {
            display_name: "image-1.png".to_string(),
            ext: "png",
            bytes,
        }
    }

    #[test]
    fn persist_attachments_writes_under_attachments_dir() {
        let repo = tempfile::tempdir().unwrap();
        let bytes = png_bytes(64);
        let (atts, written) = persist_attachments(repo.path(), &[pending(bytes.clone())]).unwrap();
        assert_eq!(atts.len(), 1);
        assert_eq!(atts[0].kind, "image");
        assert!(atts[0].reference.starts_with("attachments/img_"));
        assert!(atts[0].reference.ends_with(".png"));
        assert_eq!(written.len(), 1);
        assert_eq!(fs::read(&written[0]).unwrap(), bytes);
        let canon_dir =
            fs::canonicalize(repo.path().join(".autobuild/artifacts/attachments")).unwrap();
        assert!(written[0].starts_with(&canon_dir));
    }

    #[cfg(unix)]
    #[test]
    fn prepare_attachments_dir_refuses_escaping_symlinks() {
        use std::os::unix::fs::symlink;
        // (a) artifacts symlinked outside.
        let repo = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::create_dir_all(repo.path().join(".autobuild")).unwrap();
        symlink(outside.path(), repo.path().join(".autobuild/artifacts")).unwrap();
        let err = persist_attachments(repo.path(), &[pending(png_bytes(32))]).unwrap_err();
        assert!(format!("{err:#}").contains("escapes"), "{err:#}");
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);

        // (b) attachments symlinked outside.
        let repo = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::create_dir_all(repo.path().join(".autobuild/artifacts")).unwrap();
        symlink(
            outside.path(),
            repo.path().join(".autobuild/artifacts/attachments"),
        )
        .unwrap();
        let err = persist_attachments(repo.path(), &[pending(png_bytes(32))]).unwrap_err();
        assert!(format!("{err:#}").contains("escapes"), "{err:#}");
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn persist_refuses_symlink_at_final_name_and_cleans_up_earlier_writes() {
        use std::os::unix::fs::symlink;
        let repo = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let dir = prepare_attachments_dir(repo.path()).unwrap();
        symlink(outside.path().join("target.png"), dir.join("img_evil.png")).unwrap();

        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                force_next_attachment_names(&[]);
            }
        }
        let _reset = Reset;
        // ONE call with two images: the first lands on a fresh name, the second is forced onto
        // the dangling symlink, so the failure happens after the first file was written.
        force_next_attachment_names(&["img_first.png", "img_evil.png"]);
        let pend = [pending(png_bytes(32)), pending(png_bytes(48))];
        let err = persist_attachments(repo.path(), &pend).unwrap_err();
        eprintln!("final-name refusal: {err:#}");

        // The earlier write from the same call was rolled back.
        assert!(
            !dir.join("img_first.png").exists(),
            "first image must be removed when a later write fails"
        );
        // Nothing was written through the symlink.
        assert!(!outside.path().join("target.png").exists());
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
        // Only the dangling symlink remains in the attachments dir.
        let left: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, vec![std::ffi::OsString::from("img_evil.png")]);
    }

    #[test]
    fn layout_chips_fits_and_overflows() {
        let one = layout_chips(&["image-1.png"], 40);
        assert_eq!(one.chips.len(), 1);
        assert_eq!(one.chips[0].x, 0);
        assert_eq!(one.chips[0].label, "image-1.png");
        // `[image-1.png ×]`: `×` sits after `[`, the label and a space.
        assert_eq!(one.chips[0].remove_x, 13);
        assert!(one.overflow.is_none());

        let names = ["image-1.png", "image-2.png", "image-3.png", "image-4.png"];
        let narrow = layout_chips(&names, 40);
        assert!(narrow.chips.len() < names.len());
        let (mx, marker) = narrow.overflow.clone().expect("overflow marker");
        assert_eq!(
            marker,
            format!("+{} more", names.len() - narrow.chips.len())
        );
        let last = narrow.chips.last().unwrap();
        assert!(mx as usize > last.remove_x as usize + 1);
        assert!(mx as usize + marker.len() <= 40);

        let wide = layout_chips(&names, 200);
        assert_eq!(wide.chips.len(), 4);
        assert!(wide.overflow.is_none());
        assert_eq!(wide.chips[1].x, 16);

        let long = layout_chips(&["a-very-long-screenshot-file-name-2026.png"], 80);
        assert_eq!(
            Span::raw(long.chips[0].label.as_str()).width(),
            CHIP_LABEL_MAX_COLS
        );
        assert!(long.chips[0].label.ends_with('…'));

        let wide_chars = layout_chips(&["日本語日本語日本語日本語日本語.png"], 80);
        assert!(Span::raw(wide_chars.chips[0].label.as_str()).width() <= CHIP_LABEL_MAX_COLS);

        // Too narrow for any chip: marker only, truncated to width.
        let tiny = layout_chips(&names, 5);
        assert!(tiny.chips.is_empty());
        assert_eq!(tiny.overflow, Some((0, "+4 mo".to_string())));
    }

    #[test]
    fn human_size_is_compact() {
        assert_eq!(human_size(10), "10 B");
        assert_eq!(human_size(245 * 1024), "245 KB");
        assert_eq!(human_size(3 * 1024 * 1024 / 2), "1.5 MB");
    }
}
