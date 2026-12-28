-- All durable addresses now use standard UUID bytes. Only the integer
-- entry rowid (used by FTS) and the queue's insertion order need preserving.
DROP VIEW session_activity;
DROP VIEW next_session;
DROP TABLE retired_ids;
DROP TRIGGER entry_text_insert;
DROP TRIGGER entry_text_delete;
DROP TRIGGER entries_identity_check;

CREATE TABLE new_sessions (
    id BLOB PRIMARY KEY CHECK(length(id)=16),
    project TEXT NOT NULL CHECK (project <> ''),
    archived INTEGER NOT NULL DEFAULT 0 CHECK (archived IN (0, 1)),
    created_at TEXT NOT NULL
) STRICT;

CREATE TABLE new_threads (
    id BLOB PRIMARY KEY CHECK(length(id)=16),
    ordinal INTEGER NOT NULL,
    session BLOB NOT NULL REFERENCES new_sessions(id) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK (kind IN ('main','sub')),
    agent INTEGER CHECK ((kind='sub') = (agent IS NOT NULL)),
    parent BLOB REFERENCES new_threads(id) ON DELETE CASCADE,
    forked_at INTEGER CHECK ((parent IS NULL) = (forked_at IS NULL)),
    last_seq INTEGER NOT NULL,
    turn TEXT NOT NULL DEFAULT 'idle' CHECK (turn IN ('idle','working','stopped')),
    label TEXT CHECK (label IS NULL OR length(CAST(label AS BLOB)) BETWEEN 1 AND 80),
    archived INTEGER NOT NULL DEFAULT 0 CHECK (archived IN (0,1)),
    history_only INTEGER NOT NULL DEFAULT 0 CHECK (history_only=0 OR (history_only=1 AND kind='main')),
    last_task INTEGER NOT NULL DEFAULT 0 CHECK (last_task>=0 AND (kind='main' OR last_task=0)),
    clock INTEGER NOT NULL DEFAULT 0,
    updated_at TEXT
) STRICT;

CREATE TABLE new_entries (
    row_id INTEGER PRIMARY KEY,
    thread BLOB NOT NULL REFERENCES new_threads(id) ON DELETE CASCADE,
    seq INTEGER NOT NULL CHECK (seq > 0),
    entry_id BLOB UNIQUE NOT NULL CHECK(length(entry_id)=16),
    type TEXT NOT NULL,
    entry TEXT NOT NULL,
    UNIQUE (thread, seq)
) STRICT;

CREATE TABLE new_pending (
    thread BLOB NOT NULL REFERENCES new_threads(id) ON DELETE CASCADE,
    id BLOB NOT NULL UNIQUE CHECK(length(id)=16),
    kind TEXT NOT NULL CHECK (kind IN ('steering', 'follow_up', 'task_notification')),
    body TEXT NOT NULL,
    PRIMARY KEY (thread, id)
) STRICT;

-- Copy identities and rewrite references here.

CREATE TABLE new_tasks (
    thread BLOB NOT NULL REFERENCES new_threads(id) ON DELETE CASCADE,
    id INTEGER NOT NULL CHECK (id > 0),
    call_id TEXT NOT NULL,
    command TEXT NOT NULL,
    pid INTEGER NOT NULL CHECK (pid > 1),
    process_start INTEGER NOT NULL,
    output_path TEXT NOT NULL,
    exit_path TEXT NOT NULL,
    started_at TEXT NOT NULL,
    PRIMARY KEY (thread, id)
) STRICT;
INSERT INTO new_tasks(rowid, thread, id, call_id, command, pid, process_start, output_path, exit_path, started_at)
SELECT e.rowid, e.thread, e.id, e.call_id, e.command, e.pid, e.process_start, e.output_path, e.exit_path, e.started_at
FROM tasks e;

DROP TABLE tasks;
DROP TABLE pending;
DROP TABLE entries;
-- The old tree can be deeper than SQLite's cascading delete limit.
UPDATE threads SET parent=NULL,forked_at=NULL;
DROP TABLE threads;
DROP TABLE sessions;
ALTER TABLE new_sessions RENAME TO sessions;
CREATE INDEX sessions_project ON sessions(project, id);
ALTER TABLE new_threads RENAME TO threads;
ALTER TABLE new_entries RENAME TO entries;
ALTER TABLE new_tasks RENAME TO tasks;
ALTER TABLE new_pending RENAME TO pending;
CREATE UNIQUE INDEX threads_session ON threads(session, ordinal);
CREATE INDEX threads_parent ON threads(parent);
CREATE INDEX entries_run_end ON entries(thread) WHERE type = 'sub_agent_end';
CREATE VIEW session_activity AS
SELECT s.*,
    COALESCE((SELECT SUM(clock) FROM threads WHERE session = s.id AND (kind = 'main' OR parent IS NULL)), 0) AS last_seq,
    COALESCE((SELECT MAX(updated_at) FROM threads WHERE session = s.id), s.created_at) AS updated_at
FROM sessions s;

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

CREATE TRIGGER entry_text_insert AFTER INSERT ON entries
WHEN new.type IN ('user', 'assistant') BEGIN
    INSERT INTO entry_text(rowid, text, thread, seq)
    SELECT new.rowid, group_concat(
               CASE WHEN block.type = 'object' THEN json_extract(block.value, '$.text') END,
               char(10) || char(10) ORDER BY block.id),
           new.thread, new.seq
    FROM json_each(new.entry, '$.message.content') block
    WHERE CASE WHEN block.type = 'object' THEN json_extract(block.value, '$.type') END = 'text'
    HAVING count(*) > 0;
END;
CREATE TRIGGER entry_text_delete BEFORE DELETE ON entries
WHEN old.type IN ('user', 'assistant') BEGIN
    DELETE FROM entry_text WHERE rowid = old.rowid;
END;
