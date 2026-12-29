//! Global middleware: panic → generic 500, security headers, per-client rate
//! limit (§7.4), and an Origin check on state-changing requests (CSRF
//! defence-in-depth on top of SameSite=Strict cookies, §6.4).

use super::error::error_response;
use crate::config::Config;
use crate::ratelimit::{limit_key, TokenBucket};
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{from_fn_with_state, Next};
use axum::response::Response;
use axum::Router;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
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

/// What the middleware needs of the server, which may not be set up yet.
#[derive(Clone)]
pub struct Front {
    pub cfg: Arc<Config>,
    limiter: Arc<TokenBucket>,
    /// Separate, 10× larger bucket for media bytes (thumbnails, raw), which
    /// a single page requests by the dozen.
    media_limiter: Arc<TokenBucket>,
}

impl Front {
    pub fn new(cfg: Arc<Config>) -> Self {
        let bucket = |times| {
            let (rate, burst) = (cfg.api_rate_per_sec, cfg.api_rate_burst);
            Arc::new(TokenBucket::new(rate * times, burst * times))
        };
        Front {
            limiter: bucket(1.0),
            media_limiter: bucket(10.0),
            cfg,
        }
    }
}

pub fn global<S>(app: Router<S>, front: Front) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    app.layer(compression())
        .layer(from_fn_with_state(front.clone(), rate_limit))
        .layer(from_fn_with_state(front.clone(), origin_check))
        .layer(from_fn_with_state(front, security_headers))
        .layer(CatchPanicLayer::custom(|_| {
            tracing::error!("handler panicked");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }))
}

/// The caller's IP. X-Forwarded-For is honoured only with TRUST_PROXY, and
/// then only the entry our own proxy appended: proxies add to the RIGHT, so
/// everything further left is whatever the client chose to send. Trusting the
/// leftmost entry would let anyone dodge limits and forge audit entries.
pub fn client_ip(cfg: &Config, headers: &HeaderMap, peer: Option<SocketAddr>) -> String {
    let hops = cfg.trust_proxy;
    let forwarded = (hops > 0)
        .then(|| forwarded_ip(headers, hops))
        .flatten()
        .or_else(|| peer.map(|p| p.ip()));
    match forwarded {
        Some(ip) => ip.to_canonical().to_string(),
        None => "unknown".into(),
    }
}

/// The `hops`-th X-Forwarded-For address from the right (or the leftmost one,
/// when the chain is shorter than expected).
fn forwarded_ip(headers: &HeaderMap, hops: usize) -> Option<IpAddr> {
    let list: Vec<&str> = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let s = list.get(list.len().saturating_sub(hops))?;
    s.parse::<IpAddr>()
        .ok()
        .or_else(|| s.parse::<SocketAddr>().ok().map(|a| a.ip()))
}

/// The public host this request was addressed to, as seen by the browser.
fn public_hosts<'a>(cfg: &Config, headers: &'a HeaderMap) -> impl Iterator<Item = &'a str> {
    // Many proxies rewrite Host and pass the original along.
    let forwarded = (cfg.trust_proxy > 0)
        .then(|| headers.get("x-forwarded-host"))
        .flatten()
        .and_then(|v| v.to_str().ok())
        .map(|v| v.rsplit(',').next().unwrap_or(v).trim());
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
    host.into_iter().chain(forwarded)
}

/// Did the browser send this request by https? `COOKIE_SECURE` says so of
/// all of them, a trusted proxy of each.
pub fn by_https(cfg: &Config, headers: &HeaderMap) -> bool {
    cfg.cookie_secure
        || (cfg.trust_proxy > 0
            && headers
                .get("x-forwarded-proto")
                .and_then(|v| v.to_str().ok())
                == Some("https"))
}

/// Is `host` (of an Origin, with its port) the browser's own machine? Nobody
/// on the network can answer there, so browsers take http for safe too: at
/// `localhost`, the names below it, and the loopback addresses.
fn is_local(host: &str) -> bool {
    let name = match host.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or_default(),
        None => host.rsplit_once(':').map_or(host, |(name, _)| name),
    };
    filetag_shared::is_local_name(name) || name.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

pub fn peer(req: &Request) -> Option<SocketAddr> {
    req.extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0)
}

async fn rate_limit(State(front): State<Front>, req: Request, next: Next) -> Response {
    if req.uri().path() != "/api/health" && req.uri().path().starts_with("/api/") {
        let ip = limit_key(&client_ip(&front.cfg, req.headers(), peer(&req)));
        let path = req.uri().path();
        let media = *req.method() == axum::http::Method::GET
            && (path.ends_with("/thumbnail") || path.ends_with("/raw"));
        let bucket = if media {
            &front.media_limiter
        } else {
            &front.limiter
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

async fn origin_check(State(front): State<Front>, req: Request, next: Next) -> Response {
    let safe = matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS);
    if !safe {
        if let Some(origin) = req
            .headers()
            .get(header::ORIGIN)
            .and_then(|v| v.to_str().ok())
        {
            let (scheme, origin_host) = origin.split_once("://").unwrap_or_default();
            if origin_host.is_empty()
                || !public_hosts(&front.cfg, req.headers())
                    .any(|h| h.eq_ignore_ascii_case(origin_host))
            {
                return error_response(StatusCode::FORBIDDEN, "cross-origin request refused");
            }
            // The same name by http is another site: whoever is on the way
            // there can have written the page.
            if by_https(&front.cfg, req.headers())
                && !scheme.eq_ignore_ascii_case("https")
                && !is_local(origin_host)
            {
                return error_response(StatusCode::FORBIDDEN, filetag_shared::HTTPS_ONLY);
            }
        }
    }
    next.run(req).await
}

async fn security_headers(State(front): State<Front>, req: Request, next: Next) -> Response {
    let https = by_https(&front.cfg, req.headers());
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
    if https {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn xff(values: &[&str]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for v in values {
            h.append("x-forwarded-for", HeaderValue::from_str(v).unwrap());
        }
        h
    }

    #[test]
    fn only_the_proxys_own_entry_counts() {
        let ip = |s: &str| Some(s.parse::<IpAddr>().unwrap());
        // the client sent "1.1.1.1"; the proxy appended the real address
        assert_eq!(
            forwarded_ip(&xff(&["1.1.1.1, 203.0.113.7"]), 1),
            ip("203.0.113.7")
        );
        assert_eq!(
            forwarded_ip(&xff(&["1.1.1.1", "203.0.113.7"]), 1),
            ip("203.0.113.7")
        );
        // two proxies: the inner one saw the outer one's address last
        assert_eq!(
            forwarded_ip(&xff(&["1.1.1.1, 203.0.113.7, 10.0.0.2"]), 2),
            ip("203.0.113.7")
        );
        assert_eq!(
            forwarded_ip(&xff(&["203.0.113.7:4711"]), 1),
            ip("203.0.113.7")
        );
        assert_eq!(
            forwarded_ip(&xff(&["[2001:db8::1]:4711"]), 1),
            ip("2001:db8::1")
        );
        assert_eq!(forwarded_ip(&xff(&["not-an-ip"]), 1), None);
        assert_eq!(forwarded_ip(&xff(&[]), 1), None);
    }

    #[test]
    fn the_browsers_own_machine() {
        for host in [
            "localhost",
            "LOCALHOST:8080",
            "127.0.0.1",
            "127.9.9.9:80",
            "[::1]:8080",
            "[::1]",
            "files.localhost:8080",
            "a.b.LocalHost",
            "localhost.",
            "files.localhost.:8080",
        ] {
            assert!(is_local(host), "{host}");
        }
        for host in [
            "",
            "files.example",
            "localhost.example:80",
            "notlocalhost:80",
            "localhost..",
            "localhost.example.",
            "10.0.0.1",
            "[::2]:80",
            "[",
            "1:localhost",
        ] {
            assert!(!is_local(host), "{host}");
        }
    }
}
