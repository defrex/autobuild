//! AC2: the standalone tarball upgrade over an in-memory transport.

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use flate2::Compression;
use flate2::write::GzEncoder;
use semver::Version;
use sha2::{Digest, Sha256};
use tar::{EntryType, Header};
use tempfile::TempDir;

use crate::upgrade::standalone::{
    BoundedReader, INSTALL_ORDER, Limits, StandaloneRequest, Transport, TransportError,
    parse_sha256sums, upgrade_standalone,
};

const BASE: &str = "https://example.test/releases/download";
const TARGET: &str = "x86_64-unknown-linux-musl";

#[derive(Default)]
struct MemTransport {
    files: HashMap<String, Vec<u8>>,
}

impl Transport for MemTransport {
    fn get(&self, url: &str, limit: u64) -> Result<Vec<u8>, TransportError> {
        let body = self.files.get(url).ok_or(TransportError::Status(404))?;
        if body.len() as u64 > limit {
            return Err(TransportError::TooLarge(limit));
        }
        Ok(body.clone())
    }
}

enum E<'a> {
    File(&'a str, Vec<u8>),
    Dir(&'a str),
    /// A raw header: name bytes, type, link name.
    Raw(&'a [u8], EntryType, Option<&'a str>, Vec<u8>),
}

fn v(s: &str) -> Version {
    Version::parse(s).unwrap()
}

/// The fake binary: `verify` reads its version from the file body.
fn bin(name: &str, version: &str) -> Vec<u8> {
    format!("{name} {version}\n").into_bytes()
}

fn release_entries(version: &str) -> Vec<E<'static>> {
    INSTALL_ORDER
        .iter()
        .map(|n| E::File(n, bin(n, version)))
        .collect()
}

fn tar_bytes(entries: &[E<'_>]) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    for e in entries {
        match e {
            E::File(name, body) => {
                let mut h = Header::new_gnu();
                h.set_size(body.len() as u64);
                h.set_mode(0o644);
                h.set_entry_type(EntryType::Regular);
                b.append_data(&mut h, name, &body[..]).unwrap();
            }
            E::Dir(name) => {
                let mut h = Header::new_gnu();
                h.set_size(0);
                h.set_mode(0o755);
                h.set_entry_type(EntryType::Directory);
                b.append_data(&mut h, name, &[][..]).unwrap();
            }
            E::Raw(name, kind, link, body) => {
                let mut h = Header::new_gnu();
                {
                    let gnu = h.as_gnu_mut().unwrap();
                    gnu.name[..name.len()].copy_from_slice(name);
                }
                h.set_entry_type(*kind);
                h.set_size(body.len() as u64);
                h.set_mode(0o755);
                if let Some(l) = link {
                    h.set_link_name(l).unwrap();
                }
                h.set_cksum();
                b.append(&h, &body[..]).unwrap();
            }
        }
    }
    b.into_inner().unwrap()
}

fn gz(bytes: &[u8]) -> Vec<u8> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(bytes).unwrap();
    enc.finish().unwrap()
}

fn sha(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn tarball_name(version: &str) -> String {
    format!("autobuild-v{version}-{TARGET}.tar.gz")
}

/// A release at `version` whose tarball is `tgz`, with a correct `SHA256SUMS.txt`.
fn release(version: &str, tgz: Vec<u8>) -> MemTransport {
    let mut t = MemTransport::default();
    let name = tarball_name(version);
    t.files.insert(
        format!("{BASE}/v{version}/SHA256SUMS.txt"),
        format!(
            "{}  autobuild-v{version}-aarch64-apple-darwin.tar.gz\n{}  {name}\n",
            "0".repeat(64),
            sha(&tgz)
        )
        .into_bytes(),
    );
    t.files.insert(format!("{BASE}/v{version}/{name}"), tgz);
    t
}

/// An install dir holding the old binaries plus an unrelated sibling.
fn install_dir() -> TempDir {
    let dir = TempDir::new().unwrap();
    for n in INSTALL_ORDER {
        fs::write(dir.path().join(n), bin(n, "2.2.0")).unwrap();
        fs::set_permissions(dir.path().join(n), fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::write(dir.path().join("sibling"), b"keep me").unwrap();
    dir
}

fn snapshot(dir: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
    let mut out = BTreeMap::new();
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        let body = fs::read(entry.path()).ok();
        out.insert(name, body);
    }
    out
}

fn verify_from_body(p: &Path) -> Option<Version> {
    let body = fs::read_to_string(p).ok()?;
    Version::parse(body.split_whitespace().last()?).ok()
}

fn std_rename(a: &Path, b: &Path) -> std::io::Result<()> {
    fs::rename(a, b)
}

fn run(
    t: &MemTransport,
    dir: &Path,
    version: &str,
    limits: Limits,
) -> anyhow::Result<crate::upgrade::standalone::StandaloneOutcome> {
    upgrade_standalone(
        t,
        &StandaloneRequest {
            base_url: BASE,
            version: &v(version),
            target: TARGET,
            install_dir: dir,
            limits,
        },
        &verify_from_body,
        &std_rename,
    )
}

fn no_staging_left(dir: &Path) {
    for e in fs::read_dir(dir).unwrap() {
        let name = e.unwrap().file_name().to_string_lossy().into_owned();
        assert!(!name.starts_with(".ab-upgrade-"), "leftover {name}");
    }
}

/// Fails closed: `Err` containing `needle`, every destination unchanged, no staging dir left.
fn assert_fails_closed(t: &MemTransport, version: &str, limits: Limits, needle: &str) {
    let dir = install_dir();
    let before = snapshot(dir.path());
    let err = run(t, dir.path(), version, limits).unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains(needle), "expected `{needle}` in: {msg}");
    assert_eq!(snapshot(dir.path()), before, "destinations changed ({msg})");
    no_staging_left(dir.path());
}

#[test]
fn installs_all_four_atomically() {
    let dir = install_dir();
    let t = release("2.3.0", gz(&tar_bytes(&release_entries("2.3.0"))));
    let out = run(&t, dir.path(), "2.3.0", Limits::default()).unwrap();
    for n in INSTALL_ORDER {
        let p = dir.path().join(n);
        assert_eq!(fs::read(&p).unwrap(), bin(n, "2.3.0"));
        assert_eq!(
            fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }
    assert_eq!(verify_from_body(&dir.path().join("ab")), Some(v("2.3.0")));
    assert_eq!(fs::read(dir.path().join("sibling")).unwrap(), b"keep me");
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    assert_eq!(out.installed.len(), 4);
    no_staging_left(dir.path());
}

#[test]
fn installs_when_companion_absent_before() {
    let dir = install_dir();
    fs::remove_file(dir.path().join("ab-forge-github")).unwrap();
    let t = release("2.3.0", gz(&tar_bytes(&release_entries("2.3.0"))));
    run(&t, dir.path(), "2.3.0", Limits::default()).unwrap();
    for n in INSTALL_ORDER {
        assert_eq!(fs::read(dir.path().join(n)).unwrap(), bin(n, "2.3.0"));
    }
}

#[test]
fn sha_mismatch() {
    let mut t = release("2.3.0", gz(&tar_bytes(&release_entries("2.3.0"))));
    let sums = format!("{}  {}\n", "a".repeat(64), tarball_name("2.3.0"));
    t.files
        .insert(format!("{BASE}/v2.3.0/SHA256SUMS.txt"), sums.into_bytes());
    assert_fails_closed(&t, "2.3.0", Limits::default(), "SHA-256 mismatch");
}

#[test]
fn missing_entry() {
    let mut t = release("2.3.0", gz(&tar_bytes(&release_entries("2.3.0"))));
    t.files.insert(
        format!("{BASE}/v2.3.0/SHA256SUMS.txt"),
        format!("{}  other.tar.gz\n", "a".repeat(64)).into_bytes(),
    );
    assert_fails_closed(&t, "2.3.0", Limits::default(), "has no entry for");
}

#[test]
fn missing_sums_404() {
    let mut t = release("2.3.0", gz(&tar_bytes(&release_entries("2.3.0"))));
    t.files.remove(&format!("{BASE}/v2.3.0/SHA256SUMS.txt"));
    assert_fails_closed(&t, "2.3.0", Limits::default(), "HTTP 404");
}

#[test]
fn corrupted_gzip() {
    let mut tgz = gz(&tar_bytes(&release_entries("2.3.0")));
    let mid = tgz.len() / 2;
    for b in &mut tgz[mid..mid + 16] {
        *b ^= 0xff;
    }
    let t = release("2.3.0", tgz);
    assert_fails_closed(&t, "2.3.0", Limits::default(), "corrupt");
    let t = release("2.3.0", b"not a gzip stream at all".to_vec());
    assert_fails_closed(&t, "2.3.0", Limits::default(), "release tarball");
}

#[test]
fn missing_gzip_trailer() {
    let mut tgz = gz(&tar_bytes(&release_entries("2.3.0")));
    tgz.truncate(tgz.len() - 8);
    let t = release("2.3.0", tgz);
    assert_fails_closed(&t, "2.3.0", Limits::default(), "gzip stream");
}

#[test]
fn invalid_gzip_trailer() {
    let mut tgz = gz(&tar_bytes(&release_entries("2.3.0")));
    let crc = tgz.len() - 8;
    tgz[crc] ^= 1;
    let t = release("2.3.0", tgz);
    assert_fails_closed(&t, "2.3.0", Limits::default(), "gzip stream");
}

#[test]
fn oversized_download() {
    let t = release("2.3.0", gz(&tar_bytes(&release_entries("2.3.0"))));
    let limits = Limits {
        tarball: 16,
        ..Limits::default()
    };
    assert_fails_closed(&t, "2.3.0", limits, "exceeds 16 bytes");
}

#[test]
fn missing_companion() {
    let entries: Vec<E<'_>> = release_entries("2.3.0")
        .into_iter()
        .filter(|e| !matches!(e, E::File("ab-tickets-linear", _)))
        .collect();
    let t = release("2.3.0", gz(&tar_bytes(&entries)));
    assert_fails_closed(&t, "2.3.0", Limits::default(), "missing ab-tickets-linear");
}

#[test]
fn duplicate_accepted_name() {
    let mut entries = release_entries("2.3.0");
    entries.push(E::File("ab", bin("ab", "6.6.6")));
    let t = release("2.3.0", gz(&tar_bytes(&entries)));
    assert_fails_closed(
        &t,
        "2.3.0",
        Limits::default(),
        "contains `ab` more than once",
    );
}

#[test]
fn extracted_version_mismatch() {
    let mut entries: Vec<E<'_>> = release_entries("2.3.0")
        .into_iter()
        .filter(|e| !matches!(e, E::File("ab", _)))
        .collect();
    entries.push(E::File("ab", bin("ab", "2.2.9")));
    let t = release("2.3.0", gz(&tar_bytes(&entries)));
    assert_fails_closed(&t, "2.3.0", Limits::default(), "reports 2.2.9, not 2.3.0");
}

#[test]
fn destination_is_directory() {
    let dir = install_dir();
    fs::remove_file(dir.path().join("ab-tickets-github")).unwrap();
    fs::create_dir(dir.path().join("ab-tickets-github")).unwrap();
    let t = release("2.3.0", gz(&tar_bytes(&release_entries("2.3.0"))));
    let before = snapshot(dir.path());
    let err = run(&t, dir.path(), "2.3.0", Limits::default()).unwrap_err();
    assert!(err.to_string().contains("is not a regular file"), "{err}");
    assert_eq!(snapshot(dir.path()), before);
    // A symlinked destination is refused the same way.
    let dir = install_dir();
    fs::remove_file(dir.path().join("ab")).unwrap();
    std::os::unix::fs::symlink("sibling", dir.path().join("ab")).unwrap();
    let err = run(&t, dir.path(), "2.3.0", Limits::default()).unwrap_err();
    assert!(err.to_string().contains("is not a regular file"), "{err}");
    assert_eq!(fs::read(dir.path().join("sibling")).unwrap(), b"keep me");
}

fn hostile(extra: E<'static>, needle: &str) {
    let mut entries = release_entries("2.3.0");
    entries.push(extra);
    let t = release("2.3.0", gz(&tar_bytes(&entries)));
    assert_fails_closed(&t, "2.3.0", Limits::default(), needle);
}

#[test]
fn traversal_entry_named_other() {
    hostile(
        E::Raw(b"../evil", EntryType::Regular, None, b"x".to_vec()),
        "unsafe path",
    );
    hostile(
        E::Raw(b"sub/../../evil", EntryType::Regular, None, b"x".to_vec()),
        "unsafe path",
    );
}

#[test]
fn absolute_entry() {
    hostile(
        E::Raw(b"/etc/x", EntryType::Regular, None, b"x".to_vec()),
        "unsafe path",
    );
}

#[test]
fn symlink_entry_named_other() {
    hostile(
        E::Raw(b"foo", EntryType::Symlink, Some("/etc/passwd"), Vec::new()),
        "not a regular file or directory",
    );
}

#[test]
fn hardlink_entry() {
    hostile(
        E::Raw(b"foo", EntryType::Link, Some("ab"), Vec::new()),
        "not a regular file or directory",
    );
}

#[test]
fn fifo_entry() {
    hostile(
        E::Raw(b"pipe", EntryType::Fifo, None, Vec::new()),
        "not a regular file or directory",
    );
    hostile(
        E::Raw(b"dev", EntryType::Char, None, Vec::new()),
        "not a regular file or directory",
    );
}

#[test]
fn symlink_entry_named_ab() {
    let entries = vec![
        E::Raw(b"ab", EntryType::Symlink, Some("/bin/sh"), Vec::new()),
        E::File("ab-tickets-github", bin("x", "2.3.0")),
        E::File("ab-tickets-linear", bin("x", "2.3.0")),
        E::File("ab-forge-github", bin("x", "2.3.0")),
    ];
    let t = release("2.3.0", gz(&tar_bytes(&entries)));
    assert_fails_closed(
        &t,
        "2.3.0",
        Limits::default(),
        "not a regular file or directory",
    );
}

#[test]
fn gzip_bomb_in_ignored_entry() {
    let mut entries = release_entries("2.3.0");
    entries.push(E::File("README", vec![0u8; 8 * 1024 * 1024]));
    let tgz = gz(&tar_bytes(&entries));
    assert!(tgz.len() < 256 * 1024, "the bomb compresses well");
    let t = release("2.3.0", tgz);
    let limits = Limits {
        total_decompressed: 1024 * 1024,
        ..Limits::default()
    };
    assert_fails_closed(
        &t,
        "2.3.0",
        limits,
        "decompressed archive exceeds 1048576 bytes",
    );
}

#[test]
fn entry_over_per_entry_cap() {
    let mut entries: Vec<E<'_>> = release_entries("2.3.0")
        .into_iter()
        .filter(|e| !matches!(e, E::File("ab-forge-github", _)))
        .collect();
    entries.push(E::File("ab-forge-github", vec![7u8; 4096]));
    let t = release("2.3.0", gz(&tar_bytes(&entries)));
    let limits = Limits {
        entry: 1024,
        ..Limits::default()
    };
    assert_fails_closed(&t, "2.3.0", limits, "over the 1024 byte limit");
}

#[test]
fn total_cap_exactly_equal_passes() {
    let raw = tar_bytes(&release_entries("2.3.0"));
    let t = release("2.3.0", gz(&raw));
    let dir = install_dir();
    let limits = Limits {
        total_decompressed: raw.len() as u64,
        ..Limits::default()
    };
    run(&t, dir.path(), "2.3.0", limits).unwrap();
    // Even padding after tar EOF counts toward the decompression limit.
    let limits = Limits {
        total_decompressed: raw.len() as u64 - 1,
        ..Limits::default()
    };
    assert_fails_closed(&t, "2.3.0", limits, "decompressed archive exceeds");

    // A cap below the last entry's data also fails.
    let dir = install_dir();
    let limits = Limits {
        total_decompressed: raw.len() as u64 - 1024 - 512,
        ..Limits::default()
    };
    let err = run(&t, dir.path(), "2.3.0", limits).unwrap_err();
    assert!(
        format!("{err:#}").contains("decompressed archive exceeds"),
        "{err:#}"
    );
}

#[test]
fn bounded_reader_exact_cap() {
    let data = [1u8; 100];
    let mut out = Vec::new();
    BoundedReader::new(&data[..], 100)
        .read_to_end(&mut out)
        .unwrap();
    assert_eq!(out.len(), 100);
    let err = BoundedReader::new(&data[..], 99)
        .read_to_end(&mut Vec::new())
        .unwrap_err();
    assert!(err.to_string().contains("exceeds 99 bytes"), "{err}");
    let mut out = Vec::new();
    BoundedReader::new(&[][..], 0)
        .read_to_end(&mut out)
        .unwrap();
    assert!(out.is_empty());
}

#[test]
fn benign_extra_regular_file_and_dir_warn() {
    let mut entries = release_entries("2.3.0");
    entries.push(E::File("LICENSE", b"Apache-2.0".to_vec()));
    entries.push(E::Dir("docs"));
    let t = release("2.3.0", gz(&tar_bytes(&entries)));
    let dir = install_dir();
    let out = run(&t, dir.path(), "2.3.0", Limits::default()).unwrap();
    assert_eq!(out.warnings.len(), 2, "{:?}", out.warnings);
    assert!(out.warnings[0].contains("LICENSE"));
    assert!(out.warnings[1].contains("docs"));
    assert!(!dir.path().join("LICENSE").exists());
    // A nested accepted name is an extra, not a binary.
    let mut entries = release_entries("2.3.0");
    entries.push(E::File("sub/ab", bin("ab", "6.6.6")));
    let t = release("2.3.0", gz(&tar_bytes(&entries)));
    let dir = install_dir();
    let out = run(&t, dir.path(), "2.3.0", Limits::default()).unwrap();
    assert_eq!(out.warnings.len(), 1);
    assert_eq!(fs::read(dir.path().join("ab")).unwrap(), bin("ab", "2.3.0"));
}

#[test]
fn rollback_restores_prev_and_removes_new() {
    let dir = install_dir();
    // `ab-tickets-linear` (2nd) is absent before; the 3rd rename (`ab-forge-github`) fails.
    fs::remove_file(dir.path().join("ab-tickets-linear")).unwrap();
    let before = snapshot(dir.path());
    let t = release("2.3.0", gz(&tar_bytes(&release_entries("2.3.0"))));
    let calls = Cell::new(0);
    let failing = |a: &Path, b: &Path| {
        calls.set(calls.get() + 1);
        if calls.get() == 3 {
            return Err(std::io::Error::other("disk on fire"));
        }
        fs::rename(a, b)
    };
    let err = upgrade_standalone(
        &t,
        &StandaloneRequest {
            base_url: BASE,
            version: &v("2.3.0"),
            target: TARGET,
            install_dir: dir.path(),
            limits: Limits::default(),
        },
        &verify_from_body,
        &failing,
    )
    .unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("disk on fire") && msg.contains("rolled back"),
        "{msg}"
    );
    assert_eq!(snapshot(dir.path()), before);
    assert!(!dir.path().join("ab-tickets-linear").exists());
    no_staging_left(dir.path());
}

#[test]
fn parse_sha256sums_table() {
    let h = "ab".repeat(32);
    let ok = parse_sha256sums(&format!("{h}  a.tar.gz\n{h} *b.tar.gz\r\n\n")).unwrap();
    assert_eq!(ok.get("a.tar.gz"), Some(&h));
    assert_eq!(ok.get("b.tar.gz"), Some(&h));
    // Identical duplicates are fine; upper-case hex is normalized.
    let upper = h.to_ascii_uppercase();
    assert_eq!(
        parse_sha256sums(&format!("{h}  a\n{upper}  a\n"))
            .unwrap()
            .len(),
        1
    );
    for bad in [
        "nothex  a".to_string(),
        format!("{}  a", "a".repeat(63)),
        format!("{h} a"),
        format!("{h}  "),
        h.clone(),
    ] {
        assert!(parse_sha256sums(&bad).is_err(), "{bad}");
    }
    let conflict = format!("{h}  a\n{}  a\n", "cd".repeat(32));
    assert!(
        parse_sha256sums(&conflict)
            .unwrap_err()
            .to_string()
            .contains("different digests")
    );
}
