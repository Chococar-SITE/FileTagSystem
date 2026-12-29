//! OAuth 2 login with `state` + PKCE (S256) (§6.4). Accounts are linked or
//! created only from a provider-verified email.

use super::users::{session_epoch, MAX_USERNAME};
use super::{hash_password, Auth, LoginOutcome};
use crate::db::params;
use crate::error::{Error, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64URL;
use base64::Engine;
use rusqlite::OptionalExtension;
use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Debug, Clone)]
pub struct OAuthProvider {
    /// "google" (OIDC userinfo) or "github".
    pub kind: String,
    pub client_id: String,
    pub client_secret: String,
    pub auth_url: String,
    pub token_url: String,
    pub user_url: String,
    /// GitHub only: verified-email endpoint.
    pub emails_url: Option<String>,
    pub redirect_url: String,
    pub scopes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthUser {
    pub provider_id: String,
    pub email: String,
    pub email_verified: bool,
}

pub struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

fn random_url(n: usize) -> String {
    let mut b = vec![0u8; n];
    crate::crypto::fill_random(&mut b);
    B64URL.encode(b)
}

pub fn new_state() -> String {
    random_url(24)
}

pub fn new_pkce() -> Pkce {
    let verifier = random_url(32);
    let challenge = B64URL.encode(Sha256::digest(verifier.as_bytes()));
    Pkce {
        verifier,
        challenge,
    }
}

fn derive_username(email: &str) -> String {
    let local = email.split('@').next().unwrap_or("");
    let s: String = local
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .take(MAX_USERNAME - 8) // room for a number
        .collect();
    if s.is_empty() {
        "user".into()
    } else {
        s
    }
}

impl Auth {
    pub fn register_oauth(&mut self, name: &str, p: OAuthProvider) {
        self.oauth.insert(name.to_string(), p);
    }

    pub fn oauth_names(&self) -> Vec<String> {
        self.oauth.keys().cloned().collect()
    }

    pub fn oauth_configured(&self, name: &str) -> bool {
        self.oauth.contains_key(name)
    }

    pub fn auth_code_url(&self, name: &str, state: &str, challenge: &str) -> Result<String> {
        let p = self.oauth.get(name).ok_or(Error::NotFound)?;
        let mut url = url::Url::parse(&p.auth_url).map_err(Error::internal)?;
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &p.client_id)
            .append_pair("redirect_uri", &p.redirect_url)
            .append_pair("scope", &p.scopes.join(" "))
            .append_pair("state", state)
            .append_pair("code_challenge", challenge)
            .append_pair("code_challenge_method", "S256");
        Ok(url.into())
    }

    /// Swaps the code (with the PKCE verifier) and fetches the identity.
    pub async fn exchange_and_fetch(
        &self,
        name: &str,
        code: &str,
        verifier: &str,
    ) -> Result<OAuthUser> {
        let p = self.oauth.get(name).ok_or(Error::NotFound)?;
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Tok {
            access_token: String,
            error: String,
        }
        let resp = self
            .http
            .post(&p.token_url)
            .header("Accept", "application/json")
            .form(&[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", &p.redirect_url),
                ("client_id", &p.client_id),
                ("client_secret", &p.client_secret),
                ("code_verifier", verifier),
            ])
            .send()
            .await
            .map_err(Error::internal)?;
        let status = resp.status();
        let tok: Tok = resp.json().await.unwrap_or_default();
        // GitHub refuses with a 200, too.
        if !status.is_success() || tok.access_token.is_empty() {
            return Err(Error::internal(format!(
                "no access token from {}: {status} {:?}",
                p.token_url, tok.error
            )));
        }
        let get = |url: String| {
            let req = self
                .http
                .get(url)
                .bearer_auth(&tok.access_token)
                .header("Accept", "application/json")
                .header("User-Agent", "FileTagSystem");
            async move {
                let r = req.send().await.map_err(Error::internal)?;
                if !r.status().is_success() {
                    return Err(Error::internal(format!(
                        "oauth userinfo failed: {}",
                        r.status()
                    )));
                }
                r.json::<serde_json::Value>().await.map_err(Error::internal)
            }
        };
        let u = get(p.user_url.clone()).await?;
        if p.kind == "github" {
            let id = u
                .get("id")
                .and_then(|v| v.as_i64())
                .ok_or_else(|| Error::internal("github user invalid"))?;
            let mut out = OAuthUser {
                provider_id: id.to_string(),
                email: String::new(),
                email_verified: false,
            };
            if let Some(eurl) = &p.emails_url {
                if let Some(list) = get(eurl.clone()).await?.as_array() {
                    if let Some(e) = list
                        .iter()
                        .find(|e| e["primary"] == true && e["verified"] == true)
                    {
                        out.email = e["email"].as_str().unwrap_or_default().to_string();
                        out.email_verified = !out.email.is_empty();
                    }
                }
            }
            Ok(out)
        } else {
            let verified = matches!(&u["email_verified"], serde_json::Value::Bool(true))
                || u["email_verified"].as_str() == Some("true");
            Ok(OAuthUser {
                provider_id: u["sub"].as_str().unwrap_or_default().to_string(),
                email: u["email"].as_str().unwrap_or_default().to_string(),
                email_verified: verified,
            })
        }
    }

    /// Maps a provider identity to a local user: existing link → that user;
    /// otherwise only with a verified email, link to the account with that
    /// email or create one (§6.4). Then completes login (2FA still applies).
    pub async fn login_with_oauth(&self, provider: &str, ou: OAuthUser) -> Result<LoginOutcome> {
        if ou.provider_id.is_empty() {
            return Err(Error::InvalidCredentials);
        }
        let provider = provider.to_string();
        let allow_signup = self.oauth_allow_signup;
        // Unusable password for OAuth-only accounts.
        let hash = tokio::task::spawn_blocking(|| hash_password(&random_url(24)))
            .await
            .map_err(Error::internal)??;
        let uid = self
            .db
            .write(move |c| {
                let tx = c.transaction()?;
                let linked: Option<i64> = tx
                    .query_row(
                        "SELECT user_id FROM user_oauth WHERE provider=? AND provider_id=?",
                        params![provider, ou.provider_id],
                        |r| r.get(0),
                    )
                    .optional()?;
                if let Some(uid) = linked {
                    return Ok(uid);
                }
                if !ou.email_verified || ou.email.is_empty() {
                    return Err(Error::Forbidden("email_unverified".into()));
                }
                // Addresses differ in case between providers and what an admin
                // typed; two accounts differing only in case are ambiguous.
                let same: Vec<i64> = tx
                    .prepare("SELECT id FROM users WHERE lower(email)=lower(?) LIMIT 2")?
                    .query_map([&ou.email], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                if same.len() > 1 {
                    return Err(Error::Forbidden("signup_disabled".into()));
                }
                let existing = same.first().copied();
                let uid = match existing {
                    Some(id) => id,
                    // Closed by default: a public server must not hand an
                    // account to anyone with a GitHub or Google login.
                    None if !allow_signup => {
                        return Err(Error::Forbidden("signup_disabled".into()))
                    }
                    None => {
                        let base = derive_username(&ou.email);
                        let mut username = base.clone();
                        let mut i = 1;
                        while tx
                            .query_row("SELECT 1 FROM users WHERE username=?", [&username], |_| {
                                Ok(())
                            })
                            .optional()?
                            .is_some()
                        {
                            username = format!("{base}{i}");
                            i += 1;
                        }
                        tx.insert(
                            "INSERT INTO users(username, email, password_hash) VALUES (?,?,?)",
                            params![username, ou.email, hash],
                        )?
                    }
                };
                tx.execute(
                    "INSERT INTO user_oauth(user_id, provider, provider_id) VALUES (?,?,?)",
                    params![uid, provider, ou.provider_id],
                )?;
                tx.commit()?;
                Ok(uid)
            })
            .await?;
        let epoch = self.db.read(move |c| session_epoch(c, uid)).await?;
        self.finish_login(uid, epoch).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{create_user, test_auth, test_password};
    use crate::db::test_db;

    #[test]
    fn pkce_challenge_is_s256_of_verifier() {
        let p = new_pkce();
        assert_eq!(
            p.challenge,
            B64URL.encode(Sha256::digest(p.verifier.as_bytes()))
        );
        assert_ne!(new_state(), new_state());
        assert_eq!(derive_username("a.b+c@x.com"), "a.bc");
        assert_eq!(derive_username("@x"), "user");
        assert!(derive_username(&"a".repeat(300)).len() < MAX_USERNAME);
    }

    #[tokio::test]
    async fn unverified_email_cannot_link_or_create() {
        let (_d, db) = test_db();
        let auth = test_auth(&db);
        db.write_sync(|c| create_user(c, "bob", "bob@x.com", &test_password()))
            .unwrap();
        let r = auth
            .login_with_oauth(
                "github",
                OAuthUser {
                    provider_id: "9".into(),
                    email: "bob@x.com".into(),
                    email_verified: false,
                },
            )
            .await;
        assert!(matches!(r, Err(Error::Forbidden(_))));
        // verified → links to the existing account, and the link is reused
        let ok = auth
            .login_with_oauth(
                "github",
                OAuthUser {
                    provider_id: "9".into(),
                    email: "bob@x.com".into(),
                    email_verified: true,
                },
            )
            .await
            .unwrap();
        let LoginOutcome::Tokens { user, .. } = ok else {
            panic!()
        };
        assert_eq!(user.username, "bob");
        let again = auth
            .login_with_oauth(
                "github",
                OAuthUser {
                    provider_id: "9".into(),
                    email: String::new(),
                    email_verified: false,
                },
            )
            .await
            .unwrap();
        assert!(matches!(again, LoginOutcome::Tokens { .. }));
    }

    #[tokio::test]
    async fn signup_only_when_enabled() {
        let (_d, db) = test_db();
        let mut auth = test_auth(&db);
        let carol = || OAuthUser {
            provider_id: "77".into(),
            email: "carol@x.com".into(),
            email_verified: true,
        };
        let r = auth.login_with_oauth("google", carol()).await;
        assert!(matches!(r, Err(Error::Forbidden(m)) if m == "signup_disabled"));
        assert_eq!(db.read_sync(crate::auth::count_users).unwrap(), 0);
        auth.oauth_allow_signup = true;
        let ok = auth.login_with_oauth("google", carol()).await.unwrap();
        let LoginOutcome::Tokens { user, .. } = ok else {
            panic!()
        };
        assert_eq!(user.username, "carol");
    }

    #[test]
    fn auth_url_has_state_and_pkce() {
        let (_d, db) = test_db();
        let mut auth = test_auth(&db);
        auth.register_oauth(
            "github",
            OAuthProvider {
                kind: "github".into(),
                client_id: "cid".into(),
                client_secret: "s".into(),
                auth_url: "https://example.test/authorize".into(),
                token_url: "https://example.test/token".into(),
                user_url: "https://example.test/user".into(),
                emails_url: None,
                redirect_url: "https://app.test/cb".into(),
                scopes: vec!["read:user".into()],
            },
        );
        let u = auth.auth_code_url("github", "st", "ch").unwrap();
        assert!(
            u.contains("state=st")
                && u.contains("code_challenge=ch")
                && u.contains("code_challenge_method=S256")
        );
        assert!(auth.auth_code_url("nope", "s", "c").is_err());
    }

    /// Providers say what is set up wrongly, GitHub even with a 200.
    #[tokio::test]
    async fn a_refused_code_says_why() {
        use axum::{http::StatusCode, routing::post, Json, Router};
        let no = |status, why| move || async move { (status, Json(serde_json::json!(why))) };
        let github = serde_json::json!({"error": "incorrect_client_credentials"});
        let google = serde_json::json!({"error": "invalid_client"});
        let app = Router::new()
            .route("/github", post(no(StatusCode::OK, github)))
            .route("/google", post(no(StatusCode::UNAUTHORIZED, google)))
            .route("/down", post(|| async { StatusCode::BAD_GATEWAY }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let (_d, db) = test_db();
        let mut auth = test_auth(&db);
        for (name, why) in [
            ("github", "incorrect_client_credentials"),
            ("google", "401 Unauthorized \"invalid_client\""),
            ("down", "502"),
        ] {
            auth.register_oauth(
                name,
                OAuthProvider {
                    kind: name.into(),
                    client_id: "cid".into(),
                    client_secret: "s".into(),
                    auth_url: format!("{base}/authorize"),
                    token_url: format!("{base}/{name}"),
                    user_url: format!("{base}/user"),
                    emails_url: None,
                    redirect_url: "https://app.test/cb".into(),
                    scopes: vec![],
                },
            );
            let e = auth.exchange_and_fetch(name, "c", "v").await.unwrap_err();
            assert!(e.to_string().contains(why), "{e}");
        }
    }
}
