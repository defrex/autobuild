//! Physical Board selection. Never infer a profile checkout from the caller's cwd.
use crate::{
    board,
    config::{
        self,
        profile::{ProfileSnapshot, ResolvedProfile, snapshot::destination},
    },
    git,
};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

pub const MANAGED: &[&str] = &[
    "AB_BOARD_ID",
    "AB_BOARD_STATE",
    "AB_PROFILE",
    "AB_HOME",
    "AB_REPO",
];
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutBinding {
    pub main_root: PathBuf,
    pub common_dir: PathBuf,
}
impl CheckoutBinding {
    pub fn new(root: &Path) -> Result<Self> {
        Ok(Self {
            main_root: root.canonicalize()?,
            common_dir: git::common_dir(root)?,
        })
    }
}

/// Stored as a single value so an ID never exists without its setup binding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub id: String,
    pub state: PathBuf,
    pub profile: Option<PathBuf>,
    pub legacy: Option<PathBuf>,
    pub checkouts: BTreeMap<String, CheckoutBinding>,
    pub pins: String,
}
impl Identity {
    pub fn db(&self) -> PathBuf {
        self.state.join("board.db")
    }
    pub fn read(state: &Path) -> Result<Option<Self>> {
        // A concurrent SQLite open/last close creates or removes WAL and
        // shared memory in separate steps. Retry the whole read-only probe
        // briefly, never create a missing sidecar or fall back to discovery.
        let start = std::time::Instant::now();
        loop {
            let result = Self::read_once(state, false);
            if result.is_ok() || start.elapsed() >= std::time::Duration::from_millis(100) {
                return result;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
    fn read_for_up(state: &Path) -> Result<Option<Self>> {
        match Self::read(state) {
            Err(_)
                if state.join("board.db-wal").is_file()
                    && !state.join("board.db-shm").try_exists()? =>
            {
                let _locks = crate::supervisor::ownership::recovery_locks(state)?;
                // Repeat every file safety check under lock before allowing SQLite to rebuild SHM.
                Self::read_once(state, true)
            }
            other => other,
        }
    }
    fn read_once(state: &Path, recover: bool) -> Result<Option<Self>> {
        let db = state.join("board.db");
        if !db.try_exists()? && !db.is_symlink() {
            return Ok(None);
        }
        ensure!(
            db.symlink_metadata()?.is_file(),
            "unsafe Board database {}",
            db.display()
        );
        for suffix in ["board.db-wal", "board.db-shm", "board.db-journal"] {
            let side = state.join(suffix);
            match side.symlink_metadata() {
                Ok(m) => ensure!(m.is_file(), "unsafe Board sidecar"),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        let conn =
            if state.join("board.db-wal").try_exists()? && !state.join("board.db-shm").is_file() {
                ensure!(recover, "missing Board shared memory sidecar");
                use rusqlite::OpenFlags;
                rusqlite::Connection::open_with_flags(
                    &db,
                    OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
                )?
            } else {
                board::open_read_only(&db)?
            };
        let Some(identity) = board::read_identity(&conn)? else {
            return Ok(None);
        };
        ensure!(
            identity.state == state && uuid::Uuid::parse_str(&identity.id).is_ok(),
            "copied or invalid Board identity"
        );
        Ok(Some(identity))
    }

    pub fn child(&self, home: PathBuf, repo: Option<String>) -> Child {
        Child {
            id: self.id.clone(),
            state: self.state.clone(),
            profile: self.profile.clone(),
            home,
            checkout: repo.map(|name| (name.clone(), self.checkouts[&name].main_root.clone())),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Child {
    pub id: String,
    pub state: PathBuf,
    pub profile: Option<PathBuf>,
    pub home: PathBuf,
    pub checkout: Option<(String, PathBuf)>,
}
impl Child {
    pub fn apply(&self, cmd: &mut Command) {
        scrub(cmd);
        cmd.env_remove("AB_REPO_ROOT")
            .env("AB_BOARD_ID", &self.id)
            .env("AB_BOARD_STATE", &self.state)
            .env("AB_HOME", &self.home);
        if let Some(path) = &self.profile {
            cmd.env("AB_PROFILE", path);
        }
        if let Some((name, root)) = &self.checkout {
            cmd.env("AB_REPO", name).env("AB_REPO_ROOT", root);
        }
    }
}
pub fn scrub(cmd: &mut Command) {
    for key in MANAGED.iter().chain(crate::restart::LAUNCH_ENV_VARS) {
        cmd.env_remove(key);
    }
    cmd.env_remove("AB_CHANGE_ID").env_remove("AB_INSTANCE_ID");
    cmd.env_remove("AB_HOOK").env_remove("AB_EVENT");
}
pub fn legacy_child(cmd: &mut Command, root: &Path, home: &Path) -> Result<()> {
    scrub(cmd);
    cmd.env("AB_REPO_ROOT", root);
    let state = destination(&std::path::absolute(config::state_dir(root))?)?;
    let Some(identity) = Identity::read(&state)? else {
        return Ok(());
    };
    ensure!(
        identity.legacy.as_deref() == Some(root.canonicalize()?.as_path()),
        "unexpected legacy Board binding"
    );
    if identity.checkouts.contains_key("default") {
        identity
            .child(home.canonicalize()?, Some("default".into()))
            .apply(cmd);
    }
    Ok(())
}

pub struct RuntimeContext {
    pub identity: Identity,
    pub snapshot: Option<ProfileSnapshot>,
    pub selected: Option<String>,
    pub(crate) restart_binding: Option<crate::restart::RestartBinding>,
    watched: Vec<PathBuf>,
    pub(crate) fingerprint: Vec<u8>,
}
fn fingerprint(paths: &[PathBuf]) -> Vec<u8> {
    let mut hash = Sha256::new();
    for path in paths {
        hash.update(format!("{:?}", path.canonicalize()));
        if let Ok(bytes) = fs::read(path) {
            hash.update(Sha256::digest(bytes));
        }
    }
    hash.finalize().to_vec()
}
pub fn managed() -> bool {
    MANAGED.iter().any(|key| env::var_os(key).is_some())
}
fn checkout_role() -> bool {
    env::var_os("AB_ROLE").is_some()
        && env::var_os("AB_BUILD").is_none()
        && env::var_os("AB_HOOK").is_none()
}

fn checkout_role_home(root: &Path) -> Result<Option<PathBuf>> {
    use config::roster::Kind;
    if !checkout_role() {
        return Ok(None);
    }
    let cfg = board::director_migration::load(root)?;
    let Some(roster) = &cfg.roster else {
        return Ok(None);
    };
    let mut name = field("AB_ROLE")?;
    if name == "director" && cfg.migrated_name().is_some() {
        let db = board::open_read_only(&config::board_db_path(root))?;
        let binding = board::instances::lookup(&db, &name)?.context("missing Director binding")?;
        name = cfg.declared_role(&binding).into();
    }
    if roster.get(&name).is_none() {
        let db = board::open_read_only(&config::state_dir(root).join("board.db"))?;
        if board::instances::lookup(&db, &name)?.is_some_and(|i| i.kind == "chat") {
            return Ok(None);
        }
    }
    let role = roster.get(&name).context("unknown checkout role")?;
    if matches!(role.kind, Kind::ProjectLead | Kind::Reactive) {
        return Ok(role
            .home
            .as_ref()
            .map(|path| path.canonicalize())
            .transpose()?);
    }
    Ok(None)
}

fn field(key: &str) -> Result<String> {
    let value = env::var(key).with_context(|| format!("missing {key} in managed Board context"))?;
    ensure!(!value.trim().is_empty(), "blank {key}");
    Ok(value)
}
fn absolute(key: &str) -> Result<PathBuf> {
    let p = PathBuf::from(field(key)?);
    ensure!(
        p.is_absolute() && p.canonicalize()? == p,
        "invalid managed {key}"
    );
    Ok(p)
}
pub fn profile_selector(explicit: Option<&Path>) -> Result<Option<PathBuf>> {
    let chosen = explicit.map(Path::canonicalize).transpose()?;
    if managed() {
        let inherited = env::var_os("AB_PROFILE")
            .map(|_| absolute("AB_PROFILE"))
            .transpose()?;
        ensure!(
            chosen.is_none() || chosen == inherited,
            "conflicting --profile and managed Board"
        );
        return Ok(inherited);
    }
    ensure!(
        chosen.is_none() || env::var_os("AB_REPO_ROOT").is_none(),
        "--profile conflicts with AB_REPO_ROOT"
    );
    Ok(chosen)
}

impl RuntimeContext {
    /// A managed role can start outside Git. Use its declared checkout only
    /// after validating the Board binding, role home and working directory.
    pub fn managed_checkout(cwd: &Path, repo: Option<&str>) -> Result<(PathBuf, Self)> {
        ensure!(
            managed() && profile_selector(None)?.is_none(),
            "expected managed checkout"
        );
        let root = if env::var_os("AB_REPO_ROOT").is_none() {
            Identity::read(&absolute("AB_BOARD_STATE")?)?
                .context("missing managed Board")?
                .legacy
                .context("missing AB_PROFILE")?
        } else if checkout_role() {
            absolute("AB_REPO_ROOT")?
        } else {
            git::resolve_main_repo_root(cwd)?
        };
        let mut ctx = Self::legacy(&root)?;
        let _guard = ctx.writer()?;
        ctx.validate(cwd, repo, false)?;
        Ok((root, ctx))
    }

    pub fn legacy(root: &Path) -> Result<Self> {
        Self::legacy_context(root, false)
    }
    pub fn legacy_for_up(root: &Path) -> Result<Self> {
        Self::legacy_context(root, true)
    }
    fn legacy_context(root: &Path, startup: bool) -> Result<Self> {
        let root = root.canonicalize()?;
        let state = destination(&config::state_dir(&root))?;
        ensure!(
            state == config::state_dir(&root),
            "legacy state must be a real directory"
        );
        let mut checkouts = BTreeMap::new();
        if root.join(".git").try_exists()? || root.join(".git").is_symlink() {
            checkouts.insert("default".into(), CheckoutBinding::new(&root)?);
        }
        Self::new(
            Identity {
                id: String::new(),
                state,
                legacy: Some(root),
                profile: None,
                checkouts,
                pins: String::new(),
            },
            None,
            startup,
        )
    }
    pub fn profile(file: &Path) -> Result<Self> {
        Self::profile_context(file, false)
    }
    pub fn profile_for_up(file: &Path) -> Result<Self> {
        Self::profile_context(file, true)
    }
    fn profile_context(file: &Path, startup: bool) -> Result<Self> {
        let file = file.canonicalize()?;
        let snapshot = ProfileSnapshot::live(&file, &Default::default())?;
        Self::from_snapshot(file, snapshot, startup)
    }
    fn from_snapshot(file: PathBuf, snapshot: ProfileSnapshot, startup: bool) -> Result<Self> {
        let p = snapshot.current();
        let mut checkouts = BTreeMap::new();
        for name in p.repos.keys() {
            let binding =
                CheckoutBinding::new(p.checkouts.get(name).context("missing selected checkout")?)?;
            ensure!(
                destination(&config::state_dir(&binding.main_root))? != p.state_dir,
                "profile state cannot replace legacy state"
            );
            ensure!(
                !checkouts
                    .values()
                    .any(|other: &CheckoutBinding| other.common_dir == binding.common_dir),
                "multiple names for one physical checkout"
            );
            checkouts.insert(name.clone(), binding);
        }
        let pins = format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&p.live_bindings())?)
        );
        Self::new(
            Identity {
                id: String::new(),
                state: p.state_dir.clone(),
                profile: Some(file),
                legacy: None,
                checkouts,
                pins,
            },
            Some(snapshot),
            startup,
        )
    }
    fn new(
        mut identity: Identity,
        snapshot: Option<ProfileSnapshot>,
        startup: bool,
    ) -> Result<Self> {
        let read = if startup {
            Identity::read_for_up
        } else {
            Identity::read
        };
        if let Some(old) = read(&identity.state)? {
            ensure!(
                old.profile == identity.profile && old.legacy == identity.legacy,
                "Board belongs to another setup"
            );
            identity.id = old.id;
        } else if identity.profile.is_some() && identity.db().try_exists()? {
            bail!("existing Board has no profile identity")
        }
        let watched = snapshot
            .as_ref()
            .map(|s| {
                let mut paths = s.current().live_bindings().watch_paths();
                paths.extend(
                    s.current()
                        .origins
                        .values()
                        .map(|origin| origin.file.clone()),
                );
                paths.sort();
                paths.dedup();
                paths
            })
            .unwrap_or_default();
        let fingerprint = fingerprint(&watched);
        Ok(Self {
            identity,
            snapshot,
            selected: None,
            restart_binding: None,
            watched,
            fingerprint,
        })
    }
    pub(crate) fn check_profile_upgrade(&self) -> Result<()> {
        let id = &self.identity;
        if id.profile.is_none() {
            return Ok(());
        }
        let old = Identity::read(&id.state)?;
        let db = old
            .as_ref()
            .map(|_| board::open_read_only(&id.db()))
            .transpose()?;
        let upgraded = if let Some(conn) = &db {
            conn.prepare(
                "SELECT 1 FROM sqlite_schema WHERE type='table' AND name='instance_home_pins'",
            )?
            .exists([])?
        } else {
            false
        };
        if let Some(old) = old
            && !upgraded
            && old.pins != id.pins
        {
            let prior = self.current().live_bindings().canonical_homes()?;
            ensure!(
                old.pins == format!("{:x}", Sha256::digest(serde_json::to_vec(&prior)?)),
                "changed profile bindings"
            );
        }
        for (name, role) in self.current().roster.iter() {
            let Some(path) = &role.home else { continue };
            if let Some(conn) = &db
                && upgraded
                && let Some(requested) = conn
                    .query_row(
                        "SELECT requested FROM instance_home_pins WHERE instance_id=?",
                        [name],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?
            {
                ensure!(
                    Path::new(&requested) == path,
                    "changed home declaration for {name}"
                );
            } else {
                ensure!(
                    path.is_dir(),
                    "missing unpinned home for {name}: {}",
                    path.display()
                );
            }
        }
        Ok(())
    }
    pub fn resolve_again(&self) -> Result<Self> {
        match &self.identity.profile {
            Some(path) => Self::profile(path),
            None => Self::legacy(self.identity.legacy.as_ref().unwrap()),
        }
    }
    pub fn current(&self) -> &ResolvedProfile {
        self.snapshot.as_ref().unwrap().current()
    }
    pub fn reload(&mut self) -> Result<bool> {
        let Some(candidate) = self.reload_candidate()? else {
            return Ok(false);
        };
        *self = candidate;
        Ok(true)
    }

    /// Cache rejected edits, but let the caller publish valid inputs only after Board sync.
    pub(crate) fn reload_candidate(&mut self) -> Result<Option<Self>> {
        let next = fingerprint(&self.watched);
        if next == self.fingerprint {
            return Ok(None);
        }
        self.load_edit()
            .map(Some)
            .inspect_err(|_| self.fingerprint = next)
    }

    fn load_edit(&self) -> Result<Self> {
        let path = self.identity.profile.clone().unwrap();
        let snapshot = ProfileSnapshot::live(&path, &self.current().live_bindings())?;
        let candidate = Self::from_snapshot(path, snapshot, false)?;
        ensure!(
            candidate.identity == self.identity,
            "changed Board bindings require a stopped restart"
        );
        Ok(candidate)
    }

    pub fn validate(&mut self, cwd: &Path, repo: Option<&str>, checkout: bool) -> Result<()> {
        self.validate_launch(cwd, repo, checkout, true)
    }
    pub fn validate_launch(
        &mut self,
        cwd: &Path,
        repo: Option<&str>,
        checkout: bool,
        probe_build: bool,
    ) -> Result<()> {
        let id = &self.identity;
        let mut selected = repo.map(String::from);
        if managed() {
            ensure!(
                field("AB_BOARD_ID")? == id.id && absolute("AB_BOARD_STATE")? == id.state,
                "managed Board identity mismatch"
            );
            ensure!(
                Identity::read(&id.state)?.as_ref() == Some(id),
                "stale managed Board bindings"
            );
            let home = absolute("AB_HOME")?;
            let cwd = cwd.canonicalize()?;
            let mut inside = cwd.starts_with(&home);
            let bound = env::var_os("AB_REPO").is_some();
            ensure!(
                bound == env::var_os("AB_REPO_ROOT").is_some(),
                "incomplete AB_REPO/AB_REPO_ROOT pair"
            );
            // Look up both sides so changing either the actor or the turn cannot
            // downgrade a pinned Lead to the legacy checkout validation path.
            if env::var_os("AB_TURN_ID").is_some() || env::var("AB_ROLE").as_deref() == Ok("lead") {
                let db = board::open_read_only(&id.db())?;
                let turn = field("AB_TURN_ID")?;
                let actor = field("AB_ACTOR")?;
                if let Some(j) = board::instances::running_job(&db, &actor, Some(&turn))? {
                    let slug = field("AB_BUILD")?;
                    board::assignments::check_build_turn(
                        &db,
                        &actor,
                        &field("AB_ROLE")?,
                        &turn,
                        &home,
                        Some(&slug),
                        crate::board::specialists::Phase::Running,
                    )?;
                    let expected=db.query_row(
                        "SELECT j.change_id,c.repository_id,c.branch,c.target_branch
                         FROM specialist_jobs j LEFT JOIN changes c ON c.id=j.change_id AND c.build_id=j.build_id
                         WHERE j.turn_id=?",
                        [&turn],|r|Ok((
                            r.get::<_,Option<String>>(0)?,r.get::<_,Option<String>>(1)?,
                            r.get::<_,Option<String>>(2)?,r.get::<_,Option<String>>(3)?
                        ))
                    )?;
                    ensure!(
                        inside
                            && field("AB_INSTANCE_ID")? == j.instance
                            && env::var("AB_CHANGE_ID").ok() == expected.0
                            && env::var("AB_BUILD_BRANCH").ok() == expected.2
                            && env::var("AB_TARGET_BRANCH").ok() == expected.3,
                        "mismatched specialist target"
                    );
                    let common = git::common_dir(&home).ok();
                    ensure!(
                        git::common_dir(&cwd).ok() == common,
                        "nested foreign Git checkout"
                    );
                    let key = id.checkouts.iter().find(|(_, r)| {
                        Some(&r.common_dir) == common.as_ref()
                            && r.common_dir.to_str() == expected.1.as_deref()
                    });
                    ensure!(bound == key.is_some(), "invalid specialist checkout");
                    if let Some((name, binding)) = key {
                        ensure!(
                            field("AB_REPO")? == *name
                                && absolute("AB_REPO_ROOT")? == binding.main_root
                                && repo.is_none_or(|n| n == name),
                            "conflicting specialist checkout"
                        );
                        selected = Some(name.clone());
                    } else {
                        ensure!(!checkout && repo.is_none(), "unbound specialist");
                    }
                    self.selected = selected;
                    return Ok(());
                }
                ensure!(
                    env::var_os("AB_CHANGE_ID").is_none()
                        && env::var_os("AB_INSTANCE_ID").is_none()
                        && !db
                            .prepare("SELECT 1 FROM specialist_jobs WHERE turn_id=?")?
                            .exists([&turn])?,
                    "stale specialist turn"
                );
                let pinned_lead=db.prepare(
                    "SELECT 1 FROM instances i JOIN instance_home_pins p ON p.instance_id=i.id
                     WHERE i.kind='lead' AND (i.id=? OR i.id=(SELECT instance_id FROM turn_runs WHERE id=?))"
                )?.exists([&actor,&turn])?;
                if pinned_lead {
                    let slug = field("AB_BUILD")?;
                    board::assignments::check_build_turn(
                        &db,
                        &actor,
                        &field("AB_ROLE")?,
                        &turn,
                        &home,
                        Some(&slug),
                        crate::board::specialists::Phase::Running,
                    )?;
                    ensure!(inside, "conflicting Lead home or checkout binding");
                    // The pinned launch home stays fixed while the change count can
                    // cross the single-change compatibility boundary in either direction.
                    if !bound {
                        ensure!(!checkout && repo.is_none(), "unbound Lead");
                        ensure!(
                            git::common_dir(&cwd).ok() == git::common_dir(&home).ok(),
                            "nested foreign Git checkout"
                        );
                        return Ok(());
                    }
                    let default = id
                        .checkouts
                        .get("default")
                        .context("missing default checkout")?;
                    ensure!(
                        id.legacy.is_some(),
                        "conflicting Lead home or checkout binding"
                    );
                    let mut paths = db.prepare(
                        "SELECT c.worktree_path FROM changes c JOIN builds b ON b.id=c.build_id
                             WHERE b.slug=? AND c.repository_id=?",
                    )?;
                    let mut registered = false;
                    for path in paths.query_map(
                        rusqlite::params![slug, default.common_dir.to_str()],
                        |row| row.get::<_, String>(0),
                    )? {
                        if fs::canonicalize(path?).ok().as_ref() == Some(&home) {
                            registered = true;
                            break;
                        }
                    }
                    ensure!(registered, "conflicting Lead home or checkout binding");
                    ensure!(
                        field("AB_REPO")? == "default"
                            && &board::changes::registered(&home)? == default,
                        "invalid Lead checkout"
                    );
                }
            }
            if !bound && id.legacy.is_some() {
                let db = board::open_read_only(&id.db())?;
                let actor = field("AB_ACTOR")?;
                ensure!(
                    inside
                        && repo.is_none()
                        && !checkout
                        && env::var_os("AB_BUILD").is_none()
                        && board::instances::lookup(&db, &actor)?.is_some_and(|i| i.kind == "chat"),
                    "invalid managed chat"
                );
                return board::assignments::check_turn(
                    &db,
                    &actor,
                    &field("AB_ROLE")?,
                    &field("AB_TURN_ID")?,
                    &home,
                );
            }
            if bound {
                let name = field("AB_REPO")?;
                let binding = id.checkouts.get(&name).context("unknown AB_REPO")?;
                ensure!(
                    absolute("AB_REPO_ROOT")? == binding.main_root
                        && selected.as_ref().is_none_or(|n| n == &name),
                    "conflicting checkout selectors"
                );
                let assigned = if id.profile.is_none() {
                    checkout_role_home(&binding.main_root)?
                } else {
                    None
                };
                if let Some(expected) = &assigned {
                    ensure!(expected == &home, "unassigned AB_HOME");
                }
                if assigned.is_some() && !home.starts_with(&binding.main_root) {
                    ensure!(
                        git::common_dir(&cwd).ok() == git::common_dir(&home).ok(),
                        "nested foreign Git checkout"
                    );
                } else {
                    ensure!(
                        git::common_dir(&home)? == binding.common_dir,
                        "foreign AB_HOME"
                    );
                    inside = git::common_dir(&cwd)? == binding.common_dir;
                    if id.profile.is_none() && assigned.is_none() {
                        ensure!(
                            git::worktree_toplevel(&home)?.canonicalize()? == home,
                            "invalid legacy AB_HOME"
                        );
                    }
                }
                selected = Some(name);
            } else {
                ensure!(
                    id.profile.is_some(),
                    "legacy managed context requires AB_REPO_ROOT"
                );
                ensure!(
                    git::common_dir(&cwd).ok() == git::common_dir(&home).ok(),
                    "nested foreign Git checkout"
                );
            }
            ensure!(inside, "cwd outside managed AB_HOME");
            if id.profile.is_some() {
                let p = self.current();
                if env::var_os("AB_HOOK").is_some() {
                    let hook = field("AB_HOOK")?;
                    ensure!(
                        p.hooks.contains_key(&hook)
                            && self.hook_child(&hook)?.home == home
                            && self.hook_child(&hook)?.checkout.is_some() == bound,
                        "stale hook home"
                    );
                } else if env::var_os("AB_TURN_ID").is_some() || env::var_os("AB_ACTOR").is_some() {
                    ensure!(
                        !bound && env::var_os("AB_BUILD").is_none(),
                        "unexpected managed checkout or Build"
                    );
                    board::assignments::check_turn(
                        &board::open_read_only(&id.db())?,
                        &field("AB_ACTOR")?,
                        &field("AB_ROLE")?,
                        &field("AB_TURN_ID")?,
                        &home,
                    )?;
                } else {
                    let role = env::var_os("AB_ROLE");
                    let db = board::open_read_only(&id.db())?;
                    let valid = p.roster.iter().any(|(name, r)| {
                        role.as_ref().is_none_or(|wanted| wanted == name)
                            && r.home
                                .as_ref()
                                .and_then(|path| path.canonicalize().ok())
                                .as_ref()
                                == Some(&home)
                            && board::assignments::check_home(&db, name).is_ok()
                    }) || (role.is_none()
                        && bound
                        && git::worktree_toplevel(&home)?.canonicalize()? == home);
                    ensure!(valid, "unassigned AB_HOME");
                }
            }
        }
        if probe_build && id.profile.is_some() && env::var_os("AB_BUILD").is_some() {
            ensure!(!id.id.is_empty(), "missing Board for AB_BUILD");
            let db = board::open_read_only(&id.db())?;
            let migrated = db
                .prepare("SELECT 1 FROM sqlite_schema WHERE name='changes'")?
                .exists([])?;
            let (path, repository): (Option<String>, Option<String>) = db
                .query_row(
                    if migrated {
                        "SELECT worktree_path,repository_id FROM build_compat WHERE slug=?1"
                    } else {
                        "SELECT worktree_path,NULL FROM builds WHERE slug=?1"
                    },
                    [field("AB_BUILD")?],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .context("unknown profile AB_BUILD")?;
            if let Some(path) = path {
                let worktree = Path::new(&path);
                ensure!(
                    worktree.is_absolute()
                        && git::worktree_toplevel(worktree)?.canonicalize()?
                            == worktree.canonicalize()?,
                    "invalid Build worktree"
                );
                let common = git::common_dir(worktree)?;
                ensure!(
                    repository.is_none_or(|repo| Path::new(&repo) == common),
                    "Build repository changed"
                );
                let (name, _) = id
                    .checkouts
                    .iter()
                    .find(|(_, c)| c.common_dir == common)
                    .context("unselected Build checkout")?;
                ensure!(
                    selected.as_ref().is_none_or(|n| n == name),
                    "conflicting Build checkout"
                );
                selected = Some(name.clone());
            } else {
                ensure!(
                    !checkout,
                    "AB_BUILD needs exactly one change for checkout operations"
                );
            }
        }
        if checkout && selected.is_none() {
            ensure!(
                id.checkouts.len() == 1,
                "checkout is ambiguous or missing, select --repo NAME"
            );
            selected = id.checkouts.keys().next().cloned();
        }
        if let Some(name) = &selected {
            ensure!(id.checkouts.contains_key(name), "unknown repository {name}")
        }
        self.selected = selected;
        Ok(())
    }
    pub fn hook_child(&self, name: &str) -> Result<Child> {
        let home = self.current().origins[&format!("hooks.{name}")]
            .base
            .canonicalize()?;
        let repo = self
            .identity
            .checkouts
            .iter()
            .find(|(_, c)| c.main_root == home)
            .map(|(n, _)| n.clone());
        Ok(self.identity.child(home, repo))
    }
    pub fn open_existing(&self) -> Result<board::Board> {
        let board = board::Board::open_bound(&self.identity)?;
        if let Some(path) = &self.identity.profile {
            ensure!(
                board
                    .conn()
                    .prepare("SELECT 1 WHERE
                        (SELECT count(*) FROM sqlite_schema WHERE type='table' AND name IN
                         ('turn_bindings','start_intents','change_intents','change_origins','change_history','specialist_targets','evidence','change_pins','build_terminals','terminal_cleanup'))=10
                        AND EXISTS(SELECT 1 FROM pragma_table_info('builds') WHERE name='completion_mode')
                        AND EXISTS(SELECT 1 FROM sqlite_schema WHERE name='guard_builds_INSERT'
                                   AND sql LIKE '%ab_change_writer_v6()%')")?
                    .exists([])?,
                "run ab --profile {} up to upgrade this Board",
                path.display()
            );
        }
        Ok(board)
    }
}
