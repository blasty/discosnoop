//! End-to-end checks for `/ws/{slug}`: what happens to a listener's connection.
//!
//! Like the `/push` tests, these need a real socket — the behaviour under test is what
//! the server does to a *connection*, which no unit test of the room map can see.

use std::{sync::Arc, time::Duration};

/// A server plus the room map it serves, so a test can see who is connected.
async fn spawn(slug: &str) -> (String, discosnoop::web::Rooms) {
    let path = std::env::temp_dir().join(format!("discosnoop-test-listen-{slug}/registry.json"));
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
    let registry = Arc::new(discosnoop::registry::Registry::load(path).unwrap());

    let rooms = discosnoop::web::Rooms::default();
    let (preempt, _rx) = tokio::sync::mpsc::unbounded_channel();
    let app = discosnoop::web::router(discosnoop::web::AppState {
        rooms: rooms.clone(),
        registry,
        id_salt: String::new(),
        preempt,
        cors: None, // irrelevant here: a WebSocket upgrade is not a CORS request
    });

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });
    (format!("ws://{addr}/ws/{slug}"), rooms)
}

/// Wait for `f`, or give up. Tearing a connection down is asynchronous, so the
/// alternative is a sleep long enough to be slow and short enough to be flaky.
async fn until(mut f: impl FnMut() -> bool) -> bool {
    for _ in 0..100 {
        if f() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

#[tokio::test(flavor = "multi_thread")]
async fn a_listener_that_closes_stops_being_counted() {
    // The bug this pins: the pump only ever wrote to the socket, so a clean WebSocket
    // close went unnoticed until a send happened to fail. The task lived on holding a
    // receiver, still encoding into a socket nobody was reading, and the room kept
    // reporting a listener who had already left.
    let (url, rooms) = spawn("bye").await;
    let (room, _) = rooms.claim("bye");

    let (mut a, _) = tungstenite::connect(&url).unwrap();
    let (b, _) = tungstenite::connect(&url).unwrap();
    assert!(
        until(|| room.tx.receiver_count() == 2).await,
        "both listeners should register, saw {}",
        room.tx.receiver_count()
    );

    // A clean close with no audio flowing: nothing is being sent, so a failing send
    // could not possibly be what notices this one. Flush rather than read the reply —
    // against the unfixed server that read blocks forever, and a test that hangs stalls
    // CI instead of reporting what broke.
    a.close(None).unwrap();
    a.flush().unwrap();
    assert!(
        until(|| room.tx.receiver_count() == 1).await,
        "the closed listener should drop off, saw {}",
        room.tx.receiver_count()
    );

    drop(b);
    assert!(
        until(|| room.tx.receiver_count() == 0).await,
        "a dropped connection should drop off too, saw {}",
        room.tx.receiver_count()
    );
}
