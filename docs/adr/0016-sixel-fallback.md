# ADR 0016 — Sixel as the middle fallback, behind its own pure encoder

- Status: Accepted (Phase 2 landed 2026-12-19; Phase 3 docs and measurement remain)
- Date: 2026-12-19
- Related: ADR 001 (workspace layering), ADR 005 (detection and fallback order),
  ADR 007 (tmux passthrough), ADR 008 (visualisations)

## Context

`--protocol auto` today chooses kitty when the probe confirms it and half
blocks otherwise. ADR 005 reserved the slot between them for sixel: "better for
photos, half-block is more portable" (plan, open questions). Half blocks are
the portability floor but quantise to two pixels per cell and cost one SGR run
per changed cell; sixel is a pixel bitmap, so a sixel-capable terminal gets a
sharper picture than half blocks without needing the kitty protocol.

Sixel is not a kitty feature. It is a DEC DCS (`ESC P q … ESC \`) of
6-pixel-high bands: each character encodes one vertical column of six pixels
(`?` = 0 through `~` = 63), colour comes from palette registers selected with
`#n` and defined with `#Pc;2;R;G;B` on a 0–100 scale, `$` starts the next
colour pass over the same band and `-` starts the next band. There is no
compression, no chunking rule, no image id, and no delete command: the
terminal draws at the cursor and the next frame overwrites it. The oracle is
the DEC VT330/VT340 Graphics Programming manual (EK-VT3XX-GP-002), not the
kitty specification.

Detection is the hard part. The kitty probe works because the protocol has a
query action. Sixel has no query; the DEC signal is primary device attributes
parameter `4` ("Sixel graphics", xterm ctlseqs), which `terminal::reply`
currently discards by storing the raw `CSI ? … c` bytes. Modern terminals
(WezTerm, Ghostty, Konsole, iTerm2, xterm) may implement sixel without
advertising `4`, so the detection method must be settled by measurement, not
by assumption.

## Decision

- **A new pure crate, `crates/sixel`, mirroring `crates/kitty`.** It sees
  nothing, builds DCS bytes from an RGB24 `frame::Frame`, and returns an
  error instead of panicking on a short payload or a zero size. `terminal`
  does not depend on it (detection is a DA1 parse, not an encode); `player`
  depends on it. This is the ADR 001 ring with one more leaf, and it keeps
  the encoder testable without a tty.
- **Encoder subset v1.** One DCS per frame, bare `ESC P q` with no header
  parameters (the aspect comes from the layout, not from `Pa`). Height is
  rounded to a multiple of 6 (see layout below); the last band's missing
  rows are off-pixels. Colours are quantised with the existing
  `terminal::color::index256` (xterm cube plus grey ramp) into at most 256
  registers, and every used register is redefined at the start of every
  frame as `#n;2;R;G;B` with channels scaled `round(v * 100 / 255)` in
  integer arithmetic — never above 100. Encoding is band → colour pass →
  column runs: `#n` then one 6-bit character per column, `?` where the
  colour is absent, RLE `!count<char>` for runs of four or more, `$`
  between colour passes, `-` between bands. No diffing across frames in v1;
  every frame is drawn in full.
- **Detection by DA1 first.** Parse the `CSI ? … c` parameter list in
  `capabilities::from_replies` and set `Protocol::Sixel` when `4` is
  present and kitty was not confirmed. Precedence is kitty, then sixel,
  then none. If Phase 0 shows `4` misses terminals that draw sixel, add the
  xterm XTSMGRAPHICS query `CSI ? 2;1;0 S` (item 2, action 1) *before* the
  `CSI c` full stop — the probe loop breaks on DA1, so it cannot go after
  it — with a new `Reply` variant. No `$TERM` guessing, per ADR 005.
- **`--protocol auto|kitty|sixel|halfblock`.** `sixel` forced is exit 3
  when unconfirmed, exactly like `kitty`. `Kind::Sixel` joins
  `choose_protocol`, `compute_layout` and `open_surface` in `tmplay`.
  `--color`, `--compress` and `--encode` are ignored by the sixel path
  (the palette is RGB regardless of SGR depth; there is no compression or
  PNG form), as they already are by half blocks. `--probe` names the
  protocol through the existing summary.
- **Renderer: `player::sixel::SixelRenderer<W>`, a `Surface` like
  `HalfBlockRenderer`.** It moves the cursor to `layout.origin`, encodes
  through `sixel`, and writes once per frame through the writer thread that
  owns stdout directly, starting as half blocks do; only if measurement
  shows encoding dominates, switch to the `ThreadedSurface::with_output`
  drain pattern kitty uses. `status`, `clear` (blank the image cells),
  `reset` (`CLEAR_SCREEN`), `overlay` and `panel` reuse the helpers in
  `renderer.rs`; `Drop` clears best-effort. Inside tmux the DCS is wrapped
  with the existing `kitty::passthrough` byte transform (it doubles every
  `ESC` and never parses the run, so it applies to any DCS); ADR 007's
  rule — a missing reply falls back, never escape noise — is unchanged.
- **Layout: `sixel::layout` in `player`.** `Layout::compute` with the
  measured cell metrics, then the pixel height rounded to a multiple of 6,
  rounding *down* if rounding up would exceed the fitted height, so the
  picture never grows past its cell rectangle into the status row. The
  width is unchanged. `max_pixels` may be exceeded by less than one band;
  that is accepted and noted, not re-capped.

## Phases

- **Phase 0 — spike, no production code.** Verify on xterm, Konsole,
  WezTerm, Ghostty and iTerm2: DA1 `4` presence, the XTSMGRAPHICS reply,
  bare `ESC P q` plus a 0–100 palette rendering at cell aspect, and a
  sixel DCS inside tmux passthrough. Record the results in this ADR's
  amendment log; the detection decision above is confirmed or amended
  there.
- **Phase 1 — `crates/sixel`.** Encoder plus conformance tests
  (`crates/sixel/tests/conformance/`) whose expected bytes come from the
  DEC manual / the published "HI" example, plus a test-only reference
  decoder asserting pixel round-trip under proptest.
- **Phase 2 — detection and renderer.** `Protocol::Sixel`, DA1 parsing,
  `player::sixel`, `tmplay` wiring, and a PTY case with
  `FakeTerminal::spawn_sixel` (DA1 with `4`, no kitty reply).
- **Phase 3 — docs and measurement.** README status, ADR 005 amendment,
  `docs/perf.md` encode/bytes measurement at 800×480. Status flips to
  Accepted only when Phase 2 lands.

## Consequences

Positive:

- Sixel-capable terminals get a true pixel picture instead of two-pixels-
  per-cell half blocks, with no media or playback change: the `Surface`
  seam is the whole integration.
- The encoder is pure and total, so its conformance cases run in
  `just gate` without a terminal, a device or FFmpeg.

Negative:

- Sixel terminals vary in maximum graphics size, palette count and decode
  speed; a frame that is cheap to encode can still be slow to draw. The
  pacer drops frames, but a systematically slow terminal will look worse
  than half blocks, which is why `auto` keeps half blocks as the floor and
  why `--protocol sixel` stays explicit.
- Every frame redefines its palette and redraws in full, so bytes per frame
  are higher than a diffing renderer would send. Measured in Phase 3; a
  band-diff is the first optimisation if the budget is missed.
- DECSDM (mode 80) scrolling behaviour is not used; positioning is by
  explicit cursor moves, as with half blocks, and the alternate screen
  bounds the damage if a terminal scrolls a sixel band.

## Alternatives considered

| Alternative | Why not |
|---|---|
| A `icy_sixel` dependency | New dependency for a few hundred lines of encoder, with an opaque quantiser. The CONTRIBUTING bar is a reason in the commit; the hand-rolled encoder is the one with conformance tests against the manual. Revisit only if the hand-rolled encoder proves incomplete. |
| Put the encoder in `player` | The kitty skill's rule applies: an encoder that can touch a terminal is untestable in isolation. `player` is the first crate that composes; the encoder stays a leaf. |
| Put sixel in `kitty` | Different grammar, different oracle, different crate name. A second protocol does not belong in a crate named for the first. |
| Detect by `$TERM`/`TERM_PROGRAM` | ADR 005 already rejected name tables: tmux rewrites them and new terminals appear. |
| Send `ESC P q` with aspect/background parameters | The DEC defaults are what the published examples use; parameters add surface to get wrong before any terminal has been measured. Phase 0 decides. |
| Adaptive median-cut quantisation | `index256` is already tested and shared with half blocks. Adaptive palettes help photos but cost a per-frame histogram and a second quantiser to maintain; revisit after Phase 3 measurement. |

## Amendment log

- 2026-12-19: Phase 2 landed detection and the renderer. DA1 is now parsed
  into its parameter list in `terminal::reply`, and `capabilities` sets
  `Protocol::Sixel` when parameter `4` is present and kitty was not confirmed
  (kitty still wins). `player::sixel::SixelRenderer` is a `Surface` like
  half blocks, writing one DCS per frame through the writer thread that owns
  stdout, wrapped in tmux passthrough when inside tmux; its layout rounds
  the pixel height to a multiple of 6 without exceeding the fitted height.
  `tmplay` gained `Kind::Sixel` and `--protocol sixel` (exit 3 when
  unconfirmed), and `FakeTerminal::spawn_sixel` drives a PTY case. The
  XTSMGRAPHICS query was not needed: detection rests on DA1 `4` alone.
- 2026-12-19: ConPTY answers DA1 with `?61;4c` whether or not the attached
  client renders sixel. Behind VSCodium's terminal with GPU acceleration off,
  which loads no image addon, that selected sixel and the client dropped the
  DCS, leaving a black picture. The probe now sends `CSI ? 1 ; 1 ; 0 S`
  (XTSMGRAPHICS colour registers) before `CSI c`, parses `CSI ? … S` replies
  into `Reply::GraphicsAttributes`, and requires a successful answer when DA1
  is exactly `[61, 4]`; other DA1 parameter lists keep the `4`-alone rule so
  terminals that do not answer XTSMGRAPHICS (WezTerm) still get sixel. xterm
  replies `?1;0;1024S`, the xterm.js image addon `?1;0;4096S`, and ConPTY
  does not answer; verified live in VSCodium with acceleration on and off.
- 2026-12-19: Phase 1 landed the pure `crates/sixel` encoder. To keep it a
  leaf that sees only `frame`, the 256- and 16-colour palette functions moved
  from `terminal::color` into `frame` (`index256`, `index16`, plus the reverse
  lookup `palette_rgb`), and `terminal::color` re-exports them so the
  half-block path is unchanged. The encoder redefines every register from the
  canonical `palette_rgb` colour on a 0–100 scale, as scoped.
- 2026-12-19: Two changes supersede the v1 encoder decisions above after live
  testing in Windows Terminal 1.25. First, the DCS is no longer bare: it now
  emits the raster attributes command `"1;1;width;height` immediately after
  `ESC P q`. Windows Terminal's parser defaults to the VT340's 2:1 pixel
  aspect, so without raster attributes every sixel band drew 12 device pixels
  tall, the picture overflowed the viewport and scrolled the text buffer each
  frame; declaring square pixels and the extent fixed both the scrolling and
  the crop in Windows Terminal (verified there and in xterm). Second, the
  fixed xterm-256 `index256` quantiser is replaced by the previously deferred
  adaptive palette: a 32³ 5-bit per-channel histogram, median cut into at most
  256 regions, and one register per region defined from the rounded average of
  the pixels assigned to it on the 0–100 scale. Its 6 levels per channel gave
  visibly banded colour, and the old encoder scanned all 256 registers for
  every band (about 215 ms/frame on 1080p video at 924×516); the new encoder
  is a single histogram, assign and mask pass and takes about 1.2 ms per frame
  at 800×480 in the benchmark and about 4.7 ms/frame encode on live 1080p in
  Windows Terminal. `index256`/`palette_rgb` remain in `frame` for half
  blocks. The conformance tests now check the raster header, hand-computed
  median-cut cases, exact per-register averages, and small-frame bins mapping
  one-to-one to registers under proptest.
