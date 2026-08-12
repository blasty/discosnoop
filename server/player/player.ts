// The listener side of a scream: WebSocket -> AudioDecoder -> AudioWorklet.
//
// Discord voice and screamer both send Opus 48 kHz stereo in 20 ms frames, and WebCodecs
// decodes exactly that, so nothing here transcodes. The only real work is absorbing
// network jitter without ever stalling the audio graph.
//
// This is a LIBRARY, not a page. It touches no DOM and reads no globals, so any UI can
// drive it — the built-in page at /scream/<slug> is just one consumer, and deliberately
// a small one, so the public API stays the tested path:
//
//   import { ScreamPlayer } from "/player.js";
//
//   const player = new ScreamPlayer("doskop", {
//     onState: (s) => console.log(s),       // connecting | live | following | ended
//     onLevel: (peak) => meter(peak),       // 0..1, per decoded frame
//   });
//   button.onclick = () => player.start();  // must be a user gesture (autoplay policy)

/** 20 ms frames held before playback starts. 10 = 200 ms. Lower until it crackles. */
const JITTER_FRAMES = 10;
/** Opus frame duration in microseconds — the decoder needs monotonic timestamps. */
const FRAME_US = 20_000;
/** Close code the server sends when a newer broadcast claimed this slug. */
const CLOSE_REPLACED = 4000;
/** Pause before following a takeover, so the new producer has finished connecting. */
const RETRY_MS = 400;
/** Ceiling for the reconnect backoff — a dropped producer is worth retrying often. */
const RETRY_MAX_MS = 4_000;
/** How long to keep chasing a broadcast that went away before calling it ended. */
const RETRY_WINDOW_MS = 90_000;

/**
 * Pause before reconnect attempt `n` (0-based): 400, 800, 1600, 3200, 4000…
 *
 * Exponential, because the two reasons a broadcast drops want opposite things: a
 * blip in the operator's uplink is back in under a second and wants an immediate
 * retry, while a room that is really gone answers the upgrade with a 404 that
 * fails instantly — and retrying *that* at 400 ms for the whole window is a
 * connection storm. Exported because it is pure, and off-by-one here is invisible
 * until it is a thundering herd.
 */
export function retryDelay(attempt: number): number {
  return Math.min(RETRY_MS * 2 ** Math.max(0, attempt), RETRY_MAX_MS);
}

export type State =
  /** Socket opening, or buffering before audio starts — also a reconnect after a drop. */
  | "connecting"
  /** Frames arriving. */
  | "live"
  /** Taken over by a newer broadcast on the same slug; reconnecting to it. */
  | "following"
  /** Broadcast finished, or `stop()` was called. Terminal. */
  | "ended";

export interface ScreamOptions {
  /**
   * Where discosnoop is mounted. Absolute (`https://sl0p.foo`) or relative
   * (`/audio/`, `../`) — relative resolves against this module's own URL.
   *
   * The default needs no configuration even behind a subpath: the module knows where it
   * was served from, so loading `/audio/player.js` finds the socket at `/audio/ws/…`.
   */
  server?: string;
  /** 20 ms frames buffered before playback starts. Default 10 (200 ms). */
  jitterFrames?: number;
  /**
   * How long to keep reconnecting after the broadcast drops, in ms. Default 90 000.
   * 0 gives up on the first drop (the pre-reconnect behaviour).
   */
  retryWindowMs?: number;
  onState?: (state: State) => void;
  /** Peak amplitude of the frame just decoded, 0..1. Roughly 50 calls/second. */
  onLevel?: (peak: number) => void;
  onError?: (error: Error) => void;
}

/** False when the browser has no WebCodecs, in which case nothing here will work. */
export function isSupported(): boolean {
  return typeof AudioDecoder !== "undefined";
}

/**
 * The jitter buffer, living inside the audio worklet.
 *
 * Buffering is entirely self-contained: it starts playing once `target` frames are
 * queued and pauses when it runs dry, so the main thread just pushes and never has to
 * coordinate. An underrun outputs silence and refills — it must never throw or stall,
 * because a stalled `process()` kills the whole graph, not just this stream.
 *
 * Exported (and stringified into the worklet below) so the drain logic is testable
 * without an AudioContext.
 */
export class Jitter {
  q: Float32Array[][] = [];
  off = 0;
  playing = false;
  target: number;

  // A plain field, not a `public target` parameter property: Node's strip-only
  // type removal (which runs player.test.ts directly) rejects those.
  constructor(target: number) {
    this.target = target;
  }

  push(frame: Float32Array[]): void {
    this.q.push(frame);
  }

  /** Fill `out` (one Float32Array per channel); returns samples actually written. */
  pull(out: Float32Array[], n: number): number {
    if (!this.playing && this.q.length >= this.target) this.playing = true;
    if (!this.playing) return 0;

    let i = 0;
    while (i < n && this.q.length > 0) {
      const frame = this.q[0];
      const take = Math.min(n - i, frame[0].length - this.off);
      for (let c = 0; c < out.length; c++) {
        out[c].set(frame[c].subarray(this.off, this.off + take), i);
      }
      i += take;
      this.off += take;
      if (this.off >= frame[0].length) {
        this.q.shift();
        this.off = 0;
      }
    }
    // Ran dry: re-buffer before playing again, rather than stuttering frame by frame.
    if (this.q.length === 0) this.playing = false;
    return i;
  }
}

const WORKLET_SRC = `
${Jitter.toString()}
class Sink extends AudioWorkletProcessor {
  constructor(opts) {
    super();
    this.j = new Jitter(opts.processorOptions.target);
    this.port.onmessage = (e) => this.j.push(e.data);
  }
  process(_inputs, outputs) {
    const out = outputs[0];
    this.j.pull(out, out[0].length);
    return true;
  }
}
registerProcessor("sink", Sink);
`;

/**
 * Resolve the WebSocket URL for a slug.
 *
 * `server` may be absolute or relative, and defaults to the directory this module was
 * served from — so discosnoop mounted at `/audio/` works with no configuration, which
 * a hardcoded `location.origin + "/ws/"` could never do.
 *
 * A trailing slash is forced first: without it `new URL()` treats the last segment as a
 * file and drops it, turning `/audio` into `/ws/x` instead of `/audio/ws/x`.
 *
 * Exported for tests — it is pure, and every part of it is a thing that silently
 * resolves to the wrong host or path when wrong.
 */
export function wsUrl(server: string | undefined, moduleUrl: string, slug: string): string {
  const raw = server ?? ".";
  const base = new URL(raw.endsWith("/") ? raw : `${raw}/`, moduleUrl);
  const url = new URL(`ws/${slug}`, base);
  url.protocol = url.protocol === "https:" ? "wss:" : "ws:";
  return url.href;
}

/** Plays one slug's broadcast. Create it whenever; `start()` needs a user gesture. */
export class ScreamPlayer {
  readonly slug: string;
  private opts: ScreamOptions;
  private ctx?: AudioContext;
  private ws?: WebSocket;
  private decoder?: AudioDecoder;
  private node?: AudioWorkletNode;
  private ts = 0;
  private _state: State = "ended";
  private timer?: ReturnType<typeof setTimeout>;
  /** Consecutive failed connects, for the backoff. Reset by a socket that opens. */
  private attempt = 0;
  /** When to give up on a dropped broadcast; 0 while connected. */
  private deadline = 0;

  constructor(slug: string, opts: ScreamOptions = {}) {
    this.slug = slug;
    this.opts = opts;
  }

  get state(): State {
    return this._state;
  }

  private setState(s: State): void {
    if (s === this._state) return;
    this._state = s;
    this.opts.onState?.(s);
  }

  /**
   * Start playing. Must be called from a user gesture — browsers refuse to start an
   * AudioContext otherwise, which is also why this isn't done in the constructor.
   */
  async start(): Promise<void> {
    if (this.ctx) return;
    this.attempt = 0;
    this.deadline = 0;
    if (!isSupported()) throw new Error("this browser has no WebCodecs AudioDecoder");
    this.setState("connecting");

    const ctx = new AudioContext({ sampleRate: 48000 });
    this.ctx = ctx;
    const url = URL.createObjectURL(new Blob([WORKLET_SRC], { type: "text/javascript" }));
    await ctx.audioWorklet.addModule(url);
    URL.revokeObjectURL(url);

    this.node = new AudioWorkletNode(ctx, "sink", {
      outputChannelCount: [2],
      processorOptions: { target: this.opts.jitterFrames ?? JITTER_FRAMES },
    });
    this.node.connect(ctx.destination);

    this.decoder = new AudioDecoder({
      output: (data) => this.onFrame(data),
      error: (e) => this.fail(e),
    });
    this.decoder.configure({ codec: "opus", sampleRate: 48000, numberOfChannels: 2 });

    this.connect();
  }

  /** Stop and release the audio graph. Terminal — make a new player to listen again. */
  stop(): void {
    clearTimeout(this.timer);
    this.timer = undefined;
    this.attempt = 0;
    this.deadline = 0;
    this.ws?.close();
    this.ws = undefined;
    void this.ctx?.close();
    this.ctx = undefined;
    this.decoder = undefined;
    this.node = undefined;
    this.setState("ended");
  }

  private fail(e: Error): void {
    this.opts.onError?.(e);
  }

  private onFrame(data: AudioData): void {
    const n = data.numberOfFrames;
    const chans = [new Float32Array(n), new Float32Array(n)];
    for (let c = 0; c < 2; c++) {
      data.copyTo(chans[c], { planeIndex: c, format: "f32-planar" });
    }
    data.close();

    if (this.opts.onLevel) {
      // Peak before transferring — the buffers are detached afterwards.
      let peak = 0;
      for (const s of chans[0]) if (Math.abs(s) > peak) peak = Math.abs(s);
      this.opts.onLevel(peak);
    }
    this.node?.port.postMessage(chans, [chans[0].buffer, chans[1].buffer]);
  }

  private wsUrl(): string {
    return wsUrl(this.opts.server, import.meta.url, this.slug);
  }

  private connect(): void {
    const ws = new WebSocket(this.wsUrl());
    this.ws = ws;
    ws.binaryType = "arraybuffer";

    ws.onopen = () => {
      this.attempt = 0;
      this.deadline = 0;
      // A context can be suspended out from under us (tab hidden on mobile, an OS
      // audio interruption). Resuming an EXISTING context needs no user gesture,
      // unlike constructing one — which is the whole reason a drop keeps the graph.
      if (this.ctx?.state === "suspended") void this.ctx.resume();
      this.setState("live");
    };
    ws.onmessage = (e) => {
      // Every Opus frame is independently decodable, so they're all key frames.
      this.decoder?.decode(
        new EncodedAudioChunk({ type: "key", timestamp: this.ts, data: e.data as ArrayBuffer }),
      );
      this.ts += FRAME_US;
    };
    ws.onclose = (e) => {
      if (this.ws !== ws) return; // superseded by stop() or a reconnect
      // 4000 = a newer broadcast took this slug. The slug doesn't move, and the room map
      // already points at the new producer before the old one is torn down — so
      // reconnecting follows it. This is the one close worth retrying; if the room is
      // really gone the retry fails to open and lands in the branch below.
      if (e.code === CLOSE_REPLACED) {
        this.setState("following");
        this.schedule(RETRY_MS);
        return;
      }
      // Any other close is the broadcast going away: the producer's uplink blipped,
      // the server restarted, the operator's voice client reconnected. All of those
      // come back on the same slug within seconds, so this is a reconnect, not an end.
      this.reconnect();
    };
  }

  /**
   * Rebuild the socket, keeping the audio graph.
   *
   * Tearing down and re-creating the player instead (which is what stopping here
   * forces a UI to do) means a new AudioContext, and a new context may only start
   * from a user gesture — so a two-second network blip cost the listener a click,
   * every time. The context, worklet and decoder outlive the socket precisely so
   * that the gesture the listener already made keeps counting.
   */
  private reconnect(): void {
    if (!this.ctx) return; // stop() already tore it down
    const chase = this.opts.retryWindowMs ?? RETRY_WINDOW_MS;
    const now = Date.now();
    // Once per outage, not once per attempt: a deadline pushed forward by each
    // failed retry is not a deadline. A socket that actually opens clears it, so a
    // room that genuinely came back gets a full window the next time it drops.
    if (!this.deadline) this.deadline = now + chase;
    if (now >= this.deadline) {
      this.stop();
      return;
    }
    this.setState("connecting");
    this.schedule(retryDelay(this.attempt++));
  }

  private schedule(ms: number): void {
    clearTimeout(this.timer);
    this.timer = setTimeout(() => {
      // stop() clears the context, and is the only thing that may cancel a retry.
      if (this.ctx) this.connect();
    }, ms);
  }
}

/** The slug from a `/scream/<slug>` URL, for pages served by discosnoop itself. */
export function slugFromLocation(): string {
  return location.pathname.split("/")[2] ?? "";
}
