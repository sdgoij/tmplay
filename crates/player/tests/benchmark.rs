//! Wall-clock benchmarks for the per-pixel paths in `player`, run by hand:
//!
//! ```text
//! cargo test -p player --release --test benchmark -- --ignored --nocapture
//! ```
//!
//! Like the encoder benchmark, the result is evidence for `docs/perf.md`, never
//! an assertion.

#![allow(clippy::expect_used)]

use std::time::{Duration, Instant};

use frame::Frame as PixelFrame;
use frame::{CellMetrics, PixelFormat, Size};
use player::halfblock::{self, HalfBlockRenderer};
use player::layout::{LayoutOptions, Scale};
use player::{Surface, demo};
use terminal::TerminalSize;
use terminal::color::Depth;

const CELL: CellMetrics = CellMetrics::new(10, 20);
const SIZES: [(u32, u32); 4] = [(80, 24), (160, 48), (240, 72), (320, 100)];

#[test]
#[ignore = "a wall-clock benchmark; run with --ignored --nocapture"]
fn demo_frames_across_terminal_sizes() {
    for (columns, rows) in SIZES {
        let layout = player::Layout::compute(
            TerminalSize::cells(columns, rows),
            CELL,
            Size::new(16, 9),
            LayoutOptions::new(true, Scale::Fit),
        )
        .expect("a layout");
        let size = layout.image_pixels;
        let iterations = 30;
        let _ = demo::frame(size, 0).expect("a frame");

        let started = Instant::now();
        for tick in 0..iterations {
            let _ = demo::frame(size, u64::from(tick)).expect("a frame");
        }
        let per_frame = started.elapsed() / iterations;
        println!(
            "demo {columns}x{rows} cells ({}x{} px): {}us/frame",
            size.width,
            size.height,
            per_frame.as_micros()
        );
    }
}

/// A frame whose every cell changes from the previous tick's and whose halves
/// differ, which is the worst case for the half-block path: no cell can be
/// skipped and no full block can replace two colours.
fn disturbed(size: Size, tick: u32) -> PixelFrame {
    let base = demo::frame(size, u64::from(tick)).expect("a frame");
    let mut data = base.data().to_vec();
    let stride = size.width as usize * 3;
    let shift = tick as u8;
    for (index, byte) in data.iter_mut().enumerate() {
        *byte = if (index / stride).is_multiple_of(2) {
            byte.wrapping_add(shift)
        } else {
            !*byte
        };
    }
    PixelFrame::new(size, PixelFormat::Rgb24, data).expect("a frame")
}

fn report(label: &str, columns: u32, rows: u32, elapsed: Duration, bytes: u64, iterations: u32) {
    println!(
        "halfblock {columns}x{rows} {label}: {}us/frame, {} bytes/frame",
        (elapsed / iterations).as_micros(),
        bytes / u64::from(iterations)
    );
}

#[test]
#[ignore = "a wall-clock benchmark; run with --ignored --nocapture"]
fn halfblock_across_terminal_sizes() {
    let iterations = 50u32;
    for (columns, rows) in SIZES {
        let layout = halfblock::layout(
            TerminalSize::cells(columns, rows),
            Size::new(16, 9),
            LayoutOptions::new(true, Scale::Fit),
        )
        .expect("a half-block layout");
        let size = layout.image_pixels;

        // Full redraw: every pixel changes, so every cell is sent.
        let mut renderer = HalfBlockRenderer::new(std::io::sink(), Depth::TrueColor);
        let mut elapsed = Duration::ZERO;
        let mut bytes = 0u64;
        for tick in 0..iterations {
            let frame = disturbed(size, tick);
            let before = Surface::stats(&renderer).bytes;
            let started = Instant::now();
            renderer.render(&frame, &layout).expect("a frame");
            elapsed = elapsed.saturating_add(started.elapsed());
            bytes = bytes.saturating_add(Surface::stats(&renderer).bytes - before);
        }
        report("full", columns, rows, elapsed, bytes, iterations);

        // The demo moves a scan line and a progress bar over static bars, which
        // is what the delta path is for.
        let mut renderer = HalfBlockRenderer::new(std::io::sink(), Depth::TrueColor);
        let mut elapsed = Duration::ZERO;
        let mut bytes = 0u64;
        for tick in 0..iterations {
            let frame = demo::frame(size, u64::from(tick)).expect("a frame");
            let before = Surface::stats(&renderer).bytes;
            let started = Instant::now();
            renderer.render(&frame, &layout).expect("a frame");
            elapsed = elapsed.saturating_add(started.elapsed());
            bytes = bytes.saturating_add(Surface::stats(&renderer).bytes - before);
        }
        report("delta", columns, rows, elapsed, bytes, iterations);
    }
}
