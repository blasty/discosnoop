# discosnoop

Terminal screaming for [sl0p.foo](https://sl0p.foo). A Discord bot joins a voice
channel and rebroadcasts it live on the web, next to your terminal stream.

Discord voice is Opus 48 kHz stereo in 20 ms frames, and browsers decode exactly that
via WebCodecs — so nothing here transcodes. No ffmpeg, no gstreamer, no HLS, no SFU.
The only encode exists because several speakers have to become one stream.

```
Discord VC ──(RTP/Opus, DAVE E2EE)──> discosnoop
                                        │ songbird VoiceTick @20ms
                                        │ sum i16 PCM → 1 Opus encode
                                        ▼ tokio broadcast
                                   axum WS /ws/{slug}
                                        ▼
              browser: AudioDecoder(opus) → AudioWorklet → speakers
```

Roughly 300 ms end to end: 40 ms Discord + 20 ms mix + network + a 200 ms jitter buffer.

## Commands

| Command | Who | Does |
|---|---|---|
| `/scream` | anyone bound | Broadcast your current voice channel |
| `/silence` | anyone bound | Stop |
| `/scream-bind <user> <slug>` | admins | Allow a user to scream, under a slug |
| `/scream-unbind <user>` | admins | Revoke |
| `/scream-bindings` | admins | List who may scream, and where |

**Bindings are the authorization list.** An unbound user cannot scream at all. The slug
is a shellglass session slug, so `/scream/doskop` carries the audio and embeds the
terminal from `/s/doskop/` on the same page. Admin-only commands are gated by
Discord's `default_member_permissions` — the platform hides and rejects them
server-side, so there is no role check here to get wrong.

`/scream` on a slug that is already live **takes it over**: the older broadcast is
disconnected, told in its channel that it is no longer live, and its listeners follow
the new one automatically.

## Auto-join

A voice channel **named after your slug** starts the broadcast when you join it, and
stops when you leave. Make a voice channel called `doskop`, join it, you're live — no
command.

The channel name is what decides whose broadcast it is, which is why this can't get
ambiguous when several bound users share a channel. You still have to be bound to that
slug, so naming a channel after someone else's slug does nothing. `/scream` remains the
way to broadcast from a channel with any other name.

**Any broadcast ends when its owner leaves the voice channel**, however it started — the
bot disconnects and the room closes. A channel should never keep broadcasting to the
internet after the person who authorized it has walked out. `/silence` still works for
stopping without leaving.

(Discord's "Invite to Voice" can't drive this: it mints an invite link or pings a human,
and no gateway event reaches a bot. Auto-join keys off `VOICE_STATE_UPDATE` instead.)

Bindings are the only persistent state: `$XDG_STATE_HOME/discosnoop/bindings.json`
(or `--bindings <path>`, or systemd's `StateDirectory`).

## Concurrency and the bot pool

Discord allows **one voice connection per bot user per guild**. So one account can
carry one broadcast per server — different servers are independent and always worked.

Several people screaming from the **same voice channel** share one account: one call,
one Opus encode, fanned out to one room per slug. Everyone gets their own URL beside
their own terminal, and the pool is consumed per *voice channel* rather than per person.
One streamer leaving closes only their own listeners; the bot disconnects when the last
one goes.

To run broadcasts from several *different* voice channels in one server, give discosnoop
several accounts:

```sh
DISCORD_TOKENS=primary_token,worker_token,another_worker_token
```

The first token owns slash commands and gateway events; the rest are voice-only workers
that do nothing until a broadcast needs them. N tokens = N simultaneously broadcast
*voice channels* per server, with unlimited screamers in each. When they're all busy,
the next person is refused with a message saying so rather than silently stealing
someone's stream.

`DISCORD_TOKEN` (singular) still works and means a pool of one.

**Each worker is a separate Discord application** — its own bot user, its own token, and
it must be invited to every server with **View Channel** and **Connect**. A worker that
hasn't been invited fails at join time and says so. Workers appear under their own
names in the voice channel, which makes it visible which account is broadcasting.

## Consent

The bot rebroadcasts people's voices to the public internet. It announces itself in the
channel on every join, with the public URL and how to stop it. **Nothing is written to
disk** — pure passthrough, never a recording service.

## Build

```sh
cd player && npm ci && npm run build && cd ..   # optional; a prebuilt dist is committed
cargo build --release
```

`build.rs` compiles `player/player.ts` when a local toolchain is present, and otherwise
bakes the committed `player/dist/player.js`, so a release build needs no Node.

## Run

```sh
DISCORD_TOKEN=… cargo run
DISCORD_TOKEN=… GUILD_ID=… cargo run      # dev: instant slash commands in one guild
cargo run -- --test-tone doskop           # no Discord: a 440 Hz tone on :8081
```

`GUILD_ID` registers commands to a single guild, which is instant. Global registration
(no `GUILD_ID`) can take up to an hour to appear — the production unit unsets it.

## Test

```sh
cargo test                 # mixer, rooms, bindings, takeover
cd player && npm test      # jitter buffer
```

## Deploy

See `deploy/`. `discosnoop.service` (a hardened `DynamicUser` unit with
`StateDirectory=discosnoop`) and `nginx.conf`, which routes only `/scream/` and `/ws/`
here and leaves everything else to the shellglass hub — same origin is what lets the
terminal embed work with no CORS.
