//! The audio device output and the ring the decoder fills.
//!
//! The callback is the only real-time code in the player: it pops interleaved
//! f32 stereo frames from a lock-free ring, writes silence when the ring is
//! empty, and counts the frames it actually handed to the device. The decode
//! side pushes and never blocks; the playhead reads that count (ADR 004).

// The callback scales the interleaved f32 samples it owns by the requested
// gain. That multiply is the module's one float operation; the allow is
// confined here, like the analyser's in `spectrum`.
#![allow(clippy::float_arithmetic)]

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, StreamConfig};
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};

use crate::error::AudioError;
use crate::playhead::Playhead;

/// The output format the decoder resamples to.
pub const SAMPLE_RATE: u32 = 48_000;
/// Interleaved stereo.
pub const CHANNELS: u16 = 2;
/// One second of audio is the ring's capacity.
const RING_FRAMES: usize = SAMPLE_RATE as usize;
const RING_SAMPLES: usize = RING_FRAMES * CHANNELS as usize;

/// A running output stream with its producer half of the ring.
pub struct Output {
    stream: cpal::Stream,
    producer: HeapProd<f32>,
    /// Shared with the callback so a seek can discard queued audio. The
    /// callback only ever `try_lock`s it, so a control operation can never
    /// block the device; a missed lock writes one buffer of silence, which is
    /// what a seek is about to do anyway.
    consumer: Arc<Mutex<HeapCons<f32>>>,
    playhead: Playhead,
    failure: Arc<Mutex<Option<String>>>,
    muted: Arc<AtomicBool>,
    volume: Arc<AtomicU32>,
    device: String,
}

/// Every output device the host reports, by description. Diagnostics only;
/// [`Output::open`] still chooses the default.
pub fn devices() -> Result<Vec<String>, AudioError> {
    let host = cpal::default_host();
    let devices = host.output_devices().map_err(|error| AudioError::Device {
        message: error.to_string(),
    })?;
    Ok(devices
        .map(|device| {
            device
                .description()
                .map(|description| description.name().to_owned())
                .unwrap_or_else(|_| "unnamed".to_owned())
        })
        .collect())
}

impl Output {
    /// Opens the default device at f32 stereo 48 kHz and starts the stream.
    ///
    /// A device that cannot provide that format is an error, not a
    /// conversion: the decoder's contract is one sample format (ADR 004).
    pub fn open() -> Result<Self, AudioError> {
        let host = cpal::default_host();
        let device = host.default_output_device().ok_or(AudioError::NoDevice)?;
        let device_name = device
            .description()
            .map(|description| description.name().to_owned())
            .unwrap_or_else(|_| "default".to_owned());
        let config = choose_config(&device)?;

        let ring = HeapRb::<f32>::new(RING_SAMPLES);
        let (producer, consumer) = ring.split();
        let consumer = Arc::new(Mutex::new(consumer));
        let consumed = Arc::new(AtomicU64::new(0));
        let playhead = Playhead::new(Arc::clone(&consumed), SAMPLE_RATE);
        let failure = Arc::new(Mutex::new(None));
        let muted = Arc::new(AtomicBool::new(false));
        let volume = Arc::new(AtomicU32::new(100));

        let callback_consumed = Arc::clone(&consumed);
        let callback_failure = Arc::clone(&failure);
        let callback_consumer = Arc::clone(&consumer);
        let callback_muted = Arc::clone(&muted);
        let callback_volume = Arc::clone(&volume);
        let stream = device
            .build_output_stream(
                config,
                move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                    let muted = callback_muted.load(Ordering::Relaxed);
                    let volume = callback_volume.load(Ordering::Relaxed);
                    match callback_consumer.try_lock() {
                        Ok(mut consumer) => {
                            deliver(data, &mut consumer, &callback_consumed, muted, volume);
                        }
                        // The control thread is discarding the ring: this one
                        // buffer is silence, never a blocked audio thread.
                        Err(_) => data.fill(0.0),
                    }
                },
                move |error| {
                    if !fatal_stream_error(error.kind()) {
                        return;
                    }
                    if let Ok(mut slot) = callback_failure.lock() {
                        *slot = Some(error.to_string());
                    }
                },
                None,
            )
            .map_err(|error| AudioError::Device {
                message: error.to_string(),
            })?;
        stream.play().map_err(|error| AudioError::Device {
            message: error.to_string(),
        })?;

        Ok(Self {
            stream,
            producer,
            consumer,
            playhead,
            failure,
            muted,
            volume,
            device: device_name,
        })
    }

    /// Queues interleaved stereo samples; returns how many were accepted.
    ///
    /// A short push means the ring is full. The caller keeps the remainder and
    /// retries after the device has consumed some; dropping audio would be an
    /// audible gap.
    pub fn push(&mut self, samples: &[f32]) -> usize {
        self.producer.push_slice(samples)
    }

    /// The frames queued in the ring, not yet played.
    pub fn buffered_frames(&self) -> usize {
        self.producer.occupied_len() / CHANNELS as usize
    }

    /// The queued audio as a duration; how far ahead of the device it is.
    pub fn buffered(&self) -> Duration {
        let frames = u64::try_from(self.buffered_frames()).unwrap_or(u64::MAX);
        Duration::from_nanos(crate::playhead::frame_nanos(frames, SAMPLE_RATE))
    }

    /// Drops every queued sample; returns how many were discarded.
    ///
    /// A seek calls this so the device cannot play audio from before the new
    /// position. The playhead is rebased separately by the player.
    pub fn discard(&self) -> usize {
        match self.consumer.lock() {
            Ok(mut consumer) => consumer.clear(),
            // A poisoned lock means a panic held it; the ring is unusable but
            // the playback can keep its monotonic clock.
            Err(_) => 0,
        }
    }

    /// Silences the device without stopping it.
    ///
    /// The callback still pops and counts samples, so a muted playback keeps
    /// the audio clock advancing; only the written samples become zero.
    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    /// Sets the device gain as a percentage, clamped to `0..=100`.
    ///
    /// The callback applies it to each popped sample, so a change reaches
    /// already-queued audio within the ring's high-water mark.
    pub fn set_volume(&self, percent: u32) {
        self.volume.store(percent.min(100), Ordering::Relaxed);
    }

    /// The current gain percentage.
    pub fn volume(&self) -> u32 {
        self.volume.load(Ordering::Relaxed)
    }

    pub fn play(&self) -> Result<(), AudioError> {
        self.stream.play().map_err(|error| AudioError::Device {
            message: error.to_string(),
        })
    }

    pub fn pause(&self) -> Result<(), AudioError> {
        self.stream.pause().map_err(|error| AudioError::Device {
            message: error.to_string(),
        })
    }

    pub fn playhead(&self) -> Playhead {
        self.playhead.clone()
    }

    pub fn device_name(&self) -> &str {
        &self.device
    }

    /// A device error reported from the callback, if one has happened.
    pub fn take_failure(&self) -> Option<String> {
        self.failure.lock().ok().and_then(|mut slot| slot.take())
    }
}

/// Whether a stream error means the device stopped and playback must degrade
/// to the wall clock. cpal's ALSA worker recovers an underrun/overrun with
/// `prepare()` and keeps the stream running; a route change and a refused
/// real-time promotion also leave it playing. Treating those as fatal would
/// silence a healthy stream for the rest of the item.
fn fatal_stream_error(kind: cpal::ErrorKind) -> bool {
    !matches!(
        kind,
        cpal::ErrorKind::Xrun | cpal::ErrorKind::DeviceChanged | cpal::ErrorKind::RealtimeDenied
    )
}

fn choose_config(device: &cpal::Device) -> Result<StreamConfig, AudioError> {
    if let Ok(ranges) = device.supported_output_configs() {
        for range in ranges {
            if range.sample_format() == SampleFormat::F32
                && range.channels() == CHANNELS
                && range.min_sample_rate() <= SAMPLE_RATE
                && range.max_sample_rate() >= SAMPLE_RATE
            {
                return Ok(range.with_sample_rate(SAMPLE_RATE).config());
            }
        }
    }

    match device.default_output_config() {
        Ok(default)
            if default.sample_format() == SampleFormat::F32
                && default.channels() == CHANNELS
                && default.sample_rate() == SAMPLE_RATE =>
        {
            Ok(default.config())
        }
        Ok(default) => Err(AudioError::Unsupported {
            description: format!(
                "the default is {} channels at {} Hz, {:?}",
                default.channels(),
                default.sample_rate(),
                default.sample_format()
            ),
        }),
        Err(error) => Err(AudioError::Device {
            message: error.to_string(),
        }),
    }
}

/// Drains the ring into `requested`, pads with silence, applies mute and gain,
/// and counts the frames the device actually received. Returns those frames.
///
/// Muting zeroes the buffer after the pop, so the count (and therefore the
/// playhead) covers real samples even when nothing is audible. Gain scales the
/// samples it cannot silence; the clock keeps counting the same frames.
fn deliver(
    requested: &mut [f32],
    consumer: &mut HeapCons<f32>,
    consumed: &AtomicU64,
    muted: bool,
    volume: u32,
) -> usize {
    let written = consumer.pop_slice(requested);
    if written < requested.len() {
        requested[written..].fill(0.0);
    }
    if muted {
        requested.fill(0.0);
    } else if volume < 100 {
        let gain = volume as f32 / 100.0;
        for sample in requested.iter_mut() {
            *sample *= gain;
        }
    }
    let frames = written / CHANNELS as usize;
    consumed.fetch_add(frames as u64, Ordering::Relaxed);
    frames
}

#[cfg(test)]
// A test may `expect` with a message; production code may not.
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn a_recovered_xrun_or_route_change_does_not_fail_the_stream() {
        for kind in [
            cpal::ErrorKind::Xrun,
            cpal::ErrorKind::DeviceChanged,
            cpal::ErrorKind::RealtimeDenied,
        ] {
            assert!(!fatal_stream_error(kind), "{kind:?} should keep playing");
        }
    }

    #[test]
    fn a_lost_device_is_fatal() {
        for kind in [
            cpal::ErrorKind::DeviceNotAvailable,
            cpal::ErrorKind::BackendError,
            cpal::ErrorKind::Other,
        ] {
            assert!(fatal_stream_error(kind), "{kind:?} should degrade");
        }
    }

    #[test]
    fn a_full_ring_fills_the_request_and_counts_its_frames() {
        let ring = HeapRb::<f32>::new(16);
        let (mut producer, mut consumer) = ring.split();
        assert_eq!(producer.push_slice(&[0.1, 0.2, 0.3, 0.4, 0.5, 0.6]), 6);
        let consumed = AtomicU64::new(0);
        let mut requested = [9.0; 6];

        let frames = deliver(&mut requested, &mut consumer, &consumed, false, 100);

        assert_eq!(frames, 3);
        assert_eq!(requested, [0.1, 0.2, 0.3, 0.4, 0.5, 0.6]);
        assert_eq!(consumed.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn an_empty_ring_writes_silence_and_counts_nothing() {
        let ring = HeapRb::<f32>::new(16);
        let (_producer, mut consumer) = ring.split();
        let consumed = AtomicU64::new(0);
        let mut requested = [9.0; 8];

        let frames = deliver(&mut requested, &mut consumer, &consumed, false, 100);

        assert_eq!(frames, 0);
        assert!(requested.iter().all(|sample| *sample == 0.0));
        assert_eq!(consumed.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_short_ring_pads_the_rest_and_counts_only_what_played() {
        let ring = HeapRb::<f32>::new(16);
        let (mut producer, mut consumer) = ring.split();
        assert_eq!(producer.push_slice(&[0.25, 0.5, 0.75, 1.0]), 4);
        let consumed = AtomicU64::new(0);
        let mut requested = [9.0; 8];

        let frames = deliver(&mut requested, &mut consumer, &consumed, false, 100);

        assert_eq!(frames, 2);
        assert_eq!(requested[..4], [0.25, 0.5, 0.75, 1.0]);
        assert!(requested[4..].iter().all(|sample| *sample == 0.0));
        assert_eq!(consumed.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn muting_writes_silence_but_still_counts_frames() {
        let ring = HeapRb::<f32>::new(16);
        let (mut producer, mut consumer) = ring.split();
        assert_eq!(producer.push_slice(&[0.5, 0.5, 0.25, 0.25]), 4);
        let consumed = AtomicU64::new(0);
        let mut requested = [9.0; 4];

        let frames = deliver(&mut requested, &mut consumer, &consumed, true, 100);

        assert_eq!(frames, 2);
        assert!(requested.iter().all(|sample| *sample == 0.0));
        assert_eq!(consumed.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn half_volume_scales_the_samples_and_still_counts_them() {
        let ring = HeapRb::<f32>::new(16);
        let (mut producer, mut consumer) = ring.split();
        assert_eq!(producer.push_slice(&[0.5, 0.25, 1.0, 0.5]), 4);
        let consumed = AtomicU64::new(0);
        let mut requested = [9.0; 4];

        let frames = deliver(&mut requested, &mut consumer, &consumed, false, 50);

        assert_eq!(frames, 2);
        assert_eq!(requested, [0.25, 0.125, 0.5, 0.25]);
        assert_eq!(consumed.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn zero_volume_is_silence_but_the_frames_still_count() {
        let ring = HeapRb::<f32>::new(16);
        let (mut producer, mut consumer) = ring.split();
        assert_eq!(producer.push_slice(&[0.5, 0.5, 0.25, 0.25]), 4);
        let consumed = AtomicU64::new(0);
        let mut requested = [9.0; 4];

        let frames = deliver(&mut requested, &mut consumer, &consumed, false, 0);

        assert_eq!(frames, 2);
        assert!(requested.iter().all(|sample| *sample == 0.0));
        assert_eq!(consumed.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn muting_wins_over_the_volume() {
        let ring = HeapRb::<f32>::new(16);
        let (mut producer, mut consumer) = ring.split();
        assert_eq!(producer.push_slice(&[0.5, 0.5, 0.25, 0.25]), 4);
        let consumed = AtomicU64::new(0);
        let mut requested = [9.0; 4];

        let frames = deliver(&mut requested, &mut consumer, &consumed, true, 50);

        assert_eq!(frames, 2);
        assert!(requested.iter().all(|sample| *sample == 0.0));
        assert_eq!(consumed.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn an_empty_ring_has_nothing_to_discard() {
        let ring = HeapRb::<f32>::new(16);
        let (_producer, mut consumer) = ring.split();
        assert_eq!(consumer.clear(), 0);
    }

    #[test]
    fn a_paused_ring_keeps_its_samples() {
        let ring = HeapRb::<f32>::new(16);
        let (mut producer, _consumer) = ring.split();
        assert_eq!(producer.push_slice(&[0.5; 8]), 8);
        assert_eq!(producer.occupied_len(), 8);
    }
}
