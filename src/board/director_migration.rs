//! A checkout generation changes only with the supervisor lifetime locks and
//! exclusive transfer gates held. Independent readers use the committed pin.
use super::{Board, instances::lookup};
use crate::{
    config::{self, Config, ConfigSources},
    skill_upgrade::migration::{digest, incomplete, read, replace},
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;

#[derive(Default)]
struct State {
    active: Option<String>,
    pin: Option<String>,
}
fn state(db: &Connection) -> Result<State> {
    if !db
        .prepare("SELECT 1 FROM sqlite_master WHERE type='table' AND name='director_migration'")?
        .exists([])?
    {
        return Ok(State::default());
    }
    db.query_row(
        "SELECT CASE WHEN active THEN name END,snapshot FROM director_migration WHERE singleton=1 AND version=1",
        [],|r|Ok(State{active:r.get(0)?,pin:r.get(1)?})
    ).optional()?.context("missing or unsupported role generation")
}

fn pending(src: &ConfigSources, root: &Path, s: &State) -> Result<bool> {
    if incomplete(root)? {
        return Ok(true);
    }
    let Some(bytes) = &src.base else {
        return Ok(s.active.is_some());
    };
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Ok(false);
    };
    // A malformed same-generation file must still produce its normal error.
    // During landing a recognizable migration header precedes local validation.
    let Ok(doc) = text.parse::<toml::Table>() else {
        return Ok(s.active.is_none()
            && text.lines().any(|line| {
                let line = line.trim_start();
                line.starts_with("[director_migration]")
                    || line
                        .split_once('=')
                        .is_some_and(|(k, _)| k.trim() == "director_migration")
            }));
    };
    match doc.get("director_migration") {
        Some(marker) => Ok(marker.get("project_lead").and_then(toml::Value::as_str)
            != s.active.as_deref()
            || s.active.is_none()),
        None => Ok(s.active.is_some()),
    }
}

fn decode(src: &ConfigSources, root: &Path) -> Result<Config> {
    let mut cfg = Config::from_sources_at(src, &root.join(src.primary_label))?;
    cfg.tickets.resolve_checkout(root);
    Ok(cfg)
}

// A source snapshot includes the local overlay. Never put it in SQLite or
// in a potentially tracked worktree path. Uninitialized Git checkouts can
// lack an exclude rule, so use Git's private directory there.
fn location(root: &Path, hash: &str) -> Result<(std::path::PathBuf, String)> {
    ensure!(
        hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid role snapshot"
    );
    let file = format!("director-{hash}.json");
    let rel = format!(".autobuild/artifacts/{file}");
    if root.join(".git").exists() && crate::git::is_ignored(root, &rel) != Some(true) {
        return Ok((crate::git::common_dir(root)?, file));
    }
    Ok((root.into(), rel))
}
fn snapshot(src: &ConfigSources, root: &Path) -> Result<String> {
    let bytes = serde_json::to_vec(&(src.primary_label, &src.base, &src.local))?;
    let hash = digest(&bytes);
    let (dir, key) = location(root, &hash)?;
    if dir == root {
        // Interactive sessions can precede the first supervisor admission.
        let artifacts = config::artifacts_dir(root);
        if !artifacts.try_exists()? {
            match std::fs::create_dir(&artifacts) {
                Err(err) if err.kind() != std::io::ErrorKind::AlreadyExists => {
                    return Err(err.into());
                }
                _ => {}
            }
            #[cfg(unix)]
            std::fs::File::open(config::state_dir(root))?.sync_all()?;
        }
    }
    if let Some(current) = read(&dir, &key)? {
        ensure!(current == bytes, "role snapshot changed")
    } else {
        replace(&dir, &key, None, &bytes, 0o600)?
    }
    Ok(hash)
}
fn restore(root: &Path, s: &State) -> Result<Config> {
    let hash = s
        .pin
        .as_deref()
        .context("role transition pending without a snapshot, drain live work and run ab up")?;
    // Landing or reverting a migration may also change Git ignore rules.
    // Only absence permits fallback. Unsafe paths and corrupt pins still fail closed.
    let (dir, key) = location(root, hash)?;
    let bytes = match read(&dir, &key)? {
        Some(bytes) => Some(bytes),
        None if dir != root => read(root, &format!(".autobuild/artifacts/{key}"))?,
        None if root.join(".git").exists() => read(
            &crate::git::common_dir(root)?,
            &format!("director-{hash}.json"),
        )?,
        None => None,
    }
    .context("missing role snapshot")?;
    ensure!(digest(&bytes) == hash, "role snapshot changed");
    let (label, base, local): (String, Option<Vec<u8>>, Option<Vec<u8>>) =
        serde_json::from_slice(&bytes)?;
    let primary_label = if label == config::CONFIG_FILE {
        config::CONFIG_FILE
    } else {
        config::PERSONAL_CONFIG_LABEL
    };
    let cfg = decode(
        &ConfigSources {
            primary_label,
            base,
            local,
        },
        root,
    )?;
    ensure!(
        cfg.migrated_name() == s.active.as_deref(),
        "stale role snapshot"
    );
    Ok(cfg)
}

/// Read the active standalone configuration while holding the checkout writer gate.
pub fn load(root: &Path) -> Result<Config> {
    let db = config::board_db_path(root);
    let s = if db.is_file() {
        state(&super::open_read_only(&db)?)?
    } else {
        State::default()
    };
    let src = ConfigSources::read(root)?;
    if pending(&src, root, &s)? {
        return restore(root, &s);
    }
    decode(&src, root)
}

pub(super) fn check(db: &Connection, cfg: &Config) -> Result<()> {
    ensure!(
        state(db)?.active.as_deref() == cfg.migrated_name(),
        "role transition pending, restart ab up"
    );
    Ok(())
}
fn record(db: &Connection, name: Option<&str>, pin: &str, changed: bool) -> Result<()> {
    if !db
        .prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='director_migration'")?
        .exists([])?
    {
        db.execute_batch(
            "CREATE TABLE director_migration(
        singleton INTEGER PRIMARY KEY CHECK(singleton=1), version INTEGER NOT NULL,
        original TEXT NOT NULL REFERENCES instances(id),name TEXT,active INTEGER NOT NULL,
        generation INTEGER NOT NULL,snapshot TEXT NOT NULL)",
        )?;
        super::instances::guard_table(db, "director_migration")?;
    }
    db.execute(
        "INSERT INTO director_migration VALUES(1,1,'director',?1,?1 IS NOT NULL,?2,?3)
        ON CONFLICT(singleton) DO UPDATE SET name=coalesce(?1,name),active=?1 IS NOT NULL,
        generation=generation+?2,snapshot=?3",
        params![name, changed, pin],
    )?;
    Ok(())
}

impl Board {
    pub fn pin_checkout(&mut self, root: &Path, cfg: &Config) -> Result<()> {
        if cfg.explicit_seed() {
            return Ok(());
        }
        let src = ConfigSources::read(root)?;
        let s = state(self.conn())?;
        if pending(&src, root, &s)? {
            restore(root, &s)?;
            return Ok(());
        }
        ensure!(
            decode(&src, root)? == *cfg,
            "checkout changed before role snapshot"
        );
        let pin = snapshot(&src, root)?;
        let tx = self.write_tx()?;
        check(&tx, cfg)?;
        if !tx
            .prepare("SELECT 1 FROM board_routing WHERE explicit=1")?
            .exists([])?
            || cfg.migrated_name().is_some()
        {
            record(&tx, cfg.migrated_name(), &pin, false)?;
        }
        tx.commit()?;
        Ok(())
    }
    pub(crate) fn transition_pending(&self, root: &Path) -> Result<bool> {
        // A conflicting layout has no candidate. Leave diagnosis and the
        // supplied last-good config to the normal startup and reload paths.
        if config::resolve_layout(root).kind.is_none() {
            return Ok(false);
        }
        pending(&ConfigSources::read(root)?, root, &state(self.conn())?)
    }

    pub(crate) fn transition(
        &mut self,
        root: &Path,
        stopped: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let tx = self.write_tx()?;
        stopped()?;
        let s = state(&tx)?;
        let src = ConfigSources::read(root)?;
        if !pending(&src, root, &s)? {
            return Ok(());
        }
        let busy = tx
            .prepare(
                "SELECT 1 FROM turn_runs WHERE ended_at IS NULL
             UNION ALL SELECT 1 FROM leases
             WHERE (resource LIKE '%:interactive' OR resource LIKE 'turn:%'
                    OR resource LIKE 'worktree-write:%' OR resource LIKE 'merge:%')
             AND julianday(expires_at)>julianday('now')",
            )?
            .exists([])?;
        ensure!(
            !busy && !incomplete(root)?,
            "finish live work or personal role recovery before restart"
        );
        let cfg = decode(&src, root).map_err(|_| {
            anyhow::anyhow!("check the checkout primary and private local overrides")
        })?;
        let name = cfg.migrated_name();
        let previous = lookup(&tx, "director")?.context("missing original Director")?;
        let routing=tx.prepare(
            "SELECT 1 FROM board_routing WHERE explicit=? AND (checkout='' OR checkout=?) AND intake='director'"
        )?.exists(params![s.active.is_some(),root.to_string_lossy()])?;
        ensure!(
            routing
                && previous.id == "director"
                && previous.role == "director"
                && previous.kind == "director"
                && previous.lifecycle == "active"
                && (previous.home.is_empty() || Path::new(&previous.home) == root),
            "cannot migrate an unrelated Board"
        );
        if let Some(n) = name {
            ensure!(
                s.active.is_none(),
                "revert the previous migration before choosing another address"
            );
            if let Some(owner) = lookup(&tx, n)? {
                ensure!(
                    owner.id == "director",
                    "address reserved, review --project-lead director"
                )
            } else {
                ensure!(!tx.prepare("SELECT 1 FROM instances WHERE role=?1 OR address=?1 UNION ALL SELECT 1 FROM runner_overrides WHERE scope=?1")?.exists([n])?,"address reserved, review --project-lead director");
                tx.execute(
                    "INSERT INTO instance_names(name,instance_id) VALUES(?,'director')",
                    [n],
                )?;
            }
            Self::sync_defaults(&tx, cfg.roster.as_ref().unwrap(), false)?;
        } else {
            ensure!(
                s.active.is_some() && cfg.roster.is_none() && src.base.is_some(),
                "restore the original unversioned primary"
            );
            Self::sync_legacy(&tx, &cfg, root)?;
        }
        tx.execute(
            "UPDATE instances SET address=? WHERE id='director'",
            [name.unwrap_or("director")],
        )?;
        tx.execute(
            "UPDATE board_routing SET explicit=?,intake='director',checkout=?",
            params![name.is_some(), root.to_string_lossy()],
        )?;
        let pin = snapshot(&src, root)?;
        ensure!(
            src == ConfigSources::read(root)? && !incomplete(root)?,
            "configuration changed during activation"
        );
        record(&tx, name, &pin, true)?;
        tx.commit()?;
        Ok(())
    }
}
