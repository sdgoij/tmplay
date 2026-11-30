//! The one-line status row.

use std::time::Duration;

use frame::Size;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Status {
    pub elapsed: Duration,
    pub fps: u32,
    pub protocol: &'static str,
    pub compression: &'static str,
    pub size: Size,
}

impl Status {
    /// `> demo mm:ss.t  fps  protocol  compression  WxH`.
    pub fn line(&self) -> String {
        let total = self.elapsed.as_secs();
        let minutes = total / 60;
        let seconds = total % 60;
        let tenths = self.elapsed.subsec_millis() / 100;

        format!(
            "> demo {minutes:02}:{seconds:02}.{tenths}  {} fps  {}  {}  {}x{}",
            self.fps, self.protocol, self.compression, self.size.width, self.size.height
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(elapsed: Duration) -> Status {
        Status {
            elapsed,
            fps: 30,
            protocol: "kitty",
            compression: "zlib",
            size: Size::new(800, 450),
        }
    }

    #[test]
    fn the_clock_starts_at_zero() {
        assert_eq!(
            status(Duration::ZERO).line(),
            "> demo 00:00.0  30 fps  kitty  zlib  800x450"
        );
    }

    #[test]
    fn the_clock_rolls_minutes_and_tenths() {
        let line = status(Duration::from_millis(125_400)).line();
        assert!(line.contains("02:05.4"), "{line}");
    }

    #[test]
    fn the_line_names_the_renderer_and_size() {
        let line = status(Duration::from_secs(1)).line();
        assert!(line.contains("kitty"));
        assert!(line.contains("zlib"));
        assert!(line.contains("800x450"));
    }
}
