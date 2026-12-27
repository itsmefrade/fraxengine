// SPDX-License-Identifier: LGPL-3.0-only
// One session's link speed from the download's own samples, several ways at once, and the start forecast: how long after a start
// or a jump the film could move without stalling in the next minute. Both are for a host's account of a session (logged and in the
// statistics); nothing here decides anything. The same readings AetherEngine's hosts keep (a LINK line from its `LinkSample`s, the
// `startForecast` on START and SEEK), so evenings of the two can be compared:
// - a new connection's ramp is left out and its dips are not (fast.com); a ramp ends with the first sample of a run that is not 25 %
//   above the one before it;
// - `opening` is the first five seconds of flowing bytes only, ramp and all, kept apart from the rest (what a start meets);
// - `dense` is the middle of the narrowest range of speeds that holds half the time past the ramps (FastBTS).

/** A sample: `{ atMs, bytes, seconds, opensRun }`, a run of deliveries of at least 0.5 s and 128 KiB with no gap over 0.5 s. */
export const LINK_FLOW_GAP_MS = 500, LINK_MIN_SAMPLE_MS = 500, LINK_MIN_SAMPLE_BYTES = 128 * 1024;
export const LINK_OPENING_S = 5, LINK_RAMP_GROWTH = 1.25;

const mbps = s => (s.seconds > 0 ? (s.bytes * 8) / s.seconds / 1e6 : 0);

/** `{ opening, p25, median, p75, dense, flowing, ramp, measured, runs, samples }`, speeds in Mbit/s, null where there was nothing to say. */
export function linkSummary(samples) {
  const runs = [];
  for (const s of samples) {
    if (!(s.seconds > 0)) continue;
    if (s.opensRun || !runs.length) runs.push([s]); else runs[runs.length - 1].push(s);
  }
  let openS = 0, openB = 0;
  for (const s of samples) { if (!(s.seconds > 0) || openS >= LINK_OPENING_S) continue; openS += s.seconds; openB += s.bytes; }
  const out = { opening: openS > 0 ? (openB * 8) / openS / 1e6 : null, p25: null, median: null, p75: null, dense: null, flowing: null, ramp: null, measured: 0, runs: runs.length, samples: samples.length };
  const settled = [], ramps = [];
  for (const run of runs) {
    let end = 1;
    while (end < run.length && mbps(run[end]) > mbps(run[end - 1]) * LINK_RAMP_GROWTH) end++;
    ramps.push(run.slice(0, Math.min(end, run.length)).reduce((a, s) => a + s.seconds, 0));
    settled.push(...run.slice(end));
  }
  if (ramps.length) out.ramp = [...ramps].sort((a, b) => a - b)[ramps.length >> 1];
  const measured = settled.reduce((a, s) => a + s.seconds, 0);
  out.measured = measured;
  if (!(measured > 0)) return out;
  const sorted = [...settled].sort((a, b) => mbps(a) - mbps(b));
  const pct = share => {
    let passed = 0;
    for (const s of sorted) { passed += s.seconds; if (passed >= measured * share) return mbps(s); }
    return mbps(sorted[sorted.length - 1]);
  };
  out.p25 = pct(0.25); out.median = pct(0.5); out.p75 = pct(0.75);
  out.flowing = (settled.reduce((a, s) => a + s.bytes, 0) * 8) / measured / 1e6;
  let best = null, hi = 0, held = 0;
  for (let lo = 0; lo < sorted.length; lo++) {
    while (hi < sorted.length && held < measured / 2) held += sorted[hi++].seconds;
    if (held < measured / 2) break;
    const width = mbps(sorted[hi - 1]) - mbps(sorted[lo]);
    if (!best || width < best.width) best = { width, mid: (mbps(sorted[hi - 1]) + mbps(sorted[lo])) / 2 };
    held -= sorted[lo].seconds;
  }
  out.dense = best ? best.mid : null;
  return out;
}

/** `opening=12.3 p25=.. median=.. p75=.. dense=.. flowing=.. ramp=1.0s measured=310s runs=12`, a dash where there was nothing to say. */
export function linkText(s) {
  const f = v => (v == null ? '-' : v.toFixed(1));
  return `opening=${f(s.opening)} p25=${f(s.p25)} median=${f(s.median)} p75=${f(s.p75)} dense=${f(s.dense)} flowing=${f(s.flowing)} ramp=${s.ramp == null ? '-' : s.ramp.toFixed(1) + 's'} measured=${Math.round(s.measured)}s runs=${s.runs}`;
}

/** A time-weighted average: a sample of `seconds` moves it by 1 - 0.5^(seconds / halfLife). */
export function blendRate(old, rate, seconds, halfLife, first) {
  return first ? rate : old + (rate - old) * (1 - 0.5 ** (seconds / halfLife));
}

/** The link the forecast takes: the lower of a fast (0.5 s half-life) and a slow (4 s) average of the samples, in bit/s; 0 without samples. */
export function forecastRate(samples) {
  let fast = 0, slow = 0, n = 0;
  for (const s of samples) {
    if (!(s.seconds > 0)) continue;
    const r = (s.bytes * 8) / s.seconds;
    fast = blendRate(fast, r, s.seconds, 0.5, n === 0); slow = blendRate(slow, r, s.seconds, 4, n === 0); n++;
  }
  return n ? Math.min(fast, slow) : 0;
}

export const FORECAST_HORIZON_S = 60;

/**
 * Netflix's start decision (AetherEngine `StartForecast.wait`). `segments` are `{ bytes, seconds, held }` from the target on, fetched one
 * after another at `rateBps` after one first-byte wait per request (a held segment costs nothing, the next one past it is a new request).
 * Playback may begin once no segment would arrive after the moment it is due: the wait is the largest lateness over the horizon, and never
 * less than the first segment's arrival. `{ wait, first }` in seconds, or null without a rate or segments.
 */
export function forecastWait(segments, rateBps, firstByteS) {
  if (!(rateBps > 0) || !segments.length) return null;
  let arrival = 0, due = 0, wait = 0, first = null, fetching = false;
  for (const seg of segments) {
    if (!seg.held) {
      if (!fetching) { arrival += Math.max(0, firstByteS); fetching = true; }
      arrival += (seg.bytes * 8) / rateBps;
    } else fetching = false;
    if (first === null) first = arrival;
    wait = Math.max(wait, arrival - due);
    due += seg.seconds;
    if (due >= FORECAST_HORIZON_S) break;
  }
  return { wait, first: first ?? 0 };
}

/**
 * The forecast's segments from the file's own keyframe index: the spans between successive keyframes from the one at or before
 * `fromUs`, `{ bytes, seconds, held }`, until `horizonS` is covered or the index runs out. `keyPoint(us)` answers
 * `{timeUs, offset}` of the keyframe at or before `us` (or null) without reading; `covers(start, end)` says whether the source holds
 * those bytes already. A Matroska file before its Cues are read knows only its first keyframes, so a cold start has few or none.
 */
export function keyframeSegments(keyPoint, fromUs, covers = () => false, horizonS = FORECAST_HORIZON_S) {
  const out = [];
  let k = keyPoint(fromUs), span = 0;
  while (k && span < horizonS && out.length < 4096) {
    let next = null;
    for (let d = 250e3; d <= 32e6 && !next; d *= 2) { const n = keyPoint(k.timeUs + d); if (n && n.timeUs > k.timeUs && n.offset > k.offset) next = n; }
    if (!next) break;
    const seconds = (next.timeUs - k.timeUs) / 1e6;
    out.push({ bytes: next.offset - k.offset, seconds, held: !!covers(k.offset, next.offset) });
    span += seconds; k = next;
  }
  return out;
}
