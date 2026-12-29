use super::policy::{self, IN_FORCE};
use super::{hash_password, Claims};
use crate::clock::{self, Duration, OffsetDateTime};
use crate::db::{params, Connection, Row};
use crate::error::{Error, Result};
use crate::models::{Group, PrincipalType};
use crate::perm::Resolver;
use filetag_shared::User;
use rusqlite::OptionalExtension;

fn user_from_row(r: &Row) -> rusqlite::Result<User> {
    Ok(User {
        id: r.get(0)?,
        username: r.get(1)?,
        email: r.get(2)?,
        is_active: r.get(3)?,
    })
}

/// How long a proof is enough for important changes. It does not start again
/// with each of them.
const FRESH: Duration = Duration::minutes(5);

/// What it takes before the rights that `admin` grants count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdminNeeds {
    /// The session has to prove a passkey (see [`policy`]).
    Passkey,
    /// `REQUIRE_ADMIN_2FA`.
    TwoFa,
}

/// Somebody whose rights count, such as the caller, plus group memberships (§6.3.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    pub user_id: i64,
    pub groups: Vec<i64>,
    /// `REQUIRE_ADMIN_2FA` is on and the account has no 2FA.
    pub needs_2fa: bool,
    /// System administrators need a passkey (see [`policy`]).
    pub in_force: bool,
    /// When the session has last proven one.
    pub passkey_at: Option<String>,
}

impl Principal {
    /// Whose token it is. Sessions revoked after it was issued (password change
    /// or reset, deactivation, signing this device out) end immediately, not
    /// when the token expires.
    pub fn signed_in(c: &Connection, claims: &Claims, require_2fa: bool) -> Result<Self> {
        // The session must belong to this very account: SQLite may
        // reuse a deleted user's id, and the session row (gone with
        // the old account) is what tells the two apart.
        let sql = format!(
            "SELECT u.is_active, u.session_epoch, s.id IS NOT NULL, s.passkey_at, {IN_FORCE}
             FROM users u LEFT JOIN user_sessions s
               ON s.id=?2 AND s.user_id=u.id AND s.revoked_at IS NULL
             WHERE u.id=?1"
        );
        let found = c.query_row(&sql, params![claims.uid, claims.sid], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        });
        let (active, epoch, signed_in, passkey_at, in_force): (bool, i64, bool, _, _) = found
            .map_err(|e| match e.into() {
                Error::NotFound => Error::Unauthorized, // the account is gone
                // A database in trouble is no reason to sign everybody out.
                e => e,
            })?;
        if !active || claims.sep != epoch || !signed_in {
            return Err(Error::Unauthorized);
        }
        Self::with(c, claims.uid, require_2fa, in_force, passkey_at)
    }

    /// Somebody who is not here, with the rights they have once signed in: a
    /// passkey of theirs counts as proven.
    pub fn load(c: &Connection, user_id: i64, require_2fa: bool) -> Result<Self> {
        let sql = "SELECT max(created_at) FROM user_passkeys WHERE user_id=?";
        let passkey_at = c.query_row(sql, [user_id], |r| r.get(0))?;
        let in_force = policy::in_force(c)?;
        Self::with(c, user_id, require_2fa, in_force, passkey_at)
    }

    /// `in_force` and `passkey_at` as in [`Principal`].
    fn with(
        c: &Connection,
        user_id: i64,
        require_2fa: bool,
        in_force: bool,
        passkey_at: Option<String>,
    ) -> Result<Self> {
        Ok(Principal {
            user_id,
            groups: user_group_ids(c, user_id)?,
            needs_2fa: require_2fa && !super::Auth::has_2fa(c, user_id)?,
            in_force,
            passkey_at,
        })
    }

    /// Has the session proven a passkey in the last minutes? Not if that is in
    /// the future: then the clock was set back.
    pub fn is_fresh(&self, now: OffsetDateTime) -> bool {
        let at = self.passkey_at.as_deref().and_then(clock::parse);
        at.is_some_and(|at| (now - FRESH..=now).contains(&at))
    }

    /// Does what `admin` grants count, and if not, why? The one place that
    /// decides it. `system_admin` is asked only if it matters.
    pub fn admin_needs(
        &self,
        system_admin: impl FnOnce() -> Result<bool>,
    ) -> Result<Option<AdminNeeds>> {
        // A passkey is both factors, so such an administrator needs no other.
        if self.in_force && system_admin()? {
            return Ok(self.passkey_at.is_none().then_some(AdminNeeds::Passkey));
        }
        Ok(self.needs_2fa.then_some(AdminNeeds::TwoFa))
    }

    /// The rules that count for them on one storage. All checks go through
    /// here, or an admin without what they need would keep some rights.
    pub fn rules(&self, c: &Connection, storage: i64) -> Result<Resolver> {
        let rules = Resolver::load(c, self.user_id, &self.groups, storage)?;
        Ok(match self.admin_needs(|| Ok(rules.system_admin()))? {
            Some(_) => rules.without_admin(),
            None => rules,
        })
    }
}

/// Longest accepted user name; also bounds what a login attempt may send.
pub const MAX_USERNAME: usize = 64;

pub fn validate_username(name: &str) -> Result<&str> {
    let name = name.trim();
    if name.is_empty() {
        return Err(Error::invalid("username required"));
    }
    if name.chars().count() > MAX_USERNAME {
        return Err(Error::invalid("username too long"));
    }
    if name.chars().any(char::is_control) {
        return Err(Error::invalid("username contains control characters"));
    }
    Ok(name)
}

/// Longest accepted e-mail address (that is as long as any can be) and group
/// name. PostgreSQL cannot index more than about 2700 bytes.
const MAX_EMAIL: usize = 254;
const MAX_GROUP_NAME: usize = 200;

pub fn validate_email(email: &str) -> Result<&str> {
    let email = email.trim();
    if email.chars().count() > MAX_EMAIL {
        return Err(Error::invalid("email too long"));
    }
    Ok(email)
}

/// Validates, hashes (slow by design — see [`insert_user`]) and inserts.
pub fn create_user(c: &Connection, username: &str, email: &str, password: &str) -> Result<i64> {
    validate_password(password)?;
    insert_user(c, username, email, &hash_password(password)?)
}

/// Inserts an account with an already hashed password, so callers can keep
/// bcrypt out of the write lock. E-mail is optional but unique, so a blank one
/// becomes `<username>@local`, an address no OAuth provider can verify.
pub fn insert_user(c: &Connection, username: &str, email: &str, hash: &str) -> Result<i64> {
    let username = validate_username(username)?;
    let email = match validate_email(email)? {
        "" => format!("{username}@local"),
        e => e.to_string(),
    };
    c.insert(
        "INSERT INTO users(username, email, password_hash) VALUES (?,?,?)",
        params![username, email, hash],
    )
    .map_err(|e| match e {
        rusqlite::Error::SqliteFailure(f, _)
            if f.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            Error::conflict("username or email already exists")
        }
        e => e.into(),
    })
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
/// token. One-time codes they made end too; one that somebody else made for
/// them does not, or a thief who knows the password could end it.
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
    c.execute("DELETE FROM passkey_codes WHERE issued_by=?", [id])?;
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
    if active {
        Ok(())
    } else {
        c.execute("DELETE FROM passkey_codes WHERE user_id=?", [id])?;
        crate::perm::ensure_admin_remains(c)
    }
}

/// Removes a user's second factor (lost phone and backup codes).
pub fn clear_twofa(c: &Connection, id: i64) -> Result<()> {
    c.execute("DELETE FROM user_2fa WHERE user_id=?", [id])?;
    c.execute("DELETE FROM user_backup_codes WHERE user_id=?", [id])?;
    Ok(())
}

/// Gets an operator back in (`filetag-server recover-admin`): sets the
/// password, if there is a new one, removes 2FA and passkeys, reactivates the
/// account, ends its sessions, and makes sure it has system admin rights again.
/// Returns its id and the groups it had to leave for that.
pub fn recover_admin(
    c: &Connection,
    username: &str,
    hash: Option<&str>,
) -> Result<(i64, Vec<String>)> {
    let id: i64 = c.query_row("SELECT id FROM users WHERE username=?", [username], |r| {
        r.get(0)
    })?;
    if let Some(hash) = hash {
        set_password_hash(c, id, hash)?;
    }
    clear_twofa(c, id)?;
    super::clear_passkeys(c, id)?;
    set_active(c, id, true)?;
    revoke_sessions(c, id)?;
    use crate::models::{Action, PermSet, Permission, ResourceType};
    let is_admin = || {
        let groups = user_group_ids(c, id)?;
        crate::perm::resolve(c, id, &groups, 0, "", Action::Admin)
    };
    let mut left = Vec::new();
    if !is_admin()? {
        // A deny outranks any grant, so clear this user's own ones, and take
        // them out of groups that have one.
        c.execute(
            "DELETE FROM permissions WHERE principal_type='user' AND principal_id=?
               AND resource_type='system' AND is_deny AND can_admin",
            [id],
        )?;
        const DENIED: &str = "IN (SELECT principal_id FROM permissions WHERE principal_type='group'
               AND resource_type='system' AND is_deny AND can_admin)";
        left = c
            .prepare(&format!(
                "SELECT g.name FROM groups g JOIN user_groups ug ON ug.group_id=g.id
                 WHERE ug.user_id=? AND g.id {DENIED} ORDER BY g.name"
            ))?
            .query_map([id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        c.execute(
            &format!("DELETE FROM user_groups WHERE user_id=? AND group_id {DENIED}"),
            [id],
        )?;
    }
    if !is_admin()? {
        crate::perm::grant_raw(
            c,
            &Permission {
                id: 0,
                principal_type: PrincipalType::User,
                principal_id: id,
                resource_type: ResourceType::System,
                resource_id: None,
                grant: PermSet {
                    admin: true,
                    ..Default::default()
                },
                is_deny: false,
            },
        )?;
    }
    Ok((id, left))
}

pub fn count_users(c: &Connection) -> Result<i64> {
    Ok(c.query_row("SELECT count(*) FROM users", [], |r| r.get(0))?)
}

/// What a password is checked against, and what else counts when it is right.
pub(crate) struct Credentials {
    pub id: i64,
    pub hash: String,
    pub is_active: bool,
    /// See [`revoke_sessions`]: a new one while the password is being checked
    /// means that the result no longer counts.
    pub epoch: i64,
    /// Even the right password does not sign them in.
    pub passkey_only: bool,
}

pub(crate) fn credentials(c: &Connection, username: &str) -> Result<Option<Credentials>> {
    let found = c
        .query_row(
            "SELECT id, password_hash, is_active, session_epoch FROM users WHERE username=?",
            [username],
            |r| {
                Ok(Credentials {
                    id: r.get(0)?,
                    hash: r.get(1)?,
                    is_active: r.get(2)?,
                    epoch: r.get(3)?,
                    passkey_only: false,
                })
            },
        )
        .optional()?;
    let ask = |mut found: Credentials| {
        found.passkey_only = policy::passkey_only(c, found.id)?;
        Ok(found)
    };
    found.map(ask).transpose()
}

pub(crate) fn session_epoch(c: &Connection, id: i64) -> Result<i64> {
    Ok(
        c.query_row("SELECT session_epoch FROM users WHERE id=?", [id], |r| {
            r.get(0)
        })?,
    )
}

/// Is `epoch` still the user's, and the account active?
pub(crate) fn is_current(c: &Connection, id: i64, epoch: i64) -> Result<bool> {
    Ok(c.query_row(
        "SELECT EXISTS (SELECT 1 FROM users WHERE id=? AND is_active AND session_epoch=?)",
        params![id, epoch],
        |r| r.get(0),
    )?)
}

/// Deletes a principal and its polymorphic permission rows (§4.3), unless that
/// would leave the system without an administrator. Run inside a transaction.
fn delete_principal(c: &Connection, pt: PrincipalType, id: i64, table: &str) -> Result<()> {
    c.execute(
        "DELETE FROM permissions WHERE principal_type=? AND principal_id=?",
        params![pt.as_str(), id],
    )?;
    if c.execute(&format!("DELETE FROM {table} WHERE id=?"), [id])? == 0 {
        return Err(Error::NotFound);
    }
    crate::perm::ensure_admin_remains(c)
}

pub fn delete_user(c: &Connection, id: i64) -> Result<()> {
    delete_principal(c, PrincipalType::User, id, "users")
}

pub fn create_group(c: &Connection, name: &str) -> Result<i64> {
    let name = name.trim();
    if name.is_empty() {
        return Err(Error::invalid("name required"));
    }
    if name.chars().count() > MAX_GROUP_NAME {
        return Err(Error::invalid("name too long"));
    }
    c.insert("INSERT INTO groups(name) VALUES (?)", [name])
        .map_err(|e| match e {
            rusqlite::Error::SqliteFailure(f, _)
                if f.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                Error::conflict("group already exists")
            }
            e => e.into(),
        })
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

pub fn delete_group(c: &Connection, id: i64) -> Result<()> {
    delete_principal(c, PrincipalType::Group, id, "groups")
}

pub fn add_member(c: &Connection, group: i64, user: i64) -> Result<()> {
    get_user(c, user)?;
    c.query_row("SELECT id FROM groups WHERE id=?", [group], |_| Ok(()))?;
    c.execute(
        "INSERT INTO user_groups(user_id, group_id) VALUES (?,?) ON CONFLICT DO NOTHING",
        params![user, group],
    )?;
    crate::perm::ensure_admin_remains(c) // the group may be denied it
}

/// False if `user` was not in the group.
pub fn remove_member(c: &Connection, group: i64, user: i64) -> Result<bool> {
    c.query_row("SELECT id FROM groups WHERE id=?", [group], |_| Ok(()))?;
    let left = c.execute(
        "DELETE FROM user_groups WHERE user_id=? AND group_id=?",
        params![user, group],
    )?;
    crate::perm::ensure_admin_remains(c)?;
    Ok(left > 0)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_proof_is_fresh_for_five_minutes() {
        let now = clock::parse("2026-01-02 03:04:05").unwrap();
        let fresh = |passkey_at| {
            let who = Principal {
                user_id: 1,
                groups: Vec::new(),
                needs_2fa: false,
                in_force: true,
                passkey_at,
            };
            who.is_fresh(now)
        };
        for (age, want) in [(0, true), (299, true), (300, true), (301, false)] {
            let at = clock::sqlite(now - Duration::seconds(age));
            assert_eq!(fresh(Some(at)), want, "{age}");
        }
        let ahead = clock::sqlite(now + Duration::seconds(1));
        assert!(!fresh(Some(ahead)), "the clock was set back");
        assert!(!fresh(None));
    }
}
