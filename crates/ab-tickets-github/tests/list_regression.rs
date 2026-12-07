//! `ticket.list` regression: every status/`include_closed` variant over a
//! repository exercising each read-path outcome must produce exactly the
//! recorded tickets and diagnostic strings (recorded from the implementation
//! before the shared watch/list projection). Regenerate deliberately with
//! `AB_LIST_GOLDEN_WRITE=1`.

mod support;

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use ab_github::EnvSource;
use ab_github::testing::{FakeCommandRunner, ManualClock};
use ab_tickets_github::{Deps, Session};
use serde_json::{Value, json};
use support::mock_github::{Ev, MockRepo, fake_transport, local, shared};

fn session(mock: MockRepo) -> Session {
    let mock = shared(mock);
    let env: HashMap<String, String> =
        HashMap::from([("GITHUB_TOKEN".to_string(), "test-token".to_string())]);
    let env: Arc<dyn EnvSource> = Arc::new(env);
    let runner = Arc::new(FakeCommandRunner::new());
    runner.push_error(io::ErrorKind::NotFound, "no gh");
    Session::new(Deps {
        env,
        runner,
        clock: Arc::new(ManualClock::at_epoch_secs(1_700_000_000)),
        transport: fake_transport(mock),
        on_fatal: Arc::new(|_| {}),
    })
}

fn call(s: &mut Session, id: i64, method: &str, params: Value) -> Value {
    let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
    let out = s.handle_line(line.to_string().as_bytes()).unwrap();
    serde_json::from_str(&out).unwrap()
}

fn repo() -> MockRepo {
    let mut m = MockRepo::new();
    m.add_open("triage", &[]); // 1
    let assigned = m.add_open("ready assigned", &["autobuild:ready", "groomed"]); // 2
    m.assign(assigned, &["octocat"]);
    m.add_open("ready unassigned", &["autobuild:ready", "groomed"]); // 3
    m.add_open("conflict", &["autobuild:ready", "autobuild:icebox"]); // 4
    m.add_issue_with(
        "undecidable",
        "open",
        Some("reopened"),
        &["autobuild:ready"],
        vec![],
    ); // 5
    m.add_closed("done", Some("completed"), &[]); // 6
    m.add_closed("dropped", Some("not_planned"), &[]); // 7
    m.add_closed("weird", Some("mystery"), &[]); // 8
    m.add_pr("a pr"); // 9
    let flaky = m.add_open("flaky relations", &["autobuild:ready", "groomed"]); // 10
    m.add_blocker_edge(flaky, local(1));
    // A blocker hidden from the token keeps the inline GraphQL connection
    // incomplete, so the REST read (and its failure) still decides.
    m.null_blocker_nodes.push((flaky, local(1)));
    m.force(
        "GET",
        &format!("/repos/octo/widgets/issues/{flaky}/dependencies/blocked_by"),
        0,
        503,
    );
    m.add_issue_with(
        "stale",
        "open",
        Some("reopened"),
        &["autobuild:in-progress"],
        vec![Ev::Labeled("autobuild:in-progress".into()), Ev::Reopened],
    ); // 11, healed to triage
    let blocked = m.add_open("blocked icebox", &["autobuild:icebox"]); // 12
    m.add_blocker_edge(blocked, local(6));
    m
}

#[test]
fn list_variants_match_the_recorded_output() {
    let mut s = session(repo());
    let init = json!({
        "protocol_version": 1,
        "repo_root": "/nonexistent/repo",
        "base_branch": "main",
        "config": {
            "ready_assignee": "octocat",
            "ready_labels": ["groomed"],
            "adapter": {"repo": "octo/widgets"},
        },
    });
    assert!(call(&mut s, 1, "initialize", init).get("error").is_none());
    let mut got = serde_json::Map::new();
    for (i, (name, params)) in [
        ("default", json!({})),
        ("include_closed", json!({"include_closed": true})),
        ("ready", json!({"status": "ready"})),
        ("triage", json!({"status": "triage"})),
        ("icebox", json!({"status": "icebox"})),
        ("done", json!({"status": "done"})),
        ("closed", json!({"status": "closed"})),
        (
            "done_include_closed",
            json!({"status": "done", "include_closed": true}),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let resp = call(&mut s, 2 + i as i64, "ticket.list", params);
        got.insert(name.into(), resp["result"].clone());
    }
    let got = Value::Object(got);
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/list_golden.json");
    if std::env::var_os("AB_LIST_GOLDEN_WRITE").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_string_pretty(&got).unwrap() + "\n").unwrap();
    }
    let want: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(got, want, "{}", serde_json::to_string_pretty(&got).unwrap());
}
