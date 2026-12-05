//! Credential precedence, miss TTL, single-flight concurrency (B2 tests 1–9)
//! and credential redaction.

use std::any::Any;
use std::io;
use std::sync::Arc;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::json;

use super::{BOUND, T0, env, ok_json};
use crate::auth::{AuthError, Credential, CredentialProvider, GhStatus, Token, TokenSource};
use crate::client::{GitHubClient, RestRequest};
use crate::error::GitHubApiError;
use crate::sys::CommandOutput;
use crate::testing::{
    FakeCommandRunner, FakeGitHubTransport, Gate, GatedCommandRunner, ManualClock, Scripted,
    assert_no_secret, assert_no_secret_debug, json_response, wait_until,
};
use crate::transport::{Method, RawRequest};

fn provider(
    pairs: &[(&str, &str)],
    runner: Arc<FakeCommandRunner>,
    clock: Arc<ManualClock>,
) -> CredentialProvider {
    CredentialProvider::new(env(pairs), runner, clock)
}

fn clock() -> Arc<ManualClock> {
    Arc::new(ManualClock::at_epoch_secs(T0))
}

fn gh_status(result: Result<Credential, AuthError>) -> GhStatus {
    match result {
        Err(AuthError::NoCredentials { gh }) => gh,
        Ok(c) => panic!("expected NoCredentials, got {c:?}"),
    }
}

fn token_of(cred: &Credential) -> &str {
    cred.token().expose_secret()
}

/// Joins a thread only after it is confirmed finished within the bound.
fn join_bounded<T>(handle: JoinHandle<T>) -> thread::Result<T> {
    wait_until(BOUND, || handle.is_finished());
    handle.join()
}

fn panic_text(payload: &(dyn Any + Send)) -> String {
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_owned()))
        .unwrap_or_default()
}

// ---------------------------------------------------------------- precedence

#[test]
fn precedence_github_token_then_gh_token_then_gh() {
    let runner = Arc::new(FakeCommandRunner::new());
    let p = provider(
        &[("GITHUB_TOKEN", "a"), ("GH_TOKEN", "b")],
        runner.clone(),
        clock(),
    );
    let c = p.current().unwrap();
    assert_eq!(
        (token_of(&c), c.source(), c.generation()),
        ("a", TokenSource::GithubTokenEnv, 0)
    );

    let p = provider(
        &[("GITHUB_TOKEN", "  "), ("GH_TOKEN", " b\n")],
        runner.clone(),
        clock(),
    );
    let c = p.current().unwrap();
    assert_eq!((token_of(&c), c.source()), ("b", TokenSource::GhTokenEnv));
    assert_eq!(
        runner.calls(),
        0,
        "gh is never run while an env token is set"
    );

    let p = provider(
        &[("GITHUB_TOKEN", ""), ("GH_TOKEN", "")],
        runner.clone(),
        clock(),
    );
    assert_eq!(runner.calls(), 0, "gh is not run at construction");
    runner.push_stdout("gho_fromgh\n");
    let c = p.current().unwrap();
    assert_eq!(
        (token_of(&c), c.source(), c.generation()),
        ("gho_fromgh", TokenSource::GhCli, 1)
    );
    assert_eq!(runner.invocations()[0].0, "gh");
    assert_eq!(runner.invocations()[0].1, ["auth", "token"]);
}

#[test]
fn env_is_reread_on_every_call() {
    struct Flip(std::sync::atomic::AtomicBool);
    impl crate::sys::EnvSource for Flip {
        fn var(&self, key: &str) -> Option<String> {
            let on = self.0.load(std::sync::atomic::Ordering::SeqCst);
            (key == "GITHUB_TOKEN").then(|| if on { "new" } else { "old" }.to_owned())
        }
    }
    let flip = Arc::new(Flip(false.into()));
    let p = CredentialProvider::new(flip.clone(), Arc::new(FakeCommandRunner::new()), clock());
    assert_eq!(token_of(&p.current().unwrap()), "old");
    flip.0.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(token_of(&p.current().unwrap()), "new");
}

#[test]
fn gh_success_is_cached() {
    let runner = Arc::new(FakeCommandRunner::new());
    let p = provider(&[], runner.clone(), clock());
    runner.push_stdout("tokA");
    for _ in 0..5 {
        assert_eq!(token_of(&p.current().unwrap()), "tokA");
    }
    assert_eq!(runner.calls(), 1);
}

#[test]
fn gh_miss_is_suppressed_for_60s() {
    let scripts: [(&str, Scripted, GhStatus); 3] = [
        (
            "not installed",
            Scripted::Error(io::ErrorKind::NotFound, "no gh".into()),
            GhStatus::NotInstalled,
        ),
        (
            "non-zero",
            Scripted::Output(CommandOutput {
                code: Some(1),
                stdout: String::new(),
                stderr: "not logged in".into(),
            }),
            GhStatus::NotAuthenticated { code: Some(1) },
        ),
        (
            "empty stdout",
            Scripted::Output(CommandOutput {
                code: Some(0),
                stdout: " \n".into(),
                stderr: String::new(),
            }),
            GhStatus::EmptyOutput,
        ),
    ];
    for (name, scripted, status) in scripts {
        let runner = Arc::new(FakeCommandRunner::new());
        let clock = clock();
        let p = provider(&[], runner.clone(), clock.clone());
        runner.push(scripted);
        assert_eq!(gh_status(p.current()), status, "{name}");
        clock.advance(Duration::from_secs(59));
        assert_eq!(
            gh_status(p.current()),
            GhStatus::SuppressedByMissTtl { retry_in_secs: 1 },
            "{name}"
        );
        assert_eq!(runner.calls(), 1, "{name}: no exec within 59s");
        clock.advance(Duration::from_secs(1));
        runner.push_stdout("tokA");
        assert_eq!(token_of(&p.current().unwrap()), "tokA", "{name}");
        assert_eq!(runner.calls(), 2, "{name}: re-exec at 60s");
    }
}

#[test]
fn backwards_clock_counts_as_ttl_expired() {
    let runner = Arc::new(FakeCommandRunner::new());
    let clock = clock();
    let p = provider(&[], runner.clone(), clock.clone());
    runner.push_exit(1, "", "");
    p.current().unwrap_err();
    clock.set(std::time::UNIX_EPOCH + Duration::from_secs(T0 - 10));
    runner.push_stdout("tokA");
    assert_eq!(token_of(&p.current().unwrap()), "tokA");
}

#[test]
fn auth_error_display_is_actionable() {
    let err = AuthError::NoCredentials {
        gh: GhStatus::NotAuthenticated { code: Some(1) },
    };
    assert_eq!(
        err.to_string(),
        "no GitHub credentials: set GITHUB_TOKEN or GH_TOKEN, or run `gh auth login` (gh: not authenticated, exit 1)"
    );
}

#[test]
fn env_credentials_are_never_refreshed() {
    let runner = Arc::new(FakeCommandRunner::new());
    let p = provider(&[("GITHUB_TOKEN", "a")], runner.clone(), clock());
    let c = p.current().unwrap();
    assert!(p.refresh_after_unauthorized(&c).unwrap().is_none());
    assert_eq!(runner.calls(), 0);
}

// ---------------------------------------------------------------- redaction

#[test]
fn credential_debug_never_contains_the_token() {
    let secrets = ["ghp_SECRET123", "Zq9SECRETzq9"];
    let runner = Arc::new(FakeCommandRunner::new());
    let p = provider(&[], runner.clone(), clock());
    runner.push_stdout("ghp_SECRET123");
    let cred = p.current().unwrap();
    assert_no_secret_debug(&Token::new("Zq9SECRETzq9"), &secrets);
    assert_no_secret_debug(&cred, &secrets);
    assert_no_secret_debug(&p, &secrets);
    assert_no_secret_debug(
        &CommandOutput {
            code: Some(0),
            stdout: "ghp_SECRET123".into(),
            stderr: "Zq9SECRETzq9".into(),
        },
        &secrets,
    );
    let req = RawRequest {
        method: Method::Get,
        url: "https://api.github.com/".into(),
        headers: vec![("Authorization".into(), "Bearer ghp_SECRET123".into())],
        body: None,
    };
    assert_no_secret_debug(&req, &secrets);
}

#[test]
fn gh_output_and_spawn_errors_are_never_retained() {
    let secrets = ["ghp_SECRET123", "Zq9SECRETzq9"];
    let leaky_out = |code| {
        Scripted::Output(CommandOutput {
            code,
            stdout: "ghp_SECRET123".into(),
            stderr: "error: token Zq9SECRETzq9 https://x:ghp_SECRET123@github.com".into(),
        })
    };
    for scripted in [
        leaky_out(Some(1)),
        leaky_out(None),
        Scripted::Error(
            io::ErrorKind::PermissionDenied,
            "denied ghp_SECRET123".into(),
        ),
        Scripted::Error(io::ErrorKind::NotFound, "Zq9SECRETzq9 missing".into()),
    ] {
        let transport = Arc::new(FakeGitHubTransport::new());
        let runner = Arc::new(FakeCommandRunner::new());
        runner.push(scripted);
        let client = GitHubClient::from_env(env(&[]), runner, clock(), transport.clone())
            .build()
            .unwrap();
        let err = client.get_json::<serde_json::Value>("/user").unwrap_err();
        assert!(matches!(err, GitHubApiError::Auth(_)), "{err:?}");
        assert_no_secret(&err, &secrets);
        assert_eq!(transport.request_count(), 0);
    }
}

// ---------------------------------------------------------------- concurrency

/// Test 1: 8 concurrent initial lookups share one gh exec.
#[test]
fn concurrent_initial_lookup_execs_gh_once() {
    let (runner, entered) = GatedCommandRunner::new();
    runner.push_stdout("tokA");
    let p = Arc::new(CredentialProvider::new(env(&[]), runner.clone(), clock()));
    let (tx, rx) = mpsc::channel();
    for _ in 0..8 {
        let (p, tx) = (p.clone(), tx.clone());
        thread::spawn(move || tx.send(p.current()).unwrap());
    }
    entered.recv_timeout(BOUND).expect("one thread execs gh");
    wait_until(BOUND, || p.waiters() == 7);
    runner.release();
    for _ in 0..8 {
        let cred = rx.recv_timeout(BOUND).expect("bounded").unwrap();
        assert_eq!((token_of(&cred), cred.generation()), ("tokA", 1));
    }
    assert_eq!(runner.execs(), 1);
}

fn prewarmed(runner: &Arc<GatedCommandRunner>) -> (Arc<CredentialProvider>, Credential) {
    runner.set_gated(false);
    runner.push_stdout("tokA");
    let p = Arc::new(CredentialProvider::new(env(&[]), runner.clone(), clock()));
    let a = p.current().unwrap();
    assert_eq!((token_of(&a), a.generation()), ("tokA", 1));
    runner.set_gated(true);
    (p, a)
}

/// Tests 2 and 3: overlapping refreshes for gen 1 exec gh once; a late stale
/// refresh reuses gen 2 and invalidates nothing.
#[test]
fn overlapping_and_late_stale_refreshes() {
    let (runner, entered) = GatedCommandRunner::new();
    let (p, a) = prewarmed(&runner);
    runner.push_stdout("tokB");
    let (tx, rx) = mpsc::channel();
    for _ in 0..2 {
        let (p, a, tx) = (p.clone(), a.clone(), tx.clone());
        thread::spawn(move || tx.send(p.refresh_after_unauthorized(&a)).unwrap());
    }
    entered.recv_timeout(BOUND).expect("one refresh execs gh");
    wait_until(BOUND, || p.waiters() == 1);
    runner.release();
    for _ in 0..2 {
        let b = rx
            .recv_timeout(BOUND)
            .unwrap()
            .unwrap()
            .expect("gh credential");
        assert_eq!((token_of(&b), b.generation()), ("tokB", 2));
    }
    assert_eq!(runner.execs(), 2);

    // Test 3: late stale 401 for gen 1.
    let b = p.refresh_after_unauthorized(&a).unwrap().unwrap();
    assert_eq!((token_of(&b), b.generation()), ("tokB", 2));
    assert_eq!(runner.execs(), 2);
    assert!(entered.try_recv().is_err());
    assert_eq!(token_of(&p.current().unwrap()), "tokB");
}

/// Test 4: two concurrent client requests both send with A, both get 401,
/// overlap in refresh, and each resends exactly once with B.
#[test]
fn concurrent_client_401s_coalesce_into_one_refresh() {
    let (runner, entered) = GatedCommandRunner::new();
    runner.set_gated(false);
    runner.push_stdout("tokA");
    let transport = Arc::new(FakeGitHubTransport::new());
    let gate_a = Arc::new(Gate::new(2));
    {
        let gate_a = gate_a.clone();
        transport.respond_with(move |req| match req.header("authorization") {
            Some("Bearer tokA") => {
                gate_a.arrive_and_wait(BOUND);
                json_response(401, json!({"message": "Bad credentials"}))
            }
            Some("Bearer tokB") => ok_json(json!({"ok": true})),
            other => panic!("unexpected authorization {other:?}"),
        });
    }
    let client = Arc::new(
        GitHubClient::from_env(env(&[]), runner.clone(), clock(), transport.clone())
            .build()
            .unwrap(),
    );
    // 1. Pre-warm: A cached at gen 1 before any worker starts.
    assert_eq!(token_of(&client.credentials().current().unwrap()), "tokA");
    // 2. Gate subsequent execs, scripted with B.
    runner.set_gated(true);
    runner.push_stdout("tokB");
    // 3-4. Both workers send with A and are held at the gate until both arrive.
    let (tx, rx) = mpsc::channel();
    for id in ["1", "2"] {
        let (client, tx) = (client.clone(), tx.clone());
        thread::spawn(move || {
            tx.send(client.rest(RestRequest::get("/user").header("X-Test-Req", id)))
                .unwrap();
        });
    }
    // 5. One worker execs gh; the other must become a waiter.
    entered.recv_timeout(BOUND).expect("refresh exec");
    wait_until(BOUND, || client.credentials().waiters() == 1);
    runner.release();
    // 7. Assertions.
    for _ in 0..2 {
        rx.recv_timeout(BOUND)
            .expect("bounded")
            .expect("request succeeds");
    }
    let reqs = transport.requests();
    assert_eq!(reqs.len(), 4);
    for id in ["1", "2"] {
        let auths: Vec<_> = reqs
            .iter()
            .filter(|r| r.header("x-test-req") == Some(id))
            .map(|r| r.header("authorization").unwrap().to_owned())
            .collect();
        assert_eq!(auths, ["Bearer tokA", "Bearer tokB"], "request {id}");
    }
    assert_eq!(runner.execs(), 2);
    assert!(entered.recv_timeout(Duration::from_millis(200)).is_err());
}

/// Test 5: a retry that also 401s returns Http{401} after exactly 2 sends.
#[test]
fn retry_that_also_401s() {
    let runner = Arc::new(FakeCommandRunner::new());
    runner.push_stdout("tokA");
    runner.push_stdout("tokB");
    let transport = Arc::new(FakeGitHubTransport::new());
    transport.respond_with(|_| json_response(401, json!({"message": "Bad credentials"})));
    let client = GitHubClient::from_env(env(&[]), runner, clock(), transport.clone())
        .build()
        .unwrap();
    let err = client.rest(RestRequest::get("/user")).unwrap_err();
    assert!(matches!(&err, GitHubApiError::Http(e) if e.status() == 401));
    assert_eq!(transport.request_count(), 2);
}

/// Test 6a: a failed forced refresh is actionable and TTL-suppressed for both
/// `current()` and a late stale refresh.
#[test]
fn refresh_miss_respects_ttl() {
    let runner = Arc::new(FakeCommandRunner::new());
    let clock = clock();
    let p = provider(&[], runner.clone(), clock.clone());
    runner.push_stdout("tokA");
    let a = p.current().unwrap();
    runner.push_exit(1, "", "");
    let err = p.refresh_after_unauthorized(&a).unwrap_err();
    assert_eq!(
        err,
        AuthError::NoCredentials {
            gh: GhStatus::NotAuthenticated { code: Some(1) }
        }
    );
    assert!(err.to_string().contains("gh auth login"));
    clock.advance(Duration::from_secs(59));
    assert!(matches!(
        gh_status(p.current()),
        GhStatus::SuppressedByMissTtl { .. }
    ));
    assert!(matches!(
        p.refresh_after_unauthorized(&a),
        Err(AuthError::NoCredentials {
            gh: GhStatus::SuppressedByMissTtl { .. }
        })
    ));
    assert_eq!(runner.calls(), 2);
    clock.advance(Duration::from_secs(1));
    runner.push_stdout("tokC");
    assert_eq!(token_of(&p.current().unwrap()), "tokC");
    assert_eq!(runner.calls(), 3);
}

/// Test 6b: the miss TTL is stamped at completion, not at start.
#[test]
fn miss_ttl_is_stamped_at_completion() {
    let runner = Arc::new(FakeCommandRunner::new());
    let clock = clock();
    {
        let clock = clock.clone();
        runner.set_hook(move || clock.advance(Duration::from_secs(30)));
    }
    let p = provider(&[], runner.clone(), clock.clone());
    runner.push_exit(1, "", "");
    p.current().unwrap_err();
    // completed_at = T0 + 30.
    clock.advance(Duration::from_secs(59));
    assert!(matches!(
        gh_status(p.current()),
        GhStatus::SuppressedByMissTtl { retry_in_secs: 1 }
    ));
    assert_eq!(runner.calls(), 1);
    clock.advance(Duration::from_secs(1));
    runner.push_stdout("tokA");
    p.current().unwrap();
    assert_eq!(runner.calls(), 2);
}

/// Test 6c: a waiter parked during a slow failing exec wakes, recomputes
/// `now`, and receives that exec's outcome without its own exec.
#[test]
fn waiter_during_failing_exec_does_not_exec() {
    let (runner, entered) = GatedCommandRunner::new();
    let clock = clock();
    {
        let clock = clock.clone();
        runner.set_hook(move || clock.advance(Duration::from_secs(30)));
    }
    runner.push_exit(1);
    let p = Arc::new(CredentialProvider::new(
        env(&[]),
        runner.clone(),
        clock.clone(),
    ));
    let (tx, rx) = mpsc::channel();
    for _ in 0..2 {
        let (p, tx) = (p.clone(), tx.clone());
        thread::spawn(move || tx.send(p.current()).unwrap());
    }
    entered.recv_timeout(BOUND).unwrap();
    wait_until(BOUND, || p.waiters() == 1);
    runner.release();
    for _ in 0..2 {
        let status = gh_status(rx.recv_timeout(BOUND).unwrap());
        assert_eq!(status, GhStatus::NotAuthenticated { code: Some(1) });
    }
    assert_eq!(runner.execs(), 1);
    assert!(matches!(
        gh_status(p.current()),
        GhStatus::SuppressedByMissTtl { .. }
    ));
    assert_eq!(runner.execs(), 1);
}

/// Test 7: a panicking runner never strands waiters or wedges the provider.
#[test]
fn runner_panic_releases_waiters() {
    let (runner, entered) = GatedCommandRunner::new();
    runner.push(Scripted::Panic("scripted runner panic".into()));
    let p = Arc::new(CredentialProvider::new(env(&[]), runner.clone(), clock()));
    let initiator = {
        let p = p.clone();
        thread::spawn(move || p.current())
    };
    entered.recv_timeout(BOUND).unwrap();
    let (tx, rx) = mpsc::channel();
    for _ in 0..3 {
        let (p, tx) = (p.clone(), tx.clone());
        thread::spawn(move || tx.send(p.current()).unwrap());
    }
    wait_until(BOUND, || p.waiters() == 3);
    runner.release();
    for _ in 0..3 {
        assert_eq!(
            gh_status(rx.recv_timeout(BOUND).expect("bounded")),
            GhStatus::RunnerPanicked
        );
    }
    let payload = join_bounded(initiator).unwrap_err();
    assert!(panic_text(payload.as_ref()).contains("scripted runner panic"));
    assert!(!p.in_flight());
    assert!(matches!(
        gh_status(p.current()),
        GhStatus::SuppressedByMissTtl { .. }
    ));
    assert_eq!(runner.execs(), 1);
}

/// Test 8: a panic in the completion `clock.now()` (with the state lock held)
/// releases the lock before the guard re-locks, publishes RunnerPanicked at
/// the claim time, and does not deadlock.
#[test]
fn completion_clock_panic_does_not_deadlock() {
    let (runner, entered) = GatedCommandRunner::new();
    let clock = clock();
    {
        // Set after the release gate, once both waiters are parked.
        let clock = clock.clone();
        runner.set_hook(move || clock.panic_next());
    }
    runner.push_stdout("tokA");
    let p = Arc::new(CredentialProvider::new(
        env(&[]),
        runner.clone(),
        clock.clone(),
    ));
    let initiator = {
        let p = p.clone();
        thread::spawn(move || p.current())
    };
    entered.recv_timeout(BOUND).unwrap();
    let (tx, rx) = mpsc::channel();
    for _ in 0..2 {
        let (p, tx) = (p.clone(), tx.clone());
        thread::spawn(move || tx.send(p.current()).unwrap());
    }
    wait_until(BOUND, || p.waiters() == 2);
    runner.release();
    // Deadlock regression: the initiator must finish within the bound.
    let payload = join_bounded(initiator).unwrap_err();
    assert!(panic_text(payload.as_ref()).contains("ManualClock: scripted panic"));
    for _ in 0..2 {
        assert_eq!(
            gh_status(rx.recv_timeout(BOUND).expect("bounded")),
            GhStatus::RunnerPanicked
        );
    }
    assert!(matches!(
        gh_status(p.current()),
        GhStatus::SuppressedByMissTtl { .. }
    ));
    assert_eq!(runner.execs(), 1);

    clock.advance(Duration::from_secs(60));
    runner.set_gated(false);
    runner.set_hook(|| {});
    runner.push_stdout("tokA");
    assert_eq!(token_of(&p.current().unwrap()), "tokA");
    assert_eq!(runner.execs(), 2);
    assert!(!p.in_flight());
}

/// Test 9: a clock panic before the claim publishes nothing; the next call
/// execs immediately.
#[test]
fn pre_claim_clock_panic_publishes_nothing() {
    let runner = Arc::new(FakeCommandRunner::new());
    let clock = clock();
    let p = Arc::new(provider(&[], runner.clone(), clock.clone()));
    clock.panic_next();
    let handle = {
        let p = p.clone();
        thread::spawn(move || p.current())
    };
    assert!(join_bounded(handle).is_err());
    assert_eq!(runner.calls(), 0);
    assert!(!p.in_flight());
    assert!(!p.has_miss());
    runner.push_stdout("tokA");
    assert_eq!(token_of(&p.current().unwrap()), "tokA");
    assert_eq!(runner.calls(), 1);
}

/// The fake transport runs its handler outside its mutex, so two gated sends
/// can meet at one shared gate.
#[test]
fn fake_transport_handler_runs_outside_its_lock() {
    let transport = Arc::new(FakeGitHubTransport::new());
    let gate = Arc::new(Gate::new(2));
    {
        let gate = gate.clone();
        transport.respond_with(move |_| {
            gate.arrive_and_wait(Duration::from_secs(2));
            ok_json(json!({}))
        });
    }
    let (tx, rx) = mpsc::channel();
    for _ in 0..2 {
        let (transport, tx) = (transport.clone(), tx.clone());
        thread::spawn(move || {
            let req = RawRequest {
                method: Method::Get,
                url: "https://api.github.com/x".into(),
                headers: vec![],
                body: None,
            };
            tx.send(
                crate::transport::GitHubTransport::send(transport.as_ref(), &req).map(|r| r.status),
            )
            .unwrap();
        });
    }
    for _ in 0..2 {
        assert_eq!(
            rx.recv_timeout(BOUND)
                .expect("both sends complete")
                .unwrap(),
            200
        );
    }
    assert_eq!(transport.statuses(), [Some(200), Some(200)]);
}
