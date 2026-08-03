// The listener side of a scream: WebSocket -> AudioDecoder -> AudioWorklet.
//
// Discord voice is already Opus 48 kHz stereo in 20 ms frames, and WebCodecs decodes
// exactly that, so nothing here transcodes. The only real work is absorbing network
// jitter without ever stalling the audio graph.

/** 20 ms frames held before playback starts. 10 = 200 ms. Lower until it crackles. */
const JITTER_FRAMES = 10;
/** Opus frame duration in microseconds — the decoder needs monotonic timestamps. */
const FRAME_US = 20_000;
/** Close code the server sends when a newer /scream claimed this slug. */
const CLOSE_REPLACED = 4000;
/** Pause before following a takeover, so the new call has finished connecting. */
const RETRY_MS = 400;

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

function ui() {
  return {
    button: document.getElementById("unmute") as HTMLButtonElement,
    status: document.getElementById("status") as HTMLElement,
    level: document.getElementById("level") as HTMLElement,
  };
}

function main(): void {
  const { button, status, level } = ui();
  const slug = location.pathname.split("/")[2];

  if (!("AudioDecoder" in window)) {
    button.disabled = true;
    status.textContent = "your browser can't scream (no WebCodecs)";
    return;
  }

  button.addEventListener("click", async () => {
    button.disabled = true;
    status.textContent = "buffering…";

    // Autoplay policy: the AudioContext must be created from the click.
    const ctx = new AudioContext({ sampleRate: 48000 });
    const url = URL.createObjectURL(new Blob([WORKLET_SRC], { type: "text/javascript" }));
    await ctx.audioWorklet.addModule(url);
    URL.revokeObjectURL(url);

    const node = new AudioWorkletNode(ctx, "sink", {
      outputChannelCount: [2],
      processorOptions: { target: JITTER_FRAMES },
    });
    node.connect(ctx.destination);

    const decoder = new AudioDecoder({
      output: (data: AudioData) => {
        const n = data.numberOfFrames;
        const chans = [new Float32Array(n), new Float32Array(n)];
        for (let c = 0; c < 2; c++) {
          data.copyTo(chans[c], { planeIndex: c, format: "f32-planar" });
        }
        data.close();

        // Peak before transferring — the buffers are detached afterwards.
        let peak = 0;
        for (const s of chans[0]) if (Math.abs(s) > peak) peak = Math.abs(s);
        level.style.width = `${Math.min(100, peak * 140)}%`;

        node.port.postMessage(chans, [chans[0].buffer, chans[1].buffer]);
      },
      error: (e: Error) => {
        status.textContent = `decode failed: ${e.message}`;
      },
    });
    decoder.configure({ codec: "opus", sampleRate: 48000, numberOfChannels: 2 });

    const proto = location.protocol === "https:" ? "wss:" : "ws:";
    let ts = 0;

    const connect = () => {
      const ws = new WebSocket(`${proto}//${location.host}/ws/${slug}`);
      ws.binaryType = "arraybuffer";

      ws.onopen = () => {
        delete document.body.dataset.dead;
        status.textContent = "live";
      };
      ws.onmessage = (e) => {
        // Every Opus frame is independently decodable, so they're all key frames.
        decoder.decode(
          new EncodedAudioChunk({ type: "key", timestamp: ts, data: e.data as ArrayBuffer }),
        );
        ts += FRAME_US;
      };
      ws.onclose = (e) => {
        level.style.width = "0";
        // 4000 = a newer /scream took this slug. The slug doesn't move, and the room
        // map already points at the new broadcast before the old one is torn down —
        // so reconnecting follows it. This is the one close worth retrying; if the
        // room is really gone the retry fails to open and lands in the branch below.
        if (e.code === CLOSE_REPLACED) {
          status.textContent = "following the new broadcast…";
          setTimeout(connect, RETRY_MS);
          return;
        }
        document.body.dataset.dead = "1";
        status.textContent = "broadcast ended";
        void ctx.close();
      };
    };
    connect();
  });
}

// The tests import this module; only wire up the DOM in a browser.
if (typeof document !== "undefined") main();
