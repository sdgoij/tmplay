# tmplay

A terminal media player for the kitty graphics protocol.

```sh
tmplay my-amazing-video.mp4
tmplay my-favourite-song.mp3
tmplay ~/Videos
tmplay ~/Music/roadtrip.m3u
```

The file plays in the terminal you are already in: video is scaled to the
terminal's cell grid, encoded as RGBA/RGB frames and placed with the kitty
graphics protocol; audio goes to the default output device; `q` quits and
restores the screen. A directory becomes a queue: the playable files below it
play in name order, and `<` and `>` move to the previous or next one. A named
M3U/M3U8, PLS, XSPF or WPL playlist expands into its entries instead. A file
with only an audio stream plays with a retro visualisation instead of a video
rectangle.

## Status

Pre-alpha. This tree is the scaffold and the crates that the playback layers
depend on:

| Crate | State | What it owns |
|---|---|---|
| `crates/frame` | implemented | Integer geometry, letterboxing, pixel frames, nearest/area scaling |
| `crates/kitty` | implemented | The graphics-protocol encoder: APC commands, placement, chunking, zlib, deletion, support queries |
| `crates/terminal` | implemented | Raw mode and alternate screen, capability and size probes, reply and input parsers, the `probe` binary |
| `crates/media` | implemented | In-process FFmpeg probe, demux/decode thread, video decode and audio resampling, timebase, rotation, committed fixtures; audio-only containers |
| `crates/audio` | implemented | cpal output, lock-free ring, playhead clock, mute, the FFT band and wave analysis the visualisations draw |
| `crates/player` | implemented | Layout, kitty and half-block renderers, status row, pacing, monotonic clock, help panel, retro audio visualisations |
| `crates/tmplay` | implemented | The binary: video and audio-only playback, directory queues, playlist files, `--protocol`, help, `--demo`, `--probe`, CLI and exit codes |
| `crates/testkit` | implemented (dev) | Fake terminal and PTY harness for end-to-end tests |

`tmplay file.mp4` plays video and audio. When the file has an audio stream the
device's playhead is the master clock; a missing device degrades to the
monotonic clock with one warning and no failure. A file with no playable video
stream (`mp3`, `flac`, `wav`, `ogg`, and anything else FFmpeg decodes, including
a song whose cover art is an attached picture) plays as an audio visualisation:
the `audio` crate transforms the newest window into 32 bands and a waveform,
and the `player` crate draws a spectrum, an oscilloscope, a starfield, or the
title's embedded artwork when it has one. `v` cycles the available modes; a
missing device leaves the visualisation playing silently on
the monotonic clock. A kitty terminal gets the protocol; anything else gets the
truecolor half-block renderer. The milestones are in
[`docs/plan.md`](docs/plan.md). A crate is created when its first real content
exists, not when the plan names it; see
[ADR 001](docs/adr/0001-workspace-layering.md).

Run the diagnostic, the animated test pattern, or a file in the terminal you
want to test:

```sh
just probe   # tmplay --probe: protocol, features, size, linked FFmpeg
just demo    # animated colour bars, scan line and progress bar
just play crates/media/fixtures/av/av.mp4
just play crates/media/fixtures/audio/tone.flac   # an audio visualisation
```

During playback, `q` or Escape quits, Space pauses, `m` mutes, `v` cycles the
audio visualisation, the up and down arrows step the volume by five percent
(a step unmutes, so the change is audible), the left and right arrows seek by
five seconds, and `<` and `>` move to the previous or next file in the queue.
A gain below full is named in the status row as `vol:75%`. A directory argument
is walked for the containers a player expects, to the bottom unless `--depth N`
stops after N levels (`--depth 0` plays only the named directory), and
`--shuffle` randomises the order (drawn again on each `--loop` cycle). The
status row names the position as
`2/5 song.mp3`. A finished item advances to the next one, and the last item
ends the run unless `--loop` cycles the queue. A named playlist expands in its
own order: M3U/M3U8, PLS, XSPF and WPL entries resolve against the playlist's
directory, `file://` URIs are decoded, and a network URL is reported and
skipped. An HLS `.m3u8` (one carrying `#EXT-X-` tags) is handed to the decoder
as one stream instead of being expanded. `?` shows the key help.
`--start`, `--loop`, `--depth`, `--shuffle`, `--fps`, `--mute`, `--stats`,
`--scale`, `--compress auto|off|fast|best`, `--encode auto|rgb|png`,
`--max-pixels`, `--viz spectrum|scope|starfield|cover` and
`--protocol auto|kitty|halfblock` are `tmplay --help` options. `--compress auto`
deflates a frame up to a megapixel and sends a larger one raw; `--max-pixels`
(default one megapixel) caps the decoded picture and lets the terminal upscale
it. `--encode auto` (the default) sends a PNG (`f=100`) when the probe confirms
the terminal decodes one, and raw RGB24 otherwise; `rgb` and `png` force either.
A PNG is usually fewer bytes and encodes faster on photographic content, and a
terminal that does not implement `f=100` is detected by the feature query rather
than guessed. A `--stats` run (for a file or `--demo`) prints one counters line
to stderr after the screen is restored: frames shown, frames dropped, bytes
written, and encode and write time.

The probe prints the detected protocol, the confirmed features, the cell and
pixel sizes, which query supplied them, the linked FFmpeg versions, which
decoders are available, the audio output devices, the video area a picture
would get, and whether tmux was detected. Run it
directly in the terminal; a pipe is refused because there is no terminal to
ask. On Windows, ConPTY is the child's terminal and consumes the APC probe, so a
native kitty-capable terminal is needed for a positive result; the half-block
fallback is the portable path.

## Where it will run

The kitty graphics protocol is implemented by kitty, Ghostty, WezTerm, Konsole,
Warp, wayst, iTerm2, xterm.js, and a patched `st`. Inside tmux it needs
`allow-passthrough on` (tmux 3.3+): the player wraps every graphics command for
passthrough, and falls back to half blocks with a warning if the terminal's
reply cannot get back through tmux. Windows Terminal, Alacritty and GNOME
Terminal do not implement it; `--protocol auto` draws there with truecolor half
blocks, and `--protocol halfblock` forces that renderer anywhere.

Capability detection is a query, not a terminal-name guess: the player sends
the specification's `a=q` query, feature queries, `CSI 14 t`/`CSI 16 t`/
`CSI 18 t` for the pixel grid, and `CSI c`; a graphics reply before the
device-attributes reply is the answer. See [ADR 005](docs/adr/0005-terminal-detection.md).

## Design

[`docs/plan.md`](docs/plan.md) is the implementation plan: the crate ring, the
protocol mapping, the in-process decode pipeline, the audio master clock, the
test layers, the milestones and their acceptance criteria.

The short version:

- **Protocol**: direct transmission (`t=d`), RGB24 (`f=24`) or PNG (`f=100`)
  when the terminal confirms it (`--encode auto`), 4096-byte base64 chunks, zlib
  when the frame fits the budget (`--compress auto`), one placement per frame
  (`a=T,i=…,p=1,C=1,q=2`), deletion on every exit path.
- **Decode**: linked FFmpeg through the safe `ffmpeg-next` wrapper, in the
  player's own process. No `ffmpeg`/`ffprobe` sidecar, no rawvideo pipe: the
  demuxer's real timestamps drive the scheduler, and `swscale`/`swresample`
  produce the exact RGB24 frame and 48 kHz stereo the player needs (ADR 003).
- **Clock**: the audio device's playhead when audio is present, a monotonic
  clock otherwise. Video frames are scheduled against it and late frames are
  dropped; audio is never stretched to catch up (ADR 004).
- **Geometry**: every rectangle is integer. `frame::fit` is cross-multiplied
  and centre-rounded, so 1920×1080 and 2560×1440 produce the same grid.

## Development

The working agreement is [`CONTRIBUTING.md`](CONTRIBUTING.md). The gate is the
same command CI runs:

```sh
just gate        # fmt, clippy, deny, test, doc
just fast        # the inner loop
just test-crate kitty
just probe       # run the terminal capability probe
just demo        # run the animated test pattern
just test-long   # release, --include-ignored (needs a terminal host)
just static-fetch           # install the published static FFmpeg prefix
scripts/release.sh v0.1.0   # build, check --version, write dist/
```

Building now links FFmpeg: a C toolchain and the FFmpeg development libraries
(`libavformat`, `libavcodec`, `libswscale`, `libswresample`) are required. The
`just` recipes fetch the pinned build on first use into `target/ffmpeg-ci/`
(`scripts/ffmpeg.pin` is the URL and digest CI uses), then find it themselves
(`scripts/ffmpeg-dir.sh`): an explicit `FFMPEG_DIR` wins, then the pinned tree,
then `C:\Program Files\ffmpeg`; the tree's `bin/` joins `PATH` so the shared
libraries load. On Linux and macOS nothing is downloaded or injected:
`pkg-config` finds the system packages.

A bare `cargo` command does not go through that wrapper. `just ffmpeg` fetches
the pinned build and prints its directory; export that and add its `bin` to
`PATH`. `default-members` makes the root's `cargo run` mean the player:

```powershell
$env:FFMPEG_DIR = "C:\Program Files\ffmpeg"   # or the directory `just ffmpeg` printed
cargo run -r -- video.mp4
```

Measurements are recorded in [`docs/perf.md`](docs/perf.md). The two
`#[ignore]`d harnesses are rerun with `cargo test -p kitty --release --test
benchmark -- --ignored --nocapture` and `cargo test -p tmplay --release --test
measure -- --ignored --nocapture`.

The repository does not ship a `.cargo/config.toml` for this: a Windows
checkout opened in WSL would read it too and try to link the MSVC tree. Use a
per-machine config if you want the variable without exporting it.

`just play video.mp4` is the same run with the discovery applied. CI installs
the development packages for the gate. For a standalone binary, `just static`
builds FFmpeg from the pinned source and links it into the executable on Linux,
Windows and macOS (Windows needs an x64 Native Tools Command Prompt; x86_64
needs `nasm`, which the FFmpeg stage1 workflow installs). The prefix in
`target/ffmpeg-static` is reused until the pin or `scripts/static-ffmpeg.sh`
changes, and CI caches it under that same key. `just vendored` remains the
cargo-feature route (`--features vendored`; `ffmpeg-next/build` plus
`build-portable`). A macOS executable still loads Apple's system frameworks --
macOS has no static libSystem -- but it needs no Homebrew FFmpeg.

On macOS either architecture can be built on either Mac: `just static
x86_64-apple-darwin` or `just static aarch64-apple-darwin`. The release job
uses that to build both archives on the Intel runner, since the arm64 pool is
usually saturated. The binary lands in `target/<triple>/release/tmplay` and the
prefix in `target/ffmpeg-static/prefix-<triple>`.

Enable the hook once per clone:

```sh
just hooks
```

The repository follows the rules and layout of the sibling projects
[`winterm`](https://github.com/sdgoij/winterm),
[`perseus`](https://github.com/sdgoij/perseus),
[`slag`](https://github.com/sdgoij/slag) and
[`goats`](https://github.com/sdgoij/goats): a pointer `AGENTS.md`, the working
agreement in `CONTRIBUTING.md`, proven procedures in `.agents/skills/`, and
decisions in `docs/adr/`.

## License

tmplay is MIT OR Apache-2.0. See [`LICENSE.md`](LICENSE.md).

tmplay links FFmpeg in-process (ADR 003). FFmpeg is LGPL-2.1-or-later when
built without `--enable-gpl`, and no GPL or nonfree component is enabled. A
release archive carries [`packaging/NOTICE.md`](packaging/NOTICE.md), and the
terms differ by platform:

- **Windows, Linux and macOS.** FFmpeg is linked statically into the
  executable; the archive ships no DLLs, Linux needs no libav packages and
  macOS needs no Homebrew. The macOS archives are published for both
  architectures (`x86_64` and `arm64`), built from the revision named here by
  the same script. It carries FFmpeg's licence texts and names the
  source revision and the build script (`scripts/static-ffmpeg.sh`), and the
  project provides the object files and static libraries used for the build on
  request, so a modified FFmpeg can be relinked. Apple's system frameworks are
  still loaded dynamically; macOS provides no static libSystem.
- **`vendored`.** `cargo build -p tmplay --features vendored` builds a static,
  LGPL-only FFmpeg through `ffmpeg-next/build` on Linux and macOS. The GPL
  licence feature stays off. Releases use `scripts/static-ffmpeg.sh` so the
  prefix can be cached by pin; `vendored` is the user-facing alternative.

`scripts/release.sh [--static|--dynamic] [--target <triple>]` packages the
binary, `LICENSE.md`, `README.md` and the notices, and refuses to write an
archive unless the tag is `tmplay --version` or a pre-release of it
(`v0.1.0-preview.1` packages a `tmplay 0.1.0`). Static is the default on every
host; `--dynamic` links the system's shared FFmpeg instead (Homebrew on macOS,
the distribution packages on Linux, the pinned DLLs on Windows). `--target`
names another triple, which is how one Intel runner writes both macOS
archives; a cross-built archive is named after its target and its version is
checked against `Cargo.toml`, since the binary cannot run on the builder.
