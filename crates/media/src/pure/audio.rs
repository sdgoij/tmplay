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
    Ac3(Box<filmcraft_ac3::Decoder>),
}

struct DecodedAudio {
    frames: usize,
    sample_rate: u32,
    channels: usize,
    interleaved: Vec<f32>,
}

/// Whether the AC-3/E-AC-3 frames in `data` are a profile this decoder
/// supports. `filmcraft-ac3` reports refused tools (E-AC-3 adaptive hybrid
/// transform and enhanced coupling) only from `decode`; a video file skips
/// such a track at open so the picture still plays.
pub(crate) fn ac3_supported(data: &[u8]) -> bool {
    let mut decoder = filmcraft_ac3::Decoder::new();
    let mut offset = 0usize;
    while offset < data.len() {
        let Ok(header) = filmcraft_ac3::parse_header(&data[offset..]) else {
            return true;
        };
        let Some(end) = offset.checked_add(header.frame_bytes) else {
            return true;
        };
        if header.frame_bytes == 0 || end > data.len() {
            return true;
        }
        match decoder.decode(&data[offset..end]) {
            Ok(_) => offset = end,
            Err(filmcraft_ac3::Error::Unsupported(_)) => return false,
            // A malformed or partial packet is left to the playback path to
            // report; only an explicit unsupported tool makes us skip a track.
            Err(_) => return true,
        }
    }
    true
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
            (Decoder::Ac3(Box::new(filmcraft_ac3::Decoder::new())), rate, channels)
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
        let Some(decoded) = self.decode_packet(packet)? else {
            return Ok(());
        };

        if self.timeline_base.is_none() {
            let raw = packet.pts.get();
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

    fn decode_packet(&mut self, packet: &Packet) -> Result<Option<DecodedAudio>, MediaError> {
        match &mut self.decoder {
            Decoder::Symphonia(decoder) => {
                let decoded = match decoder.decode(packet) {
                    Ok(decoded) => decoded,
                    Err(SymphoniaError::DecodeError(_)) | Err(SymphoniaError::IoError(_)) => return Ok(None),
                    Err(SymphoniaError::ResetRequired) => return Ok(None),
                    Err(error) => {
                        return Err(MediaError::Decode {
                            codec: self.codec.to_owned(),
                            message: error.to_string(),
                        });
                    }
                };
                let frames = decoded.frames();
                if frames == 0 {
                    return Ok(None);
                }
                let sample_rate = decoded.spec().rate();
                let channel_count = decoded.spec().channels().count();
                let mut interleaved = Vec::new();
                decoded.copy_to_vec_interleaved::<f32>(&mut interleaved);
                Ok(Some(DecodedAudio {
                    frames,
                    sample_rate,
                    channels: channel_count,
                    interleaved,
                }))
            }
            Decoder::Ac3(decoder) => {
                let data: &[u8] = &packet.data;
                decode_ac3(data, decoder, self.source_rate, self.codec)
            }
            Decoder::Opus(decoder) => {
                let channels = usize::from(self.source_channels);
                let mut pcm = vec![0.0f32; opus_decoder::OpusDecoder::MAX_FRAME_SIZE_48K * channels];
                let decoded =
                    decoder
                        .decode_float(&packet.data, &mut pcm, false)
                        .map_err(|error| MediaError::Decode {
                            codec: self.codec.to_owned(),
                            message: error.to_string(),
                        })?;
                if decoded == 0 {
                    return Ok(None);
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
                    return Ok(None);
                }
                let interleaved = pcm[start * channels..end * channels].to_vec();
                Ok(Some(DecodedAudio {
                    frames,
                    sample_rate: self.source_rate,
                    channels,
                    interleaved,
                }))
            }
        }
    }

    pub(crate) fn finish(&mut self, queue: &mut VecDeque<AudioChunk>) -> Result<(), MediaError> {
        if self.finished {
            return Ok(());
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
            Decoder::Ac3(decoder) => decoder.reset(),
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

fn decode_ac3(
    data: &[u8],
    decoder: &mut filmcraft_ac3::Decoder,
    source_rate: u32,
    codec: &str,
) -> Result<Option<DecodedAudio>, MediaError> {
    let decode_error = |message: String| MediaError::Decode {
        codec: codec.to_owned(),
        message,
    };
    let mut offset = 0usize;
    let mut frames = 0usize;
    let mut sample_rate = source_rate;
    let mut interleaved = Vec::new();
    while offset < data.len() {
        let remaining = &data[offset..];
        let header = filmcraft_ac3::parse_header(remaining).map_err(|error| decode_error(error.to_string()))?;
        if header.frame_bytes == 0 {
            return Err(decode_error("zero-length AC-3 syncframe".to_owned()));
        }
        if header.frame_bytes > remaining.len() {
            return Err(decode_error(format!(
                "truncated AC-3 syncframe: {} bytes claimed, {} available",
                header.frame_bytes,
                remaining.len()
            )));
        }
        let frame = &remaining[..header.frame_bytes];
        let decoded = match decoder.decode(frame) {
            Ok(decoded) => decoded,
            // A profile such as E-AC-3 adaptive hybrid transform that can appear
            // mid-stream is skipped rather than aborting the picture as well.
            Err(filmcraft_ac3::Error::Unsupported(_)) => {
                offset += header.frame_bytes;
                continue;
            }
            Err(error) => return Err(decode_error(error.to_string())),
        };
        offset += header.frame_bytes;
        sample_rate = decoded.header.sample_rate;
        if decoded.channels.is_empty() {
            // Dependent or non-primary E-AC-3 substreams carry no program
            // channels in this decoder; the primary substream supplies the
            // stereo output.
            continue;
        }
        let before = interleaved.len();
        downmix_stereo(&decoded.header, &decoded.channels, &mut interleaved);
        frames = frames.saturating_add((interleaved.len() - before) / 2);
    }
    if frames == 0 {
        return Ok(None);
    }
    Ok(Some(DecodedAudio {
        frames,
        sample_rate,
        channels: 2,
        interleaved,
    }))
}

/// Mixes planar WAV-order AC-3 channels to interleaved stereo f32.
///
/// Mixing to stereo inherently scales and adds samples; the workspace denies
/// float arithmetic outside the audio analysis except where the operation is
/// the point (ADR 004).
#[allow(clippy::float_arithmetic)]
fn downmix_stereo(header: &filmcraft_ac3::Header, channels: &[Vec<f32>], out: &mut Vec<f32>) {
    const SURROUND_GAIN: f32 = std::f32::consts::FRAC_1_SQRT_2;
    let samples = header.samples();
    let sample = |channel: usize, index: usize| -> f32 {
        channels
            .get(channel)
            .and_then(|data| data.get(index))
            .copied()
            .unwrap_or(0.0)
    };
    if header.acmod > 7 || channels.len() != header.channels() || channels.is_empty() {
        if channels.len() == 1 {
            for index in 0..samples {
                let value = sample(0, index).clamp(-1.0, 1.0);
                out.push(value);
                out.push(value);
            }
        } else {
            for index in 0..samples {
                out.push(sample(0, index).clamp(-1.0, 1.0));
                out.push(sample(1, index).clamp(-1.0, 1.0));
            }
        }
        return;
    }
    let lfe = usize::from(header.lfeon);
    let mut push = |left: f32, right: f32| {
        out.push(left.clamp(-1.0, 1.0));
        out.push(right.clamp(-1.0, 1.0));
    };
    match header.acmod {
        // 1/0 mono: [C] (+ LFE).
        1 => {
            for index in 0..samples {
                let centre = sample(0, index);
                push(centre, centre);
            }
        }
        // 1+1 dual mono or 2/0 stereo: [L, R] (+ LFE).
        0 | 2 => {
            for index in 0..samples {
                push(sample(0, index), sample(1, index));
            }
        }
        // 3/0: [L, R, C] (+ LFE).
        3 => {
            for index in 0..samples {
                let centre = sample(2, index) * SURROUND_GAIN;
                push(sample(0, index) + centre, sample(1, index) + centre);
            }
        }
        // 2/1: [L, R, S] (+ LFE, placed before S in WAV order).
        4 => {
            let surround = 2 + lfe;
            for index in 0..samples {
                let side = sample(surround, index) * SURROUND_GAIN;
                push(sample(0, index) + side, sample(1, index) + side);
            }
        }
        // 3/1: [L, R, C, S] (+ LFE).
        5 => {
            let surround = 3 + lfe;
            for index in 0..samples {
                let centre = sample(2, index) * SURROUND_GAIN;
                let side = sample(surround, index) * SURROUND_GAIN;
                push(sample(0, index) + centre + side, sample(1, index) + centre + side);
            }
        }
        // 2/2: [L, R, Ls, Rs] (+ LFE).
        6 => {
            let left_surround = 2 + lfe;
            let right_surround = 3 + lfe;
            for index in 0..samples {
                push(
                    sample(0, index) + SURROUND_GAIN * sample(left_surround, index),
                    sample(1, index) + SURROUND_GAIN * sample(right_surround, index),
                );
            }
        }
        // 3/2: [L, R, C, Ls, Rs] (+ LFE); LFE is omitted from the standard
        // stereo downmix.
        7 => {
            let left_surround = 3 + lfe;
            let right_surround = 4 + lfe;
            for index in 0..samples {
                let centre = sample(2, index) * SURROUND_GAIN;
                push(
                    sample(0, index) + centre + SURROUND_GAIN * sample(left_surround, index),
                    sample(1, index) + centre + SURROUND_GAIN * sample(right_surround, index),
                );
            }
        }
        _ => {}
    }
}

pub(crate) fn audio_codec_name(id: AudioCodecId) -> &'static str {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// MSB-first bit writer for a synthetic E-AC-3 syncframe.
    struct Bits {
        bytes: Vec<u8>,
        bit: usize,
    }

    impl Bits {
        fn put(&mut self, bits: u32, value: u32) {
            for shift in (0..bits).rev() {
                if self.bit.is_multiple_of(8) {
                    self.bytes.push(0);
                }
                let bit = u8::try_from((value >> shift) & 1).unwrap_or(0);
                let index = self.bit % 8;
                if let Some(byte) = self.bytes.last_mut() {
                    *byte |= bit << (7 - index);
                }
                self.bit += 1;
            }
        }
    }

    fn eac3_frame(aht: bool) -> Vec<u8> {
        let mut w = Bits {
            bytes: Vec::new(),
            bit: 0,
        };
        w.put(16, 0x0B77); // syncword
        w.put(2, 0); // strmtyp: independent
        w.put(3, 0); // substreamid
        w.put(11, 63); // frmsiz: 64 words
        w.put(2, 0); // fscod: 48 kHz
        w.put(2, 3); // numblkscod: six blocks
        w.put(3, 1); // acmod: mono, so no coupling to parse
        w.put(1, 0); // lfeon
        w.put(5, 16); // bsid: E-AC-3
        w.put(5, 31); // dialnorm
        w.put(1, 0); // compre
        w.put(2, 0); // mixmdate, infomdate
        w.put(1, 0); // addbsie
        w.put(1, 1); // expstre
        w.put(1, u32::from(aht)); // ahte
        w.put(2, 0); // snroffststr
        w.put(8, 0); // transproce ... spxattene
        w.put(2, 1); // chexpstr[0] = D15
        w.put(10, 0); // chexpstr[1..6] = reuse
        w.put(5, 0); // convexpstr
        if aht {
            w.put(1, 1); // chahtinu
        }
        let mut bytes = w.bytes;
        bytes.resize(128, 0);
        bytes
    }

    #[test]
    fn aht_is_detected_from_the_first_packet() {
        assert!(ac3_supported(&eac3_frame(false)));
        assert!(!ac3_supported(&eac3_frame(true)));
    }
}
