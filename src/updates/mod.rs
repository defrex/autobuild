//! Periodic GitHub Releases update checker (ADR 021 §1, runtime.md §1 "Update checker").
//!
//! Mission Control (the `ab up` TUI and live `ab ui`) starts one [`UpdateChecker`]. Its
//! background thread reads a shared user-level cache, publishes the newest release that beats the
//! running version on its track, and revalidates the cache against the GitHub Releases API with an
//! ETag when it is stale. Readers take a cheap [`UpdateSnapshot`]. Every ordinary failure is
//! silent and never clears or downgrades the published snapshot.
//!
//! [`Version`] implements SemVer 2.0.0 grammar and precedence with one documented limit: core
//! numbers and numeric pre-release identifiers must fit in `u64`. SemVer sets no length bound on
//! numeric identifiers, so a larger number is valid SemVer but is rejected here (`None`).

use std::cmp::Ordering;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::config::{CONFIG_FILE, Config, ConfigSources, UpdatesConfig};

/// The release list the checker polls.
pub const RELEASES_URL: &str =
    "https://api.github.com/repos/defrex/autobuild/releases?per_page=100";
/// The running Autobuild version.
pub const RUNNING_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Whole-request timeout of one release-list fetch.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Releases kept in the cache (the highest by SemVer precedence, across all tracks).
pub const MAX_RELEASES: usize = 20;
/// Maximum bytes of one release body kept in the cache.
pub const MAX_BODY_BYTES: usize = 16 * 1024;
/// Maximum release-list response body read from the network.
pub const MAX_RESPONSE_BYTES: u64 = 16 * 1024 * 1024;
/// On-disk cache format version.
pub const CACHE_VERSION: u32 = 1;
/// Set to a non-empty value to disable the checker entirely (read once at startup).
pub const NO_UPDATE_CHECK_ENV: &str = "AB_NO_UPDATE_CHECK";
/// How often the worker re-reads `[updates]` from both config layers.
pub const CONFIG_RECHECK: Duration = Duration::from_secs(5);
/// How long dropping an [`UpdateChecker`] waits for its worker before detaching it.
pub const STOP_GRACE: Duration = Duration::from_millis(250);

// ---- SemVer -----------------------------------------------------------------------------------

/// A parsed SemVer 2.0.0 version. Build metadata is validated and dropped, so `Eq` and `Ord`
/// agree on versions that differ only in build metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    major: u64,
    minor: u64,
    patch: u64,
    pre: Vec<PreId>,
}

/// One pre-release identifier. The variant order gives SemVer precedence: numeric identifiers
/// compare by value and rank below alphanumeric ones, which compare in ASCII (case-sensitive)
/// order.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum PreId {
    Num(u64),
    Alpha(String),
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-'
}

fn parse_core_number(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if s.len() > 1 && s.starts_with('0') {
        return None;
    }
    s.parse().ok()
}

impl Version {
    /// Parses a bare SemVer 2.0.0 version (no `v` prefix, no whitespace).
    pub fn parse(s: &str) -> Option<Self> {
        let (rest, build) = match s.split_once('+') {
            Some((rest, build)) => (rest, Some(build)),
            None => (s, None),
        };
        if let Some(build) = build {
            for id in build.split('.') {
                if id.is_empty() || !id.bytes().all(is_ident_byte) {
                    return None;
                }
            }
        }
        let (core, pre) = match rest.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (rest, None),
        };
        let mut parts = core.split('.');
        let major = parse_core_number(parts.next()?)?;
        let minor = parse_core_number(parts.next()?)?;
        let patch = parse_core_number(parts.next()?)?;
        if parts.next().is_some() {
            return None;
        }
        let mut ids = Vec::new();
        if let Some(pre) = pre {
            for id in pre.split('.') {
                if id.is_empty() || !id.bytes().all(is_ident_byte) {
                    return None;
                }
                if id.bytes().all(|b| b.is_ascii_digit()) {
                    ids.push(PreId::Num(parse_core_number(id)?));
                } else {
                    ids.push(PreId::Alpha(id.to_string()));
                }
            }
        }
        Some(Self {
            major,
            minor,
            patch,
            pre: ids,
        })
    }

    /// Parses a release tag: exactly one leading lowercase `v` is stripped, then [`Self::parse`].
    pub fn parse_tag(tag: &str) -> Option<Self> {
        Self::parse(tag.strip_prefix('v').unwrap_or(tag))
    }

    pub fn is_prerelease(&self) -> bool {
        !self.pre.is_empty()
    }

    /// The release track (Autobuild policy, not SemVer): the first pre-release identifier when
    /// it is alphanumeric, ASCII-lowercased. `2.0.0-Beta.3` is on `beta`; `2.0.0-1` and stable
    /// versions have no track. Lower-casing affects only track identity, never precedence.
    pub fn track(&self) -> Option<String> {
        match self.pre.first() {
            Some(PreId::Alpha(id)) => Some(id.to_ascii_lowercase()),
            _ => None,
        }
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

// ---- Data -------------------------------------------------------------------------------------

/// One published release as kept in the cache.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct CachedRelease {
    pub tag: String,
    pub name: Option<String>,
    pub html_url: String,
    pub body: String,
    pub published_at: Option<String>,
}

/// On-disk cache file: exactly the persisted form of [`Known`] plus a version tag.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub(crate) struct UpdateCache {
    v: u32,
    checked_at: DateTime<Utc>,
    etag: Option<String>,
    releases: Vec<CachedRelease>,
}

/// A successfully obtained release list, from the cache file or from a network response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Known {
    pub checked_at: DateTime<Utc>,
    pub etag: Option<String>,
    pub releases: Vec<CachedRelease>,
}

impl From<UpdateCache> for Known {
    fn from(cache: UpdateCache) -> Self {
        Self {
            checked_at: cache.checked_at,
            etag: cache.etag,
            releases: cache.releases,
        }
    }
}

impl From<&Known> for UpdateCache {
    fn from(known: &Known) -> Self {
        Self {
            v: CACHE_VERSION,
            checked_at: known.checked_at,
            etag: known.etag.clone(),
            releases: known.releases.clone(),
        }
    }
}

/// A release newer than the running version on its track.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AvailableUpdate {
    /// The tag without its `v` prefix and build metadata.
    pub version: String,
    pub tag: String,
    pub html_url: String,
    pub name: Option<String>,
    /// Release notes (Markdown), truncated to [`MAX_BODY_BYTES`].
    pub body: String,
    pub published_at: Option<String>,
}

// ---- Selection --------------------------------------------------------------------------------

/// The highest release newer than `running` that a user on `running`'s track should see: any
/// newer stable release, or a newer pre-release on the same track when `running` is a
/// pre-release. `None` when `running` does not parse.
pub fn select_update(running: &str, releases: &[CachedRelease]) -> Option<AvailableUpdate> {
    let running = Version::parse(running)?;
    let running_track = running.track();
    releases
        .iter()
        .filter_map(|r| Version::parse_tag(&r.tag).map(|v| (v, r)))
        .filter(|(v, _)| {
            *v > running
                && (!v.is_prerelease()
                    || (running.is_prerelease()
                        && v.track().is_some()
                        && v.track() == running_track))
        })
        .max_by(|(a, _), (b, _)| a.cmp(b))
        .map(|(_, r)| {
            let bare = r.tag.strip_prefix('v').unwrap_or(&r.tag);
            let version = bare.split_once('+').map_or(bare, |(v, _)| v);
            AvailableUpdate {
                version: version.to_string(),
                tag: r.tag.clone(),
                html_url: r.html_url.clone(),
                name: r.name.clone(),
                body: r.body.clone(),
                published_at: r.published_at.clone(),
            }
        })
}

// ---- Transport --------------------------------------------------------------------------------

// ring is chosen deliberately over ureq's default aws-lc-rs: it needs no cmake/C toolchain beyond
// `cc`, so static musl and macOS release builds stay simple. rustls 0.23.48 deprecates the ring
// provider only to nudge toward post-quantum key exchange, which ring does not implement.
#[allow(deprecated)]
fn build_agent(timeout: Duration, use_env_proxy: bool) -> ureq::Agent {
    use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
    let tls = TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        .root_certs(RootCerts::WebPki)
        .unversioned_rustls_crypto_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .build();
    let mut builder = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(timeout))
        .tls_config(tls);
    if !use_env_proxy {
        builder = builder.proxy(None);
    }
    builder.build().new_agent()
}

/// Outcome of one successful release-list request.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Fetched {
    Fresh {
        etag: Option<String>,
        releases: Vec<CachedRelease>,
    },
    NotModified,
}

/// Why a fetch failed. Only test assertions inspect it; it is never logged or shown.
#[derive(Debug, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum FetchError {
    Transport,
    Status(u16),
    Body,
    Json,
}

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    name: Option<String>,
    html_url: String,
    body: Option<String>,
    published_at: Option<String>,
    #[serde(default)]
    draft: bool,
}

/// Truncates `s` to at most [`MAX_BODY_BYTES`], cut back to a char boundary.
fn truncate_body(mut s: String) -> String {
    if s.len() > MAX_BODY_BYTES {
        let mut end = MAX_BODY_BYTES;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
    s
}

/// Drops drafts and unparseable tags, truncates bodies, and keeps the [`MAX_RELEASES`] highest by
/// SemVer precedence (every track, so all repositories share one cache).
fn normalize_releases(raw: Vec<GhRelease>) -> Vec<CachedRelease> {
    let mut parsed: Vec<(Version, CachedRelease)> = raw
        .into_iter()
        .filter(|r| !r.draft)
        .filter_map(|r| {
            let v = Version::parse_tag(&r.tag_name)?;
            Some((
                v,
                CachedRelease {
                    tag: r.tag_name,
                    name: r.name,
                    html_url: r.html_url,
                    body: truncate_body(r.body.unwrap_or_default()),
                    published_at: r.published_at,
                },
            ))
        })
        .collect();
    parsed.sort_by(|(a, _), (b, _)| b.cmp(a));
    parsed.truncate(MAX_RELEASES);
    parsed.into_iter().map(|(_, r)| r).collect()
}

/// One conditional GET of the release list.
pub(crate) fn fetch(
    agent: &ureq::Agent,
    url: &str,
    etag: Option<&str>,
) -> Result<Fetched, FetchError> {
    let mut req = agent
        .get(url)
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", format!("autobuild/{RUNNING_VERSION}"));
    if let Some(etag) = etag {
        req = req.header("If-None-Match", etag);
    }
    let response = req.call().map_err(|_| FetchError::Transport)?;
    match response.status().as_u16() {
        304 => Ok(Fetched::NotModified),
        200 => {
            let etag = response
                .headers()
                .get("etag")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let bytes = response
                .into_body()
                .into_with_config()
                .limit(MAX_RESPONSE_BYTES)
                .read_to_vec()
                .map_err(|_| FetchError::Body)?;
            let raw: Vec<GhRelease> =
                serde_json::from_slice(&bytes).map_err(|_| FetchError::Json)?;
            Ok(Fetched::Fresh {
                etag,
                releases: normalize_releases(raw),
            })
        }
        other => Err(FetchError::Status(other)),
    }
}

// ---- Cache file -------------------------------------------------------------------------------

/// `<user cache dir>/autobuild/update-check.json`, shared by every repository and process.
pub fn default_cache_path() -> Option<PathBuf> {
    cache_path_from(|key| std::env::var_os(key), cfg!(target_os = "macos"))
}

/// [`default_cache_path`] over an injected environment: `$XDG_CACHE_HOME` when non-empty and
/// absolute, else `$HOME/Library/Caches` on macOS or `$HOME/.cache`; `None` without a usable
/// `HOME` in the fallback case.
fn cache_path_from(get: impl Fn(&str) -> Option<OsString>, macos: bool) -> Option<PathBuf> {
    let xdg = get("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute());
    let base = match xdg {
        Some(dir) => dir,
        None => {
            let home = PathBuf::from(get("HOME").filter(|v| !v.is_empty())?);
            if macos {
                home.join("Library").join("Caches")
            } else {
                home.join(".cache")
            }
        }
    };
    Some(base.join("autobuild").join("update-check.json"))
}

/// Missing, unreadable, invalid JSON and unknown `v` all read as absent.
pub(crate) fn read_cache(path: &Path) -> Option<UpdateCache> {
    let bytes = std::fs::read(path).ok()?;
    let cache: UpdateCache = serde_json::from_slice(&bytes).ok()?;
    (cache.v == CACHE_VERSION).then_some(cache)
}

/// Writes the cache atomically: a temp file in the same directory, then a rename. There is no
/// cross-process lock; the last rename wins and every result is a valid file.
pub(crate) fn write_cache(path: &Path, cache: &UpdateCache) -> std::io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("cache path has no parent"))?;
    std::fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(&mut tmp, cache).map_err(std::io::Error::other)?;
    tmp.flush()?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

// ---- One check --------------------------------------------------------------------------------

pub(crate) struct CheckCtx {
    pub agent: ureq::Agent,
    pub url: String,
    pub cache_path: Option<PathBuf>,
}

/// The cached release list, if any (never a request). A valid empty list is `Some`.
pub(crate) fn read_cached(ctx: &CheckCtx) -> Option<Known> {
    ctx.cache_path
        .as_deref()
        .and_then(read_cache)
        .map(Known::from)
}

/// The newer of the cache and memory. A future-dated cache ranks below any memory value; a tie
/// goes to the cache (another process may have written it). Memory is compared as-is, even when
/// it is itself future-dated.
pub(crate) fn choose_base(
    cache: Option<Known>,
    mem: Option<Known>,
    now: DateTime<Utc>,
) -> Option<Known> {
    match (cache, mem) {
        (None, mem) => mem,
        (Some(cache), None) => Some(cache),
        (Some(cache), Some(mem)) => {
            if cache.checked_at > now || cache.checked_at < mem.checked_at {
                Some(mem)
            } else {
                Some(cache)
            }
        }
    }
}

/// Checked within the last `interval_secs` (and not in the future). Interval `0` is never fresh.
pub(crate) fn is_fresh(base: &Known, interval_secs: u64, now: DateTime<Utc>) -> bool {
    if base.checked_at > now {
        return false;
    }
    (now - base.checked_at)
        .to_std()
        .is_ok_and(|age| age < Duration::from_secs(interval_secs))
}

/// Revalidates `base` over the network. A successful answer is written to the cache (write
/// errors ignored) and returned; any failure returns `None` and leaves the cache untouched.
pub(crate) fn revalidate(
    ctx: &CheckCtx,
    base: Option<&Known>,
    now: DateTime<Utc>,
) -> Option<Known> {
    let etag = base.and_then(|b| b.etag.as_deref());
    let known = match fetch(&ctx.agent, &ctx.url, etag).ok()? {
        Fetched::Fresh { etag, releases } => Known {
            checked_at: now,
            etag,
            releases,
        },
        Fetched::NotModified => {
            let base = base?;
            Known {
                checked_at: now,
                etag: base.etag.clone(),
                releases: base.releases.clone(),
            }
        }
    };
    if let Some(path) = &ctx.cache_path {
        let _ = write_cache(path, &UpdateCache::from(&known));
    }
    Some(known)
}

// ---- Config reload ----------------------------------------------------------------------------

/// Re-reads `[updates]` from both config layers, keeping the last good value on I/O or
/// validation errors (the supervisor and CLI already report those).
pub(crate) struct LayeredUpdatesConfig {
    repo_root: PathBuf,
    last_sources: Option<ConfigSources>,
    last_good: UpdatesConfig,
    #[cfg(test)]
    parses: u32,
}

impl LayeredUpdatesConfig {
    pub(crate) fn new(repo_root: PathBuf, initial: UpdatesConfig) -> Self {
        Self {
            repo_root,
            last_sources: None,
            last_good: initial,
            #[cfg(test)]
            parses: 0,
        }
    }

    pub(crate) fn get(&mut self) -> UpdatesConfig {
        let Ok(src) = ConfigSources::read(&self.repo_root) else {
            return self.last_good.clone();
        };
        if self.last_sources.as_ref() == Some(&src) {
            return self.last_good.clone();
        }
        #[cfg(test)]
        {
            self.parses += 1;
        }
        if let Ok(cfg) = Config::from_sources_at(&src, &self.repo_root.join(CONFIG_FILE)) {
            self.last_good = cfg.updates;
        }
        self.last_sources = Some(src);
        self.last_good.clone()
    }
}

// ---- Checker ----------------------------------------------------------------------------------

struct Control {
    stop: bool,
    force: bool,
}

struct Shared {
    latest: RwLock<Option<Arc<AvailableUpdate>>>,
    control: Mutex<Control>,
    cv: Condvar,
    exited: AtomicBool,
    #[cfg(test)]
    checks_completed: std::sync::atomic::AtomicU64,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    fn new() -> Self {
        Self {
            latest: RwLock::new(None),
            control: Mutex::new(Control {
                stop: false,
                force: false,
            }),
            cv: Condvar::new(),
            exited: AtomicBool::new(false),
            #[cfg(test)]
            checks_completed: std::sync::atomic::AtomicU64::new(0),
        }
    }

    fn get(&self) -> Option<Arc<AvailableUpdate>> {
        self.latest
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Swaps the snapshot unless `stop` is set. Publication is forbidden after `stop` is set
    /// under the `control` mutex: the write happens while holding it (lock order: `control`,
    /// then `latest`; readers take only `latest`).
    fn publish(&self, v: Option<AvailableUpdate>) -> bool {
        let ctl = lock(&self.control);
        if ctl.stop {
            return false;
        }
        *self.latest.write().unwrap_or_else(PoisonError::into_inner) = v.map(Arc::new);
        drop(ctl);
        true
    }

    fn stopped(&self) -> bool {
        lock(&self.control).stop
    }

    fn take_force(&self) -> bool {
        std::mem::take(&mut lock(&self.control).force)
    }

    /// Sleeps up to `timeout`, waking early on stop or force. The predicate is checked under the
    /// mutex before every wait, so no notification is lost and spurious wakeups loop.
    fn wait(&self, timeout: Duration) {
        let Some(deadline) = Instant::now().checked_add(timeout) else {
            return;
        };
        let mut ctl = lock(&self.control);
        while !ctl.stop && !ctl.force {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            ctl = self
                .cv
                .wait_timeout(ctl, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

/// A cheap, cloneable reader of the checker's published update.
#[derive(Clone)]
pub struct UpdateSnapshot(Arc<Shared>);

impl UpdateSnapshot {
    /// The newest available update, if one is known.
    pub fn get(&self) -> Option<Arc<AvailableUpdate>> {
        self.0.get()
    }
}

#[cfg(test)]
impl UpdateSnapshot {
    pub(crate) fn worker_exited(&self) -> bool {
        self.0.exited.load(AtomicOrdering::SeqCst)
    }

    pub(crate) fn checks_completed(&self) -> u64 {
        self.0.checks_completed.load(AtomicOrdering::SeqCst)
    }
}

/// Injected dependencies of the worker (production values come from [`UpdateChecker::start`]).
pub(crate) struct CheckerDeps {
    pub url: String,
    pub cache_path: Option<PathBuf>,
    pub running_version: String,
    pub request_timeout: Duration,
    pub use_env_proxy: bool,
    pub config_recheck: Duration,
    pub config: Box<dyn FnMut() -> UpdatesConfig + Send>,
    pub now: Box<dyn Fn() -> DateTime<Utc> + Send>,
}

/// Owns the background `ab-update-check` thread. Dropping it stops the worker, waiting at most
/// [`STOP_GRACE`] before detaching it.
pub struct UpdateChecker {
    shared: Arc<Shared>,
    handle: Option<JoinHandle<()>>,
    done_rx: mpsc::Receiver<()>,
}

/// Whether the checker may run: never under `cfg(test)`, nor with a non-empty
/// `AB_NO_UPDATE_CHECK`.
fn should_start(env: Option<OsString>, in_test: bool) -> bool {
    !in_test && env.is_none_or(|v| v.is_empty())
}

/// Sets `exited` when the worker body returns or unwinds.
struct ExitGuard(Arc<Shared>);

impl Drop for ExitGuard {
    fn drop(&mut self) {
        self.0.exited.store(true, AtomicOrdering::SeqCst);
    }
}

impl UpdateChecker {
    /// Starts the checker for `repo_root`, or `None` when it is disabled by `cfg(test)` or
    /// `AB_NO_UPDATE_CHECK`, or the thread fails to spawn. `[updates].check = false` still
    /// starts an idle thread so a hot reload can turn checking on.
    pub fn start(repo_root: &Path, initial: &UpdatesConfig) -> Option<Self> {
        if !should_start(std::env::var_os(NO_UPDATE_CHECK_ENV), cfg!(test)) {
            return None;
        }
        let mut layered = LayeredUpdatesConfig::new(repo_root.to_path_buf(), initial.clone());
        Self::spawn_with(CheckerDeps {
            url: RELEASES_URL.to_string(),
            cache_path: default_cache_path(),
            running_version: RUNNING_VERSION.to_string(),
            request_timeout: REQUEST_TIMEOUT,
            use_env_proxy: true,
            config_recheck: CONFIG_RECHECK,
            config: Box::new(move || layered.get()),
            now: Box::new(Utc::now),
        })
    }

    pub(crate) fn spawn_with(deps: CheckerDeps) -> Option<Self> {
        let shared = Arc::new(Shared::new());
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let worker_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("ab-update-check".to_string())
            .spawn(move || {
                // Declared first, so dropped last: the channel disconnects only after the
                // worker state and the exit guard are gone, on return and unwind alike.
                let _done = done_tx;
                let exit = ExitGuard(worker_shared);
                run_worker(&exit.0, deps);
            })
            .ok()?;
        Some(Self {
            shared,
            handle: Some(handle),
            done_rx,
        })
    }

    /// The newest available update, if one is known.
    pub fn snapshot(&self) -> Option<Arc<AvailableUpdate>> {
        self.shared.get()
    }

    /// A cloneable reader that outlives nothing but the shared snapshot.
    pub fn reader(&self) -> UpdateSnapshot {
        UpdateSnapshot(Arc::clone(&self.shared))
    }

    /// Starts the next check now (test hook).
    #[cfg(test)]
    pub(crate) fn force_check(&self) {
        lock(&self.shared.control).force = true;
        self.shared.cv.notify_all();
    }
}

impl Drop for UpdateChecker {
    fn drop(&mut self) {
        lock(&self.shared.control).stop = true;
        self.shared.cv.notify_all();
        match self.done_rx.recv_timeout(STOP_GRACE) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => {
                if let Some(handle) = self.handle.take() {
                    let _ = handle.join();
                }
            }
            // Mid-request or mid-I/O: detach. The worker publishes nothing after `stop` and
            // exits without starting another request.
            Err(RecvTimeoutError::Timeout) => {
                self.handle.take();
            }
        }
    }
}

/// How long the worker sleeps before its next pass.
fn wait_timeout(
    cfg: &UpdatesConfig,
    last_check: Option<Instant>,
    config_recheck: Duration,
) -> Duration {
    let timeout = match last_check {
        Some(last) if cfg.check && cfg.check_interval_seconds > 0 => last
            .checked_add(Duration::from_secs(cfg.check_interval_seconds))
            .map_or(config_recheck, |due| {
                config_recheck.min(due.saturating_duration_since(Instant::now()))
            }),
        _ => config_recheck,
    };
    timeout.max(Duration::from_millis(1))
}

fn run_worker(shared: &Shared, mut deps: CheckerDeps) {
    let ctx = CheckCtx {
        agent: build_agent(deps.request_timeout, deps.use_env_proxy),
        url: deps.url.clone(),
        cache_path: deps.cache_path.clone(),
    };
    let running = deps.running_version.clone();
    let mut mem: Option<Known> = None;
    let mut last_check: Option<Instant> = None;
    let mut was_enabled = false;
    loop {
        if shared.stopped() {
            break;
        }
        let cfg = (deps.config)();
        let forced = shared.take_force();
        if !cfg.check {
            if was_enabled && !shared.publish(None) {
                break;
            }
            was_enabled = false;
            last_check = None;
            mem = None;
        } else {
            was_enabled = true;
            let due = forced
                || last_check.is_none_or(|last| {
                    cfg.check_interval_seconds > 0
                        && last.elapsed() >= Duration::from_secs(cfg.check_interval_seconds)
                });
            if due {
                last_check = Some(Instant::now());
                let now = (deps.now)();
                // Adopt the newest known base before revalidating (blocking: filesystem).
                mem = choose_base(read_cached(&ctx), mem.take(), now);
                if shared.stopped() {
                    break;
                }
                if let Some(m) = &mem
                    && !shared.publish(select_update(&running, &m.releases))
                {
                    break;
                }
                if !mem
                    .as_ref()
                    .is_some_and(|m| is_fresh(m, cfg.check_interval_seconds, now))
                {
                    // Blocking: network + filesystem. Sends the adopted base's ETag.
                    if let Some(known) = revalidate(&ctx, mem.as_ref(), (deps.now)()) {
                        if shared.stopped() {
                            break;
                        }
                        let selected = select_update(&running, &known.releases);
                        mem = Some(known);
                        if !shared.publish(selected) {
                            break;
                        }
                    }
                }
                #[cfg(test)]
                shared.checks_completed.fetch_add(1, AtomicOrdering::SeqCst);
            }
        }
        shared.wait(wait_timeout(&cfg, last_check, deps.config_recheck));
    }
}

#[cfg(test)]
mod tests;
