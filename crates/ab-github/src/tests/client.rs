//! Client behaviour over the fake transport: headers, URLs, 401 retry, ETags,
//! pagination, error mapping, rate limits (B1) and API base validation.

use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use serde_json::{Value, json};

use super::{Harness, T0, TOKEN, env, ok_json, reset_header};
use crate::client::{
    GitHubClient, RestOutcome, RestRequest, encode_component, parse_api_base, parse_link_next,
};
use crate::error::{
    ApiBaseProblem, GitHubApiError, InvalidRequestReason, RateLimitOrigin, UrlProblem,
};
use crate::etag::EtagCache;
use crate::ratelimit::{CooldownCause, RateLimitKind, RateLimitTransition, RateScope};
use crate::testing::{
    FakeCommandRunner, FakeGitHubTransport, ManualClock, assert_no_secret, json_response,
};
use crate::transport::{Method, RawResponse, TransportError, TransportErrorKind};

const BASE: &str = "https://api.github.com";

fn assert_send_sync<T: Send + Sync>() {}

#[test]
fn client_and_provider_are_send_sync() {
    assert_send_sync::<GitHubClient>();
    assert_send_sync::<crate::auth::CredentialProvider>();
    assert_send_sync::<EtagCache>();
}

#[test]
fn standard_headers_are_built_in_the_client() {
    let h = Harness::new();
    h.transport
        .push(Method::Get, "/user", ok_json(json!({"login": "me"})));
    let user: Value = h.client.get_json("/user").unwrap();
    assert_eq!(user["login"], "me");
    let req = &h.transport.requests()[0];
    assert_eq!(req.url, format!("{BASE}/user"));
    assert_eq!(
        req.header("authorization"),
        Some(format!("Bearer {TOKEN}").as_str())
    );
    assert_eq!(req.header("accept"), Some("application/vnd.github+json"));
    assert_eq!(req.header("x-github-api-version"), Some("2022-11-28"));
    assert_eq!(req.header("user-agent"), Some(crate::DEFAULT_USER_AGENT));
    assert!(
        req.header("user-agent")
            .unwrap()
            .starts_with("autobuild-github/")
    );
    assert_eq!(req.header("content-type"), None);
    assert_eq!(req.header("if-none-match"), None);
    assert!(req.body.is_none());
}

#[test]
fn custom_user_agent_extra_headers_and_body() {
    let transport = Arc::new(FakeGitHubTransport::new());
    let runner = Arc::new(FakeCommandRunner::new());
    let clock = Arc::new(ManualClock::at_epoch_secs(T0));
    let client = GitHubClient::from_env(
        env(&[("GH_TOKEN", TOKEN)]),
        runner,
        clock,
        transport.clone(),
    )
    .user_agent("ab-tickets-github/1.0")
    .build()
    .unwrap();
    transport.push(
        Method::Post,
        "/repos/o/n/issues",
        json_response(201, json!({"number": 1})),
    );
    let req = RestRequest::new(Method::Post, "/repos/o/n/issues")
        .json(json!({"title": "t"}))
        .header("Accept", "application/vnd.github.raw+json")
        .header("Authorization", "Bearer evil")
        .header("X-Extra", "1");
    let RestOutcome::Modified(resp) = client.rest(req).unwrap() else {
        panic!("expected Modified")
    };
    assert_eq!(resp.status, 201);
    let sent = &transport.requests()[0];
    assert_eq!(sent.header("user-agent"), Some("ab-tickets-github/1.0"));
    assert_eq!(
        sent.header("accept"),
        Some("application/vnd.github.raw+json")
    );
    assert_eq!(
        sent.header("authorization"),
        Some(format!("Bearer {TOKEN}").as_str())
    );
    assert_eq!(sent.header("x-extra"), Some("1"));
    assert_eq!(sent.header("content-type"), Some("application/json"));
    assert_eq!(
        serde_json::from_slice::<Value>(sent.body.as_ref().unwrap()).unwrap(),
        json!({"title": "t"})
    );
}

#[test]
fn query_pairs_are_percent_encoded() {
    assert_eq!(encode_component("a b&c=d/é~"), "a%20b%26c%3Dd%2F%C3%A9~");
    let h = Harness::new();
    h.transport
        .push(Method::Get, "/search/issues", ok_json(json!({})));
    h.client
        .rest(
            RestRequest::get("/search/issues")
                .query("q", "repo:o/n is:open")
                .query("per_page", "5"),
        )
        .unwrap();
    assert_eq!(
        h.transport.requests()[0].url,
        format!("{BASE}/search/issues?q=repo%3Ao%2Fn%20is%3Aopen&per_page=5")
    );
}

#[test]
fn send_json_covers_every_write_method() {
    let h = Harness::new();
    for method in [Method::Post, Method::Patch, Method::Put, Method::Delete] {
        h.transport
            .push(method, "/x", ok_json(json!({"method": method.as_str()})));
        let out: Value = h.client.send_json(method, "/x", json!({"k": 1})).unwrap();
        assert_eq!(out["method"], method.as_str());
    }
    for (req, method) in h.transport.requests().iter().zip([
        Method::Post,
        Method::Patch,
        Method::Put,
        Method::Delete,
    ]) {
        assert_eq!(req.method, method);
        assert_eq!(req.header("content-type"), Some("application/json"));
    }
    // 204 No Content decodes from null.
    h.transport
        .push(Method::Delete, "/y", RawResponse::new(204));
    let () = h.client.send_json(Method::Delete, "/y", json!({})).unwrap();
}

// ---------------------------------------------------------------- 401 retry

#[test]
fn gh_401_refreshes_and_retries_once_with_new_token() {
    let h = Harness::gh();
    h.runner.push_stdout("tokA\n");
    h.runner.push_stdout("tokB\n");
    h.transport.push(
        Method::Get,
        "/user",
        json_response(401, json!({"message": "Bad credentials"})),
    );
    h.transport
        .push(Method::Get, "/user", ok_json(json!({"login": "me"})));
    let user: Value = h.client.get_json("/user").unwrap();
    assert_eq!(user["login"], "me");
    let reqs = h.transport.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].header("authorization"), Some("Bearer tokA"));
    assert_eq!(reqs[1].header("authorization"), Some("Bearer tokB"));
    assert_eq!(h.runner.calls(), 2);
}

#[test]
fn second_401_is_returned_after_two_sends() {
    let h = Harness::gh();
    h.runner.push_stdout("tokA");
    h.runner.push_stdout("tokB");
    h.transport.push(
        Method::Get,
        "/user",
        json_response(401, json!({"message": "Bad credentials"})),
    );
    h.transport.push(
        Method::Get,
        "/user",
        json_response(401, json!({"message": "Bad credentials"})),
    );
    let err = h.client.get_json::<Value>("/user").unwrap_err();
    assert!(err.is_unauthorized(), "{err:?}");
    assert_eq!(err.message(), Some("Bad credentials"));
    assert_eq!(h.transport.request_count(), 2);
    assert_eq!(h.runner.calls(), 2);
}

#[test]
fn env_401_is_not_retried() {
    let h = Harness::new();
    h.transport.push(
        Method::Get,
        "/user",
        json_response(401, json!({"message": "Bad credentials"})),
    );
    let err = h.client.get_json::<Value>("/user").unwrap_err();
    assert!(err.is_unauthorized());
    assert_eq!(h.transport.request_count(), 1);
    assert_eq!(h.runner.calls(), 0);
}

#[test]
fn identical_refreshed_token_skips_the_resend() {
    let h = Harness::gh();
    h.runner.push_stdout("tokA");
    h.runner.push_stdout("tokA");
    h.transport.push(
        Method::Get,
        "/user",
        json_response(401, json!({"message": "Bad credentials"})),
    );
    let err = h.client.get_json::<Value>("/user").unwrap_err();
    assert!(err.is_unauthorized());
    assert_eq!(h.transport.request_count(), 1);
    assert_eq!(h.runner.calls(), 2);
}

#[test]
fn failed_refresh_surfaces_auth_error() {
    let h = Harness::gh();
    h.runner.push_stdout("tokA");
    h.runner.push_exit(1, "", "not logged in");
    h.transport.push(
        Method::Get,
        "/user",
        json_response(401, json!({"message": "Bad credentials"})),
    );
    let err = h.client.get_json::<Value>("/user").unwrap_err();
    assert!(matches!(err, GitHubApiError::Auth(_)), "{err:?}");
    assert!(err.to_string().contains("gh auth login"));
    assert!(std::error::Error::source(&err).is_some());
}

// ---------------------------------------------------------------- ETags

#[test]
fn conditional_get_sends_etag_verbatim_and_maps_304() {
    let h = Harness::new();
    h.transport.push(
        Method::Get,
        "/repos/o/n",
        ok_json(json!({"id": 1})).with_header("etag", "W/\"abc\""),
    );
    h.transport.push(
        Method::Get,
        "/repos/o/n",
        RawResponse::new(304).with_header("x-ratelimit-remaining", "42"),
    );
    let RestOutcome::Modified(resp) = h.client.get_conditional("/repos/o/n", None).unwrap() else {
        panic!("expected 200")
    };
    assert_eq!(resp.etag.as_deref(), Some("W/\"abc\""));
    assert_eq!(resp.body["id"], 1);
    let dbg = format!("{resp:?}");
    assert!(
        !dbg.contains("abc"),
        "ApiResponse Debug must not echo the ETag: {dbg}"
    );

    let outcome = h
        .client
        .get_conditional("/repos/o/n", resp.etag.as_deref())
        .unwrap();
    match outcome {
        RestOutcome::NotModified { rate_limit } => assert_eq!(rate_limit.remaining, Some(42)),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        h.transport.requests()[1].header("if-none-match"),
        Some("W/\"abc\"")
    );
}

fn page(items: &[i64], next: Option<&str>, etag: &str) -> RawResponse {
    let mut resp = ok_json(json!(items)).with_header("etag", etag);
    if let Some(next) = next {
        resp = resp.with_header(
            "link",
            format!("<{BASE}{next}>; rel=\"next\", <{BASE}/last>; rel=\"last\""),
        );
    }
    resp
}

const P1: &str = "/repos/o/n/issues?per_page=100";
const P2: &str = "/repos/o/n/issues?per_page=100&page=2";
const P3: &str = "/repos/o/n/issues?per_page=100&page=3";

#[test]
fn paginate_follows_links_and_appends_per_page() {
    let h = Harness::new();
    h.transport
        .push(Method::Get, P1, page(&[1, 2], Some(P2), "e1"));
    h.transport
        .push(Method::Get, P2, page(&[3], Some(P3), "e2"));
    h.transport.push(Method::Get, P3, page(&[4], None, "e3"));
    let out = h.client.paginate("/repos/o/n/issues", None).unwrap();
    assert_eq!(out.items, [json!(1), json!(2), json!(3), json!(4)]);
    assert!(!out.unchanged);
    assert_eq!(h.transport.request_count(), 3);
    h.transport.assert_exhausted();
    // per_page is not duplicated when the caller set it.
    h.transport
        .push(Method::Get, "/x?per_page=5", page(&[], None, "e"));
    h.client.paginate("/x?per_page=5", None).unwrap();
    assert_eq!(
        h.transport.requests()[3].url,
        format!("{BASE}/x?per_page=5")
    );
}

fn prime_cache(h: &Harness, cache: &EtagCache) {
    h.transport
        .push(Method::Get, P1, page(&[1], Some(P2), "e1"));
    h.transport
        .push(Method::Get, P2, page(&[2], Some(P3), "e2"));
    h.transport.push(Method::Get, P3, page(&[3], None, "e3"));
    let out = h.client.paginate("/repos/o/n/issues", Some(cache)).unwrap();
    assert_eq!(out.items, [json!(1), json!(2), json!(3)]);
    assert_eq!(cache.len(), 3);
}

#[test]
fn paginate_all_304_is_unchanged_and_keys_are_stable() {
    let h = Harness::new();
    let cache = EtagCache::new();
    prime_cache(&h, &cache);
    for p in [P1, P2, P3] {
        h.transport.push(Method::Get, p, RawResponse::new(304));
    }
    let out = h
        .client
        .paginate("/repos/o/n/issues", Some(&cache))
        .unwrap();
    assert!(out.unchanged);
    assert_eq!(out.items, [json!(1), json!(2), json!(3)]);
    let reqs = h.transport.requests();
    assert_eq!(reqs.len(), 6);
    let etags: Vec<_> = reqs[3..]
        .iter()
        .map(|r| r.header("if-none-match").unwrap().to_owned())
        .collect();
    assert_eq!(etags, ["e1", "e2", "e3"]);
    assert_eq!(cache.len(), 3);
    h.transport.assert_exhausted();
}

#[test]
fn paginate_mixed_304_and_200_is_changed() {
    let h = Harness::new();
    let cache = EtagCache::new();
    prime_cache(&h, &cache);
    h.transport.push(Method::Get, P1, RawResponse::new(304));
    h.transport
        .push(Method::Get, P2, page(&[20], Some(P3), "e2b"));
    h.transport.push(Method::Get, P3, RawResponse::new(304));
    let out = h
        .client
        .paginate("/repos/o/n/issues", Some(&cache))
        .unwrap();
    assert!(!out.unchanged);
    assert_eq!(out.items, [json!(1), json!(20), json!(3)]);
    assert_eq!(cache.get(&format!("{BASE}{P2}")).unwrap().etag, "e2b");
}

#[test]
fn paginate_never_appends_an_obsolete_cached_chain() {
    let h = Harness::new();
    let cache = EtagCache::new();
    prime_cache(&h, &cache);
    // p1 changed and no longer links anywhere.
    h.transport
        .push(Method::Get, P1, page(&[1, 9], None, "e1b"));
    let out = h
        .client
        .paginate("/repos/o/n/issues", Some(&cache))
        .unwrap();
    assert_eq!(out.items, [json!(1), json!(9)]);
    assert!(!out.unchanged);
    assert_eq!(h.transport.request_count(), 4);
}

#[test]
fn paginate_follows_a_changed_next_link() {
    let h = Harness::new();
    let cache = EtagCache::new();
    prime_cache(&h, &cache);
    let p3_new = "/repos/o/n/issues?per_page=100&page=3&v=2";
    h.transport.push(Method::Get, P1, RawResponse::new(304));
    h.transport
        .push(Method::Get, P2, page(&[2], Some(p3_new), "e2b"));
    h.transport
        .push(Method::Get, p3_new, page(&[33], None, "e3b"));
    let out = h
        .client
        .paginate("/repos/o/n/issues", Some(&cache))
        .unwrap();
    assert_eq!(out.items, [json!(1), json!(2), json!(33)]);
    let urls: Vec<_> = h.transport.requests()[3..]
        .iter()
        .map(|r| r.url.clone())
        .collect();
    assert_eq!(
        urls,
        [
            format!("{BASE}{P1}"),
            format!("{BASE}{P2}"),
            format!("{BASE}{p3_new}")
        ]
    );
    h.transport.assert_exhausted();
}

#[test]
fn paginate_refetches_once_after_unrequested_304() {
    let h = Harness::new();
    let cache = EtagCache::new();
    h.transport.push(Method::Get, P1, RawResponse::new(304));
    h.transport.push(Method::Get, P1, page(&[7], None, "e7"));
    let out = h
        .client
        .paginate("/repos/o/n/issues", Some(&cache))
        .unwrap();
    assert_eq!(out.items, [json!(7)]);
    let reqs = h.transport.requests();
    assert_eq!(reqs.len(), 2);
    assert!(reqs.iter().all(|r| r.header("if-none-match").is_none()));
    assert_eq!(cache.get(&format!("{BASE}{P1}")).unwrap().etag, "e7");

    // A second unrequested 304 is a decode error, not a loop.
    h.transport
        .push(Method::Get, "/z?per_page=100", RawResponse::new(304));
    h.transport
        .push(Method::Get, "/z?per_page=100", RawResponse::new(304));
    let err = h.client.paginate("/z", None).unwrap_err();
    assert!(matches!(err, GitHubApiError::Decode { .. }), "{err:?}");
}

#[test]
fn paginate_rejects_non_array_pages() {
    let h = Harness::new();
    h.transport
        .push(Method::Get, P1, ok_json(json!({"items": []})));
    let err = h.client.paginate("/repos/o/n/issues", None).unwrap_err();
    assert!(matches!(err, GitHubApiError::Decode { .. }), "{err:?}");
}

const ISSUE: &str = "/repos/o/n/issues/7";

#[test]
fn get_json_cached_stores_serves_304_and_refetches_a_missing_entry() {
    let h = Harness::new();
    let cache = EtagCache::new();
    h.transport.push(
        Method::Get,
        ISSUE,
        ok_json(json!({"n": 1})).with_header("etag", "W/\"a\""),
    );
    let got = h.client.get_json_cached(ISSUE, &cache).unwrap();
    assert_eq!(got.body, json!({"n": 1}));
    assert_eq!(got.etag.as_deref(), Some("W/\"a\""));
    assert!(!got.not_modified);
    assert_eq!(cache.len(), 1);
    assert_eq!(h.transport.requests()[0].header("if-none-match"), None);

    // 304 hit: served from the cache with the cached validator.
    h.transport.push(Method::Get, ISSUE, RawResponse::new(304));
    let got = h.client.get_json_cached(ISSUE, &cache).unwrap();
    assert_eq!(got.body, json!({"n": 1}));
    assert_eq!(got.etag.as_deref(), Some("W/\"a\""));
    assert!(got.not_modified);
    assert_eq!(
        h.transport.requests()[1].header("if-none-match"),
        Some("W/\"a\"")
    );

    // A changed resource replaces the entry.
    h.transport.push(
        Method::Get,
        ISSUE,
        ok_json(json!({"n": 2})).with_header("etag", "W/\"b\""),
    );
    let got = h.client.get_json_cached(ISSUE, &cache).unwrap();
    assert_eq!(
        (got.body, got.etag),
        (json!({"n": 2}), Some("W/\"b\"".into()))
    );
    assert_eq!(
        cache.get(&format!("{BASE}{ISSUE}")).unwrap().etag,
        "W/\"b\""
    );

    // A 304 we did not ask for: invalidate and refetch once unconditionally.
    let other = "/repos/o/n/issues/8";
    h.transport.push(Method::Get, other, RawResponse::new(304));
    h.transport.push(
        Method::Get,
        other,
        ok_json(json!({"n": 8})).with_header("etag", "e8"),
    );
    let got = h.client.get_json_cached(other, &cache).unwrap();
    assert_eq!(got.body, json!({"n": 8}));
    assert!(!got.not_modified);
    let reqs = h.transport.requests();
    assert_eq!(reqs.len(), 5);
    assert_eq!(reqs[3].header("if-none-match"), None);
    assert_eq!(reqs[4].header("if-none-match"), None);
    h.transport.assert_exhausted();
}

#[test]
fn get_json_cached_without_an_etag_stores_nothing() {
    let h = Harness::new();
    let cache = EtagCache::new();
    h.transport.push(
        Method::Get,
        ISSUE,
        ok_json(json!(1)).with_header("etag", "e1"),
    );
    h.client.get_json_cached(ISSUE, &cache).unwrap();
    h.transport.push(Method::Get, ISSUE, ok_json(json!(2)));
    let got = h.client.get_json_cached(ISSUE, &cache).unwrap();
    assert_eq!((got.body, got.etag), (json!(2), None));
    assert!(
        cache.is_empty(),
        "a validator-less 200 evicts the stale entry"
    );
    // The next request is unconditional.
    h.transport.push(Method::Get, ISSUE, ok_json(json!(3)));
    h.client.get_json_cached(ISSUE, &cache).unwrap();
    assert_eq!(h.transport.requests()[2].header("if-none-match"), None);
}

#[test]
fn get_json_cached_unrequested_304_twice_is_a_decode_error() {
    let h = Harness::new();
    let cache = EtagCache::new();
    h.transport.push(Method::Get, ISSUE, RawResponse::new(304));
    h.transport.push(Method::Get, ISSUE, RawResponse::new(304));
    let err = h.client.get_json_cached(ISSUE, &cache).unwrap_err();
    assert!(matches!(err, GitHubApiError::Decode { .. }), "{err:?}");
    assert!(cache.is_empty());
}

#[test]
fn guard_cancels_before_every_exchange() {
    use std::cell::Cell;
    let h = Harness::new();
    let cache = EtagCache::new();
    // Let exactly `budget` exchanges through.
    let budget = Cell::new(1usize);
    let proceed = || {
        let left = budget.get();
        budget.set(left.saturating_sub(1));
        left > 0
    };
    let g = h.client.guarded(Some(&proceed));
    // Page 1 is sent; page 2 is refused before sending.
    h.transport
        .push(Method::Get, P1, page(&[1], Some(P2), "e1"));
    let err = g.paginate("/repos/o/n/issues", Some(&cache)).unwrap_err();
    assert!(matches!(err, GitHubApiError::Cancelled), "{err:?}");
    assert_eq!(h.transport.request_count(), 1);
    // The unconditional 304 fallback is a second exchange and is guarded too.
    budget.set(1);
    h.transport.push(Method::Get, ISSUE, RawResponse::new(304));
    let err = g.get_json_cached(ISSUE, &cache).unwrap_err();
    assert!(matches!(err, GitHubApiError::Cancelled), "{err:?}");
    assert_eq!(h.transport.request_count(), 2);
    // GraphQL, writes and plain GETs send nothing once refused.
    for call in [
        Box::new(|| g.graphql("query { x }", json!({})).map(drop)) as Box<dyn Fn() -> _>,
        Box::new(|| {
            g.send_json::<Value>(Method::Patch, ISSUE, json!({}))
                .map(drop)
        }),
        Box::new(|| g.get_json::<Value>(ISSUE).map(drop)),
        Box::new(|| g.rest(RestRequest::get(ISSUE)).map(drop)),
    ] {
        assert!(matches!(call(), Err(GitHubApiError::Cancelled)));
    }
    assert_eq!(h.transport.request_count(), 2);
    assert_eq!(
        GitHubApiError::Cancelled.to_string(),
        "GitHub request cancelled before it was sent"
    );
    // An unguarded view never cancels.
    h.transport.push(Method::Get, "/user", ok_json(json!({})));
    h.client.guarded(None).get_json::<Value>("/user").unwrap();
}

#[test]
fn guard_cancels_a_401_resend_after_the_credential_refresh() {
    use std::cell::Cell;
    let h = Harness::gh();
    h.runner.push_stdout("tokA\n");
    h.runner.push_stdout("tokB\n");
    h.transport.push(
        Method::Get,
        "/user",
        json_response(401, json!({"message": "Bad credentials"})),
    );
    h.transport
        .push(Method::Get, "/user", ok_json(json!({"login": "me"})));
    // The first send is allowed; the generation is superseded while the 401
    // is in flight, so the refreshed resend must not go out.
    let checks = Cell::new(0usize);
    let proceed = || {
        checks.set(checks.get() + 1);
        checks.get() == 1
    };
    let err = h
        .client
        .guarded(Some(&proceed))
        .get_json::<Value>("/user")
        .unwrap_err();
    assert!(matches!(err, GitHubApiError::Cancelled), "{err:?}");
    assert_eq!(checks.get(), 2, "consulted before the send and the resend");
    let reqs = h.transport.requests();
    assert_eq!(reqs.len(), 1, "the resend was never sent");
    assert_eq!(reqs[0].header("authorization"), Some("Bearer tokA"));
}

#[test]
fn hostile_link_urls_are_refused_without_sending() {
    let hostile = [
        ("//evil.com/x", UrlProblem::SchemeRelative),
        ("https://evil.com/x", UrlProblem::ForeignOrigin),
        ("https://api.github.com@evil.com/x", UrlProblem::Userinfo),
        ("https://u:p@api.github.com/x", UrlProblem::Userinfo),
        ("https://api.github.com:8443/x", UrlProblem::ForeignOrigin),
        ("http://api.github.com/x", UrlProblem::ForeignOrigin),
        (
            "https://api.github.com/x#frag",
            UrlProblem::ForbiddenCharacter,
        ),
        (
            "https://test-token-Zq9SECRETzq9@api.github.com/x",
            UrlProblem::Userinfo,
        ),
    ];
    for (next, problem) in hostile {
        let h = Harness::new();
        h.transport.push(
            Method::Get,
            P1,
            ok_json(json!([1])).with_header("link", format!("<{next}>; rel=\"next\"")),
        );
        let err = h.client.paginate("/repos/o/n/issues", None).unwrap_err();
        assert_eq!(
            err,
            GitHubApiError::InvalidRequest {
                reason: InvalidRequestReason::InvalidUrl(problem)
            },
            "{next}"
        );
        assert_eq!(h.transport.request_count(), 1, "{next}: no additional send");
        assert_no_secret(&err, &["Zq9SECRETzq9", "evil"]);
    }
    // Same-origin absolute URL with explicit default port is accepted.
    let h = Harness::new();
    h.transport.push(
        Method::Get,
        P1,
        ok_json(json!([1])).with_header(
            "link",
            "<HTTPS://API.GITHUB.COM:443/repos/o/n/issues?page=2>; rel=next",
        ),
    );
    h.transport.push(
        Method::Get,
        "/repos/o/n/issues?page=2&per_page=100",
        ok_json(json!([2])),
    );
    assert_eq!(
        h.client
            .paginate("/repos/o/n/issues", None)
            .unwrap()
            .items
            .len(),
        2
    );
}

#[test]
fn paginate_stops_at_the_page_cap() {
    let h = Harness::new();
    h.transport.respond_with(|req| {
        let n: u64 = req
            .url
            .split("page=")
            .nth(2)
            .and_then(|v| v.split('&').next())
            .and_then(|v| v.parse().ok())
            .unwrap_or(1);
        ok_json(json!([n])).with_header(
            "link",
            format!("<{BASE}/p?per_page=100&page={}>; rel=\"next\"", n + 1),
        )
    });
    let err = h.client.paginate("/p", None).unwrap_err();
    assert_eq!(
        err,
        GitHubApiError::InvalidRequest {
            reason: InvalidRequestReason::TooManyPages { limit: 100 }
        }
    );
    assert_eq!(h.transport.request_count(), 100);
}

#[test]
fn request_paths_are_validated() {
    let h = Harness::new();
    for (path, problem) in [
        ("//evil.com/x", UrlProblem::SchemeRelative),
        ("relative/path", UrlProblem::NotPathOrAbsoluteUrl),
        ("/a b", UrlProblem::ForbiddenCharacter),
        ("/a\\b", UrlProblem::ForbiddenCharacter),
        ("/a#b", UrlProblem::ForbiddenCharacter),
        ("/a\nb", UrlProblem::ForbiddenCharacter),
    ] {
        let err = h.client.rest(RestRequest::get(path)).unwrap_err();
        assert_eq!(err, GitHubApiError::invalid_url(problem), "{path:?}");
    }
    assert_eq!(h.transport.request_count(), 0);
}

#[test]
fn link_parser_cases() {
    let cases: &[(&str, Option<&str>)] = &[
        (
            r#"<https://a/next>; rel="next", <https://a/last>; rel="last""#,
            Some("https://a/next"),
        ),
        (
            r#"<https://a/prev>; rel="prev", <https://a/next>; rel="next""#,
            Some("https://a/next"),
        ),
        (
            r#"<https://a/last>; rel="last", <https://a/first>; rel="first""#,
            None,
        ),
        ("<https://a/next>; rel=next", Some("https://a/next")),
        (
            "  <https://a/next>  ;   rel = \"next\"  ",
            Some("https://a/next"),
        ),
        (r#"<https://a/x>; rel="next last""#, Some("https://a/x")),
        (r#"<https://a/x>; title="next"; rel="prev""#, None),
        ("", None),
        ("garbage", None),
    ];
    for (header, expected) in cases {
        assert_eq!(parse_link_next(header).as_deref(), *expected, "{header}");
    }
}

// ---------------------------------------------------------------- errors

#[test]
fn http_error_extracts_message_docs_and_request_id() {
    let h = Harness::new();
    h.transport.push(
        Method::Get,
        "/repos/o/missing",
        json_response(
            404,
            json!({"message": "Not Found", "documentation_url": "https://docs.github.com/rest/repos/repos#get-a-repository"}),
        )
        .with_header("x-github-request-id", "C0DE:1A2B:3C4D5E:6F7A8B:65A1B2C3")
        .with_header("x-ratelimit-remaining", "4999"),
    );
    let err = h.client.get_json::<Value>("/repos/o/missing").unwrap_err();
    assert!(err.is_not_found());
    assert_eq!(err.status(), Some(404));
    assert_eq!(err.message(), Some("Not Found"));
    assert_eq!(
        err.documentation_url().unwrap().as_str(),
        "https://docs.github.com/rest/repos/repos#get-a-repository"
    );
    assert_eq!(
        err.request_id().unwrap().as_str(),
        "C0DE:1A2B:3C4D5E:6F7A8B:65A1B2C3"
    );
    assert_eq!(err.rate_limit().unwrap().remaining, Some(4999));
    assert!(!err.is_rate_limited());
    assert!(err.to_string().contains("HTTP 404: Not Found"));
}

#[test]
fn http_error_collects_errors_array_details() {
    let h = Harness::new();
    h.transport.push(
        Method::Post,
        "/repos/o/r/pulls",
        json_response(
            422,
            json!({"message": "Validation Failed", "errors": [
                {"resource": "PullRequest", "code": "custom", "message": "No commits between main and ab/x"},
                {"resource": "PullRequest", "field": "head", "code": "invalid"},
                {"resource": "PullRequest", "code": "missing_field"},
                "a bare string entry",
                "   ",
                {"message": "  "},
                42,
                "three", "four", "five", "six"
            ]}),
        ),
    );
    let err = h
        .client
        .rest(RestRequest::new(Method::Post, "/repos/o/r/pulls").json(json!({})))
        .unwrap_err();
    assert_eq!(err.status(), Some(422));
    assert_eq!(err.message(), Some("Validation Failed"));
    assert_eq!(
        err.details(),
        [
            "No commits between main and ab/x",
            "head invalid",
            "missing_field",
            "a bare string entry",
            "three",
        ]
    );
    let GitHubApiError::Http(http) = &err else {
        panic!("{err:?}")
    };
    assert_eq!(http.details(), err.details());
    assert_eq!(
        err.to_string(),
        "GitHub API returned HTTP 422: Validation Failed",
        "details stay out of Display"
    );

    // No `errors[]` (or a non-array one) → no details.
    h.transport.push(
        Method::Get,
        "/x",
        json_response(422, json!({"message": "nope", "errors": "flat"})),
    );
    let err = h.client.get_json::<Value>("/x").unwrap_err();
    assert!(err.details().is_empty());
    assert!(GitHubApiError::Cancelled.details().is_empty());
}

#[test]
fn non_json_body_is_truncated() {
    let h = Harness::new();
    h.transport.push(
        Method::Get,
        "/x",
        RawResponse::new(502).with_body("x".repeat(2000)),
    );
    let err = h.client.get_json::<Value>("/x").unwrap_err();
    assert_eq!(err.message().unwrap().len(), 512);
    h.transport.push(Method::Get, "/y", RawResponse::new(500));
    let err = h.client.get_json::<Value>("/y").unwrap_err();
    assert_eq!(err.message(), Some("(empty response body)"));
}

#[test]
fn transport_errors_map_to_transport() {
    let h = Harness::new();
    h.transport.push_error(
        Method::Get,
        "/x",
        TransportError::new(TransportErrorKind::Timeout, "timed out"),
    );
    let err = h.client.get_json::<Value>("/x").unwrap_err();
    match &err {
        GitHubApiError::Transport(t) => assert_eq!(t.kind(), TransportErrorKind::Timeout),
        other => panic!("{other:?}"),
    }
    assert_eq!(err.status(), None);
}

#[test]
fn graphql_success_errors_and_decode() {
    let h = Harness::new();
    h.transport.push(
        Method::Post,
        "/graphql",
        ok_json(json!({"data": {"viewer": {"login": "me"}}})),
    );
    let data = h
        .client
        .graphql("query { viewer { login } }", json!({}))
        .unwrap();
    assert_eq!(data["viewer"]["login"], "me");
    let req = &h.transport.requests()[0];
    assert_eq!(req.url, format!("{BASE}/graphql"));
    let body: Value = serde_json::from_slice(req.body.as_ref().unwrap()).unwrap();
    assert_eq!(body["query"], "query { viewer { login } }");

    h.transport.push(
        Method::Post,
        "/graphql",
        ok_json(json!({"data": null, "errors": [
            {"message": "Could not resolve", "type": "NOT_FOUND", "path": ["repository", 0]},
            {"message": "second"}
        ]})),
    );
    let err = h.client.graphql("q", json!({})).unwrap_err();
    let GitHubApiError::GraphQl(failure) = &err else {
        panic!("{err:?}")
    };
    assert_eq!(failure.status(), 200);
    assert_eq!(failure.errors().len(), 2);
    assert_eq!(failure.errors()[0].kind().unwrap().as_str(), "NOT_FOUND");
    assert_eq!(
        err.to_string(),
        "GitHub GraphQL error: Could not resolve (+1 more)"
    );
    assert!(failure.data().is_none());

    h.transport
        .push(Method::Post, "/graphql", ok_json(json!({})));
    assert!(matches!(
        h.client.graphql("q", json!({})).unwrap_err(),
        GitHubApiError::Decode { .. }
    ));

    h.transport.push(
        Method::Post,
        "/graphql",
        json_response(502, json!({"message": "Bad gateway"})),
    );
    assert_eq!(
        h.client.graphql("q", json!({})).unwrap_err().status(),
        Some(502)
    );
}

#[test]
fn get_json_decode_failure() {
    let h = Harness::new();
    h.transport
        .push(Method::Get, "/x", ok_json(json!({"a": 1})));
    let err = h.client.get_json::<Vec<u64>>("/x").unwrap_err();
    assert!(matches!(err, GitHubApiError::Decode { .. }), "{err:?}");
    h.transport
        .push(Method::Get, "/y", ok_json(json!(1)).with_body("not json"));
    assert!(matches!(
        h.client.get_json::<Value>("/y").unwrap_err(),
        GitHubApiError::Decode { .. }
    ));
}

// ---------------------------------------------------------------- rate limits (B1)

#[test]
fn rest_429_retry_after_keeps_metadata_then_refuses_locally() {
    let h = Harness::new();
    h.transport.push(
        Method::Get,
        "/x",
        json_response(
            429,
            json!({"message": "You have exceeded a secondary rate limit", "documentation_url": "https://docs.github.com/rest/overview/rate-limits-for-the-rest-api"}),
        )
        .with_header("retry-after", "30")
        .with_header("x-ratelimit-remaining", "100")
        .with_header("x-github-request-id", "AB12:CD"),
    );
    let err = h.client.get_json::<Value>("/x").unwrap_err();
    let GitHubApiError::RateLimited(rl) = &err else {
        panic!("{err:?}")
    };
    assert_eq!(rl.origin(), RateLimitOrigin::Response);
    assert_eq!(err.status(), Some(429));
    assert_eq!(
        err.message(),
        Some("You have exceeded a secondary rate limit")
    );
    assert_eq!(
        err.documentation_url().unwrap().as_str(),
        "https://docs.github.com/rest/overview/rate-limits-for-the-rest-api"
    );
    assert_eq!(err.request_id().unwrap().as_str(), "AB12:CD");
    let snap = err.rate_limit().unwrap();
    assert_eq!(snap.retry_after, Some(Duration::from_secs(30)));
    assert_eq!(snap.remaining, Some(100));
    assert_eq!(rl.cooldown().kind, RateLimitKind::Secondary);
    assert_eq!(
        err.retry_at(),
        Some(UNIX_EPOCH + Duration::from_secs(T0 + 30))
    );
    assert_eq!(
        err.retry_after(UNIX_EPOCH + Duration::from_secs(T0 + 10)),
        Some(Duration::from_secs(20))
    );
    assert!(err.is_rate_limited() && !err.is_local_refusal());

    let transitions = h.client.take_rate_limit_transitions();
    assert!(
        matches!(&transitions[..], [RateLimitTransition::Entered(c)] if c.cause == CooldownCause::RetryAfter { secs: Some(30) })
    );

    // Next call: refused locally, zero transport calls, trigger snapshot kept.
    let local = h.client.get_json::<Value>("/other").unwrap_err();
    assert!(local.is_local_refusal());
    assert_eq!(local.status(), None);
    assert_eq!(local.rate_limit(), Some(snap));
    assert_eq!(h.transport.request_count(), 1);
    assert!(local.to_string().contains("request not sent"));
    assert_eq!(
        h.client.rate_limit_cooldown().unwrap().scope,
        RateScope::Secondary
    );

    // Resumes after the clock passes the cooldown; Cleared emitted once.
    h.clock.advance(Duration::from_secs(30));
    h.transport.push(Method::Get, "/other", ok_json(json!(1)));
    assert_eq!(h.client.get_json::<u64>("/other").unwrap(), 1);
    assert_eq!(
        h.client.take_rate_limit_transitions(),
        [RateLimitTransition::Cleared {
            scope: RateScope::Secondary,
            kind: RateLimitKind::Secondary
        }]
    );
    assert!(h.client.rate_limit_cooldown().is_none());
}

#[test]
fn rest_403_primary_exhausted_until_reset() {
    let h = Harness::new();
    h.transport.push(
        Method::Get,
        "/x",
        json_response(403, json!({"message": "API rate limit exceeded"}))
            .with_header("x-ratelimit-remaining", "0")
            .with_header("x-ratelimit-limit", "5000")
            .with_header("x-ratelimit-reset", reset_header(120))
            .with_header("x-ratelimit-resource", "core"),
    );
    let err = h.client.get_json::<Value>("/x").unwrap_err();
    assert_eq!(err.status(), Some(403));
    assert_eq!(err.message(), Some("API rate limit exceeded"));
    let reset = UNIX_EPOCH + Duration::from_secs(T0 + 120);
    assert_eq!(err.retry_at(), Some(reset));
    assert_eq!(err.rate_limit().unwrap().reset, Some(reset));
    assert_eq!(err.cooldown().unwrap().kind, RateLimitKind::Primary);
    assert_eq!(
        err.cooldown().unwrap().cause,
        CooldownCause::PrimaryExhausted
    );

    // Core is blocked but graphql is not.
    assert!(
        h.client
            .get_json::<Value>("/y")
            .unwrap_err()
            .is_local_refusal()
    );
    h.transport
        .push(Method::Post, "/graphql", ok_json(json!({"data": {}})));
    h.client.graphql("q", json!({})).unwrap();
    assert_eq!(h.transport.request_count(), 2);
}

#[test]
fn plain_403_is_a_permission_error() {
    let h = Harness::new();
    h.transport.push(
        Method::Get,
        "/x",
        json_response(
            403,
            json!({"message": "Resource not accessible by integration"}),
        )
        .with_header("x-ratelimit-remaining", "4000"),
    );
    let err = h.client.get_json::<Value>("/x").unwrap_err();
    assert!(matches!(err, GitHubApiError::Http(_)));
    assert_eq!(err.status(), Some(403));
    assert!(h.client.take_rate_limit_transitions().is_empty());
}

#[test]
fn last_quota_success_stays_ok_and_blocks_the_next_call() {
    let h = Harness::new();
    h.transport.push(
        Method::Get,
        "/x",
        ok_json(json!(1))
            .with_header("x-ratelimit-remaining", "0")
            .with_header("x-ratelimit-reset", reset_header(60)),
    );
    assert_eq!(h.client.get_json::<u64>("/x").unwrap(), 1);
    let err = h.client.get_json::<u64>("/x").unwrap_err();
    assert!(err.is_local_refusal());
    assert_eq!(
        err.cooldown().unwrap().cause,
        CooldownCause::PreemptiveZeroRemaining
    );
    assert_eq!(h.transport.request_count(), 1);
}

#[test]
fn graphql_rate_limited_keeps_metadata_on_graphql_scope() {
    let h = Harness::new();
    h.transport.push(
        Method::Post,
        "/graphql",
        ok_json(json!({"data": null, "errors": [{"type": "RATE_LIMITED", "message": "API rate limit exceeded for user"}]}))
            .with_header("x-ratelimit-remaining", "0")
            .with_header("x-ratelimit-reset", reset_header(90))
            .with_header("x-ratelimit-resource", "graphql"),
    );
    let err = h.client.graphql("q", json!({})).unwrap_err();
    let GitHubApiError::RateLimited(rl) = &err else {
        panic!("{err:?}")
    };
    assert_eq!(err.status(), Some(200));
    assert_eq!(err.message(), Some("API rate limit exceeded for user"));
    assert_eq!(rl.graphql_errors().len(), 1);
    assert_eq!(
        rl.graphql_errors()[0].kind().unwrap().as_str(),
        "RATE_LIMITED"
    );
    assert!(err.rate_limit().is_some());
    assert_eq!(rl.cooldown().scope, RateScope::GraphQl);
    assert_eq!(rl.cooldown().cause, CooldownCause::GraphQlRateLimited);
    assert_eq!(
        err.retry_at(),
        Some(UNIX_EPOCH + Duration::from_secs(T0 + 90))
    );
    // graphql blocked, core not.
    assert!(
        h.client
            .graphql("q", json!({}))
            .unwrap_err()
            .is_local_refusal()
    );
    h.transport.push(Method::Get, "/x", ok_json(json!(1)));
    assert_eq!(h.client.get_json::<u64>("/x").unwrap(), 1);
}

/// Larger than any `SystemTime` (seconds since the epoch) can represent.
const HUGE: &str = "18446744073709551615";

#[test]
fn oversized_reset_on_success_is_dropped_without_panicking() {
    let h = Harness::new();
    h.transport.push(
        Method::Get,
        "/x",
        ok_json(json!(1))
            .with_header("x-ratelimit-reset", HUGE)
            .with_header("x-ratelimit-remaining", "0")
            .with_header("x-ratelimit-limit", "5000"),
    );
    let RestOutcome::Modified(resp) = h.client.rest(RestRequest::get("/x")).unwrap() else {
        panic!("expected a 200");
    };
    assert_eq!(resp.body, json!(1));
    assert_eq!(resp.rate_limit.reset, None);
    // Sibling headers still parse.
    assert_eq!(resp.rate_limit.remaining, Some(0));
    assert_eq!(resp.rate_limit.limit, Some(5000));
    // No reset, so no pre-emptive cooldown; the client stays usable.
    assert!(h.client.take_rate_limit_transitions().is_empty());
    assert!(h.client.rate_limit_cooldown().is_none());
    h.transport.push(Method::Get, "/y", ok_json(json!(2)));
    assert_eq!(h.client.get_json::<u64>("/y").unwrap(), 2);
    assert_eq!(h.transport.request_count(), 2);
}

#[test]
fn oversized_reset_on_403_is_not_primary_exhaustion() {
    let h = Harness::new();
    h.transport.push(
        Method::Get,
        "/x",
        json_response(403, json!({"message": "Forbidden"}))
            .with_header("x-ratelimit-reset", HUGE)
            .with_header("x-ratelimit-remaining", "0"),
    );
    let err = h.client.get_json::<Value>("/x").unwrap_err();
    assert!(matches!(err, GitHubApiError::Http(_)), "{err:?}");
    assert_eq!(err.rate_limit().unwrap().reset, None);
    h.transport.push(Method::Get, "/y", ok_json(json!(2)));
    assert_eq!(h.client.get_json::<u64>("/y").unwrap(), 2);
}

#[test]
fn oversized_retry_after_uses_the_60s_fallback_without_panicking() {
    let h = Harness::new();
    h.transport.push(
        Method::Get,
        "/x",
        json_response(429, json!({"message": "slow down"}))
            .with_header("retry-after", HUGE)
            .with_header("x-ratelimit-remaining", "100"),
    );
    let err = h.client.get_json::<Value>("/x").unwrap_err();
    let GitHubApiError::RateLimited(rl) = &err else {
        panic!("{err:?}")
    };
    assert_eq!(rl.origin(), RateLimitOrigin::Response);
    assert_eq!(err.status(), Some(429));
    let fallback = UNIX_EPOCH + Duration::from_secs(T0 + 60);
    let cooldown = rl.cooldown();
    assert_eq!(cooldown.scope, RateScope::Secondary);
    assert_eq!(cooldown.kind, RateLimitKind::Secondary);
    assert_eq!(cooldown.until, fallback);
    // Same metadata as a malformed/tainted Retry-After: unusable value dropped.
    assert_eq!(cooldown.cause, CooldownCause::RetryAfter { secs: None });
    assert_eq!(cooldown.trigger.as_ref().unwrap().retry_after, None);
    let snap = err.rate_limit().unwrap();
    assert_eq!(snap.retry_after, None);
    assert_eq!(snap.remaining, Some(100));
    assert_eq!(err.retry_at(), Some(fallback));
    assert!(
        matches!(&h.client.take_rate_limit_transitions()[..], [RateLimitTransition::Entered(c)] if c.until == fallback)
    );

    // Still usable: refused locally during the fallback, then resumes.
    let local = h.client.get_json::<Value>("/y").unwrap_err();
    assert!(local.is_local_refusal());
    assert_eq!(local.retry_at(), Some(fallback));
    assert_eq!(h.transport.request_count(), 1);
    h.clock.advance(Duration::from_secs(60));
    h.transport.push(Method::Get, "/y", ok_json(json!(2)));
    assert_eq!(h.client.get_json::<u64>("/y").unwrap(), 2);
    assert!(h.client.rate_limit_cooldown().is_none());
}

#[test]
fn not_modified_still_feeds_the_tracker() {
    let h = Harness::new();
    h.transport.push(
        Method::Get,
        "/x",
        RawResponse::new(304)
            .with_header("x-ratelimit-remaining", "0")
            .with_header("x-ratelimit-reset", reset_header(30)),
    );
    assert!(matches!(
        h.client.get_conditional("/x", Some("\"e\"")).unwrap(),
        RestOutcome::NotModified { .. }
    ));
    assert!(h.client.rate_limit_cooldown().is_some());
}

// ---------------------------------------------------------------- api base

#[test]
fn api_base_validation() {
    assert_eq!(
        parse_api_base("https://api.github.com").unwrap().base,
        "https://api.github.com"
    );
    assert_eq!(
        parse_api_base("https://API.github.com/").unwrap().base,
        "https://api.github.com"
    );
    for ok in [
        "http://127.0.0.1:8080",
        "http://localhost:1",
        "http://[::1]:9/",
        "https://ghe.example:8443",
    ] {
        assert!(parse_api_base(ok).is_ok(), "{ok}");
    }
    let secret = "Zq9SECRETzq9";
    let cases = [
        (
            format!("https://u:{secret}@api.github.com"),
            ApiBaseProblem::Userinfo,
        ),
        (
            format!("https://api.github.com#{secret}"),
            ApiBaseProblem::ForbiddenCharacter,
        ),
        (
            format!("https://api.github.com?t={secret}"),
            ApiBaseProblem::ForbiddenCharacter,
        ),
        (format!("//{secret}.example"), ApiBaseProblem::Unparseable),
        (
            format!("http://{secret}.example"),
            ApiBaseProblem::InsecureNonLoopback,
        ),
        (
            format!("{secret} garbage"),
            ApiBaseProblem::ForbiddenCharacter,
        ),
        (secret.to_string(), ApiBaseProblem::Unparseable),
        (
            format!("https://h/api/v3/{secret}"),
            ApiBaseProblem::HasPath,
        ),
        (
            format!("ftp://{secret}.example"),
            ApiBaseProblem::UnsupportedScheme,
        ),
    ];
    for (raw, problem) in cases {
        assert_eq!(parse_api_base(&raw).unwrap_err(), problem, "{raw}");
        let transport = Arc::new(FakeGitHubTransport::new());
        let err = GitHubClient::from_env(
            env(&[("AB_GITHUB_API_BASE", &raw), ("GITHUB_TOKEN", TOKEN)]),
            Arc::new(FakeCommandRunner::new()),
            Arc::new(ManualClock::at_epoch_secs(T0)),
            transport.clone(),
        )
        .build()
        .unwrap_err();
        assert_eq!(
            err,
            GitHubApiError::InvalidRequest {
                reason: InvalidRequestReason::InvalidApiBase(problem)
            }
        );
        assert_no_secret(&err, &[secret]);
        assert_eq!(transport.request_count(), 0);
    }
}

#[test]
fn api_base_env_override_is_used() {
    let transport = Arc::new(FakeGitHubTransport::new());
    let client = GitHubClient::from_env(
        env(&[
            ("AB_GITHUB_API_BASE", "http://127.0.0.1:4010/"),
            ("GITHUB_TOKEN", TOKEN),
        ]),
        Arc::new(FakeCommandRunner::new()),
        Arc::new(ManualClock::at_epoch_secs(T0)),
        transport.clone(),
    )
    .build()
    .unwrap();
    assert_eq!(client.api_base(), "http://127.0.0.1:4010");
    transport.push(Method::Get, "/x", ok_json(json!(1)));
    client.get_json::<u64>("/x").unwrap();
    assert_eq!(transport.requests()[0].url, "http://127.0.0.1:4010/x");
    let dbg = format!("{client:?}");
    assert!(dbg.contains("127.0.0.1:4010") && !dbg.contains(TOKEN));

    let default = Harness::new();
    assert_eq!(default.client.api_base(), "https://api.github.com");
}
