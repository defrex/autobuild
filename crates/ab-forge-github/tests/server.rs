//! Server, `pr.get`, `pr.create`, `pr.merge` and `forge.validate`, in-process over pipes.

mod support;

use ab_github::Method;
use ab_github::testing::assert_no_secret_debug;
use serde_json::{Value, json};
use support::harness::{Adapter, Opts};
use support::mock_forge::*;

fn adapter(mock: MockForge) -> Adapter {
    Adapter::start(mock, Opts::default())
}

fn code(err: &Value) -> i64 {
    err["code"].as_i64().unwrap()
}

// ---------- server ----------

#[test]
fn initialize_capabilities_and_protocol_errors() {
    let mut a = adapter(MockForge::new());
    // A second initialize returns the full result.
    let r = a.result(
        "initialize",
        json!({"protocol_version": 1, "repo_root": "/x", "base_branch": "main",
               "config": {"adapter": {"repo": "o/r"}}}),
    );
    assert_eq!(r["name"], "github");
    assert_eq!(r["version"], ab_forge_github::VERSION);
    assert_eq!(
        r["capabilities"],
        json!({"watch": true, "merge": true, "validate": true, "create_pr": true})
    );
    assert_eq!(r["warnings"], json!([]));
    let e = a.error("initialize", json!({"protocol_version": 2}));
    assert_eq!(code(&e), -32602);
    let e = a.error("nope", json!({}));
    assert_eq!(code(&e), -32601);
    a.send_raw("{not json");
    a.send_raw(r#"{"jsonrpc":"2.0","method":"event.whatever","params":{}}"#);
    let r = a.call("forge.validate", json!({}));
    assert!(r.get("result").is_some());
    let parse_errors = a
        .lines()
        .iter()
        .filter(|l| l["error"]["code"] == -32700)
        .count();
    assert_eq!(parse_errors, 1, "notification got no response");
    a.close().unwrap();
}

#[test]
fn requests_before_initialize_are_refused() {
    use ab_forge_github::{Deps, run};
    use std::io::Cursor;
    let input = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"pr.get","params":{"pr_number":1}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":2,"method":"watch.start","params":{"tracked":[]}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":3,"method":"shutdown","params":{}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":4,"method":"pr.get","params":{}}"#,
        "\n"
    );
    let out = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    struct W(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for W {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    run(Cursor::new(input), W(out.clone()), Deps::production()).unwrap();
    let text = String::from_utf8(out.lock().unwrap().clone()).unwrap();
    let lines: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 3, "the loop stops after shutdown: {text}");
    assert_eq!(lines[0]["error"]["code"], -32600);
    assert_eq!(lines[1]["error"]["code"], -32600);
    assert_eq!(lines[2]["result"], json!({"ok": true}));
}

#[test]
fn oversized_line_is_answered_and_the_loop_continues() {
    use ab_forge_github::{Deps, run_with_limit};
    use std::io::Cursor;
    let input = format!(
        "{}\n{}\n",
        "x".repeat(200),
        r#"{"jsonrpc":"2.0","id":9,"method":"shutdown"}"#
    );
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    struct C(std::sync::mpsc::Sender<Vec<u8>>);
    impl std::io::Write for C {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            let _ = self.0.send(b.to_vec());
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    run_with_limit(Cursor::new(input), C(tx), Deps::production(), 64).unwrap();
    let text = String::from_utf8(rx.try_iter().flatten().collect()).unwrap();
    let lines: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines[0]["error"]["code"], -32700);
    assert!(
        lines[0]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("64-byte cap")
    );
    assert_eq!(lines[1]["id"], 9);
}

#[test]
fn shutdown_and_eof_exit_ok() {
    let mut a = adapter(MockForge::new());
    let r = a.result("shutdown", json!({}));
    assert_eq!(r, json!({"ok": true}));
    a.join().unwrap();

    let mut a = adapter(MockForge::new());
    a.close().unwrap();
}

#[test]
fn config_errors_are_warnings_at_init_and_refuse_pr_calls() {
    let opts = Opts {
        config: json!({"merge_policy": "sometimes", "adapter": {"repo": "o/r", "merge_method": "fast"}}),
        ..Opts::default()
    };
    let mut a = Adapter::start(MockForge::new(), opts);
    let r = a.result(
        "initialize",
        json!({"protocol_version": 1, "repo_root": "/x", "base_branch": "main",
               "config": {"merge_policy": "sometimes", "adapter": {"repo": "o/r", "merge_method": "fast"}}}),
    );
    let w = r["warnings"].to_string();
    assert!(
        w.contains("merge_policy") && w.contains("merge_method `fast`"),
        "{w}"
    );
    assert!(w.contains("pr.get/pr.create/pr.merge are refused"), "{w}");
    let e = a.error("pr.get", json!({"pr_number": 1}));
    assert_eq!(code(&e), -32002);
    let e = a.error("pr.create", create_params("ab/x", "main"));
    assert_eq!(code(&e), -32002);
    assert!(
        e["message"]
            .as_str()
            .unwrap()
            .contains("configuration is invalid"),
        "{e}"
    );
    assert_eq!(a.mock.count(|e| e.method == Method::Post), 0);
    let v = a.result("forge.validate", json!({}));
    assert_eq!(v["ok"], false);
    assert_eq!(
        a.mock.count(|e| e.route().contains("/pulls")),
        1,
        "validate still probes"
    );
}

// ---------- pr.get ----------

#[test]
fn pr_get_by_number_url_and_branch() {
    let m = MockForge::new();
    m.state()
        .pulls
        .insert(5, merged(pull(5, "ab/x", "h0"), "m0"));
    m.state().pulls.insert(7, pull(7, "ab/x", "h1"));
    m.state()
        .pulls
        .insert(9, merged(pull(9, "ab/done", "h9"), "m9"));
    let mut a = adapter(m);
    let r = a.result("pr.get", json!({"pr_number": 7}));
    assert_eq!(r["pr"]["number"], 7);
    assert_eq!(r["pr"]["state"], "open");
    assert_eq!(r["pr"]["merge_commit_sha"], Value::Null);
    assert_eq!(r["pr"]["head_branch"], "ab/x");
    assert_eq!(r["pr"]["base_branch"], "main");
    assert_eq!(r["pr"]["mergeable"], true);

    let r = a.result(
        "pr.get",
        json!({"pr_url": "https://github.com/O/R/pull/7/files"}),
    );
    assert_eq!(r["pr"]["number"], 7);
    let e = a.error("pr.get", json!({"pr_url": "https://github.com/x/y/pull/7"}));
    assert_eq!(code(&e), -32002);
    assert!(
        e["message"]
            .as_str()
            .unwrap()
            .contains("another repository")
    );
    let e = a.error("pr.get", json!({"pr_url": "nope"}));
    assert_eq!(code(&e), -32002);
    let e = a.error("pr.get", json!({}));
    assert_eq!(code(&e), -32002);

    // Branch: the open PR is preferred over a merged one.
    a.mock.clear_log();
    let r = a.result("pr.get", json!({"branch": "ab/x"}));
    assert_eq!(r["pr"]["number"], 7);
    let list = &a.mock.log()[0];
    assert!(list.path.contains("state=all"), "{}", list.path);
    assert!(
        list.path.contains("head=o%3Aab%2Fx"),
        "encoded once: {}",
        list.path
    );
    // A merged-only branch is found via state=all.
    let r = a.result("pr.get", json!({"branch": "ab/done"}));
    assert_eq!(r["pr"]["state"], "merged");
    assert_eq!(r["pr"]["merge_commit_sha"], "m9");
    let r = a.result("pr.get", json!({"branch": "ab/none"}));
    assert_eq!(r["pr"], Value::Null);

    let r = a.result("pr.get", json!({"pr_number": 404}));
    assert_eq!(r["pr"], Value::Null);
    assert_eq!(r["diagnostics"].as_array().unwrap().len(), 1);
}

#[test]
fn pr_get_error_mapping_never_leaks_the_token() {
    let m = MockForge::new();
    m.inject(
        "/pulls/1",
        json_resp(401, json!({"message": "Bad credentials test-token"})),
    );
    m.inject(
        "/pulls/2",
        json_resp(403, json!({"message": "rate"}))
            .with_header("x-ratelimit-remaining", "0")
            .with_header("x-ratelimit-limit", "5000")
            .with_header(
                "x-ratelimit-reset",
                (std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs()
                    + 120)
                    .to_string(),
            ),
    );
    m.inject(
        "/pulls/3",
        json_resp(502, json!({"message": "bad gateway"})),
    );
    let mut a = adapter(m);
    let e = a.error("pr.get", json!({"pr_number": 1}));
    assert_eq!(code(&e), -32004);
    assert_no_secret_debug(&e, &["test-token"]);
    let e = a.error("pr.get", json!({"pr_number": 2}));
    assert_eq!(code(&e), -32005);
    let retry = e["data"]["retry_after_seconds"].as_u64().unwrap();
    assert!((100..=121).contains(&retry), "{retry}");
    // The client's cooldown now refuses locally.
    let e = a.error("pr.get", json!({"pr_number": 3}));
    assert_eq!(code(&e), -32005);
}

#[test]
fn pr_get_upstream_error() {
    let m = MockForge::new();
    m.inject(
        "/pulls/3",
        json_resp(502, json!({"message": "bad gateway"})),
    );
    let mut a = adapter(m);
    let e = a.error("pr.get", json!({"pr_number": 3}));
    assert_eq!(code(&e), -32006);
}

// ---------- pr.create ----------

fn create_params(head: &str, base: &str) -> Value {
    json!({"head": head, "base": base, "title": "Upgrade skills", "body": "Mechanical."})
}

fn rate_limited_403() -> ab_github::RawResponse {
    json_resp(403, json!({"message": "rate"}))
        .with_header("x-ratelimit-remaining", "0")
        .with_header("x-ratelimit-limit", "5000")
        .with_header(
            "x-ratelimit-reset",
            (std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
                + 120)
                .to_string(),
        )
}

#[test]
fn create_fresh_pr() {
    let mut a = adapter(MockForge::new());
    a.mock.clear_log();
    let r = a.result("pr.create", create_params("ab/x", "main"));
    assert_eq!(
        r,
        json!({"number": 1, "url": "https://github.com/o/r/pull/1", "head_sha": "sha-ab/x",
               "state": "open", "existing": false})
    );
    assert_eq!(mutations(&a.mock), vec!["POST /repos/o/r/pulls"]);
    assert_eq!(a.mock.log().len(), 1, "one API call on the fresh path");
    let post = a.mock.log().remove(0);
    assert_eq!(
        post.body.unwrap(),
        json!({"title": "Upgrade skills", "head": "ab/x", "base": "main",
               "body": "Mechanical.", "draft": false})
    );
}

#[test]
fn create_trims_head_base_and_title_but_not_body() {
    let mut a = adapter(MockForge::new());
    a.mock.clear_log();
    let r = a.result(
        "pr.create",
        json!({"head": " ab/x ", "base": "\tmain\n", "title": "  T  ", "body": "  keep  "}),
    );
    assert_eq!(r["existing"], false);
    let post = a.mock.log().remove(0);
    assert_eq!(
        post.body.unwrap(),
        json!({"title": "T", "head": "ab/x", "base": "main", "body": "  keep  ", "draft": false})
    );
}

#[test]
fn create_draft_pr() {
    let mut a = adapter(MockForge::new());
    a.mock.clear_log();
    let mut params = create_params("ab/x", "main");
    params["draft"] = json!(true);
    let r = a.result("pr.create", params);
    assert_eq!(r["state"], "draft");
    assert_eq!(r["existing"], false);
    let post = a.mock.log().remove(0);
    assert_eq!(post.body.unwrap()["draft"], true);
}

#[test]
fn create_reuses_existing_open_pr() {
    let m = MockForge::new();
    m.state().pulls.insert(7, pull(7, "ab/x", "seeded-sha"));
    // A closed PR for the same head is ignored by GitHub and by the re-query.
    let mut closed = pull(3, "ab/x", "old");
    closed["state"] = json!("closed");
    m.state().pulls.insert(3, closed);
    let mut a = adapter(m);
    a.mock.clear_log();
    let r = a.result("pr.create", create_params("ab/x", "main"));
    assert_eq!(
        r,
        json!({"number": 7, "url": "https://github.com/o/r/pull/7", "head_sha": "seeded-sha",
               "state": "open", "existing": true})
    );
    let log = a.mock.log();
    assert_eq!(log.len(), 2, "POST then one re-query: {log:?}");
    assert_eq!(log[0].method, Method::Post);
    assert_eq!(log[0].route(), "/repos/o/r/pulls");
    assert_eq!(log[1].method, Method::Get);
    assert_eq!(log[1].route(), "/repos/o/r/pulls");
    for part in ["state=open", "head=o%3Aab%2Fx", "base=main"] {
        assert!(log[1].path.contains(part), "{part}: {}", log[1].path);
    }
    // The existing PR is returned unchanged.
    assert_eq!(a.mock.state().pulls[&7]["title"], "PR 7");

    // The same head against a different base creates a new PR.
    let r = a.result("pr.create", create_params("ab/x", "release"));
    assert_eq!(r["existing"], false);
    assert_eq!(r["number"], 8);
    assert_eq!(a.mock.state().pulls[&8]["base"]["ref"], "release");

    // A repeat of the first request still reports #7.
    let r = a.result("pr.create", create_params("ab/x", "main"));
    assert_eq!(
        (r["number"].as_u64(), r["existing"].as_bool()),
        (Some(7), Some(true))
    );
}

#[test]
fn create_422_without_existing_pr_is_invalid_input() {
    let m = MockForge::new();
    m.inject(
        "/pulls",
        json_resp(
            422,
            json!({"message": "Validation Failed", "errors": [{"resource": "PullRequest",
                   "code": "custom", "message": "No commits between main and ab/x"}]}),
        ),
    );
    let mut a = adapter(m);
    a.mock.clear_log();
    let e = a.error("pr.create", create_params("ab/x", "main"));
    assert_eq!(code(&e), -32002);
    let msg = e["message"].as_str().unwrap();
    assert!(
        msg.contains("GitHub refused to create the pull request: Validation Failed")
            && msg.contains("No commits between main and ab/x"),
        "{msg}"
    );
    assert_eq!(a.mock.log().len(), 2, "POST + re-query");
}

#[test]
fn create_error_mapping() {
    // Each case on a fresh adapter so a rate-limit cooldown never short-circuits another.
    let run = |resps: Vec<ab_github::RawResponse>| -> (Value, Adapter) {
        let m = MockForge::new();
        for r in resps {
            m.inject("/pulls", r);
        }
        let mut a = adapter(m);
        let e = a.error("pr.create", create_params("ab/x", "main"));
        (e, a)
    };
    let (e, _) = run(vec![json_resp(
        401,
        json!({"message": "Bad credentials test-token"}),
    )]);
    assert_eq!(code(&e), -32004);
    assert_no_secret_debug(&e, &["test-token"]);

    let (e, _) = run(vec![json_resp(
        403,
        json!({"message": "Resource not accessible"}),
    )]);
    assert_eq!(code(&e), -32004);

    let (e, a) = run(vec![rate_limited_403()]);
    assert_eq!(code(&e), -32005);
    let retry = e["data"]["retry_after_seconds"].as_u64().unwrap();
    assert!((100..=121).contains(&retry), "{retry}");
    assert_eq!(a.mock.log().len(), 1, "a rate limit is never re-queried");

    let (e, _) = run(vec![json_resp(404, json!({"message": "Not Found"}))]);
    assert_eq!(code(&e), -32001);

    let (e, _) = run(vec![json_resp(502, json!({"message": "bad gateway"}))]);
    assert_eq!(code(&e), -32006);

    // A 422 whose re-query fails maps the re-query error.
    let (e, _) = run(vec![
        json_resp(422, json!({"message": "Validation Failed"})),
        json_resp(502, json!({"message": "bad gateway"})),
    ]);
    assert_eq!(code(&e), -32006);
    // A 422 whose re-query is not a list is a decode failure, not invalid input.
    let (e, _) = run(vec![
        json_resp(422, json!({"message": "Validation Failed"})),
        json_resp(200, json!({"not": "a list"})),
    ]);
    assert_eq!(code(&e), -32006, "{e}");
    // A 2xx create response that is not a pull request is a decode failure.
    let (e, _) = run(vec![json_resp(201, json!({"weird": true}))]);
    assert_eq!(code(&e), -32006, "{e}");
}

#[test]
fn create_input_validation() {
    let mut a = adapter(MockForge::new());
    a.mock.clear_log();
    for (params, needle) in [
        (create_params(" ", "main"), "head"),
        (create_params("ab/x", ""), "base"),
        (
            json!({"head": "ab/x", "base": "main", "title": "  "}),
            "title",
        ),
        (json!({"base": "main", "title": "t"}), "head"),
        (create_params("o:ab/x", "main"), "fork heads"),
    ] {
        let e = a.error("pr.create", params.clone());
        assert_eq!(code(&e), -32002, "{params}");
        assert!(e["message"].as_str().unwrap().contains(needle), "{e}");
    }
    assert!(a.mock.log().is_empty(), "no API calls: {:?}", a.mock.log());
}

// ---------- pr.merge ----------

fn merge_params(head: &str) -> Value {
    json!({"pr_number": 1, "head_sha": head})
}

fn mutations(m: &MockForge) -> Vec<String> {
    m.log()
        .iter()
        .filter(|e| e.method != Method::Get)
        .map(|e| format!("{} {}", e.method, e.route()))
        .collect()
}

#[test]
fn merge_happy_path_with_auto_method_and_branch_delete() {
    let m = MockForge::new();
    m.state().pulls.insert(1, pull(1, "ab/x", "h1"));
    m.state().repo["allow_squash_merge"] = json!(false);
    let mut a = adapter(m);
    let r = a.result("pr.merge", merge_params("h1"));
    assert_eq!(r["status"], "merged");
    assert_eq!(r["merge_commit_sha"], "merge-sha-1");
    let put = a
        .mock
        .log()
        .into_iter()
        .find(|e| e.method == Method::Put)
        .unwrap();
    assert_eq!(
        put.body.unwrap(),
        json!({"sha": "h1", "merge_method": "merge"})
    );
    assert_eq!(a.mock.state().deleted_refs, vec!["ab/x"]);
    assert_eq!(
        mutations(&a.mock),
        vec![
            "PUT /repos/o/r/pulls/1/merge",
            "DELETE /repos/o/r/git/refs/heads/ab/x"
        ]
    );
}

#[test]
fn auto_method_matrix_and_explicit_method() {
    for (flags, want) in [
        ((true, true, true), Some("squash")),
        ((false, true, true), Some("merge")),
        ((false, false, true), Some("rebase")),
        ((false, false, false), None),
    ] {
        let m = MockForge::new();
        m.state().pulls.insert(1, pull(1, "ab/x", "h1"));
        m.state().repo["allow_squash_merge"] = json!(flags.0);
        m.state().repo["allow_merge_commit"] = json!(flags.1);
        m.state().repo["allow_rebase_merge"] = json!(flags.2);
        let mut a = adapter(m);
        let r = a.call("pr.merge", merge_params("h1"));
        match want {
            Some(method) => {
                let put = a
                    .mock
                    .log()
                    .into_iter()
                    .find(|e| e.method == Method::Put)
                    .unwrap();
                assert_eq!(put.body.unwrap()["merge_method"], method);
            }
            None => assert_eq!(r["error"]["code"], -32008, "{r}"),
        }
    }
    // Fields absent → merge + a diagnostic.
    let m = MockForge::new();
    m.state().pulls.insert(1, pull(1, "ab/x", "h1"));
    m.state().repo = json!({"full_name": "o/r"});
    let mut a = adapter(m);
    let r = a.result("pr.merge", merge_params("h1"));
    assert_eq!(r["diagnostics"].as_array().unwrap().len(), 1);
    // An explicit method skips the repo GET; an invalid one is -32002.
    let m = MockForge::new();
    m.state().pulls.insert(1, pull(1, "ab/x", "h1"));
    let mut a = adapter(m);
    a.result(
        "pr.merge",
        json!({"pr_number": 1, "head_sha": "h1", "method": "rebase", "delete_branch": false}),
    );
    assert_eq!(a.mock.count(|e| e.route() == BASE), 0);
    assert!(a.mock.state().deleted_refs.is_empty());
    let e = a.error(
        "pr.merge",
        json!({"pr_number": 1, "head_sha": "h1", "method": "octopus"}),
    );
    assert_eq!(code(&e), -32002);
    let e = a.error("pr.merge", json!({"pr_number": 1, "head_sha": " "}));
    assert_eq!(code(&e), -32002);
    let e = a.error("pr.merge", json!({"head_sha": "h1"}));
    assert_eq!(code(&e), -32002);
}

#[test]
fn sha_mismatch_on_precheck_and_put_409() {
    let m = MockForge::new();
    m.state().pulls.insert(1, pull(1, "ab/x", "remote"));
    let mut a = adapter(m);
    let e = a.error("pr.merge", merge_params("local"));
    assert_eq!(code(&e), -32007);
    assert_eq!(e["data"]["remote_head_sha"], "remote");
    assert!(mutations(&a.mock).is_empty());

    // PUT 409 after a matching pre-check: re-GET shows the moved head.
    let m = MockForge::new();
    m.state().pulls.insert(1, pull(1, "ab/x", "h1"));
    m.state().merge_queue.push_back(json_resp(
        409,
        json!({"message": "Head branch was modified"}),
    ));
    m.inject("/pulls/1", json_resp(200, pull(1, "ab/x", "h1")));
    m.inject("/pulls/1", json_resp(200, pull(1, "ab/x", "h2")));
    let mut a = adapter(m);
    let e = a.error(
        "pr.merge",
        json!({"pr_number": 1, "head_sha": "h1", "method": "squash", "auto_merge": true}),
    );
    assert_eq!(code(&e), -32007);
    assert_eq!(e["data"]["remote_head_sha"], "h2");
    assert_eq!(
        mutations(&a.mock),
        vec!["PUT /repos/o/r/pulls/1/merge"],
        "no GraphQL"
    );
}

#[test]
fn not_mergeable_paths() {
    // 405 + auto_merge=false.
    let m = MockForge::new();
    m.state().pulls.insert(1, pull(1, "ab/x", "h1"));
    m.state().merge_queue.push_back(json_resp(
        405,
        json!({"message": "Required status check is expected"}),
    ));
    let mut a = adapter(m);
    let e = a.error(
        "pr.merge",
        json!({"pr_number": 1, "head_sha": "h1", "method": "squash"}),
    );
    assert_eq!(code(&e), -32008);
    assert!(
        e["message"]
            .as_str()
            .unwrap()
            .contains("Required status check")
    );
    // Draft and conflict: no PUT, no GraphQL.
    for (field, value) in [("draft", json!(true)), ("mergeable", json!(false))] {
        let m = MockForge::new();
        let mut p = pull(1, "ab/x", "h1");
        p[field] = value;
        m.state().pulls.insert(1, p);
        let mut a = adapter(m);
        let e = a.error(
            "pr.merge",
            json!({"pr_number": 1, "head_sha": "h1", "auto_merge": true}),
        );
        assert_eq!(code(&e), -32008, "{field}");
        assert!(mutations(&a.mock).is_empty(), "{field}");
    }
    // 422 with an unmerged re-GET.
    let m = MockForge::new();
    m.state().pulls.insert(1, pull(1, "ab/x", "h1"));
    m.state().merge_queue.push_back(json_resp(
        422,
        json!({"message": "Merge commits are not allowed"}),
    ));
    let mut a = adapter(m);
    let e = a.error(
        "pr.merge",
        json!({"pr_number": 1, "head_sha": "h1", "method": "merge"}),
    );
    assert_eq!(code(&e), -32008);
    // GraphQL error with an unmerged re-GET.
    let m = MockForge::new();
    m.state().pulls.insert(1, pull(1, "ab/x", "h1"));
    m.state()
        .merge_queue
        .push_back(json_resp(405, json!({"message": "protected"})));
    m.state().graphql_queue.push_back(json_resp(
        200,
        json!({"errors": [{"message": "Auto merge is not allowed"}]}),
    ));
    let mut a = adapter(m);
    let e = a.error(
        "pr.merge",
        json!({"pr_number": 1, "head_sha": "h1", "method": "merge", "auto_merge": true}),
    );
    assert_eq!(code(&e), -32008);
    assert!(
        e["message"]
            .as_str()
            .unwrap()
            .contains("Auto merge is not allowed")
    );
    // Closed.
    let m = MockForge::new();
    let mut p = pull(1, "ab/x", "h1");
    p["state"] = json!("closed");
    m.state().pulls.insert(1, p);
    let mut a = adapter(m);
    assert_eq!(code(&a.error("pr.merge", merge_params("h1"))), -32008);
    // Unknown PR.
    let mut a = adapter(MockForge::new());
    assert_eq!(code(&a.error("pr.merge", merge_params("h1"))), -32001);
}

#[test]
fn queued_via_graphql_auto_merge() {
    let m = MockForge::new();
    m.state().pulls.insert(1, pull(1, "ab/x", "h1"));
    m.state()
        .merge_queue
        .push_back(json_resp(405, json!({"message": "merge queue required"})));
    let mut a = adapter(m);
    let r = a.result(
        "pr.merge",
        json!({"pr_number": 1, "head_sha": "h1", "method": "squash", "auto_merge": true}),
    );
    assert_eq!(r["status"], "queued");
    let gql: Vec<_> = a
        .mock
        .log()
        .into_iter()
        .filter(|e| e.route() == "/graphql")
        .collect();
    assert_eq!(gql.len(), 1);
    let vars = &gql[0].body.as_ref().unwrap()["variables"];
    assert_eq!(
        vars,
        &json!({"id": "PR_node_1", "oid": "h1", "m": "SQUASH"})
    );
    assert!(
        gql[0].body.as_ref().unwrap()["query"]
            .as_str()
            .unwrap()
            .contains("expectedHeadOid")
    );
    assert!(
        a.mock.state().deleted_refs.is_empty(),
        "queued never deletes"
    );
}

/// Merged-first reconciliation on every re-fetch: the remote merged at head
/// `X` ≠ the verified head → `already_merged` + diagnostic, nothing further.
#[test]
fn merged_first_on_every_path() {
    let merged_at_other = || merged(pull(1, "ab/x", "other"), "m-ext");
    let merged_same = || merged(pull(1, "ab/x", "h1"), "m-ext");
    for differing in [true, false] {
        let landed = if differing {
            merged_at_other()
        } else {
            merged_same()
        };
        let check = |a: &mut Adapter, label: &str, expect_mutations: Vec<&str>| {
            let r = a.result(
                "pr.merge",
                json!({"pr_number": 1, "head_sha": "h1", "method": "squash", "auto_merge": true}),
            );
            assert_eq!(r["status"], "already_merged", "{label}: {r}");
            assert_eq!(r["head_sha"], if differing { "other" } else { "h1" });
            assert_eq!(r["merge_commit_sha"], "m-ext", "{label}");
            let diags = r["diagnostics"].as_array().unwrap();
            if differing {
                assert_eq!(diags.len(), 1, "{label}: {r}");
                assert!(
                    diags[0]
                        .as_str()
                        .unwrap()
                        .contains("differs from the verified head h1")
                );
                assert!(r["message"].is_string());
            } else {
                assert!(diags.is_empty(), "{label}: {r}");
            }
            assert_eq!(mutations(&a.mock), expect_mutations, "{label}");
            assert!(a.mock.state().deleted_refs.is_empty(), "{label}");
        };
        // (a) pre-check.
        let m = MockForge::new();
        m.state().pulls.insert(1, landed.clone());
        let mut a = adapter(m);
        check(&mut a, "pre-check", vec![]);
        // (b) 409, (c) 405, (d) 422 → re-GET merged.
        for status in [409u16, 405, 422] {
            let m = MockForge::new();
            m.state().pulls.insert(1, landed.clone());
            m.inject("/pulls/1", json_resp(200, pull(1, "ab/x", "h1")));
            m.state()
                .merge_queue
                .push_back(json_resp(status, json!({"message": "refused"})));
            let mut a = adapter(m);
            check(
                &mut a,
                &format!("PUT {status}"),
                vec!["PUT /repos/o/r/pulls/1/merge"],
            );
        }
        // (e) 405 → GraphQL error → re-GET merged.
        let m = MockForge::new();
        m.state().pulls.insert(1, landed.clone());
        m.inject("/pulls/1", json_resp(200, pull(1, "ab/x", "h1")));
        m.inject("/pulls/1", json_resp(200, pull(1, "ab/x", "h1")));
        m.state()
            .merge_queue
            .push_back(json_resp(405, json!({"message": "gated"})));
        m.state().graphql_queue.push_back(json_resp(
            200,
            json!({"errors": [{"message": "Pull request is in clean status"}]}),
        ));
        let mut a = adapter(m);
        check(
            &mut a,
            "graphql error",
            vec!["PUT /repos/o/r/pulls/1/merge", "POST /graphql"],
        );
    }
}

/// Pins [`MAX_PR_MERGE_API_CALLS`] to the real longest `pr.merge` path, so adding a GitHub call
/// to it fails here and forces the host's `PR_MERGE_TIMEOUT` budget to be revisited.
#[test]
fn pr_merge_longest_path_stays_within_api_call_budget() {
    use ab_forge_github::pr::MAX_PR_MERGE_API_CALLS;
    let api_calls = |m: &MockForge| m.log().len() as u32;

    // Longest: method `auto` (fresh adapter, so repository metadata is not cached) → PUT 405 →
    // GraphQL error → re-fetch. With no 401 injected, every log entry is one API call.
    let m = MockForge::new();
    m.state().pulls.insert(1, pull(1, "ab/x", "h1"));
    m.state()
        .merge_queue
        .push_back(json_resp(405, json!({"message": "gated"})));
    m.state().graphql_queue.push_back(json_resp(
        200,
        json!({"errors": [{"message": "Pull request is in clean status"}]}),
    ));
    let mut a = adapter(m);
    a.mock.clear_log();
    let e = a.error(
        "pr.merge",
        json!({"pr_number": 1, "head_sha": "h1", "method": "auto", "auto_merge": true,
               "delete_branch": true}),
    );
    assert_eq!(code(&e), -32008, "{e}");
    let routes: Vec<String> = a
        .mock
        .log()
        .iter()
        .map(|e| format!("{} {}", e.method, e.route()))
        .collect();
    assert_eq!(
        routes,
        vec![
            "GET /repos/o/r/pulls/1",
            "GET /repos/o/r",
            "PUT /repos/o/r/pulls/1/merge",
            "GET /repos/o/r/pulls/1",
            "POST /graphql",
            "GET /repos/o/r/pulls/1",
        ]
    );
    assert_eq!(api_calls(&a.mock), MAX_PR_MERGE_API_CALLS);

    // 200 + delete (same-repository head, so the DELETE is really sent).
    let m = MockForge::new();
    m.state().pulls.insert(1, pull(1, "ab/x", "h1"));
    let mut a = adapter(m);
    a.mock.clear_log();
    let r = a.result(
        "pr.merge",
        json!({"pr_number": 1, "head_sha": "h1", "method": "auto", "delete_branch": true}),
    );
    assert_eq!(r["status"], "merged", "{r}");
    assert!(
        mutations(&a.mock).contains(&"DELETE /repos/o/r/git/refs/heads/ab/x".to_owned()),
        "{:?}",
        mutations(&a.mock)
    );
    assert_eq!(api_calls(&a.mock), 4);
    assert!(api_calls(&a.mock) <= MAX_PR_MERGE_API_CALLS);
}

#[test]
fn refetch_failure_maps_upstream() {
    let m = MockForge::new();
    m.state().pulls.insert(1, pull(1, "ab/x", "h1"));
    m.state()
        .merge_queue
        .push_back(json_resp(409, json!({"message": "conflict"})));
    m.inject("/pulls/1", json_resp(200, pull(1, "ab/x", "h1")));
    m.inject("/pulls/1", json_resp(500, json!({"message": "boom"})));
    let mut a = adapter(m);
    let e = a.error(
        "pr.merge",
        json!({"pr_number": 1, "head_sha": "h1", "method": "merge"}),
    );
    assert_eq!(code(&e), -32006);
}

#[test]
fn branch_delete_edge_cases() {
    let run = |setup: &dyn Fn(&MockForge)| -> (Value, Adapter) {
        let m = MockForge::new();
        m.state().pulls.insert(1, pull(1, "ab/x/y", "h1"));
        setup(&m);
        let mut a = adapter(m);
        let r = a.result(
            "pr.merge",
            json!({"pr_number": 1, "head_sha": "h1", "method": "merge"}),
        );
        (r, a)
    };
    let (r, a) = run(&|_| {});
    assert_eq!(r["diagnostics"], json!([]));
    assert_eq!(a.mock.state().deleted_refs, vec!["ab/x/y"]);
    assert!(mutations(&a.mock).contains(&"DELETE /repos/o/r/git/refs/heads/ab/x/y".to_owned()));
    for status in [404u16, 422] {
        let (r, _) = run(&|m| {
            m.state()
                .delete_queue
                .push_back(json_resp(status, json!({"message": "gone"})))
        });
        assert_eq!(r["status"], "merged");
        assert_eq!(r["diagnostics"], json!([]), "{status} ignored");
    }
    let (r, _) = run(&|m| {
        m.state()
            .delete_queue
            .push_back(json_resp(500, json!({"message": "boom"})))
    });
    assert_eq!(r["status"], "merged");
    assert_eq!(r["diagnostics"].as_array().unwrap().len(), 1);
    // Fork PR → skipped with a diagnostic.
    let (r, a) = run(&|m| {
        m.state().pulls.get_mut(&1).unwrap()["head"]["repo"] = json!({"full_name": "fork/r"});
    });
    assert_eq!(r["diagnostics"].as_array().unwrap().len(), 1);
    assert!(a.mock.state().deleted_refs.is_empty());
    assert!(!mutations(&a.mock).iter().any(|m| m.starts_with("DELETE")));
}

// ---------- forge.validate ----------

fn validate_with(
    mock: MockForge,
    policy: &str,
    path: Option<&std::path::Path>,
    token: bool,
) -> Value {
    let mut opts = Opts {
        config: json!({"merge_policy": policy, "adapter": {"repo": "o/r", "auto_merge": true}}),
        ..Opts::default()
    };
    if !token {
        opts.env.remove("GITHUB_TOKEN");
    }
    if let Some(p) = path {
        opts.env.insert("PATH".into(), p.display().to_string());
    }
    let mut a = Adapter::start(mock, opts);
    a.result("forge.validate", json!({}))
}

fn gh_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let gh = dir.path().join("gh");
    std::fs::write(&gh, "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    dir
}

#[test]
fn validate_happy_and_missing_gh() {
    let dir = gh_dir();
    let r = validate_with(MockForge::new(), "director", Some(dir.path()), true);
    assert_eq!(r, json!({"ok": true, "errors": [], "warnings": []}));

    let empty = tempfile::tempdir().unwrap();
    // A non-executable `gh` does not count.
    std::fs::write(empty.path().join("gh"), "x").unwrap();
    let r = validate_with(MockForge::new(), "director", Some(empty.path()), true);
    assert_eq!(r["ok"], true, "missing gh is only a warning");
    assert_eq!(r["warnings"].as_array().unwrap().len(), 1);
    assert!(
        r["warnings"][0]
            .as_str()
            .unwrap()
            .contains("`gh` CLI not found on PATH")
    );
}

#[test]
fn validate_permissions_and_failures() {
    let dir = gh_dir();
    let p = Some(dir.path());
    let no_push = || {
        let m = MockForge::new();
        m.state().repo["permissions"]["push"] = json!(false);
        m
    };
    let r = validate_with(no_push(), "director", p, true);
    assert_eq!(r["ok"], false);
    assert!(
        r["errors"][0]
            .as_str()
            .unwrap()
            .contains("push/write permission")
    );
    let r = validate_with(no_push(), "human", p, true);
    assert_eq!(r["ok"], true);
    assert!(
        r["warnings"][0]
            .as_str()
            .unwrap()
            .contains("push/write permission")
    );

    let m = MockForge::new();
    m.inject(
        "/repos/o/r",
        json_resp(401, json!({"message": "Bad credentials"})),
    );
    let r = validate_with(m, "director", p, true);
    assert!(
        r["errors"][0]
            .as_str()
            .unwrap()
            .contains("invalid or expired"),
        "{r}"
    );

    let m = MockForge::new();
    m.state().repo = Value::Null;
    m.inject(
        "/repos/o/r",
        json_resp(404, json!({"message": "Not Found"})),
    );
    let r = validate_with(m, "director", p, true);
    assert!(
        r["errors"][0]
            .as_str()
            .unwrap()
            .contains("not found or not accessible"),
        "{r}"
    );

    let m = MockForge::new();
    m.inject(
        "/pulls",
        json_resp(
            403,
            json!({"message": "Resource not accessible by integration"}),
        ),
    );
    let r = validate_with(m, "director", p, true);
    assert!(
        r["errors"][0]
            .as_str()
            .unwrap()
            .contains("Pull requests: read"),
        "{r}"
    );

    let m = MockForge::new();
    m.inject(
        "/check-runs",
        json_resp(
            403,
            json!({"message": "Resource not accessible by integration"}),
        ),
    );
    let r = validate_with(m, "director", p, true);
    assert!(
        r["errors"][0].as_str().unwrap().contains("Checks: read"),
        "{r}"
    );

    let r = validate_with(MockForge::new(), "director", p, false);
    assert!(
        r["errors"][0]
            .as_str()
            .unwrap()
            .contains("GITHUB_TOKEN / GH_TOKEN"),
        "{r}"
    );

    let m = MockForge::new();
    m.state().repo["allow_auto_merge"] = json!(false);
    let r = validate_with(m, "director", p, true);
    assert_eq!(r["ok"], true);
    assert!(
        r["warnings"][0]
            .as_str()
            .unwrap()
            .contains("auto-merge is disabled"),
        "{r}"
    );
}

#[test]
fn mechanical_status_is_opt_in_paginated_and_skips_terminal_prs() {
    let m = MockForge::new();
    let mut live = pull(7, "ab/upgrade", "abc");
    live["auto_merge"] = json!({"enabled_by":{}});
    m.state().pulls.insert(7, live);
    m.state()
        .pulls
        .insert(8, merged(pull(8, "done", "def"), "merged"));
    let mut a = adapter(m);
    let params = json!({"pr_number":7,"include_merge_status":true});
    let r = a.result("pr.get", params.clone());
    assert_eq!(
        r["merge_status"],
        json!({"head_sha":"abc","ci":"none","human_changes_requested":false,"auto_merge_enabled":true})
    );
    a.mock.state().checks.insert(
        "abc".into(),
        vec![
            vec![json!({"id":1,"name":"build","status":"completed","conclusion":"success"})],
            vec![json!({"id":2,"name":"lint","status":"completed","conclusion":"failure"})],
        ],
    );
    a.mock.state().list_page_size = Some(1);
    a.mock.state().reviews.insert(
        7,
        vec![
            json!({"state":"CHANGES_REQUESTED","user":{"login":"reviewer"}}),
            json!({"state":"COMMENTED","user":{"login":"reviewer"}}),
        ],
    );
    let r = a.result("pr.get", params.clone());
    assert_eq!(r["merge_status"]["ci"], "failed");
    assert_eq!(r["merge_status"]["human_changes_requested"], true);
    a.mock
        .inject("/reviews", json_resp(502, json!({"message":"unavailable"})));
    assert_eq!(code(&a.error("pr.get", params)), -32006);
    a.mock.clear_log();
    let r = a.result("pr.get", json!({"pr_number":8,"include_merge_status":true}));
    assert!(r["merge_status"].is_null());
    assert_eq!(a.mock.log().len(), 1);
}

#[test]
fn matching_sha_does_not_authorize_a_different_source_or_target() {
    let m = MockForge::new();
    m.state().pulls.insert(1, pull(1, "ab/x", "h1"));
    let mut a = adapter(m);
    for field in ["expected_head_branch", "expected_base_branch"] {
        let mut params = merge_params("h1");
        params[field] = json!("foreign");
        let r = a.call("pr.merge", params);
        assert!(r["error"].is_object(), "{r}");
    }
    assert!(mutations(&a.mock).is_empty());
}
