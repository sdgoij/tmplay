# Notices for a tmplay release

tmplay itself is MIT OR Apache-2.0; see `LICENSE.md`.

## FFmpeg

tmplay decodes through FFmpeg, linked in-process (ADR 003). FFmpeg is
LGPL-2.1-or-later when built without `--enable-gpl`; the builds named here
enable neither GPL nor nonfree components.

- **Windows and Linux.** FFmpeg is linked statically into the executable; the
  archive ships no libraries at all. The libraries were built from FFmpeg
  revision `b19b76de5528db185d0887a931957afbb16d3194` (`release/9.1`) by
  `scripts/ffmpeg-stage1.sh`,
  configured with `--enable-static --disable-shared --enable-pic
  --disable-programs --disable-doc --disable-avdevice --disable-avfilter
  --disable-network --disable-autodetect --disable-gpl --disable-nonfree
  --disable-version3` (Windows adds `--toolchain=msvc`). The licence texts
  travel with the archive
  as `LICENSE-FFmpeg-COPYING.LGPLv2.1.txt` and
  `LICENSE-FFmpeg-COPYING.LGPLv3.txt`.

  Static linking means an FFmpeg change requires relinking tmplay. The source
  revision, the exact configure line and the build script are named above, and
  the project will provide the object files and static libraries used for this
  build on request, so a recipient can rebuild with a modified FFmpeg.
- **macOS.** The archive does not ship FFmpeg. tmplay links Homebrew's shared
  libraries (`libavformat`, `libavcodec`, `libavutil`, `libswscale`,
  `libswresample`), whose licence text and replacement come from Homebrew.

Corresponding source is at <https://github.com/FFmpeg/FFmpeg>; the static build
script is `scripts/ffmpeg-stage1.sh` in the tmplay source tree, which
`scripts/static-ffmpeg.sh` calls and which the FFmpeg stage1 workflow runs. The
FFmpeg revision is pinned in `scripts/ffmpeg-source.pin`.

No FFmpeg GPL or nonfree component is enabled: `ffmpeg-next`'s
`build-license-gpl` and `build-license-nonfree` features are never used, and the
static configure passes `--disable-gpl --disable-nonfree --disable-version3`.
`cargo build -p tmplay --features vendored` is the equivalent static route
through the bindings' own build; the release archives use the script so the
prefix can be published once per pin and fetched by every later build.
