//! The pure-Rust video track: H.264 and AV1 in, scaled RGB24/BGRA frames out.
//!
//! Symphonia demuxes the container's video samples; `rusty_h264` decodes
//! 8-bit 4:2:0 H.264 and `fabric_av1` decodes 8/10-bit 4:2:0 AV1 into planar
//! YUV; `yuv` converts the planes to the requested byte order and `pic-scale`
//! resizes them to the layout's target. H.264 frames are reordered from decode
//! order to display order by POC before presentation time is assigned.

use std::collections::VecDeque;
use std::sync::Arc;

use fabric_av1::{Decoder as Av1Decoder, Picture as Av1Picture, Samples as Av1Samples};
use frame::{Frame as PixelFrame, PixelFormat, Rotation, Size};
use rusty_h264::{Decoder, YuvFrame};
use symphonia::core::codecs::video::VideoCodecParameters;
use symphonia::core::codecs::video::well_known::CODEC_ID_AV1;
use symphonia::core::codecs::video::well_known::CODEC_ID_H264;
use symphonia::core::codecs::video::well_known::extra_data::VIDEO_EXTRA_DATA_ID_AV1_DECODER_CONFIG;
use symphonia::core::codecs::video::well_known::extra_data::VIDEO_EXTRA_DATA_ID_AVC_DECODER_CONFIG;
use symphonia::core::packet::Packet;
use symphonia::core::units::TimeBase;

use crate::error::MediaError;
use crate::media::Hdr;
use crate::rate::{FrameRate, rescale_nanos};
use crate::types::VideoFrame;

/// How many decoded pictures stay buffered while POC reorders B-pictures.
const REORDER_DELAY: usize = 2;

pub(crate) struct VideoTrack {
    pub track_id: u32,
    codec: &'static str,
    time_base: TimeBase,
    coded: Size,
    bit_depth: u8,
    rotation: Rotation,
    hdr: Option<Hdr>,
    decoder: VideoDecoder,
    presentation: Presentation,
    pub finished: bool,
}

enum VideoDecoder {
    H264(Box<H264State>),
    Av1(Av1State),
}

struct H264State {
    decoder: Decoder,
    config: H264Config,
    /// Scratch buffer for the Annex-B access unit handed to the decoder.
    annex: Vec<u8>,
    /// The decoder was reset, so the next access unit must carry the SPS/PPS.
    need_params: bool,
    reorder: Vec<(i32, YuvFrame)>,
}

struct Av1State {
    decoder: Av1Decoder,
    /// The validated `av1C` record, replayed when a seek rebuilds the decoder.
    config: Option<Vec<u8>>,
}

/// Timing, filtering and presentation state shared by both codecs.
struct Presentation {
    rate: Option<FrameRate>,
    rotation: Rotation,
    filter: VideoFilter,
    floor: Option<u64>,
    timeline_base: Option<u64>,
    display_index: u64,
}

impl Presentation {
    const fn new(rate: Option<FrameRate>, rotation: Rotation) -> Self {
        Self {
            rate,
            rotation,
            filter: VideoFilter::new(),
            floor: None,
            timeline_base: None,
            display_index: 0,
        }
    }

    fn set_target(&mut self, target: Size) {
        self.filter.set_target(target);
    }

    fn set_format(&mut self, format: PixelFormat) {
        self.filter.set_format(format);
    }

    fn emit(&mut self, frame: PlanarFrame, queue: &mut VecDeque<VideoFrame>) -> Result<(), MediaError> {
        let base = self.timeline_base.unwrap_or(0);
        let rate = self.rate.unwrap_or(FrameRate::FALLBACK);
        let pts_nanos = base.saturating_add(rate.frame_nanos(self.display_index));
        self.display_index = self.display_index.saturating_add(1);
        if let Some(floor) = self.floor {
            if pts_nanos < floor {
                return Ok(());
            }
            self.floor = None;
        }
        queue.push_back(self.filter.render(&frame, pts_nanos, self.rotation)?);
        Ok(())
    }

    fn seek(&mut self, target_nanos: u64) {
        self.floor = Some(target_nanos);
        self.timeline_base = None;
        self.display_index = 0;
        self.filter.reset();
    }
}

impl VideoTrack {
    pub(crate) fn new(
        track_id: u32,
        params: &VideoCodecParameters,
        time_base: TimeBase,
        rate: Option<FrameRate>,
        rotation: Rotation,
        hdr: Option<Hdr>,
    ) -> Result<Self, MediaError> {
        let width = u32::from(params.width.unwrap_or(0));
        let height = u32::from(params.height.unwrap_or(0));
        let (codec, bit_depth, coded, decoder) = if params.codec == CODEC_ID_H264 {
            let extra = params
                .extra_data
                .iter()
                .find(|data| data.id == VIDEO_EXTRA_DATA_ID_AVC_DECODER_CONFIG)
                .or_else(|| params.extra_data.first())
                .map(|data| data.data.as_ref())
                .ok_or_else(|| MediaError::Decoder {
                    codec: "h264".to_owned(),
                    message: "the container has no AVC decoder configuration".to_owned(),
                })?;
            let config = parse_avcc(extra).ok_or_else(|| MediaError::Decoder {
                codec: "h264".to_owned(),
                message: "the AVC decoder configuration is malformed".to_owned(),
            })?;
            if width == 0 || height == 0 {
                return Err(MediaError::Decoder {
                    codec: "h264".to_owned(),
                    message: "the container did not name the picture size".to_owned(),
                });
            }
            (
                "h264",
                8,
                Size::new(width, height),
                VideoDecoder::H264(Box::new(H264State {
                    decoder: Decoder::new(),
                    config,
                    annex: Vec::new(),
                    need_params: true,
                    reorder: Vec::new(),
                })),
            )
        } else if params.codec == CODEC_ID_AV1 {
            if width == 0 || height == 0 {
                return Err(MediaError::Decoder {
                    codec: "av1".to_owned(),
                    message: "the container did not name the picture size".to_owned(),
                });
            }
            let (bit_depth, config, decoder) = av1_setup(params);
            (
                "av1",
                bit_depth,
                Size::new(width, height),
                VideoDecoder::Av1(Av1State { decoder, config }),
            )
        } else {
            return Err(MediaError::codec_unavailable(video_codec_name(params.codec)));
        };
        Ok(Self {
            track_id,
            codec,
            time_base,
            coded,
            bit_depth,
            rotation,
            hdr,
            decoder,
            presentation: Presentation::new(rate, rotation),
            finished: false,
        })
    }

    pub(crate) const fn codec(&self) -> &'static str {
        self.codec
    }

    pub(crate) const fn coded_size(&self) -> Size {
        self.coded
    }

    pub(crate) const fn bit_depth(&self) -> u8 {
        self.bit_depth
    }

    pub(crate) const fn rotation(&self) -> Rotation {
        self.rotation
    }

    pub(crate) const fn hdr(&self) -> Option<Hdr> {
        self.hdr
    }

    pub(crate) const fn rate(&self) -> Option<FrameRate> {
        self.presentation.rate
    }

    pub(crate) fn set_target(&mut self, target: Size) {
        self.presentation.set_target(target);
    }

    pub(crate) fn set_format(&mut self, format: PixelFormat) {
        self.presentation.set_format(format);
    }

    pub(crate) fn send_packet(&mut self, packet: &Packet, queue: &mut VecDeque<VideoFrame>) -> Result<(), MediaError> {
        if self.presentation.timeline_base.is_none() {
            let pts = rescale_nanos(
                packet.pts.get(),
                i64::from(self.time_base.numer.get()),
                i64::from(self.time_base.denom.get()),
            )
            .unwrap_or(0);
            self.presentation.timeline_base = Some(pts);
        }

        match &mut self.decoder {
            VideoDecoder::H264(state) => {
                let is_idr = state
                    .config
                    .convert_packet(&packet.data, state.need_params, &mut state.annex)?;
                // An IDR starts a new coded video sequence: the previous GOP's
                // reorder buffer is complete before the decoder sees it.
                if is_idr && !state.reorder.is_empty() {
                    state.flush_reorder(&mut self.presentation, queue)?;
                }
                let decoded = state.decoder.decode(&state.annex).map_err(|error| MediaError::Decode {
                    codec: "h264".to_owned(),
                    message: format!("{error:?}"),
                })?;
                state.need_params = false;
                if let Some(frame) = decoded {
                    let poc = state.decoder.last_poc();
                    state.reorder.push((poc, frame));
                    state.reorder.sort_by_key(|(poc, _)| *poc);
                    while state.reorder.len() > REORDER_DELAY {
                        if let Some((_, frame)) = pop_front_owned(&mut state.reorder) {
                            self.presentation.emit(PlanarFrame::from_h264(frame)?, queue)?;
                        }
                    }
                }
            }
            VideoDecoder::Av1(state) => {
                let pictures = state.decoder.decode(&packet.data).map_err(|error| MediaError::Decode {
                    codec: "av1".to_owned(),
                    message: format!("{error:?}"),
                })?;
                for picture in pictures {
                    self.presentation.emit(PlanarFrame::from_av1(picture)?, queue)?;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn finish(&mut self, queue: &mut VecDeque<VideoFrame>) -> Result<(), MediaError> {
        if self.finished {
            return Ok(());
        }
        if let VideoDecoder::H264(state) = &mut self.decoder {
            state.flush_reorder(&mut self.presentation, queue)?;
        }
        self.finished = true;
        Ok(())
    }

    pub(crate) fn seek(&mut self, target_nanos: u64) {
        match &mut self.decoder {
            VideoDecoder::H264(state) => {
                state.decoder = Decoder::new();
                state.need_params = true;
                state.reorder.clear();
            }
            VideoDecoder::Av1(state) => {
                state.decoder = av1_decoder(state.config.as_deref());
            }
        }
        self.presentation.seek(target_nanos);
        self.finished = false;
    }
}

impl H264State {
    fn flush_reorder(
        &mut self,
        presentation: &mut Presentation,
        queue: &mut VecDeque<VideoFrame>,
    ) -> Result<(), MediaError> {
        self.reorder.sort_by_key(|(poc, _)| *poc);
        while let Some((_, frame)) = pop_front_owned(&mut self.reorder) {
            presentation.emit(PlanarFrame::from_h264(frame)?, queue)?;
        }
        Ok(())
    }
}

/// Builds an AV1 decoder from the stored record, or fresh when the record is absent.
fn av1_decoder(config: Option<&[u8]>) -> Av1Decoder {
    match config {
        Some(record) => match Av1Decoder::from_av1c(record) {
            Ok(decoder) => decoder,
            Err(_) => Av1Decoder::new(),
        },
        None => Av1Decoder::new(),
    }
}

/// Reads the `av1C` record for bit depth and decoder setup, falling back to
/// eight bits and a fresh decoder when the container's extra data is unusable.
fn av1_setup(params: &VideoCodecParameters) -> (u8, Option<Vec<u8>>, Av1Decoder) {
    let record = params
        .extra_data
        .iter()
        .find(|data| data.id == VIDEO_EXTRA_DATA_ID_AV1_DECODER_CONFIG)
        .or_else(|| params.extra_data.first())
        .map(|data| data.data.as_ref());
    if let Some(record) = record
        && let Ok(config) = fabric_av1::read_av1c(record)
        && let Ok(decoder) = Av1Decoder::from_av1c(record)
    {
        return (config.bit_depth, Some(record.to_vec()), decoder);
    }
    (8, None, Av1Decoder::new())
}

/// Takes the front item out of a `Vec` without `remove(0)`'s clone dance.
fn pop_front_owned<T>(items: &mut Vec<T>) -> Option<T> {
    if items.is_empty() { None } else { Some(items.remove(0)) }
}

/// The Annex-B parameter sets and NAL length size from an AVCDecoderConfigurationRecord.
struct H264Config {
    /// The length of each NAL's big-endian length prefix in MP4/MKV samples.
    nal_length_size: usize,
    /// SPS and PPS as Annex-B, prepended to the first access unit after a reset.
    param_sets: Vec<u8>,
}

impl H264Config {
    /// Converts one container sample to Annex-B and reports whether it holds
    /// an IDR slice.
    fn convert_packet(&self, packet: &[u8], prepend_params: bool, out: &mut Vec<u8>) -> Result<bool, MediaError> {
        out.clear();
        if prepend_params {
            out.extend_from_slice(&self.param_sets);
        }
        let mut is_idr = false;
        let mut pos = 0usize;
        while pos < packet.len() {
            let Some(length_bytes) = packet.get(pos..pos.saturating_add(self.nal_length_size)) else {
                break;
            };
            let mut length = 0usize;
            for &byte in length_bytes {
                length = length.saturating_mul(256).saturating_add(usize::from(byte));
            }
            pos = pos.saturating_add(self.nal_length_size);
            if length == 0 {
                continue;
            }
            let Some(nal) = packet.get(pos..pos.saturating_add(length)) else {
                return Err(MediaError::Decode {
                    codec: "h264".to_owned(),
                    message: "a NAL unit extends past the sample".to_owned(),
                });
            };
            if let Some(&header) = nal.first()
                && header & 0x1f == 5
            {
                is_idr = true;
            }
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(nal);
            pos = pos.saturating_add(length);
        }
        Ok(is_idr)
    }
}

fn parse_avcc(data: &[u8]) -> Option<H264Config> {
    if data.len() < 7 {
        return None;
    }
    let nal_length_size = usize::from(data[4] & 0x03) + 1;
    let mut pos = 5usize;
    let num_sps = usize::from(data[pos] & 0x1f);
    pos += 1;
    let mut param_sets = Vec::new();
    for _ in 0..num_sps {
        let length = read_u16(data, &mut pos)?;
        let nal = read_nal(data, &mut pos, length)?;
        param_sets.extend_from_slice(&[0, 0, 0, 1]);
        param_sets.extend_from_slice(nal);
    }
    let num_pps = usize::from(*data.get(pos)?);
    pos += 1;
    for _ in 0..num_pps {
        let length = read_u16(data, &mut pos)?;
        let nal = read_nal(data, &mut pos, length)?;
        param_sets.extend_from_slice(&[0, 0, 0, 1]);
        param_sets.extend_from_slice(nal);
    }
    Some(H264Config {
        nal_length_size,
        param_sets,
    })
}

fn read_u16(data: &[u8], pos: &mut usize) -> Option<usize> {
    let bytes = data.get(*pos..pos.checked_add(2)?)?;
    *pos += 2;
    Some(usize::from(u16::from_be_bytes([bytes[0], bytes[1]])))
}

fn read_nal<'a>(data: &'a [u8], pos: &mut usize, length: usize) -> Option<&'a [u8]> {
    let end = pos.checked_add(length)?;
    let nal = data.get(*pos..end)?;
    *pos = end;
    Some(nal)
}

fn video_codec_name(id: symphonia::core::codecs::video::VideoCodecId) -> &'static str {
    use symphonia::core::codecs::video::well_known::*;
    if id == CODEC_ID_H264 {
        "h264"
    } else if id == CODEC_ID_HEVC {
        "hevc"
    } else if id == CODEC_ID_AV1 {
        "av1"
    } else if id == CODEC_ID_VP9 {
        "vp9"
    } else if id == CODEC_ID_VP8 {
        "vp8"
    } else if id == CODEC_ID_MPEG4 {
        "mpeg4"
    } else {
        "unknown"
    }
}

/// An owned 4:2:0 picture in either 8-bit or high-bit-depth planes.
struct PlanarFrame {
    width: u32,
    height: u32,
    y_stride: u32,
    uv_stride: u32,
    bit_depth: u8,
    range: yuv::YuvRange,
    matrix: yuv::YuvStandardMatrix,
    planes: Planes,
}

enum Planes {
    Eight { y: Vec<u8>, u: Vec<u8>, v: Vec<u8> },
    High { y: Vec<u16>, u: Vec<u16>, v: Vec<u16> },
}

impl PlanarFrame {
    fn from_h264(frame: YuvFrame) -> Result<Self, MediaError> {
        let width = u32::try_from(frame.width).map_err(|_| MediaError::Surface {
            message: "the decoded width does not fit in 32 bits".to_owned(),
        })?;
        let height = u32::try_from(frame.height).map_err(|_| MediaError::Surface {
            message: "the decoded height does not fit in 32 bits".to_owned(),
        })?;
        Ok(Self {
            width,
            height,
            y_stride: width,
            uv_stride: width / 2,
            bit_depth: 8,
            range: yuv::YuvRange::Limited,
            matrix: yuv::YuvStandardMatrix::Bt601,
            planes: Planes::Eight {
                y: frame.y,
                u: frame.u,
                v: frame.v,
            },
        })
    }

    fn from_av1(picture: Av1Picture) -> Result<Self, MediaError> {
        if picture.monochrome || !picture.subsampling_x || !picture.subsampling_y {
            return Err(MediaError::Decoder {
                codec: "av1".to_owned(),
                message: "only 4:2:0 colour AV1 pictures are supported".to_owned(),
            });
        }
        let width = u32::try_from(picture.width).map_err(|_| MediaError::Decoder {
            codec: "av1".to_owned(),
            message: "the decoded width does not fit in 32 bits".to_owned(),
        })?;
        let height = u32::try_from(picture.height).map_err(|_| MediaError::Decoder {
            codec: "av1".to_owned(),
            message: "the decoded height does not fit in 32 bits".to_owned(),
        })?;
        let y_stride = u32::try_from(picture.y_stride).map_err(|_| MediaError::Decoder {
            codec: "av1".to_owned(),
            message: "the decoded luma stride does not fit in 32 bits".to_owned(),
        })?;
        let uv_stride = u32::try_from(picture.uv_stride).map_err(|_| MediaError::Decoder {
            codec: "av1".to_owned(),
            message: "the decoded chroma stride does not fit in 32 bits".to_owned(),
        })?;
        let matrix = match picture.matrix_coefficients {
            1 => yuv::YuvStandardMatrix::Bt709,
            9 => yuv::YuvStandardMatrix::Bt2020,
            _ => yuv::YuvStandardMatrix::Bt601,
        };
        let range = if picture.full_range {
            yuv::YuvRange::Full
        } else {
            yuv::YuvRange::Limited
        };
        let (planes, bit_depth) = match picture.bit_depth {
            8 => match (picture.y, picture.u, picture.v) {
                (Av1Samples::Eight(y), Av1Samples::Eight(u), Av1Samples::Eight(v)) => (Planes::Eight { y, u, v }, 8),
                _ => {
                    return Err(MediaError::Decoder {
                        codec: "av1".to_owned(),
                        message: "the 8-bit picture has 16-bit planes".to_owned(),
                    });
                }
            },
            bit_depth @ (10 | 12) => match (picture.y, picture.u, picture.v) {
                (Av1Samples::High(y), Av1Samples::High(u), Av1Samples::High(v)) => {
                    (Planes::High { y, u, v }, bit_depth)
                }
                _ => {
                    return Err(MediaError::Decoder {
                        codec: "av1".to_owned(),
                        message: "the high-bit-depth picture has 8-bit planes".to_owned(),
                    });
                }
            },
            bit_depth => {
                return Err(MediaError::Decoder {
                    codec: "av1".to_owned(),
                    message: format!("{bit_depth}-bit AV1 pictures are not supported"),
                });
            }
        };
        Ok(Self {
            width,
            height,
            y_stride,
            uv_stride,
            bit_depth,
            range,
            matrix,
            planes,
        })
    }
}

/// The video converter and scaler, created on the decode thread.
struct VideoFilter {
    target: Option<Size>,
    format: PixelFormat,
    plan: Option<ScalePlan>,
}

enum ScalePlan {
    Rgb {
        source: Size,
        target: Size,
        plan: Arc<pic_scale::Resampling<u8, 3>>,
    },
    Rgba {
        source: Size,
        target: Size,
        plan: Arc<pic_scale::Resampling<u8, 4>>,
    },
}

impl VideoFilter {
    const fn new() -> Self {
        Self {
            target: None,
            format: PixelFormat::Rgb24,
            plan: None,
        }
    }

    fn set_target(&mut self, target: Size) {
        self.target = Some(target);
        self.plan = None;
    }

    fn set_format(&mut self, format: PixelFormat) {
        if self.format != format {
            self.format = format;
            self.plan = None;
        }
    }

    fn reset(&mut self) {
        self.plan = None;
    }

    fn render(&mut self, frame: &PlanarFrame, pts_nanos: u64, rotation: Rotation) -> Result<VideoFrame, MediaError> {
        let target = self.target.ok_or(MediaError::TargetMissing)?;
        let output = if rotation.swaps_dimensions() {
            Size::new(target.height, target.width)
        } else {
            target
        };
        let source = Size::new(frame.width, frame.height);
        let packed = convert_packed(frame, self.format)?;
        let data = if source == output {
            packed
        } else {
            self.ensure_plan(source, output)?;
            match (&self.plan, self.format) {
                (Some(ScalePlan::Rgb { plan, .. }), PixelFormat::Rgb24) => scale_rgb(plan, &packed, source, output)?,
                (Some(ScalePlan::Rgba { plan, .. }), PixelFormat::Rgba32 | PixelFormat::Bgra32) => {
                    scale_rgba(plan, &packed, source, output)?
                }
                _ => {
                    return Err(MediaError::Decoder {
                        codec: "pic-scale".to_owned(),
                        message: "the resampling plan does not match the pixel format".to_owned(),
                    });
                }
            }
        };
        if data.len() != output.width as usize * output.height as usize * self.format.bytes_per_pixel() {
            return Err(MediaError::Surface {
                message: format!("the converted picture is {} bytes", data.len()),
            });
        }
        let image = PixelFrame::new(output, self.format, data)?;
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

    fn ensure_plan(&mut self, source: Size, target: Size) -> Result<(), MediaError> {
        let matches = match &self.plan {
            Some(ScalePlan::Rgb {
                source: s, target: t, ..
            })
            | Some(ScalePlan::Rgba {
                source: s, target: t, ..
            }) => *s == source && *t == target,
            None => false,
        };
        if matches {
            return Ok(());
        }
        let scaler = pic_scale::Scaler::new(pic_scale::ResamplingFunction::Bilinear)
            .set_threading_policy(pic_scale::ThreadingPolicy::Single);
        let src = pic_scale::ImageSize::new(source.width as usize, source.height as usize);
        let dst = pic_scale::ImageSize::new(target.width as usize, target.height as usize);
        self.plan = Some(match self.format {
            PixelFormat::Rgb24 => ScalePlan::Rgb {
                source,
                target,
                plan: scaler.plan_rgb_resampling(src, dst).map_err(pic_scale_error)?,
            },
            PixelFormat::Rgba32 | PixelFormat::Bgra32 => ScalePlan::Rgba {
                source,
                target,
                plan: scaler.plan_rgba_resampling(src, dst, false).map_err(pic_scale_error)?,
            },
        });
        Ok(())
    }
}

fn convert_packed(frame: &PlanarFrame, format: PixelFormat) -> Result<Vec<u8>, MediaError> {
    let width = frame.width;
    let height = frame.height;
    let stride = width as usize * format.bytes_per_pixel();
    let mut output = vec![0u8; stride * height as usize];
    match (&frame.planes, frame.bit_depth) {
        (Planes::Eight { y, u, v }, 8) => {
            let planar = yuv::YuvPlanarImage {
                y_plane: y.as_slice(),
                y_stride: frame.y_stride,
                u_plane: u.as_slice(),
                u_stride: frame.uv_stride,
                v_plane: v.as_slice(),
                v_stride: frame.uv_stride,
                width,
                height,
            };
            let result = match format {
                PixelFormat::Rgb24 => {
                    yuv::yuv420_to_rgb(&planar, &mut output, stride as u32, frame.range, frame.matrix)
                }
                PixelFormat::Rgba32 => {
                    yuv::yuv420_to_rgba(&planar, &mut output, stride as u32, frame.range, frame.matrix)
                }
                PixelFormat::Bgra32 => {
                    yuv::yuv420_to_bgra(&planar, &mut output, stride as u32, frame.range, frame.matrix)
                }
            };
            result.map_err(yuv_error)?;
        }
        (Planes::High { y, u, v }, 10) => {
            let planar = yuv::YuvPlanarImage {
                y_plane: y.as_slice(),
                y_stride: frame.y_stride,
                u_plane: u.as_slice(),
                u_stride: frame.uv_stride,
                v_plane: v.as_slice(),
                v_stride: frame.uv_stride,
                width,
                height,
            };
            let result = match format {
                PixelFormat::Rgb24 => yuv::i010_to_rgb(&planar, &mut output, stride as u32, frame.range, frame.matrix),
                PixelFormat::Rgba32 => {
                    yuv::i010_to_rgba(&planar, &mut output, stride as u32, frame.range, frame.matrix)
                }
                PixelFormat::Bgra32 => {
                    yuv::i010_to_bgra(&planar, &mut output, stride as u32, frame.range, frame.matrix)
                }
            };
            result.map_err(yuv_error)?;
        }
        (Planes::High { y, u, v }, 12) => {
            let planar = yuv::YuvPlanarImage {
                y_plane: y.as_slice(),
                y_stride: frame.y_stride,
                u_plane: u.as_slice(),
                u_stride: frame.uv_stride,
                v_plane: v.as_slice(),
                v_stride: frame.uv_stride,
                width,
                height,
            };
            let result = match format {
                PixelFormat::Rgb24 => yuv::i012_to_rgb(&planar, &mut output, stride as u32, frame.range, frame.matrix),
                PixelFormat::Rgba32 => {
                    yuv::i012_to_rgba(&planar, &mut output, stride as u32, frame.range, frame.matrix)
                }
                PixelFormat::Bgra32 => {
                    yuv::i012_to_bgra(&planar, &mut output, stride as u32, frame.range, frame.matrix)
                }
            };
            result.map_err(yuv_error)?;
        }
        _ => {
            return Err(MediaError::Decoder {
                codec: "yuv".to_owned(),
                message: format!("{}-bit planes are not supported", frame.bit_depth),
            });
        }
    }
    Ok(output)
}

fn yuv_error(error: yuv::YuvError) -> MediaError {
    MediaError::Decoder {
        codec: "yuv".to_owned(),
        message: format!("{error:?}"),
    }
}

fn scale_rgb(
    plan: &Arc<pic_scale::Resampling<u8, 3>>,
    source_pixels: &[u8],
    source: Size,
    target: Size,
) -> Result<Vec<u8>, MediaError> {
    let store =
        pic_scale::ImageStore::<u8, 3>::from_slice(source_pixels, source.width as usize, source.height as usize)
            .map_err(pic_scale_error)?;
    let mut output = vec![0u8; target.width as usize * target.height as usize * 3];
    let mut into =
        pic_scale::ImageStoreMut::<u8, 3>::from_slice(&mut output, target.width as usize, target.height as usize)
            .map_err(pic_scale_error)?;
    plan.resample(&store, &mut into).map_err(pic_scale_error)?;
    Ok(output)
}

fn scale_rgba(
    plan: &Arc<pic_scale::Resampling<u8, 4>>,
    source_pixels: &[u8],
    source: Size,
    target: Size,
) -> Result<Vec<u8>, MediaError> {
    let store =
        pic_scale::ImageStore::<u8, 4>::from_slice(source_pixels, source.width as usize, source.height as usize)
            .map_err(pic_scale_error)?;
    let mut output = vec![0u8; target.width as usize * target.height as usize * 4];
    let mut into =
        pic_scale::ImageStoreMut::<u8, 4>::from_slice(&mut output, target.width as usize, target.height as usize)
            .map_err(pic_scale_error)?;
    plan.resample(&store, &mut into).map_err(pic_scale_error)?;
    Ok(output)
}

fn pic_scale_error(error: pic_scale::PicScaleError) -> MediaError {
    MediaError::Decoder {
        codec: "pic-scale".to_owned(),
        message: error.to_string(),
    }
}
