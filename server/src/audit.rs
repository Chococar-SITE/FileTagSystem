//! Audit log (§7.5): who did what to which resource. Callers write the entry
//! with the same connection/transaction as the operation it records.

use crate::error::Result;
use rusqlite::{params, Connection};
use serde::Serialize;

pub const LOGIN: &str = "login";
pub const LOGIN_FAIL: &str = "login.fail";
pub const TAG_APPLY: &str = "tag.apply";
pub const TAG_REMOVE: &str = "tag.remove";
pub const TAG_BATCH: &str = "tag.batch";
pub const VALUE_DELETE: &str = "field_value.delete";
pub const VALUE_MERGE: &str = "field_value.merge";
pub const FIELD_TYPE_DELETE: &str = "field_type.delete";
pub const PERM_GRANT: &str = "perm.grant";
pub const PERM_REVOKE: &str = "perm.revoke";
pub const USER_CREATE: &str = "user.create";
pub const USER_DELETE: &str = "user.delete";
pub const STORAGE_DELETE: &str = "storage.delete";
pub const TWOFA_CHANGE: &str = "2fa.change";

#[derive(Debug, Clone, Serialize)]
pub struct Entry {
    pub id: i64,
    pub user_id: Option<i64>,
    pub action: String,
    pub resource_type: Option<String>,
    pub resource_id: Option<i64>,
    pub detail: Option<String>,
    pub created_at: String,
}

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

pub fn list(c: &Connection, limit: i64) -> Result<Vec<Entry>> {
    let limit = if (1..=1000).contains(&limit) {
        limit
    } else {
        100
    };
    let mut st = c.prepare(
        "SELECT id, user_id, action, resource_type, resource_id, detail, created_at
         FROM audit_log ORDER BY id DESC LIMIT ?",
    )?;
    let rows = st.query_map([limit], |r| {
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
