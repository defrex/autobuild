use std::cell::RefCell;

use ab_forge_protocol::{
    CiState, DiagnosticLevel, EventCiStatus, EventDiagnostic, EventPrClosed, EventPrReview,
    FailedCheck, ForgeEvent, ReviewKind, ReviewState,
};
use tempfile::TempDir;

use super::*;
use crate::board::queries::parse_mentions;

fn setup() -> (TempDir, Board, Build) {
    let dir = TempDir::new().unwrap();
    assert!(
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.path())
            .status()
            .unwrap()
            .success()
    );
    let mut board = Board::open_and_init(&dir.path().join("board.db")).unwrap();
    let build = board
        .create_build("feat", None, "main", "ab/feat", "/tmp/nowhere", None, 50)
        .unwrap();
    (dir, board, build)
}

struct Harness {
    config: Config,
    logs: RefCell<Vec<String>>,
}

impl Harness {
    fn new() -> Self {
        Self {
            config: Config::default(),
            logs: RefCell::new(Vec::new()),
        }
    }
}

fn route(
    board: &mut Board,
    h: &Harness,
    guard: Option<&str>,
    diag: &mut DiagState,
    ev: ForgeEvent,
) -> RouteOutcome {
    let log = |l: String| h.logs.borrow_mut().push(l);
    let root = board.path().parent().unwrap().to_path_buf();
    let ctx = RouteCtx {
        repo_root: &root,
        config: &h.config,
        guard,
        adapter_name: "fake",
        nudge: None,
        log: &log,
    };
    route_event(board, &ctx, diag, &ev).unwrap()
}

fn bodies(board: &Board, channel: &str) -> Vec<String> {
    board
        .read_messages(Some(channel), None, None, 100)
        .unwrap()
        .into_iter()
        .map(|m| m.body)
        .collect()
}

fn wake_count(board: &Board, target: &str) -> i64 {
    board
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM wakes WHERE target = ?1",
            [target],
            |r| r.get(0),
        )
        .unwrap()
}

const EVIL: &str = "@director @lead:other @user x@director (@director) `@director` [@director](https://e/@director)\n@lead:other";

fn review(event_id: &str, bot: bool, text: &str) -> ForgeEvent {
    ForgeEvent::PrReview(EventPrReview {
        branch: "ab/feat".into(),
        pr_number: Some(42),
        event_id: event_id.into(),
        kind: ReviewKind::Review,
        state: Some(ReviewState::ChangesRequested),
        author: text.into(),
        author_is_bot: bot,
        body_excerpt: text.into(),
        url: Some(format!("https://forge.example/{text}")),
        ..Default::default()
    })
}

#[test]
fn review_neutralizes_mentions_dedupes_and_suppresses_bots() {
    let (_d, mut board, _b) = setup();
    let h = Harness::new();
    let mut diag = DiagState::default();
    assert_eq!(
        route(&mut board, &h, None, &mut diag, review("e1", false, EVIL)),
        RouteOutcome::Routed
    );
    route(&mut board, &h, None, &mut diag, review("e1", false, EVIL));
    route(
        &mut board,
        &h,
        None,
        &mut diag,
        review("bot1", true, "bot says hi"),
    );
    let posts = bodies(&board, "feat");
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert_eq!(parse_mentions(&posts[0]), vec!["lead:feat".to_string()]);
    assert_eq!(wake_count(&board, "director"), 0);
    assert_eq!(wake_count(&board, "lead:other"), 0);
    assert_eq!(wake_count(&board, "lead:feat"), 1);
    // Bot event recorded without a post: toggling the setting later never replays it.
    assert!(
        board
            .forge_event_seen(&board.single_change(&_b.id).unwrap().id, "review:42:bot1")
            .unwrap()
    );
}

/// forge.md §7.1: agent-tagged posts share the human's login and are always
/// recorded silently, independent of `ignore_bot_comments`.
#[test]
fn review_agent_authored_is_recorded_silently_even_without_bot_filter() {
    let (_d, mut board, _b) = setup();
    let mut h = Harness::new();
    h.config.forge.github.ignore_bot_comments = false;
    let mut diag = DiagState::default();
    let by_alice = |id: &str, agent: bool, text: &str| {
        ForgeEvent::PrReview(EventPrReview {
            branch: "ab/feat".into(),
            pr_number: Some(42),
            event_id: id.into(),
            kind: ReviewKind::Comment,
            author: "alice".into(),
            agent_authored: agent,
            body_excerpt: text.into(),
            ..Default::default()
        })
    };
    assert_eq!(
        route(
            &mut board,
            &h,
            None,
            &mut diag,
            by_alice("a1", true, "🤖 Autobuild · lead · feat Addressed")
        ),
        RouteOutcome::Routed
    );
    assert!(bodies(&board, "feat").is_empty());
    assert!(bodies(&board, "director").is_empty());
    assert_eq!(wake_count(&board, "lead:feat"), 0);
    assert_eq!(wake_count(&board, "director"), 0);
    assert!(
        board
            .forge_event_seen(&board.single_change(&_b.id).unwrap().id, "review:42:a1")
            .unwrap()
    );

    // A human comment from the same login still wakes the Lead.
    route(
        &mut board,
        &h,
        None,
        &mut diag,
        by_alice("h1", false, "please rename this"),
    );
    let posts = bodies(&board, "feat");
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert!(posts[0].contains("please rename this"));
    assert_eq!(wake_count(&board, "lead:feat"), 1);

    // Replaying the agent event stays silent.
    route(
        &mut board,
        &h,
        None,
        &mut diag,
        by_alice("a1", true, "🤖 Autobuild · lead · feat Addressed"),
    );
    assert_eq!(bodies(&board, "feat").len(), 1);
    assert_eq!(wake_count(&board, "lead:feat"), 1);
}

#[test]
fn ci_status_posts_once_per_key_and_merges_when_ready() {
    let (_d, mut board, b) = setup();
    let h = Harness::new();
    let mut diag = DiagState::default();
    let ci = |state: CiState, sha: &str| {
        ForgeEvent::CiStatus(EventCiStatus {
            branch: "ab/feat".into(),
            pr_number: Some(42),
            head_sha: sha.into(),
            state,
            failed_checks: vec![FailedCheck {
                name: EVIL.into(),
                url: Some("https://ci/@director".into()),
                conclusion: None,
            }],
            ..Default::default()
        })
    };
    route(
        &mut board,
        &h,
        None,
        &mut diag,
        ci(CiState::Pending, "aaaa"),
    );
    assert!(bodies(&board, "feat").is_empty());
    route(&mut board, &h, None, &mut diag, ci(CiState::Failed, "aaaa"));
    route(&mut board, &h, None, &mut diag, ci(CiState::Failed, "aaaa"));
    let posts = bodies(&board, "feat");
    assert_eq!(posts.len(), 1);
    assert_eq!(parse_mentions(&posts[0]), vec!["lead:feat".to_string()]);
    board
        .conn()
        .execute(
            "UPDATE builds SET status = 'ready_to_merge' WHERE id = ?1",
            [&b.id],
        )
        .unwrap();
    route(&mut board, &h, None, &mut diag, ci(CiState::Passed, "bbbb"));
    let merges = bodies(&board, "merges");
    assert_eq!(merges.len(), 1);
    assert!(merges[0].starts_with("@director CI passed on PR #42"));
    let fresh = board.get_build_by_slug("feat").unwrap().unwrap();
    assert_eq!(fresh.pr_head_sha.as_deref(), Some("bbbb"));
    assert_eq!(fresh.pr_number, Some(42));
}

#[test]
fn pr_closed_sets_state_and_posts_once() {
    let (_d, mut board, _b) = setup();
    let h = Harness::new();
    let mut diag = DiagState::default();
    let ev = || {
        ForgeEvent::PrClosed(EventPrClosed {
            branch: "ab/feat".into(),
            pr_number: Some(42),
            closed_by: Some("@director".into()),
            closed_at: Some("t1".into()),
            ..Default::default()
        })
    };
    // The PR must be linked for the state to be meaningful.
    board
        .set_build_pr(
            "feat",
            crate::board::forge::PrLinkUpdate::Set {
                url: None,
                number: Some(42),
            },
        )
        .unwrap();
    route(&mut board, &h, None, &mut diag, ev());
    route(&mut board, &h, None, &mut diag, ev());
    assert_eq!(bodies(&board, "feat").len(), 1);
    assert_eq!(
        board
            .get_build_by_slug("feat")
            .unwrap()
            .unwrap()
            .pr_state
            .as_deref(),
        Some("closed")
    );
}

#[test]
fn routes_to_a_legacy_build_channel_by_link() {
    let (_d, mut board, b) = setup();
    let legacy = crate::board::rename_build_channel_to_legacy(board.conn(), &b.id).unwrap();
    assert_eq!(legacy, "build-feat");
    let h = Harness::new();
    let mut diag = DiagState::default();
    board
        .set_build_pr(
            "feat",
            crate::board::forge::PrLinkUpdate::Set {
                url: None,
                number: Some(42),
            },
        )
        .unwrap();
    route(
        &mut board,
        &h,
        None,
        &mut diag,
        ForgeEvent::PrClosed(EventPrClosed {
            branch: "ab/feat".into(),
            pr_number: Some(42),
            closed_by: Some("someone".into()),
            closed_at: Some("t1".into()),
            ..Default::default()
        }),
    );
    assert_eq!(bodies(&board, "build-feat").len(), 1);
    assert!(board.get_channel("feat").unwrap().is_none());
}

fn diag_ev(code: &str, msg: &str) -> ForgeEvent {
    ForgeEvent::Diagnostic(EventDiagnostic {
        level: DiagnosticLevel::Error,
        code: code.into(),
        message: msg.into(),
    })
}

#[test]
fn diagnostic_episodes_alert_once_per_condition() {
    let (_d, mut board, _b) = setup();
    let h = Harness::new();
    let mut diag = DiagState::default();
    for _ in 0..3 {
        route(
            &mut board,
            &h,
            None,
            &mut diag,
            diag_ev("upstream_unreachable", "down @director"),
        );
    }
    assert_eq!(bodies(&board, "escalations").len(), 1);
    route(
        &mut board,
        &h,
        None,
        &mut diag,
        diag_ev("auth_error", "bad token"),
    );
    assert_eq!(bodies(&board, "escalations").len(), 2);
    route(
        &mut board,
        &h,
        None,
        &mut diag,
        diag_ev("upstream_recovered", "ok"),
    );
    let esc = bodies(&board, "escalations");
    assert_eq!(esc.len(), 3);
    assert!(
        esc[2].contains("unreachable") && esc[2].contains("auth"),
        "{}",
        esc[2]
    );
    route(
        &mut board,
        &h,
        None,
        &mut diag,
        diag_ev("upstream_unreachable", "down again"),
    );
    assert_eq!(bodies(&board, "escalations").len(), 4);
    for b in bodies(&board, "escalations") {
        assert!(parse_mentions(&b).is_empty(), "{b}");
    }
}

#[test]
fn guarded_routing_with_foreign_lease_is_fenced_and_writes_nothing() {
    let (_d, mut board, _b) = setup();
    board
        .conn()
        .execute(
            "INSERT INTO leases (resource, holder, expires_at, acquired_at)
             VALUES ('supervisor', 'sup-foreign', '9999-01-01T00:00:00+00:00', 'x')",
            [],
        )
        .unwrap();
    let h = Harness::new();
    let mut diag = DiagState::default();
    assert_eq!(
        route(
            &mut board,
            &h,
            Some("sup-mine"),
            &mut diag,
            review("e9", false, "hi")
        ),
        RouteOutcome::Fenced
    );
    assert!(
        !board
            .forge_event_seen(&board.single_change(&_b.id).unwrap().id, "review:42:e9")
            .unwrap()
    );
    assert!(bodies(&board, "feat").is_empty());
}

#[test]
fn match_precedence_build_id_then_pr_number_then_branch() {
    let (_d, mut board, b) = setup();
    let other = board
        .create_build("other", None, "main", "ab/other", "/tmp/x", None, 50)
        .unwrap();
    board
        .set_build_pr(
            "other",
            crate::board::forge::PrLinkUpdate::Set {
                url: None,
                number: Some(7),
            },
        )
        .unwrap();
    let m = |id: Option<&str>, n: Option<u64>, br: &str| {
        match_build(&board, id, n, br, false)
            .unwrap()
            .map(|b| b.slug)
    };
    assert_eq!(m(Some(&b.id), Some(7), "ab/other"), Some("feat".into()));
    assert_eq!(m(None, Some(7), "ab/feat"), Some("other".into()));
    assert_eq!(m(None, None, "ab/feat"), Some("feat".into()));
    assert_eq!(m(None, None, "ab/nope"), None);
    let _ = other;
}

#[test]
fn same_branch_and_number_are_independent_across_watches() -> anyhow::Result<()> {
    use crate::board::{BuildCoordination, NewChange};
    use crate::context::CheckoutBinding;
    let d = TempDir::new()?;
    let home = d.path();
    let mut db = Board::open_and_init(&home.join("board.db"))?;
    let mut repos = Vec::new();
    for name in ["api", "web"] {
        let path = home.join(name);
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .arg(&path)
                .status()?
                .success()
        );
        repos.push(CheckoutBinding::new(&path)?);
    }
    let changes: Vec<_> = ["api", "web"]
        .into_iter()
        .zip(&repos)
        .map(|(name, checkout)| NewChange {
            name,
            checkout,
            branch: "feature",
            target_branch: "main",
            worktree_path: &checkout.main_root,
            head_sha: None,
            owns_worktree: false,
            integration_change_id: None,
        })
        .collect();
    let b = db.create_build_with_changes(
        BuildCoordination {
            slug: "shop",
            ticket_id: None,
            lead_home: home,
            turns_budget: 12,
            owner: None,
            inherited: None,
        },
        &changes,
    )?;
    let api = db.get_change(&b.id, "api")?.unwrap();
    let web = db.get_change(&b.id, "web")?.unwrap();
    let cfg = Config::default();
    let watch = |idx: usize| RouteCtx {
        repo_root: &repos[idx].main_root,
        config: &cfg,
        guard: None,
        adapter_name: "fake",
        nudge: None,
        log: &|_| {},
    };
    let mut diag = DiagState::default();
    for (idx, id) in [(0, &api.id), (1, &web.id)] {
        let event = ForgeEvent::CiStatus(EventCiStatus {
            build_id: Some(id.clone()),
            branch: "feature".into(),
            head_sha: "abc".into(),
            pr_number: Some(42),
            state: CiState::Passed,
            ..Default::default()
        });
        for _ in 0..2 {
            assert_eq!(
                route_event(&mut db, &watch(idx), &mut diag, &event)?,
                RouteOutcome::Routed
            );
        }
    }
    assert_eq!(bodies(&db, "shop").len(), 2);
    use crate::board::finalize::ApprovalContext;
    use crate::board::forge::{PrIdentity, PrObservation, QueuedMergeRequest};
    let url = "https://example.org/api/pull/42";
    let api = db.get_change(&b.id, "api")?.unwrap();
    db.observe(
        None,
        &b.id,
        &PrObservation {
            url: Some(url),
            ..Default::default()
        },
        Some(&api),
    )?;
    let api = db.get_change(&b.id, "api")?.unwrap();
    crate::git::git_stdout(
        &repos[0].main_root,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.org",
            "commit",
            "--allow-empty",
            "-qm",
            "initial",
        ],
    )?;
    let old = crate::git::head_sha(&repos[0].main_root)?;
    let approval = ApprovalContext {
        waived_by: Some("director".into()),
        waived_reason: Some("old revision only".into()),
        ..Default::default()
    };
    db.queue_change(
        &QueuedMergeRequest {
            build_id: &b.id,
            actor: "director",
            head_sha: &old,
            approval: &approval,
            requested: &PrIdentity {
                number: Some(42),
                url: Some(url.into()),
            },
            notices: &[],
        },
        Some("abc"),
        Some(&api),
    )?;
    let queued = db.get_change(&b.id, "api")?.unwrap();
    assert_eq!(
        crate::board::forge::queued_for_change(db.conn(), &queued)?,
        Some(approval)
    );
    let mut merged = EventPrMerged {
        build_id: Some(api.id.clone()),
        branch: "feature".into(),
        target_branch: "main".into(),
        pr_number: Some(42),
        head_sha: Some("abc".into()),
        ..Default::default()
    };
    for (idx, bad) in [
        (1, merged.clone()),
        (
            0,
            EventPrMerged {
                branch: "different".into(),
                ..merged.clone()
            },
        ),
        (
            0,
            EventPrMerged {
                pr_url: Some("https://example.org/other/pull/42".into()),
                ..merged.clone()
            },
        ),
        (
            0,
            EventPrMerged {
                pr_number: Some(43),
                ..merged.clone()
            },
        ),
        (
            0,
            EventPrMerged {
                target_branch: "elsewhere".into(),
                ..merged.clone()
            },
        ),
        (
            0,
            EventPrMerged {
                build_id: Some(b.id.clone()),
                ..merged.clone()
            },
        ),
    ] {
        assert_eq!(
            route_pr_merged(&mut db, &watch(idx), &bad)?,
            RouteOutcome::Dropped
        );
    }
    merged.head_sha = Some("newer".into());
    merged.merge_commit_sha = Some("landed".into());
    for _ in 0..2 {
        assert_eq!(
            route_pr_merged(&mut db, &watch(0), &merged)?,
            RouteOutcome::Routed
        );
    }
    assert_eq!(
        db.get_change(&b.id, "api")?.unwrap().landing_state,
        "merged"
    );
    assert_eq!(
        db.get_change(&b.id, "web")?.unwrap().landing_state,
        "active"
    );
    let j = Board::journal_for(db.conn(), &api.id)?.unwrap();
    assert_eq!(j.approval, ApprovalContext::default());
    assert!(j.is_complete());
    let landed = db.get_change(&b.id, "api")?.unwrap();
    assert_eq!(landed.pr_head_sha.as_deref(), Some("newer"));
    assert_eq!(landed.merge_approved_sha, None);
    Ok(())
}
