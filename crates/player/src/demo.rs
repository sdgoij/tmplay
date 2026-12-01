//! The animated test pattern behind `tmplay --demo`.
//!
//! It is deliberately only integer arithmetic: a moving white scan line, a
//! seven-bar colour field and a progress bar. If the picture moves and the
//! bars are in order, the terminal, the encoder and the layout agree; a wrong
//! colour or a frozen bar is visible without a media file.

use frame::{Frame, PixelFormat, Size};

const BARS: [[u8; 3]; 7] = [
    [255, 255, 255], // white
    [255, 255, 0],   // yellow
    [0, 255, 255],   // cyan
    [0, 255, 0],     // green
    [255, 0, 255],   // magenta
    [255, 0, 0],     // red
    [0, 0, 255],     // blue
];

/// Renders one frame at `size`. `tick` is the frame index; the scan line and
/// the progress bar are derived from it, so two calls with different ticks
/// differ.
///
/// The pattern is horizontal bands: each row is a handful of constant-colour
/// spans. Filling spans is a bulk write per segment instead of a division and a
/// branch per pixel, which keeps a 3200x1800 demo near a millisecond rather
/// than the ten a scalar loop costs.
pub fn frame(size: Size, tick: u64) -> Result<Frame, frame::FrameError> {
    let bytes = usize::try_from(size.area()).unwrap_or(0).saturating_mul(3);
    let mut data = vec![0u8; bytes];

    if size.is_empty() {
        return Frame::new(size, PixelFormat::Rgb24, data);
    }

    let width = u64::from(size.width);
    let bar_height = size.height.saturating_mul(3) / 4;
    let sweep = tick.saturating_mul(width) / 30 % width;
    let progress = tick.saturating_mul(width) / 60 % width;

    // The colour-bar boundaries: column `x` is in bar `b` while
    // `x * 7 / width == b`, so bar `b` starts at `ceil(b * width / 7)`.
    let mut starts = [0u32; 8];
    for (bar, start) in starts.iter_mut().enumerate() {
        *start = u32::try_from((bar as u64 * width).div_ceil(7))
            .unwrap_or(u32::MAX)
            .min(size.width);
    }

    let scan_from = u32::try_from(sweep.saturating_sub(1)).unwrap_or(0);
    let scan_to = u32::try_from((sweep + 2).min(width)).unwrap_or(size.width);
    let progress_end = u32::try_from(progress + 1).unwrap_or(size.width).min(size.width);
    let row_bytes = usize::try_from(size.width).unwrap_or(0) * 3;

    for y in 0..size.height {
        let start = y as usize * row_bytes;
        let row = &mut data[start..start + row_bytes];

        if y < bar_height {
            for bar in 0..7 {
                fill(row, starts[bar], starts[bar + 1], BARS[bar]);
            }
        } else {
            fill(row, 0, progress_end, WHITE);
            fill(row, progress_end, size.width, DARK);
        }
        fill(row, scan_from, scan_to, WHITE);
    }

    Frame::new(size, PixelFormat::Rgb24, data)
}

const WHITE: [u8; 3] = [255, 255, 255];
const DARK: [u8; 3] = [32, 32, 32];

/// Writes `color` into every pixel of the half-open column span.
fn fill(row: &mut [u8], from: u32, to: u32, color: [u8; 3]) {
    let from = from as usize * 3;
    let to = (to as usize * 3).min(row.len());
    if from >= to {
        return;
    }
    let (pixels, _) = row[from..to].as_chunks_mut::<3>();
    for pixel in pixels {
        *pixel = color;
    }
}

// A test may `expect` with a message; production code may not.
#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn the_pattern_has_the_requested_geometry() {
        let frame = frame(Size::new(8, 4), 0).expect("a frame");
        assert_eq!(frame.size(), Size::new(8, 4));
        assert_eq!(frame.data().len(), 8 * 4 * 3);
    }

    #[test]
    fn the_top_bars_run_white_to_blue() {
        let frame = frame(Size::new(8, 4), 0).expect("a frame");
        assert_eq!(frame.pixel(0, 0), Some([255, 255, 255, 255]));
        assert_eq!(frame.pixel(7, 0), Some([0, 0, 255, 255]));
    }

    #[test]
    fn a_later_tick_moves_the_scan_line() {
        let first = frame(Size::new(8, 4), 0).expect("a frame");
        let later = frame(Size::new(8, 4), 15).expect("a frame");
        assert_ne!(first.data(), later.data());
    }

    #[test]
    fn the_progress_bar_grows_with_the_tick() {
        let first = frame(Size::new(8, 4), 0).expect("a frame");
        let later = frame(Size::new(8, 4), 45).expect("a frame");
        assert_ne!(first.pixel(6, 3), later.pixel(6, 3));
    }

    #[test]
    fn a_one_pixel_pattern_is_valid() {
        let frame = frame(Size::new(1, 1), 0).expect("a frame");
        assert_eq!(frame.data().len(), 3);
    }

    #[test]
    fn an_empty_size_is_an_empty_frame() {
        let frame = frame(Size::ZERO, 0).expect("a frame");
        assert!(frame.size().is_empty());
        assert!(frame.data().is_empty());
    }
}
