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
    spawn_with(slug, None).await
}

async fn spawn_with(slug: &str, cors: Option<&[&str]>) -> Server {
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
        cors: cors.map(|o| {
            discosnoop::web::cors(&o.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap()
        }),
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
    // wedge every listener's socket. More than the burst allowance by 5x, and far more
    // audio than has ever existed, so no refill can absorb it.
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

#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_uplink_may_flush_its_backlog() {
    // The bug this pins, seen in production: a per-second frame counter closed the
    // connection on operators whose average rate never left 50 fps. One operator was
    // ejected 16 times in 12 hours, every ejection a dropped stream for all listeners,
    // caused by jitter their jitter buffers would have hidden completely.
    //
    // The mechanism is delayed, which is what made it look random: the counting window
    // restarts on the first frame after a 1 s gap, so a stall does not trip anything
    // when it flushes -- it ALIGNS a new window to the flush. That window then holds
    // the clump plus a full second of ordinary audio (10 + 51 > 60), so the connection
    // dies a second AFTER the hiccup, while the stream looks perfectly healthy. Hence
    // the streaming that continues past the burst below: end the test at the flush and
    // even the broken server passes.
    let s = spawn("hiccup").await;
    let mut push = connect_push(&s, &s.key).unwrap();
    let _ = push.read().unwrap();
    let (mut listen, _) = tungstenite::connect(format!("ws://{}/ws/hiccup", s.addr)).unwrap();
    set_read_timeout(&listen, Duration::from_secs(5));

    // Nearly a second of honest 50 fps audio, well inside one counting window.
    for _ in 0..45 {
        push.send(Message::Binary(vec![2u8; 8].into())).unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // Then the uplink stalls, and hands over what it held back all at once.
    tokio::time::sleep(Duration::from_millis(400)).await;
    for _ in 0..20 {
        push.send(Message::Binary(vec![3u8; 8].into()))
            .expect("a backlog flush must not be treated as flooding");
    }
    // ...and the operator keeps talking, straight through the window the clump aligned.
    for _ in 0..60 {
        push.send(Message::Binary(vec![2u8; 8].into())).unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // The stream is still live: the listener gets every burst frame, and audio keeps
    // flowing after it. Asserted from the LISTENER's side because that is who was hurt
    // -- an ejected producer is a silent player, whatever the pusher's socket thinks.
    // 4 is the end marker, so the count is exact rather than "at least one arrived".
    push.send(Message::Binary(vec![4u8; 8].into())).unwrap();
    let mut burst = 0;
    loop {
        match listen.read() {
            Ok(Message::Binary(b)) if b[0] == 2 => continue, // the steady second
            Ok(Message::Binary(b)) if b[0] == 3 => burst += 1,
            Ok(Message::Binary(b)) if b[0] == 4 => break,
            Ok(_) => continue,
            Err(e) => panic!("producer ejected mid-hiccup: saw {burst}/20 burst frames ({e})"),
        }
    }
    assert_eq!(burst, 20, "the whole backlog should have been relayed");
}

/// Bound a blocking read, so a test that is about to fail says so instead of hanging.
fn set_read_timeout(sock: &Sock, d: Duration) {
    match sock.get_ref() {
        tungstenite::stream::MaybeTlsStream::Plain(s) => s.set_read_timeout(Some(d)).unwrap(),
        _ => unreachable!("tests connect over plain TCP"),
    }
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

/// Which routes are embeddable from another origin — and, more importantly, which are
/// not. `/push` and `/api/*` carry a bearer key and a browser has no business calling
/// them, so a wildcard here must never reach them.
#[tokio::test(flavor = "multi_thread")]
async fn cors_covers_the_embeddable_routes_only() {
    let s = spawn_with("corsy", Some(&["https://example.com"])).await;
    assert!(
        allows_origin(s.addr, "/player.js"),
        "player.js is what an embedding page imports; it must be embeddable"
    );
    assert!(
        allows_origin(s.addr, "/scream/corsy"),
        "the page is embeddable too"
    );
    assert!(
        !allows_origin(s.addr, "/push"),
        "/push takes a bearer key — never expose it to another origin"
    );

    // And with no --cors-origin, nothing is.
    let plain = spawn("corsless").await;
    assert!(
        !allows_origin(plain.addr, "/player.js"),
        "same-origin only by default"
    );
}

/// Does a cross-origin GET come back with an allow header? A hand-rolled request over
/// TcpStream rather than shelling out to curl, so this works the same on the Windows CI
/// runner and needs no dependency.
fn allows_origin(addr: SocketAddr, path: &str) -> bool {
    use std::io::{Read as _, Write as _};
    let mut sock = std::net::TcpStream::connect(addr).unwrap();
    write!(
        sock,
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nOrigin: https://example.com\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut buf = Vec::new();
    let _ = sock.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf)
        .to_lowercase()
        .contains("access-control-allow-origin")
}
