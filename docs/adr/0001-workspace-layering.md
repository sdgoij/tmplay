# ADR 001 — Workspace layering and the crate dependency ring

- Status: Accepted
- Date: 2026-11-30
- Related: `docs/plan.md`, ADR 002

## Context

tmplay starts as an empty repository. It needs a decode path, a protocol
encoder, terminal geometry, an audio device, a playback clock and a binary. The
easy shape is one crate with modules; the failure it invites is the encoder
reaching for a terminal, or the player's clock reaching into a decoder, which
makes both untestable without the environment that is hardest to reproduce.

The sibling projects solved this with a compiler-enforced ring and a rule that
a crate exists only when it has real content. That rule matters more here than
the exact number of crates: a directory named after a milestone is not a
boundary.

## Decision

The ring, in the order an edge may point:

```text
frame            integer geometry, pixel frames, scaling
kitty            the graphics-protocol encoder
terminal -> frame, kitty
                 tty session, probes, input, reply parsing
audio            cpal output, ring buffer, playhead
media    -> frame
player   -> frame, kitty, terminal, audio, media
tmplay   -> player
testkit          dev-only fakes
```

- `frame` and `kitty` see no workspace crate. `media` sees `frame` because a
  decoded frame is a `frame::Frame`. `terminal` sees `frame` and `kitty`: a
  measured cell is `frame::CellMetrics` and the probe commands are the kitty
  encoder's. `audio` stays independent. `player` is the only crate that sees
  all of them. `tmplay` sees only `player`. `testkit` is a dev-dependency, never
  a production one.
- Every edge is declared once in `[workspace.dependencies]` and inherited by
  the member. Adding an edge is a `Cargo.toml` diff, which is the moment a
  reviewer should think about it.
- A crate is created when its first real content exists, not when the plan
  names it. `frame`, `kitty`, `terminal`, `player`, `tmplay` and `testkit`
  exist because they are implemented; `media` and `audio` join in the milestone
  that gives them a testable surface.
- There is no `utils` crate until two crates genuinely share a primitive.
  Geometry is in `frame`, not in a bag of helpers.
- A crate that needs something from a crate to its right is a design error,
  not a manifest to edit.

## Rationale

- **Compile-enforced boundaries.** `cargo test -p kitty` cannot touch a
  terminal, and `cargo test -p frame` cannot spawn a decoder, because neither
  has a path to one.
- **The inner loop stays fast.** The protocol encoder and geometry are the
  parts that change most and the parts that do not need ffmpeg, audio devices or
  a PTY.
- **Fakes are honest.** A scheduler can be tested with a fake clock because
  the clock is an interface, not a call to `Instant::now` hidden in a decoder.
- **A visible review event.** The ring is architecture; an unannounced edge is
  the change nobody notices in a large diff.

## Consequences

Positive:

- The encoder is pure and can be fuzzed, property-tested and compared to the
  specification without a terminal.
- Platform code is confined to `terminal`, `audio` and `tmplay`, so the
  geometry and protocol are identical on every host.
- The player's orchestration has a small, named set of collaborators.

Negative:

- Some crates are thin. `kitty` is one coherent responsibility; merging it into
  `player` would make the byte-level rules depend on the terminal lifecycle.
- A type used by two crates must be placed deliberately. That is ADR 002.
- The first milestone creates two crates and no runnable binary. The plan's M1
  and M2 close that gap; the alternative is a binary with a placeholder path,
  which the "a module lands working or not at all" rule forbids.

## Alternatives considered

| Alternative | Why not |
|---|---|
| One crate with modules | Nothing stops the encoder writing to stdout; the tests need a PTY to test a byte string |
| One crate per source file | Roughly thirty crates for a small player; the ring becomes noise |
| A `utils` crate first | A home for types with no owner; geometry belongs to `frame` |
| Create every planned crate now | Empty crates are not boundaries, and their APIs would be guesses rather than tested surfaces |

## Amendment log

- 2026-11-30: M1 landed `terminal` with edges to `frame` (measured cells) and
  `kitty` (probe commands). Neither edge lets `terminal` touch media, audio or
  the player, and the crate is the only home of the tty boundary.
- 2026-11-30: M2 landed `player` (edges to `frame`, `kitty`, `terminal`) and
  `tmplay` (edge to `player`), plus the dev-only `testkit` fake terminal. The
  binary is the only crate that owns argument parsing and exit codes.
- 2026-11-30: M3 landed `media` (edge to `frame`) and file playback in
  `tmplay`. The binary now sees `media`, `player`, `frame`, `kitty` and
  `terminal`; `player` deliberately stays free of `media` so its layout,
  renderer, clock and pacer tests need no FFmpeg. The diagram above is the
  target ring; the orchestration edges move into `player` when M4 adds audio and
  the bounded decode queue.
- 2026-11-30: M4 landed `audio` (no workspace edges) and the audio clock.
  `tmplay` now sees `audio` and `media`; the playback loop, the clock switch
  and the audio feed live there, not in `player`. `player` stays free of both
  crates: its `Clock` and `pacer::decide` are the pure, testable half, and the
  binary is the only place that knows a device or a decoder exists. Moving the
  loop into `player` would add two edges for no new test surface; it is
  deferred until a second front end (a future GUI or a library user) needs the
  loop without the CLI.
- 2026-11-30: M5 added the half-block renderer and the help panel inside
  `player`, and `--protocol`/resize wiring inside `tmplay`. No crate edge
  changed: the half-block renderer writes ANSI text through the same
  `terminal`-independent writer, and the resize uses `media`'s existing
  `set_target` command. `player` still sees no media or audio type.
- 2026-12-13: M10 added the window front end and, with it, the second consumer
  the deferral above waited for. `crates/playback` now sits between the decoders
  and both surfaces (`playback -> frame, player, media, audio`); `player` still
  sees neither `media` nor `audio`. ADR 011 records the ring, the `Sink` port and
  why the two loops stay separate while their rules are shared.
