# Performance record

One section per measurement session. The benchmark is a wall-clock loop in
`crates/kitty/tests/benchmark.rs`. It is `#[ignore]`d, so the gate never runs
it:

```sh
cargo test -p kitty --release --test benchmark -- --ignored --nocapture
```

A result here is evidence, not a test assertion. The budgets it is compared
against are in [`plan.md`](plan.md#performance-budgets).

## 2026-12-01 — kitty encoder, 800x480 RGB24

Host: AMD Ryzen 9 7950X (16 cores), Windows 11 Home, rustc 1.98.0, release
profile. This is not the four-core reference laptop the budget table names, so
these figures are an upper bound on available headroom, not a like-for-like
comparison.

Payload: 800x480 RGB24 (1 152 000 raw bytes), 80x24 cells at 10x20 px. Fifty
frames per configuration after one warm-up frame. Pixels come from an LCG, so
they are incompressible — the worst case for zlib and for the base64 step.

| Compression | Per frame | Bytes per frame | Budget |
|---|---|---|---|
| none (RGB24 + base64) | 0.97 ms | 1 540 922 | < 4 ms |
| zlib level 1 | 5.3 ms | 1 542 391 | < 8 ms |

Two consecutive runs: 965 µs and 974 µs without zlib, 5 285 µs and 5 518 µs
with it (under 5% spread). Both budgets are met with room to spare.

zlib cannot shrink random pixels; it adds 1 469 bytes of framing. Whether zlib
pays for itself depends on the picture, so the default (`--compress fast`) is a
timing trade, not a bandwidth guarantee. The incompressible case is the
conservative one for CPU.

## 2026-12-01 — pipeline at 800x480 from a 1080p30 file

The harness is `crates/tmplay/tests/measure.rs`, also `#[ignore]`d:

```sh
# one configuration per process, so the peak RSS belongs to one playback
cargo test -p tmplay --release --test measure -- --ignored --nocapture \
  --exact measure_a_1080p30_file_at_800x480_with_zlib
```

Fixture: the committed `crates/media/fixtures/testsrc/1080p30.mp4`, 1920x1080,
30 fps, 150 frames of H.264. The harness opens it through `Media`, starts the
decode thread at 800x480, times open plus the first decoded-and-scaled frame as
*startup*, then decodes, scales and base64-encodes the remaining 149 frames.

Windows, AMD Ryzen 9 7950X, pinned FFmpeg 9.1, release:

| Compression | Startup | Per frame | Throughput | Bytes/frame |
|---|---|---|---|---|
| none | 18–19 ms | 4.9 ms | 205 fps | 1 540 922 |
| zlib level 1 | 16–18 ms | 4.7–4.9 ms | 203–211 fps | 147 532 |

WSL on the same CPU, Fedora's `ffmpeg-free` (OpenH264), one run each:

| Compression | Startup | Per frame | Throughput | Peak RSS |
|---|---|---|---|---|
| none | 59 ms | 8.5 ms | 118 fps | 104 MiB |
| zlib level 1 | 60 ms | 8.1 ms | 123 fps | 101 MiB |

Against the budgets:

- **Startup to first frame, < 500 ms.** 19 ms on Windows, 60 ms in WSL. The
  terminal probe is not included (it needs a real terminal); a kitty reply is
  fast, and a terminal that never answers adds at most the 250 ms probe
  timeout, so the worst case stays under 300 ms.
- **End-to-end presentation, 30 fps.** The pipeline spends 4.9 ms per 33.3 ms
  interval on Windows, leaving the scheduler about 28 ms of headroom, so no
  frame reaches the late threshold on this host. WSL is slower (8 ms) but still
  well inside one interval.
- **Resident memory, < 150 MB.** 101–104 MiB peak in WSL. Windows does not
  expose the high-water mark through the standard library, so it is unsampled
  there.

Caveat: `testsrc2` is synthetic and compresses far better than a camera frame —
zlib level 1 turns 1 540 922 bytes into 147 532, which is why compression costs
nothing here. The encoder-only benchmark above, with incompressible pixels, is
the honest zlib worst case.

The reference-laptop run is the same command on the four-core host; these
figures are from a faster machine and are an upper bound on headroom.

## 2026-12-01 — the same harnesses on four CPUs

`taskset -c 0-3` in WSL on the same Ryzen 9 limits the process to four CPUs. It
is a stand-in for the budget table's four-core laptop, not that machine: clock
and IPC still differ, so treat the result as a sanity check rather than the
sign-off.

| Harness | Result | Budget |
|---|---|---|
| Encoder, none | 1.73 ms/frame | < 4 ms |
| Encoder, zlib level 1 | 4.63 ms/frame | < 8 ms |
| Pipeline startup | 53 ms | < 500 ms |
| Pipeline per frame | 8.2 ms (122 fps) | one 33.3 ms interval |
| Peak RSS | 100–104 MiB | < 150 MB |
| Drops on the 1080p30 file | none expected | 0 |

Run each measurement test with `--exact`. Both pipeline configurations in one
process raise `VmHWM` to about 157 MiB, because the high-water mark covers both
playbacks and the allocator does not return the first one's memory.

## 2026-12-01 — scaling the window (buffer reuse and a pixel budget)

The first sessions measured the reference 800x480 geometry. This one asks what
happens when the terminal grows, because that is the case a resize moves into.
Same host and release profile as above.

### The encoder across sizes

`encode_across_terminal_sizes` in `crates/kitty/tests/benchmark.rs` runs the
same LCG pixels at four geometries.

| Geometry | Pixels | none, before | none, after | zlib-1 |
|---|---|---|---|---|
| 800x480 | 0.38 M | 0.97 ms | 0.60 ms | 5.3 ms |
| 1600x960 | 1.54 M | 3.5 ms | 2.4 ms | 20.6 ms |
| 2400x1440 | 3.46 M | 8.1 ms | 5.6 ms | 47.4 ms |
| 3200x2000 | 6.40 M | 14.9 ms | 10.1 ms | 86.2 ms |

Two changes account for the "after" column: the encoder now writes the APC
chunks straight from the pixel slice (an uncompressed frame no longer builds a
`to_vec` copy) and the renderer keeps its output buffer between frames. zlib is
unchanged because deflate dominates it.

The zlib column is the scaling cliff: the old default `--compress fast` spends
20 ms of a 33 ms interval at 1600x960 and 86 ms at 3200x2000. Deflate cost is
linear in pixels and, unlike base64, cannot be reduced with buffers.

### The demo pattern

`demo_frames_across_terminal_sizes` in `crates/player/tests/benchmark.rs`:

| Cells | Pixels | Before | After |
|---|---|---|---|
| 80x24 | 800x450 | 0.68 ms | 0.24 ms |
| 160x48 | 1600x900 | 2.4 ms | 0.91 ms |
| 240x72 | 2400x1350 | 5.3 ms | 1.97 ms |
| 320x100 | 3200x1800 | 9.4 ms | 3.44 ms |

The pattern is horizontal bands, so it is filled as a handful of spans per row
instead of a division and a branch per pixel.

### The policy that keeps the budget

Two defaults bound the work instead of letting it grow without limit:

- `--compress auto` (the default) uses zlib level 1 at or below 1 000 000
  pixels and sends the frame raw above it. `--compress fast` still forces level
  1 and `--compress best` level 9.
- `--max-pixels` (default 1 000 000; `0` removes it) caps the decoder's target.
  The placement still covers the cell rectangle, so the terminal upscales a
  capped image.

The two match on purpose: by default a frame is always capped to a size zlib can
afford, so the terminal gets a small payload instead of a large raw one. Sending
a 6 MP frame raw is fewer CPU cycles but far more bytes for the terminal to
ingest, which was slower end to end.

At the default cap a 320x100-cell terminal decodes about 1270x790 (1.0 MP),
deflates it in about 13 ms and generates the demo in about 1 ms, so the frame
pipeline sits well inside the interval instead of spending roughly 95 ms.

### The half-block fallback

Windows Terminal, Alacritty and GNOME Terminal do not implement the kitty
protocol, so the player draws there with truecolor half blocks. That path costs
one glyph and up to two SGR sequences per cell, so its cost scales with the
cell grid, not the pixel count.

Two changes cut what it writes:

- a cell whose two halves match the previous frame is skipped, and whole rows
  are skipped when nothing in them changed;
- when both halves change, one combined SGR sets foreground and background,
  and a cell whose halves are equal is drawn as a single-colour full block.

`halfblock_across_terminal_sizes` in `crates/player/tests/benchmark.rs`, demo
pattern:

| Cells | Full redraw | Unchanged-cell delta |
|---|---|---|
| 80x24 | 10.3 kB/frame | 1.3 kB/frame |
| 160x48 | 31.2 kB/frame | 3.1 kB/frame |
| 240x72 | 63.5 kB/frame | 4.9 kB/frame |
| 320x100 | 105.7 kB/frame | 7.1 kB/frame |

The demo moves only a scan line and a progress bar, so the delta path writes
about a fourteenth of the bytes at 320x100. A full-motion frame still repaints
every cell, which is inherent to half blocks; the combined SGR is the saving
there.

`--stats` now reports `write=` as well as `encode=`, and it works for `--demo`,
so the split between CPU and the terminal is visible:

```sh
tmplay --demo --stats
```

### Where the time is not

`measure_the_pipeline_at_several_targets` in `crates/tmplay/tests/measure.rs`
runs decode, `swscale` and zlib+base64 with no terminal attached, so it
separates this process from the terminal that consumes the bytes:

| Target | Pixels | Total per frame | Encode per frame |
|---|---|---|---|
| 800x480 | 0.38 MP | 5.4 ms | 1.3 ms |
| 1333x750 | 1.0 MP | 9.9 ms | 3.1 ms |
| 1920x1080 | 2.07 MP | 6.5 ms | 5.5 ms |
| 2560x1440 | 3.69 MP | 11.9 ms | 10.0 ms |

The 1920x1080 case is cheaper than the one below it because the 1080p fixture
needs no scaling to that target. Every target still fits a 33 ms interval with
room to spare. A large window that drops frames therefore spends its time in
the terminal's own decode, scale and composite of each frame, not in tmplay.

That is the reason the byte and CPU cuts in this session did not change a
slow terminal: the terminal's cost tracks the displayed area, which grows with
the window, and this process was never the limiter. The levers that remain on
our side are fewer bytes per frame (a smaller `--max-pixels`, or better
compression) and fewer frames per second; a terminal that cannot draw the
window at the requested rate cannot be fixed from here.

The trade is sharpness on a very large terminal: a capped frame is upscaled by
kitty rather than sent pixel-for-pixel. Both knobs are explicit, and the status
row's `WxH` shows the decoded size, so a capped session is visible.

## 2026-12-02 — the writer thread

At a 1326x746 pane tmplay spent roughly 15-20 ms encoding and 25-30 ms writing a frame on the player loop, against a 41.7 ms interval at 24 fps. The encode, the blocking write, audio feeding and the pacer were serialized, so a slow terminal stalled the clock instead of dropping a picture and the audio ring underran.

The player now hands each frame to a writer thread and never waits for it. `player::ThreadedSurface` owns the real surface, keeps at most one pending frame (a newer frame replaces an unwritten older one) and a short FIFO for status, overlay, clear and compression. Status text rides with the frame it describes; clear and overlay wait for the worker because exit and the help panel must land after the frame they replace.

The kitty surface writes through a drain thread as well. The encoder sends cursor/payload/flush messages into an eight-message channel and the drain owns the terminal, so encoding frame N+1 overlaps writing frame N instead of adding to it. Throughput therefore approaches max(encode, write) rather than their sum, and the channel's capacity is the backpressure.

`--stats` counts frames the terminal actually received: `frames` is written frames, and `drops` includes the frames a coalesce replaced. `write=` is the time the encoder blocked handing bytes to the drain, which grows when the terminal falls behind; that is the number to compare against the interval.

## 2026-12-02 — PNG frames (`--encode png`)

At 1326x746 the writer thread removed the blocking write from the player loop but encoding still sat on the critical path, and the kitty path only offered raw RGB24 or RGB24+zlib. This session adds `f=100`: the player hands the terminal a complete PNG file, and the terminal decodes it. `crates/kitty/src/png_frame.rs` builds it with the `png` crate's `Compression::Fast` (fdeflate's ultra-fast deflate plus adaptive per-row filtering). `--encode rgb` is still the default; `--encode png` is opt-in until the terminal side is known to decode `f=100`.

`encode_png_against_rgb24_zlib` and `encode_png_against_rgb24_zlib_on_smooth_content` in `crates/kitty/tests/benchmark.rs` time the PNG encode, the base64 and the APC build together, matching what the renderer pays per frame. Same Ryzen 9, release, twenty frames per cell. Two payloads: incompressible LCG noise (the floor for both codecs) and a gradient with grain (the spatial correlation real video has).

| Payload | Geometry | RGB24 + zlib-1 | PNG (`f=100`) | Bytes saved |
|---|---|---|---|---|
| noise | 800x480 | 5.4 ms, 1 542 391 B | 2.8 ms, 1 541 768 B | 0% (tie) |
| noise | 1326x746 | 13.2 ms, 3 973 099 B | 7.9 ms, 3 970 779 B | 0% (tie) |
| smooth | 800x480 | 6.5 ms, 1 331 932 B | 2.2 ms, 1 019 725 B | 23% |
| smooth | 1326x746 | 16.8 ms, 3 317 704 B | 6.2 ms, 2 623 647 B | 21% |

Two effects compound:

- **PNG encodes about twice as fast as zlib-1** at every size, because `Compression::Fast` is fdeflate's ultra-fast deflate while `--compress fast` uses miniz level 1. This holds even on noise, where PNG cannot shrink the bytes.
- **Filtering cuts real-picture bytes.** On incompressible pixels the filter is a no-op and the sizes tie (PNG adds a few hundred bytes of chunk framing). On the smooth gradient the per-row filters remove 21-23% more than raw zlib sees, because neighbouring pixels correlate and zlib of interleaved RGB does not exploit that.

So for a camera frame PNG is cheaper to produce and fewer bytes to write than the current default, which is the case that mattered at 1326x746: ~10.6 ms less encode and ~694 kB less wire per frame.

The consumer side is measured too. winterm's `crates/adapter/src/kitty_graphics.rs` has `place_a_png_frame` beside the existing `place_a_tmplay_frame`, and both decode and place a frame through the path the terminal uses:

| Geometry | Path | Decode | Place |
|---|---|---|---|
| 1280x720 (0.92 MP) | RGB24 + zlib-1 | 11.1 ms (base64 4.4, inflate 5.8) | 1.2 ms |
| 1326x746 (0.99 MP) | PNG | 6.9 ms | 2.7 ms |

Decode is per pixel, so it is the comparable number: about 12 ns/pixel for base64 plus inflate of RGB24 and about 7 ns/pixel for PNG. Place cost does not depend on the payload format, and the two rows use different cell grids, so it is not compared across them. winterm's benchmark builds its PNG with `Compression::Fastest` (no adaptive filter), so its byte count overstates tmplay's `Fast` on real content; the decode cost is representative.

Both sides now favour PNG for photographic content, so `--encode auto` (the default) uses it when the probe's `a=q,e=T,f=100` query is answered `OK`, and RGB24 otherwise. A terminal that does not implement `f=100` is detected by the query rather than guessed from its name, the same rule as placeholders and the cursor policy. `--encode rgb` and `--encode png` force either choice.

`--compress` does not apply to a PNG frame: a PNG is already deflated, and wrapping it in `o=z` again (`S=` pre-compression size) would add a second deflate for at most a few percent. The renderer forces `Compression::None` for a PNG frame.

## 2026-12-12 — AV1 10-bit through dav1d at 800x480

M9 adds AV1 decode through the vendored dav1d (ADR 009). The measurement is
the AV1 case in the pipeline harness:

```sh
cargo test -p tmplay --release --test measure -- --ignored --nocapture \
  --exact measure_the_av1_ten_bit_file_at_800x480_with_zlib
```

Host: Apple M1 Pro (arm64), macOS 26.2, rustc 1.98.0, release profile. Fixture:
the committed `crates/media/fixtures/av1/av1_10bit.mkv`, 160x90 at 10 fps, ten
frames of 10-bit AV1 from SVT-AV1, decoded by dav1d 1.5.5 and scaled to 800x480.

| Compression | Startup | Frames after startup | Per frame | Throughput | Bytes/frame |
|---|---|---|---|---|---|
| zlib level 1 | 8.2 ms | 9 | 12.0 ms | 83 fps | 369 237 |

Against the budgets: startup is 8.2 ms against < 500 ms, and 12.0 ms per frame
is well inside a 33.3 ms interval, so the decode, scale and encode path has
about 21 ms of headroom on this host. Peak RSS is not sampled on macOS.

Caveat: the fixture is 160x90, so the measured decode is small and most of the
12 ms is swscale plus zlib at 800x480. This records the AV1 path's cost, not
the cost of a full-resolution AV1 file; a camera-sized AV1 benchmark would need
a larger committed fixture.

## 2026-12-14 — window frame delivery at 4K

M10.8 deferred a reusable texture ring until a 4K measurement said the RGB24 to
BGRA conversion dominated. The measurement below says it did: at 3840x2160 the
conversion and its allocations took 17.6 ms of a 32.1 ms decode-to-image path.
GPUI 0.3 has no API to update a texture in place (ADR 013), so the copy was
removed at the decoder instead: `media` scales into the surface's byte order and
the window's `RenderImage` takes the owned buffer without copying.

Host: AMD Ryzen 9 7950X, Windows 11 (10.0.26300), rustc 1.100.1, release
profile. Fixture: the committed `crates/media/fixtures/testsrc/1080p30.mp4`
(1920x1080, 30 fps, 150 frames), decoded and scaled to each target. Each figure
is the mean per frame over 150 frames (`deliver`) or 30 frames (`rgb24->bgra`),
with the best single frame in parentheses.

```sh
cargo test -p gpui-player --release --lib -- --ignored --nocapture \
  measure_the_window_delivery_at_4k
cargo test -p gpui-player --release --lib -- --ignored --nocapture \
  measure_the_visualisation_conversion_at_4k
```

Before (RGB24 decode, then a per-frame conversion to BGRA in the window):

| Target | Delivery total | Conversion |
|---|---|---|
| 1280x720 | 9.10 ms | 1.65 ms |
| 1920x1080 | 5.55 ms | 3.31 ms |
| 3840x2160 | 32.13 ms | 17.59 ms |

After (`media` scales BGRA for the window; `RenderImage` takes the buffer):

| Target | Delivery total | Wrap and release |
|---|---|---|
| 1280x720 | 6.68 ms | 0.001 ms |
| 1920x1080 | 3.92 ms | 0.003 ms |
| 3840x2160 | 24.60 ms | 1.02 ms |

The wrap is allocation-free; the 1.02 ms at 4K is mostly releasing the previous
`RenderImage`'s 33 MB buffer when the new image replaces it. The remaining
24.60 ms is swscale plus `copy_rows` into the owned buffer, which now writes and
copies four bytes per pixel instead of three. That is why the total falls by
7.5 ms rather than the full 17.6 ms the conversion cost: the 4K path now holds a
30 fps stream (33.3 ms interval) with about 8.7 ms of headroom instead of 1.2 ms.

The audio visualisation still draws RGB24. Its converter now walks each row in
`as_chunks` blocks instead of writing a pixel at a time:

| Target | Before | After |
|---|---|---|
| 1280x720 | 1.23 ms (1.03 ms) | 0.74 ms (0.56 ms) |
| 1920x1080 | 4.09 ms (2.37 ms) | 2.10 ms (1.28 ms) |
| 3840x2160 | 21.84 ms (17.42 ms) | 8.61 ms (7.39 ms) |

The before figures include the old `RenderImage` wrap and its release; the after
column is the conversion alone, because the wrap allocates nothing.

## 2026-12-14 — pure-Rust vs FFmpeg at 800x480

ADR 014 adds a pure-Rust media backend behind
`--no-default-features --features pure-rust`. The harness is
`crates/tmplay/tests/measure.rs`; each case was run alone with `--exact`, once
per backend:

```sh
cargo test -p tmplay --release --test measure -- --ignored --nocapture --exact <test>
cargo test -p tmplay --release --no-default-features --features pure-rust \
  --test measure -- --ignored --nocapture --exact <test>
```

The four tests are `measure_a_1080p30_file_at_800x480_with_zlib`,
`measure_the_av1_ten_bit_file_at_800x480_with_zlib`,
`measure_the_hevc_ten_bit_file_at_800x480_with_zlib` and
`measure_the_vp9_ten_bit_file_at_800x480_with_zlib`. Host: AMD Ryzen 9 7950X
(16 cores), Windows 11 Home (10.0.26300), rustc 1.100.1, release profile. This
is a different host from the 2026-12-12 Apple M1 Pro entry above.

Fixtures: `crates/media/fixtures/testsrc/1080p30.mp4` (1920x1080, 30 fps, 150
frames, H.264), `crates/media/fixtures/av1/av1_10bit.mkv`,
`crates/media/fixtures/hevc/hevc_10bit.mkv` and
`crates/media/fixtures/vp9/vp9_10bit.mkv` (each 160x90, 10 fps, 10 frames,
10-bit 4:2:0). Every fixture is decoded, scaled to 800x480 and base64/zlib-1
encoded in the kitty frame loop; peak RSS is not sampled on Windows.

| Case (zlib level 1) | Backend | Startup | Frames after startup | Per frame | Throughput | Bytes/frame |
|---|---|---|---|---|---|---|
| 1080p30 H.264 | FFmpeg | 19.0 ms | 149 | 5.06 ms | 197.5 fps | 147 532 |
| 1080p30 H.264 | pure Rust | 28.1 ms | 149 | 6.18 ms | 161.6 fps | 162 463 |
| AV1 10-bit | FFmpeg (dav1d) | 3.2 ms | 9 | 10.53 ms | 94.9 fps | 369 237 |
| AV1 10-bit | pure Rust | 1.8 ms | 9 | 10.30 ms | 97.0 fps | 306 866 |
| HEVC 10-bit | FFmpeg | 3.2 ms | 9 | 10.85 ms | 92.1 fps | 481 672 |
| HEVC 10-bit | pure Rust | 2.3 ms | 9 | 11.83 ms | 84.5 fps | 441 602 |
| VP9 10-bit | FFmpeg | 3.1 ms | 9 | 10.75 ms | 93.0 fps | 342 525 |
| VP9 10-bit | pure Rust | 1.4 ms | 9 | 11.84 ms | 84.4 fps | 288 321 |

Caveats: these are one run per cell, not repeated, so differences of a few
percent are within noise. The AV1, HEVC and VP9 fixtures are 160x90 scaled up
to 800x480, so scaling (swscale in FFmpeg, `pic-scale` in pure Rust), `yuv`
conversion and the zlib/base64 frame loop dominate: around 10–12 ms of the
per-frame time on both backends does not depend much on the codec, which is why
the decode differences are small and the bytes/frame differ slightly (the two
scalers produce slightly different 800x480 pixels, which zlib compresses
differently). The 1080p30 row is the better decode-cost signal: pure Rust is
about 22% slower per frame than linked FFmpeg, still well inside a 33.3 ms
interval.

## 2026-12-19 — sixel at 800x480

The harness is `sixel_at_800x480` in `crates/player/tests/benchmark.rs`,
`#[ignore]`d like the others:

```sh
cargo test -p player --release --test benchmark sixel_at_800x480 -- --ignored --nocapture --exact
```

Host: AMD Ryzen 9 7950X (16 cores), Windows 11 Home, rustc 1.100.1, release
profile. The layout is 80x25 cells at 10x20 px with a status row, stretched to
exactly 800x480 px (a multiple of the six-pixel band). Fifty frames per variant
after one warm-up frame, through `SixelRenderer` into `io::sink`; the encode
column is the renderer's own counter, so it excludes the (free) sink write.
The *disturbed* variant shifts or inverts every pixel against the previous
tick, the worst case for a format with no delta path; *demo* is the animated
colour-bar pattern.

| Variant | Per frame (wall) | Encode | Bytes/frame |
|---|---|---|---|
| disturbed | 23.7–26.6 ms | 23.7–26.6 ms | 10 474 |
| demo | 21.6–22.5 ms | 21.6–22.5 ms | 9 179 |

Two consecutive runs, re-measured after fixing a frame-buffer reuse bug in
`SixelRenderer`: `sixel::encode_into` appends to its output, and the renderer
had stopped clearing the buffer between frames, so each frame re-sent every
earlier frame's DCS concatenated onto it (an earlier revision of this entry
reported the resulting 242–277 kB averages). The bytes above are one clean
DCS per frame. The picture is the demo's flat colour bars, which RLE to a few
tens of kilobytes; photographic content is larger and still defined by the
same single-pass encoder. There is no delta path to measure: every frame is a
full DCS with the palette redefined, so the variants differ only in how
compressible the picture is. The encoder scans all 256 registers for every
band, which is where the time goes. Against the 33.3 ms interval for 30 fps,
encode alone leaves about 7–11 ms of headroom before decode and the terminal's
own rendering, so sixel at 800x480 is playable but is the tightest of the
three renderers (kitty without compression encodes the same frame in about
1 ms; the half-block numbers above are per cell grid, not per pixel).

## 2026-12-19 — sixel encoder rewrite (adaptive palette, raster attributes)

The same `sixel_at_800x480` harness after replacing the fixed xterm-256 palette
with a per-frame median-cut palette and adding `"1;1;width;height` raster
attributes:

| Variant | Per frame (wall) | Encode | Bytes/frame |
|---|---|---|---|
| disturbed | 1.21–1.23 ms | 1.21–1.23 ms | 8 288 |
| demo | 1.24–1.24 ms | 1.24–1.24 ms | 6 543 |

Two consecutive runs, same host and harness as the entry above. Encoding is
now about 20× faster and fits the 33.3 ms interval with plenty of headroom.
The `disturbed` bytes are slightly lower than before because the new encoder
finds fewer distinct regions on the benchmark pattern; photographic frames
remain larger (the live Windows Terminal run below averaged 296 kB/frame).

The live check was 1080p HEVC playback in Windows Terminal 1.25.3521.0 at a
1031×576 picture: `frames=403 drops=0 bytes=119299880 encode=1901ms
write=2656ms avg=4ms`, i.e. about 4.7 ms/frame encode and 6.6 ms/frame write,
with the status row stationary instead of scrolling the picture.
