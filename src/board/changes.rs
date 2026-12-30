//! Git identity and evidence are local to a named change, never to a ticket.
use super::{Board, now_rfc3339};
use crate::{
    config::profile::snapshot::destination, context::CheckoutBinding, git,
    worktree_lock::WorktreeLock,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, Row, params};
use std::path::Path;
use uuid::Uuid;

pub struct BuildCoordination<'a> {
    pub slug: &'a str,
    pub ticket_id: Option<&'a str>,
    pub lead_home: &'a Path,
    pub turns_budget: i64,
    pub owner: Option<&'a str>,
    pub inherited: Option<&'a str>,
}

pub struct NewChange<'a> {
    pub name: &'a str,
    pub checkout: &'a CheckoutBinding,
    pub worktree_path: &'a Path,
    pub owns_worktree: bool,
    pub branch: &'a str,
    pub target_branch: &'a str,
    pub head_sha: Option<&'a str>,
    pub integration_change_id: Option<&'a str>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Change {
    pub id: String,
    pub build_id: String,
    pub name: String,
    pub repository_id: String,
    pub checkout_path: String,
    pub worktree_path: String,
    pub owns_worktree: bool,
    pub branch: String,
    pub target_branch: String,
    pub integration_change_id: Option<String>,
    pub head_sha: Option<String>,
    pub verify_receipt_id: Option<String>,
    pub verify_sha: Option<String>,
    pub verify_status: String,
    pub pr_url: Option<String>,
    pub pr_number: Option<i64>,
    pub pr_state: Option<String>,
    pub pr_head_sha: Option<String>,
    pub merge_approved_by: Option<String>,
    pub merge_approved_sha: Option<String>,
    pub merge_approved_at: Option<String>,
    pub merge_approval_json: Option<String>,
    pub landing_state: String,
}

pub(super) fn row(r: &Row<'_>) -> rusqlite::Result<Change> {
    Ok(Change {
        id: r.get("id")?,
        build_id: r.get("build_id")?,
        name: r.get("name")?,
        repository_id: r.get("repository_id")?,
        checkout_path: r.get("checkout_path")?,
        worktree_path: r.get("worktree_path")?,
        owns_worktree: r.get("owns_worktree")?,
        branch: r.get("branch")?,
        target_branch: r.get("target_branch")?,
        integration_change_id: r.get("integration_change_id")?,
        head_sha: r.get("head_sha")?,
        verify_receipt_id: r.get("verify_receipt_id")?,
        verify_sha: r.get("verify_sha")?,
        verify_status: r.get("verify_status")?,
        pr_url: r.get("pr_url")?,
        pr_number: r.get("pr_number")?,
        pr_state: r.get("pr_state")?,
        pr_head_sha: r.get("pr_head_sha")?,
        merge_approved_by: r.get("merge_approved_by")?,
        merge_approved_sha: r.get("merge_approved_sha")?,
        merge_approved_at: r.get("merge_approved_at")?,
        merge_approval_json: r.get("merge_approval_json")?,
        landing_state: r.get("landing_state")?,
    })
}

pub fn require_single_change_tx(db: &Connection, build: &str) -> Result<Change> {
    let (count, id): (i64, Option<String>) = db
        .query_row(
            "SELECT change_count,change_id FROM build_compat WHERE id=?",
            [build],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .context("unknown build")?;
    ensure!(
        count == 1,
        "build {build} has {count} changes, expected exactly one"
    );
    Ok(db.query_row(
        "SELECT * FROM changes WHERE id=? AND build_id=?
          AND NOT EXISTS(SELECT 1 FROM changes x WHERE x.build_id=changes.build_id AND x.id<>changes.id)",
        params![id,build],row
    )?)
}

pub(crate) fn active_parent(db: &Connection, repo: &str, target: &str) -> Result<Option<String>> {
    let mut q = db.prepare(
        "SELECT c.id FROM changes c JOIN builds b ON c.build_id=b.id
         WHERE c.repository_id=? AND c.branch=? AND c.landing_state IN ('active','queued')
           AND b.status NOT IN ('merged','aborted')",
    )?;
    let mut rows = q.query_map(params![repo, target], |r| r.get(0))?;
    let id = rows.next().transpose()?;
    ensure!(
        rows.next().is_none(),
        "ambiguous integration branch {target}"
    );
    Ok(id)
}

pub(super) fn pin_change(db: &Connection, id: &str, path: &str) -> Result<()> {
    if let Ok(pin) = super::assignments::Pin::resolve(Path::new(path)) {
        db.execute(
            "INSERT INTO change_pins VALUES(?,?)",
            params![id, serde_json::to_string(&pin)?],
        )?;
    }
    Ok(())
}
impl Change {
    pub(crate) fn check_live(&self, db: &Connection) -> Result<()> {
        self.check_worktree(db, true)
    }

    // A landed change can still have a pinned worktree until terminal cleanup.
    pub(crate) fn check_worktree_identity(&self, db: &Connection) -> Result<()> {
        self.check_worktree(db, false)
    }

    fn check_worktree(&self, db: &Connection, require_active: bool) -> Result<()> {
        let path = Path::new(&self.worktree_path);
        let actual = registered(path)?;
        let pin = super::assignments::Pin::resolve(path)?;
        ensure!(
            actual.common_dir == Path::new(&self.repository_id)
                && actual.main_root == Path::new(&self.checkout_path),
            "wrong verification checkout"
        );
        ensure!(
            git::current_branch(path)? == self.branch && self.branch != "HEAD",
            "wrong branch or detached worktree"
        );
        let mut live = db.prepare(
            "SELECT 1 FROM changes c JOIN builds b ON c.build_id=b.id
            JOIN change_origins o ON o.change_id=c.id JOIN change_pins p ON p.change_id=c.id
            WHERE c.id=? AND c.build_id=? AND c.repository_id=? AND c.branch=? AND c.target_branch=?
            AND c.worktree_path=? AND o.physical_path=? AND p.pin=?
            AND (NOT ? OR (b.status NOT IN ('aborted','merged') AND c.landing_state IN ('active','queued')))",
        )?;
        ensure!(
            live.exists(params![
                self.id,
                self.build_id,
                self.repository_id,
                self.branch,
                self.target_branch,
                self.worktree_path,
                pin.home,
                serde_json::to_string(&pin)?,
                require_active
            ])?,
            "replaced worktree or inactive change"
        );
        Ok(())
    }
}

pub(crate) fn insert(
    db: &Connection,
    build: &str,
    c: &NewChange<'_>,
    origin: (Option<&str>, Option<&str>),
) -> Result<String> {
    ensure!(
        c.name.trim() == c.name && !c.name.is_empty(),
        "invalid change name"
    );
    let repo = c
        .checkout
        .common_dir
        .to_str()
        .context("invalid repository path")?;
    let root = c.checkout.main_root.to_str().context("invalid checkout")?;
    let path = c.worktree_path.to_str().context("invalid worktree")?;
    ensure!(
        c.worktree_path.is_absolute()
            && c.checkout.common_dir.is_absolute()
            && c.checkout.main_root.is_absolute(),
        "expected absolute paths"
    );
    let physical = destination(c.worktree_path)?;
    free(db, repo, c.branch, &physical)?;
    check_start(db, repo, c.branch, &physical)?;
    ensure!(
        !db.prepare("SELECT 1 FROM change_intents WHERE build_id=? AND name=?")?
            .exists(params![build, c.name])?,
        "change name reserved"
    );
    if let Some(identity) = super::read_identity(db)?
        && !identity.checkouts.is_empty()
    {
        ensure!(
            identity.checkouts.values().any(|b| b == c.checkout),
            "unselected change repository"
        );
    }
    check_target(db, repo, c.target_branch)?;
    let inferred = active_parent(db, repo, c.target_branch)?;
    let id = format!("chg_{}", Uuid::new_v4().simple());
    db.execute("INSERT INTO changes(id,build_id,name,repository_id,checkout_path,worktree_path,owns_worktree,branch,target_branch,head_sha,integration_change_id)
    VALUES(?,?,?,?,?,?,?,?,?,?,?)",params![id,build,c.name,repo,root,path,c.owns_worktree,c.branch,c.target_branch,c.head_sha,c.integration_change_id.or(inferred.as_deref())])?;
    db.execute(
        "INSERT INTO change_origins VALUES(?,?,?,?)",
        params![id, physical.to_str(), origin.0, origin.1],
    )?;
    pin_change(db, &id, path)?;
    Ok(id)
}

pub(crate) fn registered(path: &Path) -> Result<CheckoutBinding> {
    ensure!(path.is_absolute(), "relative worktree");
    ensure!(path.join(".git").try_exists()?, "worktree metadata missing");
    let root = git::resolve_main_repo_root_with(path, None)?;
    let canonical = path.canonicalize()?;
    ensure!(
        git::list_worktrees(&root)?.iter().any(|w| !w.bare
            && !w.prunable
            && w.path.canonicalize().ok().as_ref() == Some(&canonical)),
        "unregistered worktree {}",
        path.display()
    );
    CheckoutBinding::new(&root)
}

impl Board {
    pub fn single_change(&self, build: &str) -> Result<Change> {
        require_single_change_tx(self.conn(), build)
    }
    pub fn list_changes(&self, build: &str) -> Result<Vec<Change>> {
        Ok(self
            .conn()
            .prepare("SELECT * FROM changes WHERE build_id=? ORDER BY name")?
            .query_map([build], row)?
            .collect::<rusqlite::Result<_>>()?)
    }
    pub fn get_change(&self, build: &str, name: &str) -> Result<Option<Change>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT * FROM changes WHERE build_id=? AND name=?",
                params![build, name],
                row,
            )
            .optional()?)
    }
    /// Extend a live Build without changing its Lead or any existing instance home.
    pub fn add_change(&mut self, build: &str, c: NewChange<'_>) -> Result<Change> {
        let b = self
            .get_build_by_slug(build)?
            .filter(|b| b.id == build)
            .context("unknown build")?;
        validate_checkout(&c)?;
        let pin = c
            .worktree_path
            .try_exists()?
            .then(|| super::assignments::Pin::resolve(c.worktree_path))
            .transpose()?;
        let _lock = self.change_lock(&b.slug)?;
        let tx = self.write_tx()?;
        available(&tx, build)?;
        if let Some(pin) = pin {
            pin.check()?;
        }
        let id = insert(&tx, build, &c, (None, None))?;
        tx.execute(
            "UPDATE builds SET updated_at=? WHERE id=?",
            params![now_rfc3339(), build],
        )?;
        let result = tx.query_row("SELECT * FROM changes WHERE id=?", [id], row)?;
        tx.commit()?;
        Ok(result)
    }
    pub fn update_change_head(&mut self, change: &Change, head: &str) -> Result<()> {
        let tx = self.write_tx()?;
        ensure!(
            tx.execute(
                "UPDATE changes SET head_sha=? WHERE id=? AND build_id=? AND repository_id=?",
                params![head, change.id, change.build_id, change.repository_id]
            )? == 1,
            "change binding mismatch"
        );
        tx.execute(
            "UPDATE builds SET updated_at=? WHERE id=?",
            params![now_rfc3339(), change.build_id],
        )?;
        tx.commit()?;
        Ok(())
    }
}

pub(super) fn current(db: &Connection) -> Result<bool> {
    Ok(db.prepare("SELECT 1 WHERE
      (SELECT count(*) FROM sqlite_schema WHERE name IN ('build_compat','changes_branch','changes_target','changes_pr','change_identity','receipt_replacement','receipt_binding','receipt_delete','journal_binding','journal_lineage','change_check_v2_INSERT','change_check_v2_UPDATE'))=12
      AND EXISTS(SELECT 1 FROM pragma_table_info('builds') WHERE name='completion_mode')
      AND (SELECT count(*) FROM sqlite_schema WHERE name IN ('start_intents','completion_immutable','change_intents','change_origins','immutable_origin','change_history','change_migration_fence'))=7
      AND NOT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='idx_forge_events_seen_build' OR name GLOB 'trg_board_events_*_v[123]')
      AND NOT EXISTS(SELECT 1 FROM pragma_table_info('builds') WHERE name IN (SELECT name FROM pragma_table_info('changes') WHERE name!='id'))
      AND NOT EXISTS(SELECT 1 FROM pragma_table_info('forge_events_seen') WHERE name='build_id')
      AND (SELECT group_concat(name) FROM pragma_table_info('forge_events_seen') WHERE pk>0)='change_id,dedupe_key'
      AND EXISTS(SELECT 1 FROM pragma_table_info('build_finalizations') WHERE name='change_id' AND pk=1)
      AND (SELECT count(*) FROM pragma_foreign_key_list('verify_receipts') WHERE \"table\"='changes')=3
      AND (SELECT count(*) FROM pragma_index_list('changes') i WHERE \"unique\" AND (SELECT group_concat(name) FROM pragma_index_info(i.name)) IN ('build_id,name','id,build_id,repository_id'))=2
      AND NOT EXISTS(SELECT 1 FROM sqlite_schema t WHERE t.type='table' AND t.name NOT LIKE 'sqlite_%'
        AND (SELECT count(*) FROM sqlite_schema g WHERE g.type='trigger' AND g.tbl_name=t.name AND g.name IN ('guard_'||t.name||'_INSERT','guard_'||t.name||'_UPDATE','guard_'||t.name||'_DELETE') AND g.sql LIKE '%ab_change_writer_v6()%')<>3)")?.exists([])?)
}

const MOVED: &[&str] = &[
    "builds",
    "verify_receipts",
    "forge_events_seen",
    "build_finalizations",
];

pub(super) fn drop_legacy_triggers(db: &Connection) -> Result<()> {
    let triggers = db
        .prepare(
            "SELECT name FROM sqlite_schema WHERE type='trigger' AND name!='instance_reserve' AND
          (name GLOB 'instance_*' OR name GLOB 'guard_*' OR name GLOB 'owner_*'
           OR name GLOB 'bind_*' OR name GLOB 'trg_board_events_*_v[123]')",
        )?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for trigger in triggers {
        ensure!(
            trigger
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_'),
            "invalid trigger"
        );
        db.execute_batch(&format!("DROP TRIGGER {trigger}"))?;
    }
    Ok(())
}

pub(super) fn convert(db: &Connection, bindings: &[CheckoutBinding]) -> Result<()> {
    for col in ["lead_instance_id", "project_lead_instance_id"] {
        if !Board::table_columns(db, "builds")?.contains(col) {
            db.execute_batch(&format!("ALTER TABLE builds ADD COLUMN {col} TEXT"))?;
        }
    }
    for table in MOVED {
        if *table == "forge_events_seen" && Board::table_columns(db, table)?.contains("change_id") {
            db.execute_batch("CREATE TEMP TABLE old_forge_events_seen(build_id TEXT,dedupe_key TEXT,seen_at TEXT); DROP TABLE forge_events_seen;")?;
            continue;
        }
        db.execute_batch(&format!(
            "CREATE TEMP TABLE old_{table} AS SELECT * FROM {table}; DROP TABLE {table};"
        ))?;
    }
    db.execute_batch(super::SCHEMA_SQL)?;
    db.execute_batch(include_str!("changes.sql"))?;
    let fields = "id,slug,ticket_id,status,stage,summary,blocked_reason,turns_used,turns_budget,created_at,updated_at,lead_instance_id,project_lead_instance_id";
    db.execute_batch(&format!(
        "INSERT INTO builds({fields}) SELECT {fields} FROM old_builds"
    ))?;
    let rows = db
        .prepare("SELECT id,worktree_path,merge_approval_json,pr_url,pr_number FROM old_builds")?
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                super::forge::PrIdentity {
                    url: r.get(3)?,
                    number: r.get(4)?,
                },
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    // Paths can have disappeared after a merge. Never use the process cwd or
    // a profile's iteration order to identify their original checkout.
    let mut candidates = bindings.to_vec();
    if !rows.is_empty() {
        if let Some(id) = super::read_identity(db)? {
            let stored = id.checkouts.into_values().collect::<Vec<_>>();
            ensure!(
                bindings.iter().all(|b| stored.contains(b)),
                "checkout conflicts with Board identity"
            );
            candidates = stored;
        }
        if !Board::table_columns(db, "board_routing")?.is_empty()
            && let Some(path) = db
                .query_row(
                    "SELECT checkout FROM board_routing WHERE checkout<>''",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
        {
            let binding = CheckoutBinding::new(Path::new(&path))?;
            ensure!(
                candidates.is_empty() || candidates.contains(&binding),
                "conflicting recorded checkout"
            );
            candidates = vec![binding];
        }
    }
    let mut resolved = Vec::new();
    for (_, path, ..) in &rows {
        let path = Path::new(path);
        ensure!(path.is_absolute(), "relative legacy worktree");
        let evidence = path.try_exists()?.then(|| registered(path)).transpose()?;
        if let Some(b) = &evidence {
            ensure!(
                candidates.is_empty() || candidates.contains(b),
                "conflicting worktree repository"
            );
        }
        resolved.push(evidence);
    }
    if candidates.is_empty() {
        for b in resolved.iter().flatten() {
            if !candidates.contains(b) {
                candidates.push(b.clone());
            }
        }
    }
    for binding in &candidates {
        ensure!(
            binding.common_dir.is_absolute() && binding.main_root.is_absolute(),
            "invalid checkout evidence"
        );
    }
    for ((id, _, json, pr), evidence) in rows.into_iter().zip(resolved) {
        let binding = evidence
            .as_ref()
            .or(match candidates.as_slice() {
                [one] => Some(one),
                _ => None,
            })
            .context("missing or ambiguous legacy checkout evidence")?;
        let queued = super::forge::queued_for(json.as_deref(), &pr);
        db.execute("INSERT INTO changes(id,build_id,name,repository_id,checkout_path,owns_worktree,worktree_path,branch,target_branch,head_sha,verify_sha,verify_status,pr_url,pr_number,pr_state,pr_head_sha,merge_approved_by,merge_approved_sha,merge_approved_at,merge_approval_json,landing_state)
        SELECT 'legacy:'||id,id,'default',?1,?2,1,worktree_path,branch,target_branch,head_sha,verify_sha,verify_status,pr_url,pr_number,pr_state,pr_head_sha,merge_approved_by,merge_approved_sha,merge_approved_at,merge_approval_json,CASE WHEN status IN ('merged','aborted') THEN status WHEN ?3 THEN 'queued' ELSE 'active' END FROM old_builds WHERE id=?4",params![binding.common_dir.to_str(),binding.main_root.to_str(),queued,id])?;
    }
    let unjournaled = db
        .prepare(
            "SELECT * FROM changes WHERE landing_state IN ('active','queued')
           AND build_id NOT IN (SELECT build_id FROM old_build_finalizations)",
        )?
        .query_map([], row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for c in unjournaled {
        let dest = active_parent(db, &c.repository_id, &c.target_branch)?;
        db.execute(
            "UPDATE changes SET integration_change_id=? WHERE id=?",
            params![dest, c.id],
        )?;
    }
    db.execute_batch("INSERT INTO verify_receipts(id,build_id,change_id,repository_id,commit_sha,tree_sha,clean,passed,commands_json,log_path,created_at)
    SELECT r.id,r.build_id,c.id,c.repository_id,r.commit_sha,r.tree_sha,r.clean,r.passed,r.commands_json,r.log_path,r.created_at FROM old_verify_receipts r JOIN changes c ON c.build_id=r.build_id;
    UPDATE changes SET verify_receipt_id=(SELECT verify_receipt_id FROM old_builds WHERE id=changes.build_id),
    integration_change_id=coalesce((SELECT 'legacy:'||parent_build_id FROM old_build_finalizations WHERE build_id=changes.build_id),integration_change_id);
    INSERT INTO forge_events_seen SELECT 'legacy:'||build_id,dedupe_key,seen_at FROM old_forge_events_seen;")?;
    let journal = "build_id,source,actor,merged_sha,sha_kind,pr_number,merged_by,target_branch,parent_build_id,created_at,approval_context_json,owed_intake_json,cleanup_state,cleanup_result,ticket_state,ticket_attempts,refresh_state,parent_state,parent_result,intake_state,notices_state,next_attempt_at,last_error,completed_at";
    db.execute_batch(&format!("INSERT INTO build_finalizations(change_id,parent_change_id,{journal}) SELECT 'legacy:'||build_id,'legacy:'||parent_build_id,{journal} FROM old_build_finalizations"))?;
    ensure!(!db.prepare(
        "SELECT 1 FROM old_builds o LEFT JOIN build_compat b ON b.id=o.id
         WHERE b.change_id IS NOT 'legacy:'||o.id OR b.branch IS NOT o.branch
            OR b.worktree_path IS NOT o.worktree_path OR b.target_branch IS NOT o.target_branch
            OR b.verify_receipt_id IS NOT o.verify_receipt_id OR b.merge_approval_json IS NOT o.merge_approval_json"
    )?.exists([])?,"invalid legacy change mapping");
    for t in MOVED {
        ensure!(
            db.query_row(
                &format!("SELECT (SELECT count(*) FROM {t})=(SELECT count(*) FROM old_{t})"),
                [],
                |r| r.get::<_, bool>(0)
            )?,
            "lost {t} during conversion"
        );
        db.execute_batch(&format!("DROP TABLE old_{t}"))?;
    }
    Ok(())
}

impl Change {
    pub(super) fn check_approval(
        &self,
        db: &Connection,
        approval: &super::finalize::ApprovalContext,
        actor: &str,
        head: Option<&str>,
    ) -> Result<String> {
        let head = head.context("missing approved revision")?;
        ensure!(
            !head.is_empty() && !actor.trim().is_empty(),
            "missing approval identity"
        );
        ensure!(
            approval
                .allow_active_children
                .as_ref()
                .is_none_or(|a| a.actor == actor),
            "invalid override actor"
        );
        if let Some(reason) = &approval.waived_reason {
            ensure!(
                !reason.trim().is_empty() && approval.waived_by.as_deref() == Some(actor),
                "invalid verification waiver"
            );
        } else {
            ensure!(
                approval.waived_by.is_none() && approval.receipt_id.is_some(),
                "missing verification evidence"
            );
        }
        if let Some(id) = &approval.receipt_id {
            let tree:String=db.query_row("SELECT tree_sha FROM verify_receipts WHERE id=? AND change_id=? AND build_id=? AND repository_id=? AND commit_sha=? AND clean=1 AND passed=1",params![id,self.id,self.build_id,self.repository_id,head],|r|r.get(0)).context("approval receipt does not match this change and revision")?;
            super::evidence::check(db, "receipt", id)?;
            return Ok(tree);
        }
        ensure!(
            matches!(head.len(), 40 | 64) && head.bytes().all(|c| c.is_ascii_hexdigit()),
            "invalid waived commit"
        );
        git::git_stdout(
            Path::new(&self.checkout_path),
            &["rev-parse", "--verify", &format!("{head}^{{tree}}")],
        )
    }

    pub fn check_root(&self, root: &Path) -> Result<()> {
        ensure!(
            git::common_dir(root)? == Path::new(&self.repository_id),
            "change belongs to another repository"
        );
        Ok(())
    }

    /// Callers check the repository binding before teardown. Use bounded Git
    /// so the finalizer can bound and interrupt every Git subprocess.
    pub(crate) fn check_cleanup(&self, root: &Path, opts: git::BoundedGit<'_>) -> Result<()> {
        let path = Path::new(&self.worktree_path);
        let checkout = Path::new(&self.checkout_path);
        ensure!(
            self.owns_worktree && path.is_absolute() && path != root && path != checkout,
            "protected worktree"
        );
        // A previous attempt may already have removed the worktree.
        if !path.try_exists()? {
            ensure!(!path.is_symlink(), "dangling worktree symlink");
            return Ok(());
        }
        let canonical = path.canonicalize()?;
        ensure!(
            canonical != root.canonicalize()? && canonical != checkout.canonicalize()?,
            "protected checkout"
        );
        ensure!(
            path.join(".git").is_file()
                && git::list_worktrees_bounded(root, opts)?.iter().any(|w| {
                    !w.bare
                        && !w.prunable
                        && (w.detached || w.branch.as_deref() == Some(&self.branch))
                        && w.path.canonicalize().ok().as_ref() == Some(&canonical)
                }),
            "worktree binding changed"
        );
        ensure!(
            git::bounded::common_dir_bounded(path, opts)? == Path::new(&self.repository_id),
            "worktree repository changed"
        );
        Ok(())
    }
}
impl Board {
    pub(crate) fn has_active_branch(&self, root: &Path, branch: &str) -> Result<bool> {
        let repo = git::common_dir(root)?;
        Ok(self
            .conn()
            .prepare(
                "SELECT 1 FROM changes c JOIN builds b ON b.id=c.build_id
             WHERE c.repository_id=? AND c.branch=? AND c.landing_state IN ('active','queued') AND b.status NOT IN ('merged','aborted')",
            )?
            .exists(params![
                repo.to_str().context("invalid repository path")?,
                branch
            ])?)
    }

    pub(crate) fn job_home(&self, job: &str) -> Result<std::path::PathBuf> {
        Ok(self.conn().query_row("SELECT i.home FROM specialist_jobs j JOIN instances i ON j.instance_id=i.id WHERE j.id=? AND i.home<>''",[job],|r|r.get::<_,String>(0))?.into())
    }
}

#[cfg(test)]
pub(crate) fn fixture() -> CheckoutBinding {
    CheckoutBinding {
        main_root: "/fixture".into(),
        common_dir: "/fixture/.git".into(),
    }
}
impl Board {
    /// An active branch occupant cannot replace a recorded destination.
    pub(crate) fn bound_parent(&self, change: &Change) -> Result<Option<super::Build>> {
        let active = active_parent(self.conn(), &change.repository_id, &change.target_branch)?;
        ensure!(
            active == change.integration_change_id,
            "integration destination changed"
        );
        let Some(id) = active else { return Ok(None) };
        let c = by_id(self.conn(), &id)?;
        super::coordination::no_pending(self.conn(), &c.build_id)?;
        let parent = c.project(
            self.get_build_by_slug(&c.build_id)?
                .context("missing parent")?,
        );
        Ok(Some(parent))
    }
}

pub(super) fn backfill_origins(db: &Connection) -> Result<()> {
    let mut stmt=db.prepare("SELECT c.id,c.worktree_path,b.status FROM changes c JOIN builds b ON b.id=c.build_id LEFT JOIN change_origins o ON o.change_id=c.id WHERE o.change_id IS NULL")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let path = std::path::PathBuf::from(row.get::<_, String>(1)?);
        let physical = match destination(&path) {
            Ok(p) => p,
            Err(_) if matches!(row.get::<_, String>(2)?.as_str(), "merged" | "aborted") => path,
            Err(e) => return Err(e),
        };
        db.execute(
            "INSERT INTO change_origins(change_id,physical_path) VALUES(?,?)",
            params![row.get::<_, String>(0)?, physical.to_str()],
        )?;
    }
    Ok(())
}
pub(super) fn validate_checkout(c: &NewChange<'_>) -> Result<()> {
    ensure!(
        CheckoutBinding::new(&c.checkout.main_root)? == *c.checkout,
        "invalid checkout binding"
    );
    if c.worktree_path.try_exists()? {
        ensure!(
            registered(c.worktree_path)? == *c.checkout,
            "wrong worktree repository"
        );
    }
    Ok(())
}
pub(super) fn free(db: &Connection, repo: &str, branch: &str, physical: &Path) -> Result<()> {
    ensure!(!db.prepare("SELECT 1 FROM change_intents WHERE physical_path=?1 OR (repository_id=?2 AND branch=?3)
 UNION ALL SELECT 1 FROM changes c LEFT JOIN builds b ON b.id=c.build_id LEFT JOIN change_origins o ON o.change_id=c.id
 LEFT JOIN build_finalizations f ON f.change_id=c.id
 WHERE (o.physical_path=?1 OR c.worktree_path=?1 OR (c.repository_id=?2 AND c.branch=?3))
 AND (b.id IS NULL OR b.status NOT IN ('aborted','merged') OR EXISTS(SELECT 1 FROM build_terminals t WHERE t.build_id=c.build_id AND t.completed_at IS NULL) OR (f.change_id IS NOT NULL AND f.completed_at IS NULL))")?.exists(params![physical.to_str(),repo,branch])?,"change path or branch already taken");
    Ok(())
}
pub(crate) fn check_start(db: &Connection, repo: &str, branch: &str, path: &Path) -> Result<()> {
    ensure!(
        !db.prepare(
            "SELECT 1 FROM start_intents WHERE worktree_path=? OR (repository_id=? AND branch=?)"
        )?
        .exists(params![path.to_str(), repo, branch])?,
        "change reserved by pending start"
    );
    Ok(())
}
pub(crate) fn available(tx: &Connection, build: &str) -> Result<()> {
    // Job admission and lease acquisition both serialize on this immediate transaction.
    let available = tx.prepare(
            "SELECT 1 FROM builds b WHERE id=? AND status NOT IN ('merged','aborted')
             AND NOT EXISTS (SELECT 1 FROM changes WHERE build_id=b.id AND landing_state='queued')
             AND NOT EXISTS (SELECT 1 FROM turn_runs WHERE build_id=b.id AND ended_at IS NULL AND reconcile_hold IS NOT NULL)
             AND NOT EXISTS (
                 SELECT 1 FROM changes child JOIN changes parent ON child.integration_change_id=parent.id
                 JOIN build_finalizations f ON f.change_id=child.id
                 WHERE parent.build_id=b.id AND f.completed_at IS NULL)
             AND NOT EXISTS (
                 SELECT 1 FROM specialist_jobs j LEFT JOIN turn_runs t ON j.turn_id=t.id
                 WHERE j.build_id=b.id AND j.write_access
                   AND (j.status IN ('queued','running') OR t.reconcile_hold IS NOT NULL))
             AND NOT EXISTS (
                 SELECT 1 FROM leases WHERE (expires_at>? OR holder LIKE 'orphan-hold:%') AND
                   (holder='merge:'||b.slug OR instr(holder,'landing:'||b.id||':')=1 OR resource IN ('worktree-write:'||b.slug,'finalize:'||b.slug)))"
        )?.exists(params![build,now_rfc3339()])?;
    ensure!(available, "finished build or active writer/landing");

    Ok(())
}
impl Board {
    pub(crate) fn change_lock(&self, slug: &str) -> Result<Option<WorktreeLock>> {
        let Some(root) = super::read_identity(self.conn())?.and_then(|i| i.legacy) else {
            return Ok(None);
        };
        for _ in 0..10 {
            if let Some(lock) = WorktreeLock::try_acquire(&root, slug)? {
                return Ok(Some(lock));
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        anyhow::bail!("worktree busy")
    }
}

pub(crate) fn by_id(db: &Connection, id: &str) -> Result<Change> {
    Ok(db.query_row("SELECT * FROM changes WHERE id=?", [id], row)?)
}
pub(crate) fn check_target(db: &Connection, repo: &str, target: &str) -> Result<()> {
    ensure!(
        !db.prepare(
            "SELECT 1 FROM changes c JOIN terminal_cleanup t ON t.change_id=c.id
      WHERE c.repository_id=?1 AND c.branch=?2 AND t.state='pending'
             UNION ALL SELECT 1 FROM changes c JOIN build_finalizations f ON f.change_id=c.id
             WHERE c.repository_id=?1 AND c.branch=?2 AND f.cleanup_state='pending'"
        )?
        .exists(params![repo, target])?,
        "integration target pending cleanup"
    );
    ensure!(
        !db.prepare("SELECT 1 FROM leases WHERE resource=? AND expires_at>?")?
            .exists(params![source_fence(repo, target), now_rfc3339()])?,
        "integration target is landing"
    );
    Ok(())
}
pub(crate) fn source_fence(repo: &str, branch: &str) -> String {
    format!("landing-source:{}:{repo}:{branch}", repo.len())
}
impl Change {
    pub(crate) fn project(&self, mut b: super::Build) -> super::Build {
        debug_assert_eq!(b.id, self.build_id);
        b.repository_id = Some(self.repository_id.clone());
        b.branch = Some(self.branch.clone());
        b.target_branch = Some(self.target_branch.clone());
        b.worktree_path = Some(self.worktree_path.clone());
        b.verify_status = Some(self.verify_status.clone());
        b.head_sha = self.head_sha.clone();
        b.verify_sha = self.verify_sha.clone();
        b.verify_receipt_id = self.verify_receipt_id.clone();
        b.pr_url = self.pr_url.clone();
        b.pr_number = self.pr_number;
        b.pr_state = self.pr_state.clone();
        b.pr_head_sha = self.pr_head_sha.clone();
        b.merge_approved_by = self.merge_approved_by.clone();
        b.merge_approved_at = self.merge_approved_at.clone();
        b.merge_approved_sha = self.merge_approved_sha.clone();
        b
    }
    pub(crate) fn target_lease(&self, db: &Connection) -> Result<String> {
        Ok(
            if super::read_identity(db)?
                .is_some_and(|i| i.profile.is_some() || i.checkouts.len() > 1)
            {
                format!(
                    "target:{}:{}:{}",
                    self.repository_id.len(),
                    self.repository_id,
                    self.target_branch
                )
            } else {
                format!("merge:{}", self.target_branch)
            },
        )
    }
    pub(crate) fn consumers(&self, db: &Connection) -> Result<Vec<String>> {
        Ok(db
            .prepare(
                "SELECT CASE WHEN b.change_count=1 THEN b.slug ELSE b.slug||'/'||c.name END
             FROM changes c JOIN build_compat b ON b.id=c.build_id
             WHERE c.repository_id=? AND c.target_branch=? AND c.id<>?
               AND c.landing_state IN ('active','queued') AND b.status NOT IN ('merged','aborted')
             ORDER BY b.slug,c.name",
            )?
            .query_map(params![self.repository_id, self.branch, self.id], |r| {
                r.get(0)
            })?
            .collect::<rusqlite::Result<_>>()?)
    }
    /// External completion records history even after a parent settles. Never
    /// redirect a landing to a new occupant of the same branch.
    pub(crate) fn check_destination(&self, db: &Connection, observed: bool) -> Result<()> {
        let live = active_parent(db, &self.repository_id, &self.target_branch)?;
        if live == self.integration_change_id {
            return Ok(());
        }
        if observed
            && live.is_none()
            && let Some(id) = &self.integration_change_id
        {
            let historical=db.prepare(
                "SELECT 1 FROM changes c JOIN builds b ON b.id=c.build_id
                 WHERE c.id=? AND c.repository_id=? AND c.branch=? AND c.id<>?
                   AND (c.landing_state IN ('merged','aborted') OR b.status IN ('merged','aborted'))")?
                .exists(params![id,self.repository_id,self.target_branch,self.id])?;
            if historical {
                return Ok(());
            }
        }
        anyhow::bail!("integration destination changed")
    }
    pub(super) fn same_binding(&self, c: &Change) -> bool {
        c.id == self.id
            && c.build_id == self.build_id
            && c.repository_id == self.repository_id
            && c.name == self.name
            && c.checkout_path == self.checkout_path
            && c.integration_change_id == self.integration_change_id
            && c.worktree_path == self.worktree_path
            && c.owns_worktree == self.owns_worktree
            && c.branch == self.branch
            && c.target_branch == self.target_branch
    }
    pub(crate) fn current(&self, db: &Connection) -> Result<Change> {
        let c = by_id(db, &self.id)?;
        ensure!(
            self.same_binding(&c)
                && c.landing_state == self.landing_state
                && c.pr_number == self.pr_number
                && c.pr_url == self.pr_url
                && c.pr_head_sha == self.pr_head_sha,
            "change or PR binding changed"
        );
        Ok(c)
    }
}

/// An independent connection keeps release possible on every early return.
pub(crate) struct LandingLease {
    board: Board,
    resource: String,
    holder: String,
}
impl LandingLease {
    pub(crate) fn take(
        board: &Board,
        resource: String,
        holder: &str,
        ttl: i64,
    ) -> Result<Option<Self>> {
        let mut db = Board::open(board.path())?;
        if !db.acquire_lease(&resource, holder, ttl)? {
            return Ok(None);
        }
        Ok(Some(Self {
            board: db,
            resource,
            holder: holder.into(),
        }))
    }
}
impl Drop for LandingLease {
    fn drop(&mut self) {
        let _ = self.board.release_lease(&self.resource, Some(&self.holder));
    }
}

impl Change {
    pub(crate) fn validate_pr(&self, p: &ab_forge_protocol::WirePullRequest) -> Result<()> {
        ensure!(
            self.pr_number
                .is_none_or(|n| u64::try_from(n) == Ok(p.number))
                && self.pr_url.as_ref().is_none_or(|s| s == &p.url)
                && p.head_branch == self.branch
                && p.base_branch == self.target_branch
                && !p.head_sha.is_empty(),
            "PR identity, branches or revision mismatch"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::functions::FunctionFlags;
    const OLD: &str = include_str!("../../tests/fixtures/board_schema_pre_hooks.sql");

    fn snapshot(db: &Connection) -> Result<Vec<String>> {
        let mut result = Vec::new();
        for sql in [
            "SELECT * FROM sqlite_schema ORDER BY name",
            "PRAGMA table_info(builds)",
            "SELECT * FROM builds",
            "SELECT * FROM verify_receipts",
            "SELECT * FROM build_finalizations",
            "SELECT * FROM messages",
        ] {
            let mut stmt = db.prepare(sql)?;
            let n = stmt.column_count();
            for r in stmt.query_map([], |r| {
                (0..n)
                    .map(|i| r.get::<_, rusqlite::types::Value>(i))
                    .collect::<rusqlite::Result<Vec<_>>>()
            })? {
                result.push(format!("{:?}", r?));
            }
        }
        Ok(result)
    }

    #[test]
    fn stopped_upgrade_preserves_evidence_and_fences_old_connections() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("old.db");
        let old = Connection::open(&path)?;
        old.execute_batch(OLD)?;
        old.execute_batch(r#"INSERT INTO verify_receipts VALUES
        ('pass','bld_seed','abc','tree',1,1,'[]','pass.log','1'),
        ('dirty','bld_seed','abc','tree',0,1,'[]','dirty.log','2'),
        ('fail','bld_seed','abc','tree',1,0,'[]','failed.log','3');
        UPDATE builds SET verify_receipt_id='fail',verify_status='failed',verify_sha='abc',head_sha='abc',pr_number=17,
          merge_approval_json='{"receipt_id":"pass","queued_pr":{"number":17}}';
        INSERT INTO forge_events_seen VALUES('review','bld_seed','1');
        INSERT INTO builds(id,slug,target_branch,branch,worktree_path,status,stage,turns_budget,created_at,updated_at)
         VALUES('child','child','ab/seed','ab/child','/deleted/child','merged','merged',8,'a','b'),
         ('done','done','main','ab/done','/deleted/done','merged','merged',8,'a','b'),
         ('gone','gone','main','ab/gone','/deleted/gone','aborted','cancelled',8,'a','b');
        INSERT INTO build_finalizations(build_id,source,actor,sha_kind,target_branch,parent_build_id,created_at,cleanup_state,cleanup_result,ticket_attempts,next_attempt_at)
         VALUES('child','local_merge','director','local_merge_commit','ab/seed','bld_seed','a','done','removed',2,'2099');
        INSERT INTO specialist_jobs(id,build_id,role,prompt,write_access,status,created_at,turn_id)
         VALUES('writer','bld_seed','coder','go',1,'running','a','turn');
        INSERT INTO turn_runs(id,actor,build_id,runner,started_at,reconcile_hold) VALUES('turn','coder:seed','bld_seed','codex','a','unverified');
        INSERT INTO leases VALUES('worktree-write:seed','writer','2099-01-01','a');"#)?;
        let before = snapshot(&old)?;
        assert!(Board::open_and_init(&path).is_err());
        let other = CheckoutBinding {
            main_root: "/other".into(),
            common_dir: "/other/.git".into(),
        };
        assert!(Board::open_with_checkouts(&path, false, &[fixture(), other]).is_err());
        assert_eq!(before, snapshot(&old)?);
        // Fail during backfill, after copying the four rebuilt tables.
        old.execute("UPDATE turn_runs SET build_id='child'", [])?;
        let broken = snapshot(&old)?;
        let mut failed = Board::open(&path)?;
        assert!(failed.migrate_as(false, &[fixture()]).is_err());
        assert!(
            failed
                .conn()
                .query_row("PRAGMA foreign_keys", [], |r| r.get::<_, bool>(0))?
        );
        assert_eq!(broken, snapshot(&old)?);
        old.execute("UPDATE turn_runs SET build_id='bld_seed'", [])?;
        let v1 = Connection::open(&path)?;
        let v2 = Connection::open(&path)?;
        for db in [&v1, &v2] {
            db.create_scalar_function(
                "ab_instance_writer",
                0,
                FunctionFlags::SQLITE_INNOCUOUS,
                |_| Ok(1),
            )?;
        }
        v2.create_scalar_function(
            "ab_project_lead_writer_v2",
            0,
            FunctionFlags::SQLITE_INNOCUOUS,
            |_| Ok(1),
        )?;
        for _ in 0..2 {
            let board = Board::open_with_checkouts(&path, false, &[fixture()])?;
            let c = board.single_change("bld_seed")?;
            assert_eq!(c.id, "legacy:bld_seed");
            assert_eq!(c.landing_state, "queued");
            assert_eq!(c.verify_receipt_id.as_deref(), Some("fail"));
            assert_eq!(
                board
                    .latest_clean_passing_receipt("bld_seed", "abc", "tree")?
                    .unwrap()
                    .id,
                "pass"
            );
            assert_eq!(board.get_receipt("dirty")?.unwrap().log_path, "dirty.log");
            assert_eq!(board.list_verify_receipts("bld_seed", 10)?.len(), 3);
            assert!(board.forge_event_seen(&c.id, "review")?);
            assert_eq!(board.single_change("gone")?.landing_state, "aborted");
            assert_eq!(
                board
                    .get_active_lease("worktree-write:seed")?
                    .unwrap()
                    .holder,
                "writer"
            );
            assert!(board.get_build_finalization("done")?.is_none());
            let j = board.get_build_finalization("child")?.unwrap();
            assert_eq!(j.parent_change_id.as_deref(), Some("legacy:bld_seed"));
            assert_eq!(j.cleanup_result.as_deref(), Some("removed"));
            assert_eq!(j.ticket_attempts, 2);
            assert_eq!(j.next_attempt_at.as_deref(), Some("2099"));
            assert_eq!(board.latest_event_id()?, 0);
        }
        for db in [&old, &v1, &v2] {
            assert!(db.prepare("SELECT * FROM messages")?.exists([])?);
            assert!(
                db.execute("DELETE FROM leases", [])
                    .unwrap_err()
                    .to_string()
                    .contains("ab_change_writer_v6")
            );
        }
        // Frozen downgrade DDL common to the pre-instance and v2 migrations.
        for db in [&old, &v2] {
            let before = snapshot(db)?;
            let failure=db.execute_batch("BEGIN IMMEDIATE;
              DROP TRIGGER IF EXISTS trg_board_events_messages_v1;
              DROP TRIGGER IF EXISTS trg_board_events_builds_insert_v1;
              DROP TRIGGER IF EXISTS trg_board_events_builds_update_v1;
              ALTER TABLE builds ADD COLUMN pr_url TEXT;
              ALTER TABLE builds ADD COLUMN pr_number INTEGER;
              ALTER TABLE builds ADD COLUMN pr_state TEXT CHECK (pr_state IS NULL OR pr_state IN ('draft','open','merged','closed'));
              ALTER TABLE builds ADD COLUMN pr_head_sha TEXT;
              ALTER TABLE builds ADD COLUMN merge_approval_json TEXT;
              CREATE INDEX IF NOT EXISTS idx_forge_events_seen_build ON forge_events_seen(build_id);").unwrap_err();
            assert!(
                failure.to_string().contains("no such column: build_id"),
                "{failure}"
            );
            db.execute_batch("ROLLBACK")?;
            assert_eq!(before, snapshot(db)?);
        }
        let mut board = Board::open_and_init(&path)?;
        board.update_build_fields("seed", None, Some("review"), None, None, None)?;
        board.post_message("general", None, "user", "still works", &[])?;
        assert_eq!(board.latest_event_id()?, 2);
        Ok(())
    }
}
