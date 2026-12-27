// SPDX-License-Identifier: LGPL-3.0-only
// Whether a video track is progressive or interlaced, for a host that shows "1080i" rather than guessing "1080p" from the height
// (upstream AetherEngine 7.58, `sourceVideoScan`, AE#983). The evidence is read in this order, as upstream's routing reads it:
// what the container states (Matroska FlagInterlaced / FieldOrder, MP4 `fiel`), then the codec's own sequence header (the H.264
// SPS frame_mbs_only_flag; the HEVC SPS field_seq_flag and the profile's source flags), then codecs that cannot code fields.
//
// Result: `{ type: 'progressive' | 'interlaced' | 'unknown', fieldOrder, from }`. `fieldOrder` is the field shown first
// ('topFieldFirst', 'bottomFieldFirst', or 'unknown' when only the sequence header says interlaced) on an interlaced track and
// null otherwise; `from` is 'container', 'sps' or 'codec', null when unknown.

class Bits {
  constructor(b) { this.b = b; this.pos = 0; }
  bit() {
    if (this.pos >= this.b.length * 8) throw new RangeError('SPS truncated');
    const v = (this.b[this.pos >> 3] >> (7 - (this.pos & 7))) & 1;
    this.pos++;
    return v;
  }
  u(n) { let v = 0; for (let i = 0; i < n; i++) v = v * 2 + this.bit(); return v; }
  skip(n) { if (this.pos + n > this.b.length * 8) throw new RangeError('SPS truncated'); this.pos += n; }
  ue() {
    let zeros = 0;
    while (!this.bit()) if (++zeros > 31) throw new RangeError('bad Exp-Golomb code');
    return 2 ** zeros - 1 + this.u(zeros);
  }
  se() { const k = this.ue(); return k & 1 ? (k + 1) / 2 : -k / 2; }
}

function rbsp(nal) {
  const out = new Uint8Array(nal.length);
  let n = 0;
  for (let i = 0, zeros = 0; i < nal.length; i++) {
    if (zeros >= 2 && nal[i] === 3) { zeros = 0; continue; }
    out[n++] = nal[i];
    zeros = nal[i] === 0 ? zeros + 1 : 0;
  }
  return out.subarray(0, n);
}

const HIGH_PROFILES = new Set([100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135]);

/** frame_mbs_only_flag of one H.264 SPS NAL (type 7, 1 byte header): true for frames only, false when fields may be coded; null when unreadable. */
export function h264FrameMbsOnly(nal) {
  return h264Picture(nal)?.frames ?? null;
}

function h264Picture(nal) {
  try {
    const r = new Bits(rbsp(nal.subarray(1)));
    const profile = r.u(8);
    r.skip(16);
    r.ue();
    if (HIGH_PROFILES.has(profile)) {
      const chroma = r.ue();
      if (chroma === 3) r.skip(1);
      r.ue(); r.ue(); r.skip(1);
      if (r.bit()) {
        for (let i = 0; i < (chroma !== 3 ? 8 : 12); i++) {
          if (!r.bit()) continue;
          for (let j = 0, last = 8, next = 8; j < (i < 6 ? 16 : 64); j++) {
            if (next !== 0) next = (last + r.se() + 256) % 256;
            last = next === 0 ? last : next;
          }
        }
      }
    }
    r.ue();
    const poc = r.ue();
    if (poc === 0) r.ue();
    else if (poc === 1) {
      r.skip(1); r.se(); r.se();
      const n = r.ue();
      if (n > 255) return null;
      for (let i = 0; i < n; i++) r.se();
    }
    r.ue(); r.skip(1); r.ue(); r.ue();
    return { frames: r.bit() === 1, r };
  } catch { return null; }
}

function skipH264Hrd(r) {
  const count = r.ue() + 1;
  if (count > 32) throw new RangeError('bad CPB count');
  r.skip(8);
  for (let i = 0; i < count; i++) { r.ue(); r.ue(); r.skip(1); }
  r.skip(20);
}

/** Only trust an explicit bitstream restriction from a single progressive AVC SPS.
 * Missing VUI, fields, conflicting parameter sets or an invalid DPB keep the measured DTS path. */
export function avccReorderDepth(avcc) {
  if (!avcc || avcc.length < 9 || (avcc[5] & 31) !== 1) return null;
  const sps = parameterSets(avcc, false)[0];
  if (!sps || (sps[0] & 0x9f) !== 7 || sps.length !== (avcc[6] << 8 | avcc[7])) return null;
  const picture = h264Picture(sps);
  if (!picture?.frames) return null;
  try {
    const { r } = picture;
    r.skip(1); // direct_8x8_inference_flag
    if (r.bit()) for (let i = 0; i < 4; i++) r.ue(); // cropping
    if (!r.bit()) return null;
    if (r.bit() && r.u(8) === 255) r.skip(32);      // aspect ratio
    if (r.bit()) r.skip(1);                          // overscan
    if (r.bit()) { r.skip(4); if (r.bit()) r.skip(24); }
    if (r.bit()) { r.ue(); r.ue(); }                 // chroma sample location
    if (r.bit()) r.skip(65);                         // timing
    const nal = r.bit();
    if (nal) skipH264Hrd(r);
    const vcl = r.bit();
    if (vcl) skipH264Hrd(r);
    if (nal || vcl) r.skip(1);
    r.skip(1);                                       // pic_struct_present_flag
    if (!r.bit()) return null;                       // bitstream_restriction_flag
    r.skip(1); r.ue(); r.ue(); r.ue(); r.ue();
    const depth = r.ue(), dpb = r.ue();
    return depth <= dpb && dpb <= 16 && r.bit() === 1 ? depth : null;
  } catch { return null; }
}

function skipProfileTierLevel(r, maxSub) {
  r.skip(96);
  const flags = [];
  for (let i = 0; i < maxSub; i++) flags.push([r.bit(), r.bit()]);
  if (maxSub > 0) r.skip(2 * (8 - maxSub));
  for (const [p, l] of flags) r.skip((p ? 88 : 0) + (l ? 8 : 0));
}

function skipScalingLists(r) {
  for (let size = 0; size < 4; size++) {
    for (let m = 0; m < 6; m += size === 3 ? 3 : 1) {
      if (!r.bit()) { r.ue(); continue; }
      if (size > 1) r.ue();
      for (let i = 0, n = Math.min(64, 1 << (4 + (size << 1))); i < n; i++) r.ue();
    }
  }
}

// Inter predicted short term sets need the real delta POCs: how many flags the next set has depends on them.
function readRps(r, idx, sets) {
  if (!idx || !r.bit()) {
    const neg = r.ue(), pos = r.ue();
    if (neg > 16 || pos > 16) throw new RangeError('short term set too long');
    const s0 = [], s1 = [];
    for (let i = 0, poc = 0; i < neg; i++) { poc -= r.ue() + 1; r.skip(1); s0.push(poc); }
    for (let i = 0, poc = 0; i < pos; i++) { poc += r.ue() + 1; r.skip(1); s1.push(poc); }
    return { s0, s1 };
  }
  const ref = sets[idx - 1];
  const delta = (r.bit() ? -1 : 1) * (r.ue() + 1);
  const nNeg = ref.s0.length, nPos = ref.s1.length, n = nNeg + nPos;
  const use = [];
  for (let j = 0; j <= n; j++) use.push(r.bit() ? true : r.bit() === 1);
  const s0 = [], s1 = [];
  for (let j = nPos - 1; j >= 0; j--) { const d = ref.s1[j] + delta; if (d < 0 && use[nNeg + j]) s0.push(d); }
  if (delta < 0 && use[n]) s0.push(delta);
  for (let j = 0; j < nNeg; j++) { const d = ref.s0[j] + delta; if (d < 0 && use[j]) s0.push(d); }
  for (let j = nNeg - 1; j >= 0; j--) { const d = ref.s0[j] + delta; if (d > 0 && use[j]) s1.push(d); }
  if (delta > 0 && use[n]) s1.push(delta);
  for (let j = 0; j < nPos; j++) { const d = ref.s1[j] + delta; if (d > 0 && use[nNeg + j]) s1.push(d); }
  return { s0, s1 };
}

/**
 * The scan one HEVC SPS NAL (type 33, 2 byte header) declares: `{ progressiveSource, interlacedSource, fieldSeq }` (the general
 * profile's source flags and the VUI field_seq_flag, which is null when the SPS has no VUI or it cannot be read), or null.
 */
export function hevcSpsScan(nal) {
  let r;
  try {
    r = new Bits(rbsp(nal.subarray(2)));
    r.skip(4);
    const maxSub = r.u(3);
    r.skip(1);
    const ptl = r.pos;
    r.pos = ptl + 40;
    const progressiveSource = r.bit() === 1, interlacedSource = r.bit() === 1;
    r.pos = ptl;
    const out = { progressiveSource, interlacedSource, fieldSeq: null };
    try {
      skipProfileTierLevel(r, maxSub);
      r.ue();
      if (r.ue() === 3) r.skip(1);
      r.ue(); r.ue();
      if (r.bit()) for (let i = 0; i < 4; i++) r.ue();
      r.ue(); r.ue();
      const log2PocLsb = r.ue() + 4;
      const allLayers = r.bit();
      for (let i = allLayers ? 0 : maxSub; i <= maxSub; i++) { r.ue(); r.ue(); r.ue(); }
      for (let i = 0; i < 6; i++) r.ue();
      if (r.bit() && r.bit()) skipScalingLists(r);
      r.skip(2);
      if (r.bit()) { r.skip(8); r.ue(); r.ue(); r.skip(1); }
      const count = r.ue();
      if (count > 64) return out;
      const sets = [];
      for (let i = 0; i < count; i++) sets.push(readRps(r, i, sets));
      if (r.bit()) {
        const n = r.ue();
        if (n > 32) return out;
        for (let i = 0; i < n; i++) r.skip(log2PocLsb + 1);
      }
      r.skip(2);
      if (!r.bit()) return out;
      if (r.bit() && r.u(8) === 255) r.skip(32);       // aspect ratio
      if (r.bit()) r.skip(1);                          // overscan
      if (r.bit()) { r.skip(4); if (r.bit()) r.skip(24); }   // video signal type, colour description
      if (r.bit()) { r.ue(); r.ue(); }                 // chroma sample location
      r.skip(1);                                       // neutral_chroma_indication_flag
      out.fieldSeq = r.bit() === 1;
    } catch {}
    return out;
  } catch { return null; }
}

function parameterSets(desc, hevc) {
  const out = [];
  if (!desc) return out;
  if (hevc) {
    if (desc.length < 23) return out;
    let at = 23;
    for (let a = 0; a < desc[22] && at + 3 <= desc.length; a++) {
      const type = desc[at] & 63, count = (desc[at + 1] << 8) | desc[at + 2];
      at += 3;
      for (let k = 0; k < count && at + 2 <= desc.length; k++) {
        const len = (desc[at] << 8) | desc[at + 1];
        if (type === 33) out.push(desc.subarray(at + 2, at + 2 + len));
        at += 2 + len;
      }
    }
    return out;
  }
  if (desc.length < 7 || desc[0] !== 1) return out;
  let at = 6;
  for (let k = 0, n = desc[5] & 31; k < n && at + 2 <= desc.length; k++) {
    const len = (desc[at] << 8) | desc[at + 1];
    out.push(desc.subarray(at + 2, at + 2 + len));
    at += 2 + len;
  }
  return out;
}

const CONTAINER = {
  progressive: { type: 'progressive', fieldOrder: null },
  tff: { type: 'interlaced', fieldOrder: 'topFieldFirst' },
  bff: { type: 'interlaced', fieldOrder: 'bottomFieldFirst' },
  interlaced: { type: 'interlaced', fieldOrder: 'unknown' },
};

/**
 * The scan of a video track. `track.containerScan` is what the engine's demuxer read from the container ('progressive', 'tff',
 * 'bff', 'interlaced'); `track.description` the avcC or hvcC; `track.codec` the codec string.
 */
export function videoScan(track) {
  const unknown = { type: 'unknown', fieldOrder: null, from: null };
  if (!track || track.kind !== 'video') return unknown;
  const c = CONTAINER[track.containerScan];
  // An interlaced declaration with no order can still take the order from nowhere else: the SPS does not carry it.
  if (c) return { ...c, from: 'container' };
  const codec = track.codec || '';
  if (/^(avc[13]|dva[v1])/.test(codec)) {
    const sps = parameterSets(track.description, false)[0];
    const frames = sps ? h264FrameMbsOnly(sps) : null;
    if (frames === true) return { type: 'progressive', fieldOrder: null, from: 'sps' };
    if (frames === false) return { type: 'interlaced', fieldOrder: 'unknown', from: 'sps' };
    return unknown;
  }
  if (/^(hvc1|hev1|dvh[1e])/.test(codec)) {
    const sps = parameterSets(track.description, true)[0];
    const s = sps ? hevcSpsScan(sps) : null;
    if (!s) return unknown;
    // HEVC codes interlaced video as field pictures, which field_seq_flag announces; the source flags describe the content.
    if (s.fieldSeq === true || (s.interlacedSource && !s.progressiveSource)) return { type: 'interlaced', fieldOrder: 'unknown', from: 'sps' };
    if (s.fieldSeq === false || (s.progressiveSource && !s.interlacedSource)) return { type: 'progressive', fieldOrder: null, from: 'sps' };
    return unknown;
  }
  // No field coding in these bitstreams, so an open declaration cannot hide an interlaced one.
  if (/^(av01|dav1|vp0[89])/.test(codec)) return { type: 'progressive', fieldOrder: null, from: 'codec' };
  return unknown;
}
