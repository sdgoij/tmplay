//! Frame timestamps and the show/wait/drop decision.
//!
//! Timestamps are integer nanoseconds from the start of playback. The decision
//! is pure so the late-frame policy can be tested without a clock or a
//! terminal; the binary supplies the elapsed duration.

use std::time::Duration;

/// The presentation time of frame `index` at `fps`.
pub fn frame_time(index: u64, fps: u32) -> Duration {
    let fps = u64::from(fps.max(1));
    Duration::from_nanos(index.saturating_mul(1_000_000_000) / fps)
}

/// What to do with the next queued frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Sleep this long before looking again.
    Wait(Duration),
    /// Present it now.
    Show,
    /// It is too late to present; discard it.
    Drop,
}

/// Decides against a clock reading and the frame's presentation time.
///
/// A frame is shown within half an interval of its timestamp, dropped once it
/// is more than one and a half intervals late, and otherwise waited for.
pub fn decide(now: Duration, presentation: Duration, interval: Duration) -> Decision {
    let half = interval / 2;
    let early = presentation.saturating_sub(now);
    if early > half {
        return Decision::Wait(early - half);
    }
    let late = now.saturating_sub(presentation);
    if late > interval.saturating_add(half) {
        return Decision::Drop;
    }
    Decision::Show
}

#[cfg(test)]
mod tests {
    use super::*;

    fn millis(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    #[test]
    fn frame_times_are_integer_nanoseconds() {
        assert_eq!(frame_time(0, 30), Duration::ZERO);
        assert_eq!(frame_time(30, 30), Duration::from_secs(1));
        assert_eq!(frame_time(1, 30), Duration::from_nanos(33_333_333));
        assert_eq!(frame_time(1, 0), Duration::from_secs(1));
    }

    #[test]
    fn a_future_frame_is_waited_for() {
        assert_eq!(decide(millis(0), millis(100), millis(40)), Decision::Wait(millis(80)));
    }

    #[test]
    fn a_frame_within_half_an_interval_is_shown() {
        assert_eq!(decide(millis(0), millis(20), millis(40)), Decision::Show);
        assert_eq!(decide(millis(0), millis(40), millis(40)), Decision::Wait(millis(20)));
    }

    #[test]
    fn a_very_late_frame_is_dropped() {
        assert_eq!(decide(millis(100), millis(0), millis(40)), Decision::Drop);
    }

    #[test]
    fn the_boundaries_are_half_and_one_and_a_half_intervals() {
        assert_eq!(decide(millis(0), millis(21), millis(40)), Decision::Wait(millis(1)));
        assert_eq!(decide(millis(60), millis(0), millis(40)), Decision::Show);
        assert_eq!(decide(millis(61), millis(0), millis(40)), Decision::Drop);
    }

    /// Five minutes of 10 fps video through a terminal that needs 120 ms per
    /// frame. The policy must shed frames rather than let lateness accumulate:
    /// every shown frame is within one and a half intervals of the clock.
    ///
    /// A repeated frame is not a correction here: the last picture is still on
    /// screen, so not sending it again is indistinguishable and cheaper.
    #[test]
    fn a_slow_terminal_drops_frames_instead_of_drifting() {
        let interval = Duration::from_millis(100);
        let render = Duration::from_millis(120);
        let frames = 3_000u64;
        let tolerance = interval.saturating_mul(3) / 2;

        let mut clock = Duration::ZERO;
        let mut shown = 0u64;
        let mut dropped = 0u64;

        for index in 0..frames {
            let due = Duration::from_millis(index * 100);
            // The scheduler waits out a frame that is not due yet.
            if due > clock {
                clock = due;
            }
            match decide(clock, due, interval) {
                Decision::Show => {
                    assert!(clock.saturating_sub(due) <= tolerance);
                    shown += 1;
                    clock = clock.saturating_add(render);
                }
                Decision::Drop => dropped += 1,
                Decision::Wait(_) => unreachable!("the clock was advanced to the frame"),
            }
        }

        assert!(dropped > 0, "a slow terminal must drop something");
        assert_eq!(shown + dropped, frames);
        // Without dropping, five minutes of frames would fall 40 s behind.
        let media_end = Duration::from_millis((frames - 1) * 100);
        assert!(clock >= media_end, "the scheduler ended {clock:?} early");
    }
}
