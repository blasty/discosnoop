const JITTER_FRAMES = 10;
const FRAME_US = 20_000;
const CLOSE_REPLACED = 4000;
const RETRY_MS = 400;
const RETRY_MAX_MS = 4_000;
const RETRY_WINDOW_MS = 90_000;
export function retryDelay(attempt) {
    return Math.min(RETRY_MS * 2 ** Math.max(0, attempt), RETRY_MAX_MS);
}
export function isSupported() {
    return typeof AudioDecoder !== "undefined";
}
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
export function wsUrl(server, moduleUrl, slug) {
    const raw = server ?? ".";
    const base = new URL(raw.endsWith("/") ? raw : `${raw}/`, moduleUrl);
    const url = new URL(`ws/${slug}`, base);
    url.protocol = url.protocol === "https:" ? "wss:" : "ws:";
    return url.href;
}
export class ScreamPlayer {
    slug;
    opts;
    ctx;
    ws;
    decoder;
    node;
    ts = 0;
    _state = "ended";
    timer;
    attempt = 0;
    deadline = 0;
    constructor(slug, opts = {}) {
        this.slug = slug;
        this.opts = opts;
    }
    get state() {
        return this._state;
    }
    setState(s) {
        if (s === this._state)
            return;
        this._state = s;
        this.opts.onState?.(s);
    }
    async start() {
        if (this.ctx)
            return;
        this.attempt = 0;
        this.deadline = 0;
        if (!isSupported())
            throw new Error("this browser has no WebCodecs AudioDecoder");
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
    stop() {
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
    fail(e) {
        this.opts.onError?.(e);
    }
    onFrame(data) {
        const n = data.numberOfFrames;
        const chans = [new Float32Array(n), new Float32Array(n)];
        for (let c = 0; c < 2; c++) {
            data.copyTo(chans[c], { planeIndex: c, format: "f32-planar" });
        }
        data.close();
        if (this.opts.onLevel) {
            let peak = 0;
            for (const s of chans[0])
                if (Math.abs(s) > peak)
                    peak = Math.abs(s);
            this.opts.onLevel(peak);
        }
        this.node?.port.postMessage(chans, [chans[0].buffer, chans[1].buffer]);
    }
    wsUrl() {
        return wsUrl(this.opts.server, import.meta.url, this.slug);
    }
    connect() {
        const ws = new WebSocket(this.wsUrl());
        this.ws = ws;
        ws.binaryType = "arraybuffer";
        ws.onopen = () => {
            this.attempt = 0;
            this.deadline = 0;
            if (this.ctx?.state === "suspended")
                void this.ctx.resume();
            this.setState("live");
        };
        ws.onmessage = (e) => {
            this.decoder?.decode(new EncodedAudioChunk({ type: "key", timestamp: this.ts, data: e.data }));
            this.ts += FRAME_US;
        };
        ws.onclose = (e) => {
            if (this.ws !== ws)
                return;
            if (e.code === CLOSE_REPLACED) {
                this.setState("following");
                this.schedule(RETRY_MS);
                return;
            }
            this.reconnect();
        };
    }
    reconnect() {
        if (!this.ctx)
            return;
        const chase = this.opts.retryWindowMs ?? RETRY_WINDOW_MS;
        const now = Date.now();
        if (!this.deadline)
            this.deadline = now + chase;
        if (now >= this.deadline) {
            this.stop();
            return;
        }
        this.setState("connecting");
        this.schedule(retryDelay(this.attempt++));
    }
    schedule(ms) {
        clearTimeout(this.timer);
        this.timer = setTimeout(() => {
            if (this.ctx)
                this.connect();
        }, ms);
    }
}
export function slugFromLocation() {
    return location.pathname.split("/")[2] ?? "";
}
