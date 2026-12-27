// SPDX-License-Identifier: LGPL-3.0-only
// Progressive or interlaced: the SPS readers on hand-built parameter sets, the container path on files ffmpeg writes with a
// field order, and the lab's Blu-ray samples (one 1080i, three progressive).
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { avccReorderDepth, h264FrameMbsOnly, hevcSpsScan, videoScan } from '../video-scan.mjs';
import { openDemuxer } from '../demuxer.mjs';
import { labFiles, have, hasFfmpeg } from './_helpers.mjs';

class Writer {
  constructor() { this.bits = []; }
  u(n, v) { for (let i = n - 1; i >= 0; i--) this.bits.push((v >> i) & 1); return this; }
  ue(v) { const x = v + 1, n = Math.floor(Math.log2(x)); this.u(n, 0); this.u(n + 1, x); return this; }
  se(v) { return this.ue(v <= 0 ? -2 * v : 2 * v - 1); }
  bytes(header) {
    const b = [...this.bits, 1];
    while (b.length % 8) b.push(0);
    const out = [...header];
    for (let i = 0; i < b.length; i += 8) out.push(parseInt(b.slice(i, i + 8).join(''), 2));
    return new Uint8Array(out);
  }
}

function h264Sps({ profile = 66, frameMbsOnly = 1, scaling = false, poc = 2, depth, dpb = 4, hrd = false } = {}) {
  const w = new Writer().u(8, profile).u(8, 0).u(8, 40).ue(0);
  if (profile === 100) {
    w.ue(1).ue(0).ue(0).u(1, 0).u(1, scaling ? 1 : 0);
    if (scaling) for (let i = 0; i < 8; i++) { w.u(1, i === 0 ? 1 : 0); if (i === 0) for (let j = 0; j < 16; j++) w.se(j === 0 ? 8 : 0); }
  }
  w.ue(0).ue(poc);
  if (poc === 0) w.ue(2);
  if (poc === 1) w.u(1, 0).se(0).se(0).ue(2).se(1).se(-1);
  w.ue(4).u(1, 0).ue(119).ue(frameMbsOnly ? 67 : 33).u(1, frameMbsOnly);
  if (!frameMbsOnly) w.u(1, 1);
  w.u(1, 1).u(1, 0);
  if (depth === undefined) return w.u(1, 0).bytes([0x67]);
  w.u(1, 1).u(4, 0).u(1, 1).u(32, 1001).u(32, 48000).u(1, 1);
  w.u(1, hrd ? 1 : 0);
  if (hrd) w.ue(0).u(8, 0).ue(5).ue(6).u(1, 0).u(20, 0);
  w.u(1, 0);
  if (hrd) w.u(1, 0);
  return w.u(1, 0).u(1, 1).u(1, 1).ue(2).ue(1).ue(16).ue(16).ue(depth).ue(dpb).bytes([0x67]);
}

function hevcSps({ progressive = 1, interlaced = 0, fieldSeq = null } = {}) {
  const w = new Writer().u(4, 0).u(3, 0).u(1, 1);
  w.u(2, 0).u(1, 0).u(5, 2).u(32, 0x20000000).u(1, progressive).u(1, interlaced).u(1, 0).u(1, 1).u(44, 0).u(8, 153);
  w.ue(0).ue(1).ue(3840).ue(2160).u(1, 0).ue(2).ue(2).ue(4);
  w.u(1, 1).ue(4).ue(2).ue(0);
  for (const v of [0, 3, 0, 3, 3, 3]) w.ue(v);
  w.u(1, 0).u(1, 1).u(1, 1).u(1, 0).ue(1).ue(1).ue(0).ue(0).u(1, 1).u(1, 0).u(1, 1).u(1, 1);   // one short term set, no long term
  w.u(1, fieldSeq === null ? 0 : 1);
  if (fieldSeq !== null) w.u(1, 0).u(1, 0).u(1, 1).u(3, 5).u(1, 0).u(1, 1).u(8, 9).u(8, 16).u(8, 9).u(1, 0).u(1, 0).u(1, fieldSeq ? 1 : 0).u(1, 0).u(1, 0).u(1, 0).u(1, 0);
  return w.u(1, 0).bytes([0x42, 0x01]);
}

const avcC = sps => new Uint8Array([1, sps[1], sps[2], sps[3], 0xff, 0xe1, 0, sps.length, ...sps, 1, 0, 2, 0x68, 0xce]);
test('AVC uses a declared progressive reorder depth only when the SPS is complete and consistent', () => {
  const read = options => avccReorderDepth(avcC(h264Sps(options)));
  assert.equal(read({ depth: 0 }), 0);
  assert.equal(read({ profile: 100, scaling: true, poc: 0, depth: 2, hrd: true }), 2);
  for (const invalid of [{}, { depth: 2, frameMbsOnly: 0 }, { depth: 6 }, { depth: 0, dpb: 17 }]) {
    assert.equal(read(invalid), null);
  }
  const good = avcC(h264Sps({ depth: 2 }));
  for (let i = 0; i < good.length - 5; i++) assert.equal(avccReorderDepth(good.subarray(0, i)), null);
  good[5] = 0xe2;
  assert.equal(avccReorderDepth(good), null);
});
function hvcC(sps) {
  const head = new Uint8Array(23);
  head[0] = 1; head[22] = 1;
  return new Uint8Array([...head, 0x80 | 33, 0, 1, sps.length >> 8, sps.length & 255, ...sps]);
}

test('H.264 SPS: frame_mbs_only_flag through high profile, scaling lists and every POC type', () => {
  assert.equal(h264FrameMbsOnly(h264Sps()), true);
  assert.equal(h264FrameMbsOnly(h264Sps({ frameMbsOnly: 0 })), false);
  assert.equal(h264FrameMbsOnly(h264Sps({ profile: 100, frameMbsOnly: 0, scaling: true })), false);
  assert.equal(h264FrameMbsOnly(h264Sps({ profile: 100, poc: 0 })), true);
  assert.equal(h264FrameMbsOnly(h264Sps({ poc: 1, frameMbsOnly: 0 })), false);
  assert.equal(h264FrameMbsOnly(new Uint8Array([0x67, 66])), null);
});

test('HEVC SPS: source flags and field_seq_flag', () => {
  assert.deepEqual(hevcSpsScan(hevcSps()), { progressiveSource: true, interlacedSource: false, fieldSeq: null });
  assert.deepEqual(hevcSpsScan(hevcSps({ fieldSeq: true })), { progressiveSource: true, interlacedSource: false, fieldSeq: true });
  assert.equal(hevcSpsScan(hevcSps({ progressive: 0, interlaced: 1, fieldSeq: false })).fieldSeq, false);
});

test('videoScan: container first, then the SPS, then codecs without fields', () => {
  const v = t => videoScan({ kind: 'video', ...t });
  assert.deepEqual(v({ containerScan: 'bff', codec: 'avc1.640028', description: avcC(h264Sps()) }), { type: 'interlaced', fieldOrder: 'bottomFieldFirst', from: 'container' });
  assert.deepEqual(v({ containerScan: 'progressive', codec: 'avc1.640028', description: avcC(h264Sps({ frameMbsOnly: 0 })) }), { type: 'progressive', fieldOrder: null, from: 'container' });
  assert.deepEqual(v({ codec: 'avc1.42e028', description: avcC(h264Sps({ frameMbsOnly: 0 })) }), { type: 'interlaced', fieldOrder: 'unknown', from: 'sps' });
  assert.deepEqual(v({ codec: 'avc1.42e028', description: avcC(h264Sps()) }), { type: 'progressive', fieldOrder: null, from: 'sps' });
  assert.equal(v({ codec: 'hvc1.2.4.L153.B0', description: hvcC(hevcSps()) }).type, 'progressive');
  assert.equal(v({ codec: 'hvc1.2.4.L153.B0', description: hvcC(hevcSps({ fieldSeq: true })) }).type, 'interlaced');
  assert.equal(v({ codec: 'hvc1.2.4.L153.B0', description: hvcC(hevcSps({ progressive: 0, interlaced: 1 })) }).type, 'interlaced');
  assert.equal(v({ codec: 'hvc1.2.4.L153.B0', description: hvcC(hevcSps({ progressive: 0, interlaced: 0 })) }).type, 'unknown');
  assert.deepEqual(v({ codec: 'av01.0.08M.10' }), { type: 'progressive', fieldOrder: null, from: 'codec' });
  assert.equal(v({ codec: 'avc1.640028' }).type, 'unknown');          // MPEG-TS before the start scan: no parameter sets yet
  assert.equal(v({ codec: 'vc1' }).type, 'unknown');
  assert.equal(videoScan({ kind: 'audio', codec: 'aac' }).type, 'unknown');
});

test('the engine demuxer reads the scan a container states, as FFmpeg reads it (ffmpeg-written Matroska; MOV through its SPS)', async t => {
  if (!hasFfmpeg) return t.skip('no ffmpeg');
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'scan-'));
  // FFmpeg's coded-versus-displayed pairs, folded into the field shown first as upstream's VideoScan does.
  const display = { progressive: ['progressive', null], tt: ['interlaced', 'topFieldFirst'], bt: ['interlaced', 'topFieldFirst'], bb: ['interlaced', 'bottomFieldFirst'], tb: ['interlaced', 'bottomFieldFirst'] };
  try {
    for (const [name, order, interlaced] of [['tt.mkv', 'tt', 1], ['bb.mkv', 'bb', 1], ['p.mkv', 'progressive', 0], ['bt.mov', 'bt', 1], ['tb.mov', 'tb', 1], ['p.mov', 'progressive', 0]]) {
      const out = path.join(dir, name);
      const r = spawnSync('ffmpeg', ['-v', 'error', '-f', 'lavfi', '-i', 'testsrc2=s=320x240:d=0.4:r=25', '-c:v', 'libx264', '-pix_fmt', 'yuv420p', ...(interlaced ? ['-flags', '+ildct+ilme'] : []), '-field_order', order, '-y', out]);
      if (r.status !== 0) return t.skip(`ffmpeg could not write ${name}: ${r.stderr}`);
      const probed = spawnSync('ffprobe', ['-v', 'error', '-select_streams', 'v:0', '-show_entries', 'stream=field_order', '-of', 'csv=p=0', out]).stdout.toString().trim();
      const d = await openDemuxer({ path: out });
      const v = d.tracks().find(x => x.kind === 'video');
      const [type, fieldOrder] = display[probed];
      assert.equal(v.scan.type, type, `${name}: ffprobe ${probed}`);
      // ffmpeg's MOV muxer writes no `fiel` for H.264 (FFmpeg takes the order from the picture timing SEI): only the SPS speaks,
      // and it says interlaced without an order. The `fiel` reader is covered in rust/aether-demux (mp4/entry.rs).
      if (name.endsWith('.mov') && interlaced) assert.deepEqual(v.scan, { type, fieldOrder: 'unknown', from: 'sps' }, name);
      else assert.equal(v.scan.fieldOrder, fieldOrder, `${name}: ffprobe ${probed}`);
      t.diagnostic(`${name}: ffprobe ${probed}, engine ${JSON.stringify(v.scan)}`);
      d.close?.();
    }
  } finally { fs.rmSync(dir, { recursive: true, force: true }); }
});

test('every Matroska FieldOrder code crosses the WASM boundary as the field shown first', async t => {
  if (!hasFfmpeg) return t.skip('no ffmpeg');
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'scan-'));
  try {
    const src = path.join(dir, 'i.mkv');
    const r = spawnSync('ffmpeg', ['-v', 'error', '-f', 'lavfi', '-i', 'testsrc2=s=320x240:d=0.4:r=25', '-c:v', 'libx264', '-pix_fmt', 'yuv420p', '-flags', '+ildct+ilme', '-field_order', 'tt', '-y', src]);
    if (r.status !== 0) return t.skip(`ffmpeg: ${r.stderr}`);
    const bytes = fs.readFileSync(src);
    // ffmpeg writes FlagInterlaced (9A 81 01) followed by FieldOrder (9D 81 xx); xx is rewritten in place.
    const at = bytes.indexOf(Buffer.from([0x9a, 0x81, 0x01, 0x9d, 0x81]));
    assert.ok(at > 0, 'FlagInterlaced and FieldOrder found');
    for (const [code, fieldOrder] of [[1, 'topFieldFirst'], [14, 'topFieldFirst'], [6, 'bottomFieldFirst'], [9, 'bottomFieldFirst'], [2, 'unknown']]) {
      const out = path.join(dir, `fo${code}.mkv`), b = Buffer.from(bytes);
      b[at + 5] = code;
      fs.writeFileSync(out, b);
      const d = await openDemuxer({ path: out });
      assert.deepEqual(d.tracks().find(x => x.kind === 'video').scan, { type: 'interlaced', fieldOrder, from: 'container' }, `FieldOrder ${code}`);
      d.close?.();
    }
  } finally { fs.rmSync(dir, { recursive: true, force: true }); }
});

test('lab Blu-ray samples: the 1080i channel check is interlaced, the others progressive', async t => {
  const want = { truehdCheck: 'interlaced', dredd: 'progressive', dtsxDemo: 'progressive', amaze: 'progressive', awakenGirl: 'progressive' };
  for (const [k, type] of Object.entries(want)) {
    if (!have(labFiles[k])) { t.diagnostic(`missing ${labFiles[k]}`); continue; }
    const d = await openDemuxer({ path: labFiles[k] });
    let v = d.tracks().find(x => x.kind === 'video');
    if (v.scan.type === 'unknown' && !v.description) {
      // MPEG-TS: the parameter sets come with the first keyframe, as the player's start scan reads them.
      for (let p, n = 0; n < 400 && (p = d.nextPacket()); n++) {
        if (p.trackId !== v.id || !p.key) continue;
        const sps = [];
        for (let i = 0; i + 4 < p.data.length; i++) {
          if (p.data[i] || p.data[i + 1] || p.data[i + 2] !== 1 || (p.data[i + 3] & 31) !== 7) continue;
          let e = i + 4;
          while (e + 3 < p.data.length && !(p.data[e] === 0 && p.data[e + 1] === 0 && (p.data[e + 2] === 1 || p.data[e + 2] === 0))) e++;
          sps.push(p.data.subarray(i + 3, e));
          break;
        }
        if (sps.length) { v = { ...v, description: avcC(sps[0]) }; break; }
      }
      v.scan = videoScan(v);
    }
    assert.equal(v.scan.type, type, k);
    t.diagnostic(`${k}: ${JSON.stringify(v.scan)}`);
    d.close?.();
  }
});
