//! The container's attached picture, decoded once for the cover visualisation.
//!
//! Cover art is decorative: a container may carry a broken picture, or the
//! linked FFmpeg may lack its decoder, and neither should stop the audio. Every
//! failure here is therefore `None`; the player simply does not offer the cover
//! mode. The picture is converted to RGB24 and capped at one megapixel, which
//! is the same budget the default layout gives the screen.

use std::path::Path;

use ffmpeg::format::Pixel;
use ffmpeg::software::scaling::{self, Flags};
use ffmpeg::util::log::{self, Level};
use ffmpeg_next as ffmpeg;
use frame::{Frame, Size};

use crate::error::MediaError;
use crate::input;
use crate::video::copy_rows;

/// The most pixels a decoded cover may have before the visualisation scales it.
const COVER_MAX_PIXELS: u64 = 1_000_000;

/// Decodes `path`'s attached picture, if it has a usable one.
///
/// The whole pass runs at `Error` log level: decoders often hand out JPEG's
/// deprecated full-range pixel formats, and `swscale` warns once about the
/// range for what is, after all, decorative artwork. Real errors still print,
/// and the previous level is restored on every return path.
pub(crate) fn load(path: &Path) -> Option<Frame> {
    let _quiet = Quiet::new();
    let mut input = ffmpeg::format::input(path).ok()?;
    let (index, parameters, time_base) = {
        let stream = input::attached_picture(&input)?;
        (stream.index(), stream.parameters(), stream.time_base())
    };

    let mut decoder = ffmpeg::codec::context::Context::from_parameters(parameters)
        .ok()?
        .decoder()
        .video()
        .ok()?;
    decoder.set_packet_time_base(time_base);

    let packet = input
        .packets()
        .find(|(stream, _)| stream.index() == index)
        .map(|(_, packet)| packet)?;
    decoder.send_packet(&packet).ok()?;

    let mut picture = ffmpeg::frame::Video::empty();
    decoder.receive_frame(&mut picture).ok()?;
    to_rgb(&picture).ok()
}

/// Converts one decoded picture to tightly packed RGB24 at the cover budget.
fn to_rgb(picture: &ffmpeg::frame::Video) -> Result<Frame, MediaError> {
    let source = Size::new(picture.width(), picture.height());
    if source.is_empty() {
        return Err(MediaError::Surface {
            message: "the cover art has no pixels".to_owned(),
        });
    }
    let target = frame::cap_pixels(source, COVER_MAX_PIXELS);

    let mut scaler = scaling::Context::get(
        picture.format(),
        source.width,
        source.height,
        Pixel::RGB24,
        target.width,
        target.height,
        Flags::BILINEAR,
    )
    .map_err(|error| MediaError::Decoder {
        codec: "swscale".to_owned(),
        message: error.to_string(),
    })?;
    let mut rgb = ffmpeg::frame::Video::empty();
    scaler.run(picture, &mut rgb).map_err(|error| MediaError::Decoder {
        codec: "swscale".to_owned(),
        message: error.to_string(),
    })?;
    copy_rows(&rgb, target)
}

/// The previous FFmpeg log level, restored when the cover pass ends.
struct Quiet(Option<Level>);

impl Quiet {
    fn new() -> Self {
        let previous = log::get_level().ok();
        log::set_level(Level::Error);
        Self(previous)
    }
}

impl Drop for Quiet {
    fn drop(&mut self) {
        if let Some(level) = self.0 {
            log::set_level(level);
        }
    }
}
