// Jitter buffer logic, no AudioContext needed. Run with `node --test` — Node strips
// the TypeScript types on import.
import { test, mock } from "node:test";
import assert from "node:assert/strict";
import { Jitter, ScreamPlayer, retryDelay, wsUrl } from "./player.ts";

test("wsUrl defaults to the directory the module was served from", () => {
  // A subpath mount must work with no configuration — the module knows where it lives.
  assert.equal(
    wsUrl(undefined, "https://sl0p.foo/player.js", "doskop"),
    "wss://sl0p.foo/ws/doskop",
  );
  assert.equal(
    wsUrl(undefined, "https://sl0p.foo/audio/player.js", "doskop"),
    "wss://sl0p.foo/audio/ws/doskop",
  );
  // http stays ws, so a local server works without TLS.
  assert.equal(
    wsUrl(undefined, "http://127.0.0.1:8081/player.js", "doskop"),
    "ws://127.0.0.1:8081/ws/doskop",
  );
});

test("wsUrl accepts relative and absolute servers", () => {
  const mod = "https://example.com/page/player.js";

  // Relative resolves against the module, with or without a trailing slash. Without the
  // slash fix, "/audio" would drop its last segment and yield /ws/doskop.
  assert.equal(wsUrl("/audio", mod, "doskop"), "wss://example.com/audio/ws/doskop");
  assert.equal(wsUrl("/audio/", mod, "doskop"), "wss://example.com/audio/ws/doskop");
  assert.equal(wsUrl("..", mod, "doskop"), "wss://example.com/ws/doskop");

  // Absolute wins outright, for embedding from another origin.
  assert.equal(wsUrl("https://sl0p.foo", mod, "doskop"), "wss://sl0p.foo/ws/doskop");
  assert.equal(
    wsUrl("http://localhost:8081", mod, "doskop"),
    "ws://localhost:8081/ws/doskop",
  );
});

const frame = (v: number, n = 960) => [
  new Float32Array(n).fill(v),
  new Float32Array(n).fill(v),
];
const out = (n: number) => [new Float32Array(n), new Float32Array(n)];

test("stays silent until the buffer reaches its target", () => {
  const j = new Jitter(3);
  j.push(frame(0.5));
  j.push(frame(0.5));

  const o = out(128);
  assert.equal(j.pull(o, 128), 0, "must not start early");
  assert.equal(o[0][0], 0);

  j.push(frame(0.5));
  assert.equal(j.pull(o, 128), 128, "third frame reaches target, playback starts");
  assert.equal(o[0][0], 0.5);
});

test("drains across frame boundaries without gaps", () => {
  const j = new Jitter(1);
  j.push(frame(0.25, 100));
  j.push(frame(0.75, 100));

  const o = out(200);
  assert.equal(j.pull(o, 200), 200);
  assert.equal(o[0][99], 0.25);
  assert.equal(o[0][100], 0.75, "second frame must follow immediately");
  assert.equal(o[1][100], 0.75, "both channels advance together");
});

test("underrun yields silence and re-buffers instead of stalling", () => {
  const j = new Jitter(2);
  j.push(frame(1, 64));
  j.push(frame(1, 64));

  const o = out(256);
  const written = j.pull(o, 256);
  assert.equal(written, 128, "only what was queued");
  assert.equal(o[0][200], 0, "the rest stays silent, no throw");
  assert.equal(j.playing, false, "ran dry, so re-buffer before resuming");

  // A single new frame must not restart playback — the target applies again.
  j.push(frame(1, 64));
  assert.equal(j.pull(out(64), 64), 0);
  j.push(frame(1, 64));
  assert.equal(j.pull(out(64), 64), 64, "target met again, resumes");
});

test("partial reads keep their place in the current frame", () => {
  const j = new Jitter(1);
  j.push(frame(0.5, 100));

  const o = out(30);
  assert.equal(j.pull(o, 30), 30);
  assert.equal(j.off, 30, "offset advances within the frame");
  assert.equal(j.pull(o, 30), 30);
  assert.equal(j.off, 60);
});

test("reconnect backoff climbs and then holds", () => {
  // A 404'd upgrade (room really gone) fails instantly, so the first attempts must
  // not be free, and the last ones must not drift into minutes.
  assert.equal(retryDelay(0), 400);
  assert.equal(retryDelay(1), 800);
  assert.equal(retryDelay(2), 1600);
  assert.equal(retryDelay(3), 3200);
  assert.equal(retryDelay(4), 4000, "capped");
  assert.equal(retryDelay(99), 4000, "still capped, not Infinity");
});

/* ── the drop/resume path ─────────────────────────────────────────────────────
 *
 * Fakes for the four browser objects `start()` touches. They exist to answer one
 * question a unit test can answer and a browser cannot cheaply: does a dropped
 * socket rebuild the AudioContext? Constructing a context requires a user gesture,
 * so if it ever does, every network blip costs the listener a click. */
function installFakes() {
  const sockets: FakeSocket[] = [];
  const contexts: FakeContext[] = [];

  class FakeSocket {
    url: string;
    binaryType = "blob";
    onopen: (() => void) | undefined;
    onmessage: ((e: unknown) => void) | undefined;
    onclose: ((e: { code: number }) => void) | undefined;
    closed = false;
    constructor(url: string) {
      this.url = url;
      sockets.push(this);
    }
    close() {
      this.closed = true;
    }
    /** What the server does when the producer goes away: code 1000, "ended". */
    drop(code = 1000) {
      this.closed = true;
      this.onclose?.({ code });
    }
  }

  class FakeContext {
    sampleRate: number;
    state = "running";
    destination = {};
    audioWorklet = { addModule: async () => {} };
    closed = false;
    constructor(opts: { sampleRate: number }) {
      this.sampleRate = opts.sampleRate;
      contexts.push(this);
    }
    async close() {
      this.closed = true;
      this.state = "closed";
    }
    async resume() {
      this.state = "running";
    }
  }

  const g = globalThis as Record<string, unknown>;
  const keys = ["WebSocket", "AudioContext", "AudioWorkletNode", "AudioDecoder", "EncodedAudioChunk"];
  const saved = keys.map((k) => [k, g[k]] as const);
  const savedUrl = { create: URL.createObjectURL, revoke: URL.revokeObjectURL };

  g.WebSocket = FakeSocket;
  g.AudioContext = FakeContext;
  g.AudioWorkletNode = class {
    port = { postMessage() {} };
    connect() {}
  };
  g.AudioDecoder = class {
    configure() {}
    decode() {}
  };
  g.EncodedAudioChunk = class {};
  URL.createObjectURL = (() => "blob:worklet") as typeof URL.createObjectURL;
  URL.revokeObjectURL = (() => {}) as typeof URL.revokeObjectURL;

  return {
    sockets,
    contexts,
    restore() {
      for (const [k, v] of saved) {
        if (v === undefined) delete g[k];
        else g[k] = v;
      }
      URL.createObjectURL = savedUrl.create;
      URL.revokeObjectURL = savedUrl.revoke;
    },
  };
}

const player = (opts = {}) =>
  new ScreamPlayer("doskop", { server: "http://localhost:8081", ...opts });

test("a drop reconnects on the SAME audio graph", async (t) => {
  const fake = installFakes();
  t.mock.timers.enable({ apis: ["setTimeout", "Date"] });
  t.after(() => fake.restore());

  const states: string[] = [];
  const p = player({ onState: (s: string) => states.push(s) });
  await p.start();
  fake.sockets[0].onopen!();
  assert.equal(p.state, "live");

  // The operator's uplink blips: the server closes with 1000 "ended".
  fake.sockets[0].drop();
  assert.equal(p.state, "connecting", "a drop is not the end, it is a reconnect");

  t.mock.timers.tick(400);
  assert.equal(fake.sockets.length, 2, "reconnected after the first backoff");
  assert.equal(
    fake.contexts.length,
    1,
    "no second AudioContext — a new one may only start from a user gesture, " +
      "so rebuilding it is what forced the listener to click again",
  );
  assert.equal(fake.contexts[0].closed, false, "the graph was never torn down");

  fake.sockets[1].onopen!();
  assert.equal(p.state, "live", "audio is back with no interaction at all");
  assert.deepEqual(states, ["connecting", "live", "connecting", "live"]);
  p.stop();
});

test("backoff climbs while the room stays gone, and gives up at the window", async (t) => {
  const fake = installFakes();
  t.mock.timers.enable({ apis: ["setTimeout", "Date"] });
  t.after(() => fake.restore());

  const p = player({ retryWindowMs: 5_000 });
  await p.start();
  fake.sockets[0].onopen!();

  // The room is gone, so every attempt fails immediately (a 404'd upgrade).
  fake.sockets[0].drop();
  t.mock.timers.tick(399);
  assert.equal(fake.sockets.length, 1, "not before the backoff elapses");
  t.mock.timers.tick(1);
  assert.equal(fake.sockets.length, 2);

  fake.sockets[1].drop(1006);
  t.mock.timers.tick(799);
  assert.equal(fake.sockets.length, 2, "second wait is longer than the first");
  t.mock.timers.tick(1);
  assert.equal(fake.sockets.length, 3);

  // Past the window: stop chasing, and say so, rather than retrying forever in a
  // tab nobody is looking at.
  t.mock.timers.tick(5_000);
  fake.sockets[2].drop(1006);
  assert.equal(p.state, "ended");
  assert.equal(fake.contexts[0].closed, true, "and the graph is released");
  t.mock.timers.tick(10_000);
  assert.equal(fake.sockets.length, 3, "no retry outlives the player");
});

test("stop() cancels a pending reconnect", async (t) => {
  const fake = installFakes();
  t.mock.timers.enable({ apis: ["setTimeout", "Date"] });
  t.after(() => fake.restore());

  const p = player();
  await p.start();
  fake.sockets[0].onopen!();
  fake.sockets[0].drop();

  p.stop();
  t.mock.timers.tick(60_000);
  assert.equal(fake.sockets.length, 1, "a stopped player must not come back to life");
  assert.equal(p.state, "ended");
});

test("a takeover is followed without the backoff", async (t) => {
  const fake = installFakes();
  t.mock.timers.enable({ apis: ["setTimeout", "Date"] });
  t.after(() => fake.restore());

  const p = player();
  await p.start();
  fake.sockets[0].onopen!();
  fake.sockets[0].drop(4000);
  assert.equal(p.state, "following", "distinguishable from a drop, for the UI");
  t.mock.timers.tick(400);
  assert.equal(fake.sockets.length, 2);
  p.stop();
});
