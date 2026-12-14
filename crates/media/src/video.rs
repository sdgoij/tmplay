//! The video track: gather, scale, rotate and hand out frames in the byte
//! order the surface asked for.
//!
//! The decoder and the scaler are separate types on purpose. A scaler is not
//! `Send`, so it is created on the decode thread, where the frames live; the
//! track itself is what moves between threads.

// The one exception to the workspace's denied `unsafe`: the HDR detection
// reads the stream's colour description from its codec parameters before the
// decoder opens (ADR 009, amendment).
#![allow(unsafe_code)]

use std::collections::VecDeque;

use ffmpeg::codec::decoder;
use ffmpeg::format::Pixel;
use ffmpeg::software::scaling::{self, Flags};
use ffmpeg::util::color::{Primaries, TransferCharacteristic};
use ffmpeg::{Error, Packet, Rational};
use ffmpeg_next as ffmpeg;
use frame::{Frame as PixelFrame, PixelFormat, Rotation, Size};

use crate::error::MediaError;
use crate::media::Hdr;
use crate::rate::{FrameRate, rescale_nanos};

/// One decoded frame with its presentation time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoFrame {
    /// Nanoseconds in the stream's own timeline, not rebased by the player.
    pub pts_nanos: u64,
    /// Pixels in the requested format at the size passed to
    /// [`VideoFilter::set_target`].
    pub image: PixelFrame,
}

pub(crate) struct VideoTrack {
    pub stream: usize,
    codec: &'static str,
    time_base: Rational,
    rate: Option<FrameRate>,
    rotation: Rotation,
    bit_depth: u8,
    hdr: Option<Hdr>,
    decoder: decoder::Video,
    /// Frames before this timestamp are seek residue and are discarded.
    floor: Option<u64>,
    /// The timeline a PTS-less stream is indexed from, reset by a seek.
    fallback_base: u64,
    index: u64,
    eof_sent: bool,
    pub finished: bool,
}

impl VideoTrack {
    pub(crate) fn new(
        stream: usize,
        parameters: ffmpeg::codec::Parameters,
        time_base: Rational,
        rate: Option<FrameRate>,
        rotation: Rotation,
    ) -> Result<Self, MediaError> {
        let id = parameters.id();
        let codec = id.name();
        if decoder::find(id).is_none() {
            return Err(MediaError::codec_unavailable(codec));
        }

        // What the container claims about the picture's colour, read before
        // the decoder opens: dav1d overwrites the context's colour fields
        // from the bitstream's sequence header when it initialises, and an
        // encoder may write less there than the container does — SVT-AV1
        // writes only the matrix coefficients — so the parameters are the
        // only source that names the primaries and the transfer (ADR 009).
        let (primaries, transfer) = {
            // SAFETY: `as_ptr` points at the stream's `AVCodecParameters`,
            // kept alive by the handle's owner; the two fields are copied
            // out before the handle moves into the decoder context.
            let par = unsafe { &*parameters.as_ptr() };
            (par.color_primaries, par.color_trc)
        };
        let hdr = hdr(Primaries::from(primaries), TransferCharacteristic::from(transfer));

        let mut decoder = ffmpeg::codec::context::Context::from_parameters(parameters)
            .map_err(|error| MediaError::decoder(codec, error))?
            .decoder()
            .video()
            .map_err(|error| MediaError::decoder(codec, error))?;
        // The decoder rescales its output timestamps against the packet
        // timebase. Without it, a decoder that skips leading samples cannot
        // shift the first frame and loses its PTS.
        decoder.set_packet_time_base(time_base);

        // The sample depth of the picture that actually decodes; the decoder
        // knows it from the stream, and the container does not have to.
        let bit_depth = bit_depth(decoder.format());

        Ok(Self {
            stream,
            codec,
            time_base,
            rate,
            rotation,
            bit_depth,
            hdr,
            decoder,
            floor: None,
            fallback_base: 0,
            index: 0,
            eof_sent: false,
            finished: false,
        })
    }

    pub(crate) const fn codec(&self) -> &'static str {
        self.codec
    }

    pub(crate) const fn rotation(&self) -> Rotation {
        self.rotation
    }

    pub(crate) const fn rate(&self) -> Option<FrameRate> {
        self.rate
    }

    pub(crate) fn coded_size(&self) -> Size {
        Size::new(self.decoder.width(), self.decoder.height())
    }

    pub(crate) fn bit_depth(&self) -> u8 {
        self.bit_depth
    }

    pub(crate) fn hdr(&self) -> Option<Hdr> {
        self.hdr
    }

    /// Sends a packet, or returns it when the decoder wants a drain first.
    pub(crate) fn send(&mut self, packet: Packet) -> Result<Option<Packet>, MediaError> {
        match self.decoder.send_packet(&packet) {
            Ok(()) => Ok(None),
            Err(error) if is_again(&error) => Ok(Some(packet)),
            Err(error) => Err(MediaError::decode(self.codec, error)),
        }
    }

    /// Signals end of stream; `true` once the decoder has accepted it.
    pub(crate) fn finish(&mut self) -> Result<bool, MediaError> {
        if self.eof_sent {
            return Ok(true);
        }
        match self.decoder.send_eof() {
            Ok(()) => {
                self.eof_sent = true;
                Ok(true)
            }
            Err(error) if is_again(&error) => Ok(false),
            Err(error) => Err(MediaError::decode(self.codec, error)),
        }
    }

    /// Emits every decoded frame available; returns how many were queued.
    pub(crate) fn drain(
        &mut self,
        filter: &mut VideoFilter,
        queue: &mut VecDeque<VideoFrame>,
    ) -> Result<usize, MediaError> {
        let mut emitted: usize = 0;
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
                    queue.push_back(filter.render(&decoded, pts_nanos, self.rotation)?);
                    emitted = emitted.saturating_add(1);
                }
                Err(Error::Eof) => {
                    self.finished = true;
                    return Ok(emitted);
                }
                Err(error) if is_again(&error) => {
                    if self.eof_sent {
                        self.finished = true;
                    }
                    return Ok(emitted);
                }
                Err(error) => return Err(MediaError::decode(self.codec, error)),
            }
        }
    }

    pub(crate) fn seek(&mut self, target_nanos: u64) {
        self.decoder.flush();
        self.floor = Some(target_nanos);
        self.fallback_base = target_nanos;
        self.index = 0;
        self.eof_sent = false;
        self.finished = false;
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
}

/// The scaler and the target geometry, created on the decode thread.
pub(crate) struct VideoFilter {
    target: Option<Size>,
    /// The byte order the surface uploads; the terminal takes RGB24 and the
    /// window takes BGRA (ADR 0013).
    format: PixelFormat,
    scaler: Option<Scaler>,
}

impl VideoFilter {
    pub(crate) const fn new() -> Self {
        Self {
            target: None,
            format: PixelFormat::Rgb24,
            scaler: None,
        }
    }

    /// Sets the layout's exact rectangle; the next frame builds a scaler.
    pub(crate) fn set_target(&mut self, target: Size) {
        self.target = Some(target);
        self.scaler = None;
    }

    /// Sets the pixel format of the frames this filter produces.
    pub(crate) fn set_format(&mut self, format: PixelFormat) {
        if self.format != format {
            self.format = format;
            self.scaler = None;
        }
    }

    /// Drops the scaler, whose buffers may hold frames from before a seek.
    pub(crate) fn reset(&mut self) {
        self.scaler = None;
    }

    fn render(
        &mut self,
        decoded: &ffmpeg::frame::Video,
        pts_nanos: u64,
        rotation: Rotation,
    ) -> Result<VideoFrame, MediaError> {
        let target = self.target.ok_or(MediaError::TargetMissing)?;
        let output = if rotation.swaps_dimensions() {
            Size::new(target.height, target.width)
        } else {
            target
        };

        let rebuild = match &self.scaler {
            Some(scaler) => !scaler.matches(decoded.format(), decoded.width(), decoded.height(), output, self.format),
            None => true,
        };
        if rebuild {
            self.scaler = Some(Scaler::new(
                decoded.format(),
                Size::new(decoded.width(), decoded.height()),
                output,
                self.format,
            )?);
        }
        let Some(scaler) = self.scaler.as_mut() else {
            return Err(MediaError::TargetMissing);
        };
        let rgb = scaler.run(decoded)?;
        let image = copy_rows(rgb, output, self.format)?;

        let image = if rotation == Rotation::None {
            image
        } else {
            image.rotated(rotation)?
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

struct Scaler {
    source_format: Pixel,
    source: Size,
    output: Size,
    output_format: PixelFormat,
    context: scaling::Context,
    buffer: ffmpeg::frame::Video,
}

impl Scaler {
    fn new(source_format: Pixel, source: Size, output: Size, output_format: PixelFormat) -> Result<Self, MediaError> {
        let target = match output_format {
            PixelFormat::Rgb24 => Pixel::RGB24,
            PixelFormat::Rgba32 => Pixel::RGBA,
            PixelFormat::Bgra32 => Pixel::BGRA,
        };
        let context = scaling::Context::get(
            source_format,
            source.width,
            source.height,
            target,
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
            output_format,
            context,
            buffer: ffmpeg::frame::Video::empty(),
        })
    }

    fn matches(&self, format: Pixel, width: u32, height: u32, output: Size, output_format: PixelFormat) -> bool {
        self.source_format == format
            && self.source == Size::new(width, height)
            && self.output == output
            && self.output_format == output_format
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

pub(crate) fn copy_rows(
    video: &ffmpeg::frame::Video,
    size: Size,
    format: PixelFormat,
) -> Result<PixelFrame, MediaError> {
    let width = size.width as usize;
    let height = size.height as usize;
    let row = width * format.bytes_per_pixel();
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
    PixelFrame::new(size, format, data).map_err(MediaError::Image)
}

pub(crate) fn is_again(error: &Error) -> bool {
    matches!(error, Error::Other { errno } if *errno == ffmpeg::error::EAGAIN)
}

/// The sample depth a decoded pixel format carries.
fn bit_depth(format: Pixel) -> u8 {
    match format {
        Pixel::YUV420P10LE | Pixel::YUV422P10LE | Pixel::YUV444P10LE | Pixel::P010LE | Pixel::P210LE => 10,
        Pixel::YUV420P12LE | Pixel::YUV422P12LE | Pixel::YUV444P12LE => 12,
        _ => 8,
    }
}

/// The wide-gamut transfer a colour description names.
fn hdr(primaries: Primaries, transfer: TransferCharacteristic) -> Option<Hdr> {
    if primaries != Primaries::BT2020 {
        return None;
    }
    match transfer {
        TransferCharacteristic::SMPTE2084 => Some(Hdr::Pq),
        TransferCharacteristic::ARIB_STD_B67 => Some(Hdr::Hlg),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bit_depth_follows_the_pixel_format() {
        assert_eq!(bit_depth(Pixel::YUV420P), 8);
        assert_eq!(bit_depth(Pixel::RGB24), 8);
        assert_eq!(bit_depth(Pixel::YUV420P10LE), 10);
        assert_eq!(bit_depth(Pixel::P010LE), 10);
        assert_eq!(bit_depth(Pixel::YUV422P12LE), 12);
    }

    #[test]
    fn only_a_wide_gamut_transfer_is_hdr() {
        assert_eq!(hdr(Primaries::BT2020, TransferCharacteristic::SMPTE2084), Some(Hdr::Pq));
        assert_eq!(
            hdr(Primaries::BT2020, TransferCharacteristic::ARIB_STD_B67),
            Some(Hdr::Hlg)
        );
        assert_eq!(hdr(Primaries::BT2020, TransferCharacteristic::BT709), None);
        assert_eq!(hdr(Primaries::BT709, TransferCharacteristic::SMPTE2084), None);
        assert_eq!(hdr(Primaries::Unspecified, TransferCharacteristic::Unspecified), None);
    }
}
