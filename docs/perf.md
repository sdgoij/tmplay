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
