//! Audit log (§7.5): who did what to which resource. Callers write the entry
//! with the same connection/transaction as the operation it records.

use crate::db::{params, Connection};
use crate::error::Result;
pub use filetag_shared::AuditEntry as Entry;

pub const LOGIN: &str = "login";
pub const LOGIN_FAIL: &str = "login.fail";
/// The password was right; the second factor is still missing.
pub const LOGIN_PENDING: &str = "login.pending";
/// Too many failures: whom or what the detail names has to wait now.
pub const LOGIN_LOCKED: &str = "login.locked";
pub const TAG_APPLY: &str = "tag.apply";
pub const TAG_REMOVE: &str = "tag.remove";
pub const TAG_BATCH: &str = "tag.batch";
/// What rules set in one scan, or when one was applied to everything known.
pub const TAG_RULE: &str = "tag.rule";
pub const TAG_RULE_CREATE: &str = "tag_rule.create";
pub const TAG_RULE_DELETE: &str = "tag_rule.delete";
pub const VALUE_DELETE: &str = "field_value.delete";
pub const VALUE_MERGE: &str = "field_value.merge";
pub const FIELD_TYPE_DELETE: &str = "field_type.delete";
pub const PERM_GRANT: &str = "perm.grant";
pub const PERM_REVOKE: &str = "perm.revoke";
pub const USER_CREATE: &str = "user.create";
pub const USER_DELETE: &str = "user.delete";
pub const STORAGE_DELETE: &str = "storage.delete";
pub const TWOFA_CHANGE: &str = "2fa.change";
pub const PASSKEY_ADD: &str = "passkey.add";
pub const PASSKEY_REMOVE: &str = "passkey.remove";
/// A one-time code was made for an account; by nobody: at the terminal.
pub const PASSKEY_CODE: &str = "passkey.code";
/// A passkey was made with one.
pub const PASSKEY_RECOVER: &str = "passkey.recover";
/// Administrators sign in only with a passkey from now on; or, by nobody: at
/// the terminal, no longer.
pub const ADMIN_PASSKEY: &str = "admin.passkey";
pub const PASSWORD_CHANGE: &str = "user.password";
pub const USER_UPDATE: &str = "user.update";
pub const GROUP_CHANGE: &str = "group.change";
pub const FILE_FORGET: &str = "file.forget";
pub const FILE_RELINK: &str = "file.relink";
pub const COVER_SET: &str = "cover.set";
pub const SESSION_REVOKE: &str = "session.revoke";
/// A refresh token that had been replaced came again, which ended its session.
pub const SESSION_REPLAY: &str = "session.replay";
pub const USER_RECOVER: &str = "user.recover";
pub const STORAGE_CREATE: &str = "storage.create";
pub const STORAGE_UPDATE: &str = "storage.update";
pub const DATABASE_MOVE: &str = "database.move";

pub fn log(
    c: &Connection,
    user_id: Option<i64>,
    action: &str,
    resource_type: Option<&str>,
    resource_id: Option<i64>,
    detail: Option<serde_json::Value>,
) -> Result<()> {
    c.execute(
        "INSERT INTO audit_log(user_id, action, resource_type, resource_id, detail) VALUES (?,?,?,?,?)",
        params![user_id, action, resource_type, resource_id, detail.map(|d| d.to_string())],
    )?;
    Ok(())
}

/// The first of `items`, as many as an entry has room for. How many there were
/// goes beside them.
pub fn first(items: impl IntoIterator<Item = serde_json::Value>) -> Vec<serde_json::Value> {
    let mut room = 4000;
    let mut fits = |item: &serde_json::Value| {
        let fits = room > 0;
        room -= item.to_string().len() as i64;
        fits
    };
    items.into_iter().take_while(&mut fits).collect()
}

/// The newest entries, or the newest older than entry `before`.
pub fn list(c: &Connection, limit: i64, before: Option<i64>) -> Result<Vec<Entry>> {
    let limit = if (1..=1000).contains(&limit) {
        limit
    } else {
        100
    };
    let mut st = c.prepare(
        "SELECT id, user_id, action, resource_type, resource_id, detail, created_at
         FROM audit_log WHERE id < ? ORDER BY id DESC LIMIT ?",
    )?;
    let rows = st.query_map([before.unwrap_or(i64::MAX), limit], |r| {
        Ok(Entry {
            id: r.get(0)?,
            user_id: r.get(1)?,
            action: r.get(2)?,
            resource_type: r.get(3)?,
            resource_id: r.get(4)?,
            detail: r.get(5)?,
            created_at: r.get::<_, Option<String>>(6)?.unwrap_or_default(),
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

#[cfg(test)]
mod tests {
    use super::first;
    use serde_json::json;

    #[test]
    fn an_entry_has_little_room() {
        let many = |len: usize| first((0..1000).map(|_| json!("x".repeat(len)))).len();
        assert_eq!((many(8), many(998), many(100_000)), (400, 4, 1));
        assert_eq!(first([]).len(), 0);
    }
}
