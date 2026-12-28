-- A migration must not resurrect a session after deletion. A source
-- identifies a file within its project, not the resulting conversation.
CREATE TABLE legacy_imports (
    project TEXT NOT NULL,
    original_id TEXT NOT NULL,
    PRIMARY KEY (project, original_id)
) STRICT, WITHOUT ROWID;

-- Prior stores distinguished migrated files by the presence of a session
-- under the same name. Preserve exactly that set before IDs change.
INSERT INTO legacy_imports SELECT project, name FROM sessions;
