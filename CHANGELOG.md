# Changelog

All notable changes to FraxEngine are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses semantic versioning.

## [Unreleased]

## [0.3.0] - 2026-12-27

### Added

- Optional TrueHD Atmos 7.1.4 rendering, DTS:X height handling for additional presentations and an explicit audio drain API.
- DVD and DVB bitmap subtitles, PQ palette conversion for PGS and a byte budget for decoded pictures.
- Dolby Vision FEL curve fitting and Profile 8.1 conversion helpers.
- A SIMD engine build with portable fallback and a per-module SHA-256 identity.

### Changed

- Converted the audio regression stage to a real FFT with a double-precision reference test.
- Reuse buffered ranges across seeks and reject responses that do not match the requested span.
- Include the FFmpeg subtitle notices, GNU GPL v3 text and both crc-catalog licence files in web packages.

### Fixed

- Corrected Profile 5 colour conversion and handling of reserved mapping bits.
- Preserve audio timing across damaged AC-3 frames. Detect field order from AVC and HEVC parameter sets.

## [0.2.0] - 2026-12-27

### Added

- `demuxer.keyPoint(timeUs)` returns a seek target and byte offset without moving playback.
  The first lookup can read Matroska Cues. An unknown target returns `null`.
- The transport stream demuxer recognises MPEG audio layers I, II and III.
- The WebAssembly track information includes field order for Matroska and MP4 video.

### Fixed

- Seeking beyond a truncated Matroska cue table now searches for the requested cluster.
- Playback after a seek can finish without indexing the skipped prefix. Explicit full indexing still fills gaps.
- A short source read can complete a split header without discarding the cached prefix.
- `web/dist-tools/build.sh` builds all four HEVC WebAssembly modules when they are missing; a clean checkout of
  0.1.0 failed the static scan because three of them were never built.

### Documentation

- README headline table: 5 runs per cell against `v0.1.0`, with the `<video>` value per file
  ([record](measurements/records/comparison-video-element-5-repeats.md)).
- Records that cite the private pre-release commit `abbc45f` now say how it maps to `v0.1.0`.
- Dolby Vision processing stays the Profile 8.1 default; `?dvbase=1` is documented as a battery-saving option.
- Licence questions settled in `web/LICENSES.md`; patent and trademark note in README.

## [0.1.0]

First public release. The development history before this release is not published; the state it reached:

- **Playback in Chrome on macOS** of Matroska, MP4 and MPEG-TS with H.264, HEVC, AV1, VP9 and VC-1, through a
  `<video>` fed by Media Source where Chrome can decode the stream natively, otherwise through WebCodecs and a WebGPU
  canvas. The route is decided once per session.
- **Dolby Vision** Profile 5, 8.x and 7 (MEL and FEL), composed on the GPU from the RPU. Both layers decode on the
  hardware decoder by default (about 60 dB from the bit-exact result); `high` and `reference` decode one or both layers
  bit exact in WebAssembly.
- **HDR10, HDR10+ and HLG** on an HDR canvas, with BT.2390 tone mapping and an experimental ST 2094-10 style display
  mapping.
- **Audio** decoders in WebAssembly for AC-3, E-AC-3 with JOC, TrueHD with Atmos objects, DTS core, DTS-HD MA / HRA,
  DTS:X and LPCM, rendered to the speaker layout or binaural through an AudioWorklet.
- **Subtitles**: PGS, ASS / SSA, SRT and WebVTT.
- **Remote media** read as one long Range request into a 64 MiB ring, with seeks close to a plain `<video>`.
- **Safari** on macOS plays most sources; on WebKit the compositor runs on the main thread. On the iOS simulator 16 of
  20 test files play; nothing was measured on a physical iPhone.
- A reference player page, a small Jellyfin client and a static-site build with a licence inventory and the LGPL source
  archive.
