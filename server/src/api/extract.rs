use super::error::{ApiError, ApiResult};
use super::AppState;
use crate::error::Error;
use crate::models::Action;
use axum::extract::rejection::JsonRejection;
use axum::extract::{FromRequest, FromRequestParts, Request};
use axum::http::request::Parts;
use axum_extra::extract::CookieJar;
use serde::de::DeserializeOwned;
use serde_json::Value;

pub const COOKIE_ACCESS: &str = "ft_access";
pub const COOKIE_REFRESH: &str = "ft_refresh";
pub const COOKIE_PENDING: &str = "ft_pending";

/// The authenticated caller plus group memberships (§6.3.1).
#[derive(Debug, Clone)]
pub struct Principal {
    pub user_id: i64,
    pub groups: Vec<i64>,
}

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
        let (active, epoch, signed_in, groups) = state
            .db
            .read(move |c| {
                // The session must belong to this very account: SQLite may
                // reuse a deleted user's id, and the session row (gone with
                // the old account) is what tells the two apart.
                let (active, epoch, signed_in): (bool, i64, bool) = c.query_row(
                    "SELECT is_active, session_epoch,
                            EXISTS (SELECT 1 FROM user_sessions
                                    WHERE id=?2 AND user_id=?1 AND revoked_at IS NULL)
                     FROM users WHERE id=?1",
                    crate::db::params![uid, sid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?;
                Ok((
                    active,
                    epoch,
                    signed_in,
                    crate::auth::user_group_ids(c, uid)?,
                ))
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
        Ok(Principal {
            user_id: uid,
            groups,
        })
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
}

/// JSON body extractor whose rejection is a generic 400 (no parser detail).
/// It lets no NUL character in: PostgreSQL has no way to store one.
pub struct Json<T>(pub T);

fn has_nul(v: &Value) -> bool {
    match v {
        Value::String(s) => s.contains('\0'),
        Value::Array(a) => a.iter().any(has_nul),
        Value::Object(o) => o.iter().any(|(k, v)| k.contains('\0') || has_nul(v)),
        _ => false,
    }
}

impl<T: DeserializeOwned, S: Send + Sync> FromRequest<S> for Json<T> {
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let invalid = || Error::invalid("invalid request body");
        match axum::Json::<Value>::from_request(req, state).await {
            Ok(axum::Json(v)) if has_nul(&v) => Err(invalid().into()),
            Ok(axum::Json(v)) => Ok(Json(serde_json::from_value(v).map_err(|_| invalid())?)),
            Err(JsonRejection::MissingJsonContentType(_)) => {
                Err(Error::invalid("expected application/json").into())
            }
            Err(_) => Err(invalid().into()),
        }
    }
}
