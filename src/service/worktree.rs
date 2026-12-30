//! Worktree destinations are selected independently of the caller's launch home.
use super::*;
use crate::{
    board::{
        NewChange,
        assignments::Pin,
        changes,
        coordination::{self, Reservation},
    },
    cli::{ChangeArgs, WorktreeCmd},
    config::profile::snapshot::destination,
    context::{CheckoutBinding, RuntimeContext},
};
use anyhow::ensure;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

struct Session<'a> {
    actor: &'a str,
    repos: &'a BTreeMap<String, CheckoutBinding>,
    config: &'a Config,
    service: Option<&'a Service>,
}
pub fn checkout(svc: &Service, key: Option<&str>, cmd: WorktreeCmd) -> Result<Value> {
    svc.check_message_identity()?;
    let repos = BTreeMap::from([("default".into(), CheckoutBinding::new(&svc.repo_root)?)]);
    Session {
        actor: &svc.actor,
        repos: &repos,
        config: &svc.config,
        service: Some(svc),
    }
    .run(&mut svc.open_board()?, key, cmd)
}
pub fn profile(
    ctx: &RuntimeContext,
    actor: &str,
    key: Option<&str>,
    cmd: WorktreeCmd,
) -> Result<Value> {
    let p = ctx.current();
    let mut config = Config {
        runtime: p.runtime.clone(),
        roster: Some(p.roster.clone()),
        ..Default::default()
    };
    if matches!(
        cmd,
        WorktreeCmd::Create { .. } | WorktreeCmd::Register { .. }
    ) {
        let repo = p.repo(select(&ctx.identity.checkouts, key)?)?;
        config.commands = repo.commands.clone();
        config.forge = repo.forge.clone();
        config.base_branch = repo.base_branch.clone();
    }
    Session {
        actor,
        repos: &ctx.identity.checkouts,
        config: &config,
        service: None,
    }
    .run(&mut ctx.open_existing()?, key, cmd)
}
fn select<'a>(
    repos: &'a BTreeMap<String, CheckoutBinding>,
    key: Option<&'a str>,
) -> Result<&'a str> {
    if let Some(name) = key {
        ensure!(repos.contains_key(name), "unknown repository {name}");
        return Ok(name);
    }
    ensure!(
        repos.len() == 1,
        "checkout is ambiguous or missing, select --repo NAME"
    );
    Ok(repos.keys().next().unwrap())
}

impl Session<'_> {
    fn authorize(&self, db: &Connection, b: &Build, dismiss: bool) -> Result<()> {
        let turn = env_nonempty("AB_TURN_ID");
        let interactive = std::env::var_os("AB_INTERACTIVE_TOKEN").is_some();
        ensure!(
            std::env::var_os("AB_HOOK").is_none(),
            "permission denied: hook"
        );
        if self.actor == "user"
            && !crate::context::managed()
            && !interactive
            && turn.is_none()
            && env_nonempty("AB_ROLE").is_none()
        {
            return Ok(());
        }
        let i = crate::board::instances::lookup(db, self.actor)?
            .context("permission denied: unknown actor")?;
        let migrated = self.config.is_migrated_director(&i);
        let actor = if migrated { &i.id } else { &i.address };
        ensure!(
            actor == self.actor && i.lifecycle == "active",
            "permission denied: inactive actor"
        );
        let lead = i.kind == "lead"
            && !dismiss
            && db
                .prepare("SELECT 1 FROM builds WHERE id=? AND lead_instance_id=?")?
                .exists(params![b.id, i.id])?;
        let owner = i.kind == "director"
            && db
                .prepare("SELECT 1 FROM builds WHERE id=? AND project_lead_instance_id=?")?
                .exists(params![b.id, i.id])?;
        ensure!(lead || owner, "permission denied: assigned Lead required");
        if interactive {
            let token =
                env_nonempty("AB_INTERACTIVE_TOKEN").context("missing interactive token")?;
            ensure!(
                owner
                    && turn.is_none()
                    && env_nonempty("AB_ROLE").as_ref() == Some(&i.role)
                    && db
                        .prepare(
                            "SELECT 1 FROM leases WHERE resource=? AND holder=? AND expires_at>?"
                        )?
                        .exists(params![
                            format!("{}:interactive", i.id),
                            crate::runner::interactive_holder(&token),
                            crate::board::now_rfc3339()
                        ])?,
                "permission denied: invalid interactive session"
            );
        } else if let Some(t) = turn {
            ensure!(db.prepare("SELECT 1 FROM turn_runs WHERE id=? AND actor=? AND instance_id=? AND ended_at IS NULL AND build_id IS ?")?.exists(params![t,self.actor,i.id,i.build_id])?,"stale turn");
            if owner && self.config.roster.is_some() {
                // Unpinned Project Leads can rely on the roster alone. A home pin
                // requires a binding, and any binding limits the roster grant.
                ensure!(
                    db.prepare(
                        "SELECT 1 FROM turn_bindings,json_each(grants)
                         WHERE turn_id=?1 AND value IN ('builds','*')
                         UNION ALL SELECT 1
                         WHERE NOT EXISTS(SELECT 1 FROM instance_home_pins WHERE instance_id=?2)
                           AND NOT EXISTS(SELECT 1 FROM turn_bindings WHERE turn_id=?1)"
                    )?
                    .exists(params![t, i.id])?,
                    "permission denied: builds grant required"
                );
            }
        } else {
            ensure!(
                owner && self.config.roster.is_none() && self.actor == "director",
                "permission denied: managed turn required"
            );
        }
        if owner && let Some(rs) = &self.config.roster {
            ensure!(
                rs.get(self.config.declared_role(&i))
                    .is_some_and(|r| r.allow.iter().any(|g| g == "builds" || g == "*")),
                "permission denied: builds required"
            );
        }
        Ok(())
    }

    fn run(&self, board: &mut Board, key: Option<&str>, cmd: WorktreeCmd) -> Result<Value> {
        use WorktreeCmd::*;
        if key.is_some() {
            select(self.repos, key)?;
        }
        let slug = match &cmd {
            List { build } | Dismiss { build, .. } => build,
            Create { args, .. } | Register { args, .. } => &args.build,
        }
        .clone()
        .or_else(|| env_nonempty("AB_BUILD"))
        .context("pass --build or set AB_BUILD")?;
        let b = board.get_build_by_slug(&slug)?.context("unknown build")?;
        if matches!(cmd, List { .. }) {
            let tx = board.conn().unchecked_transaction()?;
            let mut entries = vec![];
            let mut stmt = tx.prepare("SELECT name FROM changes WHERE build_id=? ORDER BY name")?;
            for name in stmt.query_map([&b.id], |r| r.get::<_, String>(0))? {
                let entry = self.describe(board, &b, &name?)?;
                if key.is_none_or(|k| entry["repo"] == k) {
                    entries.push(entry)
                }
            }
            let mut pending = vec![];
            for p in coordination::pending(&tx, &b.id)? {
                let req: Value = serde_json::from_str(&p.request)?;
                if key.is_some_and(|k| req["repo"] != k) {
                    continue;
                }
                pending.push(json!({
                    "build":b.slug, "build_id":b.id, "attempt":p.attempt,
                    "name":p.name, "phase":p.phase, "repo":req["repo"],
                    "repository_id":req["repository_id"], "checkout_path":req["checkout_path"],
                    "worktree_path":req["worktree_path"], "branch":req["branch"],
                    "target_branch":req["target_branch"], "base":req["base"],
                    "base_sha":p.sha, "owns_worktree":true,
                    "recovery":"Inspect files and refs. Retry an identical safe request or dismiss the inactive attempt for manual recovery."
                }));
            }
            return Ok(json!({"changes":entries,"pending":pending}));
        }
        self.authorize(board.conn(), &b, matches!(cmd, Dismiss { .. }))?;
        match cmd {
            List { .. } => unreachable!(),
            Dismiss { name, attempt, .. } => {
                let p = coordination::pending(board.conn(), &b.id)?
                    .into_iter()
                    .find(|p| p.name == name && p.attempt == attempt)
                    .context("unknown worktree attempt")?;
                let _lock = coordination::attempt_lock(board, &attempt)?;
                let tx = board.write_tx()?;
                self.authorize(&tx, &b, true)?;
                let warning = p.dismiss(&tx, &b.id, self.actor)?;
                tx.commit()?;
                Ok(
                    json!({"dismissed":{"build":b.slug,"name":name,"attempt":attempt},"warnings":[warning]}),
                )
            }
            Create { args, path } => {
                self.add(board, &b, select(self.repos, key)?, args, path, None)
            }
            Register {
                args,
                path,
                take_ownership,
            } => self.add(
                board,
                &b,
                select(self.repos, key)?,
                args,
                Some(path),
                Some(take_ownership),
            ),
        }
    }
    fn describe(&self, board: &Board, b: &Build, name: &str) -> Result<Value> {
        let change = board.get_change(&b.id, name)?.context("missing change")?;
        let repo = self
            .repos
            .iter()
            .find(|(_, c)| c.common_dir == Path::new(&change.repository_id))
            .map(|(k, _)| k);
        let (base, sha): (Option<String>, Option<String>) = board.conn().query_row(
            "SELECT base,base_sha FROM change_origins WHERE change_id=?",
            [&change.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let mut value = serde_json::to_value(&change)?;
        value["evidence"] = board.change_evidence(&change);
        value["repo"] = json!(repo);
        value["build"] = json!(b.slug);
        value["base"] = json!(base);
        value["base_sha"] = json!(sha);
        Ok(value)
    }
    fn add(
        &self,
        board: &mut Board,
        b: &Build,
        key: &str,
        args: ChangeArgs,
        path: Option<PathBuf>,
        transfer: Option<bool>,
    ) -> Result<Value> {
        let checkout = &self.repos[key];
        let root = &checkout.main_root;
        ensure!(CheckoutBinding::new(root)? == *checkout, "checkout changed");
        let repo = checkout.common_dir.to_str().context("invalid repository")?;
        let name = &args.name;
        ensure!(
            !name.is_empty()
                && name != "."
                && name != ".."
                && name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)),
            "invalid change name"
        );
        let target = args.target.as_deref().unwrap_or(&self.config.base_branch);
        valid_branch(root, target)?;
        ensure!(
            git::branch_exists(root, target)?,
            "target branch does not exist locally"
        );
        let parent = changes::active_parent(board.conn(), &b.id, repo, target)?;
        let check = |db: &Connection| -> Result<()> {
            if let Some(identity) = crate::board::read_identity(db)? {
                ensure!(
                    identity.checkouts.get(key) == Some(checkout),
                    "Board checkout binding changed"
                );
            }
            self.authorize(db, b, false)?;
            changes::available(db, &b.id)?;
            changes::check_target(db, repo, target)?;
            ensure!(
                changes::active_parent(db, &b.id, repo, target)? == parent,
                "integration destination changed"
            );
            Ok(())
        };
        check(board.conn())?;
        let path = path.map(std::path::absolute).transpose()?;
        if let Some(base) = &args.base {
            ensure!(!base.trim().is_empty(), "missing base reference");
        }
        let mut warnings = Vec::new();
        let mut creator = None;
        let (path, branch, physical) = if transfer.is_some() {
            let path = path.context("missing path")?.canonicalize()?;
            let branch = linked(checkout, &path)?;
            ensure!(
                args.branch
                    .as_ref()
                    .is_none_or(|expected| *expected == branch),
                "branch mismatch"
            );
            (path.clone(), branch, path)
        } else {
            let dir = match self.service {
                Some(svc) => svc.build_worktrees_root()?,
                None => config::isolated_worktrees_root(root, &config::state_home()?),
            };
            let leaf = format!("{}-{name}", b.slug);
            let path = path.unwrap_or_else(|| dir.join(&leaf));
            let physical_root = destination(&dir)?;
            ensure!(
                path.file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|s| !s.starts_with("_merge-"))
                    && !path.is_symlink()
                    && destination(path.parent().context("missing parent")?)? == physical_root,
                "expected direct child of {}",
                dir.display()
            );
            let physical = physical_root.join(path.file_name().unwrap());
            ensure!(destination(&path)? == physical, "redirected worktree path");
            (
                path,
                args.branch.unwrap_or_else(|| format!("ab/{leaf}")),
                physical,
            )
        };
        valid_branch(root, &branch)?;
        ensure!(branch != target, "cannot target own branch");
        let mut change = NewChange {
            name,
            checkout,
            worktree_path: &path,
            owns_worktree: transfer.unwrap_or(true),
            branch: &branch,
            target_branch: target,
            head_sha: None,
            integration_change_id: parent.as_deref(),
        };
        let base = args
            .base
            .as_deref()
            .or_else(|| transfer.is_none().then_some(target));
        let (head, base_sha, pin) = if transfer.is_some() {
            let pin = Pin::resolve(&path)?;
            let sha = commit(&path, "HEAD")?;
            let base_sha = base.map(|s| commit(root, s)).transpose()?;
            ensure!(
                linked(checkout, &path)? == branch && commit(&path, "HEAD")? == sha,
                "registration changed"
            );
            (sha, base_sha, pin)
        } else {
            let setup = self.config.commands.setup.as_deref().unwrap_or_default();
            let request = json!({
                "repo":key, "repository_id":repo, "checkout_path":root,
                "worktree_path":path, "physical":physical, "branch":branch,
                "target_branch":target, "integration_change_id":parent,
                "base":base, "explicit_base":args.base.is_some(),
                "sync":self.config.forge.is_enabled(),
                "setup":format!("{:x}",Sha256::digest(setup))
            })
            .to_string();
            let pending = coordination::pending(board.conn(), &b.id)?;
            let old = pending.iter().find(|p| p.name == *name);
            if let Some(p) = old {
                ensure!(p.request == request, "conflicting pending worktree request");
                p.inactive(board.conn())?;
            }
            let mut r =
                Reservation::candidate(board, &b.slug, self.config.runtime.lease_ttl_seconds, old)?;
            let provision = start::Provision {
                checkout,
                path: path.clone(),
                physical_root: physical.parent().context("missing root")?.into(),
                branch: branch.clone(),
                target,
                base: args.base.as_deref(),
                lock: coordination::attempt_lock(board, &r.attempt)?,
            };
            // No phase or token writes until adoption is proven, even after a crash.
            match r.phase.as_str() {
                "reserved" => unused(root, &path, &branch)?,
                "creating" if r.pin.is_none() => unused(root, &path, &branch)?,
                "creating" | "created" => provision.validate(&r, true)?,
                "setup_done" => provision.validate(&r, false)?,
                _ => bail!(
                    "unsafe to retry {}. Inspect and dismiss the abandoned attempt",
                    r.phase
                ),
            }
            {
                let _lock = board.change_lock(&b.slug)?;
                let tx = board.write_tx()?;
                check(&tx)?;
                ensure!(destination(&path)? == physical, "worktree redirected");
                if let Some(pin) = &r.pin {
                    pin.check()?
                }
                r.claim(&tx, old, &b.id, &change, &request, &physical)?;
                tx.commit()?;
            }
            let renewal = r.renew()?;
            if let Err(err) = provision.prepare(self.config, board, &mut r, &mut warnings) {
                if old.is_none() && r.check(board.conn()).is_ok() {
                    // Only compensate a fresh attempt while the original ownership evidence survives.
                    if r.pin.is_none() {
                        r.advance("rolling_back", None)?;
                        r.rolled_back()?;
                    } else if provision.validate(&r, true).is_ok() {
                        r.advance("rolling_back", None)?;
                        match provision.cleanup(board, &r) {
                            Ok(()) => r.rolled_back()?,
                            Err(_) => r.advance("cleanup_failed", Some("cleanup uncertain"))?,
                        }
                    } else {
                        r.advance(
                            "cleanup_failed",
                            Some("inspect worktree and branch before dismissal"),
                        )?;
                    }
                }
                return Err(err);
            }
            let sha = r.sha.clone().context("missing base SHA")?;
            let pin = r.pin.clone().context("missing worktree pin")?;
            creator = Some((r, provision, renewal));
            (sha.clone(), Some(sha), pin)
        };
        change.head_sha = Some(&head);
        ensure!(
            git::branch_exists(root, target)? && CheckoutBinding::new(root)? == *checkout,
            "checkout or target changed"
        );
        let _lock = board.change_lock(&b.slug)?;
        let tx = board.write_tx()?;
        check(&tx)?;
        pin.check()?;
        ensure!(destination(&path)? == physical, "worktree redirected");
        if let Some((r, _, _)) = &creator {
            r.consume(&tx)?;
        }
        let id = changes::insert(&tx, &b.id, &change, false, (base, base_sha.as_deref()))?;
        let now = crate::board::now_rfc3339();
        tx.execute(
            "UPDATE builds SET updated_at=? WHERE id=?",
            params![now, b.id],
        )?;
        tx.execute(
            "INSERT INTO change_history VALUES(?,?,?,?,?)",
            params![
                b.id,
                self.actor,
                if transfer.is_some() {
                    "register"
                } else {
                    "create"
                },
                id,
                now
            ],
        )?;
        tx.commit()?;
        drop(creator);
        Ok(json!({"change":self.describe(board,b,name)?,"warnings":warnings}))
    }
}

fn commit(root: &Path, reference: &str) -> Result<String> {
    ensure!(!reference.trim().is_empty(), "missing commit reference");
    git::git_stdout(
        root,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{reference}^{{commit}}"),
        ],
    )
}
fn valid_branch(root: &Path, branch: &str) -> Result<()> {
    ensure!(
        git::git_stdout(root, &["check-ref-format", "--branch", branch])? == branch,
        "invalid branch"
    );
    Ok(())
}
fn unused(root: &Path, path: &Path, branch: &str) -> Result<()> {
    ensure!(
        !path.try_exists()? && !path.is_symlink() && !git::branch_exists(root, branch)?,
        "worktree path or branch already exists"
    );
    Ok(())
}
fn linked(checkout: &CheckoutBinding, path: &Path) -> Result<String> {
    ensure!(
        path != checkout.main_root
            && path.join(".git").is_file()
            && git::worktree_toplevel(path)?.canonicalize()? == path
            && changes::registered(path)? == *checkout,
        "expected registered linked worktree"
    );
    let branch = git::git_stdout(path, &["symbolic-ref", "HEAD"])?;
    let branch = branch
        .strip_prefix("refs/heads/")
        .context("expected attached branch")?;
    let trees = git::list_worktrees(&checkout.main_root)?;
    let mut matches = trees.iter().filter(|t| t.branch.as_deref() == Some(branch));
    ensure!(
        matches.next().is_some_and(|t| !t.prunable
            && !t.detached
            && t.path.canonicalize().ok().as_deref() == Some(path))
            && matches.next().is_none(),
        "expected unique linked branch"
    );
    Ok(branch.into())
}
