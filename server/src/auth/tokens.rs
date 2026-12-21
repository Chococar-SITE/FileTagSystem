//! Refresh tokens: random, stored hashed, rotated on every use; reuse of a
//! revoked token revokes its whole family (theft detection, §6.4).

use super::Auth;
use crate::clock;
use crate::error::{Error, Result};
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
                    "INSERT INTO refresh_tokens(user_id, token_hash, family_id, expires_at) VALUES (?,?,?,?)",
                    params![uid, hash, family, exp],
                )?;
                jwt.issue(uid, session_epoch(c, uid)?)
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
            tx.execute(
                "UPDATE refresh_tokens SET revoked_at=CURRENT_TIMESTAMP WHERE family_id=? AND revoked_at IS NULL",
                [&family],
            )?;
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
        let access = self.jwt.issue(uid, epoch)?;
        tx.commit()?;
        Ok((access, new_refresh, uid))
    }

    /// Revokes the whole family of a refresh token.
    pub fn logout(&self, c: &Connection, refresh: &str) -> Result<()> {
        c.execute(
            "UPDATE refresh_tokens SET revoked_at=CURRENT_TIMESTAMP
             WHERE family_id=(SELECT family_id FROM refresh_tokens WHERE token_hash=?) AND revoked_at IS NULL",
            [hash_token(refresh)],
        )?;
        Ok(())
    }
}
