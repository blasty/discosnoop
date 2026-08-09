//! Discord voice → web audio.
//!
//!   DISCORD_TOKENS=… discosnoop run --base-url https://sl0p.foo
//!   discosnoop test-tone doskop        # no Discord, just a tone
//!   discosnoop gen-key --api           # mint a management-API key
//!   discosnoop print-id --api          # id of an existing key (DISCOSNOOP_KEY)

use discosnoop::{api, audio, bot, cli, registry, web};

use std::{collections::HashSet, sync::Arc};

use anyhow::{Context as _, Result};
use clap::Parser;

use cli::{Cli, Cmd, RunArgs};

/// A 440 Hz tone on a slug, so the browser path can be exercised without Discord.
async fn test_tone(rooms: web::Rooms, slug: String, base_url: &str) -> Result<()> {
    let (room, _) = rooms.claim(&slug);
    let mut broadcaster = audio::Broadcaster::new()?;
    let mut phase = 0f32;
    // The 20 ms cadence is the timing contract with the player, so pace it properly
    // rather than spinning.
    let mut ticker = tokio::time::interval(std::time::Duration::from_millis(20));

    println!("test tone at {base_url}/scream/{slug}");
    loop {
        ticker.tick().await;
        let mut pcm = vec![0i16; audio::FRAME_STEREO];
        for f in pcm.chunks_exact_mut(2) {
            phase += 440.0 * std::f32::consts::TAU / 48_000.0;
            let s = (phase.sin() * 8000.0) as i16;
            f[0] = s;
            f[1] = s;
        }
        drop(room.tx.send(broadcaster.encode(&pcm)?));
    }
}

/// DISCORD_TOKENS is a comma-separated list: the first account owns slash commands and
/// events, the rest are voice-only workers. Discord allows one voice connection per bot
/// user per guild, so N tokens = N simultaneously broadcast voice channels per server.
fn tokens() -> Result<Vec<String>> {
    let tokens: Vec<String> = std::env::var("DISCORD_TOKENS")
        .or_else(|_| std::env::var("DISCORD_TOKEN"))
        .context("neither DISCORD_TOKENS nor DISCORD_TOKEN set")?
        .split(',')
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
        .collect();
    anyhow::ensure!(!tokens.is_empty(), "no tokens in DISCORD_TOKENS");
    Ok(tokens)
}

/// Serve `/scream`, `/ws`, `/push` and the management API on one listener.
async fn serve(
    args: &RunArgs,
    rooms: web::Rooms,
    registry: Arc<registry::Registry>,
    preempt: tokio::sync::mpsc::UnboundedSender<String>,
) -> Result<(tokio::task::JoinHandle<std::io::Result<()>>, String)> {
    let base_url = args
        .base_url
        .clone()
        .unwrap_or_else(|| format!("http://{}", args.bind));

    let api_state = api::ApiState {
        registry: registry.clone(),
        rooms: rooms.clone(),
        allowed: Arc::new(args.api_allow.iter().cloned().collect::<HashSet<_>>()),
        id_salt: args.id_salt.id_salt.clone(),
    };
    if !args.cors_origin.is_empty() {
        println!("CORS: embeddable from {}", args.cors_origin.join(", "));
    }
    if api_state.allowed.is_empty() {
        println!("management API disabled (no --api-allow)");
    } else {
        println!(
            "management API enabled for {} key(s)",
            api_state.allowed.len()
        );
    }

    let app = web::router(web::AppState {
        rooms,
        registry,
        id_salt: args.id_salt.id_salt.clone(),
        preempt,
        cors: web::cors(&args.cors_origin),
    })
    .merge(api::router(api_state));

    let listener = tokio::net::TcpListener::bind(&args.bind)
        .await
        .with_context(|| format!("binding {}", args.bind))?;
    Ok((
        tokio::spawn(axum::serve(listener, app).into_future()),
        base_url,
    ))
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.cmd {
        Some(Cmd::GenKey { api, id_salt }) => return cli::gen_key(api, &id_salt.id_salt),
        Some(Cmd::PrintId { api, key, id_salt }) => {
            cli::print_id(&key.key, api, &id_salt.id_salt);
            return Ok(());
        }
        Some(Cmd::ClearGlobalCommands) => return clear_global_commands().await,
        Some(Cmd::TestTone { slug, run }) => {
            let rooms = web::Rooms::default();
            let reg = Arc::new(registry::Registry::load(registry::resolve_path(
                run.registry.clone(),
            )?)?);
            // No bot here, so nothing listens for preemption; the sender just drops.
            let (preempt, _rx) = tokio::sync::mpsc::unbounded_channel();
            let (server, base_url) = serve(&run, rooms.clone(), reg, preempt).await?;
            tokio::select! {
                r = test_tone(rooms, slug, &base_url) => r?,
                r = server => r??,
            }
            return Ok(());
        }
        _ => {}
    }

    let run = match cli.cmd {
        Some(Cmd::Run(args)) => args,
        _ => cli.run,
    };

    let tokens = tokens()?;
    let reg = Arc::new(registry::Registry::load(registry::resolve_path(
        run.registry.clone(),
    )?)?);
    let rooms = web::Rooms::default();
    let (preempt, preempt_rx) = tokio::sync::mpsc::unbounded_channel();
    let (server, base_url) = serve(&run, rooms.clone(), reg.clone(), preempt).await?;

    let managers = bot::managers(tokens.len());
    println!(
        "{} bot account(s): up to {} simultaneously broadcast voice channel(s) per server",
        tokens.len(),
        tokens.len()
    );

    let bot = bot::Bot::new(reg, rooms, base_url, managers.clone());
    let preempt_handle = bot.preempt_handle();
    let mut primary = bot::primary(tokens[0].clone(), bot, managers[0].clone())
        .await
        .context("building primary discord client")?;

    // A local screamer can claim a slug the bot is broadcasting. Without this the bot
    // stays in the voice channel encoding into a room nobody reads.
    tokio::spawn(preempt_handle.run(primary.http.clone(), preempt_rx));

    // Workers run for the life of the process. A worker that dies takes its slot with it,
    // so surface the failure rather than silently shrinking the pool.
    for (i, token) in tokens.iter().enumerate().skip(1) {
        let mut w = bot::worker(token.clone(), managers[i].clone(), i)
            .await
            .with_context(|| format!("building worker client #{i}"))?;
        tokio::spawn(async move {
            if let Err(e) = w.start().await {
                eprintln!("worker #{i} died: {e}");
            }
        });
    }

    tokio::select! {
        r = primary.start() => r.context("running discord client")?,
        r = server => r??,
    }
    Ok(())
}

async fn clear_global_commands() -> Result<()> {
    let token = tokens()?.remove(0);
    let http = serenity::http::Http::new(&token);
    // A bare Http has no application id, and the command endpoints need one. Ask Discord
    // rather than making anyone paste it in.
    let app = http
        .get_current_application_info()
        .await
        .context("looking up application id")?;
    http.set_application_id(app.id);
    serenity::model::application::Command::set_global_commands(&http, Vec::new())
        .await
        .context("clearing global commands")?;
    println!("global commands cleared (guild-scoped ones are untouched)");
    Ok(())
}
