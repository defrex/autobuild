//! Pure CI aggregation over a **complete** pair of check-run and commit-status
//! chains (forge.md §6.2). Never run on a partial chain.

use std::collections::BTreeMap;

use ab_forge_protocol::{CiState, FailedCheck};
use serde_json::Value;

/// Maximum failed checks carried on one event.
pub const FAILED_CAP: usize = 50;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    Pass,
    Pending,
    Fail,
}

/// The aggregate of one commit's checks and statuses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CiResult {
    pub state: CiState,
    pub summary: String,
    /// Sorted by name, capped at [`FAILED_CAP`].
    pub failed: Vec<FailedCheck>,
}

impl CiResult {
    /// The sorted failed names (the dedupe identity with `head_sha`/`state`).
    pub fn failed_names(&self) -> Vec<String> {
        self.failed.iter().map(|f| f.name.clone()).collect()
    }
}

fn str_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

/// Settle-first aggregation: any pending → `Pending`; else any failure →
/// `Failed`; else `Passed`. `None` when there are no checks and no statuses
/// (the combined `state` is ignored).
pub fn aggregate(check_runs: &[Value], statuses: &[Value]) -> Option<CiResult> {
    // Check runs: dedupe by (app.id, name), keeping the highest id.
    let mut runs: BTreeMap<(i64, String), &Value> = BTreeMap::new();
    for run in check_runs {
        let name = str_of(run, "name").unwrap_or_default().to_owned();
        let app = run
            .get("app")
            .and_then(|a| a.get("id"))
            .and_then(Value::as_i64)
            .unwrap_or(-1);
        let id = run.get("id").and_then(Value::as_u64).unwrap_or(0);
        let keep = runs
            .get(&(app, name.clone()))
            .is_none_or(|prev| prev.get("id").and_then(Value::as_u64).unwrap_or(0) < id);
        if keep {
            runs.insert((app, name), run);
        }
    }
    // Statuses: the latest per context by (updated_at, id).
    let mut latest: BTreeMap<String, &Value> = BTreeMap::new();
    for st in statuses {
        let context = str_of(st, "context").unwrap_or_default().to_owned();
        let key = |v: &Value| {
            (
                str_of(v, "updated_at").unwrap_or_default().to_owned(),
                v.get("id").and_then(Value::as_u64).unwrap_or(0),
            )
        };
        let keep = latest.get(&context).is_none_or(|prev| key(prev) < key(st));
        if keep {
            latest.insert(context, st);
        }
    }
    if runs.is_empty() && latest.is_empty() {
        return None;
    }
    let mut verdicts = Vec::new();
    let mut failed = Vec::new();
    for ((_, name), run) in &runs {
        let verdict = if str_of(run, "status") != Some("completed") {
            Verdict::Pending
        } else {
            match str_of(run, "conclusion").unwrap_or_default() {
                "success" | "neutral" | "skipped" => Verdict::Pass,
                c @ ("failure" | "timed_out" | "cancelled" | "action_required"
                | "startup_failure") => {
                    failed.push(FailedCheck {
                        name: name.clone(),
                        url: str_of(run, "html_url")
                            .or_else(|| str_of(run, "details_url"))
                            .map(str::to_owned),
                        conclusion: Some(c.to_owned()),
                    });
                    Verdict::Fail
                }
                _ => Verdict::Pending,
            }
        };
        verdicts.push(verdict);
    }
    for (context, st) in &latest {
        let verdict = match str_of(st, "state").unwrap_or_default() {
            "success" => Verdict::Pass,
            s @ ("failure" | "error") => {
                failed.push(FailedCheck {
                    name: context.clone(),
                    url: str_of(st, "target_url").map(str::to_owned),
                    conclusion: Some(s.to_owned()),
                });
                Verdict::Fail
            }
            _ => Verdict::Pending,
        };
        verdicts.push(verdict);
    }
    let count = |v: Verdict| verdicts.iter().filter(|x| **x == v).count();
    let (passed, pending, failing) = (
        count(Verdict::Pass),
        count(Verdict::Pending),
        count(Verdict::Fail),
    );
    let state = if pending > 0 {
        CiState::Pending
    } else if failing > 0 {
        CiState::Failed
    } else {
        CiState::Passed
    };
    let total = verdicts.len();
    let mut parts = vec![format!("{passed} passed")];
    if failing > 0 {
        parts.push(format!("{failing} failed"));
    }
    if pending > 0 {
        parts.push(format!("{pending} pending"));
    }
    let noun = if total == 1 { "check" } else { "checks" };
    failed.sort_by(|a, b| a.name.cmp(&b.name).then(a.url.cmp(&b.url)));
    failed.truncate(FAILED_CAP);
    Some(CiResult {
        state,
        summary: format!("{total} {noun}: {}", parts.join(", ")),
        failed,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn run(id: u64, name: &str, status: &str, conclusion: Option<&str>) -> Value {
        json!({"id": id, "name": name, "status": status, "conclusion": conclusion,
               "app": {"id": 1}, "html_url": format!("https://ci/{id}")})
    }

    fn status(id: u64, ctx: &str, state: &str, at: &str) -> Value {
        json!({"id": id, "context": ctx, "state": state, "updated_at": at,
               "target_url": format!("https://st/{id}")})
    }

    #[test]
    fn table() {
        assert_eq!(aggregate(&[], &[]), None, "no checks → no event");

        let r = aggregate(
            &[
                run(1, "a", "completed", Some("success")),
                run(2, "b", "completed", Some("neutral")),
                run(3, "c", "completed", Some("skipped")),
            ],
            &[status(1, "s", "success", "t1")],
        )
        .unwrap();
        assert_eq!(r.state, CiState::Passed);
        assert_eq!(r.summary, "4 checks: 4 passed");

        let r = aggregate(&[], &[status(1, "s", "error", "t1")]).unwrap();
        assert_eq!(r.state, CiState::Failed);
        assert_eq!(r.failed[0].url.as_deref(), Some("https://st/1"));
        assert_eq!(r.summary, "1 check: 0 passed, 1 failed");

        // `check` is singular for N = 1 (forge.md §6.2).
        let r = aggregate(&[run(1, "a", "completed", Some("success"))], &[]).unwrap();
        assert_eq!(r.summary, "1 check: 1 passed");

        // Duplicate name: the highest id wins, across pages (order-free).
        let r = aggregate(
            &[
                run(9, "a", "completed", Some("success")),
                run(3, "a", "completed", Some("failure")),
            ],
            &[],
        )
        .unwrap();
        assert_eq!(r.state, CiState::Passed);

        // (app.id, name) keeps two apps distinct.
        let mut other = run(4, "a", "completed", Some("failure"));
        other["app"]["id"] = json!(2);
        let r = aggregate(&[run(9, "a", "completed", Some("success")), other], &[]).unwrap();
        assert_eq!(r.state, CiState::Failed);

        // Settled failure with names and URLs, sorted.
        let r = aggregate(
            &[
                run(1, "zeta", "completed", Some("failure")),
                run(2, "alpha", "completed", Some("timed_out")),
                run(3, "ok", "completed", Some("success")),
            ],
            &[],
        )
        .unwrap();
        assert_eq!(r.state, CiState::Failed);
        assert_eq!(r.failed_names(), vec!["alpha", "zeta"]);
        assert_eq!(r.failed[0].url.as_deref(), Some("https://ci/2"));
        assert_eq!(r.summary, "3 checks: 1 passed, 2 failed");

        // Failed + pending stays pending (settle-first).
        let r = aggregate(
            &[
                run(1, "a", "completed", Some("failure")),
                run(2, "b", "in_progress", None),
            ],
            &[],
        )
        .unwrap();
        assert_eq!(r.state, CiState::Pending);
        assert_eq!(r.summary, "2 checks: 0 passed, 1 failed, 1 pending");

        // stale / unknown conclusions are pending.
        let r = aggregate(&[run(1, "a", "completed", Some("stale"))], &[]).unwrap();
        assert_eq!(r.state, CiState::Pending);

        // An older failing status (page 2) superseded by a newer success (page 1).
        let page1 = status(20, "ci/x", "success", "2026-01-02T00:00:00Z");
        let page2 = status(10, "ci/x", "failure", "2026-01-01T00:00:00Z");
        let r = aggregate(&[], &[page1, page2]).unwrap();
        assert_eq!(r.state, CiState::Passed);

        // Failed checks are capped.
        let many: Vec<Value> = (0..60)
            .map(|i| run(i, &format!("c{i:02}"), "completed", Some("failure")))
            .collect();
        let r = aggregate(&many, &[]).unwrap();
        assert_eq!(r.failed.len(), FAILED_CAP);
        assert_eq!(r.summary, "60 checks: 0 passed, 60 failed");
    }
}
