//! Pure mapping: REST pull → [`WirePullRequest`], PR URL parsing, change
//! tags, and reviews/comments → [`EventPrReview`] with bot detection.

use ab_forge_protocol::{EventPrReview, PrState, ReviewKind, ReviewState, WirePullRequest};
use serde_json::Value;

/// Maximum `body_excerpt` length, in characters.
pub const EXCERPT_CAP: usize = 1000;

fn s(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn nested(v: &Value, a: &str, b: &str) -> Option<String> {
    v.get(a)
        .and_then(|x| x.get(b))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// A REST pull request plus the raw fields events and merges need.
#[derive(Clone, Debug, PartialEq)]
pub struct PullInfo {
    pub auto_merge_enabled: bool,
    pub wire: WirePullRequest,
    pub node_id: Option<String>,
    pub merged_by: Option<String>,
    pub merged_at: Option<String>,
    pub closed_at: Option<String>,
    /// `head.repo.full_name`; `None` when the head repository was deleted.
    pub head_repo: Option<String>,
}

/// Maps a REST pull object. Fails only when `number` is missing.
pub fn pull_from_json(v: &Value) -> Result<PullInfo, String> {
    let number = v
        .get("number")
        .and_then(Value::as_u64)
        .ok_or_else(|| "pull request object has no numeric `number`".to_owned())?;
    let merged_at = s(v, "merged_at");
    let merged = v.get("merged").and_then(Value::as_bool).unwrap_or(false) || merged_at.is_some();
    let closed = s(v, "state").as_deref() == Some("closed");
    let draft = v.get("draft").and_then(Value::as_bool).unwrap_or(false);
    let state = if merged {
        PrState::Merged
    } else if closed {
        PrState::Closed
    } else if draft {
        PrState::Draft
    } else {
        PrState::Open
    };
    let wire = WirePullRequest {
        number,
        url: s(v, "html_url").unwrap_or_default(),
        title: s(v, "title").unwrap_or_default(),
        state,
        head_branch: nested(v, "head", "ref").unwrap_or_default(),
        base_branch: nested(v, "base", "ref").unwrap_or_default(),
        head_sha: nested(v, "head", "sha").unwrap_or_default(),
        mergeable: v.get("mergeable").and_then(Value::as_bool),
        merged,
        // GitHub fills this with the test-merge commit on open PRs.
        merge_commit_sha: if merged {
            s(v, "merge_commit_sha")
        } else {
            None
        },
        updated_at: s(v, "updated_at"),
    };
    Ok(PullInfo {
        auto_merge_enabled: !v["auto_merge"].is_null(),
        wire,
        node_id: s(v, "node_id"),
        merged_by: nested(v, "merged_by", "login"),
        merged_at,
        closed_at: s(v, "closed_at"),
        head_repo: v
            .get("head")
            .and_then(|h| h.get("repo"))
            .and_then(|r| r.get("full_name"))
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

/// A parsed `https://github.com/{owner}/{repo}/pull/{n}[/…][?…][#…]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrUrl {
    pub owner: String,
    pub repo: String,
    pub number: u64,
}

pub fn parse_pr_url(url: &str) -> Option<PrUrl> {
    let url = url.trim();
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("HTTPS://"))?;
    let end = rest.find(['?', '#']).unwrap_or(rest.len());
    let mut parts = rest[..end].split('/');
    let host = parts.next()?;
    if !host.eq_ignore_ascii_case("github.com") && !host.eq_ignore_ascii_case("www.github.com") {
        return None;
    }
    let owner = parts.next().filter(|p| !p.is_empty())?;
    let repo = parts.next().filter(|p| !p.is_empty())?;
    if parts.next()? != "pull" {
        return None;
    }
    let number = parts.next()?;
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let number: u64 = number.parse().ok().filter(|n| *n > 0)?;
    Some(PrUrl {
        owner: owner.to_owned(),
        repo: repo.to_owned(),
        number,
    })
}

/// `user.type == "Bot"` or a `[bot]` login suffix.
pub fn is_bot(user: Option<&Value>) -> bool {
    let Some(user) = user else { return false };
    user.get("type").and_then(Value::as_str) == Some("Bot")
        || user
            .get("login")
            .and_then(Value::as_str)
            .is_some_and(|l| l.ends_with("[bot]"))
}

/// Whether two observations differ in anything but `updated_at`.
pub fn materially_changed(prev: &WirePullRequest, cur: &WirePullRequest) -> bool {
    let mut a = prev.clone();
    a.updated_at = cur.updated_at.clone();
    a != *cur
}

/// Stable snake_case change tags for `event.pr_updated` (forge.md §6.2).
pub fn pr_changes(
    prev: Option<&WirePullRequest>,
    cur: &WirePullRequest,
    target_branch: &str,
) -> Vec<String> {
    let mut out: Vec<&str> = Vec::new();
    let Some(prev) = prev else {
        out.push("discovered");
        if !target_branch.is_empty() && cur.base_branch != target_branch {
            out.push("base_changed");
        }
        if cur.mergeable == Some(false) && !cur.merged {
            out.push("merge_conflict_detected");
        }
        match cur.state {
            PrState::Merged => out.push("merged"),
            PrState::Closed => out.push("closed"),
            _ => {}
        }
        return out.into_iter().map(str::to_owned).collect();
    };
    if prev.head_sha != cur.head_sha {
        out.push("head_changed");
    }
    if prev.base_branch != cur.base_branch {
        out.push("base_changed");
    }
    if prev.title != cur.title {
        out.push("title_changed");
    }
    let open_like = |st: PrState| matches!(st, PrState::Open | PrState::Draft);
    match (prev.state, cur.state) {
        (PrState::Draft, PrState::Open) => out.push("ready_for_review"),
        (PrState::Open, PrState::Draft) => out.push("converted_to_draft"),
        _ => {}
    }
    if !cur.merged {
        if cur.mergeable == Some(false) && prev.mergeable != Some(false) {
            out.push("merge_conflict_detected");
        } else if prev.mergeable == Some(false) && cur.mergeable == Some(true) {
            out.push("merge_conflict_resolved");
        }
    }
    if cur.state == PrState::Merged && prev.state != PrState::Merged {
        out.push("merged");
    } else if cur.state == PrState::Closed && prev.state != PrState::Closed {
        out.push("closed");
    } else if open_like(cur.state) && prev.state == PrState::Closed {
        out.push("reopened");
    }
    out.into_iter().map(str::to_owned).collect()
}

/// Which list a review/comment item came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ListKind {
    Reviews,
    ReviewComments,
    IssueComments,
}

impl ListKind {
    pub fn prefix(self) -> &'static str {
        match self {
            Self::Reviews => "review",
            Self::ReviewComments => "review_comment",
            Self::IssueComments => "issue_comment",
        }
    }
}

/// Where an item came from (copied onto every event).
#[derive(Clone, Debug)]
pub struct ItemCtx<'a> {
    pub build_id: &'a str,
    pub branch: &'a str,
    pub pr_number: u64,
    pub pr_url: &'a str,
}

/// The disposition of one review/comment item.
#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    /// Emit (unless already seen). `order` sorts chronologically.
    Emit {
        id: String,
        order: (String, u64),
        event: Box<EventPrReview>,
    },
    /// Never emitted, but marked seen (dismissed reviews, empty wrappers).
    SeenOnly(String),
    /// A `PENDING` review: skipped and **never** marked seen.
    Pending,
}

/// Whether a PR comment/review body carries the Autobuild agent attribution
/// (`docs/design/forge.md` §7.1): after trimming leading whitespace (blank
/// lines included), only the first line counts, and it must start with the
/// visible tag `🤖 Autobuild` or contain the hidden `<!-- autobuild -->`
/// marker. Both literals match exactly (case-sensitive). Callers pass the
/// full body, never the truncated excerpt.
pub fn is_agent_authored(body: &str) -> bool {
    let first = body.trim_start().lines().next().unwrap_or("");
    first.starts_with("🤖 Autobuild") || first.contains("<!-- autobuild -->")
}

fn excerpt(body: &str) -> String {
    body.trim().chars().take(EXCERPT_CAP).collect()
}

/// Maps one list item; `None` when it has no numeric `id`.
pub fn review_item(kind: ListKind, v: &Value, cx: &ItemCtx<'_>) -> Option<Item> {
    let raw_id = v.get("id").and_then(Value::as_u64)?;
    let id = format!("{}:{raw_id}", kind.prefix());
    let body = s(v, "body").unwrap_or_default();
    let (ev_kind, state) = if kind == ListKind::Reviews {
        let state = match s(v, "state").unwrap_or_default().as_str() {
            "APPROVED" => ReviewState::Approved,
            "CHANGES_REQUESTED" => ReviewState::ChangesRequested,
            "COMMENTED" => {
                if body.trim().is_empty() {
                    // The wrapper of inline comments (emitted on their own).
                    return Some(Item::SeenOnly(id));
                }
                ReviewState::Commented
            }
            "PENDING" => return Some(Item::Pending),
            "DISMISSED" => return Some(Item::SeenOnly(id)),
            _ => ReviewState::Unknown,
        };
        (ReviewKind::Review, Some(state))
    } else {
        (ReviewKind::Comment, None)
    };
    let when = s(v, "submitted_at")
        .or_else(|| s(v, "created_at"))
        .unwrap_or_default();
    let user = v.get("user");
    let event = EventPrReview {
        build_id: Some(cx.build_id.to_owned()),
        branch: cx.branch.to_owned(),
        pr_number: Some(cx.pr_number),
        pr_url: (!cx.pr_url.is_empty()).then(|| cx.pr_url.to_owned()),
        event_id: id.clone(),
        kind: ev_kind,
        state,
        author: user
            .and_then(|u| u.get("login"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        author_is_bot: is_bot(user),
        agent_authored: is_agent_authored(&body),
        body_excerpt: excerpt(&body),
        url: s(v, "html_url"),
    };
    Some(Item::Emit {
        id,
        order: (when, raw_id),
        event: Box::new(event),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn pull(extra: Value) -> Value {
        let mut base = json!({
            "number": 7, "html_url": "https://github.com/o/r/pull/7", "title": "T",
            "state": "open", "draft": false, "merged": false, "mergeable": true,
            "merge_commit_sha": "testmerge", "updated_at": "2026-01-01T00:00:00Z",
            "node_id": "PR_7",
            "head": {"ref": "ab/x", "sha": "h1", "repo": {"full_name": "o/r"}},
            "base": {"ref": "main"}
        });
        for (k, v) in extra.as_object().unwrap() {
            base[k] = v.clone();
        }
        base
    }

    #[test]
    fn state_mapping_and_merge_commit_only_when_merged() {
        let open = pull_from_json(&pull(json!({}))).unwrap();
        assert_eq!(open.wire.state, PrState::Open);
        assert_eq!(open.wire.merge_commit_sha, None, "test-merge sha hidden");
        assert_eq!(open.head_repo.as_deref(), Some("o/r"));
        let draft = pull_from_json(&pull(json!({"draft": true}))).unwrap();
        assert_eq!(draft.wire.state, PrState::Draft);
        let closed = pull_from_json(&pull(json!({"state": "closed", "draft": true}))).unwrap();
        assert_eq!(closed.wire.state, PrState::Closed);
        let merged = pull_from_json(&pull(json!({
            "state": "closed", "merged_at": "2026-01-02T00:00:00Z",
            "merge_commit_sha": "m1", "merged_by": {"login": "alice"}
        })))
        .unwrap();
        assert_eq!(merged.wire.state, PrState::Merged);
        assert!(merged.wire.merged);
        assert_eq!(merged.wire.merge_commit_sha.as_deref(), Some("m1"));
        assert_eq!(merged.merged_by.as_deref(), Some("alice"));
        assert!(pull_from_json(&json!({"title": "no number"})).is_err());
        let nulls = pull_from_json(&pull(
            json!({"mergeable": null, "head": {"ref": "b", "sha": "s", "repo": null}}),
        ))
        .unwrap();
        assert_eq!(nulls.wire.mergeable, None);
        assert_eq!(nulls.head_repo, None);
    }

    #[test]
    fn pr_url_parsing() {
        let want = PrUrl {
            owner: "o".into(),
            repo: "r".into(),
            number: 42,
        };
        for ok in [
            "https://github.com/o/r/pull/42",
            "https://github.com/o/r/pull/42/files",
            "https://github.com/o/r/pull/42?x=1#discussion",
            "https://www.github.com/o/r/pull/42/",
        ] {
            assert_eq!(parse_pr_url(ok), Some(want.clone()), "{ok}");
        }
        for bad in [
            "http://github.com/o/r/pull/42",
            "https://gitlab.com/o/r/pull/42",
            "https://github.com/o/r/issues/42",
            "https://github.com/o/r/pull/",
            "https://github.com/o/r/pull/4x2",
            "https://github.com/o/r/pull/0",
            "https://github.com//r/pull/1",
            "not a url",
        ] {
            assert_eq!(parse_pr_url(bad), None, "{bad}");
        }
    }

    #[test]
    fn bot_detection() {
        assert!(is_bot(Some(&json!({"login": "ci", "type": "Bot"}))));
        assert!(is_bot(Some(
            &json!({"login": "dependabot[bot]", "type": "User"})
        )));
        assert!(!is_bot(Some(&json!({"login": "alice", "type": "User"}))));
        assert!(!is_bot(None));
    }

    fn wire(f: impl FnOnce(&mut WirePullRequest)) -> WirePullRequest {
        let mut w = pull_from_json(&pull(json!({}))).unwrap().wire;
        f(&mut w);
        w
    }

    #[test]
    fn change_tags() {
        let base = wire(|_| {});
        assert_eq!(pr_changes(None, &base, "main"), vec!["discovered"]);
        let conflicted = wire(|w| {
            w.mergeable = Some(false);
            w.base_branch = "dev".into();
        });
        assert_eq!(
            pr_changes(None, &conflicted, "main"),
            vec!["discovered", "base_changed", "merge_conflict_detected"]
        );
        let next = wire(|w| {
            w.head_sha = "h2".into();
            w.title = "T2".into();
            w.state = PrState::Draft;
            w.mergeable = Some(false);
        });
        assert_eq!(
            pr_changes(Some(&base), &next, "main"),
            vec![
                "head_changed",
                "title_changed",
                "converted_to_draft",
                "merge_conflict_detected"
            ]
        );
        // `None` never flips the conflict flag.
        let unknown = wire(|w| w.mergeable = None);
        assert!(
            pr_changes(Some(&conflicted), &unknown, "main").contains(&"base_changed".to_owned())
        );
        assert!(
            !pr_changes(Some(&conflicted), &unknown, "main")
                .iter()
                .any(|c| c.starts_with("merge_conflict"))
        );
        let resolved = wire(|w| w.base_branch = "dev".into());
        assert_eq!(
            pr_changes(Some(&conflicted), &resolved, "main"),
            vec!["merge_conflict_resolved"]
        );
        let closed = wire(|w| w.state = PrState::Closed);
        assert_eq!(pr_changes(Some(&base), &closed, "main"), vec!["closed"]);
        assert_eq!(pr_changes(Some(&closed), &base, "main"), vec!["reopened"]);
        let merged = wire(|w| {
            w.state = PrState::Merged;
            w.merged = true;
        });
        assert_eq!(pr_changes(Some(&base), &merged, "main"), vec!["merged"]);
        assert_eq!(
            pr_changes(None, &merged, "main"),
            vec!["discovered", "merged"]
        );
        let ready = wire(|w| w.state = PrState::Open);
        let was_draft = wire(|w| w.state = PrState::Draft);
        assert_eq!(
            pr_changes(Some(&was_draft), &ready, "main"),
            vec!["ready_for_review"]
        );
        // updated_at alone is not material.
        let touched = wire(|w| w.updated_at = Some("later".into()));
        assert!(!materially_changed(&base, &touched));
        assert!(materially_changed(&base, &next));
    }

    #[test]
    fn review_items() {
        let cx = ItemCtx {
            build_id: "b1",
            branch: "ab/x",
            pr_number: 7,
            pr_url: "https://github.com/o/r/pull/7",
        };
        let item = |kind, v: Value| review_item(kind, &v, &cx).unwrap();
        let Item::Emit { id, event, order } = item(
            ListKind::Reviews,
            json!({"id": 1, "state": "CHANGES_REQUESTED", "body": "fix", "submitted_at": "t1",
                   "user": {"login": "alice", "type": "User"}, "html_url": "https://r/1"}),
        ) else {
            panic!()
        };
        assert_eq!(id, "review:1");
        assert_eq!(order, ("t1".into(), 1));
        assert_eq!(event.state, Some(ReviewState::ChangesRequested));
        assert_eq!(event.kind, ReviewKind::Review);
        assert!(!event.author_is_bot);
        assert_eq!(event.url.as_deref(), Some("https://r/1"));
        assert_eq!(
            item(ListKind::Reviews, json!({"id": 2, "state": "PENDING"})),
            Item::Pending
        );
        assert_eq!(
            item(
                ListKind::Reviews,
                json!({"id": 3, "state": "DISMISSED", "body": "x"})
            ),
            Item::SeenOnly("review:3".into())
        );
        assert_eq!(
            item(
                ListKind::Reviews,
                json!({"id": 4, "state": "COMMENTED", "body": " "})
            ),
            Item::SeenOnly("review:4".into())
        );
        let Item::Emit { id, event, .. } = item(
            ListKind::IssueComments,
            json!({"id": 5, "body": "x".repeat(2000), "created_at": "t",
                   "user": {"login": "bot[bot]", "type": "User"}}),
        ) else {
            panic!()
        };
        assert_eq!(id, "issue_comment:5");
        assert_eq!(event.kind, ReviewKind::Comment);
        assert_eq!(event.state, None);
        assert!(event.author_is_bot);
        assert_eq!(event.body_excerpt.chars().count(), EXCERPT_CAP);
        let Item::Emit { id, .. } = item(ListKind::ReviewComments, json!({"id": 6, "body": "b"}))
        else {
            panic!()
        };
        assert_eq!(id, "review_comment:6");
        assert!(review_item(ListKind::Reviews, &json!({"state": "APPROVED"}), &cx).is_none());
    }

    #[test]
    fn agent_attribution_detection() {
        for body in [
            "🤖 Autobuild · lead · t-1\nbody",
            "  \n\t🤖 Autobuild · coder · x",
            "<!-- autobuild -->\nFixed in abc",
            "Fixed <!-- autobuild -->",
            "🤖 Autobuild · lead · t-1\r\nbody",
            "<!-- autobuild -->\r\nFixed",
        ] {
            assert!(is_agent_authored(body), "expected tagged: {body:?}");
        }
        for body in [
            "please fix",
            "> 🤖 Autobuild · lead · x\n\nI disagree",
            "LGTM\n🤖 Autobuild · lead · x",
            "hi\n<!-- autobuild -->",
            "",
            "   \n  ",
            "🤖 autobuild · lead · x",
            "<!-- Autobuild -->",
        ] {
            assert!(!is_agent_authored(body), "expected untagged: {body:?}");
        }
    }

    #[test]
    fn review_items_flag_agent_authored_same_login() {
        let cx = ItemCtx {
            build_id: "b1",
            branch: "ab/x",
            pr_number: 7,
            pr_url: "https://github.com/o/r/pull/7",
        };
        let alice = json!({"login": "alice", "type": "User"});
        let emit = |kind, v: Value| match review_item(kind, &v, &cx).unwrap() {
            Item::Emit { event, .. } => event,
            other => panic!("expected emit, got {other:?}"),
        };
        let visible = emit(
            ListKind::Reviews,
            json!({"id": 10, "state": "COMMENTED", "user": alice,
                   "body": "🤖 Autobuild · lead · x\nAddressed"}),
        );
        assert!(visible.agent_authored);
        assert!(!visible.author_is_bot);
        assert_eq!(visible.author, "alice");
        let hidden = emit(
            ListKind::IssueComments,
            json!({"id": 11, "user": alice, "body": "<!-- autobuild -->\nFixed in abc"}),
        );
        assert!(hidden.agent_authored);
        let human = emit(
            ListKind::ReviewComments,
            json!({"id": 12, "user": alice, "body": "please rename this"}),
        );
        assert!(!human.agent_authored);
        let quote = emit(
            ListKind::IssueComments,
            json!({"id": 13, "user": alice,
                   "body": "> 🤖 Autobuild · lead · x\n\nI disagree"}),
        );
        assert!(!quote.agent_authored);
        // Detection runs on the full body, before excerpt truncation.
        let long = emit(
            ListKind::IssueComments,
            json!({"id": 14, "user": alice,
                   "body": format!("{} <!-- autobuild -->\nrest", "x".repeat(1500))}),
        );
        assert!(long.agent_authored);
        assert_eq!(long.body_excerpt.chars().count(), EXCERPT_CAP);
        assert!(!long.body_excerpt.contains("<!-- autobuild -->"));
    }
}
