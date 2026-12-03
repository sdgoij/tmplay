//! The committed A/V fixture through the audio decoder and resampler.
//!
//! The source is 44.1 kHz stereo AAC; the decoder must hand out interleaved
//! f32 stereo at 48 kHz. A fixture already at the device's rate would not test
//! the resampling path at all.

// A test may `expect` with a message; production code may not.
#![allow(clippy::expect_used)]

use std::path::PathBuf;
use std::time::Duration;

use frame::Size;
use media::{AudioChunk, Media, Poll};

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/av/av.mp4")
}

fn open(with_audio: bool) -> Media {
    let mut media = Media::open(fixture()).expect("the fixture opens");
    media
        .start(Size::new(80, 45), with_audio)
        .expect("the decode thread starts");
    media
}

fn audio(media: &Media, index: usize) -> AudioChunk {
    match media.audio(Duration::from_secs(5)) {
        Poll::Ready(chunk) => chunk,
        other => panic!("chunk {index} is missing: {other:?}"),
    }
}

/// Collects every audio chunk and every video frame, so neither queue blocks
/// the decode thread while the other is being read.
fn drain_all(media: &Media) -> (Vec<AudioChunk>, usize) {
    let mut chunks = Vec::new();
    let mut frames = 0;
    for _ in 0..2000 {
        let mut idle = true;
        if let Poll::Ready(chunk) = media.audio(Duration::ZERO) {
            chunks.push(chunk);
            idle = false;
        }
        if let Poll::Ready(_) = media.video(Duration::ZERO) {
            frames += 1;
            idle = false;
        }
        if media.finished() && idle {
            return (chunks, frames);
        }
        if idle {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    panic!(
        "the decode did not finish: finished={} chunks={} frames={} audio={:?} video={:?}",
        media.finished(),
        chunks.len(),
        frames,
        media.audio(Duration::ZERO),
        media.video(Duration::ZERO)
    );
}

#[test]
fn the_probe_names_the_audio_stream() {
    let media = Media::open(fixture()).expect("the fixture opens");
    let info = media.info();

    let audio = info.audio.expect("an audio stream");
    assert_eq!(audio.rate, 44_100);
    assert_eq!(audio.channels, 2);
    assert_eq!(audio.codec, "aac");
    assert_eq!(info.video.as_ref().expect("a video stream").codec, "h264");
}

#[test]
fn the_resampler_produces_one_second_of_stereo_at_the_device_rate() {
    let media = open(true);
    let (chunks, frames) = drain_all(&media);
    assert_eq!(frames, 10);

    let samples: usize = chunks.iter().map(|chunk| chunk.samples.len()).sum();
    assert!(chunks.iter().all(|chunk| chunk.samples.len() % 2 == 0));
    let frames = samples / 2;
    // AAC frames are 1024 samples at 44.1 kHz; the encoder delay and the
    // resampler's tail make an exact count a knife edge. One second at 48 kHz
    // is 48 000 frames, so five percent is the tolerance.
    assert!((45_600..=50_400).contains(&frames), "{frames} frames of audio");
    assert!(chunks.first().expect("a chunk").pts_nanos < 30_000_000);
}

#[test]
fn a_seek_drops_the_audio_from_before_the_target() {
    let mut media = open(true);
    let _ = audio(&media, 0);

    media.seek(Duration::from_millis(500));
    let chunk = audio(&media, 0);
    assert!(
        chunk.pts_nanos >= 500_000_000,
        "the first post-seek chunk starts at {} ns",
        chunk.pts_nanos
    );
}

#[test]
fn a_playback_without_audio_never_queues_a_chunk() {
    let media = open(false);
    for index in 0..10 {
        match media.video(Duration::from_secs(5)) {
            Poll::Ready(_) => {}
            other => panic!("frame {index} is missing: {other:?}"),
        }
        assert!(matches!(media.audio(Duration::ZERO), Poll::Empty));
    }
}
