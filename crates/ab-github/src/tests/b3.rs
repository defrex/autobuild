//! B3: no credential reaches any public error or diagnostic, including through
//! allowlisted typed fields (rev3 #1278 §1.5, rev4 #1286 §1.3, rev5 #1290 §1).

use std::sync::Arc;

use serde_json::{Value, json};

use super::{Harness, TOKEN, ok_json, reset_header};
use crate::client::{GitHubClient, RestOutcome, RestRequest};
use crate::error::{GitHubApiError, GraphQlPathSegment, InvalidRequestReason, UrlProblem};
use crate::ratelimit::{CooldownCause, RateLimitTransition, RateScope};
use crate::sanitize::{GraphQlKind, RequestId, SafeResource, Sanitizer};
use crate::testing::{
    FakeCommandRunner, FakeGitHubTransport, ManualClock, assert_no_secret, assert_no_secret_debug,
    assert_no_secret_fmt, json_response,
};
use crate::transport::{Method, RawResponse, TransportError, TransportErrorKind};

const SECRETS: &[&str] = &[TOKEN, "Zq9SECRETzq9", "ghp_SECRET123"];

/// Asserts the error, its snapshot, the next local refusal (if any), the
/// active cooldown and every queued transition are clean.
fn assert_all_clean(h: &Harness, err: &GitHubApiError, secrets: &[&str]) {
    assert_no_secret(err, secrets);
    if let Some(snap) = err.rate_limit() {
        assert_no_secret_debug(snap, secrets);
    }
    if let Some(cooldown) = h.client.rate_limit_cooldown() {
        assert_no_secret_fmt(&cooldown, secrets);
    }
    for t in h.client.take_rate_limit_transitions() {
        assert_no_secret_fmt(&t, secrets);
    }
}

/// When a cooldown is active, the next call is a clean local refusal.
fn assert_clean_local_refusal(h: &Harness, path: &str, secrets: &[&str]) {
    let sends = h.transport.request_count();
    let local = h.client.get_json::<Value>(path).unwrap_err();
    assert!(local.is_local_refusal(), "{local:?}");
    assert_eq!(h.transport.request_count(), sends);
    assert_no_secret(&local, secrets);
    assert_no_secret_debug(local.rate_limit().expect("trigger snapshot"), secrets);
}

// ------------------------------------------------------------ rev3 §1.5

#[test]
fn http_500_body_echo_is_scrubbed() {
    let h = Harness::new();
    h.transport.push(
        Method::Get,
        "/x",
        RawResponse::new(500).with_body(format!("boom {TOKEN} ghp_SECRET123 https://u:pw@host/x")),
    );
    let err = h.client.get_json::<Value>("/x").unwrap_err();
    assert_all_clean(&h, &err, SECRETS);
    assert_eq!(
        err.message(),
        Some("boom <redacted> <redacted> https://***@host/x")
    );
}

#[test]
fn http_error_details_are_scrubbed() {
    let h = Harness::new();
    h.transport.push(
        Method::Get,
        "/x",
        json_response(
            422,
            json!({"message": "Validation Failed", "errors": [
                {"message": format!("bad head {TOKEN}")},
                {"field": "ghp_SECRET123", "code": "invalid"},
                format!("see https://u:{TOKEN}@host/x"),
            ]}),
        ),
    );
    let err = h.client.get_json::<Value>("/x").unwrap_err();
    assert_all_clean(&h, &err, SECRETS);
    assert_eq!(
        err.details(),
        [
            "bad head <redacted>",
            "<redacted> invalid",
            "see https://u:<redacted>@host/x"
        ]
    );
    for d in err.details() {
        for secret in SECRETS {
            assert!(!d.contains(secret), "{d}");
        }
    }
}

#[test]
fn graphql_partial_data_and_path_are_sanitized() {
    let h = Harness::new();
    h.transport.push(
        Method::Post,
        "/graphql",
        ok_json(json!({
            "data": {"repo": {"Zq9SECRETzq9": format!("leak {TOKEN} ghp_SECRET123"), "n": 1}},
            "errors": [{"message": format!("bad {TOKEN}"), "type": "FORBIDDEN", "path": ["repo", TOKEN, 0]}]
        })),
    );
    let err = h.client.graphql("q", json!({})).unwrap_err();
    assert_no_secret(&err, &[TOKEN, "ghp_SECRET123"]);
    let GitHubApiError::GraphQl(failure) = &err else {
        panic!("{err:?}")
    };
    let data = failure.data().unwrap();
    assert_eq!(data["repo"]["n"], 1);
    assert!(!data.to_string().contains(TOKEN));
    let path = failure.errors()[0].path();
    assert_eq!(path[1], GraphQlPathSegment::Field("<redacted>".into()));
    assert_eq!(path[2], GraphQlPathSegment::Index(0));
    assert!(format!("{err:?}").contains("<elided"));
    assert_eq!(failure.errors()[0].kind().unwrap().as_str(), "FORBIDDEN");
}

#[test]
fn rate_limit_body_echo_never_reaches_cooldowns() {
    let h = Harness::new();
    h.transport.push(
        Method::Get,
        "/x",
        json_response(
            403,
            json!({"message": format!("secondary rate limit for {TOKEN} ghp_SECRET123")}),
        ),
    );
    let err = h.client.get_json::<Value>("/x").unwrap_err();
    assert!(err.is_rate_limited());
    assert_eq!(
        err.cooldown().unwrap().cause,
        CooldownCause::SecondaryMessage
    );
    let transitions = h.client.take_rate_limit_transitions();
    assert!(
        matches!(&transitions[..], [RateLimitTransition::Entered(c)] if c.cause == CooldownCause::SecondaryMessage)
    );
    for t in &transitions {
        assert_no_secret_fmt(t, SECRETS);
    }
    assert_all_clean(&h, &err, SECRETS);
    assert_clean_local_refusal(&h, "/y", SECRETS);
}

#[test]
fn invalid_header_syntax_is_discarded() {
    let h = Harness::new();
    h.transport.push(
        Method::Get,
        "/x",
        json_response(
            404,
            json!({"message": "Not Found", "documentation_url": format!("https://u:{TOKEN}@docs.github.com/x")}),
        )
        .with_header("x-github-request-id", format!("{TOKEN}!"))
        .with_header("x-ratelimit-resource", TOKEN),
    );
    let err = h.client.get_json::<Value>("/x").unwrap_err();
    assert!(err.request_id().is_none());
    assert!(err.rate_limit().unwrap().resource.is_none());
    assert!(err.documentation_url().is_none());
    assert_all_clean(&h, &err, SECRETS);
}

#[test]
fn decode_errors_are_scrubbed() {
    let h = Harness::new();
    h.transport.push(Method::Get, "/x", ok_json(json!(TOKEN)));
    let err = h.client.get_json::<u64>("/x").unwrap_err();
    assert!(matches!(err, GitHubApiError::Decode { .. }), "{err:?}");
    assert_no_secret(&err, SECRETS);
}

#[test]
fn transport_errors_are_scrubbed() {
    let h = Harness::new();
    h.transport.push_error(
        Method::Get,
        "/x",
        TransportError::new(
            TransportErrorKind::Connect,
            format!("failed https://x:{TOKEN}@api.github.com {TOKEN}"),
        ),
    );
    let err = h.client.get_json::<Value>("/x").unwrap_err();
    assert!(matches!(err, GitHubApiError::Transport(_)));
    assert_no_secret(&err, SECRETS);
}

#[test]
fn invalid_requests_never_echo_the_value() {
    let h = Harness::new();
    h.transport.push(
        Method::Get,
        "/repos/o/n/issues?per_page=100",
        ok_json(json!([1])).with_header(
            "link",
            format!("<https://{TOKEN}@api.github.com/x>; rel=\"next\""),
        ),
    );
    let err = h.client.paginate("/repos/o/n/issues", None).unwrap_err();
    assert_eq!(
        err,
        GitHubApiError::InvalidRequest {
            reason: InvalidRequestReason::InvalidUrl(UrlProblem::Userinfo)
        }
    );
    assert_no_secret(&err, SECRETS);
    assert_eq!(h.transport.request_count(), 1);
}

// ------------------------------------------------------------ rev4 §1.3 / rev5 §1

/// Test 1: a grammar-valid request ID equal to (or containing) the token.
#[test]
fn t1_request_id_equal_to_token_is_discarded() {
    let empty = Sanitizer::for_test(&[]);
    assert!(
        RequestId::parse(TOKEN, &empty).is_some(),
        "precondition: grammar-valid"
    );
    let contains = format!("ABCD:{TOKEN}:1");
    assert!(
        RequestId::parse(&contains, &empty).is_some(),
        "precondition: grammar-valid"
    );

    let h = Harness::new();
    h.transport.push(
        Method::Get,
        "/a",
        json_response(500, json!({"message": "oops"})).with_header("x-github-request-id", TOKEN),
    );
    let err = h.client.get_json::<Value>("/a").unwrap_err();
    assert!(matches!(err, GitHubApiError::Http(_)));
    assert!(err.request_id().is_none());
    assert_all_clean(&h, &err, SECRETS);

    h.transport.push(
        Method::Get,
        "/b",
        json_response(500, json!({"message": "oops"}))
            .with_header("x-github-request-id", contains.as_str()),
    );
    let err = h.client.get_json::<Value>("/b").unwrap_err();
    assert!(err.request_id().is_none());
    assert_all_clean(&h, &err, SECRETS);

    h.transport.push(
        Method::Get,
        "/c",
        json_response(500, json!({"message": "oops"}))
            .with_header("x-github-request-id", "C0DE:1A2B:3C4D5E:6F7A8B:65A1B2C3"),
    );
    let err = h.client.get_json::<Value>("/c").unwrap_err();
    assert_eq!(
        err.request_id().unwrap().as_str(),
        "C0DE:1A2B:3C4D5E:6F7A8B:65A1B2C3"
    );

    h.transport.push(
        Method::Get,
        "/d",
        json_response(429, json!({"message": "slow down"}))
            .with_header("retry-after", "30")
            .with_header("x-github-request-id", TOKEN),
    );
    let err = h.client.get_json::<Value>("/d").unwrap_err();
    assert!(err.is_rate_limited());
    assert!(err.request_id().is_none());
    assert_all_clean(&h, &err, SECRETS);
    assert_clean_local_refusal(&h, "/e", SECRETS);
}

/// Test 2: a resource header equal to the in-use token, differing only in
/// case, and fitting `[a-z_]{1,32}`.
#[test]
fn t2_resource_equal_to_token_case_insensitively() {
    let token = "ZqSecretZq";
    let empty = Sanitizer::for_test(&[]);
    assert!(
        SafeResource::parse("zqsecretzq", &empty).is_some(),
        "precondition: grammar-valid"
    );

    let h = Harness::with_env(&[("GITHUB_TOKEN", token)]);
    h.transport.push(
        Method::Get,
        "/repos/o/n",
        json_response(403, json!({"message": "API rate limit exceeded"}))
            .with_header("x-ratelimit-remaining", "0")
            .with_header("x-ratelimit-reset", reset_header(120))
            .with_header("x-ratelimit-resource", "zqsecretzq"),
    );
    let err = h.client.get_json::<Value>("/repos/o/n").unwrap_err();
    assert!(err.rate_limit().unwrap().resource.is_none());
    let cooldown = err.cooldown().unwrap();
    assert_eq!(cooldown.scope, RateScope::Core);
    assert_eq!(cooldown.cause, CooldownCause::PrimaryExhausted);
    let transitions = h.client.take_rate_limit_transitions();
    assert!(matches!(
        &transitions[..],
        [RateLimitTransition::Entered(c)] if c.scope == RateScope::Core && c.cause == CooldownCause::PrimaryExhausted
    ));
    for t in &transitions {
        assert_no_secret_fmt(t, &[token]);
    }
    assert_all_clean(&h, &err, &[token]);
    assert_clean_local_refusal(&h, "/repos/o/n", &[token]);
    assert_no_secret_fmt(&h.client.rate_limit_cooldown().unwrap(), &[token]);
}

/// Test 3: a token-shaped resource that is not the in-use token.
#[test]
fn t3_token_shaped_resource_falls_back_to_scope_hint() {
    assert!(
        SafeResource::grammar_ok("ghp_abcdefghij"),
        "precondition: grammar-valid"
    );

    let h = Harness::new();
    h.transport.push(
        Method::Get,
        "/search/issues",
        json_response(403, json!({"message": "API rate limit exceeded"}))
            .with_header("x-ratelimit-remaining", "0")
            .with_header("x-ratelimit-reset", reset_header(60))
            .with_header("x-ratelimit-resource", "ghp_abcdefghij"),
    );
    let err = h.client.get_json::<Value>("/search/issues").unwrap_err();
    assert!(err.rate_limit().unwrap().resource.is_none());
    assert_eq!(err.cooldown().unwrap().scope, RateScope::Search);
    assert_all_clean(&h, &err, &["ghp_abcdefghij"]);

    // Positive control.
    let h = Harness::new();
    h.transport.push(
        Method::Get,
        "/x",
        json_response(403, json!({"message": "API rate limit exceeded"}))
            .with_header("x-ratelimit-remaining", "0")
            .with_header("x-ratelimit-reset", reset_header(60))
            .with_header("x-ratelimit-resource", "search"),
    );
    let err = h.client.get_json::<Value>("/x").unwrap_err();
    assert_eq!(
        err.rate_limit()
            .unwrap()
            .resource
            .as_ref()
            .unwrap()
            .as_str(),
        "search"
    );
    assert_eq!(err.cooldown().unwrap().scope, RateScope::Search);
}

/// Test 4a: a GraphQL error type equal to the in-use token.
#[test]
fn t4a_graphql_kind_equal_to_token() {
    let token = "ZQ_SECRET_KIND";
    let empty = Sanitizer::for_test(&[]);
    assert!(
        GraphQlKind::parse(token, &empty).is_some(),
        "precondition: grammar-valid"
    );

    let h = Harness::with_env(&[("GITHUB_TOKEN", token)]);
    h.transport.push(
        Method::Post,
        "/graphql",
        ok_json(
            json!({"data": null, "errors": [{"type": token, "message": format!("x {token}")}]}),
        ),
    );
    let err = h.client.graphql("q", json!({})).unwrap_err();
    let GitHubApiError::GraphQl(failure) = &err else {
        panic!("{err:?}")
    };
    assert!(failure.errors()[0].kind().is_none());
    assert_eq!(failure.errors()[0].message(), "x <redacted>");
    assert_all_clean(&h, &err, &[token]);
}

/// `extensions.code` is captured for static schema errors (no `type`, no
/// `data`) and discarded when it is ungrammatical or equals the token.
#[test]
fn graphql_extensions_code_is_captured_and_sanitized() {
    let h = Harness::new();
    h.transport.push(
        Method::Post,
        "/graphql",
        ok_json(json!({"errors": [
            {"path": ["query", "bogus"], "extensions": {"code": "undefinedField", "typeName": "Issue"},
             "message": "Field 'bogus' doesn't exist on type 'Issue'"},
            {"extensions": {"code": "not a code"}, "message": "x"},
            {"extensions": {"code": 7}, "message": "y"},
            {"message": "no extensions"}
        ]})),
    );
    let err = h.client.graphql("q", json!({})).unwrap_err();
    let GitHubApiError::GraphQl(failure) = &err else {
        panic!("{err:?}")
    };
    assert!(failure.data().is_none());
    let codes: Vec<Option<&str>> = failure
        .errors()
        .iter()
        .map(|e| e.code().map(|c| c.as_str()))
        .collect();
    assert_eq!(codes, [Some("undefinedField"), None, None, None]);
    assert!(failure.errors()[0].kind().is_none());

    let token = "ZqSecretCode9";
    let h = Harness::with_env(&[("GITHUB_TOKEN", token)]);
    h.transport.push(
        Method::Post,
        "/graphql",
        ok_json(json!({"errors": [{"extensions": {"code": token}, "message": "m"}]})),
    );
    let err = h.client.graphql("q", json!({})).unwrap_err();
    let GitHubApiError::GraphQl(failure) = &err else {
        panic!("{err:?}")
    };
    assert!(failure.errors()[0].code().is_none());
    assert_all_clean(&h, &err, &[token]);
}

/// Test 4b: RATE_LIMITED classification uses raw values; the tainted sibling
/// kind and resource are discarded.
#[test]
fn t4b_graphql_rate_limited_with_tainted_kind_and_resource() {
    let token = "ZQ_SECRET_KIND";
    let empty = Sanitizer::for_test(&[]);
    assert!(
        SafeResource::parse("zq_secret_kind", &empty).is_some(),
        "precondition: grammar-valid"
    );
    assert!(
        GraphQlKind::parse(token, &empty).is_some(),
        "precondition: grammar-valid"
    );
    // Rule (c) control: the retained kind is not a fragment of the token.
    assert!(!Sanitizer::for_test(&[token]).is_tainted("RATE_LIMITED"));

    let h = Harness::with_env(&[("GITHUB_TOKEN", token)]);
    h.transport.push(
        Method::Post,
        "/graphql",
        ok_json(json!({"data": null, "errors": [
            {"type": "RATE_LIMITED", "message": "API rate limit exceeded"},
            {"type": token, "message": format!("also {token}")}
        ]}))
        .with_header("x-ratelimit-remaining", "0")
        .with_header("x-ratelimit-reset", reset_header(90))
        .with_header("x-ratelimit-resource", "zq_secret_kind"),
    );
    let err = h.client.graphql("q", json!({})).unwrap_err();
    let GitHubApiError::RateLimited(rl) = &err else {
        panic!("{err:?}")
    };
    let kinds: Vec<_> = rl
        .graphql_errors()
        .iter()
        .map(|e| e.kind().map(|k| k.as_str().to_owned()))
        .collect();
    assert_eq!(kinds, [Some("RATE_LIMITED".to_owned()), None]);
    assert!(err.rate_limit().unwrap().resource.is_none());
    assert_eq!(rl.cooldown().scope, RateScope::GraphQl);
    let transitions = h.client.take_rate_limit_transitions();
    assert!(
        matches!(&transitions[..], [RateLimitTransition::Entered(c)] if c.scope == RateScope::GraphQl)
    );
    for t in &transitions {
        assert_no_secret_fmt(t, &[token]);
    }
    assert_all_clean(&h, &err, &[token]);
    let local = h.client.graphql("q", json!({})).unwrap_err();
    assert!(local.is_local_refusal());
    assert_no_secret(&local, &[token]);
    assert_no_secret_debug(local.rate_limit().unwrap(), &[token]);
    assert_no_secret_fmt(&h.client.rate_limit_cooldown().unwrap(), &[token]);
}

/// Test 5: an 8-char fragment of the token is discarded.
#[test]
fn t5_fragment_request_id_is_discarded() {
    let h = Harness::new();
    h.transport.push(
        Method::Get,
        "/x",
        json_response(500, json!({"message": "oops"}))
            .with_header("x-github-request-id", "Zq9SECRE"),
    );
    let err = h.client.get_json::<Value>("/x").unwrap_err();
    assert!(err.request_id().is_none());
}

/// Test 6: a numeric header equal to an all-digit token.
#[test]
fn t6_numeric_header_equal_to_token() {
    let h = Harness::with_env(&[("GITHUB_TOKEN", "987654321")]);
    h.transport.push(
        Method::Get,
        "/x",
        ok_json(json!(1))
            .with_header("x-ratelimit-limit", "987654321")
            .with_header("x-ratelimit-remaining", "4999")
            .with_header("x-ratelimit-used", "1"),
    );
    let RestOutcome::Modified(resp) = h.client.rest(RestRequest::get("/x")).unwrap() else {
        panic!("expected 200")
    };
    assert_eq!(resp.rate_limit.limit, None);
    assert_eq!(resp.rate_limit.remaining, Some(4999));
    assert_eq!(resp.rate_limit.used, Some(1));
}

/// Test 7: documentation URLs are discarded, never scrubbed.
#[test]
fn t7_documentation_url_rules() {
    let h = Harness::new();
    for (doc, expected) in [
        (format!("https://docs.github.com/{TOKEN}"), None),
        ("https://evil.example/x".to_owned(), None),
        (
            "https://docs.github.com/rest/overview/rate-limits-for-the-rest-api".to_owned(),
            Some("https://docs.github.com/rest/overview/rate-limits-for-the-rest-api"),
        ),
    ] {
        h.transport.push(
            Method::Get,
            "/x",
            json_response(
                404,
                json!({"message": "Not Found", "documentation_url": doc}),
            ),
        );
        let err = h.client.get_json::<Value>("/x").unwrap_err();
        assert_eq!(
            err.documentation_url().map(|d| d.as_str()),
            expected,
            "{doc}"
        );
        assert_no_secret(&err, SECRETS);
    }
}

/// Test 8: known secrets include the unused env token and rotated gh tokens.
#[test]
fn t8_known_secret_widening() {
    let tok_a = "tokA-Zq9SECRETzq9";
    let tok_b = "tokB-Qx7OTHERqx7";
    let h = Harness::with_env(&[("GITHUB_TOKEN", tok_a), ("GH_TOKEN", tok_b)]);
    h.transport.push(
        Method::Get,
        "/x",
        RawResponse::new(500).with_body(format!("echo {tok_b}")),
    );
    let err = h.client.get_json::<Value>("/x").unwrap_err();
    assert_eq!(err.message(), Some("echo <redacted>"));
    assert_no_secret(&err, &[tok_a, tok_b]);

    // gh rotates A -> B through a 401 refresh; a later response under B
    // echoing A is scrubbed and a request ID equal to A is discarded.
    let transport = Arc::new(FakeGitHubTransport::new());
    let runner = Arc::new(FakeCommandRunner::new());
    runner.push_stdout(tok_a);
    runner.push_stdout(tok_b);
    let client = GitHubClient::from_env(
        super::env(&[]),
        runner,
        Arc::new(ManualClock::at_epoch_secs(super::T0)),
        transport.clone(),
    )
    .build()
    .unwrap();
    transport.push(
        Method::Get,
        "/user",
        json_response(401, json!({"message": "Bad credentials"})),
    );
    transport.push(Method::Get, "/user", ok_json(json!({})));
    client.get_json::<Value>("/user").unwrap();
    transport.push(
        Method::Get,
        "/later",
        json_response(500, json!({"message": format!("old token {tok_a}")}))
            .with_header("x-github-request-id", tok_a),
    );
    let err = client.get_json::<Value>("/later").unwrap_err();
    assert_eq!(
        transport.requests().last().unwrap().header("authorization"),
        Some(format!("Bearer {tok_b}").as_str())
    );
    assert_eq!(err.message(), Some("old token <redacted>"));
    assert!(err.request_id().is_none());
    assert_no_secret(&err, &[tok_a, tok_b]);
}
