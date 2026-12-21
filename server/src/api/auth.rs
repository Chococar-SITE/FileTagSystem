use super::error::ApiResult;
use super::extract::{Json, Principal, COOKIE_ACCESS, COOKIE_PENDING, COOKIE_REFRESH};
use super::middleware::client_ip;
use super::AppState;
use crate::audit;
use crate::auth::LoginOutcome;
use crate::error::Error;
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum_extra::extract::cookie::{Cookie, SameSite};
use axum_extra::extract::CookieJar;
use filetag_shared::{
    CodeRequest, LoginRequest, LoginResponse, MeResponse, PasswordChange, ProvidersResponse,
};
use serde::Deserialize;
use serde_json::json;
use std::net::SocketAddr;
use std::time::Duration;

const COOKIE_OAUTH_STATE: &str = "ft_oauth_state";
const COOKIE_OAUTH_VERIFIER: &str = "ft_oauth_verifier";

fn secure(state: &AppState, headers: &HeaderMap) -> bool {
    state.cfg.cookie_secure
        || (state.cfg.trust_proxy
            && headers
                .get("x-forwarded-proto")
                .and_then(|v| v.to_str().ok())
                == Some("https"))
}

/// httpOnly + SameSite=Strict cookie (§6.4).
fn cookie(
    name: &'static str,
    value: String,
    path: &'static str,
    ttl: Duration,
    secure: bool,
) -> Cookie<'static> {
    Cookie::build((name, value))
        .path(path)
        .http_only(true)
        .secure(secure)
        .same_site(SameSite::Strict)
        .max_age(time_dur(ttl))
        .build()
}

fn time_dur(d: Duration) -> time::Duration {
    time::Duration::seconds(d.as_secs() as i64)
}

fn removal(name: &'static str, path: &'static str) -> Cookie<'static> {
    Cookie::build((name, ""))
        .path(path)
        .http_only(true)
        .max_age(time_dur(Duration::ZERO))
        .build()
}

fn with_tokens(
    jar: CookieJar,
    state: &AppState,
    sec: bool,
    access: String,
    refresh: String,
) -> CookieJar {
    jar.add(cookie(
        COOKIE_ACCESS,
        access,
        "/",
        state.cfg.access_ttl,
        sec,
    ))
    .add(cookie(
        COOKIE_REFRESH,
        refresh,
        "/api/auth",
        state.cfg.refresh_ttl,
        sec,
    ))
}

fn clear_all(jar: CookieJar) -> CookieJar {
    jar.add(removal(COOKIE_ACCESS, "/"))
        .add(removal(COOKIE_REFRESH, "/api/auth"))
        .add(removal(COOKIE_PENDING, "/api/auth"))
}

pub async fn login(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(req): Json<LoginRequest>,
) -> ApiResult<Response> {
    let ip = client_ip(&state, &headers, Some(peer));
    let sec = secure(&state, &headers);
    match state.auth.login(&req.username, &req.password, &ip).await {
        Ok(out) => {
            let (uid, twofa) = match &out {
                LoginOutcome::Tokens { user, .. } => (user.id, false),
                LoginOutcome::TwoFaRequired { user, .. } => (user.id, true),
            };
            state
                .db
                .write(move |c| {
                    audit::log(
                        c,
                        Some(uid),
                        audit::LOGIN,
                        None,
                        None,
                        Some(json!({"ip": ip, "twofa": twofa})),
                    )
                })
                .await?;
            Ok(match out {
                LoginOutcome::Tokens {
                    user,
                    access,
                    refresh,
                } => (
                    with_tokens(jar, &state, sec, access, refresh),
                    axum::Json(LoginResponse {
                        user: Some(user),
                        twofa_required: false,
                    }),
                )
                    .into_response(),
                LoginOutcome::TwoFaRequired { pending, .. } => (
                    jar.add(cookie(
                        COOKIE_PENDING,
                        pending,
                        "/api/auth",
                        Duration::from_secs(300),
                        sec,
                    )),
                    axum::Json(LoginResponse {
                        user: None,
                        twofa_required: true,
                    }),
                )
                    .into_response(),
            })
        }
        Err(Error::InvalidCredentials) => {
            let uname: String = req.username.chars().take(64).collect();
            state
                .db
                .write(move |c| {
                    audit::log(
                        c,
                        None,
                        audit::LOGIN_FAIL,
                        None,
                        None,
                        Some(json!({"username": uname, "ip": ip})),
                    )
                })
                .await?;
            Err(Error::InvalidCredentials.into())
        }
        Err(e) => Err(e.into()),
    }
}

pub async fn twofa_login(
    State(state): State<AppState>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(req): Json<CodeRequest>,
) -> ApiResult<Response> {
    let pending = jar
        .get(COOKIE_PENDING)
        .ok_or(Error::Unauthorized)?
        .value()
        .to_string();
    match state.auth.complete_twofa(&pending, &req.code).await? {
        LoginOutcome::Tokens {
            user,
            access,
            refresh,
        } => {
            let sec = secure(&state, &headers);
            let jar = with_tokens(
                jar.add(removal(COOKIE_PENDING, "/api/auth")),
                &state,
                sec,
                access,
                refresh,
            );
            Ok((
                jar,
                axum::Json(LoginResponse {
                    user: Some(user),
                    twofa_required: false,
                }),
            )
                .into_response())
        }
        LoginOutcome::TwoFaRequired { .. } => Err(Error::InvalidCredentials.into()),
    }
}

pub async fn logout(State(state): State<AppState>, jar: CookieJar) -> ApiResult<Response> {
    if let Some(r) = jar.get(COOKIE_REFRESH).map(|c| c.value().to_string()) {
        let auth = state.auth.clone();
        state.db.write(move |c| auth.logout(c, &r)).await?;
    }
    Ok((clear_all(jar), StatusCode::NO_CONTENT).into_response())
}

pub async fn refresh(
    State(state): State<AppState>,
    headers: HeaderMap,
    jar: CookieJar,
) -> ApiResult<Response> {
    let Some(tok) = jar.get(COOKIE_REFRESH).map(|c| c.value().to_string()) else {
        return Err(Error::Unauthorized.into());
    };
    let auth = state.auth.clone();
    match state.db.write(move |c| auth.rotate_refresh(c, &tok)).await {
        Ok((access, refresh, _)) => {
            let sec = secure(&state, &headers);
            Ok((
                with_tokens(jar, &state, sec, access, refresh),
                StatusCode::NO_CONTENT,
            )
                .into_response())
        }
        Err(_) => Ok((clear_all(jar), super::error::ApiError(Error::Unauthorized)).into_response()),
    }
}

pub async fn me(State(state): State<AppState>, p: Principal) -> ApiResult<axum::Json<MeResponse>> {
    let uid = p.user_id;
    let user = state
        .db
        .read(move |c| crate::auth::get_user(c, uid))
        .await?;
    let twofa_enabled = state.auth.twofa_enabled(uid).await?;
    let is_admin = state.can_system(&p, crate::models::Action::Admin).await;
    Ok(axum::Json(MeResponse {
        user,
        twofa_enabled,
        is_admin,
    }))
}

/// Changes the caller's own password; other sessions end, this one gets
/// fresh cookies.
pub async fn change_password(
    State(state): State<AppState>,
    p: Principal,
    headers: HeaderMap,
    jar: CookieJar,
    Json(req): Json<PasswordChange>,
) -> ApiResult<Response> {
    let (access, refresh) = state
        .auth
        .change_password(p.user_id, &req.current, &req.new)
        .await?;
    let sec = secure(&state, &headers);
    Ok((
        with_tokens(jar, &state, sec, access, refresh),
        StatusCode::NO_CONTENT,
    )
        .into_response())
}

pub async fn twofa_setup(
    State(state): State<AppState>,
    p: Principal,
) -> ApiResult<axum::Json<serde_json::Value>> {
    let uid = p.user_id;
    let user = state
        .db
        .read(move |c| crate::auth::get_user(c, uid))
        .await?;
    if state.auth.twofa_enabled(uid).await? {
        return Err(Error::conflict("2FA is already enabled; disable it first").into());
    }
    let (secret, url) = state.auth.setup_twofa(uid, &user.username).await?;
    Ok(axum::Json(json!({"secret": secret, "otpauth_url": url})))
}

pub async fn twofa_enable(
    State(state): State<AppState>,
    p: Principal,
    Json(req): Json<CodeRequest>,
) -> ApiResult<axum::Json<serde_json::Value>> {
    let codes = state.auth.enable_twofa(p.user_id, &req.code).await?;
    let uid = p.user_id;
    state
        .db
        .write(move |c| {
            audit::log(
                c,
                Some(uid),
                audit::TWOFA_CHANGE,
                None,
                None,
                Some(json!({"enabled": true})),
            )
        })
        .await?;
    Ok(axum::Json(json!({"backup_codes": codes})))
}

pub async fn twofa_disable(
    State(state): State<AppState>,
    p: Principal,
    Json(req): Json<CodeRequest>,
) -> ApiResult<StatusCode> {
    state.auth.disable_twofa(p.user_id, &req.code).await?;
    let uid = p.user_id;
    state
        .db
        .write(move |c| {
            audit::log(
                c,
                Some(uid),
                audit::TWOFA_CHANGE,
                None,
                None,
                Some(json!({"enabled": false})),
            )
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn providers(State(state): State<AppState>) -> axum::Json<ProvidersResponse> {
    axum::Json(ProvidersResponse {
        providers: state.auth.oauth_names(),
    })
}

/// Starts OAuth: state + PKCE verifier in short-lived cookies, then redirect.
pub async fn oauth_start(
    State(state): State<AppState>,
    Path(provider): Path<String>,
    headers: HeaderMap,
    jar: CookieJar,
) -> ApiResult<Response> {
    if !state.auth.oauth_configured(&provider) {
        return Err(Error::NotFound.into());
    }
    let st = crate::auth::new_state();
    let pkce = crate::auth::new_pkce();
    let url = state.auth.auth_code_url(&provider, &st, &pkce.challenge)?;
    let sec = secure(&state, &headers);
    // SameSite=Lax: the provider redirects back cross-site with a top-level GET.
    let mk = |n: &'static str, v: String| {
        Cookie::build((n, v))
            .path("/api/auth")
            .http_only(true)
            .secure(sec)
            .same_site(SameSite::Lax)
            .max_age(time_dur(Duration::from_secs(600)))
            .build()
    };
    let jar = jar
        .add(mk(COOKIE_OAUTH_STATE, st))
        .add(mk(COOKIE_OAUTH_VERIFIER, pkce.verifier));
    Ok((jar, Redirect::to(&url)).into_response())
}

#[derive(Deserialize)]
pub struct CallbackQuery {
    #[serde(default)]
    code: String,
    #[serde(default)]
    state: String,
}

pub async fn oauth_callback(
    State(state): State<AppState>,
    Path(provider): Path<String>,
    Query(q): Query<CallbackQuery>,
    headers: HeaderMap,
    jar: CookieJar,
) -> ApiResult<Response> {
    let st = jar.get(COOKIE_OAUTH_STATE).map(|c| c.value().to_string());
    let verifier = jar
        .get(COOKIE_OAUTH_VERIFIER)
        .map(|c| c.value().to_string());
    let jar = jar
        .add(removal(COOKIE_OAUTH_STATE, "/api/auth"))
        .add(removal(COOKIE_OAUTH_VERIFIER, "/api/auth"));
    let (Some(st), Some(verifier)) = (st, verifier) else {
        return Ok((jar, Redirect::to("/login?error=oauth")).into_response());
    };
    if q.code.is_empty() || q.state.is_empty() || !constant_eq(&st, &q.state) {
        return Ok((jar, Redirect::to("/login?error=oauth")).into_response());
    }
    let ou = match state
        .auth
        .exchange_and_fetch(&provider, &q.code, &verifier)
        .await
    {
        Ok(u) => u,
        Err(e) => {
            tracing::warn!("oauth exchange failed: {e}");
            return Ok((jar, Redirect::to("/login?error=oauth")).into_response());
        }
    };
    let sec = secure(&state, &headers);
    match state.auth.login_with_oauth(&provider, ou).await {
        Ok(LoginOutcome::Tokens {
            access, refresh, ..
        }) => Ok((
            with_tokens(jar, &state, sec, access, refresh),
            Redirect::to("/"),
        )
            .into_response()),
        Ok(LoginOutcome::TwoFaRequired { pending, .. }) => Ok((
            jar.add(cookie(
                COOKIE_PENDING,
                pending,
                "/api/auth",
                Duration::from_secs(300),
                sec,
            )),
            Redirect::to("/login?twofa=1"),
        )
            .into_response()),
        Err(Error::Forbidden(m)) if m == "signup_disabled" => {
            Ok((jar, Redirect::to("/login?error=no_account")).into_response())
        }
        Err(Error::Forbidden(_)) => {
            Ok((jar, Redirect::to("/login?error=email_unverified")).into_response())
        }
        Err(e) => Err(e.into()),
    }
}

fn constant_eq(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}
