INSERT INTO instances(id,kind,role,address,home,lifecycle,is_default)
 SELECT 'director','director','director','director','','active',1
 WHERE NOT EXISTS(SELECT 1 FROM instance_names WHERE name='director')
 AND NOT EXISTS(SELECT 1 FROM instances WHERE role='director' AND is_default);
