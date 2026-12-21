-- Schema v6.
-- user_sessions: one row per signed-in device. `id` is the refresh-token
-- rotation family (refresh_tokens.family_id), so revoking a session revokes
-- its whole family; access tokens carry it as the JWT claim `sid` and are
-- refused once the session is revoked (§6.4). ip / user_agent are shown to
-- the account owner only.

CREATE TABLE user_sessions (
  id           TEXT PRIMARY KEY,
  user_id      INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  created_at   TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
  last_seen_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
  ip           TEXT,
  user_agent   TEXT,
  revoked_at   TEXT
);
CREATE INDEX idx_user_sessions_user ON user_sessions(user_id);
