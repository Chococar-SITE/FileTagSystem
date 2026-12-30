//! Signing in with a passkey (§6.5): the challenges, what is stored, and what
//! it takes to add one. What the browser sends is checked in `webauthn`.

use super::cbor::Checked;
use super::tokens::{hash_token, is_signed_in, revoke_other_sessions};
use super::webauthn::{self, Credential, ALGORITHMS};
use super::{policy, Auth, Claims, LoginOutcome, Proof};
use crate::db::{params, Connection, Row};
use crate::error::{Error, Result};
use crate::{audit, clock, crypto, perm};
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64URL;
use base64::Engine;
use filetag_shared::{
    passkey_domain, NewPasskey, PasskeyAssertion, PasskeyInfo, PasskeyStart, SignFor,
};
use hmac::{Hmac, KeyInit, Mac};
use rusqlite::OptionalExtension;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

/// For one account.
const MAX_PASSKEYS: i64 = 20;
const MAX_NAME: usize = 200;
/// Seconds a challenge is good for.
const TTL: u64 = 300;

const NOT_CHECKED: &str = "the passkey could not be checked; try again";

/// The challenges we give out. Nothing is kept of them before they are used, or
/// anybody could fill the memory by asking for many: a challenge is 16 random
/// bytes and when it ends, with a MAC over these and what it is for.
pub(super) struct Challenges {
    /// Of this process: none survives a restart.
    key: [u8; 32],
    /// Those used, until they end. Each took a passkey to get here.
    used: Mutex<HashMap<Vec<u8>, u64>>,
}

impl Challenges {
    pub fn new() -> Self {
        Challenges {
            key: crypto::generate_key(),
            used: Mutex::default(),
        }
    }

    fn mac(&self, start: &[u8], purpose: &str) -> Hmac<Sha256> {
        let mac = Hmac::<Sha256>::new_from_slice(&self.key).expect("any key length");
        mac.chain_update(start).chain_update(purpose)
    }

    fn issue_at(&self, purpose: &str, now: u64) -> Vec<u8> {
        let mut challenge = vec![0; 16];
        crypto::fill_random(&mut challenge);
        challenge.extend((now + TTL).to_be_bytes());
        let tag = self.mac(&challenge, purpose).finalize().into_bytes();
        challenge.extend(tag);
        challenge
    }

    /// Is this one of ours, for this purpose, in time, and used for the first
    /// time? It is used up then. Asked last, once all the rest is right.
    fn redeem_at(&self, challenge: &[u8], purpose: &str, now: u64) -> bool {
        let Some((start, tag)) = challenge.split_at_checked(24) else {
            return false;
        };
        if self.mac(start, purpose).verify_slice(tag).is_err() {
            return false;
        }
        let ends = u64::from_be_bytes(start[16..].try_into().expect("8 bytes"));
        // Too far ahead: the clock was set back.
        if !(now..=now + TTL).contains(&ends) {
            return false;
        }
        let mut used = self.used.lock().unwrap_or_else(PoisonError::into_inner);
        used.retain(|_, ends| *ends >= now);
        used.insert(start.to_vec(), ends).is_none()
    }

    pub fn issue(&self, purpose: &str) -> String {
        B64URL.encode(self.issue_at(purpose, now()))
    }

    fn redeem(&self, challenge: &[u8], purpose: &str) -> bool {
        self.redeem_at(challenge, purpose, now())
    }
}

fn now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |d| d.as_secs())
}

fn to_sign_in(origin: &str) -> String {
    format!("sign in at {origin}")
}

/// Bound to the session, and with its epoch to the password as well; and to
/// what has allowed it, the password or a passkey that `signed`: that counts
/// again when the new one is stored.
fn to_add(origin: &str, by: &Claims, signed: bool) -> String {
    let with = if signed { "passkey" } else { "password" };
    format!(
        "add with a {with} for {} {} {} at {origin}",
        by.uid, by.sep, by.sid
    )
}

/// For exactly this, asked for in this session.
fn to_agree(origin: &str, by: &Claims, what: SignFor) -> String {
    let what = match what {
        SignFor::Code { user } => format!("a code for {user}"),
        SignFor::Add => "another passkey".into(),
        SignFor::TurnOn => "passkeys for administrators".into(),
        SignFor::TwoFa => "two-step verification".into(),
        SignFor::Session => "being the same person".into(),
    };
    format!(
        "agree to {what}, {} {} {} at {origin}",
        by.uid, by.sep, by.sid
    )
}

/// What stands for the account on the device: the same for all its passkeys,
/// and saying nothing about it. Not the id, or a passkey made at another server
/// with the same name (`localhost`) would be overwritten by ours.
fn user_handle(uid: i64, created_at: &str) -> Vec<u8> {
    Sha256::digest(format!("filetag passkey user {uid} {created_at}")).to_vec()
}

/// A passkey, whose it is, and what else counts when it is used.
struct Known {
    row: i64,
    uid: i64,
    epoch: i64,
    handle: Vec<u8>,
    credential: Credential,
}

fn known(c: &Connection, credential_id: &str) -> Result<Option<Known>> {
    let sql =
        "SELECT p.id, p.user_id, u.session_epoch, COALESCE(u.created_at, ''), p.credential_id,
                      p.algorithm, p.public_key, p.origin, p.backup_eligible, p.sign_count
               FROM user_passkeys p JOIN users u ON u.id = p.user_id
               WHERE p.credential_id=? AND u.is_active";
    let read = |r: &Row| {
        let uid = r.get(1)?;
        Ok(Known {
            row: r.get(0)?,
            uid,
            epoch: r.get(2)?,
            handle: user_handle(uid, &r.get::<_, String>(3)?),
            credential: Credential {
                id: r.get(4)?,
                algorithm: r.get(5)?,
                public_key: r.get(6)?,
                origin: r.get(7)?,
                backup_eligible: r.get(8)?,
                sign_count: r.get(9)?,
            },
        })
    };
    Ok(c.query_row(sql, [credential_id], read).optional()?)
}

pub fn list_passkeys(c: &Connection, uid: i64) -> Result<Vec<PasskeyInfo>> {
    let mut st = c.prepare(
        "SELECT id, name, origin, created_at, last_used_at FROM user_passkeys
         WHERE user_id=? ORDER BY id",
    )?;
    let rows = st.query_map([uid], |r| {
        Ok(PasskeyInfo {
            id: r.get(0)?,
            name: r.get(1)?,
            origin: r.get(2)?,
            created_at: r.get(3)?,
            last_used_at: r.get(4)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub(super) fn valid_name(name: &str) -> Result<&str> {
    let name = name.trim();
    if name.is_empty() {
        return Err(Error::invalid("name required"));
    }
    if name.chars().count() > MAX_NAME {
        return Err(Error::invalid("name too long"));
    }
    Ok(name)
}

/// `NotFound` for anybody else's, as with [`remove_passkey`].
pub fn rename_passkey(c: &Connection, uid: i64, id: i64, name: &str) -> Result<()> {
    let sql = "UPDATE user_passkeys SET name=? WHERE id=? AND user_id=?";
    match c.execute(sql, params![valid_name(name)?, id, uid])? {
        0 => Err(Error::NotFound),
        _ => Ok(()),
    }
}

/// Signs out the other devices too: if the passkey was somebody else's, they may
/// be signed in with it, or have made a one-time code with it. An administrator
/// who needs one keeps one, whatever address it is for. Without any left, what
/// this session has proven no longer counts either.
pub fn remove_passkey(c: &Connection, by: &Claims, id: i64) -> Result<()> {
    let uid = by.uid;
    let sql = "SELECT name FROM user_passkeys WHERE id=? AND user_id=?";
    let name: String = c.query_row(sql, [id, uid], |r| r.get(0))?;
    c.execute("DELETE FROM user_passkeys WHERE id=?", [id])?;
    if !policy::has_passkey(c, uid)? {
        if policy::in_force(c)? && perm::is_system_admin(c, uid)? {
            return Err(Error::conflict(
                "an administrator needs at least one passkey",
            ));
        }
        c.execute(
            "UPDATE user_sessions SET passkey_at=NULL WHERE user_id=?",
            [uid],
        )?;
    }
    revoke_other_sessions(c, uid, Some(&by.sid))?;
    let detail = Some(json!({ "name": name }));
    audit::log(
        c,
        Some(uid),
        audit::PASSKEY_REMOVE,
        Some("user"),
        Some(uid),
        detail,
    )
}

/// Is it still there? `id`: the credential id of one that was checked.
pub(super) fn has_passkey(c: &Connection, uid: i64, id: &str) -> Result<bool> {
    let sql = "SELECT EXISTS (SELECT 1 FROM user_passkeys WHERE credential_id=? AND user_id=?)";
    Ok(c.query_row(sql, params![id, uid], |r| r.get(0))?)
}

/// `by` has signed with `passkey` (see [`Auth::agreed`]): are they still signed
/// in, and is it still there? For the transaction that writes what they agreed to.
pub(super) fn still_agreed(c: &Connection, by: &Claims, passkey: &str) -> Result<()> {
    if !is_signed_in(c, by)? {
        return Err(Error::Unauthorized);
    }
    if !has_passkey(c, by.uid, passkey)? {
        return Err(Error::invalid(NOT_CHECKED));
    }
    Ok(())
}

/// Removes all of an account's, for whoever gets it back to its owner: one of
/// them may be somebody else's. Returns how many there were. The one-time code
/// first: with PostgreSQL, one being used just now is waited for, and its
/// passkey removed as well.
pub fn clear_passkeys(c: &Connection, uid: i64) -> Result<usize> {
    c.execute("DELETE FROM passkey_codes WHERE user_id=?", [uid])?;
    Ok(c.execute("DELETE FROM user_passkeys WHERE user_id=?", [uid])?)
}

impl Auth {
    /// Asks for any passkey of this site; the device shows which there are. We
    /// name none, as that would tell who has an account.
    pub fn ask_for_passkey(&self, origin: &str) -> Result<Value> {
        self.sign_options(origin, &to_sign_in(origin))
    }

    fn sign_options(&self, origin: &str, purpose: &str) -> Result<Value> {
        Ok(json!({
            "challenge": self.challenges.issue(purpose),
            "rpId": domain(origin)?,
            "timeout": TTL * 1000,
            "userVerification": "required",
        }))
    }

    /// Asks for one of the caller's own passkeys, to agree to `what`: for what a
    /// session alone, which may be a stolen cookie, is not enough.
    pub async fn ask_to_agree(&self, origin: &str, by: &Claims, what: SignFor) -> Result<Value> {
        let mut options = self.sign_options(origin, &to_agree(origin, by, what))?;
        let (uid, here) = (by.uid, origin.to_string());
        let mine = self.db.read(move |c| credentials_at(c, uid, &here)).await?;
        if mine.is_empty() {
            return Err(Error::conflict("you have no passkey for this address"));
        }
        options["allowCredentials"] = mine.into();
        Ok(options)
    }

    /// Has the caller agreed to `what`, just now? Failures are counted like
    /// those of a password. Returns the credential id: what is written then has
    /// to ask again whether the passkey is still there ([`still_agreed`]).
    pub(super) async fn agreed(
        &self,
        origin: &str,
        by: &Claims,
        what: SignFor,
        signed: PasskeyAssertion,
    ) -> Result<String> {
        let id = signed.id.clone();
        let purpose = to_agree(origin, by, what);
        let check = async {
            let checked = self.check_passkey(origin, signed, &purpose, Some(by.uid));
            let checked = checked.await?;
            if let Err(why) = &checked {
                tracing::info!("passkey refused: {why}");
            }
            Ok(checked.is_ok())
        };
        if !self.throttled("passkey", by.uid, check).await? {
            return Err(Error::invalid(NOT_CHECKED));
        }
        Ok(id)
    }

    /// Signs in without a password. The device has checked who uses it (by PIN
    /// or fingerprint), so it stands for both factors. Limits and lockouts are
    /// those of [`Auth::login`], with the passkey in place of the user name.
    pub async fn login_with_passkey(
        &self,
        origin: &str,
        signed: PasskeyAssertion,
        ip: &str,
    ) -> Result<LoginOutcome> {
        let ip = &crate::ratelimit::limit_key(ip);
        // Longer than any user name.
        let which = &format!("passkey {}", hash_token(&signed.id));
        if self.locked(which, ip) {
            return Err(Error::Locked);
        }
        let purpose = to_sign_in(origin);
        let done = match self.check_passkey(origin, signed, &purpose, None).await? {
            Ok((uid, epoch, id)) => self.signed_in(uid, epoch, Proof::Passkey(id)).await,
            Err(why) => {
                tracing::info!("passkey refused: {why}");
                Err(Error::InvalidCredentials)
            }
        };
        match &done {
            // Even if it is locked by now, unlike a password: as in `throttled`.
            Ok(_) => self.limiter.reset(&super::pair(which, ip)),
            Err(Error::InvalidCredentials) => {
                self.failed(which, ip, "", json!({ "passkey": true }))
                    .await?
            }
            Err(_) => {}
        }
        done
    }

    /// Whose it is, in which session epoch, and its credential id. `owner`: who
    /// it has to be, if that is known.
    async fn check_passkey(
        &self,
        origin: &str,
        signed: PasskeyAssertion,
        purpose: &str,
        owner: Option<i64>,
    ) -> Result<Checked<(i64, i64, String)>> {
        let id = signed.id.clone();
        let Some(k) = self.db.read(move |c| known(c, &id)).await? else {
            return Ok(Err("not known, or the account is deactivated"));
        };
        let handle = match owner {
            Some(uid) if uid != k.uid => return Ok(Err("another user's")),
            // Asked for by its id, a device need not say whose it is.
            Some(_) if signed.user_handle.is_empty() => &[],
            _ => &k.handle[..],
        };
        let answer = match webauthn::assertion(&signed, origin, &k.credential, handle) {
            Ok(answer) => answer,
            Err(why) => return Ok(Err(why)),
        };
        if !self.challenges.redeem(&answer.challenge, purpose) {
            return Ok(Err("challenge: too old, used before, or not ours"));
        }
        // Again: it may have been used, or removed, at the same time.
        let used = self
            .db
            .write(move |c| {
                Ok(c.execute(
                    "UPDATE user_passkeys SET sign_count=?1, last_used_at=CURRENT_TIMESTAMP
                     WHERE id=?2 AND (sign_count < ?1 OR (sign_count = 0 AND ?1 = 0))",
                    params![answer.about, k.row],
                )?)
            })
            .await?;
        Ok(match used {
            0 => Err("used or removed meanwhile"),
            _ => Ok((k.uid, k.epoch, k.credential.id)),
        })
    }

    /// The first step of adding a passkey: checks the password, and the second
    /// factor if that is on; for administrators who need a passkey, a signature
    /// with one there is instead. A passkey replaces both, so without them somebody else's session is not enough to
    /// get one.
    pub async fn ask_for_new_passkey(
        &self,
        origin: &str,
        by: &Claims,
        with: &PasskeyStart,
        ip: &str,
    ) -> Result<Value> {
        domain(origin)?;
        let uid = by.uid;
        if let Some(signed) = &with.signed {
            let may = self.db.read(move |c| policy::passkey_to_add(c, uid));
            if !may.await? {
                return Err(Error::invalid("adding a passkey takes the password"));
            }
            self.agreed(origin, by, SignFor::Add, signed.clone())
                .await?;
        } else {
            self.db
                .read(move |c| policy::password_is_enough_to_add(c, uid))
                .await?;
            self.confirm_password(uid, &with.password, ip).await?;
            if self.twofa_enabled(uid).await? {
                self.confirm_twofa(uid, &with.code).await?;
            }
        }
        let purpose = to_add(origin, by, with.signed.is_some());
        let challenge = self.challenges.issue(&purpose);
        let here = origin.to_string();
        self.db
            .read(move |c| new_options(c, &here, uid, true, challenge))
            .await
    }

    /// What the browser made, and for which of these purposes.
    pub(super) fn check_new_passkey(
        &self,
        origin: &str,
        new: &NewPasskey,
        purposes: &[String],
    ) -> Result<(Credential, usize)> {
        let refused = |why| {
            tracing::info!("new passkey refused: {why}");
            Error::invalid(NOT_CHECKED)
        };
        let answer = webauthn::registration(new, origin).map_err(refused)?;
        let ours = |purpose: &String| self.challenges.redeem(&answer.challenge, purpose);
        match purposes.iter().position(ours) {
            Some(which) => Ok((answer.about, which)),
            None => Err(refused("challenge: too old, used before, or not ours")),
        }
    }

    pub async fn add_passkey(&self, origin: &str, by: &Claims, new: &NewPasskey) -> Result<()> {
        let name = valid_name(&new.name)?.to_string();
        let purposes = [false, true].map(|signed| to_add(origin, by, signed));
        let (key, which) = self.check_new_passkey(origin, new, &purposes)?;
        let signed = which == 1;
        let by = by.clone();
        self.db
            .write_tx(move |c| {
                // The password was reset, the account deactivated, or this
                // device signed out, just now.
                if !is_signed_in(c, &by)? {
                    return Err(Error::Unauthorized);
                }
                let uid = by.uid;
                // Again: this may have come into force, or the account become
                // an administrator, since it was asked for.
                if !signed {
                    policy::password_is_enough_to_add(c, uid)?;
                }
                insert_passkey(c, uid, &key, &name)?;
                now_proven(c, &by.sid)?;
                let detail = Some(json!({ "name": name, "origin": key.origin }));
                audit::log(
                    c,
                    Some(uid),
                    audit::PASSKEY_ADD,
                    Some("user"),
                    Some(uid),
                    detail,
                )
            })
            .await
    }

    /// It is still the same person who is signed in: what the page asks for
    /// before an important change.
    pub async fn confirm_session(
        &self,
        origin: &str,
        by: &Claims,
        signed: PasskeyAssertion,
    ) -> Result<()> {
        let passkey = self.agreed(origin, by, SignFor::Session, signed).await?;
        let by = by.clone();
        self.db
            .write_tx(move |c| {
                still_agreed(c, &by, &passkey)?;
                now_proven(c, &by.sid)
            })
            .await
    }

    /// From now on system administrators sign in only with a passkey. Asked for
    /// by the administrator `by`, who has to sign with one: so there is one that
    /// works.
    pub async fn turn_on_policy(
        &self,
        origin: &str,
        by: &Claims,
        signed: PasskeyAssertion,
    ) -> Result<()> {
        let passkey = self.agreed(origin, by, SignFor::TurnOn, signed).await?;
        let by = by.clone();
        self.db
            .write_tx(move |c| {
                still_agreed(c, &by, &passkey)?;
                if !perm::is_system_admin(c, by.uid)? {
                    return Err(Error::forbidden());
                }
                policy::turn_on(c, by.uid)?;
                now_proven(c, &by.sid)
            })
            .await
    }
}

/// The session has proven a passkey just now, which counts for some minutes
/// ([`super::Principal::is_fresh`]).
/// By our clock, not the database's: PostgreSQL may run on another machine.
fn now_proven(c: &Connection, sid: &str) -> Result<()> {
    let sql = "UPDATE user_sessions SET passkey_at=? WHERE id=?";
    c.execute(sql, params![clock::sqlite(clock::now()), sid])?;
    Ok(())
}

fn domain(origin: &str) -> Result<&str> {
    passkey_domain(origin)
        .ok_or_else(|| Error::invalid("passkeys need https and a name instead of an IP address"))
}

/// The passkeys of `uid` for this address, the way browsers want them.
fn credentials_at(c: &Connection, uid: i64, origin: &str) -> Result<Vec<Value>> {
    let sql = "SELECT credential_id FROM user_passkeys WHERE user_id=? AND origin=?";
    let entry = |r: &Row| Ok(json!({ "type": "public-key", "id": r.get::<_, String>(0)? }));
    let mut st = c.prepare(sql)?;
    let rows = st.query_map(params![uid, origin], entry)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// What to ask the browser for, for a new passkey of `uid`. `adds`: next to
/// those there are, not in place of them.
pub(super) fn new_options(
    c: &Connection,
    origin: &str,
    uid: i64,
    adds: bool,
    challenge: String,
) -> Result<Value> {
    let sql = "SELECT username, COALESCE(created_at, '') FROM users WHERE id=?";
    let (name, created_at): (String, String) =
        c.query_row(sql, [uid], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let mut known = Vec::new();
    if adds {
        has_room(c, uid)?;
        known = credentials_at(c, uid, origin)?;
    }
    Ok(json!({
        "rp": { "id": domain(origin)?, "name": "FileTag" },
        "user": {
            "id": B64URL.encode(user_handle(uid, &created_at)),
            "name": name,
            "displayName": name,
        },
        "challenge": challenge,
        "pubKeyCredParams": ALGORITHMS.map(|alg| json!({ "type": "public-key", "alg": alg })),
        "timeout": TTL * 1000,
        // Not twice on the same device. One made at another port does not
        // work here, so the device may replace it.
        "excludeCredentials": known,
        "authenticatorSelection": {
            "residentKey": "required",
            "requireResidentKey": true,
            "userVerification": "required",
        },
        "attestation": "none",
    }))
}

pub(super) fn insert_passkey(c: &Connection, uid: i64, key: &Credential, name: &str) -> Result<()> {
    has_room(c, uid)?;
    c.insert(
        "INSERT INTO user_passkeys(user_id, credential_id, algorithm, public_key,
                                   origin, backup_eligible, sign_count, name)
         VALUES (?,?,?,?,?,?,?,?)",
        params![
            uid,
            key.id,
            key.algorithm,
            key.public_key,
            key.origin,
            key.backup_eligible,
            key.sign_count,
            name
        ],
    )
    .map_err(|e| match e {
        rusqlite::Error::SqliteFailure(f, _)
            if f.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            Error::conflict("this passkey exists already")
        }
        e => e.into(),
    })?;
    policy::passkey_stored(c, uid, &key.origin)
}

fn has_room(c: &Connection, uid: i64) -> Result<()> {
    let sql = "SELECT count(*) FROM user_passkeys WHERE user_id=?";
    if c.query_row(sql, [uid], |r| r.get::<_, i64>(0))? >= MAX_PASSKEYS {
        return Err(Error::conflict("at most 20 passkeys per account"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::webauthn::authenticator::Authenticator;
    use super::*;
    use crate::auth::codes::issue_agreed;
    use crate::auth::{create_user, test_auth, test_password};
    use crate::db::test_db;

    #[test]
    fn a_challenge_works_once_in_time_and_for_its_purpose() {
        let (c, other) = (Challenges::new(), Challenges::new());
        let t = 1_800_000_000;
        let a = c.issue_at("a", t);
        assert_ne!(a, c.issue_at("a", t));
        assert!(!c.redeem_at(&a, "b", t));
        assert!(!other.redeem_at(&a, "a", t));
        assert!(!c.redeem_at(&a, "a", t + TTL + 1), "too late");
        assert!(!c.redeem_at(&a, "a", t - 1), "from the future");
        for i in 0..a.len() {
            let mut bad = a.clone();
            bad[i] ^= 1;
            assert!(!c.redeem_at(&bad, "a", t), "byte {i}");
            assert!(!c.redeem_at(&a[..i], "a", t), "the first {i} bytes");
        }
        assert!(c.redeem_at(&a, "a", t + TTL));
        assert!(!c.redeem_at(&a, "a", t + TTL), "again");
        // What has ended is forgotten.
        assert!(c.redeem_at(&c.issue_at("a", t + 1000), "a", t + 1000));
        assert_eq!(c.used.lock().unwrap().len(), 1);
    }

    #[test]
    fn the_user_handle_says_nothing_and_stays() {
        let h = user_handle(1, "2026-01-01 00:00:00");
        assert_eq!(h.len(), 32); // 64 at most
        assert_eq!(h, user_handle(1, "2026-01-01 00:00:00"));
        assert_ne!(h, user_handle(1, "2026-01-01 00:00:01"));
        assert_ne!(h, user_handle(2, "2026-01-01 00:00:00"));
    }

    /// Of a passkey removed while somebody uses it, no session is left, nor a
    /// one-time code.
    #[tokio::test]
    async fn one_checked_before_it_was_removed_no_longer_counts() {
        const HERE: &str = "https://files.example";
        let (_d, db) = test_db();
        let auth = test_auth(&db);
        let pass = test_password();
        let uid = db
            .write_sync(|c| {
                c.execute_batch(
                    "INSERT INTO permissions(principal_type, principal_id, resource_type, can_admin)
                     VALUES ('user', 1, 'system', TRUE)",
                )?;
                create_user(c, "owner", "o@x", &pass)
            })
            .unwrap();
        let (access, _) = auth.issue_tokens(uid, 0, Proof::Password).await.unwrap();
        let by = auth.jwt.verify(&access).unwrap();
        let with = PasskeyStart {
            password: pass.clone(),
            ..Default::default()
        };
        let mut device = Authenticator::new(HERE, -7);
        for removed in [false, true] {
            let options = auth
                .ask_for_new_passkey(HERE, &by, &with, "::1")
                .await
                .unwrap();
            device.id[0] ^= 1;
            let new = serde_json::from_value(device.create(&options)).unwrap();
            auth.add_passkey(HERE, &by, &new).await.unwrap();
            let signed = device.get(&auth.ask_for_passkey(HERE).unwrap());
            let signed = serde_json::from_value(signed).unwrap();
            let checked = auth
                .check_passkey(HERE, signed, &to_sign_in(HERE), None)
                .await
                .unwrap();
            let (uid, epoch, id) = checked.unwrap();
            let what = SignFor::Code { user: uid };
            let signed = device.get(&auth.ask_to_agree(HERE, &by, what).await.unwrap());
            let signed = serde_json::from_value(signed).unwrap();
            let agreed = auth.agreed(HERE, &by, what, signed).await.unwrap();
            if removed {
                let last = |c: &Connection| Ok(list_passkeys(c, uid)?.pop().unwrap().id);
                let id = db.read_sync(last).unwrap();
                db.write_tx_sync(|c| remove_passkey(c, &by, id)).unwrap();
            }
            let out = auth.signed_in(uid, epoch, Proof::Passkey(id)).await;
            let refused = matches!(out, Err(Error::InvalidCredentials));
            assert_eq!(refused, removed);
            let code = db.write_tx_sync(|c| issue_agreed(c, &by, &agreed, uid));
            let refused = matches!(code, Err(Error::Invalid(why)) if why == NOT_CHECKED);
            assert_eq!(refused, removed);
        }
        let left = db.read_sync(|c| crate::auth::list_sessions(c, uid, None));
        assert_eq!(left.unwrap().len(), 1, "the one that removed it");
    }
}
