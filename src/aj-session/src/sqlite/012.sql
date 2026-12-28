-- The migration transaction supplies thread_ids(old_id, uuid). The old
-- integer key captured creation order. Keep that fact, not that address.
DROP VIEW session_activity;
DROP VIEW next_thread;
ALTER TABLE retired_ids DROP COLUMN highest;
DROP TRIGGER entry_text_insert;
DROP TRIGGER entry_text_delete;
DROP TRIGGER entries_identity_check;

CREATE TABLE new_threads (
    id BLOB PRIMARY KEY CHECK(length(id)=16),
    ordinal INTEGER NOT NULL,
    session INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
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
INSERT INTO new_threads
SELECT m.uuid,t.id,t.session,t.kind,t.agent,p.uuid,t.forked_at,t.last_seq,t.turn,
       t.label,t.archived,t.history_only,t.last_task,t.clock,t.updated_at
FROM threads t JOIN thread_ids m ON m.old_id=t.id
LEFT JOIN thread_ids p ON p.old_id=t.parent;

CREATE TABLE new_entries (
    row_id INTEGER PRIMARY KEY,
    thread BLOB NOT NULL REFERENCES new_threads(id) ON DELETE CASCADE,
    seq INTEGER NOT NULL CHECK (seq > 0),
    entry_id TEXT NOT NULL,
    type TEXT NOT NULL,
    entry TEXT NOT NULL,
    UNIQUE (thread, seq),
    UNIQUE (thread, entry_id)
) STRICT;
INSERT INTO new_entries(row_id, thread, seq, entry_id, type, entry)
SELECT e.row_id, m.uuid, e.seq, e.entry_id, e.type, e.entry
FROM entries e JOIN thread_ids m ON e.thread=m.old_id;

CREATE TABLE new_pending (
    thread BLOB NOT NULL REFERENCES new_threads(id) ON DELETE CASCADE,
    id TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('steering', 'follow_up', 'task_notification')),
    body TEXT NOT NULL,
    PRIMARY KEY (thread, id)
) STRICT;
INSERT INTO new_pending(rowid, thread, id, kind, body)
SELECT e.rowid, m.uuid, e.id, e.kind, e.body
FROM pending e JOIN thread_ids m ON e.thread=m.old_id;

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
SELECT e.rowid, m.uuid, e.id, e.call_id, e.command, e.pid, e.process_start, e.output_path, e.exit_path, e.started_at
FROM tasks e JOIN thread_ids m ON e.thread=m.old_id;

UPDATE entry_text SET thread=(SELECT uuid FROM thread_ids WHERE old_id=entry_text.thread);
DROP TABLE tasks;
DROP TABLE pending;
DROP TABLE entries;
-- The old tree can be deeper than SQLite's cascading delete limit.
UPDATE threads SET parent=NULL,forked_at=NULL;
DROP TABLE threads;
ALTER TABLE new_threads RENAME TO threads;
ALTER TABLE new_entries RENAME TO entries;
ALTER TABLE new_tasks RENAME TO tasks;
ALTER TABLE new_pending RENAME TO pending;
DROP TABLE thread_ids;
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

-- Legacy entry links carry only an entry ID. Keep these links unambiguous
-- within the importing conversation, including across sibling continuations.
CREATE INDEX entries_identity ON entries(entry_id, thread);
CREATE TRIGGER entries_identity_check BEFORE INSERT ON entries
WHEN EXISTS (
    SELECT 1 FROM entries e JOIN threads owner ON owner.id = e.thread
    WHERE e.entry_id = new.entry_id AND owner.session =
        (SELECT session FROM threads WHERE id = new.thread)
) BEGIN
    SELECT RAISE(ABORT, 'duplicate entry identity');
END;
