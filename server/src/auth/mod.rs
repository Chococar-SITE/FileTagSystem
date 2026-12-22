//! Authentication (§6): password + OAuth login, TOTP 2FA, algorithm-locked
//! JWT access tokens, and refresh-token rotation with replay detection (§6.4).

mod jwt;
mod oauth;
mod tokens;
pub use tokens::{describe_session, list_sessions, revoke_session, session_of_refresh};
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
    /// Derives refresh-token successors (see `tokens`).
    refresh_key: [u8; 32],
    refresh_ttl: Duration,
    /// Per user+IP pair (and 2FA / password-change attempts): the normal
    /// threshold. Keyed by pair, so a stranger cannot lock the real user out.
    limiter: Lockout,
    /// Per source IP, 4× the threshold: one client spraying many usernames.
    ip_limiter: Lockout,
    /// Per account, 20× the threshold: a brake on distributed guessing.
    account_limiter: Lockout,
    issuer: String,
    oauth: BTreeMap<String, OAuthProvider>,
    http: reqwest::Client,
    /// See `Config::oauth_allow_signup`.
    pub oauth_allow_signup: bool,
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
            refresh_key: tokens::derive_refresh_key(jwt_key),
            refresh_ttl,
            limiter: Lockout::new(max_fails, lockout),
            ip_limiter: Lockout::new(max_fails.saturating_mul(4), lockout),
            account_limiter: Lockout::new(max_fails.saturating_mul(20), lockout),
            issuer: "FileTagSystem".into(),
            oauth: BTreeMap::new(),
            http: reqwest::Client::builder()
                .use_preconfigured_tls(crate::tls::public()?)
                .timeout(Duration::from_secs(15))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(Error::internal)?,
            oauth_allow_signup: false,
        })
    }

    pub fn jwt(&self) -> &Jwt {
        &self.jwt
    }

    /// Password login with per-account and per-IP throttling (§7.4). Failures
    /// are generic. bcrypt runs off the write lock.
    pub async fn login(&self, username: &str, password: &str, ip: &str) -> Result<LoginOutcome> {
        // No account has such a name; refuse before it becomes a map key.
        if username.chars().count() > MAX_USERNAME {
            return Err(Error::InvalidCredentials);
        }
        let ip = &crate::ratelimit::limit_key(ip);
        let pair = format!("{username}\u{0}{ip}");
        if !self.limiter.allowed(&pair)
            || !self.ip_limiter.allowed(ip)
            || !self.account_limiter.allowed(username)
        {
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
                self.limiter.reset(&pair);
                self.finish_login(id).await
            }
            _ => {
                self.limiter.fail(&pair);
                self.ip_limiter.fail(ip);
                self.account_limiter.fail(username);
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
        // Deactivated between the password step and the code: refuse.
        if !user.is_active {
            return Err(Error::InvalidCredentials);
        }
        let (access, refresh) = self.issue_tokens(uid).await?;
        Ok(LoginOutcome::Tokens {
            user,
            access,
            refresh,
        })
    }
}

impl Auth {
    /// Has somebody who is signed in enter their password again (throttled like
    /// a login).
    pub async fn confirm_password(&self, uid: i64, password: &str) -> Result<()> {
        let key = format!("pw:{uid}");
        if !self.limiter.allowed(&key) {
            return Err(Error::Locked);
        }
        let sql = "SELECT password_hash FROM users WHERE id=?";
        let hash: String = self
            .db
            .read(move |c| Ok(c.query_row(sql, [uid], |r| r.get(0))?))
            .await?;
        let password = password.to_string();
        let ok = tokio::task::spawn_blocking(move || verify_password(&hash, &password))
            .await
            .map_err(Error::internal)?;
        if !ok {
            self.limiter.fail(&key);
            return Err(Error::invalid("current password is incorrect"));
        }
        self.limiter.reset(&key);
        Ok(())
    }

    /// Self-service password change: verifies the current password (throttled
    /// like a login), stores the new hash, and revokes every refresh token so
    /// other sessions end. Returns a fresh token pair for the caller.
    pub async fn change_password(
        &self,
        uid: i64,
        current: &str,
        new: &str,
    ) -> Result<(String, String)> {
        validate_password(new)?;
        self.confirm_password(uid, current).await?;
        let new = new.to_string();
        let new_hash = tokio::task::spawn_blocking(move || hash_password(&new))
            .await
            .map_err(Error::internal)??;
        self.db
            .write_tx(move |c| {
                set_password_hash(c, uid, &new_hash)?;
                revoke_sessions(c, uid)?;
                crate::audit::log(
                    c,
                    Some(uid),
                    crate::audit::PASSWORD_CHANGE,
                    Some("user"),
                    Some(uid),
                    None,
                )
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

#[cfg(test)]
mod lockout_tests {
    use super::*;
    use crate::db::test_db;

    #[tokio::test]
    async fn a_stranger_cannot_lock_the_owner_out() {
        let (_d, db) = test_db();
        let auth = test_auth(&db); // threshold 3
        db.write_sync(|c| create_user(c, "owner", "o@x", "owner-pass-1"))
            .unwrap();
        for _ in 0..3 {
            assert!(matches!(
                auth.login("owner", "wrong", "6.6.6.6").await,
                Err(Error::InvalidCredentials)
            ));
        }
        // the attacker's IP is locked for this account…
        assert!(matches!(
            auth.login("owner", "owner-pass-1", "6.6.6.6").await,
            Err(Error::Locked)
        ));
        // …but the owner, elsewhere, still gets in
        assert!(auth
            .login("owner", "owner-pass-1", "10.0.0.2")
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn one_ip_spraying_usernames_is_locked() {
        let (_d, db) = test_db();
        let auth = test_auth(&db); // IP threshold 12
        db.write_sync(|c| create_user(c, "real", "r@x", "real-pass-1"))
            .unwrap();
        for i in 0..12 {
            let _ = auth.login(&format!("guess{i}"), "x", "7.7.7.7").await;
        }
        assert!(matches!(
            auth.login("real", "real-pass-1", "7.7.7.7").await,
            Err(Error::Locked)
        ));
        assert!(auth.login("real", "real-pass-1", "10.0.0.3").await.is_ok());
    }
}
