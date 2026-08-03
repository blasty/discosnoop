//! screamer — push your microphone to a discosnoop server.
//!
//! No Discord, no bot, no voice channel: capture, encode Opus, send. The server relays
//! the frames untouched, so this owns the 20 ms clock.
//!
//!   screamer gen-key                      mint a key; give the id to an admin
//!   SCREAMER_KEY=… screamer --server https://sl0p.foo
//!
//! Deliberately shares none of the server's stack — no serenity, songbird, axum or
//! tokio. cpal already runs audio on its own thread, so a channel and a blocking socket
//! are enough.

// See the note in server/src/lib.rs: musl's allocator is a poor fit for a threaded
// audio workload, and only the static musl artifacts pull mimalloc in.
#[cfg(target_env = "musl")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod capture;

use std::sync::mpsc;

use anyhow::{Context as _, Result, bail};
use clap::{Args, Parser, Subcommand};
use discosnoop_proto as proto;

/// Samples per channel in one 20 ms frame at 48 kHz.
const FRAME: usize = 960;
/// Interleaved stereo samples per frame.
const FRAME_STEREO: usize = FRAME * 2;
const SAMPLE_RATE: u32 = 48_000;

#[derive(Parser, Debug)]
#[command(
    name = "screamer",
    version,
    about = "Push your microphone to a discosnoop server",
    long_about = None
)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,

    /// Server base URL, e.g. https://sl0p.foo
    #[arg(long, default_value = "http://127.0.0.1:8081")]
    server: String,

    /// Input device name; the backend's default if unset.
    #[arg(long)]
    device: Option<String>,

    /// Audio backend to use. Defaults to PulseAudio when a sound server is running
    /// (which covers PipeWire), else ALSA. `list-devices` shows what's available.
    ///
    // global: so it works on either side of the subcommand, and so `list-devices`
    // can honour the same flag that `--device` will be resolved against.
    #[arg(long, global = true)]
    backend: Option<String>,

    /// The secret key. Prefer SCREAMER_KEY — a key in argv is visible in `ps`.
    #[arg(
        long,
        env = "SCREAMER_KEY",
        allow_hyphen_values = true,
        default_value = ""
    )]
    key: String,

    #[command(flatten)]
    id_salt: IdSaltArg,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Generate a secure random key and print it with its id.
    GenKey {
        #[command(flatten)]
        id_salt: IdSaltArg,
    },
    /// Print the id for an existing key — hand this to an admin, never the key.
    PrintId {
        /// The secret key. Prefer SCREAMER_KEY.
        #[arg(long, env = "SCREAMER_KEY", allow_hyphen_values = true)]
        key: String,
        #[command(flatten)]
        id_salt: IdSaltArg,
    },
    /// List input devices on the chosen backend, or on `--backend` if given.
    ListDevices,
}

/// Must match the server's `--id-salt`, or the derived id differs and every push is a
/// 403. Not a secret.
#[derive(Args, Debug, Clone, Default)]
struct IdSaltArg {
    /// Salt extension mixed into id derivation. Must match the server's --id-salt.
    #[arg(
        long = "id-salt",
        env = "SCREAMER_ID_SALT",
        default_value = "",
        hide_default_value = true
    )]
    id_salt: String,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.cmd {
        Some(Cmd::GenKey { id_salt }) => {
            let mut buf = [0u8; 32];
            getrandom::fill(&mut buf)?;
            let key: String = buf.iter().map(|b| format!("{b:02x}")).collect();
            println!("key: {key}");
            println!("id:  {}", proto::push_id_ext(&key, &id_salt.id_salt));
            println!();
            println!("Keep the key secret. Give the id to an admin to run `/scream-allow`.");
            return Ok(());
        }
        Some(Cmd::PrintId { key, id_salt }) => {
            println!("{}", proto::push_id_ext(&key, &id_salt.id_salt));
            return Ok(());
        }
        Some(Cmd::ListDevices) => return capture::list_devices(cli.backend.as_deref()),
        None => {}
    }

    if cli.key.is_empty() {
        bail!("no key: set SCREAMER_KEY, or run `screamer gen-key` first");
    }
    stream(&cli)
}

fn stream(cli: &Cli) -> Result<()> {
    let url = websocket_url(&cli.server)?;

    // Open the microphone FIRST. Connecting claims the slug, which kicks whatever was
    // broadcasting there off the air — so every step that can fail must happen before
    // it. Discord holding the device is the common case: without this ordering, screamer
    // steals the slug, fails to open the mic, exits, and leaves nobody streaming.
    let (tx, rx) = mpsc::channel::<Vec<i16>>();
    let _device = capture::start(cli.device.as_deref(), cli.backend.as_deref(), tx).context(
        "could not open the microphone. Another app may be holding it exclusively \
         (Discord, a browser call) — close it, or pick another device with --list-devices",
    )?;

    let mut encoder = opus2::Encoder::new(
        SAMPLE_RATE,
        opus2::Channels::Stereo,
        // Audio, not Voip: Voip applies speech-shaped noise suppression that mangles the
        // music and game audio people scream over.
        opus2::Application::Audio,
    )
    .context("creating opus encoder")?;

    // The key never appears in the URL — it would end up in server logs and proxy
    // access logs. A header is the only place it belongs.
    let request = tungstenite::http::Request::builder()
        .method("GET")
        .uri(&url)
        .header("Authorization", format!("Bearer {}", cli.key))
        .header("Host", host_of(&url)?)
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header(
            "Sec-WebSocket-Key",
            tungstenite::handshake::client::generate_key(),
        )
        .body(())?;

    let (mut socket, _) = tungstenite::connect(request).map_err(|e| match e {
        tungstenite::Error::Http(r) if r.status() == 403 => anyhow::anyhow!(
            "server rejected the key (403). Is the id allow-listed, and does --id-salt \
             match the server? Your id: {}",
            proto::push_id_ext(&cli.key, &cli.id_salt.id_salt)
        ),
        tungstenite::Error::Http(r) if r.status() == 401 => {
            anyhow::anyhow!("server wants a key (401) — is SCREAMER_KEY set?")
        }
        e => anyhow::anyhow!("connecting to {url}: {e}"),
    })?;

    // The server resolves our key to a slug and tells us where we landed, so an alias
    // change never needs a client change.
    if let Ok(tungstenite::Message::Text(path)) = socket.read() {
        println!("live at {}{}", cli.server.trim_end_matches('/'), path);
    }

    // The mic has been running through the handshake, so a second of stale audio may be
    // queued. Sending it would be a burst well over the real 50 fps cadence — which the
    // server's flood cap closes the connection for — and it is stale anyway. Live audio
    // never catches up; it skips.
    let dropped = rx.try_iter().count();
    if dropped > 0 {
        println!("dropped {dropped} frame(s) buffered while connecting");
    }

    println!("streaming — ctrl-c to stop");
    for pcm in rx {
        let frame = encoder
            .encode_vec(&pcm, 4000)
            .context("encoding opus frame")?;
        if let Err(e) = socket.send(tungstenite::Message::Binary(frame.into())) {
            // A close from the server is the normal end of a takeover, not a crash.
            match e {
                tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed => {
                    println!("taken over by another broadcast — stopping");
                    return Ok(());
                }
                e => return Err(e).context("sending frame"),
            }
        }
    }
    Ok(())
}

/// `https://host/path` → `wss://host/path/push`, `http` → `ws`.
fn websocket_url(server: &str) -> Result<String> {
    let base = server.trim_end_matches('/');
    let ws = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        bail!("--server must start with http:// or https://, got {server:?}");
    };
    Ok(format!("{ws}/push"))
}

fn host_of(url: &str) -> Result<String> {
    let rest = url
        .split_once("://")
        .map(|(_, r)| r)
        .context("malformed url")?;
    Ok(rest.split('/').next().unwrap_or(rest).to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn websocket_url_maps_scheme_and_appends_push() {
        assert_eq!(
            websocket_url("https://sl0p.foo").unwrap(),
            "wss://sl0p.foo/push"
        );
        assert_eq!(
            websocket_url("http://127.0.0.1:8081/").unwrap(),
            "ws://127.0.0.1:8081/push"
        );
        assert!(websocket_url("sl0p.foo").is_err(), "scheme is required");
        assert_eq!(host_of("wss://sl0p.foo/push").unwrap(), "sl0p.foo");
        assert_eq!(
            host_of("ws://127.0.0.1:8081/push").unwrap(),
            "127.0.0.1:8081"
        );
    }
}
