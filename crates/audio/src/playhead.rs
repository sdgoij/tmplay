//! The audio playhead: the master clock when audio is playing.
//!
//! The device callback counts the frames it has actually handed to the device.
//! The playhead adds that count, divided by the sample rate, to the position
//! the playback started at. The arithmetic is integer; a device clock is not a
//! float.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// A shared read of the device's played-frame counter.
#[derive(Debug, Clone)]
pub struct Playhead {
    consumed: Arc<AtomicU64>,
    base_nanos: Arc<AtomicU64>,
    origin_frames: Arc<AtomicU64>,
    rate: u32,
}

impl Playhead {
    pub fn new(consumed: Arc<AtomicU64>, rate: u32) -> Self {
        Self {
            consumed,
            base_nanos: Arc::new(AtomicU64::new(0)),
            origin_frames: Arc::new(AtomicU64::new(0)),
            rate: rate.max(1),
        }
    }

    /// The media position of the next frame the device will play.
    pub fn now(&self) -> Duration {
        let consumed = self.consumed.load(Ordering::Relaxed);
        let origin = self.origin_frames.load(Ordering::Relaxed);
        let frames = consumed.saturating_sub(origin);
        let elapsed = frame_nanos(frames, self.rate);
        Duration::from_nanos(self.base_nanos.load(Ordering::Relaxed).saturating_add(elapsed))
    }

    /// Rebases the clock at `position`; the frames already played are not
    /// counted again.
    pub fn set_base(&self, position: Duration) {
        let consumed = self.consumed.load(Ordering::Relaxed);
        self.origin_frames.store(consumed, Ordering::Relaxed);
        self.base_nanos.store(duration_nanos(position), Ordering::Relaxed);
    }
}

/// The duration of `frames` at `rate`, in nanoseconds, without overflow.
pub fn frame_nanos(frames: u64, rate: u32) -> u64 {
    let nanos = u128::from(frames) * 1_000_000_000 / u128::from(rate.max(1));
    u64::try_from(nanos).unwrap_or(u64::MAX)
}

fn duration_nanos(value: Duration) -> u64 {
    u64::try_from(value.as_nanos()).unwrap_or(u64::MAX)
}

#[cfg(test)]
// A test may `expect` with a message; production code may not.
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    fn playhead(rate: u32) -> (Arc<AtomicU64>, Playhead) {
        let consumed = Arc::new(AtomicU64::new(0));
        (consumed.clone(), Playhead::new(consumed, rate))
    }

    #[test]
    fn a_new_playhead_is_at_zero() {
        let (_, playhead) = playhead(48_000);
        assert_eq!(playhead.now(), Duration::ZERO);
    }

    #[test]
    fn played_frames_advance_the_position() {
        let (consumed, playhead) = playhead(48_000);
        consumed.store(48_000, Ordering::Relaxed);
        assert_eq!(playhead.now(), Duration::from_secs(1));
        consumed.store(72_000, Ordering::Relaxed);
        assert_eq!(playhead.now(), Duration::from_millis(1_500));
    }

    #[test]
    fn a_seek_rebases_without_recounting_played_frames() {
        let (consumed, playhead) = playhead(48_000);
        consumed.store(48_000, Ordering::Relaxed);
        playhead.set_base(Duration::from_secs(10));

        assert_eq!(playhead.now(), Duration::from_secs(10));
        consumed.store(96_000, Ordering::Relaxed);
        assert_eq!(playhead.now(), Duration::from_secs(11));
    }

    #[test]
    fn the_playhead_never_runs_backwards() {
        let (consumed, playhead) = playhead(48_000);
        consumed.store(10, Ordering::Relaxed);
        playhead.set_base(Duration::from_secs(5));
        consumed.store(5, Ordering::Relaxed);
        assert_eq!(playhead.now(), Duration::from_secs(5));
    }

    #[test]
    fn a_frame_count_converts_to_nanoseconds() {
        assert_eq!(frame_nanos(48_000, 48_000), 1_000_000_000);
        assert_eq!(frame_nanos(1, 48_000), 20_833);
        assert_eq!(frame_nanos(1, 0), 1_000_000_000);
    }

    #[test]
    fn five_minutes_of_frames_do_not_drift() {
        // 300 s * 48 000 frames is exact in integer arithmetic; a float clock
        // would have accumulated a rounding error by now.
        assert_eq!(frame_nanos(300 * 48_000, 48_000), 300_000_000_000);
    }
}
