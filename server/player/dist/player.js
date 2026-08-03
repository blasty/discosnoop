const JITTER_FRAMES = 10;
const FRAME_US = 20_000;
const CLOSE_REPLACED = 4000;
const RETRY_MS = 400;
export class Jitter {
    q = [];
    off = 0;
    playing = false;
    target;
    constructor(target) {
        this.target = target;
    }
    push(frame) {
        this.q.push(frame);
    }
    pull(out, n) {
        if (!this.playing && this.q.length >= this.target)
            this.playing = true;
        if (!this.playing)
            return 0;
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
        if (this.q.length === 0)
            this.playing = false;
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
        button: document.getElementById("unmute"),
        status: document.getElementById("status"),
        level: document.getElementById("level"),
    };
}
function main() {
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
            output: (data) => {
                const n = data.numberOfFrames;
                const chans = [new Float32Array(n), new Float32Array(n)];
                for (let c = 0; c < 2; c++) {
                    data.copyTo(chans[c], { planeIndex: c, format: "f32-planar" });
                }
                data.close();
                let peak = 0;
                for (const s of chans[0])
                    if (Math.abs(s) > peak)
                        peak = Math.abs(s);
                level.style.width = `${Math.min(100, peak * 140)}%`;
                node.port.postMessage(chans, [chans[0].buffer, chans[1].buffer]);
            },
            error: (e) => {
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
                decoder.decode(new EncodedAudioChunk({ type: "key", timestamp: ts, data: e.data }));
                ts += FRAME_US;
            };
            ws.onclose = (e) => {
                level.style.width = "0";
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
if (typeof document !== "undefined")
    main();
