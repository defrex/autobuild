//! `ticket.validate` warns about Autobuild-managed labels (state labels,
//! priorities, `node`) missing on the repository, with ready-to-run
//! `gh label create` commands matching what the adapter creates on demand
//! (tickets.md §5, validation).

mod support;

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, MutexGuard};

use ab_github::EnvSource;
use ab_github::testing::{FakeCommandRunner, ManualClock};
use ab_tickets_github::{Deps, Session};
use serde_json::{Value, json};
use support::mock_github::{MockRepo, Shared, fake_transport, lock, shared};

const STATE: &str = "--color 5319e7 --description 'Autobuild ticket state (managed)'";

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

    fn label_gets(&self) -> Vec<String> {
        self.mock()
            .request_log()
            .into_iter()
            .filter(|l| l.starts_with("GET /labels/"))
            .collect()
    }
}

fn managed(warnings: &[String]) -> Vec<&String> {
    warnings
        .iter()
        .filter(|w| w.contains("Autobuild-managed labels"))
        .collect()
}

#[test]
fn default_config_lists_exactly_the_missing_managed_labels_in_order() {
    let mut m = MockRepo::new();
    // Seeded issues register their labels, so these two exist.
    m.add_open("a", &["autobuild:ready", "priority:low"]);
    let mut t = harness(m, json!({}));
    let (ok, errors, warnings) = t.validate();
    assert!(ok, "{errors:?}");
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(
        warnings[0],
        format!(
            "Autobuild-managed labels missing on octo/widgets: `autobuild:icebox`, `autobuild:in-progress`, `priority:urgent`, `priority:high`, `node`. \
Each is created automatically on first use; create them now so they can be applied from GitHub's UI: \
gh label create 'autobuild:icebox' --repo octo/widgets {STATE}; \
gh label create 'autobuild:in-progress' --repo octo/widgets {STATE}; \
gh label create 'priority:urgent' --repo octo/widgets --color ededed; \
gh label create 'priority:high' --repo octo/widgets --color ededed; \
gh label create 'node' --repo octo/widgets --color 0e8a16 --description 'Autobuild integration node'"
        )
    );
    let gets = t.label_gets();
    assert_eq!(gets.len(), 8, "{gets:?}");
    assert_eq!(
        gets.iter().filter(|l| !l.contains("doing")).count(),
        7,
        "one GET per managed label: {gets:?}"
    );
    assert_eq!(
        gets[7], "GET /labels/autobuild%3Adoing",
        "plus the legacy check"
    );
}

#[test]
fn seeded_managed_labels_warn_nothing() {
    let mut m = MockRepo::new();
    m.seed_managed_labels();
    let mut t = harness(m, json!({}));
    let (ok, _, warnings) = t.validate();
    assert!(ok);
    assert_eq!(warnings, Vec::<String>::new());
}

#[test]
fn custom_state_labels_are_named_and_shell_quoted() {
    let mut m = MockRepo::new();
    m.seed_managed_labels();
    let mut t = harness(
        m,
        json!({"adapter": {"state_labels": {"ready": "go", "icebox": "don't"}}}),
    );
    let (ok, errors, warnings) = t.validate();
    assert!(ok, "{errors:?}");
    let w = managed(&warnings);
    assert_eq!(w.len(), 1, "{warnings:?}");
    assert!(
        w[0].starts_with(
            "Autobuild-managed labels missing on octo/widgets: `autobuild:don't`, `autobuild:go`. "
        ),
        "{}",
        w[0]
    );
    assert!(
        w[0].contains(&format!(
            "gh label create 'autobuild:don'\\''t' --repo octo/widgets {STATE}; gh label create 'autobuild:go' --repo octo/widgets {STATE}"
        )),
        "{}",
        w[0]
    );
}

#[test]
fn configuration_errors_skip_the_check() {
    let mut t = harness(
        MockRepo::new(),
        json!({"create_labels": ["autobuild:mine"]}),
    );
    let (ok, errors, warnings) = t.validate();
    assert!(!ok);
    assert!(!errors.is_empty());
    assert!(managed(&warnings).is_empty(), "{warnings:?}");
    assert!(t.label_gets().is_empty(), "{:?}", t.label_gets());
}

#[test]
fn lookup_failure_keeps_labels_found_missing_so_far() {
    let mut m = MockRepo::new();
    // icebox and ready are missing; the in-progress lookup fails.
    m.force("GET", "in-progress", 0, 500);
    let mut t = harness(m, json!({}));
    let (ok, _, warnings) = t.validate();
    assert!(ok);
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(
        warnings[0].starts_with(
            "Autobuild-managed labels missing (checked so far) on octo/widgets: `autobuild:icebox`, `autobuild:ready`. "
        ),
        "{}",
        warnings[0]
    );
    assert!(
        warnings[0].ends_with(&format!(
            "gh label create 'autobuild:ready' --repo octo/widgets {STATE}"
        )),
        "{}",
        warnings[0]
    );
    assert!(
        warnings[1].starts_with(
            "could not check remaining Autobuild-managed labels on octo/widgets (stopped at `autobuild:in-progress`): "
        ),
        "{}",
        warnings[1]
    );
    assert!(
        !t.label_gets().iter().any(|l| l.contains("priority")),
        "stopped at the failure: {:?}",
        t.label_gets()
    );
}

#[test]
fn first_lookup_failure_reports_only_the_failure() {
    let mut m = MockRepo::new();
    m.force("GET", "/labels/", 0, 500);
    let mut t = harness(m, json!({}));
    let (_, _, warnings) = t.validate();
    // The managed check reports only its failure; the legacy `autobuild:doing`
    // lookup hits the same forced 500 and says so separately.
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(
        warnings[0].starts_with(
            "could not check remaining Autobuild-managed labels on octo/widgets (stopped at `autobuild:icebox`): "
        ),
        "{}",
        warnings[0]
    );
    assert!(
        warnings[1].starts_with(
            "could not check octo/widgets for Autobuild 1.x's `autobuild:doing` label: "
        ),
        "{}",
        warnings[1]
    );
}

#[test]
fn missing_scope_label_warning_carries_a_create_command() {
    let mut m = MockRepo::new();
    m.seed_managed_labels();
    let mut t = harness(m, json!({"scope_label": "Team A's"}));
    let (ok, _, warnings) = t.validate();
    assert!(ok);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].starts_with("[tickets].scope_label `Team A's` does not exist on octo/widgets;"),
        "{}",
        warnings[0]
    );
    assert!(
        warnings[0].ends_with(
            "; create it: gh label create 'Team A'\\''s' --repo octo/widgets --color ededed"
        ),
        "{}",
        warnings[0]
    );
}

// ---- Autobuild 1.x's legacy `autobuild:doing` label (tickets.md §5.1) ----

fn legacy(warnings: &[String]) -> Vec<&String> {
    warnings
        .iter()
        .filter(|w| w.contains("Autobuild 1.x's `autobuild:doing`"))
        .collect()
}

fn issue_list_queries(t: &T) -> Vec<String> {
    t.mock()
        .requests("GET", "/issues")
        .into_iter()
        .filter(|l| l.path.ends_with("/issues"))
        .map(|l| l.query)
        .collect()
}

#[test]
fn legacy_doing_label_warns_with_open_issues_and_both_fixes() {
    let mut m = MockRepo::new();
    m.seed_managed_labels();
    let a = m.add_open("a", &["autobuild:doing"]);
    let b = m.add_open("b", &["autobuild:doing", "bug"]);
    m.add_closed("c", Some("completed"), &["autobuild:doing"]);
    m.add_open("d", &["autobuild:ready"]);
    let mut t = harness(m, json!({}));
    let (ok, errors, warnings) = t.validate();
    assert!(ok, "{errors:?}");
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(
        warnings[0],
        format!(
            "octo/widgets has Autobuild 1.x's `autobuild:doing` label; 2 open issues carry it: #{a}, #{b}. \
Autobuild 2.0 reads in-progress issues by `autobuild:in-progress` ([tickets.github].state_labels.in_progress), so `autobuild:doing` is ignored as a state. \
Either keep 1.x's label: set `[tickets.github].state_labels.in_progress = \"doing\"`; \
or relabel open issues to `autobuild:in-progress`, e.g. `gh issue edit <n> --repo octo/widgets --remove-label 'autobuild:doing' --add-label 'autobuild:in-progress'` \
(then `gh label delete 'autobuild:doing' --repo octo/widgets` if unused)"
        )
    );
    let queries = issue_list_queries(&t);
    assert_eq!(queries.len(), 1, "one bounded listing: {queries:?}");
    assert!(queries[0].contains("state=open"), "{}", queries[0]);
    assert!(queries[0].contains("per_page=100"), "{}", queries[0]);
    assert!(
        queries[0].contains("sort=created&direction=asc"),
        "{}",
        queries[0]
    );
}

#[test]
fn legacy_doing_label_counts_only_in_scope_issues_when_scoped() {
    let mut m = MockRepo::new();
    m.seed_managed_labels();
    m.add_open("human", &["autobuild:doing"]);
    let scoped = m.add_open("ours", &["autobuild:doing", "autobuild"]);
    let mut t = harness(m, json!({"scope_label": "autobuild"}));
    let (ok, errors, warnings) = t.validate();
    assert!(ok, "{errors:?}");
    let w = legacy(&warnings);
    assert_eq!(w.len(), 1, "{warnings:?}");
    assert!(
        w[0].contains(&format!("; 1 open in-scope issue carries it: #{scoped}. ")),
        "{}",
        w[0]
    );
    let queries = issue_list_queries(&t);
    assert_eq!(queries.len(), 1, "{queries:?}");
    assert!(
        queries[0].contains("labels=autobuild%3Adoing,autobuild"),
        "{}",
        queries[0]
    );
}

#[test]
fn legacy_doing_label_configured_as_a_state_is_not_legacy() {
    let mut m = MockRepo::new();
    m.add_open("a", &["autobuild:doing"]);
    let mut t = harness(
        m,
        json!({"adapter": {"state_labels": {"in_progress": "doing"}}}),
    );
    let (ok, errors, warnings) = t.validate();
    assert!(ok, "{errors:?}");
    assert!(legacy(&warnings).is_empty(), "{warnings:?}");
    // Checked as a managed state label, never as a legacy one, and no listing.
    assert_eq!(
        t.label_gets()
            .iter()
            .filter(|l| l.contains("doing"))
            .count(),
        1,
        "{:?}",
        t.label_gets()
    );
    assert!(issue_list_queries(&t).is_empty());
}

#[test]
fn legacy_doing_label_absent_warns_nothing() {
    let mut m = MockRepo::new();
    m.seed_managed_labels();
    let mut t = harness(m, json!({}));
    let (ok, _, warnings) = t.validate();
    assert!(ok);
    assert!(warnings.is_empty(), "{warnings:?}");
    assert!(
        t.mock().logged("GET /labels/autobuild%3Adoing"),
        "{:?}",
        t.label_gets()
    );
    assert!(issue_list_queries(&t).is_empty(), "no listing when absent");
}

#[test]
fn legacy_doing_label_without_open_issues_still_warns() {
    let mut m = MockRepo::new();
    m.seed_managed_labels();
    m.add_closed("old", Some("completed"), &["autobuild:doing"]);
    let mut t = harness(m, json!({}));
    let (_, _, warnings) = t.validate();
    let w = legacy(&warnings);
    assert_eq!(w.len(), 1, "{warnings:?}");
    assert!(
        w[0].contains("`autobuild:doing` label; no open issues carry it. "),
        "{}",
        w[0]
    );
    assert!(
        w[0].contains("gh label delete 'autobuild:doing'"),
        "{}",
        w[0]
    );
}

#[test]
fn legacy_doing_listing_failure_still_shows_the_remediation() {
    let mut m = MockRepo::new();
    m.seed_managed_labels();
    m.add_open("a", &["autobuild:doing"]);
    m.force("GET", "/issues", 0, 500);
    let mut t = harness(m, json!({}));
    let (_, _, warnings) = t.validate();
    let w = legacy(&warnings);
    assert_eq!(w.len(), 1, "{warnings:?}");
    assert!(
        w[0].contains("; could not list open issues carrying it: "),
        "{}",
        w[0]
    );
    assert!(
        w[0].contains("state_labels.in_progress = \"doing\""),
        "{}",
        w[0]
    );
}

#[test]
fn legacy_doing_check_is_read_only() {
    let mut m = MockRepo::new();
    m.add_open("a", &["autobuild:doing"]);
    let mut t = harness(m, json!({"scope_label": "autobuild"}));
    let (_, _, warnings) = t.validate();
    assert_eq!(legacy(&warnings).len(), 1, "{warnings:?}");
    let writes: Vec<String> = t
        .mock()
        .request_log()
        .into_iter()
        .filter(|l| !l.starts_with("GET "))
        .collect();
    assert!(writes.is_empty(), "validate must not write: {writes:?}");
}

#[test]
fn legacy_doing_check_is_skipped_on_configuration_errors() {
    let mut m = MockRepo::new();
    m.add_open("a", &["autobuild:doing"]);
    let mut t = harness(m, json!({"create_labels": ["autobuild:mine"]}));
    let (ok, _, warnings) = t.validate();
    assert!(!ok);
    assert!(legacy(&warnings).is_empty(), "{warnings:?}");
    assert!(
        !t.mock().logged("GET /labels/autobuild%3Adoing"),
        "{:?}",
        t.label_gets()
    );
}
