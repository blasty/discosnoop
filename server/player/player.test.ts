// Jitter buffer logic, no AudioContext needed. Run with `node --test` — Node strips
// the TypeScript types on import.
import { test } from "node:test";
import assert from "node:assert/strict";
import { Jitter, wsUrl } from "./player.ts";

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
