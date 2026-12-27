// SPDX-License-Identifier: LGPL-3.0-only
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { copyShared, createSource, HttpRangeSource, HttpStreamSource, linkWindow, readIndexedText, ReadInterrupted, ReadWindow, STREAM_TAIL_PRELOAD } from '../sources.mjs';

const DATA = Uint8Array.from({ length: 5000 }, (_, i) => i & 255);
const transport = (url, range) => {
  const m = /bytes=(\d+)-(\d+)/.exec(range);
  const a = Number(m[1]), b = Math.min(Number(m[2]), DATA.length - 1);
  return { status: 206, contentRange: `bytes ${a}-${b}/${DATA.length}`, body: DATA.slice(a, b + 1).buffer };
};

test('HTTP source with an injected transport probes its length and reads blocks without a helper worker', async () => {
  const s = await createSource({ url: 'http://x/y', transport, blockSize: 1024 });
  assert.ok(s instanceof HttpRangeSource);
  assert.equal(s.length, DATA.length);
  assert.equal(s.useHelper, false);
  const out = new Uint8Array(100);
  assert.equal(s.read(1000, out), 100);
  assert.deepEqual(out, DATA.subarray(1000, 1100));
  s.close();
});

// The stream reader against a stand-in for its download: each start fills the ring from its offset at once.
const MB = 1 << 20, STREAM_LEN = 64 * MB, RING = 4 * MB;
// The words a reader shares with its download; the last one is how much of the ring is in use.
const controls = ring => { const c = new SharedArrayBuffer(72); new Int32Array(c, 64, 1)[0] = ring; return c; };
const streamByte = i => (i ^ (i >>> 8) ^ (i >>> 16)) & 255;
function streamSource() {
  const s = new HttpStreamSource('http://x/y', { length: STREAM_LEN, ringBytes: RING });
  const starts = [], sideReads = [];
  const worker = {
    terminate() {},
    postMessage(m) {
      if (m.quit) return;
      starts.push(m.off);
      const n = Math.min(RING, STREAM_LEN - m.off), ring = new Uint8Array(m.ring);
      for (let k = 0; k < n; k++) ring[k % RING] = streamByte(m.off + k);
      new BigInt64Array(m.ctrl, 16)[0] = BigInt(m.off + n);
      if (m.off + n >= STREAM_LEN) new Int32Array(m.ctrl, 0, 4)[2] = 1;
    },
  };
  const side = { read(off, dest) { sideReads.push(off); for (let k = 0; k < dest.length; k++) dest[k] = streamByte(off + k); return dest.length; }, close() {} };
  s.attach(worker, side).begin(0);
  return { s, starts, sideReads };
}
const readAt = (s, off, n) => { const d = new Uint8Array(n); assert.equal(s.read(off, d), n); for (let k = 0; k < n; k += 997) assert.equal(d[k], streamByte(off + k)); };

test('an active subtitle can read a prior cluster and an exact range without repositioning playback', async () => {
  const { s, starts, sideReads } = streamSource();
  const active = () => true;
  const offset = 9 * MB + 139;
  const requests = [];
  s.side.helperWorker = {};
  s.side.requests = 0;
  s.side.helperPost = (range, cap, sab, ms, expected) => {
    requests.push(range);
    const i32 = new Int32Array(sab), bytes = new Uint8Array(sab);
    const cr = new TextEncoder().encode(expected);
    bytes.set(cr, 64);
    bytes.set([9, 7, 5], 512);
    i32.set([1, 206, cap, cr.length, cap]);
    return { sab, i32 };
  };
  const from = offset => read => {
    const dest = new Uint8Array(3);
    if (read(125, dest) !== 3 || read(offset, dest) !== 3) return null;
    return [...dest];
  };
  const before = s.pos;
  assert.deepEqual(await readIndexedText(s, from(200), active), [200, 201, 202]);
  assert.deepEqual(await readIndexedText(s, from(offset), active), [9, 7, 5]);
  assert.deepEqual(requests, ['bytes=' + offset + '-' + (offset + 1023)]);
  assert.deepEqual(starts, [0]);
  assert.equal(s.pos, before);
  assert.deepEqual(sideReads, []);
  s.close();
});

test('an abandoned or malformed subtitle read cannot replace a new selection or trigger retries', async () => {
  for (const mode of ['cancel', 'range', 'refused', 'timeout', 'wrong-size']) {
    const { s, starts } = streamSource();
    let active = true, attempts = 0;
    s.side.helperWorker = {};
    s.side.requests = 0;
    s.side.helperPost = (range, cap, sab, ms, expected) => {
      attempts++;
      const i32 = new Int32Array(sab);
      const cr = new TextEncoder().encode(mode === 'range' ? 'bytes 0-1023/' + s.length : expected);
      new Uint8Array(sab).set(cr, 64);
      i32.set([mode === 'timeout' ? 3 : 1, mode === 'refused' ? 200 : 206, mode === 'wrong-size' ? 8 : cap, cr.length, cap]);
      if (mode === 'cancel') active = false;
      return { sab, i32 };
    };
    const result = await readIndexedText(s, read => read(20 * MB, new Uint8Array(10)) > 0 ? 'stale' : null, () => active);
    assert.equal(result, null, mode);
    assert.equal(attempts, 1);
    assert.deepEqual(starts, [0]);
    s.close();
  }
});

test('the warm and playing readers share published flow samples without consuming them', () => {
  const { s } = streamSource();
  s.link.set([1, 600000, 57, 1, 1200, 456000, 0.61, 1, 1800, 1152000, 0.55, 0]);
  const { samples } = linkWindow(s.link);
  assert.deepEqual(samples, [{ atMs: 1200, bytes: 456000, seconds: 0.61, opensRun: true }]);
  s.link[0] = 2;
  samples[0].bytes = 0;
  assert.equal(s.linkSamples().samples[0].bytes, 456000);
  assert.deepEqual(s.linkSamples(1).samples, [{ atMs: 1800, bytes: 1152000, seconds: 0.55, opensRun: false }]);
  s.close();
});

test('stream source serves sequential reads and small steps back from the ring without a new request', () => {
  const { s, starts } = streamSource();
  readAt(s, 0, 1000); readAt(s, 1000, 256 << 10); readAt(s, 500, 2000);
  assert.deepEqual(starts, [0]);
  assert.equal(s.stats().restarts, 0);
});

test('stream source restarts the download at a far seek, a little before the target', () => {
  const { s, starts } = streamSource();
  readAt(s, 20 * MB, 4096);
  assert.deepEqual(starts, [0, 20 * MB - 128 * 1024]);
  readAt(s, 20 * MB - 100 * 1024, 100);   // the demuxer stepping back after a seek
  assert.equal(starts.length, 2);
});

test('a viewer jump can beat a slow forward gap without interrupting a faster sequential stream', () => {
  for (const [active, kbps, latency, restart] of [
    [true, 12000, 70, true], [true, 220000, 70, false], [true, 12000, 1800, false],
    [false, 12000, 70, false], [true, 0, 70, false], [true, 12000, 0, false],
  ]) {
    const {s, starts} = streamSource();
    s.link[2] = latency; s.link[3] = 1;
    Atomics.store(s.i32, 3, kbps);
    s.setSeeking(active);
    // The fake writer stops at RING. Interrupt any read waiting for it to continue.
    s.interrupt = () => true;
    if (restart) readAt(s, RING + 3 * MB, 128);
    else assert.throws(() => readAt(s, RING + 3 * MB, 128), ReadInterrupted);
    assert.equal(starts.length, restart ? 2 : 1);
    s.setSeeking(false);
    assert.throws(() => readAt(s, s.stats().end + 3 * MB, 128), ReadInterrupted);
    s.close();
  }
});

test('an early resume measures its own forward gap without changing steady link or fill policy', t => {
  let now = 100, step;
  t.mock.method(performance, 'now', () => now);
  t.mock.method(Atomics, 'wait', () => { now += 100; step(); return 'ok'; });
  for (const [mode, restart] of [
    ['slow', true], ['fast', false], ['unindexed', false], ['different-key', false],
    ['capped', true], ['unknown-first-byte', false], ['high-latency', false],
  ]) {
    const { s, starts } = streamSource();
    const initial = MB, at = 3 * MB;
    Atomics.store(s.big, 0, BigInt(initial));
    s.fillCapped = mode === 'capped';
    if (mode !== 'unknown-first-byte') { s.link[2] = mode === 'high-latency' ? 800 : 70; s.link[3] = 1; }
    s.setSeeking(true, mode === 'unindexed' ? undefined : mode === 'different-key' ? at + MB : at);
    let steps = 0;
    step = () => {
      assert.ok(++steps <= 2);
      Atomics.store(s.big, 0, BigInt(steps === 2 ? RING : initial + (mode === 'fast' ? MB : MB / 4)));
    };
    readAt(s, at, 2048);
    assert.deepEqual(starts, restart ? [0, at - 128 * 1024] : [0], mode);
    assert.equal(s.stats().linkKbps, 0);
    assert.equal(s.fillCapped, mode === 'capped');
    assert.equal(s.stats().waitMs, restart ? 100 : 200);
    s.close();
  }
});

test('stream source keeps the first bytes of the file before the ring wraps over them', () => {
  // A download that keeps going: after each read it fills the ring up to one ring past the position the reader published.
  const s = new HttpStreamSource('http://x/y', { length: STREAM_LEN, ringBytes: RING });
  const starts = []; let m = null, end = 0;
  const fill = () => {
    const big = new BigInt64Array(m.ctrl, 16), ring = new Uint8Array(m.ring), to = Math.min(STREAM_LEN, Number(big[1]) + RING);
    for (; end < to; end++) ring[(end - m.off) % RING] = streamByte(end);
    big[0] = BigInt(end);
  };
  s.attach({ postMessage(x) { if (x.off === undefined) return; m = x; end = x.off; starts.push(x.off); fill(); } }, { read() { return 0; }, close() {} }).begin(0);
  for (let off = 0; off < 6 * MB; off += 256 << 10) { readAt(s, off, 256 << 10); fill(); }   // the ring has wrapped over byte 0
  readAt(s, 30 * MB, 4096); fill();                                                            // a far seek
  readAt(s, 0, 4096); readAt(s, MB, 4096);                                                     // the demuxer goes back to the header
  assert.deepEqual(starts, [0, 30 * MB - 128 * 1024]);
  assert.equal(s.stats().headReads, 2);
});

test('stream source reads file tail metadata on the side and keeps its download', () => {
  const { s, starts, sideReads } = streamSource();
  readAt(s, STREAM_LEN - 2 * MB, 4096);
  assert.deepEqual(starts, [0]);
  assert.deepEqual(sideReads, [STREAM_LEN - 2 * MB]);
  readAt(s, 100, 100);
  assert.deepEqual(starts, [0]);
});

test('a known seek near the credits streams once while unrelated tail metadata stays on the side', () => {
  const { s, starts, sideReads } = streamSource();
  const at = STREAM_LEN - 12 * MB;
  s.setSeeking(true, at);
  readAt(s, STREAM_LEN - 1024, 1024);
  readAt(s, at - 1024, 1024);
  readAt(s, at, 8192);
  s.setSeeking(false);
  readAt(s, at + 8192, 2048);
  assert.deepEqual(starts, [0, at - 1024 - 128 * 1024]);
  assert.deepEqual(sideReads, [STREAM_LEN - 1024]);
});

test('a reset or unindexed position never moves the main stream for a tail read', () => {
  const at = STREAM_LEN - 2 * MB;
  for (const capped of [true, false]) {
    const { s, starts, sideReads } = streamSource();
    s.fillCapped = capped;
    s.setSeeking(true, at);
    s.setSeeking(false); s.setSeeking(true);
    readAt(s, at, 4096);
    assert.deepEqual(starts, [0]);
    assert.deepEqual(sideReads, [at]);
    s.setSeeking(true, at);
    readAt(s, at, 4096);
    assert.equal(starts[1], at - 128 * 1024);
    assert.equal(s.fillCapped, capped);
  }
});

test('stream source reports what it holds ahead of the reader and returns a short read at the end', () => {
  const { s } = streamSource();
  readAt(s, 0, MB);
  assert.equal(s.stats().ahead, RING - MB);
  assert.equal(s.stats().ended, false);
  const d = new Uint8Array(4096);
  const near = STREAM_LEN - 100;
  s.begin(near - MB);   // the download has reached the end of the file
  assert.equal(s.stats().ended, true);
  assert.equal(s.read(near, d), 100);
});

test('HTTP source keeps a 20 s default bound that callers can lower', () => {
  assert.equal(new HttpRangeSource('http://x/y', { transport, length: 10 }).timeoutMs, 20000);
  assert.equal(new HttpRangeSource('http://x/y', { transport, length: 10, timeoutMs: 5000 }).timeoutMs, 5000);
});

test('HTTP source serves sequential, backward and straddling reads from its block cache', async () => {
  const s = await createSource({ url: 'http://x/y', transport, blockSize: 1024, maxBlocks: 2 });
  const out = new Uint8Array(3000);
  assert.equal(s.read(0, out), 3000);
  assert.deepEqual(out, DATA.subarray(0, 3000));
  assert.equal(s.requests, 4);   // the length probe and blocks 0 to 2
  const tail = new Uint8Array(1500);
  assert.equal(s.read(DATA.length - 1000, tail), 1000);   // clipped at the end of the file
  assert.deepEqual(tail.subarray(0, 1000), DATA.subarray(DATA.length - 1000));
  assert.equal(s.read(10, out.subarray(0, 2500)), 2500);   // back to the start after eviction
  assert.deepEqual(out.subarray(0, 2500), DATA.subarray(10, 2510));
  assert.ok(s.blocks.size <= s.maxBlocks);
  s.close();
});

test('HTTP source sends caller headers on the length probe and on every block request', async () => {
  const seen = [];
  const s = await createSource({ url: 'http://x/y', headers: { Authorization: 'MediaBrowser Token="t"' }, blockSize: 1024, transport: (url, range, headers) => { seen.push(headers); return transport(url, range); } });
  s.read(2000, new Uint8Array(100));
  assert.ok(seen.length >= 2);
  for (const h of seen) assert.equal(h.Authorization, 'MediaBrowser Token="t"');
  s.close();
});

// A finished request, as the helper leaves it: status words, then the body after the 512 byte head.
function tailRequest(status, bytes) {
  const sab = new SharedArrayBuffer(512 + bytes.length), i32 = new Int32Array(sab);
  i32[0] = 1; i32[1] = status; i32[2] = bytes.length;
  new Uint8Array(sab, 512).set(bytes);
  return { sab, i32 };
}

test('stream source answers tail reads from the tail requested with the opening request', () => {
  const { s, starts, sideReads } = streamSource();
  const tail = Uint8Array.from({ length: STREAM_TAIL_PRELOAD }, (_, k) => streamByte(STREAM_LEN - STREAM_TAIL_PRELOAD + k));
  s.tail = { e: tailRequest(206, tail), data: null, start: 0 };
  s.side.helperWait = () => 1;
  readAt(s, STREAM_LEN - 4096, 4096);
  assert.deepEqual(sideReads, []);
  assert.deepEqual(starts, [0]);
  readAt(s, STREAM_LEN - STREAM_TAIL_PRELOAD - 8192, 4096);   // before the preloaded window: block cache
  assert.deepEqual(sideReads, [STREAM_LEN - STREAM_TAIL_PRELOAD - 8192]);
});

test('a tail request that did not come as 206 falls back to the block cache', () => {
  const { s, sideReads } = streamSource();
  s.tail = { e: tailRequest(200, new Uint8Array(STREAM_TAIL_PRELOAD)), data: null, start: 0 };
  s.side.helperWait = () => 1;
  readAt(s, STREAM_LEN - 4096, 4096);
  assert.deepEqual(sideReads, [STREAM_LEN - 4096]);
  assert.equal(s.tail, null);
});

test('a read that waits for the download ends when its owner interrupts it, and the source reads on afterwards', () => {
  // a download that delivers the first megabyte and then nothing until told to
  const s = new HttpStreamSource('http://x/y', { length: STREAM_LEN, ringBytes: RING });
  let fill = null;
  const worker = { postMessage(m) {
    const ring = new Uint8Array(m.ring), end = new BigInt64Array(m.ctrl, 16);
    fill = upTo => { for (let k = Number(end[0]); k < upTo; k++) ring[k % RING] = streamByte(k); end[0] = BigInt(upTo); };
    end[0] = BigInt(m.off); fill(m.off + MB);
  } };
  s.attach(worker, { read() { throw new Error('no side read expected'); }, close() {} }).begin(0);
  readAt(s, 0, 4096);
  let asked = 0, stop = false;
  s.interrupt = () => { asked++; return stop; };
  readAt(s, 4096, 4096);                       // data that is there never asks
  assert.equal(asked, 0);
  stop = true;
  const window = new Uint8Array(4096);
  assert.equal(s.readWindow(MB - 100, window), 100);
  assert.equal(s.pos, MB);
  for (let i = 0; i < 100; i++) assert.equal(window[i], streamByte(MB - 100 + i));
  assert.equal(asked, 0, 'a cache fill must not block a complete, resident record');
  assert.throws(() => s.readWindow(MB, window), ReadInterrupted);
  assert.throws(() => s.read(MB - 100, new Uint8Array(4096)), ReadInterrupted);   // 100 bytes are there, the rest is not
  assert.ok(asked > 0);
  assert.equal(s.stats().restarts, 0);
  // the download went on meanwhile: the same read now succeeds, from the same request
  stop = false; fill(2 * MB);
  readAt(s, MB - 100, 4096);
  assert.equal(s.stats().restarts, 0);
});

test('a 206 for another file size is refused, never read as this file', async () => {
  const { sameFile, rangeTotal } = await import('../sources.mjs');
  assert.equal(rangeTotal('bytes 0-99/5000'), 5000);
  assert.equal(rangeTotal(''), null);
  assert.ok(sameFile('bytes 0-99/5000', 5000));
  assert.ok(sameFile(null, 5000));
  assert.ok(!sameFile('bytes 0-99/4999', 5000));
  let other = false;
  const swapping = (url, range) => { const r = transport(url, range); return other ? { ...r, contentRange: r.contentRange.replace(/\/\d+$/, '/9999') } : r; };
  const s = await createSource({ url: 'http://x/y', transport: swapping, blockSize: 1024 });
  const out = new Uint8Array(100);
  assert.equal(s.read(0, out), 100);
  other = true;
  assert.throws(() => s.read(3000, out), /another file/);
  s.close();
});

test('a jump is ready only for held bytes or a valid completed span, without blocking playback', async () => {
  const { s, starts } = streamSource();
  const requests = [];
  s.side.helperPost = (range, cap, sab) => {
    const e = { sab, i32: new Int32Array(sab) };
    requests.push(e);
    return e;
  };
  assert.equal(await s.prepareJump(0, 1024), true);
  assert.equal(requests.length, 0);
  const first = s.prepareJump(21 * MB, 1024);
  readAt(s, 8192, 1024);
  const finish = (index, status, length) => {
    const { i32 } = requests[index];
    i32[1] = status; i32[2] = length;
    Atomics.store(i32, 0, 1); Atomics.notify(i32, 0);
  };
  finish(0, 200, 0);
  assert.equal(await first, false);
  const retry = s.prepareJump(21 * MB, 1024);
  const replacement = s.prepareJump(23 * MB, 1024);
  finish(1, 206, 1024); finish(2, 206, 1024);
  assert.equal(await retry, false);
  assert.equal(await replacement, true);
  assert.equal(await s.prepareJump(23 * MB, 1024), true);
  assert.equal(requests.length, 3);
  assert.deepEqual(starts, [0]);
});

test('same-size bytes at another position cannot satisfy a jump or its index', async () => {
  const { s, sideReads } = streamSource();
  s.side.helperPost = (range, cap, sab) => {
    const i32 = new Int32Array(sab);
    const n = cap - 16;
    const cr = new TextEncoder().encode('bytes 0-' + (n - 1) + '/' + STREAM_LEN);
    new Uint8Array(sab).set(cr, 64);
    i32.set([1, 206, n, cr.length, n]);
    return { i32, sab };
  };
  s.side.helperWait = () => 1;
  assert.equal(await s.prepareJump(21 * MB, 1024), false);
  readAt(s, STREAM_LEN - 1024, 1024);
  assert.equal(sideReads.length, 1);
  s.close();
});

test('a jump read ahead (prefetchSpan) is served from its span, and the download goes on where the span ends', () => {
  const { s, starts } = streamSource();
  readAt(s, 0, 4096);
  const off = 20 * MB, n = 2 * MB;   // outside the tail zone (the last 32 MiB, read on the side)
  const span = Uint8Array.from({ length: n }, (_, k) => streamByte(off + k));
  const asked = [];
  s.side.helperPost = (range, cap, sab) => { asked.push(range); const e = tailRequest(206, span); e.i32[3] = 0; return e; };
  s.side.helperWait = () => 1;
  assert.equal(s.prefetchSpan(off, n), true);
  assert.deepEqual(asked, [`bytes=${off}-${off + n - 1}`]);
  readAt(s, off, 256 << 10);                          // the jump lands inside the span: no restart at the target
  readAt(s, off + MB, 4096);
  assert.equal(s.stats().spanReads, 2);
  assert.deepEqual(starts, [0, off + n]);             // one restart, where the span ends
  readAt(s, off + n, 4096);                           // past the span: from the download
  assert.deepEqual(starts, [0, off + n]);
});

test('a step back after a jump that was read ahead lands in its span on the canvas; where an element buffers the film the span goes', () => {
  for (const element of [false, true]) {
    const s = new HttpStreamSource('http://x/y', { length: STREAM_LEN, ringBytes: RING }), starts = [];
    let m = null, end = 0;
    const pump = () => {   // the helper: as far as the ring allows past the place the reader published
      const ring = new Uint8Array(m.ring), big = new BigInt64Array(m.ctrl, 16), R = new Int32Array(m.ctrl, 64, 1)[0];
      for (const to = Math.min(STREAM_LEN, Number(big[1]) + R); end < to; end++) ring[(end - m.off) % R] = streamByte(end);
      big[0] = BigInt(end);
    };
    s.attach({ postMessage(x) { if (x.off !== undefined) { m = x; end = x.off; starts.push(x.off); pump(); } }, terminate() {} }, { read() { return 0; }, close() {} });
    s.interrupt = () => { pump(); return false; };
    s.begin(0);
    if (element) s.fitRing(2 * MB);
    readAt(s, 0, 4096);
    const off = 20 * MB, n = 2 * MB;
    s.side.helperPost = () => tailRequest(206, Uint8Array.from({ length: n }, (_, k) => streamByte(off + k)));
    s.prefetchSpan(off, n);
    for (let at = off; at < off + n + 7 * MB; at += 256 << 10) readAt(s, at, 256 << 10);
    assert.deepEqual(starts, [0, off + n]);
    assert.equal(!!s.span, !element);
    if (element) { s.close(); continue; }
    const reads = s.stats().spanReads;
    readAt(s, off + MB, 4096);                        // the step back: from memory, not a request at the place it lands
    assert.equal(s.stats().spanReads, reads + 1);
    assert.equal(starts.includes(off + MB - (256 << 10)), false);
    s.close();
  }
});

test('a span still arriving serves the bytes it has: a read waits for its own bytes only, and its owner can interrupt the wait', () => {
  const { s, starts } = streamSource();
  readAt(s, 0, 4096);
  const off = 20 * MB, n = 2 * MB;
  const sab = new SharedArrayBuffer(512 + n + 16), i32 = new Int32Array(sab), body = new Uint8Array(sab, 512);
  const arrive = upTo => { for (let k = Atomics.load(i32, 4); k < upTo; k++) body[k] = streamByte(off + k); Atomics.store(i32, 4, upTo); };
  s.side.helperPost = () => ({ sab, i32 });
  assert.equal(s.prefetchSpan(off, n), true);
  i32[1] = 206; arrive(MB);                           // the headers and the first megabyte, the rest still on its way
  readAt(s, off, 256 << 10);                          // the jump lands in what has come: served at once, no restart at the target
  assert.equal(s.stats().spanReads, 1);
  assert.deepEqual(starts, [0, off + n]);             // the download goes on where the span ends
  s.interrupt = () => true;                           // past what has come, the read waits, and a seek can end the wait
  assert.throws(() => s.read(off + MB + 100, new Uint8Array(4096)), ReadInterrupted);
  s.interrupt = null;
  arrive(n); i32[2] = n; Atomics.store(i32, 0, 1);    // the rest comes; the span was kept for it
  readAt(s, off + MB + 100, 4096);
  assert.equal(s.stats().spanReads, 2);
  assert.deepEqual(starts, [0, off + n]);
});

test('a read across the end of a span takes the part inside it, and the rest comes from the download that goes on there', () => {
  const { s, starts } = streamSource();
  readAt(s, 0, 4096);
  const off = 20 * MB, n = 2 * MB;
  s.side.helperPost = () => tailRequest(206, Uint8Array.from({ length: n }, (_, k) => streamByte(off + k)));
  s.prefetchSpan(off, n);
  const out = new Uint8Array(4096);
  assert.equal(s.read(off + n - 1000, out), 1000);   // a short read, as a reader of a ring that has not caught up gets
  for (let k = 0; k < 1000; k++) assert.equal(out[k], streamByte(off + n - 1000 + k));
  readAt(s, off + n, 4096);
  assert.deepEqual(starts, [0, off + n]);             // one restart, at the span's end; none at the read before it
});

test('a span that came as another size or another status is dropped and the read restarts as before', () => {
  const { s, starts } = streamSource();
  s.side.helperPost = () => tailRequest(200, new Uint8Array(1024));
  s.side.helperWait = () => 1;
  s.prefetchSpan(20 * MB, 1024);
  readAt(s, 20 * MB, 512);
  assert.equal(s.span, null);
  assert.deepEqual(starts, [0, 20 * MB - 128 * 1024]);
});

test('a span of an odd length is asked for without failing', () => {
  const { s } = streamSource();
  let sab = null;
  s.side.helperPost = (range, cap, buffer) => { sab = buffer; return { sab: buffer, i32: new Int32Array(buffer) }; };
  assert.equal(s.prefetchSpan(20 * MB, 3 * MB + 1), true);
  assert.equal(sab.byteLength % 4, 0);
});

test('a jump back into the window kept at the last restart is read from its copy, and the download goes on where it ends', () => {
  // A download that writes 1 MiB at each start: the ring (4 MiB) keeps what the first one held while the second writes elsewhere.
  const s = new HttpStreamSource('http://x/y', { length: STREAM_LEN, ringBytes: RING });
  const starts = []; let m = null;
  const write = (from, n) => { const ring = new Uint8Array(m.ring), big = new BigInt64Array(m.ctrl, 16); for (let k = from; k < from + n; k++) ring[(k - m.off) % RING] = streamByte(k); big[0] = BigInt(from + n); };
  s.attach({ postMessage(x) { if (x.off === undefined) return; m = x; starts.push(x.off); write(x.off, MB); } }, { read() { return 0; }, close() {} }).begin(0);
  readAt(s, 0, 4096);
  const first = 10 * MB + 128 * 1024;                          // past the head copy and the 8 MiB a read waits for
  readAt(s, first, 4096);                                      // a jump: the window [10 MiB, 11 MiB)
  readAt(s, 20 * MB + 128 * 1024, 4096);                       // another: restart at 20 MiB (writes 1 MiB there)
  assert.equal(starts.length, 3);
  readAt(s, first + (300 << 10), 4096);                        // back into the window before: from the ring
  assert.equal(s.stats().held, 1);
  assert.deepEqual(starts.slice(3), [11 * MB]);                // the download goes on where that window ended
  readAt(s, 11 * MB + 4096, 4096);                             // and the reader reads on into it
  assert.equal(starts.length, 4);
});

test('return to the older window reads through its edge with a single continuation', () => {
  const { s, starts } = streamSource();
  for (const step of [10, 20, 30]) s.begin(step * MB);
  assert.deepEqual(s.kept.map(k => k.start), [20 * MB, 10 * MB]);
  readAt(s, 12 * MB, 4096);
  readAt(s, 13 * MB, 4096);
  const offset = 14 * MB - 3000, out = new Uint8Array(6000);
  assert.equal(s.read(offset, out), 3000);
  assert.equal(s.read(offset + 3000, out.subarray(3000)), 3000);
  assert.ok(out.every((byte, i) => byte === streamByte(offset + i)));
  assert.deepEqual(starts, [0, 10 * MB, 20 * MB, 30 * MB, 14 * MB]);
  s.close();
});

test('a retained final range never asks the origin for a byte beyond EOF', () => {
  const { s, starts } = streamSource();
  s.begin(STREAM_LEN - 2 * MB);
  s.begin(8 * MB);
  readAt(s, STREAM_LEN - 8192, 8192);
  assert.deepEqual(starts, [0, STREAM_LEN - 2 * MB, 8 * MB]);
  s.close();
});

// Execute the worker text sent to the browser, with only the network substituted.
async function restartAt(off, responses, options = {}) {
  const fs = await import('node:fs'), vm = await import('node:vm');
  const source = fs.readFileSync(new URL('../sources.mjs', import.meta.url), 'utf8');
  const script = (marker) => {
    const start = source.indexOf(marker) + marker.length;
    return source.slice(start, source.indexOf('`;', start));
  };
  const calls = [], credentials = [], posts = [], sleeps = [], url = 'https://cdn.example/clip', origin = 'https://source.example/play';
  const size = options.size || 64;
  const fetch = async (target, init) => {
    calls.push([target, init.headers.Range, init.headers.fixture]);
    credentials.push(init.credentials);
    const [status, range, count, landed, retry] = responses.shift();
    const headers = range ? { 'Content-Range': range } : {};
    if (retry) headers['Retry-After'] = retry;
    const response = new Response(new Uint8Array(count).fill(9), { status, headers });
    if (landed) Object.defineProperties(response, { url: { value: landed }, redirected: { value: true } });
    return response;
  };
  const self = { postMessage: m => posts.push(m), close() {} };
  const timer = (fn, ms) => {
    const id = { cancelled: false };
    // Fetches finish synchronously on the next turn. Only un-cancelled
    // timers are sleeps rather than watchdogs.
    setImmediate(() => { if (!id.cancelled) { sleeps.push(ms); fn(); } });
    return id;
  };
  vm.runInNewContext(script('const BLOCK_FETCH = `') + script('const STREAM_HELPER = BLOCK_FETCH + `'),
    { self, fetch, setTimeout: timer, clearTimeout: id => { if (id) id.cancelled = true; }, performance, AbortController, URL, TextEncoder });
  const ctrl = controls(size), ring = new SharedArrayBuffer(size);
  const i32 = new Int32Array(ctrl, 0, 4), big = new BigInt64Array(ctrl, 16, 3);
  i32[1] = 1; big.fill(BigInt(off));
  await self.onmessage({ data: { gen: 1, off, length: size, url, headers: {}, ctrl, ring, timeoutMs: 20000,
    ...(options.redirect ? { origin, originHeaders: { fixture: 'source' } } : {}),
    ...(options.probe ? { probe: true, url: origin, headers: { fixture: 'source' } } : {}) } });
  return { calls, credentials, posts, sleeps, state: i32[2], end: Number(big[0]), bytes: new Uint8Array(ring) };
}

test('the long download stays off the connection the page shares, at its start and at each continuation', async () => {
  const size = 2 * MB;
  const r = await restartAt(0, [[206, 'bytes 0-' + (MB - 1) + '/' + size, MB], [206, 'bytes ' + MB + '-' + (size - 1) + '/' + size, MB]], { size, probe: true });
  assert.deepEqual(r.credentials, ['omit', 'omit']);
});

test('a rate-limited range respects a short delay once without renewing the address', async () => {
  const busy = [429, '', 0, null, '2'];
  const success = await restartAt(0, [busy, [206, 'bytes 0-63/64', 64]], { probe: true });
  assert.deepEqual(success.sleeps, [2000]);
  assert.equal(success.state, 1);
  assert.equal(success.posts.filter(m => m.head).length, 1);
  assert.equal(success.posts[1].head.size, 64);
  const exhausted = await restartAt(32, [busy, busy], { redirect: true });
  assert.deepEqual(exhausted.sleeps, [2000]);
  assert.equal(exhausted.calls.length, 2);
  assert.deepEqual(exhausted.calls[0], exhausted.calls[1]);
  assert.equal(exhausted.state, 2);
  const long = await restartAt(0, [[503, '', 0, null, new Date(Date.now() + 60000).toUTCString()]], { probe: true });
  assert.deepEqual(long.sleeps, []);
  assert.equal(long.posts[1].head.status, 503);
  assert.equal(long.calls.length, 1);
});

test('a fully delivered capped range continues without backoff, while a truncated response still backs off', async () => {
  const size = 2 * MB;
  for (const truncated of [false, true]) {
    const r = await restartAt(0, [[206, 'bytes 0-' + (truncated ? size - 1 : MB - 1) + '/' + size, MB],
      [206, 'bytes ' + MB + '-' + (size - 1) + '/' + size, MB]], { size, probe: true });
    assert.deepEqual(r.sleeps, truncated ? [200] : []);
    assert.equal(r.state, 1); assert.equal(r.end, size);
    assert.equal(r.calls[1][1], 'bytes=' + MB + '-');
  }
});

test('a restart rejected before the known end cannot masquerade as clean EOF', async () => {
  for (const [offset, range] of [[32, 'bytes */32'], [32, 'bytes */64'], [32, ''], [64, 'bytes */72']]) {
    const r = await restartAt(offset, [[416, range, 0]]);
    assert.equal(r.state, 2); assert.equal(r.end, offset);
  }
  assert.equal((await restartAt(64, [[416, 'bytes */64', 0]])).state, 1);
  const retry = await restartAt(32, [[416, 'bytes */32', 0], [206, 'bytes 32-63/64', 32]], { redirect: true });
  assert.equal(retry.state, 1); assert.equal(retry.end, 64);
  assert.deepEqual(retry.calls, [['https://cdn.example/clip', 'bytes=32-', undefined], ['https://source.example/play', 'bytes=32-', 'source']]);
});

test('a drop after the initial redirect renews at the same byte and keeps origin headers off the CDN', async () => {
  const r = await restartAt(0, [[206, 'bytes 0-63/64', 32, 'https://cdn.example/clip'],
    [403, '', 0], [206, 'bytes 32-63/64', 32]], { probe: true });
  assert.equal(r.state, 1); assert.equal(r.end, 64); assert.ok(r.bytes.every(v => v === 9));
  assert.deepEqual(r.calls, [['https://source.example/play', 'bytes=0-', 'source'],
    ['https://cdn.example/clip', 'bytes=32-', undefined], ['https://source.example/play', 'bytes=32-', 'source']]);
});

test('a restart never publishes misplaced bytes, including a larger than declared body', async () => {
  for (const range of ['bytes 0-31/64', 'bytes 32-43/64', 'bytes 32-63/81', 'bytes 32-64/64', 'invalid']) {
    const r = await restartAt(32, [[206, range, 32]]);
    assert.equal(r.state, 2, range); assert.equal(r.end, 32); assert.ok(r.bytes.every(v => v === 0));
  }
  const hidden = await restartAt(32, [[206, '', 32]]);
  assert.equal(hidden.state, 1); assert.equal(hidden.end, 64);
  const probe = await restartAt(0, [[206, 'bytes 8-63/64', 56]], { probe: true });
  assert.equal(probe.posts[1].head.size, 0);
});

test('a short or shifted block fails the demand read instead of being cached at the requested offset', async () => {
  for (const shifted of [true, false]) {
    let wrong = false;
    const s = await createSource({ url: 'http://x/y', blockSize: 1024, transport(url, range) {
      const good = transport(url, range);
      if (!wrong) return good;
      return shifted ? transport(url, 'bytes=0-1023') : { ...good, body: good.body.slice(0, 4) };
    } });
    const out = new Uint8Array(16);
    wrong = true;
    assert.throws(() => s.read(1040, out), /misplaced range/);
    wrong = false;
    assert.equal(s.read(1040, out), 16); assert.deepEqual(out, DATA.slice(1040, 1056));
    s.close();
  }
});

test('a source that sends a few bytes and closes is given up after a few attempts with backoff (upstream 7.71.2)', async () => {
  const fs = await import('node:fs'), vm = await import('node:vm');
  const s = fs.readFileSync(new URL('../sources.mjs', import.meta.url), 'utf8');
  const a = s.indexOf('const BLOCK_FETCH = `') + 'const BLOCK_FETCH = `'.length, b = s.indexOf('`;', a);
  const c = s.indexOf('const STREAM_HELPER = BLOCK_FETCH + `') + 'const STREAM_HELPER = BLOCK_FETCH + `'.length, d = s.indexOf('`;', c);
  let calls = 0;
  const fetch = async () => { calls++; return new Response(new ReadableStream({ start(k) { k.enqueue(new Uint8Array(20)); k.close(); } }), { status: 206, headers: { 'Content-Range': 'bytes 0-19/1000000' } }); };
  const ctx = { self: { postMessage() {}, close() {} }, fetch, setTimeout, clearTimeout, performance, Atomics, BigInt64Array, Int32Array, Float64Array, Uint8Array, BigInt, Number, Math, Promise, URL, Response, ReadableStream, AbortController, TextEncoder, console };
  vm.createContext(ctx); vm.runInContext(s.slice(a, b) + s.slice(c, d), ctx);
  const ctrl = controls(1 << 20), ring = new SharedArrayBuffer(1 << 20), i32 = new Int32Array(ctrl, 0, 4);
  i32[1] = 1;
  await ctx.self.onmessage({ data: { gen: 1, off: 0, length: 1000000, url: 'http://x/f', headers: {}, origin: 'http://x/f', ctrl, ring, timeoutMs: 1000 } });
  assert.equal(i32[2], 2, 'the download ends as failed');
  assert.ok(calls <= 5, `${calls} requests`);
});

test('a download rides out a network that goes away, and still gives up a source that alone refuses', async () => {
  const fs = await import('node:fs'), vm = await import('node:vm');
  const s = fs.readFileSync(new URL('../sources.mjs', import.meta.url), 'utf8');
  const part = mark => { const a = s.indexOf(mark) + mark.length; return s.slice(a, s.indexOf('`;', a)); };
  const total = 1 << 20, piece = total / 2;
  const run = async ({ away, siteAnswers }) => {
    let film = 0, down = false, back = 0; const listeners = new Set();
    const fetch = async (url, o) => {
      if (url === 'http://site/') { if (down && !siteAnswers) throw new TypeError('Failed to fetch'); return new Response('', { status: 404 }); }
      film++;
      if (down) throw new TypeError('Failed to fetch');
      const from = Number(/bytes=(\d+)-/.exec(o.headers.Range)[1]);
      return new Response(new ReadableStream({ start(k) { k.enqueue(new Uint8Array(piece)); }, async pull(k) {
        if (from) { k.close(); return; }
        await new Promise(res => setTimeout(res, 50));
        down = true; k.error(new TypeError('network error'));
        if (away) setTimeout(() => { down = false; back = performance.now(); for (const go of [...listeners]) go(); }, away);
      } }, { highWaterMark: 1 }), { status: 206, headers: { 'Content-Range': `bytes ${from}-${total - 1}/${total}` } });
    };
    const self = { origin: 'http://site', navigator: { onLine: true }, postMessage() {}, close() {},
      addEventListener: (_, go) => listeners.add(go), removeEventListener: (_, go) => listeners.delete(go) };
    const ctx = { self, fetch, setTimeout, clearTimeout, performance, Atomics, BigInt64Array, Int32Array, Float64Array, Uint8Array, BigInt, Number, Math, Promise, URL, Response, ReadableStream, AbortController, AbortSignal, TextEncoder, console };
    vm.createContext(ctx); vm.runInContext(part('const BLOCK_FETCH = `') + part('const STREAM_HELPER = BLOCK_FETCH + `'), ctx);
    const ctrl = controls(4 << 20), ring = new SharedArrayBuffer(4 << 20), i32 = new Int32Array(ctrl, 0, 4), began = performance.now();
    i32[1] = 1;
    await self.onmessage({ data: { gen: 1, off: 0, length: total, url: 'http://x/f', headers: {}, origin: 'http://x/f', ctrl, ring, timeoutMs: 20000 } });
    return { state: i32[2], end: Number(new BigInt64Array(ctrl, 16, 1)[0]), film, ms: performance.now() - began, after: performance.now() - back };
  };
  const [ridden, refused] = await Promise.all([run({ away: 3700, siteAnswers: false }), run({ away: 0, siteAnswers: true })]);
  assert.equal(ridden.state, 1, 'the download goes on to the end'); assert.equal(ridden.end, total);
  assert.ok(ridden.film <= 8, `${ridden.film} requests`); // By its own clock the next attempt would come 3.8 s after the network did.
  assert.ok(ridden.after < 2000, `done ${Math.round(ridden.after)} ms after the network came back`);
  assert.equal(refused.state, 2, 'a source that alone refuses is still given up'); assert.ok(refused.ms < 20000, `${Math.round(refused.ms)} ms`);
});

test('the download takes a link sample every 0.5 s and 128 KiB of flowing bytes, and a new connection opens a run', async () => {
  const fs = await import('node:fs'), vm = await import('node:vm');
  const { LINK_FLOW_GAP_MS, LINK_MIN_SAMPLE_MS, LINK_MIN_SAMPLE_BYTES } = await import('../link-stats.mjs');
  const s = fs.readFileSync(new URL('../sources.mjs', import.meta.url), 'utf8');
  assert.match(s, new RegExp(`FLOW_GAP_MS = ${LINK_FLOW_GAP_MS}, SAMPLE_MS = ${LINK_MIN_SAMPLE_MS}, SAMPLE_BYTES = ${LINK_MIN_SAMPLE_BYTES}, LINK_CAP = 8192;`));
  assert.match(s, /\nconst LINK_CAP = 8192;/);
  const a = s.indexOf('const BLOCK_FETCH = `') + 'const BLOCK_FETCH = `'.length, b = s.indexOf('`;', a);
  const c = s.indexOf('const STREAM_HELPER = BLOCK_FETCH + `') + 'const STREAM_HELPER = BLOCK_FETCH + `'.length, d = s.indexOf('`;', c);
  const CH = 32 << 10, N = 40, total = 2 * N * CH;   // two connections of 40 chunks, one every 25 ms (about 10 Mbit/s)
  let calls = 0;
  const fetch = async (url, o) => {
    calls++;
    const from = Number(/bytes=(\d+)-/.exec(o.headers.Range)[1]);
    let n = 0;
    return new Response(new ReadableStream({ pull(k) { return new Promise(r => setTimeout(() => { if (n++ < N && from + n * CH <= total) k.enqueue(new Uint8Array(CH)); else k.close(); r(); }, 25)); } }), { status: 206, headers: { 'Content-Range': `bytes ${from}-${total - 1}/${total}` } });
  };
  const ctx = { self: { postMessage() {}, close() {} }, fetch, setTimeout, clearTimeout, performance, Atomics, BigInt64Array, Int32Array, Float64Array, Uint8Array, BigInt, Number, Math, Promise, URL, Response, ReadableStream, AbortController, TextEncoder, console };
  vm.createContext(ctx); vm.runInContext(s.slice(a, b) + s.slice(c, d), ctx);
  const ctrl = controls(8 << 20), ring = new SharedArrayBuffer(8 << 20), link = new SharedArrayBuffer(8 * (4 + 4 * 8192)), i32 = new Int32Array(ctrl, 0, 4);
  i32[1] = 1;
  await ctx.self.onmessage({ data: { gen: 1, off: 0, length: total, url: 'http://x/f', headers: {}, origin: 'http://x/f', ctrl, ring, link, timeoutMs: 5000 } });
  const L = new Float64Array(link);
  assert.equal(calls, 2, 'the first connection ends at its 40 chunks and the second reads the rest');
  assert.equal(L[1], total, 'every byte delivered is counted');
  assert.equal(L[3], 2, 'one first byte per connection');
  const samples = [];
  for (let i = 0; i < L[0]; i++) samples.push({ bytes: L[4 + 4 * i + 1], seconds: L[4 + 4 * i + 2], opens: L[4 + 4 * i + 3] });
  assert.ok(samples.length >= 2 && samples.length <= 6, `${samples.length} samples`);
  for (const x of samples) { assert.ok(x.seconds >= 0.5 && x.bytes >= 128 << 10); const mbps = x.bytes * 8 / x.seconds / 1e6; assert.ok(mbps > 5 && mbps < 14, `${mbps} Mbit/s`); }
  assert.equal(samples.filter(x => x.opens).length, 2, 'each connection opens a run');
});

test('a chunk gives its memory up once it is in the ring or the block, and a browser that cannot do so reads on', async () => {
  const fs = await import('node:fs'), vm = await import('node:vm');
  const s = fs.readFileSync(new URL('../sources.mjs', import.meta.url), 'utf8');
  const part = mark => { const a = s.indexOf(mark) + mark.length; return s.slice(a, s.indexOf('`;', a)); };
  const total = 700001, ringBytes = 256 << 10, body = Uint8Array.from({ length: total }, (_, i) => (i * 31 + (i >> 8)) & 255);
  for (const able of [true, false]) for (const block of [false, true]) {
    const chunks = [];
    const fetch = async () => {
      let at = 0;
      return { status: 206, headers: new Headers({ 'Content-Range': `bytes 0-${total - 1}/${total}` }), body: new ReadableStream({ pull(k) {
        // 90 KB and odd: some chunks are written in two pieces, around the ring's end or when it is full.
        const c = body.slice(at, at += 90001);
        if (!c.length) { k.close(); return; }
        if (!able) Object.defineProperty(c.buffer, 'transfer', { value: undefined });
        chunks.push(c); k.enqueue(c);
      } }) };
    };
    const ctx = { self: { postMessage() {}, close() {} }, fetch, setTimeout, clearTimeout, performance, URL, AbortController, TextEncoder };
    vm.createContext(ctx); vm.runInContext(part('const BLOCK_FETCH = `') + part('const STREAM_HELPER = BLOCK_FETCH + `'), ctx);
    let got;
    if (block) {
      const sab = new SharedArrayBuffer(512 + total + 3 & ~3);
      ctx.m = { sab, url: 'http://x/f', range: `bytes=0-${total - 1}`, headers: {}, timeoutMs: 5000, cap: total, head: 512 };
      await vm.runInContext('blockFetch(m)', ctx);
      assert.equal(new Int32Array(sab)[0], 1); got = Buffer.from(new Uint8Array(sab, 512, total));
    } else {
      const ctrl = controls(ringBytes), ring = new SharedArrayBuffer(ringBytes), i32 = new Int32Array(ctrl, 0, 4), big = new BigInt64Array(ctrl, 16, 3), out = Buffer.alloc(total);
      i32[1] = 1;
      let pos = 0;
      const take = setInterval(() => { const end = Number(big[0]), view = new Uint8Array(ring); for (; pos < end; pos++) out[pos] = view[pos % ringBytes]; Atomics.store(big, 1, BigInt(pos)); }, 5);
      await ctx.self.onmessage({ data: { gen: 1, off: 0, length: total, url: 'http://x/f', headers: {}, ctrl, ring, timeoutMs: 5000 } });
      await new Promise(r => setTimeout(r, 20)); clearInterval(take);
      assert.equal(i32[2], 1); got = out;
    }
    assert.equal(Buffer.compare(got, Buffer.from(body)), 0, 'byte for byte');
    assert.equal(chunks.length, 8);
    assert.ok(chunks.every(c => (c.buffer.byteLength === 0) === able), 'no chunk outlives its copy');
  }
});

test('seeking reuses the oldest RAM window and closing releases retained media', () => {
  const { s } = streamSource();
  readAt(s, 0, 4096);
  readAt(s, 14 * MB, 4096);
  const first = s.kept[0].data;
  readAt(s, 28 * MB, 4096);
  s.begin(42 * MB);
  assert.equal(s.kept.length, 2);
  assert.equal(s.kept[0].data, first);
  readAt(s, 28 * MB, 4096);
  s.worker = { terminate() {} };
  s.span = { view: new Uint8Array(200) };
  s.tail = { data: new Uint8Array(200) };
  s.close(); s.close();
  assert.deepEqual(s.kept, []);
  for (const key of ['head','tail','span','ring','ringBuf','worker','side']) assert.equal(s[key], null);
});

test('busy range requests prevent speculative growth and leave foreground reads available', () => {
  const s = new HttpRangeSource('x', { length: 10000, blockSize: 64, maxBlocks: 5, prefetch: 2, transport });
  s.helperPost = (range, cap, sab) => ({ range, sab, i32: new Int32Array(sab) });
  for (let i=0; i<s.maxBlocks; i++) s.fetchBlock(i, true);
  assert.equal(s.fetchBlock(10, true), null);
  assert.equal(s.blocks.size, s.maxBlocks);
  Atomics.store(s.blocks.get(0).i32, 0, 1);
  assert.ok(s.fetchBlock(10, false));
  assert.equal(s.blocks.size, s.maxBlocks);
});

test('a full-ring read releases enough space behind the cursor', () => {
  const { s } = streamSource();
  s.begin(10 * MB);
  readAt(s, 10 * MB, RING);
  assert.equal(Number(s.big[1]), 10 * MB);
});

test('rewind snapshots adapt to bitrate and congestion without resizing the active ring', () => {
  const s = new HttpStreamSource('http://x/y', { length: STREAM_LEN });
  s.tuneRewind(125000, 2e6);
  assert.equal(s.windowBytes,8*MB);
  s.tuneRewind(125000, 1e6);
  assert.equal(s.windowBytes,16*MB);
  s.tuneRewind(15e6, 120e6);
  assert.equal(s.windowBytes,64*MB);
  s.tuneRewind(0,null);
  assert.equal(s.windowBytes,s.R);
});

test('an MP4 with a leading movie index needs no competing tail download', () => {
  for (const [type, requests] of [['moov',0],['mdat',1]]) {
    const {s}=streamSource();
    let calls=0;
    s.side.helperPost=()=>{calls++;return {};};
    s.prepareResume();
    assert.equal(calls,0);
    s.ring.set(new TextEncoder().encode('\0\0\0\x0cftypmoov\0\0\0\x08free\0\0\0\x30'+type));
    s.read(0,new Uint8Array(4));
    s.preloadTail();
    assert.equal(calls,requests);
  }
});

test('ISO BMFF requests just the complete suffix after a known mdat, including odd and 64-bit sizes', () => {
  for (const [large, length, expected] of [
    [false, STREAM_LEN - 70281, 70281], [true, STREAM_LEN - 70281, 70281],
    [false, 0, STREAM_TAIL_PRELOAD], [true, STREAM_LEN + 8, STREAM_TAIL_PRELOAD],
    [false, STREAM_LEN - 2 * MB, STREAM_TAIL_PRELOAD],
  ]) {
    const {s, starts, sideReads} = streamSource();
    const head = new DataView(s.ring.buffer);
    head.setUint32(0, large ? 1 : length); head.setUint32(4, 0x6d646174);
    if (large) head.setBigUint64(8, BigInt(length));
    let requested;
    s.side.helperPost = (range, cap, sab) => {
      requested = range;
      const i32 = new Int32Array(sab);
      i32.set([1, 206, expected]);
      const dest = new Uint8Array(sab, 512, expected);
      for (let i = 0; i < dest.length; i++) dest[i] = streamByte(STREAM_LEN - expected + i);
      return {i32, sab};
    };
    s.side.helperWait = () => 1;
    s.read(0, new Uint8Array(16));
    assert.equal(requested, `bytes=${STREAM_LEN - expected}-${STREAM_LEN - 1}`);
    readAt(s, STREAM_LEN - expected, expected);
    assert.deepEqual(starts, [0]); assert.deepEqual(sideReads, []);
    s.close();
  }
});

test('a resumed Matroska asks once after the header, an ordinary open waits for playback', () => {
  for (const resume of [false, true]) {
    const { s, starts } = streamSource();
    const state = new Int32Array(new SharedArrayBuffer(16));
    let calls = 0;
    s.side.helperPost = () => { calls++; return { i32: state }; };
    s.ring.set([0x1a, 0x45, 0xdf, 0xa3]);
    if (resume) s.prepareResume();
    assert.equal(calls, 0);
    assert.equal(s.indexPending(), true);
    s.read(0, new Uint8Array(4));
    assert.equal(calls, Number(resume));
    s.preloadTail();
    assert.equal(calls, 1);
    assert.equal(s.indexPending(), true);
    Atomics.store(state, 0, 1);
    assert.equal(s.indexPending(), false);
    assert.deepEqual(starts, [0]);
  }
});

test('a transferred chapter header cannot alter the ring or advance a read', () => {
  const { s, starts, sideReads } = streamSource();
  const pos = s.pos;
  const bytes = s.openingBytes(256 << 10);
  assert.ok(bytes.buffer instanceof ArrayBuffer);
  assert.equal(bytes[3], streamByte(3));
  bytes[3] ^= 255;
  assert.equal(s.ring[3], streamByte(3));
  assert.equal(s.openingBytes(1 << 20), null);
  assert.equal(s.pos, pos);
  assert.deepEqual(starts, [0]);
  assert.deepEqual(sideReads, []);
  s.begin(12 * MB);
  assert.equal(s.openingBytes(256 << 10), null);
});

test('a copy to or from shared memory is exact at every alignment and past the size of its room', () => {
  const plain = Uint8Array.from({ length: 140000 }, (_, i) => (i * 31) >>> 3);
  for (let a = 0; a < 8; a++) for (const n of [5, 256, 65536, 131079]) {
    const shared = new Uint8Array(new SharedArrayBuffer(140000)), back = new Uint8Array(140000);
    copyShared(shared, a, plain, 3, n);
    copyShared(back, 1, shared, a, n);
    assert.deepEqual(back.subarray(1, 1 + n), plain.subarray(3, 3 + n));
    assert.equal(back[0] + back[1 + n], 0);
  }
});

test('headers a large picture apart copy little, near ones grow to the whole window, and a payload takes its own size', () => {
  const w = new ReadWindow(), full = ReadWindow.FULL;
  for (let k = 1; k < 5; k++) assert.equal(w.most(k * 200000, full), ReadWindow.LEAST);
  let at = 1e6, last = 0;
  for (let k = 0; k < 12; k++) { last = w.most(at, full); at += last; }
  assert.equal(last, full);
  w.payloadEnd = 2e6 + 200000;
  assert.equal(w.most(2e6, full), 200000);
  assert.equal(w.most(2e6, full + 1), full + 1);
  w.payloadEnd = 3e6 + 300;
  assert.equal(w.most(3e6, full), ReadWindow.LEAST);
});

test('a ring made smaller holds the same bytes, at once or from the next restart, and the reader never sees a byte of the wrong place', () => {
  // The helper's own arithmetic: a byte lies at its distance from the start of the download, round the size in use.
  for (const from of [0, 10 * MB]) for (const before of [MB, 3 * MB]) {
    const s = new HttpStreamSource('http://x/y', { length: STREAM_LEN, ringBytes: RING });
    let m = null, end = 0;
    const starts = [], size = () => new Int32Array(m.ctrl, 64, 1), big = () => new BigInt64Array(m.ctrl, 16);
    const fill = to => { const ring = new Uint8Array(m.ring); for (; end < to; end++) ring[(end - m.off) % size()[0]] = streamByte(end); big()[0] = BigInt(end); };
    s.attach({ postMessage(x) {
      if (x.fit !== undefined) { if (x.fit && end - m.off <= x.fit) size()[0] = x.fit; return; }
      if (x.off === undefined) return;
      m = x; end = x.off; starts.push(x.off); fill(x.off + 512 * 1024);
    }, terminate() {} }, { read() { return 0; }, close() {} }).begin(from);
    fill(from + before);
    s.fitRing(2 * MB);
    const now = before <= 2 * MB;
    assert.equal(s.stats().ringBytes, now ? 2 * MB : RING);
    for (let off = from; off < from + 6 * MB; off += 64 << 10) { fill(Math.max(end, Math.min(Number(big()[1]) + size()[0], off + MB))); readAt(s, off, 64 << 10); }
    assert.equal(starts.length, 1);
    readAt(s, 28 * MB, 4096); fill(29.5 * MB);
    assert.equal(s.stats().ringBytes, 2 * MB);
    assert.equal(s.kept.length, 0, 'no copy for a jump back on this route');
    s.fitRing(0);                                 // the canvas: the whole ring again, from the next restart
    readAt(s, 18 * MB, 4096);
    assert.equal(s.stats().ringBytes, RING);
    assert.equal(s.kept.length, 1);
    s.close();
  }
});

test('the hold of an opening never leaves a read waiting: far into the file, and for an index larger than the hold', () => {
  const hold = MB;   // a quarter of the ring, as 16 MiB is of 64
  for (const [off, n] of [[0.9 * MB | 0, 256 << 10], [3 * MB, 800 << 10], [6 * MB, 4096], [0, 3.5 * MB], [2 * MB, 2 * MB]]) {
    const s = new HttpStreamSource('http://x/y', { length: STREAM_LEN, ringBytes: RING });
    let m = null, end = 0, limit = hold, asked = 0;
    const pump = () => {   // the helper's rule: no further than the limit past the place the reader published
      const ring = new Uint8Array(m.ring), big = new BigInt64Array(m.ctrl, 16), to = Number(big[1]) + Math.min(limit, RING);
      for (; end < to; end++) ring[(end - m.off) % RING] = streamByte(end);
      big[0] = BigInt(end);
    };
    s.attach({ postMessage(x) { if (x.fit !== undefined) limit = RING; else if (x.off !== undefined) { m = x; end = x.off; pump(); } }, terminate() {} }, { read() { return 0; }, close() {} });
    s.hold = hold;
    s.begin(0);
    s.interrupt = () => { pump(); if (++asked > 5) throw new Error('waits for bytes that cannot come'); return false; };
    for (let at = 0; at < off; at += 512 << 10) { asked = 0; readAt(s, at, 4096); }
    asked = 0; readAt(s, off, n);
    s.close();
  }
});

test('a full ring asks nothing of the clock: the reader that has to wait wakes the download at once, a slow one within 0.3 s', async () => {
  const fs = await import('node:fs'), vm = await import('node:vm');
  const s = fs.readFileSync(new URL('../sources.mjs', import.meta.url), 'utf8');
  const part = n => { const a = s.indexOf(n) + n.length; return s.slice(a, s.indexOf('`;', a)); };
  const CH = 64 << 10, total = 64 * CH, R = 16 * CH;
  const fetch = async () => { let n = 0; return new Response(new ReadableStream({ pull(k) { if (n++ < 64) k.enqueue(new Uint8Array(CH)); else k.close(); } }), { status: 206, headers: { 'Content-Range': `bytes 0-${total - 1}/${total}` } }); };
  let timers = 0;
  const later = (f, ms) => { if (ms <= 300) timers++; return setTimeout(f, ms); };
  const ctx = { self: { postMessage() {}, close() {} }, fetch, setTimeout: later, clearTimeout, performance, Atomics, BigInt64Array, Int32Array, Float64Array, Uint8Array, BigInt, Number, Math, Promise, URL, Response, ReadableStream, AbortController, TextEncoder, console };
  vm.createContext(ctx); vm.runInContext(part('const BLOCK_FETCH = `') + part('const STREAM_HELPER = BLOCK_FETCH + `'), ctx);
  const ctrl = controls(R), i32 = new Int32Array(ctrl, 0, 4), big = new BigInt64Array(ctrl, 16, 3), sleep = ms => new Promise(r => setTimeout(r, ms));
  i32[1] = 1;
  const done = ctx.self.onmessage({ data: { gen: 1, off: 0, length: total, url: 'http://x/f', headers: {}, origin: 'http://x/f', ctrl, ring: new SharedArrayBuffer(R), timeoutMs: 5000 } });
  await sleep(150);
  assert.equal(Number(big[0]), R, 'no further than the ring');
  timers = 0;
  Atomics.store(big, 1, BigInt(4 * CH));                       // what HttpStreamSource.read does before it waits
  const t0 = performance.now();
  Atomics.add(i32, 0, 1); Atomics.notify(i32, 0);
  while (Number(Atomics.load(big, 0)) < R + 4 * CH && performance.now() - t0 < 1000) await sleep(1);
  assert.ok(performance.now() - t0 < 100, 'woken by the reader');
  Atomics.store(big, 1, BigInt(6 * CH));                       // a reader that finds its bytes says nothing
  await sleep(450);
  assert.equal(Number(big[0]), R + 6 * CH);
  assert.equal(timers, 0);
  Atomics.store(i32, 1, 2); Atomics.add(i32, 0, 1); Atomics.notify(i32, 0);
  await done;
});
