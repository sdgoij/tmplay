# ADR 003 — Decode in-process with linked FFmpeg

- Status: Accepted
- Date: 2026-11-30
- Related: ADR 001, ADR 004
- Supersedes: the rejected sidecar draft (no child processes)

## Context

tmplay needs to demux and decode the containers and codecs users actually
have: MP4/H.264, MKV/H.264/HEVC/AV1, WebM/VP9/Opus, and whatever else is in the
file. A general decoder is a large, C, platform-specific dependency with its
own licence and its own build system.

The maintainer rejected the first draft, which spawned `ffmpeg`/`ffprobe` and
read raw frames from pipes: tmplay must not depend on sidecar binaries. The
remaining approaches are:

1. Link FFmpeg's libraries in-process through a safe Rust wrapper.
2. Link FFmpeg through lower-level bindings (`rsmpeg`).
3. Use GStreamer.
4. Use pure-Rust decoders (`symphonia` for audio, `openh264`/`dav1d` bindings
   for video).
5. Use the platform's media framework.
6. Spawn `ffmpeg` (rejected).

## Decision

Decode in-process with the `ffmpeg-next` crate, the safe wrapper over
`libavformat`, `libavcodec`, `libswscale` and `libswresample`.

- `ffmpeg-next` is built with only `codec`, `format`, `software-scaling` and
  `software-resampling`; `avdevice` and `avfilter` are not linked.
- `crates/media` opens the file with `ffmpeg::format::input`.
- One demux/decode thread per playback reads packets and sends them to a video
  decoder and an audio decoder. There is no child process and no pipe.
- Video is decoded to its native pixel format, then scaled by `swscale` to the
  exact RGB24 rectangle the terminal layout asks for. The encoder never
  rescales.
- Audio is decoded, then resampled by `swresample` to 48 kHz stereo f32 for the
  `cpal` device. Planar and packed formats are both handled.
- Timestamps come from the stream timebase and the frame's PTS, converted with
  rational arithmetic. There is no forced constant frame rate; VFR plays as
  VFR, and the scheduler's frame selection uses the timestamps.
- A seek calls `Input::seek` with a backward range, flushes both decoders, then
  decodes and discards frames before the target PTS. No process restart.
- The binding crate is the only unsafe boundary. Our crates stay
  `unsafe_code = "deny"`. If a direct `ffmpeg::ffi` call is ever needed, it gets
  a scoped allow, a `SAFETY:` note per call, and an amendment to this ADR.
- The build links one pinned, statically built FFmpeg, found through
  `FFMPEG_DIR` (named in `.cargo/config.toml`). `cargo xtask ffmpeg build`
  builds it from `xtask/ffmpeg-source.pin` without GPL or nonfree components,
  publishes the prefix once per pin and host, and every build links that prefix.
  There is no shared-library or `pkg-config` build; see the 2026-12-03
  amendment that removed it.
- CI installs the static prefix for the version the binding supports, building
  it when the pin has no published asset. The `media` crate's `build.rs`/CI
  records the minimum.
- Exit code 4 means "decoder or codec unavailable / failed to initialise";
  exit 5 means "file missing, unreadable or no decodable video stream".
- There is no `--ffmpeg`, `--ffprobe` or `TMPLAY_FFMPEG`.

## Rationale

- **No sidecar process.** The player is one process: no PATH lookup, no child
  to reap, no pipe framing, no version skew between a binary and the player.
- **True timestamps.** The demuxer gives packet and frame PTS directly. The
  sidecar design had to normalise to a constant rate because rawvideo carries
  no timestamps; in-process does not.
- **One demux pass.** Video and audio come from the same demuxer, so a 4K file
  is read once.
- **Exact seeking.** `Input::seek` plus decoder flush is the library's own
  path; there is no process restart and no keyframe-only approximation.
- **A safe wrapper.** `ffmpeg-next` exposes frames, planes, scalers and
  resamplers through safe Rust. `rsmpeg` is MIT but is a thin, unsafe-heavy
  binding; the unsafe policy is worth more than the licence difference.
- **Licence isolation is still possible.** A release can build FFmpeg without
  `--enable-gpl` and link it; the player's own code stays MIT/Apache-2.0. The
  FFmpeg build's licence and notices are recorded in the release.

## Consequences

Positive:

- One process, one decode thread, one set of buffers.
- VFR, rotation and exact seeks work from the container's own metadata.
- Audio and video are decoded in one pass and resampled in-process.
- A future hardware-decode path is an `ffmpeg` hwaccel configuration behind
  the same decoder port, not a new protocol.

Negative:

- A C toolchain (and `nasm` for x86_64) or the published prefix is a build
  prerequisite. The README and CI must carry this.
- A decoder bug can abort the whole process; there is no child to isolate it.
  The mitigations are a pinned FFmpeg, fixtures, fuzzed inputs and a decode
  thread, not a claim of isolation.
- Linking a system FFmpeg means the system's codec set and version decide what
  plays. `--probe` prints both.
- LGPL compliance: a distributed binary linked against FFmpeg must ship the
  FFmpeg licence and offer the relinking terms for a dynamic build, or use the
  LGPL static build and its object-file requirement. This is a release task,
  not a runtime one.
- Static binaries are large, and building the prefix from source is slow; the
  prefix is built once per pin and host and fetched after that.

## Alternatives considered

| Alternative | Why not |
|---|---|
| Spawn `ffmpeg`/`ffprobe` | Rejected by the maintainer: no sidecar binaries |
| `rsmpeg` | MIT and capable, but its API is unsafe-heavy; it would put `unsafe` in `media` |
| `ac-ffmpeg` | A smaller safe wrapper; fewer features and a smaller maintenance surface, revisit if `ffmpeg-next` lags |
| Pure Rust (`symphonia`, `openh264`, `dav1d`) | No general video decoder; a matrix of one-codec crates is not a player |
| GStreamer | A runtime plugin surface larger than the player, with its own packaging story |
| Platform frameworks | Three implementations, three test stories, and no consistent Linux story |
| Bundle/copy an ffmpeg binary | Still a sidecar, plus redistribution and versioning |

## Amendment log

- 2026-11-30: Replaced the sidecar decision with in-process `ffmpeg-next`.
  The ring, the audio clock and the test layers are unchanged.
- 2026-11-30: M3 linked the system FFmpeg through `ffmpeg-next` with the
  `non-exhaustive-enums` feature. A rolling FFmpeg snapshot can add a side-data
  enum value before the wrapper gates it for a release, and the wildcard arm is
  what keeps the wrapper compiling across those builds. `media` checks a side
  data's payload length before converting its type, so an unknown type is
  skipped rather than panicked on. M3 decodes on the presentation thread; the
  dedicated demux/decode thread and its bounded queue land with audio in M4.
- 2026-11-30: M4 moved demux and decode to one thread per playback with a
  bounded video queue (3 frames) and a bounded audio queue (8 chunks). A full
  queue blocks the thread, which is the backpressure: audio is never dropped,
  and video is dropped later by the scheduler, not by the decoder. `Media`
  exposes non-blocking `Poll` reads and a generation number: a seek discards
  queued pre-seek items instead of racing a drain. The thread owns every FFmpeg
  context but the scaler and the resampler, which are not `Send` and are built
  on the thread where their frames live. `swresample` produces the device's one
  format, f32 packed stereo 48 kHz, so the device path has no conversion code.
  The audio stream's absence is not an error; an absent decoder for a declared
  audio stream is exit 4, like video.
- 2026-11-30: The local build discovers FFmpeg itself. `scripts/ffmpeg-dir.sh`
  chooses an explicit `FFMPEG_DIR`, then the pinned tree under
  `target/ffmpeg-ci/`, then `C:\Program Files\ffmpeg`, and only on Windows; a
  Linux or macOS host sees an empty answer and keeps using `pkg-config`.
  `scripts/cargo.sh` sources it for every `just` recipe, and the pre-commit hook
  sources the same file. The tree's `bin/` is added to `PATH` (in POSIX form, so
  a drive-letter colon is not misread) for the shared libraries at run time.
  A bare `cargo` command is not wrapped and still needs `FFMPEG_DIR`; a
  `[env]` in `.cargo/config.toml` cannot be scoped to one host
  (`[target.<triple>.env]` is ignored), and a global one would break the
  `pkg-config` platforms.
- 2026-11-30: The pin and the extraction are one file and one script.
  `scripts/ffmpeg.pin` holds the URL and digest; both CI jobs and
  `scripts/ffmpeg-fetch.sh` read it, so the workflow no longer carries its own
  copy. The script downloads, verifies and unpacks into `target/ffmpeg-ci/` on
  Windows only, exporting `FFMPEG_DIR` and the tree's `bin` when
  `GITHUB_ENV`/`GITHUB_PATH` exist. It is a no-op when `FFMPEG_DIR` is set,
  when the tree is already unpacked, or on a `pkg-config` platform. An offline
  machine with a local install falls back to it only when the download fails;
  a checksum mismatch is always fatal. `just` runs the fetch as a dependency
  of every recipe that builds, so a fresh clone needs no manual download.
  A repository `.cargo/config.toml` is still deliberately absent: the same
  checkout opened in WSL would read it and point the Linux build at the MSVC
  tree. Bare `cargo` therefore uses `just ffmpeg` to print the directory and
  exports `FFMPEG_DIR` itself.
- 2026-11-30: M5 added `Media::set_target(Size)`. A resize sends the new
  rectangle to the decode thread, which rebuilds the scaler and leaves the
  demuxer, both decoders and the audio track alone. The player drops queued
  frames whose size is not the layout's target, so the picture switches within
  the queue depth. A resize is deliberately not implemented as a seek: a seek
  would flush audio and force a clock rebase the resize does not need.
- 2026-12-01: M6 defined the release. `scripts/release.sh` builds the host's
  binary, refuses to write an archive unless `tmplay --version` matches the
  tag, and stages `LICENSE.md`, `README.md` and `packaging/NOTICE.md`. The
  Windows archive also carries the five pinned `lgpl-shared` DLLs the process
  loads; they are replaceable shared libraries, which is the LGPL relinking
  condition for a dynamic link. Linux and macOS archives ship no FFmpeg and
  link the system libraries, so the distribution stays the licensor and the
  replaceable copy. `NOTICE.md` names the FFmpeg-Builds release, the exact
  FFmpeg revision, the source locations, and that no GPL or nonfree component
  is enabled. `cargo-deny` keeps covering the Cargo graph; FFmpeg's licence is
  a distribution concern recorded here, not a crate licence.
- 2026-12-01: The `vendored` feature enables `ffmpeg-next/build` and
  `ffmpeg-sys-next/build-portable`. `ffmpeg-next` 9.1 does not forward
  `build-portable`, so `media` names the sys crate as an optional dependency
  to set it; without it the sys build passes `-march=native -mtune=native`,
  which MSVC rejects and which would tie a release binary to the build host's
  CPU. Verified on Linux (WSL): the result is static (`ldd` lists only libc,
  libm, libgcc_s and ALSA), `CONFIG_GPL`, `CONFIG_NONFREE` and
  `CONFIG_VERSION3` are all unset, the binary is 28.8 MB, and it decoded and
  encoded the 1080p30 fixture at 4.6 ms/frame (218 fps) in the measurement.
  The MSVC path builds FFmpeg but fails in FFmpeg's own `make install` rule
  under GNU make and Git's `sh`, so the release uses the prefix script below
  instead of the bindings' build path; `vendored` remains a user route.
- 2026-12-01: The Windows archive links FFmpeg statically and ships no DLLs;
  the DLL bundle was rejected as the distribution shape. The sys crate's MSVC
  build path cannot be used for this: it checks for `lib/libavutil.a` while
  FFmpeg's MSVC build emits `avutil.lib`, and its `make install` header rule
  produces a command line Git's `sh` truncates. `scripts/static-ffmpeg.sh`
  therefore clones FFmpeg at the revision in `scripts/ffmpeg-source.pin`,
  configures it LGPL-only (`--toolchain=msvc --enable-static --disable-shared
  --enable-pic --disable-programs --disable-doc --disable-avdevice
  --disable-avfilter --disable-network --disable-autodetect --disable-gpl
  --disable-nonfree --disable-version3`), runs `make`, and stages
  the `.lib` files and headers itself. Rust is built with `+crt-static` so both
  sides use the static CRT, and the system import libraries FFmpeg needs are
  named explicitly. Verified: the executable imports only OS DLLs (`objdump
  -p` lists kernel32, ole32, oleaut32, combase, mmdevapi, ws2_32, bcrypt,
  ntdll and API sets; no `av*`), it is 19.6 MB, it runs with `PATH` reduced to
  `System32;C:\Windows`, and the measurement test built the same way decoded
  the 1080p30 fixture at 4.7 ms/frame. Static linking carries the LGPL
  relinking obligation: `packaging/NOTICE.md` names the source revision, the
  configure line and the build script, and offers the object files and static
  libraries on request.
- 2026-12-01: The Linux release archive also links FFmpeg statically, so
  Windows and Linux each ship one self-contained executable; macOS keeps the
  Homebrew shared libraries. Static is the default in `scripts/release.sh` for
  Windows and Linux, and `--dynamic` preserves the shared/DLL builds for anyone
  who prefers them. `scripts/static-ffmpeg.sh` covers both hosts: Linux
  configures without `--toolchain=msvc` and stages `libav*.a`; the prefix is
  `target/ffmpeg-static/prefix`. The separate `vendored` CI job is gone; the
  archive job exercises the static build, and `just vendored` remains for the
  bindings' own path. The caching this paragraph described was replaced; see
  the entry below.
- 2026-12-01: A release tag may be a pre-release of the workspace version.
  `scripts/release.sh` compares the tag's base (`0.1.0` from
  `v0.1.0-preview.1`) with `tmplay --version`, so a preview tag packages the
  unmodified crate version instead of forcing a `[workspace.package]` bump for
  every tag. A tag on a commit that names another version still refuses to
  write an archive, and the archive name keeps the full tag version.
- 2026-12-01: The static prefix is published once per pin and host instead of
  being rebuilt in every archive job. `scripts/ffmpeg-stage1.sh` builds it,
  packs `prefix/` with a `SHA256SUMS`, and publishes a prerelease tagged
  `ffmpeg-stage1-<commit>-<host>-r<recipe>`, where the recipe segment is bumped
  when the configure flags change so a stale prefix is never fetched;
  `.github/workflows/ffmpeg-stage1.yml` owns
  that build, `ci.yml` calls it only while the pin is unpublished, and the
  archive jobs `fetch` the asset and verify the hash. `actions/cache` could not
  do this: a cache is scoped to the branch that saved it, is not written when
  the job that populated it fails, and it carried the FFmpeg *source* tree out
  of `target/` and back into a later run as a half-clone whose checkout then
  failed. Publishing the artifact — the `stage1` idea in minixrs — is durable,
  visible on the releases page, and usable locally with `just static-fetch`.
  The pin holds the full commit id: a blobless clone can only fetch an object
  by its full id, and that id names the release.
- 2026-12-01: The macOS archive links FFmpeg statically too, so every release
  is one executable that needs no third-party libraries; only Apple's system
  frameworks stay dynamic, because macOS ships no static libSystem. The prefix
  recipe is the same: `scripts/ffmpeg-stage1.sh` gained a Darwin host and
  `static-ffmpeg.sh` builds with `--features static-link`. x86_64 needs nasm
  (the stage1 workflow installs it, since configure would otherwise fall back
  to a crippled build), and `pack`/`fetch` use Perl's `shasum` where GNU's
  `sha256sum` does not exist. The minimum macOS is pinned to 11.0 for both
  Rust and FFmpeg's objects, so a runner's Xcode update cannot quietly raise
  it. Static is now the default in `scripts/release.sh` on every host.
  Verified on macOS 26.2 (arm64): `otool -L` lists only
  `/System/Library/Frameworks/*`, `/usr/lib/libSystem.B.dylib` and
  `/usr/lib/libiconv.2.dylib`, `minos 11.0`, 19 MB, and the binary played both
  fixtures at 10 fps, deleted the image and left the alternate screen.
- 2026-12-01: The macOS archives are cross-compiled on the Intel runner. The
  arm64 pool is usually saturated, one SDK holds both slices, and clang picks
  the slice with `--target`, so the two architectures cost one job instead of a
  wait. `scripts/ffmpeg-stage1.sh` takes a target triple for `build`, `prefix`,
  `pack`, `publish` and `fetch` (defaulting to the host's) and configures a
  cross target with `--enable-cross-compile --arch=<aarch64|x86_64>
  --target-os=darwin --extra-cflags=--target=<triple> --extra-ldflags=...`;
  x86_64 still needs nasm for its assembly, aarch64 does not. A cross prefix
  lives in `target/ffmpeg-static/prefix-<triple>` while the native one keeps
  `target/ffmpeg-static/prefix`, and the packed asset holds the directory under
  its own name, so `fetch` unpacks either without a second idea of the layout.
  `scripts/static-ffmpeg.sh` and `scripts/release.sh` take the target, build
  into `target/<triple>/release/`, and name the archive after it. A cross
  archive skips the `--version` run -- the binary cannot execute on the
  builder -- and is verified against Cargo.toml's version instead; the native
  archives still run theirs, and CI checks with `lipo` that each macOS archive
  is the architecture it names. Targets other than the host's and the two
  macOS architectures are refused. Verified on macOS 26.2 (arm64): the x86_64
  prefix and binary build on the arm64 host, `lipo -archs` says `x86_64`, the
  binary runs under Rosetta and plays `av.mp4` at 10 fps, and `release.sh
  --target x86_64-apple-darwin` writes `tmplay-0.1.0-x86_64-apple-darwin`.
- 2026-12-03: Static is the only linkage. Development, the gate and the release
  all link the pinned static prefix; the shared-library build is gone.
  `scripts/ffmpeg-dir.sh`, `scripts/ffmpeg-env.sh`, `scripts/ffmpeg-fetch.sh`,
  `scripts/ffmpeg.pin` (the shared-tree pin) and `scripts/cargo.sh` are deleted,
  along with the `vendored` and `static-link` features, `release.sh`'s
  `--dynamic` branch and its DLL bundle, and the `pkg-config`/brew/apt install
  steps in CI. `media` enables `ffmpeg-sys-next/static` unconditionally. One
  artifact shape -- no runtime DLLs, no distribution libav, the same decoder in
  a contributor's test and in a release -- was worth the fast
  `pkg-config` development build; a developer pays a download of the published
  prefix, not a version skew between what they test and what ships.
- 2026-12-03: The workspace carries a `.cargo/config.toml` after all. It sets
  `FFMPEG_DIR` to `target/ffmpeg-static/prefix` (`relative = true`) and, for
  `x86_64-pc-windows-msvc`, the `+crt-static` and system-library link arguments
  that `static-ffmpeg.sh` used to export. A bare `cargo` -- and so
  rust-analyzer -- now finds the prefix the `just` recipes use, with no
  exported variable. This reverses the 2026-11-30 entry: that objection was a
  global `[env]` pointing a `pkg-config` platform at the MSVC tree, and there
  are no `pkg-config` platforms left. A real `FFMPEG_DIR` still wins over
  `[env]`, which is how `cargo xtask static <triple>` names
  `prefix-<triple>` for a cross build and how a checkout sharing `target/` with
  another OS can point at its own prefix. The rustflags are target-scoped, so a
  Linux or macOS checkout is unaffected.
- 2026-12-03: The build automation moved from `scripts/*.sh` to the `xtask`
  crate, invoked as `cargo xtask` through an alias in `.cargo/config.toml`. The
  tasks are `static`, `release`, `workflows` and `ffmpeg
  resolve|prefix|build|pack|publish|fetch`; `ffmpeg-source.pin` moved to
  `xtask/` and is embedded in the binary, so a task finds it from any
  directory. Rust replaces the `sh`/`sed`/`cygpath`/`sha256sum`-or-`shasum`
  plumbing with `std` and `sha2`, keeps `git`, `curl`, `tar`, `make`, `gh` and
  `actionlint` as subprocesses, and puts the MSVC `link.exe` ahead of Git's the
  same way `msvc-env.sh` did. Windows archives use `%SystemRoot%\System32\tar.exe`,
  which writes zip and reads native paths where GNU tar would take a drive
  letter for a remote host. `just` and CI call the tasks, so there is one
  implementation rather than a shell wrapper and a Rust copy.
- 2026-12-03: `media::init` sets FFmpeg's logger to `Quiet`. stderr is the
  same terminal the player owns, so a format warning during a mid-session open
  (a playlist item's MP3 artwork probe, for example) would overwrite the
  picture. Every failure the player acts on is already a typed `MediaError`,
  and `--probe` reports the build's codecs directly.
- 2026-12-03: Linux aarch64 joined the gate and the release. It is built and
  tested natively on the `ubuntu-24.04-arm` runner, so the arm64 archive is not
  a cross build: the same configure line builds the static prefix on the
  target's own host, and `check_target` needs no new case. The arm64 runner also
  joins the full suite, so the architecture is exercised rather than only
  packaged. Its prefix is published by the FFmpeg workflow like the other
  targets, and a pin with no asset builds it on the runner. The macOS arm64
  archive continues to be cross-built on the Intel runner, where one SDK holds
  both slices.
- 2026-12-12: Nothing about the published prefix is a "stage1" -- that word
  borrowed the bootstrap compiler's shape from minixrs, where the artifact
  really is one -- so it is renamed as what it is. The release is
  `ffmpeg-<commit>-<host>-r<recipe>`, the workflow is
  `.github/workflows/ffmpeg.yml`, the marker inside a prefix is
  `.ffmpeg-static`, the pack directory is `target/ffmpeg-asset` so it no
  longer shares a name with the source cache, and the release-location
  override is `TMPLAY_FFMPEG_BASE`. `ci.yml` also triggers the build
  from the missing release itself, on `main` as well as on a tag: a pin bump
  used to leave the prefixes unpublished, and every runner then failed the gate
  trying to build one inline without meson. The gate and the full suite depend
  on that job, so a bump publishes one prefix instead of nine runners racing to
  build their own. A pull request still cannot publish (a fork has no write
  token) and keeps building inline.
- 2026-12-12: The build finds its own MSVC environment. `cargo xtask ffmpeg
  build` refused to run unless it was started from an x64 Native Tools prompt,
  which left a clean clone buildable in CI and nowhere else on Windows;
  `vswhere` now locates the C++ toolset and `vcvars64.bat`'s environment is
  adopted for the C steps, so any shell works. `cargo xtask doctor` reports what
  a source build needs on the host and what is missing, which is the one place
  the answer to "what do I need to build this" lives.
- 2026-12-12: A replaced prefix relinks the tree. `FFMPEG_DIR` keeps its path
  when a prefix is republished, so cargo saw nothing changed and a `target/`
  restored from a cache kept binaries linked against the previous archive: a
  cached CI run executed AV1 tests from the r1 era and reported `Function not
  implemented` although the installed prefix decoded. `fetch` and `build` record
  the tag they linked in `target/.ffmpeg-prefix` and drop `ffmpeg-sys-next` when
  it differs.
