//! Client-side encoder for the kitty terminal graphics protocol.
//!
//! The protocol is an APC string: `ESC _ G <control> ; <payload> ESC \`. This
//! crate builds those bytes and does nothing else. It never looks at a terminal,
//! a file, or a clock, so every rule it owns can be tested by comparing bytes
//! against <https://sw.kovidgoyal.net/kitty/graphics-protocol/>.
//!
//! Only the subset a video player needs is implemented: direct transmission of
//! RGB, RGBA or PNG data, optional zlib, placement, deletion, and the support
//! and feature queries. Animation frames are deliberately absent; the player
//! replaces one image per frame instead of asking the terminal to animate.
//!
//! The caller owns the terminal lifecycle. This crate never writes.

use std::fmt;
use std::fmt::Write as _;
use std::num::NonZeroU32;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use miniz_oxide::deflate::compress_to_vec_zlib;

mod png_frame;

pub use png_frame::{encode as encode_png, encode_into as encode_png_into};

/// The protocol's maximum payload chunk, in base64 bytes.
pub const MAX_CHUNK: usize = 4096;

/// The image id the specification's support query uses.
pub const SUPPORT_ID: u32 = 31;

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

/// How a payload's pixels are encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// Three bytes per pixel, sRGB, fully opaque.
    Rgb24,
    /// Four bytes per pixel, sRGB, alpha last.
    Rgba32,
    /// A complete PNG file. The terminal reads the dimensions from it.
    Png,
}

impl Format {
    pub const fn key(self) -> &'static str {
        match self {
            Self::Rgb24 => "24",
            Self::Rgba32 => "32",
            Self::Png => "100",
        }
    }

    /// `None` for PNG, whose length is not derived from a geometry.
    pub const fn bytes_per_pixel(self) -> Option<usize> {
        match self {
            Self::Rgb24 => Some(3),
            Self::Rgba32 => Some(4),
            Self::Png => None,
        }
    }
}

/// Whether the payload is deflated with zlib before base64.
///
/// The protocol defines only RFC 1950 zlib. A level is a client-side choice:
/// 1 is the default for a live frame, where the CPU is better spent decoding
/// the next one; 6–9 is for a one-shot still image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Compression {
    #[default]
    None,
    Zlib {
        level: u8,
    },
}

impl Compression {
    const fn is_zlib(self) -> bool {
        matches!(self, Self::Zlib { .. })
    }
}

/// How much of the terminal's reply a command asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Quiet {
    /// `q=0`: `OK` and errors are reported.
    #[default]
    Normal,
    /// `q=1`: `OK` is suppressed; errors are still reported.
    SuppressOk,
    /// `q=2`: both are suppressed. The right choice for every frame.
    SuppressAll,
}

impl Quiet {
    const fn value(self) -> u8 {
        match self {
            Self::Normal => 0,
            Self::SuppressOk => 1,
            Self::SuppressAll => 2,
        }
    }
}

/// A non-zero image id. The protocol reserves zero for "no id".
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ImageId(NonZeroU32);

impl ImageId {
    pub fn new(value: u32) -> Result<Self, EncodeError> {
        NonZeroU32::new(value).map(Self).ok_or(EncodeError::ZeroId)
    }

    pub const fn get(self) -> u32 {
        self.0.get()
    }
}

/// A non-zero placement id, used to move or resize a placement without flicker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PlacementId(NonZeroU32);

impl PlacementId {
    pub fn new(value: u32) -> Result<Self, EncodeError> {
        NonZeroU32::new(value).map(Self).ok_or(EncodeError::ZeroId)
    }

    pub const fn get(self) -> u32 {
        self.0.get()
    }
}

/// Where and how a transmitted image is displayed.
///
/// The player sets `no_cursor_move` and leaves the cursor at home, so every
/// frame is anchored to the top-left cell without a second escape sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Placement {
    /// `c`: the width in cells.
    pub columns: Option<NonZeroU32>,
    /// `r`: the height in rows.
    pub rows: Option<NonZeroU32>,
    /// `X`: the pixel offset inside the first cell.
    pub x: u32,
    /// `Y`: the pixel offset inside the first cell.
    pub y: u32,
    /// `z`: the stacking order. Negative draws under text.
    pub z_index: i32,
    /// `C=1`: do not move the cursor after placing.
    pub no_cursor_move: bool,
    /// `N=1`: a transient image the terminal may evict first. The right hint
    /// for a video frame that is replaced before it can be evicted.
    pub transient: bool,
    /// `p`: the placement id.
    pub id: Option<PlacementId>,
}

impl Placement {
    pub const fn new() -> Self {
        Self {
            columns: None,
            rows: None,
            x: 0,
            y: 0,
            z_index: 0,
            no_cursor_move: false,
            transient: false,
            id: None,
        }
    }

    /// `c` and `r`. A zero dimension means "derive it from the other one".
    pub fn cells(mut self, columns: u32, rows: u32) -> Self {
        self.columns = NonZeroU32::new(columns);
        self.rows = NonZeroU32::new(rows);
        self
    }

    pub const fn offset(mut self, x: u32, y: u32) -> Self {
        self.x = x;
        self.y = y;
        self
    }

    pub const fn z_index(mut self, z_index: i32) -> Self {
        self.z_index = z_index;
        self
    }

    pub const fn stay(mut self) -> Self {
        self.no_cursor_move = true;
        self
    }

    pub const fn transient(mut self) -> Self {
        self.transient = true;
        self
    }

    pub const fn with_id(mut self, id: PlacementId) -> Self {
        self.id = Some(id);
        self
    }
}

/// One frame's pixels, borrowed from the caller's buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frame<'a> {
    pub width: u32,
    pub height: u32,
    pub format: Format,
    pub data: &'a [u8],
}

impl<'a> Frame<'a> {
    pub const fn new(width: u32, height: u32, format: Format, data: &'a [u8]) -> Self {
        Self {
            width,
            height,
            format,
            data,
        }
    }

    /// Checks that the payload length agrees with the geometry, or that a PNG
    /// payload really starts with the PNG signature.
    pub fn validate(self) -> Result<(), EncodeError> {
        match self.format.bytes_per_pixel() {
            Some(bytes_per_pixel) => {
                let expected = (self.width as usize)
                    .checked_mul(self.height as usize)
                    .and_then(|pixels| pixels.checked_mul(bytes_per_pixel));
                match expected {
                    Some(expected) if expected == self.data.len() => Ok(()),
                    Some(expected) => Err(EncodeError::DataLength {
                        expected,
                        actual: self.data.len(),
                    }),
                    None => Err(EncodeError::DataLength {
                        expected: usize::MAX,
                        actual: self.data.len(),
                    }),
                }
            }
            None => {
                if self.data.starts_with(PNG_SIGNATURE) {
                    Ok(())
                } else {
                    Err(EncodeError::NotPng)
                }
            }
        }
    }
}

/// Allocates image ids and encodes commands. It holds no terminal state.
#[derive(Debug, Clone)]
pub struct Encoder {
    next_image: u32,
}

impl Default for Encoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Encoder {
    pub const fn new() -> Self {
        Self { next_image: 1 }
    }

    /// The next unused image id. Ids wrap at `u32::MAX` and skip zero.
    pub fn allocate(&mut self) -> ImageId {
        let value = self.next_image.max(1);
        self.next_image = value.wrapping_add(1);
        if self.next_image == 0 {
            self.next_image = 1;
        }
        NonZeroU32::new(value).map(ImageId).unwrap_or(ImageId(NonZeroU32::MIN))
    }

    /// `a=T`: transmit the pixels and display them now.
    pub fn transmit_and_display(
        &self,
        id: ImageId,
        frame: Frame<'_>,
        placement: Placement,
        compression: Compression,
        quiet: Quiet,
    ) -> Result<Vec<u8>, EncodeError> {
        let mut out = Vec::new();
        self.encode_transmit_and_display(&mut out, id, frame, placement, compression, quiet)?;
        Ok(out)
    }

    /// `a=t`: transmit only. A later `display` puts it on screen.
    pub fn transmit(
        &self,
        id: ImageId,
        frame: Frame<'_>,
        compression: Compression,
        quiet: Quiet,
    ) -> Result<Vec<u8>, EncodeError> {
        let mut out = Vec::new();
        self.encode_transmit(&mut out, id, frame, compression, quiet)?;
        Ok(out)
    }

    /// Writes `a=T` into `out`, reusing its capacity.
    ///
    /// The playback path sends a frame every interval, so the buffer is cleared
    /// and refilled rather than returned: the previous allocation covers the
    /// next frame's payload, and no full-size copy is made for an uncompressed
    /// frame. `out` holds the complete APC run on return.
    pub fn encode_transmit_and_display(
        &self,
        out: &mut Vec<u8>,
        id: ImageId,
        frame: Frame<'_>,
        placement: Placement,
        compression: Compression,
        quiet: Quiet,
    ) -> Result<(), EncodeError> {
        self.encode(
            out,
            Transmission {
                action: Action::TransmitAndDisplay,
                id,
                frame,
                placement: Some(placement),
                compression,
                quiet,
            },
        )
    }

    /// Writes `a=t` into `out`, reusing its capacity.
    pub fn encode_transmit(
        &self,
        out: &mut Vec<u8>,
        id: ImageId,
        frame: Frame<'_>,
        compression: Compression,
        quiet: Quiet,
    ) -> Result<(), EncodeError> {
        self.encode(
            out,
            Transmission {
                action: Action::Transmit,
                id,
                frame,
                placement: None,
                compression,
                quiet,
            },
        )
    }

    /// `a=p`: display an image that is already stored under `id`.
    pub fn display(&self, id: ImageId, placement: Placement, quiet: Quiet) -> Vec<u8> {
        let mut control = String::with_capacity(64);
        push_key(&mut control, 'a', "p");
        push_number(&mut control, 'i', u64::from(id.get()));
        append_placement(&mut control, &placement);
        single(&control, quiet)
    }

    /// `a=d`: delete an image's placements, and its data with the uppercase
    /// form. The player uses the uppercase form on exit so the terminal can
    /// reclaim the frame immediately.
    pub fn delete(&self, id: ImageId, free_data: bool, quiet: Quiet) -> Vec<u8> {
        let mut control = String::with_capacity(32);
        push_key(&mut control, 'a', "d");
        push_key(&mut control, 'd', if free_data { "I" } else { "i" });
        push_number(&mut control, 'i', u64::from(id.get()));
        single(&control, quiet)
    }

    /// `a=d,d=a|A`: delete every visible placement, optionally freeing the data.
    pub fn delete_all(free_data: bool, quiet: Quiet) -> Vec<u8> {
        let mut control = String::with_capacity(16);
        push_key(&mut control, 'a', "d");
        push_key(&mut control, 'd', if free_data { "A" } else { "a" });
        single(&control, quiet)
    }

    /// The specification's support query, including the one-pixel payload.
    ///
    /// Send this, then `CSI c` (primary device attributes). A graphics reply
    /// before the device-attributes reply means the protocol is present; a
    /// device-attributes reply without one means it is not.
    pub const fn support_query() -> &'static [u8] {
        b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\"
    }

    /// A feature query: `e=<action>` plus the keys the caller wants confirmed.
    ///
    /// For example `feature_query(id, 'T', "U=1,C=1")` asks whether Unicode
    /// placeholders and the no-cursor-move policy are understood for `a=T`.
    pub fn feature_query(id: ImageId, action: char, keys: &str) -> Vec<u8> {
        let mut control = String::with_capacity(48);
        push_key(&mut control, 'a', "q");
        push_number(&mut control, 'i', u64::from(id.get()));
        let mut action_buffer = [0u8; 4];
        push_key(&mut control, 'e', action.encode_utf8(&mut action_buffer));
        if !keys.is_empty() {
            control.push(',');
            control.push_str(keys);
        }
        single(&control, Quiet::Normal)
    }

    fn encode(&self, out: &mut Vec<u8>, request: Transmission<'_>) -> Result<(), EncodeError> {
        let Transmission {
            action,
            id,
            frame,
            placement,
            compression,
            quiet,
        } = request;
        frame.validate()?;

        let mut control = String::with_capacity(96);
        push_key(&mut control, 'a', action.key());
        push_key(&mut control, 'f', frame.format.key());
        if frame.format.bytes_per_pixel().is_some() {
            push_number(&mut control, 's', u64::from(frame.width));
            push_number(&mut control, 'v', u64::from(frame.height));
        }
        if compression.is_zlib() {
            push_key(&mut control, 'o', "z");
            if frame.format == Format::Png {
                // A compressed PNG must carry the pre-compression size.
                push_number(&mut control, 'S', frame.data.len() as u64);
            }
        }
        push_number(&mut control, 'i', u64::from(id.get()));
        if let Some(placement) = placement {
            append_placement(&mut control, &placement);
        }

        out.clear();
        match compression {
            // Encode the pixels in place: the uncompressed path never builds an
            // intermediate copy.
            Compression::None => write_chunks(out, &control, frame.data, quiet),
            Compression::Zlib { level } => {
                let payload = compress_to_vec_zlib(frame.data, level.min(10));
                write_chunks(out, &control, &payload, quiet);
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Transmit,
    TransmitAndDisplay,
}

/// The arguments of one transmission. A struct keeps the serializer's signature
/// short without grouping unrelated values into the public API.
struct Transmission<'a> {
    action: Action,
    id: ImageId,
    frame: Frame<'a>,
    placement: Option<Placement>,
    compression: Compression,
    quiet: Quiet,
}

impl Action {
    const fn key(self) -> &'static str {
        match self {
            Self::Transmit => "t",
            Self::TransmitAndDisplay => "T",
        }
    }
}

fn append_placement(control: &mut String, placement: &Placement) {
    if let Some(id) = placement.id {
        push_number(control, 'p', u64::from(id.get()));
    }
    if let Some(columns) = placement.columns {
        push_number(control, 'c', u64::from(columns.get()));
    }
    if let Some(rows) = placement.rows {
        push_number(control, 'r', u64::from(rows.get()));
    }
    if placement.x != 0 {
        push_number(control, 'X', u64::from(placement.x));
    }
    if placement.y != 0 {
        push_number(control, 'Y', u64::from(placement.y));
    }
    if placement.no_cursor_move {
        push_key(control, 'C', "1");
    }
    if placement.z_index != 0 {
        push_signed(control, 'z', placement.z_index);
    }
    if placement.transient {
        push_key(control, 'N', "1");
    }
}

fn push_key(control: &mut String, key: char, value: &str) {
    if !control.is_empty() {
        control.push(',');
    }
    control.push(key);
    control.push('=');
    control.push_str(value);
}

fn push_number(control: &mut String, key: char, value: u64) {
    if !control.is_empty() {
        control.push(',');
    }
    // Writing to a String cannot fail; the result is discarded.
    let _ = write!(control, "{key}={value}");
}

fn push_signed(control: &mut String, key: char, value: i32) {
    if !control.is_empty() {
        control.push(',');
    }
    let _ = write!(control, "{key}={value}");
}

fn single(control: &str, quiet: Quiet) -> Vec<u8> {
    let mut out = Vec::with_capacity(control.len() + 12);
    out.extend_from_slice(b"\x1b_G");
    out.extend_from_slice(control.as_bytes());
    if quiet != Quiet::Normal {
        out.extend_from_slice(b",q=");
        out.push(b'0' + quiet.value());
    }
    out.extend_from_slice(b"\x1b\\");
    out
}

fn write_chunks(out: &mut Vec<u8>, control: &str, payload: &[u8], quiet: Quiet) {
    // A 4096-byte base64 chunk comes from 3072 raw bytes (4096 / 4 * 3). A
    // multiple of three has no padding, so encoding each slice separately is
    // byte-for-byte the same as encoding the whole payload and splitting it.
    const RAW_CHUNK: usize = MAX_CHUNK / 4 * 3;

    let chunks = payload.len().div_ceil(RAW_CHUNK).max(1);
    out.reserve(payload.len().div_ceil(3) * 4 + chunks * 32 + control.len());

    // Reused across the chunks of one transmission; cleared, so its 4096-byte
    // capacity is paid once.
    let mut encoded = String::new();
    for index in 0..chunks {
        let start = index * RAW_CHUNK;
        let end = (start + RAW_CHUNK).min(payload.len());
        let slice = if start < payload.len() {
            &payload[start..end]
        } else {
            &[]
        };
        encoded.clear();
        STANDARD.encode_string(slice, &mut encoded);
        let more = index + 1 < chunks;

        out.extend_from_slice(b"\x1b_G");
        if index == 0 {
            out.extend_from_slice(control.as_bytes());
            out.push(b',');
        }
        out.extend_from_slice(b"m=");
        out.push(if more { b'1' } else { b'0' });
        if quiet != Quiet::Normal {
            out.extend_from_slice(b",q=");
            out.push(b'0' + quiet.value());
        }
        out.push(b';');
        out.extend_from_slice(encoded.as_bytes());
        out.extend_from_slice(b"\x1b\\");
    }
}

/// Wraps a byte run for tmux's `allow-passthrough` (tmux 3.3+).
///
/// The transform doubles every `ESC` and sends the result in a DCS:
/// `ESC P tmux ; <doubled> ESC \`. It never parses the run, so it accepts one
/// APC or a batch of them; a doubled `ESC` cannot end the DCS early.
///
/// tmux must have `set -g allow-passthrough on`; older versions consume the
/// DCS and the caller sees no graphics reply (ADR 007).
pub fn passthrough(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    passthrough_into(&mut out, bytes);
    out
}

/// The same transform, writing into a buffer whose capacity is reused.
pub fn passthrough_into(out: &mut Vec<u8>, bytes: &[u8]) {
    out.clear();
    out.reserve(bytes.len() + 16);
    out.extend_from_slice(b"\x1bPtmux;");
    for &byte in bytes {
        if byte == 0x1b {
            out.push(0x1b);
        }
        out.push(byte);
    }
    out.extend_from_slice(b"\x1b\\");
}

/// An encoder refuses input it cannot describe faithfully.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EncodeError {
    /// Image and placement ids are `1..=u32::MAX`; zero is "no id".
    ZeroId,
    /// A raw pixel payload's length does not match its width, height and format.
    DataLength { expected: usize, actual: usize },
    /// `f=100` was named, but the payload is not a PNG file.
    NotPng,
    /// The PNG encoder refused the frame.
    Png { message: String },
}

impl fmt::Display for EncodeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroId => write!(formatter, "image and placement ids must be non-zero"),
            Self::DataLength { expected, actual } => {
                write!(formatter, "payload is {actual} bytes, expected {expected}")
            }
            Self::NotPng => write!(formatter, "an f=100 payload must start with the PNG signature"),
            Self::Png { message } => write!(formatter, "the PNG encoder refused the frame: {message}"),
        }
    }
}

impl std::error::Error for EncodeError {}
