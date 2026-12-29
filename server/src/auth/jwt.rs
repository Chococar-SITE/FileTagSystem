//! Signed session tokens: JWTs with HMAC-SHA256 (HS256), which only we issue
//! and only we read. A shared key is all that takes, so there is no public-key
//! signature here for a quantum computer to forge (§6.4, §7.2).

use crate::error::{Error, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64URL;
use base64::Engine;
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const PURPOSE_ACCESS: &str = "access";
const PURPOSE_PENDING: &str = "2fa_pending";
/// `{"typ":"JWT","alg":"HS256"}`. Compared as a whole: a token has no say in
/// how it is checked, which rules out `alg=none` and the like.
const HEADER: &str = "eyJ0eXAiOiJKV1QiLCJhbGciOiJIUzI1NiJ9";
/// Seconds a token is accepted after it expired, for clocks that were set back.
const LEEWAY: u64 = 5;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Claims {
    pub uid: i64,
    pub pur: String,
    pub exp: u64,
    pub iat: u64,
    /// The user's session epoch when issued (`users.session_epoch`).
    #[serde(default)]
    pub sep: i64,
    /// The signed-in device (`user_sessions.id`); empty on pending tokens.
    #[serde(default)]
    pub sid: String,
}

impl Claims {
    /// Seconds until the token expires.
    pub fn left_secs(&self) -> u64 {
        self.exp.saturating_sub(now())
    }
}

#[derive(Clone)]
pub struct Jwt {
    /// With the key already in it.
    mac: Hmac<Sha256>,
    access_ttl: Duration,
    pending_ttl: Duration,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl Jwt {
    pub fn new(key: &[u8], access_ttl: Duration) -> Result<Self> {
        if key.len() < 32 {
            return Err(Error::internal("jwt key must be at least 32 bytes"));
        }
        Ok(Jwt {
            mac: Hmac::new_from_slice(key).map_err(Error::internal)?,
            access_ttl,
            pending_ttl: Duration::from_secs(300),
        })
    }

    fn sign(&self, uid: i64, sep: i64, sid: &str, pur: &str, ttl: Duration) -> Result<String> {
        let iat = now();
        let claims = Claims {
            uid,
            pur: pur.into(),
            iat,
            exp: iat + ttl.as_secs(),
            sep,
            sid: sid.into(),
        };
        let claims = serde_json::to_vec(&claims).map_err(Error::internal)?;
        let signed = format!("{HEADER}.{}", B64URL.encode(claims));
        let tag = self.mac.clone().chain_update(&signed).finalize();
        Ok(format!("{signed}.{}", B64URL.encode(tag.into_bytes())))
    }

    /// What a token signed by us says, whatever it is for and however old.
    fn open(&self, token: &str) -> Option<Claims> {
        let (signed, tag) = token.rsplit_once('.')?;
        let tag = B64URL.decode(tag).ok()?;
        let mac = self.mac.clone().chain_update(signed);
        mac.verify_slice(&tag).ok()?; // in constant time
        let claims = signed.strip_prefix(HEADER)?.strip_prefix('.')?;
        serde_json::from_slice(&B64URL.decode(claims).ok()?).ok()
    }

    /// An access token for session `sid`, stamped with the user's current
    /// session epoch.
    pub fn issue(&self, uid: i64, sep: i64, sid: &str) -> Result<String> {
        self.sign(uid, sep, sid, PURPOSE_ACCESS, self.access_ttl)
    }

    pub fn issue_pending(&self, uid: i64, sep: i64) -> Result<String> {
        self.sign(uid, sep, "", PURPOSE_PENDING, self.pending_ttl)
    }

    fn verify_purpose(&self, token: &str, pur: &str) -> Result<Claims> {
        self.open(token)
            .filter(|c| c.pur == pur && c.exp.saturating_add(LEEWAY) >= now())
            .ok_or(Error::Unauthorized)
    }

    pub fn verify(&self, token: &str) -> Result<Claims> {
        self.verify_purpose(token, PURPOSE_ACCESS)
    }

    pub fn verify_pending(&self, token: &str) -> Result<Claims> {
        self.verify_purpose(token, PURPOSE_PENDING)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jwt() -> Jwt {
        Jwt::new(b"0123456789abcdef0123456789abcdef", Duration::from_secs(60)).unwrap()
    }

    #[test]
    fn round_trip_and_purpose() {
        let j = jwt();
        let t = j.issue(7, 0, "s").unwrap();
        assert_eq!(j.verify(&t).unwrap().uid, 7);
        assert!(j.verify_pending(&t).is_err());
        let p = j.issue_pending(7, 0).unwrap();
        assert!(j.verify(&p).is_err());
        assert!(j.verify_pending(&p).is_ok());
    }

    #[test]
    fn rejects_alg_none_and_tampering() {
        let j = jwt();
        let header = B64URL.encode(r#"{"alg":"none","typ":"JWT"}"#);
        let body = B64URL.encode(format!(
            r#"{{"uid":1,"pur":"access","exp":{},"iat":0}}"#,
            now() + 600
        ));
        assert!(j.verify(&format!("{header}.{body}.")).is_err());
        let t = j.issue(1, 0, "s").unwrap();
        let mut parts: Vec<&str> = t.split('.').collect();
        let forged = B64URL.encode(format!(
            r#"{{"uid":2,"pur":"access","exp":{},"iat":0}}"#,
            now() + 600
        ));
        parts[1] = &forged;
        assert!(j.verify(&parts.join(".")).is_err());
        let other = Jwt::new(
            b"another-key-another-key-another!!",
            Duration::from_secs(60),
        )
        .unwrap();
        assert!(other.verify(&t).is_err());
    }

    /// A token made with Python's `hmac`: the format is the standard one, and
    /// stays the same from one version to the next.
    #[test]
    fn known_answer() {
        let t = "eyJ0eXAiOiJKV1QiLCJhbGciOiJIUzI1NiJ9.eyJ1aWQiOjcsInB1ciI6ImFjY2Vzcy\
                 IsImV4cCI6OTk5OTk5OTk5OTksImlhdCI6MCwic2VwIjozLCJzaWQiOiJzIn0.nJTSXC\
                 BSVbGrDTUd9yFb_d-TX7ElqGXwHiuuVAqFKoA";
        let c = jwt().verify(t).unwrap();
        assert_eq!((c.uid, c.sep, c.sid.as_str()), (7, 3, "s"));
        // Nothing less than the whole signature will do.
        for cut in [1, 4, 22, 42, 43] {
            assert!(jwt().verify(&t[..t.len() - cut]).is_err(), "{cut}");
        }
        assert!(jwt().verify("").is_err());
        assert!(jwt().verify("a.b.c").is_err());
    }

    #[test]
    fn expires() {
        let j = jwt();
        let make = |ago: u64| {
            let c = format!(
                r#"{{"uid":1,"pur":"access","exp":{},"iat":0}}"#,
                now() - ago
            );
            let signed = format!("{HEADER}.{}", B64URL.encode(c));
            let tag = j.mac.clone().chain_update(&signed).finalize();
            format!("{signed}.{}", B64URL.encode(tag.into_bytes()))
        };
        assert!(j.verify(&make(0)).is_ok());
        assert!(j.verify(&make(LEEWAY + 2)).is_err());
    }

    #[test]
    fn short_key_refused() {
        assert!(Jwt::new(b"short", Duration::from_secs(1)).is_err());
    }
}
