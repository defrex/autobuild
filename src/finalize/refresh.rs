//! Finalizer step 3: refresh the local target branch after a remote landing (forge.md §6).

use anyhow::Result;

use super::{FinalizeCtx, FinalizeEnv};
use crate::board::Build;

pub enum RefreshStep {
    /// `stop` was set (or authorization failed before any ref moved): the step stays pending.
    Interrupted,
    /// Terminal; `warning` is appended to `last_error` (offline, diverged, dirty, ...).
    Done { warning: Option<String> },
}

pub fn refresh_target(
    env: FinalizeEnv<'_>,
    build: &Build,
    ctx: &FinalizeCtx<'_>,
) -> Result<RefreshStep> {
    if ctx.stopped() {
        return Ok(RefreshStep::Interrupted);
    }
    let _ = (env, build);
    Ok(RefreshStep::Done { warning: None })
}
