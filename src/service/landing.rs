//! Resolve Git actions against the pinned assignment and checkout before effects.
use super::*;
use crate::board::Change;
use anyhow::ensure;

impl Service {
    pub(super) fn require_landing_authority(&self, slug: &str, action: &str) -> Result<()> {
        self.require_capability("merge", action, false)?;
        self.require_owner(slug, false)?;
        self.require_pinned_grant("merge")
    }
    pub(super) fn require_pinned_grant(&self, grant: &str) -> Result<()> {
        if self.human() || self.config.roster.is_none() {
            return Ok(());
        }
        let b = self.open_board()?;
        self.pinned_grant_on(&b, &self.verified_instance_on(&b)?, grant)
    }
    pub(super) fn pinned_grant_on(
        &self,
        b: &Board,
        instance: &crate::board::instances::Instance,
        grant: &str,
    ) -> Result<()> {
        if instance.kind != "director" {
            return Ok(());
        }
        let Some(turn) = self.turn_id.as_deref() else {
            ensure!(
                self.interactive_holder.is_some(),
                "permission denied: managed turn required"
            );
            return Ok(());
        };
        ensure!(b.conn().prepare("SELECT 1 FROM turn_bindings,json_each(grants)
            WHERE turn_id=?1 AND value IN (?2,'*')
            UNION ALL SELECT 1 WHERE NOT EXISTS(SELECT 1 FROM instance_home_pins WHERE instance_id=?3)
            AND NOT EXISTS(SELECT 1 FROM turn_bindings WHERE turn_id=?1)")?
            .exists(rusqlite::params![turn,grant,instance.id])?,"permission denied: {grant} grant required");
        Ok(())
    }

    /// Reject foreign callers before revealing any checkout or change details.
    /// Admission repeats the check under the landing lease.
    pub fn select_merge(
        self,
        ctx: Option<&crate::context::RuntimeContext>,
        slug: &str,
        name: Option<&str>,
        repo: Option<&str>,
    ) -> Result<Self> {
        self.require_landing_authority(slug, "land a change")?;
        self.select_landing(ctx, Some(slug), name, repo)
    }

    pub fn select_landing(
        mut self,
        ctx: Option<&crate::context::RuntimeContext>,
        slug: Option<&str>,
        name: Option<&str>,
        repo: Option<&str>,
    ) -> Result<Self> {
        let slug = self.resolve_build_slug(slug)?;
        let b = self.open_board()?;
        let build = b
            .get_build_by_slug(&slug)?
            .with_context(|| format!("build not found: {slug}"))?;
        let c = verification::select(&b, &self.actor, self.turn_id.as_deref(), &build, name)?;
        if let Some(ctx) = ctx {
            let (key, binding) = ctx
                .identity
                .checkouts
                .iter()
                .find(|(_, v)| {
                    v.main_root == Path::new(&c.checkout_path)
                        && v.common_dir == Path::new(&c.repository_id)
                })
                .context("foreign checkout")?;
            ensure!(
                repo.is_none_or(|r| r == key),
                "repository does not match change"
            );
            let cfg = ctx.current().repo(key)?;
            self.repo_root = binding.main_root.clone();
            self.config.base_branch = cfg.base_branch.clone();
            self.config.forge = cfg.forge.clone();
            self.config.verify = cfg.verify.clone();
            self.config.commands = cfg.commands.clone();
        } else {
            ensure!(repo.is_none_or(|r| r == "default"), "unknown repository");
        }
        if c.landing_state != "merged" {
            c.check_root(&self.repo_root)?;
        }
        self.selected = Some(c);
        Ok(self)
    }
    pub fn landing_label(&self, build: &Build) -> String {
        match &self.selected {
            Some(c) if build.change_count > 1 || build.completion_mode == "explicit" => {
                format!("{}/{}", build.slug, c.name)
            }
            _ => build.slug.clone(),
        }
    }
    fn repo_key(&self, c: &Change) -> &str {
        self.identity
            .as_ref()
            .and_then(|i| {
                i.checkouts
                    .iter()
                    .find(|(_, v)| v.common_dir == Path::new(&c.repository_id))
            })
            .map_or("default", |(k, _)| k)
    }
    pub fn landing_destination(&self) -> Result<String> {
        let c = self
            .selected
            .as_ref()
            .context("missing landing selection")?;
        Ok(format!(
            "change {} · repo {} ({}) · target {}",
            c.name,
            self.repo_key(c),
            c.repository_id,
            c.target_branch
        ))
    }
    pub fn landing_json(&self, value: &impl Serialize) -> Result<serde_json::Value> {
        let mut out = serde_json::to_value(value)?;
        if let Some(c) = &self.selected {
            let b = self.open_board()?;
            let live = crate::board::changes::by_id(b.conn(), &c.id)?;
            out["repo"] = serde_json::json!(self.repo_key(c));
            out["change"] = serde_json::json!(c.name);
            out["change_id"] = serde_json::json!(c.id);
            out["repository_id"] = serde_json::json!(c.repository_id);
            out["target_branch"] = serde_json::json!(c.target_branch);
            out["landing_state"] = serde_json::json!(live.landing_state);
            out["approved_sha"] = serde_json::json!(live.merge_approved_sha);
        }
        Ok(out)
    }
    pub(super) fn selected_change(&self, b: &Board, build: &Build) -> Result<Change> {
        let c = verification::select(
            b,
            &self.actor,
            self.turn_id.as_deref(),
            build,
            self.selected.as_ref().map(|c| c.name.as_str()),
        )?;
        ensure!(
            self.selected.as_ref().is_none_or(|old| old.id == c.id),
            "changed selection"
        );
        if c.landing_state != "merged" {
            c.check_root(&self.repo_root)?;
        }
        Ok(c)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::board::{BuildCoordination, NewChange, assignments::Pin, changes::source_fence};
    use crate::context::CheckoutBinding;
    use crate::worktree_lock::WorktreeLock;

    #[test]
    fn partial_landing_fences_registration_and_parent_writers() -> Result<()> {
        for (same_build, remote) in [(false, false), (true, false), (false, true), (true, true)] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            git::git_stdout(root, &["init", "-qb", "main"])?;
            git::git_stdout(root, &["config", "user.name", "Test"])?;
            git::git_stdout(root, &["config", "user.email", "test@example.org"])?;
            git::git_stdout(root, &["commit", "--allow-empty", "-qm", "initial"])?;
            fs::write(
                root.join("autobuild.toml"),
                "base_branch='main'\n[verify]\ncommands=['true']\n",
            )?;
            let service = Service::for_repo(root.into(), "user".into(), None)?;
            let mut board = service.open_board()?;
            let checkout = CheckoutBinding::new(root)?;
            let coord = |slug| BuildCoordination {
                slug,
                lead_home: root,
                ticket_id: None,
                owner: None,
                inherited: None,
                turns_budget: 10,
            };
            let parent = board.create_build_with_changes(coord("parent"), &[])?;
            let child = if same_build {
                parent.clone()
            } else {
                board.create_build_with_changes(coord("child"), &[])?
            };
            let api = root.join("api");
            let web = root.join("web");
            let feature = root.join("feature");
            for (name, path) in [("api", &api), ("web", &web), ("feature", &feature)] {
                git::create_worktree(root, "main", name, path)?;
            }
            let change = |name, worktree_path| NewChange {
                name,
                checkout: &checkout,
                worktree_path,
                owns_worktree: false,
                branch: name,
                target_branch: "main",
                head_sha: None,
                integration_change_id: None,
            };
            let target = board.add_change(&parent.id, change("api", &api))?;
            board.add_change(&parent.id, change("web", &web))?;
            let registration = || NewChange {
                target_branch: "api",
                ..change("feature", &feature)
            };
            let fence = LandingLease::take(
                &board,
                source_fence(&target.repository_id, "api"),
                "landing",
                300,
            )?
            .unwrap();
            let error = board.add_change(&child.id, registration()).unwrap_err();
            assert!(
                error.to_string().contains("integration target is landing"),
                "{error}"
            );
            assert_eq!(
                board.list_changes(&child.id)?.len(),
                if same_build { 2 } else { 0 }
            );
            drop(fence);
            let source = board.add_change(&child.id, registration())?;
            assert_eq!(source.integration_change_id.as_ref(), Some(&target.id));
            git::git_stdout(&feature, &["commit", "--allow-empty", "-qm", "feature"])?;
            let before = git::head_sha(&api)?;
            let verify = |name| service.verify_selected(Some("parent"), None, Some(name), None);
            let receipt = verify("api")?.receipt.id;
            let sibling = verify("web")?.receipt.id;
            let selected = Service::for_repo(root.into(), "user".into(), None)?.select_landing(
                None,
                Some(&child.slug),
                Some("feature"),
                None,
            )?;
            let approve = || selected.merge_approve(&child.slug, Some("local test"), false);
            let complete = || selected.merge_complete(&child.slug, true);
            let check_report = |json: serde_json::Value| {
                assert_eq!(json["parent_build_slug"], "parent");
                assert_eq!(json["parent_verify_invalidated"], true);
                assert_eq!(json["cleanup_deferred"], false);
            };
            if same_build {
                // Simulate an existing Board where sibling targets were left unbound.
                board.conn().execute(
                    "UPDATE changes SET integration_change_id=NULL WHERE id=?",
                    [&source.id],
                )?;
                for error in [approve().unwrap_err(), complete().unwrap_err()] {
                    assert!(
                        error
                            .to_string()
                            .contains("integration destination changed"),
                        "{error}"
                    );
                }
                assert_eq!(git::head_sha(&api)?, before);
                assert!(Board::journal_for(board.conn(), &source.id)?.is_none());
                board.conn().execute(
                    "UPDATE changes SET integration_change_id=? WHERE id=?",
                    [&target.id, &source.id],
                )?;
            }
            if remote {
                check_report(selected.landing_json(&complete()?)?);
            } else {
                let key = Pin::resolve(&api)?.resource();
                let writer = LandingLease::take(&board, key.clone(), "writer", 300)?.unwrap();
                assert!(
                    approve()
                        .unwrap_err()
                        .to_string()
                        .contains("worktree write lease")
                );
                drop(writer);
                let lock = WorktreeLock::writer(
                    board.path().parent().unwrap(),
                    Some(&key),
                    None,
                    Duration::ZERO,
                )?
                .unwrap();
                assert!(approve().unwrap_err().to_string().contains("worktree lock"));
                drop(lock);
                assert_eq!(git::head_sha(&api)?, before);
                assert_eq!(
                    board
                        .get_change(&parent.id, "api")?
                        .unwrap()
                        .verify_receipt_id,
                    Some(receipt)
                );
                assert!(Board::journal_for(board.conn(), &source.id)?.is_none());
                check_report(selected.landing_json(&approve()?)?);
            }
            let retry = approve()?;
            assert_eq!(retry.outcome, "already_merged");
            check_report(selected.landing_json(&retry)?);
            let retry = complete()?;
            assert!(retry.already_finalized);
            check_report(selected.landing_json(&retry)?);
            let after = git::head_sha(&api)?;
            assert_eq!(after == before, remote);
            let updated = board.get_change(&parent.id, "api")?.unwrap();
            assert_eq!(updated.head_sha, Some(after));
            assert_eq!(updated.verify_receipt_id, None);
            assert_eq!(
                board
                    .get_change(&parent.id, "web")?
                    .unwrap()
                    .verify_receipt_id,
                Some(sibling)
            );
            assert_ne!(
                board.get_build_by_slug(&child.slug)?.unwrap().status,
                "merged"
            );
            let messages = board.read_messages(Some("parent"), None, None, 50)?;
            let notices: Vec<_> = messages
                .iter()
                .filter(|m| m.body.contains("Re-verify --change api"))
                .collect();
            assert_eq!(notices.len(), 1);
            assert_eq!(notices[0].body.contains("git pull --ff-only"), remote);
            assert_eq!(notices[0].body.contains("verify waived by"), !remote);
        }
        Ok(())
    }
}
