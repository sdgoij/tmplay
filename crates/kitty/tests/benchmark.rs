//! A wall-clock encode benchmark, run by hand:
//!
//! ```text
//! cargo test -p kitty --release --test benchmark -- --ignored --nocapture
//! ```
//!
//! The result is recorded in the commit body and in `docs/perf.md`, never
//! asserted, so a slower machine does not turn the gate red. The geometry is
//! the plan's reference frame: 80x24 cells at 10x20 pixels.
#![allow(clippy::expect_used)]

use std::time::Instant;

use kitty::{Compression, Encoder, Format, Frame, Placement, PlacementId, Quiet};

const WIDTH: u32 = 800;
const HEIGHT: u32 = 480;
const COLUMNS: u32 = 80;
const ROWS: u32 = 24;
const ITERATIONS: u32 = 50;

/// Pseudo-random pixels, which is the worst case for zlib and a fair stand-in
/// for a camera frame. An LCG keeps it deterministic and float-free.
fn picture() -> Vec<u8> {
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let mut data = Vec::with_capacity((WIDTH * HEIGHT * 3) as usize);
    for _ in 0..(WIDTH * HEIGHT) {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        data.push((state >> 32) as u8);
        data.push((state >> 40) as u8);
        data.push((state >> 48) as u8);
    }
    data
}

#[test]
#[ignore = "a wall-clock benchmark; run with --ignored --nocapture"]
fn encode_an_800x480_rgb24_frame() {
    let data = picture();
    let mut encoder = Encoder::new();
    let image = encoder.allocate();
    let placement = Placement::new()
        .with_id(PlacementId::new(1).expect("a placement id"))
        .cells(COLUMNS, ROWS)
        .stay()
        .transient();

    for (label, compression) in [("none", Compression::None), ("zlib-1", Compression::Zlib { level: 1 })] {
        let frame = Frame::new(WIDTH, HEIGHT, Format::Rgb24, &data);
        // One warm-up call so the encoder's allocation is not timed.
        let first = encoder
            .transmit_and_display(image, frame, placement, compression, Quiet::SuppressAll)
            .expect("an encoded frame");

        let started = Instant::now();
        for _ in 0..ITERATIONS {
            let frame = Frame::new(WIDTH, HEIGHT, Format::Rgb24, &data);
            let encoded = encoder
                .transmit_and_display(image, frame, placement, compression, Quiet::SuppressAll)
                .expect("an encoded frame");
            debug_assert_eq!(encoded.len(), first.len());
        }
        let elapsed = started.elapsed();

        let per_frame = elapsed / ITERATIONS;
        println!(
            "encode {label}: {WIDTH}x{HEIGHT} rgb24, {ITERATIONS} frames, \
             {}ms total, {}us/frame, {} bytes/frame",
            elapsed.as_millis(),
            per_frame.as_micros(),
            first.len()
        );
    }
}
