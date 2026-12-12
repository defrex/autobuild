//! Skill-upgrade detection in `ab up` (ADR 017 §4.1, `docs/design/runtime.md` §4).
//!
//! At startup (after the finalizer pass, so an upgrade build that just landed is not reported
//! as still pending) the Supervisor compares the embedded default skills with the pristine
//! baseline. If they differ it posts one self-contained `#intake` notice per embedded
//! distribution fingerprint and wakes the Director. There is no binary hot-reload path today; a
//! replaced `ab` binary needs an `ab up` restart. Any future binary-reload path should call
//! [`notify_skill_upgrade_if_pending`] too.

use std::path::Path;

use anyhow::Result;

use crate::board::Board;
use crate::board::forge::Guarded;
use crate::skill_upgrade::procedure::skill_upgrade_notice_body;
use crate::skill_upgrade::{RoleDrift, pending_upgrade};
use crate::skills::SkillDistribution;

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

impl NoticeOutcome {
    /// The `ab up` log line for this outcome (`None` when current and nothing was cleared).
    pub fn log_line(&self) -> Option<String> {
        let roles = |roles: &[RoleDrift]| {
            roles
                .iter()
                .map(RoleDrift::role)
                .collect::<Vec<_>>()
                .join(", ")
        };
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
                roles(r)
            )),
            Self::AlreadyNotified { roles: r } => Some(format!(
                "[ab up] skill upgrade pending ({}); already notified",
                roles(r)
            )),
            Self::Fenced => Some("[ab up] skill upgrade notice fenced: skipped".to_string()),
            Self::Fault(err) => Some(format!("[ab up] skill upgrade detection fault: {err}")),
        }
    }
}

/// Detects a pending skill upgrade under `repo_root` and posts or clears the `#intake` notice
/// under the `holder` ownership guard. Never fails: faults are reported in the outcome and leave
/// the dedupe state untouched.
pub(crate) fn notify_skill_upgrade_if_pending(
    board: &mut Board,
    holder: &str,
    repo_root: &Path,
    dist: &SkillDistribution,
    version: &str,
) -> NoticeOutcome {
    let detection = pending_upgrade(repo_root, dist);
    apply_detection(board, holder, dist, version, detection)
}

/// The mutation half of [`notify_skill_upgrade_if_pending`] (split for takeover tests).
fn apply_detection(
    board: &mut Board,
    holder: &str,
    dist: &SkillDistribution,
    version: &str,
    detection: Result<Vec<RoleDrift>>,
) -> NoticeOutcome {
    let drift = match detection {
        Ok(drift) => drift,
        Err(err) => return NoticeOutcome::Fault(format!("{err:#}")),
    };
    if drift.is_empty() {
        return match board.clear_skill_upgrade_notices(Some(holder)) {
            Ok(Guarded::Done(cleared)) => NoticeOutcome::Current { cleared },
            Ok(Guarded::Fenced) => NoticeOutcome::Fenced,
            Err(err) => NoticeOutcome::Fault(format!("{err:#}")),
        };
    }
    let fingerprint = dist.fingerprint();
    let body = skill_upgrade_notice_body(version, &fingerprint, &drift);
    match board.post_skill_upgrade_notice_once(Some(holder), &fingerprint, version, &body) {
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
    use crate::skill_upgrade::DriftKind;
    use crate::skills::{install_skills, pristine_root_rel};
    use rusqlite::params;
    use std::fs;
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

    fn intake_count(board: &Board) -> usize {
        board
            .read_messages(Some("intake"), None, None, 100)
            .unwrap()
            .len()
    }

    fn director_wakes(board: &Board) -> usize {
        board.list_pending_wakes(Some("director")).unwrap().len()
    }

    fn stale_lead(root: &Path) {
        let path = root.join(pristine_root_rel()).join("ab-lead/SKILL.md");
        fs::write(path, "old lead\n").unwrap();
    }

    fn notify(board: &mut Board, root: &Path, d: &SkillDistribution) -> NoticeOutcome {
        notify_skill_upgrade_if_pending(board, ME, root, d, "9.9.9")
    }

    #[test]
    fn posts_dedupes_reposts_for_new_defaults_and_clears_when_current() {
        let (tmp, mut board) = setup();
        let root = tmp.path();
        let d1 = dist("lead v1\n");
        install_skills(&crate::skills::SkillTree::shared(root), &d1, false).unwrap();
        assert_eq!(
            notify(&mut board, root, &d1),
            NoticeOutcome::Current { cleared: 0 }
        );
        assert_eq!(notify(&mut board, root, &d1).log_line(), None);

        stale_lead(root);
        let lead_differs = vec![RoleDrift {
            skill: "ab-lead".into(),
            kind: DriftKind::Differs,
        }];
        let NoticeOutcome::Posted { message_id, roles } = notify(&mut board, root, &d1) else {
            panic!("expected a posted notice");
        };
        assert_eq!(roles, lead_differs);
        let msg = board.get_message(message_id).unwrap().unwrap();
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
        install_skills(&crate::skills::SkillTree::shared(root), &d2, true).unwrap();
        assert_eq!(
            notify(&mut board, root, &d2),
            NoticeOutcome::Current { cleared: 2 }
        );
        assert!(
            board
                .skill_upgrade_notice_fingerprints()
                .unwrap()
                .is_empty()
        );
        assert_eq!(intake_count(&board), 2);
    }

    #[test]
    fn takeover_between_detection_and_mutation_writes_nothing() {
        let (tmp, mut board) = setup();
        let root = tmp.path();
        let d = dist("lead v1\n");
        install_skills(&crate::skills::SkillTree::shared(root), &d, false).unwrap();
        stale_lead(root);

        // Post path.
        let detection = pending_upgrade(root, &d);
        set_supervisor(&board, "sup|other");
        let wakes = director_wakes(&board);
        let out = apply_detection(&mut board, ME, &d, "9.9.9", detection);
        assert_eq!(out, NoticeOutcome::Fenced);
        assert_eq!(
            out.log_line().unwrap(),
            "[ab up] skill upgrade notice fenced: skipped"
        );
        assert_eq!(intake_count(&board), 0);
        assert_eq!(director_wakes(&board), wakes);
        assert!(
            board
                .skill_upgrade_notice_fingerprints()
                .unwrap()
                .is_empty()
        );

        // Clear path: an existing row survives a fenced clear.
        set_supervisor(&board, ME);
        assert!(matches!(
            notify(&mut board, root, &d),
            NoticeOutcome::Posted { .. }
        ));
        install_skills(&crate::skills::SkillTree::shared(root), &d, true).unwrap();
        let detection = pending_upgrade(root, &d);
        assert_eq!(detection.as_ref().unwrap().len(), 0);
        set_supervisor(&board, "sup|other");
        assert_eq!(
            apply_detection(&mut board, ME, &d, "9.9.9", detection),
            NoticeOutcome::Fenced
        );
        assert_eq!(board.skill_upgrade_notice_fingerprints().unwrap().len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn detection_fault_keeps_existing_rows_and_posts_nothing() {
        let (tmp, mut board) = setup();
        let root = tmp.path();
        let d = dist("lead v1\n");
        install_skills(&crate::skills::SkillTree::shared(root), &d, false).unwrap();
        stale_lead(root);
        assert!(matches!(
            notify(&mut board, root, &d),
            NoticeOutcome::Posted { .. }
        ));
        // Replace the baseline leaf with a symlink to a byte-equal file.
        let leaf = root.join(pristine_root_rel()).join("ab-lead/SKILL.md");
        fs::write(root.join("elsewhere.md"), "lead v1\n").unwrap();
        fs::remove_file(&leaf).unwrap();
        std::os::unix::fs::symlink(root.join("elsewhere.md"), &leaf).unwrap();
        let out = notify(&mut board, root, &d);
        assert!(matches!(out, NoticeOutcome::Fault(_)), "{out:?}");
        assert!(
            out.log_line()
                .unwrap()
                .starts_with("[ab up] skill upgrade detection fault:")
        );
        assert_eq!(board.skill_upgrade_notice_fingerprints().unwrap().len(), 1);
        assert_eq!(intake_count(&board), 1);
    }
}
