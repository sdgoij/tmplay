//! The committed fixture through the linked decoder.
//!
//! The fixture is generated once from a synthetic source by the command in
//! `fixtures/testsrc/README.md`; no test runs a media binary.

// A test may `expect` with a message; production code may not.
#![allow(clippy::expect_used)]

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

use frame::{PixelFormat, Rotation, Size};
use media::{FrameRate, MediaError, VideoDecoder};

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/testsrc/testsrc.mp4")
}

fn open(target: Size) -> VideoDecoder {
    let mut decoder = VideoDecoder::open(fixture()).expect("the fixture opens");
    decoder.set_target(target).expect("a target size");
    decoder
}

#[test]
fn the_fixture_probes_as_a_ten_frame_clip() {
    let decoder = VideoDecoder::open(fixture()).expect("the fixture opens");
    let info = decoder.info();

    assert_eq!(info.width, 160);
    assert_eq!(info.height, 90);
    assert_eq!(info.frame_rate, Some(FrameRate::new(10, 1).expect("a rate")));
    assert_eq!(info.rotation, Rotation::None);
    assert_eq!(info.codec, "h264");

    let duration = info.duration.expect("a container duration");
    assert!(
        duration >= Duration::from_millis(900) && duration <= Duration::from_millis(1100),
        "{duration:?}"
    );
}

#[test]
fn every_frame_decodes_at_the_target_size_with_its_timestamp() {
    let mut decoder = open(Size::new(80, 45));
    let mut times = Vec::new();

    for index in 0..10 {
        let frame = decoder
            .next_frame()
            .expect("a decode")
            .unwrap_or_else(|| panic!("frame {index} is missing"));
        assert_eq!(frame.image.size(), Size::new(80, 45));
        assert_eq!(frame.image.format(), PixelFormat::Rgb24);
        times.push(Duration::from_nanos(frame.pts_nanos));
    }
    assert!(decoder.next_frame().expect("the tail").is_none());
    assert!(decoder.next_frame().expect("a repeated tail").is_none());

    for (index, time) in times.iter().enumerate() {
        let expected = Duration::from_millis(index as u64 * 100);
        let difference = time.abs_diff(expected);
        assert!(
            difference <= Duration::from_millis(1),
            "frame {index} at {time:?}, expected {expected:?}"
        );
    }
}

#[test]
fn the_decoded_picture_has_content() {
    let mut decoder = open(Size::new(160, 90));
    let frame = decoder.next_frame().expect("a decode").expect("a frame");

    let mut colours = BTreeSet::new();
    for y in (0..frame.image.size().height).step_by(4) {
        for x in (0..frame.image.size().width).step_by(4) {
            if let Some(pixel) = frame.image.pixel(x, y) {
                colours.insert(pixel);
            }
        }
    }
    assert!(colours.len() > 8, "the first frame is flat: {} colours", colours.len());
}

#[test]
fn a_seek_starts_at_or_after_the_target() {
    let mut decoder = open(Size::new(80, 45));
    let _ = decoder.next_frame().expect("a decode");

    decoder.seek(Duration::from_millis(500)).expect("a seek to a keyframe");
    let frame = decoder.next_frame().expect("a decode").expect("a frame after the seek");
    let time = Duration::from_nanos(frame.pts_nanos);

    assert!(time >= Duration::from_millis(500), "{time:?}");
    assert!(time < Duration::from_millis(600), "{time:?}");
}

#[test]
fn a_new_target_changes_the_decoded_geometry() {
    let mut decoder = open(Size::new(160, 90));
    assert_eq!(decoder.target(), Some(Size::new(160, 90)));
    let wide = decoder.next_frame().expect("a decode").expect("a frame");
    assert_eq!(wide.image.size(), Size::new(160, 90));

    decoder.set_target(Size::new(40, 22)).expect("a second target");
    let small = decoder.next_frame().expect("a decode").expect("a frame");
    assert_eq!(small.image.size(), Size::new(40, 22));
}

#[test]
fn a_display_matrix_swaps_the_display_geometry() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/testsrc/rotated.mp4");
    let mut decoder = VideoDecoder::open(&path).expect("the rotated fixture opens");
    let info = decoder.info();

    // `-display_rotation 90` writes a counter-clockwise matrix, so the frame is
    // turned 270 degrees clockwise to display upright.
    assert_eq!(info.rotation, Rotation::Clockwise270);
    assert_eq!(info.width, 90);
    assert_eq!(info.height, 160);

    let target = Size::new(45, 80);
    decoder.set_target(target).expect("a target size");
    let frame = decoder.next_frame().expect("a decode").expect("a frame");
    assert_eq!(frame.image.size(), target);
}

#[test]
fn a_missing_file_is_an_open_error() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/nothing.mp4");
    let error = VideoDecoder::open(&path).expect_err("a missing file");
    assert!(
        matches!(&error, MediaError::Open { path: reported, .. } if reported == &path),
        "{error:?}"
    );
}
