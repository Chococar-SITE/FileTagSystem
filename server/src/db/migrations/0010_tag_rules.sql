-- Schema v10 — rules that tag items by their names (§5.13).
--
-- A rule acts with the rights of whoever made it, so it stays idle once
-- `user_id` is gone. No storage means all of them. An id is not used again: an
-- old page would apply or delete the wrong rule.

CREATE TABLE tag_rules (
  id             INTEGER PRIMARY KEY AUTOINCREMENT,
  user_id        INTEGER REFERENCES users(id) ON DELETE SET NULL,
  storage_id     INTEGER REFERENCES storage_providers(id) ON DELETE CASCADE,
  folder         TEXT NOT NULL,
  on_files       BOOLEAN NOT NULL,
  on_folders     BOOLEAN NOT NULL,
  name_test      TEXT NOT NULL,
  text           TEXT NOT NULL,
  field_value_id INTEGER NOT NULL REFERENCES field_values(id) ON DELETE CASCADE,
  created_at     DATETIME DEFAULT CURRENT_TIMESTAMP
);

-- Set by a rule, not by a person: gives way when an item is relinked.
ALTER TABLE file_fields ADD COLUMN by_rule BOOLEAN NOT NULL DEFAULT FALSE;
