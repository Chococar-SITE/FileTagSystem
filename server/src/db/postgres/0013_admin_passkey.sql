-- Schema v13: see migrations/0013_admin_passkey.sql.

CREATE TABLE settings (
  name  TEXT COLLATE "C" PRIMARY KEY,
  value TEXT COLLATE "C" NOT NULL
);
ALTER TABLE user_sessions ADD COLUMN passkey_at TEXT COLLATE "C";
