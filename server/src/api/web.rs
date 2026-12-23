//! Serves the built web UI (an SPA) when present, so the whole system ships as
//! one binary plus a static folder. Unknown non-API paths fall back to
//! `index.html` for client-side routing. A strict CSP is built from the hashes
//! of index.html's inline scripts, so no `'unsafe-inline'` is needed.

use axum::http::{header, HeaderValue, Request};
use axum::middleware::{from_fn, Next};
use axum::response::Response;
use axum::Router;
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use sha2::{Digest, Sha256};
use std::path::Path;
use tower_http::services::{ServeDir, ServeFile};

/// `sha256-…` sources for every inline `<script>` in the HTML.
pub fn inline_script_hashes(html: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = html;
    while let Some(i) = rest.find("<script") {
        rest = &rest[i..];
        let Some(tag_end) = rest.find('>') else { break };
        let tag = &rest[..tag_end];
        let body_start = tag_end + 1;
        let Some(close) = rest[body_start..].find("</script>") else {
            break;
        };
        if !tag.contains(" src=") {
            let body = &rest[body_start..body_start + close];
            out.push(format!(
                "'sha256-{}'",
                B64.encode(Sha256::digest(body.as_bytes()))
            ));
        }
        rest = &rest[body_start + close..];
    }
    out
}

pub fn csp_for(html: &str) -> String {
    let hashes = inline_script_hashes(html).join(" ");
    format!(
        "default-src 'self'; script-src 'self' 'wasm-unsafe-eval' {hashes}; style-src 'self'; \
         img-src 'self' blob: data:; media-src 'self' blob:; frame-src 'self'; connect-src 'self'; \
         object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'"
    )
}

pub fn attach<S>(app: Router<S>, dist: &Path) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    let index = dist.join("index.html");
    let Ok(html) = std::fs::read_to_string(&index) else {
        return app; // API-only
    };
    let csp = HeaderValue::from_str(&csp_for(&html))
        .unwrap_or(HeaderValue::from_static("default-src 'self'"));
    let serve = ServeDir::new(dist).fallback(ServeFile::new(index));
    let headers = from_fn(move |req: Request<axum::body::Body>, next: Next| {
        let csp = csp.clone();
        async move {
            let is_asset = req.uri().path().contains('.');
            let mut res: Response = next.run(req).await;
            // Asset names carry a hash of their content, so they never change.
            // But an asset of another version is answered with index.html (or
            // an error), and keeping *that* for a year would break the page.
            let html = |v: &HeaderValue| v.as_bytes().starts_with(b"text/html");
            let is_asset = is_asset
                // A 304 does not say which of them it is about.
                && res.status().is_success()
                && !res.headers().get(header::CONTENT_TYPE).is_some_and(html);
            let h = res.headers_mut();
            h.insert(header::CONTENT_SECURITY_POLICY, csp);
            h.insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static(if is_asset {
                    "public, max-age=31536000, immutable"
                } else {
                    "no-cache"
                }),
            );
            res
        }
    });
    app.fallback_service(Router::new().fallback_service(serve).layer(headers))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_inline_scripts_only() {
        let html = r#"<script src="/a.js"></script><script type="module">init()</script>"#;
        let h = inline_script_hashes(html);
        assert_eq!(h.len(), 1);
        assert!(h[0].starts_with("'sha256-"));
        assert!(csp_for(html).contains(&h[0]));
    }
}
