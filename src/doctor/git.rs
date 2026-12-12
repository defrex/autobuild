//! `setup` (local state) and `git` (base branch, ignore rule, leftover worktrees and branches)
//! checks.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};

use super::{Category, Check, Ctx, Status, shell_quote};
use crate::config::{board_db_path, legacy_worktrees_dir, state_dir};
use crate::git;

/// At most this many stale branches are listed (with ready-to-run commands).
const MAX_LISTED: usize = 20;

pub(super) fn setup_checks(ctx: &Ctx<'_>, config_has_1x: bool) -> Vec<Check> {
    let cat = Category::Setup;
    let mut checks = vec![if ctx.board_present {
        Check::new(cat, "setup.board", Status::Ok, ".autobuild/board.db exists")
    } else {
        Check::new(
            cat,
            "setup.board",
            Status::Error,
            "Autobuild is not initialized: .autobuild/board.db does not exist",
        )
        .hint("run `ab init`")
        .commands(vec!["ab init".to_string()])
        .uninitialized()
    }];

    if state_dir(ctx.root).join("autobuild.sqlite").exists() {
        let migrated = ctx.config.is_some() && !config_has_1x;
        checks.push(if migrated {
            Check::new(
                cat,
                "setup.legacy_1x_store",
                Status::Info,
                ".autobuild/autobuild.sqlite (the Autobuild 1.x store) is still present; 2.0 does not read it",
            )
            .hint("delete it once nothing still needs 1.x state")
        } else {
            Check::new(
                cat,
                "setup.legacy_1x_store",
                Status::Warn,
                ".autobuild/autobuild.sqlite (the Autobuild 1.x store) is present and autobuild.toml is not migrated to 2.0",
            )
            .hint(
                "migrate autobuild.toml (see the ab-guide skill's `references/migrate-1x.md`); 2.0 never reads the 1.x store",
            )
            .legacy()
        });
    }
    checks
}

/// What the Board says about in-flight builds.
enum ActiveBuilds {
    /// No `board.db`: no 2.0 build exists.
    NoBoard,
    Known {
        worktrees: BTreeSet<PathBuf>,
        branches: BTreeSet<String>,
    },
    Unreadable(String),
}

/// Percent-encodes the characters that are special in an SQLite `file:` URI path.
fn escape_uri_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        match c {
            '%' => out.push_str("%25"),
            '?' => out.push_str("%3f"),
            '#' => out.push_str("%23"),
            c => out.push(c),
        }
    }
    out
}

/// An absolute drive path with forward slashes (`C:/...`).
fn is_drive_absolute(path: &str) -> bool {
    let b = path.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'/'
}

/// The SQLite `file:` URI (without a query) for the database at `path`.
///
/// Off Windows the path is used as is, percent-encoded. On Windows (`windows`), SQLite's
/// documented absolute form is `file:///C:/...` (sqlite.org/uri.html): the `\\?\` verbatim prefix
/// `canonicalize` adds is stripped, backslashes become slashes, and a UNC path gets an empty
/// authority (`file:////srv/share/...`). Other `\\?\` device paths are only percent-encoded.
pub(super) fn sqlite_file_uri(path: &str, windows: bool) -> String {
    if !windows {
        return format!("file:{}", escape_uri_path(path));
    }
    let stripped = if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        if !is_drive_absolute(&rest.replace('\\', "/")) {
            return format!("file:{}", escape_uri_path(path));
        }
        rest.to_string()
    } else {
        path.to_string()
    };
    let slashed = escape_uri_path(&stripped.replace('\\', "/"));
    if is_drive_absolute(&slashed) {
        format!("file:///{slashed}")
    } else if slashed.starts_with("//") {
        format!("file://{slashed}")
    } else {
        format!("file:{slashed}")
    }
}

fn canonical(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Reads active builds through a read-only connection: never migrates, never writes.
///
/// A WAL-mode database with no `-wal` file (no live writer, fully checkpointed) is opened
/// `immutable=1`, which creates no `-wal` / `-shm` side files. Otherwise (`ab up` running, or a
/// crash left a WAL) it is opened read-only against the existing side files.
fn read_active_builds(root: &Path) -> ActiveBuilds {
    let db = board_db_path(root);
    if !db.is_file() {
        return ActiveBuilds::NoBoard;
    }
    let wal = PathBuf::from(format!("{}-wal", db.display()));
    let result = (|| -> rusqlite::Result<ActiveBuilds> {
        let conn = if wal.exists() {
            Connection::open_with_flags(
                &db,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?
        } else {
            Connection::open_with_flags(
                format!(
                    "{}?immutable=1",
                    sqlite_file_uri(&db.to_string_lossy(), cfg!(windows))
                ),
                OpenFlags::SQLITE_OPEN_READ_ONLY
                    | OpenFlags::SQLITE_OPEN_URI
                    | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?
        };
        conn.busy_timeout(Duration::from_millis(1000))?;
        conn.pragma_update(None, "query_only", true)?;
        let mut stmt = conn.prepare(
            "SELECT branch, worktree_path FROM builds WHERE status NOT IN ('merged', 'aborted')",
        )?;
        let mut worktrees = BTreeSet::new();
        let mut branches = BTreeSet::new();
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (branch, worktree) = row?;
            branches.insert(branch);
            worktrees.insert(canonical(Path::new(&worktree)));
        }
        Ok(ActiveBuilds::Known {
            worktrees,
            branches,
        })
    })();
    result.unwrap_or_else(|err| ActiveBuilds::Unreadable(err.to_string()))
}

pub(super) fn checks(ctx: &Ctx<'_>) -> Vec<Check> {
    let cat = Category::Git;
    let root = ctx.root;
    let mut checks = Vec::new();

    // 1. Base branch.
    checks.push(match &ctx.config {
        None => Check::new(
            cat,
            "git.base_branch",
            Status::Skipped,
            "the effective config did not load",
        ),
        Some(config) => {
            let b = &config.base_branch;
            let local = git::ref_exists(root, &format!("refs/heads/{b}"));
            let remote = git::ref_exists(root, &format!("refs/remotes/origin/{b}"));
            match (local, remote) {
                (Ok(true), _) => Check::new(
                    cat,
                    "git.base_branch",
                    Status::Ok,
                    format!("base branch `{b}` exists"),
                ),
                (Ok(false), Ok(true)) => Check::new(
                    cat,
                    "git.base_branch",
                    Status::Warn,
                    format!("base branch `{b}` exists only as `origin/{b}`"),
                )
                .hint("create the local branch")
                .commands(vec![format!(
                    "git branch --track {} origin/{}",
                    shell_quote(b),
                    shell_quote(b)
                )]),
                (Ok(false), Ok(false)) => Check::new(
                    cat,
                    "git.base_branch",
                    Status::Error,
                    format!("base branch `{b}` does not exist"),
                )
                .hint("set `base_branch` in autobuild.toml to an existing branch, or create it"),
                (Err(err), _) | (_, Err(err)) => Check::new(
                    cat,
                    "git.base_branch",
                    Status::Error,
                    format!("cannot check base branch `{b}`"),
                )
                .detail(format!("{err:#}")),
            }
        }
    });

    // 2. `.autobuild/` ignored.
    checks.push(match git::is_ignored(root, ".autobuild/") {
        Some(true) => Check::new(
            cat,
            "git.state_ignored",
            Status::Ok,
            ".autobuild/ is ignored by Git",
        ),
        Some(false) => Check::new(
            cat,
            "git.state_ignored",
            Status::Warn,
            ".autobuild/ is not ignored by Git, so local state shows up in `git status`",
        )
        .hint("run `ab init` (adds `/.autobuild/` to .git/info/exclude), or add it to .gitignore"),
        None => Check::new(
            cat,
            "git.state_ignored",
            Status::Info,
            "could not check whether .autobuild/ is ignored",
        ),
    });

    // 3/4. Leftover worktrees and branches; the Board is read only when there is something to
    // match.
    let worktree_entries: Vec<PathBuf> = fs::read_dir(legacy_worktrees_dir(root))
        .map(|rd| {
            let mut v: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
            v.sort();
            v
        })
        .unwrap_or_default();
    let branches = git::list_local_branches(root, "ab/").unwrap_or_default();
    if worktree_entries.is_empty() && branches.is_empty() {
        return checks;
    }
    let active = read_active_builds(root);

    if !worktree_entries.is_empty() {
        checks.push(worktree_check(root, &worktree_entries, &active));
    }
    if !branches.is_empty()
        && let Some(check) = branch_check(&branches, &active)
    {
        checks.push(check);
    }
    checks
}

fn rel(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string()
}

fn worktree_check(root: &Path, entries: &[PathBuf], active: &ActiveBuilds) -> Check {
    let cat = Category::Git;
    let id = "git.legacy_worktrees";
    let listed: Vec<String> = entries.iter().map(|p| rel(root, p)).collect();
    let (active_wts, unreadable) = match active {
        ActiveBuilds::NoBoard => (BTreeSet::new(), None),
        ActiveBuilds::Known { worktrees, .. } => (worktrees.clone(), None),
        ActiveBuilds::Unreadable(err) => (BTreeSet::new(), Some(err.clone())),
    };
    if let Some(err) = unreadable {
        return Check::new(
            cat,
            id,
            Status::Info,
            format!(
                "{} entr(y/ies) under .autobuild/worktrees/; cannot tell which belong to active builds",
                entries.len()
            ),
        )
        .detail(format!("{}\n(board.db unreadable: {err})", listed.join("\n")));
    }
    let (in_flight, unowned): (Vec<&PathBuf>, Vec<&PathBuf>) = entries
        .iter()
        .partition(|p| active_wts.contains(&canonical(p)));
    if unowned.is_empty() {
        return Check::new(
            cat,
            id,
            Status::Info,
            format!(
                "{} in-flight build worktree(s) in the legacy in-repo location (.autobuild/worktrees/); finish or abort those builds before removing them",
                in_flight.len()
            ),
        )
        .detail(listed.join("\n"));
    }
    let registered: BTreeSet<PathBuf> = git::list_worktrees(root)
        .map(|wts| wts.into_iter().map(|w| canonical(&w.path)).collect())
        .unwrap_or_default();
    let mut commands = Vec::new();
    let mut lines = Vec::new();
    for p in &unowned {
        let r = rel(root, p);
        if registered.contains(&canonical(p)) {
            commands.push(format!("git worktree remove {}", shell_quote(&r)));
            lines.push(format!("{r} (no active build)"));
        } else {
            lines.push(format!(
                "{r} (no active build; not a registered Git worktree: delete it by hand after checking for unsaved work)"
            ));
        }
    }
    if !commands.is_empty() {
        commands.push("git worktree prune".to_string());
    }
    for p in &in_flight {
        lines.push(format!("{} (active build: keep)", rel(root, p)));
    }
    Check::new(
        cat,
        id,
        Status::Warn,
        format!(
            "{} leftover worktree(s) under .autobuild/worktrees/ belong to no active build",
            unowned.len()
        ),
    )
    .detail(lines.join("\n"))
    .commands(commands)
}

fn branch_check(branches: &[String], active: &ActiveBuilds) -> Option<Check> {
    let cat = Category::Git;
    let id = "git.stale_branches";
    let owned = match active {
        ActiveBuilds::NoBoard => BTreeSet::new(),
        ActiveBuilds::Known { branches, .. } => branches.clone(),
        ActiveBuilds::Unreadable(err) => {
            return Some(
                Check::new(
                    cat,
                    id,
                    Status::Info,
                    format!(
                        "{} local ab/* branch(es); cannot tell which belong to active builds",
                        branches.len()
                    ),
                )
                .detail(format!("board.db unreadable: {err}")),
            );
        }
    };
    let stale: Vec<&String> = branches.iter().filter(|b| !owned.contains(*b)).collect();
    if stale.is_empty() {
        return None;
    }
    let commands = stale
        .iter()
        .take(MAX_LISTED)
        .map(|b| format!("git branch -d {}", shell_quote(b)))
        .collect();
    let mut detail = stale
        .iter()
        .take(MAX_LISTED)
        .map(|b| b.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    if stale.len() > MAX_LISTED {
        detail.push_str(&format!("\n+{} more", stale.len() - MAX_LISTED));
    }
    Some(
        Check::new(
            cat,
            id,
            Status::Warn,
            format!(
                "{} local ab/* branch(es) belong to no active build",
                stale.len()
            ),
        )
        .detail(detail)
        .hint("`git branch -d` refuses unmerged branches; inspect those before forcing")
        .commands(commands),
    )
}
