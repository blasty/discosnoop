//! The listener side: a room map, a page, and a WebSocket that pushes raw Opus.
//!
//! Wire format is deliberately naked — one binary message per 20 ms Opus frame, no
//! container, no header, no timestamps. The cadence *is* the timing contract, so the
//! browser needs nothing but `AudioDecoder`.

use std::{
    collections::HashMap,
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, Ordering},
    },
};

use axum::{
    Router,
    extract::{
        Path, State,
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
    },
    http::{StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use bytes::Bytes;
use tokio::sync::broadcast;

/// Close code for "someone else claimed this slug". The player must not reconnect on
/// this one, or it would fight the new owner for the URL forever.
pub const CLOSE_REPLACED: u16 = 4000;

/// How many frames a slow listener may fall behind before we drop the oldest. 100
/// frames = 2 s; past that a listener is better off with a gap than with stale audio.
const BACKLOG: usize = 100;

const PAGE: &str = include_str!("page.html");
const PLAYER_JS: &str = include_str!(concat!(env!("OUT_DIR"), "/player.js"));

#[derive(Clone)]
pub struct Room {
    pub tx: broadcast::Sender<Bytes>,
    /// Set when a newer `/scream` took this slug, so listeners can be told the
    /// difference between "broadcast ended" and "broadcast moved".
    replaced: Arc<AtomicBool>,
}

impl Room {
    /// True once a newer producer claimed this slug. A push loop checks it to learn it
    /// was taken over — otherwise it would keep sending into a room nobody reads.
    pub fn replaced(&self) -> bool {
        self.replaced.load(Ordering::Relaxed)
    }
}

/// The rooms fed by one voice call.
///
/// Several people can scream from the same voice channel, each wanting their own URL
/// next to their own terminal. That's one call and one Opus encode fanned out to one
/// room per slug — each slug keeps its own channel, so one streamer leaving closes
/// only their listeners.
///
/// The number of rooms is also the call's reference count: when it hits zero, nobody
/// is broadcasting from that voice channel any more and the bot should disconnect.
#[derive(Clone, Default)]
pub struct Fanout(Arc<RwLock<Vec<Room>>>);

impl Fanout {
    pub fn add(&self, room: Room) {
        self.0.write().unwrap().push(room);
    }

    pub fn remove(&self, room: &Room) {
        self.0
            .write()
            .unwrap()
            .retain(|r| !r.tx.same_channel(&room.tx));
    }

    /// True when no slug is served by this call any more — disconnect it.
    pub fn is_empty(&self) -> bool {
        self.0.read().unwrap().is_empty()
    }

    pub fn send(&self, frame: Bytes) {
        for room in self.0.read().unwrap().iter() {
            // No listeners is not an error — send fails when every receiver is gone.
            drop(room.tx.send(frame.clone()));
        }
    }
}

#[derive(Clone, Default)]
pub struct Rooms(Arc<RwLock<HashMap<String, Room>>>);

impl Rooms {
    /// Take ownership of `slug`, evicting any current owner.
    ///
    /// The swap happens under one write lock so two simultaneous `/scream`s can't both
    /// believe they won, and the new room is installed *before* the caller tears the old
    /// one down — a listener reconnecting in the gap must find the new broadcast, not a
    /// 404. The returned room is the evicted one, for the caller to disconnect.
    pub fn claim(&self, slug: &str) -> (Room, Option<Room>) {
        let room = Room {
            tx: broadcast::channel(BACKLOG).0,
            replaced: Arc::new(AtomicBool::new(false)),
        };
        let mut map = self.0.write().unwrap();
        let old = map.insert(slug.to_owned(), room.clone());
        if let Some(old) = &old {
            old.replaced.store(true, Ordering::Relaxed);
        }
        (room, old)
    }

    /// Drop `slug`, but only if it still holds `room` — a `/silence` racing a takeover
    /// must not evict the new owner.
    pub fn release(&self, slug: &str, room: &Room) {
        let mut map = self.0.write().unwrap();
        if map
            .get(slug)
            .is_some_and(|cur| cur.tx.same_channel(&room.tx))
        {
            map.remove(slug);
        }
    }

    fn get(&self, slug: &str) -> Option<Room> {
        self.0.read().unwrap().get(slug).cloned()
    }

    /// Every live slug with its listener count, sorted by slug.
    ///
    /// A receiver is exactly one connected listener: `claim` keeps only the Sender, and
    /// `listen` is the sole subscriber, so nothing internal inflates the count.
    pub fn list(&self) -> Vec<(String, usize)> {
        let mut out: Vec<_> = self
            .0
            .read()
            .unwrap()
            .iter()
            .map(|(slug, room)| (slug.clone(), room.tx.receiver_count()))
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0)); // a HashMap's order would differ every poll
        out
    }
}

/// Everything the public routes need. `/push` resolves a key to a slug, so the registry
/// and the salt come along; the preempt channel tells the bot it lost a slug.
#[derive(Clone)]
pub struct AppState {
    pub rooms: Rooms,
    pub registry: Arc<crate::registry::Registry>,
    pub id_salt: String,
    /// Slugs claimed by a pusher, so the bot can tear down a Discord broadcast that just
    /// lost one. Without it the bot sits in the voice channel encoding into an orphaned
    /// room, believing it is live.
    pub preempt: tokio::sync::mpsc::UnboundedSender<String>,
    /// From `--cors-origin`; `None` means same-origin only.
    pub cors: Option<tower_http::cors::CorsLayer>,
}

/// CORS for the routes an external page fetches, or `None` for same-origin only.
///
/// A single `*` allows any origin — safe here because no route uses credentials, and
/// everything CORS applies to is already public to anyone holding the slug. Otherwise
/// only the listed origins are echoed.
///
/// Not applied to `/push` or `/api/*`: those carry a bearer key, and a browser has no
/// business calling them.
pub fn cors(origins: &[String]) -> Option<tower_http::cors::CorsLayer> {
    use tower_http::cors::{AllowOrigin, CorsLayer};
    if origins.is_empty() {
        return None;
    }
    let allow = if origins.iter().any(|o| o == "*") {
        AllowOrigin::any()
    } else {
        AllowOrigin::list(origins.iter().filter_map(|o| o.parse().ok()))
    };
    Some(
        CorsLayer::new()
            .allow_methods([axum::http::Method::GET])
            .allow_origin(allow),
    )
}

pub fn router(state: AppState) -> Router {
    // WebSockets don't use CORS at all — the browser sends an Origin header and the
    // server may check it, but there's no preflight — so only the fetched assets need
    // the layer. It goes on player.js and the page, which is what an embedding site
    // actually loads cross-origin.
    //
    // `/player.js` is one stable URL rather than one per slug: it's the same file every
    // time, and an embedding page shouldn't have to build a path from a slug it may not
    // know yet.
    let embeddable = Router::new()
        .route("/player.js", get(player_js))
        .route("/scream/{slug}", get(page))
        .layer(state.cors.clone().unwrap_or_default());

    Router::new()
        .merge(embeddable)
        .route("/ws/{slug}", get(listen))
        .route("/push", get(push))
        .with_state(state)
}

async fn page(Path(slug): Path<String>, State(state): State<AppState>) -> Response {
    let rooms = state.rooms;
    if rooms.get(&slug).is_none() {
        return (StatusCode::NOT_FOUND, "nobody is screaming here").into_response();
    }
    Html(PAGE.replace("{{slug}}", &slug)).into_response()
}

async fn player_js() -> Response {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        PLAYER_JS,
    )
        .into_response()
}

async fn listen(
    Path(slug): Path<String>,
    State(state): State<AppState>,
    ws: WebSocketUpgrade,
) -> Response {
    let Some(room) = state.rooms.get(&slug) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // Subscribe here and hand the pump only a Receiver: a broadcast channel closes
    // when its last Sender drops, so a pump holding a Room (and therefore a Sender)
    // would keep alive the very channel it is waiting to see close.
    let rx = room.tx.subscribe();
    let replaced = room.replaced.clone();
    ws.on_upgrade(move |socket| pump(socket, rx, replaced))
}

async fn pump(
    mut socket: WebSocket,
    mut rx: broadcast::Receiver<Bytes>,
    replaced: Arc<AtomicBool>,
) {
    loop {
        match rx.recv().await {
            Ok(frame) => {
                if socket.send(Message::Binary(frame)).await.is_err() {
                    return; // listener went away
                }
            }
            // Slow listener. Dropping frames is correct for live audio — never buffer
            // to catch up, that just adds permanent latency.
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => {
                let (code, reason) = if replaced.load(Ordering::Relaxed) {
                    (CLOSE_REPLACED, "replaced")
                } else {
                    (1000u16, "ended")
                };
                let _ = socket
                    .send(Message::Close(Some(CloseFrame {
                        code,
                        reason: reason.into(),
                    })))
                    .await;
                return;
            }
        }
    }
}

/// Largest Opus frame we relay. Matches `MAX_PACKET` in `audio.rs`; libopus never
/// exceeds it at any sane bitrate, so anything bigger is a bug or an attack.
const MAX_FRAME: usize = 4000;
/// Frames per second a pusher may sustain. 50 is the real cadence; the slack absorbs
/// scheduling jitter without letting one client flood every listener's socket.
const MAX_FPS: u32 = 60;

/// A local screamer pushing Opus straight in — no Discord.
///
/// The slug is **not** in the path: the client knows its key, not its alias, so the
/// server resolves it. That is what lets an admin rename a slug without the client
/// changing anything.
async fn push(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let secret = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let Some(secret) = secret else {
        return (
            StatusCode::UNAUTHORIZED,
            "expected `Authorization: Bearer <key>`",
        )
            .into_response();
    };
    let id = discosnoop_proto::push_id_ext(secret, &state.id_salt);
    let Some(slug) = state.registry.slug_for_session(&id) else {
        return (
            StatusCode::FORBIDDEN,
            "key not registered (ask an admin for `/scream-allow`, and check --id-salt)",
        )
            .into_response();
    };

    ws.on_upgrade(move |socket| receive(socket, state, slug))
}

async fn receive(mut socket: WebSocket, state: AppState, slug: String) {
    let (room, evicted) = state.rooms.claim(&slug);
    if evicted.is_some() {
        // We may have just taken the slug off a live Discord broadcast. Tell the bot, or
        // it stays in the voice channel encoding into a room with no listeners.
        let _ = state.preempt.send(slug.clone());
    }
    println!("push: {} streaming", discosnoop_proto::neuter(&slug));

    let url = format!("/scream/{slug}");
    if socket.send(Message::Text(url.into())).await.is_err() {
        return;
    }

    let mut window = tokio::time::Instant::now();
    let mut in_window = 0u32;

    while let Some(Ok(msg)) = socket.recv().await {
        // A newer producer claimed this slug; our frames now go nowhere.
        if room.replaced() {
            let _ = socket
                .send(Message::Close(Some(CloseFrame {
                    code: CLOSE_REPLACED,
                    reason: "taken over by another broadcast".into(),
                })))
                .await;
            break;
        }

        let Message::Binary(frame) = msg else {
            continue; // pings, text — ignore rather than close
        };

        // Trust boundary: these bytes reach every listener untouched. Cap size and rate
        // so one client can't flood or wedge them. Contents stay unvalidated — garbage
        // fails in one listener's decoder and nowhere else.
        if frame.len() > MAX_FRAME {
            let _ = close(&mut socket, 1009, "frame too large").await;
            break;
        }
        if window.elapsed() >= std::time::Duration::from_secs(1) {
            window = tokio::time::Instant::now();
            in_window = 0;
        }
        in_window += 1;
        if in_window > MAX_FPS {
            let _ = close(&mut socket, 1008, "sending too fast").await;
            break;
        }

        // No listeners is not an error.
        drop(room.tx.send(frame));
    }

    state.rooms.release(&slug, &room);
    println!("push: {} stopped", discosnoop_proto::neuter(&slug));
}

async fn close(socket: &mut WebSocket, code: u16, reason: &'static str) -> Result<(), axum::Error> {
    eprintln!("push rejected: {reason}");
    socket
        .send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        })))
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claim_evicts_and_marks_the_old_room() {
        let rooms = Rooms::default();
        let (first, evicted) = rooms.claim("doskop");
        assert!(evicted.is_none());

        let (second, evicted) = rooms.claim("doskop");
        let evicted = evicted.expect("second claim must evict the first");
        assert!(evicted.replaced.load(Ordering::Relaxed));
        assert!(!second.replaced.load(Ordering::Relaxed));
        // The new room is already installed — a listener reconnecting mid-takeover
        // lands on the new broadcast rather than a 404.
        assert!(rooms.get("doskop").unwrap().tx.same_channel(&second.tx));
        assert!(!first.tx.same_channel(&second.tx));
    }

    #[tokio::test]
    async fn a_listener_does_not_keep_its_own_room_alive() {
        // The bug this pins: `pump` used to hold a Room (and so a Sender), so the
        // channel could never close while anyone was listening. A takeover then left
        // the socket open forever with no audio, and only a reload fixed it.
        let rooms = Rooms::default();
        let (room, _) = rooms.claim("doskop");

        // Exactly what `listen` hands the pump: a Receiver, no Sender.
        let mut rx = room.tx.subscribe();
        let replaced = room.replaced.clone();

        rooms.claim("doskop"); // takeover
        rooms.release("doskop", &room); // no-op: the slug moved on
        drop(room); // the broadcaster goes away

        assert!(matches!(
            rx.recv().await,
            Err(broadcast::error::RecvError::Closed)
        ));
        assert!(replaced.load(Ordering::Relaxed), "should close with 4000");
    }

    #[test]
    fn list_reports_live_slugs_and_their_listeners() {
        // What a status poller reads: who is live, and how many people are hearing it.
        let rooms = Rooms::default();
        assert!(rooms.list().is_empty());

        let (doskop, _) = rooms.claim("doskop");
        rooms.claim("blasty");
        let _l1 = doskop.tx.subscribe();
        let _l2 = doskop.tx.subscribe();

        // Sorted, so a caller diffing successive polls doesn't see phantom churn from
        // HashMap iteration order.
        assert_eq!(
            rooms.list(),
            vec![("blasty".to_string(), 0), ("doskop".to_string(), 2)]
        );

        drop(_l1);
        assert_eq!(rooms.list()[1].1, 1, "a listener leaving is visible");

        rooms.release("doskop", &doskop);
        assert_eq!(rooms.list(), vec![("blasty".to_string(), 0)]);
    }

    #[test]
    fn release_only_drops_your_own_room() {
        let rooms = Rooms::default();
        let (first, _) = rooms.claim("doskop");
        let (second, _) = rooms.claim("doskop");

        // A `/silence` from the evicted streamer must not kill the new broadcast.
        rooms.release("doskop", &first);
        assert!(rooms.get("doskop").is_some());

        rooms.release("doskop", &second);
        assert!(rooms.get("doskop").is_none());
    }
}
