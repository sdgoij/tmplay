# ADR 005 — Detect the graphics protocol by query, and fall back in a fixed order

- Status: Accepted
- Date: 2026-11-30
- Related: ADR 006

## Context

`$TERM` does not identify a graphics implementation. kitty, WezTerm, Ghostty,
Konsole and a patched `st` can all present as `xterm-256color`; tmux sits
between the program and the terminal; an SSH session can change what is
reachable without changing the name. A name table would be wrong on the first
new terminal and wrong inside tmux.

The kitty protocol defines a detection procedure: a query action followed by a
primary device-attributes request. A graphics reply before the device-attributes
reply means the protocol is present; a device-attributes reply without one means
it is absent. Feature queries answer which parts are implemented.

## Decision

- Detection is the specification's query procedure, with a bounded timeout
  (150 ms) while entering raw mode.
- The probe also sends `CSI 14 t`, `CSI 16 t`, `CSI 18 t` and `CSI c`, and
  classifies every reply from the same input buffer the user's keys will use.
- The protocol is available only when the graphics reply arrives before the
  device-attributes reply. A timeout is "unknown", not "yes".
- `--protocol auto` (the default) orders the renderers:
  1. kitty graphics, if `e=T` and `C=1` are confirmed;
  2. sixel, when implemented;
  3. half-block truecolor, which needs no graphics protocol.
  Degrading prints one line to stderr before the alternate screen is entered.
- `--protocol kitty` and `--protocol sixel` never degrade. An unsupported
  terminal is exit 3 with a hint.
- `--probe` prints the raw answers, the chosen protocol, the source of the cell
  metrics and the computed layout, and exits without drawing.
- tmux is not a protocol detector: `$TMUX` selects the passthrough wrapper, and
  tmux older than 3.3 or `allow-passthrough` being off produces a named warning
  and the fallback.

## Rationale

- **Queries survive renaming, wrappers and SSH.** The terminal answers for
  itself; the program does not guess.
- **Feature queries are the difference between "OK" and "OK for what I need".**
  A terminal can accept `a=q` and still not support the no-cursor-move policy or
  animation.
- **A timeout is not consent.** Treating silence as support produces garbage
  escape sequences in a terminal that ignored them.
- **A visible fallback is honest.** A silent half-block downgrade would make a
  user think the graphics path is broken.

## Consequences

Positive:

- One probe path, tested with a fake terminal that answers byte-for-byte.
- The same binary plays something useful in every terminal, with the best
  available renderer.
- `--probe` is a support artifact: a user can paste its output into a bug
  report.

Negative:

- The probe costs up to 150 ms at startup and must not consume the user's first
  keystroke; the reader buffers it.
- The terminal can lie or answer partially; the feature queries are the
  mitigation, and `--probe` exposes the raw answers.
- Half-block is much more expensive in bytes per cell than the graphics path;
  it is a fallback, not the default when the protocol works.
- **Windows ConPTY is not a direct pty.** It is the child's terminal, it
  consumes the APC probe, and it does not implement the kitty graphics
  protocol. The probe answers `none` and Windows uses the half-block path; a
  native Windows terminal that speaks the protocol would need a different host
  path. The PTY end-to-end probe is therefore a Unix case.

## Alternatives considered

| Alternative | Why not |
|---|---|
| `$TERM`/`$TERM_PROGRAM` name table | Wrong for tmux, SSH and new terminals; impossible to keep current |
| Assume kitty and fail otherwise | A user in Windows Terminal gets escape noise instead of video |
| Always use half-block | Discards the protocol the project exists to use |
| Probe only once and cache globally | A terminal can change between tabs and multiplexers; the cost is small |

## Amendment log

- 2026-11-30: M5 implemented the half-block renderer and
  `--protocol auto|kitty|halfblock`. `auto` chooses kitty only when the probe
  confirmed it, otherwise half blocks; `kitty` is exit 3 when it was not
  confirmed (never a silent downgrade); `halfblock` forces the fallback
  anywhere. The fallback's target is `columns × (rows * 2)` pixels, decoded
  directly by `swscale`, so there is no second rescale in the client. The PTY
  suite drives the decision with `FakeTerminal::spawn_plain`, which answers the
  size queries and DA1 but no graphics query — the ConPTY-shaped case on Unix.
- 2026-12-19 (M12, ADR 0016): sixel landed, filling the middle step of the
  `auto` order. `Reply::DeviceAttributes` now parses DA1 parameters, and
  `Capabilities::from_replies` sets `Protocol::Sixel` when parameter `4` is
  present and kitty was not confirmed, so kitty keeps precedence when both
  are offered; no XTSMGRAPHICS query was needed. The `sixel` crate encodes
  one `ESC P q` DCS per RGB24 frame (palette redefined every frame from
  `frame::palette_rgb`, 6-pixel bands, `$` between colour passes, `-`
  between bands, RLE for runs of four or more), and `player::sixel::SixelRenderer`
  writes it through the stdout-owning writer thread, with tmux passthrough
  via `kitty::passthrough_into`; pixel height rounds down to a multiple of
  six. `--protocol auto|kitty|sixel|halfblock`: `sixel` never degrades and is
  exit 3 when unconfirmed, and the status row reports `sixel`/`rgb`. The
  ConPTY harness (`crates/testkit`) covers the forced and auto cases on
  Windows, where ConPTY itself confirms neither protocol.
- 2026-12-18: half blocks no longer assume 24-bit SGR. A terminal that ignores
  `38;2`/`48;2` drew the blocks in its default colours (white on black), so
  `terminal::color::Depth` selects truecolor when the environment advertises it
  (`COLORTERM`, `TERM_PROGRAM`, `WT_SESSION`, `VTE_VERSION`, kitty/wezterm/
  alacritty/foot `TERM` names), 256 colours on a `*256color` terminal, and 16
  colours otherwise. `--color auto|truecolor|256|16` overrides it; the kitty
  payload always carries truecolor and ignores the setting. `--probe` prints the
  detected depth.
- 2026-12-19: the probe also sends `CSI ? 1 ; 1 ; 0 S` (XTSMGRAPHICS) before
  `CSI c`, and a successful `CSI ? … S` reply confirms sixel when DA1 is
  ConPTY's `?61;4c` fallback; see ADR 0016's amendment for the black picture
  that forced the query. ConPTY's DA1 is not treated as a client answer, so
  `the_probe_reads_conptys_answers` still sees `protocol: none` there.
