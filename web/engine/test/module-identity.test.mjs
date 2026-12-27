// SPDX-License-Identifier: LGPL-3.0-only
import test from 'node:test';
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';

const good = Uint8Array.of(0, 97, 115, 109, 1, 0, 0, 0);
const other = Uint8Array.from([...good, 0, 2, 1, 120]);
const sha = bytes => createHash('sha256').update(bytes).digest('hex');

test('the digest follows the exact compiled view and cached module, not the backing buffer', async () => {
  const { loadModule, moduleIdentity } = await import('../aether-wasm.mjs?view');
  const view = Uint8Array.of(21, ...good, 31).subarray(1, 9);
  const old = await loadModule(view);
  const next = await loadModule(other);
  assert.equal(await loadModule(other), next);
  assert.deepEqual(await moduleIdentity(old), { sha256: sha(good), variant: null });
  assert.deepEqual(await moduleIdentity(next), { sha256: sha(other), variant: null });
  assert.equal(await moduleIdentity(await WebAssembly.compile(other)), null);
});

test('streaming and non-streaming use one fetch and bind the actual response', async t => {
  const { loadModule, moduleIdentity } = await import('../aether-wasm.mjs?response');
  const paths = [];
  t.mock.method(globalThis, 'fetch', async url => {
    paths.push(url);
    const stream = url.endsWith('1');
    return new Response(stream ? good : other, { headers: { 'content-type': stream ? 'application/wasm' : 'application/octet-stream' } });
  });
  const a = await loadModule('https://fixture.invalid/1');
  const b = await loadModule('https://fixture.invalid/2');
  assert.equal((await moduleIdentity(a)).sha256, sha(good));
  assert.equal((await moduleIdentity(b)).sha256, sha(other));
  assert.equal(paths.length, 2);
});

test('the copy made for the digest is given back at once, the bytes of a caller are left alone', { skip: !ArrayBuffer.prototype.transfer }, async t => {
  const { loadModule, moduleIdentity } = await import('../aether-wasm.mjs?release');
  const digested = [], digest = crypto.subtle.digest.bind(crypto.subtle);
  t.mock.method(globalThis.crypto.subtle, 'digest', (name, bytes) => { digested.push(bytes); return digest(name, bytes); });
  t.mock.method(globalThis, 'fetch', async () => new Response(good, { headers: { 'content-type': 'application/wasm' } }));
  assert.equal((await moduleIdentity(await loadModule('https://fixture.invalid/release'))).sha256, sha(good));
  assert.equal(digested[0].detached, true);
  const own = Uint8Array.from(other);
  assert.equal((await moduleIdentity(await loadModule(own))).sha256, sha(other));
  assert.equal(own.buffer.detached, false);
});

test('diagnostics cannot break playback or postpone compilation', async t => {
  const { loadModule, moduleIdentity } = await import('../aether-wasm.mjs?slow');
  let finish;
  t.mock.method(globalThis.crypto.subtle, 'digest', () => new Promise(resolve => { finish = resolve; }));
  const module = await loadModule(good);
  assert.ok(module instanceof WebAssembly.Module);
  finish(new Uint8Array(32).buffer);
  assert.equal((await moduleIdentity(module)).sha256, '0'.repeat(64));
  t.mock.method(globalThis.crypto.subtle, 'digest', async () => { throw new Error('denied'); });
  const second = await loadModule(other);
  assert.ok(second instanceof WebAssembly.Module);
  assert.equal(await moduleIdentity(second), null);
});
