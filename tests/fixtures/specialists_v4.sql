-- Revert the job schema to v4 and install both
-- original v4 job triggers (9485c066) before the Board upgrade runs.
DROP TRIGGER instance_job; DROP TRIGGER instance_job_turn; DROP TRIGGER instance_job_fixed;
DROP TRIGGER specialist_migration_fence;
DROP TABLE specialist_targets;
DELETE FROM instance_home_pins WHERE instance_id LIKE 'tester:%';
ALTER TABLE specialist_jobs DROP COLUMN change_id;
ALTER TABLE specialist_jobs DROP COLUMN launch_home;
DROP INDEX wake_specialist; ALTER TABLE wakes DROP COLUMN specialist_job_id;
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
