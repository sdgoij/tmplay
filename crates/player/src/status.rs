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
    /// An urgent transport miss is holding the picture.
    pub buffering: bool,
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
        let state = match (self.paused, self.buffering) {
            (true, true) => " paused buffering",
            (false, true) => " buffering",
            (true, false) => " paused",
            (false, false) => "",
        };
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

/// The `mm:ss.t` form the status row and the window's OSD share.
pub fn clock(value: Duration) -> String {
    let total = value.as_secs();
    let minutes = total / 60;
    let seconds = total % 60;
    let tenths = value.subsec_millis() / 100;
    format!("{minutes:02}:{seconds:02}.{tenths}")
}

/// `position` as per-mille of `duration`, clamped to 1000, or `None` when the
/// duration is unknown or zero.
///
/// The OSD sizes its bar from these thousandths, so the arithmetic stays in
/// integers: the one float in the drawing is the cast at `px(...)`.
pub fn progress_permille(position: Duration, duration: Option<Duration>) -> Option<u16> {
    let duration = duration?;
    if duration.is_zero() {
        return None;
    }
    let permille = position.as_nanos().saturating_mul(1000) / duration.as_nanos();
    Some(u16::try_from(permille.min(1000)).unwrap_or(1000))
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
            buffering: false,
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
    fn a_buffering_clock_says_so() {
        let mut value = status(Duration::from_secs(1));
        value.buffering = true;
        assert!(value.line().contains(" buffering "), "{}", value.line());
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

    #[test]
    fn the_clock_is_public_and_formats_tenths() {
        assert_eq!(clock(Duration::from_millis(125_400)), "02:05.4");
    }

    #[test]
    fn progress_starts_at_zero() {
        assert_eq!(
            progress_permille(Duration::ZERO, Some(Duration::from_secs(10))),
            Some(0)
        );
    }

    #[test]
    fn progress_at_half_is_five_hundred() {
        assert_eq!(
            progress_permille(Duration::from_secs(5), Some(Duration::from_secs(10))),
            Some(500)
        );
    }

    #[test]
    fn progress_past_the_end_is_clamped() {
        assert_eq!(
            progress_permille(Duration::from_secs(20), Some(Duration::from_secs(10))),
            Some(1000)
        );
    }

    #[test]
    fn progress_without_a_duration_is_unknown() {
        assert_eq!(progress_permille(Duration::from_secs(5), None), None);
    }

    #[test]
    fn progress_with_a_zero_duration_is_unknown() {
        assert_eq!(progress_permille(Duration::from_secs(5), Some(Duration::ZERO)), None);
    }
}
