-- Schema v12.
-- passkey_codes: with a one-time code, a system administrator makes a passkey
-- without a password (§6.5). At most one for each account; only its SHA-256 is
-- kept. `issued_by` is NULL for a code from the terminal; one that somebody
-- made for their own account adds a passkey, any other replaces all there are.
-- expires_at has the form of CURRENT_TIMESTAMP.

CREATE TABLE passkey_codes (
  user_id    INTEGER PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
  code_hash  TEXT NOT NULL UNIQUE,
  issued_by  INTEGER REFERENCES users(id) ON DELETE CASCADE,
  expires_at TEXT NOT NULL
);
