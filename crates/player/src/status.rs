//! The one-line status row.

use std::time::Duration;

use frame::Size;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// The already-sanitised title, `demo` or the file's name.
    pub label: String,
    pub elapsed: Duration,
    /// The container's duration, when it has one.
    pub duration: Option<Duration>,
    pub fps: u32,
    pub paused: bool,
    pub muted: bool,
    /// The device gain percentage; named only when below 100 and not muted.
    pub volume: u8,
    pub protocol: &'static str,
    pub compression: &'static str,
    /// The audio visualisation, when the file has no video stream.
    pub visual: Option<&'static str>,
    pub size: Size,
}

impl Status {
    /// `> label mm:ss.t[/mm:ss.t][ paused][ muted][ vol:NN%][ viz:MODE]  fps
    /// protocol  compression  WxH`.
    pub fn line(&self) -> String {
        let total = match self.duration {
            Some(duration) => format!("/{}", clock(duration)),
            None => String::new(),
        };
        let state = if self.paused { " paused" } else { "" };
        let mute = if self.muted { " muted" } else { "" };
        let volume = if !self.muted && self.volume < 100 {
            format!(" vol:{}%", self.volume)
        } else {
            String::new()
        };
        let visual = self.visual.map(|mode| format!("  viz:{mode}")).unwrap_or_default();

        format!(
            "> {} {}{}{}{}{}{}  {} fps  {}  {}  {}x{}",
            self.label,
            clock(self.elapsed),
            total,
            state,
            mute,
            volume,
            visual,
            self.fps,
            self.protocol,
            self.compression,
            self.size.width,
            self.size.height
        )
    }
}

/// Replaces control characters so untrusted file names cannot reach the
/// terminal as escape data.
pub fn sanitise(text: &str) -> String {
    text.chars()
        .map(|character| if character.is_control() { '?' } else { character })
        .collect()
}

fn clock(value: Duration) -> String {
    let total = value.as_secs();
    let minutes = total / 60;
    let seconds = total % 60;
    let tenths = value.subsec_millis() / 100;
    format!("{minutes:02}:{seconds:02}.{tenths}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(elapsed: Duration) -> Status {
        Status {
            label: "demo".to_owned(),
            elapsed,
            duration: None,
            fps: 30,
            paused: false,
            muted: false,
            volume: 100,
            protocol: "kitty",
            compression: "zlib",
            visual: None,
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
    fn a_muted_status_says_so() {
        let mut value = status(Duration::from_secs(1));
        value.muted = true;
        assert!(value.line().contains(" muted "), "{}", value.line());
    }

    #[test]
    fn a_volume_below_full_is_named() {
        let mut value = status(Duration::from_secs(1));
        value.volume = 40;
        assert!(value.line().contains(" vol:40%"), "{}", value.line());
    }

    #[test]
    fn a_muted_status_hides_the_volume() {
        let mut value = status(Duration::from_secs(1));
        value.volume = 40;
        value.muted = true;
        assert!(!value.line().contains("vol:"), "{}", value.line());
        assert!(value.line().contains(" muted "), "{}", value.line());
    }

    #[test]
    fn the_clock_rolls_minutes_and_tenths() {
        let line = status(Duration::from_millis(125_400)).line();
        assert!(line.contains("02:05.4"), "{line}");
    }

    #[test]
    fn a_duration_is_shown_after_the_position() {
        let mut value = status(Duration::from_secs(5));
        value.duration = Some(Duration::from_secs(90));
        assert!(value.line().contains("00:05.0/01:30.0"), "{}", value.line());
    }

    #[test]
    fn a_paused_clock_says_so() {
        let mut value = status(Duration::from_secs(1));
        value.paused = true;
        assert!(value.line().contains(" paused "), "{}", value.line());
    }

    #[test]
    fn the_line_names_the_renderer_and_size() {
        let line = status(Duration::from_secs(1)).line();
        assert!(line.contains("kitty"));
        assert!(line.contains("zlib"));
        assert!(line.contains("800x450"));
    }

    #[test]
    fn an_audio_file_names_its_visualisation() {
        let mut value = status(Duration::from_secs(1));
        value.visual = Some("scope");
        assert!(value.line().contains("viz:scope"), "{}", value.line());
    }

    #[test]
    fn control_characters_are_replaced() {
        assert_eq!(sanitise("a\u{1b}[31mb"), "a?[31mb");
        assert_eq!(sanitise("caf\u{e9}"), "caf\u{e9}");
        assert_eq!(sanitise("\u{9b}2J"), "?2J");
    }
}
