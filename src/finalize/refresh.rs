//! Finalizer step 3: refresh the local target branch after a remote landing (forge.md §6):
//! fetch `origin/<target>` and fast-forward the local branch when it is strictly behind.

use anyhow::Result;

use super::{FinalizePoint, Run, RunStatus, fire, step_tx_status};
use crate::board::finalize::FinalizeStep;
use crate::git::{self, BoundedGit, FetchOutcome, FfResult, SyncMode};
use crate::service::TARGET_SYNC_TIMEOUT;

pub enum RefreshStep {
    /// `stop` was set or ownership was lost before any ref moved: the step stays pending.
    Interrupted(RunStatus),
    /// Terminal; `warning` is appended to `last_error` (offline, diverged, dirty, ...).
    Done { warning: Option<String> },
}

pub(super) fn refresh_target(run: &mut Run<'_, '_>) -> Result<RefreshStep> {
    if run.ctx.stopped() {
        return Ok(RefreshStep::Interrupted(RunStatus::Interrupted));
    }
    let repo_root = run.env.repo_root.to_path_buf();
    let target = run.build.target_branch.clone();
    let stop = run.ctx.stop.clone();
    let opts = BoundedGit::new(TARGET_SYNC_TIMEOUT).with_stop(stop.as_deref());
    match git::branch_exists_bounded(
        &repo_root,
        &target,
        opts.with_timeout(git::LOCAL_GIT_TIMEOUT),
    ) {
        Ok(true) => {}
        Ok(false) => {
            return Ok(RefreshStep::Done {
                warning: Some(format!(
                    "local target `{target}` does not exist; nothing to refresh"
                )),
            });
        }
        Err(e) if git::is_git_stopped(&e) => {
            return Ok(RefreshStep::Interrupted(RunStatus::Interrupted));
        }
        Err(e) => return Err(e),
    }
    let hooks = run.ctx.hooks.clone();
    let guard = run.ctx.guard.clone();
    let mut lost: Option<RunStatus> = None;
    let sync = {
        let board = &mut *run.board;
        let claim = &run.claim;
        let build_id = run.build.id.clone();
        let mut authorize = || -> Result<bool> {
            fire(
                hooks.as_ref(),
                FinalizePoint::BeforeDestructiveGit(FinalizeStep::Refresh),
            )?;
            match step_tx_status(board.authorize_destructive_step(
                guard.as_deref(),
                claim,
                &build_id,
            )?) {
                Ok(_) => Ok(true),
                Err(s) => {
                    lost = Some(s);
                    Ok(false)
                }
            }
        };
        match git::sync_target_from_origin(
            &repo_root,
            &target,
            SyncMode::RefreshOnly,
            opts,
            &mut authorize,
        ) {
            Ok(sync) => sync,
            Err(e) if git::is_git_stopped(&e) => {
                return Ok(RefreshStep::Interrupted(RunStatus::Interrupted));
            }
            Err(e) => return Err(e),
        }
    };
    if let Some(s) = lost {
        return Ok(RefreshStep::Interrupted(s));
    }
    if sync.fetch == FetchOutcome::Stopped
        || (run.ctx.stopped() && matches!(sync.local_ff, FfResult::LeftBehind(_)))
    {
        return Ok(RefreshStep::Interrupted(RunStatus::Interrupted));
    }
    let warning = (!sync.warnings.is_empty()).then(|| sync.warnings.join("; "));
    Ok(RefreshStep::Done { warning })
}
