use crate::error::{Error, Result};
use jsonwebtoken::{decode, encode, Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const PURPOSE_ACCESS: &str = "access";
const PURPOSE_PENDING: &str = "2fa_pending";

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

/// HS256 issuer/verifier. HS256 is the ONLY accepted algorithm, which rejects
/// `alg=none` and RS256→HS256 downgrades (§6.4).
#[derive(Clone)]
pub struct Jwt {
    enc: EncodingKey,
    dec: DecodingKey,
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
            enc: EncodingKey::from_secret(key).map_err(Error::internal)?,
            dec: DecodingKey::from_secret(key).map_err(Error::internal)?,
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
        encode(&Header::new(Algorithm::HS256), &claims, &self.enc).map_err(Error::internal)
    }

    /// An access token for session `sid`, stamped with the user's current
    /// session epoch.
    pub fn issue(&self, uid: i64, sep: i64, sid: &str) -> Result<String> {
        self.sign(uid, sep, sid, PURPOSE_ACCESS, self.access_ttl)
    }

    pub fn issue_pending(&self, uid: i64) -> Result<String> {
        self.sign(uid, 0, "", PURPOSE_PENDING, self.pending_ttl)
    }

    fn verify_purpose(&self, token: &str, pur: &str) -> Result<Claims> {
        let mut v = Validation::new(Algorithm::HS256);
        v.algorithms = vec![Algorithm::HS256];
        v.leeway = 5;
        v.set_required_spec_claims(&["exp"]);
        let data = decode::<Claims>(token, &self.dec, &v).map_err(|_| Error::Unauthorized)?;
        if data.claims.pur != pur {
            return Err(Error::Unauthorized);
        }
        Ok(data.claims)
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
    use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
    use base64::Engine;

    fn jwt() -> Jwt {
        Jwt::new(b"0123456789abcdef0123456789abcdef", Duration::from_secs(60)).unwrap()
    }

    #[test]
    fn round_trip_and_purpose() {
        let j = jwt();
        let t = j.issue(7, 0, "s").unwrap();
        assert_eq!(j.verify(&t).unwrap().uid, 7);
        assert!(j.verify_pending(&t).is_err());
        let p = j.issue_pending(7).unwrap();
        assert!(j.verify(&p).is_err());
        assert!(j.verify_pending(&p).is_ok());
    }

    #[test]
    fn rejects_alg_none_and_tampering() {
        let j = jwt();
        let header = B64.encode(r#"{"alg":"none","typ":"JWT"}"#);
        let body = B64.encode(format!(
            r#"{{"uid":1,"pur":"access","exp":{},"iat":0}}"#,
            now() + 600
        ));
        assert!(j.verify(&format!("{header}.{body}.")).is_err());
        let t = j.issue(1, 0, "s").unwrap();
        let mut parts: Vec<&str> = t.split('.').collect();
        let forged = B64.encode(format!(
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

    #[test]
    fn short_key_refused() {
        assert!(Jwt::new(b"short", Duration::from_secs(1)).is_err());
    }
}
