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
pub fn frame(size: Size, tick: u64) -> Result<Frame, frame::FrameError> {
    let mut data = Vec::with_capacity(usize::try_from(size.area()).unwrap_or(0).saturating_mul(3));

    if size.is_empty() {
        return Frame::new(size, PixelFormat::Rgb24, data);
    }

    let width = u64::from(size.width);
    let bar_height = size.height.saturating_mul(3) / 4;
    let sweep = tick.saturating_mul(width) / 30 % width;
    let progress = tick.saturating_mul(width) / 60 % width;

    for y in 0..size.height {
        for x in 0..size.width {
            let bar = (u64::from(x) * 7 / width).min(6) as usize;
            let color = if y < bar_height {
                BARS[bar]
            } else if u64::from(x) <= progress {
                [255, 255, 255]
            } else {
                [32, 32, 32]
            };

            if (i64::from(x) - sweep as i64).abs() <= 1 {
                data.extend_from_slice(&[255, 255, 255]);
            } else {
                data.extend_from_slice(&color);
            }
        }
    }

    Frame::new(size, PixelFormat::Rgb24, data)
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
