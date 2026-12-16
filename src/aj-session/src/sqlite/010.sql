-- Translate both anchors while the old positions are still indexed. An
-- empty continuation used its fork point as its tip. Its own tip is zero.
-- Do not infer the tip from MAX(seq): root metadata can sit beside it.
UPDATE threads SET
    last_seq = CASE WHEN last_seq = 0 OR last_seq = forked_at THEN 0 ELSE
        (SELECT seq FROM entries WHERE thread = threads.id AND position = threads.last_seq)
    END,
    forked_at = (SELECT seq FROM entries WHERE thread = threads.parent AND position = threads.forked_at);

DROP VIEW session_entries;
DROP VIEW session_activity;
DROP INDEX threads_published;
ALTER TABLE threads DROP COLUMN published;

-- A listing aggregates activity, not a cursor. Each Main clock already
-- includes its agents' work. A session without work has its creation time.
CREATE VIEW session_activity AS
SELECT s.*,
    COALESCE((SELECT SUM(clock) FROM threads WHERE session = s.id AND (kind = 'main' OR parent IS NULL)), 0) AS last_seq,
    COALESCE((SELECT MAX(updated_at) FROM threads WHERE session = s.id), s.created_at) AS updated_at
FROM sessions s;

-- FTS uses the entry row ID and (thread, seq), none of which change.
DROP INDEX entries_path;
DROP INDEX entries_directory;
DROP INDEX entries_usage;
DROP INDEX entries_state;
ALTER TABLE entries DROP COLUMN position;
CREATE INDEX entries_path ON entries(thread, seq, type);
CREATE INDEX entries_directory ON entries(
    thread, seq, entry_id, CASE WHEN json_valid(entry) THEN json_extract(entry, '$.timestamp') END
);
CREATE INDEX entries_usage ON entries(
    thread, seq,
    json_extract(entry, '$.message.usage'),
    json_extract(entry, '$.message.stop_reason')
) WHERE type = 'assistant';
CREATE INDEX entries_state ON entries(thread, seq)
    WHERE type IN ('system_prompt', 'context', 'model_change', 'oracle_model_change', 'oracle_thinking_change', 'oracle_speed_change', 'oracle_verbosity_change', 'account_change', 'thinking_change', 'speed_change', 'verbosity_change', 'env_change', 'goal_change', 'code_mode_store', 'sub_agent_spawn', 'sub_agent_end', 'compaction_failed', 'compaction');
