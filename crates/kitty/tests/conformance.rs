//! Conformance cases for the kitty graphics encoder.
//!
//! Expected bytes come from the protocol specification, not from the encoder:
//! <https://sw.kovidgoyal.net/kitty/graphics-protocol/>. This is an integration
//! test on purpose; it exercises only the public surface the player uses.

// A test may `expect` with a message; production code may not.
#![allow(clippy::expect_used)]

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use kitty::{
    Compression, EncodeError, Encoder, Format, Frame, ImageId, MAX_CHUNK, Placement, PlacementId, Quiet, SUPPORT_ID,
};
use proptest::prelude::*;

/// Splits a stream into `(control, payload)` pairs. This is the inverse of the
/// encoder, written from the protocol's grammar rather than from the encoder's
/// source.
fn apcs(stream: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut result = Vec::new();
    let mut rest = stream;

    while let Some(start) = rest.windows(3).position(|window| window == b"\x1b_G") {
        rest = &rest[start + 3..];
        let Some(end) = rest.windows(2).position(|window| window == b"\x1b\\") else {
            break;
        };
        let apc = &rest[..end];
        let Some(semicolon) = apc.iter().position(|&byte| byte == b';') else {
            break;
        };
        let control = String::from_utf8(apc[..semicolon].to_vec()).expect("ASCII control data");
        result.push((control, apc[semicolon + 1..].to_vec()));
        rest = &rest[end + 2..];
    }

    result
}

fn value<'a>(control: &'a str, key: &str) -> Option<&'a str> {
    control.split(',').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        (name == key).then_some(value)
    })
}

fn gradient(width: u32, height: u32) -> Vec<u8> {
    (0..width as usize * height as usize)
        .flat_map(|index| [index as u8, (index >> 8) as u8, (index >> 16) as u8])
        .collect()
}

#[test]
fn a_one_pixel_rgb_frame_has_the_documented_shape() {
    let stream = Encoder::new()
        .transmit_and_display(
            ImageId::new(1).expect("a non-zero id"),
            Frame::new(1, 1, Format::Rgb24, &[255, 0, 0]),
            Placement::default(),
            Compression::None,
            Quiet::SuppressAll,
        )
        .expect("an encoded frame");

    assert_eq!(stream, b"\x1b_Ga=T,f=24,s=1,v=1,i=1,m=0,q=2;/wAA\x1b\\");
}

#[test]
fn placement_keys_are_written_in_a_stable_order() {
    let placement = Placement::new()
        .with_id(PlacementId::new(3).expect("a non-zero id"))
        .cells(80, 24)
        .stay()
        .z_index(-1)
        .transient();

    let stream = Encoder::new()
        .transmit_and_display(
            ImageId::new(1).expect("a non-zero id"),
            Frame::new(1, 1, Format::Rgb24, &[255, 0, 0]),
            placement,
            Compression::None,
            Quiet::SuppressAll,
        )
        .expect("an encoded frame");

    assert!(stream.starts_with(b"\x1b_Ga=T,f=24,s=1,v=1,i=1,p=3,c=80,r=24,C=1,z=-1,N=1,m=0,q=2;"));
}

#[test]
fn a_large_frame_is_chunked_and_reassembles() {
    let data = gradient(100, 100);
    let stream = Encoder::new()
        .transmit_and_display(
            ImageId::new(7).expect("a non-zero id"),
            Frame::new(100, 100, Format::Rgb24, &data),
            Placement::default(),
            Compression::None,
            Quiet::SuppressAll,
        )
        .expect("an encoded frame");

    let parts = apcs(&stream);
    assert!(parts.len() > 1);

    for (index, (control, payload)) in parts.iter().enumerate() {
        assert!(payload.len() <= MAX_CHUNK);
        if index + 1 < parts.len() {
            assert_eq!(payload.len() % 4, 0);
        }
        let expected_more = if index + 1 < parts.len() { "1" } else { "0" };
        assert_eq!(value(control, "m"), Some(expected_more));

        if index == 0 {
            assert_eq!(value(control, "a"), Some("T"));
            assert_eq!(value(control, "f"), Some("24"));
            assert_eq!(value(control, "s"), Some("100"));
            assert_eq!(value(control, "v"), Some("100"));
            assert_eq!(value(control, "i"), Some("7"));
        } else {
            assert_eq!(value(control, "a"), None);
            assert_eq!(value(control, "f"), None);
            assert_eq!(value(control, "i"), None);
            assert_eq!(value(control, "q"), Some("2"));
        }
    }

    let encoded: String = parts
        .iter()
        .map(|(_, payload)| std::str::from_utf8(payload).expect("base64 is ASCII"))
        .collect();
    assert_eq!(STANDARD.decode(encoded).expect("base64"), data);
}

#[test]
fn a_zlib_payload_round_trips() {
    let data = gradient(4, 4);
    let stream = Encoder::new()
        .transmit_and_display(
            ImageId::new(1).expect("a non-zero id"),
            Frame::new(4, 4, Format::Rgb24, &data),
            Placement::default(),
            Compression::Zlib { level: 1 },
            Quiet::SuppressAll,
        )
        .expect("an encoded frame");

    let parts = apcs(&stream);
    assert_eq!(value(&parts[0].0, "o"), Some("z"));

    let encoded: String = parts
        .iter()
        .map(|(_, payload)| std::str::from_utf8(payload).expect("base64 is ASCII"))
        .collect();
    let compressed = STANDARD.decode(encoded).expect("base64");
    let raw = miniz_oxide::inflate::decompress_to_vec_zlib(&compressed).expect("zlib");
    assert_eq!(raw, data);
}

#[test]
fn a_compressed_png_carries_its_size() {
    let png = b"\x89PNG\r\n\x1a\nfake";
    let stream = Encoder::new()
        .transmit(
            ImageId::new(1).expect("a non-zero id"),
            Frame::new(0, 0, Format::Png, png),
            Compression::Zlib { level: 1 },
            Quiet::SuppressAll,
        )
        .expect("an encoded frame");

    let parts = apcs(&stream);
    assert_eq!(value(&parts[0].0, "f"), Some("100"));
    assert_eq!(value(&parts[0].0, "o"), Some("z"));
    assert_eq!(value(&parts[0].0, "S"), Some("12"));
}

#[test]
fn a_payload_that_is_not_a_png_is_refused() {
    let error = Encoder::new().transmit(
        ImageId::new(1).expect("a non-zero id"),
        Frame::new(0, 0, Format::Png, b"not a png"),
        Compression::None,
        Quiet::SuppressAll,
    );
    assert_eq!(error, Err(EncodeError::NotPng));
}

#[test]
fn a_raw_payload_of_the_wrong_length_is_refused() {
    let error = Encoder::new().transmit(
        ImageId::new(1).expect("a non-zero id"),
        Frame::new(2, 2, Format::Rgb24, &[0; 3]),
        Compression::None,
        Quiet::SuppressAll,
    );
    assert_eq!(
        error,
        Err(EncodeError::DataLength {
            expected: 12,
            actual: 3
        })
    );
}

#[test]
fn delete_names_the_image_and_frees_its_data() {
    let id = ImageId::new(7).expect("a non-zero id");
    assert_eq!(
        Encoder::new().delete(id, true, Quiet::SuppressAll),
        b"\x1b_Ga=d,d=I,i=7,q=2\x1b\\"
    );
    assert_eq!(
        Encoder::delete_all(true, Quiet::SuppressAll),
        b"\x1b_Ga=d,d=A,q=2\x1b\\"
    );
}

#[test]
fn the_support_query_is_the_specifications_example() {
    assert_eq!(Encoder::support_query(), b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\");
    assert_eq!(SUPPORT_ID, 31);
}

#[test]
fn a_feature_query_names_the_action_and_the_keys() {
    let id = ImageId::new(7).expect("a non-zero id");
    assert_eq!(
        Encoder::feature_query(id, 'T', "U=1,C=1"),
        b"\x1b_Ga=q,i=7,e=T,U=1,C=1\x1b\\"
    );
}

#[test]
fn ids_start_at_one_and_never_allocate_zero() {
    let mut encoder = Encoder::new();
    assert_eq!(encoder.allocate().get(), 1);
    assert_eq!(encoder.allocate().get(), 2);
}

proptest! {
    #[test]
    fn every_chunked_frame_reassembles(
        width in 1u32..48,
        height in 1u32..48,
        seed in any::<u8>(),
        zlib in any::<bool>(),
    ) {
        let data: Vec<u8> = (0..width as usize * height as usize)
            .flat_map(|index| {
                let value = (index as u8).wrapping_add(seed);
                [value, value.wrapping_add(1), value.wrapping_add(2)]
            })
            .collect();
        let compression = if zlib {
            Compression::Zlib { level: 1 }
        } else {
            Compression::None
        };

        let stream = Encoder::new()
            .transmit(
                ImageId::new(1).expect("a non-zero id"),
                Frame::new(width, height, Format::Rgb24, &data),
                compression,
                Quiet::SuppressAll,
            )
            .expect("an encoded frame");

        let parts = apcs(&stream);
        prop_assert!(!parts.is_empty());
        prop_assert!(parts.iter().all(|(_, payload)| payload.len() <= MAX_CHUNK));

        let encoded: String = parts
            .iter()
            .map(|(_, payload)| std::str::from_utf8(payload).expect("base64 is ASCII"))
            .collect();
        let payload = STANDARD.decode(encoded).expect("base64");
        let decoded = if zlib {
            miniz_oxide::inflate::decompress_to_vec_zlib(&payload).expect("zlib")
        } else {
            payload
        };
        prop_assert_eq!(decoded, data);
    }
}

// tmux's passthrough is a byte transform, not part of the graphics grammar:
// <https://github.com/tmux/tmux/wiki/FAQ> (DCS `ESC P tmux;` ... `ESC \`, ESCs
// doubled). The expectation is written out byte for byte.
#[test]
fn tmux_passthrough_doubles_every_escape_and_wraps_the_run_in_a_dcs() {
    let apc = b"\x1b_Ga=T,i=1;AAAA\x1b\\";
    let wrapped = kitty::passthrough(apc);

    assert_eq!(wrapped, b"\x1bPtmux;\x1b\x1b_Ga=T,i=1;AAAA\x1b\x1b\\\x1b\\".to_vec());
}

#[test]
fn a_passthrough_never_leaves_an_escaped_terminator() {
    // Every ESC inside the payload is doubled, so the only ESC + `\` is the
    // DCS terminator at the very end.
    let wrapped = kitty::passthrough(b"\x1b_Gx\x1b\x1b\\x1b\\");
    assert!(wrapped.starts_with(b"\x1bPtmux;"));
    assert!(wrapped.ends_with(b"\x1b\\"));
    let body = &wrapped[b"\x1bPtmux;".len()..wrapped.len() - 2];
    let mut index = 0;
    while index < body.len() {
        if body[index] == 0x1b {
            assert_eq!(body.get(index + 1), Some(&0x1b), "an ESC in the body was not doubled");
            index += 2;
        } else {
            index += 1;
        }
    }
}

#[test]
fn an_empty_passthrough_is_an_empty_dcs() {
    assert_eq!(kitty::passthrough(b""), b"\x1bPtmux;\x1b\\".to_vec());
}

#[test]
fn the_buffer_passthrough_matches_the_allocating_one() {
    let apc = b"\x1b_Ga=T,i=1;AAAA\x1b\\";
    let mut out = Vec::new();
    kitty::passthrough_into(&mut out, apc);
    assert_eq!(out, kitty::passthrough(apc));

    // The buffer is cleared, not appended to, on the next call.
    kitty::passthrough_into(&mut out, b"\x1b_Ga=d\x1b\\");
    assert_eq!(out, kitty::passthrough(b"\x1b_Ga=d\x1b\\"));
}

// The buffer API exists so a frame can be serialized without a full-size
// temporary. Its bytes must be identical to the allocating API, including across
// the 4096-byte chunk boundaries and under zlib.
#[test]
fn the_buffer_api_matches_the_allocating_api_across_chunks() {
    let data = gradient(64, 64);
    let frame = Frame::new(64, 64, Format::Rgb24, &data);
    let placement = Placement::new().cells(8, 8).stay().transient();
    let encoder = Encoder::new();
    let image = ImageId::new(7).expect("a non-zero id");

    for compression in [Compression::None, Compression::Zlib { level: 1 }] {
        let expected = encoder
            .transmit_and_display(image, frame, placement, compression, Quiet::SuppressAll)
            .expect("an encoded frame");

        let mut out = Vec::new();
        encoder
            .encode_transmit_and_display(&mut out, image, frame, placement, compression, Quiet::SuppressAll)
            .expect("an encoded frame");
        assert_eq!(out, expected);

        // A second frame into the same buffer replaces the first.
        encoder
            .encode_transmit_and_display(&mut out, image, frame, placement, compression, Quiet::SuppressAll)
            .expect("an encoded frame");
        assert_eq!(out, expected);
    }
}
