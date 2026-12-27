# Audio processing and bitmap subtitle checks

| Field | Value |
| --- | --- |
| Date | 2026-12-27 UTC |
| Group | Audio and subtitles |
| Type | Performance and correctness |
| Environment | FraxEngine v0.3.0, Apple M4 Pro, macOS 27.2, Rust 1.99.1, Node 26.15.1, FFmpeg 9.0.2 |
| Status | Current |

## Purpose

Measure the cost of converting twelve channels to headphones. Check the two WASM variants against each other and the subtitle decoders against FFmpeg.

## Implementation

Build with `sh scripts/build.sh`. Run these commands from the repository root with FFmpeg on PATH.

```sh
for run in 1 2 3 4 5; do
  AETHER_WASM="$PWD/web/wasm/aether_wasm_simd.wasm" node --test --test-name-pattern='block cost: 7.1.4' web/engine/test/output.test.mjs
done
node --test --test-name-pattern='portable and SIMD' web/engine/test/audio.test.mjs
node --test web/subs/test/bitmap.test.mjs
```

The output test feeds deterministic noise at 48 kHz in blocks of 1,024 frames. Each process warms up for 200 blocks and times 3,000 calls with performance.now(). Each block represents 21.33 ms of audio.

## Results

| Run | Mean (ms) | Median (ms) | p99 (ms) |
| --- | ---: | ---: | ---: |
| 1 | 0.146 | 0.144 | 0.189 |
| 2 | 0.148 | 0.144 | 0.190 |
| 3 | 0.147 | 0.144 | 0.186 |
| 4 | 0.149 | 0.145 | 0.192 |
| 5 | 0.147 | 0.144 | 0.185 |

Both engine builds decoded a one-second synthetic TrueHD tone to the same 48,000 samples. The synthetic PGS stream produced ten DVD and ten DVB pictures through FFmpeg. Comparing decoded RGB values over black with FFmpeg's overlay gave zero differences in both sets.

## Limitations

These timings cover the output stage in Node. They exclude decoding, browser scheduling and device latency. The tone contains no Atmos objects. The synthetic white rectangles exercise timing, positioning and clearing. Real discs can have more complex palettes and regions.
