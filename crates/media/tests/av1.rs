//! The committed AV1 fixtures through the linked decoder.

// AV1 reaches the pure backend in Phase 2 of ADR 0014.
#![cfg(feature = "ffmpeg")]
//!
//! The fixtures are generated once from synthetic sources by the commands in
//! their `README.md`; no test runs a media binary. Before ADR 009's dav1d,
//! every decode case here failed with `Function not implemented`: the native
//! AV1 decoder is a front end for hardware acceleration, and the static build
//! enabled none of those.

// A test may `expect` with a message; production code may not.
#![allow(clippy::expect_used)]

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

use frame::{PixelFormat, Rotation, Size};
use media::{FrameRate, Hdr, Media, Poll, VideoFrame};

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures").join(name)
}

fn open(name: &str, target: Size) -> Media {
    let mut media = Media::open(fixture(name)).expect("the fixture opens");
    media.start(target, false).expect("the decode thread starts");
    media
}

fn next(media: &Media, index: usize) -> VideoFrame {
    match media.video(Duration::from_secs(5)) {
        Poll::Ready(frame) => frame,
        other => panic!("frame {index} is missing: {other:?}"),
    }
}

/// Waits for the demuxer to reach the end and the queue to drain.
fn settle(media: &Media) {
    for _ in 0..400 {
        if media.finished() && matches!(media.video(Duration::ZERO), Poll::Empty) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("the decode did not finish");
}

#[test]
fn the_ten_bit_fixture_probes_as_a_ten_frame_clip() {
    let media = Media::open(fixture("av1/av1_10bit.mkv")).expect("the fixture opens");
    let info = media.info();
    let video = info.video.as_ref().expect("a video stream");

    assert_eq!(video.width, 160);
    assert_eq!(video.height, 90);
    assert_eq!(video.frame_rate, Some(FrameRate::new(10, 1).expect("a rate")));
    assert_eq!(video.rotation, Rotation::None);
    assert_eq!(video.codec, "av1");
    assert_eq!(video.bit_depth, 10);
    assert_eq!(video.hdr, None);
    assert_eq!(info.audio, None);

    let duration = info.duration.expect("a container duration");
    assert!(
        duration >= Duration::from_millis(900) && duration <= Duration::from_millis(1100),
        "{duration:?}"
    );
}

#[test]
fn the_eight_bit_fixture_reports_eight_bits() {
    let media = Media::open(fixture("av1/av1_8bit.mkv")).expect("the fixture opens");
    let video = media.info().video.as_ref().expect("a video stream");

    assert_eq!(video.codec, "av1");
    assert_eq!(video.bit_depth, 8);
    assert_eq!(video.hdr, None);
}

#[test]
fn the_hdr_fixture_is_reported_hdr_at_open() {
    let media = Media::open(fixture("av1/av1_hdr.mkv")).expect("the fixture opens");
    let video = media.info().video.as_ref().expect("a video stream");

    assert_eq!(video.bit_depth, 10);
    assert_eq!(video.hdr, Some(Hdr::Pq));
}

#[test]
fn every_frame_decodes_at_the_target_size_with_its_timestamp() {
    let media = open("av1/av1_10bit.mkv", Size::new(80, 45));
    let mut times = Vec::new();

    for index in 0..10 {
        let frame = next(&media, index);
        assert_eq!(frame.image.size(), Size::new(80, 45));
        assert_eq!(frame.image.format(), PixelFormat::Rgb24);
        times.push(Duration::from_nanos(frame.pts_nanos));
    }
    settle(&media);
    assert!(matches!(media.video(Duration::ZERO), Poll::Empty));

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
    let media = open("av1/av1_10bit.mkv", Size::new(160, 90));
    let frame = next(&media, 0);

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
    let mut media = open("av1/av1_10bit.mkv", Size::new(80, 45));
    let _ = next(&media, 0);

    media.seek(Duration::from_millis(500));
    let frame = next(&media, 0);
    let time = Duration::from_nanos(frame.pts_nanos);

    assert!(time >= Duration::from_millis(500), "{time:?}");
    assert!(time < Duration::from_millis(600), "{time:?}");
}

#[test]
fn a_finished_playback_restarts_from_a_seek() {
    let mut media = open("av1/av1_10bit.mkv", Size::new(80, 45));
    for index in 0..10 {
        let _ = next(&media, index);
    }
    settle(&media);

    media.seek(Duration::ZERO);
    let frame = next(&media, 0);
    assert_eq!(Duration::from_nanos(frame.pts_nanos), Duration::ZERO);
}
