//! The capability conversation: send the queries, collect the replies with a
//! bounded wait, and fold them into [`Capabilities`].

use std::fmt;
use std::io::{self, Write};
use std::time::{Duration, Instant};

use kitty::{EncodeError, Encoder, ImageId};

use crate::capabilities::{
    Capabilities, FEATURE_COMPOSE_ID, FEATURE_CONTROL_ID, FEATURE_FRAMES_ID, FEATURE_PNG_ID, FEATURE_TRANSMIT_ID,
};
use crate::reply::{Reply, ReplyParser};
use crate::size::TerminalSize;

/// The default wait for the terminal's replies. Long enough for a busy
/// multiplexer, short enough that startup does not feel stalled.
pub const MAX_PROBE_TIMEOUT: Duration = Duration::from_millis(250);

/// The bytes to write: the kitty support query, five feature queries, the
/// XTSMGRAPHICS query, the three size queries and primary device attributes.
///
/// The device-attributes request is last on purpose. Its reply is the full
/// stop: if the graphics reply never arrives, a device-attributes reply is what
/// distinguishes "no protocol" from "still waiting".
///
/// `CSI ? 1 ; 1 ; 0 S` asks for the sixel colour register count. A client that
/// renders sixel answers it (xterm, the xterm.js image addon); Windows'
/// ConPTY answers DA1 with `?61;4c` whether or not the client has an image
/// renderer, so the DA1 claim alone is not enough to confirm sixel when the
/// DA1 is that fallback reply.
///
/// When `tmux` is true the graphics queries are wrapped for tmux's passthrough;
/// the size queries and `CSI c` go through tmux normally (ADR 007).
pub fn probe_sequence(tmux: bool) -> Result<Vec<u8>, EncodeError> {
    let mut out = Vec::with_capacity(256);
    push_apc(&mut out, Encoder::support_query(), tmux);

    for (id, action, keys) in [
        (FEATURE_TRANSMIT_ID, 'T', "U=1,C=1"),
        (FEATURE_FRAMES_ID, 'f', ""),
        (FEATURE_CONTROL_ID, 'a', ""),
        (FEATURE_COMPOSE_ID, 'c', ""),
        (FEATURE_PNG_ID, 'T', "f=100"),
    ] {
        push_apc(&mut out, &Encoder::feature_query(ImageId::new(id)?, action, keys), tmux);
    }

    out.extend_from_slice(b"\x1b[?1;1;0S\x1b[14t\x1b[16t\x1b[18t\x1b[c");
    Ok(out)
}

/// Appends one APC, wrapped when the caller is inside tmux.
fn push_apc(out: &mut Vec<u8>, apc: &[u8], tmux: bool) {
    if tmux {
        out.extend_from_slice(&kitty::passthrough(apc));
    } else {
        out.extend_from_slice(apc);
    }
}

/// A completed probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeResult {
    pub capabilities: Capabilities,
    pub replies: Vec<Reply>,
    /// Bytes that arrived during the probe but were not replies, such as a key
    /// the user pressed. Hand them to the input parser; do not discard them.
    pub input: Vec<u8>,
}

impl ProbeResult {
    /// The multi-line diagnostic printed by `tmplay --probe` and the `probe`
    /// binary.
    pub fn summary(&self) -> String {
        use std::fmt::Write as _;

        let capabilities = &self.capabilities;
        let features = &capabilities.features;
        let mut out = String::new();

        // Writing to a String cannot fail.
        let _ = writeln!(out, "protocol: {}", capabilities.protocol);
        let _ = writeln!(
            out,
            "features: transmit={} placeholders={} no-cursor-move={} png={} animation={}/{}/{}",
            features.transmit_and_display,
            features.placeholders,
            features.no_cursor_move,
            features.png_frames,
            features.animation_frames,
            features.animation_control,
            features.animation_compose,
        );
        let _ = writeln!(
            out,
            "size: {}x{} cells",
            capabilities.size.columns, capabilities.size.rows
        );
        if let Some(pixels) = capabilities.size.pixels {
            let _ = writeln!(out, "pixels: {}x{}", pixels.width, pixels.height);
        }
        if let Some(cell) = capabilities.cell_metrics() {
            let _ = writeln!(out, "cell: {}x{} px", cell.width, cell.height);
        }
        let _ = writeln!(out, "size source: {:?}", capabilities.size_source);
        if !self.input.is_empty() {
            let _ = writeln!(out, "pending input: {} bytes", self.input.len());
        }

        out
    }
}

/// A probe can fail to encode its own query or to write it.
#[derive(Debug)]
pub enum ProbeError {
    Encode(EncodeError),
    Io(io::Error),
}

impl fmt::Display for ProbeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Encode(error) => write!(formatter, "probe encoding failed: {error}"),
            Self::Io(error) => write!(formatter, "probe write failed: {error}"),
        }
    }
}

impl std::error::Error for ProbeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Encode(error) => Some(error),
            Self::Io(error) => Some(error),
        }
    }
}

impl From<EncodeError> for ProbeError {
    fn from(error: EncodeError) -> Self {
        Self::Encode(error)
    }
}

impl From<io::Error> for ProbeError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Writes the probe and reads replies until primary device attributes or the
/// timeout.
///
/// `read` is a closure rather than an [`InputReader`](crate::input::InputReader)
/// so the probe can be tested without a tty. The caller passes
/// `|timeout| reader.recv_timeout(timeout)` in production.
pub fn probe<W, R>(
    writer: &mut W,
    mut read: R,
    fallback: TerminalSize,
    timeout: Duration,
    tmux: bool,
) -> Result<ProbeResult, ProbeError>
where
    W: Write,
    R: FnMut(Duration) -> Option<Vec<u8>>,
{
    writer.write_all(&probe_sequence(tmux)?)?;
    writer.flush()?;

    let start = Instant::now();
    let mut parser = ReplyParser::new();
    let mut replies = Vec::new();

    loop {
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            break;
        }
        let Some(bytes) = read(remaining) else {
            break;
        };

        let parsed = parser.feed(&bytes);
        let device_attributes = parsed.iter().any(|reply| matches!(reply, Reply::DeviceAttributes(_)));
        replies.extend(parsed);
        if device_attributes {
            break;
        }
    }

    parser.flush_incomplete();
    let input = parser.take_input();
    let capabilities = Capabilities::from_replies(&replies, fallback);

    Ok(ProbeResult {
        capabilities,
        replies,
        input,
    })
}

// A test may `expect` with a message; production code may not.
#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use std::collections::VecDeque;

    use super::*;
    use crate::capabilities::{Features, Protocol, SizeSource};

    fn sequence_text() -> String {
        String::from_utf8(probe_sequence(false).expect("a probe sequence")).expect("ASCII")
    }

    #[test]
    fn the_probe_sequence_is_the_documented_conversation() {
        let sequence = sequence_text();

        assert!(sequence.starts_with("\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\"));
        assert!(sequence.contains("\x1b_Ga=q,i=32,e=T,U=1,C=1\x1b\\"));
        assert!(sequence.contains("\x1b_Ga=q,i=33,e=f\x1b\\"));
        assert!(sequence.contains("\x1b_Ga=q,i=34,e=a\x1b\\"));
        assert!(sequence.contains("\x1b_Ga=q,i=35,e=c\x1b\\"));
        assert!(sequence.contains("\x1b_Ga=q,i=36,e=T,f=100\x1b\\"));
        assert!(sequence.ends_with("\x1b[?1;1;0S\x1b[14t\x1b[16t\x1b[18t\x1b[c"));
    }

    #[test]
    fn a_tmux_probe_wraps_the_graphics_queries_but_not_the_size_queries() {
        let text = String::from_utf8(probe_sequence(true).expect("a sequence")).expect("ASCII");

        assert!(text.starts_with("\x1bPtmux;\x1b\x1b_Gi=31,"));
        assert!(text.contains("\x1bPtmux;\x1b\x1b_Ga=q,i=32,"));
        assert!(text.ends_with("\x1b[14t\x1b[16t\x1b[18t\x1b[c"));
        assert_eq!(text.matches("\x1bPtmux;").count(), 6);
    }

    #[test]
    fn a_terminal_that_answers_every_query_is_kitty_capable() {
        let replies = VecDeque::from(vec![
            b"\x1b_Gi=31;OK\x1b\\".to_vec(),
            b"\x1b_Gi=32,e=T,U=1,C=1;OK\x1b\\".to_vec(),
            b"\x1b_Gi=36,e=T,f=100;OK\x1b\\".to_vec(),
            b"\x1b[8;24;80t".to_vec(),
            b"\x1b[4;480;800t".to_vec(),
            b"\x1b[?62;c".to_vec(),
        ]);
        let mut queue = replies;
        let mut writer = Vec::new();

        let result = probe(
            &mut writer,
            |_| queue.pop_front(),
            TerminalSize::cells(80, 24),
            Duration::from_millis(10),
            false,
        )
        .expect("a probe");

        assert_eq!(writer, probe_sequence(false).expect("a sequence"));
        assert_eq!(result.capabilities.protocol, Protocol::Kitty);
        assert_eq!(
            result.capabilities.features,
            Features {
                transmit_and_display: true,
                placeholders: true,
                no_cursor_move: true,
                png_frames: true,
                ..Features::default()
            }
        );
        assert_eq!(result.capabilities.size.columns, 80);
        assert_eq!(result.capabilities.size.rows, 24);
        assert_eq!(result.capabilities.size.pixels, Some(frame::Size::new(800, 480)));
        assert_eq!(result.capabilities.size_source, SizeSource::CsiTextArea);
    }

    #[test]
    fn device_attributes_without_a_graphics_reply_means_no_protocol() {
        let mut queue = VecDeque::from([b"\x1b[?62;c".to_vec()]);
        let mut writer = Vec::new();

        let result = probe(
            &mut writer,
            |_| queue.pop_front(),
            TerminalSize::cells(80, 24),
            Duration::from_millis(10),
            false,
        )
        .expect("a probe");

        assert_eq!(result.capabilities.protocol, Protocol::None);
    }

    #[test]
    fn a_timeout_is_not_consent() {
        let mut writer = Vec::new();
        let result = probe(
            &mut writer,
            |_| None,
            TerminalSize::cells(80, 24),
            Duration::from_millis(1),
            false,
        )
        .expect("a probe");

        assert_eq!(result.capabilities.protocol, Protocol::None);
        assert!(result.replies.is_empty());
        assert!(result.input.is_empty());
    }

    #[test]
    fn the_summary_names_the_protocol_size_and_input() {
        let result = ProbeResult {
            capabilities: Capabilities {
                protocol: Protocol::Kitty,
                ..Capabilities::default()
            },
            replies: Vec::new(),
            input: b"q".to_vec(),
        };

        let summary = result.summary();
        assert!(summary.contains("protocol: kitty"));
        assert!(summary.contains("size: 0x0 cells"));
        assert!(summary.contains("pending input: 1 bytes"));
    }

    #[test]
    fn a_key_pressed_during_the_probe_is_preserved_as_input() {
        let mut queue = VecDeque::from([b"q\x1b_Gi=31;OK\x1b\\".to_vec()]);
        let mut writer = Vec::new();

        let result = probe(
            &mut writer,
            |_| queue.pop_front(),
            TerminalSize::cells(80, 24),
            Duration::from_millis(10),
            false,
        )
        .expect("a probe");

        assert_eq!(result.capabilities.protocol, Protocol::Kitty);
        assert_eq!(result.input, b"q");
    }
}
