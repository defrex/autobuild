//! `ticket.validate` warns when open in-scope issues carry Autobuild 1.x
//! labels (`autobuild:aborted`, `autobuild-link:<id>`, …) that 2.0 never
//! reads: one bounded `GET /labels` listing, then a few `per_page=1`
//! searches. 1.x's `autobuild:doing` has its own warning (see
//! `managed_labels.rs`) and is never part of this scan.

mod support;

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, MutexGuard};

use ab_github::EnvSource;
use ab_github::testing::{FakeCommandRunner, ManualClock};
use ab_tickets_github::{Deps, Session};
use serde_json::{Value, json};
use support::mock_github::{MockRepo, Shared, fake_transport, lock, shared};

const TAIL: &str = "; 2.0 reads only [tickets.github].state_labels (`autobuild:ready`, `autobuild:icebox`, `autobuild:in-progress`); relabel those issues or map state_labels to them (see the ab-guide skill's references/migrate-1x.md)";

struct T {
    session: Session,
    mock: Shared,
    next_id: i64,
}

fn harness(mock: MockRepo, mut config: Value) -> T {
    let mock = shared(mock);
    let env: HashMap<String, String> =
        HashMap::from([("GITHUB_TOKEN".to_string(), "test-token".to_string())]);
    let env: Arc<dyn EnvSource> = Arc::new(env);
    let runner = Arc::new(FakeCommandRunner::new());
    runner.push_error(io::ErrorKind::NotFound, "no gh");
    let deps = Deps {
        env,
        runner,
        clock: Arc::new(ManualClock::at_epoch_secs(1_700_000_000)),
        transport: fake_transport(mock.clone()),
        on_fatal: Arc::new(|_| {}),
    };
    let adapter = config.get("adapter").cloned().unwrap_or_else(|| json!({}));
    config["adapter"] = adapter;
    config["adapter"]["repo"] = json!("octo/widgets");
    let mut t = T {
        session: Session::new(deps),
        mock,
        next_id: 1,
    };
    t.call(
        "initialize",
        json!({
            "protocol_version": 1,
            "repo_root": "/nonexistent/repo",
            "base_branch": "main",
            "config": config,
        }),
    );
    t
}

impl T {
    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let out = self
            .session
            .handle_line(line.to_string().as_bytes())
            .unwrap();
        serde_json::from_str(&out).unwrap()
    }

    fn validate(&mut self) -> (bool, Vec<String>, Vec<String>) {
        let r = self.call("ticket.validate", json!({}));
        let v = &r["result"];
        (
            v["ok"].as_bool().unwrap(),
            serde_json::from_value(v["errors"].clone()).unwrap(),
            serde_json::from_value(v["warnings"].clone()).unwrap(),
        )
    }

    fn mock(&self) -> MutexGuard<'_, MockRepo> {
        lock(&self.mock)
    }

    /// `GET /labels` listing pages requested.
    fn label_lists(&self) -> usize {
        self.mock()
            .requests("GET", "/repos/octo/widgets/labels")
            .iter()
            .filter(|l| l.path == "/repos/octo/widgets/labels")
            .count()
    }

    fn searches(&self) -> Vec<(String, u32)> {
        self.mock().search_requests()
    }
}

fn legacy(warnings: &[String]) -> Vec<&String> {
    warnings
        .iter()
        .filter(|w| w.contains("Autobuild 1.x labels"))
        .collect()
}

/// A repository whose managed labels all exist (no unrelated warnings).
fn repo() -> MockRepo {
    let mut m = MockRepo::new();
    m.seed_managed_labels();
    m
}

#[test]
fn open_issue_with_a_1x_state_label_warns_naming_it() {
    let mut m = repo();
    m.add_open("a", &["autobuild:aborted"]);
    let mut t = harness(m, json!({}));
    let (ok, errors, warnings) = t.validate();
    assert!(ok, "{errors:?}");
    assert_eq!(
        warnings,
        vec![format!(
            "1 open in-scope issue(s) on octo/widgets carry Autobuild 1.x labels (`autobuild:aborted`){TAIL}"
        )]
    );
    assert_eq!(t.label_lists(), 1);
    assert_eq!(
        t.searches(),
        vec![(
            "repo:octo/widgets is:issue is:open label:\"autobuild:aborted\"".to_string(),
            1
        )]
    );
}

#[test]
fn link_labels_are_detected_after_state_style_labels() {
    let mut m = repo();
    m.add_open("a", &["autobuild-link:abc"]);
    m.add_open("b", &["Autobuild:Aborted", "bug"]);
    m.add_open("c", &["bug"]);
    let mut t = harness(m, json!({}));
    let (ok, _, warnings) = t.validate();
    assert!(ok);
    assert_eq!(
        warnings,
        vec![format!(
            "2 open in-scope issue(s) on octo/widgets carry Autobuild 1.x labels (`Autobuild:Aborted`, `autobuild-link:abc`){TAIL}"
        )]
    );
    assert_eq!(
        t.searches()[0].0,
        "repo:octo/widgets is:issue is:open label:\"Autobuild:Aborted\",\"autobuild-link:abc\""
    );
}

#[test]
fn configured_state_labels_are_not_legacy() {
    let mut m = MockRepo::new();
    m.create_labels(&["autobuild:ready", "autobuild:icebox"]);
    m.create_labels(&["priority:urgent", "priority:high", "priority:low", "node"]);
    m.add_open("a", &["autobuild:aborted"]);
    let mut t = harness(
        m,
        json!({"adapter": {"state_labels": {"in_progress": "aborted"}}}),
    );
    let (ok, errors, warnings) = t.validate();
    assert!(ok, "{errors:?}");
    assert_eq!(warnings, Vec::<String>::new());
    assert_eq!(t.label_lists(), 1);
    assert!(t.searches().is_empty(), "{:?}", t.searches());
}

#[test]
fn custom_state_labels_appear_in_the_warning() {
    let mut m = repo();
    m.create_labels(&["autobuild:doing"]);
    // Default in-progress is now a legacy label.
    m.add_open("a", &["autobuild:in-progress"]);
    let mut t = harness(
        m,
        json!({"adapter": {"state_labels": {"in_progress": "doing"}}}),
    );
    let (_, _, warnings) = t.validate();
    let w = legacy(&warnings);
    assert_eq!(w.len(), 1, "{warnings:?}");
    assert!(
        w[0].contains("(`autobuild:in-progress`); 2.0 reads only [tickets.github].state_labels (`autobuild:ready`, `autobuild:icebox`, `autobuild:doing`)"),
        "{}",
        w[0]
    );
}

#[test]
fn legacy_labels_on_no_open_issue_warn_nothing() {
    let mut m = repo();
    m.add_closed(
        "old",
        Some("completed"),
        &["autobuild:aborted", "autobuild-link:x1"],
    );
    m.create_labels(&["autobuild:proposal"]);
    let mut t = harness(m, json!({}));
    let (ok, _, warnings) = t.validate();
    assert!(ok);
    assert_eq!(warnings, Vec::<String>::new());
    assert_eq!(t.searches().len(), 1, "checked, found none");
}

#[test]
fn no_legacy_labels_makes_no_search() {
    let mut m = repo();
    m.add_open("a", &["autobuild:ready", "bug", "autobuildish"]);
    let mut t = harness(m, json!({}));
    let (ok, _, warnings) = t.validate();
    assert!(ok);
    assert_eq!(warnings, Vec::<String>::new());
    assert_eq!(t.label_lists(), 1);
    assert!(t.searches().is_empty(), "{:?}", t.searches());
}

#[test]
fn scope_label_narrows_the_search() {
    let mut m = repo();
    m.add_open("out of scope", &["autobuild:aborted"]);
    m.add_open("in scope", &["autobuild:aborted", "team-a"]);
    m.add_open("in scope, current", &["autobuild:ready", "team-a"]);
    let mut t = harness(m, json!({"scope_label": "team-a"}));
    let (ok, _, warnings) = t.validate();
    assert!(ok);
    assert_eq!(
        warnings,
        vec![format!(
            "1 open in-scope issue(s) on octo/widgets carry Autobuild 1.x labels (`autobuild:aborted`){TAIL}"
        )]
    );
    assert_eq!(
        t.searches(),
        vec![(
            "repo:octo/widgets is:issue is:open label:\"autobuild:aborted\" label:\"team-a\""
                .to_string(),
            1
        )]
    );
}

#[test]
fn out_of_scope_legacy_issues_warn_nothing() {
    let mut m = repo();
    m.add_open("out of scope", &["autobuild:aborted"]);
    m.add_open("in scope", &["autobuild:ready", "team-a"]);
    let mut t = harness(m, json!({"scope_label": "team-a"}));
    let (ok, _, warnings) = t.validate();
    assert!(ok);
    assert_eq!(warnings, Vec::<String>::new());
    assert_eq!(t.searches().len(), 1);
}

#[test]
fn many_link_labels_are_batched_within_the_query_limit() {
    let mut m = repo();
    let names: Vec<String> = (0..60).map(|i| format!("autobuild-link:{i:04}")).collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    m.create_labels(&refs);
    m.add_open("a", &["autobuild-link:0000"]);
    m.add_open("b", &["autobuild-link:0001"]);
    let mut t = harness(m, json!({}));
    let (ok, _, warnings) = t.validate();
    assert!(ok);
    let searches = t.searches();
    assert!(
        (2..=5).contains(&searches.len()),
        "{} searches",
        searches.len()
    );
    for (q, per_page) in &searches {
        assert!(q.chars().count() <= 256, "{} chars: {q}", q.chars().count());
        assert_eq!(*per_page, 1);
        assert!(
            q.starts_with("repo:octo/widgets is:issue is:open label:\""),
            "{q}"
        );
    }
    assert!(
        searches[0]
            .0
            .contains("\"autobuild-link:0000\",\"autobuild-link:0001\"")
    );
    let w = legacy(&warnings);
    assert_eq!(w.len(), 1, "{warnings:?}");
    assert!(
        w[0].starts_with(
            "at least 2 open in-scope issue(s) on octo/widgets carry Autobuild 1.x labels (`autobuild-link:0000`, `autobuild-link:0001`, `autobuild-link:0002`, `autobuild-link:0003`, `autobuild-link:0004`, `autobuild-link:0005`, `autobuild-link:0006`, `autobuild-link:0007`, …)"
        ),
        "{}",
        w[0]
    );
    let checked: usize = searches
        .iter()
        .map(|(q, _)| q.matches("autobuild-link:").count())
        .sum();
    assert!(checked < 60, "the search cap leaves some unchecked");
    assert!(
        w[0].contains(&format!(
            " (+{} more legacy labels not checked); 2.0 reads only",
            60 - checked
        )),
        "{}",
        w[0]
    );
}

#[test]
fn label_listing_pages_and_state_style_labels_come_first() {
    let mut m = repo();
    let names: Vec<String> = (0..150).map(|i| format!("autobuild-link:{i:04}")).collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    m.create_labels(&refs);
    // Registered last (page 2), checked first.
    m.add_open("a", &["autobuild:aborted"]);
    let mut t = harness(m, json!({}));
    let (_, _, warnings) = t.validate();
    assert_eq!(t.label_lists(), 2);
    let searches = t.searches();
    assert!(searches.len() <= 5);
    assert!(
        searches[0].0.starts_with(
            "repo:octo/widgets is:issue is:open label:\"autobuild:aborted\",\"autobuild-link:0000\""
        ),
        "{}",
        searches[0].0
    );
    let w = legacy(&warnings);
    assert_eq!(w.len(), 1, "{warnings:?}");
    assert!(
        w[0].starts_with("at least 1 open in-scope issue(s)"),
        "{}",
        w[0]
    );
}

#[test]
fn unquotable_labels_are_skipped() {
    let mut m = repo();
    m.add_open("a", &["autobuild:a\"b", "autobuild:c,d"]);
    let mut t = harness(m, json!({}));
    let (ok, _, warnings) = t.validate();
    assert!(ok);
    assert_eq!(warnings, Vec::<String>::new());
    assert!(t.searches().is_empty(), "{:?}", t.searches());

    t.mock().add_open("b", &["autobuild:aborted"]);
    let (_, _, warnings) = t.validate();
    assert_eq!(
        warnings,
        vec![format!(
            "1 open in-scope issue(s) on octo/widgets carry Autobuild 1.x labels (`autobuild:aborted`){TAIL}"
        )]
    );
    assert_eq!(
        t.searches()[0].0,
        "repo:octo/widgets is:issue is:open label:\"autobuild:aborted\""
    );
}

#[test]
fn a_quoted_scope_label_skips_the_check() {
    let mut m = repo();
    m.add_open("a", &["autobuild:aborted", "team \"a\""]);
    let mut t = harness(m, json!({"scope_label": "team \"a\""}));
    let (ok, errors, warnings) = t.validate();
    assert!(ok, "{errors:?}");
    assert!(legacy(&warnings).is_empty(), "{warnings:?}");
    assert_eq!(t.label_lists(), 0);
    assert!(t.searches().is_empty());
}

#[test]
fn label_listing_failure_is_one_warning() {
    let mut m = repo();
    m.add_open("a", &["autobuild:aborted"]);
    m.force_exact("GET", "/repos/octo/widgets/labels", 0, 500);
    let mut t = harness(m, json!({}));
    let (ok, _, warnings) = t.validate();
    assert!(ok);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].starts_with("could not check legacy Autobuild 1.x labels on octo/widgets: "),
        "{}",
        warnings[0]
    );
    assert!(t.searches().is_empty());
}

#[test]
fn search_failure_is_one_warning() {
    let mut m = repo();
    m.add_open("a", &["autobuild:aborted"]);
    m.force("GET", "/search/issues", 0, 500);
    let mut t = harness(m, json!({}));
    let (ok, _, warnings) = t.validate();
    assert!(ok);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].starts_with("could not check legacy Autobuild 1.x labels on octo/widgets: "),
        "{}",
        warnings[0]
    );
}

#[test]
fn disabled_issues_skip_the_check() {
    let mut m = repo();
    m.add_open("a", &["autobuild:aborted"]);
    m.has_issues = false;
    let mut t = harness(m, json!({}));
    let (ok, errors, warnings) = t.validate();
    assert!(!ok);
    assert!(errors[0].contains("Issues are disabled"), "{errors:?}");
    assert!(legacy(&warnings).is_empty(), "{warnings:?}");
    assert_eq!(t.label_lists(), 0);
    assert!(t.searches().is_empty());
}

#[test]
fn configuration_errors_skip_the_check() {
    let mut m = repo();
    m.add_open("a", &["autobuild:aborted"]);
    let mut t = harness(m, json!({"create_labels": ["autobuild:mine"]}));
    let (ok, _, warnings) = t.validate();
    assert!(!ok);
    assert!(legacy(&warnings).is_empty(), "{warnings:?}");
    assert_eq!(t.label_lists(), 0);
    assert!(t.searches().is_empty());
}

#[test]
fn autobuild_doing_is_reported_once_by_its_own_warning() {
    let mut m = repo();
    m.add_open("a", &["autobuild:doing"]);
    m.add_open("b", &["autobuild-link:x1"]);
    let mut t = harness(m, json!({}));
    let (ok, errors, warnings) = t.validate();
    assert!(ok, "{errors:?}");
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(
        warnings[0].starts_with(
            "octo/widgets has Autobuild 1.x's `autobuild:doing` label; 1 open issue carries it: #"
        ),
        "{}",
        warnings[0]
    );
    assert_eq!(
        warnings[1],
        format!(
            "1 open in-scope issue(s) on octo/widgets carry Autobuild 1.x labels (`autobuild-link:x1`){TAIL}"
        )
    );
    assert_eq!(
        t.searches(),
        vec![(
            "repo:octo/widgets is:issue is:open label:\"autobuild-link:x1\"".to_string(),
            1
        )]
    );
}

#[test]
fn autobuild_doing_alone_makes_no_search() {
    let mut m = repo();
    m.add_open("a", &["autobuild:doing"]);
    let mut t = harness(m, json!({}));
    let (_, _, warnings) = t.validate();
    assert!(legacy(&warnings).is_empty(), "{warnings:?}");
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(t.searches().is_empty(), "{:?}", t.searches());
}
