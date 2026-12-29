//! Refresh tokens: stored hashed, rotated on every use; reuse of a rotated
//! token revokes its whole family (theft detection, §6.4) — except right after
//! the rotation, when parallel requests, a second tab or a lost response
//! legitimately repeat it. Such a repeat gets the SAME successor, so no second
//! chain appears. It is derived with a server key from the token and from the
//! client that sent it (its address as the rate limit sees it, and its
//! browser): for anybody else it is another one, which makes theirs a reuse
//! like any other, whether they come just after the owner or just before. A
//! thief at the owner's address who names the same browser is not told apart
//! in that time. A family that ends by a reuse goes into the audit log. Each
//! family is one signed-in device (`user_sessions`), which its owner can list
//! and sign out individually.

use super::passkey::has_passkey;
use super::users::is_current;
use super::{policy, Auth, Claims};
use crate::audit;
use crate::clock;
use crate::db::{params, Connection};
use crate::error::{Error, Result};
use crate::ratelimit::limit_key;
use filetag_shared::SessionInfo;
use rusqlite::OptionalExtension;
use serde_json::json;
use sha2::{Digest, Sha256};

/// What a new session comes from.
pub enum Proof {
    /// The password, GitHub or Google, with the second factor if that is on.
    Password,
    /// A passkey: its credential id.
    Passkey(String),
    /// Another session, which has ended, and when that had proven a passkey.
    Session { passkey_at: Option<String> },
}

/// How long a just-rotated token may be repeated (SQLite datetime modifier).
pub(super) const RETRY_WINDOW: clock::Duration = clock::Duration::seconds(20);

/// How often. Every open tab sends one when the computer wakes up, and a page
/// from before they were sent together, one for each request it has under way.
pub(super) const MAX_RETRIES: u32 = 50;

pub(crate) fn random_token() -> String {
    let mut b = [0u8; 32];
    crate::crypto::fill_random(&mut b);
    hex::encode(b)
}

/// A key for `successor`, separated from the JWT signing key it comes from.
pub(crate) fn derive_refresh_key(jwt_key: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"filetag refresh-token successor v1\0");
    h.update(jwt_key);
    h.finalize().into()
}

/// Ends one session: its refresh tokens and (via `sid`) its access tokens.
/// False if it had ended before.
pub(crate) fn revoke_family(c: &Connection, family: &str) -> Result<bool> {
    let tokens = c.execute(
        "UPDATE refresh_tokens SET revoked_at=CURRENT_TIMESTAMP WHERE family_id=? AND revoked_at IS NULL",
        [family],
    )?;
    c.execute(
        "UPDATE user_sessions SET revoked_at=CURRENT_TIMESTAMP WHERE id=? AND revoked_at IS NULL",
        [family],
    )?;
    Ok(tokens > 0)
}

/// The session (refresh family) a refresh token belongs to.
pub fn session_of_refresh(c: &Connection, refresh: &str) -> Result<Option<String>> {
    Ok(c.query_row(
        "SELECT family_id FROM refresh_tokens WHERE token_hash=?",
        [hash_token(refresh)],
        |r| r.get(0),
    )
    .optional()?)
}

/// Is the session that `by` came with still signed in? For what gives a way in:
/// the check when a request starts is not enough, as whoever sends it can take
/// their time with the rest of it, until after their session was ended.
pub(super) fn is_signed_in(c: &Connection, by: &Claims) -> Result<bool> {
    let sql = "SELECT EXISTS (SELECT 1 FROM user_sessions
                              WHERE id=? AND user_id=? AND revoked_at IS NULL)";
    Ok(
        is_current(c, by.uid, by.sep)?
            && c.query_row(sql, params![by.sid, by.uid], |r| r.get(0))?,
    )
}

/// Has the session of this refresh token proven a passkey?
pub fn is_proven(c: &Connection, refresh: &str) -> Result<bool> {
    let sql = "SELECT EXISTS (SELECT 1 FROM user_sessions s
                              JOIN refresh_tokens t ON t.family_id=s.id
                              WHERE t.token_hash=? AND s.passkey_at IS NOT NULL)";
    Ok(c.query_row(sql, [hash_token(refresh)], |r| r.get(0))?)
}

/// Records where a freshly signed-in session comes from (shown to its owner).
pub fn describe_session(c: &Connection, refresh: &str, ip: &str, user_agent: &str) -> Result<()> {
    let ua: String = user_agent.chars().take(256).collect();
    c.execute(
        "UPDATE user_sessions SET ip=?, user_agent=?
         WHERE id=(SELECT family_id FROM refresh_tokens WHERE token_hash=?)",
        params![ip, ua, hash_token(refresh)],
    )?;
    Ok(())
}

/// The user's live sessions, most recently used first; `current` marks the
/// one whose refresh token is `current_refresh`.
pub fn list_sessions(
    c: &Connection,
    uid: i64,
    current_refresh: Option<&str>,
) -> Result<Vec<SessionInfo>> {
    let current = match current_refresh {
        Some(r) => session_of_refresh(c, r)?,
        None => None,
    };
    let now = clock::rfc3339(clock::now());
    let mut st = c.prepare(
        "SELECT s.id, s.created_at, s.last_seen_at, s.ip, s.user_agent FROM user_sessions s
         WHERE s.user_id=? AND s.revoked_at IS NULL
           AND EXISTS (SELECT 1 FROM refresh_tokens t WHERE t.family_id=s.id
                       AND t.revoked_at IS NULL AND t.expires_at > ?)
         ORDER BY s.last_seen_at DESC, s.created_at DESC",
    )?;
    let rows = st.query_map(params![uid, now], |r| {
        Ok(SessionInfo {
            id: r.get(0)?,
            created_at: r.get(1)?,
            last_seen_at: r.get(2)?,
            ip: r.get(3)?,
            user_agent: r.get(4)?,
            current: false,
        })
    })?;
    let mut out = Vec::new();
    for s in rows {
        let mut s = s?;
        s.current = current.as_deref() == Some(s.id.as_str());
        out.push(s);
    }
    Ok(out)
}

/// How many sessions were signed out, and how many one-time codes ended.
pub type Ended = (i64, i64);

/// Signs out one of the user's own sessions; `NotFound` for anyone else's.
/// The one-time codes they made end too: whoever is put out may have made them.
/// No session is counted if it had ended before.
pub fn revoke_session(c: &Connection, uid: i64, sid: &str) -> Result<Ended> {
    if sid.contains('\0') {
        return Err(Error::NotFound); // PostgreSQL would call it an error
    }
    let owner: Option<i64> = c
        .query_row("SELECT user_id FROM user_sessions WHERE id=?", [sid], |r| {
            r.get(0)
        })
        .optional()?;
    if owner != Some(uid) {
        return Err(Error::NotFound);
    }
    let codes = c.execute("DELETE FROM passkey_codes WHERE issued_by=?", [uid])?;
    Ok((revoke_family(c, sid)?.into(), codes as i64))
}

/// Signs out all of the user's sessions but `keep`, and ends the one-time codes
/// they made, as [`revoke_session`] does.
pub fn revoke_other_sessions(c: &Connection, uid: i64, keep: Option<&str>) -> Result<Ended> {
    let codes = c.execute("DELETE FROM passkey_codes WHERE issued_by=?", [uid])?;
    let mut n = 0;
    for s in list_sessions(c, uid, None)? {
        if Some(s.id.as_str()) != keep {
            revoke_family(c, &s.id)?;
            n += 1;
        }
    }
    Ok((n, codes as i64))
}

pub(crate) fn hash_token(t: &str) -> String {
    hex::encode(Sha256::digest(t.as_bytes()))
}

impl Auth {
    fn insert_refresh(&self, c: &Connection, uid: i64, family: &str, tok: &str) -> Result<()> {
        let exp =
            clock::now() + clock::Duration::try_from(self.refresh_ttl).map_err(Error::internal)?;
        c.execute(
            "INSERT INTO refresh_tokens(user_id, token_hash, family_id, expires_at) VALUES (?,?,?,?)",
            params![uid, hash_token(tok), family, clock::rfc3339(exp)],
        )?;
        Ok(())
    }

    /// The token that replaces `tok` when the client at `ip` with this
    /// `browser` rotates it: unguessable without the server key, but the same
    /// every time.
    fn successor(&self, tok: &str, ip: &str, browser: &str) -> String {
        use hmac::{Hmac, KeyInit, Mac};
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.refresh_key).expect("any key length");
        mac.update(tok.as_bytes());
        mac.update(b"\0"); // not in a token
        mac.update(limit_key(ip).as_bytes());
        mac.update(b"\n"); // not in an address
        mac.update(browser.as_bytes());
        hex::encode(mac.finalize().into_bytes())
    }

    /// Counts one more repeat of `tok`; false if those were too many.
    fn may_repeat(&self, tok: &str) -> bool {
        let key = hash_token(tok);
        let may = self.repeats.allowed(&key);
        self.repeats.fail(&key);
        may
    }

    /// Was `tok` rotated moments ago, with its successor still unused? (False
    /// after a logout, which revokes the successor too.)
    fn just_rotated(c: &Connection, id: i64, family: &str, successor: &str) -> Result<bool> {
        let since = clock::sqlite(clock::now() - RETRY_WINDOW);
        Ok(c.query_row(
            "SELECT EXISTS (SELECT 1 FROM refresh_tokens t JOIN refresh_tokens s
                            ON s.token_hash=?3 AND s.family_id=?2 AND s.revoked_at IS NULL
                            WHERE t.id=?1 AND t.revoked_at >= ?4)",
            params![id, family, hash_token(successor), since],
            |r| r.get(0),
        )?)
    }

    /// A fresh access + refresh pair in a new family, for somebody whose
    /// password or code was checked in session epoch `epoch`. If their
    /// sessions were ended meanwhile, that one must not outlive them; nor the
    /// passkey it comes from, if that was removed. The password may no longer
    /// be enough either, for somebody who was asked for a code before.
    pub async fn issue_tokens(
        &self,
        uid: i64,
        epoch: i64,
        proof: Proof,
    ) -> Result<(String, String)> {
        let family = random_token();
        let refresh = random_token();
        let hash = hash_token(&refresh);
        let exp = clock::rfc3339(
            clock::now() + clock::Duration::try_from(self.refresh_ttl).map_err(Error::internal)?,
        );
        let jwt = self.jwt.clone();
        let access = self
            .db
            .write_tx(move |c| {
                if !is_current(c, uid, epoch)? {
                    return Err(Error::InvalidCredentials);
                }
                let passkey_at = match proof {
                    Proof::Password if policy::passkey_only(c, uid)? => {
                        return Err(Error::InvalidCredentials);
                    }
                    Proof::Password => None,
                    Proof::Passkey(id) => {
                        if !has_passkey(c, uid, &id)? {
                            return Err(Error::InvalidCredentials);
                        }
                        Some(clock::sqlite(clock::now()))
                    }
                    Proof::Session { passkey_at } => passkey_at,
                };
                c.execute(
                    "INSERT INTO user_sessions(id, user_id, passkey_at) VALUES (?,?,?)",
                    params![family, uid, passkey_at],
                )?;
                c.execute(
                    "INSERT INTO refresh_tokens(user_id, token_hash, family_id, expires_at) VALUES (?,?,?,?)",
                    params![uid, hash, family, exp],
                )?;
                jwt.issue(uid, epoch, &family)
            })
            .await?;
        Ok((access, refresh))
    }

    /// Validates and rotates a refresh token → (access, refresh, user id).
    /// `ip` and `browser` (its User-Agent) are who sends it: only they may
    /// repeat it.
    pub fn rotate_refresh(
        &self,
        c: &mut Connection,
        refresh: &str,
        (ip, browser): (&str, &str),
    ) -> Result<(String, String, i64)> {
        let tx = c.transaction()?;
        let row: Option<(i64, i64, String, Option<String>, String)> = tx
            .query_row(
                "SELECT id, user_id, family_id, revoked_at, expires_at FROM refresh_tokens WHERE token_hash=?",
                [hash_token(refresh)],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;
        let Some((id, uid, family, revoked, expires)) = row else {
            return Err(Error::Unauthorized);
        };
        // Another client's successor is another token, which nobody was given.
        let new_refresh = self.successor(refresh, ip, browser);
        let retry = revoked.is_some()
            && Self::just_rotated(&tx, id, &family, &new_refresh)?
            && self.may_repeat(refresh);
        if revoked.is_some() && !retry {
            // Replay of a rotated token: assume theft, kill the family. Its
            // owner only sees the login page, so it goes on record; once, as
            // the token may come many more times.
            if revoke_family(&tx, &family)? {
                let (what, on) = (audit::SESSION_REPLAY, Some("user"));
                audit::log(&tx, Some(uid), what, on, Some(uid), Some(json!({"ip": ip})))?;
            }
            tx.commit()?;
            return Err(Error::Unauthorized);
        }
        let expired = clock::parse(&expires).is_none_or(|e| clock::now() > e);
        if expired {
            return Err(Error::Unauthorized);
        }
        let (active, epoch): (bool, i64) = tx.query_row(
            "SELECT is_active, session_epoch FROM users WHERE id=?",
            [uid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if !active {
            return Err(Error::Unauthorized);
        }
        if !retry {
            // By our clock, as `just_rotated` compares it: PostgreSQL may run
            // on another machine.
            tx.execute(
                "UPDATE refresh_tokens SET revoked_at=? WHERE id=?",
                params![clock::sqlite(clock::now()), id],
            )?;
            self.insert_refresh(&tx, uid, &family, &new_refresh)?;
        }
        // Families from before sessions were tracked get their row here.
        tx.execute(
            "INSERT INTO user_sessions(id, user_id) VALUES (?,?)
             ON CONFLICT(id) DO UPDATE SET last_seen_at=CURRENT_TIMESTAMP",
            params![family, uid],
        )?;
        let access = self.jwt.issue(uid, epoch, &family)?;
        tx.commit()?;
        Ok((access, new_refresh, uid))
    }

    /// Revokes the whole family of a refresh token.
    pub fn logout(&self, c: &Connection, refresh: &str) -> Result<()> {
        if let Some(family) = session_of_refresh(c, refresh)? {
            revoke_family(c, &family)?;
        }
        Ok(())
    }
}
