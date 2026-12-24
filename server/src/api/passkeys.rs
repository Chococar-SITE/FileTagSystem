//! Passkeys (§6.5): signing in with one, and one's own list of them.

use super::admin::sys_admin;
use super::auth::{record, welcome};
use super::error::ApiResult;
use super::extract::{Json, Principal, COOKIE_ACCESS};
use super::middleware::client_ip;
use super::AppState;
use crate::audit;
use crate::auth::{self, policy, Claims, LoginOutcome, WRONG_PASSWORD};
use crate::error::{Error, Result};
use crate::perm;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use axum_extra::extract::CookieJar;
use filetag_shared::{
    AdminPasskey, AdminPasskeys, CodeRequest, NameRequest, NewPasskey, PasskeyAssertion,
    PasskeyCode, PasskeyCodeStart, PasskeyCodeUse, PasskeyInfo, PasskeyStart, SignFor,
};
use serde_json::json;
use std::net::SocketAddr;

/// The address the page was opened under, as the browser says. The Origin check
/// (`middleware`) has made sure that it is ours, where there is one: here there
/// must be.
pub(super) fn origin(headers: &HeaderMap) -> Result<&str> {
    let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
    origin.ok_or_else(|| Error::invalid("the Origin header is missing"))
}

/// The session a request comes from. [`Principal`] has checked it.
pub(super) fn session(state: &AppState, jar: &CookieJar) -> Result<Claims> {
    let token = jar.get(COOKIE_ACCESS).ok_or(Error::Unauthorized)?;
    state.auth.jwt().verify(token.value())
}

pub async fn login_start(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<axum::Json<serde_json::Value>> {
    Ok(axum::Json(state.auth.ask_for_passkey(origin(&headers)?)?))
}

pub async fn login(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(req): Json<PasskeyAssertion>,
) -> ApiResult<Response> {
    let ip = client_ip(&state.cfg, &headers, Some(peer));
    let detail = json!({ "passkey": true });
    let from = (&headers, peer);
    let outcome = state
        .auth
        .login_with_passkey(origin(&headers)?, req, &ip)
        .await;
    match outcome {
        Ok(LoginOutcome::Tokens {
            user,
            access,
            refresh,
        }) => welcome(&state, jar, user, access, refresh, detail, from).await,
        Ok(LoginOutcome::TwoFaRequired { .. }) => Err(Error::InvalidCredentials.into()),
        Err(e) => {
            if matches!(e, Error::InvalidCredentials) {
                record(&state, None, audit::LOGIN_FAIL, detail, from).await?;
            }
            Err(e.into())
        }
    }
}

/// With a one-time code; not signed in, like the next one.
pub async fn code_start(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<CodeRequest>,
) -> ApiResult<axum::Json<PasskeyCodeStart>> {
    let ip = client_ip(&state.cfg, &headers, Some(peer));
    let answer = state
        .auth
        .ask_with_code(origin(&headers)?, &req.code, &ip)
        .await?;
    Ok(axum::Json(answer))
}

pub async fn code_use(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(req): Json<PasskeyCodeUse>,
) -> ApiResult<Response> {
    let ip = client_ip(&state.cfg, &headers, Some(peer));
    match state.auth.use_code(origin(&headers)?, req, &ip).await? {
        LoginOutcome::Tokens {
            user,
            access,
            refresh,
        } => {
            let (detail, from) = (json!({ "passkey": true }), (&headers, peer));
            welcome(&state, jar, user, access, refresh, detail, from).await
        }
        LoginOutcome::TwoFaRequired { .. } => Err(Error::InvalidCredentials.into()),
    }
}

/// The first step of what takes a passkey although one is signed in.
pub async fn sign_start(
    State(state): State<AppState>,
    _: Principal,
    headers: HeaderMap,
    jar: CookieJar,
    Json(what): Json<SignFor>,
) -> ApiResult<axum::Json<serde_json::Value>> {
    let by = session(&state, &jar)?;
    let origin = origin(&headers)?;
    let options = state.auth.ask_to_agree(origin, &by, what).await?;
    Ok(axum::Json(options))
}

/// Before an important change (see [`Principal::require_fresh`]).
pub async fn confirm(
    State(state): State<AppState>,
    _: Principal,
    headers: HeaderMap,
    jar: CookieJar,
    Json(signed): Json<PasskeyAssertion>,
) -> ApiResult<StatusCode> {
    let by = session(&state, &jar)?;
    let origin = origin(&headers)?;
    state.auth.confirm_session(origin, &by, signed).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// A one-time code for a system administrator, asked for by one.
pub async fn make_code(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(signed): Json<PasskeyAssertion>,
) -> ApiResult<(StatusCode, axum::Json<PasskeyCode>)> {
    sys_admin(&state, &p).await?;
    let by = session(&state, &jar)?;
    let origin = origin(&headers)?;
    let code = state.auth.code_for(origin, &by, id, signed).await?;
    Ok((StatusCode::CREATED, axum::Json(PasskeyCode { code })))
}

/// The passkeys of all system administrators, so that they see one that does
/// not belong there, and who has none; and whether they need one.
pub async fn of_admins(
    State(state): State<AppState>,
    p: Principal,
) -> ApiResult<axum::Json<AdminPasskeys>> {
    sys_admin(&state, &p).await?;
    let answer = state.db.read(|c| {
        let mut ids = perm::system_admins(c)?;
        ids.sort_unstable();
        let one = |id| {
            Ok(AdminPasskey {
                id,
                username: auth::get_user(c, id)?.username,
                passkeys: auth::list_passkeys(c, id)?,
            })
        };
        Ok(AdminPasskeys {
            state: policy::state(c)?,
            admins: ids.into_iter().map(one).collect::<Result<_>>()?,
        })
    });
    Ok(axum::Json(answer.await?))
}

/// They sign in only with a passkey from now on. There is no way back here:
/// that is `recover-admin --password`.
pub async fn turn_on(
    State(state): State<AppState>,
    p: Principal,
    headers: HeaderMap,
    jar: CookieJar,
    Json(signed): Json<PasskeyAssertion>,
) -> ApiResult<StatusCode> {
    sys_admin(&state, &p).await?;
    let by = session(&state, &jar)?;
    let origin = origin(&headers)?;
    state.auth.turn_on_policy(origin, &by, signed).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn list(
    State(state): State<AppState>,
    p: Principal,
) -> ApiResult<axum::Json<Vec<PasskeyInfo>>> {
    let uid = p.user_id;
    let list = state.db.read(move |c| auth::list_passkeys(c, uid)).await?;
    Ok(axum::Json(list))
}

pub async fn add_start(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    p: Principal,
    headers: HeaderMap,
    jar: CookieJar,
    Json(req): Json<PasskeyStart>,
) -> ApiResult<axum::Json<serde_json::Value>> {
    let by = session(&state, &jar)?;
    let ip = client_ip(&state.cfg, &headers, Some(peer));
    let options = state
        .auth
        .ask_for_new_passkey(origin(&headers)?, &by, &req, &ip)
        .await;
    if matches!(&options, Err(Error::Invalid(m)) if m == WRONG_PASSWORD) {
        let (uid, detail) = (Some(p.user_id), json!({"passkey_add": true}));
        record(&state, uid, audit::LOGIN_FAIL, detail, (&headers, peer)).await?;
    }
    Ok(axum::Json(options?))
}

pub async fn add(
    State(state): State<AppState>,
    _: Principal,
    headers: HeaderMap,
    jar: CookieJar,
    Json(req): Json<NewPasskey>,
) -> ApiResult<StatusCode> {
    let by = session(&state, &jar)?;
    let origin = origin(&headers)?;
    state.auth.add_passkey(origin, &by, &req).await?;
    Ok(StatusCode::CREATED)
}

pub async fn rename(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
    Json(req): Json<NameRequest>,
) -> ApiResult<StatusCode> {
    let uid = p.user_id;
    state
        .db
        .write_tx(move |c| auth::rename_passkey(c, uid, id, &req.name))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn remove(
    State(state): State<AppState>,
    p: Principal,
    jar: CookieJar,
    Path(id): Path<i64>,
) -> ApiResult<StatusCode> {
    p.require_fresh(&state).await?;
    let by = session(&state, &jar)?;
    state
        .db
        .write_tx(move |c| auth::remove_passkey(c, &by, id))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
