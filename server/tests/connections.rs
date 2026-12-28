//! Real connections, some of which never get to the point (`serve.rs`).

use axum::body::{Body, Bytes};
use axum::extract::ConnectInfo;
use axum::http::header::CONTENT_LENGTH;
use axum::routing::{get, post};
use axum::Router;
use filetag_server::serve::{serve, Limits};
use futures_util::{stream, StreamExt};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, Notify};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

const SHORT: Duration = Duration::from_millis(600);
const LONG: Duration = Duration::from_secs(60);
const PART: usize = 64 << 10;
const PARTS: usize = 480;

struct Server {
    addr: SocketAddr,
    stop: oneshot::Sender<()>,
    ended: JoinHandle<()>,
    /// How many parts of `/big` the server has taken so far.
    taken: Arc<AtomicUsize>,
    /// Lets `/held` give the last part of its answer.
    last: Arc<Notify>,
}

async fn start(head: Duration, body: Duration, connections: usize) -> Server {
    start_with(Limits {
        head,
        first: head,
        body,
        connections,
        total: usize::MAX,
    })
    .await
}

async fn start_with(limits: Limits) -> Server {
    let taken = Arc::new(AtomicUsize::new(0));
    let last = Arc::new(Notify::new());
    let (count, held) = (taken.clone(), last.clone());
    let app = Router::new()
        .route(
            "/who",
            get(|ConnectInfo(peer): ConnectInfo<SocketAddr>| async move { peer.to_string() }),
        )
        .route(
            "/count",
            post(|b: Bytes| async move { b.len().to_string() }),
        )
        // In parts: Windows takes a single one as a whole, whatever its size.
        .route(
            "/big",
            get(|| async move {
                let part = Bytes::from(vec![b'x'; PART]);
                let parts = stream::iter(0..PARTS).map(move |_| {
                    count.fetch_add(1, Ordering::SeqCst);
                    Ok::<_, Infallible>(part.clone())
                });
                let length = (PART * PARTS).to_string();
                ([(CONTENT_LENGTH, length)], Body::from_stream(parts))
            }),
        )
        .route(
            "/held",
            get(|| async move {
                let first = stream::iter([Ok::<_, Infallible>("first")]);
                let parts = first.chain(stream::once(async move {
                    held.notified().await;
                    Ok("last")
                }));
                ([(CONTENT_LENGTH, "9")], Body::from_stream(parts))
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel();
    let ended = tokio::spawn(serve(listener, app, limits, async {
        let _ = stopped.await;
    }));
    Server {
        addr,
        stop,
        ended,
        taken,
        last,
    }
}

impl Server {
    async fn send(&self, text: &str) -> TcpStream {
        let mut s = TcpStream::connect(self.addr).await.unwrap();
        s.write_all(text.as_bytes()).await.unwrap();
        s
    }
}

/// Everything until the server closes the connection.
async fn rest(s: &mut TcpStream) -> String {
    let mut all = Vec::new();
    // A connection may also be reset, with what was sent on it still unread.
    let read = s.read_to_end(&mut all);
    let _ = timeout(Duration::from_secs(20), read)
        .await
        .expect("is closed");
    String::from_utf8(all).unwrap()
}

/// One answer without a body to speak of, on a connection that stays open.
async fn answer(s: &mut TcpStream) -> String {
    let mut buf = [0; 2048];
    let n = timeout(Duration::from_secs(20), s.read(&mut buf)).await;
    String::from_utf8(buf[..n.expect("an answer").unwrap()].to_vec()).unwrap()
}

const WHO: &str = "GET /who HTTP/1.1\r\nHost: x\r\n\r\n";

#[tokio::test]
async fn unfinished_headers_are_not_waited_for() {
    let server = start(SHORT, LONG, 100).await;
    let mut nothing = server.send("").await;
    let mut started = server.send("GET /who HTTP/1.1\r\nHost: x\r\n").await;
    let begin = Instant::now();
    assert_eq!(rest(&mut started).await, "");
    assert_eq!(rest(&mut nothing).await, "");
    assert!(begin.elapsed() >= SHORT / 2);
}

#[tokio::test]
async fn a_request_body_has_to_go_on() {
    let server = start(LONG, SHORT, 100).await;
    let head = "POST /count HTTP/1.1\r\nHost: x\r\nContent-Length: 10\r\n\r\n";
    let mut stuck = server.send(&format!("{head}12345")).await;
    let said = rest(&mut stuck).await;
    assert!(said.starts_with("HTTP/1.1 400"), "{said}");

    // Slow is no reason: this takes longer than the limit.
    let mut slow = server.send(head).await;
    slow.set_nodelay(true).unwrap();
    for _ in 0..10 {
        sleep(SHORT / 6).await;
        slow.write_all(b"1").await.unwrap();
    }
    let said = answer(&mut slow).await;
    assert!(
        said.starts_with("HTTP/1.1 200") && said.ends_with("\r\n\r\n10"),
        "{said}"
    );
}

#[tokio::test]
async fn an_answer_may_take_any_time() {
    let server = start(SHORT, SHORT, 100).await;
    let mut paused = server.send("GET /big HTTP/1.1\r\nHost: x\r\n\r\n").await;
    sleep(SHORT * 3).await;
    // The server still has some of it, so it has waited for the client.
    assert!(server.taken.load(Ordering::SeqCst) < PARTS);
    // Closed only as it should be: for want of a next request.
    let said = rest(&mut paused).await;
    assert_eq!(said.split_once("\r\n\r\n").unwrap().1.len(), PART * PARTS);
}

#[tokio::test]
async fn one_client_cannot_have_all_connections() {
    let server = start(LONG, LONG, 3).await;
    let mut open = Vec::new();
    for _ in 0..3 {
        let mut s = server.send(WHO).await;
        let peer = s.local_addr().unwrap().to_string();
        assert!(answer(&mut s).await.ends_with(&peer));
        open.push(s);
    }
    let mut more = TcpStream::connect(server.addr).await.unwrap();
    assert_eq!(rest(&mut more).await, "");
    // Those it has go on, and one that is given up makes room.
    let mut kept = open.pop().unwrap();
    kept.write_all(WHO.as_bytes()).await.unwrap();
    assert!(answer(&mut kept).await.starts_with("HTTP/1.1 200"));
    drop(open);
    let begin = Instant::now();
    loop {
        let mut s = TcpStream::connect(server.addr).await.unwrap();
        // May fail, if it is refused already.
        let _ = s.write_all(WHO.as_bytes()).await;
        let mut first = [0; 12];
        if s.read_exact(&mut first).await.is_ok() {
            assert_eq!(&first, b"HTTP/1.1 200");
            break;
        }
        assert!(begin.elapsed() < Duration::from_secs(10), "stays closed");
        sleep(Duration::from_millis(20)).await;
    }
}

/// With many addresses, somebody could still open any number: there is room
/// for so many, whoever they are.
#[tokio::test]
async fn all_clients_together_have_a_limit() {
    let server = start_with(Limits {
        head: LONG,
        first: LONG,
        body: LONG,
        connections: 100,
        total: 3,
    })
    .await;
    // Not all of them have said anything yet.
    let mut open = vec![server.send("").await];
    for _ in 0..2 {
        let mut s = server.send(WHO).await;
        assert!(answer(&mut s).await.starts_with("HTTP/1.1 200"));
        open.push(s);
    }
    let mut more = server.send(WHO).await;
    assert_eq!(rest(&mut more).await, "");
    // Those that are open go on, and one that is given up makes room.
    let mut kept = open.pop().unwrap();
    kept.write_all(WHO.as_bytes()).await.unwrap();
    assert!(answer(&mut kept).await.starts_with("HTTP/1.1 200"));
    drop(open);
    let begin = Instant::now();
    loop {
        let mut s = TcpStream::connect(server.addr).await.unwrap();
        let _ = s.write_all(WHO.as_bytes()).await;
        let mut first = [0; 12];
        if s.read_exact(&mut first).await.is_ok() {
            assert_eq!(&first, b"HTTP/1.1 200");
            break;
        }
        assert!(begin.elapsed() < Duration::from_secs(10), "stays closed");
        sleep(Duration::from_millis(20)).await;
    }
}

/// A connection is there to ask something. One that has done so may then be
/// idle for longer, as a browser or a proxy keeps it.
#[tokio::test]
async fn a_new_connection_has_to_ask_soon() {
    let server = start_with(Limits {
        head: LONG,
        first: SHORT,
        body: LONG,
        connections: 100,
        total: 100,
    })
    .await;
    let mut asked = server.send(WHO).await;
    assert!(answer(&mut asked).await.starts_with("HTTP/1.1 200"));
    let mut nothing = server.send("").await;
    let mut started = server.send("GET /who HTTP/1.1\r\nHost: x\r\n").await;
    let mut paused = server.send("GET /big HTTP/1.1\r\nHost: x\r\n\r\n").await;
    let begin = Instant::now();
    let closed = async {
        assert_eq!(rest(&mut started).await, "");
        assert_eq!(rest(&mut nothing).await, "");
    };
    timeout(SHORT * 5, closed).await.expect("closed soon");
    assert!(begin.elapsed() >= SHORT / 2);
    sleep(SHORT * 2).await;
    asked.write_all(WHO.as_bytes()).await.unwrap();
    assert!(answer(&mut asked).await.starts_with("HTTP/1.1 200"));
    // An answer that takes long is not cut off either.
    paused
        .write_all(b"GET /who HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let said = rest(&mut paused).await;
    let (_, body) = said.split_once("\r\n\r\n").unwrap();
    assert!(body.len() > PART * PARTS, "{}", body.len());
}

#[tokio::test]
async fn stopping_lets_answers_finish() {
    let server = start(LONG, LONG, 100).await;
    let mut idle = server.send(WHO).await;
    answer(&mut idle).await;
    let mut busy = server.send("GET /held HTTP/1.1\r\nHost: x\r\n\r\n").await;
    let mut said = String::new();
    while !said.ends_with("\r\n\r\nfirst") {
        let more = answer(&mut busy).await;
        assert!(!more.is_empty(), "closed after {said}");
        said += &more;
    }
    server.stop.send(()).unwrap();
    assert_eq!(rest(&mut idle).await, "");
    assert!(TcpStream::connect(server.addr).await.is_err());
    assert!(!server.ended.is_finished());
    server.last.notify_one();
    assert_eq!(rest(&mut busy).await, "last");
    let ended = timeout(Duration::from_secs(20), server.ended).await;
    ended.expect("ends").unwrap();
}
