# ADR 0017 — Explicit protocol requests use independent capability confirmation

- Status: Accepted
- Date: 2026-12-21
- Related: ADR 005 and ADR 016; `terminal/src/capabilities.rs` and `tmplay/src/main.rs`

## Context

Automatic playback gives kitty precedence when a terminal confirms both kitty
and sixel. A single `Protocol` value therefore hides the independent sixel
result and makes an explicit `--protocol sixel` request fail on that terminal.

## Decision

- Keep `Capabilities::protocol` as the automatic-selection result.
- Record `sixel_confirmed` separately from the DA1 and, for ConPTY's fallback
  shape, XTSMGRAPHICS result.
- Use `sixel_confirmed` for an explicit `--protocol sixel` request. Keep the
  existing kitty and half-block request rules unchanged.

## Rationale

Automatic priority and an explicit user request are different decisions. A
single selected protocol cannot represent a terminal that offers both graphics
protocols.

## Consequences

- `auto` still chooses kitty when both are confirmed and half blocks otherwise.
- Explicit sixel works on dual-protocol terminals and still exits 3 when sixel
  is unconfirmed.

## Alternatives considered

- **Add a `Both` protocol variant.** Rejected: it changes the automatic summary
  and does not preserve the existing priority as cleanly as independent flags.
- **Disable kitty confirmation to make sixel detection win.** Rejected: it
  removes a working protocol instead of honoring the explicit request.
