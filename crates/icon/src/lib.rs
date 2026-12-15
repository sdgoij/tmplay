//! The icon's pixels, drawn rather than shipped.
//!
//! The repository has no binary image asset. The same integer geometry is
//! rendered at every size: the window front end hands [`rgba`] to X11, the
//! Windows build script encodes [`ico`] and embeds it as the executable's icon
//! resource (which GPUI loads for its window class), and tests check the
//! drawing without a screen.
//!
//! The crate has no dependencies, because a build script compiles it. The
//! geometry is integer fixed-point with 4x4 supersampling, so no float enters
//! the workspace's float-free rule and every platform's build produces the
//! same bytes.

/// The size of the window icon, in pixels.
pub const SIZE: usize = 64;

/// The design square the geometry is expressed in; drawing scales into it.
const DESIGN: i64 = 64;
/// Sub-samples per axis for anti-aliasing.
const SAMPLES: i64 = 4;
/// The sample grid per pixel.
const TOTAL_SAMPLES: i64 = SAMPLES * SAMPLES;

/// The icon's background: deep slate.
const BACKGROUND: [u8; 3] = [0x10, 0x18, 0x22];
/// The play arrow and the played part of the progress bar.
const ACCENT: [u8; 3] = [0x22, 0xD3, 0xEE];
/// The rest of the progress bar.
const TRACK: [u8; 3] = [0x33, 0x41, 0x55];

/// The icon's pixels at `size`, as straight RGBA.
pub fn rgba(size: usize) -> Vec<u8> {
    let mut rgba = vec![0u8; size * size * 4];
    let size = i64::try_from(size).unwrap_or(0);
    if size == 0 {
        return rgba;
    }

    // Every design coordinate is scaled by this, so shape tests are integer
    // inequalities. The largest square is 64 * 1024; its square fits in i64.
    let scale = size * SAMPLES;
    let side = usize::try_from(size).unwrap_or(0);
    for y in 0..size {
        for x in 0..size {
            let mut colour = [0u32; 3];
            let mut covered = 0i64;
            for sy in 0..SAMPLES {
                for sx in 0..SAMPLES {
                    // The sample at (x + (sx + 0.5) / SAMPLES) in design
                    // space, multiplied by `scale`; the half-sample keeps the
                    // grid centred in each pixel.
                    let px = ((x * SAMPLES + sx) * 2 + 1) * DESIGN;
                    let py = ((y * SAMPLES + sy) * 2 + 1) * DESIGN;
                    let sample_scale = scale * 2;
                    if !inside_rounded_square(px, py, sample_scale) {
                        continue;
                    }
                    covered += 1;
                    let paint = sample_colour(px, py, sample_scale);
                    for (channel, value) in paint.iter().enumerate() {
                        colour[channel] += u32::from(*value);
                    }
                }
            }
            if covered == 0 {
                continue;
            }
            let offset = (usize::try_from(y).unwrap_or(0) * side + usize::try_from(x).unwrap_or(0)) * 4;
            let covered_u32 = u32::try_from(covered).unwrap_or(1);
            for (channel, sum) in colour.iter().enumerate() {
                rgba[offset + channel] = ((*sum + covered_u32 / 2) / covered_u32) as u8;
            }
            rgba[offset + 3] = ((covered * 255 + TOTAL_SAMPLES / 2) / TOTAL_SAMPLES).clamp(0, 255) as u8;
        }
    }
    rgba
}

/// The colour a covered sample paints, with later shapes over earlier ones.
fn sample_colour(x: i64, y: i64, scale: i64) -> [u8; 3] {
    if inside_triangle(x, y, scale) {
        return ACCENT;
    }
    if inside_progress(x, y, scale, 14, 34) {
        return ACCENT;
    }
    if inside_progress(x, y, scale, 14, 50) {
        return TRACK;
    }
    BACKGROUND
}

/// A rounded rectangle in design units.
struct RoundedRect {
    x0: i64,
    y0: i64,
    x1: i64,
    y1: i64,
    radius: i64,
}

/// The rounded square that clips the whole icon.
fn inside_rounded_square(x: i64, y: i64, scale: i64) -> bool {
    let rect = RoundedRect {
        x0: 0,
        y0: 0,
        x1: DESIGN,
        y1: DESIGN,
        radius: 12,
    };
    inside_rounded_rect(x, y, scale, &rect)
}

/// The progress bar, from `x0` to `x1` in design units, with a pill end.
fn inside_progress(x: i64, y: i64, scale: i64, x0: i64, x1: i64) -> bool {
    let rect = RoundedRect {
        x0,
        y0: 48,
        x1,
        y1: 54,
        radius: 3,
    };
    inside_rounded_rect(x, y, scale, &rect)
}

/// Whether a point is inside a rounded rectangle, by clamping into the inner
/// rect and checking the radius of the corner circle.
fn inside_rounded_rect(x: i64, y: i64, scale: i64, rect: &RoundedRect) -> bool {
    let (left, top, right, bottom) = (rect.x0 * scale, rect.y0 * scale, rect.x1 * scale, rect.y1 * scale);
    if x < left || x > right || y < top || y > bottom {
        return false;
    }
    let inset = rect.radius * scale;
    let cx = x.clamp(left + inset, right - inset);
    let cy = y.clamp(top + inset, bottom - inset);
    let dx = x - cx;
    let dy = y - cy;
    dx * dx + dy * dy <= inset * inset
}

/// Whether a point is inside the play arrow: (23, 15), (23, 41), (47, 28).
fn inside_triangle(x: i64, y: i64, scale: i64) -> bool {
    let point = (x, y);
    let a = (23 * scale, 15 * scale);
    let b = (23 * scale, 41 * scale);
    let c = (47 * scale, 28 * scale);
    let d1 = cross(a, b, point);
    let d2 = cross(b, c, point);
    let d3 = cross(c, a, point);
    let has_negative = d1 < 0 || d2 < 0 || d3 < 0;
    let has_positive = d1 > 0 || d2 > 0 || d3 > 0;
    !(has_negative && has_positive)
}

/// The z component of `(b - a) x (p - a)`.
fn cross(a: (i64, i64), b: (i64, i64), p: (i64, i64)) -> i64 {
    (b.0 - a.0) * (p.1 - a.1) - (b.1 - a.1) * (p.0 - a.0)
}

/// Encodes the icon as a Windows ICO at each requested pixel size.
///
/// Each image is an uncompressed 32-bit bottom-up DIB, which every Windows
/// version reads; the alpha channel carries the rounded corners.
///
/// `build.rs` includes this crate and calls the encoder; in the library only a
/// test needs it, so it is allowed to be dead here.
pub fn ico(sizes: &[usize]) -> Vec<u8> {
    let images: Vec<(usize, Vec<u8>)> = sizes
        .iter()
        .map(|&size| {
            assert!(size <= 256, "an ICO dimension is one byte, up to 256");
            (size, dib(size, &rgba(size)))
        })
        .collect();

    let mut out = Vec::new();
    out.extend_from_slice(&0u16.to_le_bytes()); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // type: icon
    out.extend_from_slice(&(images.len() as u16).to_le_bytes());

    // The entries name their payloads by absolute offset, so it is computed
    // from the header size before any image is appended.
    let mut offset = 6 + 16 * images.len();
    for (size, image) in &images {
        let dimension = if *size == 256 { 0 } else { *size as u8 };
        out.push(dimension);
        out.push(dimension);
        out.push(0); // palette entries
        out.push(0); // reserved
        out.extend_from_slice(&1u16.to_le_bytes()); // planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
        out.extend_from_slice(&(image.len() as u32).to_le_bytes());
        out.extend_from_slice(&(offset as u32).to_le_bytes());
        offset += image.len();
    }

    for (_, image) in images {
        out.extend_from_slice(&image);
    }
    out
}

/// One uncompressed 32-bit image, header first.
fn dib(size: usize, rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&40u32.to_le_bytes()); // BITMAPINFOHEADER
    out.extend_from_slice(&(size as i32).to_le_bytes());
    out.extend_from_slice(&((size * 2) as i32).to_le_bytes()); // colour rows and mask
    out.extend_from_slice(&1u16.to_le_bytes()); // planes
    out.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
    out.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    out.extend_from_slice(&((size * size * 4) as u32).to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes()); // horizontal resolution
    out.extend_from_slice(&0i32.to_le_bytes()); // vertical resolution
    out.extend_from_slice(&0u32.to_le_bytes()); // colours in the palette
    out.extend_from_slice(&0u32.to_le_bytes()); // colours that matter

    // The colour rows run bottom-up, and their channels are BGRA.
    for y in (0..size).rev() {
        for x in 0..size {
            let offset = (y * size + x) * 4;
            out.push(rgba[offset + 2]);
            out.push(rgba[offset + 1]);
            out.push(rgba[offset]);
            out.push(rgba[offset + 3]);
        }
    }

    // The AND mask is one bit per pixel padded to four bytes; all zero leaves
    // the decision to the alpha channel.
    let mask_row = size.div_ceil(32) * 4;
    out.resize(out.len() + mask_row * size, 0);
    out
}

#[cfg(test)]
mod tests {
    // A test may `expect` with a message; production code may not.
    #![allow(clippy::expect_used)]
    use super::*;

    fn pixel(icon: &[u8], x: usize, y: usize) -> [u8; 4] {
        let offset = (y * SIZE + x) * 4;
        [icon[offset], icon[offset + 1], icon[offset + 2], icon[offset + 3]]
    }

    #[test]
    fn the_icon_is_a_square_of_rgba_pixels() {
        let icon = rgba(SIZE);
        assert_eq!(icon.len(), SIZE * SIZE * 4);
    }

    #[test]
    fn the_corners_are_rounded_and_the_middle_is_painted() {
        let icon = rgba(SIZE);

        assert_eq!(pixel(&icon, 0, 0)[3], 0, "a corner is transparent");
        assert_eq!(pixel(&icon, SIZE - 1, 0)[3], 0, "a corner is transparent");
        let edge = pixel(&icon, 3, 3)[3];
        assert!(edge > 0 && edge < 255, "the rounded edge is anti-aliased, got {edge}");
        assert_eq!(pixel(&icon, SIZE / 2, SIZE / 2)[3], 255, "the middle is opaque");
    }

    #[test]
    fn the_play_arrow_and_the_played_bar_are_accent_coloured() {
        let icon = rgba(SIZE);

        assert_eq!(pixel(&icon, 32, 32)[..3], ACCENT, "the arrow's middle");
        assert_eq!(pixel(&icon, 24, 51)[..3], ACCENT, "the played part of the bar");
        assert!(pixel(&icon, 24, 51)[3] == 255);
    }

    #[test]
    fn the_background_and_the_unplayed_bar_have_their_own_colours() {
        let icon = rgba(SIZE);

        let background = pixel(&icon, 4, 32);
        assert_eq!(background[3], 255);
        assert_eq!(background[..3], BACKGROUND);

        let track = pixel(&icon, 44, 51);
        assert_eq!(track[3], 255);
        assert_eq!(track[..3], TRACK);
    }

    #[test]
    fn the_icon_can_be_drawn_at_another_size() {
        let icon = rgba(16);
        assert_eq!(icon.len(), 16 * 16 * 4);
        assert_eq!(icon[3], 0, "the top-left corner stays transparent");
        let middle = (8 * 16 + 8) * 4;
        assert_eq!(icon[middle + 3], 255, "the middle is opaque");
    }

    #[test]
    fn the_ico_has_one_entry_per_size() {
        let sizes = [16usize, 32, 48, 64, 256];
        let bytes = ico(&sizes);

        assert_eq!(&bytes[..4], &[0, 0, 1, 0], "ICO header");
        assert_eq!(u16::from_le_bytes([bytes[4], bytes[5]]) as usize, sizes.len());

        let mut end = 6 + 16 * sizes.len();
        for (index, size) in sizes.iter().enumerate() {
            let entry = 6 + index * 16;
            let dimension = if *size == 256 { 0 } else { *size as u8 };
            assert_eq!((bytes[entry], bytes[entry + 1]), (dimension, dimension));
            assert_eq!(u16::from_le_bytes([bytes[entry + 4], bytes[entry + 5]]), 1);
            assert_eq!(u16::from_le_bytes([bytes[entry + 6], bytes[entry + 7]]), 32);

            let length = u32::from_le_bytes(bytes[entry + 8..entry + 12].try_into().expect("length"));
            let offset = u32::from_le_bytes(bytes[entry + 12..entry + 16].try_into().expect("offset")) as usize;
            assert_eq!(offset, end, "the payloads follow the entries in order");
            assert_eq!(
                u32::from_le_bytes(bytes[offset..offset + 4].try_into().expect("header")),
                40,
                "a BITMAPINFOHEADER"
            );
            assert_eq!(
                i32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().expect("width")),
                *size as i32
            );

            end += length as usize;
        }
        assert_eq!(end, bytes.len(), "no trailing bytes");
    }
}
