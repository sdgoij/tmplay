//! Raw input: one reader thread and a parser for the keys the player binds.
//!
//! The reader must be the only consumer of stdin. Crossterm's event scanner
//! would parse the probe replies as key events and lose the bytes the probe
//! needs, so this crate reads bytes and classifies them itself.

use std::io::{self, Read};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use crate::reply::{csi_end, parse_u32};

/// A key the player understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Escape,
    Enter,
    Tab,
    Backspace,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    Delete,
    Insert,
    CtrlC,
}

/// One decoded input event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputEvent {
    Key(Key),
}

/// A blocking stdin reader on its own thread.
///
/// The thread cannot be cancelled portably; it blocks on stdin until the
/// process exits or stdin closes. One reader per session is the contract.
#[derive(Debug)]
pub struct InputReader {
    receiver: Receiver<Vec<u8>>,
}

impl InputReader {
    pub fn spawn() -> io::Result<Self> {
        let (sender, receiver) = mpsc::channel();
        thread::Builder::new().name("tmplay-input".to_owned()).spawn(move || {
            let mut stdin = io::stdin();
            let mut buffer = [0u8; 1024];
            loop {
                match stdin.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => {
                        if sender.send(buffer[..read].to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        })?;
        Ok(Self { receiver })
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Option<Vec<u8>> {
        self.receiver.recv_timeout(timeout).ok()
    }

    pub fn try_recv(&self) -> Option<Vec<u8>> {
        self.receiver.try_recv().ok()
    }
}

/// Turns raw bytes into [`InputEvent`]s, buffering an incomplete sequence until
/// the rest arrives.
#[derive(Debug, Default)]
pub struct InputParser {
    buffer: Vec<u8>,
}

impl InputParser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, bytes: &[u8]) -> Vec<InputEvent> {
        self.buffer.extend_from_slice(bytes);
        let mut events = Vec::new();

        while let Some(first) = self.buffer.first().copied() {
            if first == 0x1b {
                if self.buffer.len() < 2 {
                    break;
                }
                match self.buffer[1] {
                    b'[' => {
                        let Some(end) = csi_end(&self.buffer) else {
                            break;
                        };
                        if let Some(key) = parse_csi_key(&self.buffer[..=end]) {
                            events.push(InputEvent::Key(key));
                        }
                        self.buffer.drain(..=end);
                    }
                    b'O' => {
                        if self.buffer.len() < 3 {
                            break;
                        }
                        if let Some(key) = parse_ss3(self.buffer[2]) {
                            events.push(InputEvent::Key(key));
                        }
                        self.buffer.drain(..3);
                    }
                    _ => {
                        // An Alt-key chord: report the Escape and let the next
                        // byte be parsed as its own key.
                        events.push(InputEvent::Key(Key::Escape));
                        self.buffer.drain(..1);
                    }
                }
                continue;
            }

            match first {
                0x03 => {
                    events.push(InputEvent::Key(Key::CtrlC));
                    self.buffer.drain(..1);
                }
                0x0d | 0x0a => {
                    events.push(InputEvent::Key(Key::Enter));
                    self.buffer.drain(..1);
                }
                0x09 => {
                    events.push(InputEvent::Key(Key::Tab));
                    self.buffer.drain(..1);
                }
                0x7f | 0x08 => {
                    events.push(InputEvent::Key(Key::Backspace));
                    self.buffer.drain(..1);
                }
                0x00..=0x1f => {
                    self.buffer.drain(..1);
                }
                0x20..=0x7e => {
                    events.push(InputEvent::Key(Key::Char(first as char)));
                    self.buffer.drain(..1);
                }
                _ => {
                    let Some(length) = utf8_length(first) else {
                        events.push(InputEvent::Key(Key::Char('\u{fffd}')));
                        self.buffer.drain(..1);
                        continue;
                    };
                    if self.buffer.len() < length {
                        break;
                    }
                    match std::str::from_utf8(&self.buffer[..length]) {
                        Ok(text) => {
                            let character = text.chars().next().unwrap_or('\u{fffd}');
                            events.push(InputEvent::Key(Key::Char(character)));
                            self.buffer.drain(..length);
                        }
                        Err(_) => {
                            events.push(InputEvent::Key(Key::Char('\u{fffd}')));
                            self.buffer.drain(..1);
                        }
                    }
                }
            }
        }

        events
    }

    /// Decides a partial sequence after the input timeout: a lone Escape is the
    /// Escape key, anything else that cannot be completed is replaced.
    pub fn flush(&mut self) -> Vec<InputEvent> {
        let mut events = Vec::new();
        if self.buffer.first() == Some(&0x1b) {
            events.push(InputEvent::Key(Key::Escape));
        } else if !self.buffer.is_empty() {
            events.push(InputEvent::Key(Key::Char('\u{fffd}')));
        }
        self.buffer.clear();
        events
    }

    pub fn has_pending(&self) -> bool {
        !self.buffer.is_empty()
    }
}

fn parse_csi_key(sequence: &[u8]) -> Option<Key> {
    let final_byte = *sequence.last()?;
    let body = &sequence[2..sequence.len().saturating_sub(1)];

    match final_byte {
        b'A' => Some(Key::Up),
        b'B' => Some(Key::Down),
        b'C' => Some(Key::Right),
        b'D' => Some(Key::Left),
        b'H' => Some(Key::Home),
        b'F' => Some(Key::End),
        b'~' => {
            let first = body.split(|&byte| byte == b';').next()?;
            match parse_u32(first)? {
                1 | 7 => Some(Key::Home),
                2 => Some(Key::Insert),
                3 => Some(Key::Delete),
                4 | 8 => Some(Key::End),
                5 => Some(Key::PageUp),
                6 => Some(Key::PageDown),
                _ => None,
            }
        }
        _ => None,
    }
}

fn parse_ss3(byte: u8) -> Option<Key> {
    match byte {
        b'A' => Some(Key::Up),
        b'B' => Some(Key::Down),
        b'C' => Some(Key::Right),
        b'D' => Some(Key::Left),
        b'H' => Some(Key::Home),
        b'F' => Some(Key::End),
        _ => None,
    }
}

const fn utf8_length(first: u8) -> Option<usize> {
    match first {
        0xc2..=0xdf => Some(2),
        0xe0..=0xef => Some(3),
        0xf0..=0xf4 => Some(4),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn keys(events: Vec<InputEvent>) -> Vec<Key> {
        events
            .into_iter()
            .map(|event| match event {
                InputEvent::Key(key) => key,
            })
            .collect()
    }

    fn decode(bytes: &[u8]) -> Vec<Key> {
        let mut parser = InputParser::new();
        let mut decoded = keys(parser.feed(bytes));
        decoded.extend(keys(parser.flush()));
        decoded
    }

    #[test]
    fn printable_keys_and_controls_are_decoded() {
        assert_eq!(decode(b"q"), vec![Key::Char('q')]);
        assert_eq!(decode(b" "), vec![Key::Char(' ')]);
        assert_eq!(decode(b"\x03"), vec![Key::CtrlC]);
        assert_eq!(decode(b"\r"), vec![Key::Enter]);
        assert_eq!(decode(b"\x09"), vec![Key::Tab]);
        assert_eq!(decode(b"\x7f"), vec![Key::Backspace]);
    }

    #[test]
    fn arrows_are_decoded_with_or_without_modifiers() {
        assert_eq!(decode(b"\x1b[A"), vec![Key::Up]);
        assert_eq!(decode(b"\x1b[B"), vec![Key::Down]);
        assert_eq!(decode(b"\x1b[1;5C"), vec![Key::Right]);
        assert_eq!(decode(b"\x1b[D"), vec![Key::Left]);
        assert_eq!(decode(b"\x1bOA"), vec![Key::Up]);
    }

    #[test]
    fn tilde_keys_are_decoded() {
        assert_eq!(decode(b"\x1b[3~"), vec![Key::Delete]);
        assert_eq!(decode(b"\x1b[5~"), vec![Key::PageUp]);
        assert_eq!(decode(b"\x1b[6~"), vec![Key::PageDown]);
        assert_eq!(decode(b"\x1b[1~"), vec![Key::Home]);
        assert_eq!(decode(b"\x1b[4~"), vec![Key::End]);
    }

    #[test]
    fn a_utf8_character_split_across_reads_is_decoded() {
        let mut parser = InputParser::new();
        assert!(parser.feed(b"\xc3").is_empty());
        assert_eq!(keys(parser.feed(b"\xa9")), vec![Key::Char('é')]);
    }

    #[test]
    fn an_invalid_utf8_byte_becomes_a_replacement() {
        assert_eq!(decode(b"\x80"), vec![Key::Char('\u{fffd}')]);
    }

    #[test]
    fn a_lone_escape_is_decided_at_flush() {
        let mut parser = InputParser::new();
        assert!(parser.feed(b"\x1b").is_empty());
        assert_eq!(keys(parser.flush()), vec![Key::Escape]);
    }

    #[test]
    fn an_unknown_csi_is_consumed_without_an_event() {
        assert!(decode(b"\x1b[Z").is_empty());
    }

    #[test]
    fn a_lone_escape_does_not_swallow_the_next_key() {
        assert_eq!(decode(b"\x1bq"), vec![Key::Escape, Key::Char('q')]);
    }

    proptest! {
        #[test]
        fn arbitrary_bytes_never_panic(
            chunks in proptest::collection::vec(proptest::collection::vec(any::<u8>(), 0..32), 0..8),
        ) {
            let mut parser = InputParser::new();
            for chunk in chunks {
                let _ = parser.feed(&chunk);
            }
            let _ = parser.flush();
        }
    }
}
