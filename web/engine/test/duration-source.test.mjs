// SPDX-License-Identifier: LGPL-3.0-only
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { readFileSync } from 'node:fs';
import { runInNewContext } from 'node:vm';
import { HttpRangeSource, HttpStreamSource } from '../sources.mjs';

const url = 'https://local.invalid/cut.mkv', headers = { 'X-Fixture': 'local' };
const length = 5000;
const answer = (m, range = m.expectedRange) => {
  const state = new Int32Array(m.sab);
  const bytes = new Uint8Array(m.sab);
  state[1] = 206;
  state[2] = m.cap;
  state[3] = range.length;
  bytes.set(new TextEncoder().encode(range), 64);
  bytes.fill(42, m.head, m.head + m.cap);
  Atomics.store(state, 0, 1);
};
function rangeSource(postMessage) {
  const sharedHelper = postMessage ? { postMessage } : null;
  return new HttpRangeSource(url, { length, headers, sharedHelper, transport() { assert.fail('no blocking XHR'); } });
}

test('a duration read shares an exact cue suffix and separately requests bytes outside it', () => {
  const requests = [];
  const reader = rangeSource(m => { requests.push(m.range); answer(m); });
  const sab = new SharedArrayBuffer(512 + 8);
  answer({ sab, cap: 7, head: 512 }, 'bytes 4993-4999/5000');
  const stream = { url, length, tail: { expected: 7, e: { sab, i32: new Int32Array(sab) } } };
  const read = reader.durationReader(500, stream);
  const dest = new Uint8Array(7);
  assert.equal(read(4993, dest), 7);
  assert.equal(read(4992, dest), 7);
  assert.deepEqual(requests, ['bytes=4992-4998']);
});

test('an optional duration read cannot advance or restart an HTTP download', () => {
  const messages = [];
  const s = new HttpStreamSource(url, { length, headers, ringBytes: 128 });
  s.attach({ postMessage(m) {
    new Uint8Array(m.ring).fill(9);
    new BigInt64Array(m.ctrl, 16)[0] = 128n;
  } }, rangeSource(m => { messages.push(m); answer(m); })).begin(0);
  const read = s.durationReader();
  const data = new Uint8Array(7);
  assert.equal(read(1, data), 7);
  assert.equal(data[0], 9);
  assert.equal(messages.length, 0);
  assert.equal(read(4993, data), 7);
  assert.equal(data[0], 42);
  assert.equal(messages.length, 1);
  assert.equal(messages[0].range, 'bytes=4993-4999');
  assert.equal(messages[0].url, url);
  assert.deepEqual(messages[0].headers, headers);
  assert.ok(messages[0].timeoutMs > 0 && messages[0].timeoutMs <= 1000);
  assert.equal(s.pos, 0);
  assert.equal(s.big[1], 0n);
  assert.equal(s.restarts, 0);
  s.interrupt = () => true;
  assert.equal(read(4993, data), -1);
  assert.equal(messages.length, 1);
  s.interrupt = null;
  s.url += '?next';
  assert.equal(read(0, data), -1);
  assert.equal(read(4993, data), -1);
  assert.equal(messages.length, 1);
  assert.equal(s.read(0, data), 7);
  assert.equal(data[0], 9);
});

test('a slow or changed source leaves the normal helper, cursor and destination intact', () => {
  let calls = 0;
  const source = rangeSource(() => { calls++; });
  const data = new Uint8Array(9);
  const read = source.durationReader(8);
  assert.equal(read(4991, data), -1);
  assert.equal(read(4991, data), -1);
  assert.equal(calls, 1);
  assert.ok(source.helperWorker);
  assert.equal(rangeSource().durationReader()(4991, data), -1);
  assert.equal(rangeSource(m => answer(m, 'bytes 4991-4999/5100')).durationReader()(4991, data), -1);
  assert.equal(rangeSource(m => answer(m, 'bytes 4990-4998/5000')).durationReader()(4991, data), -1);
  assert.deepEqual(data, new Uint8Array(9));
});

test('the real range helper cancels an ignored range, a changed or oversized file, and a body overrun', async () => {
  const script = readFileSync(new URL('../sources.mjs', import.meta.url), 'utf8').split('const BLOCK_FETCH = `')[1].split('`;')[0];
  let request;
  const s = rangeSource(m => { request = m; answer(m); });
  s.durationReader()(4993, new Uint8Array(7));
  for (const [status, range, size, reads] of [
    [200, null, '5000', 0], [206, 'bytes 4993-4999/6000', '7', 0],
    [206, request.expectedRange, '8', 0], [206, request.expectedRange, null, 1],
  ]) {
    let count = 0, cancelled = false;
    const fetch = async (target, options) => {
      assert.equal(target, url);
      assert.equal(options.redirect, 'error');
      assert.deepEqual({ ...options.headers }, { ...headers, Range: request.range });
      return {
        status, headers: { get: key => key === 'Content-Range' ? range : size },
        body: {
          async cancel() { cancelled = true; },
          getReader() { return this; },
          async read() { count++; return { value: new Uint8Array(8) }; },
        },
      };
    };
    const m = { ...request, sab: new SharedArrayBuffer(request.sab.byteLength) };
    await runInNewContext(script + '\nblockFetch(m)', {
      m, fetch, self: { postMessage() {} }, setTimeout, clearTimeout, AbortController, TextEncoder,
    });
    assert.equal(count, reads);
    assert.equal(cancelled, true);
    assert.equal(new Int32Array(m.sab)[2], 0);
  }
});
