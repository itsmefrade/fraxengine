// SPDX-License-Identifier: LGPL-3.0-only
// The FEL curve fold through the WASM: the fit on luma planes with a real Profile 7 FEL RPU, and the 8.1 conversion that keeps
// the mapping with the fitted delta added (rust/aether-dovi/src/fel/fold.rs, semantic::convert_rpu_to_81_folded).
import test from 'node:test';
import assert from 'node:assert/strict';
import { openDemuxer, splitDolbyVision, convertPacketTo81, convertPacketTo81Folded, felFoldFit, rpuSceneRefresh } from '../demuxer.mjs';
import { AetherWasm, moduleSync } from '../aether-wasm.mjs';
import { labFiles, have } from './_helpers.mjs';

const rpuOf = (data, ls = 4) => {
  for (let p = 0; p + ls <= data.length;) {
    let len = 0; for (let i = 0; i < ls; i++) len = len * 256 + data[p + i];
    if (((data[p + ls] >> 1) & 63) === 62) return data.subarray(p + ls, p + ls + len);
    p += ls + len;
  }
  return null;
};

test('fit and folded 8.1 conversion on a Profile 7 FEL keyframe', async t => {
  if (!have(labFiles.felAllLayers)) return t.skip(`missing ${labFiles.felAllLayers}`);
  const d = await openDemuxer({ path: labFiles.felAllLayers });
  const video = d.tracks().find(x => x.kind === 'video');
  let p;
  while ((p = d.nextPacket()).trackId !== video.id);
  const { rpu } = splitDolbyVision(p, 4);
  const w = new AetherWasm(moduleSync());
  assert.equal(w.doviInspectRpu(rpu).enhancement, 'fel');
  assert.equal(typeof rpuSceneRefresh(rpu), 'boolean');

  // Planes: a base layer ramp over all codes, and an enhancement layer whose codes sit 40 above the NLQ offset everywhere,
  // so the residual is one positive constant and the fitted delta is the same constant on every piece.
  const W = 256, H = 64, EW = 128, EH = 32;
  const blY = new Uint16Array(W * H).map((_, i) => Math.round(((i % W) / (W - 1)) * 1023));
  const elY = new Uint16Array(EW * EH).fill(512 + 40);
  const fold = felFoldFit({ rpu, w: W, h: H, blY, ew: EW, eh: EH, elY });
  assert.ok(fold, 'a FEL frame with residual gives a fit');
  const pieces = fold.add.length / 3;
  assert.equal(fold.pivots.length, pieces + 1);
  for (let i = 0; i < pieces; i++) {
    assert.ok(Math.abs(fold.add[i * 3] - fold.add[0]) < 1e-6 && Math.abs(fold.add[i * 3 + 1]) < 1e-6 && Math.abs(fold.add[i * 3 + 2]) < 1e-6, `piece ${i}: ${fold.add.slice(i * 3, i * 3 + 3)}`);
  }

  const kept = w.doviTo81Folded(rpu, null), folded = w.doviTo81Folded(rpu, fold);
  for (const nal of [kept, folded]) {
    const r = w.doviInspectRpu(nal);
    assert.equal(r.profile, 8); assert.ok(r.hasMapping && r.disableResidual);
  }
  assert.notDeepEqual(folded, kept, 'the delta changes the luma polynomial');
  assert.notDeepEqual(kept, w.doviTo81(rpu), 'the plain conversion drops the mapping, this one keeps it');
  assert.throws(() => w.doviTo81Folded(rpu, { add: fold.add, pivots: fold.pivots.map((v, i) => i === 1 ? v + 1 : v) }), 'a fit on other pivots is refused');

  // The packet keeps its base layer, loses its enhancement layer and carries the folded RPU.
  const out = convertPacketTo81Folded(p, 4, fold);
  assert.deepEqual(rpuOf(out), folded);
  assert.equal(out.length, convertPacketTo81(p, 4).length - w.doviTo81(rpu).length + folded.length);
  d.close?.();
});
