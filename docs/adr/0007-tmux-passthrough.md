# ADR 007 — tmux passthrough for the kitty protocol

- Status: Accepted
- Date: 2026-11-30
- Related: ADR 005, ADR 006

## Context

The kitty graphics protocol is written as an APC. A terminal multiplexer parses
the byte stream it receives; a bare APC is consumed or displayed as text rather
than forwarded to the outer terminal. tmux 3.3 added `allow-passthrough`, which
forwards a DCS payload to the outer terminal verbatim, and the kitty protocol
works inside a pane when every APC is wrapped in that DCS.

tmux does not answer the graphics query for the application, and its version is
not in an environment variable. The application must decide whether the outer
terminal can draw, and must not turn a failed guess into escape noise on screen.

## Decision

- A process is in a pane when `$TMUX` is set.
- Every APC run from the encoder is wrapped before it is written:
  `ESC P tmux;` + the run with every `ESC` doubled + `ESC \`. Doubling is what
  keeps an inner `ESC \` from ending the DCS early. The transform is a pure
  function (`kitty::passthrough`), not a parser, so it accepts one APC or a
  whole frame's chunks.
- The probe wraps its graphics queries in the same DCS; the size queries and
  `CSI c` are written normally because tmux handles them. A graphics reply
  before device attributes is still the confirmation.
- If the reply arrives, the playback uses kitty and wraps every frame and
  delete. If it does not, `--protocol auto` uses half blocks and prints one
  warning naming tmux 3.3+ and `set -g allow-passthrough on`.
  `--protocol kitty` still exits 3 rather than writing a protocol the terminal
  did not confirm, and `--protocol halfblock` is silent.
- No `tmux -V` subprocess: an old tmux and a disabled option are observed the
  same way, by the missing reply, and the requirement is named in the warning.

## Rationale

- **The pane is the only thing that can answer for the outer terminal.** Wrapping
  the query is the one way to ask the actual renderer without guessing from
  `$TERM`, which tmux rewrites.
- **A missing reply is a safe verdict.** Half blocks are slower but always
  correct; escape noise is not. The status row names the renderer, so the
  downgrade is visible after the warning is scrolled away.
- **A byte transform is testable.** The wrapper has exact-byte tests and never
  depends on the graphics grammar, which the encoder owns (ADR 006).

## Consequences

Positive:

- kitty graphics work in tmux 3.3+ with passthrough, with no new dependency and
  no subprocess.
- The same code path handles a single APC and a batched frame.
- The failure mode on old tmux, disabled passthrough, or a lost reply is the
  tested half-block renderer plus one named warning.

Negative:

- tmux 3.3+ and `allow-passthrough on` are configuration prerequisites.
- Some tmux builds may not forward the outer terminal's reply to the pane; those
  fall back to half blocks even though the outer terminal speaks kitty.
- The wrapper adds one copy of the frame bytes on the tmux path.
- A pane cannot be distinguished from a `TMUX` variable set by hand; a forced
  `--protocol halfblock` remains the escape hatch.

## Alternatives considered

| Alternative | Why not |
|---|---|
| Spawn `tmux -V` | A subprocess at startup for a string; fails when the binary is not on the pane's PATH |
| Trust `$TERM`/`TERM_PROGRAM` | tmux rewrites them for the pane, and the outer terminal is what draws |
| Guess kitty in a pane | An old tmux or a disabled option turns the screen into escape text |
| No tmux support | The most common place a terminal player is used would be half-block only |
| Native tmux graphics | tmux has no graphics protocol of its own; passthrough is the interface |
