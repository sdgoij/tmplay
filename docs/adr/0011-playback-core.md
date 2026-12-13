# ADR 011 — A playback core shared by both surfaces

- Status: Accepted
- Date: 2026-12-13
- Related: ADR 001 (layering), ADR 004 (audio master clock), ADR 010 (window front end)

## Context

M10 added a window beside the terminal. The playback loop, the clock switch, the
audio feed and the queue lived in the binary, and the window would have copied
them: what a seek means, when audio is the master, which chunk rebases the
clock, which files a directory yields. ADR 001 deferred moving that code "until
a second front end (a future GUI or a library user) needs the loop without the
CLI". The window is that front end.

## Decision

A new crate, `crates/playback`, holds the surface-independent half. The ring:

```text
frame, kitty, terminal, audio, media, player      unchanged
playback -> frame, player, media, audio
tmplay, gpui-player -> playback
```

`player` gains no edge: its clock, pacer, status, visualiser and layout stay
free of FFmpeg and of cpal, which keeps its unit suite fast (ADR 001's
rationale). `playback` is the only crate that sees the decoder, the device and
the pure player types together.

It owns:

- `Action` and the rules a key means — the seek steps, `clamp_position`, the
  volume step. Each surface keeps its own key map and produces the same
  vocabulary.
- `Sink`, the device port. `audio::Output` implements it and a fake implements
  it in tests, so the feed's rules need no hardware. There is no `Send` bound: a
  cpal stream belongs to the thread that opened it, and both surfaces drive it
  from that thread.
- `Master`, the clock switch: the audio playhead when a device plays, wall time
  otherwise (ADR 004). The wall reading is an argument, never an `Instant`
  hidden in the type, so a test supplies numbers and a window supplies its tick.
  An item starts at its own zero: `start` rebases a reused device's playhead,
  so the previous item's position cannot make the new item's first frames look
  late.
- `Feed`, the ring top-up, the analyser and the first-chunk base. A new feed
  discards the reused ring's tail for the same reason; `begin_seek` and
  `lose_device` are the other ways it is disturbed.
- `Core`, one open item: `open`, `start`, `tick`, `apply`, `position`. It owns
  the first-frame base, the one-time degrade to wall time, the seek flush, pause
  and the volume steps, and returns the actions the surface must handle.
- `queue`, the directory walk, the four playlist readers, the shuffle and the
  advance rules, with `Departure` and `item_label`.

Both front ends share those. The terminal keeps its render-driven loop, which
composes `Feed` and `Master` directly; `Core` is the window's loop and the
terminal's rules.

## Consequences

- One implementation of the clock switch, seek and the volume rules, so the two
  surfaces cannot drift.
- `cargo test -p player` still needs neither FFmpeg nor a device.
  `cargo test -p playback` links the pinned prefix and uses the committed
  fixtures, as `media`'s suite already does; the device itself stays behind the
  fake, and the real-device suite remains host-gated.
- A third consumer (a library user, another surface) gets the rules without the
  binary.
- The queue no longer names the binary's exit codes: it returns `Empty`,
  `Unreadable` or `Io`, and `tmplay` maps them to 2, 5 and its existing I/O
  mapping.

## Alternatives considered

| Alternative | Why it loses |
|---|---|
| Edges from `player` to `media` and `audio` | The fast FFmpeg-free unit suite would build the prefix and cpal for no new test; it is the constraint ADR 001 exists to keep |
| A `session` crate that also owns a window | A front end depends on its surface framework; the playback rules must not |
| Leave the rules in the binary and copy them into the window | Two implementations of the clock switch and seek is the drift this crate prevents |
| Move the terminal's loop into `Core` as well | The terminal's cadence is the renderer's and the input poll's; a single loop would force one surface's schedule on the other. The rules are shared; the loops are not |
