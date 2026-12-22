-- Schema v9.
-- These lookups have read the whole table so far: the token when a sign-in is
-- renewed, folders with a certain cover when an item is moved or forgotten, and
-- the children of every value that is deleted.

CREATE INDEX idx_refresh_token ON refresh_tokens(token_hash);
CREATE INDEX idx_files_thumbnail ON files(thumbnail_path) WHERE thumbnail_path IS NOT NULL;
CREATE INDEX idx_field_values_parent_id ON field_values(parent_id);
