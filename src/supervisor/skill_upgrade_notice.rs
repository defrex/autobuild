//! Skill-upgrade detection in `ab up` (ADR 017 §4.1, `docs/design/runtime.md` §4).
//!
//! At startup (after the finalizer pass, so an upgrade build that just landed is not reported
//! as still pending) the Supervisor compares the embedded default skills with the pristine
//! baseline of the pinned layout's skill tree. If they differ it posts one notice per embedded
//! distribution fingerprint and scope:
//!
//! - shared: a self-contained `#intake` notice that wakes the Director to file the upgrade ticket;
//! - personal (ADR 023, #1667): a short `#general` notice naming `ab skills upgrade` and
//!   `--check`, which wakes no one and leads to no ticket, build, commit or PR.
//!
//! There is no binary hot-reload path today; a replaced `ab` binary needs an `ab up` restart.
//! Any future binary-reload path should call [`notify_skill_upgrade_if_pending`] too.

use anyhow::Result;

use crate::board::Board;
use crate::board::forge::Guarded;
use crate::board::skill_upgrade::NoticeScope;
use crate::config::Layout;
use crate::skill_upgrade::procedure::{personal_notice_body, skill_upgrade_notice_body};
use crate::skill_upgrade::{RoleDrift, pending_upgrade};
use crate::skills::{SkillDistribution, SkillTree};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoticeOutcome {
    /// The baseline matches the embedded defaults; `cleared` stale dedupe rows were removed.
    Current { cleared: usize },
    Posted {
        message_id: i64,
        roles: Vec<RoleDrift>,
    },
    /// A notice for this embedded distribution was already posted.
    AlreadyNotified { roles: Vec<RoleDrift> },
    /// We no longer own the supervisor lease; nothing was written or cleared.
    Fenced,
    /// Detection or the Board write failed; nothing was written or cleared.
    Fault(String),
}

/// A [`NoticeOutcome`] for one scope (the pinned layout's skill tree).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedNotice {
    pub scope: NoticeScope,
    pub outcome: NoticeOutcome,
}

fn join_roles(roles: &[RoleDrift]) -> String {
    roles
        .iter()
        .map(RoleDrift::role)
        .collect::<Vec<_>>()
        .join(", ")
}

impl NoticeOutcome {
    /// The shared `ab up` log line for this outcome (`None` when current and nothing was
    /// cleared).
    pub fn log_line(&self) -> Option<String> {
        match self {
            Self::Current { cleared: 0 } => None,
            Self::Current { cleared } => Some(format!(
                "[ab up] skills match the embedded defaults; cleared {cleared} skill upgrade notice record(s)"
            )),
            Self::Posted {
                message_id,
                roles: r,
            } => Some(format!(
                "[ab up] skill upgrade pending ({}); posted #intake notice #{message_id}",
                join_roles(r)
            )),
            Self::AlreadyNotified { roles: r } => Some(format!(
                "[ab up] skill upgrade pending ({}); already notified",
                join_roles(r)
            )),
            Self::Fenced => Some("[ab up] skill upgrade notice fenced: skipped".to_string()),
            Self::Fault(err) => Some(format!("[ab up] skill upgrade detection fault: {err}")),
        }
    }

    /// The personal `ab up` log line for this outcome (`None` when current and nothing was
    /// cleared).
    pub fn personal_log_line(&self) -> Option<String> {
        match self {
            Self::Current { cleared: 0 } => None,
            Self::Current { cleared } => Some(format!(
                "[ab up] personal skills match the embedded defaults; cleared {cleared} personal skill upgrade notice record(s)"
            )),
            Self::Posted {
                message_id,
                roles: r,
            } => Some(format!(
                "[ab up] personal skill upgrade pending ({}); run `ab skills upgrade`, then `ab skills upgrade --check`; posted #general notice #{message_id}",
                join_roles(r)
            )),
            Self::AlreadyNotified { roles: r } => Some(format!(
                "[ab up] personal skill upgrade pending ({}); run `ab skills upgrade`, then `ab skills upgrade --check`; already notified",
                join_roles(r)
            )),
            Self::Fenced => {
                Some("[ab up] personal skill upgrade notice fenced: skipped".to_string())
            }
            Self::Fault(err) => Some(format!(
                "[ab up] personal skill upgrade detection fault: {err}"
            )),
        }
    }
}

impl ScopedNotice {
    /// The `ab up` log line for this scope's outcome.
    pub fn log_line(&self) -> Option<String> {
        match self.scope {
            NoticeScope::Shared => self.outcome.log_line(),
            NoticeScope::Personal => self.outcome.personal_log_line(),
        }
    }
}

/// Detects a pending skill upgrade in `layout`'s skill tree (the main checkout's `.agents/skills`
/// or `.autobuild/skills`) and posts or clears that scope's notice under the `holder` ownership
/// guard. Never fails: faults are reported in the outcome and leave the dedupe state untouched.
pub(crate) fn notify_skill_upgrade_if_pending(
    board: &mut Board,
    holder: &str,
    layout: &Layout,
    dist: &SkillDistribution,
    version: &str,
) -> ScopedNotice {
    let tree = layout.skill_tree();
    let detection = pending_upgrade(&tree, dist);
    ScopedNotice {
        scope: NoticeScope::of(tree.kind()),
        outcome: apply_detection(board, holder, &tree, dist, version, detection),
    }
}

/// The mutation half of [`notify_skill_upgrade_if_pending`] (split for takeover tests).
fn apply_detection(
    board: &mut Board,
    holder: &str,
    tree: &SkillTree,
    dist: &SkillDistribution,
    version: &str,
    detection: Result<Vec<RoleDrift>>,
) -> NoticeOutcome {
    let scope = NoticeScope::of(tree.kind());
    let drift = match detection {
        Ok(drift) => drift,
        Err(err) => return NoticeOutcome::Fault(format!("{err:#}")),
    };
    if drift.is_empty() {
        return match board.clear_skill_upgrade_notices(Some(holder), scope) {
            Ok(Guarded::Done(cleared)) => NoticeOutcome::Current { cleared },
            Ok(Guarded::Fenced) => NoticeOutcome::Fenced,
            Err(err) => NoticeOutcome::Fault(format!("{err:#}")),
        };
    }
    let fingerprint = dist.fingerprint();
    let body = match scope {
        NoticeScope::Shared => skill_upgrade_notice_body(version, &fingerprint, &drift),
        NoticeScope::Personal => {
            personal_notice_body(version, &fingerprint, &drift, &tree.live_dir())
        }
    };
    match board.post_skill_upgrade_notice_once(Some(holder), scope, &fingerprint, version, &body) {
        Ok(Guarded::Done(Some(message))) => NoticeOutcome::Posted {
            message_id: message.id,
            roles: drift,
        },
        Ok(Guarded::Done(None)) => NoticeOutcome::AlreadyNotified { roles: drift },
        Ok(Guarded::Fenced) => NoticeOutcome::Fenced,
        Err(err) => NoticeOutcome::Fault(format!("{err:#}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::lifecycle::SUPERVISOR_LEASE;
    use crate::config::LayoutKind;
    use crate::skill_upgrade::DriftKind;
    use crate::skill_upgrade::procedure::{LOCAL_NOTICE_HEADLINE, NOTICE_HEADLINE};
    use crate::skills::install_skills;
    use rusqlite::params;
    use std::fs;
    use std::path::Path;
    use tempfile::TempDir;

    const ME: &str = "sup|me";

    fn dist(lead: &str) -> SkillDistribution {
        SkillDistribution::from_files([
            ("ab-lead", "SKILL.md", lead.as_bytes().to_vec()),
            ("ab-tester", "SKILL.md", b"tester\n".to_vec()),
        ])
    }

    fn setup() -> (TempDir, Board) {
        let tmp = TempDir::new().unwrap();
        let board = Board::open_and_init(&tmp.path().join("board.db")).unwrap();
        set_supervisor(&board, ME);
        (tmp, board)
    }

    fn layout(root: &Path, kind: LayoutKind) -> Layout {
        Layout::new(root.to_path_buf(), kind)
    }

    fn set_supervisor(board: &Board, holder: &str) {
        board
            .conn()
            .execute(
                "INSERT INTO leases (resource, holder, expires_at, acquired_at)
                 VALUES (?1, ?2, '9999-01-01T00:00:00Z', '2026-01-01T00:00:00Z')
                 ON CONFLICT(resource) DO UPDATE SET holder = excluded.holder",
                params![SUPERVISOR_LEASE, holder],
            )
            .unwrap();
    }

    fn channel_count(board: &Board, channel: &str) -> usize {
        board
            .read_messages(Some(channel), None, None, 100)
            .unwrap()
            .len()
    }

    fn intake_count(board: &Board) -> usize {
        channel_count(board, "intake")
    }

    fn director_wakes(board: &Board) -> usize {
        board.list_pending_wakes(Some("director")).unwrap().len()
    }

    fn stale_lead(tree: &SkillTree) {
        let path = tree
            .root()
            .join(tree.pristine_rel())
            .join("ab-lead/SKILL.md");
        fs::write(path, "old lead\n").unwrap();
    }

    fn notify_in(
        board: &mut Board,
        root: &Path,
        kind: LayoutKind,
        d: &SkillDistribution,
    ) -> ScopedNotice {
        notify_skill_upgrade_if_pending(board, ME, &layout(root, kind), d, "9.9.9")
    }

    fn notify(board: &mut Board, root: &Path, d: &SkillDistribution) -> NoticeOutcome {
        let scoped = notify_in(board, root, LayoutKind::Shared, d);
        assert_eq!(scoped.scope, NoticeScope::Shared);
        scoped.outcome
    }

    fn notify_personal(board: &mut Board, root: &Path, d: &SkillDistribution) -> ScopedNotice {
        let scoped = notify_in(board, root, LayoutKind::Personal, d);
        assert_eq!(scoped.scope, NoticeScope::Personal);
        scoped
    }

    #[test]
    fn posts_dedupes_reposts_for_new_defaults_and_clears_when_current() {
        let (tmp, mut board) = setup();
        let root = tmp.path();
        let tree = SkillTree::shared(root);
        let d1 = dist("lead v1\n");
        install_skills(&tree, &d1, false).unwrap();
        assert_eq!(
            notify(&mut board, root, &d1),
            NoticeOutcome::Current { cleared: 0 }
        );
        assert_eq!(notify(&mut board, root, &d1).log_line(), None);

        stale_lead(&tree);
        let lead_differs = vec![RoleDrift {
            skill: "ab-lead".into(),
            kind: DriftKind::Differs,
        }];
        let NoticeOutcome::Posted { message_id, roles } = notify(&mut board, root, &d1) else {
            panic!("expected a posted notice");
        };
        assert_eq!(roles, lead_differs);
        let msg = board.get_message(message_id).unwrap().unwrap();
        assert!(msg.body.starts_with(NOTICE_HEADLINE), "{}", msg.body);
        assert!(
            msg.body.contains("`lead` (baseline differs)"),
            "{}",
            msg.body
        );
        assert!(msg.body.contains(&d1.fingerprint()), "{}", msg.body);
        assert!(msg.body.contains("`ab` 9.9.9"), "{}", msg.body);
        assert_eq!(director_wakes(&board), 1);

        let again = notify(&mut board, root, &d1);
        assert_eq!(
            again,
            NoticeOutcome::AlreadyNotified {
                roles: lead_differs.clone()
            }
        );
        assert!(again.log_line().unwrap().contains("already notified"));
        assert_eq!(intake_count(&board), 1);

        // A new embedded set posts again while the old upgrade is still pending.
        let d2 = dist("lead v2\n");
        assert!(matches!(
            notify(&mut board, root, &d2),
            NoticeOutcome::Posted { .. }
        ));
        assert_eq!(intake_count(&board), 2);

        // Baseline matches the distribution: rows are cleared, no post.
        install_skills(&tree, &d2, true).unwrap();
        assert_eq!(
            notify(&mut board, root, &d2),
            NoticeOutcome::Current { cleared: 2 }
        );
        assert!(
            board
                .skill_upgrade_notice_fingerprints(NoticeScope::Shared)
                .unwrap()
                .is_empty()
        );
        assert_eq!(intake_count(&board), 2);
    }

    #[test]
    fn personal_notice_is_local_dedupes_and_clears_when_current() {
        let (tmp, mut board) = setup();
        let root = tmp.path();
        let tree = SkillTree::personal(root);
        let d1 = dist("lead v1\n");
        install_skills(&tree, &d1, false).unwrap();
        // A drifted shared baseline in the same checkout is never consulted.
        let shared = SkillTree::shared(root);
        install_skills(&shared, &d1, false).unwrap();
        stale_lead(&shared);
        let current = notify_personal(&mut board, root, &d1);
        assert_eq!(current.outcome, NoticeOutcome::Current { cleared: 0 });
        assert_eq!(current.log_line(), None);

        stale_lead(&tree);
        let wakes = director_wakes(&board);
        let posted = notify_personal(&mut board, root, &d1);
        let NoticeOutcome::Posted { message_id, .. } = &posted.outcome else {
            panic!("expected a posted notice: {posted:?}");
        };
        let msg = board.get_message(*message_id).unwrap().unwrap();
        assert_eq!(msg.channel_id, "general");
        assert_eq!(msg.author, "system");
        assert!(msg.body.starts_with(LOCAL_NOTICE_HEADLINE), "{}", msg.body);
        assert!(!msg.body.starts_with(NOTICE_HEADLINE), "{}", msg.body);
        for needle in [
            "`ab skills upgrade`",
            "`ab skills upgrade --check`",
            "no ticket, build, commit or PR",
            "Director: take no action unless the user asks",
            "`lead` (baseline differs)",
            &d1.fingerprint(),
            &tree.live_dir().display().to_string(),
        ] {
            assert!(msg.body.contains(needle), "lacks `{needle}`:\n{}", msg.body);
        }
        // No Director wake, nothing in `#intake`.
        assert_eq!(director_wakes(&board), wakes);
        assert_eq!(intake_count(&board), 0);
        let line = posted.log_line().unwrap();
        assert!(
            line.starts_with("[ab up] personal skill upgrade pending (lead); run `ab skills upgrade`, then `ab skills upgrade --check`; posted #general notice #"),
            "{line}"
        );
        assert_eq!(
            board
                .skill_upgrade_notice_fingerprints(NoticeScope::Personal)
                .unwrap(),
            vec![format!("personal:{}", d1.fingerprint())]
        );
        assert!(
            board
                .skill_upgrade_notice_fingerprints(NoticeScope::Shared)
                .unwrap()
                .is_empty()
        );

        // Dedupe.
        let again = notify_personal(&mut board, root, &d1);
        assert!(
            matches!(again.outcome, NoticeOutcome::AlreadyNotified { .. }),
            "{again:?}"
        );
        assert!(again.log_line().unwrap().contains("already notified"));
        assert_eq!(channel_count(&board, "general"), 1);

        // Current: personal rows are cleared.
        install_skills(&tree, &d1, true).unwrap();
        let cleared = notify_personal(&mut board, root, &d1);
        assert_eq!(cleared.outcome, NoticeOutcome::Current { cleared: 1 });
        assert!(
            cleared
                .log_line()
                .unwrap()
                .starts_with("[ab up] personal skills match the embedded defaults")
        );
        assert!(
            board
                .skill_upgrade_notice_fingerprints(NoticeScope::Personal)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn personal_and_shared_rows_are_isolated() {
        let (tmp, mut board) = setup();
        let root = tmp.path();
        let d = dist("lead v1\n");
        let shared = SkillTree::shared(root);
        let personal = SkillTree::personal(root);
        install_skills(&shared, &d, false).unwrap();
        install_skills(&personal, &d, false).unwrap();
        stale_lead(&shared);
        stale_lead(&personal);
        // The same fingerprint posts once per scope.
        assert!(matches!(
            notify(&mut board, root, &d),
            NoticeOutcome::Posted { .. }
        ));
        assert!(matches!(
            notify_personal(&mut board, root, &d).outcome,
            NoticeOutcome::Posted { .. }
        ));
        // Each clear leaves the other scope's row.
        install_skills(&personal, &d, true).unwrap();
        assert_eq!(
            notify_personal(&mut board, root, &d).outcome,
            NoticeOutcome::Current { cleared: 1 }
        );
        assert_eq!(
            board
                .skill_upgrade_notice_fingerprints(NoticeScope::Shared)
                .unwrap(),
            vec![d.fingerprint()]
        );
        stale_lead(&personal);
        assert!(matches!(
            notify_personal(&mut board, root, &d).outcome,
            NoticeOutcome::Posted { .. }
        ));
        install_skills(&shared, &d, true).unwrap();
        assert_eq!(
            notify(&mut board, root, &d),
            NoticeOutcome::Current { cleared: 1 }
        );
        assert_eq!(
            board
                .skill_upgrade_notice_fingerprints(NoticeScope::Personal)
                .unwrap(),
            vec![format!("personal:{}", d.fingerprint())]
        );
    }

    #[test]
    fn takeover_between_detection_and_mutation_writes_nothing() {
        for kind in [LayoutKind::Shared, LayoutKind::Personal] {
            let (tmp, mut board) = setup();
            let root = tmp.path();
            let tree = layout(root, kind).skill_tree();
            let scope = NoticeScope::of(kind);
            let d = dist("lead v1\n");
            install_skills(&tree, &d, false).unwrap();
            stale_lead(&tree);

            // Post path.
            let detection = pending_upgrade(&tree, &d);
            set_supervisor(&board, "sup|other");
            let wakes = director_wakes(&board);
            let out = apply_detection(&mut board, ME, &tree, &d, "9.9.9", detection);
            assert_eq!(out, NoticeOutcome::Fenced);
            let line = ScopedNotice {
                scope,
                outcome: out,
            }
            .log_line()
            .unwrap();
            match kind {
                LayoutKind::Shared => {
                    assert_eq!(line, "[ab up] skill upgrade notice fenced: skipped")
                }
                LayoutKind::Personal => assert_eq!(
                    line,
                    "[ab up] personal skill upgrade notice fenced: skipped"
                ),
            }
            assert_eq!(intake_count(&board), 0);
            assert_eq!(channel_count(&board, "general"), 0);
            assert_eq!(director_wakes(&board), wakes);
            assert!(
                board
                    .skill_upgrade_notice_fingerprints(scope)
                    .unwrap()
                    .is_empty()
            );

            // Clear path: an existing row survives a fenced clear.
            set_supervisor(&board, ME);
            assert!(matches!(
                notify_in(&mut board, root, kind, &d).outcome,
                NoticeOutcome::Posted { .. }
            ));
            install_skills(&tree, &d, true).unwrap();
            let detection = pending_upgrade(&tree, &d);
            assert_eq!(detection.as_ref().unwrap().len(), 0);
            set_supervisor(&board, "sup|other");
            assert_eq!(
                apply_detection(&mut board, ME, &tree, &d, "9.9.9", detection),
                NoticeOutcome::Fenced
            );
            assert_eq!(
                board
                    .skill_upgrade_notice_fingerprints(scope)
                    .unwrap()
                    .len(),
                1
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn detection_fault_keeps_existing_rows_and_posts_nothing() {
        for kind in [LayoutKind::Shared, LayoutKind::Personal] {
            let (tmp, mut board) = setup();
            let root = tmp.path();
            let tree = layout(root, kind).skill_tree();
            let scope = NoticeScope::of(kind);
            let channel = scope.channel();
            let d = dist("lead v1\n");
            install_skills(&tree, &d, false).unwrap();
            stale_lead(&tree);
            assert!(matches!(
                notify_in(&mut board, root, kind, &d).outcome,
                NoticeOutcome::Posted { .. }
            ));
            // Replace the baseline leaf with a symlink to a byte-equal file.
            let leaf = root.join(tree.pristine_rel()).join("ab-lead/SKILL.md");
            fs::write(root.join("elsewhere.md"), "lead v1\n").unwrap();
            fs::remove_file(&leaf).unwrap();
            std::os::unix::fs::symlink(root.join("elsewhere.md"), &leaf).unwrap();
            let out = notify_in(&mut board, root, kind, &d);
            assert!(matches!(out.outcome, NoticeOutcome::Fault(_)), "{out:?}");
            let prefix = match kind {
                LayoutKind::Shared => "[ab up] skill upgrade detection fault:",
                LayoutKind::Personal => "[ab up] personal skill upgrade detection fault:",
            };
            assert!(out.log_line().unwrap().starts_with(prefix));
            assert_eq!(
                board
                    .skill_upgrade_notice_fingerprints(scope)
                    .unwrap()
                    .len(),
                1
            );
            assert_eq!(channel_count(&board, channel), 1);
        }
    }
}
