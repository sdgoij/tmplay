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
//! DCS per frame, a palette of at most 256 registers chosen per frame by
//! median cut, and run-length encoding for repeated columns. The raster
//! attributes command `"1;1;width;height` declares square pixels and the
//! image extent: terminals that default to the VT340's 2:1 pixel aspect
//! (Windows Terminal) would otherwise draw the frame twice as tall. There is
//! no compression, chunking or delete command in sixel; the caller owns the
//! terminal lifecycle and repaints from the cursor.
//!
//! The caller owns the terminal lifecycle. This crate never writes.

use std::fmt;

use frame::{Frame as PixelFrame, PixelFormat};

/// Pixels in one sixel band.
pub const BAND_HEIGHT: u32 = 6;

/// The first run length worth the `!count` prefix: `!4@` is three bytes
/// against four literal characters; a run of three gains nothing.
const RLE_MIN_RUN: usize = 4;

/// The most palette registers a sixel image can define.
const MAX_COLORS: usize = 256;

/// Each channel is bucketed to five bits for the histogram and median cut:
/// 32^3 bins, 128 KiB of counters.
const HIST_SIDE: usize = 32;
const HIST_SIZE: usize = HIST_SIDE * HIST_SIDE * HIST_SIDE;

/// Encodes `frame` as one sixel DCS.
///
/// The frame must be RGB24 and non-empty. The palette is built from the frame
/// with a median cut over a 5-bit RGB histogram and each register is defined
/// from the average of the pixels assigned to it, on the DEC 0–100 scale. A
/// height that is not a multiple of six is padded with off-pixels in the last
/// band.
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

    let width = frame.size().width as usize;
    let height = frame.size().height as usize;

    // Histogram in 5-bit RGB bins.
    let mut counts = vec![0u32; HIST_SIZE];
    for chunk in frame.data().as_chunks::<3>().0 {
        counts[bin(chunk[0], chunk[1], chunk[2])] += 1;
    }

    let boxes = median_cut(&counts);
    let palette_len = boxes.len();
    let mut bin_palette = vec![0u8; HIST_SIZE];
    for (index, region) in boxes.iter().enumerate() {
        let frame_index = index as u8;
        for r in region.r0..region.r1 {
            for g in region.g0..region.g1 {
                for b in region.b0..region.b1 {
                    let at = (r << 10) | (g << 5) | b;
                    if counts[at] != 0 {
                        bin_palette[at] = frame_index;
                    }
                }
            }
        }
    }

    // Map every pixel once and collect exact sums for the register colours.
    let pixel_count = width * height;
    let mut indices = vec![0u8; pixel_count];
    let mut sums = vec![[0u64; 3]; palette_len];
    let mut color_counts = vec![0u32; palette_len];
    for (chunk, slot) in frame.data().as_chunks::<3>().0.iter().zip(indices.iter_mut()) {
        let mapped = bin_palette[bin(chunk[0], chunk[1], chunk[2])];
        *slot = mapped;
        let at = mapped as usize;
        sums[at][0] += u64::from(chunk[0]);
        sums[at][1] += u64::from(chunk[1]);
        sums[at][2] += u64::from(chunk[2]);
        color_counts[at] = color_counts[at].saturating_add(1);
    }

    // Raster attributes: square pixels and the image extent. Terminals built
    // on the VT340 default (Windows Terminal) otherwise assume 2:1 pixels.
    out.extend_from_slice(b"\x1bPq\"1;1;");
    push_u32(out, frame.size().width);
    out.push(b';');
    push_u32(out, frame.size().height);

    for (index, (sum, &count)) in sums.iter().zip(&color_counts).enumerate() {
        if count == 0 {
            continue;
        }
        let count64 = u64::from(count);
        let channel = |value: u64| ((value + count64 / 2) / count64) as u8;
        out.push(b'#');
        push_u32(out, index as u32);
        out.extend_from_slice(b";2;");
        push_u32(out, u32::from(scale100(channel(sum[0]))));
        out.push(b';');
        push_u32(out, u32::from(scale100(channel(sum[1]))));
        out.push(b';');
        push_u32(out, u32::from(scale100(channel(sum[2]))));
    }

    // One mask row per palette register and band: bit `row` of column `x`
    // is set when that pixel belongs to the register.
    let mut masks = vec![0u8; palette_len * width];
    let mut seen = vec![false; palette_len];
    let mut last = vec![0usize; palette_len];
    for band in 0..height.div_ceil(BAND_HEIGHT as usize) {
        seen.fill(false);
        for row in 0..BAND_HEIGHT as usize {
            let y = band * BAND_HEIGHT as usize + row;
            if y >= height {
                break;
            }
            let base = y * width;
            let bit = 1u8 << row;
            for (x, &value) in indices[base..base + width].iter().enumerate() {
                let at = value as usize;
                masks[at * width + x] |= bit;
                if !seen[at] {
                    seen[at] = true;
                    last[at] = x;
                } else if x > last[at] {
                    last[at] = x;
                }
            }
        }

        if band > 0 {
            out.push(b'-');
        }
        let mut first_pass = true;
        for (at, &present) in seen.iter().enumerate() {
            if !present {
                continue;
            }
            if first_pass {
                first_pass = false;
            } else {
                out.push(b'$');
            }
            out.push(b'#');
            push_u32(out, at as u32);
            let end = last[at] + 1;
            let mask = &mut masks[at * width..at * width + end];
            emit_runs(out, mask);
            mask.fill(0);
        }
    }

    out.extend_from_slice(b"\x1b\\");
    Ok(())
}

/// A half-open 5-bit RGB box produced by the median cut.
#[derive(Debug, Clone, Copy)]
struct Region {
    r0: usize,
    r1: usize,
    g0: usize,
    g1: usize,
    b0: usize,
    b1: usize,
    count: u32,
    unsplittable: bool,
}

fn bin(r: u8, g: u8, b: u8) -> usize {
    ((usize::from(r >> 3)) << 10) | ((usize::from(g >> 3)) << 5) | usize::from(b >> 3)
}

/// Boxes the populated histogram bins into at most [`MAX_COLORS`] regions by
/// repeatedly splitting the most populous splittable box at the median of its
/// longest axis. The resulting regions are ordered by their lower corner so
/// the palette is deterministic.
fn median_cut(counts: &[u32]) -> Vec<Region> {
    let mut boxes = vec![Region {
        r0: 0,
        r1: HIST_SIDE,
        g0: 0,
        g1: HIST_SIDE,
        b0: 0,
        b1: HIST_SIDE,
        count: counts.iter().copied().sum(),
        unsplittable: false,
    }];

    while boxes.len() < MAX_COLORS {
        let Some(best) = boxes
            .iter()
            .enumerate()
            .filter(|(_, region)| !region.unsplittable)
            .max_by_key(|(_, region)| region.count)
            .map(|(index, _)| index)
        else {
            break;
        };

        let region = boxes[best];
        let mut r_slice = [0u32; HIST_SIDE];
        let mut g_slice = [0u32; HIST_SIDE];
        let mut b_slice = [0u32; HIST_SIDE];
        let (mut r_lo, mut r_hi) = (HIST_SIDE, 0usize);
        let (mut g_lo, mut g_hi) = (HIST_SIDE, 0usize);
        let (mut b_lo, mut b_hi) = (HIST_SIDE, 0usize);
        let mut total = 0u32;
        for r in region.r0..region.r1 {
            for g in region.g0..region.g1 {
                for b in region.b0..region.b1 {
                    let count = counts[(r << 10) | (g << 5) | b];
                    if count == 0 {
                        continue;
                    }
                    total += count;
                    r_slice[r] += count;
                    g_slice[g] += count;
                    b_slice[b] += count;
                    r_lo = r_lo.min(r);
                    r_hi = r_hi.max(r);
                    g_lo = g_lo.min(g);
                    g_hi = g_hi.max(g);
                    b_lo = b_lo.min(b);
                    b_hi = b_hi.max(b);
                }
            }
        }

        let r_range = r_hi.saturating_sub(r_lo);
        let g_range = g_hi.saturating_sub(g_lo);
        let b_range = b_hi.saturating_sub(b_lo);
        if total == 0 || (r_range == 0 && g_range == 0 && b_range == 0) {
            boxes[best].unsplittable = true;
            continue;
        }

        let (lo, hi, axis) = if r_range >= g_range && r_range >= b_range {
            (r_lo, r_hi, 0)
        } else if g_range >= b_range {
            (g_lo, g_hi, 1)
        } else {
            (b_lo, b_hi, 2)
        };
        let slice = match axis {
            0 => &r_slice,
            1 => &g_slice,
            _ => &b_slice,
        };
        let mut cumulative = 0u32;
        let mut split_at = hi;
        for (coordinate, &weight) in slice.iter().enumerate().take(hi + 1).skip(lo) {
            cumulative += weight;
            if u64::from(cumulative) * 2 >= u64::from(total) {
                split_at = coordinate;
                break;
            }
        }
        let mid = split_at.clamp(lo + 1, hi);

        let mut left = region;
        left.r0 = r_lo;
        left.r1 = r_hi + 1;
        left.g0 = g_lo;
        left.g1 = g_hi + 1;
        left.b0 = b_lo;
        left.b1 = b_hi + 1;
        let mut right = left;
        let left_count: u32 = match axis {
            0 => r_slice[r_lo..mid].iter().sum(),
            1 => g_slice[g_lo..mid].iter().sum(),
            _ => b_slice[b_lo..mid].iter().sum(),
        };
        match axis {
            0 => {
                left.r1 = mid;
                right.r0 = mid;
            }
            1 => {
                left.g1 = mid;
                right.g0 = mid;
            }
            _ => {
                left.b1 = mid;
                right.b0 = mid;
            }
        }
        left.count = left_count.min(total);
        right.count = total.saturating_sub(left.count);
        left.unsplittable = false;
        right.unsplittable = false;
        boxes[best] = left;
        boxes.push(right);
    }

    boxes.sort_by_key(|region| (region.r0, region.g0, region.b0, region.r1, region.g1, region.b1));
    boxes
}

/// Writes `values` as sixel characters, run-length encoding runs of
/// [`RLE_MIN_RUN`] or more as `!count<char>`.
fn emit_runs(out: &mut Vec<u8>, values: &[u8]) {
    let mut start = 0;
    while start < values.len() {
        let value = values[start];
        let mut end = start + 1;
        while end < values.len() && values[end] == value {
            end += 1;
        }
        let run = end - start;
        let character = value + 63;
        if run >= RLE_MIN_RUN {
            out.push(b'!');
            push_u32(out, run as u32);
            out.push(character);
        } else {
            for _ in 0..run {
                out.push(character);
            }
        }
        start = end;
    }
}

/// Appends a decimal number without going through `fmt`.
fn push_u32(out: &mut Vec<u8>, mut value: u32) {
    if value == 0 {
        out.push(b'0');
        return;
    }
    let mut digits = [0u8; 10];
    let mut len = 0;
    while value > 0 {
        digits[len] = b'0' + (value % 10) as u8;
        value /= 10;
        len += 1;
    }
    for &digit in digits[..len].iter().rev() {
        out.push(digit);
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
