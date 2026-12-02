//! Frame and encoder counters for `--stats` and the benchmark harness.
//!
//! Durations are integers; the printed average is integer division, so no
//! float decides a reported number.

use std::time::Duration;

/// What one renderer has written and spent encoding.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RenderStats {
    /// Bytes handed to the terminal for frames and deletes.
    pub bytes: u64,
    /// Time spent building the frame bytes, not writing them.
    pub encode: Duration,
    /// Time blocked in `write_all`/`flush`: how much the terminal held us up.
    pub write: Duration,
    /// Frames the renderer actually wrote. A coalesced frame is not counted.
    pub frames: u64,
}

/// One playback's totals: the scheduler's counts plus the renderer's.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    /// Frames placed on screen.
    pub frames: u64,
    /// Decoded frames that were not placed: late, or over the `--fps` cap.
    pub drops: u64,
    /// Frame and delete bytes written by the renderer.
    pub bytes: u64,
    /// Frame encoding time.
    pub encode: Duration,
    /// Time spent waiting on the terminal.
    pub write: Duration,
}

impl Stats {
    pub fn with_render(frames: u64, drops: u64, render: RenderStats) -> Self {
        Self {
            frames,
            drops,
            bytes: render.bytes,
            encode: render.encode,
            write: render.write,
        }
    }

    /// One line, with integer milliseconds per frame.
    pub fn line(&self) -> String {
        let millis = u64::try_from(self.encode.as_millis()).unwrap_or(u64::MAX);
        let average = millis.checked_div(self.frames).unwrap_or(0);
        let blocked = u64::try_from(self.write.as_millis()).unwrap_or(u64::MAX);
        format!(
            "stats: frames={} drops={} bytes={} encode={}ms write={}ms avg={}ms",
            self.frames, self.drops, self.bytes, millis, blocked, average
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_counts_frames_drops_bytes_and_milliseconds() {
        let stats = Stats {
            frames: 300,
            drops: 12,
            bytes: 1_234_567,
            encode: Duration::from_millis(1_200),
            write: Duration::from_millis(600),
        };
        assert_eq!(
            stats.line(),
            "stats: frames=300 drops=12 bytes=1234567 encode=1200ms write=600ms avg=4ms"
        );
    }

    #[test]
    fn no_frames_has_no_average() {
        let stats = Stats::default();
        assert_eq!(
            stats.line(),
            "stats: frames=0 drops=0 bytes=0 encode=0ms write=0ms avg=0ms"
        );
    }
}
