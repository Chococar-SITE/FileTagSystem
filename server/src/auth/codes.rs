//! One-time codes (§6.5): with one, a system administrator makes a passkey and
//! is signed in, without a password. That is a complete way in, so a code is
//! good for a short time and once, and only its hash is kept.

use super::passkey::{insert_passkey, new_options, still_agreed, valid_name};
use super::tokens::hash_token;
use super::twofa::{in_groups, plain_code, random_backup_code};
use super::users::session_epoch;
use super::{clear_passkeys, get_user, revoke_sessions, Auth, Claims, LoginOutcome, Proof};
use crate::db::{params, Connection};
use crate::error::{Error, Result};
use crate::ratelimit::limit_key;
use crate::{audit, clock, perm};
use filetag_shared::{PasskeyAssertion, PasskeyCodeStart, PasskeyCodeUse, SignFor};
use rusqlite::OptionalExtension;
use serde_json::json;

const TTL: clock::Duration = clock::Duration::minutes(30);

/// Whatever is wrong with it: made up, expired, used, or replaced.
const NOT_VALID: &str = "this code is not valid (any more)";

/// Makes a code for a system administrator, in place of the one before.
/// `issued_by`: nobody if it is asked for at the terminal. The caller checks
/// that both may.
pub fn issue_code(c: &Connection, uid: i64, issued_by: Option<i64>) -> Result<String> {
    let code = random_backup_code();
    let ends = clock::sqlite(clock::now() + TTL);
    c.execute(
        "INSERT INTO passkey_codes(user_id, code_hash, issued_by, expires_at) VALUES (?,?,?,?)
         ON CONFLICT(user_id) DO UPDATE SET code_hash=excluded.code_hash,
           issued_by=excluded.issued_by, expires_at=excluded.expires_at",
        params![uid, hash_token(&code), issued_by, ends],
    )?;
    let (what, on) = (audit::PASSKEY_CODE, Some("user"));
    audit::log(c, issued_by, what, on, Some(uid), None)?;
    Ok(code)
}

fn hash_typed(code: &str) -> String {
    hash_token(&in_groups(&plain_code(code)))
}

/// Whose code it is, and whether it only adds a passkey: one made for oneself
/// does. Those who were administrators when it was made still have to be.
fn find(c: &Connection, hash: &str) -> Result<(i64, bool)> {
    let sql = "SELECT user_id, issued_by FROM passkey_codes WHERE code_hash=? AND expires_at > ?";
    let now = clock::sqlite(clock::now());
    let row = c.query_row(sql, params![hash, now], |r| Ok((r.get(0)?, r.get(1)?)));
    let found: Option<(i64, Option<i64>)> = row.optional()?;
    if let Some((uid, by)) = found {
        let admins = perm::system_admins(c)?;
        if admins.contains(&uid) && by.is_none_or(|by| admins.contains(&by)) {
            return Ok((uid, by == Some(uid)));
        }
    }
    Err(Error::invalid(NOT_VALID))
}

fn to_use(hash: &str, origin: &str) -> String {
    format!("use code {hash} at {origin}")
}

/// `by` has signed with `passkey`. All that may have changed since the request
/// began is asked again.
pub(super) fn issue_agreed(c: &Connection, by: &Claims, passkey: &str, uid: i64) -> Result<String> {
    still_agreed(c, by, passkey)?;
    let admins = perm::system_admins(c)?;
    if !admins.contains(&by.uid) {
        return Err(Error::forbidden());
    }
    if !admins.contains(&uid) {
        let why = "one-time codes are for active system administrators";
        return Err(Error::invalid(why));
    }
    issue_code(c, uid, Some(by.uid))
}

impl Auth {
    /// Makes a code for `uid`, asked for by the administrator `by`, whose own
    /// passkey has to have signed for this very account.
    pub async fn code_for(
        &self,
        origin: &str,
        by: &Claims,
        uid: i64,
        signed: PasskeyAssertion,
    ) -> Result<String> {
        let what = SignFor::Code { user: uid };
        let passkey = self.agreed(origin, by, what, signed).await?;
        let by = by.clone();
        self.db
            .write_tx(move |c| issue_agreed(c, &by, &passkey, uid))
            .await
    }

    /// Whose passkey the code is for, and what to ask the browser.
    pub async fn ask_with_code(
        &self,
        origin: &str,
        code: &str,
        ip: &str,
    ) -> Result<PasskeyCodeStart> {
        let hash = hash_typed(code);
        let challenge = self.challenges.issue(&to_use(&hash, origin));
        let origin = origin.to_string();
        let answer = self.db.read(move |c| {
            let (uid, adds) = find(c, &hash)?;
            Ok(PasskeyCodeStart {
                username: get_user(c, uid)?.username,
                adds,
                options: new_options(c, &origin, uid, adds, challenge)?,
            })
        });
        self.if_valid(ip, answer).await
    }

    /// Stores the passkey that was made, and signs in with it.
    pub async fn use_code(
        &self,
        origin: &str,
        with: PasskeyCodeUse,
        ip: &str,
    ) -> Result<LoginOutcome> {
        let hash = hash_typed(&with.code);
        let name = valid_name(&with.new.name)?.to_string();
        let asked = hash.clone();
        self.if_valid(ip, self.db.read(move |c| find(c, &asked)))
            .await?;
        let (key, _) = self.check_new_passkey(origin, &with.new, &[to_use(&hash, origin)])?;
        let (id, from) = (key.id.clone(), ip.to_string());
        let stored = self.db.write_tx(move |c| {
            let (uid, adds) = find(c, &hash)?;
            // Not twice, though `recover-admin` writes beside us (PostgreSQL).
            if c.execute("DELETE FROM passkey_codes WHERE code_hash=?", [&hash])? != 1 {
                return Err(Error::invalid(NOT_VALID));
            }
            let removed = if adds {
                0
            } else {
                revoke_sessions(c, uid)?;
                clear_passkeys(c, uid)?
            };
            insert_passkey(c, uid, &key, &name)?;
            let detail =
                json!({ "name": name, "origin": key.origin, "removed": removed, "ip": from });
            let (what, on) = (audit::PASSKEY_RECOVER, Some("user"));
            audit::log(c, Some(uid), what, on, Some(uid), Some(detail))?;
            Ok((uid, session_epoch(c, uid)?, get_user(c, uid)?.username))
        });
        let stored = stored.await;
        self.count_invalid(&limit_key(ip), &stored).await?;
        let (uid, epoch, username) = stored?;
        self.unlock(uid, &username);
        self.signed_in(uid, epoch, Proof::Passkey(id)).await
    }

    /// Looks up a code with `run`. Asked before and after, as in `throttled`.
    async fn if_valid<T>(
        &self,
        ip: &str,
        run: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
        let ip = &limit_key(ip);
        if !self.ip_limiter.allowed(ip) {
            return Err(Error::Locked);
        }
        let done = run.await;
        self.count_invalid(ip, &done).await?;
        if done.is_ok() && !self.ip_limiter.allowed(ip) {
            return Err(Error::Locked);
        }
        done
    }

    /// A code that is not valid counts for the address alone: under a key that
    /// all share, anybody could lock codes for all.
    async fn count_invalid<T>(&self, ip: &str, done: &Result<T>) -> Result<()> {
        if matches!(done, Err(Error::Invalid(m)) if m == NOT_VALID) {
            self.count_failure(&self.ip_limiter, ip, "", None, json!({ "ip": ip }))
                .await?;
        }
        Ok(())
    }
}
