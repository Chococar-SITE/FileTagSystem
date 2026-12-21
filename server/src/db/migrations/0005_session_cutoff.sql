-- Schema v5.
-- users.session_epoch: stamped into every access token (JWT claim `sep`) and
-- bumped whenever a user's sessions are revoked (password change or reset,
-- deactivation). Tokens carrying an older epoch are refused at once instead
-- of living out their TTL (§6.4).

ALTER TABLE users ADD COLUMN session_epoch INTEGER NOT NULL DEFAULT 0;
