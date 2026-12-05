use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::{Arc, Mutex};

use ab_github::testing::{FakeCommandRunner, FakeGitHubTransport, ManualClock, json_response};
use ab_github::{EnvSource, GitHubClient, RawResponse};
use serde_json::{Value, json};

use super::*;

const BASE: &str = "https://api.github.com";

#[derive(Clone)]
struct Page {
    status: u16,
    body: Value,
    etag: Option<String>,
    next: Option<String>,
}

fn ok(body: Value, etag: Option<&str>, next: Option<&str>) -> Page {
    Page {
        status: 200,
        body,
        etag: etag.map(str::to_owned),
        next: next.map(|n| format!("{BASE}{n}")),
    }
}

#[derive(Default)]
struct Server {
    pages: HashMap<String, Page>,
    /// One-shot overrides consumed before `pages`.
    once: HashMap<String, VecDeque<Page>>,
}

struct H {
    transport: Arc<FakeGitHubTransport>,
    client: GitHubClient,
    cache: EtagCache,
    server: Arc<Mutex<Server>>,
}

fn harness() -> H {
    let mut env = HashMap::new();
    env.insert("GITHUB_TOKEN".to_string(), "t".to_string());
    let env: Arc<dyn EnvSource> = Arc::new(env);
    let runner = Arc::new(FakeCommandRunner::new());
    runner.push_error(io::ErrorKind::NotFound, "no gh");
    let transport = Arc::new(FakeGitHubTransport::new());
    let server = Arc::new(Mutex::new(Server::default()));
    let srv = server.clone();
    transport.respond_with(move |req| {
        let key = req.path_and_query().to_owned();
        let mut s = srv.lock().unwrap();
        let page = match s.once.get_mut(&key).and_then(VecDeque::pop_front) {
            Some(p) => p,
            None => match s.pages.get(&key) {
                Some(p) => p.clone(),
                None => return json_response(404, json!({"message": "Not Found"})),
            },
        };
        if page.status == 200
            && page.etag.is_some()
            && req.header("if-none-match") == page.etag.as_deref()
        {
            return RawResponse::new(304);
        }
        let mut resp = json_response(page.status, page.body.clone());
        if let Some(e) = &page.etag {
            resp = resp.with_header("etag", e.clone());
        }
        if let Some(n) = &page.next {
            resp = resp.with_header("link", format!("<{n}>; rel=\"next\""));
        }
        resp
    });
    let clock = Arc::new(ManualClock::at_epoch_secs(1_700_000_000));
    let client = GitHubClient::from_env(env, runner, clock, transport.clone())
        .build()
        .unwrap();
    H {
        transport,
        client,
        cache: EtagCache::new(),
        server,
    }
}

impl H {
    fn set(&self, path: &str, page: Page) {
        self.server.lock().unwrap().pages.insert(path.into(), page);
    }
    fn once(&self, path: &str, page: Page) {
        self.server
            .lock()
            .unwrap()
            .once
            .entry(path.into())
            .or_default()
            .push_back(page);
    }
    fn fetch(&self, first: &str, shape: Shape) -> (Result<Chain, PageError>, Vec<String>) {
        let mut touched = Vec::new();
        let r = fetch_chain(
            &self.client,
            &self.cache,
            first,
            shape,
            &mut || true,
            &mut touched,
        );
        (r, touched)
    }
    fn n(&self) -> usize {
        self.transport.request_count()
    }
    fn conditional(&self) -> Vec<bool> {
        self.transport
            .requests()
            .iter()
            .map(|r| r.header("if-none-match").is_some())
            .collect()
    }
}

const P1: &str = "/repos/o/r/commits/s/check-runs?per_page=100";
const P2: &str = "/repos/o/r/commits/s/check-runs?per_page=100&page=2";
const P3: &str = "/repos/o/r/commits/s/check-runs?per_page=100&page=3";
const OBJ: Shape = Shape::Object("check_runs");

fn runs(ids: &[u64]) -> Value {
    json!({"total_count": ids.len(), "check_runs": ids.iter().map(|i| json!({"id": i})).collect::<Vec<_>>()})
}

fn three_pages(h: &H) {
    h.set(P1, ok(runs(&[1]), Some("e1"), Some(P2)));
    h.set(P2, ok(runs(&[2]), Some("e2"), Some(P3)));
    h.set(P3, ok(runs(&[3]), Some("e3"), None));
}

fn ids(chain: &Chain) -> Vec<u64> {
    chain
        .items
        .iter()
        .map(|v| v["id"].as_u64().unwrap())
        .collect()
}

#[test]
fn t1_t2_three_pages_then_all_304() {
    let h = harness();
    three_pages(&h);
    let (c, touched) = h.fetch(P1, OBJ);
    let c = c.unwrap();
    assert_eq!(ids(&c), vec![1, 2, 3]);
    assert!(!c.unchanged);
    assert_eq!(h.cache.len(), 3);
    assert_eq!(c.urls, touched);
    assert_eq!(c.urls[0], format!("{BASE}{P1}"));

    let (c, _) = h.fetch(P1, OBJ);
    let c = c.unwrap();
    assert_eq!(ids(&c), vec![1, 2, 3], "body and next link from the cache");
    assert!(c.unchanged);
    assert_eq!(h.n(), 6);
    assert_eq!(h.conditional()[3..], [true, true, true]);
}

#[test]
fn t3_mixed_304_and_200() {
    let h = harness();
    three_pages(&h);
    h.fetch(P1, OBJ).0.unwrap();
    h.set(P2, ok(runs(&[22]), Some("e2b"), Some(P3)));
    let c = h.fetch(P1, OBJ).0.unwrap();
    assert_eq!(ids(&c), vec![1, 22, 3]);
    assert!(!c.unchanged);
    assert_eq!(h.cache.get(&format!("{BASE}{P2}")).unwrap().etag, "e2b");
}

#[test]
fn t4_t5_shortened_and_changed_chains_prune_via_settle() {
    let h = harness();
    three_pages(&h);
    let mut owned = Vec::new();
    let (c, t) = h.fetch(P1, OBJ);
    let c = c.unwrap();
    settle_owned(&h.cache, &mut owned, t, Some(&c.urls), RETAINED_URL_CAP);
    assert_eq!(owned.len(), 3);

    // Shortened: page 1 changes and drops its next link.
    h.set(P1, ok(runs(&[1]), Some("e1b"), None));
    let before = h.n();
    let (c, t) = h.fetch(P1, OBJ);
    let c = c.unwrap();
    assert_eq!(h.n() - before, 1);
    settle_owned(&h.cache, &mut owned, t, Some(&c.urls), RETAINED_URL_CAP);
    assert_eq!(h.cache.len(), 1, "pages 2-3 pruned");
    assert!(h.cache.get(&format!("{BASE}{P2}")).is_none());

    // Changed: page 1 links to a different page 2.
    let alt = "/repos/o/r/commits/s/check-runs?per_page=100&page=2&cursor=b";
    h.set(P1, ok(runs(&[1]), Some("e1c"), Some(alt)));
    h.set(alt, ok(runs(&[5]), Some("ea"), None));
    let (c, t) = h.fetch(P1, OBJ);
    let c = c.unwrap();
    assert_eq!(ids(&c), vec![1, 5]);
    settle_owned(&h.cache, &mut owned, t, Some(&c.urls), RETAINED_URL_CAP);
    assert_eq!(h.cache.len(), 2);
    assert!(h.cache.get(&format!("{BASE}{alt}")).is_some());
}

#[test]
fn t6_200_without_etag_invalidates() {
    let h = harness();
    three_pages(&h);
    h.fetch(P1, OBJ).0.unwrap();
    h.set(P2, ok(runs(&[2]), None, Some(P3)));
    h.fetch(P1, OBJ).0.unwrap();
    assert!(h.cache.get(&format!("{BASE}{P2}")).is_none());
    let before = h.n();
    h.fetch(P1, OBJ).0.unwrap();
    let cond = h.conditional();
    assert_eq!(cond[before..], [true, false, true], "page 2 unconditional");
}

#[test]
fn t7_uncached_304_refetches_once() {
    let h = harness();
    h.set(P1, ok(runs(&[1]), Some("e1"), None));
    h.once(
        P1,
        Page {
            status: 304,
            body: Value::Null,
            etag: None,
            next: None,
        },
    );
    let c = h.fetch(P1, OBJ).0.unwrap();
    assert_eq!(ids(&c), vec![1]);
    assert_eq!(h.n(), 2);
    assert_eq!(h.conditional(), vec![false, false]);

    let h = harness();
    for _ in 0..2 {
        h.once(
            P1,
            Page {
                status: 304,
                body: Value::Null,
                etag: None,
                next: None,
            },
        );
    }
    let err = h.fetch(P1, OBJ).0.unwrap_err();
    assert!(
        matches!(err, PageError::Api(GitHubApiError::Decode { .. })),
        "{err:?}"
    );
    assert_eq!(h.n(), 2);
    assert!(h.cache.is_empty());
}

#[test]
fn t8_malformed_pages_are_not_cached() {
    let h = harness();
    h.set(P1, ok(json!({"total_count": 0}), Some("e"), None));
    assert_eq!(
        h.fetch(P1, OBJ).0.unwrap_err(),
        PageError::Malformed {
            url_idx: 0,
            key: Some("check_runs")
        }
    );
    h.set(P1, ok(json!({"check_runs": {}}), Some("e"), None));
    assert!(matches!(
        h.fetch(P1, OBJ).0,
        Err(PageError::Malformed { .. })
    ));
    h.set(P1, ok(json!({"x": 1}), Some("e"), None));
    assert!(matches!(
        h.fetch(P1, Shape::Array).0,
        Err(PageError::Malformed { key: None, .. })
    ));
    h.set(P1, ok(json!([1]), Some("e"), None));
    assert!(matches!(
        h.fetch(P1, Shape::Single).0,
        Err(PageError::Malformed { .. })
    ));
    assert!(h.cache.is_empty());
}

#[test]
fn t9_page_cap_after_exactly_100_requests() {
    let h = harness();
    h.transport.respond_with(|req| {
        let next = format!("{BASE}{}&n=1", req.path_and_query());
        json_response(200, json!([1])).with_header("link", format!("<{next}>; rel=\"next\""))
    });
    let (r, touched) = h.fetch("/repos/o/r/pulls/1/reviews?per_page=100", Shape::Array);
    assert_eq!(r.unwrap_err(), PageError::PageCap { limit: 100 });
    assert_eq!(h.n(), 100);
    assert_eq!(touched.len(), 100);
}

#[test]
fn t10_foreign_link_is_refused_without_a_request() {
    let h = harness();
    h.transport.respond_with(|_| {
        json_response(200, json!([1])).with_header("link", "<https://evil.example/x>; rel=\"next\"")
    });
    let err = h
        .fetch("/repos/o/r/pulls/1/reviews?per_page=100", Shape::Array)
        .0
        .unwrap_err();
    assert!(
        matches!(err, PageError::Api(GitHubApiError::InvalidRequest { .. })),
        "{err:?}"
    );
    assert_eq!(h.n(), 1);
}

#[test]
fn t11_admit_false_mid_chain_fences() {
    let h = harness();
    three_pages(&h);
    let mut calls = 0;
    let mut touched = Vec::new();
    let r = fetch_chain(
        &h.client,
        &h.cache,
        P1,
        OBJ,
        &mut || {
            calls += 1;
            calls < 2
        },
        &mut touched,
    );
    assert_eq!(r.unwrap_err(), PageError::Fenced);
    assert_eq!(h.n(), 1, "no request after the fence");
    assert_eq!(touched.len(), 1);
}

#[test]
fn t12_failed_chain_urls_stay_owned_then_collapse() {
    let h = harness();
    let mut owned = Vec::new();
    // Cycle 1: page 1 OK (cached), page 2 → 500.
    h.set(P1, ok(runs(&[1]), Some("e1"), Some(P2)));
    h.set(
        P2,
        Page {
            status: 500,
            body: json!({"message": "boom"}),
            etag: None,
            next: None,
        },
    );
    let (r, t) = h.fetch(P1, OBJ);
    assert!(matches!(r, Err(PageError::Api(_))));
    settle_owned(&h.cache, &mut owned, t, None, RETAINED_URL_CAP);
    assert_eq!(owned, vec![format!("{BASE}{P1}"), format!("{BASE}{P2}")]);
    // Cycle 2: page 1 → 200 with a different next; the chain succeeds.
    let alt = "/repos/o/r/commits/s/check-runs?per_page=100&page=2&v=2";
    h.set(P1, ok(runs(&[1]), Some("e1b"), Some(alt)));
    h.set(alt, ok(runs(&[2]), Some("e2"), None));
    let (r, t) = h.fetch(P1, OBJ);
    let c = r.unwrap();
    settle_owned(&h.cache, &mut owned, t, Some(&c.urls), RETAINED_URL_CAP);
    assert_eq!(h.cache.len(), owned.len(), "nothing orphaned");
    assert!(h.cache.get(&format!("{BASE}{alt}")).is_some());

    // A fenced chain's cached pages stay owned, so a full prune empties it.
    let h = harness();
    three_pages(&h);
    let mut calls = 0;
    let mut touched = Vec::new();
    let r = fetch_chain(
        &h.client,
        &h.cache,
        P1,
        OBJ,
        &mut || {
            calls += 1;
            calls < 3
        },
        &mut touched,
    );
    assert_eq!(r.unwrap_err(), PageError::Fenced);
    let mut owned = Vec::new();
    settle_owned(&h.cache, &mut owned, touched, None, RETAINED_URL_CAP);
    assert_eq!(h.cache.len(), 2);
    for u in owned.drain(..) {
        h.cache.remove(&u);
    }
    assert_eq!(h.cache.len(), 0);
}

#[test]
fn repeated_failures_with_changing_next_urls_stay_bounded() {
    let h = harness();
    let mut owned = Vec::new();
    let cap = 10;
    let mut max_seen = 0;
    for i in 0..50 {
        // Page 1 → page 2 (fresh URL each attempt, cached) → page 3 fails.
        let p2 = format!("/repos/o/r/commits/s/check-runs?per_page=100&page=2&a={i}");
        let p3 = format!("/repos/o/r/commits/s/check-runs?per_page=100&page=3&a={i}");
        h.set(P1, ok(runs(&[1]), Some(&format!("e1-{i}")), Some(&p2)));
        h.set(&p2, ok(runs(&[2]), Some("e2"), Some(&p3)));
        h.set(
            &p3,
            Page {
                status: 503,
                body: json!({}),
                etag: None,
                next: None,
            },
        );
        let (r, t) = h.fetch(P1, OBJ);
        assert!(r.is_err());
        settle_owned(&h.cache, &mut owned, t, None, cap);
        max_seen = max_seen.max(h.cache.len());
        assert!(owned.len() <= cap);
        assert!(h.cache.len() <= cap, "attempt {i}: {}", h.cache.len());
    }
    assert!(max_seen > 2, "the cache did grow before eviction");
    // Default cap is a small multiple of MAX_PAGES.
    assert_eq!(RETAINED_URL_CAP, 200);
}

#[test]
fn single_shape_ignores_link() {
    let h = harness();
    h.set(
        "/repos/o/r/pulls/1",
        ok(json!({"number": 1}), Some("e"), Some("/elsewhere")),
    );
    let c = h.fetch("/repos/o/r/pulls/1", Shape::Single).0.unwrap();
    assert_eq!(c.items, vec![json!({"number": 1})]);
    assert_eq!(h.n(), 1);
    assert_eq!(
        h.cache
            .get(&format!("{BASE}/repos/o/r/pulls/1"))
            .unwrap()
            .link_next,
        None
    );
}
