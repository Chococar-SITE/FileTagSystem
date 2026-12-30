//! Authentication (§6): password + OAuth login, TOTP 2FA, algorithm-locked
//! JWT access tokens, and refresh-token rotation with replay detection (§6.4).
//! Passkeys (§6.5) are an alternative to password and code.

mod cbor;
mod codes;
pub use codes::issue_code;
mod jwt;
mod oauth;
mod passkey;
pub use passkey::{clear_passkeys, list_passkeys, remove_passkey, rename_passkey};
pub mod policy;
mod tokens;
pub use tokens::{
    describe_session, is_proven, list_sessions, revoke_other_sessions, revoke_session,
    session_of_refresh, Ended, Proof,
};
mod twofa;
mod users;
mod webauthn;

pub use jwt::{Claims, Jwt};
pub use oauth::{new_pkce, new_state, OAuthProvider, OAuthUser, Pkce};
pub use users::*;

use crate::crypto::KeyRing;
use crate::db::{Connection, Db};
use crate::error::{Error, Result};
use crate::ratelimit::{limit_key, AtOnce, Failure, Lockout, Place};
use filetag_shared::User;
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// bcrypt cost. Tests use the minimum to stay fast.
#[cfg(not(test))]
const BCRYPT_COST: u32 = bcrypt::DEFAULT_COST;
#[cfg(test)]
const BCRYPT_COST: u32 = 4;

/// Password checks one client may have waiting or running (see
/// `password_turn`). Several people may share an address.
const CHECKS_PER_CLIENT: usize = 5;

/// What somebody who is signed in hears about a wrong password.
pub const WRONG_PASSWORD: &str = "current password is incorrect";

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

/// A place in the queue for comparing passwords.
type Turn = (Place, OwnedSemaphorePermit);

/// [`verify_password`] on a thread of its own, which keeps `turn` until it is
/// done, even if the client does not wait for it.
async fn is_password(turn: Turn, hash: String, pw: &str) -> Result<bool> {
    let pw = pw.to_string();
    let check = move || {
        let _turn = turn;
        verify_password(&hash, &pw)
    };
    tokio::task::spawn_blocking(check)
        .await
        .map_err(Error::internal)
}

/// What guesses at `what` of a user are about ([`Lockout::fail`]). It must not
/// change by anything that takes less than `what` itself, or an administrator:
/// whoever knows the password, but not the code, can change the password.
fn at_stake(c: &Connection, what: &str, uid: i64) -> Result<String> {
    let sql = match what {
        "password" => "SELECT COALESCE((SELECT password_hash FROM users WHERE id=?), '')",
        // Encrypted, and that differently each time.
        "2fa" => "SELECT COALESCE((SELECT totp_secret FROM user_2fa WHERE user_id=?), '')",
        _ => {
            "SELECT COALESCE((SELECT min(credential_id) FROM user_passkeys
                              WHERE user_id=?), '')"
        }
    };
    Ok(c.query_row(sql, [uid], |r| r.get(0))?)
}

/// The key of a name and an address in `Auth::limiter`.
fn pair(name: &str, ip: &str) -> String {
    format!("{name}\u{0}{ip}")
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
    /// How often each rotated refresh token was repeated.
    repeats: Lockout,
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
    password_clients: AtOnce,
    challenges: passkey::Challenges,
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
            // Counted for longer than they can come.
            repeats: Lockout::new(tokens::MAX_RETRIES, tokens::RETRY_WINDOW.unsigned_abs() * 2),
            refresh_ttl,
            limiter: Lockout::new(max_fails, lockout),
            ip_limiter: Lockout::new(max_fails.saturating_mul(4), lockout),
            account_limiter: Lockout::new(max_fails.saturating_mul(20), lockout),
            password_slots: Arc::new(Semaphore::new(
                std::thread::available_parallelism().map_or(1, |n| n.get().div_ceil(2)),
            )),
            password_clients: AtOnce::new(CHECKS_PER_CLIENT),
            challenges: passkey::Challenges::new(),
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
        let ip = &limit_key(ip);
        // No account has such a name; refuse before it becomes a map key.
        if username.chars().count() > MAX_USERNAME {
            if !self.ip_limiter.allowed(ip) {
                return Err(Error::Locked);
            }
            self.count_failure(&self.ip_limiter, ip, "", None, json!({ "ip": ip }))
                .await?;
            return Err(Error::InvalidCredentials);
        }
        let turn = self.password_turn(ip).await?;
        let uname = username.to_string();
        let cred = self.db.read(move |c| users::credentials(c, &uname)).await?;
        let hash = cred
            .as_ref()
            .map(|c| c.hash.clone())
            .unwrap_or_else(|| DUMMY_HASH.clone());
        self.limiter.renew(&pair(username, ip), &hash);
        self.account_limiter.renew(username, &hash);
        if self.locked(username, ip) {
            return Err(Error::Locked);
        }
        // Always run bcrypt so timing does not reveal whether the user exists.
        let ok = is_password(turn, hash.clone(), password).await?;
        if self.locked(username, ip) {
            return Err(Error::Locked); // as in `throttled`
        }
        // Before anything is counted: to refuse the right password otherwise
        // than a wrong one would tell that it is right.
        let refused = cred.as_ref().is_some_and(|c| c.passkey_only);
        if ok && refused {
            tracing::info!("password refused: {username:?} signs in with a passkey only");
        }
        match cred {
            Some(c) if ok && c.is_active && !refused => {
                self.passed(username, ip)?;
                self.finish_login(c.id, c.epoch).await
            }
            _ => {
                self.failed(username, ip, &hash, json!({ "username": username }))
                    .await?;
                Err(Error::InvalidCredentials)
            }
        }
    }

    /// Too many failures to sign in as `name` from `ip`, from there at all, or
    /// as `name` from everywhere?
    fn locked(&self, name: &str, ip: &str) -> bool {
        !self.limiter.allowed(&pair(name, ip))
            || !self.ip_limiter.allowed(ip)
            || !self.account_limiter.allowed(name)
    }

    /// Counts a failure for [`Auth::locked`], or fails with [`Error::Locked`]
    /// if that is so by now. `about`: see [`Lockout::fail`]. `who`: what the
    /// audit log says of `name`.
    async fn failed(
        &self,
        name: &str,
        ip: &str,
        about: &str,
        who: serde_json::Value,
    ) -> Result<()> {
        let mut both = who.clone();
        both["ip"] = ip.into();
        self.count_failure(&self.limiter, &pair(name, ip), about, None, both)
            .await?;
        self.count_failure(&self.ip_limiter, ip, "", None, json!({ "ip": ip }))
            .await?;
        self.count_failure(&self.account_limiter, name, about, None, who)
            .await
    }

    /// Signed in: forgets the failures, unless there are too many by now.
    fn passed(&self, name: &str, ip: &str) -> Result<()> {
        match !self.locked(name, ip) && self.limiter.pass(&pair(name, ip)) {
            true => Ok(()),
            false => Err(Error::Locked),
        }
    }

    /// Counts a failure under `key`, and notes when that locks it: once, not
    /// for every attempt it refuses from then on. One of those is this if
    /// `key` was locked while it was being checked.
    async fn count_failure(
        &self,
        limiter: &Lockout,
        key: &str,
        about: &str,
        user: Option<i64>,
        detail: serde_json::Value,
    ) -> Result<()> {
        use crate::audit::{log, LOGIN_LOCKED};
        match limiter.fail(key, about) {
            Failure::Counted => Ok(()),
            Failure::Locks => {
                self.db
                    .write(move |c| log(c, user, LOGIN_LOCKED, None, None, Some(detail)))
                    .await
            }
            Failure::Late => Err(Error::Locked),
        }
    }

    /// Forgets the failures of an account whose password or second factor was
    /// just reset: they say nothing about the new one.
    pub fn unlock(&self, uid: i64, username: &str) {
        self.limiter.reset_all(&format!("{username}\u{0}"));
        self.account_limiter.reset(username);
        for what in ["password", "2fa", "passkey"] {
            self.limiter.reset(&format!("{what}:{uid}"));
        }
    }

    /// Comparing a password takes long on purpose. Only a few at once, or many
    /// attempts would leave the server no time for anybody else; and only a few
    /// of each client in the queue, or the others would wait behind them all.
    async fn password_turn(&self, ip: &str) -> Result<Turn> {
        let place = self.password_clients.enter(ip).ok_or(Error::Busy)?;
        let slots = self.password_slots.clone();
        Ok((place, slots.acquire_owned().await.map_err(Error::internal)?))
    }

    /// Runs `check` of a user's password (`what` = "password"), code ("2fa")
    /// or signature ("passkey"), and counts its failures. Asked before and, in
    /// one step with the counting, after: of many attempts made at the same
    /// time, all start before the first one has failed. Those that end too late
    /// do not learn whether they were right.
    async fn throttled(
        &self,
        what: &'static str,
        uid: i64,
        check: impl std::future::Future<Output = Result<bool>>,
    ) -> Result<bool> {
        let key = &format!("{what}:{uid}");
        let about = &self.db.read(move |c| at_stake(c, what, uid)).await?;
        self.limiter.renew(key, about);
        if !self.limiter.allowed(key) {
            return Err(Error::Locked);
        }
        let ok = check.await?;
        if !ok {
            let detail = json!({ "check": what });
            self.count_failure(&self.limiter, key, about, Some(uid), detail)
                .await?;
        } else if what == "passkey" {
            // Nobody guesses a signature, and this one is used up: accepted
            // even if others have failed too often meanwhile.
            self.limiter.reset(key);
        } else if !self.limiter.pass(key) {
            return Err(Error::Locked);
        }
        Ok(ok)
    }

    /// Completes a first factor verified in session epoch `epoch`: pending
    /// 2FA, or tokens.
    pub(crate) async fn finish_login(&self, user_id: i64, epoch: i64) -> Result<LoginOutcome> {
        let (user, passkey_only) = self
            .db
            .read(move |c| {
                let user = users::get_user(c, user_id)?;
                Ok((user, policy::passkey_only(c, user_id)?))
            })
            .await?;
        if passkey_only {
            tracing::info!("{:?} signs in with a passkey only", user.username);
        }
        if !user.is_active || passkey_only {
            return Err(Error::InvalidCredentials);
        }
        if self.twofa_enabled(user_id).await? {
            let pending = self.jwt.issue_pending(user_id, epoch)?;
            return Ok(LoginOutcome::TwoFaRequired { user, pending });
        }
        self.signed_in(user_id, epoch, Proof::Password).await
    }

    /// All that was needed has been checked, in session epoch `epoch`. Refuses
    /// an account deactivated, or a passkey removed, since then.
    async fn signed_in(&self, uid: i64, epoch: i64, proof: Proof) -> Result<LoginOutcome> {
        let user = self.db.read(move |c| users::get_user(c, uid)).await?;
        let (access, refresh) = self.issue_tokens(uid, epoch, proof).await?;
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
        let check = self.verify_twofa(uid, code);
        if !self.throttled("2fa", uid, check).await? {
            return Err(Error::InvalidCredentials);
        }
        self.signed_in(uid, claims.sep, Proof::Password).await
    }
}

impl Auth {
    /// Has somebody who is signed in enter their password again (throttled like
    /// a login).
    pub async fn confirm_password(&self, uid: i64, password: &str, ip: &str) -> Result<()> {
        let sql = "SELECT password_hash FROM users WHERE id=?";
        let hash: String = self
            .db
            .read(move |c| Ok(c.query_row(sql, [uid], |r| r.get(0))?))
            .await?;
        let ip = &limit_key(ip);
        let check = async { is_password(self.password_turn(ip).await?, hash, password).await };
        if !self.throttled("password", uid, check).await? {
            return Err(Error::invalid(WRONG_PASSWORD));
        }
        Ok(())
    }

    /// Self-service password change: verifies the current password (throttled
    /// like a login), stores the new hash, and revokes every refresh token so
    /// other sessions end. Returns a fresh token pair for the caller.
    pub async fn change_password(
        &self,
        by: Claims,
        current: &str,
        new: &str,
        ip: &str,
    ) -> Result<(String, String)> {
        validate_password(new)?;
        let uid = by.uid;
        self.confirm_password(uid, current, ip).await?;
        let new = new.to_string();
        let new_hash = tokio::task::spawn_blocking(move || hash_password(&new))
            .await
            .map_err(Error::internal)??;
        let (epoch, passkey_at) = self
            .db
            .write_tx(move |c| {
                // Reset by an admin in the meantime: theirs is to stay. Or
                // this device was signed out.
                if !tokens::is_signed_in(c, &by)? {
                    return Err(Error::Unauthorized);
                }
                set_password_hash(c, uid, &new_hash)?;
                revoke_sessions(c, uid)?;
                crate::audit::log(
                    c,
                    Some(uid),
                    crate::audit::PASSWORD_CHANGE,
                    Some("user"),
                    Some(uid),
                    None,
                )?;
                let sql = "SELECT passkey_at FROM user_sessions WHERE id=?";
                let passkey_at = c.query_row(sql, [&by.sid], |r| r.get(0))?;
                Ok((users::session_epoch(c, uid)?, passkey_at))
            })
            .await?;
        self.issue_tokens(uid, epoch, Proof::Session { passkey_at })
            .await
    }
}

/// A password for an account in a test, made up each time: none is written
/// down, not even one that only a test's database knows. (Not `random_hex`:
/// the length given to it is a number written down, which is enough for the
/// code scanner to call the result a hard-coded password.)
#[cfg(test)]
pub(crate) fn test_password() -> String {
    hex::encode(crate::crypto::generate_key())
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
        let pass = test_password();
        db.write_sync(|c| create_user(c, "owner", "o@x", &pass))
            .unwrap();
        for _ in 0..3 {
            assert!(matches!(
                auth.login("owner", "wrong", "6.6.6.6").await,
                Err(Error::InvalidCredentials)
            ));
        }
        // the attacker's IP is locked for this account…
        assert!(matches!(
            auth.login("owner", &pass, "6.6.6.6").await,
            Err(Error::Locked)
        ));
        // …but the owner, elsewhere, still gets in
        assert!(auth.login("owner", &pass, "10.0.0.2").await.is_ok());
    }

    /// Many guesses at once must not all get an answer because none of them has
    /// failed yet when they start.
    #[tokio::test]
    async fn guesses_at_the_same_time_are_counted() {
        let (_d, db) = test_db();
        let auth = std::sync::Arc::new(test_auth(&db)); // threshold 3
        let pass = test_password();
        let uid = db
            .write_sync(|c| create_user(c, "owner", "o@x", &pass))
            .unwrap();
        auth.setup_twofa(uid, "owner").await.unwrap();
        db.write_sync(|c| Ok(c.execute("UPDATE user_2fa SET is_enabled=TRUE", [])?))
            .unwrap();
        let pending = auth.jwt.issue_pending(uid, 0).unwrap();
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

    /// The same where many threads count, as in the server: these guesses turn
    /// out to be wrong at the same moment.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn guesses_that_fail_at_the_same_moment_are_counted() {
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
        const AT_ONCE: usize = 8;
        let (_d, db) = test_db();
        let auth = Arc::new(test_auth(&db)); // threshold 3, 12 for an address
        let uid = db
            .write_sync(|c| create_user(c, "owner", "o@x", &test_password()))
            .unwrap();
        for round in 0..250 {
            auth.unlock(uid, "owner");
            let answered = Arc::new([(); 3].map(|_| AtomicUsize::new(0)));
            let start = Arc::new(tokio::sync::Barrier::new(AT_ONCE));
            let mut tries = tokio::task::JoinSet::new();
            for _ in 0..AT_ONCE {
                let (a, start, answered) = (auth.clone(), start.clone(), answered.clone());
                tries.spawn(async move {
                    let count = |n: usize| answered[n].fetch_add(1, Relaxed);
                    let wrong = async {
                        start.wait().await;
                        Ok(false)
                    };
                    if a.throttled("2fa", uid, wrong).await.is_ok() {
                        count(0);
                    }
                    // What signing in with a password or a passkey does.
                    let (name, ip) = (format!("u{round}"), format!("n{round}"));
                    if !a.locked(&name, &ip) && a.failed(&name, &ip, "", json!({})).await.is_ok() {
                        count(1);
                    }
                    let ip = format!("c{round}");
                    for _ in 0..2 {
                        match a.ask_with_code("", "made up", &ip).await {
                            Err(Error::Locked) => {}
                            _ => _ = count(2),
                        }
                    }
                });
            }
            tries.join_all().await;
            let answered = [0, 1, 2].map(|n: usize| answered[n].load(Relaxed));
            assert_eq!(answered, [3, 3, 12], "round {round}");
        }
    }

    /// The right answer that comes when others have just locked the account: a
    /// password or a code may have been guessed, the signature of a passkey not.
    /// Sent several times, it is used up by the one that succeeds.
    #[tokio::test]
    async fn a_right_signature_is_never_too_late() {
        let (_d, db) = test_db();
        let auth = test_auth(&db); // threshold 3
        let uid = db
            .write_sync(|c| create_user(c, "owner", "o@x", &test_password()))
            .unwrap();
        for (what, accepted) in [("password", false), ("2fa", false), ("passkey", true)] {
            let right = async {
                for _ in 0..3 {
                    assert!(!auth.throttled(what, uid, async { Ok(false) }).await?);
                }
                Ok(true)
            };
            match auth.throttled(what, uid, right).await {
                Ok(ok) => assert!(ok && accepted, "{what}"),
                Err(e) => assert!(matches!(e, Error::Locked) && !accepted, "{what}: {e}"),
            }
            let next = auth.throttled(what, uid, async { Ok(true) }).await;
            assert_eq!(next.is_ok(), accepted, "{what}: the next one");
        }
    }

    /// Failures say nothing about a new password or second factor. A reset at
    /// the terminal tells the server nothing but what is in the database.
    #[tokio::test]
    async fn a_lockout_ends_with_the_secret_it_protects() {
        let (_d, db) = test_db();
        let auth = test_auth(&db); // threshold 3
        let (old, new, wrong) = (test_password(), test_password(), test_password());
        let uid = db
            .write_sync(|c| create_user(c, "owner", "o@x", &old))
            .unwrap();
        let locked = |r: Result<LoginOutcome>| matches!(r, Err(Error::Locked));
        let hash = |pass: &str| hash_password(pass).unwrap();
        let hash_now = || db.read_sync(|c| at_stake(c, "password", uid)).unwrap();
        let all_locked = async || {
            for _ in 0..3 {
                let _ = auth.login("owner", &wrong, "1.1.1.1").await;
                let _ = auth.confirm_password(uid, &wrong, "1.1.1.1").await;
                let _ = auth.confirm_twofa(uid, "wrong code").await;
            }
            // From everywhere.
            for _ in 0..60 {
                let _ = auth.account_limiter.fail("owner", &hash_now());
            }
        };
        let setup = "UPDATE user_2fa SET is_enabled=TRUE";
        auth.setup_twofa(uid, "owner").await.unwrap();
        db.write_sync(|c| Ok(c.execute(setup, [])?)).unwrap();
        all_locked().await;
        assert!(locked(auth.login("owner", &old, "1.1.1.1").await));

        // Whoever knows the password, but not the code, gets no more tries for
        // the code by changing the password.
        db.write_sync(|c| set_password_hash(c, uid, &hash(&old)))
            .unwrap();
        db.write_sync(|c| revoke_sessions(c, uid)).unwrap();
        assert!(auth.login("owner", &old, "1.1.1.1").await.is_ok());
        assert!(auth.confirm_password(uid, &old, "1.1.1.1").await.is_ok());
        let code = auth.confirm_twofa(uid, "wrong code").await;
        assert!(matches!(code, Err(Error::Locked)));

        all_locked().await;
        db.write_sync(|c| recover_admin(c, "owner", Some(&hash(&new))))
            .unwrap();
        assert!(auth.login("owner", &new, "1.1.1.1").await.is_ok());
        assert!(auth.confirm_password(uid, &new, "1.1.1.1").await.is_ok());
        auth.setup_twofa(uid, "owner").await.unwrap();
        let code = auth.confirm_twofa(uid, "wrong code").await;
        assert!(matches!(code, Err(Error::Invalid(_))));

        // The new password is as well protected, ...
        all_locked().await;
        assert!(locked(auth.login("owner", &new, "1.1.1.1").await));
        // ... and an address that tried too much, whatever the name, stays out.
        for _ in 0..12 {
            let _ = auth.ip_limiter.fail("2.2.2.2", "");
        }
        db.write_sync(|c| recover_admin(c, "owner", Some(&hash(&old))))
            .unwrap();
        assert!(locked(auth.login("owner", &old, "2.2.2.2").await));
        assert!(auth.login("owner", &old, "1.1.1.1").await.is_ok());
    }

    /// Signing in takes a moment. A session that starts after the password was
    /// changed must not come from the old one.
    #[tokio::test]
    async fn what_was_checked_before_a_reset_no_longer_counts() {
        let (_d, db) = test_db();
        let auth = test_auth(&db);
        let pass = test_password();
        let uid = db
            .write_sync(|c| create_user(c, "owner", "o@x", &pass))
            .unwrap();
        let reset = || db.write_sync(|c| revoke_sessions(c, uid)).unwrap();
        let refused = |r| matches!(r, Err(Error::InvalidCredentials));
        reset();
        assert!(refused(auth.finish_login(uid, 0).await));
        assert!(auth.finish_login(uid, 1).await.is_ok());

        auth.setup_twofa(uid, "owner").await.unwrap();
        db.write_sync(|c| {
            c.execute("UPDATE user_2fa SET is_enabled=TRUE", [])?;
            for code in ["aaaaa-aaaaa", "bbbbb-bbbbb"] {
                c.execute(
                    "INSERT INTO user_backup_codes(user_id, code_hash) VALUES (?,?)",
                    crate::db::params![uid, tokens::hash_token(code)],
                )?;
            }
            Ok(())
        })
        .unwrap();
        for (code, late) in [("aaaaa-aaaaa", false), ("bbbbb-bbbbb", true)] {
            let out = auth.login("owner", &pass, "10.0.0.2").await;
            let Ok(LoginOutcome::TwoFaRequired { pending, .. }) = out else {
                panic!("2fa expected")
            };
            if late {
                reset();
            }
            let out = auth.complete_twofa(&pending, code).await;
            assert_eq!(refused(out), late, "{code}");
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
        let pass = test_password();
        db.write_sync(|c| create_user(c, "real", "r@x", &pass))
            .unwrap();
        for i in 0..12 {
            let _ = auth.login(&format!("guess{i}"), "x", "7.7.7.7").await;
        }
        assert!(matches!(
            auth.login("real", &pass, "7.7.7.7").await,
            Err(Error::Locked)
        ));
        assert!(auth.login("real", &pass, "10.0.0.3").await.is_ok());
    }
}
