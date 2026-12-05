//! Offline integration test: the real `ureq` transport and `GitHubClient`
//! against a local axum mock of the GitHub API. Uses only the public API, an
//! in-memory env (no process-env mutation, no `gh`), and no live GitHub calls.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ab_github::{
    CooldownCause, EtagCache, GitHubApiError, GitHubClient, HttpConfig, HttpTransport, Method,
    RateLimitKind, RateLimitOrigin, RateLimitTransition, RateScope, RestOutcome, RestRequest,
    SystemClock, SystemCommandRunner, TransportErrorKind,
};
use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use serde_json::{Value, json};

const TOKEN: &str = "test-token";
const SECONDARY_403_MESSAGE: &str =
    "You have exceeded a secondary rate limit. Please wait a few minutes before you try again.";

#[derive(Default)]
struct Hits {
    secondary: AtomicUsize,
    secondary_403: AtomicUsize,
    primary: AtomicUsize,
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
}

/// Rejects any request missing the standard headers with 400.
fn check_standard_headers(headers: &HeaderMap) -> Result<(), Response> {
    let ok = header(headers, "authorization") == format!("Bearer {TOKEN}")
        && header(headers, "accept") == "application/vnd.github+json"
        && header(headers, "x-github-api-version") == "2022-11-28"
        && header(headers, "user-agent") == "ab-github-it/1.0";
    if ok {
        Ok(())
    } else {
        Err((
            StatusCode::BAD_REQUEST,
            format!("missing standard headers: {headers:?}"),
        )
            .into_response())
    }
}

fn with_headers(mut resp: Response, pairs: &[(&str, String)]) -> Response {
    for (k, v) in pairs {
        resp.headers_mut().insert(
            axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
            HeaderValue::from_str(v).unwrap(),
        );
    }
    resp
}

fn epoch_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn router(port: u16, hits: Arc<Hits>) -> Router {
    let issues = move |headers: HeaderMap, uri: Uri| async move {
        if let Err(resp) = check_standard_headers(&headers) {
            return resp;
        }
        let page2 = uri.query().unwrap_or("").contains("page=2");
        let etag = if page2 { "\"etag-p2\"" } else { "\"etag-p1\"" };
        let rate = [
            ("x-ratelimit-limit", "5000".to_owned()),
            ("x-ratelimit-remaining", "4990".to_owned()),
            ("x-ratelimit-used", "10".to_owned()),
            ("x-ratelimit-reset", (epoch_now() + 3600).to_string()),
            ("x-ratelimit-resource", "core".to_owned()),
        ];
        if header(&headers, "if-none-match") == etag {
            return with_headers(StatusCode::NOT_MODIFIED.into_response(), &rate);
        }
        let mut extra = vec![("etag", etag.to_owned())];
        let body = if page2 {
            json!([{"number": 3}])
        } else {
            extra.push((
                "link",
                format!(
                    "<http://127.0.0.1:{port}/repos/o/n/issues?per_page=100&page=2>; rel=\"next\", \
                     <http://127.0.0.1:{port}/repos/o/n/issues?per_page=100&page=2>; rel=\"last\""
                ),
            ));
            json!([{"number": 1}, {"number": 2}])
        };
        extra.extend(rate);
        with_headers(axum::Json(body).into_response(), &extra)
    };

    let echo = |method: axum::http::Method, headers: HeaderMap, body: Bytes| async move {
        if let Err(resp) = check_standard_headers(&headers) {
            return resp;
        }
        let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        axum::Json(json!({
            "method": method.as_str(),
            "content_type": header(&headers, "content-type"),
            "body": body,
        }))
        .into_response()
    };

    let graphql = |headers: HeaderMap, body: Bytes| async move {
        if let Err(resp) = check_standard_headers(&headers) {
            return resp;
        }
        let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let query = req["query"].as_str().unwrap_or("");
        if query.contains("fail") {
            axum::Json(json!({"data": null, "errors": [{"message": "Could not resolve", "type": "NOT_FOUND"}]}))
                .into_response()
        } else {
            axum::Json(json!({"data": {"viewer": {"login": "me"}, "vars": req["variables"]}}))
                .into_response()
        }
    };

    let secondary_hits = hits.clone();
    let secondary = move || {
        let hits = secondary_hits.clone();
        async move {
            hits.secondary.fetch_add(1, Ordering::SeqCst);
            with_headers(
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    axum::Json(json!({"message": "You have exceeded a secondary rate limit"})),
                )
                    .into_response(),
                &[
                    ("retry-after", "30".to_owned()),
                    ("x-github-request-id", "AB12:CD34".to_owned()),
                ],
            )
        }
    };

    let secondary_403_hits = hits.clone();
    let secondary_403 = move || {
        let hits = secondary_403_hits.clone();
        async move {
            hits.secondary_403.fetch_add(1, Ordering::SeqCst);
            // No Retry-After and a non-exhausted quota: only the secondary
            // body marker can classify this as rate-limited.
            with_headers(
                (
                    StatusCode::FORBIDDEN,
                    axum::Json(json!({"message": SECONDARY_403_MESSAGE})),
                )
                    .into_response(),
                &[
                    ("x-ratelimit-limit", "5000".to_owned()),
                    ("x-ratelimit-remaining", "4990".to_owned()),
                    ("x-ratelimit-reset", (epoch_now() + 3600).to_string()),
                    ("x-ratelimit-resource", "core".to_owned()),
                    ("x-github-request-id", "EF56:GH78".to_owned()),
                ],
            )
        }
    };

    let primary_hits = hits.clone();
    let primary = move || {
        let hits = primary_hits.clone();
        async move {
            hits.primary.fetch_add(1, Ordering::SeqCst);
            with_headers(
                (
                    StatusCode::FORBIDDEN,
                    axum::Json(json!({"message": "API rate limit exceeded"})),
                )
                    .into_response(),
                &[
                    ("x-ratelimit-limit", "5000".to_owned()),
                    ("x-ratelimit-remaining", "0".to_owned()),
                    ("x-ratelimit-reset", (epoch_now() + 120).to_string()),
                ],
            )
        }
    };

    Router::new()
        .route("/repos/o/n/issues", get(issues))
        .route("/echo", any(echo))
        .route("/graphql", post(graphql))
        .route("/limited/secondary", get(secondary))
        .route("/limited/secondary-403", get(secondary_403))
        .route("/limited/primary", get(primary))
        .route(
            "/forbidden",
            get(|| async {
                (
                    StatusCode::FORBIDDEN,
                    axum::Json(json!({"message": "Resource not accessible by integration"})),
                )
            }),
        )
        .route(
            "/missing",
            get(|| async {
                (
                    StatusCode::NOT_FOUND,
                    axum::Json(json!({"message": "Not Found"})),
                )
            }),
        )
}

struct Server {
    port: u16,
    hits: Arc<Hits>,
}

/// Starts the mock on an ephemeral port on a dedicated thread + runtime.
fn start_server() -> Server {
    let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    std_listener.set_nonblocking(true).unwrap();
    let port = std_listener.local_addr().unwrap().port();
    let hits = Arc::new(Hits::default());
    let app = router(port, hits.clone());
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(std_listener).unwrap();
            axum::serve(listener, app).await.unwrap();
        });
    });
    Server { port, hits }
}

fn client(port: u16) -> GitHubClient {
    let env: HashMap<String, String> = [
        (
            "AB_GITHUB_API_BASE".to_owned(),
            format!("http://127.0.0.1:{port}"),
        ),
        ("GITHUB_TOKEN".to_owned(), TOKEN.to_owned()),
    ]
    .into_iter()
    .collect();
    GitHubClient::from_env(
        Arc::new(env),
        Arc::new(SystemCommandRunner),
        Arc::new(SystemClock),
        Arc::new(HttpTransport::new(HttpConfig {
            use_env_proxy: false,
        })),
    )
    .user_agent("ab-github-it/1.0")
    .build()
    .expect("valid client")
}

#[test]
fn rest_pagination_etags_writes_graphql_and_errors() {
    let server = start_server();
    let client = client(server.port);

    // (a) paginate with headers asserted server-side, ETags and Link.
    let cache = EtagCache::new();
    let first = client.paginate("/repos/o/n/issues", Some(&cache)).unwrap();
    let numbers: Vec<_> = first
        .items
        .iter()
        .map(|i| i["number"].as_u64().unwrap())
        .collect();
    assert_eq!(numbers, [1, 2, 3]);
    assert!(!first.unchanged);
    assert_eq!(cache.len(), 2);

    // (b) repeat with matching If-None-Match -> 304 on every page.
    let second = client.paginate("/repos/o/n/issues", Some(&cache)).unwrap();
    assert!(second.unchanged);
    assert_eq!(second.items, first.items);
    match client
        .get_conditional("/repos/o/n/issues?per_page=100", Some("\"etag-p1\""))
        .unwrap()
    {
        RestOutcome::NotModified { rate_limit } => {
            assert_eq!(rate_limit.remaining, Some(4990));
            assert_eq!(rate_limit.resource.unwrap().as_str(), "core");
        }
        other => panic!("{other:?}"),
    }
    match client.get_conditional("/repos/o/n/issues", None).unwrap() {
        RestOutcome::Modified(resp) => {
            assert_eq!(resp.etag.as_deref(), Some("\"etag-p1\""));
            assert!(resp.link_next.unwrap().ends_with("page=2"));
            assert_eq!(resp.rate_limit.limit, Some(5000));
        }
        other => panic!("{other:?}"),
    }

    // (c) write methods carry method, JSON body and Content-Type.
    for method in [Method::Post, Method::Patch, Method::Put, Method::Delete] {
        let out: Value = client
            .send_json(method, "/echo", json!({"k": method.as_str()}))
            .unwrap();
        assert_eq!(out["method"], method.as_str());
        assert_eq!(out["content_type"], "application/json");
        assert_eq!(out["body"], json!({"k": method.as_str()}));
    }

    // (d) GraphQL data and errors.
    let data = client
        .graphql("query { viewer { login } }", json!({"a": 1}))
        .unwrap();
    assert_eq!(data["viewer"]["login"], "me");
    assert_eq!(data["vars"]["a"], 1);
    let err = client.graphql("query fail", json!({})).unwrap_err();
    match &err {
        GitHubApiError::GraphQl(f) => {
            assert_eq!(f.errors()[0].message(), "Could not resolve");
            assert_eq!(f.errors()[0].kind().unwrap().as_str(), "NOT_FOUND");
        }
        other => panic!("{other:?}"),
    }

    // (g) a 403 with no rate-limit markers is a plain HTTP error.
    let err = client.get_json::<Value>("/forbidden").unwrap_err();
    assert!(matches!(err, GitHubApiError::Http(_)), "{err:?}");
    assert_eq!(err.status(), Some(403));
    assert_eq!(
        err.message(),
        Some("Resource not accessible by integration")
    );
    assert!(client.take_rate_limit_transitions().is_empty());

    // 404 helper.
    let err = client.rest(RestRequest::get("/missing")).unwrap_err();
    assert!(err.is_not_found());
}

#[test]
fn secondary_rate_limit_then_local_refusal() {
    // (e)
    let server = start_server();
    let client = client(server.port);
    let before = SystemTime::now();
    let err = client.get_json::<Value>("/limited/secondary").unwrap_err();
    let GitHubApiError::RateLimited(rl) = &err else {
        panic!("{err:?}")
    };
    assert_eq!(rl.origin(), RateLimitOrigin::Response);
    assert_eq!(rl.cooldown().kind, RateLimitKind::Secondary);
    assert_eq!(
        rl.cooldown().cause,
        CooldownCause::RetryAfter { secs: Some(30) }
    );
    assert_eq!(err.status(), Some(429));
    assert_eq!(
        err.message(),
        Some("You have exceeded a secondary rate limit")
    );
    assert_eq!(err.request_id().unwrap().as_str(), "AB12:CD34");
    assert_eq!(
        err.rate_limit().unwrap().retry_after,
        Some(Duration::from_secs(30))
    );
    let until = err.retry_at().unwrap();
    assert!(
        until >= before + Duration::from_secs(30)
            && until <= SystemTime::now() + Duration::from_secs(30)
    );
    assert!(matches!(
        &client.take_rate_limit_transitions()[..],
        [RateLimitTransition::Entered(_)]
    ));

    let local = client.get_json::<Value>("/limited/secondary").unwrap_err();
    assert!(local.is_local_refusal());
    assert_eq!(local.status(), None);
    assert_eq!(local.rate_limit(), err.rate_limit());
    assert_eq!(
        server.hits.secondary.load(Ordering::SeqCst),
        1,
        "no network call during cooldown"
    );
}

#[test]
fn secondary_403_without_retry_after_uses_fallback_then_refuses_locally() {
    let server = start_server();
    let client = client(server.port);
    let before = SystemTime::now();
    let err = client
        .get_json::<Value>("/limited/secondary-403")
        .unwrap_err();
    let after = SystemTime::now();
    let GitHubApiError::RateLimited(rl) = &err else {
        panic!("{err:?}")
    };
    assert_eq!(rl.origin(), RateLimitOrigin::Response);
    assert_eq!(rl.cooldown().kind, RateLimitKind::Secondary);
    // Global secondary bucket, even though the resource header says `core`.
    assert_eq!(rl.cooldown().scope, RateScope::Secondary);
    assert_eq!(rl.cooldown().cause, CooldownCause::SecondaryMessage);
    assert_eq!(err.status(), Some(403));
    assert_eq!(err.message(), Some(SECONDARY_403_MESSAGE));
    assert_eq!(err.request_id().unwrap().as_str(), "EF56:GH78");
    let snapshot = err.rate_limit().unwrap();
    assert_eq!(snapshot.retry_after, None);
    assert_eq!(snapshot.remaining, Some(4990));

    // First strike without Retry-After: the 60s secondary backoff.
    let until = err.retry_at().unwrap();
    let fallback = Duration::from_secs(60);
    assert!(
        until >= before + fallback && until <= after + fallback,
        "cooldown {until:?} outside [{:?}, {:?}]",
        before + fallback,
        after + fallback
    );

    let transitions = client.take_rate_limit_transitions();
    assert!(
        matches!(
            &transitions[..],
            [RateLimitTransition::Entered(c)]
                if c.cause == CooldownCause::SecondaryMessage && c.until == until
        ),
        "{transitions:?}"
    );
    let rendered = transitions[0].to_string();
    assert!(
        rendered.starts_with("entered GitHub secondary rate limit (global) until "),
        "{rendered}"
    );

    let local = client
        .get_json::<Value>("/limited/secondary-403")
        .unwrap_err();
    assert!(local.is_local_refusal(), "{local:?}");
    assert_eq!(local.status(), None);
    assert_eq!(local.retry_at(), Some(until));
    assert_eq!(local.rate_limit(), err.rate_limit());
    assert_eq!(
        server.hits.secondary_403.load(Ordering::SeqCst),
        1,
        "no network call during cooldown"
    );
}

#[test]
fn primary_rate_limit_until_reset() {
    // (f)
    let server = start_server();
    let client = client(server.port);
    let err = client.get_json::<Value>("/limited/primary").unwrap_err();
    let GitHubApiError::RateLimited(rl) = &err else {
        panic!("{err:?}")
    };
    assert_eq!(rl.cooldown().kind, RateLimitKind::Primary);
    assert_eq!(err.status(), Some(403));
    let reset = err.rate_limit().unwrap().reset.unwrap();
    assert_eq!(err.retry_at(), Some(reset));
    assert!(reset > SystemTime::now() + Duration::from_secs(100));
    assert!(
        client
            .get_json::<Value>("/limited/primary")
            .unwrap_err()
            .is_local_refusal()
    );
    assert_eq!(server.hits.primary.load(Ordering::SeqCst), 1);
}

#[test]
fn closed_port_is_a_transport_error() {
    // (h)
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let err = client(port).get_json::<Value>("/x").unwrap_err();
    match &err {
        GitHubApiError::Transport(t) => assert_eq!(t.kind(), TransportErrorKind::Connect, "{err}"),
        other => panic!("{other:?}"),
    }
    assert!(!err.to_string().contains(TOKEN));
}
