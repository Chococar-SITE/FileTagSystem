-- Schema v12: see migrations/0012_passkey_codes.sql.

CREATE TABLE passkey_codes (
  user_id    BIGINT PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
  code_hash  TEXT COLLATE "C" NOT NULL UNIQUE,
  issued_by  BIGINT REFERENCES users(id) ON DELETE CASCADE,
  expires_at TEXT COLLATE "C" NOT NULL
);
