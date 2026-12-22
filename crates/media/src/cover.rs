//! The container's attached picture, decoded once for the cover visualisation.
//!
//! Cover art is decorative: a container may carry a broken picture, or an
//! unsupported format, and neither should stop the audio. Every failure here is
//! therefore `None`; the player simply does not offer the cover mode. The
//! picture is converted to RGB24 and capped at one megapixel, which is the same
//! budget the default layout gives the screen.
//!
//! The bytes are decoded with the pure-Rust `image` crate, not FFmpeg. The
//! static prefix is configured `--disable-autodetect`, so it links no zlib and
//! FFmpeg's PNG decoder is compiled out; most embedded artwork is PNG, so going
//! through FFmpeg would silently drop the common case. `image` decodes PNG and
//! JPEG from the packet bytes with no system library. The pure backend reads
//! the tag pictures with `lofty`; the FFmpeg backend reads the attached
//! picture packet.

use frame::{Frame, PixelFormat, Size};
use io::Location;

#[cfg(feature = "pure-rust")]
use crate::types::IoSource;

/// The most pixels a decoded cover may have before the visualisation scales it.
const COVER_MAX_PIXELS: u64 = 1_000_000;

/// Remote audio skips embedded-cover probing; video already has its picture.
pub(crate) fn should_probe(location: &Location, has_video: bool) -> bool {
    !location.is_remote() && !has_video
}

/// Decodes `path`'s attached picture from the container's attached-picture
/// stream (FFmpeg backend).
#[cfg(feature = "ffmpeg")]
pub(crate) fn load_attached(mut input: ffmpeg_next::format::context::Input) -> Option<Frame> {
    let index = crate::input::attached_picture(&input)?.index();
    // The attached picture is a single packet holding the encoded image file
    // (a PNG or JPEG), which is exactly what `image` wants.
    let packet = input
        .packets()
        .find(|(stream, _)| stream.index() == index)
        .map(|(_, packet)| packet)?;
    decode(packet.data()?)
}

/// Decodes the first embedded picture from the file's tag frames (pure
/// backend). Prefers the front cover, then falls back to the first picture.
#[cfg(feature = "pure-rust")]
pub(crate) fn load_lofty(source: IoSource) -> Option<Frame> {
    use lofty::file::TaggedFileExt;
    use lofty::picture::{Picture, PictureType};
    use lofty::probe::Probe;

    let tagged = Probe::new(source).guess_file_type().ok()?.read().ok()?;
    let mut fallback: Option<&Picture> = None;
    for tag in tagged.tags() {
        for picture in tag.pictures() {
            if picture.pic_type() == PictureType::CoverFront {
                if let Some(frame) = decode(picture.data()) {
                    return Some(frame);
                }
            } else if fallback.is_none() {
                fallback = Some(picture);
            }
        }
    }
    fallback.and_then(|picture| decode(picture.data()))
}

/// Decodes the picture bytes with the `image` crate, caps them at the cover
/// budget and returns tightly packed RGB24.
fn decode(bytes: &[u8]) -> Option<Frame> {
    let picture = image::load_from_memory(bytes).ok()?.to_rgb8();
    let source = Size::new(picture.width(), picture.height());
    if source.is_empty() {
        return None;
    }
    let target = frame::cap_pixels(source, COVER_MAX_PIXELS);
    let data = if target == source {
        picture.into_raw()
    } else {
        image::imageops::resize(
            &picture,
            target.width,
            target.height,
            image::imageops::FilterType::Triangle,
        )
        .into_raw()
    };
    Frame::new(target, PixelFormat::Rgb24, data).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_audio_skips_cover_probing_and_local_audio_keeps_it() {
        let remote = Location::Http("https://example.invalid/song.mp3".to_owned());
        assert!(!should_probe(&remote, false));

        let local = Location::from_path(std::path::Path::new("song.mp3"));
        assert!(should_probe(&local, false));
        assert!(!should_probe(&local, true));
    }
}
