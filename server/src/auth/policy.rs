//! System administrators sign in only with a passkey (§6.5), once that is in
//! force. Their rights then belong to a session that has proven one
//! (`user_sessions.passkey_at`), not to an account and not to an address:
//! `Origin` and `Host` are whatever a client likes to send. `admin` on a
//! storage or folder has nothing to do with it.

use super::{list_users, revoke_sessions, set_password_hash};
use crate::audit;
use crate::db::{params, Connection};
use crate::error::{Error, Result};
use crate::perm::is_system_admin;
use filetag_shared::is_site_address;
use rusqlite::OptionalExtension;

/// `settings.admin_passkey`; no row is `Off`. For `New` see [`passkey_stored`].
pub use filetag_shared::AdminPolicy as State;

/// [`in_force`] as part of a statement.
pub(crate) const IN_FORCE: &str =
    "EXISTS (SELECT 1 FROM settings WHERE name='admin_passkey' AND value='on')";

pub fn in_force(c: &Connection) -> Result<bool> {
    Ok(c.query_row(&format!("SELECT {IN_FORCE}"), [], |r| r.get(0))?)
}

pub fn state(c: &Connection) -> Result<State> {
    let sql = "SELECT value FROM settings WHERE name='admin_passkey'";
    let value: Option<String> = c.query_row(sql, [], |r| r.get(0)).optional()?;
    Ok(match value.as_deref() {
        None => State::Off,
        Some("on") => State::On,
        Some(_) => State::New,
    })
}

pub fn set_state(c: &Connection, state: State) -> Result<()> {
    let value = match state {
        State::Off => {
            c.execute("DELETE FROM settings WHERE name='admin_passkey'", [])?;
            return Ok(());
        }
        State::New => "new",
        State::On => "on",
    };
    c.execute(
        "INSERT INTO settings(name, value) VALUES ('admin_passkey', ?)
         ON CONFLICT(name) DO UPDATE SET value=excluded.value",
        params![value],
    )?;
    Ok(())
}

/// From now on it is in force; `by` has seen to that.
pub fn turn_on(c: &Connection, by: i64) -> Result<()> {
    set_state(c, State::On)?;
    let detail = Some(serde_json::json!({ "state": "on" }));
    audit::log(c, Some(by), audit::ADMIN_PASSKEY, None, None, detail)
}

/// The way back, from the terminal only: administrators sign in with their
/// passwords again. If it was in force, only `keep` can. A password that has
/// opened nothing for long may have leaked long ago, so the others get one that
/// nobody knows (`hash`), also those who are deactivated now. Returns their names.
pub fn turn_off(c: &Connection, keep: i64, hash: &str) -> Result<Vec<String>> {
    let before = state(c)?;
    if before == State::Off {
        return Ok(Vec::new());
    }
    set_state(c, State::Off)?;
    let detail = Some(serde_json::json!({ "state": "off" }));
    audit::log(c, None, audit::ADMIN_PASSKEY, None, None, detail)?;
    let mut names = Vec::new();
    if before == State::On {
        for user in list_users(c)?.into_iter().filter(|u| u.id != keep) {
            if is_system_admin(c, user.id)? {
                set_password_hash(c, user.id, hash)?;
                revoke_sessions(c, user.id)?;
                names.push(user.username);
            }
        }
    }
    Ok(names)
}

pub fn has_passkey(c: &Connection, uid: i64) -> Result<bool> {
    let sql = "SELECT EXISTS (SELECT 1 FROM user_passkeys WHERE user_id=?)";
    Ok(c.query_row(sql, [uid], |r| r.get(0))?)
}

/// Do password, GitHub and Google no longer sign `uid` in? Whoever has no
/// passkey still gets in, but not to the rights of an administrator.
pub fn passkey_only(c: &Connection, uid: i64) -> Result<bool> {
    Ok(in_force(c)? && has_passkey(c, uid)? && is_system_admin(c, uid)?)
}

/// Does `uid` add a passkey with one there is, instead of the password? (Or turn
/// on two-step verification, for which they may still use the password.) Nobody
/// else can: whoever has planted a passkey could go on adding them although the
/// password was changed.
pub fn passkey_to_add(c: &Connection, uid: i64) -> Result<bool> {
    Ok(in_force(c)? && is_system_admin(c, uid)?)
}

/// Refuses a new passkey for an administrator for which there is only the
/// password: with a stolen one, anybody would become administrator that way.
pub fn password_is_enough_to_add(c: &Connection, uid: i64) -> Result<()> {
    if passkey_to_add(c, uid)? {
        let why = "administrators add a passkey with one they have, or with a one-time code";
        return Err(Error::Forbidden(why.into()));
    }
    Ok(())
}

/// To be called in the transaction that gives `uid` a passkey: the first one of
/// an administrator ends the state [`State::New`].
///
/// Nowhere else does an address decide anything. Here it has to: the README
/// sends everybody to `localhost` first, a passkey made there works
/// nowhere else, and at the later address the password would be refused. To
/// claim another address gains nothing, as it takes the password in any case.
pub(super) fn passkey_stored(c: &Connection, uid: i64, origin: &str) -> Result<()> {
    if is_site_address(origin) && state(c)? == State::New && is_system_admin(c, uid)? {
        turn_on(c, uid)?;
    }
    Ok(())
}
