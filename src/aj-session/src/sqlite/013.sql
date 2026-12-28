-- Keep the source identity for explicit migration, never as an alias.
INSERT OR IGNORE INTO legacy_imports(project,original_id)
SELECT project,name FROM sessions WHERE id IN (SELECT session FROM new_session_ids);

UPDATE sessions SET name = (SELECT uuid FROM new_session_ids WHERE session = sessions.id)
WHERE id IN (SELECT session FROM new_session_ids);
DROP TABLE new_session_ids;
