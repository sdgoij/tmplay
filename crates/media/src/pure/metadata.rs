//! Container metadata the pure backend's demuxer does not expose: Matroska's
//! colour description and ISO BMFF's display rotation.
//!
//! Symphonia reports the codec parameters but drops the Matroska `Colour`
//! element and the MP4 `tkhd` display matrix, so these records are read
//! directly from the container.

// Consumed by the pure backend's metadata probe; tests exercise it directly.
#![allow(dead_code)]

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use frame::Rotation;

use crate::media::Hdr;

const MKV_PREFIX: u64 = 4 * 1024 * 1024;

const EBML_SEGMENT: u64 = 0x1853_8067;
const EBML_TRACKS: u64 = 0x1654_AE6B;
const EBML_CLUSTER: u64 = 0x1F43_B675;
const EBML_TRACK_ENTRY: u64 = 0xAE;
const EBML_TRACK_NUMBER: u64 = 0xD7;
const EBML_TRACK_TYPE: u64 = 0x83;
const EBML_VIDEO: u64 = 0xE0;
const EBML_COLOUR: u64 = 0x55B0;
const EBML_PRIMARIES: u64 = 0x55BB;
const EBML_TRANSFER: u64 = 0x55BA;
const EBML_MATRIX: u64 = 0x55B1;
const EBML_RANGE: u64 = 0x55B9;
const TRACK_TYPE_VIDEO: u64 = 1;

/// The colour description from a Matroska `Colour` element.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Colour {
    /// CICP colour primaries (`Primaries`, 0x55BB).
    pub primaries: Option<u64>,
    /// CICP transfer characteristics (`TransferCharacteristics`, 0x55BA).
    pub transfer: Option<u64>,
    /// CICP matrix coefficients (`MatrixCoefficients`, 0x55B1).
    pub matrix: Option<u64>,
    /// Whether the luma range is full (`Range`, 0x55B9); `None` when unspecified.
    pub full_range: Option<bool>,
}

/// Reads the Matroska `Colour` element of `track_id`.
pub(crate) fn mkv_colour(path: &Path, track_id: u32) -> Option<Colour> {
    let mut data = Vec::new();
    let mut prefix = File::open(path).ok()?.take(MKV_PREFIX);
    prefix.read_to_end(&mut data).ok()?;
    mkv_colour_bytes(&data, track_id)
}

/// Reads the `tkhd` display rotation of `track_id` from an MP4/MOV file.
pub(crate) fn mp4_rotation(path: &Path, track_id: u32) -> Rotation {
    let Ok(mut file) = File::open(path) else {
        return Rotation::None;
    };
    let Ok(file_len) = file.metadata().map(|metadata| metadata.len()) else {
        return Rotation::None;
    };
    let Some((start, len)) = locate_moov(&mut file, file_len) else {
        return Rotation::None;
    };
    let Ok(len) = usize::try_from(len) else {
        return Rotation::None;
    };
    let mut data = vec![0u8; len];
    if file.seek(SeekFrom::Start(start)).is_err() || file.read_exact(&mut data).is_err() {
        return Rotation::None;
    }
    rotation_in_moov(&data, track_id).unwrap_or(Rotation::None)
}

/// The wide-gamut transfer a colour description names.
pub(crate) fn hdr(colour: Option<Colour>) -> Option<Hdr> {
    let colour = colour?;
    if colour.primaries != Some(9) {
        return None;
    }
    match colour.transfer {
        Some(16) => Some(Hdr::Pq),
        Some(18) => Some(Hdr::Hlg),
        _ => None,
    }
}

fn mkv_colour_bytes(data: &[u8], track_id: u32) -> Option<Colour> {
    let limit = data.len();
    let mut pos = 0usize;
    while pos < limit {
        let element = read_element(data, pos, limit)?;
        if element.id == EBML_SEGMENT {
            let end = element.payload_end.unwrap_or(limit);
            return segment_colour(data, element.payload_start, end, track_id);
        }
        pos = element.payload_end?;
    }
    None
}

fn segment_colour(data: &[u8], start: usize, end: usize, track_id: u32) -> Option<Colour> {
    let mut pos = start;
    while pos < end {
        let element = read_element(data, pos, end)?;
        if element.id == EBML_TRACKS {
            let tracks_end = element.payload_end?;
            return tracks_colour(data, element.payload_start, tracks_end, track_id);
        }
        if element.id == EBML_CLUSTER {
            return None;
        }
        pos = element.payload_end?;
    }
    None
}

fn tracks_colour(data: &[u8], start: usize, end: usize, track_id: u32) -> Option<Colour> {
    let mut pos = start;
    let mut matching = None;
    let mut first_video = None;
    while pos < end {
        let element = read_element(data, pos, end)?;
        let entry_end = element.payload_end?;
        if element.id == EBML_TRACK_ENTRY {
            let entry = parse_track_entry(data, element.payload_start, entry_end)?;
            if entry.number == Some(u64::from(track_id)) {
                matching = Some(entry.colour);
            } else if entry.track_type == Some(TRACK_TYPE_VIDEO) && first_video.is_none() {
                first_video = Some(entry.colour);
            }
        }
        pos = entry_end;
    }
    match matching {
        Some(colour) => colour,
        None => first_video.flatten(),
    }
}

struct TrackEntry {
    number: Option<u64>,
    track_type: Option<u64>,
    colour: Option<Colour>,
}

fn parse_track_entry(data: &[u8], start: usize, end: usize) -> Option<TrackEntry> {
    let mut entry = TrackEntry {
        number: None,
        track_type: None,
        colour: None,
    };
    let mut pos = start;
    while pos < end {
        let element = read_element(data, pos, end)?;
        let child_end = element.payload_end?;
        match element.id {
            EBML_TRACK_NUMBER => entry.number = parse_uint(data, element.payload_start, child_end),
            EBML_TRACK_TYPE => entry.track_type = parse_uint(data, element.payload_start, child_end),
            EBML_VIDEO => entry.colour = parse_video(data, element.payload_start, child_end),
            _ => {}
        }
        pos = child_end;
    }
    Some(entry)
}

fn parse_video(data: &[u8], start: usize, end: usize) -> Option<Colour> {
    let mut colour = None;
    let mut pos = start;
    while pos < end {
        let element = read_element(data, pos, end)?;
        let child_end = element.payload_end?;
        if element.id == EBML_COLOUR {
            colour = parse_colour(data, element.payload_start, child_end);
        }
        pos = child_end;
    }
    colour
}

fn parse_colour(data: &[u8], start: usize, end: usize) -> Option<Colour> {
    let mut colour = Colour {
        primaries: None,
        transfer: None,
        matrix: None,
        full_range: None,
    };
    let mut pos = start;
    while pos < end {
        let element = read_element(data, pos, end)?;
        let child_end = element.payload_end?;
        match element.id {
            EBML_PRIMARIES => colour.primaries = parse_uint(data, element.payload_start, child_end),
            EBML_TRANSFER => colour.transfer = parse_uint(data, element.payload_start, child_end),
            EBML_MATRIX => colour.matrix = parse_uint(data, element.payload_start, child_end),
            EBML_RANGE => {
                colour.full_range = match parse_uint(data, element.payload_start, child_end) {
                    Some(1) => Some(false),
                    Some(2) => Some(true),
                    _ => None,
                };
            }
            _ => {}
        }
        pos = child_end;
    }
    Some(colour)
}

struct Element {
    id: u64,
    payload_start: usize,
    payload_end: Option<usize>,
}

fn read_element(data: &[u8], pos: usize, limit: usize) -> Option<Element> {
    if limit > data.len() {
        return None;
    }
    let (id, after_id) = read_vint_id(data, pos, limit)?;
    let (size, payload_start) = read_vint_size(data, after_id, limit)?;
    let payload_end = match size {
        Some(size) => {
            let size = usize::try_from(size).ok()?;
            let end = payload_start.checked_add(size)?;
            if end > limit {
                return None;
            }
            Some(end)
        }
        None => None,
    };
    Some(Element {
        id,
        payload_start,
        payload_end,
    })
}

fn read_vint_id(data: &[u8], pos: usize, limit: usize) -> Option<(u64, usize)> {
    if pos >= limit || limit > data.len() {
        return None;
    }
    let first = *data.get(pos)?;
    if first == 0 {
        return None;
    }
    let len = (first.leading_zeros() as usize) + 1;
    if len > 4 {
        return None;
    }
    let end = pos.checked_add(len)?;
    if end > limit {
        return None;
    }
    let mut value = 0u64;
    for &byte in data.get(pos..end)? {
        value = (value << 8) | u64::from(byte);
    }
    Some((value, end))
}

fn read_vint_size(data: &[u8], pos: usize, limit: usize) -> Option<(Option<u64>, usize)> {
    if pos >= limit || limit > data.len() {
        return None;
    }
    let first = *data.get(pos)?;
    if first == 0 {
        return None;
    }
    let len = (first.leading_zeros() as usize) + 1;
    if len > 8 {
        return None;
    }
    let end = pos.checked_add(len)?;
    if end > limit {
        return None;
    }
    let marker = 0x80u8 >> (len - 1);
    let mut value = u64::from(first & (marker - 1));
    for &byte in data.get(pos + 1..end)? {
        value = (value << 8) | u64::from(byte);
    }
    let unknown = (1u64 << (7 * len)) - 1;
    let size = if value == unknown { None } else { Some(value) };
    Some((size, end))
}

fn parse_uint(data: &[u8], start: usize, end: usize) -> Option<u64> {
    if start >= end || end - start > 8 {
        return None;
    }
    let mut value = 0u64;
    for &byte in data.get(start..end)? {
        value = (value << 8) | u64::from(byte);
    }
    Some(value)
}

fn locate_moov(file: &mut File, file_len: u64) -> Option<(u64, u64)> {
    let mut pos = 0u64;
    while pos < file_len {
        if file_len - pos < 8 {
            return None;
        }
        file.seek(SeekFrom::Start(pos)).ok()?;
        let mut header = [0u8; 8];
        file.read_exact(&mut header).ok()?;
        let size32 = u32::from_be_bytes(header.get(0..4)?.try_into().ok()?);
        let kind = header.get(4..8)?;
        let (header_len, size) = match size32 {
            0 => (8u64, file_len - pos),
            1 => {
                if file_len - pos < 16 {
                    return None;
                }
                let mut extended = [0u8; 8];
                file.read_exact(&mut extended).ok()?;
                (16u64, u64::from_be_bytes(extended))
            }
            size => (8u64, u64::from(size)),
        };
        if size < header_len {
            return None;
        }
        let end = pos.checked_add(size)?;
        if end > file_len {
            return None;
        }
        if kind == b"moov" {
            return Some((pos.checked_add(header_len)?, size.checked_sub(header_len)?));
        }
        pos = end;
    }
    None
}

#[derive(Clone, Copy)]
struct BoxSpan {
    kind: [u8; 4],
    payload_start: usize,
    end: usize,
}

fn read_box(data: &[u8], pos: usize, limit: usize) -> Option<BoxSpan> {
    if limit > data.len() {
        return None;
    }
    let header_end = pos.checked_add(8)?;
    if header_end > limit {
        return None;
    }
    let header = data.get(pos..header_end)?;
    let size32 = u32::from_be_bytes(header.get(0..4)?.try_into().ok()?);
    let kind: [u8; 4] = header.get(4..8)?.try_into().ok()?;
    let (header_len, size) = match size32 {
        0 => (8usize, limit - pos),
        1 => {
            let extended_end = pos.checked_add(16)?;
            if extended_end > limit {
                return None;
            }
            let extended: [u8; 8] = data.get(header_end..extended_end)?.try_into().ok()?;
            (16usize, usize::try_from(u64::from_be_bytes(extended)).ok()?)
        }
        size => (8usize, usize::try_from(size).ok()?),
    };
    if size < header_len {
        return None;
    }
    let end = pos.checked_add(size)?;
    if end > limit {
        return None;
    }
    Some(BoxSpan {
        kind,
        payload_start: pos.checked_add(header_len)?,
        end,
    })
}

fn rotation_in_moov(data: &[u8], track_id: u32) -> Option<Rotation> {
    let limit = data.len();
    let mut pos = 0usize;
    while pos < limit {
        let trak = read_box(data, pos, limit)?;
        if trak.kind == *b"trak"
            && let Some(rotation) = rotation_in_trak(data, trak.payload_start, trak.end, track_id)
        {
            return Some(rotation);
        }
        pos = trak.end;
    }
    None
}

fn rotation_in_trak(data: &[u8], start: usize, end: usize, track_id: u32) -> Option<Rotation> {
    let mut pos = start;
    while pos < end {
        let child = read_box(data, pos, end)?;
        if child.kind == *b"tkhd"
            && let Some((id, rotation)) = parse_tkhd(data, child.payload_start, child.end)
            && id == track_id
        {
            return Some(rotation);
        }
        pos = child.end;
    }
    None
}

fn parse_tkhd(data: &[u8], start: usize, end: usize) -> Option<(u32, Rotation)> {
    let payload = data.get(start..end)?;
    let version = *payload.first()?;
    let (track_offset, matrix_offset) = match version {
        0 => (12usize, 40usize),
        1 => (20usize, 52usize),
        _ => return None,
    };
    let track_id = read_u32_be(payload, track_offset)?;
    let matrix_end = matrix_offset.checked_add(36)?;
    let matrix_bytes = payload.get(matrix_offset..matrix_end)?;
    let mut matrix = [0i32; 9];
    let (chunks, _) = matrix_bytes.as_chunks::<4>();
    for (cell, bytes) in matrix.iter_mut().zip(chunks) {
        *cell = i32::from_be_bytes(*bytes);
    }
    Some((track_id, rotation_from_matrix(&matrix)))
}

fn read_u32_be(data: &[u8], offset: usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    let bytes: [u8; 4] = data.get(offset..end)?.try_into().ok()?;
    Some(u32::from_be_bytes(bytes))
}

fn rotation_from_matrix(matrix: &[i32; 9]) -> Rotation {
    let x = i64::from(matrix[0]).abs();
    let y = i64::from(matrix[1]).abs();
    if x == 0 && y == 0 {
        return Rotation::None;
    }
    if x >= y {
        if matrix[0] >= 0 {
            Rotation::None
        } else {
            Rotation::Clockwise180
        }
    } else if matrix[1] >= 0 {
        Rotation::Clockwise90
    } else {
        Rotation::Clockwise270
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn fixture(relative: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures").join(relative)
    }

    fn boxed(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let size = (payload.len() + 8) as u32;
        let mut out = Vec::with_capacity(payload.len() + 8);
        out.extend_from_slice(&size.to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }

    fn tkhd_v1(track_id: u32, matrix: [i32; 9]) -> Vec<u8> {
        let mut payload = vec![0u8; 52 + 36 + 8];
        payload[0] = 1;
        payload[20..24].copy_from_slice(&track_id.to_be_bytes());
        for (index, cell) in matrix.iter().enumerate() {
            let start = 52 + index * 4;
            payload[start..start + 4].copy_from_slice(&cell.to_be_bytes());
        }
        boxed(b"tkhd", &payload)
    }

    #[test]
    fn matroska_colour_describes_pq_hdr() {
        let path = fixture("av1/av1_hdr.mkv");
        let colour = Colour {
            primaries: Some(9),
            transfer: Some(16),
            matrix: Some(9),
            full_range: Some(false),
        };
        assert_eq!(mkv_colour(&path, 1), Some(colour));
        assert_eq!(hdr(mkv_colour(&path, 1)), Some(Hdr::Pq));
    }

    #[test]
    fn a_non_hdr_matroska_track_is_not_hdr() {
        let path = fixture("av1/av1_10bit.mkv");
        assert_eq!(hdr(mkv_colour(&path, 1)), None);
    }

    #[test]
    fn mp4_rotation_comes_from_the_tkhd_matrix() {
        assert_eq!(mp4_rotation(&fixture("testsrc/rotated.mp4"), 1), Rotation::Clockwise270);
        assert_eq!(mp4_rotation(&fixture("testsrc/testsrc.mp4"), 1), Rotation::None);
        assert_eq!(mp4_rotation(&fixture("testsrc/rotated.mp4"), 99), Rotation::None);
    }

    #[test]
    fn hdr_needs_bt2020_and_a_wide_transfer() {
        let base = Colour {
            primaries: Some(9),
            transfer: Some(16),
            matrix: Some(9),
            full_range: None,
        };
        assert_eq!(hdr(Some(base)), Some(Hdr::Pq));
        assert_eq!(
            hdr(Some(Colour {
                transfer: Some(18),
                ..base
            })),
            Some(Hdr::Hlg)
        );
        assert_eq!(
            hdr(Some(Colour {
                primaries: Some(1),
                ..base
            })),
            None
        );
        assert_eq!(
            hdr(Some(Colour {
                transfer: Some(1),
                ..base
            })),
            None
        );
        assert_eq!(hdr(None), None);
    }

    #[test]
    fn malformed_matroska_is_ignored() {
        assert_eq!(mkv_colour_bytes(&[], 1), None);
        assert_eq!(mkv_colour_bytes(&[0x1A, 0x45, 0xDF, 0xA3], 1), None);
        let truncated = [0x18, 0x53, 0x80, 0x67, 0x40, 0x10, 0x16, 0x54, 0xAE, 0x6B, 0x40, 0x20];
        assert_eq!(mkv_colour_bytes(&truncated, 1), None);
    }

    #[test]
    fn ebml_vint_sizes_decode_and_reject_malformed() {
        assert_eq!(read_vint_size(&[0x81], 0, 1), Some((Some(1), 1)));
        assert_eq!(read_vint_size(&[0x40, 0x02], 0, 2), Some((Some(2), 2)));
        assert_eq!(read_vint_size(&[0xFF], 0, 1), Some((None, 1)));
        assert_eq!(
            read_vint_size(&[0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF], 0, 8),
            Some((None, 8))
        );
        assert_eq!(read_vint_size(&[0x40], 0, 1), None);
        assert_eq!(read_vint_size(&[0x00], 0, 1), None);
        assert_eq!(read_vint_size(&[0x80], 0, 0), None);
        assert_eq!(read_vint_id(&[0x1A, 0x45, 0xDF, 0xA3], 0, 4), Some((0x1A45_DFA3, 4)));
        assert_eq!(read_vint_id(&[0x00], 0, 1), None);
    }

    #[test]
    fn malformed_mp4_boxes_are_ignored() {
        assert!(read_box(&[], 0, 0).is_none());
        assert!(read_box(&[0, 0, 0, 8], 0, 4).is_none());
        assert!(read_box(&[0, 0, 0, 4, b'm', b'o', b'o', b'v'], 0, 8).is_none());
        assert!(read_box(&[0, 0, 1, 0, b'm', b'o', b'o', b'v'], 0, 8).is_none());

        let span = read_box(&[0, 0, 0, 0, b'm', b'o', b'o', b'v', 1, 2], 0, 10);
        assert_eq!(span.map(|span| (span.payload_start, span.end)), Some((8, 10)));

        let mut extended = vec![0u8; 16];
        extended[..4].copy_from_slice(&1u32.to_be_bytes());
        extended[4..8].copy_from_slice(b"mdat");
        extended[8..16].copy_from_slice(&16u64.to_be_bytes());
        let span = read_box(&extended, 0, 16);
        assert_eq!(span.map(|span| (span.payload_start, span.end)), Some((16, 16)));

        assert_eq!(rotation_in_moov(&[], 1), None);
        assert_eq!(rotation_in_moov(&[0, 0, 0, 8, b't', b'r', b'a', b'k'], 1), None);
        assert_eq!(rotation_in_moov(&[0, 0, 0, 0x20, b't', b'r', b'a', b'k'], 1), None);
    }

    #[test]
    fn version_one_tkhd_matrix_decodes_big_endian() {
        let trak = boxed(b"trak", &tkhd_v1(7, [0, 65536, 0, -65536, 0, 0, 0, 0, 0x4000_0000]));
        assert_eq!(rotation_in_moov(&trak, 7), Some(Rotation::Clockwise90));
        assert_eq!(rotation_in_moov(&trak, 8), None);

        let short = boxed(b"tkhd", &[0u8; 60]);
        let truncated = boxed(b"trak", &short);
        assert_eq!(rotation_in_moov(&truncated, 1), None);
    }
}
