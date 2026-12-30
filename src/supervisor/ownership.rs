//! Admission order: lifetime locks, transfer gates, then SQLite. All sets are
//! physically ordered. Writers need only shared gates and can run under a supervisor.
use super::lifecycle::{
    LeaseDecision, SupervisorBusy, SupervisorHolder, decide_lease, probe_same_host,
};
use crate::{
    board::{self, Board},
    config::{profile::snapshot::destination, state_dir},
    context::{Identity, RuntimeContext},
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const OWNER: &str = "autobuild-owner.json";
#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Debug)]
struct Owner {
    state: PathBuf,
    id: String,
    common: PathBuf,
}
type Claims = BTreeMap<PathBuf, Option<Owner>>;
pub struct Admission {
    _lifetime: Vec<File>,
    pub identity: Identity,
}
pub struct Gates(Vec<File>);
fn lock(dir: &Path, name: &str, shared: bool) -> Result<File> {
    ensure!(!dir.is_symlink(), "unsafe lock directory");
    if !dir.try_exists()? && dir.file_name().is_some_and(|n| n == "artifacts") {
        match fs::create_dir(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    ensure!(dir.canonicalize()? == dir, "rebound lock directory");
    // flock on a directory descriptor gives every checkout a stable gate
    // even before first startup. Read-only plans must leave .git untouched.
    if cfg!(unix) && name == "autobuild-transfer.lock" {
        return acquire(File::open(dir)?, dir, shared);
    }
    let path = dir.join(name);
    let mut opts = File::options();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW).mode(0o600);
    }
    let file = opts.open(&path)?;
    ensure!(file.metadata()?.is_file(), "unsafe lock path");
    acquire(file, &path, shared)
}
fn acquire(file: File, path: &Path, shared: bool) -> Result<File> {
    let start = Instant::now();
    loop {
        let result = if shared {
            file.try_lock_shared()
        } else {
            file.try_lock()
        };
        match result {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock)
                if shared && start.elapsed() < Duration::from_millis(300) =>
            {
                std::thread::sleep(Duration::from_millis(10))
            }
            Err(e) => bail!(
                "ownership lock busy or unavailable at {}: {e}",
                path.display()
            ),
        }
    }
}
// Board lock files live with runtime artifacts. Never unlink them on shutdown.
fn state_locks(state: &Path) -> PathBuf {
    state.join("artifacts")
}
/// Exclude both a live supervisor and ownership transfers during SQLite recovery.
pub(crate) fn recovery_locks(state: &Path) -> Result<(File, File)> {
    let dir = state_locks(state);
    Ok((
        lock(&dir, "autobuild-supervisor.lock", false)?,
        lock(&dir, "autobuild-transfer.lock", false)?,
    ))
}
fn resources(id: &Identity) -> BTreeSet<PathBuf> {
    id.checkouts
        .values()
        .map(|c| c.common_dir.clone())
        .chain([state_locks(&id.state)])
        .collect()
}
fn gates(dirs: &BTreeSet<PathBuf>, shared: bool) -> Result<Gates> {
    let mut files = Gates(vec![]);
    for dir in dirs {
        files.0.push(lock(dir, "autobuild-transfer.lock", shared)?);
    }
    Ok(files)
}
fn claims(id: &Identity) -> Result<Claims> {
    let mut claims = Claims::new();
    for checkout in id.checkouts.values() {
        let common = &checkout.common_dir;
        let path = common.join(OWNER);
        let owner = if path.try_exists()? || path.is_symlink() {
            ensure!(
                path.symlink_metadata()?.is_file(),
                "unsafe checkout owner record"
            );
            let owner: Owner = serde_json::from_slice(&fs::read(path)?)?;
            ensure!(
                owner.common == *common && owner.state.is_absolute() && !owner.id.is_empty(),
                "invalid checkout owner"
            );
            Some(owner)
        } else {
            let state = destination(&state_dir(&checkout.main_root))?;
            let db = state.join("board.db");
            if state != id.state && (db.try_exists()? || db.is_symlink()) {
                let prior = Identity::read(&state)?;
                ensure!(
                    prior
                        .as_ref()
                        .is_none_or(|p| p.legacy.as_ref() == Some(&checkout.main_root)),
                    "invalid legacy setup"
                );
                Some(Owner {
                    state,
                    id: prior.map(|p| p.id).unwrap_or_default(),
                    common: common.clone(),
                })
            } else {
                None
            }
        };
        claims.insert(common.clone(), owner);
    }
    Ok(claims)
}
fn validate(
    id: &Identity,
    claims: &Claims,
    grants: &BTreeSet<PathBuf>,
    startup: bool,
) -> Result<()> {
    let mut needed = BTreeSet::new();
    for (common, owner) in claims {
        let Some(owner) = owner else {
            ensure!(
                startup || id.legacy.is_some(),
                "incomplete profile ownership, run ab up --profile first"
            );
            continue;
        };
        if owner.state == id.state {
            ensure!(owner.id == id.id, "checkout owner Board identity mismatch");
            continue;
        }
        needed.insert(owner.state.clone());
        ensure!(
            grants.contains(&owner.state),
            "{} belongs to another Board. Stop it and retry ab up with --handoff-from {}",
            common.display(),
            owner.state.display()
        );
        ensure!(
            destination(&owner.state)? == owner.state,
            "rebound prior state"
        );
        let prior = Identity::read(&owner.state)?;
        ensure!(
            prior
                .as_ref()
                .map_or(owner.id.is_empty(), |p| p.id == owner.id
                    && p.checkouts.values().any(|c| c.common_dir == *common)),
            "prior Board identity mismatch"
        );
        let db = owner.state.join("board.db");
        ensure!(
            db.is_file() && board::read_supervisor_lease(&db)?.is_none(),
            "prior Board missing or not cleanly stopped; recover and stop it before handoff"
        );
        let conn = board::open_read_only(&db)?;
        // Older Boards predate the durable merge cleanup journal.
        let has_journal: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='build_finalizations')",
            [], |r| r.get(0),
        )?;
        let pending_terminal = conn
            .prepare("SELECT 1 FROM sqlite_master WHERE type='table' AND name='build_terminals'")?
            .exists([])?
            && conn
                .prepare("SELECT 1 FROM build_terminals WHERE completed_at IS NULL")?
                .exists([])?;
        let pending_cleanup = pending_terminal
            || has_journal
                && conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM build_finalizations WHERE completed_at IS NULL)",
                    [],
                    |r| r.get::<_, bool>(0),
                )?;
        let busy: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM builds WHERE status NOT IN ('merged','aborted'))
              OR EXISTS(SELECT 1 FROM turn_runs WHERE ended_at IS NULL OR reconcile_hold IS NOT NULL)
              OR EXISTS(SELECT 1 FROM specialist_jobs WHERE status IN ('queued','running'))
              OR EXISTS(SELECT 1 FROM leases WHERE resource LIKE 'worktree-write:%'
                 OR resource LIKE 'merge:%' OR resource LIKE 'turn:%'
                 OR holder LIKE 'orphan-hold:%'
                 OR resource LIKE '%:interactive')",
            [], |r| r.get(0),
        )?;
        ensure!(
            !busy && !pending_cleanup,
            "prior Board has active work or unresolved holds"
        );
    }
    ensure!(
        &needed == grants,
        "unexpected --handoff-from, remaining required states: {needed:?}"
    );
    Ok(())
}
fn stopped(id: &Identity) -> Result<()> {
    if id.db().is_file()
        && let Some(lease) = board::read_supervisor_lease(&id.db())?
        && let LeaseDecision::Refuse { reason } = decide_lease(
            &SupervisorHolder::current(),
            &lease.holder,
            &lease.expires_at,
            probe_same_host,
        )
    {
        return Err(SupervisorBusy(reason).into());
    }
    Ok(())
}
fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    Ok(())
}
fn publish(dir: &Path, bytes: Option<&[u8]>) -> Result<()> {
    let path = dir.join(OWNER);
    if let Some(bytes) = bytes {
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.write_all(bytes)?;
        tmp.as_file().sync_all()?;
        tmp.persist(path)?;
    } else if path.try_exists()? {
        fs::remove_file(path)?;
    }
    sync_dir(dir)
}
fn bootstrap(
    id: &mut Identity,
    profile: Option<&crate::config::profile::ResolvedProfile>,
) -> Result<()> {
    let bindings = id.checkouts.values().cloned().collect::<Vec<_>>();
    let old = Identity::read(&id.state)?;
    if id.id.is_empty() {
        id.id = uuid::Uuid::new_v4().to_string();
    }
    if id.profile.is_some() && old.is_none() {
        let tmp = tempfile::NamedTempFile::new_in(&id.state)?;
        let mut board = Board::init_profile(tmp.path(), &bindings)?;
        board.sync_profile(profile.context("missing profile")?)?;
        board.bind(None, id)?;
        board
            .conn()
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        drop(board);
        tmp.as_file().sync_all()?;
        tmp.persist_noclobber(id.db())?;
        sync_dir(&id.state)?;
    } else {
        // Admission can create a checkout Board before Service opens it. Avoid
        // seeding a durable legacy director on a fresh explicit roster.
        let explicit = old.is_none()
            && id.legacy.as_deref().is_some_and(|root| {
                crate::config::Config::load(root).is_ok_and(|cfg| cfg.explicit_seed())
            });
        let mut board = if id.profile.is_some() {
            Board::init_profile(&id.db(), &bindings)?
        } else {
            Board::open_with_checkouts(&id.db(), explicit, &bindings)?
        };
        if let Some(p) = profile {
            board.sync_profile(p)?;
        }
        board.bind(old.as_ref(), id)?;
    }
    Ok(())
}
impl RuntimeContext {
    pub fn writer(&self) -> Result<Gates> {
        let id = &self.identity;
        let check = || -> Result<()> {
            ensure!(
                id.profile.is_none() || !id.id.is_empty(),
                "profile Board not initialized, run ab up --profile first"
            );
            if !id.id.is_empty() {
                ensure!(
                    Identity::read(&id.state)?.as_ref() == Some(id),
                    "Board bindings changed, restart required{}",
                    id.profile
                        .as_ref()
                        .map(|p| format!(" (run ab --profile {} up for upgrade)", p.display()))
                        .unwrap_or_default()
                );
            }
            let records = claims(id)?;
            // A first legacy startup can seed its UUID while an unbound writer
            // waits for shared gates. Only accept the very same physical setup.
            if id.id.is_empty()
                && let Some(current) = Identity::read(&id.state)?
            {
                let mut expected = id.clone();
                expected.id = current.id.clone();
                ensure!(expected == current, "legacy Board changed during admission");
                return validate(&current, &records, &BTreeSet::new(), false);
            }
            validate(id, &records, &BTreeSet::new(), false)
        };
        check()?;
        let mut dirs = resources(id);
        // For a pre-up legacy Board the common-dir gate covers its sole
        // checkout and any incoming handoff. Leave setup refusals read-only.
        if id.id.is_empty() && id.legacy.is_some() {
            dirs.remove(&state_locks(&id.state));
        }
        let guard = gates(&dirs, true)?;
        check()?;
        Ok(guard)
    }
    /// Check ownership before first-run setup, without creating state or locks.
    pub fn preflight(&self, paths: &[PathBuf]) -> Result<()> {
        self.checked_claims(paths).map(|_| ())
    }

    fn checked_claims(&self, paths: &[PathBuf]) -> Result<(Claims, BTreeSet<PathBuf>)> {
        let id = &self.identity;
        let grants = paths
            .iter()
            .map(|p| destination(&std::path::absolute(p)?))
            .collect::<Result<BTreeSet<_>>>()?;
        if let Some(old) = Identity::read(&id.state)? {
            for c in old
                .checkouts
                .values()
                .filter(|c| !id.checkouts.values().any(|v| v.common_dir == c.common_dir))
            {
                let owner: Owner = serde_json::from_slice(&fs::read(c.common_dir.join(OWNER))?)?;
                ensure!(
                    owner.common == c.common_dir && owner.state != id.state,
                    "handoff removed checkouts before dropping their bindings"
                );
            }
        }
        let before = claims(id)?;
        stopped(id)?;
        validate(id, &before, &grants, true)?;
        Ok((before, grants))
    }

    pub fn admit(&mut self, paths: &[PathBuf]) -> Result<Admission> {
        self.admit_with(paths, publish)
    }

    fn admit_with(
        &mut self,
        paths: &[PathBuf],
        mut replace: impl FnMut(&Path, Option<&[u8]>) -> Result<()>,
    ) -> Result<Admission> {
        let id = &self.identity;
        let (before, grants) = self.checked_claims(paths)?;
        let own = resources(id);
        let dirs = own
            .iter()
            .cloned()
            .chain(grants.iter().map(|s| state_locks(s)))
            .collect::<BTreeSet<_>>();
        fs::create_dir_all(&id.state)?;
        let mut lifetime = vec![];
        let mut prior = vec![];
        for dir in &dirs {
            let f = lock(dir, "autobuild-supervisor.lock", false).or_else(|e| {
                stopped(id)?;
                Err(e)
            })?;
            if own.contains(dir) {
                lifetime.push(f)
            } else {
                prior.push(f)
            }
        }
        // An existing standalone database is already its checkout's owner.
        // Its writers (including a suspended Git executor) may outlive the
        // previous supervisor. A same-owner restart changes no authority:
        // lifetime locks exclude supervisors, shared gates exclude transfers.
        // Every new owner and every transfer needs exclusive gates.
        let resume_legacy = id.legacy.is_some() && grants.is_empty() && id.db().is_file();
        let _gates = gates(&dirs, resume_legacy)?;
        let resolved = self.resolve_again()?;
        ensure!(
            resolved.identity == *id
                && resolved.fingerprint == self.fingerprint
                && claims(id)? == before,
            "Board or checkout changed during admission"
        );
        stopped(id)?;
        validate(id, &before, &grants, true)?;
        if let Some(binding) = &self.restart_binding {
            binding.check(&resolved.identity)?;
        }
        resolved.check_profile_upgrade()?;
        let id = &mut self.identity;
        bootstrap(id, resolved.snapshot.as_ref().map(|s| s.current()))?;
        let mut saved = Vec::<(PathBuf, Option<Vec<u8>>)>::new();
        let mut commit = || -> Result<()> {
            for common in before.keys() {
                let path = common.join(OWNER);
                let old = if path.try_exists()? {
                    Some(fs::read(path)?)
                } else {
                    None
                };
                let new = serde_json::to_vec(&Owner {
                    common: common.clone(),
                    state: id.state.clone(),
                    id: id.id.clone(),
                })?;
                if old.as_ref() == Some(&new) {
                    continue;
                }
                saved.push((common.clone(), old));
                replace(common, Some(&new))?;
            }
            Ok(())
        };
        if let Err(e) = commit() {
            for (dir, bytes) in saved.into_iter().rev() {
                publish(&dir, bytes.as_deref())
                    .context("failed restoring owner after interrupted handoff")?;
            }
            return Err(e);
        }
        if let Some(root) = &id.legacy {
            let mut board = Board::open_bound(id)?;
            if board.transition_pending(root)? {
                // Fresh admission and handoff already hold exclusive gates.
                // Only an existing standalone owner needs to change lock mode.
                // Explicit unlock releases our shared flock even across the
                // brief fork/exec window of concurrent child launches.
                let exclusive = if resume_legacy {
                    for gate in &_gates.0 {
                        gate.unlock()?;
                    }
                    drop(_gates);
                    gates(&own, false)
                } else {
                    Ok(_gates)
                };
                let attempt = exclusive.and_then(|_exclusive| {
                    validate(id, &claims(id)?, &BTreeSet::new(), false)?;
                    board.transition(root, || stopped(id))
                });
                if let Err(reason) = attempt {
                    let _shared = gates(&own, true)?;
                    eprintln!(
                        "[ab up] role transition deferred, restart after remediation: {reason}"
                    );
                    crate::board::director_migration::load(root)?;
                }
            }
        }
        Ok(Admission {
            _lifetime: lifetime,
            identity: id.clone(),
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn interrupted_publication_is_repairable() {
        const CHILD: &str = "AUTOBUILD_CLAIM_TEST_PROFILE";
        if let Some(path) = std::env::var_os(CHILD) {
            let mut ctx = RuntimeContext::profile(Path::new(&path)).unwrap();
            let _ = ctx.admit_with(&[], |dir, bytes| {
                publish(dir, bytes)?;
                // SAFETY: terminate this disposable test subprocess only.
                unsafe {
                    libc::raise(libc::SIGKILL);
                }
                unreachable!()
            });
            panic!("publication did not run")
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        for name in ["a", "b"] {
            assert!(
                Command::new("git")
                    .current_dir(root)
                    .args(["init", "-q", name])
                    .status()
                    .unwrap()
                    .success()
            )
        }
        let path = root.join("profile.toml");
        fs::write(&path,"profile_version=1\nstate_dir='state'\n[checkouts]\na='a'\nb='b'\n[inline]\nrole_version=1\n[inline.repos.a]\n[inline.repos.b]").unwrap();
        let mut ctx = RuntimeContext::profile(&path).unwrap();
        let mut count = 0;
        assert!(
            ctx.admit_with(&[], |dir, bytes| {
                count += 1;
                if count == 2 {
                    bail!("injected rename failure")
                }
                publish(dir, bytes)
            })
            .is_err()
        );
        assert_eq!(count, 2);
        assert!(claims(&ctx.identity).unwrap().values().all(Option::is_none));
        let id = ctx.identity.id.clone();
        use std::os::unix::process::ExitStatusExt;
        let result = Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("supervisor::ownership::tests::interrupted_publication_is_repairable")
            .env(CHILD, &path)
            .status()
            .unwrap();
        assert_eq!(result.signal(), Some(libc::SIGKILL));
        assert_eq!(claims(&ctx.identity).unwrap().values().flatten().count(), 1);
        assert!(ctx.writer().is_err());
        let mut retry = RuntimeContext::profile(&path).unwrap();
        let _claim = retry.admit(&[]).unwrap();
        assert_eq!(retry.identity.id, id);
        assert!(retry.writer().is_ok());
    }
}
