# Contributing to tmplay

tmplay is a terminal media player for the kitty graphics protocol: it decodes a
file, scales each frame to the terminal's cell grid, and places it with the
protocol's APC commands. It is a Rust workspace whose working agreement follows
the sibling projects `winterm`, `perseus`, `slag` and `goats`.

This is the working agreement: the directions that hold for every change,
whoever makes it. Procedures that have been walked live in `.agents/skills/`;
the history of a decision lives in `docs/adr/`.

## The iron rule

**A passing test is not a passing suite.** The cases that name your change can
pass while one in a crate you never opened fails. Run what CI runs, all of it,
before claiming anything is green.

The `Justfile` is the one place to look for commands. `.github/workflows/ci.yml`
is the truth; if the two disagree, CI wins. A pre-commit hook is a floor, not a
substitute.

## Change workflow

1. Make one focused change.
2. Add or update a test that fails without it. Prove it: revert the change (or
   mutate it), watch the new test fail, restore it. A test that passes on the
   old code proves nothing.
3. Refresh editor diagnostics project-wide. A diagnostic is a failure like a
   compiler warning.
4. Run the whole gate.
5. Commit green, tested changes without asking.
6. Stop and ask only when a decision, a spec ambiguity, or a missing environment
   genuinely blocks progress.

Do not claim a gate passed unless the command was run and its result was
observed. A gate that cannot be run is reported by name, never turned into a
silent pass.

Once every requirement is met and the gate is green, committing is the next
step, including changes to the public surface or the architecture. Code, its
tests, and the documentation that describes them are one commit.

## Verification gates

```sh
just gate       # fmt, clippy, deny, test, doc — the whole contract
just fast       # fmt, clippy, test — the inner loop, not the gate
just workflows  # actionlint over .github/workflows (needs actionlint)
just test-crate kitty
just test-long  # release mode, the ignored cases included
```

- `just fmt` — `cargo fmt --all --check` and `git --no-pager diff --check`. This
  is the whole gate for a docs-only change.
- `just clippy` — `cargo clippy --workspace --all-targets -- -D warnings`.
- `just deny` — licences, advisories, yanked crates, sources. Needs
  `cargo install cargo-deny --locked`; Cargo does not ship it. If the tool is
  missing the pre-commit hook skips it with a warning, and CI still runs it.
- `just test` — the workspace suite.
- `just doc` — doc tests. There are none yet; the recipe exists so the first
  example that stops compiling fails the gate.
- `just workflows` — `actionlint` over `.github/workflows`. A file GitHub cannot
  parse fails a run with no jobs at all, so CI never reports the mistake; the
  hook runs this too when the tool is installed. Needs
  `go install github.com/rhysd/actionlint/cmd/actionlint@latest`.
- `just test-long` — the slow `#[ignore]`d cases in release mode. Not in
  `gate`: the benchmarks, the measurements and the larger fixtures belong to a
  job of their own, which CI runs as `Full tests`.
- `just test-device` — the real audio output device, behind the `device-tests`
  feature. Needs a desktop with a device; never part of `gate` or `test-long`.

Enable the pre-commit hook once per clone:

```sh
just hooks
```

It runs formatting and lints, and `cargo-deny` when installed. Set
`TMPLAY_PRECOMMIT_TESTS=1` to add the suite.

## Test layers

Coverage is a review property, not a percentage. A layer is required when it can
catch a failure the layer below cannot; do not add an end-to-end case for a pure
rule, and do not leave a protocol command without a conformance case.

| Layer | Home | Required for |
|---|---|---|
| Unit | `#[cfg(test)]` in the module that owns the rule | geometry, chunking, scaling, clocks, state machines, every error path |
| Conformance | `crates/<crate>/tests/conformance/` | every APC command against the kitty specification, every reply parser against `CSI`/APC grammar, every container/timebase mapping |
| Property | `proptest` in the owning crate | chunk reassembly, scaling geometry, fit invariants, terminal reply parsing |
| Integration | `crates/media/tests/` | a real container through the linked decoder; committed fixtures |
| End-to-end | `crates/<crate>/tests/` under a PTY | the terminal probe, `tmplay --demo`, and playing and pausing the media fixture; seek and audio cases from M4 |
| Long-running | `#[ignore]` in the owning module | large fixtures, benchmarks, measurements |
| Host-gated | `#![cfg(unix)]` or a crate feature | a real pty, a real audio device |
| Fuzz | `fuzz/fuzz_targets/` | terminal reply parsing, container metadata and timebase mapping, any byte slice from outside the process |

A conformance expectation comes from the specification, never from running this
implementation. The kitty protocol's examples are the oracle for the encoder;
the `CSI` grammar and the container's stream timebase are the oracle for the
parsers.

## Test rules

- **Every bug fix gets a regression test** that fails before the fix.
- **Every new error path gets a test** asserting the error, not just `is_err()`.
- **Every protocol command gets a case** naming its control keys and payload.
- **A case the host cannot support is compiled out, not ignored.** `ignore` is
  for slow or expensive cases that still run anywhere; `--include-ignored`
  would otherwise execute a Unix pty on ConPTY or open an audio device on a
  headless runner. Use `#![cfg(unix)]` or a crate feature, and give the feature
  its own recipe (`just test-device`).
- **No sleeps, no network, no shared state.** Each test owns its fixtures.
- **No retries to hide flakiness.** A flaky test is a failure to fix.
- **No vacuous tests.** Prove the test fails without the change.
- **No golden re-baseline to make a failure green.** Expected bytes come from
  the specification or a hand-computed example. A deliberate re-baseline is
  explained in the commit.
- **Every child process gets a timeout.** The PTY harness and a spawned test
  binary are bounded; a hang is a failure, not a reason to wait longer.
- **A decoder result is checked.** No `let _ =` on a packet, a frame or a
  seek. A new decode error path gets a case that names the error.
- **Fixtures live next to the test** under `crates/<crate>/fixtures/<case>/`,
  with the expected artefact beside them. Media fixtures are generated once
  from a synthetic source, never downloaded, and pinned by hash; the test does
  not run a media binary. Do not commit a fixture whose bytes came from an
  untracked local file.
- **`testkit` owns fakes.** The fake terminal and PTY harness live there; it is
  a dev-dependency only, and production crates never depend on it.
- **No `TODO` reaches `main`.** No `todo!()`, `unimplemented!()`, or placeholder
  success. A deferred feature is not exposed.

## Project invariants

These are not style preferences. A change that breaks one is wrong even if its
tests pass.

### Protocol

- **The specification is the oracle.** The kitty graphics protocol at
  <https://sw.kovidgoyal.net/kitty/graphics-protocol/> decides what a key means.
  A deliberate divergence is an ADR naming the terminal that needs it.
- **The encoder is pure and total.** `kitty` builds bytes; it does not write,
  read, sleep, or spawn. `kitty` returns an error rather than panicking on a
  short payload, an id of zero, a non-PNG `f=100` payload, or an absurd size.
- **Base64 chunks are at most 4096 bytes and a multiple of 4 except the last.**
  Only the first chunk of a transmission carries the control keys; continuations
  carry `m` and optionally `q`. The support query is exactly the specification's
  example.
- **Image and placement ids are non-zero.** Id zero means "no id" and must not
  be allocated.
- **Deletion is part of the protocol, not cleanup advice.** Every image the
  player creates is deleted on every exit path, including a panic.
- **No untrusted bytes reach the terminal as control data.** File names,
  metadata and error text are sanitised before they go into an OSD row, a title
  or an error message; they are never concatenated into an APC or an escape
  sequence.

### Timing and geometry

- **Geometry is integer.** `frame::fit`, `fit_cells` and the placement
  rectangle are computed with cross-multiplication and explicit rounding. No
  float decides where a pixel goes.
- **Timestamps are rational.** The media layer keeps `num/den` timebases and
  integer microseconds; it never converts to `f64` to compare two timestamps.
- **The clock is monotonic.** Pause, seek and resize reset a base; they do not
  read a wall clock. Video scheduling is tested with a fake clock.
- **Audio is the master clock when audio is playing.** Video follows it and
  drops late frames; audio is never stretched or cut to match video. See
  [ADR 004](docs/adr/0004-audio-master-clock.md).
- `float_arithmetic` is denied workspace-wide. `crates/audio` is the one
  exception: the allow is confined to the two modules that own decoded f32
  samples — `spectrum.rs` (the analysis) and `output.rs` (the device gain) —
  and each comments the samples it owns. See
  [ADR 008](docs/adr/0008-audio-visualisation.md).

### Terminal lifecycle

- **The player owns the screen it borrows.** Raw mode is disabled, the
  alternate screen is left, the cursor is shown and images are deleted by an
  RAII guard; a panic hook performs the same sequence best-effort before the
  default hook prints.
- **The terminal may be a pipe.** `tmplay` checks that stdin and stdout are
  terminals before it enters the alternate screen, and reports a usage error
  rather than emitting APC bytes into a log.
- **A resize is a new geometry, not a stretch.** The image is deleted, the
  screen is reset, the decoder restarts at the current timestamp, and the
  first frame after the resize is scheduled against the same clock. The reset
  is what stops a status row from surviving at its old address.
- **Platform code is confined.** `cfg(windows)` and `cfg(unix)` belong to the
  terminal, audio and binary crates. The encoder, geometry, media and player
  logic are platform-independent.

### Workspace

- **The dependency ring is the architecture** (ADR 001):
  `frame` and `kitty` see nothing; `media` sees `frame`; `terminal` sees `frame`
  for its measured geometry and `kitty` for its probe commands; `audio` stays
  independent; `player` sees all of them; `tmplay` is the binary. An edge that
  points the wrong way is a design error, not a `Cargo.toml` edit.
- **One home per type** (ADR 002). `Size`, `Rect`, `Grid`, `CellMetrics` and
  the pixel frame live in `frame`; a second copy is a bug even when both
  compile.
- **A crate is created when its first real content exists.** A directory named
  after a milestone is not a boundary. See [ADR 001](docs/adr/0001-workspace-layering.md).
- **`unsafe` is denied workspace-wide.** The linked FFmpeg lives behind the
  safe `ffmpeg-next` API and is the only unsafe boundary; a direct
  `ffmpeg::ffi` call needs an ADR, a module-level allow and a `SAFETY:` note
  per call. `rustix`/`crossterm` are preferred over hand-written ioctls.
- **There is no sidecar media binary.** tmplay never spawns `ffmpeg` or
  `ffprobe`; decoding is in-process (ADR 003). A fixture may be generated once
  from a synthetic source, but no test and no runtime path looks for a media
  executable.
- **No new dependency without a reason in the commit.** Prefer what the
  workspace already has.
- **No decorative comments.** No banners, box-drawing separators, or section
  headings whose only job is visual grouping. Comments explain why: a constant's
  origin, a non-obvious constraint, a trade-off. A comment that restates the
  next line is deleted.
- **No `let _ =` on I/O.** A deliberately ignored result names why in a
  comment; formatting into a `String` is the one infallible exception.

### Repository

- **Tracked text is LF in the index and in the working tree.** `.gitattributes`
  pins it; `just lf` puts the working tree back after an editor rewrites it.
- **Stage explicit paths.** `git add -A` has swept a scratch file into a commit
  before; the message file is `.commit-msg-tmp` and it is ignored.
- **Keep the tree clean after committing.** Never commit `target/`, `dist/`, a
  local `.db`, or a downloaded media fixture.

## Commit rules

`<type>(<scope>): <imperative subject>`, no trailing period, and a body that
explains what changed and why. Use `.agents/skills/git-commit-messages` when
writing one.

- Code, tests and the documentation that describes them are **one** commit.
- A commit that is only documentation is fine when documentation is the
  deliverable (an ADR, a measurement record, a skill).
- A dependency addition explains its licence and its alternative in the body.

## Where things live

| Path | Holds |
|---|---|
| `docs/plan.md` | The implementation plan, milestones and acceptance criteria |
| `docs/adr/` | Decisions that constrain future code |
| `.agents/skills/` | Proven procedures, one area per skill |
| `xtask/` | Build automation behind `cargo xtask`: the pinned static FFmpeg (`ffmpeg-source.pin`, `ffmpeg build|pack|publish|fetch`) with its vendored dav1d (`dav1d-source.pin`), `static`, `release`, `workflows` and `doctor`. Building the prefix needs a C toolchain plus `python3`, `meson`, `ninja` and `pkg-config` (and `nasm` for x86_64); `cargo xtask doctor` names what the host is missing. `.cargo/config.toml` aliases the command and names the prefix |
| `packaging/` | Release notices and Linux AppImage files: FFmpeg terms and relinking statement (`NOTICE.md`), pure-Rust crate notices (`NOTICE-pure.md`), and `linux/` (`AppRun`, `tmplay.desktop`) |
| `crates/frame` | Integer geometry, pixel frames, scaling |
| `crates/icon` | The drawn app icon (RGBA pixels and the Windows ICO encoder), shared by the window and the Windows build script |
| `crates/kitty` | The graphics-protocol encoder |
| `crates/sixel` | The sixel encoder (ADR 0016) |
| `crates/terminal` | TTY session, capability and size probes, reply and input parsers; the `probe` binary |
| `crates/media` | In-process FFmpeg probe and demux/decode thread: video to RGB24, audio resampled to f32 stereo 48 kHz, timebase, rotation, committed fixtures; either stream may be absent |
| `crates/io` | Media locations, byte-stream sources, paged HTTP cache, playlist/HLS parsing and transport telemetry (ADR 018) |
| `crates/audio` | cpal output at f32 stereo 48 kHz, lock-free ring, playhead clock, mute, the FFT band and wave analysis for visualisations |
| `crates/player` | Layout, kitty, sixel and half-block renderers, status row, pacing, monotonic clock, help panel, demo pattern, retro audio visualisations |
| `crates/playback` | The surface-independent half: actions and their rules, the queue and playlist readers, the master clock, the audio feed and the `Sink` port, and one open item's core (ADR 011) |
| `crates/gpui_player` | The GPUI window front end (ADR 010) |
| `crates/tmplay` | The `tmplay` binary: video and audio-only playback, `--protocol`, help, `--demo`, `--probe`, CLI and exit codes |
| `crates/testkit` | The fake terminal (kitty, or sizes only for the fallback) and PTY harness (dev only) |

The plan is not a promise that every crate stays separate: merging two is a
decision for the milestone that gives them content, and it is recorded in the
ADR that changes the ring.

## Definition of done

A change is done when:

- the rule it implements has a test that fails without it, and that failure was
  watched;
- every new error path asserts the error, and every new protocol command has a
  conformance case whose expectation came from the specification;
- the type lives in its ring crate, and no state crossed a layer it should not;
- the ADR, the `docs/plan.md` milestone and the `README.md` status are updated in
  the same commit when a user-visible capability or a boundary moved;
- `just gate` was run and passed, with `just test-long` when an `#[ignore]`d case
  was touched;
- the tree is clean, LF-only, with no build output.

## Review checklist

- Is there a test that fails without this change, and did I watch it fail?
- Does the expected value come from the specification or a hand computation,
  rather than from this implementation's output?
- Did a new `unwrap`, `expect`, `unsafe`, `f64` or `cfg(windows)` appear, and is
  it in the crate allowed to own it?
- Does every exit path restore the terminal and delete the images?
- Is a new dependency's licence allowed by `deny.toml`, and is it in the
  workspace root rather than in a member?
- Does the commit body say why, not only what?
