// SPDX-License-Identifier: LGPL-3.0-only
// Generate ten white rectangles and their clear events as a Blu-ray SUP stream.
// One second on, one second off. Each epoch has its own palette and object.
export function syntheticPgs() {
  const parts = [];
  const u16 = n => [n >> 8, n & 255];
  const u32 = n => [...u16(n >>> 16), ...u16(n)];
  for (let i = 0; i < 20; i++) {
    const segment = (kind, data) => parts.push(Buffer.from([
      0x50, 0x47, ...u32(i * 90000), ...u32(0), kind, ...u16(data.length), ...data,
    ]));
    const display = [...u16(1920), ...u16(1080), 0x10, ...u16(i)];
    const rect = [...u16(837 + i), ...u16(880)];
    const size = [...u16(243), ...u16(47)];
    if (i % 2 === 0) {
      segment(0x16, [...display, 0x80, 0, 0, 1, 0, 0, 0, 0, ...rect]);
      segment(0x17, [1, 0, ...rect, ...size]);
      segment(0x14, [0, 0, 0, 16, 128, 128, 0, 1, 235, 128, 128, 255]);
      const rows = Array.from({ length: 47 }, () => [0, 0xc0, 243, 1, 0, 0]).flat();
      segment(0x15, [0, 0, 0, 0xc0, 0, ...u16(rows.length + 4), ...size, ...rows]);
    } else {
      segment(0x16, [...display, 0, 0, 0, 0]);
    }
    segment(0x80, []);
  }
  return Buffer.concat(parts);
}
