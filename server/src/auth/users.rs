use super::hash_password;
use crate::error::{Error, Result};
use crate::models::{Group, PrincipalType};
use filetag_shared::User;
use rusqlite::{params, Connection, OptionalExtension, Row};

fn user_from_row(r: &Row) -> rusqlite::Result<User> {
    Ok(User {
        id: r.get(0)?,
        username: r.get(1)?,
        email: r.get(2)?,
        is_active: r.get(3)?,
    })
}

pub fn create_user(c: &Connection, username: &str, email: &str, password: &str) -> Result<i64> {
    let username = username.trim();
    if username.is_empty() || password.is_empty() {
        return Err(Error::invalid("username and password required"));
    }
    validate_password(password)?;
    let hash = hash_password(password)?;
    c.execute(
        "INSERT INTO users(username, email, password_hash) VALUES (?,?,?)",
        params![username, email.trim(), hash],
    )
    .map_err(|e| match e {
        rusqlite::Error::SqliteFailure(f, _)
            if f.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            Error::conflict("username or email already exists")
        }
        e => e.into(),
    })?;
    Ok(c.last_insert_rowid())
}

/// Minimal password policy (length; bcrypt only uses the first 72 bytes).
pub fn validate_password(pw: &str) -> Result<()> {
    if pw.chars().count() < 8 {
        return Err(Error::invalid("password must be at least 8 characters"));
    }
    if pw.len() > 72 {
        return Err(Error::invalid("password must be at most 72 bytes"));
    }
    Ok(())
}

/// Replaces a password (already validated + hashed by the caller).
pub fn set_password_hash(c: &Connection, id: i64, hash: &str) -> Result<()> {
    if c.execute(
        "UPDATE users SET password_hash=? WHERE id=?",
        params![hash, id],
    )? == 0
    {
        return Err(Error::NotFound);
    }
    Ok(())
}

/// Ends every session of a user: revokes all refresh tokens and moves the
/// user's session epoch, which the request extractor checks on every access
/// token.
pub fn revoke_sessions(c: &Connection, id: i64) -> Result<()> {
    c.execute(
        "UPDATE refresh_tokens SET revoked_at=CURRENT_TIMESTAMP WHERE user_id=? AND revoked_at IS NULL",
        [id],
    )?;
    c.execute(
        "UPDATE user_sessions SET revoked_at=CURRENT_TIMESTAMP WHERE user_id=? AND revoked_at IS NULL",
        [id],
    )?;
    // Access tokens are stateless JWTs: a new epoch invalidates all of them.
    c.execute(
        "UPDATE users SET session_epoch = session_epoch + 1 WHERE id=?",
        [id],
    )?;
    Ok(())
}

pub fn get_user(c: &Connection, id: i64) -> Result<User> {
    Ok(c.query_row(
        "SELECT id, username, email, is_active FROM users WHERE id=?",
        [id],
        user_from_row,
    )?)
}

pub fn list_users(c: &Connection) -> Result<Vec<User>> {
    let mut st = c.prepare("SELECT id, username, email, is_active FROM users ORDER BY id")?;
    let rows = st.query_map([], user_from_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn set_active(c: &Connection, id: i64, active: bool) -> Result<()> {
    if c.execute(
        "UPDATE users SET is_active=? WHERE id=?",
        params![active, id],
    )? == 0
    {
        return Err(Error::NotFound);
    }
    Ok(())
}

pub fn count_users(c: &Connection) -> Result<i64> {
    Ok(c.query_row("SELECT count(*) FROM users", [], |r| r.get(0))?)
}

/// (id, password hash, active) for a username.
pub(crate) fn credentials(c: &Connection, username: &str) -> Result<Option<(i64, String, bool)>> {
    Ok(c.query_row(
        "SELECT id, password_hash, is_active FROM users WHERE username=?",
        [username],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .optional()?)
}

/// Deletes a principal and its polymorphic permission rows in one tx (§4.3).
fn delete_principal(c: &mut Connection, pt: PrincipalType, id: i64, table: &str) -> Result<()> {
    let tx = c.transaction()?;
    tx.execute(
        "DELETE FROM permissions WHERE principal_type=? AND principal_id=?",
        params![pt.as_str(), id],
    )?;
    if tx.execute(&format!("DELETE FROM {table} WHERE id=?"), [id])? == 0 {
        return Err(Error::NotFound);
    }
    tx.commit()?;
    Ok(())
}

pub fn delete_user(c: &mut Connection, id: i64) -> Result<()> {
    delete_principal(c, PrincipalType::User, id, "users")
}

pub fn create_group(c: &Connection, name: &str) -> Result<i64> {
    let name = name.trim();
    if name.is_empty() {
        return Err(Error::invalid("name required"));
    }
    c.execute("INSERT INTO groups(name) VALUES (?)", [name])
        .map_err(|e| match e {
            rusqlite::Error::SqliteFailure(f, _)
                if f.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                Error::conflict("group already exists")
            }
            e => e.into(),
        })?;
    Ok(c.last_insert_rowid())
}

pub fn list_groups(c: &Connection) -> Result<Vec<Group>> {
    let mut st = c.prepare("SELECT id, name FROM groups ORDER BY id")?;
    let rows = st.query_map([], |r| {
        Ok(Group {
            id: r.get(0)?,
            name: r.get(1)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn delete_group(c: &mut Connection, id: i64) -> Result<()> {
    delete_principal(c, PrincipalType::Group, id, "groups")
}

pub fn add_member(c: &Connection, group: i64, user: i64) -> Result<()> {
    get_user(c, user)?;
    c.query_row("SELECT id FROM groups WHERE id=?", [group], |_| Ok(()))?;
    c.execute(
        "INSERT INTO user_groups(user_id, group_id) VALUES (?,?) ON CONFLICT DO NOTHING",
        params![user, group],
    )?;
    Ok(())
}

pub fn remove_member(c: &Connection, group: i64, user: i64) -> Result<()> {
    c.execute(
        "DELETE FROM user_groups WHERE user_id=? AND group_id=?",
        params![user, group],
    )?;
    Ok(())
}

pub fn group_members(c: &Connection, group: i64) -> Result<Vec<User>> {
    c.query_row("SELECT id FROM groups WHERE id=?", [group], |_| Ok(()))?;
    let mut st = c.prepare(
        "SELECT u.id, u.username, u.email, u.is_active FROM users u
         JOIN user_groups ug ON ug.user_id = u.id WHERE ug.group_id=? ORDER BY u.username",
    )?;
    let rows = st.query_map([group], user_from_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn user_group_ids(c: &Connection, user: i64) -> Result<Vec<i64>> {
    let mut st = c.prepare("SELECT group_id FROM user_groups WHERE user_id=? ORDER BY group_id")?;
    let rows = st.query_map([user], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}
