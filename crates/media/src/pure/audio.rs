//! The pure-Rust audio track: Symphonia decoders, stereo conversion and a
//! `rubato` resampler to the device's 48 kHz f32 stereo format.

use std::collections::VecDeque;

use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Indexing, Resampler};
use symphonia::core::codecs::audio::well_known as audio_known;
use symphonia::core::codecs::audio::{AudioCodecId, AudioCodecParameters, AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::packet::Packet;
use symphonia::core::units::TimeBase;

use crate::error::MediaError;
use crate::rate::rescale_nanos;
use crate::types::{AudioChunk, CHANNELS, SAMPLE_RATE};

/// The resampler works in fixed input chunks of this many source frames.
const RESAMPLE_CHUNK: usize = 1024;
/// How many zero chunks the end flush may pump before giving up.
const MAX_FLUSH_CHUNKS: usize = 32;

enum Decoder {
    Symphonia(Box<dyn AudioDecoder>),
    Opus(Box<opus_decoder::OpusDecoder>),
    Ac3(Box<dyn oxideav_core::Decoder>),
    Aac {
        decoder: Box<rusty_aac::AacDecoder>,
        config: Option<Box<rusty_aac::config::StreamConfig>>,
    },
}

struct DecodedAudio {
    pts: i64,
    frames: usize,
    sample_rate: u32,
    channels: usize,
    interleaved: Vec<f32>,
}

pub(crate) struct AudioTrack {
    pub track_id: u32,
    codec: &'static str,
    time_base: TimeBase,
    decoder: Decoder,
    source_rate: u32,
    source_channels: u16,
    resampler: Option<ResamplerState>,
    pending: Vec<f32>,
    timeline_base: Option<u64>,
    next_nanos: u64,
    floor: Option<u64>,
    produced_frames: u64,
    total_input_frames: u64,
    delay_remaining: usize,
    /// The first valid frame of an MP3 stream starts after the encoder delay.
    initial_offset_nanos: u64,
    /// The stream's Opus pre-skip in frames.
    pre_skip: usize,
    /// Opus pre-skip frames still to discard from the front of the decoded audio.
    pre_skip_remaining: usize,
    pub finished: bool,
}

struct ResamplerState {
    resampler: Fft<f32>,
    output_max: usize,
    rate: u32,
}

impl AudioTrack {
    pub(crate) fn new(
        track_id: u32,
        params: &AudioCodecParameters,
        time_base: TimeBase,
        delay: Option<u32>,
    ) -> Result<Self, MediaError> {
        let codec = audio_codec_name(params.codec);
        let is_opus = params.codec == audio_known::CODEC_ID_OPUS;
        let is_ac3 = params.codec == audio_known::CODEC_ID_AC3 || params.codec == audio_known::CODEC_ID_EAC3;
        let is_aac = params.codec == audio_known::CODEC_ID_AAC;
        let (decoder, source_rate, channels) = if is_opus {
            let rate = params
                .sample_rate
                .filter(|rate| matches!(rate, 8000 | 12000 | 16000 | 24000 | 48000))
                .unwrap_or(SAMPLE_RATE);
            let channels = params
                .channels
                .as_ref()
                .map(|channels| channels.count())
                .filter(|count| (1..=2).contains(count))
                .ok_or_else(|| MediaError::Decoder {
                    codec: codec.to_owned(),
                    message: "the Opus stream did not name a mono or stereo layout".to_owned(),
                })?;
            let decoder = opus_decoder::OpusDecoder::new(rate, channels).map_err(|error| MediaError::Decoder {
                codec: codec.to_owned(),
                message: error.to_string(),
            })?;
            (Decoder::Opus(Box::new(decoder)), rate, channels)
        } else if is_ac3 {
            let rate = params
                .sample_rate
                .filter(|rate| *rate > 0)
                .ok_or_else(|| MediaError::Decoder {
                    codec: codec.to_owned(),
                    message: "the stream did not name a sample rate".to_owned(),
                })?;
            let channels = params
                .channels
                .as_ref()
                .map(|channels| channels.count())
                .filter(|count| *count > 0)
                .ok_or_else(|| MediaError::Decoder {
                    codec: codec.to_owned(),
                    message: "the stream did not name a channel layout".to_owned(),
                })?;
            let codec_id = if params.codec == audio_known::CODEC_ID_EAC3 {
                "eac3"
            } else {
                "ac3"
            };
            let mut decoder_params = oxideav_core::CodecParameters::audio(oxideav_core::CodecId::new(codec_id));
            decoder_params.channels = Some(2);
            decoder_params.sample_format = Some(oxideav_core::SampleFormat::F32);
            let decoder = if params.codec == audio_known::CODEC_ID_EAC3 {
                oxideav_ac3::decoder::make_eac3_decoder(&decoder_params)
            } else {
                oxideav_ac3::decoder::make_decoder(&decoder_params)
            }
            .map_err(|error| MediaError::Decoder {
                codec: codec.to_owned(),
                message: error.to_string(),
            })?;
            (Decoder::Ac3(decoder), rate, channels)
        } else if is_aac {
            let (config, rate, channels) = aac_config(params, codec)?;
            let decoder = config.as_ref().map_or_else(rusty_aac::AacDecoder::new, |config| {
                rusty_aac::AacDecoder::with_stream_config(config.clone())
            });
            (
                Decoder::Aac {
                    decoder: Box::new(decoder),
                    config: config.map(Box::new),
                },
                rate,
                channels,
            )
        } else {
            let decoder = symphonia::default::get_codecs()
                .make_audio_decoder(params, &AudioDecoderOptions::default())
                .map_err(|error| match error {
                    SymphoniaError::Unsupported(_) => MediaError::codec_unavailable(codec),
                    other => MediaError::Decoder {
                        codec: codec.to_owned(),
                        message: other.to_string(),
                    },
                })?;
            let decoder_params = decoder.codec_params();
            let rate = decoder_params
                .sample_rate
                .or(params.sample_rate)
                .filter(|rate| *rate > 0)
                .ok_or_else(|| MediaError::Decoder {
                    codec: codec.to_owned(),
                    message: "the stream did not name a sample rate".to_owned(),
                })?;
            let channel_count = decoder_params
                .channels
                .as_ref()
                .or(params.channels.as_ref())
                .map(|channels| channels.count())
                .filter(|count| *count > 0)
                .ok_or_else(|| MediaError::Decoder {
                    codec: codec.to_owned(),
                    message: "the stream did not name a channel layout".to_owned(),
                })?;
            (Decoder::Symphonia(decoder), rate, channel_count)
        };
        let source_channels = u16::try_from(channels).unwrap_or(u16::MAX);
        let initial_offset_nanos = if !is_opus && params.codec == audio_known::CODEC_ID_MP3 {
            delay
                .and_then(|delay| rescale_nanos(i64::from(delay), 1, i64::from(source_rate)))
                .unwrap_or(0)
        } else {
            0
        };
        let pre_skip_remaining = if is_opus { delay.unwrap_or(0) as usize } else { 0 };
        Ok(Self {
            track_id,
            codec,
            time_base,
            decoder,
            source_rate,
            source_channels,
            resampler: None,
            pending: Vec::new(),
            timeline_base: None,
            next_nanos: 0,
            floor: None,
            produced_frames: 0,
            total_input_frames: 0,
            delay_remaining: 0,
            initial_offset_nanos,
            pre_skip: pre_skip_remaining,
            pre_skip_remaining,
            finished: false,
        })
    }

    pub(crate) const fn codec(&self) -> &'static str {
        self.codec
    }

    pub(crate) const fn rate(&self) -> u32 {
        self.source_rate
    }

    pub(crate) const fn channels(&self) -> u16 {
        self.source_channels
    }

    pub(crate) fn send_packet(&mut self, packet: &Packet, queue: &mut VecDeque<AudioChunk>) -> Result<(), MediaError> {
        for decoded in self.decode_packet(packet)? {
            self.push_decoded(decoded, queue)?;
        }
        Ok(())
    }

    fn push_decoded(&mut self, decoded: DecodedAudio, queue: &mut VecDeque<AudioChunk>) -> Result<(), MediaError> {
        if self.timeline_base.is_none() {
            let raw = decoded.pts;
            let pts = if raw < 0 {
                rescale_nanos(
                    -raw,
                    i64::from(self.time_base.numer.get()),
                    i64::from(self.time_base.denom.get()),
                )
                .unwrap_or(0)
            } else {
                rescale_nanos(
                    raw,
                    i64::from(self.time_base.numer.get()),
                    i64::from(self.time_base.denom.get()),
                )
                .unwrap_or(0)
            };
            let base = pts.saturating_add(self.initial_offset_nanos);
            self.timeline_base = Some(base);
            self.next_nanos = base;
        }

        self.ensure_resampler(decoded.sample_rate)?;
        push_stereo(&mut self.pending, &decoded.interleaved, decoded.channels);
        self.total_input_frames = self.total_input_frames.saturating_add(decoded.frames as u64);
        self.process_pending(queue, None)
    }

    fn decode_packet(&mut self, packet: &Packet) -> Result<Vec<DecodedAudio>, MediaError> {
        let pts = packet.pts.get();
        let codec = self.codec;
        let source_rate = self.source_rate;
        let time_base_numer = i64::from(self.time_base.numer.get());
        let time_base_denom = i64::from(self.time_base.denom.get());
        match &mut self.decoder {
            Decoder::Symphonia(decoder) => {
                let decoded = match decoder.decode(packet) {
                    Ok(decoded) => decoded,
                    Err(SymphoniaError::DecodeError(_)) | Err(SymphoniaError::IoError(_)) => return Ok(Vec::new()),
                    Err(SymphoniaError::ResetRequired) => return Ok(Vec::new()),
                    Err(error) => {
                        return Err(MediaError::Decode {
                            codec: codec.to_owned(),
                            message: error.to_string(),
                        });
                    }
                };
                let frames = decoded.frames();
                if frames == 0 {
                    return Ok(Vec::new());
                }
                let sample_rate = decoded.spec().rate();
                let channel_count = decoded.spec().channels().count();
                let mut interleaved = Vec::new();
                decoded.copy_to_vec_interleaved::<f32>(&mut interleaved);
                Ok(vec![DecodedAudio {
                    pts,
                    frames,
                    sample_rate,
                    channels: channel_count,
                    interleaved,
                }])
            }
            Decoder::Ac3(decoder) => {
                let oxide_packet = oxideav_core::Packet::new(
                    0,
                    oxideav_core::TimeBase::new(time_base_numer, time_base_denom),
                    packet.data.to_vec(),
                )
                .with_pts(pts);
                decoder.send_packet(&oxide_packet).map_err(|error| MediaError::Decode {
                    codec: codec.to_owned(),
                    message: error.to_string(),
                })?;
                drain_ac3(decoder.as_mut(), codec, source_rate, pts)
            }
            Decoder::Aac { decoder, .. } => match decoder.decode(&packet.data, Some(pts)) {
                Ok(audio) => {
                    let mut interleaved = Vec::new();
                    downmix_to_stereo(&audio.samples, usize::from(audio.channels), &mut interleaved);
                    let frames = interleaved.len() / 2;
                    if frames == 0 {
                        return Ok(Vec::new());
                    }
                    Ok(vec![DecodedAudio {
                        pts: audio.pts.unwrap_or(pts),
                        frames,
                        sample_rate: audio.sample_rate,
                        channels: 2,
                        interleaved,
                    }])
                }
                Err(rusty_aac::Error::Again) | Err(rusty_aac::Error::Eof) => Ok(Vec::new()),
                Err(error) => Err(MediaError::Decode {
                    codec: codec.to_owned(),
                    message: error.to_string(),
                }),
            },
            Decoder::Opus(decoder) => {
                let channels = usize::from(self.source_channels);
                let mut pcm = vec![0.0f32; opus_decoder::OpusDecoder::MAX_FRAME_SIZE_48K * channels];
                let decoded =
                    decoder
                        .decode_float(&packet.data, &mut pcm, false)
                        .map_err(|error| MediaError::Decode {
                            codec: codec.to_owned(),
                            message: error.to_string(),
                        })?;
                if decoded == 0 {
                    return Ok(Vec::new());
                }
                let mut start = 0usize;
                let pre = self.pre_skip_remaining.min(decoded);
                self.pre_skip_remaining -= pre;
                start += pre;
                let trim_start = usize::try_from(packet.trim_start.get()).unwrap_or(usize::MAX);
                let trim_start = trim_start.min(decoded - start);
                start += trim_start;
                let trim_end = usize::try_from(packet.trim_end.get()).unwrap_or(usize::MAX);
                let end = decoded.saturating_sub(trim_end).max(start);
                let frames = end - start;
                if frames == 0 {
                    return Ok(Vec::new());
                }
                let interleaved = pcm[start * channels..end * channels].to_vec();
                Ok(vec![DecodedAudio {
                    pts,
                    frames,
                    sample_rate: self.source_rate,
                    channels,
                    interleaved,
                }])
            }
        }
    }

    pub(crate) fn finish(&mut self, queue: &mut VecDeque<AudioChunk>) -> Result<(), MediaError> {
        if self.finished {
            return Ok(());
        }
        let codec = self.codec;
        let source_rate = self.source_rate;
        let flushed = match &mut self.decoder {
            Decoder::Ac3(decoder) => {
                decoder.flush().map_err(|error| MediaError::Decode {
                    codec: codec.to_owned(),
                    message: error.to_string(),
                })?;
                drain_ac3(decoder.as_mut(), codec, source_rate, 0)?
            }
            _ => Vec::new(),
        };
        for decoded in flushed {
            self.push_decoded(decoded, queue)?;
        }
        self.finished = true;
        let Some(state) = self.resampler.as_mut() else {
            return Ok(());
        };
        let rate = state.rate;
        let expected = u128::from(self.total_input_frames) * u128::from(SAMPLE_RATE) / u128::from(rate);
        let expected = u64::try_from(expected).unwrap_or(u64::MAX);

        let need = state.resampler.input_frames_next();
        let leftover_frames = self.pending.len() / CHANNELS;
        if leftover_frames > 0 {
            let mut input = std::mem::take(&mut self.pending);
            input.resize(need * CHANNELS, 0.0);
            let (out, produced) = run_chunk(state, &input, Some(leftover_frames))?;
            self.emit_output(&out[..produced * CHANNELS], produced, queue, Some(expected))?;
        }

        let zeros = vec![0.0f32; need * CHANNELS];
        for _ in 0..MAX_FLUSH_CHUNKS {
            if self.produced_frames >= expected {
                break;
            }
            let Some(state) = self.resampler.as_mut() else {
                break;
            };
            let (out, produced) = run_chunk(state, &zeros, Some(0))?;
            if produced == 0 {
                break;
            }
            self.emit_output(&out[..produced * CHANNELS], produced, queue, Some(expected))?;
        }
        Ok(())
    }

    pub(crate) fn seek(&mut self, target_nanos: u64) {
        match &mut self.decoder {
            Decoder::Symphonia(decoder) => decoder.reset(),
            Decoder::Opus(decoder) => decoder.reset(),
            Decoder::Ac3(decoder) => {
                let _ = decoder.reset();
            }
            Decoder::Aac { decoder, config } => {
                **decoder = config.as_ref().map_or_else(rusty_aac::AacDecoder::new, |config| {
                    rusty_aac::AacDecoder::with_stream_config((**config).clone())
                });
            }
        }
        self.resampler = None;
        self.pending.clear();
        self.timeline_base = None;
        self.next_nanos = 0;
        self.floor = Some(target_nanos);
        self.produced_frames = 0;
        self.total_input_frames = 0;
        self.delay_remaining = 0;
        // Pre-skip is a property of the stream start, so a seek to zero
        // discards it again.
        self.pre_skip_remaining = self.pre_skip;
        self.finished = false;
    }

    fn ensure_resampler(&mut self, rate: u32) -> Result<(), MediaError> {
        if self.resampler.as_ref().is_some_and(|state| state.rate == rate) {
            return Ok(());
        }
        let resampler = Fft::<f32>::new(
            rate as usize,
            SAMPLE_RATE as usize,
            RESAMPLE_CHUNK,
            CHANNELS,
            FixedSync::Input,
        )
        .map_err(|error| MediaError::Decoder {
            codec: "rubato".to_owned(),
            message: format!("{error:?}"),
        })?;
        let output_max = resampler.output_frames_max().max(resampler.output_frames_next());
        self.delay_remaining = resampler.output_delay();
        self.resampler = Some(ResamplerState {
            resampler,
            output_max,
            rate,
        });
        Ok(())
    }

    fn process_pending(&mut self, queue: &mut VecDeque<AudioChunk>, cap: Option<u64>) -> Result<(), MediaError> {
        loop {
            let need = match self.resampler.as_ref() {
                Some(state) => state.resampler.input_frames_next(),
                None => return Ok(()),
            };
            if self.pending.len() < need * CHANNELS {
                return Ok(());
            }
            let (out, produced) = {
                let Some(state) = self.resampler.as_mut() else {
                    return Ok(());
                };
                run_chunk(state, &self.pending[..need * CHANNELS], None)?
            };
            self.pending.drain(..need * CHANNELS);
            self.emit_output(&out[..produced * CHANNELS], produced, queue, cap)?;
        }
    }

    fn emit_output(
        &mut self,
        data: &[f32],
        frames: usize,
        queue: &mut VecDeque<AudioChunk>,
        cap: Option<u64>,
    ) -> Result<(), MediaError> {
        let mut sample_start = 0usize;
        let mut remaining = frames;

        // Drop the resampler's startup delay once; those frames precede the
        // first real source sample.
        if self.delay_remaining > 0 {
            let skip = self.delay_remaining.min(remaining);
            self.delay_remaining -= skip;
            sample_start += skip * CHANNELS;
            remaining -= skip;
        }
        if remaining == 0 {
            return Ok(());
        }

        let mut start = self.next_nanos;
        if let Some(floor) = self.floor {
            if start < floor {
                let skip = frames_between(start, floor);
                if skip >= remaining {
                    self.produced_frames = self.produced_frames.saturating_add(remaining as u64);
                    self.next_nanos = start.saturating_add(chunk_nanos(remaining));
                    return Ok(());
                }
                sample_start += skip * CHANNELS;
                remaining -= skip;
                self.produced_frames = self.produced_frames.saturating_add(skip as u64);
                start = floor;
            }
            self.floor = None;
        }

        if let Some(limit) = cap {
            let remaining_cap = limit.saturating_sub(self.produced_frames);
            let remaining_cap = usize::try_from(remaining_cap).unwrap_or(usize::MAX);
            remaining = remaining.min(remaining_cap);
        }
        if remaining == 0 {
            self.next_nanos = start;
            return Ok(());
        }

        let end = sample_start + remaining * CHANNELS;
        if end > data.len() {
            return Err(MediaError::Surface {
                message: format!(
                    "the resampler emitted fewer samples than it claimed: {end} > {}",
                    data.len()
                ),
            });
        }
        let samples = data[sample_start..end].to_vec();
        self.next_nanos = start.saturating_add(chunk_nanos(remaining));
        self.produced_frames = self.produced_frames.saturating_add(remaining as u64);
        queue.push_back(AudioChunk {
            pts_nanos: start,
            samples,
        });
        Ok(())
    }
}

fn run_chunk(
    state: &mut ResamplerState,
    input: &[f32],
    partial: Option<usize>,
) -> Result<(Vec<f32>, usize), MediaError> {
    let need = state.resampler.input_frames_next();
    let input_adapter = InterleavedSlice::new(input, CHANNELS, need).map_err(|error| MediaError::Decoder {
        codec: "rubato".to_owned(),
        message: format!("{error:?}"),
    })?;
    let mut output = vec![0.0f32; state.output_max * CHANNELS];
    let mut output_adapter =
        InterleavedSlice::new_mut(&mut output, CHANNELS, state.output_max).map_err(|error| MediaError::Decoder {
            codec: "rubato".to_owned(),
            message: format!("{error:?}"),
        })?;
    let produced = if let Some(partial) = partial {
        let indexing = Indexing::new().partial_len(partial);
        state
            .resampler
            .process_into_buffer(&input_adapter, &mut output_adapter, Some(&indexing))
            .map_err(|error| MediaError::Decode {
                codec: "rubato".to_owned(),
                message: error.to_string(),
            })?
            .1
    } else {
        state
            .resampler
            .process_into_buffer(&input_adapter, &mut output_adapter, None)
            .map_err(|error| MediaError::Decode {
                codec: "rubato".to_owned(),
                message: error.to_string(),
            })?
            .1
    };
    Ok((output, produced))
}

fn push_stereo(pending: &mut Vec<f32>, interleaved: &[f32], channels: usize) {
    match channels {
        0 => {}
        1 => {
            for &sample in interleaved {
                pending.push(sample);
                pending.push(sample);
            }
        }
        2 => pending.extend_from_slice(interleaved),
        _ => {
            for frame in interleaved.chunks_exact(channels) {
                pending.push(frame[0]);
                pending.push(frame[1]);
            }
        }
    }
}

fn aac_config(
    params: &AudioCodecParameters,
    codec: &'static str,
) -> Result<(Option<rusty_aac::config::StreamConfig>, u32, usize), MediaError> {
    if let Some(bytes) = params.extra_data.as_deref().filter(|bytes| !bytes.is_empty()) {
        return match rusty_aac::config::parse(bytes) {
            Ok(config) => {
                let rate = if config.sbr {
                    config.ext_sample_rate
                } else {
                    config.sample_rate
                };
                let channels = config.channels();
                if rate == 0 || channels == 0 {
                    return Err(MediaError::Decoder {
                        codec: codec.to_owned(),
                        message: "the AAC configuration named no sample rate or channels".to_owned(),
                    });
                }
                Ok((Some(config), rate, channels))
            }
            Err(rusty_aac::Error::Unsupported(_)) => Err(MediaError::codec_unavailable(codec)),
            Err(error) => Err(MediaError::Decoder {
                codec: codec.to_owned(),
                message: error.to_string(),
            }),
        };
    }
    let rate = params
        .sample_rate
        .filter(|rate| *rate > 0)
        .ok_or_else(|| MediaError::Decoder {
            codec: codec.to_owned(),
            message: "the stream did not name a sample rate".to_owned(),
        })?;
    let channels = params
        .channels
        .as_ref()
        .map(|channels| channels.count())
        .filter(|count| *count > 0)
        .ok_or_else(|| MediaError::Decoder {
            codec: codec.to_owned(),
            message: "the stream did not name a channel layout".to_owned(),
        })?;
    let channel_config = match channels {
        1..=6 => u8::try_from(channels).unwrap_or(2),
        7 => 11,
        8 => 7,
        _ => return Err(MediaError::codec_unavailable(codec)),
    };
    Ok((
        Some(rusty_aac::config::StreamConfig::lc(2, rate, channel_config)),
        rate,
        channels,
    ))
}

/// Mixes interleaved decoded AAC samples to stereo. AAC output is in FFmpeg
/// WAV order (FL, FR, FC, LFE, surrounds), so centre and surrounds are folded
/// in at 0.707 and LFE is omitted.
#[allow(clippy::float_arithmetic)]
fn downmix_to_stereo(samples: &[f32], channels: usize, out: &mut Vec<f32>) {
    const GAIN: f32 = std::f32::consts::FRAC_1_SQRT_2;
    if channels == 0 {
        return;
    }
    if channels == 2 {
        out.extend_from_slice(samples);
        return;
    }
    for frame in samples.chunks_exact(channels) {
        let (left, right) = match channels {
            1 => (frame[0], frame[0]),
            3 => {
                let centre = frame[2] * GAIN;
                (frame[0] + centre, frame[1] + centre)
            }
            4 => {
                let centre = frame[2] * GAIN;
                let back = frame[3] * GAIN;
                (frame[0] + centre + back, frame[1] + centre + back)
            }
            5 => {
                let centre = frame[2] * GAIN;
                (frame[0] + centre + frame[3] * GAIN, frame[1] + centre + frame[4] * GAIN)
            }
            6 => {
                let centre = frame[2] * GAIN;
                (frame[0] + centre + frame[4] * GAIN, frame[1] + centre + frame[5] * GAIN)
            }
            7 => {
                let centre = frame[2] * GAIN;
                let back = frame[6] * 0.5;
                (
                    frame[0] + centre + frame[4] * GAIN + back,
                    frame[1] + centre + frame[5] * GAIN + back,
                )
            }
            8 => {
                let centre = frame[2] * GAIN;
                (
                    frame[0] + centre + frame[4] * GAIN + frame[6] * GAIN,
                    frame[1] + centre + frame[5] * GAIN + frame[7] * GAIN,
                )
            }
            _ => (frame[0], frame.get(1).copied().unwrap_or(frame[0])),
        };
        out.push(left.clamp(-1.0, 1.0));
        out.push(right.clamp(-1.0, 1.0));
    }
}

fn drain_ac3(
    decoder: &mut dyn oxideav_core::Decoder,
    codec: &'static str,
    source_rate: u32,
    fallback_pts: i64,
) -> Result<Vec<DecodedAudio>, MediaError> {
    let decode_error = |message: String| MediaError::Decode {
        codec: codec.to_owned(),
        message,
    };
    let mut out = Vec::new();
    loop {
        match decoder.receive_frame() {
            Ok(oxideav_core::Frame::Audio(frame)) => {
                let Some(plane) = frame.data.first() else {
                    continue;
                };
                let (chunks, rest) = plane.as_chunks::<4>();
                if !rest.is_empty() {
                    return Err(decode_error(format!(
                        "AC-3 frame has {} bytes, not a whole number of f32 samples",
                        plane.len()
                    )));
                }
                let mut interleaved = Vec::with_capacity(chunks.len());
                for bytes in chunks {
                    interleaved.push(f32::from_le_bytes(*bytes));
                }
                let frames = usize::try_from(frame.samples).unwrap_or(0);
                if frames == 0 || interleaved.is_empty() {
                    continue;
                }
                if interleaved.len() % frames != 0 {
                    return Err(decode_error(format!(
                        "AC-3 frame has {} samples for {} frames",
                        interleaved.len(),
                        frames
                    )));
                }
                let channels = interleaved.len() / frames;
                out.push(DecodedAudio {
                    pts: frame.pts.unwrap_or(fallback_pts),
                    frames,
                    sample_rate: source_rate,
                    channels,
                    interleaved,
                });
            }
            Ok(oxideav_core::Frame::StreamParams(_)) => continue,
            Ok(_) => continue,
            Err(oxideav_core::Error::NeedMore) | Err(oxideav_core::Error::Eof) => break,
            Err(error) => return Err(decode_error(error.to_string())),
        }
    }
    Ok(out)
}

fn audio_codec_name(id: AudioCodecId) -> &'static str {
    if id == audio_known::CODEC_ID_AAC {
        "aac"
    } else if id == audio_known::CODEC_ID_MP3 {
        "mp3"
    } else if id == audio_known::CODEC_ID_FLAC {
        "flac"
    } else if id == audio_known::CODEC_ID_VORBIS {
        "vorbis"
    } else if id == audio_known::CODEC_ID_OPUS {
        "opus"
    } else if id == audio_known::CODEC_ID_AC3 {
        "ac3"
    } else if id == audio_known::CODEC_ID_EAC3 {
        "eac3"
    } else if id == audio_known::CODEC_ID_DCA {
        "dts"
    } else if id == audio_known::CODEC_ID_TRUEHD {
        "truehd"
    } else if id == audio_known::CODEC_ID_ALAC {
        "alac"
    } else if id == audio_known::CODEC_ID_PCM_S16LE {
        "pcm_s16le"
    } else if id == audio_known::CODEC_ID_PCM_S16BE {
        "pcm_s16be"
    } else if id == audio_known::CODEC_ID_PCM_S24LE {
        "pcm_s24le"
    } else if id == audio_known::CODEC_ID_PCM_S32LE {
        "pcm_s32le"
    } else if id == audio_known::CODEC_ID_PCM_F32LE {
        "pcm_f32le"
    } else if id == audio_known::CODEC_ID_PCM_S8 {
        "pcm_s8"
    } else if id == audio_known::CODEC_ID_PCM_U8 {
        "pcm_u8"
    } else {
        "unknown"
    }
}

/// Whole output frames that fit in `nanos` at [`SAMPLE_RATE`].
fn frames_between(nanos: u64, target: u64) -> usize {
    let span = u128::from(target.saturating_sub(nanos));
    let frames = span * u128::from(SAMPLE_RATE) / 1_000_000_000;
    usize::try_from(frames).unwrap_or(usize::MAX)
}

/// The duration of `frames` output frames, in nanoseconds, without overflow.
fn chunk_nanos(frames: usize) -> u64 {
    let nanos = u128::try_from(frames).unwrap_or(u128::MAX) * 1_000_000_000 / u128::from(SAMPLE_RATE);
    u64::try_from(nanos).unwrap_or(u64::MAX)
}
