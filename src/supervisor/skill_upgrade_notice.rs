//! Tiered skill upgrades after the startup finalizer pass (ADR 030 §3).
//! Personal upgrades stay local. Only shared agent work goes to intake.

use crate::{
    board::mechanical_upgrade::MechanicalUpgradePr as Pr, skill_upgrade as skills, upgrade::landing,
};
use anyhow::{Context, Result, ensure};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use crate::board::Board;
use crate::board::forge::Guarded;
use crate::board::skill_upgrade::NoticeScope;
use crate::config::Layout;
use crate::skill_upgrade::procedure::{personal_notice_body, skill_upgrade_notice_body};
use crate::skill_upgrade::{RoleDrift, pending_upgrade};
use crate::skills::{SkillDistribution, SkillTree};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoticeOutcome {
    Busy,
    Retry(String),
    Mechanical(String),
    /// The baseline matches the embedded defaults; `cleared` stale dedupe rows were removed.
    Current {
        cleared: usize,
    },
    Posted {
        message_id: i64,
        roles: Vec<RoleDrift>,
    },
    /// A notice for this embedded distribution was already posted.
    AlreadyNotified {
        roles: Vec<RoleDrift>,
    },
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
    pub(super) fn retry(&self) -> bool {
        matches!(self, Self::Busy | Self::Retry(_))
    }
    /// The shared `ab up` log line for this outcome (`None` when current and nothing was
    /// cleared).
    pub fn log_line(&self) -> Option<String> {
        match self {
            Self::Retry(e) => Some(format!(
                "[ab up] retrying skill upgrade after transient failure: {e}"
            )),
            Self::Busy => Some("[ab up] skill upgrade deferred while lock busy".into()),
            Self::Mechanical(s) => Some(format!("[ab up] mechanical skill upgrade {s}")),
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
            Self::Retry(e) => Some(format!(
                "[ab up] retrying skill upgrade after transient failure: {e}"
            )),
            Self::Busy => Some("[ab up] skill upgrade deferred while lock busy".into()),
            Self::Mechanical(s) => Some(format!("[ab up] mechanical skill upgrade {s}")),
            Self::Current { cleared: 0 } => None,
            Self::Current { cleared } => Some(format!(
                "[ab up] personal skills match the embedded defaults; cleared {cleared} personal skill upgrade notice record(s)"
            )),
            Self::Posted {
                message_id,
                roles: r,
            } => Some(format!(
                "[ab up] personal skill upgrade ({}); posted #general notice #{message_id}",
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
    home: Option<&std::path::Path>,
    stop: Arc<AtomicBool>,
) -> ScopedNotice {
    let tree = layout.skill_tree();
    let scope = NoticeScope::of(tree.kind());
    let root = tree.root();
    let detect = || -> Result<NoticeOutcome> {
        // A current or never-vendored checkout must not even create a lock file.
        // Repeat the read after acquiring the lock before acting on any drift.
        let inspect = || -> Result<_> {
            let roles = pending_upgrade(&tree, dist)?;
            if roles.is_empty()
                && !dist.skills().any(|s| {
                    tree.live_dir().join(s).exists()
                        || root.join(tree.pristine_rel()).join(s).exists()
                })
            {
                return Ok(None);
            }
            Ok(Some((roles, skills::plan(&tree, dist, root)?)))
        };
        if !board.upgrade_guard(Some(holder), None)? || stop.load(Ordering::SeqCst) {
            return Ok(NoticeOutcome::Fenced);
        }
        let Some((_, initial)) = inspect()? else {
            return Ok(NoticeOutcome::Current { cleared: 0 });
        };
        if initial.tier == 0 {
            return Ok(apply_detection(
                board,
                holder,
                &tree,
                dist,
                version,
                Ok(vec![]),
            ));
        }
        let Some(lock) = landing::lock(root, Duration::ZERO)? else {
            return Ok(NoticeOutcome::Busy);
        };
        if !board.upgrade_guard(Some(holder), None)? || stop.load(Ordering::SeqCst) {
            return Ok(NoticeOutcome::Fenced);
        }
        let Some((roles, plan)) = inspect()? else {
            return Ok(NoticeOutcome::Current { cleared: 0 });
        };
        if plan.tier == 0 {
            return Ok(apply_detection(
                board,
                holder,
                &tree,
                dist,
                version,
                Ok(vec![]),
            ));
        }
        if board
            .skill_upgrade_notice_fingerprints(scope)?
            .contains(&scope.key(&plan.fingerprint))
            || (scope == NoticeScope::Shared
                && board
                    .pending_upgrades()?
                    .iter()
                    .any(|p| p.fingerprint == plan.fingerprint))
        {
            return Ok(NoticeOutcome::AlreadyNotified { roles });
        }
        if scope == NoticeScope::Personal {
            if !board.upgrade_guard(Some(holder), None)? {
                return Ok(NoticeOutcome::Fenced);
            }
            let applied = skills::upgrade(&tree, dist, root)?;
            let mut notes = applied.warnings;
            if !plan.auto_merged_skills.is_empty() {
                notes.push(format!(
                    "Auto-merged skills: {}",
                    plan.auto_merged_skills.join(", ")
                ))
            }
            for f in &plan.files {
                if matches!(
                    f.outcome,
                    skills::Outcome::Blocked
                        | skills::Outcome::Released
                        | skills::Outcome::Conflicted
                ) || f.customization_only == Some(false)
                {
                    notes.push(format!("{}/{} ({})", f.skill, f.file, f.outcome.as_str()))
                }
            }
            if plan.tier == 1 {
                match skills::check(&tree, dist, Some(root)) {
                    Ok(c) if applied.ok && c.ok && c.violations.is_empty() => {
                        notes.push("Applied and checked personal skills.".into())
                    }
                    result => notes.push(format!("Personal upgrade needs attention: {result:?}")),
                }
            }
            if !board.upgrade_guard(Some(holder), None)? || stop.load(Ordering::SeqCst) {
                return Ok(NoticeOutcome::Fenced);
            }
            if let Some(home) = home.filter(|h| h.is_absolute())
                && let Err(e) = refresh(home)
            {
                notes.push(e.to_string());
            }
            let body = format!(
                "{}\n{}",
                personal_notice_body(version, &plan.fingerprint, &roles, &tree.live_dir()),
                notes.join("\n")
            );
            return Ok(
                match board.post_skill_upgrade_notice_once(
                    Some(holder),
                    scope,
                    &plan.fingerprint,
                    version,
                    &body,
                )? {
                    Guarded::Done(Some(m)) => NoticeOutcome::Posted {
                        message_id: m.id,
                        roles,
                    },
                    Guarded::Done(None) => NoticeOutcome::AlreadyNotified { roles },
                    Guarded::Fenced => NoticeOutcome::Fenced,
                },
            );
        }
        if plan.tier == 2 {
            return Ok(apply_detection(
                board,
                holder,
                &tree,
                dist,
                version,
                Ok(roles),
            ));
        }
        let config = layout.load()?;
        let mut ctx = landing::Landing {
            route: crate::upgrade::EscalationRoute::Intake,
            escalation_reason: None,
            shared: true,
            root,
            config: &config,
            board: Some(board),
            holder: Some(holder),
            stop,
            lock: &lock,
        };
        let mut p = Pr {
            branch: format!("ab/upgrade-skills-{version}"),
            version: version.into(),
            fingerprint: plan.fingerprint,
            kind: "skills_only".into(),
            status: "opening".into(),
            target_branch: config.base_branch.clone(),
            ..Default::default()
        };
        let result = shared(&mut ctx, &mut p, dist);
        if result.is_err()
            && (ctx.stop.load(Ordering::SeqCst)
                || !ctx
                    .board
                    .as_deref_mut()
                    .unwrap()
                    .upgrade_guard(Some(holder), None)?)
        {
            return Ok(NoticeOutcome::Fenced);
        }
        match result {
            Err(e) if e.is::<landing::Deferred>() => {
                Ok(match e.downcast_ref::<landing::Deferred>() {
                    Some(landing::Deferred::Busy) => NoticeOutcome::Busy,
                    _ => NoticeOutcome::Retry(format!("{e:#}")),
                })
            }
            Ok(outcome) => Ok(NoticeOutcome::Mechanical(outcome.as_str().into())),
            Err(e) if p.id == 0 => {
                ctx.guard()?;
                let body = format!(
                    "{}\nMechanical landing failed on {}: {}",
                    skill_upgrade_notice_body(version, &p.fingerprint, &roles),
                    p.branch,
                    crate::forge::ForgeText(&format!("{e:#}"))
                );
                match board.post_skill_upgrade_notice_once(
                    Some(holder),
                    scope,
                    &p.fingerprint,
                    version,
                    &body,
                )? {
                    Guarded::Done(Some(m)) => Ok(NoticeOutcome::Posted {
                        message_id: m.id,
                        roles,
                    }),
                    Guarded::Done(None) => Ok(NoticeOutcome::AlreadyNotified { roles }),
                    Guarded::Fenced => Ok(NoticeOutcome::Fenced),
                }
            }
            Err(e) => Err(e),
        }
    };
    ScopedNotice {
        scope,
        outcome: detect().unwrap_or_else(|e| NoticeOutcome::Fault(format!("{e:#}"))),
    }
}

fn refresh(home: &std::path::Path) -> Result<()> {
    use crate::external_skills::user;
    if !user::is_installed(home) {
        return Ok(());
    }
    let all = SkillDistribution::non_role();
    let mut files = vec![];
    for s in all.skills() {
        if home.join(".agents/skills").join(s).exists() {
            for (rel, data) in all.files(s).unwrap() {
                files.push((s, rel.as_str(), data.as_slice()));
            }
        }
    }
    if !files.is_empty() {
        let report = user::install(
            home,
            &SkillDistribution::from_files(files),
            home.join(".claude").is_dir(),
            false,
        )?;
        ensure!(
            report.ok,
            "Some user-level edits were preserved. Review ab skills install --user."
        );
    }
    Ok(())
}

fn shared(
    ctx: &mut landing::Landing<'_>,
    p: &mut Pr,
    dist: &SkillDistribution,
) -> Result<crate::upgrade::Outcome> {
    let root = ctx.root;
    let dir = crate::config::isolated_worktrees_root(root, &crate::config::state_home()?).join(
        format!("_upgrade-skills-{}-{}", p.version, uuid::Uuid::new_v4()),
    );
    std::fs::create_dir_all(dir.parent().unwrap())?;
    ensure!(!dir.exists(), "existing upgrade worktree");
    let path = dir.to_str().context("invalid worktree path")?;
    p.base_sha = ctx.git(
        root,
        &["rev-parse", &format!("refs/heads/{}", p.target_branch)],
    )?;
    // Prepare detached so no branch exists until the commit passes validation.
    ctx.guard()?;
    let result = (|| {
        ctx.git(root, &["worktree", "add", "--detach", path, &p.base_sha])?;
        let tree = SkillTree::shared(&dir);
        let plan = skills::plan(&tree, dist, root)?;
        ensure!(
            plan.tier == 1 && plan.fingerprint == p.fingerprint,
            "base skills differ from mechanical plan"
        );
        ctx.guard()?;
        let applied = skills::upgrade(&tree, dist, root)?;
        ensure!(applied.ok, "skill apply failed");
        ctx.guard()?;
        if applied.wrote_live() && crate::skills::should_sync_claude_skills(&dir, Some(ctx.config))
        {
            crate::skills::sync_claude_skills(&dir, false)?;
        }
        let check = skills::check(&tree, dist, Some(root))?;
        ensure!(
            check.ok && check.violations.is_empty(),
            "skill check failed"
        );
        p.auto_merged_skills = plan.auto_merged_skills.clone();
        ctx.commit(p, &dir, &serde_json::to_value(plan)?)
    })();
    let cleanup = if dir.exists() {
        ctx.cleanup_git(&["worktree", "remove", "--force", path])
            .map(|_| ())
    } else {
        Ok(())
    };
    if let Err(e) = result {
        if let Err(warning) = cleanup {
            eprintln!("[ab up] upgrade worktree cleanup failed: {warning:#}");
        }
        return Err(e);
    }
    cleanup?;
    let reference = format!("refs/heads/{}", p.branch);
    ctx.create_branch(p)?;
    let outcome = ctx.land(p);
    // Never remove a reserved or manually actionable branch. Compare the exact
    // object so an intervening edit cannot be lost.
    if p.id == 0
        && (p.status == "landed"
            || outcome
                .as_ref()
                .is_err_and(|e| e.is::<landing::Deferred>() || ctx.guard().is_err()))
        && let Err(e) = ctx.cleanup_git(&["update-ref", "-d", &reference, &p.head_sha])
    {
        eprintln!("[ab up] upgrade branch cleanup failed: {e:#}");
    }
    outcome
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
        if tree.kind() == LayoutKind::Shared {
            fs::write(tree.live_dir().join("ab-lead/SKILL.md"), "local lead\n").unwrap();
        } else {
            fs::write(tree.live_dir().join("ab-lead/SKILL.md"), "old lead\n").unwrap();
        }
    }

    fn notify_in(
        board: &mut Board,
        root: &Path,
        kind: LayoutKind,
        d: &SkillDistribution,
    ) -> ScopedNotice {
        notify_skill_upgrade_if_pending(
            board,
            ME,
            &layout(root, kind),
            d,
            "9.9.9",
            None,
            Arc::default(),
        )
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
            line.starts_with("[ab up] personal skill upgrade (lead); posted #general notice #"),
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

        assert!(skills::check(&tree, &d1, Some(root)).unwrap().ok);
        assert!(msg.body.contains("Applied and checked"));
        // Current on restart, no further post.
        assert_eq!(channel_count(&board, "general"), 1);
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

    #[test]
    fn personal_conflict_keeps_original_and_applies_sibling_once() {
        let (tmp, mut board) = setup();
        let root = tmp.path();
        let tree = SkillTree::personal(root);
        install_skills(&tree, &dist("base\n"), false).unwrap();
        let lead = tree.live_dir().join("ab-lead/SKILL.md");
        fs::write(&lead, "local\n").unwrap();
        let next = SkillDistribution::from_files([
            ("ab-lead", "SKILL.md", "incoming\n"),
            ("ab-tester", "SKILL.md", "new tester\n"),
        ]);
        let first = notify_personal(&mut board, root, &next);
        assert!(
            matches!(first.outcome, NoticeOutcome::Posted { .. }),
            "{first:?}"
        );
        assert_eq!(fs::read_to_string(lead).unwrap(), "local\n");
        assert_eq!(
            fs::read_to_string(tree.live_dir().join("ab-tester/SKILL.md")).unwrap(),
            "new tester\n"
        );
        assert!(skills::unresolved_evidence(root, LayoutKind::Personal).unwrap());
        assert!(matches!(
            notify_personal(&mut board, root, &next).outcome,
            NoticeOutcome::AlreadyNotified { .. }
        ));
        let msgs = board
            .read_messages(Some("general"), None, None, 100)
            .unwrap();
        assert_eq!(msgs.len(), 1);
        assert!(msgs[0].body.contains("ab-lead/SKILL.md (conflicted)"));
        assert_eq!(director_wakes(&board), 0);
        assert_eq!(intake_count(&board), 0);
    }

    #[test]
    fn personal_startup_refreshes_installed_user_skills_at_both_tiers() {
        for conflict in [false, true] {
            let (tmp, mut board) = setup();
            let home = TempDir::new().unwrap();
            let tree = SkillTree::personal(tmp.path());
            install_skills(&tree, &dist("old\n"), false).unwrap();
            if conflict {
                fs::write(tree.live_dir().join("ab-lead/SKILL.md"), "local\n").unwrap();
            }
            let all = SkillDistribution::non_role();
            let first = all.skills().next().unwrap();
            let old = SkillDistribution::from_files([(first, "SKILL.md", "old")]);
            crate::external_skills::user::install(home.path(), &old, false, false).unwrap();
            let next = dist("new\n");
            assert_eq!(
                skills::plan(&tree, &next, tmp.path()).unwrap().tier,
                if conflict { 2 } else { 1 }
            );
            let notice = notify_skill_upgrade_if_pending(
                &mut board,
                ME,
                &layout(tmp.path(), LayoutKind::Personal),
                &next,
                "9.9.9",
                Some(home.path()),
                Arc::default(),
            );
            assert!(matches!(notice.outcome, NoticeOutcome::Posted { .. }));
            assert_eq!(
                fs::read(
                    home.path()
                        .join(".agents/skills")
                        .join(first)
                        .join("SKILL.md")
                )
                .unwrap(),
                all.file(first, "SKILL.md").unwrap()
            );
        }
    }

    #[test]
    fn user_refresh_respects_partial_install_and_edits() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path();
        refresh(home).unwrap();
        assert!(!home.join(".agents").exists());
        let all = SkillDistribution::non_role();
        let mut names = all.skills();
        let first = names.next().unwrap();
        let absent = names.next().unwrap();
        let old = SkillDistribution::from_files([(first, "SKILL.md", "old")]);
        crate::external_skills::user::install(home, &old, false, false).unwrap();
        refresh(home).unwrap();
        let live = home.join(".agents/skills");
        let path = live.join(first).join("SKILL.md");
        assert_eq!(
            fs::read(&path).unwrap(),
            all.file(first, "SKILL.md").unwrap()
        );
        assert!(!live.join(absent).exists());
        fs::write(&path, "local").unwrap();
        let _ = refresh(home);
        assert_eq!(fs::read_to_string(path).unwrap(), "local");
    }

    fn git(root: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?} {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn repo(root: &Path, forge: &str) {
        git(root, &["init", "-q", "-b", "main"]);
        git(root, &["config", "user.name", "Test"]);
        git(root, &["config", "user.email", "test@example.com"]);
        fs::write(root.join(".gitignore"), "board.db*\n.autobuild/\n").unwrap();
        fs::write(
            root.join("autobuild.toml"),
            format!("base_branch='main'\n{forge}"),
        )
        .unwrap();
        install_skills(&SkillTree::shared(root), &dist("old\n"), false).unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "base"]);
    }

    fn custom_merge(root: &Path) -> SkillDistribution {
        let old = "old\n\n## Repository Customizations\n\nbase\n";
        install_skills(&SkillTree::shared(root), &dist(old), true).unwrap();
        fs::write(
            root.join(".agents/skills/ab-lead/SKILL.md"),
            old.replace("base", "mine"),
        )
        .unwrap();
        git(root, &["commit", "-qam", "customize"]);
        dist(&old.replace("old", "incoming"))
    }

    #[test]
    fn local_merge_busy_retries_then_posts_one_fyi() {
        let (tmp, mut board) = setup();
        let root = tmp.path();
        repo(root, "");
        let next = custom_merge(root);
        board
            .upgrade_target(None, "merge:main", "other", true)
            .unwrap();
        assert_eq!(notify(&mut board, root, &next), NoticeOutcome::Busy);
        assert_eq!(director_wakes(&board), 0);
        assert!(git(root, &["branch", "--list", "ab/upgrade-*"]).is_empty());
        board
            .upgrade_target(None, "merge:main", "other", false)
            .unwrap();
        assert_eq!(
            notify(&mut board, root, &next),
            NoticeOutcome::Mechanical("upgraded".into())
        );
        assert_eq!(director_wakes(&board), 1);
        assert!(
            board
                .read_messages(Some("general"), None, None, 10)
                .unwrap()[0]
                .body
                .contains("FYI auto-merged skills: ab-lead")
        );
    }

    #[test]
    fn fenced_checkout_removes_owned_worktree_and_allows_successor() {
        use std::os::unix::fs::PermissionsExt;
        let (tmp, mut board) = setup();
        let root = tmp.path();
        repo(root, "");
        let hook = root.join(".git/hooks/post-checkout");
        // Simulate a current Board writer taking the lease during checkout.
        fs::write(
            &hook,
            format!(
                r#"#!/bin/sh
python3 - <<'PY'
import sqlite3
with sqlite3.connect('{}') as db:
    db.create_function("ab_change_writer_v6", 0, lambda: 1)
    db.execute("UPDATE leases SET holder='other' WHERE resource='supervisor'")
PY
"#,
                root.join("board.db").display()
            ),
        )
        .unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        let next = dist("new\n");
        assert_eq!(notify(&mut board, root, &next), NoticeOutcome::Fenced);
        assert_eq!(git(root, &["worktree", "list"]).lines().count(), 1);
        assert!(git(root, &["branch", "--list", "ab/upgrade-*"]).is_empty());
        assert_eq!(intake_count(&board), 0);
        fs::remove_file(hook).unwrap();
        set_supervisor(&board, ME);
        assert_eq!(
            notify(&mut board, root, &next),
            NoticeOutcome::Mechanical("upgraded".into())
        );
    }

    #[test]
    fn local_landing_guards_checkout_and_retries_after_busy_lock() {
        for dirty in [
            "clean",
            "untracked",
            "staged",
            "changed",
            "operation",
            "other",
        ] {
            let (tmp, mut board) = setup();
            let root = tmp.path();
            repo(root, "");
            match dirty {
                "untracked" => fs::write(root.join("mine"), "mine").unwrap(),
                "staged" => {
                    fs::write(root.join("mine"), "mine").unwrap();
                    git(root, &["add", "mine"]);
                }
                "changed" => fs::write(root.join(".gitignore"), "edited").unwrap(),
                "operation" => fs::write(
                    root.join(".git/MERGE_HEAD"),
                    git(root, &["rev-parse", "HEAD"]),
                )
                .unwrap(),
                "other" => {
                    git(root, &["switch", "-c", "other"]);
                }
                _ => {}
            }
            let next = dist("new\n");
            let lock = landing::lock(root, Duration::ZERO).unwrap().unwrap();
            assert_eq!(notify(&mut board, root, &next), NoticeOutcome::Busy);
            drop(lock);
            let result = notify(&mut board, root, &next);
            let clean = dirty == "clean";
            assert_eq!(
                result,
                NoticeOutcome::Mechanical(
                    if clean { "upgraded" } else { "branch_ready" }.to_owned()
                ),
                "{dirty}: {:?}",
                board.read_messages(Some("intake"), None, None, 100)
            );
            assert_eq!(
                git(root, &["show", "HEAD:.agents/skills/ab-lead/SKILL.md"]),
                if clean { "new" } else { "old" }
            );
            if clean {
                assert!(git(root, &["branch", "--list", "ab/upgrade-*"]).is_empty());
            } else {
                assert_eq!(
                    git(
                        root,
                        &[
                            "show",
                            "ab/upgrade-skills-9.9.9:.agents/skills/ab-lead/SKILL.md"
                        ]
                    ),
                    "new"
                );
            }
            assert_eq!(channel_count(&board, "general"), usize::from(!clean));
            assert_eq!(git(root, &["worktree", "list"]).lines().count(), 1);
        }
    }

    #[test]
    fn mechanical_pr_lifecycle_without_builds() {
        for mode in [
            "green",
            "merged_recovery",
            "transient",
            "human",
            "ci",
            "review",
            "conflict",
            "auto",
            "unsupported",
            "closed",
            "drift",
            "legacy",
        ] {
            let (tmp, mut board) = setup();
            let root = tmp.path();
            let remote = TempDir::new().unwrap();
            git(remote.path(), &["init", "--bare", "-q"]);
            let state = remote.path().join("state.json");
            let trace = remote.path().join("trace");
            let mut cmd = vec![
                "python3",
                concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/tests/fixtures/fake_forge_adapter.py"
                ),
                "--remote-repo",
                remote.path().to_str().unwrap(),
                "--state-file",
                state.to_str().unwrap(),
                "--trace-file",
                trace.to_str().unwrap(),
            ];
            match mode {
                "transient" => cmd.extend(["--fail-method", "pr.get", "--fail-count", "1"]),
                "conflict" => cmd.extend(["--merge-mode", "not_mergeable"]),
                "auto" => cmd.extend(["--merge-mode", "queued"]),
                "unsupported" => cmd.extend(["--disable-caps", "create_pr"]),
                _ => {}
            }
            let policy = if mode == "human" { "human" } else { "director" };
            let provider = if mode == "auto" { "github" } else { "command" };
            repo(
                root,
                &format!(
                    "[forge]\nprovider='{provider}'\nmerge_policy='{policy}'\ncommand={cmd:?}\n[forge.github]\nrepo='o/r'\nauto_merge=true\n"
                ),
            );
            git(
                root,
                &["remote", "add", "origin", remote.path().to_str().unwrap()],
            );
            let next = if mode == "human" {
                custom_merge(root)
            } else {
                dist("incoming\n")
            };
            if mode == "transient" {
                assert!(matches!(
                    notify(&mut board, root, &next),
                    NoticeOutcome::Retry(_)
                ));
                assert_eq!(intake_count(&board), 0);
                assert!(board.pending_upgrades().unwrap().is_empty());
            }
            if matches!(mode, "green" | "merged_recovery") {
                board.conn().execute_batch("CREATE TRIGGER fail_bind BEFORE UPDATE ON mechanical_upgrade_prs BEGIN SELECT RAISE(ABORT,'bind interrupted'); END;").unwrap();
            }
            let result = notify(&mut board, root, &next);
            if mode == "unsupported" {
                assert_eq!(intake_count(&board), 1);
                assert_eq!(director_wakes(&board), 1);
                continue;
            }
            if matches!(mode, "green" | "merged_recovery") {
                assert!(matches!(result, NoticeOutcome::Fault(_)));
                board
                    .conn()
                    .execute_batch("DROP TRIGGER fail_bind")
                    .unwrap();
                let mut reservation = board.pending_upgrades().unwrap().pop().unwrap();
                assert_eq!(reservation.status, "opening");
                let config = layout(root, LayoutKind::Shared).load().unwrap();
                let lock = landing::lock(root, Duration::ZERO).unwrap().unwrap();
                set_supervisor(&board, "successor");
                let recover = |b: &mut Board, holder: &str, p: &mut Pr| {
                    landing::Landing {
                        route: crate::upgrade::EscalationRoute::Intake,
                        escalation_reason: None,
                        shared: true,
                        root,
                        board: Some(b),
                        config: &config,
                        holder: Some(holder),
                        stop: Arc::default(),
                        lock: &lock,
                    }
                    .poll(p)
                };
                assert!(recover(&mut board, ME, &mut reservation).is_err());
                assert!(board.list_open_mechanical_upgrade_prs().unwrap().is_empty());
                if mode == "merged_recovery" {
                    let mut data: serde_json::Value =
                        serde_json::from_slice(&fs::read(&state).unwrap()).unwrap();
                    data["prs"]["1"]["merged"] = true.into();
                    data["prs"]["1"]["head_sha"] = "different".into();
                    fs::write(&state, data.to_string()).unwrap();
                    recover(&mut board, "successor", &mut reservation).unwrap();
                    assert_eq!(reservation.status, "merged");
                    assert_eq!(director_wakes(&board), 0);
                    assert!(
                        board
                            .read_messages(Some("general"), None, None, 10)
                            .unwrap()[0]
                            .body
                            .contains("different head")
                    );
                    continue;
                }
                recover(&mut board, "successor", &mut reservation).unwrap();
                set_supervisor(&board, ME);
            } else {
                assert_eq!(
                    result,
                    NoticeOutcome::Mechanical("pr_open".into()),
                    "{mode} {:?}",
                    board.read_messages(Some("intake"), None, None, 100)
                );
            }
            assert!(
                board.list_builds(true).unwrap().is_empty()
                    && board.list_tickets(None).unwrap().is_empty()
            );
            let mut row = board
                .list_open_mechanical_upgrade_prs()
                .unwrap()
                .pop()
                .unwrap();
            assert_eq!(
                row.head_sha,
                git(remote.path(), &["rev-parse", &row.branch])
            );
            assert!(matches!(
                notify(&mut board, root, &next),
                NoticeOutcome::AlreadyNotified { .. }
            ));
            let lock = landing::lock(root, Duration::ZERO).unwrap().unwrap();
            let config = layout(root, LayoutKind::Shared).load().unwrap();
            let poll = |b: &mut Board, p: &mut Pr| {
                landing::Landing {
                    route: crate::upgrade::EscalationRoute::Intake,
                    escalation_reason: None,
                    shared: true,
                    root,
                    board: Some(b),
                    config: &config,
                    holder: Some(ME),
                    stop: Arc::default(),
                    lock: &lock,
                }
                .poll(p)
                .unwrap()
            };
            let mut data: serde_json::Value =
                serde_json::from_slice(&fs::read(&state).unwrap()).unwrap();
            let pr = &mut data["prs"]["1"];
            if mode != "legacy" {
                pr["merge_status"] = serde_json::json!({"head_sha":row.head_sha,"ci":match mode{"ci"=>"failed","auto"=>"pending",_=>"passed"},"human_changes_requested":mode=="review"});
            }
            if mode == "closed" {
                pr["state"] = "closed".into();
            }
            if mode == "drift" {
                pr["head_sha"] = "other".into();
            }
            fs::write(&state, data.to_string()).unwrap();
            set_supervisor(&board, "other");
            assert!(!board.upgrade_guard(Some(ME), None).unwrap());
            set_supervisor(&board, ME);
            if mode == "green" {
                board
                    .create_build(
                        "sibling",
                        None,
                        "main",
                        "ab/sibling",
                        "/tmp/sibling",
                        None,
                        10,
                    )
                    .unwrap();
                board
                    .conn()
                    .execute_batch("UPDATE builds SET status='ready_to_merge'")
                    .unwrap();
                poll(&mut board, &mut row);
                assert_eq!(row.status, "open");
                board
                    .conn()
                    .execute_batch("UPDATE builds SET status='merged'")
                    .unwrap();
            }
            poll(&mut board, &mut row);
            if matches!(mode, "human" | "legacy" | "auto") {
                poll(&mut board, &mut row);
                assert_eq!(row.status, "open");
                if mode == "human" {
                    assert!(row.fyi && row.notified);
                    let msgs = board
                        .read_messages(Some("general"), None, None, 10)
                        .unwrap();
                    assert_eq!(msgs.len(), 1);
                    assert!(
                        msgs[0].body.contains("NEEDS YOUR INPUT")
                            && msgs[0].body.contains("FYI auto-merged skills: ab-lead")
                    );
                }
                if mode == "auto" {
                    assert!(row.requested);
                    assert_eq!(director_wakes(&board), 0);
                    for enabled in [true, false, false] {
                        data["prs"]["1"]["merge_status"]["auto_merge_enabled"] = enabled.into();
                        fs::write(&state, data.to_string()).unwrap();
                        poll(&mut board, &mut row);
                        assert_eq!(director_wakes(&board), usize::from(!enabled));
                    }
                }
                assert_eq!(director_wakes(&board), usize::from(mode != "human"));
                data["prs"]["1"]["merged"] = true.into();
                data["prs"]["1"]["head_sha"] = "changed".into();
                fs::write(&state, data.to_string()).unwrap();
                poll(&mut board, &mut row);
            }
            let escalated = matches!(mode, "ci" | "review" | "conflict" | "closed" | "drift");
            assert_eq!(
                row.status,
                if escalated { "escalated" } else { "merged" },
                "{mode}"
            );
            assert_eq!(intake_count(&board), usize::from(escalated));
            assert!(board.pending_upgrades().unwrap().is_empty());
            let trace = fs::read_to_string(trace).unwrap();
            assert_eq!(trace.matches("\"pr.create\"").count(), 1);
            assert_eq!(
                trace.matches("\"pr.merge\"").count(),
                usize::from(matches!(mode, "green" | "conflict" | "auto" | "transient")),
                "{trace}"
            );
        }
    }
}
