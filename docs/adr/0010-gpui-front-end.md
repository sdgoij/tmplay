# ADR 010 — A window front end beside the terminal player

- Status: Accepted
- Date: 2026-12-12
- Related: ADR 001 (layering), ADR 002 (one home per type), ADR 004 (audio is the master clock)

## Context

tmplay draws into a terminal cell grid. Everything below the render loop is
surface-independent: `media` decodes, `frame` decides geometry, `player` owns the
clock, the status text and the controls. Only the encoder and the render loop
know what a terminal is.

A window is a second surface for the same pipeline. GPUI 0.3 (Apache-2.0,
published from `zed-industries/gpui` on 2026-12-09) draws on Metal, Direct3D 11
and wgpu, runs on the three platforms the workspace supports, and is the
framework Zed and Delta ship.

A spike on branch `gui-spike` proved the pipeline end to end: an
`img(Arc<RenderImage>)` in a GPUI window showed `media`'s frames at the stream's
cadence, with `player`'s `Clock` deciding when a frame is due.

## Decision

A second front end, `crates/gpui_player` (package `gpui-player`), sits beside
`tmplay` at the top of the ring. It sees `media`, `frame` and `player`; nothing
sees it. The package is not named `gpui`: a local package and the dependency
would collide in the resolve graph.

`tmplay` chooses the surface:

- `--gui` draws in a window; `--terminal` draws on the terminal.
- With neither flag the mode follows the process: both stdin and stdout being
  terminals means the terminal player, and anything else opens a window. That is
  what makes a shell association (`"C:\...\tmplay.exe" "%1" --gui`) or an
  editor's "open with" land in the window, and a typed command land in the
  terminal.

The workspace toolchain moves to 1.100.0: GPUI 0.3.0 uses
`std::ops::DropGuard`, which 1.98 still marks unstable and 1.100 has stabilised.

## Consequences

- Every CI job now links GPUI, so the Linux jobs install its X11, Wayland and
  font packages (the set GPUI's own CI uses). That is the cost of a front end
  inside the workspace; an optional feature would hide the cost until the day a
  release is built without it, which is the one build that must have a window.
- Geometry stays integer. The window size is `frame::fit` against a 1280x720
  cap, not a float scale, and `float_arithmetic` stays denied.
- `gpui_platform` compiles no display backend unless its `wayland` and `x11`
  features are named, and with neither it starts headless without saying so: an
  event loop, a tick, and no window. `gpui-player` names both; the features
  resolve to nothing on Windows and macOS, whose platforms are not optional.
  macOS also needs its `font-kit` feature: without it the backend compiles a
  no-op text system and draws no text.
- The window chrome follows GPUI's answer. `window_decorations()` says who draws
  the title bar, and it is client-side on Linux: the player draws its own there
  -- the file's name, a drag region and a close button -- because a compositor is
  under no obligation to decorate a client-side window and WSLg's does not.
  Windows and macOS keep the native title bar, which the same title names.
- The render path is deliberately not shared with the terminal: a cell grid and
  a window want different resampling, and a cell renderer's placement rules mean
  nothing in a window. What is shared is what carries rules — the decoder, the
  clock, the fit, the status text.
- The first version plays one file with no audio, seek, OSD or input. The rest
  is milestone M10 in `docs/plan.md`, not an open question.

## Alternatives considered

- **Make the terminal renderer draw into a texture.** It shares the code and
  none of the meaning: half-block placement and cell geometry do not describe a
  window.
- **Keep GPUI behind an optional feature.** It moves the build cost to whoever
  builds the binary and leaves the default release without a window.
- **`wgpu` directly, with no UI framework.** That is a windowing layer, an input
  layer, an accessibility layer and a layout engine written here, all of which
  GPUI already has.
