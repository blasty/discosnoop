// Jitter buffer logic, no AudioContext needed. Run with `node --test` — Node strips
// the TypeScript types on import.
import { test } from "node:test";
import assert from "node:assert/strict";
import { Jitter } from "./player.ts";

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
