use super::error::{ApiError, ApiResult};
use super::AppState;
use crate::auth::Claims;
pub use crate::auth::Principal;
use crate::clock;
use crate::error::Error;
use crate::models::Action;
use crate::perm::is_system_admin;
use axum::body::Bytes;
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
        let who = signed_in(state, claims.clone()).await?;
        parts.extensions.insert(Sender {
            state: state.clone(),
            claims,
            who: who.clone(),
        });
        Ok(who)
    }
}

async fn signed_in(state: &AppState, claims: Claims) -> ApiResult<Principal> {
    let require_2fa = state.cfg.require_admin_2fa;
    let read = move |c: &_| Principal::signed_in(c, &claims, require_2fa);
    Ok(state.db.read(read).await?)
}

/// Who sends the request, as found when it started.
#[derive(Clone)]
struct Sender {
    state: AppState,
    claims: Claims,
    who: Principal,
}

impl Sender {
    fn of(req: &Request) -> Option<Self> {
        req.extensions().get().cloned()
    }

    /// Once the body is there. It may take its sender hours, on purpose: until
    /// after the session was ended, the account closed, or a right taken away.
    async fn check_again(sender: Option<Self>) -> ApiResult<()> {
        let Some(Sender { state, claims, who }) = sender else {
            return Ok(()); // for everybody, like signing in
        };
        // One that was moved away from hears of no change any more.
        state.db.must_be_open()?;
        match signed_in(&state, claims).await? == who {
            true => Ok(()),
            false => Err(Error::conflict("your rights have changed; try again").into()),
        }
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
/// After a [`Principal`] it also checks that the sender is still who they were.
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
        let sender = Sender::of(&req);
        // Not by way of `Value`: that takes up to 90 times the memory of the body,
        // whatever is in it.
        let body = axum::Json::<Box<RawValue>>::from_request(req, state).await;
        Sender::check_again(sender).await?;
        match body {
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

/// A body that may be left out. Like [`Json`], it checks the sender again.
pub struct Whole(pub Bytes);

impl<S: Send + Sync> FromRequest<S> for Whole {
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let sender = Sender::of(&req);
        let body = Bytes::from_request(req, state).await;
        Sender::check_again(sender).await?;
        Ok(Whole(
            body.map_err(|_| Error::invalid("invalid request body"))?,
        ))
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
