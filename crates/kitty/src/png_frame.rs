//! PNG (`f=100`) encoding for the kitty graphics protocol.
//!
//! The terminal decodes the PNG itself, so the client only has to produce a
//! valid file. The `png` crate's fast deflate plus adaptive filtering keeps the
//! encode near zlib level 1 while the filters cut the payload, which is what
//! the wire budget needs at a large window.

use crate::EncodeError;

/// Encodes an RGB24 buffer as a PNG file for `f=100`.
///
/// `rgb` is tightly packed, three bytes per pixel, `width * height * 3` bytes.
pub fn encode(width: u32, height: u32, rgb: &[u8]) -> Result<Vec<u8>, EncodeError> {
    let mut out = Vec::new();
    encode_into(&mut out, width, height, rgb)?;
    Ok(out)
}

/// The same, writing into a buffer whose capacity is reused between frames.
pub fn encode_into(out: &mut Vec<u8>, width: u32, height: u32, rgb: &[u8]) -> Result<(), EncodeError> {
    let expected = usize::try_from(width)
        .ok()
        .and_then(|width| {
            usize::try_from(height)
                .ok()
                .and_then(|height| width.checked_mul(height))
        })
        .and_then(|pixels| pixels.checked_mul(3));
    if expected != Some(rgb.len()) {
        return Err(EncodeError::DataLength {
            expected: expected.unwrap_or(0),
            actual: rgb.len(),
        });
    }

    out.clear();
    let mut encoder = png::Encoder::new(&mut *out, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    // `Fast` uses the PNG-specific ultra-fast deflate with adaptive filtering:
    // a real ratio at a cost near zlib level 1.
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header().map_err(rejected)?;
    writer.write_image_data(rgb).map_err(rejected)?;
    writer.finish().map_err(rejected)?;
    Ok(())
}

fn rejected(error: png::EncodingError) -> EncodeError {
    EncodeError::Png {
        message: error.to_string(),
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn a_short_buffer_is_refused() {
        let error = encode(2, 2, &[0; 11]).expect_err("a short frame");
        assert_eq!(
            error,
            EncodeError::DataLength {
                expected: 12,
                actual: 11
            }
        );
    }

    #[test]
    fn the_file_starts_with_the_signature() {
        let png = encode(2, 2, &[0; 12]).expect("a PNG");
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    }

    #[test]
    fn the_header_carries_the_geometry_and_pixel_format() {
        let png = encode(3, 2, &[7; 18]).expect("a PNG");
        let reader = png::Decoder::new(std::io::Cursor::new(&png))
            .read_info()
            .expect("a PNG header");
        let info = reader.info();
        assert_eq!((info.width, info.height), (3, 2));
        assert_eq!(info.color_type, png::ColorType::Rgb);
        assert_eq!(info.bit_depth, png::BitDepth::Eight);
    }

    #[test]
    fn into_appends_nothing_to_an_existing_buffer() {
        let mut out = vec![1, 2, 3];
        encode_into(&mut out, 2, 2, &[0; 12]).expect("a PNG");
        assert_eq!(&out[..8], b"\x89PNG\r\n\x1a\n", "the buffer is cleared first");
    }
}
