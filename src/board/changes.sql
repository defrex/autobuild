CREATE TABLE IF NOT EXISTS changes (
    id TEXT PRIMARY KEY NOT NULL CHECK (trim(id)<>''),
    build_id TEXT NOT NULL REFERENCES builds(id) ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED,
    name TEXT NOT NULL CHECK (name=trim(name,char(9,10,11,12,13,32)) AND length(name)>0),
    repository_id TEXT NOT NULL CHECK (trim(repository_id)<>''),
    checkout_path TEXT NOT NULL CHECK (trim(checkout_path)<>''),
    worktree_path TEXT NOT NULL CHECK (trim(worktree_path)<>''),
    owns_worktree INTEGER NOT NULL CHECK (owns_worktree IN (0,1)),
    branch TEXT NOT NULL CHECK (trim(branch)<>''),
    target_branch TEXT NOT NULL CHECK (trim(target_branch)<>''),
    integration_change_id TEXT REFERENCES changes(id),
    head_sha TEXT,
    verify_receipt_id TEXT,
    verify_sha TEXT,
    verify_status TEXT NOT NULL DEFAULT 'none' CHECK (verify_status IN ('none','passed','failed','dirty')),
    pr_url TEXT,
    pr_number INTEGER,
    pr_state TEXT CHECK (pr_state IN ('draft','open','merged','closed')),
    pr_head_sha TEXT,
    merge_approved_by TEXT,
    merge_approved_sha TEXT,
    merge_approved_at TEXT,
    merge_approval_json TEXT,
    landing_state TEXT NOT NULL DEFAULT 'active' CHECK (landing_state IN ('active','queued','merged','aborted')),
    UNIQUE(build_id,name),
    UNIQUE(id,build_id),
    UNIQUE(id,build_id,repository_id)
);
CREATE INDEX IF NOT EXISTS changes_branch ON changes(repository_id,branch);
CREATE INDEX IF NOT EXISTS changes_target ON changes(repository_id,target_branch);
CREATE INDEX IF NOT EXISTS changes_pr ON changes(repository_id,pr_number);

CREATE VIEW IF NOT EXISTS build_compat AS
SELECT b.*, (SELECT count(*) FROM changes WHERE build_id=b.id) AS change_count,
 c.id AS change_id,c.repository_id,c.checkout_path,c.worktree_path,c.owns_worktree,
 c.branch,c.target_branch,c.integration_change_id,c.head_sha,c.verify_receipt_id,c.verify_sha,
 c.verify_status,c.pr_url,c.pr_number,c.pr_state,c.pr_head_sha,c.merge_approved_by,
 c.merge_approved_sha,c.merge_approved_at,c.merge_approval_json,c.landing_state
FROM builds b LEFT JOIN changes c ON c.build_id=b.id
 AND NOT EXISTS(SELECT 1 FROM changes other WHERE other.build_id=b.id AND other.id<>c.id);

CREATE TRIGGER IF NOT EXISTS change_identity BEFORE UPDATE OF id,build_id,name,repository_id,
 checkout_path,owns_worktree,branch,target_branch ON changes
BEGIN SELECT RAISE(ABORT,'immutable change binding'); END;
CREATE TRIGGER IF NOT EXISTS receipt_replacement BEFORE INSERT ON verify_receipts
WHEN EXISTS(SELECT 1 FROM verify_receipts WHERE id=NEW.id)
BEGIN SELECT RAISE(ABORT,'immutable receipt identity'); END;
CREATE TRIGGER IF NOT EXISTS receipt_binding BEFORE UPDATE OF id,change_id,build_id,repository_id ON verify_receipts
BEGIN SELECT RAISE(ABORT,'immutable receipt binding'); END;
CREATE TRIGGER IF NOT EXISTS receipt_delete BEFORE DELETE ON verify_receipts
WHEN EXISTS(SELECT 1 FROM changes WHERE verify_receipt_id=OLD.id)
BEGIN SELECT RAISE(ABORT,'current receipt'); END;
CREATE TRIGGER IF NOT EXISTS journal_binding BEFORE UPDATE OF change_id,build_id,parent_change_id,parent_build_id,target_branch ON build_finalizations
BEGIN SELECT RAISE(ABORT,'immutable journal binding'); END;
CREATE TRIGGER IF NOT EXISTS journal_lineage BEFORE INSERT ON build_finalizations
WHEN NOT EXISTS(SELECT 1 FROM changes c WHERE c.id=NEW.change_id AND c.build_id=NEW.build_id
 AND c.target_branch=NEW.target_branch AND c.integration_change_id IS NEW.parent_change_id)
BEGIN SELECT RAISE(ABORT,'invalid journal lineage'); END;
-- Integration destinations must be distinct changes, including within one Build.
DROP TRIGGER IF EXISTS change_check_INSERT;
DROP TRIGGER IF EXISTS change_check_UPDATE;
CREATE TRIGGER IF NOT EXISTS change_check_v2_INSERT BEFORE INSERT ON changes BEGIN
 SELECT RAISE(ABORT,'invalid receipt owner') WHERE NEW.verify_receipt_id IS NOT NULL
 AND NOT EXISTS(SELECT 1 FROM verify_receipts WHERE id=NEW.verify_receipt_id AND change_id=NEW.id
 AND build_id=NEW.build_id AND repository_id=NEW.repository_id);
 SELECT RAISE(ABORT,'invalid integration destination') WHERE NEW.integration_change_id IS NOT NULL
 AND NOT EXISTS(SELECT 1 FROM changes WHERE id=NEW.integration_change_id AND id<>NEW.id
 AND repository_id=NEW.repository_id AND branch=NEW.target_branch);
END;
CREATE TRIGGER IF NOT EXISTS change_check_v2_UPDATE BEFORE UPDATE ON changes BEGIN
 SELECT RAISE(ABORT,'invalid receipt owner') WHERE NEW.verify_receipt_id IS NOT NULL
 AND NOT EXISTS(SELECT 1 FROM verify_receipts WHERE id=NEW.verify_receipt_id AND change_id=NEW.id
 AND build_id=NEW.build_id AND repository_id=NEW.repository_id);
 SELECT RAISE(ABORT,'invalid integration destination') WHERE NEW.integration_change_id IS NOT NULL
 AND NOT EXISTS(SELECT 1 FROM changes WHERE id=NEW.integration_change_id AND id<>NEW.id
 AND repository_id=NEW.repository_id AND branch=NEW.target_branch);
END;

CREATE TABLE IF NOT EXISTS change_origins (
 change_id TEXT PRIMARY KEY NOT NULL REFERENCES changes(id) ON DELETE CASCADE,
 physical_path TEXT NOT NULL, base TEXT, base_sha TEXT
);
CREATE TRIGGER IF NOT EXISTS immutable_origin BEFORE UPDATE ON change_origins
BEGIN SELECT RAISE(ABORT,'immutable change origin'); END;

CREATE TABLE IF NOT EXISTS change_intents (
 attempt TEXT PRIMARY KEY NOT NULL, token TEXT UNIQUE NOT NULL,
 build_id TEXT NOT NULL REFERENCES builds(id), name TEXT NOT NULL,
 repository_id TEXT NOT NULL, branch TEXT NOT NULL,
 physical_path TEXT UNIQUE NOT NULL, request TEXT NOT NULL,
 phase TEXT NOT NULL CHECK(phase IN ('reserved','creating','created','setup_running',
 'setup_done','rolling_back','cleanup_failed')),
 start_sha TEXT, worktree_pin TEXT, error TEXT,
 UNIQUE(build_id,name), UNIQUE(repository_id,branch)
);
CREATE TABLE IF NOT EXISTS change_history (
 build_id TEXT NOT NULL, actor TEXT NOT NULL, action TEXT NOT NULL,
 detail TEXT NOT NULL, recorded_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS change_pins(
    change_id TEXT PRIMARY KEY REFERENCES changes(id) ON DELETE CASCADE,
    pin TEXT NOT NULL
);

-- Build-scoped effects never belong to an arbitrary last landing.
CREATE TABLE IF NOT EXISTS build_terminals (
 build_id TEXT PRIMARY KEY NOT NULL REFERENCES builds(id),
 outcome TEXT NOT NULL CHECK(outcome IN ('merged','aborted')),
 actor TEXT NOT NULL, summary TEXT, stats TEXT NOT NULL,
 ticket_action TEXT CHECK(ticket_action IN ('done','ready')),
 ticket_state TEXT NOT NULL CHECK(ticket_state IN ('pending','done','failed','not_applicable')), ticket_attempts INTEGER NOT NULL DEFAULT 0,
 owed_intake_json TEXT NOT NULL, intake_state TEXT NOT NULL, notices_state TEXT NOT NULL DEFAULT 'pending',
 next_attempt_at TEXT, last_error TEXT, completed_at TEXT
);
CREATE INDEX IF NOT EXISTS pending_terminals ON build_terminals(next_attempt_at) WHERE completed_at IS NULL;
CREATE TABLE IF NOT EXISTS terminal_cleanup (
 build_id TEXT NOT NULL REFERENCES build_terminals(build_id),
 change_id TEXT NOT NULL, state TEXT NOT NULL DEFAULT 'pending' CHECK(state IN ('pending','done')), result TEXT,
 PRIMARY KEY(build_id,change_id),
 FOREIGN KEY(change_id,build_id) REFERENCES changes(id,build_id)
);
