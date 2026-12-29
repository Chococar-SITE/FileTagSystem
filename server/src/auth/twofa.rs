//! TOTP 2FA (§6.1): secrets stored AES-GCM encrypted (§7.2), one-time backup
//! codes stored hashed.

use super::tokens::hash_token;
use super::{passkey, policy, tokens, Auth, Claims};
use crate::db::params;
use crate::error::{Error, Result};
use filetag_shared::{SignFor, TwoFaEnable};
use rusqlite::OptionalExtension;
use totp_rs::{Algorithm, Builder, Secret, Totp};

/// What people type for a code, reduced to its characters: apps show
/// `123 456`, backup codes have a dash, and some keyboards add full-width
/// digits or capitals.
pub(super) fn plain_code(code: &str) -> String {
    code.chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| match c {
            '０'..='９' => char::from(b'0' + (c as u32 - '０' as u32) as u8),
            c => c.to_ascii_lowercase(),
        })
        .collect()
}

impl Auth {
    fn totp(&self, secret_b32: &str, account: &str) -> Result<Totp> {
        let secret =
            Secret::try_from_base32(secret_b32).map_err(|_| Error::internal("bad totp secret"))?;
        Builder::new()
            .with_algorithm(Algorithm::SHA1)
            .with_digits(6)
            .with_skew(1)
            .with_step_duration(30)
            .with_secret(secret)
            .with_issuer(Some(self.issuer.clone()))
            // Just a label in the app, which may not contain a colon.
            .with_account_name(account.replace(':', "_"))
            .build()
            .map_err(Error::internal)
    }

    /// Generates (but does not enable) a secret; returns (base32, otpauth URL).
    pub async fn setup_twofa(&self, uid: i64, account: &str) -> Result<(String, String)> {
        let secret = Secret::generate().to_base32();
        let url = self
            .totp(&secret, account)?
            .to_url()
            .map_err(Error::internal)?;
        let enc = self.keys.encrypt_str(&secret)?;
        self.db
            .write(move |c| {
                // Never replaces a secret that is in use.
                let n = c.execute(
                    "INSERT INTO user_2fa(user_id, totp_secret, is_enabled) VALUES (?,?,FALSE)
                     ON CONFLICT(user_id) DO UPDATE SET totp_secret=excluded.totp_secret
                     WHERE NOT user_2fa.is_enabled",
                    params![uid, enc],
                )?;
                if n == 0 {
                    return Err(Error::conflict("2FA is already enabled; disable it first"));
                }
                Ok(())
            })
            .await?;
        Ok((secret, url))
    }

    /// Encrypted, as it is stored.
    async fn stored_secret(&self, uid: i64) -> Result<Option<String>> {
        let sql = "SELECT totp_secret FROM user_2fa WHERE user_id=?";
        let enc: Option<Option<String>> = self
            .db
            .read(move |c| Ok(c.query_row(sql, [uid], |r| r.get(0)).optional()?))
            .await?;
        Ok(enc.flatten())
    }

    async fn load_secret(&self, uid: i64) -> Result<Option<String>> {
        let enc = self.stored_secret(uid).await?;
        enc.map(|enc| self.keys.decrypt_str(&enc)).transpose()
    }

    /// Without decrypting anything: it is asked often, and must have an answer
    /// even if the master key was lost.
    pub fn has_2fa(c: &crate::db::Connection, uid: i64) -> Result<bool> {
        Ok(c.query_row(
            "SELECT COALESCE((SELECT is_enabled FROM user_2fa WHERE user_id=?), FALSE)",
            [uid],
            |r| r.get(0),
        )?)
    }

    pub async fn twofa_enabled(&self, uid: i64) -> Result<bool> {
        self.db.read(move |c| Self::has_2fa(c, uid)).await
    }

    /// The time step a valid current code belongs to.
    fn code_step(&self, secret: &str, code: &str) -> Option<u64> {
        let code = plain_code(code);
        if code.len() != 6 {
            return None;
        }
        self.totp(secret, "x")
            .ok()
            .and_then(|t| t.check_current(&code))
    }

    /// Accepts each TOTP step at most once (RFC 6238 §5.2): an intercepted
    /// code cannot be replayed within its validity window. Atomic, so two
    /// concurrent logins with the same code cannot both pass.
    async fn accept_step(&self, uid: i64, step: u64) -> Result<bool> {
        let step = i64::try_from(step).map_err(Error::internal)?;
        let n = self
            .db
            .write(move |c| {
                Ok(c.execute(
                    "UPDATE user_2fa SET last_used_step=?1
                     WHERE user_id=?2 AND (last_used_step IS NULL OR last_used_step < ?1)",
                    params![step, uid],
                )?)
            })
            .await?;
        Ok(n == 1)
    }

    /// Verifies a code against the pending secret, enables 2FA, and returns
    /// ten fresh backup codes (shown once). `with` says as well who is asking:
    /// somebody else's session must not be enough to lock its owner out.
    pub async fn enable_twofa(
        &self,
        origin: &str,
        by: &Claims,
        with: TwoFaEnable,
        ip: &str,
    ) -> Result<Vec<String>> {
        let uid = by.uid;
        let mut passkey = None;
        if let Some(signed) = with.signed {
            let may = self.db.read(move |c| policy::passkey_to_add(c, uid));
            if !may.await? {
                return Err(Error::invalid(
                    "turning on two-step verification takes the password",
                ));
            }
            passkey = Some(self.agreed(origin, by, SignFor::TwoFa, signed).await?);
        } else {
            self.confirm_password(uid, &with.password, ip).await?;
        }
        let enc = self
            .stored_secret(uid)
            .await?
            .ok_or_else(|| Error::invalid("run 2FA setup first"))?;
        let secret = self.keys.decrypt_str(&enc)?;
        self.throttled_2fa(uid, async {
            Ok(match self.code_step(&secret, &with.code) {
                Some(step) => self.accept_step(uid, step).await?,
                None => false,
            })
        })
        .await?;
        let codes: Vec<String> = (0..10).map(|_| random_backup_code()).collect();
        let hashes: Vec<String> = codes.iter().map(|c| hash_token(c)).collect();
        let by = by.clone();
        self.db
            .write_tx(move |c| {
                // The password was changed, or this device signed out, just now.
                match &passkey {
                    Some(passkey) => passkey::still_agreed(c, &by, passkey)?,
                    None if !tokens::is_signed_in(c, &by)? => return Err(Error::Unauthorized),
                    None => {}
                }
                // Not another secret, which whoever else has the session may
                // have set up since the code was checked.
                let sql = "UPDATE user_2fa SET is_enabled=TRUE WHERE user_id=? AND totp_secret=?";
                if c.execute(sql, params![uid, enc])? == 0 {
                    return Err(Error::invalid("run 2FA setup first"));
                }
                c.execute("DELETE FROM user_backup_codes WHERE user_id=?", [uid])?;
                for h in &hashes {
                    c.execute(
                        "INSERT INTO user_backup_codes(user_id, code_hash) VALUES (?,?)",
                        params![uid, h],
                    )?;
                }
                audit_change(c, uid, true)
            })
            .await?;
        Ok(codes)
    }

    /// Disables 2FA. Requires a current code (or backup code) so a stolen
    /// session alone cannot strip the second factor. Where none is on, nothing
    /// changes: a secret that is only set up stays, and the audit log is told
    /// of no change.
    pub async fn disable_twofa(&self, uid: i64, code: &str) -> Result<()> {
        let checked = self.twofa_enabled(uid).await?;
        if checked {
            self.confirm_twofa(uid, code).await?;
        }
        self.db
            .write_tx(move |c| {
                let on = Self::has_2fa(c, uid)?;
                // Turned on since we looked: no code was asked for that.
                if !checked && on {
                    return Err(Error::invalid("invalid code"));
                }
                if !on {
                    return Ok(());
                }
                super::users::clear_twofa(c, uid)?;
                audit_change(c, uid, false)
            })
            .await
    }

    /// Has somebody who is signed in enter a code again.
    pub(super) async fn confirm_twofa(&self, uid: i64, code: &str) -> Result<()> {
        self.throttled_2fa(uid, self.verify_twofa(uid, code)).await
    }

    /// Runs a code check under the same per-user lockout as the login step, so
    /// a hijacked session cannot guess codes to strip or replace 2FA (§7.4).
    async fn throttled_2fa(
        &self,
        uid: i64,
        check: impl std::future::Future<Output = Result<bool>>,
    ) -> Result<()> {
        if self.throttled("2fa", uid, check).await? {
            Ok(())
        } else {
            Err(Error::invalid("invalid code"))
        }
    }

    /// Accepts a current TOTP code or an unused backup code (consumed).
    pub async fn verify_twofa(&self, uid: i64, code: &str) -> Result<bool> {
        if !self.twofa_enabled(uid).await? {
            return Ok(false);
        }
        let code = plain_code(code);
        // Backup codes are longer. They work without the secret, so also when
        // it cannot be decrypted any more.
        if code.len() == 6 {
            let secret = self.load_secret(uid).await?;
            return match secret.and_then(|s| self.code_step(&s, &code)) {
                Some(step) => self.accept_step(uid, step).await,
                None => Ok(false),
            };
        }
        let h = hash_token(&in_groups(&code));
        let n = self
            .db
            .write(move |c| {
                Ok(c.execute(
                    "UPDATE user_backup_codes SET used_at=CURRENT_TIMESTAMP
                     WHERE user_id=? AND code_hash=? AND used_at IS NULL",
                    params![uid, h],
                )?)
            })
            .await?;
        Ok(n > 0)
    }
}

fn audit_change(c: &crate::db::Connection, uid: i64, enabled: bool) -> Result<()> {
    crate::audit::log(
        c,
        Some(uid),
        crate::audit::TWOFA_CHANGE,
        Some("user"),
        Some(uid),
        Some(serde_json::json!({ "enabled": enabled })),
    )
}

/// 80 random bits: too many to try them all against a stolen hash.
pub(super) fn random_backup_code() -> String {
    let mut b = [0u8; 10];
    crate::crypto::fill_random(&mut b);
    in_groups(&hex::encode(b))
}

/// `1357e-0b074-…`: how backup codes are shown and hashed. Those made before
/// they got longer have two groups.
pub(super) fn in_groups(code: &str) -> String {
    let chars: Vec<char> = code.chars().collect();
    let groups: Vec<String> = chars.chunks(5).map(String::from_iter).collect();
    groups.join("-")
}

#[cfg(test)]
mod tests {
    use crate::auth::{create_user, test_auth, test_password, Auth, LoginOutcome};
    use crate::db::test_db;
    use crate::error::Result;
    use filetag_shared::TwoFaEnable;

    /// Turned on by somebody who has just signed in as `alice` with `pass`.
    async fn enable(auth: &Auth, pass: &str, code: &str) -> Result<Vec<String>> {
        let done = auth.login("alice", pass, "1.1.1.1").await?;
        let LoginOutcome::Tokens { access, .. } = done else {
            panic!("no code expected yet")
        };
        let by = auth.jwt.verify(&access)?;
        let with = TwoFaEnable {
            code: code.into(),
            password: pass.into(),
            signed: None,
        };
        auth.enable_twofa("", &by, with, "1.1.1.1").await
    }

    #[tokio::test]
    async fn twofa_flow_with_backup_code() {
        let (_d, db) = test_db();
        let auth = test_auth(&db);
        let pass = test_password();
        let uid = db
            .write_sync(|c| create_user(c, "alice", "a@x", &pass))
            .unwrap();
        let (secret, url) = auth.setup_twofa(uid, "alice").await.unwrap();
        assert!(url.starts_with("otpauth://totp/"));
        assert!(!auth.twofa_enabled(uid).await.unwrap());
        let code = auth
            .totp(&secret, "alice")
            .unwrap()
            .generate_current()
            .to_string();
        let backups = enable(&auth, &pass, &code).await.unwrap();
        assert_eq!(backups.len(), 10);
        assert_eq!(backups[0].len(), "xxxxx-xxxxx-xxxxx-xxxxx".len());
        // The code used to enable cannot be replayed to log in.
        assert!(
            !auth.verify_twofa(uid, &code).await.unwrap(),
            "TOTP replay must be refused"
        );

        let out = auth.login("alice", &pass, "1.1.1.1").await.unwrap();
        let LoginOutcome::TwoFaRequired { pending, .. } = out else {
            panic!("2fa expected")
        };
        assert!(auth.complete_twofa(&pending, "not-a-code").await.is_err());
        let done = auth.complete_twofa(&pending, &backups[0]).await.unwrap();
        assert!(matches!(done, LoginOutcome::Tokens { .. }));
        // backup codes are single-use
        assert!(!auth.verify_twofa(uid, &backups[0]).await.unwrap());
        // and may be typed without the dash, in capitals, with blanks
        let typed = format!(" {} ", backups[1].replace('-', " ").to_uppercase());
        assert!(auth.verify_twofa(uid, &typed).await.unwrap());
        assert!(!auth.verify_twofa(uid, &backups[1]).await.unwrap());
        // Those made before codes got longer still work, once.
        let old = "0a1b2-c3d4e";
        db.write_sync(move |c| {
            let sql = "INSERT INTO user_backup_codes(user_id, code_hash) VALUES (?,?)";
            Ok(c.execute(sql, crate::db::params![uid, super::hash_token(old)])?)
        })
        .unwrap();
        assert!(auth.verify_twofa(uid, "0A1B2C3D4E").await.unwrap());
        assert!(!auth.verify_twofa(uid, old).await.unwrap());
        for junk in ["", "-", "中文字碼", "é"] {
            assert!(!auth.verify_twofa(uid, junk).await.unwrap(), "{junk}");
        }

        // Setting up again cannot switch off what is in use.
        db.write_sync(|c| Ok(c.execute("UPDATE user_2fa SET is_enabled=TRUE", [])?))
            .unwrap();
        assert!(auth.setup_twofa(uid, "alice").await.is_err());
        assert!(auth.twofa_enabled(uid).await.unwrap());
    }

    /// Without a code only what was never turned on is removed: not what is
    /// turned on while that waits for its turn to write.
    #[tokio::test(flavor = "multi_thread")]
    async fn what_is_turned_on_meanwhile_takes_a_code_to_turn_off() {
        use std::sync::mpsc::channel;
        let (_d, db) = test_db();
        let auth = std::sync::Arc::new(test_auth(&db));
        let pass = test_password();
        let uid = db
            .write_sync(|c| create_user(c, "alice", "a@x", &pass))
            .unwrap();
        auth.setup_twofa(uid, "alice").await.unwrap();
        // Its owner is turning it on: that is being written.
        let (started, has_started) = channel();
        let (finish, may_finish) = channel::<()>();
        let owner = db.clone();
        let owner = std::thread::spawn(move || {
            owner.write_tx_sync(|c| {
                started.send(()).unwrap();
                may_finish.recv().unwrap();
                Ok(c.execute("UPDATE user_2fa SET is_enabled=TRUE", [])?)
            })
        });
        has_started.recv().unwrap();
        let other = auth.clone();
        let off = tokio::spawn(async move { other.disable_twofa(uid, "000000").await });
        // Long enough for it to see that nothing is turned on yet.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        finish.send(()).unwrap();
        owner.join().unwrap().unwrap();
        assert!(off.await.unwrap().is_err(), "turned off without a code");
        assert!(auth.twofa_enabled(uid).await.unwrap());
    }

    #[tokio::test]
    async fn codes_may_be_typed_the_way_apps_show_them() {
        let (_d, db) = test_db();
        let auth = test_auth(&db);
        let pass = test_password();
        let uid = db
            .write_sync(|c| create_user(c, "alice", "a@x", &pass))
            .unwrap();
        // The app shows the name after a colon, so it cannot have one itself.
        let (secret, url) = auth.setup_twofa(uid, "corp:alice").await.unwrap();
        assert!(url.contains("corp_alice"), "{url}");
        let code = auth
            .totp(&secret, "alice")
            .unwrap()
            .generate_current()
            .to_string();
        let shown = format!(" {} {}", &code[..3], &code[3..]);
        assert!(enable(&auth, &pass, &shown).await.is_ok());
        assert_eq!(super::plain_code("１２３ 456"), "123456");
    }
}
