# ADR 002 — One home per type

- Status: Accepted
- Date: 2026-11-30
- Related: ADR 001

## Context

A workspace makes it cheap to define a second `Size`, `Rect` or `Frame` in the
crate that first needs it. The copies compile, and then one of them grows a
rounding rule the other does not have. tmplay has several such temptations:
pixel sizes appear in geometry, protocol placement, terminal probes and the OSD;
time appears in media timestamps, the scheduler and the audio playhead.

## Decision

Every type has exactly one defining crate. Other crates re-export it; they do
not define a second version.

| Type | Home | Notes |
|---|---|---|
| `Size`, `Rect`, `Grid`, `CellMetrics`, `Fit`, `PixelFormat`, `Frame`, `Filter` | `frame` | Integer geometry and pixels |
| `ImageId`, `PlacementId`, `Placement`, `Format`, `Compression`, `Quiet`, `Encoder` | `kitty` | The protocol's vocabulary |
| `MediaInfo`, `TrackInfo`, `Rational`, `Timestamp`, `VideoFrame`, `AudioFormat` | `media` | Container and timebase facts |
| `Playhead`, `AudioRing`, `AudioDevice` | `audio` | Device-facing state |
| `Clock`, `Scheduler`, `Layout`, `PlaybackState`, `InputAction` | `player` | Orchestration policy |

A re-export is allowed and expected: `player::Layout` may expose
`frame::CellMetrics` because a caller needs both. A second definition, even one
that is currently identical, is a bug.

## Rationale

- The rounding rule for a cell fit is tested once, in `frame`, not three times.
- A protocol placement and a terminal probe agree on what a cell is because
  both name `frame::CellMetrics`.
- A clock is replaceable only if there is one clock trait, not one per module.

## Consequences

Positive:

- Changing the fit rule changes every consumer in one commit.
- A reviewer can find the owner of a concept by its crate.

Negative:

- The owning crate sometimes grows an accessor or a conversion it would not
  have needed if each crate had a local copy. That is the cost of one rule.
- A type used only by `player` should not be pushed down into a lower crate
  "for reuse"; premature placement is its own bug.

## Alternatives considered

| Alternative | Why not |
|---|---|
| Define a copy in each crate | Two rounding rules, two tests, and a divergence that compiles |
| Put everything in a `types` crate | That is the beginning of a bag; ownership becomes "wherever it was first needed" |
| Use external crates for `Size`/`Rect` | Adds a dependency for a four-field struct and still leaves `Grid`/`CellMetrics` without a home |
