-- Schema v13.
-- settings: what administrators decide while the server runs. `admin_passkey`
-- (§6.5) is `new` or `on`; without a row, administrators sign in as ever, so an
-- upgrade changes nothing.
-- user_sessions.passkey_at: when the session has last proven a passkey of its
-- user; NULL = never.

CREATE TABLE settings (
  name  TEXT PRIMARY KEY,
  value TEXT NOT NULL
);
ALTER TABLE user_sessions ADD COLUMN passkey_at TEXT;
