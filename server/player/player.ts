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

export type State =
  /** Socket opening, or buffering before audio starts. */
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

    ws.onopen = () => this.setState("live");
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
        setTimeout(() => {
          if (this.ws === ws) this.connect();
        }, RETRY_MS);
        return;
      }
      this.stop();
    };
  }
}

/** The slug from a `/scream/<slug>` URL, for pages served by discosnoop itself. */
export function slugFromLocation(): string {
  return location.pathname.split("/")[2] ?? "";
}
