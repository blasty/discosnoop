//! Slash commands, joining/leaving voice, and takeover.

use std::{collections::HashMap, sync::Arc};

use anyhow::Result;
use discosnoop_proto as proto;
use serenity::{
    all::{
        CommandDataOptionValue, CommandInteraction, CommandOptionType, CreateCommand,
        CreateCommandOption, CreateInteractionResponse, CreateInteractionResponseMessage,
        Interaction, Permissions,
    },
    async_trait,
    client::{Context, EventHandler},
    model::{
        gateway::Ready,
        id::{ChannelId, GuildId, UserId},
        voice::VoiceState,
    },
};
use songbird::CoreEvent;
use tokio::sync::Mutex;

use crate::{
    audio,
    registry::Registry,
    web::{Fanout, Room, Rooms},
};

/// The Discord side of a live broadcast, so a takeover knows what to tear down.
struct Live {
    guild: GuildId,
    /// The voice channel being broadcast. Its built-in text chat is where the consent
    /// and takeover notices go, and it identifies calls that can be shared.
    channel: ChannelId,
    /// This slug's own room. Separate per slug even when the call is shared, so one
    /// streamer leaving closes only their own listeners.
    room: Room,
    /// Every room on this call, shared with the Mixer. Empty means nobody is
    /// broadcasting from that voice channel any more.
    fanout: Fanout,
    /// Whose binding authorized this broadcast. When they leave the voice channel the
    /// broadcast ends — however it was started. Nobody's voice stays on the public
    /// internet after the person who authorized it has walked out.
    owner: UserId,
    /// Which bot account is carrying this broadcast. Discord allows one voice
    /// connection per bot *user* per guild, so concurrent broadcasts in one server
    /// need one account each.
    mgr: usize,
}

/// Leave the voice channel and drop the room. `replaced` means a newer producer took the
/// slug, so the people still talking into this one need telling.
///
/// A free function, not a method: preemption from the push route runs in a task with no
/// serenity `Context`, and both paths must tear down identically.
async fn tear_down(
    http: &serenity::http::Http,
    managers: &[Arc<songbird::Songbird>],
    rooms: &Rooms,
    slug: &str,
    live: Live,
    replaced: bool,
) {
    // Take this slug off the call. The fanout is the call's reference count: if it's now
    // empty nobody is broadcasting from that voice channel, so the bot leaves. If a
    // channel-mate is still screaming, the call stays up for them.
    //
    // On a takeover the replacement was already added to its fanout first, so the count
    // never dips to zero and the call `join` just moved is never killed — which is
    // exactly the bug that made takeovers silent.
    live.fanout.remove(&live.room);
    if live.fanout.is_empty() {
        let _ = managers[live.mgr].remove(live.guild).await;
    }
    if replaced {
        let _ = live
            .channel
            .say(
                http,
                format!(
                    "🔇 This broadcast was taken over by a newer stream on `{slug}` — \
                     **you are no longer live here.**"
                ),
            )
            .await;
    }
    // On a takeover this is a deliberate no-op: the slug already points at the new room,
    // and `release` refuses to evict a room that isn't the one it was given. Closing the
    // old listeners happens when the last sender drops, and `replaced` decides 4000 vs a
    // normal close.
    rooms.release(slug, &live.room);
}

/// Watches for slugs stolen by a local screamer and tears down the Discord broadcast
/// that lost them.
pub struct PreemptHandle {
    managers: Vec<Arc<songbird::Songbird>>,
    rooms: Rooms,
    live: Arc<Mutex<HashMap<String, Live>>>,
}

impl PreemptHandle {
    pub async fn run(
        self,
        http: Arc<serenity::http::Http>,
        mut rx: tokio::sync::mpsc::UnboundedReceiver<String>,
    ) {
        while let Some(slug) = rx.recv().await {
            // Only act if we really lost it: the pusher may have claimed a slug we were
            // never broadcasting, and `release` already guards against evicting a room
            // that isn't ours.
            let Some(live) = self.live.lock().await.remove(&slug) else {
                continue;
            };
            println!("preempted: {slug} taken by a local screamer");
            tear_down(&http, &self.managers, &self.rooms, &slug, live, true).await;
        }
    }
}

/// Mixes each 20 ms tick and publishes one Opus frame to every room on this call.
pub struct Mixer {
    broadcaster: Mutex<audio::Broadcaster>,
    fanout: Fanout,
}

#[async_trait]
impl songbird::EventHandler for Mixer {
    async fn act(&self, ctx: &songbird::EventContext<'_>) -> Option<songbird::Event> {
        let songbird::EventContext::VoiceTick(tick) = ctx else {
            return None;
        };
        let pcm = audio::mix(
            tick.speaking
                .values()
                .filter_map(|d| d.decoded_voice.as_deref()),
        );
        // One encode regardless of how many slugs are served by this channel.
        match self.broadcaster.lock().await.encode(&pcm) {
            Ok(frame) => self.fanout.send(frame),
            Err(e) => eprintln!("encode failed: {e:#}"),
        }
        None
    }
}

pub struct Bot {
    pub registry: Arc<Registry>,
    pub rooms: Rooms,
    pub base_url: String,
    /// One per bot account. `[0]` is the primary (slash commands, gateway events);
    /// the rest are voice-only workers that exist purely to raise the per-guild
    /// concurrency ceiling.
    managers: Vec<Arc<songbird::Songbird>>,
    /// slug -> live broadcast.
    ///
    // ponytail: one global lock serializes every /scream and /silence. At this scale
    // that's free; split per-slug only if it ever contends.
    live: Arc<Mutex<HashMap<String, Live>>>,
}

impl Bot {
    pub fn new(
        registry: Arc<Registry>,
        rooms: Rooms,
        base_url: String,
        managers: Vec<Arc<songbird::Songbird>>,
    ) -> Self {
        Self {
            registry,
            rooms,
            base_url,
            managers,
            live: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Find a free bot account for `guild`, or explain why there isn't one.
    fn free_account(&self, guild: GuildId) -> Result<usize, String> {
        self.managers
            .iter()
            .position(|m| m.get(guild).is_none())
            .ok_or_else(|| {
                format!(
                    "All {} bot accounts are already screaming in this server. \
                     Wait for one to finish, or add another token to DISCORD_TOKENS.",
                    self.managers.len()
                )
            })
    }
}

fn commands() -> Vec<CreateCommand> {
    vec![
        CreateCommand::new("scream").description("Broadcast this voice channel to the web"),
        CreateCommand::new("silence").description("Stop broadcasting"),
        // Admin gating is Discord's job, not ours: it hides and rejects these
        // server-side, so there is no role check to get wrong.
        CreateCommand::new("scream-bind")
            .description("Allow a user to scream under a shellglass slug")
            .default_member_permissions(Permissions::ADMINISTRATOR)
            .add_option(
                CreateCommandOption::new(CommandOptionType::User, "user", "Who may scream")
                    .required(true),
            )
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::String,
                    "slug",
                    "Their shellglass slug, e.g. doskop",
                )
                .required(true),
            ),
        CreateCommand::new("scream-unbind")
            .description("Revoke a user's permission to scream")
            .default_member_permissions(Permissions::ADMINISTRATOR)
            .add_option(
                CreateCommandOption::new(CommandOptionType::User, "user", "Who to revoke")
                    .required(true),
            ),
        CreateCommand::new("scream-bindings")
            .description("List who may scream, and where")
            .default_member_permissions(Permissions::ADMINISTRATOR),
        // Push keys are a separate credential from Discord users, so they get separate
        // commands rather than one that sniffs whether it got a snowflake or 64 hex.
        // shellglass's rule (src/cli.rs:98): never let a revoke path guess a namespace.
        CreateCommand::new("scream-allow")
            .description("Allow a screamer key to broadcast")
            .default_member_permissions(Permissions::ADMINISTRATOR)
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::String,
                    "id",
                    "Push id from `screamer print-id` (64 hex)",
                )
                .required(true),
            )
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::String,
                    "slug",
                    "Slug to broadcast at, e.g. doskop",
                )
                .required(true),
            ),
        CreateCommand::new("scream-disallow")
            .description("Revoke a screamer key")
            .default_member_permissions(Permissions::ADMINISTRATOR)
            .add_option(
                CreateCommandOption::new(CommandOptionType::String, "id", "Push id to revoke")
                    .required(true),
            ),
    ]
}

/// The voice channel a user is currently sitting in, per the gateway cache.
fn voice_channel_of(ctx: &Context, guild: GuildId, user: UserId) -> Option<ChannelId> {
    let g = ctx.cache.guild(guild)?;
    g.voice_states.get(&user).and_then(|vs| vs.channel_id)
}

async fn reply(ctx: &Context, cmd: &CommandInteraction, text: impl Into<String>, ephemeral: bool) {
    let msg = CreateInteractionResponseMessage::new()
        .content(text)
        .ephemeral(ephemeral);
    if let Err(e) = cmd
        .create_response(&ctx.http, CreateInteractionResponse::Message(msg))
        .await
    {
        eprintln!("replying to /{}: {e}", cmd.data.name);
    }
}

fn opt_user(cmd: &CommandInteraction, name: &str) -> Option<UserId> {
    cmd.data
        .options
        .iter()
        .find(|o| o.name == name)
        .and_then(|o| match o.value {
            CommandDataOptionValue::User(u) => Some(u),
            _ => None,
        })
}

fn opt_str<'a>(cmd: &'a CommandInteraction, name: &str) -> Option<&'a str> {
    cmd.data
        .options
        .iter()
        .find(|o| o.name == name)
        .and_then(|o| match &o.value {
            CommandDataOptionValue::String(s) => Some(s.as_str()),
            _ => None,
        })
}

impl Bot {
    async fn scream(&self, ctx: &Context, cmd: &CommandInteraction) {
        let Some(guild) = cmd.guild_id else {
            return reply(ctx, cmd, "Voice channels only exist in servers.", true).await;
        };
        // No binding, no broadcast. This refusal is the only place an unbound user can
        // learn bindings exist — /scream-bind is hidden from them.
        let Some(slug) = self.registry.slug_for_uid(cmd.user.id) else {
            return reply(
                ctx,
                cmd,
                "You're not allowed to scream yet. Ask an admin to run \
                 `/scream-bind` with your shellglass slug.",
                true,
            )
            .await;
        };
        let Some(channel) = voice_channel_of(ctx, guild, cmd.user.id) else {
            return reply(ctx, cmd, "Join a voice channel first.", true).await;
        };

        match self.start(ctx, guild, channel, cmd.user.id, &slug).await {
            Ok(url) => reply(ctx, cmd, format!("🔊 Screaming at {url}"), false).await,
            Err(e) => reply(ctx, cmd, e, true).await,
        }
    }

    /// Join `channel` and broadcast it at `slug`. Shared by `/scream` and the
    /// slug-named-channel trigger; returns the public URL.
    async fn start(
        &self,
        ctx: &Context,
        guild: GuildId,
        channel: ChannelId,
        owner: UserId,
        slug: &str,
    ) -> Result<String, String> {
        // Someone already broadcasting from this exact voice channel? Then join their
        // call rather than burning a second account on identical audio: one call, one
        // encode, one room per slug.
        let existing = self
            .live
            .lock()
            .await
            .values()
            .find(|l| l.guild == guild && l.channel == channel)
            .map(|l| (l.mgr, l.fanout.clone()));

        // Discord allows one voice connection per bot *user* per guild, so distinct
        // voice channels in one server need one account each.
        //
        // ponytail: pick-then-join isn't atomic, so two /screams in the same
        // millisecond could choose the same account. Human-paced input; add a
        // per-guild lock if it ever actually races.
        let (mgr, fanout, needs_call) = match existing {
            Some((mgr, fanout)) => (mgr, fanout, false),
            None => (self.free_account(guild)?, Fanout::default(), true),
        };

        // This slug's own room, so its listeners close when *it* ends, not when a
        // channel-mate ends. Claimed before any teardown: a listener reconnecting
        // mid-takeover must land on the new broadcast, not a 404.
        let (room, _) = self.rooms.claim(slug);
        fanout.add(room.clone());

        if needs_call {
            let manager = self.managers[mgr].clone();
            let call = manager.join(guild, channel).await.map_err(|e| {
                if mgr > 0 {
                    // The overwhelmingly likely cause, and invisible otherwise: each
                    // worker account is a separate bot user and must be invited too.
                    format!("Couldn't join: {e} — is worker bot #{mgr} invited to this server?")
                } else {
                    format!("Couldn't join: {e}")
                }
            })?;
            let broadcaster =
                audio::Broadcaster::new().map_err(|e| format!("Encoder failed: {e:#}"))?;

            let mut call = call.lock().await;
            // songbird keeps ONE call per (account, guild), so a same-account takeover
            // just moved this very call — its previous Mixer is still attached and
            // would keep encoding into the old fanout. Clear before adding.
            call.remove_all_global_events();
            call.add_global_event(
                CoreEvent::VoiceTick.into(),
                Mixer {
                    broadcaster: Mutex::new(broadcaster),
                    fanout: fanout.clone(),
                },
            );
        }

        let evicted = self.live.lock().await.insert(
            slug.to_owned(),
            Live {
                guild,
                channel,
                room,
                fanout,
                owner,
                mgr,
            },
        );

        let url = format!("{}/scream/{}", self.base_url, slug);

        // Consent: everyone in earshot gets told, in the channel, every time.
        let _ = channel
            .say(
                &ctx.http,
                format!(
                    "🔊 **This voice channel is being broadcast publicly** at {url} — \
                     anyone with the link can listen. Nothing is recorded. \
                     Ends when <@{owner}> leaves, or on `/silence`."
                ),
            )
            .await;

        if let Some(old) = evicted {
            // This exact (account, guild) is now live: never disconnect it, even
            // though it's the same Call the evicted broadcast was using.
            self.tear_down(ctx, slug, old, true).await;
        }
        Ok(url)
    }

    async fn silence(&self, ctx: &Context, cmd: &CommandInteraction) {
        let Some(slug) = self.registry.slug_for_uid(cmd.user.id) else {
            return reply(ctx, cmd, "You have no broadcast to stop.", true).await;
        };
        let live = self.live.lock().await.remove(&slug);
        match live {
            Some(l) => {
                self.tear_down(ctx, &slug, l, false).await;
                reply(ctx, cmd, "Silenced.", false).await;
            }
            None => reply(ctx, cmd, "You're not broadcasting.", true).await,
        }
    }

    async fn tear_down(&self, ctx: &Context, slug: &str, live: Live, replaced: bool) {
        tear_down(&ctx.http, &self.managers, &self.rooms, slug, live, replaced).await;
    }

    /// Everything a standalone task needs to tear a broadcast down, so preemption from
    /// the push route doesn't require a serenity `Context`.
    pub fn preempt_handle(&self) -> PreemptHandle {
        PreemptHandle {
            managers: self.managers.clone(),
            rooms: self.rooms.clone(),
            live: self.live.clone(),
        }
    }

    async fn bind(&self, ctx: &Context, cmd: &CommandInteraction) {
        let (Some(user), Some(slug)) = (opt_user(cmd, "user"), opt_str(cmd, "slug")) else {
            return reply(ctx, cmd, "Need both a user and a slug.", true).await;
        };
        let slug = slug.trim();
        // Accept a pasted view URL as well as a bare slug — the URL is what's on screen.
        let slug = slug
            .rsplit_once("/s/")
            .map_or(slug, |(_, tail)| tail)
            .trim_matches('/');
        if slug.is_empty() || !slug.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return reply(ctx, cmd, "Slug must be alphanumeric or `-`.", true).await;
        }

        // `force`: a human admin sees the result, so moving a user's registration is a
        // deliberate act. The API refuses the same operation with a 409.
        match self.registry.upsert(slug, Some(Some(user)), None, true) {
            Ok(_) => {
                reply(
                    ctx,
                    cmd,
                    format!(
                        "<@{user}> may now scream at {}/scream/{slug}",
                        self.base_url
                    ),
                    true,
                )
                .await
            }
            Err(e) => reply(ctx, cmd, format!("{e}"), true).await,
        }
    }

    async fn unbind(&self, ctx: &Context, cmd: &CommandInteraction) {
        let Some(user) = opt_user(cmd, "user") else {
            return reply(ctx, cmd, "Need a user.", true).await;
        };
        match self.registry.clear_uid(user) {
            Ok(Some(slug)) => {
                reply(
                    ctx,
                    cmd,
                    format!("<@{user}> can no longer scream at `{slug}`."),
                    true,
                )
                .await
            }
            Ok(None) => reply(ctx, cmd, format!("<@{user}> wasn't registered."), true).await,
            Err(e) => reply(ctx, cmd, format!("Failed: {e:#}"), true).await,
        }
    }

    /// Allow-list a push id. The slug defaults to the id itself, so a key works before
    /// anyone picks a pretty name; re-running with a slug moves it there.
    async fn allow(&self, ctx: &Context, cmd: &CommandInteraction) {
        let Some(id) = opt_str(cmd, "id").map(str::trim) else {
            return reply(ctx, cmd, "Need an id.", true).await;
        };
        if let Err(e) = proto::validate_id(id) {
            return reply(ctx, cmd, format!("{e}"), true).await;
        }
        let Some(slug) = opt_str(cmd, "slug").map(str::trim) else {
            return reply(ctx, cmd, "Need a slug.", true).await;
        };

        match self
            .registry
            .upsert(slug, None, Some(Some(id.to_owned())), true)
        {
            Ok(_) => {
                reply(
                    ctx,
                    cmd,
                    format!("Key allow-listed at {}/scream/{slug}", self.base_url),
                    true,
                )
                .await
            }
            Err(e) => reply(ctx, cmd, format!("{e}"), true).await,
        }
    }

    async fn disallow(&self, ctx: &Context, cmd: &CommandInteraction) {
        let Some(id) = opt_str(cmd, "id").map(str::trim) else {
            return reply(ctx, cmd, "Need an id.", true).await;
        };
        match self.registry.clear_session(id) {
            Ok(Some(slug)) => reply(ctx, cmd, format!("Key revoked from `{slug}`."), true).await,
            Ok(None) => reply(ctx, cmd, "That key wasn't allow-listed.", true).await,
            Err(e) => reply(ctx, cmd, format!("Failed: {e:#}"), true).await,
        }
    }

    async fn list(&self, ctx: &Context, cmd: &CommandInteraction) {
        let all = self.registry.list();
        let text = if all.is_empty() {
            "Nobody is registered — nobody can scream.".to_string()
        } else {
            all.iter()
                .map(|(slug, e)| {
                    let who = match e.discord_uid {
                        Some(u) => format!("<@{u}>"),
                        None => "—".into(),
                    };
                    let key = if e.session_id.is_some() { " 🔑" } else { "" };
                    format!("`{}` — {who}{key}", proto::neuter(slug))
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        reply(ctx, cmd, text, true).await;
    }
}

#[async_trait]
impl EventHandler for Bot {
    async fn ready(&self, ctx: Context, ready: Ready) {
        println!("connected as {}", ready.user.name);

        // Global commands can take up to an hour to propagate; guild-scoped ones are
        // instant. GUILD_ID is the dev escape hatch — unset it in production.
        let res = match std::env::var("GUILD_ID").ok().and_then(|g| g.parse().ok()) {
            Some(id) => {
                println!("registering commands to guild {id} (instant)");
                GuildId::new(id).set_commands(&ctx.http, commands()).await
            }
            None => {
                println!("registering global commands (up to 1h to appear)");
                serenity::model::application::Command::set_global_commands(&ctx.http, commands())
                    .await
            }
        };
        if let Err(e) = res {
            eprintln!("registering commands: {e}");
        }
    }

    /// Joining a voice channel named after your own slug starts the broadcast;
    /// leaving it stops. The channel name answers "whose broadcast is this?", which
    /// is why this can't be ambiguous the way "follow any bound user" would be.
    async fn voice_state_update(&self, ctx: Context, old: Option<VoiceState>, new: VoiceState) {
        // Our own joins and moves are what this handler *causes* — never react to them.
        if new.user_id == ctx.cache.current_user().id {
            return;
        }
        let Some(slug) = self.registry.slug_for_uid(new.user_id) else {
            return; // unbound: no slug, nothing to match, no authorization
        };
        let from = old.and_then(|o| o.channel_id);
        if from == new.channel_id {
            return; // mute/deafen/stream toggles fire this too
        }

        // Left (or was moved out of) the channel carrying their broadcast. This applies
        // however it started: /scream and walking away should not leave a channel
        // broadcasting to the internet without the person who authorized it.
        if from.is_some() {
            let owns = self
                .live
                .lock()
                .await
                .get(&slug)
                .is_some_and(|l| l.owner == new.user_id && Some(l.channel) == from);
            if owns && let Some(l) = self.live.lock().await.remove(&slug) {
                self.tear_down(&ctx, &slug, l, false).await;
                println!("stopped {slug}: owner left the channel");
            }
        }

        let (Some(guild), Some(channel)) = (new.guild_id, new.channel_id) else {
            return;
        };
        // Discord lowercases channel names and turns spaces into dashes, which is
        // already the charset /scream-bind accepts — so this compares cleanly.
        let matches = ctx
            .cache
            .guild(guild)
            .and_then(|g| g.channels.get(&channel).map(|c| c.name == slug))
            .unwrap_or(false);
        if !matches {
            return;
        }
        match self.start(&ctx, guild, channel, new.user_id, &slug).await {
            Ok(url) => println!("auto-started {slug} at {url}"),
            Err(e) => {
                // No interaction to reply to here, so say it where they just walked in
                // — otherwise the bot simply never shows up and nobody knows why.
                eprintln!("auto-start {slug} failed: {e}");
                let _ = channel.say(&ctx.http, format!("⚠️ Can't start: {e}")).await;
            }
        }
    }

    async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
        let Interaction::Command(cmd) = interaction else {
            return;
        };
        match cmd.data.name.as_str() {
            "scream" => self.scream(&ctx, &cmd).await,
            "silence" => self.silence(&ctx, &cmd).await,
            "scream-bind" => self.bind(&ctx, &cmd).await,
            "scream-unbind" => self.unbind(&ctx, &cmd).await,
            "scream-bindings" => self.list(&ctx, &cmd).await,
            "scream-allow" => self.allow(&ctx, &cmd).await,
            "scream-disallow" => self.disallow(&ctx, &cmd).await,
            other => eprintln!("unknown command /{other}"),
        }
    }
}

const INTENTS: serenity::model::gateway::GatewayIntents =
    serenity::model::gateway::GatewayIntents::GUILDS
        .union(serenity::model::gateway::GatewayIntents::GUILD_VOICE_STATES);

/// One songbird instance per bot account.
///
/// DecodeMode::Decode is the whole point — the default (Decrypt) hands back packets
/// with `decoded_voice: None`, which looks exactly like a broken DAVE handshake.
/// DecodeConfig defaults to stereo @ 48 kHz, which is what we rebroadcast.
pub fn managers(count: usize) -> Vec<Arc<songbird::Songbird>> {
    use songbird::{
        Config, Songbird,
        driver::{DecodeConfig, DecodeMode},
    };
    let config = Config::default().decode_mode(DecodeMode::Decode(DecodeConfig::default()));
    (0..count)
        .map(|_| Songbird::serenity_from_config(config.clone()))
        .collect()
}

/// The primary account: slash commands and gateway events, plus voice like any other.
pub async fn primary(
    token: String,
    bot: Bot,
    manager: Arc<songbird::Songbird>,
) -> Result<serenity::Client> {
    let builder = serenity::Client::builder(token, INTENTS).event_handler(bot);
    Ok(songbird::serenity::register_with(builder, manager).await?)
}

/// Logs a worker reaching READY. Without this a worker is completely silent, so a
/// dead pool slot looks exactly like a healthy one until someone can't broadcast.
struct WorkerLog(usize);

#[async_trait]
impl EventHandler for WorkerLog {
    async fn ready(&self, _ctx: Context, ready: Ready) {
        println!("worker #{} connected as {}", self.0, ready.user.name);
    }
}

/// A worker account: no commands, no logic — it exists only to hold one more voice
/// connection per guild. It still needs its own gateway link, because that is how
/// Discord is told to move this bot user into a voice channel.
pub async fn worker(
    token: String,
    manager: Arc<songbird::Songbird>,
    index: usize,
) -> Result<serenity::Client> {
    let builder = serenity::Client::builder(token, INTENTS).event_handler(WorkerLog(index));
    Ok(songbird::serenity::register_with(builder, manager).await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::web::Rooms;

    /// The fanout is the call's reference count, and `is_empty()` is the whole
    /// disconnect decision. These are the three cases that used to need bespoke
    /// reasoning about (account, guild) pairs — and got it wrong twice.
    #[test]
    fn the_last_slug_out_disconnects_the_call() {
        let rooms = Rooms::default();
        let fanout = Fanout::default();

        // Two people screaming from one voice channel: one call, two rooms.
        let (a, _) = rooms.claim("doskop");
        let (b, _) = rooms.claim("other");
        fanout.add(a.clone());
        fanout.add(b.clone());

        // One leaves: their channel-mate is still live, so the bot must stay put.
        fanout.remove(&a);
        assert!(!fanout.is_empty(), "must not disconnect on a channel-mate");

        // The last one leaves: nobody is broadcasting, so the bot disconnects.
        fanout.remove(&b);
        assert!(fanout.is_empty());
    }

    #[test]
    fn a_takeover_never_empties_the_fanout() {
        let rooms = Rooms::default();
        let fanout = Fanout::default();

        let (old, _) = rooms.claim("doskop");
        fanout.add(old.clone());

        // start() adds the replacement before tear_down removes the old one. If that
        // order flips, the count dips to zero and we disconnect the call we just
        // moved — the original silent-takeover bug.
        let (new, _) = rooms.claim("doskop");
        fanout.add(new.clone());
        fanout.remove(&old);

        assert!(!fanout.is_empty(), "takeover must never drop the call");
    }

    #[test]
    fn removing_a_room_only_removes_that_room() {
        let rooms = Rooms::default();
        let fanout = Fanout::default();
        let (a, _) = rooms.claim("doskop");
        let (b, _) = rooms.claim("other");
        fanout.add(a.clone());
        fanout.add(b.clone());

        fanout.remove(&a);
        // b's listeners must be untouched — same_channel identity, not equality.
        assert_eq!(b.tx.receiver_count(), 0);
        assert!(!fanout.is_empty());
    }
}
