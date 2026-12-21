//! Authentication (§6): password + OAuth login, TOTP 2FA, algorithm-locked
//! JWT access tokens, and refresh-token rotation with replay detection (§6.4).

mod jwt;
mod oauth;
mod tokens;
mod twofa;
mod users;

pub use jwt::{Claims, Jwt};
pub use oauth::{new_pkce, new_state, OAuthProvider, OAuthUser, Pkce};
pub use users::*;

use crate::crypto::KeyRing;
use crate::db::Db;
use crate::error::{Error, Result};
use crate::ratelimit::Lockout;
use filetag_shared::User;
use std::collections::BTreeMap;
use std::sync::LazyLock;
use std::time::Duration;

/// bcrypt cost. Tests use the minimum to stay fast.
#[cfg(not(test))]
const BCRYPT_COST: u32 = bcrypt::DEFAULT_COST;
#[cfg(test)]
const BCRYPT_COST: u32 = 4;

/// A valid hash compared against when the username does not exist, so the
/// response time does not reveal whether an account exists (§7.4).
static DUMMY_HASH: LazyLock<String> =
    LazyLock::new(|| bcrypt::hash("timing-equalization-placeholder", BCRYPT_COST).expect("bcrypt"));

pub fn hash_password(pw: &str) -> Result<String> {
    bcrypt::hash(pw, BCRYPT_COST).map_err(Error::internal)
}

pub fn verify_password(hash: &str, pw: &str) -> bool {
    bcrypt::verify(pw, hash).unwrap_or(false)
}

/// Outcome of a successful first factor.
#[derive(Debug, Clone)]
pub enum LoginOutcome {
    /// Fully authenticated.
    Tokens {
        user: User,
        access: String,
        refresh: String,
    },
    /// Password (or OAuth) passed; a TOTP / backup code is still required.
    TwoFaRequired { user: User, pending: String },
}

pub struct Auth {
    db: Db,
    keys: KeyRing,
    jwt: Jwt,
    refresh_ttl: Duration,
    limiter: Lockout,
    issuer: String,
    oauth: BTreeMap<String, OAuthProvider>,
    http: reqwest::Client,
}

impl Auth {
    pub fn new(
        db: Db,
        keys: KeyRing,
        jwt_key: &[u8],
        access_ttl: Duration,
        refresh_ttl: Duration,
        max_fails: u32,
        lockout: Duration,
    ) -> Result<Self> {
        Ok(Auth {
            db,
            keys,
            jwt: Jwt::new(jwt_key, access_ttl)?,
            refresh_ttl,
            limiter: Lockout::new(max_fails, lockout),
            issuer: "FileTagSystem".into(),
            oauth: BTreeMap::new(),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(15))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(Error::internal)?,
        })
    }

    pub fn jwt(&self) -> &Jwt {
        &self.jwt
    }

    /// Password login with per-account and per-IP throttling (§7.4). Failures
    /// are generic. bcrypt runs off the write lock.
    pub async fn login(&self, username: &str, password: &str, ip: &str) -> Result<LoginOutcome> {
        let (ukey, ikey) = (format!("u:{username}"), format!("ip:{ip}"));
        if !self.limiter.allowed(&ukey) || !self.limiter.allowed(&ikey) {
            return Err(Error::Locked);
        }
        let uname = username.to_string();
        let cred = self.db.read(move |c| users::credentials(c, &uname)).await?;
        let pw = password.to_string();
        let hash = cred
            .as_ref()
            .map(|c| c.1.clone())
            .unwrap_or_else(|| DUMMY_HASH.clone());
        // Always run bcrypt so timing does not reveal whether the user exists.
        let ok = tokio::task::spawn_blocking(move || verify_password(&hash, &pw))
            .await
            .map_err(Error::internal)?;
        match cred {
            Some((id, _, true)) if ok => {
                self.limiter.reset(&ukey);
                self.finish_login(id).await
            }
            _ => {
                self.limiter.fail(&ukey);
                self.limiter.fail(&ikey);
                Err(Error::InvalidCredentials)
            }
        }
    }

    /// Completes a verified first factor: pending 2FA, or tokens.
    pub(crate) async fn finish_login(&self, user_id: i64) -> Result<LoginOutcome> {
        let user = self.db.read(move |c| users::get_user(c, user_id)).await?;
        if !user.is_active {
            return Err(Error::InvalidCredentials);
        }
        if self.twofa_enabled(user_id).await? {
            let pending = self.jwt.issue_pending(user_id)?;
            return Ok(LoginOutcome::TwoFaRequired { user, pending });
        }
        let (access, refresh) = self.issue_tokens(user_id).await?;
        Ok(LoginOutcome::Tokens {
            user,
            access,
            refresh,
        })
    }

    /// Verifies the second factor for a pending login. Attempts are throttled
    /// per user so 6-digit codes can't be brute-forced (§7.4).
    pub async fn complete_twofa(&self, pending: &str, code: &str) -> Result<LoginOutcome> {
        let claims = self
            .jwt
            .verify_pending(pending)
            .map_err(|_| Error::InvalidCredentials)?;
        let key = format!("2fa:{}", claims.uid);
        if !self.limiter.allowed(&key) {
            return Err(Error::Locked);
        }
        if !self.verify_twofa(claims.uid, code).await? {
            self.limiter.fail(&key);
            return Err(Error::InvalidCredentials);
        }
        self.limiter.reset(&key);
        let uid = claims.uid;
        let user = self.db.read(move |c| users::get_user(c, uid)).await?;
        let (access, refresh) = self.issue_tokens(uid).await?;
        Ok(LoginOutcome::Tokens {
            user,
            access,
            refresh,
        })
    }
}

impl Auth {
    /// Self-service password change: verifies the current password (throttled
    /// like a login), stores the new hash, and revokes every refresh token so
    /// other sessions end. Returns a fresh token pair for the caller.
    pub async fn change_password(
        &self,
        uid: i64,
        current: &str,
        new: &str,
    ) -> Result<(String, String)> {
        let key = format!("pw:{uid}");
        if !self.limiter.allowed(&key) {
            return Err(Error::Locked);
        }
        validate_password(new)?;
        let hash = self
            .db
            .read(move |c| {
                Ok(
                    c.query_row("SELECT password_hash FROM users WHERE id=?", [uid], |r| {
                        r.get::<_, String>(0)
                    })?,
                )
            })
            .await?;
        let (cur, newpw) = (current.to_string(), new.to_string());
        let (ok, new_hash) = tokio::task::spawn_blocking(move || {
            (verify_password(&hash, &cur), hash_password(&newpw))
        })
        .await
        .map_err(Error::internal)?;
        if !ok {
            self.limiter.fail(&key);
            return Err(Error::invalid("current password is incorrect"));
        }
        self.limiter.reset(&key);
        let new_hash = new_hash?;
        self.db
            .write(move |c| {
                let tx = c.transaction()?;
                set_password_hash(&tx, uid, &new_hash)?;
                revoke_sessions(&tx, uid)?;
                crate::audit::log(
                    &tx,
                    Some(uid),
                    crate::audit::PASSWORD_CHANGE,
                    Some("user"),
                    Some(uid),
                    None,
                )?;
                tx.commit()?;
                Ok(())
            })
            .await?;
        self.issue_tokens(uid).await
    }
}

#[cfg(test)]
pub(crate) fn test_auth(db: &Db) -> Auth {
    let keys = KeyRing::new(&crate::crypto::generate_key(), &[]).unwrap();
    Auth::new(
        db.clone(),
        keys,
        b"0123456789abcdef0123456789abcdef",
        Duration::from_secs(900),
        Duration::from_secs(3600),
        3,
        Duration::from_secs(60),
    )
    .unwrap()
}
