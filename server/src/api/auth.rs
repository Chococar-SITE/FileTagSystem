use super::error::ApiResult;
use super::extract::{Json, Principal, COOKIE_ACCESS, COOKIE_PENDING, COOKIE_REFRESH};
use super::middleware::{by_https, client_ip};
use super::passkeys::{origin, session};
use super::AppState;
use crate::audit;
use crate::auth::{policy, AdminNeeds, Claims, Ended, LoginOutcome, WRONG_PASSWORD};
use crate::db::Connection;
use crate::error::{Error, Result};
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum_extra::extract::cookie::{Cookie, SameSite};
use axum_extra::extract::CookieJar;
use filetag_shared::{
    AdminProof, CodeRequest, CountResponse, LoginRequest, LoginResponse, MeResponse,
    PasswordChange, ProvidersResponse, SessionInfo, TwoFaEnable, User,
};
use serde::Deserialize;
use serde_json::json;
use std::net::SocketAddr;
use std::time::Duration;

const COOKIE_OAUTH_STATE: &str = "ft_oauth_state";
const COOKIE_OAUTH_VERIFIER: &str = "ft_oauth_verifier";

fn secure(state: &AppState, headers: &HeaderMap) -> bool {
    by_https(&state.cfg, headers)
}

/// [`secure`] for the session of `refresh`. One that has proven a passkey may
/// carry all rights, and many forget `COOKIE_SECURE`, so there it is enough that
/// the browser says it is at an https address. Not for the others: where the
/// same name is opened with http too, nobody could sign in there any more.
async fn secure_session(state: &AppState, headers: &HeaderMap, refresh: &str) -> ApiResult<bool> {
    let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
    if secure(state, headers) || !origin.is_some_and(|o| o.starts_with("https://")) {
        return Ok(secure(state, headers));
    }
    let refresh = refresh.to_string();
    let proven = move |c: &Connection| crate::auth::is_proven(c, &refresh);
    Ok(state.db.read(proven).await?)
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

/// Notes where a newly signed-in session comes from (IP, browser), for the
/// owner's device list. Best effort: a failure here never fails the login.
async fn describe(state: &AppState, refresh: &str, headers: &HeaderMap, peer: SocketAddr) {
    let ip = client_ip(&state.cfg, headers, Some(peer));
    let ua = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let refresh = refresh.to_string();
    if let Err(e) = state
        .db
        .write(move |c| crate::auth::describe_session(c, &refresh, &ip, &ua))
        .await
    {
        tracing::warn!("session metadata: {e}");
    }
}

/// Audits a sign-in attempt and where it came from.
pub(super) async fn record(
    state: &AppState,
    user: Option<i64>,
    action: &'static str,
    mut detail: serde_json::Value,
    (headers, peer): (&HeaderMap, SocketAddr),
) -> ApiResult<()> {
    detail["ip"] = client_ip(&state.cfg, headers, Some(peer)).into();
    Ok(state
        .db
        .write(move |c| audit::log(c, user, action, None, None, Some(detail)))
        .await?)
}

/// The answer to somebody who has signed in without a step left to do.
pub(super) async fn welcome(
    state: &AppState,
    jar: CookieJar,
    user: User,
    access: String,
    refresh: String,
    detail: serde_json::Value,
    (headers, peer): (&HeaderMap, SocketAddr),
) -> ApiResult<Response> {
    let uid = Some(user.id);
    record(state, uid, audit::LOGIN, detail, (headers, peer)).await?;
    describe(state, &refresh, headers, peer).await;
    let sec = secure_session(state, headers, &refresh).await?;
    let jar = with_tokens(jar, state, sec, access, refresh);
    Ok((
        jar,
        axum::Json(LoginResponse {
            user: Some(user),
            twofa_required: false,
        }),
    )
        .into_response())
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
    let ip = client_ip(&state.cfg, &headers, Some(peer));
    let sec = secure(&state, &headers);
    match state.auth.login(&req.username, &req.password, &ip).await {
        Ok(out) => {
            let (uid, action) = match &out {
                LoginOutcome::Tokens { user, .. } => (user.id, audit::LOGIN),
                LoginOutcome::TwoFaRequired { user, .. } => (user.id, audit::LOGIN_PENDING),
            };
            record(&state, Some(uid), action, json!({}), (&headers, peer)).await?;
            if let LoginOutcome::Tokens { refresh, .. } = &out {
                describe(&state, refresh, &headers, peer).await;
            }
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
            record(
                &state,
                None,
                audit::LOGIN_FAIL,
                json!({ "username": uname }),
                (&headers, peer),
            )
            .await?;
            Err(Error::InvalidCredentials.into())
        }
        Err(e) => Err(e.into()),
    }
}

pub async fn twofa_login(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(req): Json<CodeRequest>,
) -> ApiResult<Response> {
    let pending = jar
        .get(COOKIE_PENDING)
        .ok_or(Error::Unauthorized)?
        .value()
        .to_string();
    let outcome = state.auth.complete_twofa(&pending, &req.code).await;
    if let (Err(Error::InvalidCredentials), Ok(claims)) =
        (&outcome, state.auth.jwt().verify_pending(&pending))
    {
        let (uid, detail) = (Some(claims.uid), json!({"twofa": true}));
        record(&state, uid, audit::LOGIN_FAIL, detail, (&headers, peer)).await?;
    }
    match outcome? {
        LoginOutcome::Tokens {
            user,
            access,
            refresh,
        } => {
            let jar = jar.add(removal(COOKIE_PENDING, "/api/auth"));
            let (detail, from) = (json!({"twofa": true}), (&headers, peer));
            welcome(&state, jar, user, access, refresh, detail, from).await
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
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    jar: CookieJar,
) -> ApiResult<Response> {
    let Some(tok) = jar.get(COOKIE_REFRESH).map(|c| c.value().to_string()) else {
        return Err(Error::Unauthorized.into());
    };
    // Who may repeat it (see `auth::tokens`).
    let ip = client_ip(&state.cfg, &headers, Some(peer));
    let browser = headers.get(header::USER_AGENT);
    let browser = String::from_utf8_lossy(browser.map(|v| v.as_bytes()).unwrap_or_default());
    let (auth, browser) = (state.auth.clone(), browser.into_owned());
    let rotate = move |c: &mut Connection| auth.rotate_refresh(c, &tok, (&ip, &browser));
    match state.db.write(rotate).await {
        Ok((access, refresh, _)) => {
            let sec = secure_session(&state, &headers, &refresh).await?;
            Ok((
                with_tokens(jar, &state, sec, access, refresh),
                StatusCode::NO_CONTENT,
            )
                .into_response())
        }
        // Only a refused token ends the session; a transient failure (busy
        // database, …) must not sign anyone out.
        Err(Error::Unauthorized) => {
            Ok((clear_all(jar), super::error::ApiError(Error::Unauthorized)).into_response())
        }
        Err(e) => Err(e.into()),
    }
}

pub async fn me(
    State(state): State<AppState>,
    p: Principal,
    claims: Claims,
) -> ApiResult<axum::Json<MeResponse>> {
    let uid = p.user_id;
    let twofa_enabled = state.auth.twofa_enabled(uid).await?;
    let is_admin = state.can_system(&p, crate::models::Action::Admin).await;
    let can_manage = state.can_system(&p, crate::models::Action::Manage).await;
    let (user, admin_needs_2fa, admin_passkey) = state
        .db
        .read(move |c| {
            let user = crate::auth::get_user(c, uid)?;
            let system_admin = crate::perm::is_system_admin(c, uid)?;
            let needs = p.admin_needs(|| Ok(system_admin))?;
            let needs_2fa = needs == Some(AdminNeeds::TwoFa)
                && crate::perm::admin_somewhere(c, uid, &p.groups)?;
            let proven = p.passkey_at.is_some();
            let passkey = match policy::state(c)? {
                _ if !system_admin => AdminProof::No,
                _ if needs == Some(AdminNeeds::Passkey) => AdminProof::Needed,
                policy::State::On if proven => AdminProof::Yes,
                policy::State::New if !proven => AdminProof::First,
                _ => AdminProof::No,
            };
            Ok((user, needs_2fa, passkey))
        })
        .await?;
    Ok(axum::Json(MeResponse {
        user,
        twofa_enabled,
        is_admin,
        admin_needs_2fa,
        admin_passkey,
        can_manage,
        access_ttl_secs: state.cfg.access_ttl.as_secs(),
        access_left_secs: Some(claims.left_secs()),
    }))
}

/// Changes the caller's own password; other sessions end, this one gets
/// fresh cookies.
pub async fn change_password(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    p: Principal,
    headers: HeaderMap,
    jar: CookieJar,
    Json(req): Json<PasswordChange>,
) -> ApiResult<Response> {
    let by = session(&state, &jar)?;
    let ip = client_ip(&state.cfg, &headers, Some(peer));
    let changed = state
        .auth
        .change_password(by, &req.current, &req.new, &ip)
        .await;
    if matches!(&changed, Err(Error::Invalid(m)) if m == WRONG_PASSWORD) {
        let (uid, detail) = (Some(p.user_id), json!({"password_change": true}));
        record(&state, uid, audit::LOGIN_FAIL, detail, (&headers, peer)).await?;
    }
    let (access, refresh) = changed?;
    describe(&state, &refresh, &headers, peer).await;
    let sec = secure_session(&state, &headers, &refresh).await?;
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
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    p: Principal,
    headers: HeaderMap,
    jar: CookieJar,
    Json(req): Json<TwoFaEnable>,
) -> ApiResult<axum::Json<serde_json::Value>> {
    let by = session(&state, &jar)?;
    let ip = client_ip(&state.cfg, &headers, Some(peer));
    // Only a passkey needs it, and refuses this one.
    let origin = origin(&headers).unwrap_or_default();
    let codes = state.auth.enable_twofa(origin, &by, req, &ip).await;
    if matches!(&codes, Err(Error::Invalid(m)) if m == WRONG_PASSWORD) {
        let (uid, detail) = (Some(p.user_id), json!({"twofa_enable": true}));
        record(&state, uid, audit::LOGIN_FAIL, detail, (&headers, peer)).await?;
    }
    Ok(axum::Json(json!({"backup_codes": codes?})))
}

pub async fn twofa_disable(
    State(state): State<AppState>,
    p: Principal,
    Json(req): Json<CodeRequest>,
) -> ApiResult<StatusCode> {
    state.auth.disable_twofa(p.user_id, &req.code).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn providers(State(state): State<AppState>) -> ApiResult<axum::Json<ProvidersResponse>> {
    Ok(axum::Json(ProvidersResponse {
        providers: state.auth.oauth_names(),
        admin_passkey: state.db.read(policy::in_force).await?,
    }))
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
    #[serde(default)]
    error: String,
}

pub async fn oauth_callback(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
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
    let ours = !q.state.is_empty() && st.is_some_and(|st| constant_eq(&st, &q.state));
    let (true, false, Some(verifier)) = (ours, q.code.is_empty(), verifier) else {
        if q.error.is_empty() {
            tracing::warn!(
                "oauth sign-in failed: no recent sign-in was started from this browser and address; \
                 is the site opened under the host in *_OAUTH_REDIRECT_URL?"
            );
        } else {
            let said: String = q.error.chars().take(100).collect();
            tracing::warn!("oauth sign-in failed: the provider says {said:?}");
        }
        return Ok((jar, Redirect::to("/login?error=oauth")).into_response());
    };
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
    let outcome = state.auth.login_with_oauth(&provider, ou).await;
    let event = match &outcome {
        Ok(LoginOutcome::Tokens { user, .. }) => Some((Some(user.id), audit::LOGIN)),
        Ok(LoginOutcome::TwoFaRequired { user, .. }) => Some((Some(user.id), audit::LOGIN_PENDING)),
        Err(Error::Forbidden(_) | Error::InvalidCredentials) => Some((None, audit::LOGIN_FAIL)),
        Err(_) => None, // trouble here, not a refusal
    };
    if let Some((uid, action)) = event {
        let detail = json!({ "provider": provider });
        record(&state, uid, action, detail, (&headers, peer)).await?;
    }
    match outcome {
        Ok(LoginOutcome::Tokens {
            access, refresh, ..
        }) => {
            describe(&state, &refresh, &headers, peer).await;
            Ok((
                with_tokens(jar, &state, sec, access, refresh),
                Redirect::to("/"),
            )
                .into_response())
        }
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
        // A deactivated account, or trouble here: this is a page the browser
        // is on, so say it there rather than in JSON.
        Err(e) => {
            tracing::warn!("oauth sign-in failed: {e}");
            Ok((jar, Redirect::to("/login?error=oauth")).into_response())
        }
    }
}

/// The caller's signed-in devices.
pub async fn sessions(
    State(state): State<AppState>,
    p: Principal,
    jar: CookieJar,
) -> ApiResult<axum::Json<Vec<SessionInfo>>> {
    let uid = p.user_id;
    let current = jar.get(COOKIE_REFRESH).map(|c| c.value().to_string());
    Ok(axum::Json(
        state
            .db
            .read(move |c| crate::auth::list_sessions(c, uid, current.as_deref()))
            .await?,
    ))
}

/// Records what signing out has ended, if anything: the devices, and the
/// one-time codes if there were any. To ask twice changes nothing the second
/// time, and the audit log is not to say otherwise.
fn log_signed_out(c: &Connection, uid: i64, ended: Ended, others: bool) -> Result<()> {
    let (count, codes) = ended;
    if count == 0 && codes == 0 {
        return Ok(());
    }
    let mut detail = json!({ "count": count });
    if others {
        detail["others"] = true.into();
    }
    if codes > 0 {
        detail["codes"] = codes.into();
    }
    let (action, on) = (audit::SESSION_REVOKE, Some("user"));
    audit::log(c, Some(uid), action, on, Some(uid), Some(detail))
}

/// Signs out one of the caller's devices (its refresh and access tokens).
pub async fn revoke_session(
    State(state): State<AppState>,
    p: Principal,
    Path(sid): Path<String>,
) -> ApiResult<StatusCode> {
    let uid = p.user_id;
    state
        .db
        .write_tx(move |c| {
            let ended = crate::auth::revoke_session(c, uid, &sid)?;
            log_signed_out(c, uid, ended, false)
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Signs out every device of the caller except this one.
pub async fn revoke_other_sessions(
    State(state): State<AppState>,
    p: Principal,
    jar: CookieJar,
) -> ApiResult<axum::Json<CountResponse>> {
    let uid = p.user_id;
    let current = jar.get(COOKIE_REFRESH).map(|c| c.value().to_string());
    let n = state
        .db
        .write_tx(move |c| {
            let keep = match current.as_deref() {
                Some(r) => crate::auth::session_of_refresh(c, r)?,
                None => None,
            };
            let ended = crate::auth::revoke_other_sessions(c, uid, keep.as_deref())?;
            log_signed_out(c, uid, ended, true)?;
            Ok(ended.0)
        })
        .await?;
    Ok(axum::Json(CountResponse { count: n }))
}

fn constant_eq(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}
