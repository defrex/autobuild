//! Standalone GitHub Release upgrade ([ADR 030] §1): download the release tarball and
//! `SHA256SUMS.txt`, verify the digest, read the archive **in-process** (never `unpack`),
//! stage `ab` and its companions next to the install, verify the new `ab --version`, then rename
//! each binary into place with rollback.
//!
//! Fail-closed rules (runtime.md "Binary upgrade"):
//! - every entry, whatever its name, must have a safe relative path and be a regular file or a
//!   directory (pax global headers are metadata and are skipped);
//! - exactly one of each accepted name at the archive root, each under the per-entry cap;
//! - the whole decompressed stream, skipped entries included, stays under a total cap.
//!
//! On every failure each destination is byte-identical to its prior state (or still absent) and
//! no `.ab-upgrade-*` directory remains.
//!
//! [ADR 030]: ../../docs/decisions/030-tiered-deterministic-upgrades.md

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use semver::Version;
use sha2::{Digest, Sha256};

use super::detect::{COMPANIONS, sums_url, tarball_url};

/// The accepted archive names, in install order (`ab` last).
pub const INSTALL_ORDER: [&str; 4] = [COMPANIONS[0], COMPANIONS[1], COMPANIONS[2], "ab"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportError {
    Status(u16),
    TooLarge(u64),
    Other(String),
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Status(s) => write!(f, "HTTP {s}"),
            Self::TooLarge(n) => write!(f, "response exceeds {n} bytes"),
            Self::Other(e) => write!(f, "{e}"),
        }
    }
}

/// Downloads with a byte cap.
pub trait Transport {
    fn get(&self, url: &str, limit: u64) -> Result<Vec<u8>, TransportError>;
}

/// [`Transport`] over the update checker's HTTPS client (rustls; 10-minute bound; any non-200
/// is an error).
pub struct HttpTransport {
    inner: crate::updates::Downloader,
}

impl Default for HttpTransport {
    fn default() -> Self {
        Self {
            inner: crate::updates::Downloader::new(Duration::from_secs(600)),
        }
    }
}

impl Transport for HttpTransport {
    fn get(&self, url: &str, limit: u64) -> Result<Vec<u8>, TransportError> {
        use crate::updates::DownloadError;
        self.inner.get(url, limit).map_err(|e| match e {
            DownloadError::Status(s) => TransportError::Status(s),
            DownloadError::TooLarge(n) => TransportError::TooLarge(n),
            DownloadError::Other(m) => TransportError::Other(m),
        })
    }
}

/// Size caps (a parameter so tests can use small ones).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub sums: u64,
    pub tarball: u64,
    pub entry: u64,
    pub total_decompressed: u64,
}

impl Default for Limits {
    fn default() -> Self {
        const MIB: u64 = 1024 * 1024;
        Self {
            sums: 64 * 1024,
            tarball: 256 * MIB,
            entry: 256 * MIB,
            total_decompressed: 1024 * MIB,
        }
    }
}

/// Parses `sha256sum` output: `<64 hex>  <name>` or `<64 hex> *<name>`. Malformed lines and
/// conflicting duplicates are errors; blank lines are skipped.
pub fn parse_sha256sums(text: &str) -> Result<BTreeMap<String, String>> {
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    for (i, raw) in text.lines().enumerate() {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if line.trim().is_empty() {
            continue;
        }
        let bad = || anyhow!("SHA256SUMS.txt line {}: malformed: `{line}`", i + 1);
        let (hash, rest) = line.split_once(' ').ok_or_else(bad)?;
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(bad());
        }
        let name = rest
            .strip_prefix(' ')
            .or_else(|| rest.strip_prefix('*'))
            .ok_or_else(bad)?;
        if name.is_empty() {
            return Err(bad());
        }
        let hash = hash.to_ascii_lowercase();
        match out.get(name) {
            Some(prev) if *prev != hash => {
                bail!("SHA256SUMS.txt lists `{name}` twice with different digests")
            }
            _ => {
                out.insert(name.to_string(), hash);
            }
        }
    }
    Ok(out)
}

/// A reader that errors once more than `cap` bytes have been read. At exactly the cap it
/// probes the inner reader for EOF first, so a stream of exactly `cap` bytes still passes.
pub struct BoundedReader<R> {
    inner: R,
    remaining: u64,
    cap: u64,
}

impl<R: Read> BoundedReader<R> {
    pub fn new(inner: R, cap: u64) -> Self {
        Self {
            inner,
            remaining: cap,
            cap,
        }
    }
}

impl<R: Read> Read for BoundedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            let mut probe = [0u8; 1];
            return match self.inner.read(&mut probe)? {
                0 => Ok(0),
                _ => Err(io::Error::other(format!(
                    "decompressed archive exceeds {} bytes",
                    self.cap
                ))),
            };
        }
        let max = buf
            .len()
            .min(usize::try_from(self.remaining).unwrap_or(usize::MAX));
        let n = self.inner.read(&mut buf[..max])?;
        self.remaining -= n as u64;
        Ok(n)
    }
}

/// The normal components of a safe relative entry path (leading `.` dropped), or an error.
fn safe_entry_path(p: &Path) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::Normal(s) => out.push(
                s.to_str()
                    .ok_or_else(|| anyhow!("archive entry has a non-UTF-8 path"))?
                    .to_string(),
            ),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!(
                    "archive entry `{}` has an unsafe path; refusing the archive",
                    p.display()
                )
            }
        }
    }
    if out.is_empty() {
        bail!("archive entry has an empty path; refusing the archive");
    }
    Ok(out)
}

/// Reads the archive into `staging`, returning warnings for skipped benign entries.
fn stage(bytes: &[u8], staging: &Path, limits: &Limits) -> Result<Vec<String>> {
    let gz = flate2::read::GzDecoder::new(bytes);
    let mut archive = tar::Archive::new(BoundedReader::new(gz, limits.total_decompressed));
    let mut warnings = Vec::new();
    let mut seen: BTreeSet<&'static str> = BTreeSet::new();
    let entries = archive
        .entries()
        .context("release tarball is not a readable gzip tar archive")?;
    for entry in entries {
        let mut entry = entry.context("release tarball is corrupt")?;
        let path = entry
            .path()
            .context("release tarball entry has an unreadable path")?
            .into_owned();
        let parts = safe_entry_path(&path)?;
        let joined = parts.join("/");
        let kind = entry.header().entry_type();
        if kind.is_pax_global_extensions() {
            warnings.push(format!("skipped archive metadata entry `{joined}`"));
            continue;
        }
        if kind.is_dir() {
            warnings.push(format!("skipped archive directory `{joined}/`"));
            continue;
        }
        if !kind.is_file() || kind.is_gnu_sparse() {
            bail!(
                "archive entry `{joined}` is not a regular file or directory ({kind:?}); refusing the archive"
            );
        }
        let accepted = INSTALL_ORDER
            .iter()
            .find(|n| parts.len() == 1 && **n == parts[0]);
        let Some(&name) = accepted else {
            // Drain through the bounded reader so its bytes count toward the total cap.
            io::copy(&mut entry, &mut io::sink()).context("release tarball is corrupt")?;
            warnings.push(format!("skipped extra archive file `{joined}`"));
            continue;
        };
        if !seen.insert(name) {
            bail!("release tarball contains `{name}` more than once");
        }
        let declared = entry.header().size().unwrap_or(u64::MAX);
        if declared > limits.entry {
            bail!(
                "archive entry `{name}` is {declared} bytes, over the {} byte limit",
                limits.entry
            );
        }
        let dest = staging.join(name);
        let mut file = open_new_exec(&dest)?;
        let n = io::copy(&mut (&mut entry).take(limits.entry + 1), &mut file)
            .with_context(|| format!("failed to extract `{name}`"))?;
        if n > limits.entry {
            bail!(
                "archive entry `{name}` exceeds the {} byte limit",
                limits.entry
            );
        }
        file.flush()?;
        file.sync_all()?;
        set_exec_mode(&dest)?;
    }
    // Tar stops at the first zero block. Drain through the same bounded reader so
    // padding counts toward the limit and gzip validates its CRC and size trailer.
    io::copy(&mut archive.into_inner(), &mut io::sink())
        .context("failed to finish reading the release gzip stream")?;

    let missing: Vec<&str> = INSTALL_ORDER
        .iter()
        .copied()
        .filter(|n| !seen.contains(n))
        .collect();
    if !missing.is_empty() {
        bail!(
            "release tarball is missing {}; refusing a partial install",
            missing.join(", ")
        );
    }
    Ok(warnings)
}

fn open_new_exec(p: &Path) -> Result<fs::File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o755);
    }
    opts.open(p)
        .with_context(|| format!("failed to create {}", p.display()))
}

fn set_exec_mode(p: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(p, fs::Permissions::from_mode(0o755))
            .with_context(|| format!("failed to chmod {}", p.display()))?;
    }
    #[cfg(not(unix))]
    let _ = p;
    Ok(())
}

/// What a successful standalone upgrade did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandaloneOutcome {
    pub tarball_url: String,
    pub sums_url: String,
    pub installed: Vec<PathBuf>,
    pub warnings: Vec<String>,
}

pub type RenameFn<'a> = &'a dyn Fn(&Path, &Path) -> io::Result<()>;

/// Inputs of [`upgrade_standalone`].
pub struct StandaloneRequest<'a> {
    pub base_url: &'a str,
    pub version: &'a Version,
    pub target: &'a str,
    pub install_dir: &'a Path,
    pub limits: Limits,
}

/// Downloads, verifies and installs `ab` and its companions into `install_dir`.
pub fn upgrade_standalone(
    transport: &dyn Transport,
    req: &StandaloneRequest<'_>,
    verify: &dyn Fn(&Path) -> Option<Version>,
    rename: RenameFn<'_>,
) -> Result<StandaloneOutcome> {
    let version = req.version.to_string();
    let dir = req.install_dir;

    // 1. Preflight: every destination is a regular file or absent.
    let mut pre_existed: BTreeMap<&str, bool> = BTreeMap::new();
    for name in INSTALL_ORDER {
        let dest = dir.join(name);
        match fs::symlink_metadata(&dest) {
            Ok(m) if m.file_type().is_file() => {
                pre_existed.insert(name, true);
            }
            Ok(_) => bail!(
                "{} is not a regular file; refusing to replace it",
                dest.display()
            ),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                pre_existed.insert(name, false);
            }
            Err(e) => return Err(e).with_context(|| format!("cannot inspect {}", dest.display())),
        }
    }

    // 2. Download.
    let sums_url = sums_url(req.base_url, &version);
    let tarball_url = tarball_url(req.base_url, &version, req.target);
    let tarball_name = format!("autobuild-v{version}-{}.tar.gz", req.target);
    let sums = transport
        .get(&sums_url, req.limits.sums)
        .map_err(|e| anyhow!("failed to download {sums_url}: {e}"))?;
    let tarball = transport
        .get(&tarball_url, req.limits.tarball)
        .map_err(|e| anyhow!("failed to download {tarball_url}: {e}"))?;

    // 3. Checksum.
    let sums = parse_sha256sums(&String::from_utf8_lossy(&sums))?;
    let Some(expected) = sums.get(&tarball_name) else {
        bail!("SHA256SUMS.txt has no entry for {tarball_name}; refusing the download");
    };
    let actual: String = Sha256::digest(&tarball)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if &actual != expected {
        bail!("SHA-256 mismatch for {tarball_name}: expected {expected}, got {actual}");
    }

    // 4. Stage next to the install (same filesystem, so renames are atomic).
    let staging = tempfile::Builder::new()
        .prefix(".ab-upgrade-")
        .tempdir_in(dir)
        .with_context(|| format!("failed to create a staging directory in {}", dir.display()))?;
    let warnings = stage(&tarball, staging.path(), &req.limits)?;

    // 5. Verify.
    let staged_ab = staging.path().join("ab");
    match verify(&staged_ab) {
        Some(v) if v == *req.version => {}
        Some(v) => bail!("the downloaded `ab --version` reports {v}, not {version}"),
        None => bail!("the downloaded `ab --version` did not run or did not print a version"),
    }

    // 6. Install with rollback.
    for name in INSTALL_ORDER {
        if pre_existed[name] {
            fs::hard_link(dir.join(name), staging.path().join(format!("{name}.prev")))
                .with_context(|| format!("failed to back up {}", dir.join(name).display()))?;
        }
    }
    let mut placed: Vec<&str> = Vec::new();
    for name in INSTALL_ORDER {
        let dest = dir.join(name);
        if let Err(e) = rename(&staging.path().join(name), &dest) {
            let mut problems = Vec::new();
            for done in placed.iter().rev() {
                let d = dir.join(done);
                let res = if pre_existed[done] {
                    fs::rename(staging.path().join(format!("{done}.prev")), &d)
                } else {
                    fs::remove_file(&d)
                };
                if let Err(re) = res {
                    problems.push(format!("{}: {re}", d.display()));
                }
            }
            let rolled = if problems.is_empty() {
                "rolled back".to_string()
            } else {
                format!("rollback incomplete ({})", problems.join("; "))
            };
            bail!("failed to install {}: {e}; {rolled}", dest.display());
        }
        placed.push(name);
    }
    Ok(StandaloneOutcome {
        tarball_url,
        sums_url,
        installed: INSTALL_ORDER.iter().map(|n| dir.join(n)).collect(),
        warnings,
    })
}
