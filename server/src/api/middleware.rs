//! Global middleware: panic → generic 500, security headers, per-client rate
//! limit (§7.4), and an Origin check on state-changing requests (CSRF
//! defence-in-depth on top of SameSite=Strict cookies, §6.4).

use super::error::error_response;
use super::AppState;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{from_fn_with_state, Next};
use axum::response::Response;
use axum::Router;
use std::net::SocketAddr;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::compression::predicate::{DefaultPredicate, NotForContentType, Predicate};
use tower_http::compression::CompressionLayer;

/// Brotli / gzip for the web UI (the WASM bundle shrinks ~3×) and JSON.
/// File bytes from the raw endpoints (marked by Content-Disposition) and
/// partial responses stay identity-encoded so HTTP Range keeps its meaning;
/// already-compressed media is skipped too.
fn compression() -> CompressionLayer<impl Predicate> {
    let not_file_bytes =
        |_: StatusCode, _: axum::http::Version, h: &HeaderMap, _: &axum::http::Extensions| {
            !h.contains_key(header::CONTENT_DISPOSITION) && !h.contains_key(header::CONTENT_RANGE)
        };
    CompressionLayer::new().compress_when(
        DefaultPredicate::new()
            .and(NotForContentType::new("video/"))
            .and(NotForContentType::new("audio/"))
            .and(NotForContentType::new("application/zip"))
            .and(not_file_bytes),
    )
}

pub fn global(app: Router<AppState>, state: AppState) -> Router<AppState> {
    app.layer(compression())
        .layer(from_fn_with_state(state.clone(), rate_limit))
        .layer(from_fn_with_state(state.clone(), origin_check))
        .layer(from_fn_with_state(state, security_headers))
        .layer(CatchPanicLayer::custom(|_| {
            tracing::error!("handler panicked");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }))
}

/// The caller's IP. X-Forwarded-For is honoured only with TRUST_PROXY, so
/// clients cannot spoof their address to dodge limits or forge audit entries.
pub fn client_ip(state: &AppState, headers: &HeaderMap, peer: Option<SocketAddr>) -> String {
    if state.cfg.trust_proxy {
        if let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
            if let Some(first) = xff
                .split(',')
                .next()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return first.to_string();
            }
        }
    }
    peer.map(|p| p.ip().to_string())
        .unwrap_or_else(|| "unknown".into())
}

pub fn peer(req: &Request) -> Option<SocketAddr> {
    req.extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0)
}

async fn rate_limit(State(state): State<AppState>, req: Request, next: Next) -> Response {
    if req.uri().path() != "/api/health" && req.uri().path().starts_with("/api/") {
        let ip = client_ip(&state, req.headers(), peer(&req));
        let path = req.uri().path();
        let media = *req.method() == axum::http::Method::GET
            && (path.ends_with("/thumbnail") || path.ends_with("/raw"));
        let bucket = if media {
            &state.media_limiter
        } else {
            &state.limiter
        };
        if !bucket.allow(&ip) {
            let mut r = error_response(StatusCode::TOO_MANY_REQUESTS, "rate limit exceeded");
            r.headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
            return r;
        }
    }
    next.run(req).await
}

async fn origin_check(State(_state): State<AppState>, req: Request, next: Next) -> Response {
    let safe = matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS);
    if !safe {
        if let Some(origin) = req
            .headers()
            .get(header::ORIGIN)
            .and_then(|v| v.to_str().ok())
        {
            let host = req
                .headers()
                .get(header::HOST)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            let origin_host = origin.split_once("://").map(|(_, h)| h).unwrap_or("");
            if origin_host.is_empty() || origin_host != host {
                return error_response(StatusCode::FORBIDDEN, "cross-origin request refused");
            }
        }
    }
    next.run(req).await
}

async fn security_headers(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    // Process isolation: no cross-origin window may script us, and no other
    // site may embed our responses (file bytes, thumbnails, JSON).
    h.insert(
        "cross-origin-opener-policy",
        HeaderValue::from_static("same-origin"),
    );
    h.insert(
        "cross-origin-resource-policy",
        HeaderValue::from_static("same-origin"),
    );
    if state.cfg.cookie_secure {
        // Served over HTTPS: pin browsers to it.
        h.insert(
            header::STRICT_TRANSPORT_SECURITY,
            HeaderValue::from_static("max-age=31536000"),
        );
    }
    h.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    h.entry("x-frame-options")
        .or_insert(HeaderValue::from_static("DENY"));
    h.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    h.insert(
        "permissions-policy",
        HeaderValue::from_static("geolocation=(), camera=(), microphone=(), payment=()"),
    );
    h.entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    res
}
