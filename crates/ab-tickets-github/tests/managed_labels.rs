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
    assert_eq!(t.label_gets().len(), 7, "one GET per managed label");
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
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].starts_with(
            "could not check remaining Autobuild-managed labels on octo/widgets (stopped at `autobuild:icebox`): "
        ),
        "{}",
        warnings[0]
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
