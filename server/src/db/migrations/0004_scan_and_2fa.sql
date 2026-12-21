-- Schema v4.
-- 1. storage_providers.last_scan_at: completion time of the last full scan,
--    used by scheduled rescans and shown in the UI. Scan settings live in the
--    existing JSON `config` column under the "scan" key.
-- 2. user_2fa.last_used_step: the TOTP time step last accepted, so a code
--    cannot be replayed within its validity window (§6.4).

ALTER TABLE storage_providers ADD COLUMN last_scan_at TEXT;
ALTER TABLE user_2fa ADD COLUMN last_used_step INTEGER;
