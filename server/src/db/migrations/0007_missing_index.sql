-- Schema v7.
-- The browser shows how many items are missing on every page view. Without an
-- index that reads every remembered file of the storage; this one holds only
-- the missing ones, so it costs nothing while there are none.

CREATE INDEX idx_files_missing ON files(storage_id, path) WHERE path_status = 'missing';
