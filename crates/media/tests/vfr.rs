//! The committed variable-frame-rate H.264 fixture.
//!
//! The fixture is generated once from a synthetic source by the command in its
//! `README.md`; no test runs a media binary. The MP4 has B-frames and a `ctts`
//! atom, so the display times are the composition times from `stts` + `ctts`,
//! not a constant frame rate indexed by decode order.

// A test may `expect` with a message; production code may not.
#![allow(clippy::expect_used)]

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

use frame::{PixelFormat, Rotation, Size};
use media::{FrameRate, Media, Poll, VideoFrame};

/// The fixture's display times: 100 ms steps to 500 ms, then 200 ms steps.
const DISPLAY_MS: [u64; 10] = [0, 100, 200, 300, 400, 500, 700, 900, 1100, 1300];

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

fn assert_near_ms(time: Duration, expected_ms: u64, label: &str) {
    let expected = Duration::from_millis(expected_ms);
    let difference = time.abs_diff(expected);
    assert!(
        difference <= Duration::from_millis(1),
        "{label} at {time:?}, expected {expected:?}"
    );
}

#[test]
fn the_vfr_fixture_probes_as_a_ten_frame_clip() {
    let media = Media::open(fixture("vfr/vfr.mp4")).expect("the fixture opens");
    let info = media.info();
    let video = info.video.as_ref().expect("a video stream");

    assert_eq!(video.width, 160);
    assert_eq!(video.height, 90);
    // FFmpeg's `avg_frame_rate` is ten frames over the container's 1.2 s
    // stream duration, so the VFR clip reports 25/3 rather than 10/1.
    assert_eq!(video.frame_rate, Some(FrameRate::new(25, 3).expect("a rate")));
    assert_eq!(video.rotation, Rotation::None);
    assert_eq!(video.codec, "h264");
    assert_eq!(video.bit_depth, 8);
    assert_eq!(video.hdr, None);
    assert_eq!(info.audio, None);

    let duration = info.duration.expect("a container duration");
    assert!(
        duration >= Duration::from_millis(1200) && duration <= Duration::from_millis(1400),
        "{duration:?}"
    );
}

#[test]
fn every_frame_decodes_at_the_target_size_with_its_display_time() {
    let media = open("vfr/vfr.mp4", Size::new(80, 45));
    let mut times = Vec::new();

    for (index, expected_ms) in DISPLAY_MS.iter().enumerate() {
        let frame = next(&media, index);
        assert_eq!(frame.image.size(), Size::new(80, 45));
        assert_eq!(frame.image.format(), PixelFormat::Rgb24);
        let time = Duration::from_nanos(frame.pts_nanos);
        assert_near_ms(time, *expected_ms, &format!("frame {index}"));
        times.push(time);
    }
    settle(&media);
    assert!(matches!(media.video(Duration::ZERO), Poll::Empty));

    assert_eq!(times.len(), DISPLAY_MS.len());
    for (index, expected_ms) in DISPLAY_MS.iter().enumerate() {
        assert_near_ms(times[index], *expected_ms, &format!("recorded frame {index}"));
    }
}

#[test]
fn the_decoded_picture_has_content() {
    let media = open("vfr/vfr.mp4", Size::new(160, 90));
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
fn a_seek_to_700ms_starts_at_700ms() {
    let mut media = open("vfr/vfr.mp4", Size::new(80, 45));
    let _ = next(&media, 0);

    media.seek(Duration::from_millis(700));
    let frame = next(&media, 0);
    assert_near_ms(Duration::from_nanos(frame.pts_nanos), 700, "the seeked frame");

    let following = next(&media, 1);
    assert_near_ms(Duration::from_nanos(following.pts_nanos), 900, "the following frame");
}

#[test]
fn a_seek_uses_the_keyframe_and_drops_earlier_frames() {
    let mut media = open("vfr/vfr.mp4", Size::new(80, 45));
    let _ = next(&media, 0);

    // The keyframe at 500 ms is what a seek to 700 ms lands on in the
    // demuxer; the presentation floor drops it before 700 ms is delivered.
    media.seek(Duration::from_millis(500));
    let frame = next(&media, 0);
    assert_near_ms(Duration::from_nanos(frame.pts_nanos), 500, "the keyframe");

    media.seek(Duration::from_millis(700));
    let frame = next(&media, 0);
    assert_near_ms(
        Duration::from_nanos(frame.pts_nanos),
        700,
        "after dropping the keyframe",
    );

    // There is no picture at 600 ms; seeking to 550 ms decodes from the 500 ms
    // keyframe and the floor drops it, leaving the 700 ms picture.
    media.seek(Duration::from_millis(550));
    let frame = next(&media, 0);
    assert_near_ms(
        Duration::from_nanos(frame.pts_nanos),
        700,
        "after dropping 500 ms for 550 ms",
    );
}

#[test]
fn a_seek_past_the_end_yields_no_frame() {
    let mut media = open("vfr/vfr.mp4", Size::new(80, 45));
    let _ = next(&media, 0);

    media.seek(Duration::from_millis(1500));
    settle(&media);
    assert!(matches!(media.video(Duration::ZERO), Poll::Empty));
}

#[test]
fn a_finished_playback_restarts_from_a_seek() {
    let mut media = open("vfr/vfr.mp4", Size::new(80, 45));
    for index in 0..DISPLAY_MS.len() {
        let _ = next(&media, index);
    }
    settle(&media);

    media.seek(Duration::ZERO);
    let frame = next(&media, 0);
    assert_near_ms(Duration::from_nanos(frame.pts_nanos), 0, "the restarted first frame");
}
