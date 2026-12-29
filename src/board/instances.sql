CREATE TRIGGER IF NOT EXISTS instance_build AFTER INSERT ON builds BEGIN
 INSERT INTO instances(id,kind,role,address,home,lifecycle,build_id)
 VALUES('lead:'||NEW.slug,'lead','lead','lead:'||NEW.slug,'',
 CASE WHEN NEW.status IN ('merged','aborted') THEN 'retired' ELSE 'active' END,NEW.id);
 UPDATE builds SET lead_instance_id='lead:'||NEW.slug WHERE id=NEW.id;
END;
CREATE TRIGGER IF NOT EXISTS instance_finish AFTER UPDATE OF status ON builds
WHEN NEW.status IN ('merged','aborted') BEGIN
 UPDATE instances SET lifecycle='retired' WHERE build_id=NEW.id;
END;
CREATE TRIGGER IF NOT EXISTS instance_archive AFTER UPDATE OF archived_at ON channels
WHEN NEW.kind='dm' AND NEW.archived_at IS NOT NULL BEGIN
 UPDATE instances SET lifecycle='retired' WHERE id=NEW.peer_instance_id AND kind='chat';
END;
CREATE TRIGGER IF NOT EXISTS instance_cancel AFTER UPDATE OF lifecycle ON instances
WHEN NEW.lifecycle='retired' AND NEW.kind!='chat' BEGIN
 UPDATE wakes SET status='done', processed_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')
 WHERE target_instance_id=NEW.id AND status='pending';
 UPDATE timers SET status='cancelled' WHERE target_instance_id=NEW.id AND status='pending';
END;
CREATE TRIGGER IF NOT EXISTS instance_job AFTER INSERT ON specialist_jobs BEGIN
 INSERT INTO instances(id,kind,role,address,home,lifecycle,build_id,assignment_id)
 SELECT NEW.role||':'||NEW.id,'specialist',NEW.role,NEW.role||':'||NEW.id,NULLIF(coalesce(b.worktree_path,i.home),''),
 'active',b.id,NEW.id FROM build_compat b JOIN instances i ON i.id=b.lead_instance_id WHERE b.id=NEW.build_id AND NEW.retry_of_job_id IS NULL;
 UPDATE specialist_jobs SET instance_id=CASE WHEN NEW.retry_of_job_id IS NULL
 THEN NEW.role||':'||NEW.id ELSE (SELECT instance_id FROM specialist_jobs
 WHERE id=NEW.retry_of_job_id AND role=NEW.role AND build_id=NEW.build_id) END WHERE id=NEW.id;
 SELECT RAISE(ABORT,'invalid instance retry lineage') WHERE
 (SELECT instance_id FROM specialist_jobs WHERE id=NEW.id) IS NULL;
 SELECT RAISE(ABORT,'writer requires exactly one matching change') WHERE NEW.write_access AND NOT EXISTS(
 SELECT 1 FROM specialist_jobs j JOIN instances i ON i.id=j.instance_id JOIN build_compat b ON b.id=j.build_id
 WHERE j.id=NEW.id AND i.home=b.worktree_path);
END;
CREATE TRIGGER IF NOT EXISTS instance_job_turn AFTER UPDATE OF turn_id ON specialist_jobs
WHEN NEW.turn_id IS NOT NULL BEGIN
 UPDATE turn_runs SET instance_id=NEW.instance_id WHERE id=NEW.turn_id;
END;
DROP TRIGGER IF EXISTS instance_chat;
-- Home and ownership are part of session identity. Legacy checkout homes
-- are filled once at trusted config sync. Later rebinding requires a new ID.
DROP TRIGGER IF EXISTS instance_binding;
CREATE TRIGGER instance_binding BEFORE UPDATE ON instances
WHEN OLD.id!=NEW.id OR OLD.role!=NEW.role OR OLD.kind!=NEW.kind
 OR (NEW.build_id IS NOT NULL AND OLD.build_id IS NOT NEW.build_id)
 OR (OLD.home!='' AND OLD.home!=NEW.home) OR OLD.assignment_id IS NOT NEW.assignment_id
BEGIN
 SELECT RAISE(ABORT,'cannot rebind an instance');
END;
CREATE TRIGGER IF NOT EXISTS instance_no_redirect BEFORE UPDATE ON instance_names BEGIN
 SELECT RAISE(ABORT,'instance name is reserved');
END;
CREATE TRIGGER IF NOT EXISTS instance_no_reuse BEFORE DELETE ON instance_names BEGIN
 SELECT RAISE(ABORT,'instance name is reserved');
END;

CREATE INDEX IF NOT EXISTS builds_owner ON builds(project_lead_instance_id);
CREATE INDEX IF NOT EXISTS messages_destination ON messages(destination_instance_id,channel_id,id);
CREATE INDEX IF NOT EXISTS wakes_delivery ON wakes(message_id,target_instance_id);
CREATE TRIGGER IF NOT EXISTS owner_insert BEFORE INSERT ON builds
WHEN NOT EXISTS(SELECT 1 FROM instances WHERE id=NEW.project_lead_instance_id
 AND kind='director' AND is_default AND lifecycle='active') BEGIN
 SELECT RAISE(ABORT,'missing or inactive Project Lead');
END;
CREATE TRIGGER IF NOT EXISTS owner_update BEFORE UPDATE ON builds
WHEN NEW.project_lead_instance_id IS NULL OR NEW.project_lead_instance_id IS NOT OLD.project_lead_instance_id BEGIN
 SELECT RAISE(ABORT,'immutable Project Lead');
END;
