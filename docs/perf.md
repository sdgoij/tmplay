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
