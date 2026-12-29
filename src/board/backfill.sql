INSERT INTO instances(id,kind,role,address,home,lifecycle,is_default)
 SELECT 'director','director','director','director','','active',1
 WHERE NOT EXISTS(SELECT 1 FROM instance_names WHERE name='director')
 AND NOT EXISTS(SELECT 1 FROM instances WHERE role='director' AND is_default);
INSERT INTO instances(id,kind,role,address,home,lifecycle,build_id)
 SELECT 'lead:'||slug,'lead','lead','lead:'||slug,worktree_path,
 CASE WHEN status IN ('merged','aborted') THEN 'retired' ELSE 'active' END,id
 FROM builds WHERE lead_instance_id IS NULL AND NOT EXISTS
 (SELECT 1 FROM instances WHERE kind='lead' AND build_id=builds.id);
UPDATE builds SET lead_instance_id=(SELECT id FROM instances WHERE kind='lead' AND build_id=builds.id)
 WHERE lead_instance_id IS NULL;
INSERT INTO instances(id,kind,role,address,home,lifecycle)
 SELECT a.peer,'chat',a.peer,a.peer,'',CASE WHEN c.archived_at IS NULL THEN 'active' ELSE 'retired' END
 FROM chat_agents a LEFT JOIN channels c ON c.peer=a.peer
 WHERE NOT EXISTS(SELECT 1 FROM instance_names WHERE name=a.peer);
INSERT INTO instances(id,kind,role,address,home,lifecycle,build_id,assignment_id)
 SELECT j.role||':'||j.id,'specialist',j.role,j.role||':'||j.id,b.worktree_path,
 CASE WHEN b.status IN ('merged','aborted') THEN 'retired' ELSE 'active' END,b.id,j.id
 FROM specialist_jobs j JOIN builds b ON b.id=j.build_id WHERE j.retry_of_job_id IS NULL
 AND NOT EXISTS(SELECT 1 FROM instances WHERE assignment_id=j.id);
WITH RECURSIVE lineage(job,owner,role,build) AS (
 SELECT assignment_id,id,role,build_id FROM instances WHERE kind='specialist'
 UNION ALL SELECT j.id,l.owner,l.role,l.build FROM lineage l JOIN specialist_jobs j
 ON j.retry_of_job_id=l.job AND j.build_id=l.build AND j.role=l.role
)
UPDATE specialist_jobs SET instance_id=(SELECT owner FROM lineage WHERE job=specialist_jobs.id)
 WHERE instance_id IS NULL;
UPDATE turn_runs SET instance_id=(SELECT instance_id FROM specialist_jobs WHERE turn_id=turn_runs.id)
 WHERE instance_id IS NULL;
-- Only credit a historical report if exactly one job interval contains it.
UPDATE messages AS m SET (author_instance_id,author_turn_id)=(
 SELECT j.instance_id,t.id FROM specialist_jobs j JOIN turn_runs t ON t.id=j.turn_id
 JOIN builds b ON b.id=j.build_id WHERE m.author=j.role||':'||b.slug
 AND m.created_at>=t.started_at AND (t.ended_at IS NULL OR m.created_at<=t.ended_at)
 GROUP BY j.role HAVING count(*)=1)
 WHERE author_instance_id IS NULL AND instr(author,':')>0;
WITH inventory(name) AS (
 SELECT peer FROM channels UNION SELECT target FROM wakes UNION SELECT target FROM timers
 UNION SELECT actor FROM actor_cursors UNION SELECT actor FROM turn_runs WHERE instance_id IS NULL
 UNION SELECT author FROM messages UNION SELECT substr(resource,6) FROM leases WHERE resource LIKE 'turn:%'
 UNION SELECT role FROM role_circuit_breakers
)
INSERT INTO instances(id,kind,role,address,home,lifecycle,is_default)
 SELECT name,'reactive',name,name,'','disabled',1 FROM inventory
 WHERE name IS NOT NULL AND name != '' AND name NOT IN ('user','system','external','director','lead') AND instr(name,':')=0
 AND NOT EXISTS(SELECT 1 FROM instance_names WHERE instance_names.name=inventory.name);

-- A specialist display label can outlive several different assignments.
-- Keep actor-only history under an inert private key, outside the set of
-- contactable names. Never attribute an ambiguous message to a job.
CREATE TEMP TABLE legacy_labels(name TEXT PRIMARY KEY, instance_id TEXT);
WITH labels(name) AS (
 SELECT peer FROM channels UNION SELECT target FROM wakes UNION SELECT target FROM timers
 UNION SELECT actor FROM actor_cursors UNION SELECT actor FROM turn_runs WHERE instance_id IS NULL
 UNION SELECT substr(resource,6) FROM leases WHERE resource LIKE 'turn:%'
)
INSERT INTO legacy_labels
 SELECT name,'!legacy/'||name FROM labels WHERE name IS NOT NULL AND name != '' AND instr(name,':')>0
 AND name NOT LIKE 'external:%' AND name NOT LIKE 'schedule:%'
 AND NOT EXISTS(SELECT 1 FROM instance_names WHERE instance_names.name=labels.name);
INSERT INTO instances(id,kind,role,address,home,lifecycle)
 SELECT instance_id,'legacy',substr(name,1,instr(name,':')-1),instance_id,'','retired'
 FROM legacy_labels WHERE NOT EXISTS(SELECT 1 FROM instances WHERE id=legacy_labels.instance_id);
UPDATE turn_runs SET instance_id=(SELECT instance_id FROM legacy_labels WHERE name=actor)
 WHERE instance_id IS NULL AND actor IN (SELECT name FROM legacy_labels);
UPDATE wakes SET target_instance_id=coalesce(
 (SELECT instance_id FROM turn_runs WHERE id=claimed_by_turn_id AND actor=target),
 (SELECT instance_id FROM legacy_labels WHERE name=target))
 WHERE target_instance_id IS NULL AND target IN (SELECT name FROM legacy_labels);
UPDATE timers SET target_instance_id=(SELECT instance_id FROM legacy_labels WHERE name=target)
 WHERE target_instance_id IS NULL AND target IN (SELECT name FROM legacy_labels);
UPDATE channels SET peer_instance_id=(SELECT instance_id FROM legacy_labels WHERE name=peer)
 WHERE peer_instance_id IS NULL AND peer IN (SELECT name FROM legacy_labels);
UPDATE reconcile_requests SET instance_id=(SELECT instance_id FROM turn_runs WHERE id=turn_id);
DROP TRIGGER IF EXISTS bind_reconcile_requests;
CREATE TRIGGER IF NOT EXISTS bind_reconcile_turn AFTER INSERT ON reconcile_requests BEGIN
 UPDATE reconcile_requests SET instance_id=(SELECT instance_id FROM turn_runs WHERE id=NEW.turn_id)
 WHERE rowid=NEW.rowid;
END;
