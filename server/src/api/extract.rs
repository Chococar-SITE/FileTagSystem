use super::error::{ApiError, ApiResult};
use super::AppState;
use crate::auth::policy::IN_FORCE;
pub use crate::auth::Principal;
use crate::clock;
use crate::error::Error;
use crate::models::Action;
use crate::perm::is_system_admin;
use axum::extract::rejection::JsonRejection;
use axum::extract::{FromRequest, FromRequestParts, Request};
use axum::http::request::Parts;
use axum::http::StatusCode;
use axum_extra::extract::CookieJar;
use filetag_shared::CONFIRM;
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;

pub const COOKIE_ACCESS: &str = "ft_access";
pub const COOKIE_REFRESH: &str = "ft_refresh";
pub const COOKIE_PENDING: &str = "ft_pending";

impl FromRequestParts<AppState> for Principal {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let jar = CookieJar::from_headers(&parts.headers);
        let token = jar
            .get(COOKIE_ACCESS)
            .ok_or(Error::Unauthorized)?
            .value()
            .to_string();
        let claims = state.auth.jwt().verify(&token)?;
        let uid = claims.uid;
        let sid = claims.sid.clone();
        let require_2fa = state.cfg.require_admin_2fa;
        let (active, epoch, signed_in, principal) = state
            .db
            .read(move |c| {
                // The session must belong to this very account: SQLite may
                // reuse a deleted user's id, and the session row (gone with
                // the old account) is what tells the two apart.
                let sql = format!(
                    "SELECT u.is_active, u.session_epoch, s.id IS NOT NULL, s.passkey_at, {IN_FORCE}
                     FROM users u LEFT JOIN user_sessions s
                       ON s.id=?2 AND s.user_id=u.id AND s.revoked_at IS NULL
                     WHERE u.id=?1"
                );
                let (active, epoch, signed_in, passkey_at, in_force) =
                    c.query_row(&sql, crate::db::params![uid, sid], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                    })?;
                let caller = Principal::signed_in(c, uid, require_2fa, in_force, passkey_at)?;
                Ok::<(bool, i64, bool, _), Error>((active, epoch, signed_in, caller))
            })
            .await
            .map_err(|e| match e {
                Error::NotFound => Error::Unauthorized, // the account is gone
                // A database in trouble is no reason to sign everybody out.
                e => e,
            })?;
        // Sessions revoked after this token was issued (password change or
        // reset, deactivation, signing this device out) end immediately, not
        // when the token expires.
        if !active || claims.sep != epoch || !signed_in {
            return Err(Error::Unauthorized.into());
        }
        Ok(principal)
    }
}

impl Principal {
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

    /// Before an important change, a session left open, or a stolen cookie, is
    /// not enough: where system administrators need a passkey, they confirm
    /// with it, if they have not just done so. Nobody else is ever asked.
    ///
    /// To be called after the check of the rights and before anything is done.
    /// Which endpoints do is in the table of `tests/admin_passkey.rs`.
    pub async fn require_fresh(&self, state: &AppState) -> ApiResult<()> {
        if !self.in_force || self.is_fresh(clock::now()) {
            return Ok(());
        }
        let uid = self.user_id;
        match state.db.read(move |c| is_system_admin(c, uid)).await? {
            true => Err(Error::Forbidden(CONFIRM.into()).into()),
            false => Ok(()),
        }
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
