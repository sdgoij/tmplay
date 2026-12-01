# Notices for a tmplay release

tmplay itself is MIT OR Apache-2.0; see `LICENSE.md`.

## FFmpeg

tmplay decodes through FFmpeg, linked in-process (ADR 003). FFmpeg is
LGPL-2.1-or-later when built without `--enable-gpl`; the builds named here
enable neither GPL nor nonfree components.

- **Windows.** FFmpeg is linked statically into `tmplay.exe`; the archive ships
  no DLLs. The libraries were built from FFmpeg revision `b19b76de55`
  (`release/9.1`) by `scripts/static-windows.sh`, configured with
  `--toolchain=msvc --enable-static --disable-shared --disable-programs
  --disable-doc --disable-avdevice --disable-avfilter --disable-network
  --disable-autodetect --disable-gpl --disable-nonfree --disable-version3`.
  The licence texts travel with the
  archive as `LICENSE-FFmpeg-COPYING.LGPLv2.1.txt` and
  `LICENSE-FFmpeg-COPYING.LGPLv3.txt`.

  Static linking means an FFmpeg change requires relinking tmplay. The source
  revision, the exact configure line and the build script are named above, and
  the project will provide the object files and static libraries used for this
  build on request, so a recipient can rebuild with a modified FFmpeg.
- **Linux and macOS.** The archive does not ship FFmpeg. tmplay links the
  system's shared libraries (`libavformat`, `libavcodec`, `libavutil`,
  `libswscale`, `libswresample`), which the distribution or Homebrew provides
  and licenses. Replacing them with the package manager replaces the library
  tmplay loads.

Corresponding source is at <https://github.com/FFmpeg/FFmpeg>; the Windows build
script is `scripts/static-windows.sh` in the tmplay source tree. The FFmpeg
revision is pinned in `scripts/ffmpeg-source.pin`, and the shared build used on
the other platforms in `scripts/ffmpeg.pin`.

No FFmpeg GPL or nonfree component is enabled: `ffmpeg-next`'s
`build-license-gpl` and `build-license-nonfree` features are never used, and
the static Windows configure passes `--disable-gpl --disable-nonfree
--disable-version3`. `cargo build -p tmplay --features vendored` remains the
Linux/macOS static alternative.
