-- A missing directory denotes a pre-upgrade thread. Sub-agents run in
-- their owning user thread's directory. Store native path bytes.
ALTER TABLE threads ADD COLUMN working_directory BLOB
    CHECK (working_directory IS NULL OR (kind = 'main' AND length(working_directory) > 0));
