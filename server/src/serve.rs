//! The HTTP connections (§7.4). Like `axum::serve`, but with limits: whoever
//! can reach the port could otherwise use up the open files and the memory
//! with requests that never end.

use crate::ratelimit::{limit_key, AtOnce};
use axum::body::Body;
use axum::extract::{ConnectInfo, Request};
use axum::serve::Listener;
use axum::Router;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::server::graceful::GracefulShutdown;
use hyper_util::service::TowerToHyperService;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::pin;
use std::time::Duration;
use tower::ServiceExt;
use tower_http::timeout::TimeoutBody;

/// There is none for answers: a paused video is not read for a long time.
pub struct Limits {
    /// From the end of an answer, or the start of the connection, until the
    /// next request has all its headers.
    pub head: Duration,
    /// Until more of a request body comes.
    pub body: Duration,
    /// Open at the same time, per client (see [`limit_key`]).
    pub connections: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            // Longer than proxies keep an idle connection (Caddy: 2 minutes).
            // One that we close just when they use it again is an error.
            head: Duration::from_secs(150),
            body: Duration::from_secs(30),
            // A browser has about 6.
            connections: 256,
        }
    }
}

/// Serves `app` until `stop`, and then finishes the requests under way.
pub async fn serve(
    mut listener: impl Listener<Addr = SocketAddr>,
    app: Router,
    limits: Limits,
    stop: impl Future<Output = ()>,
) {
    let mut http = http1::Builder::new();
    http.timer(TokioTimer::new())
        .header_read_timeout(limits.head);
    let clients = AtOnce::new(limits.connections);
    let mut warned = false;
    let open = GracefulShutdown::new();
    let mut stop = pin!(stop);
    loop {
        let (io, peer) = tokio::select! {
            connection = listener.accept() => connection,
            _ = &mut stop => break,
        };
        let ip = peer.ip().to_canonical().to_string();
        let Some(place) = clients.enter(&limit_key(&ip)) else {
            if !std::mem::replace(&mut warned, true) {
                tracing::warn!(
                    "{ip} has {} open connections and gets no more; if it is a proxy, set TRUST_PROXY",
                    limits.connections
                );
            }
            continue;
        };
        let service = app.clone().map_request(move |req: Request<Incoming>| {
            let mut req = req.map(|body| Body::new(TimeoutBody::new(limits.body, body)));
            req.extensions_mut().insert(ConnectInfo(peer));
            req
        });
        let connection = http.serve_connection(TokioIo::new(io), TowerToHyperService::new(service));
        let connection = open.watch(connection);
        tokio::spawn(async move {
            let _place = place;
            // An error is a client that has gone, or was too slow.
            let _ = connection.await;
        });
    }
    drop(listener);
    open.shutdown().await;
}
