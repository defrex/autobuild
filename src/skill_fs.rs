//! Fail-closed filesystem access for the live and pristine skill trees (ADR 017).
//!
//! Every read, write and delete Autobuild performs under `.agents/skills/` (and every read of
//! skill-upgrade evidence artifacts) goes through this module. Paths are given relative to a
//! `root` (a repository or worktree toplevel); nothing above `root` is inspected.
//!
//! - Ancestors must be real directories. A symlink (including a dangling one), a regular file or
//!   any other node in an ancestor position is [`PathFault::Redirected`].
//! - A leaf symlink is `Redirected`; a directory, FIFO, socket or device leaf is
//!   [`PathFault::NotAFile`]. Regular files are opened with `O_NOFOLLOW` and re-checked against
//!   the `lstat` identity before reading.
//! - Any other I/O error is [`PathFault::Io`]; it is never treated as "absent".
//!
//! Writes go through a temp file in the verified directory followed by a rename, after checking
//! that the leaf still holds the expected bytes. This never writes through a link and never
//! leaves a partial file, but it is **not a lock**: a concurrent writer racing between the check
//! and the rename is not detected.

use std::fmt;
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};

/// A probed leaf.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Node {
    Absent,
    File(Vec<u8>),
}

impl Node {
    pub fn bytes(&self) -> Option<&[u8]> {
        match self {
            Node::Absent => None,
            Node::File(b) => Some(b),
        }
    }

    pub fn is_absent(&self) -> bool {
        matches!(self, Node::Absent)
    }
}

/// A probed directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirNode {
    Absent,
    Dir,
}

/// What a write or delete expects to find at the leaf before acting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expect<'a> {
    Absent,
    Bytes(&'a [u8]),
}

impl<'a> Expect<'a> {
    pub fn from_node(node: &'a Node) -> Self {
        match node {
            Node::Absent => Expect::Absent,
            Node::File(b) => Expect::Bytes(b),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathFault {
    /// A symlink, file or other non-directory where a real directory (ancestor) or a regular
    /// file (leaf) must be; `kind` describes what was found (e.g. `a dangling symlink`).
    Redirected { path: String, kind: String },
    /// A directory, FIFO, socket or device where a regular file must be.
    NotAFile { path: String, kind: String },
    /// Any other I/O failure; never treated as absent.
    Io { path: String, err: String },
    /// The leaf no longer holds the expected bytes at write/delete time.
    Changed { path: String },
}

impl PathFault {
    pub fn path(&self) -> &str {
        match self {
            PathFault::Redirected { path, .. }
            | PathFault::NotAFile { path, .. }
            | PathFault::Io { path, .. }
            | PathFault::Changed { path } => path,
        }
    }

    /// `true` for unsafe-path faults (`Redirected` / `NotAFile`); `false` for I/O and races.
    pub fn is_unsafe_path(&self) -> bool {
        matches!(
            self,
            PathFault::Redirected { .. } | PathFault::NotAFile { .. }
        )
    }
}

impl fmt::Display for PathFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PathFault::Redirected { path, kind } | PathFault::NotAFile { path, kind } => {
                write!(f, "{path} is {kind}")
            }
            PathFault::Io { path, err } => write!(f, "{path}: {err}"),
            PathFault::Changed { path } => write!(f, "{path} changed during the run"),
        }
    }
}

impl std::error::Error for PathFault {}

/// Splits a `/`-separated relative path into validated components.
fn components(rel: &str) -> Result<Vec<&str>, PathFault> {
    let parts: Vec<&str> = rel.split('/').collect();
    let valid = !rel.is_empty()
        && parts
            .iter()
            .all(|p| !p.is_empty() && *p != "." && *p != ".." && !p.contains('\\'));
    if !valid || Path::new(rel).is_absolute() {
        return Err(PathFault::Io {
            path: rel.to_string(),
            err: "invalid relative path".to_string(),
        });
    }
    Ok(parts)
}

fn io_fault(path: &str, err: &std::io::Error) -> PathFault {
    PathFault::Io {
        path: path.to_string(),
        err: err.to_string(),
    }
}

fn describe_symlink(full: &Path) -> String {
    match fs::metadata(full) {
        Ok(_) => "a symlink".to_string(),
        Err(_) => "a dangling symlink".to_string(),
    }
}

fn describe_non_dir(full: &Path, meta: &fs::Metadata) -> String {
    let ft = meta.file_type();
    if ft.is_symlink() {
        describe_symlink(full)
    } else if ft.is_file() {
        "a file, not a directory".to_string()
    } else {
        "not a directory".to_string()
    }
}

fn describe_non_file(meta: &fs::Metadata) -> String {
    let ft = meta.file_type();
    if ft.is_dir() {
        return "a directory, not a file".to_string();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if ft.is_fifo() {
            return "a FIFO, not a regular file".to_string();
        }
        if ft.is_socket() {
            return "a socket, not a regular file".to_string();
        }
        if ft.is_block_device() || ft.is_char_device() {
            return "a device, not a regular file".to_string();
        }
    }
    "not a regular file".to_string()
}

/// Checks the ancestors `parts[..n]` are real directories. `Ok(false)` means one is absent.
fn ancestors_ok(root: &Path, parts: &[&str]) -> Result<bool, PathFault> {
    let mut full = root.to_path_buf();
    for i in 0..parts.len() {
        full.push(parts[i]);
        let shown = parts[..=i].join("/");
        match fs::symlink_metadata(&full) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(meta) => {
                return Err(PathFault::Redirected {
                    path: shown,
                    kind: describe_non_dir(&full, &meta),
                });
            }
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(io_fault(&shown, &err)),
        }
    }
    Ok(true)
}

/// Probes the directory at `rel`: every component (including the leaf) must be a real directory
/// or absent.
pub fn probe_dir(root: &Path, rel: &str) -> Result<DirNode, PathFault> {
    let parts = components(rel)?;
    if ancestors_ok(root, &parts)? {
        Ok(DirNode::Dir)
    } else {
        Ok(DirNode::Absent)
    }
}

/// Probes that `rel` is absent or a regular file, without reading it or following links anywhere
/// along the path: `Ok(true)` for a regular file, `Ok(false)` when absent.
pub fn probe_file(root: &Path, rel: &str) -> Result<bool, PathFault> {
    let parts = components(rel)?;
    let (_, ancestors) = parts.split_last().expect("non-empty components");
    if !ancestors_ok(root, ancestors)? {
        return Ok(false);
    }
    let full = root.join(rel);
    let meta = match fs::symlink_metadata(&full) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(io_fault(rel, &err)),
    };
    let ft = meta.file_type();
    if ft.is_symlink() {
        return Err(PathFault::Redirected {
            path: rel.to_string(),
            kind: describe_symlink(&full),
        });
    }
    if !ft.is_file() {
        return Err(PathFault::NotAFile {
            path: rel.to_string(),
            kind: describe_non_file(&meta),
        });
    }
    Ok(true)
}

/// Probes the regular file at `rel` without following links anywhere along the path.
pub fn probe(root: &Path, rel: &str) -> Result<Node, PathFault> {
    let parts = components(rel)?;
    let (leaf, ancestors) = parts.split_last().expect("non-empty components");
    if !ancestors_ok(root, ancestors)? {
        return Ok(Node::Absent);
    }
    let full = root.join(rel);
    let meta = match fs::symlink_metadata(&full) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Node::Absent),
        Err(err) => return Err(io_fault(rel, &err)),
    };
    let _ = leaf;
    let ft = meta.file_type();
    if ft.is_symlink() {
        return Err(PathFault::Redirected {
            path: rel.to_string(),
            kind: describe_symlink(&full),
        });
    }
    if !ft.is_file() {
        return Err(PathFault::NotAFile {
            path: rel.to_string(),
            kind: describe_non_file(&meta),
        });
    }
    read_regular(&full, rel, &meta).map(Node::File)
}

#[cfg(unix)]
fn read_regular(full: &Path, rel: &str, lmeta: &fs::Metadata) -> Result<Vec<u8>, PathFault> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(full)
        .map_err(|err| {
            if err.raw_os_error() == Some(libc::ELOOP) {
                PathFault::Redirected {
                    path: rel.to_string(),
                    kind: "a symlink".to_string(),
                }
            } else {
                io_fault(rel, &err)
            }
        })?;
    let fmeta = file.metadata().map_err(|err| io_fault(rel, &err))?;
    if fmeta.dev() != lmeta.dev() || fmeta.ino() != lmeta.ino() || !fmeta.file_type().is_file() {
        return Err(PathFault::Redirected {
            path: rel.to_string(),
            kind: "replaced while being read".to_string(),
        });
    }
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)
        .map_err(|err| io_fault(rel, &err))?;
    Ok(buf)
}

#[cfg(not(unix))]
fn read_regular(full: &Path, rel: &str, _lmeta: &fs::Metadata) -> Result<Vec<u8>, PathFault> {
    fs::read(full).map_err(|err| io_fault(rel, &err))
}

/// Lists every regular file under the directory `rel_dir` (recursively), returning
/// `/`-separated paths relative to `rel_dir`, sorted. An absent directory yields an empty list.
/// Any symlink, special file or unreadable entry is a fault.
pub fn walk_files(root: &Path, rel_dir: &str) -> Result<Vec<(String, Vec<u8>)>, PathFault> {
    let mut out = Vec::new();
    if probe_dir(root, rel_dir)? == DirNode::Absent {
        return Ok(out);
    }
    walk_into(root, rel_dir, "", &mut out)?;
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn walk_into(
    root: &Path,
    rel_dir: &str,
    prefix: &str,
    out: &mut Vec<(String, Vec<u8>)>,
) -> Result<(), PathFault> {
    let dir_rel = if prefix.is_empty() {
        rel_dir.to_string()
    } else {
        format!("{rel_dir}/{prefix}")
    };
    let rd = fs::read_dir(root.join(&dir_rel)).map_err(|err| io_fault(&dir_rel, &err))?;
    let mut names = Vec::new();
    for entry in rd {
        let entry = entry.map_err(|err| io_fault(&dir_rel, &err))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return Err(PathFault::Io {
                path: format!("{dir_rel}/{}", entry.file_name().to_string_lossy()),
                err: "non-UTF-8 file name".to_string(),
            });
        };
        let ft = entry
            .file_type()
            .map_err(|err| io_fault(&format!("{dir_rel}/{name}"), &err))?;
        names.push((name.to_string(), ft));
    }
    names.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, ft) in names {
        let child = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        let child_rel = format!("{rel_dir}/{child}");
        if ft.is_dir() {
            walk_into(root, rel_dir, &child, out)?;
        } else if ft.is_file() {
            match probe(root, &child_rel)? {
                Node::File(bytes) => out.push((child, bytes)),
                Node::Absent => {
                    return Err(PathFault::Changed { path: child_rel });
                }
            }
        } else {
            // Symlink or special file: let `probe` produce the precise fault.
            match probe(root, &child_rel) {
                Err(fault) => return Err(fault),
                Ok(_) => return Err(PathFault::Changed { path: child_rel }),
            }
        }
    }
    Ok(())
}

/// Creates missing ancestors of `rel` one component at a time (re-checking each), requiring every
/// existing one to be a real directory.
fn ensure_ancestors(root: &Path, parts: &[&str]) -> Result<(), PathFault> {
    let mut full = root.to_path_buf();
    for i in 0..parts.len() {
        full.push(parts[i]);
        let shown = parts[..=i].join("/");
        match fs::symlink_metadata(&full) {
            Ok(meta) if meta.file_type().is_dir() => continue,
            Ok(meta) => {
                return Err(PathFault::Redirected {
                    path: shown,
                    kind: describe_non_dir(&full, &meta),
                });
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(io_fault(&shown, &err)),
        }
        match fs::create_dir(&full) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
            Err(err) => return Err(io_fault(&shown, &err)),
        }
        match fs::symlink_metadata(&full) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(meta) => {
                return Err(PathFault::Redirected {
                    path: shown,
                    kind: describe_non_dir(&full, &meta),
                });
            }
            Err(err) => return Err(io_fault(&shown, &err)),
        }
    }
    Ok(())
}

fn check_expect(found: &Node, expect: Expect<'_>, rel: &str) -> Result<(), PathFault> {
    let ok = match (found, expect) {
        (Node::Absent, Expect::Absent) => true,
        (Node::File(b), Expect::Bytes(e)) => b.as_slice() == e,
        _ => false,
    };
    if ok {
        Ok(())
    } else {
        Err(PathFault::Changed {
            path: rel.to_string(),
        })
    }
}

/// Atomically writes `bytes` to the regular file at `rel`, creating missing parent directories,
/// after verifying the leaf still matches `expect`. New files get mode 0644; overwrites keep the
/// existing file's mode.
pub fn write_file(
    root: &Path,
    rel: &str,
    bytes: &[u8],
    expect: Expect<'_>,
) -> Result<(), PathFault> {
    let parts = components(rel)?;
    let (_, ancestors) = parts.split_last().expect("non-empty components");
    ensure_ancestors(root, ancestors)?;
    let found = probe(root, rel)?;
    check_expect(&found, expect, rel)?;

    let full = root.join(rel);
    let dir = full.parent().expect("leaf has a parent");
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        match &found {
            Node::File(_) => fs::symlink_metadata(&full)
                .map(|m| m.permissions().mode() & 0o7777)
                .unwrap_or(0o644),
            Node::Absent => 0o644,
        }
    };
    let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|err| io_fault(rel, &err))?;
    tmp.write_all(bytes).map_err(|err| io_fault(rel, &err))?;
    tmp.as_file()
        .sync_all()
        .map_err(|err| io_fault(rel, &err))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(mode))
            .map_err(|err| io_fault(rel, &err))?;
    }
    tmp.persist(&full)
        .map_err(|err| io_fault(rel, &err.error))?;
    Ok(())
}

/// Creates the regular file at `rel` with `bytes`, never replacing anything: every ancestor must
/// already be a real directory (none is created), the leaf must be absent, and the temp file is
/// persisted with a no-clobber link, so an entry that appears in a race is never overwritten
/// ([`PathFault::Changed`]). New files get mode 0644.
pub fn create_file(root: &Path, rel: &str, bytes: &[u8]) -> Result<(), PathFault> {
    let parts = components(rel)?;
    let (_, ancestors) = parts.split_last().expect("non-empty components");
    if !ancestors_ok(root, ancestors)? {
        return Err(PathFault::Io {
            path: rel.to_string(),
            err: "parent directory is missing".to_string(),
        });
    }
    let found = probe(root, rel)?;
    check_expect(&found, Expect::Absent, rel)?;

    let full = root.join(rel);
    let dir = full.parent().expect("leaf has a parent");
    let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|err| io_fault(rel, &err))?;
    tmp.write_all(bytes).map_err(|err| io_fault(rel, &err))?;
    tmp.as_file()
        .sync_all()
        .map_err(|err| io_fault(rel, &err))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o644))
            .map_err(|err| io_fault(rel, &err))?;
    }
    tmp.persist_noclobber(&full).map_err(|err| {
        if err.error.kind() == ErrorKind::AlreadyExists {
            PathFault::Changed {
                path: rel.to_string(),
            }
        } else {
            io_fault(rel, &err.error)
        }
    })?;
    Ok(())
}

/// Deletes the regular file at `rel` after verifying it still holds `expect`. Afterwards removes
/// now-empty directories between the leaf and `prune_until` (a `/`-separated ancestor prefix of
/// `rel`, exclusive), re-verifying each is a real directory.
pub fn remove_file(
    root: &Path,
    rel: &str,
    expect: Expect<'_>,
    prune_until: &str,
) -> Result<(), PathFault> {
    let parts = components(rel)?;
    let found = probe(root, rel)?;
    check_expect(&found, expect, rel)?;
    if found.is_absent() {
        return Ok(());
    }
    let full = root.join(rel);
    fs::remove_file(&full).map_err(|err| io_fault(rel, &err))?;

    let stop = components(prune_until).map(|p| p.len()).unwrap_or(0);
    let mut n = parts.len() - 1;
    while n > stop {
        let dir_rel = parts[..n].join("/");
        if probe_dir(root, &dir_rel)? != DirNode::Dir {
            break;
        }
        match fs::remove_dir(root.join(&dir_rel)) {
            Ok(()) => {}
            Err(_) => break, // not empty (or raced): leave it.
        }
        n -= 1;
    }
    Ok(())
}

/// Removes the directory tree at `rel` after verifying every ancestor and the directory itself are
/// real directories. Absent is a no-op. `std::fs::remove_dir_all` never follows symlinks inside.
pub fn remove_tree(root: &Path, rel: &str) -> Result<(), PathFault> {
    match probe_dir(root, rel)? {
        DirNode::Absent => Ok(()),
        DirNode::Dir => fs::remove_dir_all(root.join(rel)).map_err(|err| io_fault(rel, &err)),
    }
}

/// Joins a root with a `/`-separated relative path for display.
pub fn display_path(root: &Path, rel: &str) -> PathBuf {
    let mut p = root.to_path_buf();
    for part in rel.split('/') {
        p.push(part);
    }
    p
}

/// Returns `true` if `path` (absolute) lies under `dir` (absolute) without any `..` component.
/// `..` is rejected *before* the prefix check, so `/<dir>/../x` cannot escape containment.
pub fn is_contained(path: &Path, dir: &Path) -> bool {
    if !path.is_absolute() {
        return false;
    }
    if path
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return false;
    }
    match path.strip_prefix(dir) {
        Ok(rest) => rest.components().next().is_some(),
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    #[test]
    fn probe_reads_regular_files_and_reports_absent() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        assert_eq!(probe(root, "a/b/c.md").unwrap(), Node::Absent);
        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::write(root.join("a/b/c.md"), "hi").unwrap();
        assert_eq!(probe(root, "a/b/c.md").unwrap(), Node::File(b"hi".to_vec()));
        assert_eq!(probe_dir(root, "a/b").unwrap(), DirNode::Dir);
        assert_eq!(probe_dir(root, "a/x").unwrap(), DirNode::Absent);
        assert!(probe(root, "../x").is_err());
        assert!(probe(root, "/etc/passwd").is_err());
        assert!(probe(root, "a//b").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn probe_file_accepts_absent_or_regular_and_refuses_links_and_dirs() {
        let tmp = TempDir::new().unwrap();
        let out = TempDir::new().unwrap();
        let root = tmp.path();
        assert!(!probe_file(root, "a/board.db").unwrap());
        fs::create_dir_all(root.join("a")).unwrap();
        assert!(!probe_file(root, "a/board.db").unwrap());
        fs::write(root.join("a/board.db"), "db").unwrap();
        assert!(probe_file(root, "a/board.db").unwrap());

        fs::write(out.path().join("f"), "OUTSIDE").unwrap();
        symlink(out.path().join("f"), root.join("a/link.db")).unwrap();
        assert!(matches!(
            probe_file(root, "a/link.db"),
            Err(PathFault::Redirected { .. })
        ));
        symlink(out.path().join("missing"), root.join("a/dangling.db")).unwrap();
        let err = probe_file(root, "a/dangling.db").unwrap_err();
        assert!(err.to_string().contains("dangling symlink"), "{err}");
        fs::create_dir_all(root.join("a/dir.db")).unwrap();
        assert!(matches!(
            probe_file(root, "a/dir.db"),
            Err(PathFault::NotAFile { .. })
        ));
        symlink(out.path(), root.join("b")).unwrap();
        assert!(matches!(
            probe_file(root, "b/board.db"),
            Err(PathFault::Redirected { .. })
        ));
        assert_eq!(fs::read(out.path().join("f")).unwrap(), b"OUTSIDE");
    }

    #[cfg(unix)]
    #[test]
    fn probe_refuses_symlinks_at_every_level() {
        let tmp = TempDir::new().unwrap();
        let out = TempDir::new().unwrap();
        let root = tmp.path();
        fs::write(out.path().join("f.md"), "OUTSIDE").unwrap();
        fs::create_dir_all(root.join("a")).unwrap();
        symlink(out.path().join("f.md"), root.join("a/leaf.md")).unwrap();
        symlink(out.path().join("missing.md"), root.join("a/dangling.md")).unwrap();
        symlink(out.path(), root.join("a/dir")).unwrap();

        match probe(root, "a/leaf.md").unwrap_err() {
            PathFault::Redirected { kind, .. } => assert_eq!(kind, "a symlink"),
            other => panic!("{other:?}"),
        }
        match probe(root, "a/dangling.md").unwrap_err() {
            PathFault::Redirected { kind, .. } => assert_eq!(kind, "a dangling symlink"),
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            probe(root, "a/dir/f.md").unwrap_err(),
            PathFault::Redirected { .. }
        ));
        assert!(matches!(
            probe_dir(root, "a/dir").unwrap_err(),
            PathFault::Redirected { .. }
        ));
        assert!(matches!(
            probe(root, "a").unwrap_err(),
            PathFault::NotAFile { .. }
        ));
    }

    #[cfg(unix)]
    #[test]
    fn write_file_never_writes_through_links_and_checks_expectations() {
        let tmp = TempDir::new().unwrap();
        let out = TempDir::new().unwrap();
        let root = tmp.path();
        write_file(root, "x/y/z.md", b"one", Expect::Absent).unwrap();
        assert_eq!(fs::read(root.join("x/y/z.md")).unwrap(), b"one");
        assert_eq!(
            write_file(root, "x/y/z.md", b"two", Expect::Absent).unwrap_err(),
            PathFault::Changed {
                path: "x/y/z.md".into()
            }
        );
        write_file(root, "x/y/z.md", b"two", Expect::Bytes(b"one")).unwrap();
        assert_eq!(fs::read(root.join("x/y/z.md")).unwrap(), b"two");

        // Dangling leaf link: nothing created at the target.
        symlink(out.path().join("missing.md"), root.join("x/y/d.md")).unwrap();
        assert!(write_file(root, "x/y/d.md", b"bad", Expect::Absent).is_err());
        assert!(!out.path().join("missing.md").exists());
        // Ancestor link.
        symlink(out.path(), root.join("x/link")).unwrap();
        assert!(write_file(root, "x/link/new.md", b"bad", Expect::Absent).is_err());
        assert!(fs::read_dir(out.path()).unwrap().next().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn write_file_modes_are_0644_for_new_and_preserved_on_overwrite() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        write_file(root, "a.md", b"x", Expect::Absent).unwrap();
        let mode = fs::metadata(root.join("a.md"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o644);
        fs::set_permissions(root.join("a.md"), fs::Permissions::from_mode(0o600)).unwrap();
        write_file(root, "a.md", b"y", Expect::Bytes(b"x")).unwrap();
        let mode = fs::metadata(root.join("a.md"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn create_file_never_overwrites_or_creates_ancestors() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let out = TempDir::new().unwrap();
        let root = tmp.path();
        // Missing parent: refused, nothing created.
        assert!(matches!(
            create_file(root, "a/b.md", b"x").unwrap_err(),
            PathFault::Io { .. }
        ));
        assert!(!root.join("a").exists());
        fs::create_dir(root.join("a")).unwrap();
        create_file(root, "a/b.md", b"one").unwrap();
        assert_eq!(fs::read(root.join("a/b.md")).unwrap(), b"one");
        let mode = fs::metadata(root.join("a/b.md"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o644);
        // Present (identical or not): Changed, never overwritten.
        for bytes in [&b"one"[..], &b"two"[..]] {
            assert_eq!(
                create_file(root, "a/b.md", bytes).unwrap_err(),
                PathFault::Changed {
                    path: "a/b.md".into()
                }
            );
        }
        assert_eq!(fs::read(root.join("a/b.md")).unwrap(), b"one");
        // Links (leaf or ancestor) are refused, nothing written through them.
        symlink(out.path().join("missing"), root.join("a/d.md")).unwrap();
        assert!(create_file(root, "a/d.md", b"bad").is_err());
        symlink(out.path(), root.join("l")).unwrap();
        assert!(create_file(root, "l/x.md", b"bad").is_err());
        assert!(fs::read_dir(out.path()).unwrap().next().is_none());
        // No temp files left behind.
        let names: Vec<_> = fs::read_dir(root.join("a"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 2, "{names:?}");
    }

    #[test]
    fn remove_file_prunes_empty_dirs_up_to_the_stop_prefix() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        write_file(root, "p/ab-x/refs/a.md", b"a", Expect::Absent).unwrap();
        write_file(root, "p/ab-x/b.md", b"b", Expect::Absent).unwrap();
        remove_file(root, "p/ab-x/refs/a.md", Expect::Bytes(b"a"), "p").unwrap();
        assert!(!root.join("p/ab-x/refs").exists());
        assert!(root.join("p/ab-x/b.md").exists());
        remove_file(root, "p/ab-x/b.md", Expect::Bytes(b"b"), "p").unwrap();
        assert!(!root.join("p/ab-x").exists());
        assert!(root.join("p").exists());
        assert!(remove_file(root, "p/c.md", Expect::Bytes(b"c"), "p").is_err());
    }

    #[test]
    fn containment_rejects_parent_dir_components_before_prefix_check() {
        let dir = Path::new("/s/.autobuild/artifacts/skills-upgrade");
        assert!(is_contained(
            Path::new("/s/.autobuild/artifacts/skills-upgrade/sku_1/ab-x/SKILL.md.merged"),
            dir
        ));
        // Lexically prefixed but escaping via `..`.
        assert!(!is_contained(
            Path::new("/s/.autobuild/artifacts/skills-upgrade/../../../etc/passwd"),
            dir
        ));
        assert!(!is_contained(
            Path::new("/s/.autobuild/artifacts/skills-upgrade/sku_1/../../x"),
            dir
        ));
        assert!(!is_contained(Path::new("relative/x"), dir));
        assert!(!is_contained(dir, dir));
        assert!(!is_contained(
            Path::new("/s/.autobuild/artifacts/other/x"),
            dir
        ));
    }

    #[cfg(unix)]
    #[test]
    fn walk_files_lists_regular_files_and_faults_on_links_and_fifos() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        assert!(walk_files(root, "d").unwrap().is_empty());
        write_file(root, "d/b.md", b"b", Expect::Absent).unwrap();
        write_file(root, "d/refs/a.md", b"a", Expect::Absent).unwrap();
        let files = walk_files(root, "d").unwrap();
        assert_eq!(
            files,
            vec![
                ("b.md".to_string(), b"b".to_vec()),
                ("refs/a.md".to_string(), b"a".to_vec())
            ]
        );
        symlink("b.md", root.join("d/link.md")).unwrap();
        assert!(matches!(
            walk_files(root, "d").unwrap_err(),
            PathFault::Redirected { .. }
        ));
        fs::remove_file(root.join("d/link.md")).unwrap();
        let fifo = std::ffi::CString::new(root.join("d/fifo").to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o644) }, 0);
        assert!(matches!(
            walk_files(root, "d").unwrap_err(),
            PathFault::NotAFile { .. }
        ));
        assert!(matches!(
            probe(root, "d/fifo").unwrap_err(),
            PathFault::NotAFile { .. }
        ));
    }
}
