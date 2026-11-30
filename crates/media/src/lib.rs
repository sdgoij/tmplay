//! In-process media probing and video decode for tmplay.
//!
//! Everything here links FFmpeg through the safe `ffmpeg-next` API; there is no
//! `ffmpeg`/`ffprobe` child process and no rawvideo pipe (ADR 003). The crate
//! sees `frame` because a decoded picture is a `frame::Frame`, and it owns the
//! timebase arithmetic so no float decides when a frame is shown.

mod error;
mod rate;
mod rotation;
mod video;

pub use error::MediaError;
pub use rate::FrameRate;
pub use video::{MediaInfo, VideoDecoder, VideoFrame};

/// Initialises libavformat and libavcodec. Idempotent.
///
/// [`VideoDecoder::open`] calls this itself; the binary calls it before it
/// touches the terminal so a link-level failure is reported on a clean screen.
pub fn init() -> Result<(), MediaError> {
    ffmpeg_next::init().map_err(|error| MediaError::Init {
        message: error.to_string(),
    })
}

/// The linked library versions, for `tmplay --probe`.
///
/// A build compiles against one FFmpeg and runs against another often enough
/// that naming both halves is worth one line.
pub fn version() -> String {
    let format = ffmpeg_next::format::version();
    let codec = ffmpeg_next::codec::version();
    format!(
        "libavformat {}.{}.{} libavcodec {}.{}.{}",
        format >> 16,
        (format >> 8) & 0xff,
        format & 0xff,
        codec >> 16,
        (codec >> 8) & 0xff,
        codec & 0xff
    )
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
}
