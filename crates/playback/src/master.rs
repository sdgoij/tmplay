//! The master clock: the audio device's playhead or the wall clock.
//!
//! Audio is the master when a device is playing, and a monotonic wall clock
//! takes over without one (ADR 004). The wall reading is an argument, not an
//! `Instant` hidden inside the type, so the window and the tests can drive it
//! with plain numbers — the same rule that makes [`player::Clock`] testable.

use std::time::Duration;

/// Which clock the scheduler reads (ADR 004).
#[derive(Debug, Clone)]
pub enum Master {
    /// The device's played-frame count, divided by the sample rate.
    Audio(audio::Playhead),
    /// Wall time since the last base, for a file without audio.
    Wall { clock: player::Clock },
}

impl Master {
    /// A wall clock whose zero is `position`.
    ///
    /// The caller reads it against a wall origin of zero; a master created
    /// partway through a playback is re-anchored with [`Master::set`].
    pub fn wall(position: Duration) -> Self {
        let mut clock = player::Clock::new();
        clock.set(position, Duration::ZERO);
        Self::Wall { clock }
    }

    /// The media position at wall time `wall`.
    ///
    /// The audio variant reads its playhead and ignores `wall`.
    pub fn now(&self, wall: Duration) -> Duration {
        match self {
            Self::Audio(playhead) => playhead.now(),
            Self::Wall { clock } => clock.now(wall),
        }
    }

    /// Rebases the clock at `position`, read against `wall`.
    ///
    /// The audio variant rebases its playhead and ignores `wall`.
    pub fn set(&mut self, position: Duration, wall: Duration) {
        match self {
            Self::Audio(playhead) => playhead.set_base(position),
            Self::Wall { clock } => clock.set(position, wall),
        }
    }

    /// Freezes the wall clock; the audio variant is paused by its device.
    pub fn pause(&mut self, wall: Duration) {
        if let Self::Wall { clock } = self {
            clock.pause(wall);
        }
    }

    /// Continues the wall clock from where it paused.
    pub fn resume(&mut self, wall: Duration) {
        if let Self::Wall { clock } = self {
            clock.resume(wall);
        }
    }

    /// Hands the clock from the audio device to wall time at its current
    /// position. This is the tail of an item whose audio stream ends before
    /// its duration: the playhead stops when its ring empties, so the remaining
    /// frames and the nominal end would never arrive. A no-op for a wall
    /// clock, and a caller that seeks with a healthy device returns to the
    /// playhead.
    pub fn hand_over(&mut self, wall: Duration) {
        if let Self::Audio(playhead) = self {
            let position = playhead.now();
            let mut clock = player::Clock::new();
            clock.set(position, wall);
            *self = Self::Wall { clock };
        }
    }
}

#[cfg(test)]
// A test may `expect` with a message; production code may not.
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn millis(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    #[test]
    fn a_wall_master_advances_with_the_wall() {
        let master = Master::wall(Duration::ZERO);
        assert_eq!(master.now(Duration::ZERO), Duration::ZERO);
        assert_eq!(master.now(millis(250)), millis(250));
    }

    #[test]
    fn a_wall_set_jumps_to_the_position() {
        let mut master = Master::wall(Duration::ZERO);
        master.set(millis(10_000), millis(500));
        assert_eq!(master.now(millis(600)), millis(10_100));
    }

    #[test]
    fn a_paused_wall_master_freezes() {
        let mut master = Master::wall(Duration::ZERO);
        master.set(millis(1_000), Duration::ZERO);
        master.pause(millis(200));
        assert_eq!(master.now(millis(200)), millis(1_200));
        assert_eq!(master.now(millis(9_000)), millis(1_200));
    }

    #[test]
    fn a_resumed_wall_master_continues_from_the_pause() {
        let mut master = Master::wall(Duration::ZERO);
        master.pause(millis(300));
        master.resume(millis(1_000));
        assert_eq!(master.now(millis(1_100)), millis(400));
    }

    #[test]
    fn the_audio_master_reads_its_playhead() {
        let consumed = Arc::new(AtomicU64::new(0));
        let master = Master::Audio(audio::Playhead::new(Arc::clone(&consumed), 48_000));
        consumed.store(48_000, Ordering::Relaxed);
        assert_eq!(master.now(Duration::ZERO), Duration::from_secs(1));
        consumed.store(72_000, Ordering::Relaxed);
        assert_eq!(master.now(millis(999)), millis(1_500));
    }

    #[test]
    fn the_audio_master_ignores_the_wall() {
        let consumed = Arc::new(AtomicU64::new(0));
        let mut master = Master::Audio(audio::Playhead::new(Arc::clone(&consumed), 48_000));
        master.pause(millis(5_000));
        master.resume(millis(7_000));
        master.set(millis(3_000), millis(9_000));
        consumed.store(48_000, Ordering::Relaxed);
        assert_eq!(master.now(millis(42)), Duration::from_secs(4));
    }

    #[test]
    fn handing_over_keeps_the_position_and_advances_on_the_wall() {
        let consumed = Arc::new(AtomicU64::new(0));
        let mut master = Master::Audio(audio::Playhead::new(Arc::clone(&consumed), 48_000));
        consumed.store(48_000, Ordering::Relaxed);

        master.hand_over(millis(5_000));

        assert_eq!(master.now(millis(5_000)), Duration::from_secs(1));
        assert_eq!(master.now(millis(5_100)), millis(1_100));
        // Once handed over, the device no longer moves the clock.
        consumed.store(96_000, Ordering::Relaxed);
        assert_eq!(master.now(millis(5_100)), millis(1_100));
    }

    #[test]
    fn handing_over_a_wall_master_keeps_its_progress() {
        let mut master = Master::wall(millis(1_000));
        master.hand_over(millis(500));
        assert_eq!(master.now(millis(500)), millis(1_500));
        assert_eq!(master.now(millis(700)), millis(1_700));
    }
}
