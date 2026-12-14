//! In-process media decoding for tmplay.
//!
//! The crate has two interchangeable backends selected at build time: the
//! default linked FFmpeg (`ffmpeg`, ADR 003) and a pure-Rust pipeline
//! (`pure-rust`, ADR 0014). The player never sees a backend type: a decoded
//! picture is a `frame::Frame`, audio is interleaved f32 stereo at 48 kHz, and
//! the timebase arithmetic is integer.
//!
//! A [`Media`] is one demux/decode thread. It hands the player owned RGB24
//! (or BGRA for the window) frames at the layout's exact size.

#[cfg(not(any(feature = "ffmpeg", feature = "pure-rust")))]
compile_error!("enable exactly one media backend: `ffmpeg` or `pure-rust`");
#[cfg(all(feature = "ffmpeg", feature = "pure-rust"))]
compile_error!("enable only one media backend, not both `ffmpeg` and `pure-rust`");

#[cfg(feature = "ffmpeg")]
mod audio;
mod cover;
#[cfg(feature = "ffmpeg")]
mod ffmpeg_backend;
#[cfg(feature = "ffmpeg")]
mod input;
#[cfg(feature = "ffmpeg")]
mod video;

mod error;
mod media;
#[cfg(feature = "pure-rust")]
mod pure;
mod rate;
#[cfg(feature = "ffmpeg")]
mod rotation;
mod types;

#[cfg(feature = "ffmpeg")]
pub(crate) use ffmpeg_backend as backend;
#[cfg(feature = "pure-rust")]
pub(crate) use pure as backend;

pub use error::MediaError;
pub use media::{AudioInfo, Hdr, Media, MediaInfo, Poll, VideoInfo};
pub use rate::FrameRate;
pub use types::{AudioChunk, CHANNELS, SAMPLE_RATE, VideoFrame};

/// Initialises the selected backend. Idempotent.
///
/// [`Media::open`] calls this itself; the binary calls it before it touches
/// the terminal so a link-level failure is reported on a clean screen.
///
/// FFmpeg's logger writes to stderr, which is the same terminal the player
/// owns, so it is silenced: a warning during a mid-session open would land in
/// the picture, and every failure the player cares about is a [`MediaError`].
pub fn init() -> Result<(), MediaError> {
    #[cfg(feature = "ffmpeg")]
    {
        ffmpeg_next::util::log::set_level(ffmpeg_next::util::log::Level::Quiet);
        ffmpeg_next::init().map_err(|error| MediaError::Init {
            message: error.to_string(),
        })
    }
    #[cfg(feature = "pure-rust")]
    {
        Ok(())
    }
}

/// A decoder the player expects the backend to provide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Codec {
    pub name: &'static str,
    pub available: bool,
}

/// The decoders tmplay relies on, in `--probe` order.
///
/// H.264, HEVC, VP9, AAC and AV1 are the committed fixtures' codecs, the audio
/// names are the containers the README claims play, and the rest are the video
/// codecs it names. A build missing one still runs, and the probe is how the
/// gap is seen before a file fails with exit 4.
#[cfg(feature = "ffmpeg")]
pub fn codecs() -> [Codec; 9] {
    use ffmpeg_next::codec::{Id, decoder};

    [
        ("h264", Id::H264),
        ("hevc", Id::HEVC),
        ("av1", Id::AV1),
        ("vp9", Id::VP9),
        ("aac", Id::AAC),
        ("opus", Id::OPUS),
        ("mp3", Id::MP3),
        ("flac", Id::FLAC),
        ("vorbis", Id::VORBIS),
    ]
    .map(|(name, id)| Codec {
        name,
        available: decoder::find(id).is_some(),
    })
}

/// The pure-Rust backend's decoder table, in the same order as FFmpeg's.
#[cfg(feature = "pure-rust")]
pub fn codecs() -> [Codec; 9] {
    [
        ("h264", true),
        ("hevc", true),
        ("av1", true),
        ("vp9", true),
        ("aac", true),
        ("opus", true),
        ("mp3", true),
        ("flac", true),
        ("vorbis", true),
    ]
    .map(|(name, available)| Codec { name, available })
}

/// The backend and library versions, for `tmplay --probe`.
#[cfg(feature = "ffmpeg")]
pub fn version() -> String {
    let format = ffmpeg_next::format::version();
    let codec = ffmpeg_next::codec::version();
    let swscale = ffmpeg_next::software::scaling::version();
    format!(
        "libavformat {}.{}.{} libavcodec {}.{}.{} libswscale {}.{}.{}",
        format >> 16,
        (format >> 8) & 0xff,
        format & 0xff,
        codec >> 16,
        (codec >> 8) & 0xff,
        codec & 0xff,
        swscale >> 16,
        (swscale >> 8) & 0xff,
        swscale & 0xff
    )
}

/// The pure-Rust backend identifies itself as such.
#[cfg(feature = "pure-rust")]
pub fn version() -> String {
    "pure-rust (no FFmpeg)".to_owned()
}

#[cfg(test)]
// A test may `expect` with a message; production code may not.
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn initialisation_is_idempotent() {
        init().expect("the first init");
        init().expect("the second init");
    }

    #[cfg(feature = "ffmpeg")]
    #[test]
    fn the_ffmpeg_logger_is_silenced() {
        init().expect("init");
        assert_eq!(
            ffmpeg_next::util::log::get_level().expect("a log level"),
            ffmpeg_next::util::log::Level::Quiet
        );
    }

    #[test]
    fn the_codecs_the_fixtures_use_are_present() {
        init().expect("init");
        let codecs = codecs();
        let available = |name: &str| {
            codecs
                .iter()
                .find(|codec| codec.name == name)
                .expect("a named codec")
                .available
        };
        // The committed fixtures are H.264 with AAC, AV1, HEVC and VP9; a build
        // without these cannot run the integration tests either.
        assert!(available("h264"), "the H.264 decoder is missing");
        assert!(available("aac"), "the AAC decoder is missing");
        assert!(available("av1"), "the AV1 decoder is missing");
        assert!(available("hevc"), "the HEVC decoder is missing");
        assert!(available("vp9"), "the VP9 decoder is missing");
    }
}
