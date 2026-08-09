# discosnoop

Live audio on the web, from a Discord voice channel or from your microphone.

A bot joins a voice channel, mixes everyone in it, and serves the result at
`/scream/<slug>` — or skip Discord entirely and push your own mic with `screamer`.
Self-contained: it serves its own player page and needs nothing else running.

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

## Two ways in

| | Discord bot | screamer |
|---|---|---|
| Audio | a whole voice channel, mixed | your microphone |
| Needs | a bot in a VC, consent notice | nothing but a key |
| Latency | ~300 ms | ~250 ms (no Discord hop) |
| Good for | group audio | one person at a desk |

Both land on the same `/scream/<slug>`, and starting one takes the slug over from the
other — listeners follow automatically in either direction.

```
discosnoop/
├── proto/       id derivation (argon2id) shared by both binaries
├── server/      the bot, the web player, the push endpoint, the API
└── screamer/    the local mic client — no Discord, no axum, no tokio
```

## Commands

| Command | Who | Does |
|---|---|---|
| `/scream` | anyone bound | Broadcast your current voice channel |
| `/silence` | anyone bound | Stop |
| `/scream-bind <user> <slug>` | admins | Allow a user to scream, under a slug |
| `/scream-unbind <user>` | admins | Revoke |
| `/scream-bindings` | admins | List who may scream, and where |
| `/scream-allow <id> <slug>` | admins | Allow a screamer key to broadcast at a slug |
| `/scream-disallow <id>` | admins | Revoke a screamer key |

**Registration is the authorization list.** An unregistered user cannot scream at all,
and the slug they're registered under is the whole of their public identity —
`/scream/doskop` is where their audio lives. Admin-only commands are gated by Discord's
`default_member_permissions`: the platform hides and rejects them server-side, so
there is no role check here to get wrong.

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

The registry is the only persistent state: `$XDG_STATE_HOME/discosnoop/registry.json`
(or `--registry <path>`, or systemd's `StateDirectory`). The slug is its primary key:

```json
{"version": 1, "users": {"doskop": {"discord_uid": "…", "session_id": "…"}}}
```

Either credential resolves to the same slug, so you can scream from Discord *or* from
your desk at the same URL. Both are optional and set independently.

## screamer — the local mic client

```sh
screamer gen-key                   # mint a key; give the ID to an admin, never the key
screamer print-id                  # the id of an existing key (reads SCREAMER_KEY)
screamer list-devices
SCREAMER_KEY=… screamer --server https://sl0p.foo
```

An admin runs `/scream-allow <id> <slug>` (or `PUT /api/users/<slug>`), and you're live. The
server resolves your key to a slug and tells you where you landed, so renaming a slug
never means reconfiguring the client.

screamer requests **48 kHz** and fails with a clear message rather than resampling —
`list-devices` says which devices can do it, and why the others can't. Mono inputs are
duplicated to stereo.

### Backends

On Linux screamer prefers **PulseAudio**, falling back to ALSA when no sound server is
running. `--backend` overrides it, on either side of the subcommand, and applies to
`list-devices` too — so what you see listed is what `--device` matches against.

PulseAudio is preferred because it names devices usefully, where ALSA enumerates its
plugin *definitions*:

```
$ screamer list-devices
[PulseAudio]
  USB Audio Analog Stereo (default) — 48kHz 2ch I16
  C920 PRO HD Webcam Analog Stereo — 48kHz 2ch I16

other backends: ALSA (--backend <name>)

$ screamer list-devices --backend ALSA
[ALSA]
  Discard all samples (playback) or generate zero samples (capture) — 48kHz 2ch I16
  Rate Converter Plugin Using Speex Resampler — unusable: …
```

It costs nothing: cpal's Pulse backend is pure Rust (native protocol over a socket), so
there's no libpulse to install and no extra `.so` at runtime. It covers PipeWire too, via
the pipewire-pulse server every modern desktop runs.

ALSA comes along whether or not it's used — cpal's Linux `alsa` dependency isn't
optional, which is also why screamer can't be a static musl binary.

## Embedding the player

The player is a library, not just a page. `/player.js` is an ES module with no DOM
assumptions, so any UI can drive it:

```html
<script type="module">
import { ScreamPlayer, isSupported } from "https://sl0p.foo/player.js";
// or "/audio/player.js", or "../player.js" — see `server` below

const player = new ScreamPlayer("doskop", {
  onState: (s) => console.log(s),   // connecting | live | following | ended
  onLevel: (peak) => meter(peak),   // 0..1, ~50 calls/second
  onError: (e) => console.error(e),
});

// Must be a user gesture: browsers refuse to start an AudioContext otherwise.
button.onclick = () => player.start();
</script>
```

| | |
|---|---|
| `new ScreamPlayer(slug, opts)` | `opts`: `server`, `jitterFrames`, `onState`, `onLevel`, `onError` |
| `player.start()` | begins playback; call from a user gesture |
| `player.stop()` | tears down the audio graph; terminal |
| `player.state` | current `State` |
| `isSupported()` | false when the browser has no WebCodecs |

`server` says where discosnoop is mounted, and accepts absolute (`https://sl0p.foo`) or
relative (`/audio/`, `../`) values — relative resolves against the module's own URL.

You rarely need it: the default is the directory `player.js` was served from, so a
**subpath mount works with no configuration**. Loading `/audio/player.js` finds the
socket at `/audio/ws/<slug>`, where a hardcoded origin would have looked for `/ws/<slug>`
and failed. The built-in page imports `../player.js` for the same reason.

To embed from a *different* origin, start the server with `--cors-origin`:

```sh
discosnoop run --cors-origin https://example.com     # repeat for several, or `*` for any
```

That sets CORS on the page and `player.js` — what an embedding site fetches — and on
nothing else. `/push` and `/api/*` carry a bearer key and are never exposed to a browser
from another origin. WebSockets don't use CORS at all, so `/ws/` needs no flag. Off by
default: same-origin only.

`following` means a newer broadcast claimed the slug — the player reconnects to it by
itself, and listeners don't need to reload.

The built-in page at `/scream/<slug>` uses exactly this API, so the embedding path is
the tested one rather than a second implementation that can rot.

## Keys and ids

An id is `hex(argon2id(key))`: one-way, so it is safe in a config file, an allow-list,
or a URL. You hand out the **id**; the key never leaves your machine.

Push keys and API keys live in separate salt domains, so one secret used for both
yields two unrelated ids.

**`--id-salt`** mixes a per-deployment extension into every derivation. It is *not* a
secret, but it **must match** everywhere: server, `gen-key`, `print-id`, and screamer.
Mismatch means every push is a 403 and every printed id is wrong — if that happens,
compare `print-id` against `GET /api/users`. Changing it invalidates every registered
id, which is also a deliberate revocation lever. Empty (the default) is the un-extended
derivation, so ids minted before you set one keep working.

## Management API

For an enrollment script: register users with no admin typing Discord commands.

```sh
discosnoop gen-key --api                     # then pass the id to --api-allow
discosnoop run --api-allow <id> …
```

`Authorization: Bearer <key>` on every request. **No `--api-allow` entries disables the
API entirely** — it never fails open.

| Route | Does |
|---|---|
| `GET /api/rooms` | List every **live** broadcast, with its listener count |
| `GET /api/users` | List every registration |
| `GET /api/users/{slug}` | One entry |
| `PUT /api/users/{slug}` | Upsert `{discord_uid?, session_id?}` |
| `DELETE /api/users/{slug}` | Remove it |

`PUT` **merges**: an absent field is left alone, an explicit `null` clears it. That is
what lets enrollment write `discord_uid` at signup and `session_id` later without either
call clobbering the other.

`GET /api/rooms` answers the other question — not who *may* scream, but who is:

```json
[{"slug":"doskop","listeners":3}]
```

A site that offers a listen button beside something else needs this before it mounts a
player. The alternative is opening a socket per candidate slug to see which ones 404 —
a connection each, and a race against a broadcast starting. One poll covers the whole
deployment.

A credential already registered to another slug returns **409** naming that slug, rather
than silently stealing it. (The Discord commands move it instead — a human admin can see
the result, a script can't.)

## Concurrency and the bot pool

Discord allows **one voice connection per bot user per guild**. So one account can
carry one broadcast per server — different servers are independent and always worked.

Several people screaming from the **same voice channel** share one account: one call,
one Opus encode, fanned out to one room per slug. Everyone gets their own URL, and the
pool is consumed per *voice channel* rather than per person.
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

## Platforms

| | Target | Notes |
|---|---|---|
| server | `x86_64-unknown-linux-musl` | fully static, no libc needed — runs on Alpine/distroless |
| screamer | `x86_64-unknown-linux-gnu` | needs `libasound.so.2` |
| screamer | macOS / Windows | builds natively; needs cmake + a C compiler |

libopus is **compiled in** (`opus2/bundled`), so nothing needs it installed.

**Why the server is musl and screamer isn't.** The server touches no audio hardware —
songbird only ever sees the network — so it links statically with nothing left to find
at runtime. screamer uses ALSA, and `libasound` **dlopens** its plugin modules
(`libasound_module_pcm_pipewire.so`, `_pulse.so`). A static binary can't dlopen them, so
a static screamer would see raw `hw:` devices only and miss the default device every
desktop actually routes through. Dynamic glibc is the working configuration, not a
compromise.

On musl the server swaps in mimalloc: musl's allocator serializes multithreaded
allocation on one lock, which a 50 Hz encode loop with per-listener buffers feels. glibc,
macOS and dev builds keep the system allocator untouched.

## Build

```sh
cd server/player && npm ci && npm run build && cd ../..   # optional; a prebuilt dist is committed
cargo build --workspace --release

# release artifacts
cross build --profile dist -p discosnoop --target x86_64-unknown-linux-musl   # static server
cargo build --profile dist -p screamer                                        # glibc client
```

`cross` is needed for musl only because libopus and ring want a musl C toolchain; its
container carries one.

`build.rs` compiles `server/player/player.ts` when a local toolchain is present, and otherwise
bakes the committed `player/dist/player.js`, so a release build needs no Node.

## Run

```sh
DISCORD_TOKENS=… cargo run -p discosnoop
DISCORD_TOKENS=… GUILD_ID=… cargo run -p discosnoop      # dev: instant slash commands
cargo run -p discosnoop -- test-tone doskop              # no Discord: a 440 Hz tone
cargo run -p discosnoop -- --help
```

`GUILD_ID` registers commands to a single guild, which is instant. Global registration
(no `GUILD_ID`) can take up to an hour to appear — the production unit unsets it.

## Test

```sh
cargo test --workspace            # ids, registry, rooms, takeover, API, push caps
cd server/player && npm test      # jitter buffer
```

## Deploy

See `deploy/`. `discosnoop.service` is a hardened `DynamicUser` unit with
`StateDirectory=discosnoop`; `nginx.conf` proxies `/scream/`, `/ws/`, `/push` and
`/api/`, leaving the rest of the host alone.

The built-in page is audio and nothing else. A site that wants to show something beside
it — a terminal stream, chat, whatever — composes that in its own template; discosnoop
doesn't assume a neighbour exists. ([sl0p.foo](https://sl0p.foo) does exactly this, but
that's the site's business, not this service's.)

## License

MIT — see [LICENSE](LICENSE).
