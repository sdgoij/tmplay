//! Conformance cases for the sixel encoder.
//!
//! Expected bytes are computed by hand from the DEC VT330/VT340 Graphics
//! Programming manual (EK-VT3XX-GP-002), not from the encoder: a band is
//! six pixel rows, a character is the column's 6-bit value offset by 63
//! (`?` = 0 through `~` = 63), `#Pc;2;R;G;B` defines a register on a
//! 0–100 scale, `$` starts the next colour pass over the same band and
//! `-` starts the next band. This is an integration test on purpose; it
//! exercises only the public surface the player uses.

// A test may `expect` with a message; production code may not.
#![allow(clippy::expect_used)]

use frame::{PixelFormat, Size, index256, palette_rgb};
use proptest::prelude::*;
use sixel::encode;

fn rgb(width: u32, height: u32, data: &[u8]) -> frame::Frame {
    frame::Frame::new(Size::new(width, height), PixelFormat::Rgb24, data.to_vec()).expect("a valid RGB frame")
}

#[test]
fn a_single_red_pixel_is_one_column_of_value_one() {
    // Red is xterm index 196, canonical RGB (255, 0, 0) -> 100, 0, 0.
    // One pixel at row 0 sets bit 0: value 1, character 63 + 1 = '@'.
    let stream = encode(&rgb(1, 1, &[255, 0, 0])).expect("an encoded frame");
    assert_eq!(stream, b"\x1bPq#196;2;100;0;0#196@\x1b\\");
}

#[test]
fn a_white_pixel_uses_the_top_cube_entry_at_full_scale() {
    let stream = encode(&rgb(1, 1, &[255, 255, 255])).expect("an encoded frame");
    assert_eq!(stream, b"\x1bPq#231;2;100;100;100#231@\x1b\\");
}

#[test]
fn a_grey_pixel_uses_the_grey_ramp_and_rounds_to_fifty() {
    // [128, 128, 128] quantises to index 244, whose canonical grey level
    // is 8 + 10 * 12 = 128, and 128 on a 0–100 scale rounds to 50.
    let stream = encode(&rgb(1, 1, &[128, 128, 128])).expect("an encoded frame");
    assert_eq!(stream, b"\x1bPq#244;2;50;50;50#244@\x1b\\");
}

#[test]
fn top_half_red_and_bottom_half_green_are_two_colour_passes() {
    // Rows 0–2 red set bits 0–2: value 7, character 63 + 7 = 'F'.
    // Rows 3–5 green set bits 3–5: value 56, character 63 + 56 = 'w'.
    // Passes run in ascending register order (46 before 196), joined by '$'.
    let frame = rgb(
        1,
        6,
        &[
            255, 0, 0, 255, 0, 0, 255, 0, 0, // red, rows 0–2
            0, 255, 0, 0, 255, 0, 0, 255, 0, // green, rows 3–5
        ],
    );
    let stream = encode(&frame).expect("an encoded frame");
    assert_eq!(stream, b"\x1bPq#46;2;0;100;0#196;2;100;0;0#46w$#196F\x1b\\");
}

fn solid(width: u32, height: u32, pixel: [u8; 3]) -> frame::Frame {
    let data: Vec<u8> = std::iter::repeat_n(pixel, (width * height) as usize)
        .flatten()
        .collect();
    rgb(width, height, &data)
}

#[test]
fn a_run_of_four_is_encoded_with_rle() {
    let stream = encode(&solid(4, 1, [255, 0, 0])).expect("an encoded frame");
    assert_eq!(stream, b"\x1bPq#196;2;100;0;0#196!4@\x1b\\");
}

#[test]
fn a_run_of_three_stays_literal() {
    // `!3@` is three bytes against three literal characters: no gain.
    let stream = encode(&solid(3, 1, [255, 0, 0])).expect("an encoded frame");
    assert_eq!(stream, b"\x1bPq#196;2;100;0;0#196@@@\x1b\\");
}

#[test]
fn a_seventh_row_starts_a_new_band_with_a_dash() {
    // Band 0 is six red rows: value 63, character 63 + 63 = '~'.
    // Band 1 holds one green pixel at row 0: value 1, character '@'.
    let mut data: Vec<u8> = std::iter::repeat_n([255u8, 0, 0], 6).flatten().collect();
    data.extend_from_slice(&[0, 255, 0]);
    let stream = encode(&rgb(1, 7, &data)).expect("an encoded frame");
    assert_eq!(stream, b"\x1bPq#46;2;0;100;0#196;2;100;0;0#196~-#46@\x1b\\");
}

#[test]
fn every_encode_redefines_its_palette() {
    let frame = rgb(1, 1, &[255, 0, 0]);
    let mut joined = encode(&frame).expect("an encoded frame");
    joined.extend_from_slice(&encode(&frame).expect("an encoded frame"));
    assert_eq!(
        joined.windows(12).filter(|window| *window == b"#196;2;100;0").count(),
        2
    );
}

/// The 0–100 scale, duplicated here so the decoder below stays a test of
/// the grammar rather than a re-import of the encoder's helper.
fn scale100(value: u8) -> u8 {
    ((u32::from(value) * 100 + 127) / 255) as u8
}

/// Decodes a stream written from the grammar, not from the encoder's
/// source: palette definitions, colour selection, RLE, `$` and `-`.
/// Returns the palette (0–100 triples) and the palette index of every
/// pixel, in row order.
fn decode(stream: &[u8], width: u32, height: u32) -> (Vec<Option<[u8; 3]>>, Vec<u8>) {
    let body = stream
        .strip_prefix(b"\x1bPq")
        .and_then(|rest| rest.strip_suffix(b"\x1b\\"))
        .expect("a framed DCS");
    let mut palette: Vec<Option<[u8; 3]>> = vec![None; 256];
    let mut grid = vec![None; (width * height) as usize];
    let mut current: Option<u8> = None;
    let mut band: u32 = 0;
    let mut x: u32 = 0;
    let mut i = 0;

    let number = |body: &[u8], i: &mut usize| -> u32 {
        let start = *i;
        while *i < body.len() && body[*i].is_ascii_digit() {
            *i += 1;
        }
        String::from_utf8_lossy(&body[start..*i]).parse().expect("a decimal")
    };
    let mut draw = |byte: u8, repeat: u32, current: Option<u8>, band: u32, x: &mut u32| {
        let value = byte - 63;
        for _ in 0..repeat {
            for row in 0..6u32 {
                let y = band * 6 + row;
                if y < height && value & (1 << row) != 0 {
                    grid[(y * width + *x) as usize] = current;
                }
            }
            *x += 1;
        }
    };

    while i < body.len() {
        match body[i] {
            b'#' => {
                i += 1;
                let first = number(body, &mut i);
                if body.get(i) == Some(&b';') {
                    // A definition: #Pc;2;R;G;B.
                    let mut fields = vec![first];
                    while body.get(i) == Some(&b';') {
                        i += 1;
                        fields.push(number(body, &mut i));
                    }
                    assert_eq!(fields.len(), 5, "a definition has five fields");
                    assert_eq!(fields[1], 2, "RGB definitions use type 2");
                    palette[fields[0] as usize] = Some([fields[2] as u8, fields[3] as u8, fields[4] as u8]);
                } else {
                    current = Some(first as u8);
                }
            }
            b'!' => {
                i += 1;
                let repeat = number(body, &mut i);
                let byte = body[i];
                i += 1;
                draw(byte, repeat, current, band, &mut x);
            }
            b'$' => {
                i += 1;
                x = 0;
            }
            b'-' => {
                i += 1;
                band += 1;
                x = 0;
            }
            63..=126 => {
                let byte = body[i];
                i += 1;
                draw(byte, 1, current, band, &mut x);
            }
            other => panic!("unexpected byte {other} in sixel data"),
        }
    }

    let indices = grid
        .into_iter()
        .map(|pixel| pixel.expect("every pixel is drawn once"))
        .collect();
    (palette, indices)
}

fn cases() -> impl Strategy<Value = ((u32, u32), Vec<u8>)> {
    (1u32..=16, 1u32..=12).prop_flat_map(|(width, height)| {
        (
            Just((width, height)),
            prop::collection::vec(any::<u8>(), (width * height * 3) as usize),
        )
    })
}

proptest! {
    #[test]
    fn every_frame_round_trips_through_the_grammar(((width, height), data) in cases()) {
        let frame = rgb(width, height, &data);
        let stream = encode(&frame).expect("an encoded frame");

        prop_assert!(stream.starts_with(b"\x1bPq"));
        prop_assert!(stream.ends_with(b"\x1b\\"));
        // No control byte inside the data, and only grammar bytes.
        for &byte in &stream[3..stream.len() - 2] {
            prop_assert!(
                matches!(byte, b'#' | b'-' | b'$' | b'!' | b';' | b'0'..=b'9' | 63..=126),
                "byte {byte}"
            );
        }

        let (palette, indices) = decode(&stream, width, height);
        for (pixel, index) in data.as_chunks::<3>().0.iter().zip(indices) {
            let expected = index256([pixel[0], pixel[1], pixel[2]]);
            prop_assert_eq!(index, expected);
            let rgb = palette_rgb(expected).expect("a canonical colour");
            prop_assert_eq!(
                palette[expected as usize],
                Some([scale100(rgb[0]), scale100(rgb[1]), scale100(rgb[2])])
            );
        }
    }
}
