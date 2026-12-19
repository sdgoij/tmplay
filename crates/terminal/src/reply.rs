//! Classifies terminal replies from the same byte stream as the user's input.
//!
//! The kitty graphics reply is an APC (`ESC _ G … ESC \`). The capability and
//! size answers are `CSI` sequences. Anything else is input and is handed back
//! to the caller untouched, because a lone `ESC` and an arrow key share the
//! stream with the replies.

use frame::Size;

/// One complete terminal reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// An APC `ESC _ G … ESC \` reply, from the support or feature query.
    Kitty(KittyReply),
    /// `CSI 4 ; height ; width t`, the text area in pixels.
    TextAreaPixels(Size),
    /// `CSI 6 ; height ; width t`, one cell in pixels.
    CellPixels(Size),
    /// `CSI 8 ; rows ; columns t`, the text area in cells.
    TextAreaCells { columns: u32, rows: u32 },
    /// `CSI ? … c`, primary device attributes: the parameter list. It is the
    /// full stop of a probe: a graphics reply before it means the graphics
    /// protocol is present. Parameter `4` advertises sixel graphics.
    DeviceAttributes(Vec<u32>),
    /// `CSI ? Pi ; Ps ; … S`, an XTSMGRAPHICS answer: the parameters after
    /// `?`. The requested item is first and `Ps` is `0` on success.
    GraphicsAttributes(Vec<u32>),
}

/// A kitty APC reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KittyReply {
    /// `i`: the image id from the request.
    pub id: u32,
    /// `p`: the placement id, when the request carried one.
    pub placement_id: Option<u32>,
    /// The payload after the first `;`: `OK` or an error such as
    /// `ENOENT:...`.
    pub status: String,
    /// The remaining control pairs, for a feature query (`e=T`, `U=1`,
    /// `C=1`, …).
    pub keys: Vec<(char, String)>,
}

/// Accumulates bytes and emits complete replies, leaving everything else as
/// input.
///
/// An incomplete `CSI`/APC/OSC stays buffered until the rest arrives or
/// [`flush_incomplete`](Self::flush_incomplete) turns it into input.
#[derive(Debug, Default)]
pub struct ReplyParser {
    buffer: Vec<u8>,
    input: Vec<u8>,
}

impl ReplyParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends `bytes` and returns every complete reply that became available.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<Reply> {
        self.buffer.extend_from_slice(bytes);
        let mut replies = Vec::new();

        loop {
            match scan(&self.buffer) {
                Scan::Reply { length, reply } => {
                    self.buffer.drain(..length);
                    replies.push(reply);
                }
                Scan::Input(length) => {
                    let input: Vec<u8> = self.buffer.drain(..length).collect();
                    self.input.extend_from_slice(&input);
                }
                Scan::Incomplete => break,
            }
        }

        replies
    }

    /// Removes and returns the bytes classified as input.
    pub fn take_input(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.input)
    }

    /// Treats a partial sequence as input. Call it when the reply window has
    /// expired so a key pressed during the probe is not lost.
    pub fn flush_incomplete(&mut self) {
        self.input.append(&mut self.buffer);
    }

    pub fn has_pending(&self) -> bool {
        !self.buffer.is_empty()
    }
}

enum Scan {
    Reply { length: usize, reply: Reply },
    Input(usize),
    Incomplete,
}

fn scan(buffer: &[u8]) -> Scan {
    let Some(&first) = buffer.first() else {
        return Scan::Incomplete;
    };
    if first != 0x1b {
        return Scan::Input(1);
    }
    let Some(&second) = buffer.get(1) else {
        return Scan::Incomplete;
    };

    match second {
        b'[' => match csi_end(buffer) {
            Some(end) => {
                let length = end + 1;
                match parse_csi(&buffer[..length]) {
                    Some(reply) => Scan::Reply { length, reply },
                    None => Scan::Input(length),
                }
            }
            None => Scan::Incomplete,
        },
        b'_' => match apc_end(buffer) {
            Some(end) => {
                let length = end + 2;
                if buffer.get(2) == Some(&b'G') {
                    match parse_apc(&buffer[..length]) {
                        Some(reply) => Scan::Reply { length, reply },
                        None => Scan::Input(length),
                    }
                } else {
                    Scan::Input(length)
                }
            }
            None => Scan::Incomplete,
        },
        b']' => match osc_end(buffer) {
            Some(length) => Scan::Input(length),
            None => Scan::Incomplete,
        },
        _ => Scan::Input(1),
    }
}

pub(crate) fn csi_end(buffer: &[u8]) -> Option<usize> {
    buffer
        .get(2..)?
        .iter()
        .position(|byte| (0x40..=0x7e).contains(byte))
        .map(|index| index + 2)
}

fn apc_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(2).position(|window| window == b"\x1b\\")
}

fn osc_end(buffer: &[u8]) -> Option<usize> {
    let mut index = 2;
    while index < buffer.len() {
        if buffer[index] == 0x07 {
            return Some(index + 1);
        }
        if buffer[index] == 0x1b && buffer.get(index + 1) == Some(&b'\\') {
            return Some(index + 2);
        }
        index += 1;
    }
    None
}

fn parse_csi(sequence: &[u8]) -> Option<Reply> {
    let final_byte = *sequence.last()?;
    let body = &sequence[2..sequence.len().saturating_sub(1)];
    let (private, parameters) = match body.split_first() {
        Some((b'?', rest)) => (true, rest),
        _ => (false, body),
    };
    let numbers: Vec<u32> = if parameters.is_empty() {
        Vec::new()
    } else {
        parameters
            .split(|&byte| byte == b';')
            .map(parse_u32)
            .collect::<Option<Vec<_>>>()?
    };

    match (final_byte, private) {
        (b't', false) => match numbers.as_slice() {
            [4, height, width] => Some(Reply::TextAreaPixels(Size::new(*width, *height))),
            [6, height, width] => Some(Reply::CellPixels(Size::new(*width, *height))),
            [8, rows, columns] => Some(Reply::TextAreaCells {
                columns: *columns,
                rows: *rows,
            }),
            _ => None,
        },
        (b'c', true) => Some(Reply::DeviceAttributes(numbers)),
        (b'S', true) => Some(Reply::GraphicsAttributes(numbers)),
        _ => None,
    }
}

fn parse_apc(sequence: &[u8]) -> Option<Reply> {
    let body = sequence.strip_prefix(b"\x1b_G")?;
    let body = body.strip_suffix(b"\x1b\\")?;
    let semicolon = body.iter().position(|&byte| byte == b';')?;
    let control = &body[..semicolon];
    let status = String::from_utf8_lossy(&body[semicolon + 1..]).into_owned();

    let mut id = 0;
    let mut placement_id = None;
    let mut keys = Vec::new();

    for pair in control.split(|&byte| byte == b',') {
        let Some(equals) = pair.iter().position(|&byte| byte == b'=') else {
            continue;
        };
        let key = &pair[..equals];
        let value = &pair[equals + 1..];
        match key {
            b"i" => id = parse_u32(value).unwrap_or(0),
            b"p" => placement_id = parse_u32(value),
            _ => {
                if key.len() == 1 {
                    keys.push((key[0] as char, String::from_utf8_lossy(value).into_owned()));
                }
            }
        }
    }

    Some(Reply::Kitty(KittyReply {
        id,
        placement_id,
        status,
        keys,
    }))
}

pub(crate) fn parse_u32(bytes: &[u8]) -> Option<u32> {
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn parse(bytes: &[u8]) -> (Vec<Reply>, Vec<u8>) {
        let mut parser = ReplyParser::new();
        let mut replies = parser.feed(bytes);
        parser.flush_incomplete();
        replies.extend(parser.feed(b""));
        (replies, parser.take_input())
    }

    #[test]
    fn the_text_area_pixel_reply_is_parsed() {
        assert_eq!(
            parse(b"\x1b[4;480;800t").0,
            vec![Reply::TextAreaPixels(Size::new(800, 480))]
        );
    }

    #[test]
    fn the_cell_pixel_reply_is_parsed() {
        assert_eq!(parse(b"\x1b[6;20;10t").0, vec![Reply::CellPixels(Size::new(10, 20))]);
    }

    #[test]
    fn the_text_area_cell_reply_is_parsed() {
        assert_eq!(
            parse(b"\x1b[8;24;80t").0,
            vec![Reply::TextAreaCells { columns: 80, rows: 24 }]
        );
    }

    #[test]
    fn device_attributes_are_a_reply() {
        let replies = parse(b"\x1b[?62;1;2;6;9;15;22c").0;
        assert_eq!(replies, vec![Reply::DeviceAttributes(vec![62, 1, 2, 6, 9, 15, 22])]);
    }

    #[test]
    fn device_attributes_keep_the_sixel_parameter() {
        let replies = parse(b"\x1b[?1;4;62c").0;
        assert_eq!(replies, vec![Reply::DeviceAttributes(vec![1, 4, 62])]);
    }

    #[test]
    fn a_graphics_attributes_reply_is_parsed() {
        let replies = parse(b"\x1b[?1;0;4096S").0;
        assert_eq!(replies, vec![Reply::GraphicsAttributes(vec![1, 0, 4096])]);
    }

    #[test]
    fn the_support_reply_is_parsed() {
        assert_eq!(
            parse(b"\x1b_Gi=31;OK\x1b\\").0,
            vec![Reply::Kitty(KittyReply {
                id: 31,
                placement_id: None,
                status: "OK".to_owned(),
                keys: Vec::new(),
            })]
        );
    }

    #[test]
    fn a_feature_reply_keeps_its_keys() {
        let replies = parse(b"\x1b_Gi=32,p=1,e=T,U=1,C=1;OK\x1b\\").0;
        let Reply::Kitty(kitty) = &replies[0] else {
            panic!("a kitty reply");
        };
        assert_eq!(kitty.id, 32);
        assert_eq!(kitty.placement_id, Some(1));
        assert_eq!(kitty.status, "OK");
        assert!(kitty.keys.contains(&('e', "T".to_owned())));
        assert!(kitty.keys.contains(&('U', "1".to_owned())));
        assert!(kitty.keys.contains(&('C', "1".to_owned())));
    }

    #[test]
    fn an_arrow_key_is_input_not_a_reply() {
        let (replies, input) = parse(b"\x1b[A");
        assert!(replies.is_empty());
        assert_eq!(input, b"\x1b[A");
    }

    #[test]
    fn a_plain_key_is_input() {
        let (replies, input) = parse(b"q");
        assert!(replies.is_empty());
        assert_eq!(input, b"q");
    }

    #[test]
    fn a_reply_split_across_reads_is_reassembled() {
        let mut parser = ReplyParser::new();
        assert!(parser.feed(b"\x1b[4;480").is_empty());
        assert_eq!(parser.feed(b";800t"), vec![Reply::TextAreaPixels(Size::new(800, 480))]);
    }

    #[test]
    fn an_incomplete_sequence_flushes_as_input() {
        let (replies, input) = parse(b"\x1b[4;480");
        assert!(replies.is_empty());
        assert_eq!(input, b"\x1b[4;480");
    }

    #[test]
    fn a_malformed_parameter_is_input_and_does_not_panic() {
        let (replies, input) = parse(b"\x1b[999999999999999999999t");
        assert!(replies.is_empty());
        assert_eq!(input, b"\x1b[999999999999999999999t");
    }

    proptest! {
        #[test]
        fn splitting_a_stream_does_not_change_the_classification(
            bytes in proptest::collection::vec(any::<u8>(), 0..256),
            split in 0usize..256,
        ) {
            let split = split.min(bytes.len());

            let (whole_replies, whole_input) = parse(&bytes);

            let mut parser = ReplyParser::new();
            let mut split_replies = parser.feed(&bytes[..split]);
            split_replies.extend(parser.feed(&bytes[split..]));
            parser.flush_incomplete();
            let split_input = parser.take_input();

            prop_assert_eq!(whole_replies, split_replies);
            prop_assert_eq!(whole_input, split_input);
        }
    }
}
