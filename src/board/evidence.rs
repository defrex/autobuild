//! Authenticate immutable facts, separately from mutable pointers and diagnostic logs.
use anyhow::{Context, Result, ensure};
use ring::{
    hmac,
    rand::{SecureRandom, SystemRandom},
};
use rusqlite::{Connection, params};
use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::Path,
};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

fn key(db: &Connection, create: bool) -> Result<hmac::Key> {
    let path =
        Path::new(db.path().context("file-backed Board required")?).with_file_name("evidence.key");
    if create && !path.try_exists()? {
        let mut bytes = [0; 32];
        SystemRandom::new()
            .fill(&mut bytes)
            .map_err(|_| anyhow::anyhow!("random key generation failed"))?;
        let mut tmp = tempfile::NamedTempFile::new_in(path.parent().context("missing state")?)?;
        tmp.write_all(&bytes)?;
        tmp.as_file().sync_all()?;
        fs::hard_link(tmp.path(), &path)?;
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    #[cfg(not(unix))]
    ensure!(
        path.symlink_metadata()?.is_file(),
        "invalid Board evidence key"
    );
    let mut file = options
        .open(path)
        .context("Board evidence key unavailable")?;
    let meta = file.metadata()?;
    #[cfg(unix)]
    ensure!(
        meta.permissions().mode() & 0o077 == 0,
        "insecure Board evidence key permissions"
    );
    ensure!(
        meta.is_file() && meta.len() == 32,
        "invalid Board evidence key"
    );
    let mut bytes = [0; 32];
    file.read_exact(&mut bytes)?;
    Ok(hmac::Key::new(hmac::HMAC_SHA256, &bytes))
}

pub(crate) fn ready(db: &Connection) -> Result<()> {
    key(db, false).map(drop)
}

fn payload(
    db: &Connection,
    kind: &str,
    id: &str,
    version: i64,
    tree: Option<&str>,
) -> Result<Vec<u8>> {
    let sql = match kind {
        "receipt" => {
            "SELECT json_array(id,build_id,change_id,repository_id,commit_sha,tree_sha,clean,passed,commands_json,log_path,created_at) FROM verify_receipts WHERE id=?"
        }
        "queue" => {
            "SELECT json_array(id,build_id,repository_id,branch,target_branch,merge_approved_by,merge_approved_sha,merge_approved_at,merge_approval_json) FROM changes WHERE id=?"
        }
        "journal" if version == 2 => {
            "SELECT json_array(c.id,c.build_id,c.repository_id,c.branch,c.target_branch,c.merge_approved_by,c.merge_approved_sha,c.merge_approved_at,j.approval_context_json,j.actor,j.source,j.merged_sha,j.sha_kind,j.pr_number,j.created_at,j.target_branch,j.parent_change_id,j.parent_build_id,c.pr_url,c.pr_number) FROM changes c JOIN build_finalizations j ON j.change_id=c.id AND j.build_id=c.build_id WHERE c.id=?"
        }
        "journal" => {
            "SELECT json_array(c.id,c.build_id,c.repository_id,c.branch,c.target_branch,c.merge_approved_by,c.merge_approved_sha,c.merge_approved_at,j.approval_context_json,j.actor,j.source,j.merged_sha,j.sha_kind,j.pr_number,j.created_at,j.target_branch) FROM changes c JOIN build_finalizations j ON j.change_id=c.id AND j.build_id=c.build_id WHERE c.id=?"
        }
        _ => anyhow::bail!("unknown evidence kind"),
    };
    let data: String = db.query_row(sql, [id], |r| r.get(0))?;
    Ok(serde_json::to_vec(&(
        "autobuild",
        kind,
        version,
        tree,
        data,
    ))?)
}

fn sign(db: &Connection, kind: &str, id: &str, version: i64, tree: Option<&str>) -> Result<()> {
    let tag = hmac::sign(&key(db, false)?, &payload(db, kind, id, version, tree)?);
    db.execute("INSERT INTO evidence VALUES(?,?,?,?,?) ON CONFLICT(kind,subject) DO UPDATE SET version=excluded.version,tree_sha=excluded.tree_sha,tag=excluded.tag",params![kind,id,version,tree,tag.as_ref()])?;
    Ok(())
}
pub(super) fn seal(db: &Connection, kind: &str, id: &str, tree: Option<&str>) -> Result<()> {
    sign(db, kind, id, if kind == "journal" { 2 } else { 1 }, tree)
}
pub(super) fn check(db: &Connection, kind: &str, id: &str) -> Result<Option<String>> {
    Ok(checked_version(db, kind, id)?.1)
}

pub(super) fn checked_version(
    db: &Connection,
    kind: &str,
    id: &str,
) -> Result<(i64, Option<String>)> {
    let (version, tree, tag): (i64, Option<String>, Vec<u8>) = db
        .query_row(
            "SELECT version,tree_sha,tag FROM evidence WHERE kind=? AND subject=?",
            [kind, id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .context("missing evidence signature")?;
    ensure!(
        matches!(version, 0 | 1) || (version == 2 && kind == "journal"),
        "unknown evidence version"
    );
    hmac::verify(
        &key(db, false)?,
        &payload(db, kind, id, version, tree.as_deref())?,
        &tag,
    )
    .map_err(|_| anyhow::anyhow!("invalid {kind} signature"))?;
    Ok((version, tree))
}

pub(super) fn initialize(db: &Connection) -> Result<()> {
    let mut paths = db.prepare("SELECT id,worktree_path FROM changes")?;
    for row in paths.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (id, path) = row?;
        super::changes::pin_change(db, &id, &path)?;
    }
    ensure!(!db.prepare("SELECT 1 FROM verify_receipts r LEFT JOIN changes c ON c.id=r.change_id AND c.build_id=r.build_id AND c.repository_id=r.repository_id WHERE c.id IS NULL OR NOT json_valid(r.commands_json) OR r.clean NOT IN (0,1) OR r.passed NOT IN (0,1)
        UNION ALL SELECT 1 FROM changes c WHERE c.verify_receipt_id IS NOT NULL AND NOT EXISTS(SELECT 1 FROM verify_receipts r WHERE r.id=c.verify_receipt_id AND r.change_id=c.id)")?.exists([])?,"invalid legacy receipt ownership or payload");
    key(db, true)?;
    for (kind, sql) in [
        ("receipt", "SELECT id,NULL FROM verify_receipts"),
        (
            "queue",
            "SELECT id,merge_approval_json FROM changes WHERE landing_state='queued' AND merge_approval_json IS NOT NULL",
        ),
        (
            "journal",
            "SELECT change_id,approval_context_json FROM build_finalizations",
        ),
    ] {
        let mut stmt = db.prepare(sql)?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let raw: Option<String> = row.get(1)?;
            let mut tree = None;
            if let Some(raw) = raw {
                let a: super::finalize::ApprovalContext = serde_json::from_str(&raw)?;
                if let Some(receipt) = a.receipt_id {
                    // v4 could retain an older queued SHA after a later merge.
                    // Preserve the journal as history without binding a mismatched tree.
                    tree = db.query_row(
                        "SELECT CASE WHEN c.merge_approved_sha IS NULL OR c.merge_approved_sha=r.commit_sha
                                     THEN r.tree_sha END
                         FROM verify_receipts r JOIN changes c ON c.id=r.change_id
                           AND c.build_id=r.build_id AND c.repository_id=r.repository_id
                         WHERE r.id=? AND c.id=? AND r.clean=1 AND r.passed=1",
                        [&receipt, &id],
                        |r| r.get::<_, Option<String>>(0),
                    )?;
                    ensure!(
                        kind == "journal" || tree.is_some(),
                        "legacy queue receipt revision mismatch"
                    );
                }
            }
            sign(db, kind, &id, 0, tree.as_deref())?;
        }
    }
    Ok(())
}

/// Fixture clock normalization backdates signed timestamps. Authenticate the
/// fixture before changing any dates and preserve the original signing version.
pub(crate) fn normalize_fixture_dates(
    db: &rusqlite::Transaction<'_>,
    normalize: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let records = db
        .prepare("SELECT kind,subject,version FROM evidence")?
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut facts = Vec::new();
    for (kind, id, v) in records {
        let tree = check(db, &kind, &id)?;
        facts.push((kind, id, v, tree));
    }
    normalize()?;
    for (kind, id, v, tree) in facts {
        sign(db, &kind, &id, v, tree.as_deref())?;
    }
    Ok(())
}
