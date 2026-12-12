# Notices for a tmplay release

tmplay itself is MIT OR Apache-2.0; see `LICENSE.md`.

## FFmpeg

tmplay decodes through FFmpeg, linked in-process (ADR 003). FFmpeg is
LGPL-2.1-or-later when built without `--enable-gpl`; the builds named here
enable neither GPL nor nonfree components.

- **Windows, Linux and macOS.** FFmpeg is linked statically into the
  executable; the archive ships no libraries at all. On macOS the executable
  still loads Apple's system frameworks (`AudioToolbox`, `CoreFoundation`, ...),
  which Apple does not provide as static libraries; what it does not need is a
  Homebrew FFmpeg. The libraries were built from FFmpeg
  revision `b19b76de5528db185d0887a931957afbb16d3194` (`release/9.1`) by
  `cargo xtask ffmpeg build`,
  configured with `--enable-static --disable-shared --enable-pic
  --enable-libdav1d --disable-programs --disable-doc --disable-avdevice
  --disable-avfilter --disable-network --disable-autodetect --disable-gpl
  --disable-nonfree --disable-version3` (Windows adds `--toolchain=msvc`). The archives cover
  Linux (`x86_64` and `aarch64`), Windows (`x86_64`) and macOS (`x86_64` and
  `arm64`), each built from the revision above by `cargo xtask ffmpeg build`.
  The licence texts travel with the archive as
  `LICENSE-FFmpeg-COPYING.LGPLv2.1.txt` and
  `LICENSE-FFmpeg-COPYING.LGPLv3.txt`.

  Static linking means an FFmpeg change requires relinking tmplay. The source
  revision, the exact configure line and the build script are named above, and
  the project will provide the object files and static libraries used for this
  build on request, so a recipient can rebuild with a modified FFmpeg.

Corresponding source is at <https://github.com/FFmpeg/FFmpeg>; the static build
is `cargo xtask ffmpeg build` in the tmplay source tree, which the FFmpeg
stage1 workflow runs. The FFmpeg revision is pinned in
`xtask/ffmpeg-source.pin`.

No FFmpeg GPL or nonfree component is enabled: `ffmpeg-next`'s
`build-license-gpl` and `build-license-nonfree` features are never used, and the
static configure passes `--disable-gpl --disable-nonfree --disable-version3`.
The prefix is published once per pin and host and fetched by every later build,
so the archives and a developer's build link the same FFmpeg.

## dav1d

tmplay decodes AV1 with dav1d, vendored into the static build (ADR 009) and
linked through FFmpeg's `libdav1d` wrapper. dav1d is BSD-2-Clause.

The library was built from dav1d revision
`6c7bee685677fd997a431302be4fea8ea4017606` (`1.5.5`) by the same
`cargo xtask ffmpeg build`: meson stages it under the FFmpeg build cache
(`target/ffmpeg-static/dav1d/` by default), and the FFmpeg configure links it
through `--enable-libdav1d`. The licence text travels with the archive as
`LICENSE-FFmpeg-COPYING.dav1d.txt`.

Corresponding source is at <https://github.com/videolan/dav1d>; the revision is pinned in `xtask/dav1d-source.pin`.
