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
use player::sixel::{self, SixelRenderer};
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

/// Runs one sixel variant at 800x480 and reports wall time, encode time
/// (from the renderer's own counters, so the `io::sink` write is excluded)
/// and bytes per frame. There is no delta path: every frame is a full DCS
/// with the palette redefined, so the two variants differ only in how
/// compressible the picture is.
fn run_sixel(label: &str, layout: &player::Layout, iterations: u32, worst: bool) {
    let mut renderer = SixelRenderer::new(std::io::sink(), false);
    renderer
        .render(&demo::frame(layout.image_pixels, 0).expect("a warm-up frame"), layout)
        .expect("a warm-up frame");
    let mut elapsed = Duration::ZERO;
    let mut encode = Duration::ZERO;
    let mut bytes = 0u64;
    for tick in 0..iterations {
        let frame = if worst {
            disturbed(layout.image_pixels, tick)
        } else {
            demo::frame(layout.image_pixels, u64::from(tick)).expect("a frame")
        };
        let before = Surface::stats(&renderer);
        let started = Instant::now();
        renderer.render(&frame, layout).expect("a frame");
        elapsed = elapsed.saturating_add(started.elapsed());
        let after = Surface::stats(&renderer);
        encode = encode.saturating_add(after.encode.saturating_sub(before.encode));
        bytes = bytes.saturating_add(after.bytes.saturating_sub(before.bytes));
    }
    println!(
        "sixel 800x480 {label}: {}us/frame (encode {}us), {} bytes/frame",
        (elapsed / iterations).as_micros(),
        (encode / iterations).as_micros(),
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

#[test]
#[ignore = "a wall-clock benchmark; run with --ignored --nocapture"]
fn sixel_at_800x480() {
    // 80x25 cells at 10x20 px with a status row leaves exactly 800x480 px,
    // a multiple of the six-pixel band, so the layout is the measured size
    // itself rather than a fitted approximation of it.
    let layout = sixel::layout(
        TerminalSize::cells(80, 25),
        CELL,
        Size::new(16, 9),
        LayoutOptions::new(true, Scale::Stretch),
    )
    .expect("a sixel layout");
    assert_eq!(layout.image_pixels, Size::new(800, 480));
    run_sixel("disturbed", &layout, 50, true);
    run_sixel("demo", &layout, 50, false);
}
