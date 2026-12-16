-- A stream is one Main plus its agents. Legacy logs can contain
-- nested runs, so follow parents until the nearest Main.
ALTER TABLE threads ADD COLUMN clock INTEGER NOT NULL DEFAULT 0;
ALTER TABLE threads ADD COLUMN published INTEGER NOT NULL DEFAULT 0;
ALTER TABLE threads ADD COLUMN updated_at TEXT;
ALTER TABLE sessions RENAME COLUMN updated_at TO created_at;
UPDATE threads SET published = (SELECT COALESCE(MAX(seq),0) FROM entries WHERE thread = threads.id),
    updated_at = (SELECT created_at FROM sessions WHERE id = threads.session);
CREATE INDEX threads_published ON threads(session, published);
-- A deleted suffix still reserves its cursors. Keep that boundary on
-- the original thread, including a history-only root.
UPDATE threads SET published = (SELECT last_seq FROM sessions WHERE id = threads.session)
WHERE id IN (SELECT MIN(id) FROM threads GROUP BY session)
AND (SELECT last_seq FROM sessions WHERE id = threads.session) >
    (SELECT MAX(t.published) FROM threads t WHERE t.session = threads.session);
ALTER TABLE sessions DROP COLUMN last_seq;

CREATE VIEW session_activity AS
SELECT s.*, COALESCE((SELECT published FROM threads WHERE session = s.id
                      ORDER BY published DESC LIMIT 1),0) AS last_seq,
    COALESCE((SELECT updated_at FROM threads WHERE session = s.id
              ORDER BY published DESC LIMIT 1),s.created_at) AS updated_at
FROM sessions s;

DROP TRIGGER entry_text_delete;
DROP TRIGGER entry_text_insert;
ALTER TABLE entries RENAME TO old_entries;
DROP INDEX entries_path;
CREATE TABLE entries (
    row_id INTEGER PRIMARY KEY,
    thread INTEGER NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    seq INTEGER NOT NULL CHECK (seq > 0),
    position INTEGER NOT NULL CHECK (position > 0),
    entry_id TEXT NOT NULL,
    type TEXT NOT NULL,
    entry TEXT NOT NULL,
    UNIQUE (thread, seq),
    UNIQUE (thread, entry_id)
) STRICT;

WITH RECURSIVE owners(id, main) AS (
    SELECT id, id FROM threads WHERE kind = 'main' OR parent IS NULL
    UNION ALL
    SELECT t.id, owners.main FROM threads t JOIN owners ON t.parent = owners.id
        WHERE t.kind = 'sub'
), numbered AS (
    SELECT e.rowid AS rid, ROW_NUMBER() OVER (PARTITION BY owners.main ORDER BY e.seq) AS local
    FROM old_entries e JOIN owners ON owners.id = e.thread
)
INSERT INTO entries(thread, seq, position, entry_id, type, entry)
SELECT e.thread, n.local, e.seq, e.entry_id, e.type, e.entry
FROM numbered n JOIN old_entries e ON e.rowid = n.rid;

WITH RECURSIVE owners(id, main) AS (
    SELECT id, id FROM threads WHERE kind = 'main' OR parent IS NULL
    UNION ALL
    SELECT t.id, owners.main FROM threads t JOIN owners ON t.parent = owners.id
        WHERE t.kind = 'sub'
), clocks AS (SELECT o.main, MAX(e.seq) AS tip FROM owners o JOIN entries e ON e.thread = o.id GROUP BY o.main)
UPDATE threads SET clock = clocks.tip FROM clocks WHERE id = clocks.main;

CREATE VIRTUAL TABLE thread_text USING fts5(
    text, thread UNINDEXED, seq UNINDEXED, tokenize = 'porter unicode61'
);
CREATE INDEX entries_path ON entries(thread, position, type);
INSERT INTO thread_text(rowid,text,thread,seq)
SELECT e.rowid, f.text, e.thread, e.seq
FROM entry_text f JOIN old_entries old ON old.session = f.session AND old.seq = f.seq
JOIN entries e ON e.thread = old.thread AND e.position = old.seq;
DROP TABLE entry_text;
ALTER TABLE thread_text RENAME TO entry_text;
DROP TABLE old_entries;

CREATE INDEX entries_run_end ON entries(thread) WHERE type = 'sub_agent_end';
CREATE INDEX entries_directory ON entries(
    thread, position, entry_id, CASE WHEN json_valid(entry) THEN json_extract(entry, '$.timestamp') END
);
CREATE INDEX entries_usage ON entries(
    thread, position,
    json_extract(entry, '$.message.usage'),
    json_extract(entry, '$.message.stop_reason')
) WHERE type = 'assistant';
CREATE INDEX entries_state ON entries(thread, position)
    WHERE type IN ('system_prompt', 'context', 'model_change', 'oracle_model_change', 'oracle_thinking_change', 'oracle_speed_change', 'oracle_verbosity_change', 'account_change', 'thinking_change', 'speed_change', 'verbosity_change', 'env_change', 'goal_change', 'code_mode_store', 'sub_agent_spawn', 'sub_agent_end', 'compaction_failed', 'compaction');

CREATE VIEW session_entries AS
SELECT t.session, e.position AS seq, e.thread, e.entry_id, e.type, e.entry
FROM entries e JOIN threads t ON t.id = e.thread;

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
