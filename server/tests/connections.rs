//! Real connections, some of which never get to the point (`serve.rs`).

use axum::body::Bytes;
use axum::extract::ConnectInfo;
use axum::routing::{get, post};
use axum::Router;
use filetag_server::serve::{serve, Limits};
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

const SHORT: Duration = Duration::from_millis(600);
const LONG: Duration = Duration::from_secs(60);
const BIG: usize = 30 << 20;

struct Server {
    addr: SocketAddr,
    stop: oneshot::Sender<()>,
    ended: JoinHandle<()>,
}

async fn start(head: Duration, body: Duration, connections: usize) -> Server {
    let app = Router::new()
        .route(
            "/who",
            get(|ConnectInfo(peer): ConnectInfo<SocketAddr>| async move { peer.to_string() }),
        )
        .route(
            "/count",
            post(|b: Bytes| async move { b.len().to_string() }),
        )
        .route("/big", get(|| async { vec![b'x'; BIG] }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let limits = Limits {
        head,
        body,
        connections,
    };
    let (stop, stopped) = oneshot::channel();
    let ended = tokio::spawn(serve(listener, app, limits, async {
        let _ = stopped.await;
    }));
    Server { addr, stop, ended }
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
    // Closed only as it should be: for want of a next request.
    let said = rest(&mut paused).await;
    assert_eq!(said.split_once("\r\n\r\n").unwrap().1.len(), BIG);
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

#[tokio::test]
async fn stopping_lets_answers_finish() {
    let server = start(LONG, LONG, 100).await;
    let mut idle = server.send(WHO).await;
    answer(&mut idle).await;
    let mut busy = server.send("GET /big HTTP/1.1\r\nHost: x\r\n\r\n").await;
    let mut first = [0; 12];
    busy.read_exact(&mut first).await.unwrap();
    server.stop.send(()).unwrap();
    assert_eq!(rest(&mut idle).await, "");
    assert!(!server.ended.is_finished());
    let said = rest(&mut busy).await;
    assert_eq!(said.split_once("\r\n\r\n").unwrap().1.len(), BIG);
    let ended = timeout(Duration::from_secs(20), server.ended).await;
    ended.expect("ends").unwrap();
    assert!(TcpStream::connect(server.addr).await.is_err());
}
