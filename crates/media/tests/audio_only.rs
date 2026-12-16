//! Audio-only containers through the media decoder.
//!
//! The four fixtures are one second of the same 440 Hz sine, encoded once in
//! each container the README claims. A file without a video stream has no
//! picture to target, but the decoder must still produce interleaved f32
//! stereo at the device's rate.

// A test may `expect` with a message; production code may not.
#![allow(clippy::expect_used)]

use std::path::PathBuf;
use std::time::Duration;

use frame::{PixelFormat, Size};
use media::{Media, Poll};

/// The committed fixtures, the stream each container actually carries, and the
/// first presentation time the decoder must preserve. Opus is defined at
/// 48 kHz, so its probe reports the device's rate, not the 22.05 kHz the sine
/// was generated at. The MP3 starts at 26.122448 ms because LAME records its
/// encoder delay there; the decoder has to shift the first frame's PTS by that
/// delay rather than fall back to zero.
const FORMATS: [(&str, &str, u32, u64); 4] = [
    ("tone.wav", "pcm_s16le", 22_050, 0),
    ("tone.flac", "flac", 22_050, 0),
    ("tone.mp3", "mp3", 22_050, 26_122_448),
    ("tone.ogg", "opus", 48_000, 0),
];

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/audio")
        .join(name)
}

struct Drained {
    samples: usize,
    first: u64,
    peak: f32,
}

/// Collects every chunk until the thread reports the end and the queue drains.
fn drain_all(media: &Media) -> Drained {
    let mut samples = 0usize;
    let mut first = None;
    let mut peak = 0.0f32;
    for _ in 0..500 {
        match media.audio(Duration::from_millis(50)) {
            Poll::Ready(chunk) => {
                first.get_or_insert(chunk.pts_nanos);
                samples = samples.saturating_add(chunk.samples.len());
                for &sample in &chunk.samples {
                    peak = peak.max(sample.abs());
                }
            }
            Poll::Failed(error) => panic!("the audio decode failed: {error}"),
            Poll::Empty if media.finished() => {
                return Drained {
                    samples,
                    first: first.unwrap_or(0),
                    peak,
                };
            }
            Poll::Empty => {}
        }
    }
    panic!("the audio decode did not finish");
}

fn drain(media: &Media) -> (usize, u64) {
    let drained = drain_all(media);
    (drained.samples, drained.first)
}

#[test]
fn each_audio_container_plays_without_a_video_stream() {
    for (name, codec, rate, first_ns) in FORMATS {
        let mut media = Media::open(fixture(name)).expect("the audio fixture opens");
        let info = media.info();

        assert!(info.video.is_none(), "{name} grew a video stream");
        let audio = info.audio.expect("an audio stream");
        assert_eq!(audio.channels, 1, "{name}");
        assert_eq!(audio.rate, rate, "{name}");
        assert_eq!(audio.codec, codec, "{name}");
        let duration = info.duration.expect("a container duration");
        assert!(
            duration >= Duration::from_millis(900) && duration <= Duration::from_millis(1100),
            "{name}: {duration:?}"
        );

        media.start(Size::new(80, 45), true).expect("the decode thread starts");
        let (samples, first) = drain(&media);

        assert_eq!(samples % 2, 0, "{name}: stereo samples come in pairs");
        let frames = samples / 2;
        // One second at 48 kHz is 48 000 frames; encoder delay and the
        // resampler's tail make an exact count a knife edge.
        assert!((45_600..=50_400).contains(&frames), "{name}: {frames} frames of audio");
        assert!(
            first.abs_diff(first_ns) < 2_000_000,
            "{name}: the first chunk starts at {first} ns, expected {first_ns}"
        );
    }
}

#[test]
fn a_cover_art_stream_is_not_a_video_stream() {
    // MP3 cover art is a video stream with the `attached_pic` disposition. It
    // must not take the video path: one cover frame would freeze the status
    // clock while the audio keeps playing.
    let mut media = Media::open(fixture("tone-cover.mp3")).expect("the fixture opens");
    let info = media.info();

    assert!(info.video.is_none(), "the attached picture became a video stream");
    assert_eq!(info.audio.expect("an audio stream").codec, "mp3");

    let cover = media.take_cover().expect("the decoded cover art");
    assert_eq!(cover.size(), Size::new(16, 16));
    assert_eq!(cover.format(), PixelFormat::Rgb24);

    media.start(Size::new(80, 45), true).expect("the decode thread starts");
    let (samples, _) = drain(&media);
    assert!(samples > 0, "the audio after the cover did not decode");
}

#[test]
fn a_png_cover_art_decodes() {
    // The static FFmpeg has no zlib, so it cannot decode PNG. The cover is
    // decoded with the `image` crate instead, and the common PNG artwork must
    // not silently become "no cover".
    let mut media = Media::open(fixture("tone-cover-png.mp3")).expect("the fixture opens");
    let info = media.info();

    assert!(info.video.is_none(), "the PNG attached picture became a video stream");
    assert_eq!(info.audio.expect("an audio stream").codec, "mp3");

    let cover = media.take_cover().expect("the decoded PNG cover art");
    assert_eq!(cover.size(), Size::new(16, 16));
    assert_eq!(cover.format(), PixelFormat::Rgb24);

    media.start(Size::new(80, 45), true).expect("the decode thread starts");
    let (samples, _) = drain(&media);
    assert!(samples > 0, "the audio after the cover did not decode");
}

#[test]
fn an_eac3_5_1_mkv_mixes_to_stereo() {
    let mut media = Media::open(fixture("tone-eac3.mkv")).expect("the E-AC-3 fixture opens");
    let info = media.info();

    assert!(info.video.is_none(), "the E-AC-3 MKV grew a video stream");
    let audio = info.audio.expect("an audio stream");
    assert_eq!(audio.codec, "eac3");
    assert_eq!(audio.rate, 48_000);
    assert_eq!(audio.channels, 6);
    let duration = info.duration.expect("a container duration");
    assert!(
        duration >= Duration::from_millis(900) && duration <= Duration::from_millis(1100),
        "{duration:?}"
    );

    media.start(Size::new(80, 45), true).expect("the decode thread starts");
    let drained = drain_all(&media);

    assert_eq!(drained.samples % 2, 0, "stereo samples come in pairs");
    let frames = drained.samples / 2;
    assert!((45_600..=50_400).contains(&frames), "{frames} frames of audio");
    assert!(
        drained.peak > 0.001,
        "the decoded audio is silent: peak {}",
        drained.peak
    );
    // Matroska stores the encoder's 256-sample delay as a negative first
    // packet timestamp, which the track maps to a small positive offset.
    assert!(
        drained.first < 10_000_000,
        "the first chunk starts at {} ns",
        drained.first
    );
}

#[test]
fn an_eac3_aht_mkv_decodes_with_sound() {
    // Encoded with the oxideav-ac3 adaptive hybrid transform encoder; the
    // pure backend must decode AHT rather than skipping the track.
    let mut media = Media::open(fixture("tone-eac3-aht.mkv")).expect("the AHT E-AC-3 fixture opens");
    let info = media.info();

    assert!(info.video.is_none(), "the AHT E-AC-3 MKV grew a video stream");
    let audio = info.audio.expect("an audio stream");
    assert_eq!(audio.codec, "eac3");
    assert_eq!(audio.rate, 48_000);
    assert_eq!(audio.channels, 6);
    let duration = info.duration.expect("a container duration");
    assert!(
        duration >= Duration::from_millis(900) && duration <= Duration::from_millis(1100),
        "{duration:?}"
    );

    media.start(Size::new(80, 45), true).expect("the decode thread starts");
    let drained = drain_all(&media);

    assert_eq!(drained.samples % 2, 0, "stereo samples come in pairs");
    let frames = drained.samples / 2;
    assert!((45_600..=50_400).contains(&frames), "{frames} frames of audio");
    assert!(
        drained.peak > 0.001,
        "the decoded AHT audio is silent: peak {}",
        drained.peak
    );
}

#[test]
fn a_5_1_aac_m4a_mixes_to_stereo() {
    let mut media = Media::open(fixture("tone-aac51.m4a")).expect("the 5.1 AAC fixture opens");
    let info = media.info();

    assert!(info.video.is_none(), "the AAC M4A grew a video stream");
    let audio = info.audio.expect("an audio stream");
    assert_eq!(audio.codec, "aac");
    assert_eq!(audio.rate, 48_000);
    assert_eq!(audio.channels, 6);
    let duration = info.duration.expect("a container duration");
    assert!(
        duration >= Duration::from_millis(900) && duration <= Duration::from_millis(1100),
        "{duration:?}"
    );

    media.start(Size::new(80, 45), true).expect("the decode thread starts");
    let drained = drain_all(&media);

    assert_eq!(drained.samples % 2, 0, "stereo samples come in pairs");
    let frames = drained.samples / 2;
    assert!((45_600..=50_400).contains(&frames), "{frames} frames of audio");
    assert!(
        drained.peak > 0.001,
        "the decoded 5.1 AAC audio is silent: peak {}",
        drained.peak
    );
}

#[test]
fn an_ac3_stereo_mkv_plays_as_stereo() {
    let mut media = Media::open(fixture("tone-ac3.mkv")).expect("the AC-3 fixture opens");
    let info = media.info();

    assert!(info.video.is_none(), "the AC-3 MKV grew a video stream");
    let audio = info.audio.expect("an audio stream");
    assert_eq!(audio.codec, "ac3");
    assert_eq!(audio.rate, 48_000);
    assert_eq!(audio.channels, 2);
    let duration = info.duration.expect("a container duration");
    assert!(
        duration >= Duration::from_millis(900) && duration <= Duration::from_millis(1100),
        "{duration:?}"
    );

    media.start(Size::new(80, 45), true).expect("the decode thread starts");
    let drained = drain_all(&media);

    assert_eq!(drained.samples % 2, 0, "stereo samples come in pairs");
    let frames = drained.samples / 2;
    assert!((45_600..=50_400).contains(&frames), "{frames} frames of audio");
    assert!(
        drained.peak > 0.001,
        "the decoded audio is silent: peak {}",
        drained.peak
    );
    // See the E-AC-3 fixture: the Matroska encoder delay is a small positive
    // offset after the track maps the negative packet timestamp.
    assert!(
        drained.first < 10_000_000,
        "the first chunk starts at {} ns",
        drained.first
    );
}

#[test]
fn an_audio_only_playback_never_queues_a_video_frame() {
    let mut media = Media::open(fixture("tone.wav")).expect("the fixture opens");
    media.start(Size::new(80, 45), true).expect("the decode thread starts");
    let _ = drain(&media);
    assert!(matches!(media.video(Duration::ZERO), Poll::Empty));
}
