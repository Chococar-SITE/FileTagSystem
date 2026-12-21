//! Refresh tokens: random, stored hashed, rotated on every use; reuse of a
//! revoked token revokes its whole family (theft detection, §6.4). Each
//! family is one signed-in device (`user_sessions`), which its owner can list
//! and sign out individually.

use super::Auth;
use crate::clock;
use crate::error::{Error, Result};
use filetag_shared::SessionInfo;
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};

pub(crate) fn random_token() -> String {
    let mut b = [0u8; 32];
    crate::crypto::fill_random(&mut b);
    hex::encode(b)
}

fn session_epoch(c: &Connection, uid: i64) -> Result<i64> {
    Ok(
        c.query_row("SELECT session_epoch FROM users WHERE id=?", [uid], |r| {
            r.get(0)
        })?,
    )
}

/// Ends one session: its refresh tokens and (via `sid`) its access tokens.
pub(crate) fn revoke_family(c: &Connection, family: &str) -> Result<()> {
    c.execute(
        "UPDATE refresh_tokens SET revoked_at=CURRENT_TIMESTAMP WHERE family_id=? AND revoked_at IS NULL",
        [family],
    )?;
    c.execute(
        "UPDATE user_sessions SET revoked_at=CURRENT_TIMESTAMP WHERE id=? AND revoked_at IS NULL",
        [family],
    )?;
    Ok(())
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

/// Signs out one of the user's own sessions; `NotFound` for anyone else's.
pub fn revoke_session(c: &Connection, uid: i64, sid: &str) -> Result<()> {
    let owner: Option<i64> = c
        .query_row("SELECT user_id FROM user_sessions WHERE id=?", [sid], |r| {
            r.get(0)
        })
        .optional()?;
    if owner != Some(uid) {
        return Err(Error::NotFound);
    }
    revoke_family(c, sid)
}

pub(crate) fn hash_token(t: &str) -> String {
    hex::encode(Sha256::digest(t.as_bytes()))
}

impl Auth {
    fn insert_refresh(&self, c: &Connection, uid: i64, family: &str) -> Result<String> {
        let tok = random_token();
        let exp =
            clock::now() + clock::Duration::try_from(self.refresh_ttl).map_err(Error::internal)?;
        c.execute(
            "INSERT INTO refresh_tokens(user_id, token_hash, family_id, expires_at) VALUES (?,?,?,?)",
            params![uid, hash_token(&tok), family, clock::rfc3339(exp)],
        )?;
        Ok(tok)
    }

    /// A fresh access + refresh pair in a new family.
    pub async fn issue_tokens(&self, uid: i64) -> Result<(String, String)> {
        let family = random_token();
        let refresh = random_token();
        let hash = hash_token(&refresh);
        let exp = clock::rfc3339(
            clock::now() + clock::Duration::try_from(self.refresh_ttl).map_err(Error::internal)?,
        );
        let jwt = self.jwt.clone();
        let access = self
            .db
            .write(move |c| {
                c.execute(
                    "INSERT INTO user_sessions(id, user_id) VALUES (?,?)",
                    params![family, uid],
                )?;
                c.execute(
                    "INSERT INTO refresh_tokens(user_id, token_hash, family_id, expires_at) VALUES (?,?,?,?)",
                    params![uid, hash, family, exp],
                )?;
                jwt.issue(uid, session_epoch(c, uid)?, &family)
            })
            .await?;
        Ok((access, refresh))
    }

    /// Validates and rotates a refresh token → (access, refresh, user id).
    pub fn rotate_refresh(
        &self,
        c: &mut Connection,
        refresh: &str,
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
        if revoked.is_some() {
            // Replay of a rotated token: assume theft, kill the family.
            revoke_family(&tx, &family)?;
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
        tx.execute(
            "UPDATE refresh_tokens SET revoked_at=CURRENT_TIMESTAMP WHERE id=?",
            [id],
        )?;
        let new_refresh = self.insert_refresh(&tx, uid, &family)?;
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
