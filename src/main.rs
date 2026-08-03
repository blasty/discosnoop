//! Discord voice → web audio.
//!
//!   DISCORD_TOKEN=… cargo run                        # the bot
//!   cargo run -- --test-tone doskop                  # no Discord, just a tone
//!
//! Options: `--bindings <path>` (default `$XDG_STATE_HOME/discosnoop/bindings.json`),
//! `--bind <addr>`, `--base-url <url>` (what goes in the links the bot posts).

mod audio;
mod bindings;
mod bot;
mod web;

use std::{path::PathBuf, sync::Arc};

use anyhow::{Context as _, Result};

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

/// `--flag value` lookup. Three lines beats a dependency for four options.
fn arg(args: &[String], name: &str) -> Option<String> {
    let i = args.iter().position(|a| a == name)?;
    args.get(i + 1).cloned()
}

/// DISCORD_TOKENS is a comma-separated list: the first account owns slash commands and
/// events, the rest are voice-only workers. Discord allows one voice connection per bot
/// user per guild, so N tokens = N concurrent broadcasts in one server. Each worker is
/// a separate Discord application and must be invited to each server itself.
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

fn first_token() -> Result<String> {
    Ok(tokens()?.remove(0))
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let addr = arg(&args, "--bind").unwrap_or_else(|| "127.0.0.1:8081".into());
    let base_url = arg(&args, "--base-url").unwrap_or_else(|| format!("http://{addr}"));

    // One-shot maintenance: drop the application's global command set. Needed because
    // global and guild commands are separate registries — running once without
    // GUILD_ID leaves a global set behind that shows up as duplicates alongside the
    // guild ones, and no later run removes it. Deliberately a flag, not automatic:
    // clearing globals with a production token would strip commands from every server
    // until that instance restarts.
    if args.iter().any(|a| a == "--clear-global-commands") {
        let token = first_token()?;
        let http = serenity::http::Http::new(&token);
        // A bare Http has no application id, and the command endpoints need one.
        // Ask Discord rather than making anyone paste it in.
        let app = http
            .get_current_application_info()
            .await
            .context("looking up application id")?;
        http.set_application_id(app.id);
        serenity::model::application::Command::set_global_commands(&http, Vec::new())
            .await
            .context("clearing global commands")?;
        println!("global commands cleared (guild-scoped ones are untouched)");
        return Ok(());
    }

    let rooms = web::Rooms::default();
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .with_context(|| format!("binding {addr}"))?;
    let server = tokio::spawn(axum::serve(listener, web::router(rooms.clone())).into_future());

    if let Some(slug) = arg(&args, "--test-tone") {
        tokio::select! {
            r = test_tone(rooms, slug, &base_url) => r?,
            r = server => r??,
        }
        return Ok(());
    }

    let tokens = tokens()?;

    let path = bindings::resolve_path(arg(&args, "--bindings").map(PathBuf::from))?;
    let binds = Arc::new(bindings::Bindings::load(path)?);

    let managers = bot::managers(tokens.len());
    println!(
        "{} bot account(s): up to {} concurrent broadcast(s) per server",
        tokens.len(),
        tokens.len()
    );

    let bot = bot::Bot::new(binds, rooms, base_url, managers.clone());
    let mut primary = bot::primary(tokens[0].clone(), bot, managers[0].clone())
        .await
        .context("building primary discord client")?;

    // Workers run for the life of the process. A worker that dies takes its slot with
    // it, so surface the failure rather than silently shrinking the pool.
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
