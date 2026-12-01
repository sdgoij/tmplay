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
fn picture_of(width: u32, height: u32) -> Vec<u8> {
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let mut data = Vec::with_capacity((width * height * 3) as usize);
    for _ in 0..(width * height) {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        data.push((state >> 32) as u8);
        data.push((state >> 40) as u8);
        data.push((state >> 48) as u8);
    }
    data
}

fn picture() -> Vec<u8> {
    picture_of(WIDTH, HEIGHT)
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

/// The same encoder across the terminal sizes a resizing session passes
/// through. Useful for the scaling curve: a per-pixel cost is linear in the
/// pixel count, and a superlinear step shows up here first.
#[test]
#[ignore = "a wall-clock benchmark; run with --ignored --nocapture"]
fn encode_across_terminal_sizes() {
    let sizes = [(800, 480), (1600, 960), (2400, 1440), (3200, 2000)];
    for compression in [Compression::None, Compression::Zlib { level: 1 }] {
        let label = if compression == Compression::None {
            "none"
        } else {
            "zlib-1"
        };
        for (width, height) in sizes {
            let data = picture_of(width, height);
            let mut encoder = Encoder::new();
            let image = encoder.allocate();
            let placement = Placement::new()
                .with_id(PlacementId::new(1).expect("a placement id"))
                .cells(COLUMNS, ROWS)
                .stay()
                .transient();
            let iterations = 20;
            let frame = Frame::new(width, height, Format::Rgb24, &data);
            let first = encoder
                .transmit_and_display(image, frame, placement, compression, Quiet::SuppressAll)
                .expect("an encoded frame");

            let started = Instant::now();
            for _ in 0..iterations {
                let frame = Frame::new(width, height, Format::Rgb24, &data);
                let encoded = encoder
                    .transmit_and_display(image, frame, placement, compression, Quiet::SuppressAll)
                    .expect("an encoded frame");
                debug_assert_eq!(encoded.len(), first.len());
            }
            let elapsed = started.elapsed();
            let per_frame = elapsed / iterations;
            println!(
                "sweep {label}: {width}x{height} ({} px), {}us/frame, {} bytes/frame",
                u64::from(width) * u64::from(height),
                per_frame.as_micros(),
                first.len()
            );
        }
    }
}
