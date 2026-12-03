//! The audio track: decode, resample, and hand out interleaved f32 stereo.
//!
//! The device has one contract, f32 packed stereo at 48 kHz, and `swresample`
//! is the only thing that fulfils it. A decoder may hand out planar f32, s16 or
//! any layout; converting all three at once is what the resampler is for, and a
//! hand-written interleave is where channel-order bugs live.
//!
//! The resampler holds a channel layout, which is not `Send`, so it lives in an
//! [`AudioFilter`] created on the decode thread; the track itself is what moves
//! between threads.

use std::collections::VecDeque;

use ffmpeg::codec::decoder;
use ffmpeg::format::Sample;
use ffmpeg::format::sample::Type;
use ffmpeg::software::resampling;
use ffmpeg::{ChannelLayout, Error, Packet, Rational};
use ffmpeg_next as ffmpeg;

use crate::error::MediaError;
use crate::rate::rescale_nanos;
use crate::video::is_again;

/// The rate the device plays. The decoder resamples; the device never converts.
pub const SAMPLE_RATE: u32 = 48_000;
/// Interleaved stereo is the one channel count the device sees.
pub const CHANNELS: usize = 2;

/// The codec name an error uses when the resampler, not a decoder, failed.
const RESAMPLER: &str = "swresample";

/// One block of interleaved stereo samples and where they start.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioChunk {
    /// Nanoseconds in the stream's own timeline, not rebased by the player.
    pub pts_nanos: u64,
    /// Interleaved left/right samples at [`SAMPLE_RATE`].
    pub samples: Vec<f32>,
}

pub(crate) struct AudioTrack {
    pub stream: usize,
    codec: &'static str,
    time_base: Rational,
    decoder: decoder::Audio,
    /// Samples before this timestamp are seek residue and are discarded.
    floor: Option<u64>,
    /// The presentation time of the next sample the resampler will emit.
    next_nanos: u64,
    eof_sent: bool,
    flushed: bool,
    finished: bool,
}

impl AudioTrack {
    pub(crate) fn new(
        stream: usize,
        parameters: ffmpeg::codec::Parameters,
        time_base: Rational,
    ) -> Result<Self, MediaError> {
        let id = parameters.id();
        let codec = id.name();
        if decoder::find(id).is_none() {
            return Err(MediaError::codec_unavailable(codec));
        }
        let mut decoder = ffmpeg::codec::context::Context::from_parameters(parameters)
            .map_err(|error| MediaError::decoder(codec, error))?
            .decoder()
            .audio()
            .map_err(|error| MediaError::decoder(codec, error))?;
        // Encoders put a delay (or padding) at the start of a stream; the
        // decoder drops those samples and shifts the first frame's PTS. Without
        // the packet timebase it cannot do that shift and warns, then drops the
        // PTS.
        decoder.set_packet_time_base(time_base);

        Ok(Self {
            stream,
            codec,
            time_base,
            decoder,
            floor: None,
            next_nanos: 0,
            eof_sent: false,
            flushed: false,
            finished: false,
        })
    }

    pub(crate) const fn codec(&self) -> &'static str {
        self.codec
    }

    /// The stream's own sample rate, before resampling.
    pub(crate) fn rate(&self) -> u32 {
        self.decoder.rate()
    }

    /// The stream's own channel count, before resampling.
    pub(crate) fn channels(&self) -> u16 {
        self.decoder.channels()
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

    /// Emits every decoded chunk available; returns how many were queued.
    pub(crate) fn drain(
        &mut self,
        filter: &mut AudioFilter,
        queue: &mut VecDeque<AudioChunk>,
    ) -> Result<usize, MediaError> {
        let mut emitted: usize = 0;
        loop {
            let mut decoded = ffmpeg::frame::Audio::empty();
            match self.decoder.receive_frame(&mut decoded) {
                Ok(()) => {
                    let pts_nanos = self.pts_nanos(&decoded);
                    name_layout(&mut decoded);
                    if self.emit(filter, &decoded, pts_nanos, queue)? {
                        emitted = emitted.saturating_add(1);
                    }
                }
                Err(Error::Eof) => {
                    self.finished = true;
                    emitted = emitted.saturating_add(self.flush(filter, queue)?);
                    return Ok(emitted);
                }
                Err(error) if is_again(&error) => {
                    if self.eof_sent {
                        self.finished = true;
                        emitted = emitted.saturating_add(self.flush(filter, queue)?);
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
        self.next_nanos = target_nanos;
        self.eof_sent = false;
        self.flushed = false;
        self.finished = false;
    }

    fn pts_nanos(&mut self, decoded: &ffmpeg::frame::Audio) -> u64 {
        if let Some(pts) = decoded.pts().or_else(|| decoded.timestamp())
            && let Some(nanos) = rescale_nanos(pts, self.time_base)
        {
            return nanos;
        }
        self.next_nanos
    }

    /// Resamples one decoded frame and queues it.
    ///
    /// Returns `true` when a chunk was queued.
    fn emit(
        &mut self,
        filter: &mut AudioFilter,
        decoded: &ffmpeg::frame::Audio,
        pts_nanos: u64,
        queue: &mut VecDeque<AudioChunk>,
    ) -> Result<bool, MediaError> {
        let Some((mut samples, frames)) = filter.convert(decoded)? else {
            return Ok(false);
        };

        let mut start = pts_nanos;
        if let Some(floor) = self.floor {
            if start < floor {
                // Drop the whole samples that end before the target and the
                // leading part of the one that straddles it. The remainder is
                // exactly the audio from the target onwards.
                let skip = frames_between(start, floor);
                if skip >= frames {
                    self.next_nanos = floor;
                    return Ok(false);
                }
                samples.drain(..skip * CHANNELS);
                start = floor;
            }
            self.floor = None;
        }

        self.next_nanos = start.saturating_add(chunk_nanos(frames));
        queue.push_back(AudioChunk {
            pts_nanos: start,
            samples,
        });
        Ok(true)
    }

    /// Flushes the resampler's delay at end of stream.
    fn flush(&mut self, filter: &mut AudioFilter, queue: &mut VecDeque<AudioChunk>) -> Result<usize, MediaError> {
        if self.flushed {
            return Ok(0);
        }
        let mut emitted: usize = 0;
        for (samples, frames) in filter.flush()? {
            let start = self.next_nanos;
            self.next_nanos = start.saturating_add(chunk_nanos(frames));
            queue.push_back(AudioChunk {
                pts_nanos: start,
                samples,
            });
            emitted = emitted.saturating_add(1);
        }
        self.flushed = true;
        Ok(emitted)
    }
}

/// The resampler, created on the decode thread.
pub(crate) struct AudioFilter {
    resampler: Option<Resampler>,
}

impl AudioFilter {
    pub(crate) const fn new() -> Self {
        Self { resampler: None }
    }

    /// Drops the resampler and its delay; a seek needs no pre-seek history.
    pub(crate) fn reset(&mut self) {
        self.resampler = None;
    }

    /// Converts one decoded frame, returning its interleaved samples.
    fn convert(&mut self, decoded: &ffmpeg::frame::Audio) -> Result<Option<(Vec<f32>, usize)>, MediaError> {
        let resampler = self.ensure(decoded)?;
        // Resampling to a higher rate can produce more samples than the input
        // had; a roomy buffer keeps swr from splitting one frame into two.
        let mut output = output_frame(decoded.samples().saturating_mul(2).saturating_add(32));
        resampler.run(decoded, &mut output)?;
        let frames = output.samples();
        if frames == 0 {
            return Ok(None);
        }
        Ok(Some((output.plane::<f32>(0).to_vec(), frames)))
    }

    /// Drains the resampler's delay into whole blocks.
    fn flush(&mut self) -> Result<Vec<(Vec<f32>, usize)>, MediaError> {
        let Some(resampler) = self.resampler.as_mut() else {
            return Ok(Vec::new());
        };
        let mut blocks = Vec::new();
        loop {
            // `swr_convert_frame` needs an allocated output frame to convert
            // into; an empty one is rejected as an output change.
            let mut output = output_frame(4096);
            resampler.flush(&mut output)?;
            let frames = output.samples();
            if frames == 0 {
                break;
            }
            blocks.push((output.plane::<f32>(0).to_vec(), frames));
        }
        Ok(blocks)
    }

    fn ensure(&mut self, decoded: &ffmpeg::frame::Audio) -> Result<&mut Resampler, MediaError> {
        let format = decoded.format();
        // `name_layout` has already filled an unnamed layout; this fallback is
        // for a caller that reaches the filter some other way.
        let layout = match decoded.channel_layout() {
            layout if !layout.is_empty() => layout,
            _ => ChannelLayout::default(i32::from(decoded.channels().max(1))),
        };
        let rate = decoded.rate();

        if !self
            .resampler
            .as_ref()
            .is_some_and(|resampler| resampler.matches(format, layout, rate))
        {
            self.resampler = Some(Resampler::new(format, layout, rate)?);
        }

        self.resampler.as_mut().ok_or_else(|| MediaError::Worker {
            message: "the resampler was not created".to_owned(),
        })
    }
}

/// A resampler configured for this decoder's current format.
struct Resampler {
    source_format: Sample,
    source_layout: ChannelLayout,
    source_rate: u32,
    context: resampling::Context,
}

impl Resampler {
    fn new(source_format: Sample, source_layout: ChannelLayout, source_rate: u32) -> Result<Self, MediaError> {
        let context = resampling::Context::get(
            source_format,
            source_layout,
            source_rate,
            Sample::F32(Type::Packed),
            ChannelLayout::STEREO,
            SAMPLE_RATE,
        )
        .map_err(|error| MediaError::decoder(RESAMPLER, error))?;
        Ok(Self {
            source_format,
            source_layout,
            source_rate,
            context,
        })
    }

    fn matches(&self, format: Sample, layout: ChannelLayout, rate: u32) -> bool {
        self.source_format == format && self.source_layout == layout && self.source_rate == rate
    }

    fn run(&mut self, input: &ffmpeg::frame::Audio, output: &mut ffmpeg::frame::Audio) -> Result<(), MediaError> {
        self.context
            .run(input, output)
            .map_err(|error| MediaError::decode(RESAMPLER, error))?;
        Ok(())
    }

    fn flush(&mut self, output: &mut ffmpeg::frame::Audio) -> Result<(), MediaError> {
        self.context
            .flush(output)
            .map_err(|error| MediaError::decode(RESAMPLER, error))?;
        Ok(())
    }
}

/// Fills a frame's channel layout when the decoder only named a channel count.
///
/// A PCM stream often reports `channels = 1` with an empty mask. `swresample`
/// normalises the empty mask for its own context and then treats every incoming
/// frame as "input changed", so the frame has to carry the named layout too.
fn name_layout(decoded: &mut ffmpeg::frame::Audio) {
    if decoded.channel_layout().is_empty() {
        let channels = decoded.channels().max(1);
        decoded.set_channel_layout(ChannelLayout::default(i32::from(channels)));
    }
}

/// An allocated output frame for the resampler, in the device's format.
fn output_frame(samples: usize) -> ffmpeg::frame::Audio {
    ffmpeg::frame::Audio::new(Sample::F32(Type::Packed), samples.max(1), ChannelLayout::STEREO)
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
// A test may `expect` with a message; production code may not.
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    // The expected values are the integer definition of 48 kHz, not this
    // module's output.
    #[test]
    fn a_second_of_audio_is_forty_eight_thousand_frames() {
        assert_eq!(frames_between(0, 1_000_000_000), 48_000);
        assert_eq!(chunk_nanos(48_000), 1_000_000_000);
    }

    #[test]
    fn a_partial_frame_rounds_down() {
        // 20_833 ns is one frame at 48 kHz, truncated.
        assert_eq!(frames_between(0, 20_833), 0);
        assert_eq!(frames_between(0, 20_834), 1);
    }

    #[test]
    fn a_seek_that_lands_inside_a_chunk_skips_its_leading_samples() {
        // 10 ms into the clip is 480 frames; seeking to 20 ms skips 480.
        assert_eq!(frames_between(10_000_000, 20_000_000), 480);
    }

    #[test]
    fn the_decoder_keeps_the_stream_packet_timebase() {
        crate::init().expect("init");
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/audio/tone.mp3");
        let input = ffmpeg::format::input(&path).expect("the fixture opens");
        let stream = input
            .streams()
            .best(ffmpeg::media::Type::Audio)
            .expect("an audio stream");
        let time_base = stream.time_base();

        let track = AudioTrack::new(stream.index(), stream.parameters(), time_base).expect("the track");

        // Without this the decoder cannot shift a frame past skipped or
        // discarded samples, and it drops the timestamp with a warning.
        assert_eq!(track.decoder.packet_time_base(), time_base);
    }
}
