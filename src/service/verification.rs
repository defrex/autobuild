//! Resolve the caller and destination before opening any log or executing a command.
use super::*;
use crate::{
    board::Change,
    context::{CheckoutBinding, RuntimeContext},
};
use anyhow::ensure;
use serde_json::{Value, json};

#[derive(Serialize)]
pub struct Output {
    #[serde(flatten)]
    pub receipt: VerifyReceipt,
    pub change: String,
    pub repo: String,
    pub integrity: &'static str,
    pub log_file: PathBuf,
}

impl Board {
    fn assigned_change(
        &self,
        actor: &str,
        turn: Option<&str>,
        build: &Build,
    ) -> Result<Option<String>> {
        let Some(turn) = turn else { return Ok(None) };
        let db = self.conn();
        let (kind, instance): (String, String) = db
            .query_row(
                "SELECT i.kind,i.id FROM turn_runs t JOIN instances i ON i.id=t.instance_id
             WHERE t.id=? AND t.actor=? AND t.ended_at IS NULL AND i.lifecycle='active'
               AND t.build_id IS i.build_id AND (i.build_id IS NULL OR i.build_id=?)",
                rusqlite::params![turn, actor, build.id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .context("stale or foreign verification turn: a running writer may only update its own build")?;
        if kind == "lead" {
            ensure!(
                db.prepare("SELECT 1 FROM builds WHERE id=? AND lead_instance_id=?")?
                    .exists([&build.id, &instance])?,
                "foreign Build Lead"
            );
        }
        if kind != "specialist" {
            return Ok(None);
        }
        let job = crate::board::instances::running_job(db, actor, Some(turn))?
            .context("missing active assignment")?;
        ensure!(
            job.build_id == build.id && job.instance == instance,
            "foreign assignment"
        );
        let Some(change_id) = job.change_id else {
            ensure!(!job.write, "missing writer change");
            return Ok(None);
        };
        let name = db
            .query_row(
                "SELECT name FROM changes WHERE id=? AND build_id=?",
                [&change_id, &build.id],
                |r| r.get(0),
            )
            .context("missing assigned change")?;
        Ok(Some(name))
    }

    pub fn change_evidence(&self, c: &Change) -> Value {
        self.inspect_evidence(c, true)
    }
    pub(crate) fn inspect_evidence(&self, c: &Change, live: bool) -> Value {
        let mut value = json!({"change":c.name,"change_id":c.id,"repository_id":c.repository_id,"receipt_id":c.verify_receipt_id,"integrity":"none"});
        if let Ok(Some(identity)) = crate::board::read_identity(self.conn()) {
            value["repo"] = json!(
                identity
                    .checkouts
                    .iter()
                    .find(|(_, binding)| binding.common_dir == Path::new(&c.repository_id))
                    .map(|(key, _)| key)
            );
        }
        let Some(id) = &c.verify_receipt_id else {
            return value;
        };
        match self.get_receipt(id) {
            Ok(Some(r))
                if r.change_id == c.id
                    && r.repository_id == c.repository_id
                    && r.build_id == c.build_id =>
            {
                let wt = Path::new(&c.worktree_path);
                let current = if !live || !wt.exists() {
                    c.head_sha.as_ref().is_none_or(|h| h == &r.commit_sha)
                } else {
                    c.check_worktree_identity(self.conn()).is_ok()
                        && git::head_sha(wt).ok().as_ref() == Some(&r.commit_sha)
                        && git::head_tree_sha(wt).ok().as_ref() == Some(&r.tree_sha)
                        && git::is_clean(wt).unwrap_or(false)
                };
                value["integrity"] = json!("valid");
                value["stale"] = json!(!current);
                value["commit_sha"] = json!(r.commit_sha);
                value["tree_sha"] = json!(r.tree_sha);
                value["clean"] = json!(r.clean);
                value["passed"] = json!(r.passed);
                value["log_path"] = json!(r.log_path);
                value["log_available"] = json!(self.path().parent().is_some_and(|state| {
                    crate::board::resolve_state_artifact(state, &r.log_path)
                        .is_ok_and(|p| p.is_file())
                }));
            }
            _ => value["integrity"] = json!("invalid"),
        }
        value
    }
    pub fn build_evidence(&self, b: &Build) -> Result<Vec<Value>> {
        Ok(self
            .list_changes(&b.id)?
            .iter()
            .map(|c| self.change_evidence(c))
            .collect())
    }
}

enum Setup<'a> {
    Checkout(&'a Service),
    Profile(&'a RuntimeContext),
}

impl Service {
    pub fn verify_selected(
        &self,
        slug: Option<&str>,
        cwd: Option<&Path>,
        name: Option<&str>,
        repo: Option<&str>,
    ) -> Result<Output> {
        self.check_message_identity()?;
        run(
            Setup::Checkout(self),
            &mut self.open_board()?,
            &self.actor,
            self.turn_id.as_deref(),
            self.resolve_build_slug_opt(slug),
            cwd,
            name,
            repo,
        )
    }
}

fn actor_build(actor: &str) -> Option<&str> {
    let (role, slug) = actor.split_once(':')?;
    (role != "schedule" && !crate::board::is_external_agent_actor(actor)).then_some(slug)
}

pub fn profile(
    ctx: &RuntimeContext,
    actor: &str,
    slug: Option<String>,
    name: Option<&str>,
    repo: Option<&str>,
) -> Result<Output> {
    let slug = slug
        .or_else(|| env_nonempty("AB_BUILD"))
        .or_else(|| actor_build(actor).map(str::to_owned));
    run(
        Setup::Profile(ctx),
        &mut ctx.open_existing()?,
        actor,
        env_nonempty("AB_TURN_ID").as_deref(),
        slug,
        Some(&std::env::current_dir()?),
        name,
        repo,
    )
}

#[allow(clippy::too_many_arguments)]
fn run(
    setup: Setup<'_>,
    board: &mut Board,
    actor: &str,
    turn: Option<&str>,
    slug: Option<String>,
    cwd: Option<&Path>,
    name: Option<&str>,
    repo: Option<&str>,
) -> Result<Output> {
    let resolved = match slug {
        Some(s) => s,
        None => cwd.map(|p| build_slug_for_cwd(board,p)).transpose()?.flatten()
            .context("build slug is required: pass `--build <slug>`, set AB_BUILD, or run `ab verify` inside a build worktree")?,
    };
    let build = board
        .get_build_by_slug(&resolved)?
        .with_context(|| format!("build not found: {resolved}"))?;
    if let Some(owner) = actor_build(actor) {
        ensure!(
            owner == build.slug,
            "verification actor belongs to another Build"
        );
    }
    let change = select(board, actor, turn, &build, name)?;
    let (key, checkout, config, label, child) = match setup {
        Setup::Checkout(s) => (
            "default",
            CheckoutBinding::new(&s.repo_root)?,
            &s.config.verify,
            s.layout.primary_label(),
            None,
        ),
        Setup::Profile(ctx) => {
            let (key, binding) = ctx
                .identity
                .checkouts
                .iter()
                .find(|(_, b)| {
                    b.common_dir == Path::new(&change.repository_id)
                        && b.main_root == Path::new(&change.checkout_path)
                })
                .context("foreign verification checkout")?;
            (
                key.as_str(),
                binding.clone(),
                &ctx.current().repo(key)?.verify,
                "profile",
                Some(
                    ctx.identity
                        .child(change.worktree_path.clone().into(), Some(key.clone())),
                ),
            )
        }
    };
    ensure!(
        repo.is_none_or(|v| v == key)
            && checkout.common_dir == Path::new(&change.repository_id)
            && checkout.main_root == Path::new(&change.checkout_path),
        "repository does not match verification target"
    );
    let receipt = verify::run_change(
        &checkout.main_root,
        config,
        label,
        board,
        &build,
        &change,
        child.as_ref(),
    )?;
    let log_file = verify::log_file(
        board
            .path()
            .parent()
            .context("missing Board state")?
            .canonicalize()?
            .as_path(),
        &receipt.log_path,
    );
    let ch = board.build_channel(&build)?;
    let status_label = if !receipt.clean {
        "DIRTY"
    } else if receipt.passed {
        "PASSED"
    } else {
        "FAILED"
    };
    let has_running_specialist = board.has_running_specialist_job(&build.id, None)?;
    let lead_actor = format!("lead:{}", build.slug);
    let suppress_lead_wake = has_running_specialist || actor == lead_actor;
    let _ = board.post_message_with_options(
            &ch,
            None,
            "system",
            &format!(
                "`ab verify` {status_label} on `{}` (receipt `{}`). Log: `{}` | change={} ({}) repo={key} ({}) integrity=valid",
                &receipt.commit_sha[..receipt.commit_sha.len().min(10)],
                receipt.id,
                log_file.display(),change.name,change.id,receipt.repository_id
            ),
            &[Attachment {
                kind: "receipt".to_string(),
                reference: receipt.id.clone(),
            }],
            PostOptions {
                suppress_lead_wake,
                ..PostOptions::default()
            },
        );
    Ok(Output {
        receipt,
        change: change.name,
        repo: key.into(),
        integrity: "valid",
        log_file,
    })
}

/// Resolve approval evidence for exactly one source revision. Landing
/// policy and execution remain with the caller.
pub(super) fn merge_evidence(
    board: &Board,
    build: &Build,
    change: &Change,
    waive_verify: Option<&str>,
) -> Result<(String, Option<String>)> {
    ensure!(change.build_id == build.id, "foreign merge change");
    let wt = PathBuf::from(&change.worktree_path);
    if !wt.exists() {
        bail!("build worktree is missing: {}", wt.display());
    }
    change.check_live(board.conn())?;
    if !git::is_clean(&wt)? {
        bail!(
            "refusing to merge `{}`: build worktree has uncommitted changes",
            build.slug
        );
    }
    let head_sha = git::head_sha(&wt)?;
    let tree_sha = git::head_tree_sha(&wt)?;
    crate::board::evidence::ready(board.conn())?;
    anyhow::ensure!(
        waive_verify.is_none_or(|reason| !reason.trim().is_empty()),
        "verification waiver requires a reason"
    );
    let receipt = board.latest_clean_passing_for(change, &head_sha, &tree_sha)?;
    if receipt.is_none() && waive_verify.is_none() {
        bail!(
            "refusing to merge `{}`: no clean passing Verify Receipt matches HEAD {} (tree {}). Run `ab verify` on a clean worktree or pass `--waive-verify \"<reason>\"`.",
            build.slug,
            head_sha,
            tree_sha
        );
    }

    let receipt_id = receipt.as_ref().map(|r| r.id.clone());
    Ok((head_sha, receipt_id))
}

pub(super) fn select(
    board: &Board,
    actor: &str,
    turn: Option<&str>,
    build: &Build,
    name: Option<&str>,
) -> Result<Change> {
    let assigned = board.assigned_change(actor, turn, build)?;
    ensure!(
        name.is_none() || assigned.is_none() || name == assigned.as_deref(),
        "conflicting assigned change"
    );
    let change = match name.or(assigned.as_deref()) {
        Some(n) => board.get_change(&build.id, n)?.context("unknown change")?,
        None => board
            .single_change(&build.id)
            .context("operation requires one change or --change NAME")?,
    };
    Ok(change)
}
#[cfg(test)]
mod tests {
    use super::actor_build;

    #[test]
    fn only_build_actors_supply_a_slug() {
        assert_eq!(actor_build("schedule:nightly"), None);
        assert_eq!(actor_build("external:assistant"), None);
        assert_eq!(actor_build("lead:shop"), Some("shop"));
        assert_eq!(actor_build("coder:shop"), Some("shop"));
    }
}
