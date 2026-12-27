// SPDX-License-Identifier: LGPL-3.0-only
import test from 'node:test';
import assert from 'node:assert/strict';
import { openDemuxer } from '../demuxer.mjs';
import { join } from 'node:path';
import { ROOT, fixtureFiles, labFiles, have } from './_helpers.mjs';

const MAX_PACKETS_BIG = 3000;

test('rewinding a complete MP4 after probing, seeking and EOF restores every sample', async () => {
  const dir = join(ROOT, 'rust/aether-demux/tests/testdata');
  const d = await openDemuxer({ path: join(dir, 'tiny-hevc.mp4') });
  try {
    const read = () => {
      const packets = [];
      for (let p; (p = d.nextPacket());) packets.push(p);
      return packets;
    };
    const first = read();
    assert.ok(first.length > 1);
    assert.equal(d.rewindIndex(), true);
    assert.deepEqual(read(), first);
    d.seek(d.durationUs / 2);
    assert.ok(d.nextProbePacket(2 << 20));
    assert.equal(d.rewindIndex(), true);
    assert.deepEqual(read(), first);
  } finally { d.close(); }
  const mkv = await openDemuxer({ path: join(dir, 'tiny-hevc-flac.mkv') });
  try {
    assert.equal(mkv.rewindIndex(), false);
    assert.equal(mkv.wasm.x.aether_demux_rewind_index(), 0);
  } finally { mkv.close(); }
});

for (const [name, file] of Object.entries({ ...fixtureFiles, ...labFiles })) {
  test(`demux ${name}`, async t => {
    if (!have(file)) return t.skip(`missing fixture ${file}`);
    let d;
    try {
      d = await openDemuxer({ path: file });
    } catch (e) {
      // Known engine limit (see README gaps): MKV ContentEncodings are refused by aether-demux.
      if (/UnsupportedTrack/.test(e.message)) return t.skip(`engine refuses this file: ${e.message}`);
      throw e;
    }
    const tracks = d.tracks();
    assert.ok(tracks.length >= 1);
    for (const tr of tracks) {
      assert.ok(['video', 'audio', 'subtitle'].includes(tr.kind));
      assert.equal(typeof tr.codec, 'string');
      assert.ok(tr.timescale > 0);
      if (tr.kind === 'video') assert.ok(tr.width > 0 && tr.height > 0);
      if (tr.kind === 'audio') assert.ok(tr.sampleRate > 0 && tr.channels > 0);
    }
    const video = tracks.find(x => x.kind === 'video');
    console.log(`  ${name}: ${tracks.map(x => `${x.kind}:${x.codec}`).join(' ')} packets=${d.count}`);

    // sequential read: monotonic dts per track, only keyframes may start a video decode
    const big = d.count > 12000;
    const last = new Map(), seen = new Map();
    let n = 0, firstVideo = null, keys = 0;
    for (let p; (p = d.nextPacket()) && (!big || n < MAX_PACKETS_BIG);) {
      n++;
      assert.ok(p.data instanceof Uint8Array && p.data.length > 0, 'packet has data');
      assert.ok(Number.isFinite(p.ptsUs) && Number.isFinite(p.dtsUs) && p.durationUs >= 0);
      assert.ok(p.dtsUs <= p.ptsUs, `dts <= pts (track ${p.trackId})`);
      if (last.has(p.trackId)) assert.ok(p.dtsUs >= last.get(p.trackId), `dts monotonic on track ${p.trackId} at packet ${n}`);
      last.set(p.trackId, p.dtsUs);
      seen.set(p.trackId, (seen.get(p.trackId) ?? 0) + 1);
      if (video && p.trackId === video.id) {
        firstVideo ??= p;
        if (p.key) keys++;
      }
    }
    for (const tr of tracks) assert.ok(seen.get(tr.id) > 0, `track ${tr.id} produced packets`);
    // POCAWE starts on a non-IDR I picture that muxers flag as key; keys are verified (IDR / IRAP), like ffprobe's flags.
    if (video) { assert.ok(firstVideo.key || name === 'pocawe', 'first video packet is a keyframe'); assert.ok(keys >= 1); }

    // seek to the middle: the first video packet after the seek is a keyframe at or before the target
    if (video) {
      const target = d.startTimeUs + Math.floor((d.durationUs ?? last.get(video.id)) / 2);
      d.seek(target);
      let p;
      while ((p = d.nextPacket()) && p.trackId !== video.id);
      assert.ok(p, 'video packet after seek');
      assert.ok(p.key, 'first video packet after seek is a keyframe');
      assert.ok(p.ptsUs <= target, `seek lands at or before target (${p.ptsUs} <= ${target})`);
      // and nothing is lost: the stream continues
      assert.ok(d.nextPacket());
      d.seek(0);
      const q = d.nextPacket();
      assert.ok(q);
    }
    d.close();
  });
}

test('codec strings', async t => {
  if (!have(fixtureFiles.dtsTruehd)) return t.skip('missing fixture');
  const d = await openDemuxer({ path: fixtureFiles.dtsTruehd });
  const tr = d.tracks();
  assert.equal(tr[0].codec, 'hvc1.2.4.H153.90');
  assert.deepEqual(tr[0].dolbyVision, { profile: 7, level: 6, rpuPresent: true, elPresent: true, blPresent: true, blCompat: 6 });
  assert.deepEqual(tr.slice(1).map(x => x.codec), ['dts', 'truehd']);
  assert.equal(tr[1].language, 'eng');
});

test('Blob source (in memory off a Worker)', async t => {
  if (!have(fixtureFiles.dtsx)) return t.skip('missing fixture');
  const { readFileSync } = await import('node:fs');
  const d = await openDemuxer(new Blob([readFileSync(fixtureFiles.dtsx)]));
  assert.equal(d.tracks().length, 2);
  assert.ok(d.nextPacket().key);
});

// The Matroska dts look-ahead follows the reorder depth the HEVC SPS declares instead of a fixed 16 to 64 packets.
for (const [name, depth] of [['awakenGirl', 2], ['eac3Joc', 4], ['felPowerRangers', 1]]) {
  test(`matroska dts look-ahead is the SPS reorder depth (${name})`, async t => {
    const file = labFiles[name];
    if (!have(file)) return t.skip(`missing fixture ${file}`);
    const d = await openDemuxer({ path: file });
    const video = d.tracks().find(x => x.kind === 'video' && !x.enhancementLayer);
    assert.equal(video.reorderDepth, depth);
    let first = null;
    while (!first) { const p = d.nextPacket(); if (p.trackId === video.id) first = p; }
    const ahead = d.queue.filter(q => q.trackId === video.id).length;
    assert.ok(ahead <= depth, `${ahead} video packets read ahead of the first one`);
    let n = 1, last = first.dtsUs;
    for (let p; n < 4000 && (p = d.nextPacket());) {
      if (p.trackId !== video.id) continue;
      assert.ok(p.dtsUs <= p.ptsUs && p.dtsUs >= last, `dts in order and not after pts at video packet ${n}`);
      last = p.dtsUs; n++;
    }
    assert.equal(d.reorderGuess.size, 0, 'the declared depth held');
    d.close?.();
  });
}

// MP4 stores each track in chunks, so the sound that plays at a keyframe can lie in front of it. A seek starts at that sound and
// hands on nothing else before the keyframe, so the player need not seek 3 s early to catch it (a whole GOP early on long GOPs).
test('an MP4 seek starts at the sound stored in front of its keyframe', async t => {
  const file = (process.env.AETHER_LAB || decodeURIComponent(new URL('../../../test-media', import.meta.url).pathname)) + '/DTS-UHD DTSX P2 Sample.mp4';
  if (!have(file)) return t.skip('missing fixture');
  const d = await openDemuxer({ path: file });
  assert.equal(d.seekKeepsAudio, true);
  const video = d.tracks().find(x => x.kind === 'video'), audio = d.tracks().find(x => x.kind === 'audio');
  for (const target of [6_200_000, 9_000_000, 15_000_000]) {
    d.seek(target);
    const before = [];
    let p;
    while ((p = d.nextPacket()) && p.trackId === audio.id) before.push(p);
    assert.equal(p.trackId, video.id, 'only audio comes before the keyframe');
    assert.ok(p.key && p.ptsUs <= target, 'the first video packet is the keyframe at or before the target');
    assert.ok(before.length > 0, 'this file stores the sound of a keyframe before it');
    assert.ok(before[0].ptsUs <= p.ptsUs && before[0].ptsUs + before[0].durationUs > p.ptsUs, `the first packet sounds at the keyframe (${before[0].ptsUs} over ${p.ptsUs})`);
    for (let i = 1; i < before.length; i++) assert.ok(before[i].ptsUs > before[i - 1].ptsUs, 'audio in order');
  }
  d.close();
});

test('Matroska CodecDelay is taken off the audio timestamps, as the spec says and ffmpeg does (AAC priming)', async t => {
  const { hasFfmpeg } = await import('./_helpers.mjs');
  if (!hasFfmpeg) return t.skip('no ffmpeg');
  const { mkdtempSync, rmSync } = await import('node:fs'), { tmpdir } = await import('node:os'), { join } = await import('node:path');
  const { spawnSync } = await import('node:child_process');
  const dir = mkdtempSync(join(tmpdir(), 'codecdelay-')), file = join(dir, 'aac.mkv');
  try {
    spawnSync('ffmpeg', ['-v', 'error', '-f', 'lavfi', '-i', 'sine=f=1000:r=48000', '-f', 'lavfi', '-i', 'color=c=black:s=64x64:r=24', '-t', '1', '-c:a', 'aac', '-c:v', 'libx264', '-preset', 'ultrafast', file]);
    const d = await openDemuxer({ path: file });
    const a = d.tracks().find(x => x.kind === 'audio');
    assert.ok(a.codecDelayUs > 20000 && a.codecDelayUs < 22000, `codec delay ${a.codecDelayUs}`);
    const pts = [];
    for (let i = 0; i < 60 && pts.length < 2; i++) { const p = d.nextPacket(); if (!p) break; if (p.trackId === a.id) pts.push(p.ptsUs); }
    // The first frame is the encoder's priming and plays before 0; the second starts at (about) 0.
    assert.ok(Math.abs(pts[0] + a.codecDelayUs) < 1000, `first ${pts[0]}`);
    assert.ok(Math.abs(pts[1]) < 1000, `second ${pts[1]}`);
  } finally { rmSync(dir, { recursive: true, force: true }); }
});

test('a Matroska key point previews a seek without moving playback', async t => {
  const path = process.env.AETHER_KEYPOINT_CLIP;
  if (!path || !have(path)) return t.skip('set AETHER_KEYPOINT_CLIP to an indexed Matroska video');
  const d = await openDemuxer({ path });
  try {
    const video = d.tracks().find(track => track.kind === 'video');
    const target = 30_000_000;
    const point = d.keyPoint(target);
    assert.ok(point && point.offset > 0 && point.timeUs <= target);
    function nextVideo() {
      let packet;
      while ((packet = d.nextPacket()) && packet.trackId !== video.id);
      return packet;
    }
    assert.ok(nextVideo().ptsUs < point.timeUs);
    d.seek(target);
    const landed = nextVideo();
    assert.ok(landed.key && landed.ptsUs >= point.timeUs && landed.ptsUs <= target);
  } finally {
    d.close();
  }
});
