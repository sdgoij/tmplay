//! The "stats for nerds" overlay text, shared by the terminal and the window.
//!
//! A surface fills a [`Report`] from what it knows about the item and its
//! output, then either draws `lines()` over the terminal's video area or lays
//! the same fields out as a panel. Everything here is integer arithmetic and
//! strings, so the format is tested without a terminal, a window or a decoder.

use std::time::Duration;

use frame::Size;

use crate::status::{clock, sanitise};

/// The stream properties of the video track, in the units the overlay prints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Video {
    pub codec: String,
    pub width: u32,
    pub height: u32,
    pub bit_depth: u8,
    /// Numerator and denominator of the frame rate, kept fractional.
    pub frame_rate: Option<(u32, u32)>,
    /// The transfer name, such as `PQ` or `HLG`.
    pub hdr: Option<&'static str>,
    /// Clockwise display rotation in degrees, when the container asks for one.
    pub rotation: Option<u16>,
}

/// The stream properties of the audio track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Audio {
    pub codec: String,
    pub rate: u32,
    pub channels: u16,
}

/// Transport telemetry shown only for a non-local source. This is a plain
/// report value, so `player` does not depend on the `io` crate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transport {
    pub cache_bytes: u64,
    pub cached_pages: usize,
    pub cache_budget_pages: usize,
    pub cache_budget_bytes: u64,
    pub hits: u64,
    pub misses: u64,
    pub bytes_read: u64,
    pub bytes_in_flight: u64,
    pub rebuffering: bool,
}

/// Everything the overlay shows about the current playback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub title: String,
    /// One-based queue position and the queue length, when the queue has more
    /// than one item.
    pub queue: Option<(usize, usize)>,
    pub elapsed: Duration,
    pub duration: Option<Duration>,
    pub paused: bool,
    /// An urgent transport miss is holding the picture.
    pub buffering: bool,
    /// Cache and transport counters for HTTP/HTTPS sources.
    pub transport: Option<Transport>,
    pub muted: bool,
    pub volume: u8,
    pub video: Option<Video>,
    pub audio: Option<Audio>,
    /// The audio-only visualisation mode, when the item has no video stream.
    pub visual: Option<&'static str>,
    /// Audio queued ahead of the device, when the item has an audio track.
    pub buffered: Option<Duration>,
    /// The decoded picture rectangle.
    pub target: Size,
    pub frames: u64,
    pub drops: u64,
    pub backend: String,
    /// Surface-specific rows appended before the engine line: the output
    /// protocol and terminal size for a terminal, the window layout for a
    /// window, or renderer counters.
    pub extra: Vec<(&'static str, String)>,
}

impl Report {
    /// The heading above the fields.
    pub fn heading(&self) -> String {
        format!("stats for nerds  tmplay {}", env!("CARGO_PKG_VERSION"))
    }

    /// The key/value rows, in display order.
    pub fn fields(&self) -> Vec<(&'static str, String)> {
        let queue = match self.queue {
            Some((index, total)) if total > 1 => format!("  {index}/{total}"),
            _ => String::new(),
        };
        let duration = self
            .duration
            .map_or_else(String::new, |duration| format!(" / {}", clock(duration)));
        let mut state = String::from(if self.paused { "paused" } else { "playing" });
        if self.buffering {
            state.push_str("  buffering");
        }
        state.push_str(&format!("  vol:{}%", self.volume));
        if self.muted {
            state.push_str("  muted");
        }
        let video = self.video.as_ref().map_or_else(|| "none".to_owned(), describe_video);
        let audio = self.audio.as_ref().map_or_else(|| "none".to_owned(), describe_audio);
        let target = format!(
            "{}x{}  frames={}  drops={}",
            self.target.width, self.target.height, self.frames, self.drops
        );

        let mut fields: Vec<(&'static str, String)> = vec![
            ("item", format!("{}{}", sanitise(&self.title), queue)),
            ("time", format!("{}{}", clock(self.elapsed), duration)),
            ("state", state),
            ("video", video),
            ("audio", audio),
        ];
        if let Some(visual) = self.visual {
            fields.push(("visual", visual.to_owned()));
        }
        if let Some(buffered) = self.buffered {
            fields.push(("buffer", format!("{} ms", buffered.as_millis())));
        }
        if let Some(transport) = &self.transport {
            fields.push((
                "cache",
                format!(
                    "{} bytes  {}/{} pages  budget={} bytes",
                    transport.cache_bytes,
                    transport.cached_pages,
                    transport.cache_budget_pages,
                    transport.cache_budget_bytes
                ),
            ));
            let buffering = if transport.rebuffering { "  buffering" } else { "" };
            fields.push((
                "io",
                format!(
                    "hits={}  misses={}  read={} bytes  in_flight={} bytes{buffering}",
                    transport.hits, transport.misses, transport.bytes_read, transport.bytes_in_flight
                ),
            ));
        }
        fields.push(("target", target));
        for (key, value) in &self.extra {
            fields.push((key, value.clone()));
        }
        fields.push(("engine", self.backend.clone()));
        fields
    }

    /// The heading and the fields as text lines, for the terminal overlay.
    pub fn lines(&self) -> Vec<String> {
        let mut lines = vec![self.heading()];
        lines.extend(
            self.fields()
                .into_iter()
                .map(|(key, value)| format!("{key:<10}{value}")),
        );
        lines
    }
}

fn describe_video(video: &Video) -> String {
    let mut parts = vec![
        video.codec.clone(),
        format!("{}x{}", video.width, video.height),
        format!("{}-bit", video.bit_depth),
    ];
    if let Some(hdr) = video.hdr {
        parts.push(hdr.to_owned());
    }
    if let Some((numerator, denominator)) = video.frame_rate {
        if denominator <= 1 {
            parts.push(format!("{numerator} fps"));
        } else {
            parts.push(format!("{numerator}/{denominator} fps"));
        }
    }
    if let Some(rotation) = video.rotation
        && rotation != 0
    {
        parts.push(format!("rot:{rotation}"));
    }
    parts.join(" ")
}

fn describe_audio(audio: &Audio) -> String {
    format!("{} {} Hz {} ch", audio.codec, audio.rate, audio.channels)
}

#[cfg(test)]
// A test may `expect` with a message; production code may not.
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    fn report() -> Report {
        Report {
            title: "clip.mp4".to_owned(),
            queue: None,
            elapsed: Duration::from_millis(12_400),
            duration: Some(Duration::from_secs(90)),
            paused: false,
            buffering: false,
            transport: None,
            muted: false,
            volume: 100,
            video: Some(Video {
                codec: "hevc".to_owned(),
                width: 1920,
                height: 1040,
                bit_depth: 10,
                frame_rate: Some((24_000, 1_001)),
                hdr: Some("PQ"),
                rotation: None,
            }),
            audio: Some(Audio {
                codec: "aac".to_owned(),
                rate: 48_000,
                channels: 6,
            }),
            visual: None,
            buffered: Some(Duration::from_millis(143)),
            target: Size::new(800, 450),
            frames: 300,
            drops: 12,
            backend: "pure-rust (no FFmpeg)".to_owned(),
            extra: vec![("output", "kitty  png  120x40 cells".to_owned())],
        }
    }

    fn field(report: &Report, key: &str) -> String {
        report
            .fields()
            .into_iter()
            .find(|(name, _)| *name == key)
            .map(|(_, value)| value)
            .unwrap_or_else(|| panic!("no {key} field"))
    }

    #[test]
    fn the_heading_names_the_feature_and_version() {
        assert!(report().heading().starts_with("stats for nerds  tmplay "));
    }

    #[test]
    fn the_lines_align_keys_and_show_the_stream_details() {
        let lines = report().lines();
        assert_eq!(lines[0], report().heading());
        assert_eq!(lines[1], "item      clip.mp4");
        assert_eq!(lines[2], "time      00:12.4 / 01:30.0");
        assert_eq!(lines[3], "state     playing  vol:100%");
        assert_eq!(lines[4], "video     hevc 1920x1040 10-bit PQ 24000/1001 fps");
        assert_eq!(lines[5], "audio     aac 48000 Hz 6 ch");
        assert_eq!(lines[6], "buffer    143 ms");
        assert_eq!(lines[7], "target    800x450  frames=300  drops=12");
        assert_eq!(lines[8], "output    kitty  png  120x40 cells");
        assert_eq!(lines[9], "engine    pure-rust (no FFmpeg)");
    }

    #[test]
    fn an_audio_only_item_names_its_visualisation_and_missing_video() {
        let mut report = report();
        report.video = None;
        report.visual = Some("spectrum");
        assert_eq!(field(&report, "video"), "none");
        assert_eq!(field(&report, "visual"), "spectrum");
        assert_eq!(field(&report, "audio"), "aac 48000 Hz 6 ch");
    }

    #[test]
    fn a_whole_frame_rate_is_printed_without_a_denominator() {
        let mut report = report();
        report.video.as_mut().expect("a video stream").frame_rate = Some((30, 1));
        assert_eq!(field(&report, "video"), "hevc 1920x1040 10-bit PQ 30 fps");
    }

    #[test]
    fn hdr_and_rotation_are_omitted_when_absent() {
        let mut report = report();
        let video = report.video.as_mut().expect("a video stream");
        video.hdr = None;
        assert_eq!(field(&report, "video"), "hevc 1920x1040 10-bit 24000/1001 fps");

        report.video.as_mut().expect("a video stream").rotation = Some(90);
        assert_eq!(field(&report, "video"), "hevc 1920x1040 10-bit 24000/1001 fps rot:90");
    }

    #[test]
    fn paused_and_muted_are_named_in_the_state() {
        let mut report = report();
        report.paused = true;
        report.muted = true;
        report.volume = 40;
        assert_eq!(field(&report, "state"), "paused  vol:40%  muted");
    }

    #[test]
    fn buffering_is_named_in_the_state() {
        let mut report = report();
        report.buffering = true;
        assert!(field(&report, "state").contains("buffering"));
    }

    #[test]
    fn transport_rows_show_cache_counters_and_a_buffering_marker() {
        let mut report = report();
        report.transport = Some(Transport {
            cache_bytes: 256 * 1024,
            cached_pages: 1,
            cache_budget_pages: 2,
            cache_budget_bytes: 2 * 256 * 1024,
            hits: 3,
            misses: 4,
            bytes_read: 512 * 1024,
            bytes_in_flight: 256 * 1024,
            rebuffering: true,
        });
        assert_eq!(field(&report, "cache"), "262144 bytes  1/2 pages  budget=524288 bytes");
        assert_eq!(
            field(&report, "io"),
            "hits=3  misses=4  read=524288 bytes  in_flight=262144 bytes  buffering"
        );
    }

    #[test]
    fn a_queue_position_is_appended_when_the_queue_has_more_than_one_item() {
        let mut report = report();
        report.queue = Some((2, 3));
        assert_eq!(field(&report, "item"), "clip.mp4  2/3");
        report.queue = Some((1, 1));
        assert_eq!(field(&report, "item"), "clip.mp4");
    }

    #[test]
    fn control_characters_in_the_title_are_replaced() {
        let mut report = report();
        report.title = "a\u{1b}[31mb.mp4".to_owned();
        assert_eq!(field(&report, "item"), "a?[31mb.mp4");
    }

    #[test]
    fn an_item_without_audio_shows_no_buffer_line() {
        let mut report = report();
        report.audio = None;
        report.buffered = None;
        assert_eq!(field(&report, "audio"), "none");
        assert!(report.fields().iter().all(|(key, _)| *key != "buffer"));
    }
}
