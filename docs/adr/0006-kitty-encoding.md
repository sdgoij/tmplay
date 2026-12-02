# ADR 006 — The encoder's protocol subset and per-frame strategy

- Status: Accepted
- Date: 2026-11-30
- Related: ADR 005, `crates/kitty`

## Context

The kitty graphics protocol is large: RGB, RGBA, indexed and PNG formats; direct,
file, temporary-file and shared-memory transmission; chunking; zlib;
placements with source rectangles, offsets, z-index and cursor policies; Unicode
placeholders; relative placements; image numbers; deletion modes; animation
frames, composition and terminal-driven playback; usage hints and quotas.

A video player needs a small, hot subset. Every extra key is another thing to get
wrong at 30 frames per second and another thing a partial terminal may reject.

## Decision

v1 encodes:

- **Direct transmission only** (`t=d`, the default). One process, one pipe, no
  shared-memory name to negotiate and no file to delete.
- **RGB24 for video** (`f=24`), with opt-in PNG (`f=100`) through
  `--encode png`. A video frame has no alpha, so RGB saves a quarter of the
  payload over RGBA. PNG is a complete file the terminal decodes itself; it
  encodes faster than zlib level 1 through `fdeflate` and filters interleaved
  RGB below what raw zlib sees, but it needs a terminal that implements
  `f=100`. The default stays RGB24 until the consumer is measured to decode it
  well; see the amendment below.
- **Optional zlib** (`o=z`). `--compress auto` (the default) uses level 1 at or
  below 1 000 000 pixels and sends a larger frame raw; `fast` forces level 1,
  `best` level 9 and `off` sends raw. A compressed PNG also carries
  `S=<uncompressed size>`, as the specification requires.
- **Base64 chunks of at most 4096 bytes**, a multiple of 4 except the last.
  Only the first APC carries the full control data; continuations carry `m` and
  optionally `q`. The support query is exactly the specification's example.
- **One image per frame, replaced by id**:
  `a=T,f=24,s=w,v=h,i=<id>,p=1,c=<cols>,r=<rows>,C=1,z=0,N=1,q=2`.
  `C=1` leaves the cursor at the anchor cell; `N=1` marks the frame transient;
  `q=2` silences the reply. Setup commands use `q=1` so failures are visible.
- **No animation protocol in v1.** A terminal-driven animation stores every
  frame, and a seek would have to renumber or discard frames. One image id
  replaced per frame is bounded by the terminal's quota.
- **Deletion with `d=I`** (uppercase) on every exit path, so the terminal can
  reclaim the image data immediately.
- **tmux passthrough** doubles every `ESC` inside the APC and wraps it in
  `ESC P tmux; … ESC \`; it requires `allow-passthrough on`.
- **No Unicode placeholders, no relative placements, no shared memory** in v1.
  Each is a measured future feature, not a hidden dependency.

If same-id retransmission flickers on a real terminal, the documented fallback
is two image ids with an increasing z-index, or `a=t` followed by `a=p`; M2
measures before either is adopted.

## Rationale

- **The frame path is hot.** Fewer keys mean fewer bytes, fewer branches and
  fewer terminal compatibility edges. The measured budget is in `docs/plan.md`.
- **RGB24 matches the decoder.** `ffmpeg` outputs `rgb24`; an RGBA frame would
  need a conversion and 33% more bytes for an alpha channel that is always 255.
- **One id is the smallest state.** The terminal replaces the image and its
  placement; the player does not track a pool, and the id never leaks into the
  OSD.
- **No animation is a deliberate trade.** Terminal-driven playback would let a
  short loop run without the client, but it is the wrong model for seekable
  video and the terminal's frame quota.
- **A pure encoder is testable.** Every decision here is a byte string checked
  against the specification, not a terminal behaviour observed once.

## Consequences

Positive:

- `crates/kitty` is a complete, small surface with conformance and property
  tests.
- Frame cost is predictable: `w*h*3` bytes, base64, optional deflate, 4096-byte
  chunks.
- The player has one image id to delete, which makes cleanup deterministic.

Negative:

- No alpha for overlays; the status row is outside the image rather than blended
  over it.
- A terminal that only implements parts of the protocol is detected by feature
  queries, not worked around silently.
- PNG is not the default for video. It is a win when the terminal decodes
  `f=100` well, but a terminal without it drops the frame, so it stays opt-in
  until measured end to end.

## Alternatives considered

| Alternative | Why not |
|---|---|
| RGBA for video | 33% more bytes and a conversion for an always-opaque channel |
| PNG frames as the default | A terminal without `f=100` drops every frame; opt-in only until the consumer is measured |
| Shared memory (`t=s`) | A platform-specific name and lifetime protocol for a local optimisation; measure first |
| Animation frames (`a=f`, `a=a`) | Terminal quota and seek renumbering; good for a short loop, not a video |
| Unicode placeholders | Useful inside a host application; the player owns the screen |
| Omit `N=1` | The terminal can evict an old frame first instead of a valuable one |
| Omit `q=2` | Every frame's reply competes with the user's input and fills the reader buffer |

## Amendment — 2026-12-02: PNG is opt-in for playback

The original decision kept PNG out of the playback path on the assumption that
its encode cost dominates at 30 fps. The measurement in
[`docs/perf.md`](../perf.md) inverted that: the `png` crate's `Compression::Fast`
(fdeflate plus adaptive filtering) encodes a 1326x746 frame in about 6.2 ms
versus 16.8 ms for RGB24 + zlib level 1, and its filters cut the wire by 21-23%
on smooth content. The playback path therefore accepts PNG, selected with
`--encode png`, and `--compress` does not apply to it (a PNG is already
deflated, so the renderer never adds `o=z`). The default remains RGB24 because a
terminal that does not implement `f=100` drops the frame, and because the
terminal-side decode cost is out of this project's measurement.
