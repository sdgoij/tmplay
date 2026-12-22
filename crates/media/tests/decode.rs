//! The committed video fixtures.
//!
//! The fixtures are generated once from synthetic sources by the commands in
//! their `README.md`; no test runs a media binary.

// A test may `expect` with a message; production code may not.
#![allow(clippy::expect_used)]

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

use frame::{PixelFormat, Rotation, Size};
use media::{FrameRate, Media, MediaError, Poll, VideoFrame};

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures").join(name)
}

fn open(name: &str, target: Size) -> Media {
    let mut media = Media::open(fixture(name)).expect("the fixture opens");
    media.start(target, false).expect("the decode thread starts");
    media
}

fn open_in(name: &str, target: Size, format: PixelFormat) -> Media {
    let mut media = Media::open(fixture(name)).expect("the fixture opens");
    media
        .start_format(target, false, format)
        .expect("the decode thread starts");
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
fn a_bgra_playback_matches_the_rgb24_pixels_in_the_window_byte_order() {
    // swscale's RGB24 and BGRA destinations round the YUV conversion slightly
    // differently on some architectures (up to a few levels); a channel swap
    // would be far larger. The spread guard below keeps the tolerance from
    // hiding one.
    const TOLERANCE: u8 = 12;
    let target = Size::new(80, 45);
    let rgb = open("testsrc/testsrc.mp4", target);
    let bgra = open_in("testsrc/testsrc.mp4", target, PixelFormat::Bgra32);
    let mut red_blue_spread = 0u8;

    for index in 0..10 {
        let rgb_frame = next(&rgb, index);
        let bgra_frame = next(&bgra, index);
        assert_eq!(bgra_frame.image.size(), target);
        assert_eq!(bgra_frame.image.format(), PixelFormat::Bgra32);
        assert_eq!(bgra_frame.pts_nanos, rgb_frame.pts_nanos);

        let first_rgb = rgb_frame.image.pixel(0, 0).expect("a first pixel");
        let raw = &bgra_frame.image.data()[..4];
        assert_eq!(raw[3], 255, "frame {index} is opaque");
        assert!(
            raw[0].abs_diff(first_rgb[2]) <= TOLERANCE
                && raw[1].abs_diff(first_rgb[1]) <= TOLERANCE
                && raw[2].abs_diff(first_rgb[0]) <= TOLERANCE,
            "frame {index} is stored blue-green-red-alpha: {raw:?} for {first_rgb:?}"
        );
        for y in 0..target.height {
            for x in 0..target.width {
                let bgra_pixel = bgra_frame.image.pixel(x, y).expect("a bgra pixel");
                let rgb_pixel = rgb_frame.image.pixel(x, y).expect("an rgb pixel");
                red_blue_spread = red_blue_spread.max(rgb_pixel[0].abs_diff(rgb_pixel[2]));
                for channel in 0..3 {
                    assert!(
                        bgra_pixel[channel].abs_diff(rgb_pixel[channel]) <= TOLERANCE,
                        "frame {index} pixel {x},{y} channel {channel}: {bgra_pixel:?} vs {rgb_pixel:?}"
                    );
                }
                assert_eq!(bgra_pixel[3], rgb_pixel[3], "frame {index} pixel {x},{y} alpha");
            }
        }
    }
    assert!(
        red_blue_spread > TOLERANCE,
        "the fixture has colors that would expose a swapped red and blue: spread {red_blue_spread}"
    );
    settle(&rgb);
    settle(&bgra);
}

#[test]
fn the_fixture_probes_as_a_ten_frame_clip() {
    let media = Media::open(fixture("testsrc/testsrc.mp4")).expect("the fixture opens");
    let info = media.info();
    let video = info.video.as_ref().expect("a video stream");

    assert_eq!(video.width, 160);
    assert_eq!(video.height, 90);
    assert_eq!(video.frame_rate, Some(FrameRate::new(10, 1).expect("a rate")));
    assert_eq!(video.rotation, Rotation::None);
    assert_eq!(video.codec, "h264");
    assert_eq!(info.audio, None);

    let duration = info.duration.expect("a container duration");
    assert!(
        duration >= Duration::from_millis(900) && duration <= Duration::from_millis(1100),
        "{duration:?}"
    );
}

#[test]
fn every_frame_decodes_at_the_target_size_with_its_timestamp() {
    let media = open("testsrc/testsrc.mp4", Size::new(80, 45));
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
    let media = open("testsrc/testsrc.mp4", Size::new(160, 90));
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
fn a_new_target_changes_the_next_frames() {
    let mut media = open("testsrc/testsrc.mp4", Size::new(80, 45));
    let first = next(&media, 0);
    assert_eq!(first.image.size(), Size::new(80, 45));

    media.set_target(Size::new(40, 22));

    // Frames already queued at the old size may arrive first; the decoder
    // rebuilds the scaler for the next one.
    let mut changed = false;
    for index in 0..10 {
        if next(&media, index).image.size() == Size::new(40, 22) {
            changed = true;
            break;
        }
    }
    assert!(changed, "no frame arrived at the new target");
}

#[test]
fn a_seek_starts_at_or_after_the_target() {
    let mut media = open("testsrc/testsrc.mp4", Size::new(80, 45));
    let _ = next(&media, 0);

    media.seek(Duration::from_millis(500));
    let frame = next(&media, 0);
    let time = Duration::from_nanos(frame.pts_nanos);

    assert!(time >= Duration::from_millis(500), "{time:?}");
    assert!(time < Duration::from_millis(600), "{time:?}");
}

#[test]
fn a_finished_playback_restarts_from_a_seek() {
    let mut media = open("testsrc/testsrc.mp4", Size::new(80, 45));
    for index in 0..10 {
        let _ = next(&media, index);
    }
    settle(&media);

    // This is what `--loop` does: the thread stays alive at the end.
    media.seek(Duration::ZERO);
    let frame = next(&media, 0);
    assert_eq!(Duration::from_nanos(frame.pts_nanos), Duration::ZERO);
}

#[test]
fn a_display_matrix_swaps_the_display_geometry() {
    let mut media = Media::open(fixture("testsrc/rotated.mp4")).expect("the rotated fixture opens");
    let info = media.info();
    let video = info.video.as_ref().expect("a video stream");

    // `-display_rotation 90` writes a counter-clockwise matrix, so the frame is
    // turned 270 degrees clockwise to display upright.
    assert_eq!(video.rotation, Rotation::Clockwise270);
    assert_eq!(video.width, 90);
    assert_eq!(video.height, 160);

    let target = Size::new(45, 80);
    media.start(target, false).expect("the decode thread starts");
    let frame = next(&media, 0);
    assert_eq!(frame.image.size(), target);
}

#[test]
fn a_video_with_unsupported_audio_still_opens() {
    let mut media = Media::open(fixture("av/unsupported-audio.mkv")).expect("the fixture opens");
    let info = media.info();
    let video = info.video.as_ref().expect("a video stream");
    assert_eq!(video.width, 160);
    assert_eq!(video.height, 90);
    assert_eq!(video.codec, "h264");
    #[cfg(feature = "pure-rust")]
    assert!(info.audio.is_none(), "unsupported DTS audio should be skipped");
    #[cfg(feature = "ffmpeg")]
    assert_eq!(info.audio.expect("FFmpeg decodes DTS").codec, "dts");

    media.start(Size::new(80, 45), false).expect("the decode thread starts");
    let mut decoded = 0usize;
    loop {
        match media.video(Duration::from_millis(50)) {
            Poll::Ready(frame) => {
                assert_eq!(frame.image.size(), Size::new(80, 45));
                decoded += 1;
            }
            Poll::Empty if media.finished() => break,
            Poll::Empty => {}
            Poll::Failed(error) => panic!("the video decode failed: {error}"),
        }
    }
    assert!(decoded >= 10, "only {decoded} video frames decoded");
}

#[test]
fn audio_flows_while_the_player_does_not_drain_video() {
    // The decoder shares one thread for both tracks. A full video queue must
    // not stop audio production: the player holds a pending frame while it
    // waits on the audio clock, so stalling audio here freezes the clock.
    let mut media = Media::open(fixture("av/av.mp4")).expect("the fixture opens");
    media.start(Size::new(80, 45), true).expect("the decode thread starts");
    let mut last = Duration::ZERO;
    let mut empty = 0;
    while last < Duration::from_millis(550) && empty < 10 {
        match media.audio(Duration::from_millis(50)) {
            Poll::Ready(chunk) => {
                last = Duration::from_nanos(chunk.pts_nanos);
                empty = 0;
            }
            Poll::Empty => empty += 1,
            Poll::Failed(error) => panic!("the audio decode failed: {error}"),
        }
    }
    assert!(
        last >= Duration::from_millis(550),
        "audio stopped at {last:?} while the video queue was not drained"
    );
}

#[test]
fn a_missing_file_is_an_open_error() {
    let path = fixture("nothing.mp4");
    let location = io::Location::from_path(&path);
    let error = match Media::open(&path) {
        Ok(_) => panic!("a missing file must not open"),
        Err(error) => error,
    };
    assert!(
        matches!(&error, MediaError::Open { location: reported, .. } if reported == &location),
        "{error:?}"
    );
}
