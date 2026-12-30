//! Synchronous, repository-serialized landing and recovery for both upgrade entry points.
use super::Outcome;
use crate::{
    board::{
        Board,
        forge::Guarded,
        mechanical_upgrade::{MechanicalUpgradePr as Pr, Notice},
    },
    config::Config,
    forge::{ForgeRpcError, ForgeText, client::ForgeAdapterClient},
    git::{self, BoundedGit},
    worktree_lock::WorktreeLock,
};
use ab_forge_protocol::*;
use anyhow::{Context, Result, bail, ensure};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

pub(crate) fn lock(root: &Path, wait: Duration) -> Result<Option<WorktreeLock>> {
    let dir = root.join(".autobuild/locks");
    let path = dir.join("repo-upgrade.lock");
    ensure!(
        !root.join(".autobuild").is_symlink() && !dir.is_symlink() && !path.is_symlink(),
        "unsafe upgrade lock path"
    );
    WorktreeLock::try_acquire_path_within(&path, wait.max(crate::worktree_lock::FORK_WINDOW_GRACE))
}
pub(crate) struct Landing<'a> {
    pub route: super::EscalationRoute,
    pub escalation_reason: Option<String>,
    pub shared: bool,
    pub root: &'a Path,
    pub config: &'a Config,
    pub board: Option<&'a mut Board>,
    pub holder: Option<&'a str>,
    pub stop: Arc<AtomicBool>,
    pub lock: &'a WorktreeLock,
}

fn done<T>(g: Guarded<T>) -> Result<T> {
    match g {
        Guarded::Done(v) => Ok(v),
        Guarded::Fenced => bail!("upgrade fenced"),
    }
}
fn label(p: &Pr) -> String {
    format!(
        "Autobuild {} on {} {} ({})",
        p.version,
        p.branch,
        ForgeText(p.pr_url.as_deref().unwrap_or("")),
        p.head_sha
    )
}
#[derive(Debug)]
pub(crate) enum Deferred {
    Busy,
    Transport,
}
impl std::fmt::Display for Deferred {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Busy => "merge target busy",
            Self::Transport => "forge temporarily unavailable",
        })
    }
}
fn transport(e: anyhow::Error) -> anyhow::Error {
    if e.downcast_ref::<ForgeRpcError>()
        .is_some_and(|r| !matches!(r.code, ERR_RATE_LIMITED | ERR_UPSTREAM_ERROR))
    {
        e
    } else {
        e.context(Deferred::Transport)
    }
}
pub(crate) fn escalation(p: &Pr, reason: &str, shared: bool) -> Notice {
    let procedure = if p.pm.is_some() {
        format!(
            "Update @defrex/autobuild to {} with {} in {} and include the lockfile. {}",
            p.version,
            p.pm.as_deref().unwrap(),
            p.package_dir_rel
                .as_deref()
                .unwrap_or(Path::new("."))
                .display(),
            if !shared {
                "Leave personal skills to startup."
            } else {
                "Run the new ab skills upgrade and ab skills upgrade --check."
            }
        )
    } else {
        crate::skill_upgrade::procedure::skill_upgrade_notice_body(&p.version, &p.fingerprint, &[])
    };
    Notice::Intake(format!(
        "{} needs a Tier 2 fast-track upgrade build. Reuse existing work. {}\n{procedure}",
        label(p),
        ForgeText(reason)
    ))
}
impl Landing<'_> {
    pub fn guard(&mut self) -> Result<()> {
        ensure!(!self.stop.load(Ordering::SeqCst), "upgrade stopped");
        if let Some(b) = self.board.as_deref_mut() {
            ensure!(b.upgrade_guard(self.holder, None)?, "upgrade fenced")
        } else {
            ensure!(self.holder.is_none(), "missing supervisor board")
        }
        Ok(())
    }
    fn opts(&self) -> BoundedGit<'_> {
        BoundedGit::new(Duration::from_secs(90)).with_stop(Some(&self.stop))
    }
    pub fn git(&mut self, dir: &Path, args: &[&str]) -> Result<String> {
        self.guard()?;
        let result = self.run_git(dir, args, Some(&self.stop.clone()));
        self.guard()?;
        result
    }
    // Let the caller register cleanup before checking for takeover after creation.
    pub fn create_branch(&mut self, p: &Pr) -> Result<()> {
        self.guard()?;
        self.run_git(
            self.root,
            &[
                "update-ref",
                &format!("refs/heads/{}", p.branch),
                &p.head_sha,
                "",
            ],
            Some(&self.stop.clone()),
        )?;
        Ok(())
    }
    // Only for owned resources under the repository lock. Cleanup must survive cancellation.
    pub fn cleanup_git(&mut self, args: &[&str]) -> Result<String> {
        self.run_git(self.root, args, None)
    }
    fn run_git(&mut self, dir: &Path, args: &[&str], stop: Option<&AtomicBool>) -> Result<String> {
        let cmd = git::git_command_with_stop(dir, args, stop);
        if stop.is_some() {
            self.guard()?;
        }
        let out = git::run_bounded_sharing_lock(
            cmd,
            BoundedGit::new(Duration::from_secs(90)).with_stop(stop),
            self.lock,
            "repo-upgrade",
        )?;
        if !out.success() {
            let failure = git::BoundedOutput {
                code: out.code,
                stdout: String::new(),
                stderr: out.stderr,
                timed_out: out.timed_out,
                stopped: out.stopped,
                pid: out.pid,
            };
            bail!("git {}: {}", args[0], failure.failure_summary())
        }
        ensure!(
            !out.stdout_overflow && !out.stdout_incomplete,
            "incomplete git {} output",
            args[0]
        );
        Ok(String::from_utf8(out.stdout)?
            .trim_end_matches('\n')
            .to_owned())
    }
    fn binding(&mut self) -> Result<String> {
        let f = &self.config.forge;
        let remote = self.git(self.root, &["remote", "get-url", "--push", "origin"])?;
        use sha2::{Digest, Sha256};
        Ok(format!(
            "{:x}",
            Sha256::digest(format!(
                "{:?}",
                (&f.provider, &f.command, &f.github.repo, remote)
            ))
        ))
    }
    fn client(&self) -> Result<ForgeAdapterClient> {
        Ok(ForgeAdapterClient::for_config(self.root, self.config)?.with_stop(self.stop.clone()))
    }
    fn policy_notice(&self, notice: Option<Notice>) -> Option<Notice> {
        match notice {
            Some(Notice::General(body)) if self.config.forge.merge_policy == "human" => {
                Some(Notice::Quiet(body))
            }
            other => other,
        }
    }
    fn advance(&mut self, p: &mut Pr, status: &str, n: Option<Notice>) -> Result<()> {
        self.guard()?;
        let n = self.policy_notice(n);
        let from = std::mem::replace(&mut p.status, status.into());
        if let Some(b) = self.board.as_deref_mut() {
            done(b.advance_upgrade(
                self.holder,
                &from,
                p,
                n,
                self.config.tickets.project_lead.as_deref(),
            )?)?;
        }
        p.revision += 1;
        Ok(())
    }
    pub fn record(&mut self, p: &Pr, n: Option<Notice>) -> Result<()> {
        self.guard()?;
        let n = self.policy_notice(n);
        if let Some(b) = self.board.as_deref_mut() {
            let key = if p.pm.is_some() {
                format!("pin:{}:{}", p.version, p.fingerprint)
            } else {
                p.fingerprint.clone()
            };
            done(b.record_landing(
                self.holder,
                &key,
                &p.version,
                n,
                self.config.tickets.project_lead.as_deref(),
            )?)?;
        }
        Ok(())
    }
    pub fn commit(&mut self, p: &mut Pr, dir: &Path, plan: &serde_json::Value) -> Result<()> {
        if p.pm.is_some() {
            ensure!(
                self.git(dir, &["symbolic-ref", "--short", "HEAD"])? == p.branch,
                "unexpected worktree branch"
            );
        } else {
            ensure!(
                self.git(dir, &["rev-parse", "--abbrev-ref", "HEAD"])? == "HEAD",
                "expected detached upgrade worktree"
            );
        }
        ensure!(
            self.git(dir, &["rev-parse", "HEAD"])? == p.base_sha,
            "worktree moved"
        );
        let mut paths = std::collections::BTreeSet::new();
        if !p.fingerprint.is_empty() {
            for f in plan["files"].as_array().context("missing plan files")? {
                let name = f["skill"].as_str().context("skill name")?;
                let rel = f["file"].as_str().context("file name")?;
                ensure!(
                    name.starts_with("ab-")
                        && !name.contains('/')
                        && Path::new(rel)
                            .components()
                            .all(|c| matches!(c, std::path::Component::Normal(_))),
                    "invalid skill path"
                );
                for prefix in [".agents/skills", ".agents/skills/.ab-pristine"] {
                    paths.insert(format!("{prefix}/{name}/{rel}"));
                }
                paths.insert(format!(".claude/skills/{name}"));
            }
        }
        if let Some(pkg) = &p.package_dir_rel {
            paths.insert(pkg.join("package.json").display().to_string());
            for ancestor in pkg.ancestors() {
                let mut found = false;
                for file in [
                    "bun.lock",
                    "bun.lockb",
                    "package-lock.json",
                    "pnpm-lock.yaml",
                    "yarn.lock",
                    "npm-shrinkwrap.json",
                ] {
                    if dir.join(ancestor).join(file).try_exists()? {
                        paths.insert(ancestor.join(file).display().to_string());
                        found = true;
                    }
                }
                if found {
                    break;
                }
            }
        }
        let staged = self.git(
            dir,
            &["diff", "--cached", "--no-renames", "--name-only", "-z"],
        )?;
        ensure!(
            staged.split_terminator('\0').all(|f| paths.contains(f)),
            "unexpected staged paths"
        );
        let diff = self.git(dir, &["diff", "--no-renames", "--name-only", "-z", "HEAD"])?;
        let untracked = self.git(dir, &["ls-files", "--others", "--exclude-standard", "-z"])?;
        let mut args = vec!["--literal-pathspecs", "add", "-A", "--"];
        for file in diff.split_terminator('\0') {
            ensure!(paths.contains(file), "unexpected tracked edit {file}");
            args.push(file)
        }
        args.extend(
            untracked
                .split_terminator('\0')
                .filter(|f| paths.contains(*f)),
        );
        ensure!(args.len() > 4, "no managed changes to commit");
        self.git(dir, &args)?;
        let title = format!(
            "Upgrade Autobuild {} to {}\n\n{}\nAuto-merged skills: {}",
            p.kind,
            p.version,
            plan["counts"],
            p.auto_merged_skills.join(", ")
        );
        self.git(dir, &["commit", "-m", &title])?;
        p.head_sha = self.git(dir, &["rev-parse", "HEAD"])?;
        let committed = self.git(
            dir,
            &[
                "diff",
                "--name-only",
                "--no-renames",
                "-z",
                &p.base_sha,
                &p.head_sha,
            ],
        )?;
        ensure!(
            committed.split_terminator('\0').all(|f| paths.contains(f)),
            "unexpected committed paths"
        );
        Ok(())
    }

    pub fn land(&mut self, p: &mut Pr) -> Result<Outcome> {
        if !self.config.forge.is_enabled() {
            let resource = format!("merge:{}", p.target_branch);
            let owner = format!("upgrade:{}", uuid::Uuid::new_v4());
            self.guard()?;
            if let Some(b) = self.board.as_deref_mut()
                && !done(b.upgrade_target(self.holder, &resource, &owner, true)?)?
            {
                return Err(anyhow::Error::msg(Deferred::Busy));
            }
            let ff = (|| -> Result<()> {
                git::guard_upgrade_checkout(self.root, self.lock)?;
                ensure!(
                    self.git(self.root, &["symbolic-ref", "--short", "HEAD"])? == p.target_branch
                        && self.git(self.root, &["rev-parse", "HEAD"])? == p.base_sha,
                    "target moved or not checked out"
                );
                self.git(
                    self.root,
                    &["merge-base", "--is-ancestor", &p.base_sha, &p.head_sha],
                )?;
                self.git(self.root, &["merge", "--ff-only", &p.head_sha])?;
                ensure!(
                    self.git(self.root, &["rev-parse", "HEAD"])? == p.head_sha,
                    "failed to verify fast-forward"
                );
                Ok(())
            })();
            if let Some(b) = self.board.as_deref_mut() {
                done(b.upgrade_target(self.holder, &resource, &owner, false)?)?;
            }
            let mut notes = vec![];
            if let Err(e) = &ff {
                notes.push(format!("{} ready. {e}. Check out a clean {} and fast-forward with git merge --ff-only {}",label(p),p.target_branch,p.head_sha));
            }
            if !p.auto_merged_skills.is_empty() {
                notes.push(format!(
                    "FYI auto-merged skills: {}",
                    p.auto_merged_skills.join(", ")
                ))
            }
            self.record(
                p,
                (!notes.is_empty()).then(|| Notice::General(notes.join("\n"))),
            )?;
            p.status = if ff.is_ok() { "landed" } else { "branch_ready" }.into();
            return Ok(if ff.is_ok() {
                Outcome::Upgraded
            } else {
                Outcome::BranchReady
            });
        }
        self.guard()?;
        ensure!(
            self.client()?.capabilities().map_err(transport)?.create_pr,
            "forge lacks create_pr"
        );
        p.binding = self.binding()?;
        ensure!(
            self.remote(p).map_err(transport)?.is_empty(),
            "remote branch already exists"
        );
        ensure!(
            self.lookup(p).map_err(transport)?.is_none(),
            "PR already exists for this branch"
        );
        self.guard()?;
        if let Some(b) = self.board.as_deref_mut() {
            p.id = done(b.reserve_upgrade(self.holder, p)?)?;
        }
        self.resume(p)
    }

    fn remote(&mut self, p: &Pr) -> Result<String> {
        Ok(self
            .git(
                self.root,
                &[
                    "ls-remote",
                    "--refs",
                    "origin",
                    &format!("refs/heads/{}", p.branch),
                ],
            )?
            .split_whitespace()
            .next()
            .unwrap_or("")
            .into())
    }
    fn lookup(&mut self, p: &Pr) -> Result<Option<WirePullRequest>> {
        self.guard()?;
        let got = self.client()?.pr_get(&PrGetParams {
            branch: Some(p.branch.clone()),
            ..Default::default()
        })?;
        self.guard()?;
        Ok(got.pr)
    }
    pub fn resume(&mut self, p: &mut Pr) -> Result<Outcome> {
        ensure!(
            p.binding == self.binding()? && self.config.base_branch == p.target_branch,
            "forge binding changed"
        );
        let version = semver::Version::parse(&p.version)?;
        let expected = match p.kind.as_str() {
            "skills_only" if p.pm.is_none() => format!("ab/upgrade-skills-{version}"),
            "binary_and_skills" if p.pm.is_some() => format!("ab/upgrade-{version}"),
            _ => bail!("inconsistent upgrade kind"),
        };
        ensure!(p.branch == expected, "unexpected reserved branch");
        let reference = format!("refs/heads/{}", p.branch);
        ensure!(
            self.git(self.root, &["rev-parse", &reference])? == p.head_sha
                && self.git(self.root, &["rev-parse", &format!("{}^", p.head_sha)])? == p.base_sha,
            "reserved commit changed"
        );
        ensure!(
            git::find_worktree_for_branch_bounded(self.root, &p.branch, self.opts())?.is_none(),
            "reserved branch is checked out"
        );
        let pr = if let Some(pr) = self.lookup(p)? {
            pr
        } else {
            let remote = self.remote(p)?;
            if remote.is_empty() {
                if let Err(e) = self.git(
                    self.root,
                    &[
                        "push",
                        &format!("--force-with-lease={reference}:"),
                        "origin",
                        &format!("{}:{reference}", p.head_sha),
                    ],
                ) {
                    if self.remote(p)?.is_empty() {
                        return self.escalate(p, &e.to_string());
                    }
                    ensure!(self.remote(p)? == p.head_sha, "remote branch changed");
                }
            } else if remote != p.head_sha {
                return self.escalate(p, "remote branch changed");
            }
            ensure!(
                self.remote(p)? == p.head_sha,
                "remote commit differs after push"
            );
            self.guard()?;
            let created = self.client()?.pr_create(&PrCreateParams {
                head: p.branch.clone(),
                base: p.target_branch.clone(),
                title: format!("Upgrade Autobuild {} to {}", p.kind, p.version),
                body: format!(
                    "Mechanical upgrade at {}. Auto-merged skills: {}",
                    p.head_sha,
                    p.auto_merged_skills.join(", ")
                ),
                draft: false,
            });
            self.guard()?;
            let created = match created {
                Ok(c) => c,
                Err(e)
                    if e.downcast_ref::<ForgeRpcError>().is_some_and(|r| {
                        !matches!(r.code, ERR_RATE_LIMITED | ERR_UPSTREAM_ERROR)
                    }) =>
                {
                    return self.escalate(p, &e.to_string());
                }
                Err(e) => return Err(e),
            };
            let got = self.lookup(p)?.context("PR not visible yet")?;
            ensure!(
                created.number == got.number
                    && created.url == got.url
                    && created.head_sha == p.head_sha
                    && matches!(created.state, PrState::Open | PrState::Draft),
                "created PR identity mismatch"
            );
            got
        };
        if pr.number == 0
            || pr.url.is_empty()
            || pr.head_branch != p.branch
            || pr.base_branch != p.target_branch
        {
            return self.escalate(p, "PR identity mismatch");
        }
        p.pr_number = Some(pr.number);
        p.pr_url = Some(pr.url);
        if pr.merged || pr.state == PrState::Merged {
            return self.complete(p, pr.head_sha != p.head_sha);
        }
        if pr.head_sha != p.head_sha {
            return self.escalate(p, "PR head changed");
        }
        if pr.state == PrState::Closed {
            return self.escalate(p, "closed without merge");
        }
        ensure!(
            matches!(pr.state, PrState::Open | PrState::Draft),
            "unknown PR state"
        );
        self.notify(p, false)?;
        Ok(Outcome::PrOpen)
    }
    fn notify(&mut self, p: &mut Pr, manual: bool) -> Result<()> {
        let mut notes = vec![];
        if !p.notified && (manual || self.config.forge.merge_policy == "human") {
            notes.push("NEEDS YOUR INPUT: review and land manually".to_string());
            p.notified = true;
        }
        if !p.fyi && !p.auto_merged_skills.is_empty() {
            notes.push(format!(
                "FYI auto-merged skills: {}",
                p.auto_merged_skills.join(", ")
            ));
            p.fyi = true;
        }
        if !notes.is_empty() || p.status == "opening" {
            let n = (!notes.is_empty())
                .then(|| Notice::General(format!("{}\n{}", label(p), notes.join("\n"))));
            self.advance(p, "open", n)?;
        }
        Ok(())
    }
    fn escalate(&mut self, p: &mut Pr, why: &str) -> Result<Outcome> {
        let n =
            (self.route == super::EscalationRoute::Intake).then(|| escalation(p, why, self.shared));
        self.advance(p, "escalated", n)?;
        self.escalation_reason = Some(why.into());
        Ok(Outcome::EscalateTier2)
    }
    fn complete(&mut self, p: &mut Pr, changed: bool) -> Result<Outcome> {
        if changed {
            // Record an observed external landing without authorizing sync or restart.
            let notice = Notice::Quiet(format!(
                "Merged {} externally at a different head or destination. Check the landing manually.",
                label(p)
            ));
            self.advance(p, "merged", Some(notice))?;
            return Ok(Outcome::ManualRequired);
        }
        let n = Notice::Quiet(format!("Merged {}", label(p)));
        if p.pm.is_some() {
            p.sync_status = Some("pending".into())
        }
        self.advance(p, "merged", Some(n))?;
        Ok(Outcome::Upgraded)
    }
}

impl Landing<'_> {
    pub fn poll(&mut self, p: &mut Pr) -> Result<()> {
        self.guard()?;
        ensure!(
            self.config.forge.is_enabled()
                && self.binding()? == p.binding
                && self.config.base_branch == p.target_branch,
            "upgrade forge or base changed"
        );
        if p.status == "opening" {
            self.resume(p)?;
        } else if p.status == "open" {
            self.observe(p)?;
        }
        if p.status == "merged" {
            let dist = crate::skills::SkillDistribution::embedded();
            if p.fingerprint == dist.fingerprint()
                && crate::skill_upgrade::check(
                    &crate::skills::SkillTree::shared(self.root),
                    &dist,
                    Some(self.root),
                )
                .is_ok_and(|c| c.ok && c.violations.is_empty())
            {
                self.guard()?;
                done(
                    self.board
                        .as_deref_mut()
                        .unwrap()
                        .clear_skill_upgrade_notices(
                            self.holder,
                            crate::board::skill_upgrade::NoticeScope::Shared,
                        )?,
                )?;
            }
            if p.sync_status.as_deref() == Some("pending") {
                self.sync(p)?;
            }
        }
        Ok(())
    }
    fn observe(&mut self, p: &mut Pr) -> Result<()> {
        let client = self.client()?;
        let got = client.pr_get(&PrGetParams {
            pr_number: p.pr_number,
            include_merge_status: true,
            ..Default::default()
        })?;
        self.guard()?;
        let pr = got.pr.context("tracked PR missing")?;
        ensure!(
            Some(pr.number) == p.pr_number && Some(&pr.url) == p.pr_url.as_ref(),
            "tracked PR identity mismatch"
        );
        if pr.merged || pr.state == PrState::Merged {
            self.complete(
                p,
                pr.head_sha != p.head_sha
                    || pr.head_branch != p.branch
                    || pr.base_branch != p.target_branch,
            )?;
            return Ok(());
        }
        let status = got
            .merge_status
            .as_ref()
            .filter(|s| s.head_sha == p.head_sha);
        let why = if pr.state == PrState::Closed {
            Some("closed unmerged")
        } else if pr.state == PrState::Unknown {
            return Ok(());
        } else if pr.head_branch != p.branch
            || pr.head_sha != p.head_sha
            || pr.base_branch != p.target_branch
        {
            Some("PR head or base changed")
        } else if pr.mergeable == Some(false) {
            Some("merge conflict")
        } else if status.is_some_and(|s| s.human_changes_requested) {
            Some("human requested changes")
        } else if status.is_some_and(|s| s.ci == MergeCiStatus::Failed) {
            Some("CI failed")
        } else {
            None
        };
        if let Some(reason) = why {
            self.escalate(p, reason)?;
            return Ok(());
        }
        let f = &self.config.forge;
        let auto = f.provider == "github" && f.github.auto_merge;
        self.notify(
            p,
            got.merge_status.is_none()
                || (p.requested && status.is_some_and(|s| s.auto_merge_enabled == Some(false))),
        )?;
        if f.merge_policy != "director" || pr.state != PrState::Open || p.requested {
            return Ok(());
        }
        let Some(s) = status else { return Ok(()) };
        if s.ci == MergeCiStatus::Unknown || s.auto_merge_enabled == Some(true) {
            return Ok(());
        }
        if !auto && !matches!(s.ci, MergeCiStatus::Passed | MergeCiStatus::None) {
            return Ok(());
        }
        let current = crate::config::resolve_layout(self.root).layout()?.load()?;
        if current.forge != *f || current.base_branch != p.target_branch {
            return Ok(());
        }
        if auto {
            p.requested = true;
            self.advance(p, "open", None)?;
        }
        self.guard()?;
        if !auto
            && !self
                .board
                .as_deref_mut()
                .unwrap()
                .upgrade_guard(self.holder, Some(p))?
        {
            return Ok(());
        }
        let result = client.merge_checked(&PrMergeParams {
            expected_head_branch: Some(p.branch.clone()),
            expected_base_branch: Some(p.target_branch.clone()),
            pr_url: p.pr_url.clone(),
            pr_number: p.pr_number,
            head_sha: p.head_sha.clone(),
            auto_merge: Some(auto),
            ..Default::default()
        });
        self.guard()?;
        match result {
            Ok(r)
                if matches!(
                    r.status,
                    PrMergeStatus::Merged | PrMergeStatus::AlreadyMerged
                ) =>
            {
                self.complete(p, false)?;
            }
            Ok(_) => {}
            Err(e)
                if e.downcast_ref::<ForgeRpcError>()
                    .is_some_and(|r| matches!(r.code, ERR_NOT_MERGEABLE | ERR_SHA_MISMATCH)) =>
            {
                self.escalate(p, &e.to_string())?;
            }
            Err(e) => return Err(e),
        }
        Ok(())
    }
    pub(super) fn sync(&mut self, p: &mut Pr) -> Result<()> {
        let rel = p
            .package_dir_rel
            .as_ref()
            .context("missing package directory")?;
        ensure!(
            rel.components()
                .all(|c| matches!(c, std::path::Component::Normal(_))),
            "unsafe package directory"
        );
        let dir = self.root.join(rel);
        let pm = p.pm.as_deref().context("missing package manager")?;
        ensure!(
            matches!(pm, "bun" | "npm" | "pnpm" | "yarn"),
            "invalid package manager"
        );
        if !dir.join("package.json").exists() {
            return Ok(());
        }
        ensure!(
            dir.join("package.json").canonicalize()?
                == self.root.canonicalize()?.join(rel).join("package.json"),
            "unsafe package manifest"
        );
        if !target_manifest(&dir, &p.version)?
            || self.git(self.root, &["symbolic-ref", "--short", "HEAD"])? != p.target_branch
        {
            return Ok(());
        }
        git::guard_upgrade_checkout(self.root, self.lock)?;
        let installed = |ctx: &mut Self| -> Result<bool> {
            let Some(exe) = super::repo_pinned::find_new_ab(&dir, ctx.root) else {
                return Ok(false);
            };
            let mut cmd = std::process::Command::new(exe);
            cmd.arg("--version").current_dir(&dir);
            for key in super::exec::scrubbed_env() {
                cmd.env_remove(key);
            }
            ctx.guard()?;
            let out = git::run_bounded(cmd, ctx.opts(), None)?;
            Ok(out.success()
                && crate::restart::probe::parse_version_output(&out.stdout)
                    .is_some_and(|v| v.to_string() == p.version))
        };
        if !installed(self)? {
            let mut cmd = std::process::Command::new(pm);
            cmd.arg("install").current_dir(&dir);
            for key in super::exec::scrubbed_env() {
                cmd.env_remove(key);
            }
            self.guard()?;
            let out =
                git::run_bounded(cmd, self.opts().with_timeout(super::exec::PM_TIMEOUT), None);
            self.guard()?;
            if !out.is_ok_and(|o| o.success()) || !installed(self)? {
                p.sync_status = Some("failed".into());
                return self.advance(
                    p,
                    "merged",
                    Some(Notice::General(format!(
                        "{} landed but sync failed. Retry {pm} install in {}",
                        label(p),
                        dir.display()
                    ))),
                );
            }
        }
        p.sync_status = Some("done".into());
        self.advance(p, "merged", None)
    }
}
pub fn target_manifest(dir: &Path, v: &str) -> Result<bool> {
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("package.json"))?)?;
    Ok(super::detect::DepSection::ALL.iter().any(|s| {
        manifest[s.key()][super::detect::NPM_PACKAGE]
            .as_str()
            .is_some_and(|spec| spec.strip_prefix(['^', '~']).unwrap_or(spec) == v)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn landing_policy_quiets_human_fyi_but_preserves_escalations() -> Result<()> {
        for policy in ["human", "director"] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path();
            let lock = lock(root, Duration::ZERO)?.unwrap();
            let mut board = Board::open_and_init(&root.join("board.db"))?;
            board.seed_reactive("helper");
            let mut config = Config::default();
            config.forge.merge_policy = policy.into();
            let mut p = Pr {
                kind: "skills_only".into(),
                status: "opening".into(),
                auto_merged_skills: vec!["@helper".into()],
                pr_number: Some(1),
                pr_url: Some("https://example.org/pull/1".into()),
                ..Default::default()
            };
            p.id = done(board.reserve_upgrade(None, &p)?)?;
            let mut landing = Landing {
                route: crate::upgrade::EscalationRoute::Intake,
                escalation_reason: None,
                shared: true,
                root,
                board: Some(&mut board),
                config: &config,
                holder: None,
                stop: Arc::default(),
                lock: &lock,
            };
            landing.notify(&mut p, false)?;
            landing.notify(&mut p, false)?;
            let b = landing.board.as_deref().unwrap();
            let msgs = b.read_messages(Some("general"), None, None, 10)?;
            assert_eq!(msgs.len(), 1);
            assert!(msgs[0].body.contains("FYI auto-merged skills: @helper"));
            assert_eq!(msgs[0].body.contains("NEEDS YOUR INPUT"), policy == "human");
            assert_eq!(
                b.list_pending_wakes(None)?.len(),
                usize::from(policy == "director")
            );
            landing.escalate(&mut p, "failed")?;
            assert_eq!(
                board.list_pending_wakes(Some("director"))?.len(),
                1 + usize::from(policy == "director")
            );
        }
        Ok(())
    }
}
