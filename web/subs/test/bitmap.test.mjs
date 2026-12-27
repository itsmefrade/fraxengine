// SPDX-License-Identifier: LGPL-3.0-only
// DVD (VobSub) and DVB subtitles against FFmpeg: the same stream drawn over black by FFmpeg's overlay filter and by this
// decoder must give the same pixels. The streams are made by FFmpeg from a synthetic PGS stream, with
// -fix_sub_duration so each picture has a real end (a DVD stop command, a DVB page with no region).
import test, { after } from 'node:test';
import { syntheticPgs } from './synthetic-pgs.mjs';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { openDemuxer } from '../../engine/demuxer.mjs';
import { createSubtitleRenderer } from '../renderer.mjs';
import { openSubtitleDecoder } from '../subs-wasm.mjs';

const here = path.dirname(fileURLToPath(import.meta.url));
const root = path.resolve(here, '../../..');
const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'frax-subs-'));
after(() => fs.rmSync(dir, { recursive: true, force: true }));
const SUP = tmp('test.sup');
fs.writeFileSync(SUP, syntheticPgs());
const WASM = [process.env.AETHER_WASM, path.join(root, 'web/wasm/aether_wasm.wasm')].filter(Boolean).find(p => fs.existsSync(p));
const hasFfmpeg = spawnSync('ffmpeg', ['-version']).status === 0;
let wasmOk = false;
if (WASM) {
  const mod = await WebAssembly.compile(fs.readFileSync(WASM));
  wasmOk = WebAssembly.Module.exports(mod).some(e => e.name === 'aether_subs_video_size');
  // The DVB decoder came with the DVD one's module or later; an older module fails the DVB test with its message.
}
const skip = (!wasmOk && 'wasm without the DVD subtitle decoder (sh scripts/build.sh)') || (!hasFfmpeg && 'no ffmpeg');

function tmp(name) {
  return path.join(dir, name);
}

function ffmpeg(args) {
  const r = spawnSync('ffmpeg', ['-v', 'error', '-y', ...args], { maxBuffer: 1 << 30 });
  assert.equal(r.status, 0, String(r.stderr));
  return r.stdout;
}

async function decodeFile(file, extra = {}) {
  const d = await openDemuxer({ path: file });
  const track = d.tracks().find(t => t.kind === 'subtitle');
  const packets = [];
  for (let p; (p = d.nextPacket());) if (p.trackId === track.id) packets.push(p);
  d.close();
  const dec = await openSubtitleDecoder({ ...track, ...extra });
  const displays = packets.flatMap(p => dec.push(p.ptsUs, p.durationUs ?? 0, p.data).displays);
  dec.close();
  return { track, packets, displays };
}

/** FFmpeg's overlay of the file's subtitles over black at 10 frames a second, frames `ns`, as RGB. */
function ffmpegFrames(file, w, h, ns, seconds) {
  const select = ns.map(n => `eq(n\\,${n})`).join('+');
  // -copyts: the subtitles keep their own times (a transport stream starts at 1.4 s, not 0).
  const raw = ffmpeg(['-copyts', '-f', 'lavfi', '-i', `color=c=black:s=${w}x${h}:r=10:d=${seconds},format=rgb24`, '-i', file,
    '-filter_complex', `[0:v][1:s:0]overlay=format=rgb,select='${select}'`, '-fps_mode', 'passthrough', '-f', 'rawvideo', '-pix_fmt', 'rgb24', '-']);
  assert.equal(raw.length, ns.length * w * h * 3);
  return ns.map((_, i) => raw.subarray(i * w * h * 3, (i + 1) * w * h * 3));
}

/** A display over black, blended as FFmpeg's overlay does (FAST_DIV255). */
function ourFrame(d, w, h) {
  const out = new Uint8Array(w * h * 3);
  const div255 = x => ((x + 128) * 257) >> 16;
  for (const b of d.bitmaps) {
    for (let y = 0; y < b.height; y++) {
      for (let x = 0; x < b.width; x++) {
        const s = (y * b.width + x) * 4, a = b.rgba[s + 3];
        const X = b.x + x, Y = b.y + y;
        if (X < 0 || Y < 0 || X >= w || Y >= h) continue;
        for (let c = 0; c < 3; c++) out[(Y * w + X) * 3 + c] = div255(b.rgba[s + c] * a);
      }
    }
  }
  return out;
}

function compareWithFfmpeg(file, displays, w, h) {
  const shown = displays.filter(d => d.bitmaps.length);
  // A frame 0.3 s into each picture, before the next one starts.
  const picks = shown.map((d, i) => {
    const n = Math.ceil(d.startUs / 100_000) + 3;
    const next = displays.find(x => x.startUs > d.startUs);
    return next && n * 100_000 >= next.startUs ? null : { d, n };
  }).filter(Boolean);
  const seconds = Math.ceil(picks[picks.length - 1].n / 10) + 2;
  const ref = ffmpegFrames(file, w, h, picks.map(p => p.n), seconds);
  let differing = 0, maxDiff = 0, lit = 0;
  picks.forEach(({ d }, i) => {
    const ours = ourFrame(d, w, h);
    for (let k = 0; k < ours.length; k++) {
      const diff = Math.abs(ours[k] - ref[i][k]);
      if (diff) differing++;
      maxDiff = Math.max(maxDiff, diff);
      if (ref[i][k]) lit++;
    }
  });
  return { frames: picks.length, differing, maxDiff, lit };
}

test('DVD subtitles (VobSub in Matroska) draw the pixels FFmpeg draws', { skip }, async () => {
  const file = tmp('dvd.mkv');
  ffmpeg(['-fix_sub_duration', '-f', 'sup', '-i', SUP, '-map', '0', '-c:s', 'dvdsub', file]);
  const { track, packets, displays } = await decodeFile(file);
  assert.equal(track.codec, 'vobsub');
  assert.equal(packets.length, 10);
  assert.equal(displays.length, 10);
  assert.ok(displays.every(d => d.endUs > d.startUs + 500_000 && d.endUs < d.startUs + 4_000_000), 'each picture stops');
  assert.deepEqual([displays[0].videoWidth, displays[0].videoHeight], [1920, 1080]);
  const r = compareWithFfmpeg(file, displays, 1920, 1080);
  console.log(`  vobsub: ${r.frames} pictures against FFmpeg's overlay, ${r.lit} lit values, ${r.differing} differ (largest ${r.maxDiff})`);
  assert.ok(r.frames >= 10 && r.lit > 10_000);
  assert.equal(r.differing, 0);
});

test('DVB subtitles (MPEG-TS) draw the pixels FFmpeg draws, and a page with no region clears', { skip }, async () => {
  const file = tmp('dvb.ts');
  ffmpeg(['-fix_sub_duration', '-f', 'sup', '-i', SUP, '-c:s', 'dvbsub', '-f', 'mpegts', file]);
  const { track, packets, displays } = await decodeFile(file);
  assert.equal(track.codec, 'dvb');
  assert.equal(packets.length, 20);
  assert.equal(displays.length, 20);
  assert.equal(displays.filter(d => d.clear).length, 10);
  assert.deepEqual([displays[0].videoWidth, displays[0].videoHeight], [1920, 1080]);
  const r = compareWithFfmpeg(file, displays, 1920, 1080);
  console.log(`  dvb: ${r.frames} pictures against FFmpeg's overlay, ${r.lit} lit values, ${r.differing} differ (largest ${r.maxDiff})`);
  assert.ok(r.frames >= 10 && r.lit > 10_000);
  assert.equal(r.differing, 0);
  // The same stream in Matroska (S_DVBSUB, blocks without the PES data identifier) decodes to the same pictures.
  const mkv = tmp('dvb.mkv');
  ffmpeg(['-i', file, '-map', '0', '-c', 'copy', mkv]);
  const m = await decodeFile(mkv);
  assert.equal(m.track.codec, 'dvb');
  assert.deepEqual(m.displays.map(d => d.bitmaps.map(b => [b.x, b.y, b.width, b.height])), displays.map(d => d.bitmaps.map(b => [b.x, b.y, b.width, b.height])));
});

test('a DVD track draws through the renderer, scaled into the video rect', { skip }, async () => {
  const file = tmp('dvd2.mkv');
  ffmpeg(['-fix_sub_duration', '-f', 'sup', '-i', SUP, '-map', '0', '-c:s', 'dvdsub', file]);
  const d = await openDemuxer({ path: file });
  const track = d.tracks().find(t => t.kind === 'subtitle');
  const packets = [];
  for (let p; (p = d.nextPacket());) packets.push(p);
  d.close();
  const calls = [];
  const ctx = new Proxy({}, { get: (t, k) => (k in t ? t[k] : (...a) => calls.push({ op: k, args: a })), set: (t, k, v) => { t[k] = v; return true; } });
  const canvas = { width: 1920, height: 1080, getContext: () => ctx };
  const r = createSubtitleRenderer(canvas, { wasm: WASM, whiteLevel: 1, createSurface: (w, h, px) => ({ w, h, px }) });
  await r.setTrack({ ...track, videoWidth: 1920, videoHeight: 1080 });
  packets.forEach(p => r.pushPacket(p));
  assert.equal(r.stats().displays, 10);
  assert.equal(r.render(packets[0].ptsUs + 300_000, { x: 0, y: 0, width: 960, height: 540 }), true);
  const draw = calls.find(c => c.op === 'drawImage');
  assert.deepEqual(draw.args.slice(1), [837 / 2, 880 / 2, 243 / 2, 47 / 2]);
  r.clear();
  assert.equal(r.stats().displays, 0);
  r.dispose();
});
