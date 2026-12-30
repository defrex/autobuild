//! Provision the compatibility change under a durable reservation. Ownership is
//! evidenced by the attempt-specific branch reflog and the worktree directory pin.
use super::*;
use crate::board::{
    assignments::Pin,
    coordination::{PendingStart, Reservation},
};
use crate::worktree_lock::WorktreeLock;
use anyhow::ensure;

pub(super) struct Provision<'a> {
    pub checkout: &'a crate::context::CheckoutBinding,
    pub path: PathBuf,
    pub physical_root: PathBuf,
    pub branch: String,
    pub target: &'a str,
    pub base: Option<&'a str>,
    pub lock: WorktreeLock,
}

impl Provision<'_> {
    fn root(&self) -> &Path {
        &self.checkout.main_root
    }

    fn write(&self, args: &[&str]) -> Result<()> {
        let mut cmd = Command::new("git");
        #[cfg(unix)]
        self.lock.inherit_in_child(&mut cmd);
        let out = cmd
            .current_dir(self.root())
            .env_remove("AB_INTERACTIVE_TOKEN")
            .args(args)
            .output()?;
        ensure!(
            out.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(())
    }

    fn owns_branch(&self, r: &Reservation) -> Result<()> {
        let reference = format!("refs/heads/{}", self.branch);
        ensure!(
            git::git_stdout(
                self.root(),
                &["reflog", "show", "-1", "--format=%gs", &reference]
            )? == format!("autobuild start {}", r.attempt)
                && Some(git::git_stdout(self.root(), &["rev-parse", &reference])?) == r.sha,
            "branch ownership changed: {}",
            self.branch
        );
        Ok(())
    }

    pub(super) fn validate(&self, r: &Reservation, clean: bool) -> Result<()> {
        r.pin
            .as_ref()
            .context("missing worktree identity")?
            .check()?;
        self.owns_branch(r)?;
        ensure!(
            self.path.join(".git").is_file()
                && crate::board::changes::registered(&self.path)? == *self.checkout
                && git::git_stdout(&self.path, &["symbolic-ref", "HEAD"])?
                    == format!("refs/heads/{}", self.branch)
                && Some(git::head_sha(&self.path)?) == r.sha,
            "worktree changed: {}",
            self.path.display()
        );
        ensure!(
            !clean
                || git::git_stdout(
                    &self.path,
                    &[
                        "--no-optional-locks",
                        "status",
                        "--porcelain",
                        "--ignored",
                        "--untracked-files=all"
                    ]
                )?
                .is_empty(),
            "worktree contains changes: {}",
            self.path.display()
        );
        Ok(())
    }

    pub fn prepare(
        &self,
        config: &Config,
        board: &Board,
        r: &mut Reservation,
        warnings: &mut Vec<String>,
    ) -> Result<()> {
        r.check(board.conn())?;
        let path = self.path.to_str().context("invalid worktree path")?;
        if r.phase == "reserved" {
            ensure!(
                !self.path.try_exists()? && !self.path.is_symlink(),
                "worktree path already exists: {path}"
            );
            ensure!(
                !git::branch_exists(self.root(), &self.branch)?,
                "branch already exists: {}",
                self.branch
            );
            let target = self.target;
            ensure!(
                git::branch_exists(self.root(), target)?,
                "target branch `{target}` does not exist locally"
            );
            let mut point = self
                .base
                .map(str::to_string)
                .unwrap_or_else(|| format!("refs/heads/{target}"));
            if self.base.is_none()
                && config.forge.is_enabled()
                && !board.has_active_branch(self.root(), target)?
            {
                match git::sync_target_from_origin(
                    self.root(),
                    target,
                    git::SyncMode::StartPoint,
                    git::BoundedGit::new(TARGET_SYNC_TIMEOUT),
                    &mut || Ok(r.check(board.conn()).is_ok()),
                ) {
                    Ok(sync) => {
                        if sync.start_point != target {
                            point = sync.start_point;
                        }
                        *warnings = sync.warnings;
                    }
                    Err(err) => warnings.push(format!(
                        "could not sync `{target}` from `origin` ({err:#}); the new worktree is rooted on local `{target}`"
                    )),
                }
            }
            r.sha = Some(git::git_stdout(
                self.root(),
                &[
                    "rev-parse",
                    "--verify",
                    "--end-of-options",
                    &format!("{point}^{{commit}}"),
                ],
            )?);
            r.advance("creating", None)?;
        }
        if r.phase == "creating" {
            if r.pin.is_none()
                && !self.path.try_exists()?
                && !self.path.is_symlink()
                && !git::branch_exists(self.root(), &self.branch)?
            {
                r.check(board.conn())?;
                let root = self.path.parent().context("missing worktree root")?;
                ensure!(
                    crate::config::profile::snapshot::destination(root)? == self.physical_root,
                    "worktree root redirected"
                );
                fs::create_dir_all(root)?;
                ensure!(
                    root.canonicalize()? == self.physical_root,
                    "worktree root redirected"
                );
                fs::create_dir(&self.path)?;
                r.pin = Some(Pin::resolve(&self.path)?);
                r.advance("creating", None)?;
                r.check(board.conn())?;
                r.pin.as_ref().context("missing pin")?.check()?;
                self.write(&[
                    "update-ref",
                    "--create-reflog",
                    "-m",
                    &format!("autobuild start {}", r.attempt),
                    &format!("refs/heads/{}", self.branch),
                    r.sha.as_deref().context("missing start SHA")?,
                    "",
                ])?;
                r.check(board.conn())?;
                r.pin.as_ref().context("missing pin")?.check()?;
                self.write(&["worktree", "add", path, &self.branch])?;
            }
            self.validate(r, true)?;
            r.advance("created", None)?;
        } else if r.phase == "created" {
            self.validate(r, true)?;
        }
        if r.phase == "created" {
            if let Some(setup) = config
                .commands
                .setup
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                r.advance("setup_running", None)?;
                r.check(board.conn())?;
                r.pin.as_ref().context("missing pin")?.check()?;
                let mut cmd = Command::new("sh");
                #[cfg(unix)]
                self.lock.inherit_in_child(&mut cmd);
                let out = cmd
                    .env_remove("AB_INTERACTIVE_TOKEN")
                    .arg("-lc")
                    .arg(setup)
                    .current_dir(&self.path)
                    .output()?;
                ensure!(
                    out.status.success(),
                    "setup command `{setup}` failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                );
                self.validate(r, false)?;
            }
            r.advance("setup_done", None)?;
        }
        self.validate(r, false)
    }

    pub fn cleanup(&self, board: &Board, r: &Reservation) -> Result<()> {
        if r.sha.is_none() {
            return Ok(());
        }
        if self.path.try_exists()? || self.path.is_symlink() {
            r.pin.as_ref().context("unowned path")?.check()?;
            if fs::read_dir(&self.path)?.next().is_none() {
                r.check(board.conn())?;
                fs::remove_dir(&self.path)?;
            } else {
                self.validate(r, true)?;
                r.check(board.conn())?;
                self.write(&[
                    "worktree",
                    "remove",
                    self.path.to_str().context("invalid path")?,
                ])?;
            }
        }
        if git::branch_exists(self.root(), &self.branch)? {
            self.owns_branch(r)?;
            ensure!(
                git::find_worktree_for_branch(self.root(), &self.branch)?.is_none(),
                "branch still checked out"
            );
            r.check(board.conn())?;
            self.write(&[
                "update-ref",
                "-d",
                &format!("refs/heads/{}", self.branch),
                r.sha.as_deref().unwrap(),
            ])?;
        }
        Ok(())
    }
}

pub(super) fn lock(board: &Board, attempt: &str) -> Result<WorktreeLock> {
    uuid::Uuid::parse_str(attempt).context("invalid start attempt UUID")?;
    let path = board.path().with_file_name(format!("start-{attempt}.lock"));
    WorktreeLock::try_acquire_path(&path)?.context("start creator still running")
}

impl Service {
    fn start_owner(&self, board: &Board) -> Result<Option<String>> {
        ensure!(!self.hook, "permission denied: hook");
        ensure!(
            !self.profile_tracker(),
            "start recovery requires a checkout"
        );
        if self.human() && !self.managed_context {
            return Ok(None);
        }
        let i = self.verified_instance_on(board)?;
        ensure!(
            i.kind == "director",
            "permission denied: Project Lead required"
        );
        if let Some(rs) = &self.config.roster {
            ensure!(
                rs.get(self.config.declared_role(&i))
                    .is_some_and(|r| r.allow.iter().any(|g| g == "builds" || g == "*")),
                "permission denied: builds required"
            );
            self.pinned_grant_on(board, &i, "builds")?;
        } else {
            ensure!(
                self.actor == "director",
                "permission denied: Director required"
            );
        }
        Ok(Some(i.id))
    }

    fn inspect_start(&self, board: &Board, slug: &str) -> Result<PendingStart> {
        let owner = self.start_owner(board)?;
        let p = board.pending_start(slug)?;
        ensure!(
            owner.is_none() || owner == p.owner,
            "permission denied: assigned Project Lead required"
        );
        Ok(p)
    }

    pub fn pending_start(&self, slug: &str) -> Result<PendingStart> {
        self.inspect_start(&self.open_board()?, slug)
    }

    pub fn dismiss_start(&self, slug: &str, attempt: &str) -> Result<PendingStart> {
        let board = self.open_board()?;
        let p = self.inspect_start(&board, slug)?;
        ensure!(p.attempt == attempt, "stale start attempt, inspect again");
        let _lock = lock(&board, attempt)?;
        board.dismiss_start(&p, |current| {
            let owner = self.start_owner(&board)?;
            ensure!(
                owner.is_none() || owner == current.owner,
                "permission denied: assigned Project Lead required"
            );
            Ok(())
        })?;
        Ok(p)
    }
}
