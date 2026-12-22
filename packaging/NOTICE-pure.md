# Notices for a pure-Rust tmplay release

tmplay itself is MIT OR Apache-2.0; see `LICENSE.md`.

This archive is a pure-Rust media build (`--no-default-features --features
pure-rust`, ADR 014). It links no FFmpeg, no dav1d and no FFmpeg/media C build:
the executable is decoded and resampled by Rust crates. ADR 018's HTTP/TLS
transport uses `ring`, which carries small C/assembly crypto cores and may
require a host C compiler or assembler. On macOS the executable still loads
Apple's system frameworks, which Apple does not provide as static libraries.

## Media crates

The backend depends on these crates, pinned in the workspace's `Cargo.lock`:

| Crate | Role | Licence |
|---|---|---|
| `symphonia` | container demuxing and audio codecs | MPL-2.0 |
| `rusty_h264` | H.264 decoding | BSD-2-Clause |
| `rust_h265` | HEVC decoding | MIT OR Apache-2.0 |
| `rusty_vp9` | VP9 decoding | Apache-2.0 |
| `fabric_av1` | AV1 decoding | MIT OR Apache-2.0 |
| `yuv` | planar YUV to RGB conversion | BSD-3-Clause OR Apache-2.0 |
| `pic-scale` | resizing to the layout target | BSD-3-Clause OR Apache-2.0 |
| `rubato` | audio resampling to 48 kHz | MIT OR Apache-2.0 |
| `opus-decoder` | Opus decoding | MIT OR Apache-2.0 |
| `rusty_aac` | AAC decoding including multichannel layouts | Apache-2.0 |
| `oxideav-ac3` | AC-3/E-AC-3 decoding including adaptive hybrid transform | MIT |
| `oxideav-core` | codec types used by `oxideav-ac3` | MIT |
| `lofty` | embedded cover and tag reading | MIT OR Apache-2.0 |
| `image` | embedded JPEG/PNG cover decoding | MIT OR Apache-2.0 |
| `url` | media location and playlist URI resolution | MIT OR Apache-2.0 |
| `ureq` | blocking HTTP transport | MIT OR Apache-2.0 |
| `rustls` | TLS client configuration | Apache-2.0 OR ISC OR MIT |
| `ring` | rustls cryptography provider | ISC |
| `webpki-roots` | TLS trust anchors | CDLA-Permissive-2.0 |

Symphonia is MPL-2.0; the corresponding source for the pinned version is
available from <https://crates.io/crates/symphonia> and
<https://github.com/pdeljanov/Symphonia>. The remaining crates are under
permissive licences listed above; their source is available from crates.io at
the versions in `Cargo.lock`. The workspace's `deny.toml` policy checks the
full dependency graph's licences and advisories on every change. The TLS
dependencies are included because the pure archive also supports remote media.
