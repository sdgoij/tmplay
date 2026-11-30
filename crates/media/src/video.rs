//! In-process demux and video decode through the linked FFmpeg.
//!
//! The decoder owns the demuxer and the single video decoder for one playback.
//! It hands out owned `frame::Frame`s and integer nanosecond timestamps; no
//! borrowed `ffmpeg::Frame` and no `ffmpeg::Packet` escapes this module.

use ffmpeg_next as ffmpeg;

use std::path::{Path, PathBuf};
use std::time::Duration;

use ffmpeg::codec::decoder;
use ffmpeg::format::{self, Pixel};
use ffmpeg::packet::side_data::Type as SideDataType;
use ffmpeg::software::scaling::{self, Flags};
use ffmpeg::{Error, Packet, Rational};
use frame::{Frame as PixelFrame, PixelFormat, Rotation, Size};

use crate::error::MediaError;
use crate::rate::{FrameRate, rescale_nanos};
use crate::rotation;

/// What a playback needs to know before the first frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaInfo {
    /// The container's duration, when the format reports one.
    pub duration: Option<Duration>,
    /// The display width after the container's rotation is applied.
    pub width: u32,
    /// The display height after the container's rotation is applied.
    pub height: u32,
    /// The average frame rate, when the container reports one.
    pub frame_rate: Option<FrameRate>,
    /// The clockwise rotation the container asks the display to apply.
    pub rotation: Rotation,
    /// The codec's short name, for a status line or an error.
    pub codec: &'static str,
}

/// One decoded frame with its presentation time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoFrame {
    /// Nanoseconds in the stream's own timeline, not rebased by the player.
    pub pts_nanos: u64,
    /// RGB24 pixels at the size passed to [`VideoDecoder::set_target`].
    pub image: PixelFrame,
}

/// A demuxer and decoder for one video stream.
pub struct VideoDecoder {
    path: PathBuf,
    input: format::context::Input,
    stream: usize,
    codec: &'static str,
    time_base: Rational,
    rate: Option<FrameRate>,
    rotation: Rotation,
    info: MediaInfo,
    decoder: decoder::Video,
    target: Option<Size>,
    scaler: Option<Scaler>,
    /// Frames before this timestamp are seek residue and are discarded.
    floor: Option<u64>,
    /// The timeline a PTS-less stream is indexed from, reset by a seek.
    fallback_base: u64,
    index: u64,
    pending_packet: Option<Packet>,
    read_eof: bool,
    eof_sent: bool,
}

impl VideoDecoder {
    /// Opens `path` and finds its best video stream.
    ///
    /// The decoder is opened here, not on the first frame, so a missing codec
    /// is a startup error rather than a mid-playback one.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, MediaError> {
        crate::init()?;
        let path = path.as_ref().to_path_buf();
        let input = format::input(&path).map_err(|error| MediaError::open(&path, error))?;

        let duration = container_duration(&input);

        let (stream, codec, rotation, time_base, rate, decoder) = {
            let stream = input
                .streams()
                .best(ffmpeg::media::Type::Video)
                .ok_or_else(|| MediaError::no_video_stream(&path))?;
            let parameters = stream.parameters();
            let id = parameters.id();
            let codec = id.name();
            if decoder::find(id).is_none() {
                return Err(MediaError::codec_unavailable(codec));
            }
            let decoder = ffmpeg::codec::context::Context::from_parameters(parameters)
                .map_err(|error| MediaError::decoder(codec, error))?
                .decoder()
                .video()
                .map_err(|error| MediaError::decoder(codec, error))?;
            (
                stream.index(),
                codec,
                stream_rotation(&stream),
                stream.time_base(),
                FrameRate::from_rational(stream.avg_frame_rate()).or_else(|| FrameRate::from_rational(stream.rate())),
                decoder,
            )
        };

        let coded = Size::new(decoder.width(), decoder.height());
        let (width, height) = if rotation.swaps_dimensions() {
            (coded.height, coded.width)
        } else {
            (coded.width, coded.height)
        };
        let info = MediaInfo {
            duration,
            width,
            height,
            frame_rate: rate,
            rotation,
            codec,
        };

        Ok(Self {
            path,
            input,
            stream,
            codec,
            time_base,
            rate,
            rotation,
            info,
            decoder,
            target: None,
            scaler: None,
            floor: None,
            fallback_base: 0,
            index: 0,
            pending_packet: None,
            read_eof: false,
            eof_sent: false,
        })
    }

    pub const fn info(&self) -> MediaInfo {
        self.info
    }

    /// Sets the RGB24 geometry the next frames must have.
    ///
    /// The scaler is rebuilt lazily; calling this between frames is how a
    /// resize or a new layout is applied.
    pub fn set_target(&mut self, target: Size) -> Result<(), MediaError> {
        if target.is_empty() {
            return Err(MediaError::EmptyTarget);
        }
        self.target = Some(target);
        self.scaler = None;
        Ok(())
    }

    pub const fn target(&self) -> Option<Size> {
        self.target
    }

    /// Decodes the next frame, or `None` at the end of the stream.
    pub fn next_frame(&mut self) -> Result<Option<VideoFrame>, MediaError> {
        loop {
            let mut decoded = ffmpeg::frame::Video::empty();
            match self.decoder.receive_frame(&mut decoded) {
                Ok(()) => {
                    let pts_nanos = self.pts_nanos(&decoded);
                    self.index = self.index.saturating_add(1);
                    if self.floor.is_some_and(|floor| pts_nanos < floor) {
                        continue;
                    }
                    self.floor = None;
                    return self.emit(&decoded, pts_nanos).map(Some);
                }
                Err(Error::Eof) => return Ok(None),
                Err(error) if is_again(&error) => {
                    if self.eof_sent {
                        return Ok(None);
                    }
                    self.advance()?;
                }
                Err(error) => return Err(MediaError::decode(self.codec, error)),
            }
        }
    }

    /// Seeks to `position`, then discards frames before it.
    ///
    /// The demuxer seeks to the keyframe at or before the target; the floor
    /// makes [`next_frame`](Self::next_frame) decode forward and drop the
    /// frames in between, so the first returned frame is at or after the
    /// requested position.
    pub fn seek(&mut self, position: Duration) -> Result<(), MediaError> {
        let nanos = position.as_nanos();
        let timestamp = seek_timestamp(nanos, self.time_base);
        self.input.seek(timestamp, ..timestamp).map_err(MediaError::seek)?;
        self.decoder.flush();
        self.scaler = None;
        self.floor = Some(u64::try_from(nanos).unwrap_or(u64::MAX));
        self.fallback_base = u64::try_from(nanos).unwrap_or(u64::MAX);
        self.index = 0;
        self.pending_packet = None;
        self.read_eof = false;
        self.eof_sent = false;
        Ok(())
    }

    fn advance(&mut self) -> Result<(), MediaError> {
        if let Some(packet) = self.pending_packet.take() {
            match self.decoder.send_packet(&packet) {
                Ok(()) => return Ok(()),
                Err(error) if is_again(&error) => {
                    self.pending_packet = Some(packet);
                    return Ok(());
                }
                Err(error) => return Err(MediaError::decode(self.codec, error)),
            }
        }

        if self.read_eof {
            if !self.eof_sent {
                match self.decoder.send_eof() {
                    Ok(()) => self.eof_sent = true,
                    Err(error) if is_again(&error) => {}
                    Err(error) => return Err(MediaError::decode(self.codec, error)),
                }
            }
            return Ok(());
        }

        loop {
            let mut packet = Packet::empty();
            match packet.read(&mut self.input) {
                Ok(()) => {
                    if packet.stream() != self.stream {
                        continue;
                    }
                    match self.decoder.send_packet(&packet) {
                        Ok(()) => return Ok(()),
                        Err(error) if is_again(&error) => {
                            self.pending_packet = Some(packet);
                            return Ok(());
                        }
                        Err(error) => return Err(MediaError::decode(self.codec, error)),
                    }
                }
                Err(Error::Eof) => {
                    self.read_eof = true;
                    return Ok(());
                }
                Err(Error::InvalidData) => continue,
                Err(error) => return Err(MediaError::decode(self.codec, error)),
            }
        }
    }

    fn pts_nanos(&self, decoded: &ffmpeg::frame::Video) -> u64 {
        if let Some(pts) = decoded.pts().or_else(|| decoded.timestamp())
            && let Some(nanos) = rescale_nanos(pts, self.time_base)
        {
            return nanos;
        }
        let rate = self.rate.unwrap_or(FrameRate::FALLBACK);
        self.fallback_base.saturating_add(rate.frame_nanos(self.index))
    }

    fn emit(&mut self, decoded: &ffmpeg::frame::Video, pts_nanos: u64) -> Result<VideoFrame, MediaError> {
        let target = self.target.ok_or(MediaError::TargetMissing)?;
        let output = if self.rotation.swaps_dimensions() {
            Size::new(target.height, target.width)
        } else {
            target
        };

        let rebuild = match &self.scaler {
            Some(scaler) => !scaler.matches(decoded.format(), decoded.width(), decoded.height(), output),
            None => true,
        };
        if rebuild {
            self.scaler = Some(Scaler::new(
                decoded.format(),
                Size::new(decoded.width(), decoded.height()),
                output,
            )?);
        }
        let Some(scaler) = self.scaler.as_mut() else {
            return Err(MediaError::TargetMissing);
        };
        let rgb = scaler.run(decoded)?;
        let image = copy_rows(rgb, output)?;

        let image = if self.rotation == Rotation::None {
            image
        } else {
            image.rotated(self.rotation)?
        };
        if image.size() != target {
            return Err(MediaError::Geometry {
                expected: target,
                actual: image.size(),
            });
        }

        Ok(VideoFrame { pts_nanos, image })
    }
}

impl std::fmt::Debug for VideoDecoder {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("VideoDecoder")
            .field("path", &self.path)
            .field("info", &self.info)
            .field("target", &self.target)
            .finish_non_exhaustive()
    }
}

struct Scaler {
    source_format: Pixel,
    source: Size,
    output: Size,
    context: scaling::Context,
    buffer: ffmpeg::frame::Video,
}

impl Scaler {
    fn new(source_format: Pixel, source: Size, output: Size) -> Result<Self, MediaError> {
        let context = scaling::Context::get(
            source_format,
            source.width,
            source.height,
            Pixel::RGB24,
            output.width,
            output.height,
            Flags::BILINEAR,
        )
        .map_err(|error| MediaError::Decoder {
            codec: "swscale".to_owned(),
            message: error.to_string(),
        })?;
        Ok(Self {
            source_format,
            source,
            output,
            context,
            buffer: ffmpeg::frame::Video::empty(),
        })
    }

    fn matches(&self, format: Pixel, width: u32, height: u32, output: Size) -> bool {
        self.source_format == format && self.source == Size::new(width, height) && self.output == output
    }

    fn run(&mut self, input: &ffmpeg::frame::Video) -> Result<&ffmpeg::frame::Video, MediaError> {
        self.context
            .run(input, &mut self.buffer)
            .map_err(|error| MediaError::Decoder {
                codec: "swscale".to_owned(),
                message: error.to_string(),
            })?;
        Ok(&self.buffer)
    }
}

fn copy_rows(video: &ffmpeg::frame::Video, size: Size) -> Result<PixelFrame, MediaError> {
    let width = size.width as usize;
    let height = size.height as usize;
    let row = width * 3;
    let stride = video.stride(0);
    if stride < row {
        return Err(MediaError::Surface {
            message: format!("stride {stride} is shorter than the {row}-byte row"),
        });
    }
    let plane = video.data(0);
    let needed = stride
        .checked_mul(height.saturating_sub(1))
        .and_then(|offset| offset.checked_add(row))
        .ok_or_else(|| MediaError::Surface {
            message: "the surface size overflowed".to_owned(),
        })?;
    if plane.len() < needed {
        return Err(MediaError::Surface {
            message: format!("the plane holds {} bytes, {needed} are needed", plane.len()),
        });
    }

    let mut data = Vec::with_capacity(row * height);
    for y in 0..height {
        let start = y * stride;
        data.extend_from_slice(&plane[start..start + row]);
    }
    PixelFrame::new(size, PixelFormat::Rgb24, data).map_err(MediaError::Image)
}

fn container_duration(input: &format::context::Input) -> Option<Duration> {
    // `avformat` reports an input's duration in AV_TIME_BASE units, which are
    // microseconds.
    let micros = input.duration();
    if micros > 0 {
        u64::try_from(micros).ok().map(Duration::from_micros)
    } else {
        None
    }
}

fn stream_rotation(stream: &ffmpeg::Stream<'_>) -> Rotation {
    for data in stream.side_data() {
        let bytes = data.data();
        // A display matrix is the only 36-byte side data this layer reads. The
        // length is checked before the type so an unknown type from a rolling
        // FFmpeg build is skipped without being converted.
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

fn seek_timestamp(nanos: u128, time_base: Rational) -> i64 {
    let numerator = i128::from(time_base.numerator());
    let denominator = i128::from(time_base.denominator());
    let scaled = if numerator > 0 && denominator > 0 {
        i128::try_from(nanos)
            .unwrap_or(i128::MAX)
            .saturating_mul(denominator)
            .saturating_div(numerator.saturating_mul(1_000_000_000))
    } else {
        // A stream without a usable timebase can still be asked for a
        // millisecond position.
        i128::try_from(nanos / 1_000_000).unwrap_or(i128::MAX)
    };
    i64::try_from(scaled).unwrap_or(if scaled < 0 { i64::MIN } else { i64::MAX })
}

fn is_again(error: &Error) -> bool {
    matches!(error, Error::Other { errno } if *errno == ffmpeg::error::EAGAIN)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_millisecond_timebase_seeks_in_milliseconds() {
        let target = Duration::from_millis(1500);
        assert_eq!(seek_timestamp(target.as_nanos(), Rational(1, 1000)), 1500);
    }

    #[test]
    fn a_10240_timebase_seeks_in_that_timebase() {
        let target = Duration::from_millis(100);
        assert_eq!(seek_timestamp(target.as_nanos(), Rational(1, 10_240)), 1024);
    }

    #[test]
    fn a_degenerate_timebase_falls_back_to_milliseconds() {
        let target = Duration::from_millis(250);
        assert_eq!(seek_timestamp(target.as_nanos(), Rational(0, 1)), 250);
    }

    #[test]
    fn only_eagain_is_a_retry() {
        assert!(is_again(&Error::Other {
            errno: ffmpeg::error::EAGAIN
        }));
        assert!(!is_again(&Error::Eof));
        assert!(!is_again(&Error::InvalidData));
    }
}
