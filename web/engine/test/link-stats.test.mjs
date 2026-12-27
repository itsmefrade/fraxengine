// SPDX-License-Identifier: LGPL-3.0-only
// The link summary and the start forecast, on upstream AetherEngine's own test vectors (its LinkStats and StartForecast suites).
import test from 'node:test';
import assert from 'node:assert/strict';
import { linkSummary, linkText, forecastWait, forecastRate, blendRate } from '../link-stats.mjs';

const s = (mbps, seconds = 0.5, opens = false) => ({ seconds, bytes: Math.trunc((mbps * 1e6 / 8) * seconds), opensRun: opens });
const near = (a, b, e = 0.01) => assert.ok(Math.abs(a - b) <= e, `${a} vs ${b}`);

test('the ramp is left out and the dips are not', () => {
  const r = linkSummary([s(5, 0.5, true), s(15), s(30), s(40), s(40), s(20), s(40), s(40)]);
  assert.equal(r.ramp, 2); assert.equal(r.runs, 1); assert.equal(r.measured, 2);
  near(r.median, 40); near(r.p25, 20); near(r.flowing, 35);
  near(r.opening, (5 + 15 + 30 + 40 + 40 + 20 + 40 + 40) / 8);
});

test('each run has its own ramp', () => {
  const r = linkSummary([s(10, 0.5, true), s(40), s(40), s(12, 0.5, true), s(38), s(40)]);
  assert.equal(r.runs, 2); assert.equal(r.ramp, 1); near(r.median, 40);
});

test('the dense range ignores strays', () => {
  const r = linkSummary([s(40, 0.5, true), s(41), s(39), s(40), s(40), s(3), s(90), s(40), s(41)]);
  assert.ok(Math.abs(r.dense - 40) <= 1);
});

test('nothing past the ramp says nothing', () => {
  const r = linkSummary([s(5, 0.5, true)]);
  assert.equal(r.median, null); assert.equal(r.measured, 0);
  assert.match(linkText(r), /median=- /);
});

const segs = (mb, held = new Set()) => mb.map((m, i) => ({ bytes: m * 1e6, seconds: 4, held: held.has(i) }));

test('a link twice the film rate waits for the first segment only', () => {
  const r = forecastWait(segs(Array(15).fill(10)), 40e6, 0);
  near(r.first, 2, 0.001); near(r.wait, 2, 0.001);
});

test('a heavy scene ahead on a link near the rate makes the wait longer than the first segment', () => {
  const r = forecastWait(segs([10, 10, 10, 10, 10, 20, 20, 20, 20, 10, 10, 10, 10, 10, 10]), 22e6, 0.2);
  assert.ok(r.wait > r.first + 3);
});

test('held segments cost nothing, and the request past them pays its first byte', () => {
  const r = forecastWait(segs([10, 10, 10, 10], new Set([0, 1])), 40e6, 1);
  assert.equal(r.first, 0); assert.equal(r.wait, 0);
  assert.equal(forecastWait([], 40e6, 0), null);
  assert.equal(forecastWait(segs([10]), 0, 0), null);
});

test('the averages move by the time a sample covers, and the forecast takes the lower', () => {
  assert.equal(blendRate(0, 10, 1, 1, true), 10);
  near(blendRate(0, 10, 1, 1, false), 5, 1e-9);
  near(forecastRate([s(40, 1, true), s(40, 1), s(40, 1)]), 40e6, 1);
  assert.ok(forecastRate([s(40, 4, true), s(10, 1)]) < 25e6);    // the fast average falls with the dip, the slow one barely
  assert.equal(forecastRate([]), 0);
});

test('the forecast reads its segments off the keyframe index', async () => {
  const { keyframeSegments } = await import('../link-stats.mjs');
  // A keyframe every 2 s, 5 MB each, the first 10 MB already held.
  const keys = Array.from({ length: 40 }, (_, i) => ({ timeUs: i * 2e6, offset: i * 5e6 }));
  const keyPoint = us => [...keys].reverse().find(k => k.timeUs <= us) || null;
  const segs = keyframeSegments(keyPoint, 3e6, (a, b) => b <= 10e6);
  assert.equal(segs[0].bytes, 5e6); assert.equal(segs[0].seconds, 2);
  assert.deepEqual(segs.slice(0, 3).map(s => s.held), [true, false, false]);
  assert.equal(segs.reduce((a, s) => a + s.seconds, 0), 60);
  assert.equal(keyframeSegments(() => null, 0).length, 0);
  assert.equal(keyframeSegments(us => keys[0], 0).length, 0);     // an index that knows one keyframe only
});

test('openDemuxer hands the byte source over before it reads the header', async t => {
  const { openDemuxer } = await import('../demuxer.mjs');
  const { labFiles, have } = await import('./_helpers.mjs');
  const file = labFiles.dtsMa51;
  if (!have(file)) return t.skip(`missing ${file}`);
  let seen = null, readsBefore = null, opened = false;
  const d = await openDemuxer({ path: file }, { onSource: s => { seen = s; readsBefore = !opened; } });
  opened = true;
  assert.ok(seen && typeof seen.read === 'function' && seen.length > 0);
  assert.equal(d.source, seen, 'the source the demuxer reads from');
  assert.ok(readsBefore, 'called before openDemuxer resolved');
  d.close?.();
});
