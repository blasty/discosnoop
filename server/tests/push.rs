//! End-to-end checks for `/push`: authorization and the caps that protect listeners.
//!
//! These need a real socket rather than a unit test, because the interesting behaviour
//! is what the server does to a *connection* — reject the upgrade, or close mid-stream.

use std::{net::SocketAddr, sync::Arc, time::Duration};

use tungstenite::{Message, client::IntoClientRequest};

/// A running server plus the credentials to talk to it.
struct Server {
    addr: SocketAddr,
    key: String,
}

async fn spawn(slug: &str) -> Server {
    let key = "test-push-key";
    let id = discosnoop_proto::push_id(key);

    let path = std::env::temp_dir().join(format!("discosnoop-test-push-{slug}/registry.json"));
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
    let registry = Arc::new(discosnoop::registry::Registry::load(path).unwrap());
    registry
        .upsert(slug, None, Some(Some(id)), false)
        .unwrap()
        .unwrap();

    let (preempt, _rx) = tokio::sync::mpsc::unbounded_channel();
    let app = discosnoop::web::router(discosnoop::web::AppState {
        rooms: discosnoop::web::Rooms::default(),
        registry,
        id_salt: String::new(),
        preempt,
    });

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });
    Server {
        addr,
        key: key.into(),
    }
}

type Sock = tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<std::net::TcpStream>>;

fn connect_push(s: &Server, key: &str) -> tungstenite::Result<Sock> {
    let mut req = format!("ws://{}/push", s.addr)
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("Authorization", format!("Bearer {key}").parse().unwrap());
    tungstenite::connect(req).map(|(sock, _)| sock)
}

fn status_of(e: tungstenite::Error) -> u16 {
    match e {
        tungstenite::Error::Http(r) => r.status().as_u16(),
        other => panic!("expected an HTTP rejection, got {other}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_registered_key_may_push() {
    let s = spawn("authcheck").await;

    let unregistered = status_of(connect_push(&s, "some-other-key").unwrap_err());
    assert_eq!(unregistered, 403, "unknown key must not get a socket");

    // The registered key connects, and the server tells it where it landed — the client
    // never has to know its own slug.
    let mut sock = connect_push(&s, &s.key).unwrap();
    let Message::Text(path) = sock.read().unwrap() else {
        panic!("expected the view path as the first message");
    };
    assert_eq!(path.as_str(), "/scream/authcheck");
}

#[tokio::test(flavor = "multi_thread")]
async fn pushed_frames_reach_listeners_untouched() {
    let s = spawn("relay").await;
    let mut push = connect_push(&s, &s.key).unwrap();
    let _ = push.read().unwrap(); // the view path

    let (mut listen, _) = tungstenite::connect(format!("ws://{}/ws/relay", s.addr)).unwrap();

    // Passthrough: the server must not decode, re-encode, or reframe.
    let frame = vec![0xDEu8, 0xAD, 0xBE, 0xEF];
    push.send(Message::Binary(frame.clone().into())).unwrap();

    let got = listen.read().unwrap();
    assert_eq!(got, Message::Binary(frame.into()));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_oversized_frame_closes_the_connection() {
    let s = spawn("toobig").await;
    let mut push = connect_push(&s, &s.key).unwrap();
    let _ = push.read().unwrap();

    // The trust boundary: these bytes would reach every listener untouched, so a frame
    // no Opus encoder could produce must be refused rather than relayed.
    push.send(Message::Binary(vec![0u8; 8000].into())).unwrap();

    assert!(
        drained_to_close(&mut push),
        "server should have closed the connection"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn flooding_closes_the_connection() {
    let s = spawn("toofast").await;
    let mut push = connect_push(&s, &s.key).unwrap();
    let _ = push.read().unwrap();

    // 50 fps is the real cadence; several hundred in one burst is a client that would
    // wedge every listener's socket.
    for _ in 0..500 {
        if push.send(Message::Binary(vec![1u8; 8].into())).is_err() {
            break;
        }
    }
    assert!(
        drained_to_close(&mut push),
        "server should have closed the connection"
    );
}

/// Read until the server closes, or time out. A close may arrive after frames the
/// server had already accepted, so "the next message is a Close" is too strict.
fn drained_to_close(sock: &mut Sock) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        match sock.read() {
            Ok(Message::Close(_)) => return true,
            Ok(_) => continue,
            Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {
                return true;
            }
            Err(_) => return true, // reset counts as closed
        }
    }
    false
}
