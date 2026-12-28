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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;
use tower_http::timeout::TimeoutBody;

/// There is none for answers: a paused video is not read for a long time.
pub struct Limits {
    /// From the end of an answer until the next request has all its headers.
    pub head: Duration,
    /// The same from the start of a connection: whoever connects has something
    /// to ask.
    pub first: Duration,
    /// Until more of a request body comes.
    pub body: Duration,
    /// Open at the same time, per client (see [`limit_key`]).
    pub connections: usize,
    /// And for all clients together.
    pub total: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            // Longer than proxies keep an idle connection (Caddy: 2 minutes).
            // One that we close just when they use it again is an error.
            head: Duration::from_secs(150),
            first: crate::config::FIRST_REQUEST,
            body: Duration::from_secs(30),
            // A browser has about 6.
            connections: 256,
            total: crate::config::MAX_CONNECTIONS,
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
    let everybody = AtOnce::new(limits.total);
    let (mut warned, mut full) = (false, false);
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
        // With many addresses, somebody could still use up the open files.
        let Some(room) = everybody.enter("") else {
            if !std::mem::replace(&mut full, true) {
                tracing::warn!(
                    "{} connections are open, and no more are taken (MAX_CONNECTIONS)",
                    limits.total
                );
            }
            continue;
        };
        let asked = Arc::new(AtomicBool::new(false));
        let service = app.clone().map_request({
            let asked = asked.clone();
            move |req: Request<Incoming>| {
                asked.store(true, Ordering::Relaxed);
                let mut req = req.map(|body| Body::new(TimeoutBody::new(limits.body, body)));
                req.extensions_mut().insert(ConnectInfo(peer));
                req
            }
        });
        let connection = http.serve_connection(TokioIo::new(io), TowerToHyperService::new(service));
        let connection = open.watch(connection);
        tokio::spawn(async move {
            let _places = (place, room);
            let mut connection = pin!(connection);
            // An error is a client that has gone, or was too slow.
            tokio::select! {
                _ = &mut connection => return,
                _ = tokio::time::sleep(limits.first) => {}
            }
            // One that has asked nothing by now is closed; the others take
            // as long as they like, as their answers may.
            if asked.load(Ordering::Relaxed) {
                let _ = connection.await;
            }
        });
    }
    drop(listener);
    open.shutdown().await;
}
