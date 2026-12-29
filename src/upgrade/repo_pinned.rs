//! The repo-pinned worktree helper ([ADR 030] §1): in a temporary worktree off `base_branch` on
//! `ab/upgrade-<ver>`, update the pinned dependency, confirm the new `ab --version`, and run its
//! `ab skills upgrade --plan --json` for the combined Phase 1 + Phase 2 plan. Landing the result
//! (fast-forward or mechanical PR) is a later step; this module stops at the plan.
//!
//! [ADR 030]: ../../docs/decisions/030-tiered-deterministic-upgrades.md

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use semver::Version;
use serde::Serialize;

use super::detect::RepoPinnedNpm;
use super::exec::{CommandSpec, Exec, PM_TIMEOUT};
use super::npm;
use crate::git;
use crate::restart::ProbeCommand;

/// The tier fields of `ab skills upgrade --plan --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlanSummary {
    pub fingerprint: Option<String>,
    pub tier: u8,
    pub tier_name: String,
    pub auto_merged_skills: Vec<String>,
}

impl PlanSummary {
    pub fn parse(plan: &serde_json::Value) -> Result<Self> {
        let tier = plan
            .get("tier")
            .and_then(|v| v.as_u64())
            .and_then(|v| u8::try_from(v).ok())
            .ok_or_else(|| anyhow!("skills plan has no numeric `tier`"))?;
        let tier_name = plan
            .get("tier_name")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("skills plan has no `tier_name`"))?
            .to_string();
        let auto_merged_skills = plan
            .get("auto_merged_skills")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|s| s.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        Ok(Self {
            fingerprint: plan["fingerprint"].as_str().map(str::to_owned),
            tier,
            tier_name,
            auto_merged_skills,
        })
    }
}

/// `ab/upgrade-<version>`.
pub fn upgrade_branch(version: &Version) -> String {
    format!("ab/upgrade-{version}")
}

/// A prepared upgrade worktree. Dropping it while armed removes the worktree and branch.
#[derive(Debug)]
pub struct Prepared {
    pub main_root: PathBuf,
    pub worktree: PathBuf,
    pub branch: String,
    /// The new `ab` (`node_modules/.bin/ab`).
    pub new_ab: PathBuf,
    /// The package-manager command that ran.
    pub command: String,
    pub plan: serde_json::Value,
    pub summary: PlanSummary,
    armed: bool,
}

impl Prepared {
    pub fn keep_branch(mut self) -> Result<()> {
        self.armed = false;
        git::remove_worktree(&self.main_root, &self.worktree)
    }
    /// Removes the worktree and branch; `Drop` does nothing afterwards.
    pub fn cleanup(mut self) -> Result<()> {
        self.armed = false;
        cleanup_paths(&self.main_root, &self.worktree, &self.branch)
    }

    #[cfg(test)]
    pub(crate) fn is_armed(&self) -> bool {
        self.armed
    }
}

impl Drop for Prepared {
    fn drop(&mut self) {
        if self.armed {
            self.armed = false;
            let _ = cleanup_paths(&self.main_root, &self.worktree, &self.branch);
        }
    }
}

fn cleanup_paths(main_root: &Path, worktree: &Path, branch: &str) -> Result<()> {
    git::remove_worktree(main_root, worktree)?;
    git::delete_branch(main_root, branch)
}

/// Cleans up on drop until disarmed (covers every error after the worktree exists).
struct Guard<'a> {
    main_root: &'a Path,
    worktree: &'a Path,
    branch: &'a str,
    armed: bool,
}

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = cleanup_paths(self.main_root, self.worktree, self.branch);
        }
    }
}

/// The first `node_modules/.bin/ab` walking up from `pkg` to `worktree` (monorepos hoist it).
pub fn find_new_ab(pkg: &Path, worktree: &Path) -> Option<PathBuf> {
    let mut dir = Some(pkg);
    while let Some(d) = dir {
        let candidate = d.join("node_modules").join(".bin").join("ab");
        if candidate.exists() {
            return Some(candidate);
        }
        if d == worktree || !d.starts_with(worktree) {
            break;
        }
        dir = d.parent();
    }
    None
}

/// Inputs of [`prepare`].
pub struct PrepareRequest<'a> {
    pub main_root: &'a Path,
    pub base_branch: &'a str,
    pub pinned: &'a RepoPinnedNpm,
    pub version: &'a Version,
    /// Where the worktree goes: `<worktrees_root>/_upgrade-<version>`.
    pub worktrees_root: &'a Path,
}

/// Creates the worktree, updates the dependency, verifies the new `ab` and plans the skills.
pub fn prepare(
    req: &PrepareRequest<'_>,
    exec: &dyn Exec,
    probe_version: &dyn Fn(&ProbeCommand, Duration) -> Option<Version>,
) -> Result<Prepared> {
    let branch = upgrade_branch(req.version);
    let worktree = req.worktrees_root.join(format!("_upgrade-{}", req.version));
    if git::branch_exists(req.main_root, &branch)? {
        bail!(
            "branch `{branch}` already exists (a leftover upgrade?); remove it first: git worktree remove --force {} ; git branch -D {branch}",
            worktree.display()
        );
    }
    git::create_worktree(req.main_root, req.base_branch, &branch, &worktree)?;
    let mut guard = Guard {
        main_root: req.main_root,
        worktree: &worktree,
        branch: &branch,
        armed: true,
    };

    let pkg = worktree.join(&req.pinned.package_dir_rel);
    let p = req.pinned;
    let args = npm::repo_add_args(p.pm, p.dep_section, p.exact, &req.version.to_string());
    let command = npm::display(p.pm.program(), &args);
    let status = exec.run(
        &CommandSpec::new(p.pm.program(), &args)
            .cwd(&pkg)
            .timeout(PM_TIMEOUT),
    )?;
    if !status.success() {
        bail!("`{command}` failed in {} ({status})", pkg.display());
    }

    let new_ab = find_new_ab(&pkg, &worktree).ok_or_else(|| {
        anyhow!(
            "`{command}` finished but no node_modules/.bin/ab exists between {} and {}",
            pkg.display(),
            worktree.display()
        )
    })?;
    let got = probe_version(
        &ProbeCommand::Native {
            exe: new_ab.clone(),
        },
        Duration::from_secs(30),
    );
    if got.as_ref() != Some(req.version) {
        bail!(
            "`{command}` finished but {} reports {}, not {}",
            new_ab.display(),
            got.map_or_else(|| "no version".to_string(), |v| v.to_string()),
            req.version
        );
    }

    let (status, out) = exec.output(
        &CommandSpec::new(&new_ab, &["skills", "upgrade", "--plan", "--json"]).cwd(&worktree),
    )?;
    if !status.success() {
        bail!(
            "`{} skills upgrade --plan --json` failed in {} ({status})",
            new_ab.display(),
            worktree.display()
        );
    }
    let plan: serde_json::Value =
        serde_json::from_slice(&out).context("the skills plan is not valid JSON")?;
    let summary = PlanSummary::parse(&plan)?;

    guard.armed = false;
    drop(guard);
    Ok(Prepared {
        main_root: req.main_root.to_path_buf(),
        worktree,
        branch,
        new_ab,
        command,
        plan,
        summary,
        armed: true,
    })
}
