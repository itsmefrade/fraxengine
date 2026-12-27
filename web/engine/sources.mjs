// SPDX-License-Identifier: LGPL-3.0-only
// Synchronous byte sources for the Rust demuxer (`aether_host_read` must answer synchronously).
//
//   Blob/File in a Worker  -> FileReaderSync (no copy of the whole file)
//   {url} in a Worker      -> one continuous download into a shared ring (HttpStreamSource) where SharedArrayBuffer
//                             exists; otherwise Range requests into a block cache (HttpRangeSource: a helper Worker
//                             fetches, this thread blocks in Atomics.wait; synchronous XHR as the last fallback)
//   Uint8Array / ArrayBuffer, Blob off a Worker, Node Blob -> whole file in memory
//   {path, maxBytes?} in Node -> fs.readSync (maxBytes exposes only a leading window of a big file)
//
// Every source exposes `length` and `read(offset, dest: Uint8Array) -> bytes written`.

const IS_WORKER = typeof WorkerGlobalScope !== 'undefined' && typeof self !== 'undefined' && self instanceof WorkerGlobalScope;
export const sourceTrace = { mark: null };   // set by the demux worker: named points of the opening timeline
const HEAD = 512;   // bytes of a request's shared buffer before the body: status words, then the Content-Range text at byte 64
const IS_NODE = typeof process !== 'undefined' && !!process.versions?.node && !IS_WORKER;

export class MemorySource {
  constructor(bytes) {
    this.bytes = bytes instanceof ArrayBuffer ? new Uint8Array(bytes) : bytes;
    this.length = this.bytes.byteLength;
  }
  read(offset, dest) {
    const n = Math.max(0, Math.min(dest.length, this.length - offset));
    if (n > 0) dest.set(this.bytes.subarray(offset, offset + n));
    return n;
  }
  close() {}
}

export class BlobSyncSource {
  constructor(blob) {
    this.blob = blob;
    this.length = blob.size;
    this.reader = new FileReaderSync();
  }
  read(offset, dest) {
    const n = Math.max(0, Math.min(dest.length, this.length - offset));
    if (n === 0) return 0;
    const buf = this.reader.readAsArrayBuffer(this.blob.slice(offset, offset + n));
    dest.set(new Uint8Array(buf));
    return buf.byteLength;
  }
  close() {}
}

export class NodeFileSource {
  constructor(path, fs, maxBytes = Infinity) {
    this.fs = fs;
    this.fd = fs.openSync(path, 'r');
    this.length = Math.min(fs.fstatSync(this.fd).size, maxBytes);
  }
  read(offset, dest) {
    let total = 0;
    const want = Math.max(0, Math.min(dest.length, this.length - offset));
    while (total < want) {
      const n = this.fs.readSync(this.fd, dest, total, want - total, offset + total);
      if (n === 0) break;
      total += n;
    }
    return total;
  }
  close() { try { this.fs.closeSync(this.fd); } catch { /* already closed */ } }
}

/** The file size a Content-Range names (`bytes a-b/total`), or null when it names none. A 206 whose total differs from the
 * size being read is another file: a debrid host serves one file from several nodes under different ETags, never under
 * different sizes (AetherEngine's If-Range guard with the size as the validator). */
export function rangeTotal(contentRange) {
  const m = /\/(\d+)\s*$/.exec(contentRange || '');
  return m ? Number(m[1]) : null;
}
export function sameFile(contentRange, length) {
  const total = rangeTotal(contentRange);
  return !length || total === null || total === length;
}

// Some cross-origin hosts hide Content-Range. When exposed, verify the
// position as well as the total before taking even a partial jump span.
function receivedRange(e, start, count, length) {
  if (e.i32[1] !== 206) return false;
  if (!e.i32[3]) return true;
  const cr = new TextDecoder().decode(new Uint8Array(e.sab).slice(64, 64 + e.i32[3]));
  return describesRange(cr, start, count, length);
}

function describesRange(cr, start, count, length) {
  if (!cr) return true; // cross-origin response with a hidden Content-Range
  const m = /^bytes\s+(\d+)-(\d+)\/(\d+|\*)$/i.exec(cr.trim());
  return !!m && Number(m[1]) === start && Number(m[2]) === start + count - 1 && sameFile(cr, length);
}

/**
 * Copies `n` bytes between typed arrays of which one is over a SharedArrayBuffer. V8 copies shared memory a word at a time, and
 * a byte at a time when source and destination are not aligned alike: 4 instructions a byte against 0.2 for plain memory. A film's
 * bytes land at any offset, so every copy took the slow way. Through plain memory aligned like the shared side it is 0.9.
 * The download's own writes stay direct: the network's chunks measured no slower that way.
 */
export function copyShared(dst, di, src, si, n) {
  if (n < 256) { dst.set(src.subarray(si, si + n), di); return; }
  const room = 65536, plain = globalThis.fraxCopyRoom ??= new Uint8Array(room + 8);
  const shared = typeof SharedArrayBuffer !== 'undefined' && dst.buffer instanceof SharedArrayBuffer ? dst.byteOffset + di : src.byteOffset + si;
  for (let k = 0; k < n; k += room) {
    const m = Math.min(room, n - k), at = (shared + k) & 7;
    plain.set(src.subarray(si + k, si + k + m), at);
    dst.set(plain.subarray(at, at + m), di + k);
  }
}

// Runs in the helper Worker: one range fetch per message, aborted by a timer that covers the body as well. Requests overlap (a
// prefetch is in flight while the next read is served), each with its own shared buffer. The body is written into the shared buffer
// chunk by chunk, with no intermediate ArrayBuffer.
// State word 0 of the shared buffer: 0 pending, 1 done, 2 failed, 3 timed out. Word 4 counts the body bytes written so far (notified
// on every chunk and at the end), so a reader can take the front of a long request before the rest has come (prefetchSpan).
const BLOCK_FETCH = `
async function blockFetch(m) {
  const i32 = new Int32Array(m.sab), u8 = new Uint8Array(m.sab);
  const ac = new AbortController();
  const timer = setTimeout(() => ac.abort(), m.timeoutMs);
  let state = 2;
  try {
    const r = await fetch(m.url, { headers: { ...m.headers, Range: m.range }, signal: ac.signal, redirect: m.expectedRange ? 'error' : 'follow' });
    i32[1] = r.status;
    const cr = r.headers.get('Content-Range') || '';
    const crb = new TextEncoder().encode(cr).slice(0, 400);
    u8.set(crb, 64); i32[3] = crb.length;
    const exact = !m.expectedRange || (cr.trim().toLowerCase() === m.expectedRange && Number(r.headers.get('Content-Length')) <= m.cap);
    if (r.status === 206 && exact) {
      const rd = r.body.getReader();
      let off = 0, fits = true;
      for (;;) {
        const { done, value } = await rd.read();
        if (done) break;
        if (off + value.length > m.cap) { fits = false; try { await rd.cancel(); } catch {} break; }
        u8.set(value, m.head + off); off += value.length;
        value.buffer.transfer?.(0);   // as in the long download
        Atomics.store(i32, 4, off); Atomics.notify(i32, 4);
      }
      if (fits) { i32[2] = off; state = 1; }
    } else { try { await r.body?.cancel(); } catch {} i32[2] = 0; state = 1; }
  } catch (err) { state = ac.signal.aborted ? 3 : 2; }
  clearTimeout(timer);
  Atomics.store(i32, 0, state); Atomics.notify(i32, 0); Atomics.notify(i32, 4);
  self.postMessage('done');
}
`;
const HELPER_SOURCE = BLOCK_FETCH + `
self.postMessage('ready');
self.onmessage = e => {
  const m = e.data;
  if (m.quit) { self.close(); return; }
  blockFetch(m);
};
`;

/**
 * HTTP Range source for Workers. The Rust demuxer reads in small windows (256 KiB) at a mostly
 * sequential pace, so a block cache of `blockSize` aligned blocks with LRU eviction turns that into
 * few requests. `transport` replaces the network. Blocks come from a helper Worker's fetch while this thread blocks in
 * Atomics.wait (synchronous XHR without SharedArrayBuffer), which is why this only works in a Worker.
 */
function helperFromScript(script) {
  const url = URL.createObjectURL(new Blob([script], { type: 'text/javascript' }));
  try { return new Worker(url); }
  finally { URL.revokeObjectURL(url); }
}

export class HttpRangeSource {
  constructor(url, { blockSize = 1024 * 1024, maxBlocks = 32, headers = {}, length = null, transport = null, timeoutMs = 20000, helper = true, prefetch = 2, sharedHelper = null } = {}) {
    if (!transport) {
      if (typeof XMLHttpRequest === 'undefined') throw new Error('HTTP sources need XMLHttpRequest (browser Worker)');
      if (!IS_WORKER) throw new Error('openDemuxer({url}) must run inside a dedicated Worker (synchronous XHR is not allowed on the main thread)');
    }
    this.transport = transport;
    this.timeoutMs = timeoutMs;
    this.useHelper = !transport && helper && typeof SharedArrayBuffer !== 'undefined' && typeof Worker !== 'undefined' && typeof Blob !== 'undefined' && typeof URL?.createObjectURL === 'function';
    this.helperWorker = sharedHelper;   // already warm (its owner runs the first fetch): no boot and no warm-up request here
    this.ownsHelper = !sharedHelper;
    this.url = String(url);
    this.blockSize = blockSize;
    this.maxBlocks = Math.max(maxBlocks, prefetch + 3);   // the block in use and the prefetched ones must never evict each other
    this.headers = headers;
    this.blocks = new Map(); // block index -> {data: Uint8Array | null (still in flight), sab, i32, deadline}; insertion order = LRU order
    this.prefetchDepth = prefetch;
    this.lastBlock = -2;     // the block the previous read ended in: a read that continues from it is sequential
    this.requests = 0;
    this.bytesFetched = 0;
    this.length = length;
    // With the helper, the length probe waits for start() (the helper cannot boot while this thread blocks); otherwise probe now.
    if (this.length == null && !this.useHelper) this.length = this.probeLength();
  }

  /** Boots the helper Worker (it cannot start while this thread is blocked in Atomics.wait) and probes the length. Without SharedArrayBuffer or Worker it only probes. */
  async start() {
    if (this.useHelper && !this.helperWorker) {
      let w;
      try {
        w = helperFromScript(HELPER_SOURCE);
        await new Promise((resolve, reject) => {
          const t = setTimeout(() => reject(new Error('helper boot timeout')), 5000);
          w.onmessage = () => { clearTimeout(t); resolve(); };
          w.onerror = e => { clearTimeout(t); reject(new Error(e.message || 'helper error')); };
        });
        // The first fetch of a nested Worker needs this thread's event loop (measured: a blocking wait on it hangs), so one request
        // is awaited asynchronously here before any blocking read happens.
        const sab = new SharedArrayBuffer(512 + 64);
        const done = new Promise((resolve, reject) => {
          const t = setTimeout(() => reject(new Error('helper warm-up timeout')), this.timeoutMs + 2000);
          w.onmessage = () => { clearTimeout(t); resolve(); };
        });
        w.postMessage({ sab, url: this.url, range: 'bytes=0-0', headers: this.headers, timeoutMs: this.timeoutMs, cap: 64, head: 512 });
        await done;
        w.onmessage = w.onerror = null;
        this.helperWorker = w;
      } catch (e) { w?.terminate(); this.useHelper = false; this.helperError = String(e && e.message || e); }   // sync XHR (with xhr.timeout where honoured) is the fallback
    }
    try { if (this.length == null) this.length = this.probeLength(); }
    catch (error) { this.close(); throw error; }
    return this;
  }

  xhr(range) {
    if (this.transport) {
      // Injected synchronous transport (tests, other runtimes): (url, range, headers) -> {status, contentRange, body}
      this.requests++;
      const r = this.transport(this.url, range, this.headers);
      return { status: r.status, response: r.body, getResponseHeader: () => r.contentRange ?? null };
    }
    if (this.useHelper && this.helperWorker) {
      // Only the length probe comes through here with the helper on (blocks go through fetchBlock): a few bytes, a small buffer.
      const e = this.helperPost(range, 64, new SharedArrayBuffer(HEAD + 64));
      const r = this.helperWait(e);
      this.requests++;
      const u8 = new Uint8Array(e.sab);
      const contentRange = e.i32[3] ? new TextDecoder().decode(u8.slice(64, 64 + e.i32[3])) : null;
      return { status: e.i32[1], response: u8.slice(HEAD, HEAD + e.i32[2]).buffer, getResponseHeader: () => contentRange };
    }
    const x = new XMLHttpRequest();
    x.open('GET', this.url, false);
    try { x.timeout = this.timeoutMs; } catch { /* not settable for sync XHR in some engines; the helper path is the reliable bound */ }
    x.responseType = 'arraybuffer';
    for (const [k, v] of Object.entries(this.headers)) x.setRequestHeader(k, v);
    x.setRequestHeader('Range', range);
    try { x.send(); } catch (e) { if (this.helperError) throw new Error(`${e.message} (helper off: ${this.helperError})`); throw e; }
    this.requests++;
    return x;
  }

  /**
   * Bounded blocking requests. A synchronous XHR in a Worker can ignore xhr.timeout (a server that stalls after the first byte then
   * blocks the thread for the browser's own limit, 60 s in Chrome), so the fetch runs in a helper Worker with an AbortController and a
   * timer, and this thread blocks on Atomics.wait over a SharedArrayBuffer with a bound of its own. Each block owns one buffer for as
   * long as it is cached, so a block is a view on it (no per-request allocation, no copy out of it) and the buffer is recycled when
   * the block is evicted.
   */
  helperPost(range, cap, sab, timeoutMs = this.timeoutMs, expectedRange) {
    const i32 = new Int32Array(sab);
    Atomics.store(i32, 0, 0);
    this.helperWorker.postMessage({ sab, url: this.url, range, headers: this.headers, timeoutMs, expectedRange, cap, head: HEAD });
    return { sab, i32, range, deadline: performance.now() + timeoutMs + 2000, data: null };
  }

  readResident(offset, dest) {
    const bytes = this.blocks.get(Math.floor(offset / this.blockSize))?.data;
    const start = offset % this.blockSize;
    if (!bytes || start + dest.length > bytes.length) return -1;
    dest.set(bytes.subarray(start, start + dest.length));
    return dest.length;
  }

  // An optional Matroska probe gets one deadline across all chunks. Never wait on synchronous XHR,
  // evict a playback block, retry a refused range or terminate a shared helper on this deadline.
  durationReader(timeoutMs = 1000, stream = null) {
    const { length, url } = this, deadline = performance.now() + Math.min(1000, timeoutMs, this.timeoutMs);
    const stopped = () => performance.now() >= deadline || this.url !== url || this.length !== length ||
      (stream && (stream.url !== url || stream.length !== length || stream.interrupt?.()));
    let remaining = 8 << 20;
    return (offset, dest) => {
      const size = dest.length;
      if (stopped() || !Number.isSafeInteger(offset) || offset < 0 || offset + size > length || size > remaining) return -1;
      const block = this.blocks.get(Math.floor(offset / this.blockSize))?.data, within = offset % this.blockSize;
      if (block && within + size <= block.length) {
        dest.set(block.subarray(within, within + size));
        return size;
      }
      if (!this.helperWorker) return -1;
      const suffix = stream?.tail?.expected ?? STREAM_TAIL_PRELOAD;
      const tail = offset >= length - suffix && stream?.tail?.e;
      const count = tail ? suffix : size;
      const start = tail ? length - count : offset;
      const expected = `bytes ${start}-${start + count - 1}/${length}`;
      const e = tail || this.helperPost(`bytes=${start}-${start + count - 1}`, count,
        new SharedArrayBuffer(HEAD + Math.ceil(count / 4) * 4), Math.max(1, Math.ceil(deadline - performance.now())), expected);
      if (!tail) { remaining -= count; this.requests++; }
      while (Atomics.load(e.i32, 0) === 0) {
        if (stopped()) return -1;
        Atomics.wait(e.i32, 0, 0, Math.min(50, deadline - performance.now()));
      }
      if (stopped() || Atomics.load(e.i32, 0) !== 1 || e.i32[1] !== 206 || e.i32[2] !== count) return -1;
      const range = new TextDecoder().decode(new Uint8Array(e.sab).slice(64, 64 + e.i32[3]));
      if (range.trim().toLowerCase() !== expected) return -1;
      if (!tail) this.bytesFetched += count;
      dest.set(new Uint8Array(e.sab, HEAD + offset - start, size));
      return size;
    };
  }

  // Waits for a posted request; throws on a timeout or a failed request.
  helperWait(e) {
    const left = Math.max(1, e.deadline - performance.now());
    const r = Atomics.wait(e.i32, 0, 0, left);
    const state = Atomics.load(e.i32, 0);
    if (r === 'timed-out' || state === 0) {
      this.dropHelper();   // the helper itself is stuck: it cannot be trusted with another request
      throw new Error(`HTTP source: no response within ${Math.round(this.timeoutMs / 1000)} s (${e.range})`);
    }
    // 3: the helper's own timer aborted the fetch; 2: network error. The helper stays usable for the next request.
    if (state === 3) throw new Error(`HTTP source: no response within ${Math.round(this.timeoutMs / 1000)} s (${e.range})`);
    if (state === 2) throw new Error(`HTTP source: request failed (${e.range})`);
    return state;
  }

  // Starts the fetch of block i into a recycled (or new) buffer without waiting for it.
  fetchBlock(i, prefetched = false) {
    let sab = null;
    if (this.blocks.size >= this.maxBlocks) {
      // Evict the least recently used block that is done; its buffer is the one reused.
      // (a prefetch that finished unawaited counts as done: nobody else will ever release its buffer)
      // never the block being served: read() has not copied it yet (prefetches left in flight by a seek can make it the oldest done one)
      for (const [k, v] of this.blocks) if (k !== this.serving && (v.data || Atomics.load(v.i32, 0) !== 0)) { this.blocks.delete(k); sab = v.sab; break; }
    }
    // A seek can leave every slot busy. Never grow the cache for speculation.
    if (!sab && prefetched && this.blocks.size >= this.maxBlocks) return null;
    sab ??= new SharedArrayBuffer(HEAD + this.blockSize + 16);
    const start = i * this.blockSize;
    const end = Math.min(this.length, start + this.blockSize) - 1;
    const e = this.helperPost(`bytes=${start}-${end}`, this.blockSize + 16, sab);
    e.start = start;
    e.expected = end - start + 1;
    e.prefetched = prefetched;
    this.blocks.set(i, e);
    return e;
  }

  // The block's bytes once its request has finished.
  finishBlock(e) {
    if (e.data) return e.data;
    this.helperWait(e);
    if (e.i32[1] !== 206) { for (const [k, v] of this.blocks) if (v === e) this.blocks.delete(k); throw new Error(`HTTP source: range ${e.range} gave status ${e.i32[1]}`); }
    const cr = e.i32[3] ? new TextDecoder().decode(new Uint8Array(e.sab).slice(64, 64 + e.i32[3])) : '';
    if (!sameFile(cr, this.length)) { for (const [k, v] of this.blocks) if (v === e) this.blocks.delete(k); throw new Error(`HTTP source: range ${e.range} answered for another file (${rangeTotal(cr)} bytes, reading ${this.length})`); }
    if (e.i32[2] !== e.expected || !describesRange(cr, e.start, e.expected, this.length)) {
      for (const [k, v] of this.blocks) if (v === e) this.blocks.delete(k);
      throw new Error(`HTTP source: incomplete or misplaced range ${e.range}`);
    }
    e.data = new Uint8Array(e.sab, HEAD, e.i32[2]);
    this.bytesFetched += e.data.length;
    this.requests++;
    return e.data;
  }

  dropHelper() {
    for (const [k, v] of this.blocks) if (!v.data && v.sab) this.blocks.delete(k);   // in flight: never completes
    const w = this.helperWorker; this.helperWorker = null;
    if (w && this.ownsHelper) { try { w.postMessage({ quit: true }); } catch { /* gone */ } w.terminate(); }
  }

  probeLength() {
    const x = this.xhr('bytes=0-0');
    if (x.status === 206) {
      const m = /\/(\d+)\s*$/.exec(x.getResponseHeader('Content-Range') || '');
      if (m) return Number(m[1]);
      throw new Error('HTTP source: 206 without a usable Content-Range');
    }
    if (x.status === 200) throw new Error('HTTP source: server ignored the Range header');
    throw new Error(`HTTP source: status ${x.status}`);
  }

  block(i) {
    this.serving = i;
    const hit = this.blocks.get(i);
    if (hit) {
      this.blocks.delete(i); this.blocks.set(i, hit);
      try {
        const data = hit.data ?? this.finishBlock(hit);
        this.afterBlock(i);
        return data;
      } catch (err) {
        // A prefetch that failed (a network blip nobody was waiting for) gets one fresh request; a failed demand read is final.
        this.blocks.delete(i);
        if (!hit.prefetched || !this.helperWorker) throw err;
      }
    }
    if (this.useHelper && this.helperWorker) {
      const data = this.finishBlock(this.fetchBlock(i));
      this.afterBlock(i);
      return data;
    }
    const start = i * this.blockSize;
    const end = Math.min(this.length, start + this.blockSize) - 1;
    const x = this.xhr(`bytes=${start}-${end}`);
    if (x.status !== 206) throw new Error(`HTTP source: range ${start}-${end} gave status ${x.status}`);
    if (!sameFile(x.getResponseHeader('Content-Range'), this.length)) throw new Error(`HTTP source: range ${start}-${end} answered for another file (${rangeTotal(x.getResponseHeader('Content-Range'))} bytes, reading ${this.length})`);
    const b = new Uint8Array(x.response);
    if (b.length !== end - start + 1 || !describesRange(x.getResponseHeader('Content-Range'), start, b.length, this.length))
      throw new Error(`HTTP source: incomplete or misplaced range ${start}-${end}`);
    this.bytesFetched += b.length;
    this.blocks.set(i, { data: b });
    while (this.blocks.size > this.maxBlocks) this.blocks.delete(this.blocks.keys().next().value);
    this.lastBlock = i;
    return b;
  }

  // Sequential reads (the demuxer's usual pace) get the next blocks requested while the current one is being parsed, so the
  // blocking wait on a block shrinks to the part the network had not finished.
  afterBlock(i) {
    const sequential = i === this.lastBlock || i === this.lastBlock + 1;
    this.lastBlock = i;
    if (!sequential || !this.helperWorker) return;
    for (let k = 1; k <= this.prefetchDepth; k++) {
      const n = i + k;
      if (n * this.blockSize >= this.length) break;
      if (!this.blocks.has(n) && !this.fetchBlock(n, true)) break;
    }
  }

  read(offset, dest) {
    let done = 0;
    while (done < dest.length && offset + done < this.length) {
      const pos = offset + done;
      const b = this.block(Math.floor(pos / this.blockSize));
      const within = pos % this.blockSize;
      const n = Math.min(dest.length - done, b.length - within);
      if (n <= 0) break;
      copyShared(dest, done, b, within, n);
      done += n;
    }
    return done;
  }
  close() { this.blocks.clear(); this.dropHelper(); }
}

// Remote media as one continuous download into a ring, the way a native player reads it. A separate request per block pays the
// first-byte wait of a distant CDN (300 to 700 ms measured) every time: on a simulated CDN with 500 ms and a 90 Mbit/s link the
// 1 MiB blocks delivered 2 MiB/s (16 Mbit/s) and a 73 Mbit/s remux played a third of real time. The ring also is the network cushion:
// it fills ahead of the demuxer, so demux reads return at once and only an empty ring blocks. The ring is 64 MiB, a quarter of it
// kept behind the reader: the whole ring ends up resident, and at 256 MiB the page renderer measured 800 to 808 MB on a 4K HEVC
// remux against 283 MB for the plain element on the same file. 48 MiB ahead is 5 s of an 80 Mbit/s remux and 20 s of a 20 Mbit/s
// file; the element route buffers a further 20 s of its own in the SourceBuffer. A read outside what the ring holds restarts the download there (a seek); metadata in the last megabytes of the file
// (Matroska cues, an MP4 moov) goes through a small block cache so that reading it does not throw the download away.
const STREAM_TAIL_BYTES = 32 << 20;
export const STREAM_RING_BYTES = 64 << 20;
const LINK_CAP = 8192;                  // link samples kept (0.5 s each while the file flows: about an hour of steady download)

// The download publishes a complete sample before advancing the count.
// A warm reader and the active demuxer can each take their own snapshot.
export function linkWindow(view, from = 0) {
  const n = view?.[0] || 0, samples = [];
  for (let i = Math.max(from, n - LINK_CAP); i < n; i++) {
    const at = 4 + 4 * (i % LINK_CAP);
    samples.push({ atMs: view[at], bytes: view[at + 1], seconds: view[at + 2], opensRun: view[at + 3] === 1 });
  }
  return { next: n, samples };
}
const HOLD_AHEAD = 0.125;               // share of an opening's hold that is always ahead of the read
const STREAM_KEEP_BEHIND = 0.25;        // share of the ring kept behind the reader, so a short step back needs no new request (a restart on the CDN measured 1 to 5.6 s)
const STREAM_FORWARD_GAP = 8 << 20;     // a jump this small is waited for instead of restarting the download
export const STREAM_TAIL_PRELOAD = 1 << 20;    // one request for the end of the file: Matroska Cues and an MP4 moov usually sit in the last megabytes
const STREAM_HEAD_KEEP = 2 << 20;       // of the file's first bytes, copied once before the download can overwrite them or moves away from them
const KEPT_WINDOW = STREAM_RING_BYTES, KEPT_WINDOWS = 2;   // copies of the ring's window kept at a restart, for a jump back
const STREAM_BACK_MARGIN = 128 << 10;  // a restart begins this far before the read: demuxers step back a little after a seek. 1 MiB here cost 0.4 to 1.2 s (the CDN starts slowly: 8 to 25 Mbit/s for the first megabyte)
const STREAM_WRITE_END = 0, STREAM_READ_POS = 1, STREAM_START = 2;   // BigInt64 slots: end of the data, the reader's position, where this download began
const STREAM_TICK = 0, STREAM_GEN = 1, STREAM_STATE = 2;             // Int32 slots: bumped on every write, the download's generation, its state
const STREAM_RUNNING = 0, STREAM_ENDED = 1, STREAM_FAILED = 2;

// Runs in a helper Worker. A connection that breaks or stalls is resumed where it stopped (the buffered bytes stay); only attempts
// without any progress count against the limit. The end of the data is published with a compare-exchange, so a download superseded by
// a seek in the middle of a write cannot move the new one's end.
const STREAM_HELPER = BLOCK_FETCH + `
const FIRST_BYTE_MS = 5000, MIN_PROGRESS = 64 * 1024;
function busyDelay(field) {
  const value = field?.trim() || '';
  const delay = /^[0-9]+$/.test(value) ? Number(value) * 1000 : Date.parse(value) - Date.now();
  return Number.isNaN(delay) ? 1000 : Math.max(250, delay);
}
const FLOW_GAP_MS = 500, SAMPLE_MS = 500, SAMPLE_BYTES = 131072, LINK_CAP = 8192;   // link-stats.mjs LINK_FLOW_GAP_MS, LINK_MIN_SAMPLE_*; LINK_CAP below
let ac = null, fillLimit = 0, hold = 0;   // hold: the same, until the player has said how large the ring is to be
let wakeFill = null;   // ends the wait on a full ring: more room was given than the reader's position says
self.postMessage('ready');
const NETWORK_WAIT_MS = 60000;
const networkGone = async () => {
  if (self.navigator?.onLine === false) return true;
  if (!/^https?:/.test(self.origin || '')) return false;
  // Any answer at all, an error page too, says the network is there and only the source is not.
  try { await fetch(self.origin + '/', { method: 'HEAD', cache: 'no-store', signal: AbortSignal.timeout(4000) }); return false; }
  catch { return true; }
};
const networkBack = ms => new Promise(done => {
  const go = () => { clearTimeout(timer); self.removeEventListener?.('online', go); done(); };
  const timer = setTimeout(go, ms);
  self.addEventListener?.('online', go);
});
self.onmessage = async e => {
  const m = e.data;
  if (m.quit) { ac?.abort(); self.close(); return; }
  if (m.setLimit !== undefined) { fillLimit = m.setLimit; wakeFill?.(); return; }
  if (m.fit !== undefined) {   // HttpStreamSource.fitRing: here, between two writes, so that no byte is written under both sizes
    hold = 0;
    const b = new BigInt64Array(m.ctrl, 16);
    if (m.fit && Number(Atomics.load(b, 0) - Atomics.load(b, 2)) <= m.fit) Atomics.store(new Int32Array(m.ctrl, 64, 1), 0, m.fit);
    wakeFill?.();
    return;
  }
  if (m.sab) { blockFetch(m); return; }
  if (m.limit !== undefined) fillLimit = m.limit;
  if (m.hold !== undefined) hold = m.hold;
  ac?.abort();
  const big = new BigInt64Array(m.ctrl, 16), i32 = new Int32Array(m.ctrl, 0, 4), ring = new Uint8Array(m.ring), size = new Int32Array(m.ctrl, 64, 1);
  const live = () => Atomics.load(i32, 1) === m.gen;
  wakeFill = () => { Atomics.add(i32, 0, 1); Atomics.notify(i32, 0); };
  // When this download's response and its first body bytes came (absolute ms), for the seek timeline. Slot 0 is the reader's: the request.
  const times = new Float64Array(m.ctrl, 40, 3), stamp = k => { if (live() && !times[k]) times[k] = performance.timeOrigin + performance.now(); };
  const finish = s => { if (live()) { Atomics.store(i32, 2, s); Atomics.add(i32, 0, 1); Atomics.notify(i32, 0); } };
  let end = m.off, told = false, quick = 0, stalls = 0, total = m.length, url = m.url, headers = m.headers, probed = !m.probe, reorigin = !m.origin || m.origin === m.url;
  const origin = m.origin || m.url, originHeaders = m.origin ? m.originHeaders : m.headers;
  let busyAt = -1;
  const probeDeadline = performance.now() + m.timeoutMs;
  const tell = () => { if (!told) { told = true; self.postMessage('started'); } };
  // Retry a stalled first byte once. The next attempt gets the full timeout.
  // The opening request keeps its own budget, and the wait while the ring is full is never cut.
  let quickOpen = true, early = false;
  let linkT = 0, linkB = 0;   // i32[3]: the link in kbit/s, bytes since the first ones of this attempt (not its wait for the first byte, not while the ring is full)
  // The link samples (link-stats.mjs): a run of deliveries with no gap over 0.5 s, taken every 0.5 s and 128 KiB. A new connection
  // and every wait (ring full, a stall) open a new run, which may still be its ramp. L: [samples written, bytes delivered, last
  // first-byte ms, first bytes counted], then LINK_CAP samples of [end (absolute ms), bytes, seconds, opens a run].
  const L = m.link ? new Float64Array(m.link) : null;
  let flowStart = 0, flowLast = 0, flowBytes = 0, flowOpens = true;
  let downAt = 0, downs = 0;   // when the network went, and the attempts made without it
  while (live()) {
    linkT = 0; flowLast = 0;
    let answered = false;
    const asked = performance.now();
    let firstChunk = true;
    const before = end, attempt = ac = new AbortController();
    let stalled = false, timer = 0;
    // One timer for the attempt, looked at when it runs out: a new one for each piece of the body cost more than writing the piece.
    let beat = 0, watching = false;
    const watch = ms => { timer = setTimeout(() => {
      const left = beat + m.timeoutMs - performance.now();
      if (left > 0) watch(left); else { stalled = true; attempt.abort(); }
    }, ms); };
    const arm = () => { beat = performance.now(); if (!watching) { watching = true; clearTimeout(timer); watch(m.timeoutMs); } };
    const drop = rd => { clearTimeout(timer); rd.cancel().catch(() => {}); };
    try {
      if (quickOpen && probed) { clearTimeout(timer); timer = setTimeout(() => { early = true; attempt.abort(); }, FIRST_BYTE_MS); } else arm();
      // Keep cookies out of long-running range requests, including retries after a redirect.
      const r = await fetch(url, { headers: { ...headers, Range: 'bytes=' + end + '-' }, signal: attempt.signal, credentials: 'omit' });
      answered = true; downAt = downs = 0;
      stamp(1);
      if (!live()) { clearTimeout(timer); try { await r.body?.cancel(); } catch {} return; }
      // Renewing a signed address or probing the size again does not clear
      // a rate limit. Allow one short delay at this byte, within the open
      // deadline, and leave longer outages to the player's recovery path.
      if (r.status === 429 || r.status === 503) {
        clearTimeout(timer);
        const delay = busyDelay(r.headers.get('Retry-After'));
        try { await r.body?.cancel(); } catch {}
        if (!live()) return;
        const remaining = probed ? m.timeoutMs : probeDeadline - performance.now();
        if (busyAt === end || delay > 4000 || delay >= remaining) {
          if (!probed) self.postMessage({ head: { status: r.status, size: 0 } });
          else { tell(); finish(2); }
          return;
        }
        busyAt = end;
        await new Promise(res => setTimeout(res, delay));
        continue;
      }
      const contentRange = (r.headers.get('Content-Range') || '').trim();
      const range = /^bytes +([0-9]+)-([0-9]+)[/]([0-9]+|[*])$/i.exec(contentRange);
      const positioned = !contentRange || (range && Number(range[1]) === end && Number(range[2]) >= end);
      if (!probed) {
        // The opening request doubles as the size probe: the file size comes from Content-Range, or from the Content-Length of this open-ended range when a CDN hides Content-Range.
        probed = true;
        const cr = Number(range?.[3]);
        total = r.status === 206 && positioned ? cr || Number(r.headers.get('Content-Length')) || m.sizeHint || 0 : 0;
        if (!Number.isSafeInteger(total) || total <= 0 || (range && Number(range[2]) >= total)) total = 0;
        const landed = r.redirected && r.url ? r.url : null;
        self.postMessage({ head: { status: r.status, size: total, url: landed } });
        if (!total) { clearTimeout(timer); try { await r.body?.cancel(); } catch {} return; }
        if (landed) { url = landed; reorigin = url === origin; if (new URL(landed).origin !== new URL(m.url).origin) headers = {}; }
      }
      // An expired or replaced file can refuse a perfectly valid offset.
      // Only a matching length at the actual end is an EOF. Otherwise the
      // viewer should get recovery, never an automatic next episode.
      const unsatisfied = r.status === 416 && /^bytes +[*][/]([0-9]+)$/i.exec(contentRange);
      if (unsatisfied && total > 0 && end === total && Number(unsatisfied[1]) === total) {
        clearTimeout(timer); try { await r.body?.cancel(); } catch {} tell(); finish(1); return;
      }
      if (r.status !== 206) {
        try { await r.body?.cancel(); } catch {}
        // A restart (every jump back past the ring) goes to the address the first request was sent on, a signed CDN link that can
        // expire or refuse a new connection while the old one closes. The file's own address gives a fresh one; a busy answer is retried.
        if (!reorigin) { clearTimeout(timer); reorigin = true; url = origin; headers = originHeaders || {}; continue; }
        if ([408, 429, 500, 502, 503, 504].includes(r.status)) throw 'retry';
        throw 'fatal';
      }
      // A 206 for another size is another file (a different node's copy, or a link that now names something else): its bytes
      // are not placed where this file's go. The CDN target is dropped for the file's own address; a source that keeps
      // answering with the other size fails rather than splicing two files together.
      const named = range && range[3] !== '*' ? Number(range[3]) : total;
      const limit = range ? Number(range[2]) + 1 : total;
      if (!positioned || named !== total || limit > total) {
        try { await r.body?.cancel(); } catch {}
        if (!reorigin) { clearTimeout(timer); reorigin = true; url = origin; headers = originHeaders || {}; continue; }
        throw 'fatal';
      }
      tell();
      const rd = r.body.getReader();
      for (;;) {
        const { done, value } = await rd.read();
        arm();
        if (!live()) { drop(rd); return; }
        if (done) break;
        if (end + value.length > limit) { drop(rd); throw 'fatal'; }
        stamp(2);
        if (L) {
          const now = performance.now();
          L[1] += value.length;
          if (firstChunk) { firstChunk = false; L[2] = now - asked; L[3] += 1; }
          if (!flowLast || now - flowLast > FLOW_GAP_MS) { flowStart = now; flowBytes = 0; flowOpens = true; } else flowBytes += value.length;
          flowLast = now;
          if (now - flowStart >= SAMPLE_MS && flowBytes >= SAMPLE_BYTES) {
            const n = L[0], at = 4 + 4 * (n % LINK_CAP);
            L[at] = performance.timeOrigin + now; L[at + 1] = flowBytes; L[at + 2] = (now - flowStart) / 1000; L[at + 3] = flowOpens ? 1 : 0;
            L[0] = n + 1;
            flowOpens = false; flowStart = now; flowBytes = 0;
          }
        }
        let v = value;
        while (v.length) {
          const tick = Atomics.load(i32, 0);   // before the room is looked at: a reader that moves after this ends the wait below at once
          const R = Atomics.load(size, 0), at = (end - m.off) % R;
          const room = Math.min(R, fillLimit || R, hold || R) - (end - Number(Atomics.load(big, 1)));
          if (room <= 0) {   // ring full: not reading holds the server back through the connection's own flow control
            // A link that fills the ring inside its first 400 ms was never measured, and the film was buffered as over an unknown one.
            const ms = performance.now() - linkT;
            if (linkT && ms >= 50 && end - linkB >= 2097152 && !Atomics.load(i32, 3)) Atomics.store(i32, 3, Math.round((end - linkB) * 8 / ms));
            linkT = 0;
            // Then a MiB at a time, not what each 20 ms of film freed: 50 wake-ups a second for as long as the film plays. A read
            // larger than what is held may be waiting for less than that, so no longer than 0.3 s.
            // The reader bumps the tick when it has to wait and the player when it gives more room (wakeFill), so nothing is asked
            // for in between: the look every 50 ms was 20 wake-ups a second. Without waitAsync it stays.
            if (Atomics.waitAsync) {
              await Atomics.waitAsync(i32, 0, tick, 300).value;
              if (!live()) { drop(rd); return; }
            } else for (let i = 0; i < 6; i++) {
              await new Promise(res => setTimeout(res, 50));
              if (!live()) { drop(rd); return; }
              if (Math.min(R, fillLimit || R, hold || R) - (end - Number(Atomics.load(big, 1))) >= 1048576) break;
            }
            arm();
            continue;
          }
          const n = Math.min(v.length, room, R - at);
          ring.set(v.subarray(0, n), at);
          const prev = BigInt(end);
          end += n; v = v.subarray(n);
          const now = performance.now();
          if (!linkT) { linkT = now; linkB = end; }
          else if (now - linkT >= 400) {
            const sample = (end - linkB) * 8 / (now - linkT), prev = Atomics.load(i32, 3);
            const weight = sample < prev ? .75 : .2;
            Atomics.store(i32, 3, Math.round(prev ? prev + weight * (sample - prev) : sample));
            linkT = now; linkB = end;
          }
          if (Atomics.compareExchange(big, 0, prev, BigInt(end)) !== prev) { drop(rd); return; }
          Atomics.add(i32, 0, 1); Atomics.notify(i32, 0);
        }
        // All of it is in the ring: its memory goes now. Left to a collection, 42 MB of read chunks stood here through a 5 Mbit/s film.
        value.buffer.transfer?.(0);
      }
      clearTimeout(timer);
      if (end >= total) { finish(1); return; }
      // A CDN may cap an open-ended range. Reaching that exact boundary
      // is a successful transfer. Keep the slow/no-progress guard for tiny
      // or truncated bodies, but don't stall 200 ms between full chunks.
      if (range && end === limit && end - before > MIN_PROGRESS) {
        quick = stalls = 0; quickOpen = true;
        continue;
      }
    } catch (err) {
      clearTimeout(timer);
      if (!probed) { self.postMessage({ head: { status: 0 } }); return; }
      if (err === 'fatal') { tell(); finish(2); return; }
      // Refused at once with no answer: a source that is gone, or the device's own network (a Wi-Fi change, a VPN coming
      // back). The four quick attempts below last two seconds, and a film with minutes held ended there. While the page's
      // own site cannot be reached either, the download waits for the network as AetherEngine's reader does, about a minute.
      if (!answered && !stalled && !early && await networkGone()) {
        const now = performance.now();
        if (!downAt) downAt = now;
        if (now - downAt < NETWORK_WAIT_MS) { await networkBack(Math.min(8000, 500 * 2 ** downs++)); continue; }
      }
    }
    if (!live()) return;
    if (early) { early = false; quickOpen = false; if (end === before) continue; }
    // A connection that ends after a few bytes is no progress (upstream AetherEngine 7.71.2): a source that sends 20 bytes and
    // closes was retried at once, for ever. Under 64 KiB counts as an attempt without progress, with the same backoff.
    if (end - before > MIN_PROGRESS) { quick = 0; stalls = 0; quickOpen = true; } else if (stalled) stalls++; else quick++;
    if (stalls >= 2 || quick >= 4) { tell(); finish(2); return; }
    await new Promise(res => setTimeout(res, 200 * (quick + 1)));
  }
};
`;

/** Thrown out of a read that was waiting for the download when the reader's owner asked for the wait to end (a seek). */
export class ReadInterrupted extends Error {
  constructor() { super('read interrupted'); this.name = 'ReadInterrupted'; }
}

// Inspect top-level boxes only. Strings in ftyp brands or mdat payloads
// cannot establish that a movie index is already arriving sequentially.
export function frontMovieIndex(head) {
  return movieIndexWindow(head, Number.MAX_SAFE_INTEGER) === 0;
}

function movieIndexWindow(head, length) {
  const view = new DataView(head.buffer, head.byteOffset, head.byteLength);
  for (let at = 0; at + 8 <= head.byteLength;) {
    const type = view.getUint32(at + 4);
    let size = view.getUint32(at);
    if (size === 1) {
      if (at + 16 > head.byteLength) break;
      size = Number(view.getBigUint64(at + 8));
      if (!Number.isSafeInteger(size) || size < 16) break;
    }
    if (size < 8 || size > length - at) break;
    if (type === 0x6d6f6f76) return 0; // moov comes first
    if (type === 0x6d646174) {
      // The complete suffix after mdat includes a trailing moov, even if
      // another box intervenes. Never narrow a large or unknown suffix.
      const rest = length - at - size;
      return rest >= 8 && rest <= STREAM_TAIL_PRELOAD ? rest : null;
    }
    if (type !== 0x66747970 && type !== 0x66726565 && type !== 0x77696465) break;
    at += size;
  }
  return null;
}

/**
 * How much of the Rust reader's window (`BufferedSource`, 256 KiB) to copy for Matroska. It asks for a whole window even for a
 * block's header, takes any shorter answer, and asks again for what is missing. A 4K film's pictures are about as large as the
 * window, so each header and each sound packet between them copied one that nothing else read: 2.4 bytes for each byte of film.
 * Headers: 4 KiB, doubled while the next one lies near, as in files with small blocks. Payloads: their own size, and for a small one
 * some of what follows it.
 */
export class ReadWindow {
  static FULL = 256 << 10;
  static LEAST = 4 << 10;
  payloadEnd = 0;   // set by the demuxer while it fetches a payload of a known place
  end = 0;
  size = ReadWindow.LEAST;
  most(offset, length) {
    if (length > ReadWindow.FULL) return length;   // read past the window, straight into the packet
    if (this.payloadEnd) {
      const rest = this.payloadEnd - offset;
      return rest >= 32 << 10 ? rest : Math.max(ReadWindow.LEAST, 8 * rest);
    }
    const near = Math.abs(offset - this.end) <= 2 * this.size;
    this.size = near ? Math.min(ReadWindow.FULL, 2 * this.size) : ReadWindow.LEAST;
    this.end = offset + this.size;
    return this.size;
  }
}

export class HttpStreamSource {
  constructor(url, { length, headers = {}, ringBytes = STREAM_RING_BYTES, timeoutMs = 20000 } = {}) {
    this.url = String(url); this.length = length; this.headers = headers; this.ringBytes = this.fit = ringBytes; this.hold = 0; this.behind = 0; this.keepWindows = true; this.timeoutMs = timeoutMs;
    this.restarts = 0; this.waitMs = 0; this.slowWaits = 0; this.pos = 0; this.sideReads = 0; this.head = null; this.headReads = 0; this.span = null; this.spanReads = 0; this.kept = []; this.held = 0;
    // Set by the owner to a function that says whether a read still waiting for data should give up (see #waitFor).
    this.interrupt = null;
  }

  // The part of the ring in use: all of it unless fitRing made it smaller.
  get R() { return this.size ? Atomics.load(this.size, 0) : this.ringBytes; }
  get keepBehind() { return this.behind ? Math.min(this.behind, Math.floor(this.R * 0.85)) : Math.floor(this.R * STREAM_KEEP_BEHIND); }

  /**
   * How much of the ring playback needs, once the player knows. The memory of the rest is never touched, so it costs nothing.
   * `behind`: bytes of it kept behind the reader, a quarter of it when not given.
   * `bytes`: for an element that buffers the film itself (net-policy.js elementRing); it takes effect at once while no more than that has
   * been downloaded since the last restart (the hold given to open() sees to it), otherwise at the next restart. It also ends the
   * copies kept for a jump back: the ring's cursor is a whole SourceBuffer ahead of the picture there, so they never held the
   * place left (none of four jumps was served from them, for 128 MB). 0: the whole ring and the copies, as without this call.
   */
  fitRing(bytes = 0, behind = 0) {
    this.hold = 0; this.behind = bytes > 0 ? behind : 0;
    this.fit = bytes > 0 ? Math.min(this.ringBytes, Math.max(1 << 20, bytes)) : this.ringBytes;
    this.keepWindows = !(bytes > 0);
    if (!this.keepWindows) this.kept = [];
    this.worker?.postMessage({ fit: this.fit < this.ringBytes ? this.fit : 0, ctrl: this.ctrl });
  }

  // The shared state; separate from start() so a test can drive the reader with a stand-in for the download.
  attach(worker, side) {
    this.ctrl = new SharedArrayBuffer(16 + 3 * 8 + 3 * 8 + 8);
    this.ringBuf = new SharedArrayBuffer(this.ringBytes);
    this.size = new Int32Array(this.ctrl, 64, 1);
    this.size[0] = this.fit;
    this.i32 = new Int32Array(this.ctrl, 0, 4);
    this.big = new BigInt64Array(this.ctrl, 16, 3);
    this.times = new Float64Array(this.ctrl, 40, 3);   // request, response, first body bytes of the current download (absolute ms)
    // The download's link samples (the helper writes them; see STREAM_HELPER), kept across restarts for the session's account.
    this.linkBuf = new SharedArrayBuffer(8 * (4 + 4 * LINK_CAP));
    this.link = new Float64Array(this.linkBuf);
    this.ring = new Uint8Array(this.ringBuf);
    this.worker = worker; this.side = side;
    return this;
  }

  begin(off) { this.#begin(off); }

  /**
   * One request instead of a size probe, a helper warm-up and a separate start of the download: the open-ended range that starts the
   * download also says how big the file is (the file's tail, Cues or moov, is asked for later by preloadTail). Over a CDN with 500 ms
   * to the first byte that is 1.5 s less before the first header byte. Anything unusual (no 206, no size, CORS, a timeout) returns null and
   * the caller takes the probing path, which reports the reason.
   */
  static async open(url, { headers = {}, size = null, ringBytes = STREAM_RING_BYTES, timeoutMs = 20000, fillLimit = 0, hold = 0 } = {}) {
    let w;
    try { w = helperFromScript(STREAM_HELPER); } catch { return null; }
    const s = new HttpStreamSource(url, { length: 0, headers, ringBytes, timeoutMs });
    s.attach(w, new HttpRangeSource(url, { length: 0, headers, blockSize: 1 << 20, maxBlocks: 16, prefetch: 3, timeoutMs, sharedHelper: w }));
    const head = new Promise(resolve => {
      const t = setTimeout(() => resolve(null), timeoutMs + 2000);
      w.onmessage = e => { if (e.data?.head) { clearTimeout(t); resolve(e.data.head); } };
      w.onerror = () => { clearTimeout(t); resolve(null); };
    });
    s.fillCapped = fillLimit > 0; s.hold = hold;
    s.#begin(0, { probe: true, sizeHint: size, limit: fillLimit, hold });
    sourceTrace.mark?.('open-request');
    const h = await head;
    if (h?.status === 429 || h?.status === 503) { s.close(); throw new Error('HTTP source: media server busy (' + h.status + ')'); }
    if (!h || h.status !== 206 || !h.size) { s.close(); return null; }
    sourceTrace.mark?.('open-response');
    w.onmessage = w.onerror = null;
    s.length = s.side.length = h.size;
    if (h.url) {
      s.originUrl = url; s.originHeaders = s.headers;
      s.url = s.side.url = h.url;
      if (new URL(h.url).origin !== new URL(url).origin) s.headers = s.side.headers = {};
    }
    return s;
  }

  async start() {
    const w = helperFromScript(STREAM_HELPER);
    let side, timer;
    try {
      this.attach(w, null);
      const response = (timeout, label) => new Promise((resolve, reject) => {
        timer = setTimeout(() => reject(new Error(label)), timeout);
        w.onmessage = () => { clearTimeout(timer); resolve(); };
        w.onerror = e => { clearTimeout(timer); reject(new Error(e.message || 'stream helper error')); };
      });
      await response(5000, 'stream helper boot timeout');
      sourceTrace.mark?.('stream-helper-boot');
      // Both first fetches must return before the first blocking read.
      const started = response(this.timeoutMs + 5000, 'stream first response timeout');
      this.#begin(0);
      side = new HttpRangeSource(this.url, { length: this.length, headers: this.headers, blockSize: 1 << 20, maxBlocks: 16, prefetch: 1, timeoutMs: this.timeoutMs }).start();
      const [s] = await Promise.all([side, started.then(() => sourceTrace.mark?.('stream-first-response'))]);
      sourceTrace.mark?.('side-helper-warm');
      this.side = s;
      return this;
    } catch (error) {
      if (this.worker !== w) w.terminate();
      this.close();
      void side?.then(s => s.close(), () => {});
      throw error;
    } finally {
      clearTimeout(timer);
      w.onmessage = w.onerror = null;
    }
  }

  #begin(off, extra = null) {
    if (this.big && this.keepWindows) this.#keepWindow();
    const gen = Atomics.add(this.i32, STREAM_GEN, 1) + 1;
    Atomics.store(this.i32, STREAM_STATE, STREAM_RUNNING);
    Atomics.store(this.big, STREAM_START, BigInt(off));
    Atomics.store(this.big, STREAM_READ_POS, BigInt(off));
    Atomics.store(this.big, STREAM_WRITE_END, BigInt(off));
    Atomics.store(this.size, 0, this.fit);
    this.times[1] = this.times[2] = 0; this.times[0] = performance.timeOrigin + performance.now();
    this.worker.postMessage({ gen, off, length: this.length, url: this.url, headers: this.headers, origin: this.originUrl, originHeaders: this.originHeaders, ctrl: this.ctrl, ring: this.ringBuf, link: this.linkBuf, timeoutMs: this.timeoutMs, ...extra });
  }

  #end() { return Number(Atomics.load(this.big, STREAM_WRITE_END)); }
  // Bytes lie in the ring by their distance from where this download began, so its size can change before it has gone round once.
  #slot(offset, R) { return (offset - Number(Atomics.load(this.big, STREAM_START))) % R; }
  #low() { return Math.max(Number(Atomics.load(this.big, STREAM_START)), this.#end() - this.R); }

  // Copy only a complete, resident prefix. Never move the playback cursor, start a request or expose the ring.
  openingBytes(bytes) {
    const n = Math.min(bytes, this.length);
    if (!Number.isSafeInteger(n) || n <= 0 || n > (256 << 10)) return null;
    if (this.head?.length >= n) return new Uint8Array(this.head.subarray(0, n));
    if (!this.ring || this.#low() !== 0 || this.#end() < n) return null;
    const copy = new Uint8Array(this.ring.subarray(0, n));
    return this.#low() === 0 ? copy : null;
  }

  readResident(offset, dest) {
    const end = offset + dest.length;
    if (this.head && end <= this.head.length) {
      dest.set(this.head.subarray(offset, end));
      return dest.length;
    }
    if (this.ring && offset >= this.#low() && end <= this.#end()) {
      const R = this.R, at = this.#slot(offset, R), first = Math.min(dest.length, R - at);
      copyShared(dest, 0, this.ring, at, first);
      if (dest.length > first) copyShared(dest, first, this.ring, 0, dest.length - first);
      if (offset >= this.#low()) return dest.length;
    }
    const kept = this.kept.find(k => offset >= k.start && end <= k.start + k.data.length);
    if (!kept) return this.side?.readResident?.(offset, dest) ?? -1;
    dest.set(kept.data.subarray(offset - kept.start, end - kept.start));
    return dest.length;
  }

  prepareResume() { this.resumeIndex = true; }

  // A viewer jump should not wait a second for the stream to cross a small
  // gap if a fresh range is demonstrably cheaper. Allow two first-byte
  // waits plus the restart margin. Unknown links keep the sequential policy.
  setSeeking(active, landing) {
    this.landing = active && Number.isSafeInteger(landing) && landing > 0 && landing < this.length
      ? landing : null;
    this.seekGap = null;
    if (!active || !this.link?.[3] || this.fillCapped) return;
    const kbps = Atomics.load(this.i32, 3), firstMs = this.link[2];
    if (!(kbps > 0 && firstMs > 0)) return;
    this.seekGap = this.#forwardGap(kbps, firstMs);
  }

  #forwardGap(kbps, firstMs) {
    return Math.min(STREAM_FORWARD_GAP, STREAM_BACK_MARGIN + kbps * Math.max(250, 2 * firstMs) / 8);
  }

  #nearLanding(offset, want) {
    return this.landing != null && offset <= this.landing + STREAM_BACK_MARGIN
      && offset + want > this.landing - STREAM_BACK_MARGIN;
  }
  indexPending() { return !this.tailAsked || !!(this.tail && !this.tail.data && Atomics.load(this.tail.e.i32, 0) === 0); }

  // A metadata read inside the 8 MiB forward gap must not wait for the linear download or
  // publish a new consumer position. Use available ring bytes, then only the bounded side reader.
  durationReader(timeoutMs) {
    const { url, length } = this;
    const side = this.side?.durationReader?.(timeoutMs, this);
    return (offset, dest) => {
      if (this.interrupt?.() || this.url !== url || this.length !== length) return -1;
      if (offset >= this.#low() && offset + dest.length <= this.#end()) {
        const R = this.R, at = this.#slot(offset, R), first = Math.min(dest.length, R - at);
        copyShared(dest, 0, this.ring, at, first);
        if (dest.length > first) copyShared(dest, first, this.ring, 0, dest.length - first);
        if (offset >= this.#low()) return dest.length;
      }
      return side?.(offset, dest) ?? -1;
    };
  }

  // The demuxer's buffered source can use a short refill. Its record reads
  // remain exact. Keep the first window intact for container sniffing and
  // shared chapter metadata, and retain the public full-read contract.
  // `most` is how much of the window is worth copying (ReadWindow): where the bytes come from is decided for the whole window.
  readWindow(offset, dest, most = Infinity) { return this.read(offset, dest, offset > 0, most); }

  read(offset, dest, partial = false, most = Infinity) {
    const want = Math.min(dest.length, this.length - offset);
    if (want <= 0) return 0;
    if (want > this.R) {
      let done = 0;
      while (done < want) {
        const n = this.read(offset + done, dest.subarray(done, Math.min(want, done + this.R)));
        if (n <= 0) break;
        done += n;
      }
      return done;
    }
    // A jump's span is read once where an element buffers the film itself: well past it, its memory (up to 32 MiB) goes. Elsewhere a
    // step back after the jump lands in it, so it stays until the next one.
    if (!this.keepWindows && this.span?.continued && this.span.done && offset > this.span.start + this.span.want + this.keepBehind) this.span = null;
    const forwardGap = this.seekGap ?? STREAM_FORWARD_GAP;
    if (offset < this.#low() || offset > this.#end() + forwardGap) {
      if (this.head && offset + want <= this.head.length) { dest.set(this.head.subarray(offset, offset + want), 0); this.headReads++; return want; }
      // A jump back (or forward again) into a window kept from before an earlier restart: served from its copy, and the
      // download goes on where that copy ends.
      const kept = this.kept.find(k => offset >= k.start && offset < k.start + k.data.length);
      if (kept) {
        const after = kept.start + kept.data.length;
        // Stop at the snapshot boundary. The demuxer's next read can then
        // continue on the connection already started at that exact byte.
        const n = Math.min(want, after - offset);
        dest.set(kept.data.subarray(offset - kept.start, offset - kept.start + n), 0);
        this.held++;
        if (after < this.length && !(this.#low() <= after && after <= this.#end() + forwardGap)) {
          // Saving the departing ring must not evict the one now in use.
          if (this.kept[0] !== kept) this.kept.unshift(...this.kept.splice(this.kept.indexOf(kept), 1));
          sourceTrace.mark?.(`kept ${(offset / 1e9).toFixed(3)}G, download from ${(after / 1e9).toFixed(3)}G`);
          this.restarts++; this.#begin(after);
        }
        this.pos = offset + n;
        return n;
      }
      // A jump read ahead while its button was offered (prefetchSpan): served from there, and the download goes on where the
      // span ends, so the picture comes without waiting for a new connection's first bytes. The span may still be arriving: a
      // read waits for its own bytes only, and one that runs past the span's end takes the part inside it (the rest comes
      // from the download that goes on there).
      const span = this.#spanFor(offset, want);
      if (span) {
        const n = Math.min(want, span.start + span.want - offset);
        copyShared(dest, 0, span.view, offset - span.start, n);
        this.spanReads++;
        const after = span.start + span.want;
        if (!span.continued && after < this.length && !(this.#low() <= after && after <= this.#end() + forwardGap)) {
          span.continued = true; this.#keepHead(); this.restarts++;
          sourceTrace.mark?.(`span ${(span.start / 1e9).toFixed(3)}G, download from ${(after / 1e9).toFixed(3)}G`);
          this.#begin(after);
        }
        this.pos = offset + n;
        return n;
      }
      // Cues and moov belong on the side reader, even during a seek. A known video key
      // in that same region belongs on the main connection, including on short files.
      // Give interleaved sound just before the key the normal restart margin too.
      const landing = this.#nearLanding(offset, want);
      if (offset >= this.length - STREAM_TAIL_BYTES && !landing) {
        this.sideReads++;
        this.preloadTail();
        const t = this.#tailData();
        if (t && offset >= t.start && offset + want <= t.start + t.data.length) { copyShared(dest, 0, t.data, offset - t.start, want); return want; }
        return this.side.read(offset, dest);
      }
      this.#keepHead();
      this.restarts++;
      if (this.restarts <= 32) sourceTrace.mark?.(`restart ${(offset / 1e9).toFixed(3)}G low ${(this.#low() / 1e9).toFixed(3)} end ${(this.#end() / 1e9).toFixed(3)}`);
      this.#begin(Math.max(0, offset - STREAM_BACK_MARGIN));
    }
    // Under a read-ahead cap the download counts from here, so what is kept behind must not use up the cap: a reader 16 MiB past a restart would wait for ever
    // Leave room for the complete requested block. Keeping a full quarter-ring
    // behind a large read could leave producer and consumer waiting on each other.
    // Under the hold of an opening the same: what is read must fit in it (an MP4's index can be 20 MB in one read), or it ends here.
    const held = this.hold * (1 - HOLD_AHEAD);
    if (this.hold && want > held) { this.hold = 0; this.worker.postMessage({ fit: 0, ctrl: this.ctrl }); }
    const room = (this.hold ? held : this.R) - want;
    const readPos = Math.max(this.#low(), offset - (this.fillCapped ? 0 : Math.min(this.keepBehind, Math.max(0, room))));
    // The download may write up to one ring past this position. Once that passes the ring's size the file's first bytes are
    // overwritten, so their copy is taken now (with a 64 MiB ring that is 16 MiB into a file, long before the first seek).
    if (readPos > 0) this.#keepHead();
    Atomics.store(this.big, STREAM_READ_POS, BigInt(readPos));
    const required = partial ? 1 : want;
    this.pos = offset + required;
    if (this.#end() < offset + required) {
      // A capped warm is also free to measure here. Its read position
      // has just been published at the key, so filling cannot pause in
      // the gap. The cap still applies to bytes after the landing.
      const measure = this.seekGap == null && this.#nearLanding(offset, want)
        && offset > this.#end() + STREAM_BACK_MARGIN;
      if (!this.#waitFor(offset + required, measure ? offset : null)) return this.read(offset, dest, partial, most);
    }
    const n = Math.min(want, this.#end() - offset, partial ? most : want);
    if (n <= 0) return 0;
    this.pos = offset + n;
    const R = this.R, at = this.#slot(offset, R), first = Math.min(n, R - at);
    copyShared(dest, 0, this.ring, at, first);
    if (n > first) copyShared(dest, first, this.ring, 0, n - first);
    // A read behind the last one starts below the position the download was told to keep: it may have been overwritten while
    // it was copied. Then the bytes are fetched again (the ring no longer holds them, so this restarts the download there).
    if (offset < this.#low()) return this.read(offset, dest, partial, most);
    // A fast-start MP4 already has its index in the head. A speculative
    // second download would take half a constrained link from playback.
    if (offset === 0 && !this.tailAsked) {
      this.movieSuffix = movieIndexWindow(this.ring.subarray(0, Math.min(this.#end(), 4096)), this.length);
      if (this.movieSuffix === 0) this.tailAsked = true; // explicit tail reads still use the range cache
    }
    // Anything but Matroska may keep what it needs to start at the end of the file (an MP4 moov), so its tail is asked for with the
    // first bytes. Matroska starts from the head alone and only a seek reads its Cues: there the tail waits for preloadTail().
    if (offset === 0 && n >= 4 && !this.tailAsked && (this.resumeIndex || !(dest[0] === 0x1a && dest[1] === 0x45 && dest[2] === 0xdf && dest[3] === 0xa3))) this.preloadTail();
    return n;
  }

  // The first bytes of the file survive the first restart. A Matroska file with attachments in front of its first cluster (10 MB of
  // subtitle fonts measured) makes the header parse jump over them, which restarts the download there; the demuxer then goes back to
  // the header when playback is positioned, and without this copy that was two more restarts (0.56 to 0.66 s each on a distant server).
  #keepHead() {
    if (this.head || Number(Atomics.load(this.big, STREAM_START)) !== 0 || this.#end() > this.R) return;
    const n = Math.min(this.#end(), STREAM_HEAD_KEEP, this.R);
    if (n > 0) { const head = new Uint8Array(n); copyShared(head, 0, this.ring, 0, n); this.head = head; }
  }

  // The file tail in one request of its own, at most once. An explicit range: a suffix range is not CORS-safelisted (a preflight,
  // and servers that do not list Range refuse it). The first frame must not wait for it or share the link with it unless the
  // container needs it to start, so the player calls this once playback has its first packet, and a read in the tail calls it.
  preloadTail() {
    const size = this.length;
    if (this.tailAsked || !size) return;
    this.tailAsked = true;
    if (size <= STREAM_TAIL_PRELOAD || typeof this.side?.helperPost !== 'function') return;
    const bytes = this.movieSuffix ?? STREAM_TAIL_PRELOAD;
    const buffer = new SharedArrayBuffer(HEAD + Math.ceil(bytes / 4) * 4 + 16);
    this.tail = { expected: bytes, e: this.side.helperPost(`bytes=${size - bytes}-${size - 1}`, bytes + 16, buffer), data: null, start: 0 };
  }

  // Keep the active ring fixed so an in-flight read never loses space.
  // Quantize the two spare windows to reuse their allocations across jumps.
  tuneRewind(bytesPerSecond, linkBps) {
    if (!(bytesPerSecond > 0 && Number.isFinite(bytesPerSecond))) return;
    const seconds = linkBps && linkBps < 12 * bytesPerSecond ? 90 : 45;
    const target = Math.max(8 << 20, bytesPerSecond * seconds);
    this.windowBytes = Math.min(this.R, KEPT_WINDOW, 2 ** Math.ceil(Math.log2(target)));
  }

  // Before a restart what the ring holds is copied aside: the restart overwrites it within seconds, and a jump back to where the
  // viewer was then needs no request. Prefer the region behind the read cursor
  // because the demuxer may run well ahead of the presented picture.
  #keepWindow() {
    if (!this.ring) return;
    const low = this.#low(), end = this.#end(), at = Math.min(Math.max(this.pos, low), end);
    const size = this.windowBytes || KEPT_WINDOW;
    const from = Math.max(low, Math.min(end - size, at - Math.floor(size * .75)));
    const to = Math.min(end, from + size);
    if (to - from < (1 << 20)) return;
    // Reuse a displaced window only after removing it from the readable set.
    // At steady state this avoids allocating a third 64 MiB snapshot on each jump.
    const keep = this.kept.filter(w => w.start + w.data.length <= from || w.start >= to).slice(0, KEPT_WINDOWS - 1);
    const spare = this.kept.find(w => !keep.includes(w) && w.data.length === to - from);
    this.kept = keep;
    const data = spare?.data ?? new Uint8Array(to - from), R = this.R;
    for (let k = from; k < to;) { const slot = this.#slot(k, R), n = Math.min(to - k, R - slot); copyShared(data, k - from, this.ring, slot, n); k += n; }
    // The download may have wrapped while the snapshot was being copied.
    if (from >= this.#low()) this.kept.unshift({ start: from, data });
  }

  /** Reads `bytes` from `offset` ahead, on the side helper, for a jump the viewer may make (a Skip Intro button on screen):
   *  a read that falls inside it is served from it and the download restarts at its end. One span is kept; a new one replaces it. */
  prefetchSpan(offset, bytes) {
    if (!(offset >= 0) || !(bytes > 0) || typeof this.side?.helperPost !== 'function') return false;
    const end = Math.min(this.length, offset + bytes);
    if (end <= offset || (this.span && this.span.start === offset && this.span.want === end - offset)) return false;
    if (this.covers(offset, end)) return false;
    const n = end - offset;
    // The helper's status words are an Int32Array over the buffer: its length is a multiple of 4.
    const room = (HEAD + n + 16 + 3) & ~3;
    this.span = { e: this.side.helperPost(`bytes=${offset}-${end - 1}`, n + 16, new SharedArrayBuffer(room)), view: null, done: false, checked: false, start: offset, want: n, continued: false };
    sourceTrace.mark?.(`span-ask ${(offset / 1e9).toFixed(3)}G ${(n / 1e6).toFixed(1)}MB`);
    return true;
  }

  /** Confirm a speculative jump without blocking the demux loop. A real seek can still consume
   *  partial bytes via #spanFor while this waits. Only the owner of the same span may discard it. */
  async prepareJump(offset, bytes) {
    const end = Math.min(this.length, offset + bytes);
    if (!(offset >= 0 && end > offset)) return false;
    if (this.covers(offset, end)) return true;
    this.prefetchSpan(offset, bytes);
    const span = this.span;
    if (!span || span.start !== offset || span.want !== end - offset) return false;
    const { i32 } = span.e;
    const until = performance.now() + this.timeoutMs + 2000;
    while (this.span === span && Atomics.load(i32, 0) === 0) {
      const left = until - performance.now();
      if (left <= 0) return false;
      if (typeof Atomics.waitAsync === 'function') await Atomics.waitAsync(i32, 0, 0, Math.min(left, 500)).value;
      else await new Promise(resolve => setTimeout(resolve, 100));
    }
    if (this.span !== span) return false;
    // The state is final. Reuse the playback reader's 206, length and file checks without a wait.
    return !!this.#spanFor(offset, span.want);
  }

  // The span when `offset` lies in it and the bytes from there to `offset + want` (or to the span's end) have come as a 206 for this
  // file; null otherwise (it is then dropped, and the read restarts the download as without it). Waits like a read of the
  // download: as long as bytes keep coming, and no longer than its owner lets it (`interrupt`).
  #spanFor(offset, want) {
    const sp = this.span;
    if (!sp || offset < sp.start || offset >= sp.start + sp.want) return null;
    if (sp.done) return sp;
    const e = sp.e, need = Math.min(offset + want, sp.start + sp.want) - sp.start, bound = 2 * this.timeoutMs + 5000, t0 = performance.now();
    const fine = () => {
      if (sp.checked) return true;
      return (sp.checked = receivedRange(e, sp.start, sp.want, this.length));
    };
    let last = Atomics.load(e.i32, 4), deadline = t0 + bound;
    try {
      for (;;) {
        const state = Atomics.load(e.i32, 0);
        if (state !== 0) {
          if (state !== 1 || !fine() || e.i32[2] !== sp.want) throw new Error('unexpected');
          sp.done = true;
          break;
        }
        const got = Atomics.load(e.i32, 4);
        if (got >= need) { if (!fine()) throw new Error('unexpected'); break; }
        if (this.interrupt?.()) { this.waitMs += performance.now() - t0; throw new ReadInterrupted(); }
        if (performance.now() > deadline) throw new Error('stalled');
        Atomics.wait(e.i32, 4, got, this.interrupt ? 50 : 500);
        if (got > last) { last = got; deadline = performance.now() + bound; }
      }
    } catch (err) {
      if (err instanceof ReadInterrupted) throw err;
      this.span = null;
      return null;
    }
    const waited = performance.now() - t0;
    if (waited > 400 && this.slowWaits++ < 32) sourceTrace.mark?.(`span-wait ${Math.round(waited)}ms`);
    this.waitMs += waited;
    sp.view ??= new Uint8Array(e.sab, HEAD, sp.want);
    return sp;
  }

  // The tail requested by preloadTail(); null when it did not come as the expected 206.
  #tailData() {
    const t = this.tail;
    if (!t) return null;
    if (!t.data) {
      try {
        this.side.helperWait(t.e);
        const n = t.e.i32[2];
        if (n !== (t.expected ?? STREAM_TAIL_PRELOAD) || !receivedRange(t.e, this.length - n, n, this.length)) throw new Error('unexpected');
        t.data = new Uint8Array(t.e.sab, HEAD, n); t.start = this.length - n;
      } catch { this.tail = null; return null; }
    }
    return t;
  }

  #waitFor(target, landing) {
    const t0 = performance.now(), bound = 2 * this.timeoutMs + 5000;
    const initial = this.#end();
    let last = initial, deadline = t0 + bound;
    // A download asleep on a full ring looks at the room this read has just made.
    if (initial < target) { Atomics.add(this.i32, STREAM_TICK, 1); Atomics.notify(this.i32, STREAM_TICK); }
    while (this.#end() < target) {
      const tick = Atomics.load(this.i32, STREAM_TICK), state = Atomics.load(this.i32, STREAM_STATE);
      if (this.#end() >= target || state === STREAM_ENDED) break;
      // A reader that reads ahead for playback blocks here for as long as the link takes, and whoever wants it to do something
      // else (a seek) cannot reach it: its messages wait for this thread. The owner's flag is looked at on every write of the
      // download and at least every 50 ms. Nothing of the source changes: the data keeps arriving, the next read finds it.
      if (this.interrupt?.()) { this.waitMs += performance.now() - t0; throw new ReadInterrupted(); }
      if (state === STREAM_FAILED) throw new Error(`HTTP source: download failed at byte ${this.#end()}`);
      // An indexed resume can arrive before the first steady-state link sample.
      // Reconsider this one gap once, using only bytes that arrived while
      // waiting. Re-enter read so retained data and jump spans still win.
      if (landing != null && this.link?.[3] && this.link[2] > 0) {
        const ms = performance.now() - t0, delta = last - initial;
        if (ms >= 80 && delta >= STREAM_BACK_MARGIN) {
          const gap = this.#forwardGap(delta * 8 / ms, this.link[2]);
          if (landing - last > gap) {
            this.seekGap = gap;
            this.waitMs += ms;
            return false;
          }
          landing = null;
        }
      }
      if (performance.now() > deadline) throw new Error(`HTTP source: no data within ${Math.round(bound / 1000)} s at byte ${this.#end()}`);
      Atomics.wait(this.i32, STREAM_TICK, tick, this.interrupt ? 50 : 500);
      if (this.#end() > last) { last = this.#end(); deadline = performance.now() + bound; }
    }
    const waited = performance.now() - t0;
    if (waited > 400 && this.slowWaits++ < 32) sourceTrace.mark?.(`slow-wait ${Math.round(waited)}ms at ${(target / 1e9).toFixed(3)}G`);
    this.waitMs += waited;
    return true;
  }

  /** Ends the read-ahead cap of an opening done before Play. */
  releaseFill() { this.fillCapped = false; if (this.big && Atomics.load(this.big, STREAM_READ_POS) > 0n) this.#keepHead(); this.worker?.postMessage({ setLimit: 0 }); }

  /** Download state for the buffering policy: bytes held ahead of the demuxer, time the demuxer spent blocked, restarts. */
  /** Whether bytes [start, end) are here without a new request: the ring's window, the file's head or a window kept from before. */
  covers(start, end) {
    if (start >= this.#low() && end <= this.#end()) return true;
    if (this.head && end <= this.head.length) return true;
    return this.kept.some(k => start >= k.start && end <= k.start + k.data.length);
  }

  /** Link samples written since `from` (a count from an earlier call; older ones past the buffer are gone):
   *  `{ next, samples: [{ atMs, bytes, seconds, opensRun }] }`, `atMs` absolute (performance.timeOrigin based). */
  linkSamples(from = 0) {
    return linkWindow(this.link, from);
  }

  stats() {
    return { kind: 'stream', delivered: this.link ? this.link[1] : 0, firstByteMs: this.link?.[3] ? Math.round(this.link[2]) : null, linkSamples: this.link ? this.link[0] : 0, ahead: Math.max(0, this.#end() - this.pos), end: this.#end(), linkKbps: Atomics.load(this.i32, 3), pos: this.pos, ringBytes: this.R, aheadCap: this.R - this.keepBehind, ended: Atomics.load(this.i32, STREAM_STATE) === STREAM_ENDED, waitMs: Math.round(this.waitMs), restarts: this.restarts, sideReads: this.sideReads, headReads: this.headReads, spanReads: this.spanReads, held: this.held, kept: this.kept.map(k => [k.start, k.data.length]), times: Array.from(this.times) };
  }

  close() {
    try { this.worker?.postMessage({ quit: true }); } catch { /* gone */ }
    this.worker?.terminate();
    this.side?.close();
    this.worker = this.side = this.span = this.tail = this.interrupt = null;
    this.kept = [];
    this.ring = this.ringBuf = this.head = null;
  }
}

// Rust asks for the cluster timestamp and one indexed block. Supply bytes
// already here first. On a miss resume the same stateless query after a small
// exact range arrives, without blocking the demux loop or moving its reader.
export async function readIndexedText(source, query, active) {
  const { url, length } = source, helper = source.side ?? source;
  const deadline = performance.now() + 1200;
  const current = () => active() && source.url === url && source.length === length && performance.now() < deadline;
  const spans = [];
  let missing;
  const read = (offset, dest) => {
    const end = offset + dest.length;
    if (!Number.isSafeInteger(offset) || offset < 0 || end > length || !dest.length || dest.length > 65536) return -1;
    const span = spans.find(s => offset >= s.start && end <= s.start + s.bytes.length);
    if (span) {
      dest.set(span.bytes.subarray(offset - span.start, end - span.start));
      return dest.length;
    }
    if (!source.readResident) return source.read(offset, dest); // local file or memory
    if (source.readResident(offset, dest) === dest.length) return dest.length;
    missing = { start: offset, count: Math.min(length - offset, Math.max(1024, dest.length)) };
    return -1;
  };
  while (current()) {
    missing = null;
    const result = query(read);
    if (result || !missing || spans.length >= 3 || !helper.helperWorker) return result;
    const { start, count } = missing;
    const interval = start + '-' + (start + count - 1);
    const e = helper.helperPost('bytes=' + interval, count, new SharedArrayBuffer(HEAD + Math.ceil(count / 4) * 4),
      Math.max(1, Math.ceil(deadline - performance.now())), 'bytes ' + interval + '/' + length);
    helper.requests++;
    while (Atomics.load(e.i32, 0) === 0) {
      if (!current()) return null;
      await new Promise(resolve => setTimeout(resolve, 8));
    }
    if (Atomics.load(e.i32, 0) !== 1 || e.i32[2] !== count || !receivedRange(e, start, count, length)) return null;
    spans.push({ start, bytes: new Uint8Array(e.sab, HEAD, count) });
  }
  return null;
}

/** Pick a source for what the caller passed. */
export async function createSource(input) {
  if (input instanceof Uint8Array || input instanceof ArrayBuffer) return new MemorySource(input);
  if (typeof Blob !== 'undefined' && input instanceof Blob) {
    if (typeof FileReaderSync !== 'undefined') return new BlobSyncSource(input);
    return new MemorySource(await input.arrayBuffer());
  }
  if (input && typeof input === 'object') {
    if (input.prebuilt) return input.prebuilt;
    if (input.url && input.stream && input.length > 0 && typeof SharedArrayBuffer !== 'undefined' && typeof Worker !== 'undefined') {
      try { return await new HttpStreamSource(input.url, input).start(); } catch { /* the block source below does not need the helper */ }
    }
    if (input.url) return new HttpRangeSource(input.url, input).start();
    if (input.path) {
      if (!IS_NODE) throw new Error('{path} sources are Node only');
      return new NodeFileSource(input.path, await import('node:fs'), input.maxBytes);
    }
    if (input.bytes) return new MemorySource(input.bytes);
  }
  throw new Error('openDemuxer: source must be a File/Blob, {url}, {path} (Node) or bytes');
}
