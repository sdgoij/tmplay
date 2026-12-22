//! Probing the container: the streams a playback needs and the metadata the
//! player shows before it draws.
//!
//! Everything here is read once, at startup, so a missing codec or an absent
//! video stream is an exit code before the alternate screen is entered.

use std::time::Duration;

use io::Location;

use ffmpeg::codec::Parameters;
use ffmpeg::format::context::Input;
use ffmpeg::format::stream::Disposition;
use ffmpeg::packet::side_data::Type as SideDataType;
use ffmpeg::{Rational, media};
use ffmpeg_next as ffmpeg;
use frame::Rotation;

use crate::error::MediaError;
use crate::rate::FrameRate;
use crate::rotation;

/// The video stream a playback decodes, and the numbers its decoder needs.
pub(crate) struct VideoStream {
    pub index: usize,
    pub parameters: Parameters,
    pub time_base: Rational,
    pub rate: Option<FrameRate>,
    pub rotation: Rotation,
}

/// The first audio stream, when the container has one.
pub(crate) struct AudioStream {
    pub index: usize,
    pub parameters: Parameters,
    pub time_base: Rational,
}

pub(crate) struct Streams {
    pub duration: Option<Duration>,
    pub video: Option<VideoStream>,
    pub audio: Option<AudioStream>,
}

/// Finds the streams to play.
///
/// Either stream may be absent: an audio-only file plays with visualisations,
/// and a video-only file plays with the monotonic clock (ADR 004). A container
/// with neither is exit 5.
pub(crate) fn probe(input: &Input, location: &Location) -> Result<Streams, MediaError> {
    let duration = container_duration(input);

    let video = video_stream(input).map(|stream| VideoStream {
        index: stream.index(),
        parameters: stream.parameters(),
        time_base: stream.time_base(),
        // `avg_frame_rate` is the presentation rate for a variable-rate
        // file; `r_frame_rate` is the decoder's ceiling and the fallback.
        rate: rate_from_rational(stream.avg_frame_rate()).or_else(|| rate_from_rational(stream.rate())),
        rotation: stream_rotation(&stream),
    });

    let audio = input.streams().best(media::Type::Audio).map(|stream| AudioStream {
        index: stream.index(),
        parameters: stream.parameters(),
        time_base: stream.time_base(),
    });

    if video.is_none() && audio.is_none() {
        return Err(MediaError::no_stream(location));
    }

    Ok(Streams { duration, video, audio })
}

/// The video stream to decode, if the container has a real one.
///
/// An audio file with embedded cover art carries the picture as a video stream
/// with the `attached_pic` disposition. Playing it as video would show one
/// frame and then leave the status row at that frame's clock value while the
/// audio continues; the right behaviour is to treat the file as audio-only.
/// `best` preserves FFmpeg's selection for normal containers, and the scan
/// only steps in when the best stream is the attached picture (or there is no
/// best stream).
fn video_stream(input: &Input) -> Option<ffmpeg::Stream<'_>> {
    match input.streams().best(media::Type::Video) {
        Some(stream) if !is_attached_picture(&stream) => Some(stream),
        _ => input
            .streams()
            .find(|stream| stream.parameters().medium() == media::Type::Video && !is_attached_picture(stream)),
    }
}

/// The container's attached picture, if it has one.
pub(crate) fn attached_picture(input: &Input) -> Option<ffmpeg::Stream<'_>> {
    input.streams().find(is_attached_picture)
}

fn is_attached_picture(stream: &ffmpeg::Stream<'_>) -> bool {
    stream.disposition().contains(Disposition::ATTACHED_PIC)
}

/// `avformat` reports an input's duration in `AV_TIME_BASE` units, which are
/// microseconds. A negative or zero duration is "unknown", not "empty".
pub(crate) fn container_duration(input: &Input) -> Option<Duration> {
    let micros = input.duration();
    if micros > 0 {
        u64::try_from(micros).ok().map(Duration::from_micros)
    } else {
        None
    }
}

fn rate_from_rational(value: Rational) -> Option<FrameRate> {
    FrameRate::from_parts(i64::from(value.numerator()), i64::from(value.denominator()))
}

/// Reads the display matrix, then the older `rotate` metadata.
///
/// A display matrix is the only 36-byte side data this layer converts. The
/// length is checked before the type so an unknown type from a rolling FFmpeg
/// build is skipped instead of being converted (ADR 003).
fn stream_rotation(stream: &ffmpeg::Stream<'_>) -> Rotation {
    for data in stream.side_data() {
        let bytes = data.data();
        if bytes.len() != 36 {
            continue;
        }
        if data.kind() == SideDataType::DisplayMatrix
            && let Some(rotation) = rotation::from_display_matrix(bytes)
        {
            return rotation;
        }
    }
    stream
        .metadata()
        .get("rotate")
        .and_then(rotation::from_tag)
        .unwrap_or_default()
}

/// Converts a media position into the units `avformat_seek_file` expects.
///
/// The seek is issued with `stream_index = -1`, which reads its target in
/// `AV_TIME_BASE` (microseconds), not in a stream's timebase. Rounding down
/// keeps the demuxer on or before the target; the decoder's PTS floor discards
/// the residue either way.
pub(crate) fn seek_timestamp(nanos: u64) -> i64 {
    let micros = u128::from(nanos) / 1_000;
    i64::try_from(micros).unwrap_or(i64::MAX)
}

#[cfg(test)]
// A test may `expect` with a message; production code may not.
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    // The expected values are the integer definition of a microsecond, not
    // this function's output.
    #[test]
    fn one_second_is_a_million_microseconds() {
        assert_eq!(seek_timestamp(1_000_000_000), 1_000_000);
        assert_eq!(seek_timestamp(500_000_000), 500_000);
    }

    #[test]
    fn a_sub_microsecond_position_rounds_down() {
        assert_eq!(seek_timestamp(999), 0);
        assert_eq!(seek_timestamp(1_999), 1);
    }

    #[test]
    fn the_largest_position_still_fits_a_timestamp() {
        // u64::MAX nanoseconds is 18.4e15 microseconds, well inside i64.
        assert_eq!(seek_timestamp(u64::MAX), 18_446_744_073_709_551);
    }
}
