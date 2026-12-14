//! The pure-Rust video track: H.264 in, scaled RGB24/BGRA frames out.
//!
//! Symphonia demuxes the container's video samples; `rusty_h264` decodes
//! 8-bit 4:2:0 access units into planar YUV; `yuv` converts the planes to the
//! requested byte order and `pic-scale` resizes them to the layout's target.
//! Frames are reordered from decode order to display order by POC before
//! presentation time is assigned.

use std::collections::VecDeque;
use std::sync::Arc;

use frame::{Frame as PixelFrame, PixelFormat, Size};
use rusty_h264::{Decoder, YuvFrame};
use symphonia::core::codecs::video::VideoCodecParameters;
use symphonia::core::codecs::video::well_known::CODEC_ID_H264;
use symphonia::core::codecs::video::well_known::extra_data::VIDEO_EXTRA_DATA_ID_AVC_DECODER_CONFIG;
use symphonia::core::packet::Packet;
use symphonia::core::units::TimeBase;

use crate::error::MediaError;
use crate::rate::{FrameRate, rescale_nanos};
use crate::types::VideoFrame;

/// How many decoded pictures stay buffered while POC reorders B-pictures.
const REORDER_DELAY: usize = 2;

pub(crate) struct VideoTrack {
    pub track_id: u32,
    codec: &'static str,
    time_base: TimeBase,
    rate: Option<FrameRate>,
    coded: Size,
    bit_depth: u8,
    decoder: Decoder,
    config: H264Config,
    /// Scratch buffer for the Annex-B access unit handed to the decoder.
    annex: Vec<u8>,
    /// The decoder was reset, so the next access unit must carry the SPS/PPS.
    need_params: bool,
    reorder: Vec<(i32, YuvFrame)>,
    filter: VideoFilter,
    floor: Option<u64>,
    timeline_base: Option<u64>,
    display_index: u64,
    pub finished: bool,
}

impl VideoTrack {
    pub(crate) fn new(
        track_id: u32,
        params: &VideoCodecParameters,
        time_base: TimeBase,
        rate: Option<FrameRate>,
    ) -> Result<Self, MediaError> {
        if params.codec != CODEC_ID_H264 {
            return Err(MediaError::codec_unavailable(video_codec_name(params.codec)));
        }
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
        let width = u32::from(params.width.unwrap_or(0));
        let height = u32::from(params.height.unwrap_or(0));
        if width == 0 || height == 0 {
            return Err(MediaError::Decoder {
                codec: "h264".to_owned(),
                message: "the container did not name the picture size".to_owned(),
            });
        }
        Ok(Self {
            track_id,
            codec: "h264",
            time_base,
            rate,
            coded: Size::new(width, height),
            bit_depth: 8,
            decoder: Decoder::new(),
            config,
            annex: Vec::new(),
            need_params: true,
            reorder: Vec::new(),
            filter: VideoFilter::new(),
            floor: None,
            timeline_base: None,
            display_index: 0,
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

    pub(crate) const fn rate(&self) -> Option<FrameRate> {
        self.rate
    }

    pub(crate) fn set_target(&mut self, target: Size) {
        self.filter.set_target(target);
    }

    pub(crate) fn set_format(&mut self, format: PixelFormat) {
        self.filter.set_format(format);
    }

    pub(crate) fn send_packet(&mut self, packet: &Packet, queue: &mut VecDeque<VideoFrame>) -> Result<(), MediaError> {
        if self.timeline_base.is_none() {
            let pts = rescale_nanos(
                packet.pts.get(),
                i64::from(self.time_base.numer.get()),
                i64::from(self.time_base.denom.get()),
            )
            .unwrap_or(0);
            self.timeline_base = Some(pts);
        }

        let is_idr = self
            .config
            .convert_packet(&packet.data, self.need_params, &mut self.annex)?;
        // An IDR starts a new coded video sequence: the previous GOP's
        // reorder buffer is complete before the decoder sees it.
        if is_idr && !self.reorder.is_empty() {
            self.flush_reorder(queue)?;
        }
        let decoded = self.decoder.decode(&self.annex).map_err(|error| MediaError::Decode {
            codec: self.codec.to_owned(),
            message: format!("{error:?}"),
        })?;
        self.need_params = false;
        if let Some(frame) = decoded {
            let poc = self.decoder.last_poc();
            self.reorder.push((poc, frame));
            self.reorder.sort_by_key(|(poc, _)| *poc);
            while self.reorder.len() > REORDER_DELAY {
                if let Some((_, frame)) = pop_front_owned(&mut self.reorder) {
                    self.emit(frame, queue)?;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn finish(&mut self, queue: &mut VecDeque<VideoFrame>) -> Result<(), MediaError> {
        if self.finished {
            return Ok(());
        }
        self.flush_reorder(queue)?;
        self.finished = true;
        Ok(())
    }

    pub(crate) fn seek(&mut self, target_nanos: u64) {
        self.decoder = Decoder::new();
        self.need_params = true;
        self.reorder.clear();
        self.floor = Some(target_nanos);
        self.timeline_base = None;
        self.display_index = 0;
        self.filter.reset();
        self.finished = false;
    }

    fn flush_reorder(&mut self, queue: &mut VecDeque<VideoFrame>) -> Result<(), MediaError> {
        self.reorder.sort_by_key(|(poc, _)| *poc);
        while let Some((_, frame)) = pop_front_owned(&mut self.reorder) {
            self.emit(frame, queue)?;
        }
        Ok(())
    }

    fn emit(&mut self, frame: YuvFrame, queue: &mut VecDeque<VideoFrame>) -> Result<(), MediaError> {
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
        queue.push_back(self.filter.render(&frame, pts_nanos)?);
        Ok(())
    }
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

    fn render(&mut self, frame: &YuvFrame, pts_nanos: u64) -> Result<VideoFrame, MediaError> {
        let target = self.target.ok_or(MediaError::TargetMissing)?;
        let source = Size::new(
            u32::try_from(frame.width).map_err(|_| MediaError::Surface {
                message: "the decoded width does not fit in 32 bits".to_owned(),
            })?,
            u32::try_from(frame.height).map_err(|_| MediaError::Surface {
                message: "the decoded height does not fit in 32 bits".to_owned(),
            })?,
        );
        let packed = convert_packed(frame, source, self.format)?;
        let data = if source == target {
            packed
        } else {
            self.ensure_plan(source, target)?;
            match (&self.plan, self.format) {
                (Some(ScalePlan::Rgb { plan, .. }), PixelFormat::Rgb24) => scale_rgb(plan, &packed, source, target)?,
                (Some(ScalePlan::Rgba { plan, .. }), PixelFormat::Rgba32 | PixelFormat::Bgra32) => {
                    scale_rgba(plan, &packed, source, target)?
                }
                _ => {
                    return Err(MediaError::Decoder {
                        codec: "pic-scale".to_owned(),
                        message: "the resampling plan does not match the pixel format".to_owned(),
                    });
                }
            }
        };
        if data.len() != target.width as usize * target.height as usize * self.format.bytes_per_pixel() {
            return Err(MediaError::Surface {
                message: format!("the converted picture is {} bytes", data.len()),
            });
        }
        let image = PixelFrame::new(target, self.format, data)?;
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

fn convert_packed(frame: &YuvFrame, size: Size, format: PixelFormat) -> Result<Vec<u8>, MediaError> {
    let width = size.width;
    let height = size.height;
    let chroma_w = width / 2;
    let planar = yuv::YuvPlanarImage {
        y_plane: &frame.y,
        y_stride: width,
        u_plane: &frame.u,
        u_stride: chroma_w,
        v_plane: &frame.v,
        v_stride: chroma_w,
        width,
        height,
    };
    let bpp = format.bytes_per_pixel();
    let stride = width as usize * bpp;
    let mut output = vec![0u8; stride * height as usize];
    let result = match format {
        PixelFormat::Rgb24 => yuv::yuv420_to_rgb(
            &planar,
            &mut output,
            stride as u32,
            yuv::YuvRange::Limited,
            yuv::YuvStandardMatrix::Bt601,
        ),
        PixelFormat::Rgba32 => yuv::yuv420_to_rgba(
            &planar,
            &mut output,
            stride as u32,
            yuv::YuvRange::Limited,
            yuv::YuvStandardMatrix::Bt601,
        ),
        PixelFormat::Bgra32 => yuv::yuv420_to_bgra(
            &planar,
            &mut output,
            stride as u32,
            yuv::YuvRange::Limited,
            yuv::YuvStandardMatrix::Bt601,
        ),
    };
    result.map_err(|error| MediaError::Decoder {
        codec: "yuv".to_owned(),
        message: format!("{error:?}"),
    })?;
    Ok(output)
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
