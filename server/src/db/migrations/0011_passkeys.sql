-- Schema v11.
-- user_passkeys: a passkey (WebAuthn credential) signs its owner in without a
-- password (§6.5). credential_id and public_key are base64url; neither is a
-- secret. `origin` is the address it was made at, and the only one it is
-- accepted at. sign_count stays 0 for those that do not count.

CREATE TABLE user_passkeys (
  id              INTEGER PRIMARY KEY,
  user_id         INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  credential_id   TEXT NOT NULL UNIQUE,
  algorithm       INTEGER NOT NULL,
  public_key      TEXT NOT NULL,
  origin          TEXT NOT NULL,
  backup_eligible BOOLEAN NOT NULL,
  sign_count      INTEGER NOT NULL,
  name            TEXT NOT NULL,
  created_at      TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
  last_used_at    TEXT
);
CREATE INDEX idx_user_passkeys_user ON user_passkeys(user_id);
