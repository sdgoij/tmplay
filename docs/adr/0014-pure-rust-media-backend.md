# ADR 014 — A pure-Rust media backend behind a build-time feature

- Status: Accepted (Phases 0–2 landed)
- Date: 2026-12-14
- Related: ADR 003 (in-process FFmpeg), ADR 004 (audio master clock), ADR 009 (dav1d), ADR 013 (window byte order)

## Context

The default build links a pinned static FFmpeg prefix. That gives wide format
coverage and fast decoders, but a clean clone needs a C toolchain plus meson,
ninja, pkg-config and (on x86-64) nasm before `cargo build` succeeds. The
project wants to explore pure-Rust alternatives without giving up the FFmpeg
path: both builds should come from the same tree, behind a build-time feature,
and the player's public surface should not know which one it got.

## Decision

Add a `pure-rust` feature to `media`, mutually exclusive with the default
`ffmpeg` feature (`compile_error!` when neither or both are enabled), and split
the crate into a backend-agnostic core and two engines:

- **Shared core** (`media.rs`, `types.rs`, `rate.rs`, `error.rs`): `Media` and
  `MediaInfo`, the bounded queues and seek generations, `VideoFrame`,
  `AudioChunk`, `FrameRate`, `MediaError`, and the `Engine` seam. The decode
  thread, backpressure and command handling stay one implementation.
- **FFmpeg backend** (`ffmpeg_backend.rs` plus `input.rs`, `video.rs`,
  `audio.rs`, `cover.rs`): the existing in-process `ffmpeg-next` code, moved
  behind `#[cfg(feature = "ffmpeg")]`. `build.rs` emits the dav1d link directive
  only for this feature.
- **Pure-Rust backend** (`pure/`): Symphonia demuxes the container (MP4/MOV,
  MKV/WebM, OGG, WAV, AIFF, FLAC, MP3), `rusty_h264` decodes 8-bit 4:2:0 H.264,
  `rust_h265` decodes 8/10-bit 4:2:0 HEVC in display order, `fabric_av1` (safe,
  zero-dependency) decodes 8/10-bit 4:2:0 AV1 and `rusty_vp9` decodes
  8/10/12-bit 4:2:0 VP9, `yuv` converts planes to RGB24/RGBA32/BGRA32 (8-bit
  `yuv420_to_*`, 10-bit `i010_to_*`, 12-bit `i012_to_*`), `pic-scale` resizes
  to the layout target, and `rubato` resamples decoded audio to 48 kHz f32
  stereo. `pure::metadata` reads the MP4 `tkhd` display rotation and Matroska
  `Colour` HDR/bit-depth records Symphonia drops. Symphonia's
  AAC/MP3/FLAC/Vorbis/PCM/ALAC/ADPCM decoders feed that resampler; Ogg/MP4 Opus
  decodes through `opus-decoder` with pre-skip and packet trims. Attached cover
  art is read with `lofty` and decoded with `image`. H.264 B-pictures are
  reordered by POC in a small display-order buffer before presentation
  timestamps are assigned; HEVC parameter sets come from the `hvcC` record and
  VP9's bit depth is read from the first packet's uncompressed header.

Feature forwarding keeps the choice at the binary:

| Command | Backend |
|---|---|
| `cargo build -p tmplay` | linked FFmpeg (unchanged) |
| `cargo build -p tmplay --no-default-features --features pure-rust` | pure Rust, no FFmpeg, no C toolchain |
| `just build-rust` / `just test-rust` / `just gate-rust` | the pure recipes |

`playback`, `gpui-player` and `tmplay` each gain `default = ["ffmpeg"]`,
`ffmpeg` and `pure-rust` features forwarding to `media`; their `media`
dependencies use `default-features = false`.

### Phase 0–1 scope (this change)

Proven and tested through the existing `Media` API:

- H.264 High/Main/Baseline 8-bit 4:2:0 in MP4/MKV, including B-frame POC
  reordering and keyframe seeking;
- RGB24/RGBA32/BGRA32 output at any target size, with the BGRA/RGB relation the
  window test pins;
- AAC in MP4 and MP3/FLAC/Vorbis/PCM/Opus audio-only containers, resampled to
  48 kHz stereo, with seek floor discarding, MP3 encoder-delay start offset,
  and Opus pre-skip/packet trims;
- cover art read from tags (JPEG and PNG) via `lofty` + `image`;
- the fixture suites `media/tests/decode.rs`, `media/tests/audio.rs` and
  `media/tests/audio_only.rs` pass under both backends on the same committed
  fixtures.

### Phase 2 part 1 scope (this change)

- AV1 8- and 10-bit 4:2:0 through `fabric_av1` instead of `rav1d`, including
  `av1C` bit-depth parsing and decoder reset on seek; 10-bit pictures convert
  through `yuv`'s `i010_to_*` functions (the 12-bit `i012_to_*` path is ready
  for deeper sources).
- Display rotation from the MP4 `tkhd` matrix, and HDR/bit-depth metadata from
  Matroska `Colour` and the container's `av1C` record; `VideoInfo` reports the
  rotation-swapped display size.
- `media/tests/av1.rs` and the rotated-fixture case in `media/tests/decode.rs`
  now run under both backends.

### Phase 2 part 2 scope (this change)

- HEVC 8- and 10-bit 4:2:0 through `rust_h265`, with VPS/SPS/PPS replayed from
  the `hvcC` record after decoder resets, display-order output and a flush at
  end of stream.
- VP9 8/10/12-bit 4:2:0 through `rusty_vp9`, with the bit depth read from the
  first packet's uncompressed header at open; Matroska VP9 seeks restart from
  the beginning until keyframe seek tables land.
- `media/tests/hevc.rs` and `media/tests/vp9.rs` now run under both backends.

The pure-vs-FFmpeg measurement table landed in `docs/perf.md` (2026-12-14).
Deferred to later phases:

1. **Phase 2 (remaining)**: real keyframe seek tables and `ctts` composition
   timestamps.
2. **Phase 3**: `--probe`/`codecs`/`version` wording per backend, a CI job that
   builds the pure backend without FFmpeg, and release archives.

## Consequences

- A contributor can build and test the player with ordinary Rust tools alone:
  `cargo build -p tmplay --no-default-features --features pure-rust` links no
  FFmpeg, no dav1d and no C compiler. All pure codec crates are configured with
  `default-features = false` where needed so no assembler (nasm) is required.
- The default FFmpeg build, crate dependency ring and all existing tests are
  unchanged. `media` still owns the only FFmpeg reference; no crate above it
  sees a backend type.
- The pure build now matches FFmpeg on the audio-only fixture matrix, cover
  art, the AV1, HEVC and VP9 fixtures and MP4 rotation; real keyframe seek
  tables and `ctts`/VFR timestamps remain for the rest of Phase 2. The pure
  build is also slightly slower on H.264, holds a few frames for B-frame or
  HEVC display-order output, and decodes VP9 from the start on a Matroska seek.
- Symphonia's isomp4 reader drops its pending atom at EOF, so a seek after EOF
  reopens the reader; this is contained in `pure/mod.rs`.
- Pure MP4 timestamps are assigned from the probed constant frame rate and
  display order (Symphonia 0.6.1's isomp4 reader ignores `ctts`). Variable
  frame-rate files need `ctts` parsing in Phase 2.
- Licence surface: Symphonia is MPL-2.0, `rusty_h264` BSD-2-Clause,
  `rust_h265` MIT/Apache-2.0, `rusty_vp9` Apache-2.0, `fabric_av1`
  MIT/Apache-2.0, `yuv` and `pic-scale` BSD-3-Clause/Apache-2.0, `rubato` and
  `opus-decoder` MIT/Apache-2.0, `lofty` MIT/Apache-2.0; all are already
  permitted by `deny.toml`.

## Alternatives considered

| Alternative | Why it loses |
|---|---|
| Keep FFmpeg as the only backend | Every fresh clone needs a C toolchain and a long static FFmpeg build; the project cannot test the decoder path without them |
| Spawn `ffmpeg`/`ffprobe` child processes behind the pure feature | Reintroduces the sidecar binary ADR 003 rejects and changes timing/pre-roll semantics |
| Use `rusty_h264`'s default features | Defaults include `asm` (nasm) and a global allocator installed process-wide; `default-features = false, features = ["std"]` keeps the build toolchain-free |
| Use Symphonia's `exp-video-codecs` decoder trait | It is experimental and has no H.264 decoder; Symphonia is used for demuxing/audio and the video decoders stay explicit |
| Use `rav1d` immediately for AV1 | Its public surface is a C ABI (`unsafe`), while the workspace denies `unsafe_code`; `fabric_av1` is a safe, zero-dependency pure-Rust decoder that covers the committed 8/10-bit fixtures |
| Split `Media` into two public player types | Violates ADR 002 (one home per type) and leaks the backend choice into `playback` and the surfaces; the shared core keeps one `Media` |
| Drop the FFmpeg backend | FFmpeg still covers the long tail of containers, codecs and hardware-accelerated paths while the pure matrix grows |
