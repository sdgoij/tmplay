# ADR 008 — Audio visualisations: analysis in `audio`, drawing in `player`

- Status: Accepted
- Date: 2026-12-02
- Related: ADR 001, ADR 004

## Context

A file with no video stream still has to put something on the screen. A retro
visualisation is the natural answer, but it needs two things the codebase had
kept apart: a frequency analysis of the decoded samples, and a way to turn it
into RGB24 pixels. The workspace also denies `float_arithmetic` everywhere
except the audio DSP, so the analysis cannot simply live next to the renderer.

## Decision

- `audio::spectrum::Analyzer` owns the transform. It consumes the same
  interleaved f32 stereo the device receives, keeps a 1024-sample Hann-windowed
  history, runs a hand-written radix-2 FFT, and exposes whole-number outputs:
  32 band levels (`0..=255`) and a quantised waveform (`i8`). The module is one
  of the two scoped float allows (the other is the device gain in
  `output.rs`), and it names the samples it owns.
- `player::visual` owns the modes and the pixels: spectrum, oscilloscope,
  starfield and cover, all integer arithmetic on the slices the analyser
  returns and on a decoded `frame::Frame`. It sees no `audio` type.
- `media` decodes an attached picture once, to RGB24 capped at one megapixel,
  and moves it to the player; `Mode::Cover` letterboxes it. The encoded bytes
  go through the pure-Rust `image` crate, not FFmpeg: the static prefix is
  built `--disable-autodetect` and links no zlib, so FFmpeg's PNG decoder is
  compiled out while most embedded artwork is PNG. Cover art is decorative, so
  a missing or damaged picture is simply no cover mode, and a file without
  artwork skips that mode when `v` cycles. The cover is the starting mode when
  the file has one; `--viz` overrides it.
- `tmplay` feeds the analyser from the chunks it hands the ring. Without a
  device the analyser consumes the decoder queue paced against the clock, so a
  short file does not decode itself to the end in one frame.
- The visualisation is never a clock. The audio playhead stays master (ADR
  004); the screen is drawn at `--fps`, and a slow terminal cannot slow the
  audio.

## Rationale

- **The float boundary stays visible.** The transform needs `sqrt`, `cos` and
  `log10`; the drawing needs none. Putting the first in `audio` keeps the
  workspace's scalar arithmetic rule honest and lets the player be tested with
  band tables, no device and no sleep.
- **No new dependency.** A 1024-point transform at a few dozen frames a second
  is small enough to own; a DFT crate would be a licence and a build edge for
  no measurable gain.
- **The decoder's contract is already the analyser's input.** `media` produces
  exactly f32 stereo at 48 kHz, so the analyser needs no resampling of its own
  and a visual cannot drift from the audio by using a different rate.

## Consequences

Positive:

- Visualisations are pure functions of an analysis window and a frame index,
  so the spectrum, the scope and the starfield are unit-tested without a
  device.
- Muted playback still advances the analyser, because muting zeroes the
  callback's buffer after the samples are counted.
- A missing device degrades to a silent visualisation on the monotonic clock,
  with the same warning path as video.

Negative:

- The analyser is fed when samples are queued, so it leads the device by up to
  the ring's 150 ms high-water mark. A visualiser is not a lip-sync surface;
  the offset is accepted rather than hidden.
- When the device is absent the queue is paced instead of drained, which is one
  more piece of state in the binary's audio feed.
- A window that is shorter than 1024 samples is zero-padded at the start, so
  the first few frames of a file are quieter than the steady state.

## Alternatives considered

| Alternative | Why not |
|---|---|
| Analyse in the cpal callback | Real-time code must not allocate or FFT; it would add a second producer and a lock to the audio path |
| Analyse in `player` | Puts float arithmetic outside the audio crate and duplicates the device contract |
| Link an FFT crate | A new dependency for a 60-line transform that runs 30 times a second |
| Draw from raw samples only | A waveform is one mode; band levels are what make a spectrum and a starfield react |

## Amendment log

- 2026-12-03: Volume control added a second scoped `float_arithmetic` allow in
  `crates/audio/src/output.rs`. The device callback scales the interleaved f32
  stereo it already owns by an integer percentage; the multiply stays in
  real-time code, reaches samples already queued in the ring, and does not
  touch the analyser or the playhead. `CONTRIBUTING.md` names both modules.
