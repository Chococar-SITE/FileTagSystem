use super::error::{ApiError, ApiResult};
use super::AppState;
use crate::auth::Claims;
use crate::db::Connection;
use crate::error::Error;
use crate::models::Action;
use crate::perm::Resolver;
use axum::extract::rejection::JsonRejection;
use axum::extract::{FromRequest, FromRequestParts, Request};
use axum::http::request::Parts;
use axum::http::StatusCode;
use axum_extra::extract::CookieJar;
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;

pub const COOKIE_ACCESS: &str = "ft_access";
pub const COOKIE_REFRESH: &str = "ft_refresh";
pub const COOKIE_PENDING: &str = "ft_pending";

/// The authenticated caller plus group memberships (§6.3.1).
#[derive(Debug, Clone)]
pub struct Principal {
    pub user_id: i64,
    pub groups: Vec<i64>,
    /// `REQUIRE_ADMIN_2FA` is on and the account has no 2FA.
    pub needs_2fa: bool,
}

/// Of the access token. It may have been taken back since it was issued: see
/// [`Principal::signed_in`].
impl FromRequestParts<AppState> for Claims {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let jar = CookieJar::from_headers(&parts.headers);
        let token = jar.get(COOKIE_ACCESS).ok_or(Error::Unauthorized)?;
        Ok(state.auth.jwt().verify(token.value())?)
    }
}

impl FromRequestParts<AppState> for Principal {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let claims = Claims::from_request_parts(parts, state).await?;
        let require_2fa = state.cfg.require_admin_2fa;
        let who = state
            .db
            .read(move |c| Principal::signed_in(c, &claims, require_2fa))
            .await;
        Ok(who?)
    }
}

impl Principal {
    /// Whose token it is. Sessions revoked after it was issued (password change
    /// or reset, deactivation, signing this device out) end immediately, not
    /// when the token expires.
    pub fn signed_in(
        c: &Connection,
        claims: &Claims,
        require_2fa: bool,
    ) -> crate::error::Result<Self> {
        // The session must belong to this very account: SQLite may
        // reuse a deleted user's id, and the session row (gone with
        // the old account) is what tells the two apart.
        let found = c.query_row(
            "SELECT is_active, session_epoch,
                    EXISTS (SELECT 1 FROM user_sessions
                            WHERE id=?2 AND user_id=?1 AND revoked_at IS NULL)
             FROM users WHERE id=?1",
            crate::db::params![claims.uid, claims.sid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        );
        let (active, epoch, signed_in): (bool, i64, bool) = found.map_err(|e| match e.into() {
            Error::NotFound => Error::Unauthorized, // the account is gone
            // A database in trouble is no reason to sign everybody out.
            e => e,
        })?;
        if !active || claims.sep != epoch || !signed_in {
            return Err(Error::Unauthorized);
        }
        Principal::load(c, claims.uid, require_2fa)
    }

    pub fn load(c: &Connection, user_id: i64, require_2fa: bool) -> crate::error::Result<Self> {
        Ok(Principal {
            user_id,
            groups: crate::auth::user_group_ids(c, user_id)?,
            needs_2fa: require_2fa && !crate::auth::Auth::has_2fa(c, user_id)?,
        })
    }

    /// The rules that count for them on one storage. All checks go through
    /// here, or an admin without the 2FA they need would keep some rights.
    pub fn rules(&self, c: &Connection, storage: i64) -> crate::error::Result<Resolver> {
        let rules = Resolver::load(c, self.user_id, &self.groups, storage)?;
        Ok(if self.needs_2fa {
            rules.without_admin()
        } else {
            rules
        })
    }

    pub async fn require(
        &self,
        state: &AppState,
        storage: i64,
        path: &str,
        action: Action,
    ) -> ApiResult<()> {
        if state.can(self, storage, path, action).await {
            Ok(())
        } else {
            Err(Error::forbidden().into())
        }
    }

    pub async fn require_system(&self, state: &AppState, action: Action) -> ApiResult<()> {
        self.require(state, 0, "", action).await
    }
}

/// JSON body extractor whose rejection is a generic 400 (no parser detail).
/// It lets no NUL character in: PostgreSQL has no way to store one.
pub struct Json<T>(pub T);

/// Is there an escaped NUL in this JSON? A bare one is no JSON to begin with.
fn has_nul(json: &str) -> bool {
    let mut rest = json;
    while let Some(at) = rest.find('\\') {
        rest = &rest[at + 1..];
        if rest.starts_with("u0000") {
            return true;
        }
        // What is escaped may be a backslash.
        rest = rest.get(1..).unwrap_or_default();
    }
    false
}

impl<T: DeserializeOwned, S: Send + Sync> FromRequest<S> for Json<T> {
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let invalid = || Error::invalid("invalid request body");
        // Not by way of `Value`: that takes up to 90 times the memory of the body,
        // whatever is in it.
        match axum::Json::<Box<RawValue>>::from_request(req, state).await {
            Ok(axum::Json(v)) if has_nul(v.get()) => Err(invalid().into()),
            Ok(axum::Json(v)) => Ok(Json(serde_json::from_str(v.get()).map_err(|_| invalid())?)),
            Err(JsonRejection::MissingJsonContentType(_)) => {
                Err(Error::invalid("expected application/json").into())
            }
            Err(e) if e.status() == StatusCode::PAYLOAD_TOO_LARGE => {
                Err(Error::invalid("too much at once").into())
            }
            Err(_) => Err(invalid().into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::has_nul;

    #[test]
    fn escaped_nul() {
        for json in [r#""\u0000""#, r#"{"a\\\u0000":1}"#, r#""\n\u0000""#] {
            assert!(has_nul(json), "{json}");
        }
        for json in [r#""\\u0000""#, r#""\u0001 u0000""#, r#""長\\""#, r"\", ""] {
            assert!(!has_nul(json), "{json}");
        }
    }
}
