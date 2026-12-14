# ADR 014 — A pure-Rust media backend behind a build-time feature

- Status: Accepted (Phases 0–1 landed)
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
  `yuv` converts planes to RGB24/RGBA32/BGRA32, `pic-scale` resizes to the
  layout target, and `rubato` resamples decoded audio to 48 kHz f32 stereo.
  Symphonia's AAC/MP3/FLAC/Vorbis/PCM/ALAC/ADPCM decoders feed that resampler;
  Ogg/MP4 Opus decodes through `opus-decoder` with pre-skip and packet trims.
  Attached cover art is read with `lofty` and decoded with `image`. B-pictures
  are reordered by POC in a small display-order buffer before presentation
  timestamps are assigned.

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

Deferred to later phases:

1. **Phase 2**: AV1 (`rav1d`), HEVC, VP9, rotation from the MP4 display matrix
   and MKV Colour, 10/12-bit and HDR reporting, seek to real keyframes,
   `ctts` composition timestamps.
2. **Phase 3**: `--probe`/`codecs`/`version` wording per backend, a CI job that
   builds the pure backend without FFmpeg, release archives, and the
   `docs/perf.md` pure-vs-FFmpeg table.

## Consequences

- A contributor can build and test the player with ordinary Rust tools alone:
  `cargo build -p tmplay --no-default-features --features pure-rust` links no
  FFmpeg, no dav1d and no C compiler. All pure codec crates are configured with
  `default-features = false` where needed so no assembler (nasm) is required.
- The default FFmpeg build, crate dependency ring and all existing tests are
  unchanged. `media` still owns the only FFmpeg reference; no crate above it
  sees a backend type.
- The pure build now matches FFmpeg on the audio-only fixture matrix and
  cover art, but AV1/HEVC/VP9 and rotation still return `CodecUnavailable` or
  are gated in tests until Phase 2. The pure build is also slightly slower on
  H.264 and holds a few frames for B-frame reordering.
- Symphonia's isomp4 reader drops its pending atom at EOF, so a seek after EOF
  reopens the reader; this is contained in `pure/mod.rs`.
- Pure MP4 timestamps are assigned from the probed constant frame rate and
  display order (Symphonia 0.6.1's isomp4 reader ignores `ctts`). Variable
  frame-rate files need `ctts` parsing in Phase 2.
- Licence surface: Symphonia is MPL-2.0, `rusty_h264` BSD-2-Clause, `yuv` and
  `pic-scale` BSD-3-Clause/Apache-2.0, `rubato` and `opus-decoder`
  MIT/Apache-2.0, `lofty` MIT/Apache-2.0; all are already permitted by
  `deny.toml`.

## Alternatives considered

| Alternative | Why it loses |
|---|---|
| Keep FFmpeg as the only backend | Every fresh clone needs a C toolchain and a long static FFmpeg build; the project cannot test the decoder path without them |
| Spawn `ffmpeg`/`ffprobe` child processes behind the pure feature | Reintroduces the sidecar binary ADR 003 rejects and changes timing/pre-roll semantics |
| Use `rusty_h264`'s default features | Defaults include `asm` (nasm) and a global allocator installed process-wide; `default-features = false, features = ["std"]` keeps the build toolchain-free |
| Use Symphonia's `exp-video-codecs` decoder trait | It is experimental and has no H.264 decoder; Symphonia is used for demuxing/audio and the video decoders stay explicit |
| Use `rav1d` immediately for AV1 | Its public surface is currently a C ABI (`unsafe`), while the workspace denies `unsafe_code`; it belongs in Phase 2 behind a reviewed safe wrapper or a pure-Rust API |
| Split `Media` into two public player types | Violates ADR 002 (one home per type) and leaks the backend choice into `playback` and the surfaces; the shared core keeps one `Media` |
| Drop the FFmpeg backend | FFmpeg still covers the long tail of containers, codecs and hardware-accelerated paths while the pure matrix grows |
