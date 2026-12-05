//! Native GitHub assignees (tickets.md §5.4): `me` resolution through a
//! memoized `GET /user`, memoized assignability checks, post-write
//! verification and the `ready_assignee` diagnostics.

use std::sync::PoisonError;

use ab_github::GitHubApiError;
use serde_json::Value;

use crate::error::AdapterError;
use crate::github::{GitHubRepo, is_http};
use crate::ids::fmt_id;
use crate::mapping::{Issue, union_dedup_ci};
use crate::ops::Ctx;

/// GitHub's per-issue assignee limit.
pub const MAX_ASSIGNEES: usize = 10;
/// Maximum `ready_assignee` diagnostic lines naming individual issues.
pub const MAX_UNASSIGNED_DIAGNOSTICS: usize = 10;

/// `me`, or a syntactically valid GitHub login: 1–39 ASCII alphanumerics or
/// hyphens, not starting with a hyphen. Anything else is `-32002`.
pub fn check_login_form(s: &str) -> Result<(), AdapterError> {
    if s == "me" {
        return Ok(());
    }
    let ok = !s.is_empty()
        && s.len() <= 39
        && !s.starts_with('-')
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if ok {
        Ok(())
    } else {
        Err(AdapterError::invalid_input(format!(
            "invalid GitHub login `{s}`: expected `me` or 1-39 letters, digits or hyphens"
        )))
    }
}

/// Logins in `wanted` (case-insensitive) missing from `got`.
pub fn missing_logins(wanted: &[String], got: &[String]) -> Vec<String> {
    wanted
        .iter()
        .filter(|w| !got.iter().any(|g| g.eq_ignore_ascii_case(w)))
        .cloned()
        .collect()
}

/// Verifies GitHub applied an assignee write exactly: the returned set must
/// equal the sent set (case-insensitive). Dropped additions and ignored
/// removals or clears are both `-32004`, since GitHub silently ignores
/// assignee writes it does not permit.
pub fn verify_assignees(op: &str, issue: &Issue, sent: &[String]) -> Result<(), AdapterError> {
    let got = issue.assignee_logins();
    let dropped = missing_logins(sent, &got);
    let kept = missing_logins(&got, sent);
    if dropped.is_empty() && kept.is_empty() {
        Ok(())
    } else {
        Err(assignee_mismatch(op, issue, &dropped, &kept))
    }
}

/// `-32004` naming the logins GitHub silently dropped and those it failed
/// to remove.
fn assignee_mismatch(op: &str, issue: &Issue, dropped: &[String], kept: &[String]) -> AdapterError {
    let mut what = Vec::new();
    if !dropped.is_empty() {
        what.push(format!("dropped assignee(s) {}", dropped.join(", ")));
    }
    if !kept.is_empty() {
        what.push(format!("did not remove assignee(s) {}", kept.join(", ")));
    }
    AdapterError::auth(format!(
        "github {op}: GitHub {} on {} ({}); the token needs triage/push access and the users must be assignable",
        what.join(" and "),
        fmt_id(issue.number),
        issue.html_url
    ))
}

impl Ctx {
    /// The authenticated user's login (`GET /user`), memoized on success.
    pub fn viewer(&self, gh: &GitHubRepo<'_>) -> Result<String, AdapterError> {
        if let Some(v) = self
            .viewer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
        {
            return Ok(v);
        }
        let login = match gh.get_user_raw() {
            Ok(v) => v
                .get("login")
                .and_then(Value::as_str)
                .filter(|l| !l.is_empty())
                .map(str::to_string)
                .ok_or_else(|| AdapterError::upstream("GitHub `GET /user` returned no login"))?,
            Err(e @ GitHubApiError::Http(_)) if is_http(&e, 403) || is_http(&e, 404) => {
                return Err(AdapterError::invalid_input(
                    "cannot resolve assignee `me`: the credential has no GitHub user (a GitHub App token?); use a literal login",
                ));
            }
            Err(e) => return Err(gh.map(&e)),
        };
        *self.viewer.lock().unwrap_or_else(PoisonError::into_inner) = Some(login.clone());
        Ok(login)
    }

    /// Resolves `me` and deduplicates case-insensitively (no assignability
    /// check).
    pub fn resolve_logins(
        &self,
        gh: &GitHubRepo<'_>,
        entries: &[String],
    ) -> Result<Vec<String>, AdapterError> {
        let mut out = Vec::with_capacity(entries.len());
        for e in entries {
            if e == "me" {
                out.push(self.viewer(gh)?);
            } else {
                out.push(e.clone());
            }
        }
        Ok(union_dedup_ci(&out, &[]))
    }

    /// Whether `login` may be assigned issues (memoized on success).
    pub fn check_assignable(&self, gh: &GitHubRepo<'_>, login: &str) -> Result<bool, AdapterError> {
        let key = login.to_lowercase();
        if self
            .assignable
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&key)
        {
            return Ok(true);
        }
        let ok = gh.is_assignable(login)?;
        if ok {
            self.assignable
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(key);
        }
        Ok(ok)
    }

    /// Full write-path resolution: `me`, dedupe, the 10-assignee cap and an
    /// assignability check per login. Logins must already pass
    /// [`check_login_form`].
    pub fn resolve_assignees(
        &self,
        gh: &GitHubRepo<'_>,
        entries: &[String],
    ) -> Result<Vec<String>, AdapterError> {
        let logins = self.resolve_logins(gh, entries)?;
        if logins.len() > MAX_ASSIGNEES {
            return Err(AdapterError::invalid_input(format!(
                "at most {MAX_ASSIGNEES} assignees are allowed (got {})",
                logins.len()
            )));
        }
        for login in &logins {
            if !self.check_assignable(gh, login)? {
                return Err(AdapterError::invalid_input(format!(
                    "`{login}` cannot be assigned issues in {}",
                    gh.slug
                )));
            }
        }
        Ok(logins)
    }
}

/// Bounded `ready_assignee` diagnostics: open `ready` issues with no
/// assignee that carry every `ready_labels` entry, sorted by number.
pub fn unassigned_ready_diagnostics(
    ready_assignee: &str,
    ready_labels: &[String],
    ready_issues: &[&Issue],
) -> Vec<String> {
    let mut hits: Vec<u64> = ready_issues
        .iter()
        .filter(|i| i.assignees.is_empty())
        .filter(|i| {
            let names = i.label_names();
            ready_labels
                .iter()
                .all(|r| names.iter().any(|n| n.eq_ignore_ascii_case(r)))
        })
        .map(|i| i.number)
        .collect();
    hits.sort_unstable();
    hits.dedup();
    let mut out: Vec<String> = hits
        .iter()
        .take(MAX_UNASSIGNED_DIAGNOSTICS)
        .map(|n| {
            format!(
                "github {}: ready but unassigned — [tickets].ready_assignee (`{ready_assignee}`) only takes issues assigned to that user; assign it to make it eligible",
                fmt_id(*n)
            )
        })
        .collect();
    if hits.len() > MAX_UNASSIGNED_DIAGNOSTICS {
        out.push(format!(
            "github: {} more ready issues are unassigned",
            hits.len() - MAX_UNASSIGNED_DIAGNOSTICS
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mapping::{Label, User};

    #[test]
    fn login_form() {
        for ok in ["me", "octocat", "a", "Octo-Cat-9", &"x".repeat(39)] {
            assert!(check_login_form(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "-lead",
            "a b",
            "a_b",
            "a/b",
            "@me",
            "ME ",
            "é",
            "💥",
            &"x".repeat(40),
        ] {
            let e = check_login_form(bad).unwrap_err();
            assert_eq!(e.code, ab_ticket_protocol::ERR_INVALID_INPUT, "{bad}");
        }
    }

    #[test]
    fn verify_assignees_requires_exact_set() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let with = |logins: &[&str]| {
            let mut i = ready(1, &[], logins);
            i.html_url = "https://github.com/o/r/issues/1".into();
            i
        };
        assert!(verify_assignees("update", &with(&["Alice"]), &s(&["alice"])).is_ok());
        assert!(verify_assignees("update", &with(&[]), &s(&[])).is_ok());
        let e = verify_assignees("update", &with(&["octocat"]), &s(&[])).unwrap_err();
        assert_eq!(e.code, ab_ticket_protocol::ERR_AUTH_OR_PERMISSION);
        assert!(
            e.message
                .contains("did not remove assignee(s) octocat on #1"),
            "{}",
            e.message
        );
        let e = verify_assignees("update", &with(&["alice", "bob"]), &s(&["alice"])).unwrap_err();
        assert!(
            e.message.contains("did not remove assignee(s) bob on #1"),
            "{}",
            e.message
        );
        let e = verify_assignees("update", &with(&["bob"]), &s(&["alice"])).unwrap_err();
        assert!(
            e.message
                .contains("dropped assignee(s) alice and did not remove assignee(s) bob on #1"),
            "{}",
            e.message
        );
    }

    #[test]
    fn missing_is_case_insensitive() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(missing_logins(&s(&["Alice"]), &s(&["alice", "bob"])).is_empty());
        assert_eq!(
            missing_logins(&s(&["alice", "carol"]), &s(&["ALICE"])),
            s(&["carol"])
        );
    }

    fn ready(n: u64, labels: &[&str], assignees: &[&str]) -> Issue {
        Issue {
            number: n,
            state: "open".into(),
            labels: labels
                .iter()
                .map(|l| Label {
                    name: l.to_string(),
                })
                .collect(),
            assignees: assignees
                .iter()
                .map(|l| User {
                    login: l.to_string(),
                })
                .collect(),
            ..Issue::default()
        }
    }

    #[test]
    fn diagnostics_are_bounded_and_filtered() {
        let mut issues: Vec<Issue> = (1..=12)
            .rev()
            .map(|n| ready(n, &["Groomed", "autobuild:ready"], &[]))
            .collect();
        issues.push(ready(20, &["groomed"], &["someone"]));
        issues.push(ready(21, &[], &[]));
        let refs: Vec<&Issue> = issues.iter().collect();
        let d = unassigned_ready_diagnostics("octocat", &["groomed".to_string()], &refs);
        assert_eq!(d.len(), 11, "{d:#?}");
        assert!(d[0].starts_with("github #1: ready but unassigned"));
        assert!(d[0].contains("(`octocat`)"));
        assert!(d[9].starts_with("github #10:"));
        assert_eq!(d[10], "github: 2 more ready issues are unassigned");
        assert!(unassigned_ready_diagnostics("x", &[], &[]).is_empty());
    }
}
