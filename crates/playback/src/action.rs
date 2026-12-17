//! The action vocabulary a surface speaks and the pure rules that read it.
//!
//! A front end parses its own keys into an [`Action`] and hands it to the
//! playback loop; the loop owns what each action means, so the same
//! [`SEEK_STEP`] and [`VOLUME_STEP`] apply whether the key came from a terminal
//! or a window.

use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    None,
    Quit,
    TogglePause,
    ToggleMute,
    VolumeUp,
    VolumeDown,
    Seek(i64),
    SeekFraction(u8),
    NextVisual,
    ToggleScale,
    ToggleStatus,
    ToggleStats,
    ToggleFullscreen,
    Help,
    Next,
    Previous,
}

/// One left or right arrow moves the clock by this much.
pub const SEEK_STEP: i64 = 5;
/// A fine step for a shift-held arrow.
pub const SHORT_SEEK_STEP: i64 = 1;
/// A coarse step for a jump key.
pub const LONG_SEEK_STEP: i64 = 10;
/// One up or down arrow moves the device gain by this many percent.
pub const VOLUME_STEP: i16 = 5;

/// The gain after one step, clamped to the device's `0..=100` percentage.
pub fn stepped_volume(current: u8, delta: i16) -> u8 {
    let stepped = (i16::from(current) + delta).clamp(0, 100);
    u8::try_from(stepped).unwrap_or(current)
}

/// A seek target, clamped to the end when the file reports a duration.
pub fn clamp_position(position: Duration, duration: Option<Duration>) -> Duration {
    duration.map_or(position, |end| position.min(end))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_volume_step_stops_at_the_ends() {
        assert_eq!(stepped_volume(50, VOLUME_STEP), 55);
        assert_eq!(stepped_volume(50, -VOLUME_STEP), 45);
        assert_eq!(stepped_volume(95, VOLUME_STEP), 100);
        assert_eq!(stepped_volume(100, VOLUME_STEP), 100);
        assert_eq!(stepped_volume(5, -VOLUME_STEP), 0);
        assert_eq!(stepped_volume(0, -VOLUME_STEP), 0);
    }

    #[test]
    fn a_seek_stays_within_the_duration() {
        let end = Duration::from_secs(60);
        // A target inside the file is kept as it is.
        assert_eq!(
            clamp_position(Duration::from_secs(30), Some(end)),
            Duration::from_secs(30)
        );
        // A target past the end lands on the end, never beyond it.
        assert_eq!(clamp_position(Duration::from_secs(90), Some(end)), end);
        // An unknown duration leaves the target alone, however far it is.
        assert_eq!(clamp_position(Duration::from_secs(90), None), Duration::from_secs(90));
    }
}
