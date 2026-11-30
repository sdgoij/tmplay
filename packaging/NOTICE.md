# Notices for a tmplay release

tmplay itself is MIT OR Apache-2.0; see `LICENSE.md`.

## FFmpeg

tmplay decodes through FFmpeg, linked in-process (ADR 003). FFmpeg is
LGPL-2.1-or-later when built without `--enable-gpl`; the builds named here
enable neither GPL nor nonfree components.

- **Windows.** The archive ships the shared libraries from the FFmpeg-Builds
  release `autobuild-2026-11-30-12-45`, build
  `ffmpeg-n9.1-7-gb19b76de55-win64-lgpl-shared-9.1`. Its licence text is
  `LICENSE-FFmpeg.txt`. Those DLLs are ordinary shared libraries: you may
  replace any of them with a compatible LGPL build and tmplay will use the
  replacement. That relinkability is what the LGPL asks of a dynamically
  linked application.
- **Linux and macOS.** The archive does not ship FFmpeg. tmplay links the
  system's shared libraries (`libavformat`, `libavcodec`, `libavutil`,
  `libswscale`, `libswresample`), which the distribution or Homebrew provides
  and licenses. Replacing them with the package manager replaces the library
  tmplay loads.

Corresponding source is at <https://github.com/FFmpeg/FFmpeg>; the Windows build
scripts are at <https://github.com/FFmpeg-Builds/FFmpeg-Builds>. The pinned
build's FFmpeg revision is `b19b76de55`, and `scripts/ffmpeg.pin` in the source
tree records the archive URL and SHA-256.

No FFmpeg GPL or nonfree component is enabled: `ffmpeg-next`'s
`build-license-gpl` and `build-license-nonfree` features are never used, and the
pinned zip is the `lgpl-shared` build. `cargo build -p tmplay --features
vendored` builds the same LGPL-only configuration statically.
