# tmplay implementation plan

Status: M0–M10 complete. M10's packages are landed in `crates/playback` (the
shared core, ADR 011) and `crates/gpui_player` (the GPUI window, ADR 010); the
deferred 4K frame copy was measured and removed at the decoder by decoding into
the window's byte order (ADR 013), so the reusable texture ring stays unnecessary
on GPUI 0.3.
`crates/frame`, `crates/kitty`, `crates/terminal`,
`crates/media`, `crates/audio`, `crates/player`, `crates/tmplay` and the
dev-only `crates/testkit` are implemented and gated; `tmplay file.mp4` plays
video and audio with the audio device as the master clock, in a kitty terminal
or with the truecolor half-block fallback, `tmplay song.flac` plays an
audio-only file as a retro visualisation, and AV1 — 10-bit among them —
decodes through the vendored dav1d (ADR 009). ADR 018 M1–M4 also landed in
`crates/io`: local and remote byte sources, the paged cache, playlist/HLS
parsing, rebuffer telemetry and VOD HLS; M5 (`smb://`) remains deferred.

## Goal

`tmplay my-amazing-video.mp4` opens the file and plays it in the terminal the
command was run from: video scaled to the cell grid through the kitty graphics
protocol, audio through the default output device, `q` quits and the screen is
restored exactly.

The player is a normal foreground program. It does not need a GUI toolkit, a
daemon, a server, or a terminal-specific patch; it needs a terminal that speaks
the protocol, and the protocol is detected, not guessed from `$TERM`.

## The command

```sh
tmplay my-amazing-video.mp4
tmplay my-favourite-song.flac
tmplay --fps 24 --start 00:01:30 --loop talk.mkv
tmplay --protocol halfblock fallback.webm
tmplay --probe
```

While playing:

| Key | Action |
|---|---|
| `q`, `Esc` | Quit and restore the screen |
| `Space`, `p` | Pause / resume |
| `←`, `→` | Seek −5 s / +5 s |
| `Shift+←`, `Shift+→` | Seek −1 s / +1 s |
| `j`, `l` | Seek −10 s / +10 s |
| `0`–`9` | Seek to 0%–90% |
| `↑`, `↓` | Volume ±5% |
| `m` | Mute |
| `v` | Cycle the audio visualisation |
| `f` | Toggle fit / stretch |
| `s` | Toggle the status row |
| `c` | Cycle compression off / fast / best |
| `[`, `]` | Decrease / increase the frame-rate cap |
| `i` | Stats for nerds overlay |
| `?` | Help overlay |

The status row is the last terminal row and is plain text, not an image:
`▶ 00:12 / 03:45   30 fps   kitty   zlib   fit`. Keeping it outside the image
avoids depending on negative z-index blending and keeps the OSD legible on
every terminal.

## Scope

v1 decodes local files through linked FFmpeg, plays one file at a time, and
supports video plus stereo audio. A file with no video stream plays audio-only
with a retro visualisation. A directory becomes a queue of the playable files
below it, advanced with `<` and `>`; a named M3U/M3U8, PLS, XSPF or WPL
playlist expands into its entries. It does not implement a playlist editor,
subtitles, network streams, HDR tone mapping, or hardware decoding. Those are
listed as future work, not hidden options.

## Terminal support and detection

The kitty graphics protocol is implemented by kitty, Ghostty, WezTerm, Konsole,
Warp, wayst, iTerm2, xterm.js and a patched `st`. Inside tmux it needs
`allow-passthrough on` (tmux 3.3+). Windows Terminal, Alacritty and GNOME
Terminal do not implement it; they get the half-block fallback.

Detection is the specification's procedure, not a name table:

1. Send the support query followed by primary device attributes:
   ```
   ESC _ G i=31,s=1,v=1,a=q,t=d,f=24;AAAA ESC \
   CSI c
   ```
2. Send feature queries for the actions and keys the player will use:
   ```
   ESC _ G a=q,i=32,e=T,U=1,C=1 ESC \
   ESC _ G a=q,i=33,e=f ESC \
   ESC _ G a=q,i=34,e=a ESC \
   ESC _ G i=35,e=c ESC \
   ```
   `e=T` confirms transmit-and-display, `U=1` Unicode placeholders, `C=1` the
   no-cursor-move policy, `e=f`/`e=a`/`e=c` animation. v1 requires `e=T` and
   `C=1`; it does not require animation.
3. A graphics reply with `i=31` before the device-attributes reply means the
   protocol is present. A device-attributes reply without it means it is not.
4. Read replies until the device-attributes reply, with a bounded timeout
   (150 ms). A timeout is "unknown", which is treated as unsupported for
   auto-detection and reported by `--probe`.

The reader must classify replies instead of discarding them: the same stdin
stream carries the user's keystrokes. The terminal crate owns one buffer and
one parser for `CSI 4;…t`, `CSI 6;…t`, `CSI 8;…t`, `CSI ?…c`, `ESC _ G … ESC \`
and ordinary input events.

## Geometry

The terminal is measured in cells and pixels:

- `CSI 14 t` → `CSI 4;<height>;<width> t`, the text area in pixels.
- `CSI 16 t` → `CSI 6;<height>;<width> t`, one cell in pixels. Less widely
  implemented; when absent, cell size is `ceil(pixel / cells)`.
- `CSI 18 t` → `CSI 8;<rows>;<cols> t`, the text area in cells.
- `crossterm::terminal::size` is the fallback for rows/columns; `rustix`'s
  `TIOCGWINSZ` supplies `ws_xpixel`/`ws_ypixel` on Unix when the terminal does
  not answer `CSI 14 t`.
- `--cell-size WxH` and `TMPLAY_CELL_SIZE=WxH` override the probe. Without a
  pixel reply the fallback is 10×20; `--probe` prints which source was used.

The layout is computed once per size and once per resize:

```text
status row           1 row, omitted by --no-status
video area           rows - status rows
area pixels          (columns * cell_width, video_rows * cell_height)
image pixels         frame::fit(source, area_pixels, Contain | Stretch)
image cells          ceil(image_pixels / cell) clamped to the video area
origin cell          ((columns - image_columns) / 2,
                      (video_rows - image_rows) / 2)
```

The image is placed at the origin cell with `C=1`, and the cursor is left
there. Every later frame replaces the image at the same anchor, so no escape
sequence per frame moves the cursor. `frame::fit_cells` is the tested function
that performs the cell conversion; it is already in `crates/frame`.

A resize is a restart, not a stretch: delete the image, recompute the layout,
restart the decoder at the current media time, and keep the same clock base.
The alternative (decode at a fixed maximum and rescale in the client) is kept
as a fallback if restart latency proves visible.

## Kitty graphics protocol mapping

The encoder is `crates/kitty`; it is pure and builds bytes. The player writes
them. The choices below are recorded in [ADR 006](adr/0006-kitty-encoding.md).

### Transmit and display one frame

```text
ESC _ G a=T,f=24,s=<w>,v=<h>,i=<id>,p=1,c=<cols>,r=<rows>,C=1,N=1,o=z,m=<more>,q=2;<base64 chunk>ESC \
ESC _ G m=<more>,q=2;<base64 chunk>ESC \
...
ESC _ G m=0,q=2;<base64 chunk>ESC \
```

- `f=24` RGB24, or `f=100` PNG when the terminal confirms it. Video has no
  alpha, and 24-bit saves a quarter of the payload. `--encode auto` (the default)
  picks `f=100` when the `a=q,e=T,f=100` feature query is answered `OK`; the
  terminal then decodes a complete PNG, which encodes faster and is usually
  smaller on photographic content. `--encode rgb|png` force the choice.
- `i=<id>` is allocated once per image. `p=1` gives the placement an id so a
  retransmission replaces the same placement.
- `c`, `r` are the cell rectangle from the layout; the terminal scales the
  image into it and letterboxes rather than distorting when both are present.
- `C=1` leaves the cursor alone. The cursor is positioned once, before the
  first frame.
- `N=1` is the transient usage hint: a replaced video frame is the first data
  the terminal may evict under quota pressure.
- `o=z` is optional. Default is zlib level 1: video frames compress poorly, and
  the CPU is better spent on the next decode. `--compress best` selects 9 for
  a still image or a slow link; `--compress off` removes the deflate cost.
- `q=2` suppresses both success and error replies. Setup commands use `q=1` so
  an error is visible; only media frames are quiet.
- Chunks are at most 4096 base64 bytes and a multiple of 4 except the last.
  Only the first chunk carries control data; continuations carry `m` and
  optionally `q`. The encoder enforces both, and a property test reassembles
  arbitrary frames.
- `t=d` (direct) is the default and is omitted.

### Replacing frames

The specification says retransmitting an image id deletes the old image and
all its placements, and the new data is not displayed until a placement is
created. `a=T` transmits and places in one command. The first implementation
reuses one id and one placement id, which is the smallest number of commands
per frame.

If a real terminal shows a flash between the delete and the new placement, the
fallback is two image ids with an increasing z-index, or `a=t` followed
immediately by `a=p`; both are measured in M2 before being adopted. A third
option, terminal-driven animation frames (`a=f` plus `a=a,c=<frame>`), is
rejected for v1: a long video would fill the terminal's frame quota, and seeks
would need frame renumbering.

### Cleanup

Every image id the player creates is deleted with the uppercase form on exit:

```text
ESC _ G a=d,d=I,i=<id>,q=2 ESC \
```

A panic hook writes the same sequence, shows the cursor, leaves the alternate
screen and disables raw mode before the default hook prints. `Drop` does the
same on a normal return. A `SIGTERM` handler sets the quit flag; `SIGKILL`
cannot be handled and the terminal's own reset (`reset`, `stty sane`) is the
documented recovery.

### tmux

When `$TMUX` is set, each APC is wrapped for tmux's passthrough:

- every `ESC` inside the APC body becomes `ESC ESC`;
- the result is `ESC P tmux; <escaped APC> ESC \`;
- tmux must have `set -g allow-passthrough on`.

The wrapper is a byte transform with a unit test; it never parses the APC. A
tmux older than 3.3 gets the half-block fallback with a named warning.

Implemented in M6 (ADR 007): `kitty::passthrough` doubles the ESCs and wraps
the run; the probe wraps its graphics queries so the outer terminal can answer;
the renderer wraps every transmitted and delete run. A confirmed kitty reply
wraps and plays; a missing reply falls back with one warning, and
`--protocol kitty` still exits 3. The PTY suite sets `$TMUX` in the fake and
asserts the APCs are inside a DCS.

## Media pipeline

Decoding is in-process through `ffmpeg-next`, the safe wrapper over
`libavformat`, `libavcodec`, `libswscale` and `libswresample` (ADR 003). There
is no `ffmpeg`/`ffprobe` sidecar and no rawvideo pipe. One demux/decode thread
per playback owns the input context and both decoders.

### Probe

`ffmpeg::format::input(path)` opens the container. The player reads:

- `input.duration()` for the OSD and the end condition, converted from
  `AV_TIME_BASE` with integer math;
- the first video stream's `width`, `height`, `time_base`, `avg_frame_rate`,
  `r_frame_rate`, `duration`, and display-matrix or `rotate` metadata;
- the first audio stream's `sample_rate`, `channels`, `channel_layout` and
  `codec_id`;
- whether a decoder exists for each stream's codec (`codec::decoder::find`).

Rotation is applied to the display geometry: ±90° swaps width and height. The
decoder's own output is used as-is; no autorotate filter is inserted.

### Demux and decode

One thread reads `input.packets()` and routes each packet to the video or audio
decoder by its stream index:

```text
packet -> video decoder -> swscale(win_x, win_y, RGB24) -> bounded video queue
       -> audio decoder -> swresample(f32, 48 kHz, stereo) -> audio ring
```

- `send_packet`/`receive_frame` loops handle `EAGAIN` and end-of-stream; both
  decoders are flushed at EOF.
- The video scaler is built once per geometry with
  `software::scaling::Context::get(..., Pixel::RGB24, width, height,
  Flags::BILINEAR)` and reused for every frame. The output is exactly the
  rectangle the terminal layout asks for; the encoder never rescales.
- A video frame becomes `VideoFrame { pts_nanos, image: frame::Frame }` with
  the packed RGB24 bytes at the layout's exact geometry. The implementation
  copies out of the `ffmpeg::Frame` because the decoder reuses its buffers; a
  borrowed view is a measured optimisation.
- Audio is resampled to interleaved f32, 48 kHz, stereo. Planar input is
  handled by `swresample`, not by a hand-written loop.
- Seeking sends a command to the decode thread: `input.seek(target_avts,
  AVSEEK_FLAG_BACKWARD)`, `decoder.flush()` for both codecs, then decode and
  discard frames whose PTS is before the target. The clock base is reset to the
  target after the first post-seek frame arrives.
- A stream with no usable PTS falls back to `index / avg_frame_rate`; the
  fallback is recorded in the decode diagnostics.

The video queue is a bounded `sync_channel(3)`. A full queue blocks the decode
thread, which bounds memory and lets the scheduler drop late frames instead of
accumulating them. The audio ring is never dropped from; a full ring blocks the
decode thread. `--fps` is a presentation cap (the scheduler skips frames), not a
decoder filter, so VFR files keep their real timing.

### Audio

The audio decoder feeds a single-producer/single-consumer ring buffer
(`ringbuf`) sized for one second of 48 kHz stereo f32. The `cpal` callback
drains it; if it is empty it writes silence and counts the frames it hands to
the device. The decode thread blocks on a full ring rather than dropping
samples: an audio gap is more noticeable than a dropped video frame.

For a file without a video stream the same chunks feed `audio::Analyzer`: a
1024-frame Hann-windowed FFT is mapped onto 32 logarithmic bands, and the
newest samples are quantised into a waveform. The player draws those levels; it
never sees an f32 sample. A PCM decoder may name a channel count without a
channel layout, so the decoder names the layout before `swresample` sees the
frame; an empty mask otherwise reads as "input changed" after the first frame.

### Backpressure and dropping

- The video queue is bounded. If the terminal cannot accept frames, the
  decode thread blocks and the clock runs ahead; the scheduler then drops every
  frame whose timestamp is more than 1.5 frame intervals behind the clock.
- The audio ring is never dropped from. If it is full, the decode thread waits.
- If stdout returns `EPIPE` (the terminal closed), the player exits 141 after
  attempting cleanup.

## Playback and synchronisation

The master clock is the audio device playhead when audio is enabled and the
file has an audio stream; otherwise it is a monotonic clock (ADR 004).

```text
clock.now() = start_offset + (frames_consumed / sample_rate)   // audio
            = start_offset + elapsed_since(Instant::now())      // no audio
```

- Pause freezes the clock: the audio stream is paused and the elapsed base is
  stored; resume restarts it. The video queue is allowed to fill, so no work is
  lost.
- Seek sets `start_offset` to the target and resets the base instant.
- A loop seeks to zero at end of stream and resets the clock.
- Video selection:
  - `Wait` while the next frame is more than half a frame interval in the
    future.
  - `Show` when it is within the interval.
  - `Drop` when it is more than 1.5 intervals in the past and a newer frame is
    queued.
- If audio and video drift by more than 50 ms, the clock wins: video drops or
  repeats a frame; audio is never stretched, cut or resampled to catch up.
- While playing, `playback::Awake` asks the OS to keep the display and system
  awake (Windows `SetThreadExecutionState`, macOS `IOPMAssertion`, Linux
  ScreenSaver and systemd-logind D-Bus inhibitors); pausing releases the hold
  and quitting drops it. A host that refuses the request keeps playing with
  one warning.
- Tests own a `FakeClock`. No test sleeps to wait for a frame.

## Terminal lifecycle

`crates/terminal` owns one session:

1. Check that stdin and stdout are terminals. If not, exit 2 with a usage
   message; never write APC bytes to a pipe.
2. Enter raw mode (no echo, no line buffering, no `^C` translation). On
   Windows the console's `ENABLE_VIRTUAL_TERMINAL_INPUT` bit is set with it, so
   arrows and function keys arrive as the same `CSI` bytes the parser expects;
   crossterm's raw mode does not set that bit.
3. Probe capabilities and size, consuming replies from the same reader the
   input loop will use.
4. Enter the alternate screen (`CSI ? 1049 h`), hide the cursor
   (`CSI ? 25 l`), clear, and home.
5. Install the `Drop` guard and the panic hook.
6. On exit: delete every image, show the cursor, leave the alternate screen,
   disable raw mode, restore the title. The order matters: images first, then
   the screen switch.

The session exposes a `Writer` that coalesces one frame's chunks into one
`write_all`. A frame is several hundred kilobytes; a syscall per chunk would
dominate.

`--no-alt-screen` is for debugging and for terminals whose alternate screen
does not clear images; it leaves the image on the main screen and deletes it on
exit.

## Input and OSD

The terminal crate reads stdin as bytes on its own thread and classifies keys
with its own parser: crossterm's event scanner would consume the probe replies.
The input loop is the same thread as presentation in v1:

```text
loop {
    drain input (non-blocking)
    drain the frame queue
    select the frame for clock.now()
    write it, or wait until its deadline
}
```

A separate render thread is considered only if input latency under a slow
terminal is measurable; the current design keeps the frame and the key that
paused it in one place.

The status row is rebuilt only when a displayed value changes (position,
duration, state, fps, protocol, compression). It is written with a single
`CSI <row>;1 H` plus `CSI 2K` and the text, never in the image rectangle.

The up and down arrows step the device gain by five percent and unmute, so
the change is audible; a gain below full is named in the row as `vol:75%`.
The gain is applied in the device callback, so it also reaches audio already
queued in the ring.

Titles, file names and error text are sanitised before they reach the terminal:
C0/C1 controls and `ESC` are replaced with `?`, and the text is truncated by
display width with `unicode-width`. Metadata is untrusted input.

## CLI and errors

```text
Usage: tmplay [OPTIONS] <FILE>

Arguments:
  <FILE>  The media file to play

Options:
  -f, --fps <FPS>                    Maximum frame rate [default: 30]
      --start <TIME>                 Start position (seconds or hh:mm:ss)
      --duration <TIME>              Stop after this much media time
  -l, --loop                         Restart at the end
      --mute
      --volume <PERCENT>             [default: 100]
      --no-audio
      --no-input
      --no-status
      --no-alt-screen
      --scale <fit|stretch>          [default: fit]
      --protocol <auto|kitty|halfblock> [default: auto]
      --compress <off|fast|best>     [default: fast]
      --cell-size <WxH>              Override the pixel probe
      --size <WxH>                   Render at this size instead of the terminal
      --stats                        Print frame and byte counts on exit
      --probe                        Print capabilities and codecs, then exit
      --list-devices                 Print audio output devices and exit
  -q, --quiet
  -v, --verbose
  -h, --help
  -V, --version
```

`--probe` is the diagnostic contract: it prints the detected protocol, feature
results, cell and pixel sizes, protocol source (CSI 14 t, CSI 16 t, ioctl,
fallback), the linked FFmpeg version and codec availability, audio devices and
the computed layout, then exits 0. It writes no images.

Exit codes:

| Code | Meaning |
|---|---|
| 0 | Played to the end, or a diagnostic command succeeded |
| 1 | Runtime failure (decode, audio, terminal write) |
| 2 | Usage error, or stdin/stdout is not a terminal |
| 3 | Terminal lacks the kitty protocol and the fallback was disabled |
| 4 | Decoder or codec unavailable, or failed to initialise |
| 5 | File missing, unreadable, or no decodable video stream |
| 130 | Interrupted by `SIGINT` |
| 141 | `SIGPIPE` / `EPIPE` while writing to the terminal |

Errors go to stderr after the screen is restored, so the message is not lost
with the alternate screen.

## Fallbacks

The half-block renderer is the portability floor: it needs no graphics protocol
and works in Windows Terminal, Alacritty, GNOME Terminal and over any SSH
connection.

- The decoder scales directly to `columns × (rows * 2)` pixels (one pixel per
  half cell); there is no second rescale in the client.
- Each cell prints `▀` (U+2580) with the top pixel as foreground and the bottom
  pixel as background, using `CSI 38;2;r;g;b m` and `CSI 48;2;r;g;b m` on a
  truecolor terminal. A terminal that does not advertise truecolor gets the
  same blocks quantised to the 256-colour (`38;5;n`/`48;5;n`) or 16-colour
  (`30`–`37`/`90`–`97`) palette, chosen by `--color auto`; a terminal that
  ignores 24-bit SGR would otherwise draw the picture in its default colours.
- Emit an SGR only when a colour changes, one cursor move per row, and one
  write per frame instead of a cursor move per cell.
- The same status row, key map and cleanup apply.

Sixel is the next fallback when a terminal has it but not kitty; it needs
palette quantisation and six-pixel band encoding, and is M12 (ADR 016).
`--protocol auto` tries kitty, then sixel when implemented, then half-block;
the status row names the renderer, so a downgrade is visible without stderr
noise. `--protocol kitty` never degrades; an unsupported terminal is exit 3.

## Testing strategy

### Unit

Every rule in its owning module: fit rectangles, cell conversion, scaling,
chunk boundaries, placement key order, clock arithmetic, frame selection,
timestamp rationals, CLI value parsing, exit-code mapping.

### Conformance

- **Kitty:** every command against the specification's control-data reference
  and examples. The expected APC strings are written from the specification,
  not from the encoder. `crates/kitty` already tests the support query, the
  one-pixel example, chunk invariants, placement order, deletion, feature
  queries, PNG validation and the transient hint.
- **Terminal replies:** `CSI 4;480;800t`, `CSI 6;20;10t`, `CSI 8;24;80t`,
  `CSI ?62;c`, `ESC_Gi=31;OK ESC\`, and malformed/truncated variants.
- **Container mapping:** fixtures under `crates/media/fixtures/` with the
  expected probe values beside them; rotation, VFR, audio-only and no-audio
  cases.
- **Timebase:** stream timebase + frame PTS → microseconds for 23.976, 24, 25,
  29.97, 30, 50 and 60 fps, plus the index/`avg_frame_rate` fallback; seek and
  loop reset; no float.

### Property

`proptest` covers the open-ended rules: every chunked frame reassembles
(implemented), every fit rectangle stays inside its target, every scaled frame
has the requested geometry, every terminal reply parser survives arbitrary
bytes, and every scheduler sequence is monotonic.

### Integration

`crates/media/tests/` opens a committed fixture through the linked decoder:
frame count, dimensions, pixel format, first-frame colour within tolerance,
seek accuracy, audio sample count and resampler output. There is no external
binary to find; a build without FFmpeg is a build error, and a codec that is
not compiled in is a named runtime error. A slow decode case is `#[ignore]`d
and run by `just test-long`.

### End-to-end

The terminal probe's case is in `crates/terminal/tests/pty_probe.rs`; the demo
cases are in `crates/tmplay/tests/pty_demo.rs`. Both spawn the binary under a
PTY (`portable-pty`, through `crates/testkit`) with a fake terminal on the other
end:

- answer `CSI 14 t`, `CSI 16 t`, `CSI 18 t`, the kitty query and `CSI c`;
- capture the byte stream;
- assert the alternate screen is entered, the probe precedes the first frame,
  the first `a=T` carries the expected `s`, `v`, `c`, `r` and `i`, the cursor
  is not moved per frame, `q` produces the delete sequence, and the terminal is
  restored;
- the media layer adds a 1-second fixture and a file whose codec is not
  compiled in (exit 4).

`crates/testkit` is the shared fake terminal: a reply state machine, not a
screen emulator. It answers the probe, handles ConPTY's cursor-position
handshake, records the child's bytes, and drains the PTY after the exit status
so the final delete sequence is not lost. It is a dev-dependency only.

### Long-running

Large fixtures, the encoder benchmark and the pipeline measurement are
`#[ignore]`d and run by `just test-long` and CI's `Full tests` job, never by
`just gate`. A case the host cannot support is compiled out instead: the PTY
files are `#![cfg(unix)]` (ConPTY consumes the APC probe), and the real audio
device test needs the `device-tests` feature (`just test-device`). An
`--include-ignored` run therefore never executes a case the machine cannot run.

### Fuzz

`fuzz/fuzz_targets/terminal_reply.rs` and `fuzz/fuzz_targets/container_metadata.rs`.
A crash is a bug: fix the root cause, then add the input to `fuzz/seeds/`.
FFmpeg's own decoders are fuzzed upstream; our target is the metadata, timebase
and seek mapping around them.

## Performance budgets

Measured on a 4-core laptop, release build, 80×24 terminal at 10×20 px/cell
(800×480):

| Budget | Target | Why |
|---|---|---|
| Frame encode (RGB24 + base64, no zlib) | < 4 ms | leaves 30 fps headroom |
| Frame encode with zlib level 1 | < 8 ms | CPU is not the bottleneck until then |
| End-to-end presentation | 30 fps, no unbounded queue | the terminal is the limiter |
| Resident memory | < 150 MB | one frame queue plus decoder buffers |
| Startup to first frame | < 500 ms | probe + open + decode + encode |
| Dropped frames on a 1080p30 file | 0 at 800×480 | the decode is scaled by swscale |

The player prints `--stats` with frame counts, drops, bytes written and encode
time. A benchmark is a wall-clock loop in an `#[ignore]`d test; the result is
recorded in the commit body and in [`docs/perf.md`](perf.md), never asserted in
the gate.

Two knobs keep a larger terminal inside these budgets. `--compress auto` (the
default) deflates a frame of at most 1 000 000 pixels and sends a larger one raw,
because deflate cost is linear in pixels. `--max-pixels` (default 1 000 000;
`0` removes it) caps the decoder's target; the placement still covers the cell
rectangle, so the terminal upscales. The two match by default, so a capped frame
is always deflated. The scaling session in [`perf.md`](perf.md) records both.

## Milestones

### M0 — scaffold and foundations (done)

- Workspace, toolchain, lints, `deny.toml`, `Justfile`, CI, hooks, working
  agreement, ADRs.
- `crates/frame`: geometry, fit, cell conversion, frames, nearest/area scaling,
  property tests.
- `crates/kitty`: APC encoder, chunking, zlib, placement, deletion, support and
  feature queries, conformance and property tests.

Exit: `just gate` green; a 100×100 frame encodes into spec-shaped chunks that
reassemble byte-for-byte.

### M1 — terminal session and probes (done)

- `crates/terminal`: raw-mode guard, alternate-screen session, capability probe,
  `CSI 14 t`/`CSI 16 t`/`CSI 18 t` size probe, APC/CSI reply parser, raw input
  parser, panic hook.
- A `probe` binary in `crates/terminal` that prints the detected capabilities
  and sizes; the public `tmplay --probe` form arrives with the binary in M2.
- A PTY end-to-end case in `crates/terminal/tests/pty_probe.rs` using
  `crates/testkit`.

Exit: the probe sequence, reply parser, capability fold, session bytes, size
math and input parser have unit and property tests (45 in `terminal`); the
panic hook is tested in a child process; the PTY probe runs on Unix. On Windows
the PTY case is ignored because ConPTY is the child's terminal and consumes the
APC probe, which is also why the probe reports `none` there (ADR 005).

The probe binary is the manual exit criterion: `cargo run -p terminal --bin
probe` in kitty, Ghostty or WezTerm prints `protocol: kitty`, the confirmed
features and the cell size.

### M2 — still frame and the render loop (done)

- `crates/player`: integer layout with the status row excluded, the kitty
  renderer, the status line, the show/wait/drop pacing decision, and the
  animated colour-bar/scan-line demo pattern.
- `crates/tmplay`: `--demo` and `--probe`, the CLI and exit codes, `--frames`
  as a bounded test hook, `--cell-size`, `--scale` and `--compress`.
- `crates/testkit`: the fake terminal and PTY harness.

Exit: the renderer's byte-level tests pin the `a=T` geometry, the `C=1`/`N=1`
policy and the delete; the PTY cases for `tmplay --demo` (two frames, and `q`)
pass on Unix, and the probe PTY case passes there too. On Windows they are
ignored because ConPTY consumes the APC probe. The demo's resize path recomputes
the layout and clears the old image; the PTY resize case lands with M5's resize
polish.

### M3 — video-only playback (done)

- `crates/media`: libavformat probe, decoder port, in-process video decode,
  `swscale`, timebase, rotation from the display matrix.
- Extend `crates/tmplay` from `--demo` to file playback: `tmplay file.mp4` plays
  video with no audio; pause, seek, quit, `--start`, `--loop`, `--fps`,
  `--scale`.
- Error paths: missing file (5), codec unavailable (4), unsupported terminal
  (3).

Exit: the committed 10-frame fixture decodes at the target geometry with its
real PTS; a seek to 500 ms starts at or after that keyframe; a missing file is
reported before the alternate screen is entered. M3 decodes on the presentation
thread; M4 moves demux and decode to their own thread with the bounded queue
when audio makes the two clock domains independent.

### M4 — audio and synchronisation (done)

- `crates/audio`: cpal output on the default device at f32 stereo 48 kHz, a
  lock-free ring for the callback, the played-frame playhead clock, and mute
  (the callback still counts frames, so muting does not stop the clock).
- `crates/media`: an audio decoder and `swresample` to 48 kHz stereo f32; one
  demux/decode thread with a bounded video queue and a bounded audio queue;
  seek is a command that flushes both decoders and discards pre-target samples.
- `crates/tmplay`: the audio clock when the file has audio, the monotonic clock
  otherwise; `--mute` and the `m` key; one warning and no failure when the
  device is absent or dies mid-playback.
- The `av` fixture is 44.1 kHz stereo AAC, so the resampler is exercised, and
  every committed fixture keeps its generation command and hash.

Exit: the playhead is integer arithmetic, so five minutes of audio cannot
accumulate drift (`audio::playhead` pins 300 s against 48 kHz); a deterministic
five-minute, 10 fps, slow-terminal simulation in `player::pacer` proves the
policy drops frames instead of falling behind, staying within 1.5 intervals;
a missing device degrades to the monotonic clock with one warning and no exit
failure. The wall-clock A/V measurement on a real device is a manual check;
the gate owns the deterministic parts.

### M5 — resize, OSD and half-block (done)

- `crates/player`: a `Surface` trait over the kitty and half-block renderers;
  the half-block renderer (one cell is two pixels, `▀`, truecolor SGR only on a
  colour change, a centred help overlay); a mute flag in the status row.
- `crates/media`: `Media::set_target` changes the decoder's rectangle without a
  demux seek, so a resize leaves the clock and audio untouched.
- `crates/tmplay`: `--protocol auto|kitty|halfblock`, resize detection with a
  relayout and a size-checked drop of frames decoded before it, and `?` for the
  help panel.

Exit: a resize mid-playback continues at the same media time and lands in the
new placement (the PTY case asserts `c=40,r=11`); half-block plays in a terminal
that never answered the kitty query, for files and the demo; an escape sequence
in a file name reaches the terminal as `?` (PTY case). The status row names the
renderer and adds ` muted` when muted.

### M6 — performance, tmux and release (done)

- tmux passthrough, `--probe` completeness, `--stats`, benchmarks.
- Packaging: a release binary per platform, FFmpeg linkage and LGPL notices,
  licence audit, and the static linkage check.
- CI: installs the pinned static FFmpeg prefix for the gate and the long job,
  building it when the pin has no published asset; `Gate` runs the same
  commands as local.

Exit: the budgets in the table are met on the reference laptop; tmux 3.3+
passthrough is tested; a tagged release produces archives whose `tmplay
--version` names the tag (a pre-release tag such as `v0.1.0-preview.1` packages
the workspace version it is a pre-release of).

M6 is done. Tmux passthrough, `--stats`, the encoder benchmark, the pipeline
measurement, the probe's codec/audio/area lines and the release script are in.
Both harnesses meet the budgets on the development host, and with the process
limited to four CPUs (recorded in [`perf.md`](perf.md)). The long suite is
host-gated: the PTY files are Unix-only and the device test is behind a
feature, so `--include-ignored` runs everywhere. Every archive is a single
executable with FFmpeg linked statically: no DLLs, no libav packages, no
Homebrew FFmpeg. On macOS the Apple system frameworks are still loaded
dynamically, since macOS has no static libSystem, and both macOS archives are
built on the Intel runner (the arm64 one by cross-compiling), while the Linux
aarch64 archive is built natively on the arm runner. The static prefix is
built once per pin and target, published as a prerelease, and fetched by the
archive jobs, so CI rebuilds FFmpeg only when the pin moves. The gate and the
full suite pass on every CI target, and `v0.1.0` packages the five archives.
macOS disk images hold a `tmplay.app` bundle with an `AppIcon.icns` drawn from
`crates/icon`; Linux archives sit beside an AppImage built from the same tree
and icon when `appimagetool` is available (ADR 015).

### M7 — audio-only playback and visualisations (done)

- `crates/media`: either stream may be absent, and a container with neither is
  exit 5. A PCM stream whose decoder reports a channel count without a layout
  is named before it reaches `swresample`, which otherwise answers "input
  changed" after the first frame. Both decoders get the stream's packet
  timebase, so skipped encoder-delay samples shift the first PTS instead of
  dropping it with a warning. An attached-picture stream (cover art) is not a
  video stream, so a song with artwork keeps the audio-only path.
- `crates/audio`: `spectrum::Analyzer`, a hand-written windowed FFT over the
  newest 1024-sample window, producing 32 band levels and a quantised waveform.
  It is the workspace's one float exception, confined to that module.
- `crates/player`: `visual::{Visualizer, Mode}` draws a spectrum with falling
  peak caps, an oscilloscope, an audio-reactive starfield, or the embedded
  cover art, all integer arithmetic on the analyser's output and a decoded
  picture ([ADR 008](adr/0008-audio-visualisation.md)). The cover mode is only
  in the cycle when the file has artwork.
- `crates/tmplay`: a file without video enters the visual loop at `--fps`,
  fills the video area, keeps the audio playhead as the clock, and cycles the
  mode with `v`; `--viz` chooses the starting mode. Without a device the
  analyser is still fed from the decoder, so the visualisation plays silently.
- Fixtures: `tone.wav`, `tone.flac`, `tone.mp3` and `tone.ogg` are the same
  synthetic sine, and `tone-cover.mp3` adds a 16×16 attached picture; the
  integration test opens all of them, and the PTY cases draw a frame, cycle the
  modes (including cover art), and delete the image.

Exit: an audio-only file never produces a video frame, and all four committed
containers decode to one second of stereo at 48 kHz with their own codec named;
the PTY case shows `viz:spectrum`, switches to `viz:scope`, and restores the
screen. The starfield and the spectrum are pure functions of the analysis and
the frame index, so their cases need no device and no sleep.

### M8 — directory queues (done)

- `crates/tmplay`: a directory argument is walked for files whose extension
names a container, in path order; hidden entries and symlinks are skipped, and a
directory with no media is exit 2. `--depth N` stops the walk after N levels
(`--depth 0` is the named directory only) and `--shuffle` randomises the order
(again at the start of every `--loop` cycle). A file argument stays a queue of
one.
- Named playlists expand in place during a walk and when given directly. The
readers are tolerant, not validating: M3U/M3U8 take non-tag lines, PLS takes
`FileN` in index order, XSPF takes `<location>` text, and WPL takes `<media
src>`; XML entities are decoded. A relative entry resolves against the
playlist's own location, `file://` URIs are percent-decoded, network entries
use the shared transport, a missing or non-file local entry is a warning, and a
reference cycle stops with a warning. An HLS `.m3u8` (`#EXT-X-` tags) is passed
to the selected backend as one segment stream rather than expanded into its
segments; VOD fMP4/CMAF, `EXT-X-MAP` and byte ranges are supported.
- The session is entered once. Each queue item is opened, laid out at its own
aspect ratio, started and played with the existing `Player`; the renderer is
cleared and its compression recomputed between items. A finished item advances;
`<` and `>` wrap; `q` ends the run. `--start` applies to the first item only
and `--loop` cycles the queue.
- One output device is opened on first need (before the alternate screen when
the first item has audio) and discarded between items, so a queue of songs does
not reopen the device for each one.
- The status row gains the queue position (`2/5 song.mp3`) when there is more
than one item.

Exit: the PTY case starts on a directory of two files, shows `1/2`, moves to
`2/2` with `>`, returns with `<`, and restores the screen; the unit cases pin
the extension filter, the walk depth, the recursive order, the hidden-entry
skip, the seeded shuffle, the wrapping rule, each playlist format, the HLS
distinction, relative/file-URI resolution and the cycle and skip warnings.

### M9 — AV1 10-bit playback (done)

The probe names AV1 and the README claims the containers FFmpeg decodes, but
the pinned static FFmpeg cannot decode it. The pin (release/9.1) configures
FFmpeg with no external libraries and no hardware acceleration, so its only
AV1 decoder is the native `av1` one — and in 9.1 that decoder is hwaccel-only:
`get_pixel_format` in `av1dec.c` offers the hardware formats, calls
`ff_get_format`, and returns `ENOSYS` when no hwaccel is attached ("Your
platform doesn't support hardware accelerated AV1 decoding"). The static build
enables no AV1 hwaccel — VideoToolbox, D3D12VA, NVDEC and Vulkan are all off —
so every AV1 packet fails, 8-bit and 10-bit alike, measured on the r1 prefix
for aarch64-apple-darwin:

```text
media: failed after 0 frames: decoding av1 failed: Function not implemented
```

`media::codecs()` still answers `av1=yes`, because `decoder::find` locates the
native decoder: the probe is honest about registration and lies about
capability, and the gap is only visible at decode time. The goal is that AV1
plays through the linked static FFmpeg — no system library, no sidecar — with
10-bit as the headline case; 12-bit and 4:2:2/4:4:4 ride the same path.

The decision is vendored dav1d, recorded in an ADR (0009). The alternatives:

| Option | Why it loses |
|---|---|
| Enable an AV1 hwaccel (VideoToolbox, D3D12VA, NVDEC) | Not a rival: the planned follow-up (Future work, ADR 003) that stacks on dav1d. It stays out of this milestone — ffmpeg-next 9.1 has no hardware device context, headless CI carries no AV1 GPU, and the hwaccels need their own build flags. See "What this leaves for hwaccel" below. |
| `libaom` instead of dav1d | Also LGPL-compatible, but slower and a cmake build; no advantage here. |
| Bump the pin hoping the native decoder grows a software path | 9.1's `av1dec.c` says it does not ("Since now the av1 decoder doesn't support native decode"); cheap to try, unverifiable until a release says otherwise. |
| Pure-Rust AV1 decoding | There is no software AV1 decoder in Rust; the dav1d bindings are still C. |

dav1d is BSD-2-Clause, decodes 8/10/12-bit 4:2:0/4:2:2/4:4:4 in software, and
FFmpeg's `libdav1d` wrapper keeps the build LGPL. The registration order
favours it: `codec_list.c` follows `allcodecs.c`'s extern order, where
`ff_libdav1d_decoder` sits ahead of `ff_av1_decoder`, so once dav1d is enabled
`decoder::find(AV1)` resolves to it. dav1d is pinned like FFmpeg — a
`dav1d-source.pin` with url, branch and full commit id, cloned blobless — and
built per target before FFmpeg's configure: meson, release build, static
library, staged under `target/ffmpeg-static/dav1d/`. FFmpeg's configure gets
`--enable-libdav1d`; configure locates dav1d through pkg-config, and the build
points `PKG_CONFIG_PATH` at the staged `dav1d.pc`, so no system libdav1d is
involved. `RECIPE` moves 1 → 2, which renames the published prefix and
republishes the five FFmpeg releases; the FFmpeg workflow installs meson,
ninja and pkg-config beside nasm. dav1d's licence text joins the prefix's
COPYING files and `packaging/NOTICE.md`.

The decode path needs no format change: `VideoFilter` already builds swscale
from the decoder's own format, and swscale converts `YUV420P10LE` to RGB24. The
Rust additions are open-time metadata only — the sample depth from the
decoder's format, and the container's colour for the HDR warning (the one
`unsafe` read ADR 009's amendment records) — and neither touches the
conversion path.

1. **xtask** — `dav1d-source.pin`; the dav1d build and staging step in
   `ffmpeg build`; `--enable-libdav1d` and its flags in the configure line;
   the licence copy; `RECIPE` 2; the FFmpeg workflow's new prerequisites; the
   README and CONTRIBUTING note that building the prefix now needs meson,
   ninja and python3 (and nasm for x86_64, as before).
2. **The switch, verified** — rebuild the host prefix and decode a 10-bit
   fixture through `Media`; the failure above is the watched red, and the
   `av1=yes` probe is now truthful.
3. **Fixtures** — `crates/media/fixtures/av1/`: `av1_10bit.mkv` (SDR,
   `yuv420p10le`, the headline case), `av1_8bit.mkv` (the path that must not
   change) and `av1_hdr.mkv` (BT.2020 primaries with a SMPTE ST 2084 transfer,
   master display and content light written by the encoder). Each is 160×90,
   10 fps, one second of `testsrc2`, keyframes every five frames, generated
   once with a full local FFmpeg — the LGPL build links no AV1 encoder, the
   same reason `1080p30.mp4` exists — and pinned by SHA-256 in a README
   beside it, generation command included:

   ```sh
   ffmpeg -hide_banner -loglevel error \
     -f lavfi -i "testsrc2=size=160x90:rate=10" \
     -t 1 -pix_fmt yuv420p10le -c:v libsvtav1 \
     -g 5 -keyint_min 5 -sc_threshold 0 \
     crates/media/fixtures/av1/av1_10bit.mkv
   ```

4. **media** — integration cases for the 10-bit fixture (probe values, ten
   frames at the target, PTS, content, a seek, a restart from a finished
   playback) and the HDR fixture's detection; `VideoInfo` gains the bit depth
   and an HDR flag; the `codecs()` test asserts `av1` beside `h264` and `aac`;
   the HDR rule is a unit case over hand-built colour values — BT.2020
   primaries with a PQ or HLG transfer is HDR, anything else is not.
5. **tmplay** — one warning when a file opens as HDR, on the missing-device
   pattern: a stderr line naming the transfer, and the picture plays.
   `--probe` needs no change. A PTY case plays the 10-bit fixture end to end,
   Unix-only like the other PTY cases.
6. **Docs** — this milestone flipped to done; the README's codec claims and
   build prerequisites; `packaging/NOTICE.md`; a 10-bit decode measurement in
   `docs/perf.md`; the media-pipeline skill's fixture note.

HDR is named, not tone-mapped, in this milestone. 10-bit AV1 in the wild is
usually HDR, and the risk table already carries the rule: "a libav tonemap
filter or a named refusal, never a silent colour shift". The static build
disables avfilter, so there is no libav tonemap filter to reach and a
hand-written tonemap is a milestone of its own; the detection half ships
here. Tone mapping stays in future work.

What this leaves for hwaccel. Hardware decode is the plan's own future work,
and ADR 003 says it arrives as an hwaccel configuration behind the same
decoder port. For AV1 that is a win-win over this milestone: the native
decoder's 9.1 format table offers VideoToolbox, D3D12VA and NVDEC for 10-bit
4:2:0, so the follow-up decodes in hardware where the machine has an AV1 GPU
and dav1d remains the floor everywhere else. It stays out of M9 because
`ffmpeg-next` 9.1 exposes no hardware device context — the follow-up's first
act is an `ffmpeg::ffi` exception under the workspace rule or an upstream API
— headless CI carries no AV1 GPU, and the hwaccels need their own build
flags. ADR 009 records the rest: the native decoder stays registered, second
in order, and `decoder::find_by_name("av1")` is the safe-API door the
follow-up walks through.

Exit: `tmplay av1_10bit.mkv` plays ten frames at the target geometry in a kitty
terminal and in half-block, with real PTS and a clean `q`; the integration
suite decodes all three fixtures through the linked decoder, and before dav1d
is linked the 10-bit case fails with `Function not implemented` — that failure
was watched; an HDR file opens with one named warning and plays, an SDR 10-bit
file opens without one; a clean host's `just static-fetch` installs the r2
prefix; `just gate` is green and the release archives relink against it.
12-bit and 4:2:2/4:4:4 need no code of their own: if the first 12-bit file
exposes a swscale gap, it is recorded as a follow-up, not silently fixed.

What landed, beside the plan: dav1d 1.5.5 is the pin. SVT-AV1 4.3.0 writes
only the matrix coefficients into the AV1 sequence header, so `av1_hdr.mkv`
carries its colour in the container's Colour element and was remuxed once
with the colour options; the fixture README records both passes. The bit
depth and the HDR flag are read from the decoder context at open, before the
first frame, so the warning lands on the clean screen. `ffmpeg build` now
refuses a prefix installed at another recipe, so the r2 bump rebuilds rather
than relinking r1's objects.

## Repository layout (target)

```text
Cargo.toml                 workspace, ring, lints, profiles
crates/
  frame/                   integer geometry, frames, scaling          (M0)
  icon/                    drawn app icon and Windows ICO resource    (M10)
  kitty/                   graphics-protocol encoder                 (M0)
  terminal/                tty session, probes, input, reply parser  (M1, done)
  media/                   decoder port, FFmpeg demux/decode thread      (M3–M4, done)
  io/                      locations, sources, cache, playlist/HLS       (ADR 018 M1–M4)
  audio/                   cpal output, ring, playhead clock         (M4, done)
  player/                  layout, renderers, pacing, demo, clock      (M2–M5, done)
  playback/                playback core: clock, feed, actions, queue  (M10)
  gpui_player/             the GPUI window front end                  (M10)
  tmplay/                  the binary: demo/probe/file playback     (M3–M5, done)
  testkit/                 fake terminal and PTY harness            (M2, dev)
docs/
  plan.md                  this file
  perf.md                  measured encoder results
  adr/                     decisions that constrain future code
packaging/
  NOTICE.md                release notices and FFmpeg terms
  NOTICE-pure.md           release notices for the pure-Rust backend
  linux/                   AppRun and tmplay.desktop for the AppImage
.agents/skills/            proven procedures
```

A crate is created when its first real content exists (ADR 001). `frame` and
`kitty` exist because they are implemented; the rest are added by the milestone
that gives them a testable surface.

## Dependencies

Every dependency is declared once in the workspace root and inherited by the
crate that needs it.

| Crate | Why | Licence |
|---|---|---|
| `base64` | the protocol's payload encoding | MIT/Apache-2.0 |
| `miniz_oxide` | zlib (`o=z`) in pure Rust | MIT/Apache-2.0/Zlib |
| `clap` | the CLI, with derive and env fallbacks | MIT/Apache-2.0 |
| `crossterm` | raw mode, events, size, cursor | MIT |
| `crossterm_winapi` | Windows-only bounded mode change that adds `ENABLE_VIRTUAL_TERMINAL_INPUT`; the safe wrapper crossterm already builds | MIT |
| `rustix` | `TIOCGWINSZ` without writing an ioctl by hand | Apache-2.0/MIT |
| `cpal` | audio output device | Apache-2.0/MIT |
| `ringbuf` | the SPSC audio ring | MIT/Apache-2.0 |
| `ffmpeg-next` | safe in-process demux, decode, `swscale`, `swresample` (no avdevice/avfilter) | WTFPL |
| `symphonia` | pure-Rust demux (MP4/MKV/OGG/WAV/AIFF/FLAC/MP3) and audio codecs (`pure-rust`) | MPL-2.0 |
| `rusty_h264` | pure-Rust H.264 decoder (`pure-rust`) | BSD-2-Clause |
| `yuv` | planar YUV to RGB24/RGBA32/BGRA32 (`pure-rust`) | BSD-3-Clause/Apache-2.0 |
| `pic-scale` | pure-Rust resizing to the layout target (`pure-rust`) | BSD-3-Clause/Apache-2.0 |
| `rubato` | pure-Rust audio resampling to 48 kHz (`pure-rust`) | MIT/Apache-2.0 |
| `opus-decoder` | pure-Rust Opus decoder (`pure-rust`) | MIT/Apache-2.0 |
| `rusty_aac` | pure-Rust AAC decoder with multichannel layouts (`pure-rust`) | Apache-2.0 |
| `oxideav-ac3` | pure-Rust AC-3/E-AC-3 decoder and encoder including E-AC-3 AHT (`pure-rust`) | MIT |
| `oxideav-core` | codec types for `oxideav-ac3` (`pure-rust`) | MIT |
| `lofty` | embedded cover/tag reading (`pure-rust` and cover fallback) | MIT/Apache-2.0 |
| `thiserror` | named error enums | MIT/Apache-2.0 |
| `keepawake` | display and idle-sleep inhibition while playing | MIT |
| `unicode-width` | OSD truncation by display width | MIT/Apache-2.0 |
| `signal-hook` | `SIGINT`/`SIGTERM` without unsafe | Apache-2.0/MIT |
| `proptest` | property tests | MIT/Apache-2.0 |
| `portable-pty` | the end-to-end PTY harness (testkit) | MIT |
| `anyhow` | the PTY harness's error type (testkit) | MIT/Apache-2.0 |
| `tempfile` | integration fixtures | MIT/Apache-2.0 |

`ffmpeg-next` links FFmpeg through `ffmpeg-sys-next`; there is no
`ffmpeg`/`ffprobe` process. The workspace links one pinned static FFmpeg prefix,
found through `FFMPEG_DIR` in `.cargo/config.toml`, with GPL components
disabled. There is no shared-library or system-`pkg-config` FFmpeg; configure
uses `pkg-config` only to locate the dav1d staged beside it (ADR 009). Release
artifacts
ship FFmpeg's LGPL notices and the relinking terms for the static linkage
(ADR 003).

## Risks and mitigations

| Risk | Mitigation |
|---|---|
| Terminal image quota is exceeded | `N=1` transient hint, one image id, delete on exit, target the terminal's pixel size |
| A flash between retransmit and placement | measure in M2; two-id/z-index or `a=t`+`a=p` fallback |
| Size probe is wrong or absent | `--probe` explains the source; `--cell-size` overrides; default is documented |
| Audio device latency or drift | audio playhead clock, 50 ms resync, fake-clock tests, monotonic fallback |
| FFmpeg version or codec set differs | pin the supported major in `media`, print it in `--probe`, exit 4 with the codec name when it is absent, keep the pinned static prefix as the reproducible build |
| A decoder bug aborts the process | pinned FFmpeg, fixtures and fuzzed metadata inputs, a dedicated decode thread; a C abort/segfault is an accepted in-process risk, not a handled error |
| Build prerequisites block a contributor | document the C toolchain, meson, ninja, pkg-config and `just static-fetch`, and keep the gate error message actionable |
| LGPL compliance for a shipped binary | release links the pinned LGPL-only static FFmpeg, ships notices and relinking terms, and records the FFmpeg configure line |
| Terminal is slow or over SSH | target-size decode, zlib level 1, frame dropping, `--fps` cap |
| tmux eats the APC | `allow-passthrough` check, wrapper unit test, half-block fallback |
| Untrusted metadata injects escapes | sanitise every string before it reaches a control sequence or the OSD |
| VFR/rotation changes the grid | PTS-driven scheduling, rotation-aware probe, integration fixture |
| HDR/10-bit input looks wrong | 10-bit decodes and plays; an HDR file is named once at open and plays untonemapped (the static build has no tonemap filter), so a silent colour shift becomes a warning |
| A host resize under WSLg clips the surface instead of reconfiguring it | the resize path is verified on Windows and by the pure target cases; a WSLg run exercises playback, not resizing |

## Open questions

- Does a real terminal flicker on same-id retransmission with `a=T`? M2
  measures; the plan carries two fallbacks.
- Is `CSI 16 t` common enough to rely on, or should the default be the
  fallback cell size plus `--cell-size`? `--probe` will collect the answer.
- Should `--protocol auto` silently choose half-block, or require an explicit
  opt-in? Current decision: choose it with one warning, because the command
  should play on the terminal the user has.
- ~~Should the default release link the system FFmpeg or ship a static LGPL
  build?~~ Decided: static is the only linkage, in development and in releases
  (ADR 003, 2026-12-03).
- Which FFmpeg major is the minimum? The `ffmpeg-next` release and the CI image
  decide; `--probe` prints it so a bug report can name it.
- Should the status row reserve a row from the video, or overlay with a
  negative z-index? Current decision: reserve the row; no blending dependency.
- Sixel before or after half-block in the auto order? Sixel is better for
  photos, half-block is more portable; decide when sixel lands.

## Future work

Subtitles (rendered as text over the image or burned in), playlists, network
URLs with buffering, Unicode placeholder mode, terminal-driven animation for
short loops, 10-bit/HDR tone mapping, hardware decode through FFmpeg's
hwaccel API, and a Windows console backend if Microsoft ever exposes a graphics
protocol.

### M10 — a window front end (landed)

The pipeline is surface-independent, and a window is its second surface
(ADR 010). GPUI 0.3 draws on all three platforms, so the front end is a crate
rather than a rewrite.

Landed: `crates/gpui_player` opens a window, drives `media` and gates frames
with `player`'s `Clock`; `--gui`, `--terminal` and the mode that follows the
process; the toolchain and Linux packages GPUI needs; both display backends
enabled; a window that names the file and draws its own title bar where GPUI
says the application owns the chrome (`window_decorations()`), which is what
gave WSLg a close button; and a static prefix that holds one archive set per
target, so a shared `target/` no longer re-downloads FFmpeg on every host
switch. `crates/playback` now holds the shared actions, queue, clock, audio feed
and item core (ADR 011).

The window now has the terminal's rules: sound and its clock, pause and seek,
an OSD and a help overlay, focus and a key map, queues and playlists,
audio-only visualisation, resize, fullscreen with the application's own
chrome, and the flags that select them. The structural change underneath them
is `crates/playback` (ADR 011): the loop left the binary so both surfaces run
the same core. The per-package sections below keep their design notes and the
exit each was held to.

One item was deferred — the reusable texture ring — and the 4K measurement it
waited on said the RGB24 to BGRA conversion dominated. GPUI 0.3 exposes no
texture-update API, so the copy was removed at the decoder instead: the window's
frames are decoded BGRA and handed to `RenderImage` unchanged (ADR 013,
`docs/perf.md`).

#### What is missing

| Feature | Terminal | Window | Package |
|---|---|---|---|
| Quit, close | `q`, `Esc` | close button, last window closed | done |
| Pause / resume | `Space`, `p` | `Space`, `p`, click | done |
| Seek ±1/±5/±10 s, 0–90 % | keys | keys and wheel | done |
| Volume, mute | `↑↓`, `m` | `↑↓`, shift+wheel, `m` | done |
| Clock | audio playhead, wall fallback | the same `Core` | done |
| Sound | `audio::Output` + ring | the same device, reused per queue | done |
| OSD: time, progress, state | status row | overlay, `2/5`, idle hide | done |
| Help | `?` | `?` | done |
| Fit / stretch | `f` | `F`, seeded by `--scale` | done |
| Fullscreen | the terminal is the screen | `f`, double-click; own chrome | done |
| Resize | `SIGWINCH` → `set_target` | bounds → `set_target`; edge handles | done |
| HiDPI | measured cells | device pixels | done |
| Queues, playlists, `--loop` | M8 | the same queue | done |
| Audio-only visualisation | M7 | the same `player::Visualizer` | done |
| `--start`, `--mute`, `--shuffle`, `--depth`, `--viz`, `--scale` | yes | applied; terminal-only flags rejected | done |
| Stats | `--stats` | `--stats` overlay and summary | done |
| An error after open | status line, exit code | in-window message, same code | done |

#### Package 0 — one playback core (`crates/playback`, landed)

ADR 001 deferred moving `Master`, `AudioFeed` and the loop
"until a second front end (a future GUI or a library user) needs the loop
without the CLI". That is now.

A new crate rather than edges into `player`: ADR 001 kept `player` free of
`media` and `audio` so its layout, renderer, clock and pacer cases need no
FFmpeg and no device, and that inner loop is worth keeping. `playback` sits
between the decoders and both surfaces:

```text
playback -> frame, player, media, audio
tmplay, gpui-player -> playback
```

`player` keeps the pure half — `Clock`, `pacer`, `Status`, `Visualizer`,
`layout` — and gains no edge. ADR 011 records the ring change and the action
vocabulary below; ADR 001's amendment log points at it.

- Move from `crates/tmplay/src/main.rs` into `playback`: `Master` (the audio
  playhead or the wall clock), `AudioFeed` (ring top-up, analyser, first-chunk
  base, discard, drained), `seek`, `toggle_pause`, `toggle_mute`,
  `adjust_volume`, `degrade`, the size-checked frame poll, `stepped_volume`,
  `clamp_position` and `analysis_horizon`.
- Move `crates/tmplay/src/playlist.rs` into `playback::queue` unchanged. The
  walk, the four readers and `advance` are already pure: no terminal, no
  media.
- Introduce the `Sink` port the device hides behind:

  ```rust
  pub trait Sink: Send {
      fn push(&mut self, samples: &[f32]) -> usize;
      fn buffered(&self) -> Duration;
      fn play(&self) -> Result<(), AudioError>;
      fn pause(&self) -> Result<(), AudioError>;
      fn set_volume(&self, percent: u32);
      fn set_muted(&self, muted: bool);
      fn playhead(&self) -> Playhead;
      fn take_failure(&self) -> Option<String>;
  }
  ```

  `audio::Output` implements it; a `FakeSink` owning a sample counter and an
  `AtomicU64` advances the playhead on demand, so the feed, the clock switch
  and the degrade path are testable in CI, where there is no device.
- `playback::Core` owns one open item and the clock. The wall time is an
  argument, never an `Instant` inside: `frame(wall: Duration) -> Option<Frame>`,
  `position(wall)`, `action(Action)`, `started(target)`, `finished()`,
  `status(...)`. The surfaces supply `Instant::elapsed`; the tests supply
  numbers. This is the same rule that makes `player::Clock` testable.
- The terminal keeps its surface — layout, renderer, input reader, loop — and
  delegates the rules. Every unit and PTY case is the acceptance test for the
  move; none may be rewritten to fit it.
- `playback::Action` is the vocabulary both surfaces speak:

  ```rust
  pub enum Action {
      Quit, TogglePause, ToggleMute, VolumeUp, VolumeDown,
      Seek(i64), SeekFraction(u8), NextVisual, ToggleScale, ToggleStatus,
      ToggleFullscreen, Help, Next, Previous,
  }
  ```

  `SEEK_STEP`, `SHORT_SEEK_STEP`, `LONG_SEEK_STEP` and `VOLUME_STEP` live with
  `tmplay` keeps the terminal key parse that produces it; `gpui-player`
  gains a GPUI one. Each adapter is a pure `key -> Option<Action>` function with
  its own cases.

Landed in four commits: the vocabulary, the queue, the clock with the `Sink`
port and the feed, and `Core`. The terminal adopted the first three over its
existing loop; extracting that loop into `Core` was rejected because its cadence
is the renderer's and the input poll's, so `Core` is the window's loop and the
terminal's rules. ADR 011 records the ring and the choice.

Exit: `cargo test -p player` still builds without FFmpeg; `cargo test -p
playback` runs the moved rules, the pure queue cases and the fake-sink cases;
`just gate` and the PTY suite are green with no behaviour change in the
terminal; `cargo tree -p player` names neither `media` nor `audio`.

#### M10.1 — input, focus and actions

- A `FocusHandle` on the view, tracked by the root (`track_focus`), focused on
  open. A GPUI window without a focused view receives no keys; the first case
  asserts a keystroke reaches `action_for` at all.
- `action_for(&Keystroke) -> Option<Action>` maps the window's keys; the view
  handles it with `on_key_down`. Key bindings are not registered with
  `cx.bind_keys`: there is no menu to list them, and one pure map is easier to
  test than a keymap plus listeners.
- Mouse: click the picture toggles pause, double-click toggles fullscreen,
  wheel seeks ±5 s, shift+wheel steps the volume, moving the pointer shows the
  OSD and the cursor. `simulate_mouse_down` covers the first two.
- The OSD hides after 2.5 s of no movement while playing and returns on the next
  move or when paused. The cursor stays visible: GPUI 0.3's `CursorStyle` has no
  hiding variant and the platform hook is not reachable through `Window`, so the
  pointer half of this item is blocked until the framework exposes one.
- `?` opens a help overlay listing the window's keys. The terminal's `HELP`
  text stays in the binary because the two key maps differ; the window's is a
  `const` in `gpui_player`.

The window's keys, where they differ from the terminal:

| Key | Action |
|---|---|
| `q`, `Ctrl+Q` (`Cmd+Q`), `Esc` | close the window |
| `Esc` while fullscreen | leave fullscreen, do not close |
| `Space`, `p`, click | pause / resume |
| `←`, `→`, wheel | seek −5 s / +5 s |
| `Shift+←`, `Shift+→` | seek −1 s / +1 s |
| `j`, `l` | seek −10 s / +10 s |
| `0`–`9` | seek to 0–90 % |
| `↑`, `↓`, shift+wheel | volume ±5 % |
| `m` | mute |
| `v` | cycle the audio visualisation |
| `f`, double-click | toggle fullscreen |
| `F` | toggle fit / stretch |
| `s` | toggle the OSD |
| `i` | stats for nerds overlay |
| `<`, `>`, PageUp, PageDown | previous / next item |
| `?` | help overlay |

`c`, `[`, `]`, `--protocol`, `--encode`, `--compress`, `--cell-size` and
`--no-alt-screen` stay terminal-only and conflict with `--gui` in clap.

Exit: the pure map has a case per binding and rejects an unbound key; a
simulated `space` toggles pause and `escape` closes the window in
`TestAppContext`; `?` draws the overlay and `?` again closes it.

#### M10.2 — pause, seek and the OSD

- `Core` applies pause to both clocks and, once sound lands, to the device;
  the picture stays on the frame the clock reached, and a paused window does
  not decode.
- A seek is one rule for both surfaces: discard queued audio, reset the base,
  `media.seek`, set the clock, drop the pending frame. The steps come from the
  shared constants and the target is `clamp_position` (already moved), so `9`
  never lands past the end.
- The OSD is a bottom overlay: elapsed and duration via the terminal's
  `mm:ss.t` formatter (moved to `pub fn status::clock`), a progress bar, a
  pause or play mark, the volume when below 100 %, and the visualisation name
  for an audio-only file. It auto-hides 2.5 s after the last input while
  playing, stays visible while paused, and `s` hides it for good.
- Scaling rules stay integer: the bar's fill is a per-mille computed with
  `u64` arithmetic (`elapsed.as_nanos() * 1000 / duration.as_nanos()`) and the
  one cast to `f32` is at `px(...)`. `player::Status` gains
  `progress_permille()`, tested at 0, mid, end and with no duration. A click or
  drag maps to a position with a pure function; no float operator enters the
  workspace.
- `--start` seeds the first position (M10.6 wires the flag; the seek is here).

Exit: space freezes the picture and the clock together and space resumes from
it; `6` seeks to 60 % and clamps at the end; the OSD shows `00:12 / 03:45` with
a proportional bar; the progress and click-mapping cases are pure; `s` hides
and shows it.

#### M10.3 — sound and the master clock

- `run_gui` opens `audio::Output` before the window when the first item has an
audio stream, exactly as `run_file` opens it before the alternate screen. A
failed device prints one warning and plays silently on the wall clock; it does
not fail the run — the terminal's rule.
- `Core` tops the ring up to `AUDIO_HIGH` every tick, audio before video, and
  the first chunk after `start` or a seek sets the clock base (ADR 004). With a
  device the master is the playhead; without one it is the wall clock; a device
  lost mid-playback degrades once, from the position it reached.
- Pause stops the device and the clock; resume restarts both from the same
  position. Seek discards the ring so the old position is never heard.
- Volume and mute act on the device and on the OSD; `--mute` starts muted. A
  volume step unmutes, because a change nobody hears is not a control.
- The audio-only analyser is fed from the same chunks (M10.7 uses it).

Exit: a file with sound plays with the playhead as master and both surfaces
agree on time; pausing silences and freezes; seeking never plays pre-seek
audio; killing the device mid-file leaves the picture running on wall time
with one warning; `FakeSink` cases cover the base, the bound, the discard and
the degrade; `cargo test -p audio` and `just test-device` pass on a host with a
device.

#### M10.4 — fullscreen and the window's own chrome

- `f` and a double-click call `window.toggle_fullscreen()`; `is_fullscreen()`
  hides the custom title bar (the `Decorations::Client` bar from ADR 010) and
  the OSD after the idle timeout. `Esc` leaves fullscreen first and closes only
  when already windowed.
- The title bar's double-click calls `window.zoom_window()`, the platform
  maximise. The drag and close regions stay as they are.
- A client-side window has no frame to grab on Linux, so the picture's edges
  become resize handles: eight zones, each `on_mouse_down` →
  `window.start_window_resize(ResizeEdge::…)` with the matching cursor. The
  edge under a point is a pure function (`edge_at(point, area, margin)`), so
  the geometry is tested without a window.
- `WindowOptions::inactive_frame_interval` is set so an unfocused window does
  not fall to 30 fps (GPUI's default); a player's cadence is the stream's
  whether or not it has focus.

Exit: fullscreen entered and left with `f` and with a double-click on Windows,
WSLg and macOS; the title bar and OSD are absent in fullscreen; `Esc` leaves
fullscreen without quitting; a window on Linux can be resized by its edges; the
edge cases pin corners and edges and leave the middle alone.

Status: window chrome landed — resize edges, title-bar zoom and the inactive
interval are in the window, verified by unit tests and a WSLg screenshot: a
right-edge drag resized 1280→1080 and the picture refit.

#### M10.5 — fit, stretch, resize and HiDPI

- `player::layout::Scale` selects `ObjectFit::Contain` (fit) or `Fill`
  (stretch); `F` cycles it and `--scale` seeds it.
- Resize: `cx.observe_window_bounds` records a new viewport, and the next tick
  calls `media.set_target(frame::fit(target, picture, scale))`. The decoder
  keeps running; frames decoded at the old size are dropped by the existing
  size check. The target is the viewport in device pixels:
  `window.viewport_size() * window.scale_factor()`, a `Pixels * f32` through
  GPUI's own `Mul`, so no float operator appears in this workspace.
- `--max-pixels` still caps the decode target (default 1 000 000), so a 4K file
  in a small window does not decode 4K; `--max-pixels 0` removes the cap.
  `target(viewport, picture, scale, max_pixels)` is one pure function with the
  contain, fill, cap and HiDPI cases.
- The initial window size stays `frame::fit` against 1280×720 (ADR 010), now
  also seeding the first decode target.

Exit: resizing the window refits the picture within a frame or two without
restarting the decoder; on a 2× display the decode target follows the device
pixels; `F` stretches without a rebuild; the pure target cases cover both
scales, the cap and a degenerate viewport.

#### M10.6 — queues, playlists and the flags that build them

- `run_gui` takes the same `Queue` as `run_file`: a directory walks with
  `--depth`, a named M3U/M3U8/PLS/XSPF/WPL expands, `--shuffle` orders it and
  `--loop` cycles it. The queue code moves to `playback::queue` in Package 0,
  so both surfaces share it rather than reimplementing the walk.
- A finished item advances to the next and wraps with `<`/`>`;
  `starts_new_cycle` decides when a looped queue is shuffled again. `--start`
  applies to the first item only.
- One device is opened for the queue and reused between items; the renderer is
  reconfigured (target, scale) for each item's aspect ratio. The window title
  follows the item and the OSD shows `2/5` when there is more than one.

Exit: `tmplay --gui <dir>` plays the queue and `>`/`<` move through it;
`--loop` cycles and reshuffles only at the boundary; `--start` lands the first
item; the M8 queue cases pass unchanged under `cargo test -p playback`; the
window title changes with the item.

#### M10.7 — audio-only files and visualisations

- A file with no video stream renders `player::Visualizer` frames from the
  analyser at `--fps`, with `v` cycling the modes and `--viz` the start. Cover
  art comes from `Media::take_cover`; it is the starting mode when the file has
  artwork (`--viz` overrides it) and is in the cycle only when there is a
  picture, as in the terminal.
- The window opens square (`720×720`) for an audio-only file, since there is no
  picture aspect to follow; a resize is handled by the same target rule with a
  square source. When a queue advances from a video to an audio-only item the
  window keeps its size, so the visualisation stretches to fill the content
  area rather than letterboxing the square source (the terminal stretches it
  for the same reason).

Exit: `tmplay --gui song.flac` plays the spectrum with sound, `v` cycles to the
scope and back, a file with artwork reaches the cover mode, and no video frame
is requested.

#### M10.8 — frame delivery, pacing and stats

- The tick stays 4 ms, but it notifies the view only when the shown frame or
  the OSD changed, so an idle window is not repainting 250 times a second.
- One conversion per shown frame is gone for video: the decoder scales into the
  window's BGRA byte order and the owned buffer becomes the `RenderImage`
  without a copy (ADR 013). The audio visualisation still draws RGB24 and its
  conversion is row-chunked. The 4K measurement in `docs/perf.md` said the old
  per-frame copy dominated, and showed the reusable texture ring needs a GPUI
  texture-update API that 0.3 does not have.
- `--stats` adds an overlay with frames shown, frames dropped, the decode
  target and the tick rate, and prints the terminal's summary line on close.

Exit: a 1080p60 fixture holds its rate with fewer than 5 % dropped frames on
the development host; `--stats` shows counters that match the terminal's for
the same file; a 4K measurement is recorded before the ring is proposed.

Status: the `--stats` overlay and the close summary are in the window. The 4K
measurement is in `docs/perf.md`, and the frame copy it found is gone: video
frames decode BGRA and reach `RenderImage` without a copy (ADR 013). The
reusable texture ring is not needed without a GPUI texture-update API.

#### M10.9 — errors, CLI parity and documentation

- Every `Cli` flag either applies to the window or `conflicts_with("gui")`
  with a message that says it is terminal-only. Applied: `--start`, `--mute`,
  `--loop`, `--shuffle`, `--depth`, `--scale`, `--viz`, `--max-pixels`,
  `--no-status` (the OSD starts hidden), `--fps` (visualisations only),
  `--stats`. Rejected: `--protocol`, `--encode`, `--compress`, `--cell-size`,
  `--no-alt-screen`.
- A failure after the window opens (a decode error, a lost item, an empty
  queue) draws an in-window message with the window's close button instead of
  only stderr, and the exit code follows the terminal's mapping (media 4,
  no stream 5, and so on). A launch failure still prints before any window.
- Documentation: the README's window section gains the key map and the flag
  table; ADR 011 and ADR 001's amendment log record the ring; CONTRIBUTING's
  crate table gains `playback` and `gpui_player`; the manual matrix (Windows,
  WSLg, macOS: fullscreen, sound, resize, keys) becomes an agent skill beside
  `terminal-testing`.

Exit: every flag on `Cli` is handled and the rejected ones say why; a corrupt
file mid-queue shows the message and closes with the terminal's code; the
README, ADRs and skill describe what is there.

Status: the flag table, the window flag parity and the post-open exit code
are landed; the README documents the flags the window takes and rejects. The
app icon is drawn by `crates/icon`: GPUI gets it on X11, the Windows build
embeds it as resource id 1, and the Windows binary is a GUI-subsystem
executable that attaches to the parent console for terminal playback. A
launch with no file opens an empty window that accepts dropped media paths
instead of exiting before the window is shown.

#### Tests

| Layer | What it pins | Where |
|---|---|---|
| Pure rules | actions per key, seek steps and clamp, volume stepping, progress per-mille, click-to-position, resize edge, decode target | `playback`, `player`, `gpui-player` unit cases |
| Core with fakes | clock base and switch, ring bound and discard, degrade, pause/resume, seek flush | `playback` with `FakeSink` and committed fixtures |
| View | focus, keystroke → action, mouse click/double-click, OSD visibility, fullscreen chrome | `TestAppContext` (`simulate_keystroke`, `simulate_mouse_down`) |
| Host-gated | a real window, a real device, fullscreen, HiDPI | ignored cases on a developer host, like the PTY and device suites |
| Regression | the terminal behaves exactly as before | the existing PTY suite, untouched |

`gpui`'s `test-support` feature and `gpui_platform`'s are enabled as
dev-dependencies only; they add no production code. `cargo test -p player`
must still run without FFmpeg; `cargo test -p playback` and `-p gpui-player`
link the prefix, like `media`'s cases do.

#### Risks

| Risk | Mitigation |
|---|---|
| GPUI 0.3's API moves under us | pin `=0.3.0`, keep every GPUI type inside `gpui-player`, and record a fork in an ADR before taking one |
| Keys never reach the view | an explicit focus handle, focused on open, with a case that asserts the keystroke path |
| CI and WSLg have no usable device | the `Sink` port with a fake; the degrade path keeps video playing; the real device is a host-gated suite |
| Fullscreen differs per compositor | call the platform's toggle, keep chrome decisions behind `is_fullscreen()` and `Decorations`, test the manual matrix |
| A 4K copy per frame costs more than the decode | measured in `docs/perf.md`; the decoder now scales into the window's BGRA order and hands the buffer over uncopied (ADR 013) |
| Integer geometry erodes in the OSD | per-mille arithmetic in `u64`, one cast at `px(...)`, no float operators |
| A second window or a second instance | one window per process, as the terminal has one session; a second launch is a second process |

#### Open questions

- Should `q` close the window, or is it only for the terminal? Current
  answer: yes, and `Esc`/`Cmd+Q` do too; there is no text input to steal it.
- OSD auto-hide timeout: 2.5 s is the proposal; the field test may prefer 2 s.
- Does the window remember its geometry between runs? Deferred; it needs a
  config file, which the project has no other use for yet.
- Is `--fps` meaningful in a window? Current answer: only for the audio-only
  visualisation, whose frames the clock does not pace.

Exit: `tmplay file.mkv --gui` plays a file with sound, pause, seek, volume,
fullscreen and a queue on all three platforms, with the terminal's behaviour
unchanged; the mode switch, the action maps, the clock rules and the OSD
formatting are unit-tested; the host-gated cases cover the window itself; CI is
green, and the README, the ADRs and the crate table describe the result.

### M11 — pure-Rust media backend (ADR 014)

A build-time choice on `media`: `--no-default-features --features pure-rust`
replaces the linked FFmpeg with a pure-Rust pipeline, and the feature forwards
through `playback`, `gpui-player` and `tmplay`. The shared `Media` worker,
queues, seek generations and error/timebase types are backend-agnostic; the
FFmpeg code lives in `ffmpeg_backend` and the pure code in `pure/`.

#### Phase 0 — seam and fixture proof (landed)

- `media` features `default = ["ffmpeg"]` and `pure-rust` (mutually exclusive,
  `compile_error!` otherwise), with `build.rs` emitting the dav1d link only for
  the FFmpeg feature.
- Pure engine: Symphonia demux, `rusty_h264` H.264 decode with annex-B/avcC
  conversion and POC display reorder, `yuv` + `pic-scale` conversion/scaling to
  RGB24/RGBA32/BGRA32, AAC decode and `rubato` resampling to 48 kHz stereo with
  startup-delay trim, seek floor and integer timestamps.
- `media/tests/decode.rs` and `media/tests/audio.rs` pass on both backends.
  Rotation, the audio-only matrix/cover art and AV1 stay FFmpeg-gated until
  their phases.
- Just recipes: `build-rust`, `clippy-rust`, `test-rust`, `gate-rust`.

Phase 0–1 exit: `media/tests/decode.rs`, `audio.rs` and `audio_only.rs` pass
under both backends; `audio_only.rs` is ungated, `tone.mp3` starts at its LAME
encoder delay, and Opus pre-skip/packet trims land on 48 kHz stereo.

#### Phase 1 — audio-only parity (landed)

- Opus decoding via `opus-decoder` (Ogg/MP4, mono/stereo, pre-skip and packet
  trim handling) and cover art via `lofty` + `image` (front cover preferred,
  first picture fallback, PNG and JPEG).
- `media/tests/audio_only.rs` now runs against both backends: WAV/FLAC/MP3/Opus,
  the MP3 encoder-delay start offset, and JPEG/PNG cover fixtures.

#### Phase 2 — video parity and detail (landed)

Landed:

- AV1 8/10-bit 4:2:0 through safe `fabric_av1` (instead of `rav1d`), with
  `av1C` bit-depth parsing, decoder re-init on seek and 10-bit `yuv`
  conversion (`i010_to_*`); `media/tests/av1.rs` runs under both backends.
- Rotation from the MP4 `tkhd` display matrix and MKV `Colour` HDR/bit-depth
  metadata; `VideoInfo` reports swapped display geometry and
  `media/tests/decode.rs`'s rotation case runs under both backends.
- HEVC 8/10-bit 4:2:0 through `rust_h265` (display-order output, `hvcC`
  parameter-set replay and end-of-stream flush) and VP9 8/10/12-bit 4:2:0
  through `rusty_vp9` (bit depth from the first frame's header);
  `media/tests/hevc.rs` and `media/tests/vp9.rs` run under both backends.
- MP4 `stts`/`ctts`/`stss` timing and sync samples plus the Matroska `Cues`
  cluster index with a virtual cluster reader; MP4 seeks use the selected sync
  sample's decode timestamp and Matroska seeks reopen at the cue cluster,
  removing the VP9 restart-from-start workaround.
- Absolute per-frame timestamps through H.264 POC reorder, AV1, HEVC
  display-order output and VP9; `media/tests/vfr.rs` covers the variable-rate
  `vfr.mp4` fixture (25/3 average rate, `ctts` display times, keyframe seeks)
  under both backends.
- The pure-vs-FFmpeg measurement table landed in `docs/perf.md` (2026-12-14),
  covering 1080p30 H.264 and 10-bit AV1, HEVC and VP9 at 800x480.
- AC-3/E-AC-3 decode through `oxideav-ac3` with its stereo downmix, covering
  E-AC-3 adaptive hybrid transform (`tone-eac3-aht.mkv`), while `tone-ac3.mkv`
  and `tone-eac3.mkv` cover audio-only playback; a video file with an
  unsupported audio codec (DTS in `av/unsupported-audio.mkv`) opens video-only
  in the pure build instead of failing.
- AAC decode through `rusty_aac` for mono through 7.1/PCE layouts with stereo
  downmix; `tone-aac51.m4a` pins 5.1 AAC decoding in `media/tests/audio_only.rs`.

#### Phase 3 — release and CI (landed)

- `--probe` prints `media: pure-rust (no FFmpeg)` under the pure backend and
  keeps `ffmpeg: libavformat ...` under the FFmpeg build; `codecs:` reports the
  backend's table.
- `just gate-rust` lints and tests the whole workspace through the pure backend
  (`clippy-rust`/`test-rust --workspace`) and builds `tmplay`; the `pure` CI
  matrix runs it on all four platforms with no FFmpeg tools, prefix or fetch.
- `cargo xtask release --pure` / `just release-rust` builds the pure archive
  `tmplay-<version>-<target>-pure`, with `packaging/NOTICE-pure.md` staged as
  `NOTICE.md` and no FFmpeg/dav1d licence files; the `archive_pure` CI job
  produces it for every target, and `publish` requires both archive jobs.

#### Risks

| Risk | Mitigation |
|---|---|
| Pure H.264 is 8-bit 4:2:0 only, and HEVC/VP9 are 4:2:0 only and slower than FFmpeg | keep FFmpeg the default; exit 4 naming the codec for unsupported streams; measure in Phase 2 |
| Symphonia video support is audio-first | verify each container/stream change against committed fixtures; keep rotation/VFR work isolated |
| `rav1d` exposes a C-style `unsafe` API | used only behind a reviewed safe wrapper in Phase 2, or replaced by a safe pure-Rust AV1 crate |
| Pure build drifts from FFmpeg behaviour | both backends share the public `Media` tests and the same `Media` core; gate both in CI from Phase 3 |

### M12 — sixel fallback (scoped, ADR 0016)

A pixel fallback between kitty and half blocks for terminals that speak
sixel but not the kitty protocol. The DEC DCS grammar (`ESC P q`, 6-pixel
bands, palette registers, `$`/`-` band separators) gets its own pure
crate, `crates/sixel`, mirroring `crates/kitty`; `player::sixel` is a
`Surface` over it, and `tmplay` gains `Kind::Sixel` and
`--protocol sixel` (exit 3 when unconfirmed, as with kitty). Detection
starts from primary device attributes parameter `4`, which the reply
parser currently discards; kitty still wins when confirmed.

- **Phase 0 — spike, no code.** Measure DA1 `4` and the XTSMGRAPHICS
  `CSI ? 2;1;0 S` reply on xterm, Konsole, WezTerm, Ghostty and iTerm2;
  confirm bare `ESC P q` with a 0–100 palette renders at cell aspect and
  that a sixel DCS survives tmux passthrough. Record the outcome in
  ADR 0016's amendment log.
- **Phase 1 — `crates/sixel`.** Encoder: RGB24 in, one DCS per frame,
  `index256` quantisation into at most 256 registers redefined every
  frame, band → colour-pass → RLE (`!count<char>`, runs of four or more).
  Conformance tests from the DEC manual and the published "HI" example;
  a test-only reference decoder asserting pixel round-trip under
  proptest.
- **Phase 2 — detection and renderer.** `Protocol::Sixel`, DA1 parsing
  in `capabilities`, `player::sixel::SixelRenderer` (layout rounds the
  pixel height to a multiple of 6 without exceeding the fitted rect),
  `tmplay` wiring, and a `FakeTerminal::spawn_sixel` PTY case asserting
  the first `ESC P q` and the cleanup.
- **Phase 3 — docs and measurement.** README, ADR 005 amendment,
  `docs/perf.md` encode/bytes at 800×480. ADR 0016 flips to Accepted
  here.

Exit: `tmplay --protocol sixel` plays on a sixel terminal and exits 3
on one without; `auto` picks kitty, then sixel, then half blocks; the
terminal behaves exactly as before when sixel is absent. Risks: slow or
small-maximum sixel decoders (pacer drops frames; half blocks remain the
floor), palette redefinition and full-frame redraws (band-diffing is the
first optimisation if the budget is missed), and terminals that draw
sixel without advertising it (Phase 0 decides whether XTSMGRAPHICS
joins the probe).

### ADR 018 — transport and stream cache (M1–M4 landed)

- M1 created `crates/io` with `Location`, `MediaSource`, `IoStats` and
  `FileSource`, moved playlist parsing out of `playback`, and converted both
  media backends to source handles.
- M2 added the 256 KiB paged HTTP cache, sequential fallback, loopback tests,
  remote queue/CLI handling and `--cache-bytes`.
- M3 added live transport telemetry and the deterministic rebuffer hold.
- M4 added staged VOD HLS manifest/variant parsing, lazy segments, `EXT-X-MAP`
  and byte ranges; MPEG-TS is FFmpeg-only and pure Rust reports a codec error.
- M5 (`smb://`) is deferred to a separate ADR; live HLS reload,
  discontinuities and encrypted segments remain follow-up phases.
