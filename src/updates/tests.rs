use std::collections::VecDeque;
use std::sync::Mutex as StdMutex;

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::TimeZone;
use serde_json::json;
use tempfile::TempDir;

use super::*;
use crate::config::{CONFIG_FILE, DEFAULT_UPDATE_CHECK_INTERVAL_SECONDS, LayoutKind};

// ---- Helpers ----------------------------------------------------------------------------------

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap()
}

fn rel(tag: &str) -> CachedRelease {
    CachedRelease {
        tag: tag.to_string(),
        name: Some(format!("Autobuild {tag}")),
        html_url: format!("https://github.com/defrex/autobuild/releases/tag/{tag}"),
        body: format!("notes for {tag}"),
        published_at: Some("2026-12-01T00:00:00Z".to_string()),
    }
}

fn rels(tags: &[&str]) -> Vec<CachedRelease> {
    tags.iter().map(|t| rel(t)).collect()
}

fn gh_json(tag: &str) -> serde_json::Value {
    let r = rel(tag);
    json!({
        "tag_name": r.tag,
        "name": r.name,
        "html_url": r.html_url,
        "body": r.body,
        "published_at": r.published_at,
        "draft": false,
    })
}

fn picked(running: &str, tags: &[&str]) -> Option<String> {
    select_update(running, &rels(tags)).map(|u| u.version)
}

fn v(s: &str) -> Version {
    Version::parse(s).unwrap_or_else(|e| panic!("{s} should parse: {e}"))
}

fn known(checked_at: DateTime<Utc>, etag: &str, tags: &[&str]) -> Known {
    Known {
        checked_at,
        etag: Some(etag.to_string()),
        releases: rels(tags),
    }
}

fn seed_cache(path: &Path, checked_at: DateTime<Utc>, etag: &str, tags: &[&str]) {
    write_cache(path, &UpdateCache::from(&known(checked_at, etag, tags))).unwrap();
}

fn cached_tags(path: &Path) -> Vec<String> {
    read_cache(path)
        .expect("valid cache")
        .releases
        .into_iter()
        .map(|r| r.tag)
        .collect()
}

/// Polls `cond` every 5 ms for up to 5 s.
fn wait_until(what: &str, cond: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

/// Below [`STOP_GRACE`]: a drop this fast took the join path, not the detach-on-timeout path.
const PROMPT: Duration = Duration::from_millis(200);

// ---- Loopback GitHub --------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Reply {
    status: u16,
    etag: Option<String>,
    body: String,
}

impl Reply {
    fn ok(etag: &str, tags: &[&str]) -> Self {
        let body: Vec<serde_json::Value> = tags.iter().map(|t| gh_json(t)).collect();
        Self {
            status: 200,
            etag: Some(etag.to_string()),
            body: serde_json::to_string(&body).unwrap(),
        }
    }

    fn raw(status: u16, body: &str) -> Self {
        Self {
            status,
            etag: None,
            body: body.to_string(),
        }
    }

    fn status(status: u16) -> Self {
        Self::raw(status, "")
    }
}

struct MockState {
    requests: Vec<Vec<(String, String)>>,
    queue: VecDeque<Reply>,
    default: Reply,
    hold: bool,
    released: VecDeque<Reply>,
    shutdown: bool,
}

struct MockInner {
    st: StdMutex<MockState>,
    cv: Condvar,
}

impl MockInner {
    fn next_reply(&self, headers: &HeaderMap) -> Reply {
        let mut st = self.st.lock().unwrap();
        st.requests.push(
            headers
                .iter()
                .map(|(k, v)| {
                    (
                        k.as_str().to_ascii_lowercase(),
                        String::from_utf8_lossy(v.as_bytes()).into_owned(),
                    )
                })
                .collect(),
        );
        if !st.hold {
            return st.queue.pop_front().unwrap_or_else(|| st.default.clone());
        }
        loop {
            if st.shutdown {
                return Reply::status(503);
            }
            if let Some(reply) = st.released.pop_front() {
                return reply;
            }
            st = self.cv.wait(st).unwrap();
        }
    }
}

/// A loopback releases endpoint that records request headers and can hold responses until the
/// test releases them.
struct MockServer {
    rt: Option<tokio::runtime::Runtime>,
    inner: Arc<MockInner>,
    url: String,
}

async fn mock_handler(State(inner): State<Arc<MockInner>>, headers: HeaderMap) -> Response {
    let reply = tokio::task::spawn_blocking(move || inner.next_reply(&headers))
        .await
        .unwrap_or_else(|_| Reply::status(500));
    let mut resp = (StatusCode::from_u16(reply.status).unwrap(), reply.body).into_response();
    if let Some(etag) = reply.etag {
        resp.headers_mut()
            .insert("etag", HeaderValue::from_str(&etag).unwrap());
    }
    resp
}

impl MockServer {
    fn new(default: Reply) -> Self {
        let inner = Arc::new(MockInner {
            st: StdMutex::new(MockState {
                requests: Vec::new(),
                queue: VecDeque::new(),
                default,
                hold: false,
                released: VecDeque::new(),
                shutdown: false,
            }),
            cv: Condvar::new(),
        });
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let listener = rt
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = Router::new()
            .fallback(mock_handler)
            .with_state(Arc::clone(&inner));
        rt.spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            rt: Some(rt),
            inner,
            url: format!("http://127.0.0.1:{port}/repos/defrex/autobuild/releases?per_page=100"),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, MockState> {
        self.inner.st.lock().unwrap()
    }

    fn set_default(&self, reply: Reply) {
        self.state().default = reply;
    }

    fn hold(&self, hold: bool) {
        self.state().hold = hold;
    }

    fn release(&self, reply: Reply) {
        self.state().released.push_back(reply);
        self.inner.cv.notify_all();
    }

    fn requests(&self) -> usize {
        self.state().requests.len()
    }

    fn header(&self, request: usize, name: &str) -> Option<String> {
        self.state().requests[request]
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
    }

    fn wait_requests(&self, n: usize) {
        wait_until(&format!("{n} request(s)"), || self.requests() >= n);
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.state().shutdown = true;
        self.inner.cv.notify_all();
        if let Some(rt) = self.rt.take() {
            rt.shutdown_timeout(Duration::from_secs(1));
        }
    }
}

// ---- Checker harness --------------------------------------------------------------------------

struct Harness {
    checker: UpdateChecker,
    clock: Arc<StdMutex<DateTime<Utc>>>,
    cfg: Arc<StdMutex<UpdatesConfig>>,
}

struct Opts {
    running: &'static str,
    cfg: UpdatesConfig,
    config_recheck: Duration,
    request_timeout: Duration,
}

impl Default for Opts {
    fn default() -> Self {
        Self {
            running: "2.0.0-beta.3",
            cfg: UpdatesConfig {
                check: true,
                check_interval_seconds: 0,
            },
            config_recheck: Duration::from_millis(20),
            request_timeout: Duration::from_secs(5),
        }
    }
}

fn interval(secs: u64) -> UpdatesConfig {
    UpdatesConfig {
        check: true,
        check_interval_seconds: secs,
    }
}

fn spawn_checker(url: &str, cache_path: Option<PathBuf>, opts: Opts) -> Harness {
    let clock = Arc::new(StdMutex::new(t0()));
    let cfg = Arc::new(StdMutex::new(opts.cfg));
    let (clock_w, cfg_w) = (Arc::clone(&clock), Arc::clone(&cfg));
    let checker = UpdateChecker::spawn_with(CheckerDeps {
        url: url.to_string(),
        cache_path,
        running_version: opts.running.to_string(),
        request_timeout: opts.request_timeout,
        use_env_proxy: false,
        config_recheck: opts.config_recheck,
        config: Box::new(move || cfg_w.lock().unwrap().clone()),
        now: Box::new(move || *clock_w.lock().unwrap()),
    })
    .expect("spawn checker");
    Harness {
        checker,
        clock,
        cfg,
    }
}

impl Harness {
    fn snapshot_version(&self) -> Option<String> {
        self.checker.snapshot().map(|u| u.version.clone())
    }

    fn checks(&self) -> u64 {
        self.checker.reader().checks_completed()
    }

    fn wait_checks(&self, n: u64) {
        wait_until(&format!("{n} completed check(s)"), || self.checks() >= n);
    }

    fn set_clock(&self, at: DateTime<Utc>) {
        *self.clock.lock().unwrap() = at;
    }
}

fn some(v: &str) -> Option<String> {
    Some(v.to_string())
}

fn quoted(etag: &str) -> Option<String> {
    Some(etag.to_string())
}

fn test_agent(timeout: Duration) -> ureq::Agent {
    build_agent(timeout, false)
}

fn ctx(url: &str, cache_path: Option<PathBuf>) -> CheckCtx {
    CheckCtx {
        agent: test_agent(Duration::from_secs(5)),
        url: url.to_string(),
        cache_path,
    }
}

// ---- AC2: SemVer and selection ----------------------------------------------------------------

#[test]
fn stable_ignores_prereleases() {
    assert_eq!(picked("2.0.0", &["v2.1.0-beta.1", "v2.0.1-rc.1"]), None);
    assert_eq!(
        picked("2.0.0", &["v2.1.0-beta.1", "v2.0.1", "v2.0.1-rc.1"]),
        some("2.0.1")
    );
}

#[test]
fn beta_picks_newer_beta() {
    assert_eq!(
        picked(
            "2.0.0-beta.9",
            &["v2.0.0-beta.8", "v2.0.0-beta.10", "v2.0.0-beta.9"]
        ),
        some("2.0.0-beta.10")
    );
}

#[test]
fn beta_picks_stable_2_0_0() {
    assert_eq!(
        picked("2.0.0-beta.3", &["v2.0.0-beta.4", "v2.0.0"]),
        some("2.0.0")
    );
}

#[test]
fn alpha_ignores_beta() {
    assert_eq!(picked("2.1.0-alpha.1", &["v2.1.0-beta.1"]), None);
    assert_eq!(
        picked("2.1.0-alpha.1", &["v2.1.0-beta.1", "v2.1.0-alpha.2"]),
        some("2.1.0-alpha.2")
    );
}

#[test]
fn draft_releases_ignored() {
    let mut draft = gh_json("v2.0.0-beta.9");
    draft["draft"] = json!(true);
    let raw: Vec<GhRelease> =
        serde_json::from_value(json!([draft, gh_json("v2.0.0-beta.4")])).unwrap();
    let kept = normalize_releases(raw);
    assert_eq!(kept, rels(&["v2.0.0-beta.4"]));
    assert_eq!(
        select_update("2.0.0-beta.3", &kept).map(|u| u.version),
        some("2.0.0-beta.4")
    );
}

#[test]
fn equal_or_older_is_none() {
    assert_eq!(picked("2.0.0-beta.3", &["v2.0.0-beta.3"]), None);
    assert_eq!(picked("2.0.0-beta.3", &["v2.0.0-beta.2", "v1.9.0"]), None);
    assert_eq!(picked("2.0.0", &["v2.0.0", "v2.0.0+build.7"]), None);
}

#[test]
fn v_prefix_and_bare_tags() {
    assert_eq!(picked("2.0.0", &["2.0.1"]), some("2.0.1"));
    assert_eq!(picked("2.0.0", &["v2.0.2", "2.0.1"]), some("2.0.2"));
    let update = select_update("2.0.0", &rels(&["v2.0.3+build.5"])).unwrap();
    assert_eq!(update.version, "2.0.3");
    assert_eq!(update.tag, "v2.0.3+build.5");
    assert_eq!(update.html_url, rel("v2.0.3+build.5").html_url);
    assert_eq!(update.body, "notes for v2.0.3+build.5");
}

#[test]
fn invalid_tags_skipped() {
    assert_eq!(
        picked(
            "2.0.0",
            &[
                "latest",
                "v2.x",
                "release-2.0.9",
                "V2.0.8",
                "vv2.0.7",
                "v2.0.1"
            ]
        ),
        some("2.0.1")
    );
    assert_eq!(picked("not-a-version", &["v9.0.0"]), None);
}

#[test]
fn numeric_prerelease_has_no_track() {
    assert_eq!(track(&v("2.0.0-1")), None);
    assert_eq!(picked("2.0.0-1", &["2.0.0-2"]), None);
    assert_eq!(picked("2.0.0-1", &["2.0.0-2", "2.0.0"]), some("2.0.0"));
    assert_eq!(picked("2.0.0-beta.1", &["2.0.0-5"]), None);
}

#[test]
fn track_identity_case_insensitive() {
    assert_eq!(track(&v("2.0.0-beta.3")).as_deref(), Some("beta"));
    assert_eq!(track(&v("2.0.0-Beta.3")).as_deref(), Some("beta"));
    assert_eq!(track(&v("2.0.0")), None);
    assert_eq!(
        picked("2.0.0-Beta.1", &["v2.0.0-beta.2"]),
        some("2.0.0-beta.2")
    );
}

#[test]
fn semver_precedence() {
    let chain = [
        "1.0.0-alpha",
        "1.0.0-alpha.1",
        "1.0.0-alpha.beta",
        "1.0.0-beta",
        "1.0.0-beta.2",
        "1.0.0-beta.11",
        "1.0.0-rc.1",
        "1.0.0",
        "1.0.1",
        "1.1.0",
        "2.0.0",
    ];
    for pair in chain.windows(2) {
        assert_eq!(
            v(pair[0]).cmp_precedence(&v(pair[1])),
            Ordering::Less,
            "{} < {}",
            pair[0],
            pair[1]
        );
    }
    assert_eq!(v("1.0.0+a").cmp_precedence(&v("1.0.0+b")), Ordering::Equal);
    assert_eq!(
        v("1.0.0-rc.1+x").cmp_precedence(&v("1.0.0-rc.1")),
        Ordering::Equal
    );
}

#[test]
fn semver_case_sensitive_precedence() {
    assert!(v("1.0.0-Beta") < v("1.0.0-beta"));
    assert!(v("1.0.0-RC.1") < v("1.0.0-beta"));
}

#[test]
fn semver_rejects() {
    for bad in [
        "01.0.0",
        "1.00.0",
        "1.0.0-01",
        "1.0.0-",
        "1.0.0-a..b",
        "1.0.0-a.",
        "1.0.0+",
        "1.0.0+a..b",
        "1.0.0+a_b",
        "1.0.0-a_b",
        "1.0",
        "1.0.0.0",
        " 1.0.0",
        "1.0.0 ",
        "=1.0.0",
        "^1.0.0",
        "v1.0.0",
        "+1.0.0",
        "1.+0.0",
        "",
    ] {
        assert!(Version::parse(bad).is_err(), "{bad:?} should be rejected");
    }
    assert_eq!(parse_tag("vv1.0.0"), None);
    assert_eq!(parse_tag("V1.0.0"), None);
    assert!(parse_tag("v1.0.0").is_some());
}

#[test]
fn semver_numeric_limits() {
    assert!(Version::parse("18446744073709551616.0.0").is_err());
    assert!(Version::parse("1.0.0-a123456789012345678901234567890").is_ok());
    // A numeric pre-release identifier beyond u64 is valid SemVer and compares numerically.
    let big = v("1.0.0-123456789012345678901234567890");
    assert_eq!(track(&big), None);
    assert_eq!(big.cmp_precedence(&v("1.0.0-9")), Ordering::Greater);
    assert_eq!(big.cmp_precedence(&v("1.0.0-a")), Ordering::Less);
}

#[test]
fn semver_accepts() {
    for good in [
        "0.0.0",
        "1.0.0-0",
        "1.0.0-0a",
        "1.0.0-x-y.1",
        "1.0.0+001",
        "1.0.0-rc.1+build.01",
        "18446744073709551615.18446744073709551615.18446744073709551615",
    ] {
        assert!(Version::parse(good).is_ok(), "{good:?} should parse");
    }
    assert!(v("1.0.0+001").pre.is_empty());
    assert!(!v("1.0.0-0").pre.is_empty());
    assert_eq!(track(&v("1.0.0-0a")).as_deref(), Some("0a"));
}

#[test]
fn normalize_ignores_build_metadata_for_ordering() {
    let raw = ["v2.0.0+a", "v2.0.0+b", "v1.0.0"]
        .iter()
        .map(|t| serde_json::from_value::<GhRelease>(gh_json(t)).unwrap())
        .collect();
    let tags: Vec<String> = normalize_releases(raw).into_iter().map(|r| r.tag).collect();
    assert_eq!(tags, ["v2.0.0+a", "v2.0.0+b", "v1.0.0"]);
}

#[test]
fn select_update_ties_on_build_metadata() {
    let update = select_update("2.0.0", &rels(&["v2.0.1+b", "v2.0.1+a"])).unwrap();
    assert_eq!(update.tag, "v2.0.1+a");
    assert_eq!(update.version, "2.0.1");
}

// ---- Base selection ---------------------------------------------------------------------------

#[test]
fn choose_base_table() {
    let now = t0();
    let hour = chrono::Duration::hours(1);
    let cache = |at| known(at, "cache", &["v2.0.0-beta.5"]);
    let mem = |at| known(at, "mem", &["v2.0.0-beta.4"]);
    let pick = |c: Option<Known>, m: Option<Known>| choose_base(c, m, now).and_then(|k| k.etag);

    assert_eq!(pick(Some(cache(now - hour)), None), quoted("cache"));
    assert_eq!(pick(None, Some(mem(now - hour))), quoted("mem"));
    assert_eq!(pick(None, None), None);
    // The newer wins; a tie goes to the cache.
    assert_eq!(
        pick(Some(cache(now - hour)), Some(mem(now - hour * 2))),
        quoted("cache")
    );
    assert_eq!(
        pick(Some(cache(now - hour * 2)), Some(mem(now - hour))),
        quoted("mem")
    );
    assert_eq!(
        pick(Some(cache(now - hour)), Some(mem(now - hour))),
        quoted("cache")
    );
    // A future-dated cache ranks below memory, wins alone, and is never fresh.
    assert_eq!(
        pick(Some(cache(now + hour)), Some(mem(now - hour * 2))),
        quoted("mem")
    );
    let alone = choose_base(Some(cache(now + hour)), None, now).unwrap();
    assert_eq!(alone.etag, quoted("cache"));
    assert!(!is_fresh(&alone, 604_800, now));
    // A future-dated memory value is compared as-is.
    assert_eq!(
        pick(Some(cache(now - hour)), Some(mem(now + hour))),
        quoted("mem")
    );
    assert_eq!(
        pick(Some(cache(now + hour * 2)), Some(mem(now + hour))),
        quoted("mem")
    );
}

#[test]
fn is_fresh_table() {
    let now = t0();
    let at = |secs: i64| known(now - chrono::Duration::seconds(secs), "e", &[]);
    assert!(is_fresh(&at(0), 300, now));
    assert!(is_fresh(&at(299), 300, now));
    assert!(!is_fresh(&at(300), 300, now));
    assert!(!is_fresh(&at(0), 0, now));
    assert!(!is_fresh(&at(-1), 300, now));
}

// ---- AC3: fetch, cache and checker over loopback ----------------------------------------------

#[test]
fn initial_fetch_writes_cache() {
    let server = MockServer::new(Reply::ok("\"e1\"", &["v2.0.0-beta.4"]));
    let tmp = TempDir::new().unwrap();
    let cache = tmp.path().join("nested/update-check.json");
    let h = spawn_checker(&server.url, Some(cache.clone()), Opts::default());
    h.wait_checks(1);
    assert_eq!(server.requests(), 1);
    assert_eq!(
        server.header(0, "accept").as_deref(),
        Some("application/vnd.github+json")
    );
    assert_eq!(
        server.header(0, "user-agent"),
        Some(format!("autobuild/{RUNNING_VERSION}"))
    );
    assert_eq!(server.header(0, "if-none-match"), None);
    assert_eq!(h.snapshot_version(), some("2.0.0-beta.4"));
    let written = read_cache(&cache).expect("cache written");
    assert_eq!(written.v, CACHE_VERSION);
    assert_eq!(written.etag, quoted("\"e1\""));
    assert_eq!(written.checked_at, t0());
    assert_eq!(written.releases, rels(&["v2.0.0-beta.4"]));
}

#[test]
fn etag_304_preserves_cached_releases() {
    let server = MockServer::new(Reply::status(304));
    let tmp = TempDir::new().unwrap();
    let cache = tmp.path().join("update-check.json");
    seed_cache(
        &cache,
        t0() - chrono::Duration::days(1),
        "\"e1\"",
        &["v2.0.0-beta.4"],
    );
    let h = spawn_checker(
        &server.url,
        Some(cache.clone()),
        Opts {
            cfg: interval(300),
            ..Opts::default()
        },
    );
    h.wait_checks(1);
    assert_eq!(server.header(0, "if-none-match"), quoted("\"e1\""));
    assert_eq!(h.snapshot_version(), some("2.0.0-beta.4"));
    let written = read_cache(&cache).unwrap();
    assert_eq!(written.checked_at, t0());
    assert_eq!(written.etag, quoted("\"e1\""));
    assert_eq!(written.releases, rels(&["v2.0.0-beta.4"]));
}

#[test]
fn fresh_cache_skips_fetch() {
    let server = MockServer::new(Reply::ok("\"e2\"", &["v2.0.0-beta.9"]));
    let tmp = TempDir::new().unwrap();
    let cache = tmp.path().join("update-check.json");
    seed_cache(
        &cache,
        t0() - chrono::Duration::seconds(60),
        "\"e1\"",
        &["v2.0.0-beta.4"],
    );
    let h = spawn_checker(
        &server.url,
        Some(cache),
        Opts {
            cfg: interval(3600),
            ..Opts::default()
        },
    );
    h.wait_checks(1);
    assert_eq!(h.snapshot_version(), some("2.0.0-beta.4"));
    thread::sleep(Duration::from_millis(100));
    assert_eq!(server.requests(), 0);
}

fn stale_cache_published_before_revalidation_case(interval_secs: u64, fail: bool) {
    let server = MockServer::new(Reply::status(500));
    server.hold(true);
    let tmp = TempDir::new().unwrap();
    let cache = tmp.path().join("update-check.json");
    seed_cache(
        &cache,
        t0() - chrono::Duration::days(1),
        "\"cache-b4\"",
        &["v2.0.0-beta.4"],
    );
    let h = spawn_checker(
        &server.url,
        Some(cache.clone()),
        Opts {
            cfg: interval(interval_secs),
            ..Opts::default()
        },
    );
    server.wait_requests(1);
    assert_eq!(h.snapshot_version(), some("2.0.0-beta.4"));
    assert_eq!(h.checks(), 0, "the response is still held");
    assert_eq!(server.header(0, "if-none-match"), quoted("\"cache-b4\""));
    if fail {
        server.release(Reply::status(500));
        h.wait_checks(1);
        assert_eq!(h.snapshot_version(), some("2.0.0-beta.4"));
        let unchanged = read_cache(&cache).unwrap();
        assert_eq!(unchanged.checked_at, t0() - chrono::Duration::days(1));
        assert_eq!(unchanged.etag, quoted("\"cache-b4\""));
    } else {
        server.release(Reply::ok("\"net-b5\"", &["v2.0.0-beta.5", "v2.0.0-beta.4"]));
        h.wait_checks(1);
        assert_eq!(h.snapshot_version(), some("2.0.0-beta.5"));
        assert_eq!(cached_tags(&cache), ["v2.0.0-beta.5", "v2.0.0-beta.4"]);
        assert_eq!(read_cache(&cache).unwrap().etag, quoted("\"net-b5\""));
    }
}

#[test]
fn stale_cache_published_before_revalidation() {
    stale_cache_published_before_revalidation_case(300, false);
    stale_cache_published_before_revalidation_case(300, true);
}

#[test]
fn interval_zero_startup_publishes_cache_first() {
    stale_cache_published_before_revalidation_case(0, false);
    stale_cache_published_before_revalidation_case(0, true);
}

#[derive(Clone, Copy, Debug)]
enum Damage {
    Corrupt,
    Delete,
}

fn damage(path: &Path, how: Damage) {
    match how {
        Damage::Corrupt => std::fs::write(path, "{").unwrap(),
        Damage::Delete => std::fs::remove_file(path).unwrap(),
    }
}

#[test]
fn corrupt_cache_keeps_prior_snapshot() {
    for how in [Damage::Corrupt, Damage::Delete] {
        let server = MockServer::new(Reply::ok("\"net-b4\"", &["v2.0.0-beta.4"]));
        let tmp = TempDir::new().unwrap();
        let cache = tmp.path().join("update-check.json");
        let h = spawn_checker(&server.url, Some(cache.clone()), Opts::default());
        h.wait_checks(1);
        assert_eq!(h.snapshot_version(), some("2.0.0-beta.4"), "{how:?}");

        damage(&cache, how);
        server.hold(true);
        h.checker.force_check();
        server.wait_requests(2);
        assert_eq!(h.snapshot_version(), some("2.0.0-beta.4"), "{how:?}");
        assert_eq!(
            server.header(1, "if-none-match"),
            quoted("\"net-b4\""),
            "{how:?}"
        );
        server.release(Reply::status(500));
        h.wait_checks(2);
        assert_eq!(h.snapshot_version(), some("2.0.0-beta.4"), "{how:?}");
    }
}

#[test]
fn unwritable_cache_keeps_prior_snapshot() {
    let server = MockServer::new(Reply::ok("\"net-b4\"", &["v2.0.0-beta.4"]));
    let tmp = TempDir::new().unwrap();
    std::fs::write(tmp.path().join("blocker"), "not a directory").unwrap();
    let cache = tmp.path().join("blocker/update-check.json");
    let h = spawn_checker(&server.url, Some(cache), Opts::default());
    h.wait_checks(1);
    assert_eq!(h.snapshot_version(), some("2.0.0-beta.4"));

    server.hold(true);
    h.checker.force_check();
    server.wait_requests(2);
    assert_eq!(h.snapshot_version(), some("2.0.0-beta.4"));
    assert_eq!(server.header(1, "if-none-match"), quoted("\"net-b4\""));
    server.release(Reply::status(500));
    h.wait_checks(2);
    assert_eq!(h.snapshot_version(), some("2.0.0-beta.4"));
}

#[test]
fn older_valid_cache_does_not_downgrade_snapshot() {
    let server = MockServer::new(Reply::ok("\"net-b4\"", &["v2.0.0-beta.4"]));
    let tmp = TempDir::new().unwrap();
    let cache = tmp.path().join("update-check.json");
    let h = spawn_checker(
        &server.url,
        Some(cache.clone()),
        Opts {
            running: "2.0.0-beta.2",
            ..Opts::default()
        },
    );
    h.wait_checks(1);
    assert_eq!(h.snapshot_version(), some("2.0.0-beta.4"));

    seed_cache(
        &cache,
        t0() - chrono::Duration::hours(1),
        "\"cache-b3\"",
        &["v2.0.0-beta.3"],
    );
    server.hold(true);
    h.checker.force_check();
    server.wait_requests(2);
    assert_eq!(h.snapshot_version(), some("2.0.0-beta.4"));
    assert_eq!(server.header(1, "if-none-match"), quoted("\"net-b4\""));
    server.release(Reply::status(500));
    h.wait_checks(2);
    assert_eq!(h.snapshot_version(), some("2.0.0-beta.4"));
}

#[test]
fn newer_valid_cache_replaces_snapshot() {
    for how in [Damage::Delete, Damage::Corrupt] {
        let server = MockServer::new(Reply::ok("\"net-b4\"", &["v2.0.0-beta.4"]));
        let tmp = TempDir::new().unwrap();
        let cache = tmp.path().join("update-check.json");
        let h = spawn_checker(&server.url, Some(cache.clone()), Opts::default());
        h.wait_checks(1);
        assert_eq!(h.snapshot_version(), some("2.0.0-beta.4"), "{how:?}");

        // Another process writes a newer cache.
        seed_cache(
            &cache,
            t0() + chrono::Duration::minutes(1),
            "\"cache-b5\"",
            &["v2.0.0-beta.5"],
        );
        h.set_clock(t0() + chrono::Duration::minutes(2));
        server.hold(true);
        h.checker.force_check();
        server.wait_requests(2);
        assert_eq!(h.snapshot_version(), some("2.0.0-beta.5"), "{how:?}");
        assert_eq!(
            server.header(1, "if-none-match"),
            quoted("\"cache-b5\""),
            "{how:?}"
        );
        server.release(Reply::status(500));
        h.wait_checks(2);
        assert_eq!(h.snapshot_version(), some("2.0.0-beta.5"), "{how:?}");

        // The adopted cache disappears; memory keeps it, ETag included.
        damage(&cache, how);
        h.checker.force_check();
        server.wait_requests(3);
        assert_eq!(h.snapshot_version(), some("2.0.0-beta.5"), "{how:?}");
        assert_eq!(
            server.header(2, "if-none-match"),
            quoted("\"cache-b5\""),
            "{how:?}"
        );
        server.release(Reply::status(500));
        h.wait_checks(3);
        assert_eq!(h.snapshot_version(), some("2.0.0-beta.5"), "{how:?}");
    }
}

#[test]
fn cache_only_adoption_survives_older_cache_and_failure() {
    let server = MockServer::new(Reply::status(500));
    server.hold(true);
    let tmp = TempDir::new().unwrap();
    let cache = tmp.path().join("update-check.json");
    seed_cache(
        &cache,
        t0() - chrono::Duration::hours(1),
        "\"cache-b5\"",
        &["v2.0.0-beta.5"],
    );
    let h = spawn_checker(&server.url, Some(cache.clone()), Opts::default());
    server.wait_requests(1);
    assert_eq!(h.snapshot_version(), some("2.0.0-beta.5"));
    assert_eq!(server.header(0, "if-none-match"), quoted("\"cache-b5\""));
    server.release(Reply::status(500));
    h.wait_checks(1);
    assert_eq!(h.snapshot_version(), some("2.0.0-beta.5"));

    let older: [(&str, &[&str]); 2] = [
        ("\"cache-b4\"", &["v2.0.0-beta.4"]),
        ("\"cache-empty\"", &[]),
    ];
    for (round, (etag, tags)) in older.into_iter().enumerate() {
        seed_cache(&cache, t0() - chrono::Duration::hours(2), etag, tags);
        h.checker.force_check();
        server.wait_requests(round + 2);
        assert_eq!(h.snapshot_version(), some("2.0.0-beta.5"), "{etag}");
        assert_eq!(
            server.header(round + 1, "if-none-match"),
            quoted("\"cache-b5\""),
            "{etag}"
        );
        server.release(Reply::status(500));
        h.wait_checks(round as u64 + 2);
        assert_eq!(h.snapshot_version(), some("2.0.0-beta.5"), "{etag}");
    }
}

#[test]
fn successful_empty_response_clears_snapshot() {
    let server = MockServer::new(Reply::ok("\"net-b4\"", &["v2.0.0-beta.4"]));
    let tmp = TempDir::new().unwrap();
    let cache = tmp.path().join("update-check.json");
    let h = spawn_checker(&server.url, Some(cache.clone()), Opts::default());
    h.wait_checks(1);
    assert_eq!(h.snapshot_version(), some("2.0.0-beta.4"));

    h.set_clock(t0() + chrono::Duration::minutes(1));
    server.set_default(Reply::ok("\"net-empty\"", &[]));
    h.checker.force_check();
    h.wait_checks(2);
    assert_eq!(h.snapshot_version(), None);

    // An older cache cannot bring the update back.
    seed_cache(&cache, t0(), "\"cache-old\"", &["v2.0.0-beta.4"]);
    server.set_default(Reply::status(500));
    h.checker.force_check();
    h.wait_checks(3);
    assert_eq!(server.header(2, "if-none-match"), quoted("\"net-empty\""));
    assert_eq!(h.snapshot_version(), None);
}

#[test]
fn body_truncated_to_16k() {
    let body: String = std::iter::once('a')
        .chain(std::iter::repeat_n('é', 20 * 1024))
        .collect();
    assert!(body.len() > 40 * 1024);
    let mut release = gh_json("v2.0.0");
    release["body"] = json!(body);
    let server = MockServer::new(Reply {
        status: 200,
        etag: None,
        body: serde_json::to_string(&json!([release])).unwrap(),
    });
    let Fetched::Fresh { releases, etag } =
        fetch(&test_agent(Duration::from_secs(5)), &server.url, None).unwrap()
    else {
        panic!("expected a fresh response");
    };
    assert_eq!(etag, None);
    let kept = &releases[0].body;
    assert!(kept.len() <= MAX_BODY_BYTES);
    assert!(kept.len() > MAX_BODY_BYTES - 4);
    assert!(body.starts_with(kept.as_str()));
}

#[test]
fn keeps_top_20_sorted() {
    let mut tags: Vec<String> = (0..25).map(|i| format!("v2.0.{i}")).collect();
    tags.push("v2.0.0-beta.1".to_string());
    tags.swap(3, 17);
    tags.swap(0, 24);
    let refs: Vec<&str> = tags.iter().map(String::as_str).collect();
    let server = MockServer::new(Reply::ok("\"e\"", &refs));
    let Fetched::Fresh { releases, etag } =
        fetch(&test_agent(Duration::from_secs(5)), &server.url, None).unwrap()
    else {
        panic!("expected a fresh response");
    };
    assert_eq!(etag, quoted("\"e\""));
    let got: Vec<&str> = releases.iter().map(|r| r.tag.as_str()).collect();
    let want: Vec<String> = (5..25).rev().map(|i| format!("v2.0.{i}")).collect();
    assert_eq!(got, want);
}

#[test]
fn atomic_cache_write() {
    let tmp = TempDir::new().unwrap();
    let cache = tmp.path().join("update-check.json");
    let first = UpdateCache::from(&known(t0(), "\"a\"", &["v2.0.0-beta.4"]));
    write_cache(&cache, &first).unwrap();
    let back = read_cache(&cache).unwrap();
    assert_eq!(Known::from(back), Known::from(first));

    let stop = Arc::new(AtomicBool::new(false));
    let reader = {
        let (cache, stop) = (cache.clone(), Arc::clone(&stop));
        thread::spawn(move || {
            let mut reads = 0u32;
            while !stop.load(AtomicOrdering::SeqCst) {
                let bytes = std::fs::read(&cache).expect("the cache always exists");
                serde_json::from_slice::<UpdateCache>(&bytes).expect("always valid JSON");
                reads += 1;
            }
            reads
        })
    };
    let writers: Vec<_> = (0..2)
        .map(|w| {
            let cache = cache.clone();
            thread::spawn(move || {
                for i in 0..50 {
                    let tags: Vec<String> = (0..20).map(|n| format!("v{w}.{i}.{n}")).collect();
                    let refs: Vec<&str> = tags.iter().map(String::as_str).collect();
                    seed_cache(&cache, t0(), &format!("\"{w}-{i}\""), &refs);
                }
            })
        })
        .collect();
    for w in writers {
        w.join().unwrap();
    }
    stop.store(true, AtomicOrdering::SeqCst);
    assert!(reader.join().unwrap() > 0);
    let names: Vec<_> = std::fs::read_dir(tmp.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, [OsString::from("update-check.json")]);
}

#[test]
fn corrupt_or_v2_cache_treated_as_absent() {
    let tmp = TempDir::new().unwrap();
    let cache = tmp.path().join("update-check.json");
    let c = ctx("http://127.0.0.1:1/unused", Some(cache.clone()));
    assert_eq!(read_cached(&c), None, "missing");
    std::fs::write(&cache, "{").unwrap();
    assert_eq!(read_cached(&c), None, "invalid JSON");
    let mut v2 =
        serde_json::to_value(UpdateCache::from(&known(t0(), "\"e\"", &["v2.0.0"]))).unwrap();
    v2["v"] = json!(2);
    std::fs::write(&cache, v2.to_string()).unwrap();
    assert_eq!(read_cached(&c), None, "unknown v");
    std::fs::write(&cache, [0xff, 0xfe]).unwrap();
    assert_eq!(read_cached(&c), None, "not UTF-8");
    assert_eq!(read_cached(&ctx("http://127.0.0.1:1/unused", None)), None);
}

#[test]
fn valid_empty_cache_is_some() {
    let tmp = TempDir::new().unwrap();
    let cache = tmp.path().join("update-check.json");
    seed_cache(&cache, t0(), "\"e\"", &[]);
    let got = read_cached(&ctx("http://127.0.0.1:1/unused", Some(cache))).unwrap();
    assert_eq!(got, known(t0(), "\"e\"", &[]));
}

#[test]
fn cache_path_resolution() {
    let path = |xdg: Option<&str>, home: Option<&str>, macos: bool| {
        cache_path_from(
            |key| match key {
                "XDG_CACHE_HOME" => xdg.map(OsString::from),
                "HOME" => home.map(OsString::from),
                _ => None,
            },
            macos,
        )
    };
    let p = |s: &str| Some(PathBuf::from(s));
    assert_eq!(
        path(Some("/x"), Some("/h"), false),
        p("/x/autobuild/update-check.json")
    );
    assert_eq!(
        path(Some("/x"), Some("/h"), true),
        p("/x/autobuild/update-check.json")
    );
    assert_eq!(
        path(Some(""), Some("/h"), false),
        p("/h/.cache/autobuild/update-check.json")
    );
    assert_eq!(
        path(Some("relative"), Some("/h"), false),
        p("/h/.cache/autobuild/update-check.json")
    );
    assert_eq!(
        path(None, Some("/h"), false),
        p("/h/.cache/autobuild/update-check.json")
    );
    assert_eq!(
        path(None, Some("/h"), true),
        p("/h/Library/Caches/autobuild/update-check.json")
    );
    assert_eq!(path(None, None, false), None);
    assert_eq!(path(None, Some(""), true), None);
    assert_eq!(
        path(Some("/x"), None, false),
        p("/x/autobuild/update-check.json")
    );
}

// ---- Silent failure ---------------------------------------------------------------------------

#[test]
fn http_500_is_silent() {
    let server = MockServer::new(Reply::raw(500, "{\"message\":\"boom\"}"));
    let tmp = TempDir::new().unwrap();
    let cache = tmp.path().join("update-check.json");
    let stale = t0() - chrono::Duration::days(1);
    seed_cache(&cache, stale, "\"e1\"", &["v2.0.0-beta.4"]);
    let c = ctx(&server.url, Some(cache.clone()));
    assert_eq!(fetch(&c.agent, &c.url, None), Err(FetchError::Status(500)));
    let base = read_cached(&c).unwrap();
    assert_eq!(revalidate(&c, Some(&base), t0()), None);
    let after = read_cache(&cache).unwrap();
    assert_eq!(after.checked_at, stale);
    assert_eq!(after.releases, rels(&["v2.0.0-beta.4"]));
}

#[test]
fn timeout_is_silent() {
    let server = MockServer::new(Reply::status(500));
    server.hold(true);
    let started = Instant::now();
    let got = fetch(&test_agent(Duration::from_millis(200)), &server.url, None);
    assert_eq!(got, Err(FetchError::Transport));
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn invalid_json_is_silent() {
    let server = MockServer::new(Reply::raw(200, "not json"));
    let c = ctx(&server.url, None);
    assert_eq!(fetch(&c.agent, &c.url, None), Err(FetchError::Json));
    assert_eq!(revalidate(&c, None, t0()), None);
    // A 304 without a base (no ETag was sent) is an error too.
    server.set_default(Reply::status(304));
    assert_eq!(revalidate(&c, None, t0()), None);
}

#[test]
fn connection_refused_is_silent() {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let c = ctx(&format!("http://127.0.0.1:{port}/releases"), None);
    assert_eq!(fetch(&c.agent, &c.url, None), Err(FetchError::Transport));
    assert_eq!(revalidate(&c, None, t0()), None);
}

// ---- Opt-outs ---------------------------------------------------------------------------------

#[test]
fn check_false_makes_no_requests_or_cache_reads() {
    let server = MockServer::new(Reply::ok("\"e\"", &["v2.0.0-beta.4"]));
    let tmp = TempDir::new().unwrap();
    let cache = tmp.path().join("update-check.json");
    seed_cache(&cache, t0(), "\"e\"", &["v2.0.0-beta.4"]);
    let h = spawn_checker(
        &server.url,
        Some(cache),
        Opts {
            cfg: UpdatesConfig {
                check: false,
                check_interval_seconds: 300,
            },
            ..Opts::default()
        },
    );
    thread::sleep(Duration::from_millis(200));
    assert_eq!(server.requests(), 0);
    assert_eq!(h.checks(), 0);
    assert_eq!(h.snapshot_version(), None);
}

#[test]
fn toggle_check_hot_reload() {
    let server = MockServer::new(Reply::ok("\"e\"", &["v2.0.0-beta.4"]));
    let tmp = TempDir::new().unwrap();
    let h = spawn_checker(
        &server.url,
        Some(tmp.path().join("update-check.json")),
        Opts {
            cfg: UpdatesConfig {
                check: false,
                check_interval_seconds: 300,
            },
            ..Opts::default()
        },
    );
    thread::sleep(Duration::from_millis(100));
    assert_eq!(server.requests(), 0);

    h.cfg.lock().unwrap().check = true;
    server.wait_requests(1);
    wait_until("snapshot after enabling", || h.snapshot_version().is_some());
    assert_eq!(h.snapshot_version(), some("2.0.0-beta.4"));

    h.cfg.lock().unwrap().check = false;
    wait_until("snapshot cleared", || h.snapshot_version().is_none());

    // Re-enabling checks at once (the fresh cache answers without a request).
    h.cfg.lock().unwrap().check = true;
    wait_until("snapshot after re-enabling", || {
        h.snapshot_version().is_some()
    });
    assert_eq!(server.requests(), 1);
}

#[test]
fn should_start_table() {
    let env = |s: &str| Some(OsString::from(s));
    assert!(should_start(None, false));
    assert!(should_start(env(""), false));
    assert!(!should_start(env("1"), false));
    assert!(!should_start(env("0"), false));
    assert!(!should_start(env("yes"), false));
    assert!(!should_start(None, true));
    assert!(!should_start(env(""), true));
}

#[test]
fn start_returns_none_under_cfg_test() {
    let tmp = TempDir::new().unwrap();
    let layout = Layout::new(tmp.path().to_path_buf(), LayoutKind::Shared);
    assert!(UpdateChecker::start(&layout, &UpdatesConfig::default()).is_none());
}

#[test]
fn checker_publishes_snapshot() {
    let server = MockServer::new(Reply::ok(
        "\"e\"",
        &["v2.1.0-alpha.1", "v2.0.0-beta.4", "v2.0.0-beta.2"],
    ));
    let tmp = TempDir::new().unwrap();
    let h = spawn_checker(
        &server.url,
        Some(tmp.path().join("update-check.json")),
        Opts::default(),
    );
    h.wait_checks(1);
    let update = h.checker.snapshot().unwrap();
    assert_eq!(update.version, "2.0.0-beta.4");
    assert_eq!(update.tag, "v2.0.0-beta.4");
    assert_eq!(update.name.as_deref(), Some("Autobuild v2.0.0-beta.4"));
    assert_eq!(update.body, "notes for v2.0.0-beta.4");
    assert_eq!(h.checker.reader().get(), Some(update));
}

#[test]
fn interval_zero_does_not_spin() {
    let server = MockServer::new(Reply::ok("\"e\"", &["v2.0.0-beta.4"]));
    let tmp = TempDir::new().unwrap();
    let h = spawn_checker(
        &server.url,
        Some(tmp.path().join("update-check.json")),
        Opts::default(),
    );
    // Wait for the first check so a delayed worker cannot fail the exact counts below.
    h.wait_checks(1);
    thread::sleep(Duration::from_millis(300));
    assert_eq!(server.requests(), 1);
    assert_eq!(h.checks(), 1);
}

// ---- Config reload ----------------------------------------------------------------------------

#[test]
fn layered_updates_config_hot_reload() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let base = root.join(CONFIG_FILE);
    let local = crate::config::local_config_path(root);
    let initial = UpdatesConfig {
        check: false,
        check_interval_seconds: 900,
    };
    let mut layered =
        LayeredUpdatesConfig::new(Layout::new(root.to_path_buf(), LayoutKind::Shared), initial);

    // Both files missing → defaults.
    assert_eq!(layered.get(), UpdatesConfig::default());
    assert_eq!(layered.parses, 1);
    // Unchanged bytes → no reparse.
    assert_eq!(layered.get(), UpdatesConfig::default());
    assert_eq!(layered.parses, 1);

    std::fs::write(&base, "[updates]\ncheck = false\n").unwrap();
    assert_eq!(
        layered.get(),
        UpdatesConfig {
            check: false,
            check_interval_seconds: DEFAULT_UPDATE_CHECK_INTERVAL_SECONDS,
        }
    );
    std::fs::write(
        &base,
        "[updates]\ncheck = false\ncheck_interval_seconds = 600\n",
    )
    .unwrap();
    let good = UpdatesConfig {
        check: false,
        check_interval_seconds: 600,
    };
    assert_eq!(layered.get(), good);
    assert_eq!(layered.parses, 3);
    assert_eq!(layered.get(), good);
    assert_eq!(layered.parses, 3);

    // An invalid edit keeps the last good value.
    std::fs::write(&base, "[updates]\ncheck_interval_seconds = 1\n").unwrap();
    assert_eq!(layered.get(), good);
    std::fs::write(&base, "[updates\n").unwrap();
    assert_eq!(layered.get(), good);

    // A local-only override layers over a valid base.
    std::fs::write(&base, "[updates]\ncheck_interval_seconds = 600\n").unwrap();
    std::fs::create_dir_all(local.parent().unwrap()).unwrap();
    std::fs::write(&local, "[updates]\ncheck = false\n").unwrap();
    assert_eq!(layered.get(), good);
    std::fs::write(&local, "[updates]\ncheck_interval_seconds = 0\n").unwrap();
    assert_eq!(layered.get(), interval(0));
    // An invalid local layer keeps the last good value.
    std::fs::write(&local, "[updates]\nbogus = true\n").unwrap();
    assert_eq!(layered.get(), interval(0));

    std::fs::remove_file(&base).unwrap();
    std::fs::remove_file(&local).unwrap();
    assert_eq!(layered.get(), UpdatesConfig::default());
}

#[test]
fn layered_updates_config_io_error_keeps_last_good() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    // A directory where the file should be: reading it is an I/O error, not "missing".
    std::fs::create_dir(root.join(CONFIG_FILE)).unwrap();
    let initial = interval(3600);
    let mut layered = LayeredUpdatesConfig::new(
        Layout::new(root.to_path_buf(), LayoutKind::Shared),
        initial.clone(),
    );
    assert_eq!(layered.get(), initial);
    assert_eq!(layered.parses, 0);
}

#[test]
fn layered_updates_config_reads_personal_primary_and_keeps_last_good_on_conflict() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let personal = crate::config::state_dir(root).join(CONFIG_FILE);
    std::fs::create_dir_all(personal.parent().unwrap()).unwrap();
    std::fs::write(
        &personal,
        "[updates]
check_interval_seconds = 600
",
    )
    .unwrap();
    let mut layered = LayeredUpdatesConfig::new(
        Layout::new(root.to_path_buf(), LayoutKind::Personal),
        UpdatesConfig::default(),
    );
    assert_eq!(layered.get(), interval(600));

    // Root `autobuild.toml` also appearing is a conflict: never read, never merged.
    std::fs::write(
        root.join(CONFIG_FILE),
        "[updates]
check = false
",
    )
    .unwrap();
    assert_eq!(layered.get(), interval(600));
    std::fs::write(
        &personal,
        "[updates]
check_interval_seconds = 900
",
    )
    .unwrap();
    assert_eq!(layered.get(), interval(600));

    // Resolving the conflict picks up the personal edit.
    std::fs::remove_file(root.join(CONFIG_FILE)).unwrap();
    assert_eq!(layered.get(), interval(900));
}

// ---- AC4: shutdown ----------------------------------------------------------------------------

#[test]
fn drop_while_idle_is_prompt() {
    let tmp = TempDir::new().unwrap();
    let h = spawn_checker(
        "http://127.0.0.1:1/unused",
        Some(tmp.path().join("update-check.json")),
        Opts {
            cfg: UpdatesConfig {
                check: false,
                check_interval_seconds: 300,
            },
            ..Opts::default()
        },
    );
    let reader = h.checker.reader();
    thread::sleep(Duration::from_millis(50));
    let started = Instant::now();
    drop(h);
    assert!(started.elapsed() < PROMPT, "{:?}", started.elapsed());
    assert!(reader.worker_exited());
}

#[test]
fn drop_mid_request_is_bounded_then_worker_exits() {
    let server = MockServer::new(Reply::status(500));
    server.hold(true);
    let tmp = TempDir::new().unwrap();
    let cache = tmp.path().join("update-check.json");
    seed_cache(
        &cache,
        t0() - chrono::Duration::days(1),
        "\"cache-b4\"",
        &["v2.0.0-beta.4"],
    );
    let h = spawn_checker(
        &server.url,
        Some(cache.clone()),
        Opts {
            cfg: interval(300),
            ..Opts::default()
        },
    );
    server.wait_requests(1);
    assert_eq!(h.snapshot_version(), some("2.0.0-beta.4"));
    let reader = h.checker.reader();

    let started = Instant::now();
    drop(h);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
    assert!(
        !reader.worker_exited(),
        "the worker is still inside the request"
    );

    server.release(Reply::ok("\"net-b5\"", &["v2.0.0-beta.5"]));
    let deadline = Instant::now() + Duration::from_secs(2);
    while !reader.worker_exited() {
        assert!(Instant::now() < deadline, "worker did not exit");
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        reader.get().map(|u| u.version.clone()),
        some("2.0.0-beta.4"),
        "no publication after stop"
    );
    thread::sleep(Duration::from_millis(300));
    assert_eq!(server.requests(), 1, "no request after stop");
    assert!(read_cache(&cache).is_some(), "the cache stays valid");
}

#[test]
fn stop_during_wait_is_not_lost() {
    let server = MockServer::new(Reply::ok("\"e\"", &["v2.0.0-beta.4"]));
    let tmp = TempDir::new().unwrap();
    let h = spawn_checker(
        &server.url,
        Some(tmp.path().join("update-check.json")),
        Opts {
            cfg: interval(300),
            config_recheck: Duration::from_secs(60),
            ..Opts::default()
        },
    );
    h.wait_checks(1);
    let reader = h.checker.reader();
    thread::sleep(Duration::from_millis(50));
    let started = Instant::now();
    drop(h);
    assert!(started.elapsed() < PROMPT, "{:?}", started.elapsed());
    assert!(reader.worker_exited());
}

#[test]
fn worker_panic_disconnects_after_cleanup() {
    let calls = Arc::new(StdMutex::new(0u32));
    let calls_w = Arc::clone(&calls);
    let checker = UpdateChecker::spawn_with(CheckerDeps {
        url: "http://127.0.0.1:1/unused".to_string(),
        cache_path: None,
        running_version: "2.0.0-beta.3".to_string(),
        request_timeout: Duration::from_secs(5),
        use_env_proxy: false,
        config_recheck: Duration::from_millis(20),
        config: Box::new(move || {
            let mut n = calls_w.lock().unwrap();
            *n += 1;
            assert!(*n < 2, "injected config panic (expected in this test)");
            UpdatesConfig {
                check: false,
                check_interval_seconds: 300,
            }
        }),
        now: Box::new(t0),
    })
    .unwrap();
    let reader = checker.reader();
    wait_until("worker exit after panic", || reader.worker_exited());
    let started = Instant::now();
    drop(checker);
    assert!(started.elapsed() < PROMPT, "{:?}", started.elapsed());
    assert_eq!(*calls.lock().unwrap_or_else(PoisonError::into_inner), 2);
}
