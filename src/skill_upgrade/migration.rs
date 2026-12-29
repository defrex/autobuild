//! Explicit role migration is independent from the skill merge and its tiers.
use crate::{
    config::{
        self, CONFIG_FILE, ConfigSources, LOCAL_CONFIG_LABEL, LayoutKind, PERSONAL_CONFIG_LABEL,
    },
    git, skill_fs,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{fs, io::Write, path::Path};

const JOURNAL: &str = ".autobuild/director-migration.json";

pub(crate) fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub(crate) fn read(root: &Path, key: &str) -> Result<Option<Vec<u8>>> {
    let node =
        skill_fs::probe(root, key).map_err(|_| anyhow::anyhow!("unsafe or unreadable {key}"))?;
    Ok(node.bytes().map(Vec::from))
}

#[cfg(unix)]
fn mode(path: &Path) -> Result<u32> {
    use std::os::unix::fs::MetadataExt;
    let meta = path.symlink_metadata()?;
    ensure!(
        meta.is_file() && meta.nlink() == 1,
        "expected unlinked regular file"
    );
    Ok(meta.mode() & 0o777)
}
#[cfg(not(unix))]
fn mode(_: &Path) -> Result<u32> {
    Ok(0)
}

pub(crate) fn replace(
    root: &Path,
    key: &str,
    old: Option<&[u8]>,
    bytes: &[u8],
    permissions: u32,
) -> Result<()> {
    let path = root.join(key);
    let dir = path.parent().context("missing directory")?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(permissions))?;
    }
    tmp.as_file().sync_all()?;
    ensure!(
        read(root, key)?.as_deref() == old,
        "concurrent edit to {key}"
    );
    tmp.persist(&path)?;
    #[cfg(unix)]
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}

#[derive(Deserialize, Serialize)]
struct Journal {
    version: u8,
    original: Vec<u8>,
    mode: u32,
    before: String,
    after: String,
    phase: Phase,
}
#[derive(Deserialize, Serialize, PartialEq)]
enum Phase {
    Applying,
    Applied,
    Restoring,
    Restored,
}
impl Journal {
    fn load(root: &Path) -> Result<Option<Self>> {
        let Some(bytes) = read(root, JOURNAL)? else {
            return Ok(None);
        };
        let j: Self = serde_json::from_slice(&bytes)?;
        ensure!(
            j.version == 1 && digest(&j.original) == j.before && j.mode <= 0o777,
            "invalid role migration backup"
        );
        Ok(Some(j))
    }
    fn save(&mut self, root: &Path, phase: Phase) -> Result<()> {
        self.phase = phase;
        replace(
            root,
            JOURNAL,
            read(root, JOURNAL)?.as_deref(),
            &serde_json::to_vec(self)?,
            0o600,
        )
    }
}

pub(crate) fn incomplete(root: &Path) -> Result<bool> {
    if root.join(".autobuild").is_file() {
        return Ok(false);
    }
    Ok(Journal::load(root)?.is_some_and(|j| matches!(j.phase, Phase::Applying | Phase::Restoring)))
}

#[derive(Serialize)]
pub struct MigrationReport {
    schema_version: u8,
    pub status: &'static str,
    tier: u8,
    before: Option<String>,
    after: Option<String>,
    changed_paths: Vec<&'static str>,
    origins: Vec<&'static str>,
    equivalent: Option<bool>,
    blockers: Vec<&'static str>,
    board_check_pending: bool,
}
fn sources(main: &Path, tree: &Path, personal: bool) -> Result<ConfigSources> {
    let layout = config::resolve_layout(main).layout()?;
    ensure!(
        (layout.kind() == LayoutKind::Personal) == personal,
        "layout changed"
    );
    let primary_label = if personal {
        PERSONAL_CONFIG_LABEL
    } else {
        CONFIG_FILE
    };
    Ok(ConfigSources {
        primary_label,
        base: read(tree, primary_label)?,
        local: read(main, LOCAL_CONFIG_LABEL)?,
    })
}

pub fn run(cwd: &Path, plan: bool, rollback: bool, name: Option<&str>) -> Result<MigrationReport> {
    let main = git::resolve_main_repo_root(cwd)?;
    let personal = config::resolve_layout(&main).layout()?.kind() == LayoutKind::Personal;
    ensure!(
        personal || !rollback,
        "shared role rollback requires a reviewed Git revert"
    );
    let tree = if personal {
        main.clone()
    } else {
        git::worktree_toplevel(cwd)?
    };
    let src = sources(&main, &tree, personal)?;
    let key = src.primary_label;
    let mut report = MigrationReport {
        schema_version: 1,
        status: "unchanged",
        tier: 0,
        before: None,
        after: None,
        changed_paths: vec![],
        origins: vec![key],
        equivalent: None,
        blockers: vec![],
        board_check_pending: false,
    };
    let Some(old) = src.base.as_deref() else {
        ensure!(!rollback, "missing primary");
        return Ok(report);
    };
    let _writer;
    let _lock;
    if !plan {
        ensure!(
            personal || tree.canonicalize()? != main.canonicalize()?,
            "apply in a linked upgrade worktree, verify and land through review"
        );
        _writer = crate::context::RuntimeContext::legacy(&main)?.writer()?;
        if personal {
            ensure!(
                git::tracked_paths(&main, &[key, JOURNAL])?.is_empty()
                    && [key, JOURNAL]
                        .iter()
                        .all(|p| git::is_ignored(&main, p) == Some(true)),
                "personal primary and backup must be ignored and untracked"
            );
        }
        _lock = crate::upgrade::landing::lock(&main, std::time::Duration::from_secs(2))?
            .context("upgrade lock busy")?;
        ensure!(
            sources(&main, &tree, personal)? == src,
            "configuration changed while locking"
        );
    }
    let mut journal = if personal {
        Journal::load(&main)?
    } else {
        None
    };
    let hash = digest(old);
    if let Some(j) = &mut journal
        && (rollback || matches!(j.phase, Phase::Applying | Phase::Restoring))
    {
        ensure!(
            hash == j.before || hash == j.after,
            "unrelated primary edits, inspect the private backup"
        );
        if rollback {
            if hash == j.after {
                j.save(&main, Phase::Restoring)?;
                replace(&main, key, Some(old), &j.original, j.mode)?;
            }
            ensure!(
                read(&main, key)?.as_deref() == Some(&j.original),
                "restore verification failed"
            );
            if j.phase != Phase::Restored {
                j.save(&main, Phase::Restored)?;
            }
            report.status = "restored";
            report.board_check_pending = true;
            return Ok(report);
        }
        ensure!(j.phase != Phase::Restoring, "finish --rollback-roles first");
        if hash == j.after && !plan {
            config::Config::load(&main)
                .map_err(|_| anyhow::anyhow!("check local settings or use --rollback-roles"))?;
            j.save(&main, Phase::Applied)?;
        }
    }
    if rollback {
        return Ok(report);
    }
    if let Ok(cfg) = config::Config::from_sources_at(&src, &main.join(key))
        && cfg.roster.is_some()
    {
        report.after = cfg.migrated_name().map(String::from);
        report.board_check_pending = report.after.is_some();
        report.before = report.after.clone();
        return Ok(report);
    }
    report.tier = 2;
    report.before = Some("director".into());
    let Ok(proposal) = config::migration::plan(&src, &main, name) else {
        report.status = "blocked";
        report.equivalent = Some(false);
        report.blockers.push("Check the primary, address and local overrides. Remove local structural roles or declare shareable structure in the primary. Keep private launch settings local.");
        return Ok(report);
    };
    report.status = "planned";
    report.after = Some(proposal.name);
    report.changed_paths.push(key);
    report.equivalent = Some(true);
    report.board_check_pending = true;
    if plan {
        return Ok(report);
    }
    let permissions = mode(&tree.join(key))?;
    if personal {
        if let Some(j) = &journal
            && j.phase != Phase::Restored
            && (hash != j.before || j.after != digest(&proposal.bytes))
        {
            bail!("existing migration backup differs, inspect before retrying")
        }
        let mut j = Journal {
            version: 1,
            original: old.into(),
            mode: permissions,
            before: hash,
            after: digest(&proposal.bytes),
            phase: Phase::Applying,
        };
        j.save(&main, Phase::Applying)?;
        journal = Some(j);
    }
    ensure!(
        sources(&main, &tree, personal)? == src,
        "configuration changed during migration"
    );
    replace(&tree, key, Some(old), &proposal.bytes, permissions)?;
    let actual = sources(&main, &tree, personal)?;
    ensure!(
        actual.local == src.local
            && actual.base.as_ref() == Some(&proposal.bytes)
            && config::Config::from_sources_at(&actual, &main.join(key)).is_ok(),
        "configuration changed, check before restart"
    );
    if let Some(mut j) = journal {
        j.save(&main, Phase::Applied)?;
    }
    report.status = if personal {
        "applied"
    } else {
        "review-required"
    };
    Ok(report)
}
