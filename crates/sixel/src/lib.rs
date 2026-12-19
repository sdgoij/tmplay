//! Client-side encoder for the DEC sixel graphics protocol.
//!
//! A sixel image is a DCS string: `ESC P q <data> ESC \`. The data is
//! 6-pixel-high bands; each character encodes one vertical column of six
//! pixels (`?` = 0 through `~` = 63), colour comes from palette registers
//! selected with `#n` and defined with `#Pc;2;R;G;B` on a 0–100 scale, `$`
//! starts the next colour pass over the same band and `-` starts the next
//! band. This crate builds those bytes and does nothing else: it never
//! looks at a terminal, a file, or a clock, so every rule it owns can be
//! tested by comparing bytes against the DEC VT330/VT340 Graphics
//! Programming manual (EK-VT3XX-GP-002).
//!
//! Only the subset a video player needs is implemented: RGB24 input, one
//! DCS per frame, a palette of at most 256 registers redefined at the
//! start of every frame, and run-length encoding for repeated columns.
//! There is no compression, chunking or delete command in sixel; the
//! caller owns the terminal lifecycle and repaints from the cursor.
//!
//! The caller owns the terminal lifecycle. This crate never writes.

use std::fmt;
use std::io::Write as _;

use frame::{Frame as PixelFrame, PixelFormat, index256, palette_rgb};

/// Pixels in one sixel band.
pub const BAND_HEIGHT: u32 = 6;

/// The first run length worth the `!count` prefix: `!4@` is three bytes
/// against four literal characters; a run of three gains nothing.
const RLE_MIN_RUN: usize = 4;

/// Encodes `frame` as one sixel DCS.
///
/// The frame must be RGB24 and non-empty. Colours are quantised with
/// [`frame::index256`] into at most 256 registers, each redefined at the
/// start of the DCS from its canonical xterm RGB value on the 0–100
/// scale. A height that is not a multiple of six is padded with
/// off-pixels in the last band.
pub fn encode(frame: &PixelFrame) -> Result<Vec<u8>, EncodeError> {
    let mut out = Vec::new();
    encode_into(&mut out, frame)?;
    Ok(out)
}

/// Appends the DCS for `frame` to `out`, reusing its capacity.
pub fn encode_into(out: &mut Vec<u8>, frame: &PixelFrame) -> Result<(), EncodeError> {
    if frame.format() != PixelFormat::Rgb24 {
        return Err(EncodeError::UnsupportedFormat(frame.format()));
    }
    if frame.size().is_empty() {
        return Err(EncodeError::Empty);
    }

    let width = frame.size().width;
    let height = frame.size().height;

    let mut used = [false; 256];
    for pixel in pixels(frame) {
        used[index256(pixel) as usize] = true;
    }

    out.extend_from_slice(b"\x1bPq");
    for (index, &is_used) in used.iter().enumerate() {
        if !is_used {
            continue;
        }
        // `index256` only ever selects `16..=255`, which `palette_rgb` covers.
        let Some(rgb) = palette_rgb(index as u8) else {
            continue;
        };
        let _ = write!(
            out,
            "#{};2;{};{};{}",
            index,
            scale100(rgb[0]),
            scale100(rgb[1]),
            scale100(rgb[2])
        );
    }

    for band in 0..height.div_ceil(BAND_HEIGHT) {
        if band > 0 {
            out.push(b'-');
        }
        let mut first_pass = true;
        for (index, &is_used) in used.iter().enumerate() {
            if !is_used {
                continue;
            }
            let values = column_values(frame, width, band, index as u8);
            if values.iter().all(|&value| value == 0) {
                continue;
            }
            if !first_pass {
                out.push(b'$');
            }
            first_pass = false;
            let _ = write!(out, "#{index}");
            emit_runs(out, &values);
        }
    }

    out.extend_from_slice(b"\x1b\\");
    Ok(())
}

/// The RGB triple of every pixel, in row order.
fn pixels(frame: &PixelFrame) -> impl Iterator<Item = [u8; 3]> + '_ {
    frame
        .data()
        .as_chunks::<3>()
        .0
        .iter()
        .map(|bytes| [bytes[0], bytes[1], bytes[2]])
}

/// The 6-bit column value for `index` in each column of one band: bit `row`
/// is set when the pixel at that row quantises to `index`. Rows past the
/// frame's height are off.
fn column_values(frame: &PixelFrame, width: u32, band: u32, index: u8) -> Vec<u8> {
    let data = frame.data();
    let height = frame.size().height;
    (0..width)
        .map(|x| {
            let mut value = 0u8;
            for row in 0..BAND_HEIGHT {
                let y = band * BAND_HEIGHT + row;
                if y >= height {
                    break;
                }
                let offset = (y as usize * width as usize + x as usize) * 3;
                if index256([data[offset], data[offset + 1], data[offset + 2]]) == index {
                    value |= 1 << row;
                }
            }
            value
        })
        .collect()
}

/// Writes `values` as sixel characters, run-length encoding runs of
/// [`RLE_MIN_RUN`] or more as `!count<char>`.
fn emit_runs(out: &mut Vec<u8>, values: &[u8]) {
    let mut start = 0;
    while start < values.len() {
        let mut end = start + 1;
        while end < values.len() && values[end] == values[start] {
            end += 1;
        }
        let run = end - start;
        let character = values[start] + 63;
        if run >= RLE_MIN_RUN {
            let _ = write!(out, "!{run}");
            out.push(character);
        } else {
            for _ in 0..run {
                out.push(character);
            }
        }
        start = end;
    }
}

/// An 8-bit channel on the DEC palette's 0–100 scale, rounded to nearest.
/// The result never exceeds 100, so a definition is always in range.
fn scale100(value: u8) -> u8 {
    ((u32::from(value) * 100 + 127) / 255) as u8
}

/// An encoder refuses input it cannot describe faithfully.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodeError {
    /// The frame is not RGB24; only three bytes per pixel are defined.
    UnsupportedFormat(PixelFormat),
    /// The frame has no pixels.
    Empty,
}

impl fmt::Display for EncodeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedFormat(format) => {
                write!(formatter, "the sixel encoder needs an RGB24 frame, not {format:?}")
            }
            Self::Empty => write!(formatter, "the sixel encoder needs a non-empty frame"),
        }
    }
}

impl std::error::Error for EncodeError {}

// A test may `expect` with a message; production code may not.
#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    fn rgb(width: u32, height: u32, data: Vec<u8>) -> PixelFrame {
        PixelFrame::new(frame::Size::new(width, height), PixelFormat::Rgb24, data).expect("a valid RGB frame")
    }

    #[test]
    fn scale100_maps_the_endpoints_and_the_midpoint() {
        assert_eq!(scale100(0), 0);
        assert_eq!(scale100(128), 50);
        assert_eq!(scale100(255), 100);
    }

    #[test]
    fn encode_into_matches_encode() {
        let frame = rgb(2, 2, vec![255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255]);
        let mut out = Vec::new();
        encode_into(&mut out, &frame).expect("an encoded frame");
        assert_eq!(out, encode(&frame).expect("an encoded frame"));
    }

    #[test]
    fn a_non_rgb24_frame_is_refused() {
        let frame = PixelFrame::new(frame::Size::new(1, 1), PixelFormat::Rgba32, vec![255, 0, 0, 255])
            .expect("a valid RGBA frame");
        assert_eq!(encode(&frame), Err(EncodeError::UnsupportedFormat(PixelFormat::Rgba32)));
    }

    #[test]
    fn an_empty_frame_is_refused() {
        let frame = rgb(0, 0, Vec::new());
        assert_eq!(encode(&frame), Err(EncodeError::Empty));
    }
}
