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

`0.2.2` is the current release. Every crate the playback layers depend on is
implemented:

| Crate | State | What it owns |
|---|---|---|
| `crates/frame` | implemented | Integer geometry, letterboxing, pixel frames, nearest/area scaling |
| `crates/icon` | implemented | The drawn app icon: integer geometry to RGBA pixels and the Windows ICO encoder |
| `crates/kitty` | implemented | The graphics-protocol encoder: APC commands, placement, chunking, zlib, deletion, support queries |
| `crates/sixel` | implemented | The sixel encoder: one `ESC P q` DCS per RGB24 frame, raster attributes, a median-cut 256-colour palette redefined per frame, band and colour passes, run-length encoding |
| `crates/terminal` | implemented | Raw mode and alternate screen, capability and size probes, reply and input parsers, the `probe` binary |
| `crates/media` | implemented | In-process FFmpeg probe, demux/decode thread, video decode and audio resampling, timebase, rotation, committed fixtures; audio-only containers |
| `crates/io` | implemented | Media locations, local/HTTP byte sources, paged cache, playlist and HLS parsing, transport telemetry (ADR 018) |
| `crates/audio` | implemented | cpal output, lock-free ring, playhead clock, mute, the FFT band and wave analysis the visualisations draw |
| `crates/player` | implemented | Layout, kitty, sixel and half-block renderers, status row, pacing, monotonic clock, help panel, retro audio visualisations |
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
the monotonic clock. A kitty terminal gets the protocol; a terminal that
advertises sixel gets that instead; anything else gets the truecolor
half-block renderer. The milestones are in
[`docs/plan.md`](docs/plan.md). A crate is created when its first real content
exists, not when the plan names it; see
[ADR 001](docs/adr/0001-workspace-layering.md).

AV1 decodes in software through the vendored dav1d, 8- and 10-bit among them
(ADR 009); a file that opens as HDR warns once on stderr and plays
untonemapped, because the static build carries no tonemap filter.

A pure-Rust media backend is available as a build-time feature for checkouts
without the FFmpeg/media C toolchain (ADR 014). ADR 018's HTTP/TLS transport
uses `ring`, which may require the host C compiler or assembler:

```sh
cargo build -p tmplay --no-default-features --features pure-rust
just gate-rust   # fmt, clippy, deny, tests and build with no FFmpeg
```

It decodes H.264 (8-bit 4:2:0), AV1 (8/10-bit 4:2:0), HEVC (8/10-bit 4:2:0)
and VP9 (8/10/12-bit 4:2:0) video, follows per-frame MP4 composition
timestamps and real MP4/Matroska keyframe seek tables, reads MP4 rotation and
Matroska HDR metadata, and decodes AAC (multichannel downmixed to stereo),
MP3/FLAC/Vorbis/PCM/Opus/AC-3/E-AC-3 audio and embedded cover art into the same
pipeline. A video file with an unsupported audio codec plays silently
in the pure build; the FFmpeg build remains the default and covers the full
codec matrix. Releases attach a pure archive beside the FFmpeg one, named
`tmplay-<version>-<target>-pure`, and CI tests this backend on every platform
without installing FFmpeg tools or fetching a prefix; the TLS `ring` build may
use the host C toolchain.

Run the diagnostic, the animated test pattern, or a file in the terminal you
want to test:

```sh
just probe   # tmplay --probe: protocol, features, size, media backend
just demo    # animated colour bars, scan line and progress bar
just gui crates/media/fixtures/av/av.mp4   # the same decoder in a GPUI window (ADR 010)
just play crates/media/fixtures/av/av.mp4
just play crates/media/fixtures/audio/tone.flac   # an audio visualisation
```

While something is playing, the display and system are kept awake; pausing
releases the request. During playback, `q` or Escape quits, Space pauses, `m` mutes, `v` cycles the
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
directory, `file://` URIs are decoded, and network URLs use the shared HTTP
transport. An HLS `.m3u8` (one carrying `#EXT-X-` tags) is handed to the decoder
as one stream instead of being expanded; VOD fMP4/CMAF, `EXT-X-MAP` and byte
ranges are supported, while live reload and encrypted segments remain deferred.
`?` shows the key help.
`i` toggles the stats-for-nerds overlay: the item's codec, resolution, bit
depth, HDR transfer, frame rate and rotation, the audio stream, the decode
target, frames shown and dropped, the queued audio buffer, and the output and
renderer counters for the surface (protocol, size, encode and write time in the
terminal; window layout and tick in the window). Remote sources add cache pages
and bytes, hits/misses, bytes read and a buffering marker. In the terminal the panel
takes rows below the picture so playback keeps running; in the window it floats
over the picture.
`--start`, `--loop`, `--depth`, `--shuffle`, `--fps`, `--mute`, `--stats`,
`--cache-bytes`,
`--scale`, `--compress auto|off|fast|best`, `--encode auto|rgb|png`,
`--max-pixels`, `--viz spectrum|scope|starfield|cover`,
`--protocol auto|kitty|sixel|halfblock` and `--color auto|truecolor|256|16` are
`tmplay --help` options. `--compress auto`
deflates a frame up to a megapixel and sends a larger one raw; `--max-pixels`
(default one megapixel) caps the decoded picture and lets the terminal upscale
it. `--encode auto` (the default) sends a PNG (`f=100`) when the probe confirms
the terminal decodes one, and raw RGB24 otherwise; `rgb` and `png` force either.
A PNG is usually fewer bytes and encodes faster on photographic content, and a
terminal that does not implement `f=100` is detected by the feature query rather
than guessed. `--color auto` (the default) chooses 24-bit SGR for a terminal
that advertises truecolor, the 256-colour palette on a 256-colour terminal,
and the 16-colour palette otherwise; a forced value overrides the guess. The
kitty path ignores it because its payload always carries truecolor. A `--stats` run (for a file or `--demo`) prints one counters line
to stderr after the screen is restored: frames shown, frames dropped, bytes
written, and encode and write time.

The probe prints the detected protocol, the confirmed features, the cell and
pixel sizes, which query supplied them, the media backend and its versions, which
decoders are available, the audio output devices, the video area a picture
would get, and whether tmux was detected. Run it
directly in the terminal; a pipe is refused because there is no terminal to
ask. On Windows, ConPTY is the child's terminal and consumes the APC probe, so a
native kitty-capable terminal is needed for a positive result; the half-block
fallback is the portable path.

Windows PowerShell 5.1 mangles a quoted argument that ends in `\`: the
backslash is consumed and a `"` reaches the program. tmplay drops one trailing
`"` (a Windows file name cannot contain one), so a tab-completed directory
path, which often ends with a separator, plays without editing.

On Windows the executable is a GUI-subsystem application with the drawn icon
embedded as its resource: double-clicking a file opens the window without a
console window. Launched from a terminal it attaches to that console and plays
there as before, while redirected output (`tmplay --version > out.txt`) keeps
the redirected handle. The same icon is set on the X11 window; Wayland reads
it from the desktop entry named `tmplay`.

Launching tmplay with no file, by clicking the app bundle, AppImage entry or
Windows executable, opens an empty window with a drop target instead of
exiting. Dropping a media file, directory or playlist onto the window starts
it. A media file opened through the app bundle's document types starts
straight in the window.

## Where it will run

The kitty graphics protocol is implemented by kitty, Ghostty, WezTerm, Konsole,
Warp, wayst, iTerm2, xterm.js, and a patched `st`. Inside tmux it needs
`allow-passthrough on` (tmux 3.3+): the player wraps every graphics command for
passthrough, and falls back to half blocks with a warning if the terminal's
reply cannot get back through tmux. Windows Terminal, Alacritty and GNOME
Terminal do not implement it; `--protocol auto` draws there with half blocks,
and `--protocol halfblock` forces that renderer anywhere.

Sixel is the middle fallback, between kitty and half blocks. Auto keeps kitty
precedence when both are confirmed. An explicit `--protocol sixel` uses the
independent DA1 sixel confirmation, so it can select sixel even when kitty is
also available; it still exits 3 when sixel is unconfirmed. Windows ConPTY
answers DA1 with `?61;4c` whether or not the attached client renders sixel, so
for that fallback shape a successful
`CSI ? 1 ; 1 ; 0 S` (XTSMGRAPHICS) answer is also required; a VSCodium
terminal with GPU acceleration off, which loads no image addon, otherwise
shows blank space. The renderer writes one `ESC P q` DCS per RGB24 frame
through the same writer thread, with a median-cut palette of at most 256
registers redefined every frame and `"1;1;width;height` raster attributes
declaring square pixels (Windows Terminal otherwise defaults to the VT340's
2:1 aspect and scrolls the picture off the screen); sixel has no delete
command, so clearing blanks the picture's cells. Half blocks use
truecolor SGR when the terminal advertises it and quantise to the 256- or
16-colour palette otherwise, so a terminal that ignores `38;2` still shows a
colour picture instead of default-coloured blocks.

Capability detection is a query, not a terminal-name guess: the player sends
the specification's `a=q` query, feature queries, `CSI ? 1 ; 1 ; 0 S` for
sixel graphics attributes, `CSI 14 t`/`CSI 16 t`/`CSI 18 t` for the pixel grid,
and `CSI c`; a graphics reply before the device-attributes reply is the
answer, and DA1 parameter `4` marks a sixel-capable terminal. See
[ADR 005](docs/adr/0005-terminal-detection.md).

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

## The window

`--gui` draws in a GPUI window instead of on the terminal (ADR 010). With
neither flag the surface follows the process: when stdin and stdout are both
terminals the file plays in the terminal, and anything else — a shell
association, an editor's "open with" — opens the window. `--terminal` forces
the terminal player for a launch with no terminal attached; `--gui` forces the
window and, where there is no display, says so and names `--terminal` as the
alternative.

The argument is read exactly as on the terminal: a directory becomes a queue, a
playlist expands in its own order, and `<` and `>` move through it. The window
draws each item's video; a file with no video stream plays as an audio-only
visualisation — the same `player::Visualizer` the terminal uses, paced at
`--fps`, with `--viz` picking the starting mode (the embedded cover art when
the file has one, else the spectrum) and `v` cycling it. It opens at
the picture's aspect, within a 1280×720 cap; an audio-only file has no aspect,
so its picture is a 720×720 square.

| Key | Action |
|---|---|
| `q`, `Ctrl+Q` / `Cmd+Q`, `Esc` | close the window |
| `f`, double-click | toggle fullscreen |
| `Esc` while fullscreen | leave fullscreen first, do not close |
| `Space`, `p`, click | pause / resume |
| `←` / `→` | seek −5 s / +5 s |
| `Shift+←` / `Shift+→` | seek −1 s / +1 s |
| `j` / `l` | seek −10 s / +10 s |
| `0`–`9` | seek to 0–90 % |
| wheel | seek ±5 s |
| `↑` / `↓`, shift+wheel | volume ±5 % |
| `m` | mute |
| `v` | cycle the audio visualisation (audio-only items) |
| `F` | toggle fit / stretch |
| `s` | toggle the OSD |
| `i` | stats for nerds overlay |
| `?` | help overlay (`Esc` closes it first) |
| `<` / `>`, PageUp / PageDown | previous / next item |

The window takes the terminal's flags where they make sense: `--start`,
`--mute`, `--loop`, `--shuffle`, `--depth`, `--scale` (fit or stretch),
`--viz`, `--fps`, `--max-pixels`, `--no-status` (the OSD starts hidden) and
`--stats` (the stats-for-nerds overlay starts visible, and a summary prints on
close). The
terminal-only `--protocol`, `--encode`, `--compress`, `--color`, `--cell-size`
and `--no-alt-screen` are rejected when combined with `--gui` rather than
ignored.

Sound comes from the same `audio::Output` the terminal uses: one device is
opened for the queue and reused, its playhead is the master clock when it
plays, and a device that cannot open warns once and leaves the picture on wall
time; one lost mid-playback degrades once, with a banner, rather than stopping.
The OSD shows the position, the duration and a progress bar, and `2/5` when the
queue has more than one item; it hides 2.5 s after the last input while playing
and stays while paused. The title bar follows the platform: Windows and macOS
keep the native caption, and on Wayland and X11, where the application owns the
chrome, the window draws its own bar with the file's name, a drag region and a
close button. Fullscreen hides that bar.

## Development

The working agreement is [`CONTRIBUTING.md`](CONTRIBUTING.md). The gate is the
same command CI runs:

```sh
just gate        # fmt, clippy, deny, test, doc
just fast        # the inner loop
just test-crate kitty
just probe       # run the terminal capability probe
just demo        # run the animated test pattern
just gui FILE    # play in a window instead of a terminal
just test-long   # release, --include-ignored (needs a terminal host)
just static-fetch           # install the published static FFmpeg prefix
cargo xtask release v0.1.0  # build, check --version, write dist/
just release-rust v0.1.0    # the same archive from the pure-Rust backend
```

Building links one FFmpeg: the pinned static build (ADR 003). The workspace
names it in `.cargo/config.toml` as `FFMPEG_DIR`, so `just` and a bare `cargo`
agree and nothing has to be exported. The `just` recipes install the prefix on
first use: the published asset for this pin and host, or a source build when
the pin has none yet (`just static-fetch` installs without building). Building
the prefix needs a C toolchain, `python3`, `meson`, `ninja` and `pkg-config` —
dav1d, the AV1 decoder, is built beside FFmpeg (ADR 009) — and, for x86_64,
`nasm`. On Windows the C toolchain is Visual Studio's "Desktop development with
C++" workload: `cargo xtask` finds it with `vswhere` and imports its
environment, so no Native Tools prompt is needed. `just doctor` reports what a
source build needs on this host and what is missing. There is no Homebrew or
distribution FFmpeg to install.

A window front end links GPUI (ADR 010), so a Linux build also needs the
display servers' development packages: `libwayland-dev`, `libxkbcommon-dev`,
`libxkbcommon-x11-dev`, `libxcb-randr0-dev`, `libxcb-xfixes0-dev`,
`libx11-xcb-dev` and `libfontconfig-dev` on Debian, or `wayland-devel`,
`libxkbcommon-devel`, `libxkbcommon-x11-devel`, `libxcb-devel`, `libX11-devel`
and `fontconfig-devel` on Fedora. It is the same set GPUI's own CI installs.

`default-members` makes the root's `cargo run` mean the player:

```sh
cargo run -r -- video.mp4
```

`just play video.mp4` is the same run through the recipe. For a standalone
binary, `just static` builds FFmpeg from the pinned source and links it into a
single executable with no DLLs. The prefix in `target/ffmpeg-static` is reused
until the pin or the `xtask` recipe changes. A macOS executable still
loads Apple's system frameworks -- macOS has no static libSystem -- but it needs
no Homebrew FFmpeg.

Measurements are recorded in [`docs/perf.md`](docs/perf.md). The two
`#[ignore]`d harnesses are rerun with `cargo test -p kitty --release --test
benchmark -- --ignored --nocapture` and `cargo test -p tmplay --release --test
measure -- --ignored --nocapture`.

On macOS either architecture can be built on either Mac: `just static
x86_64-apple-darwin` or `just static aarch64-apple-darwin`. The release job
uses that to build both archives on the Intel runner, since the arm64 pool is
usually saturated. The binary lands in `target/<triple>/release/tmplay` and the
prefix in `target/ffmpeg-static/prefix-<triple>`.

Linux aarch64 is built on its own runner: `ubuntu-24.04-arm` runs the gate, the
full suite and the release natively, so the arm64 archive is a native build and
not a cross build. `just static aarch64-unknown-linux-gnu` works the same way on
any aarch64 Linux host.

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
built without `--enable-gpl`, and no GPL or nonfree component is enabled. The
static prefix also carries dav1d 1.5.5 (BSD-2-Clause), the AV1 decoder FFmpeg
links through `libdav1d` (ADR 009); its licence text travels with the archive
beside FFmpeg's. A release archive carries
[`packaging/NOTICE.md`](packaging/NOTICE.md), and the
static linkage terms are: FFmpeg is linked statically into the executable, so
the archive ships no DLLs, Linux needs no libav packages and macOS needs no
Homebrew. The archives cover Linux (`x86_64` and `aarch64`), Windows (`x86_64`)
and macOS (`x86_64` and `arm64`), each built from the revision named here by
the same task. Each archive
carries FFmpeg's and dav1d's licence texts and names the source revisions and
the build task (`cargo xtask ffmpeg build`), and the project provides the
object files and static libraries used for the build on request, so a modified
FFmpeg can be relinked. Apple's system frameworks are still loaded
dynamically; macOS provides no static libSystem.

`cargo xtask release [--target <triple>] [--pure]` packages the binary,
`LICENSE.md`, `README.md` and the notices, and refuses to write an archive
unless the tag is `tmplay --version` or a pre-release of it (`v0.1.0-preview.1`
packages a `tmplay 0.1.0`). Static linkage is the only linkage, so every archive
ships no libraries. `--target` names another triple, which is how one Intel
runner writes both macOS archives; a cross-built archive is named after its
target and its version is checked against `Cargo.toml`, since the binary cannot
run on the builder. `--pure` (or `just release-rust`) builds the pure-Rust
backend with no FFmpeg prefix, carries
[`packaging/NOTICE-pure.md`](packaging/NOTICE-pure.md) instead of the FFmpeg
notice and licence files, and names the archive `...-<target>-pure`.

On Windows the archive is a zip of `tmplay.exe`. On macOS the release is
`tmplay-<version>-<target>.dmg`, holding `tmplay.app` beside an `Applications`
shortcut; the bundle carries its `Info.plist`, media document types and
`AppIcon.icns` compiled from the drawn icon by `iconutil` (ADR 015). On Linux
the tar.gz sits beside `tmplay-<version>-<target>.AppImage` when `appimagetool`
is available (`APPIMAGETOOL` or `PATH`); CI's Linux archive jobs download it,
and the AppImage carries the same desktop entry and 256×256 PNG drawn from the
icon.
