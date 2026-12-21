//! TOTP 2FA (§6.1): secrets stored AES-GCM encrypted (§7.2), one-time backup
//! codes stored hashed.

use super::tokens::hash_token;
use super::Auth;
use crate::error::{Error, Result};
use rand::RngCore;
use rusqlite::{params, OptionalExtension};
use totp_rs::{Algorithm, Builder, Secret, Totp};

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
            .with_account_name(account.to_string())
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
                c.execute(
                    "INSERT INTO user_2fa(user_id, totp_secret, is_enabled) VALUES (?,?,0)
                     ON CONFLICT(user_id) DO UPDATE SET totp_secret=excluded.totp_secret, is_enabled=0",
                    params![uid, enc],
                )?;
                Ok(())
            })
            .await?;
        Ok((secret, url))
    }

    async fn load_secret(&self, uid: i64) -> Result<Option<(String, bool)>> {
        let row: Option<(Option<String>, bool)> = self
            .db
            .read(move |c| {
                Ok(c.query_row(
                    "SELECT totp_secret, is_enabled FROM user_2fa WHERE user_id=?",
                    [uid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?)
            })
            .await?;
        match row {
            Some((Some(enc), enabled)) => Ok(Some((self.keys.decrypt_str(&enc)?, enabled))),
            _ => Ok(None),
        }
    }

    pub async fn twofa_enabled(&self, uid: i64) -> Result<bool> {
        Ok(self.load_secret(uid).await?.is_some_and(|(_, e)| e))
    }

    fn code_ok(&self, secret: &str, code: &str) -> bool {
        let code = code.trim();
        code.len() == 6
            && self
                .totp(secret, "x")
                .ok()
                .and_then(|t| t.check_current(code))
                .is_some()
    }

    /// Verifies a code against the pending secret, enables 2FA, and returns
    /// ten fresh backup codes (shown once).
    pub async fn enable_twofa(&self, uid: i64, code: &str) -> Result<Vec<String>> {
        let (secret, _) = self
            .load_secret(uid)
            .await?
            .ok_or_else(|| Error::invalid("run 2FA setup first"))?;
        if !self.code_ok(&secret, code) {
            return Err(Error::invalid("invalid code"));
        }
        let codes: Vec<String> = (0..10).map(|_| random_backup_code()).collect();
        let hashes: Vec<String> = codes.iter().map(|c| hash_token(c)).collect();
        self.db
            .write(move |c| {
                let tx = c.transaction()?;
                tx.execute("UPDATE user_2fa SET is_enabled=1 WHERE user_id=?", [uid])?;
                tx.execute("DELETE FROM user_backup_codes WHERE user_id=?", [uid])?;
                for h in &hashes {
                    tx.execute(
                        "INSERT INTO user_backup_codes(user_id, code_hash) VALUES (?,?)",
                        params![uid, h],
                    )?;
                }
                tx.commit()?;
                Ok(())
            })
            .await?;
        Ok(codes)
    }

    /// Disables 2FA. Requires a current code (or backup code) so a stolen
    /// session alone cannot strip the second factor.
    pub async fn disable_twofa(&self, uid: i64, code: &str) -> Result<()> {
        if self.twofa_enabled(uid).await? && !self.verify_twofa(uid, code).await? {
            return Err(Error::invalid("invalid code"));
        }
        self.db
            .write(move |c| {
                let tx = c.transaction()?;
                tx.execute("DELETE FROM user_2fa WHERE user_id=?", [uid])?;
                tx.execute("DELETE FROM user_backup_codes WHERE user_id=?", [uid])?;
                tx.commit()?;
                Ok(())
            })
            .await
    }

    /// Accepts a current TOTP code or an unused backup code (consumed).
    pub async fn verify_twofa(&self, uid: i64, code: &str) -> Result<bool> {
        let Some((secret, true)) = self.load_secret(uid).await? else {
            return Ok(false);
        };
        if self.code_ok(&secret, code) {
            return Ok(true);
        }
        let h = hash_token(code.trim());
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

fn random_backup_code() -> String {
    let mut b = [0u8; 5];
    rand::rngs::OsRng.fill_bytes(&mut b);
    let h = hex::encode(b);
    format!("{}-{}", &h[..5], &h[5..])
}

#[cfg(test)]
mod tests {
    use crate::auth::{create_user, test_auth, LoginOutcome};
    use crate::db::test_db;

    #[tokio::test]
    async fn twofa_flow_with_backup_code() {
        let (_d, db) = test_db();
        let auth = test_auth(&db);
        let uid = db
            .write_sync(|c| create_user(c, "alice", "a@x", "password123"))
            .unwrap();
        let (secret, url) = auth.setup_twofa(uid, "alice").await.unwrap();
        assert!(url.starts_with("otpauth://totp/"));
        assert!(!auth.twofa_enabled(uid).await.unwrap());
        let code = auth
            .totp(&secret, "alice")
            .unwrap()
            .generate_current()
            .to_string();
        let backups = auth.enable_twofa(uid, &code).await.unwrap();
        assert_eq!(backups.len(), 10);

        let out = auth.login("alice", "password123", "1.1.1.1").await.unwrap();
        let LoginOutcome::TwoFaRequired { pending, .. } = out else {
            panic!("2fa expected")
        };
        assert!(auth.complete_twofa(&pending, "not-a-code").await.is_err());
        let done = auth.complete_twofa(&pending, &backups[0]).await.unwrap();
        assert!(matches!(done, LoginOutcome::Tokens { .. }));
        // backup codes are single-use
        assert!(!auth.verify_twofa(uid, &backups[0]).await.unwrap());
    }
}
