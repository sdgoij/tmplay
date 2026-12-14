# ADR 013 — Decode directly into the window's byte order

- Status: Accepted
- Date: 2026-12-14
- Related: ADR 002 (one home per type), ADR 010 (window front end), ADR 011 (playback core)

## Context

M10.8 left one item deferred: a reusable texture ring for the window. The
window decoded RGB24 and converted every shown frame to BGRA into a fresh
`RenderImage`. The ring was to be attempted only if a 4K measurement showed the
copy dominated, and the measurement was recorded either way.

The 4K measurement (`docs/perf.md`) says it dominates: at 3840x2160 the RGB24 to
BGRA conversion and its allocations took 17.6 ms of a 32.1 ms decode-to-image
path, and 21.8 ms in isolation. Even at 1920x1080 the conversion was 60 % of the
path.

The ring as originally planned would be a custom element holding its own GPU
texture and updating it in place. GPUI 0.3's public API cannot do that:
`RenderImage` owns an immutable `image::Frame` buffer and assigns its own
`ImageId`; the sprite atlas caches tiles by `(ImageId, frame_index)` and never
re-uploads an occupied key; `Window` exposes `paint_image` (takes a BGRA
`RenderImage`), `paint_surface` (macOS `CVPixelBuffer` only) and `drop_image`;
an `Element::paint` receives no renderer or scene handle; and `unsafe` is denied
workspace-wide. A true texture ring would need an upstream GPUI API or a fork.

## Decision

Remove the per-frame conversion at the decoder instead of cycling textures:

- `frame::PixelFormat` gains `Bgra32`, the byte order GPUI's `RenderImage`
  uploads. `Frame::pixel`, `rotated` and `filled` keep RGBA semantics at the
  boundary, and `Frame::into_data` hands the owned buffer to a surface.
- `media` scales into the byte order the surface asks for.
  `Media::start_format` takes a `PixelFormat` (RGB24, RGBA32 or BGRA32);
  `Media::start` stays RGB24 for the terminal. `Scaler` maps the format to
  FFmpeg's `RGB24`, `RGBA` or `BGRA` and `copy_rows` sizes rows by its bytes
  per pixel.
- `playback::Core`, the window's loop, starts its media in BGRA. The terminal
  keeps its own loop and its RGB24 frames.
- `gpui-player::render_image` takes the frame by value. A BGRA frame's buffer
  becomes the `RenderImage` with no copy; an RGB24 frame (the audio
  visualisation) is converted with a row-chunked loop; an RGBA32 frame is
  swapped.

The audio visualisation stays RGB24 in `player`, shared with the terminal; only
its window conversion is optimised.

## Consequences

- 4K decode-to-image falls from 32.1 ms to 24.6 ms per frame, and 1920x1080
  from 5.5 ms to 3.9 ms. The 4K path holds a 30 fps stream with about 8 ms of
  headroom instead of about 1 ms.
- A window video frame is no longer converted or copied on the CPU: the
  decoder's tightly packed buffer is the image GPUI uploads. A visualisation
  frame still converts, now about 2.5 times faster (`docs/perf.md`).
- The decoder now writes and copies four bytes per pixel for the window instead
  of three, which is why the 4K total falls by 7.5 ms rather than the full
  17.6 ms the conversion cost.
- The channel order is pinned by a media test that compares an RGB24 and a BGRA
  decode of the same fixture pixel for pixel, by `frame` unit cases, and by
  `render_image` cases.
- GPUI still allocates an atlas tile per `RenderImage` and uploads the frame;
  releasing the previous 33 MB buffer costs about 1 ms per 4K frame. A reusable
  texture ring remains possible only with a GPUI texture-update API or a fork.

## Alternatives considered

| Alternative | Why it loses |
|---|---|
| Reusable texture ring through a custom element | GPUI 0.3 has no API to update a texture in place: `paint_image` only inserts a new `(ImageId, frame_index)` tile, and an element cannot reach the renderer |
| Fork GPUI to add a texture-update API | Heavy for a single-copy optimisation and conflicts with the pinned dependency; ADR 010 requires an ADR before any fork and this one is not taken |
| Keep RGB24 and only speed up the conversion loop | Cuts 4K conversion from 21.8 ms to 9.6 ms (best 7.4 ms), but keeps the copy and the second allocation; kept only as the visualisation fallback |
| Decode RGBA and swap channels in the window | Still a per-pixel copy; FFmpeg scales to BGRA directly at the same cost |
| Make `media` always emit BGRA | The terminal's kitty encoder takes RGB24; the byte order belongs to the surface, not the decoder |
| Pause the visualiser in RGB24 and ignore it | Audio-only visualisations at large sizes pay the same copy; the faster converter covers them without changing `player` |
