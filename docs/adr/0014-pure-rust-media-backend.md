# ADR 014 — A pure-Rust media backend behind a build-time feature

- Status: Accepted (Phases 0–3 landed)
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
  stereo. `pure::metadata` reads the MP4 `tkhd` display rotation, `stts`/`ctts`
  composition timing and `stss` sync samples, plus Matroska `Colour` HDR/bit-depth
  records Symphonia drops; `pure::mkv` reads the Matroska `Cues` index and opens
  a virtual cluster stream for seeking. Symphonia's
  MP3/FLAC/Vorbis/PCM/ALAC/ADPCM decoders feed that resampler; AAC decodes
  through `rusty_aac` (mono through 7.1, downmixed to stereo), Ogg/MP4 Opus
  decodes through `opus-decoder` with pre-skip and packet trims, and AC-3/E-AC-3
  decodes through `oxideav-ac3` with built-in stereo downmix, including the
  E-AC-3 adaptive hybrid transform and enhanced coupling tools. A video file
  whose audio codec this build cannot decode opens video-only instead of
  failing (an audio-only file still returns `CodecUnavailable`). Attached cover
  art is read with `lofty` and decoded with `image`. H.264 B-pictures are
  reordered by POC in a small display-order buffer while carrying each packet's
  timestamp; HEVC parameter sets come from the `hvcC` record and VP9's bit depth
  is read from the first packet's uncompressed header.

Feature forwarding keeps the choice at the binary:

| Command | Backend |
|---|---|
| `cargo build -p tmplay` | linked FFmpeg (unchanged) |
| `cargo build -p tmplay --no-default-features --features pure-rust` | pure Rust media, no FFmpeg/media C build; TLS may use ring |
| `just build-rust` / `just test-rust` / `just gate-rust` | the pure recipes |
| `just release-rust` / `cargo xtask release --pure` | a pure archive named `...-pure` |

`media` owns the backend features. `playback` and `gpui-player` default to
`media/ffmpeg`; `tmplay` exposes the `ffmpeg` (default) and `pure-rust` features,
both forwarding to `media`. Every internal dependency edge uses
`default-features = false` so the library defaults cannot re-enable FFmpeg in a
pure build.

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
  first packet's uncompressed header at open.
- `media/tests/hevc.rs` and `media/tests/vp9.rs` now run under both backends.

### Phase 2 part 3 scope (this change)

- MP4 per-sample timing from `stts` + `ctts` + `stss`: `Mp4Timeline` normalizes
  composition times to display nanoseconds keyed by packet decode timestamps,
  supplies the average frame rate (`vfr.mp4` reports 25/3, `testsrc.mp4` 10/1)
  and lists sync samples. MP4 seeks select the latest sync sample at or before
  the target and seek to its decode timestamp with `SeekTo::Timestamp`.
- Matroska seeking reads the `Cues` index and reopens a fresh Symphonia reader
  over a virtual stream starting at the chosen cluster. The Matroska VP9
  restart-from-start workaround is removed; a file without usable cues falls
  back to reopening from the beginning with the presentation floor.
- Frames carry absolute timestamps: H.264 threads each packet's timestamp
  through POC reorder, AV1 uses the packet timestamp, HEVC pairs display-order
  output with a min-heap of timestamps anchored at the first packet after a
  seek (discarding RASL leading pictures), and VP9 passes timestamps through
  `rusty_vp9`. Files without usable timestamps keep a constant-rate fallback.
- Added `media/fixtures/vfr/vfr.mp4` and `media/tests/vfr.rs` (variable-rate
  H.264 with B-frames and `ctts`, keyframes at 0 and 500 ms); all seven cases
  pass under both backends.

### Phase 2 part 4 scope (this change)

- AC-3 and E-AC-3 through `oxideav-ac3` (MIT, pure Rust) with stereo downmix,
  E-AC-3 adaptive hybrid transform support and decoder reset on seek. Fixtures
  `audio/tone-ac3.mkv`, `audio/tone-eac3.mkv` and `audio/tone-eac3-aht.mkv`
  cover stereo AC-3, 5.1 E-AC-3 and 5.1 E-AC-3 AHT in
  `media/tests/audio_only.rs`.
- Video files with an unsupported audio codec (DTS/TrueHD/unknown) open
  video-only in the pure backend; an audio-only file with that codec still
  returns the `CodecUnavailable` error. `av/unsupported-audio.mkv` pins both
  backends in `media/tests/decode.rs`.

The pure-vs-FFmpeg measurement table landed in `docs/perf.md` (2026-12-14).

### Phase 3 scope (this change)

- `--probe` names the pure backend (`media: pure-rust (no FFmpeg)`) while the
  FFmpeg build keeps its `ffmpeg: libavformat ...` line; `codecs:` reports the
  pure codec table.
- `just gate-rust` lints and tests the whole workspace through the pure backend
  and builds `tmplay`, and the `pure` CI job runs it on all four platforms with
  no FFmpeg tools, prefix or fetch.
- `cargo xtask release --pure` (with `just release-rust`) builds the pure
  archive named `tmplay-<version>-<target>-pure`, stages
  `packaging/NOTICE-pure.md` as `NOTICE.md` with no FFmpeg or dav1d licence
  files, and `archive_pure` produces it per target. `publish` uploads both the
  FFmpeg and pure archives only when both archive jobs succeeded.

## Consequences

- A contributor can build and test the player without the FFmpeg/media toolchain:
  `cargo build -p tmplay --no-default-features --features pure-rust` links no
  FFmpeg, no dav1d and no media C build. ADR 018's HTTP/TLS transport uses
  `ring`, whose small C/assembly crypto cores may require the host C compiler or
  assembler. All pure media codec crates are configured with
  `default-features = false` where needed so their codecs need no assembler.
- The default FFmpeg build, crate dependency ring and all existing tests are
  unchanged. `media` still owns the only FFmpeg reference; no crate above it
  sees a backend type.
- The pure build now matches FFmpeg on the audio-only fixture matrix, cover
  art, the AV1, HEVC, VP9 and VFR fixtures, MP4 rotation, `ctts`/VFR timing and
  keyframe seeking. It is slightly slower on H.264 and holds a few frames for
  B-frame or HEVC display-order output.
- Symphonia's isomp4 reader drops its pending atom at EOF, so a seek after EOF
  reopens the reader; this is contained in `pure/mod.rs`.
- MP4 composition times are normalized by subtracting the minimum raw
  composition time; edit-list (`elst`) media times are not applied separately.
  The Matroska cue index is read per seek and falls back to reopening from the
  start when a file has no Cues or the virtual cluster reader cannot open.
  HEVC timestamps anchor at the first packet after construction or seek so RASL
  leading pictures before a CRA are not queued.
- Licence surface: Symphonia is MPL-2.0, `rusty_h264` BSD-2-Clause,
  `rust_h265` MIT/Apache-2.0, `rusty_vp9` Apache-2.0, `fabric_av1`
  MIT/Apache-2.0, `yuv` and `pic-scale` BSD-3-Clause/Apache-2.0, `rubato` and
  `opus-decoder` MIT/Apache-2.0, `rusty_aac` Apache-2.0, `oxideav-ac3` and
  `oxideav-core` MIT, `lofty` MIT/Apache-2.0; all are already permitted by
  `deny.toml`. ADR 018 adds `ureq` (MIT/Apache-2.0), `rustls`
  (Apache-2.0/ISC/MIT), `ring` (ISC) and `webpki-roots`
  (CDLA-Permissive-2.0); `deny.toml` allows the latter explicitly. A pure
  archive travels with `packaging/NOTICE-pure.md` staged as `NOTICE.md`, naming
  those crates and their licences instead of FFmpeg's and dav1d's.
- Unsupported audio in a pure-build video file is skipped rather than failing
  the open. Downmix is fixed at stereo (LFE omitted, no user-selectable
  layout).

## Alternatives considered

| Alternative | Why it loses |
|---|---|
| Keep FFmpeg as the only backend | Every fresh clone needs a C toolchain and a long static FFmpeg build; the project cannot test the decoder path without them |
| Spawn `ffmpeg`/`ffprobe` child processes behind the pure feature | Reintroduces the sidecar binary ADR 003 rejects and changes timing/pre-roll semantics |
| Use `rusty_h264`'s default features | Defaults include `asm` (nasm) and a global allocator installed process-wide; `default-features = false, features = ["std"]` keeps the media codec build free of assembly. ADR 018's TLS `ring` may still need the host C toolchain |
| Use Symphonia's `exp-video-codecs` decoder trait | It is experimental and has no H.264 decoder; Symphonia is used for demuxing/audio and the video decoders stay explicit |
| Use `rav1d` immediately for AV1 | Its public surface is a C ABI (`unsafe`), while the workspace denies `unsafe_code`; `fabric_av1` is a safe, zero-dependency pure-Rust decoder that covers the committed 8/10-bit fixtures |
| Implement AC-3/E-AC-3 from scratch | `oxideav-ac3` is pure Rust, MIT-licensed and already covers AC-3/E-AC-3 including adaptive hybrid transform and enhanced coupling |
| Use Symphonia's AAC decoder for every AAC stream | It rejects more than two channels (`aac: aac too complex`); `rusty_aac` is zero-dependency, Apache-2.0 and covers mono through 7.1 and PCE layouts |
| Split `Media` into two public player types | Violates ADR 002 (one home per type) and leaks the backend choice into `playback` and the surfaces; the shared core keeps one `Media` |
| Drop the FFmpeg backend | FFmpeg still covers the long tail of containers, codecs and hardware-accelerated paths while the pure matrix grows |

## Amendment log

- 2026-12-22: ADR 018 M2 landed the unified HTTP/TLS transport. The pure build
  still has no FFmpeg, dav1d or media C build, but `ring` can require a host C
  compiler/assembler; the release notice and pure-build wording were amended
  rather than claiming a toolchain-free build.
