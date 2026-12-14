//! Frame rates as an integer ratio and the timestamp arithmetic built on them.

use std::time::Duration;

/// A frame rate as `numerator / denominator`, never zero.
///
/// The ratio is kept, not a rounded `fps`: 30000/1001 must not be mistaken for
/// 30 when a frame's presentation time is computed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameRate {
    numerator: u32,
    denominator: u32,
}

impl FrameRate {
    /// What a scheduler assumes when a container reports no usable rate.
    pub const FALLBACK: Self = Self {
        numerator: 30,
        denominator: 1,
    };

    pub fn new(numerator: u32, denominator: u32) -> Option<Self> {
        if numerator == 0 || denominator == 0 {
            None
        } else {
            Some(Self { numerator, denominator })
        }
    }

    /// Builds a rate from two positive parts, reducing the ratio.
    pub(crate) fn from_parts(numerator: i64, denominator: i64) -> Option<Self> {
        if numerator <= 0 || denominator <= 0 {
            return None;
        }
        let mut a = u64::try_from(numerator).ok()?;
        let mut b = u64::try_from(denominator).ok()?;
        while b != 0 {
            let remainder = a % b;
            a = b;
            b = remainder;
        }
        let numerator = u32::try_from(u64::try_from(numerator).ok()? / a).ok()?;
        let denominator = u32::try_from(u64::try_from(denominator).ok()? / a).ok()?;
        Self::new(numerator, denominator)
    }

    pub const fn numerator(self) -> u32 {
        self.numerator
    }

    pub const fn denominator(self) -> u32 {
        self.denominator
    }

    /// The duration of one frame.
    pub fn interval(self) -> Duration {
        let nanos = 1_000_000_000u64.saturating_mul(u64::from(self.denominator)) / u64::from(self.numerator);
        Duration::from_nanos(nanos)
    }

    /// The presentation time of frame `index`, counted from zero.
    pub fn frame_nanos(self, index: u64) -> u64 {
        let nanos = u128::from(index) * 1_000_000_000 * u128::from(self.denominator) / u128::from(self.numerator);
        u64::try_from(nanos).unwrap_or(u64::MAX)
    }

    /// The rate rounded to whole frames per second, for a status line.
    pub fn fps(self) -> u32 {
        let rounded = (u64::from(self.numerator) + u64::from(self.denominator) / 2) / u64::from(self.denominator);
        u32::try_from(rounded).unwrap_or(u32::MAX)
    }
}

/// Rescales a stream timestamp into nanoseconds without a float.
///
/// A negative timestamp (a frame before the stream's start) has no meaningful
/// presentation time and returns `None`, so the caller can use its index
/// fallback instead.
pub(crate) fn rescale_nanos(pts: i64, numerator: i64, denominator: i64) -> Option<u64> {
    if numerator <= 0 || denominator <= 0 {
        return None;
    }
    let nanos = i128::from(pts) * i128::from(numerator) * 1_000_000_000 / i128::from(denominator);
    if nanos < 0 {
        return None;
    }
    Some(u64::try_from(nanos).unwrap_or(u64::MAX))
}

#[cfg(test)]
// A test may `expect` with a message; production code may not.
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    // The expected values are hand computations from the ratio, not this
    // implementation's output.
    #[test]
    fn a_whole_rate_has_a_whole_millisecond_interval() {
        let rate = FrameRate::new(10, 1).expect("a rate");
        assert_eq!(rate.interval(), Duration::from_millis(100));
        assert_eq!(rate.frame_nanos(3), 300_000_000);
        assert_eq!(rate.fps(), 10);
    }

    #[test]
    fn a_1001_rate_keeps_its_fraction() {
        let rate = FrameRate::new(30_000, 1_001).expect("a rate");
        // 1e9 * 1001 / 30000 = 33_366_666.66...
        assert_eq!(rate.interval(), Duration::from_nanos(33_366_666));
        assert_eq!(rate.fps(), 30);
    }

    #[test]
    fn a_zero_part_is_not_a_rate() {
        assert_eq!(FrameRate::new(0, 1), None);
        assert_eq!(FrameRate::new(1, 0), None);
    }

    #[test]
    fn a_reduced_rate_is_the_same_ratio() {
        assert_eq!(FrameRate::from_parts(10_240, 1_024), FrameRate::new(10, 1));
        assert_eq!(FrameRate::from_parts(30_000, 1_001), FrameRate::new(30_000, 1_001));
        assert_eq!(FrameRate::from_parts(0, 10), None);
        assert_eq!(FrameRate::from_parts(-1, 10), None);
    }

    #[test]
    fn a_timebase_rescales_to_nanoseconds() {
        assert_eq!(rescale_nanos(1024, 1, 10_240), Some(100_000_000));
        assert_eq!(rescale_nanos(0, 1, 1000), Some(0));
        assert_eq!(rescale_nanos(1, 1, 1_000_000_000), Some(1));
    }

    #[test]
    fn a_negative_or_degenerate_timebase_has_no_timestamp() {
        assert_eq!(rescale_nanos(-1, 1, 1000), None);
        assert_eq!(rescale_nanos(5, 0, 1), None);
        assert_eq!(rescale_nanos(5, 1, 0), None);
    }
}
