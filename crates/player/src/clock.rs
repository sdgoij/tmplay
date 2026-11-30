//! The monotonic media clock.
//!
//! The clock is pure arithmetic over a wall-clock reading the caller supplies.
//! Pause, resume and seek are therefore testable with plain numbers, with no
//! sleep and no `Instant` hidden in the type.

use std::time::Duration;

/// Media time, advanced by wall time while running.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Clock {
    base: Duration,
    anchor: Duration,
    paused: bool,
}

impl Clock {
    pub const fn new() -> Self {
        Self {
            base: Duration::ZERO,
            anchor: Duration::ZERO,
            paused: false,
        }
    }

    /// The media position at wall time `wall`.
    pub fn now(&self, wall: Duration) -> Duration {
        if self.paused {
            self.base
        } else {
            self.base.saturating_add(wall.saturating_sub(self.anchor))
        }
    }

    /// Jumps to `position`; a paused clock stays paused.
    pub fn set(&mut self, position: Duration, wall: Duration) {
        self.base = position;
        self.anchor = wall;
    }

    /// Freezes the clock at its current position.
    pub fn pause(&mut self, wall: Duration) {
        if !self.paused {
            self.base = self.now(wall);
            self.paused = true;
        }
    }

    /// Continues from where the clock was paused.
    pub fn resume(&mut self, wall: Duration) {
        if self.paused {
            self.anchor = wall;
            self.paused = false;
        }
    }

    pub const fn is_paused(&self) -> bool {
        self.paused
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn millis(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    #[test]
    fn a_running_clock_advances_with_wall_time() {
        let clock = Clock::new();
        assert_eq!(clock.now(millis(0)), millis(0));
        assert_eq!(clock.now(millis(250)), millis(250));
    }

    #[test]
    fn a_set_position_keeps_advancing_from_there() {
        let mut clock = Clock::new();
        clock.set(millis(10_000), millis(500));
        assert_eq!(clock.now(millis(600)), millis(10_100));
    }

    #[test]
    fn a_paused_clock_ignores_wall_time() {
        let mut clock = Clock::new();
        clock.set(millis(1_000), millis(0));
        clock.pause(millis(200));
        assert_eq!(clock.now(millis(200)), millis(1_200));
        assert_eq!(clock.now(millis(9_000)), millis(1_200));
        assert!(clock.is_paused());
    }

    #[test]
    fn a_resumed_clock_continues_from_the_pause() {
        let mut clock = Clock::new();
        clock.pause(millis(300));
        clock.resume(millis(1_000));
        assert_eq!(clock.now(millis(1_100)), millis(400));
        assert!(!clock.is_paused());
    }

    #[test]
    fn a_seek_while_paused_stays_paused() {
        let mut clock = Clock::new();
        clock.pause(millis(100));
        clock.set(millis(5_000), millis(100));
        assert_eq!(clock.now(millis(900)), millis(5_000));
        clock.resume(millis(1_000));
        assert_eq!(clock.now(millis(1_050)), millis(5_050));
    }

    #[test]
    fn wall_time_never_moves_the_clock_backwards() {
        let mut clock = Clock::new();
        clock.set(millis(1_000), millis(500));
        assert_eq!(clock.now(millis(100)), millis(1_000));
    }
}
