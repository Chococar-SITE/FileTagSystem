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
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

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

/// [`verify_password`] on a thread of its own, which keeps `turn` until it is
/// done, even if the client does not wait for it.
async fn is_password(turn: OwnedSemaphorePermit, hash: String, pw: &str) -> Result<bool> {
    let pw = pw.to_string();
    let check = move || {
        let _turn = turn;
        verify_password(&hash, &pw)
    };
    tokio::task::spawn_blocking(check)
        .await
        .map_err(Error::internal)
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
    /// Passwords compared at the same time (see `password_turn`).
    password_slots: Arc<Semaphore>,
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
            password_slots: Arc::new(Semaphore::new(
                std::thread::available_parallelism().map_or(1, |n| n.get().div_ceil(2)),
            )),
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
        let locked = || {
            !self.limiter.allowed(&pair)
                || !self.ip_limiter.allowed(ip)
                || !self.account_limiter.allowed(username)
        };
        let turn = self.password_turn().await?;
        if locked() {
            return Err(Error::Locked);
        }
        let uname = username.to_string();
        let cred = self.db.read(move |c| users::credentials(c, &uname)).await?;
        let hash = cred
            .as_ref()
            .map(|c| c.1.clone())
            .unwrap_or_else(|| DUMMY_HASH.clone());
        // Always run bcrypt so timing does not reveal whether the user exists.
        let ok = is_password(turn, hash, password).await?;
        if locked() {
            return Err(Error::Locked); // as in `throttled`
        }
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

    /// Comparing a password takes long on purpose. Only a few at once, or many
    /// attempts would leave the server no time for anybody else.
    async fn password_turn(&self) -> Result<OwnedSemaphorePermit> {
        let slots = self.password_slots.clone();
        slots.acquire_owned().await.map_err(Error::internal)
    }

    /// Runs `check` (of a password or code), and counts its failures under
    /// `key`. Asked before and after: of many attempts made at the same time,
    /// all start before the first one has failed. Those that end too late do
    /// not learn whether they were right.
    async fn throttled(
        &self,
        key: &str,
        check: impl std::future::Future<Output = Result<bool>>,
    ) -> Result<bool> {
        if !self.limiter.allowed(key) {
            return Err(Error::Locked);
        }
        let ok = check.await?;
        if !self.limiter.allowed(key) {
            return Err(Error::Locked);
        }
        if ok {
            self.limiter.reset(key);
        } else {
            self.limiter.fail(key);
        }
        Ok(ok)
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
        let uid = claims.uid;
        let key = format!("2fa:{uid}");
        if !self.throttled(&key, self.verify_twofa(uid, code)).await? {
            return Err(Error::InvalidCredentials);
        }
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
        let sql = "SELECT password_hash FROM users WHERE id=?";
        let check = async {
            let hash: String = self
                .db
                .read(move |c| Ok(c.query_row(sql, [uid], |r| r.get(0))?))
                .await?;
            is_password(self.password_turn().await?, hash, password).await
        };
        if !self.throttled(&format!("pw:{uid}"), check).await? {
            return Err(Error::invalid("current password is incorrect"));
        }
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

    /// Many guesses at once must not all get an answer because none of them has
    /// failed yet when they start.
    #[tokio::test]
    async fn guesses_at_the_same_time_are_counted() {
        let (_d, db) = test_db();
        let auth = std::sync::Arc::new(test_auth(&db)); // threshold 3
        let uid = db
            .write_sync(|c| create_user(c, "owner", "o@x", "owner-pass-1"))
            .unwrap();
        auth.setup_twofa(uid, "owner").await.unwrap();
        db.write_sync(|c| Ok(c.execute("UPDATE user_2fa SET is_enabled=TRUE", [])?))
            .unwrap();
        let pending = auth.jwt.issue_pending(uid).unwrap();
        let (mut logins, mut codes) = (tokio::task::JoinSet::new(), tokio::task::JoinSet::new());
        for i in 0..20 {
            let a = auth.clone();
            logins.spawn(async move { a.login("owner", &format!("guess {i}"), "6.6.6.6").await });
            let (a, pending) = (auth.clone(), pending.clone());
            codes.spawn(async move { a.complete_twofa(&pending, "wrong code").await });
        }
        for tries in [logins, codes] {
            let answered = tries.join_all().await.into_iter();
            let answered = answered.filter(|r| matches!(r, Err(Error::InvalidCredentials)));
            assert_eq!(answered.count(), 3);
        }
    }

    /// However many try, only a few passwords are compared at the same time.
    #[tokio::test]
    async fn passwords_wait_their_turn() {
        let (_d, db) = test_db();
        let auth = test_auth(&db);
        let all = auth.password_slots.available_permits() as u32;
        let taken = auth.password_slots.clone().acquire_many_owned(all).await;
        let mut login = std::pin::pin!(auth.login("nobody", "x", "6.6.6.6"));
        let moment = Duration::from_millis(100);
        assert!(tokio::time::timeout(moment, &mut login).await.is_err());
        drop(taken);
        assert!(matches!(login.await, Err(Error::InvalidCredentials)));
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
