//! Container metadata the pure backend's demuxer does not expose: Matroska's
//! colour description and ISO BMFF's display rotation.
//!
//! Symphonia reports the codec parameters but drops the Matroska `Colour`
//! element and the MP4 `tkhd` display matrix, so these records are read
//! directly from the container.

// The timeline helpers are shared with the unit tests.
#![allow(dead_code)]

use std::io::{Read, Seek, SeekFrom};

use frame::Rotation;

use crate::types::IoSource;

use crate::media::Hdr;
use crate::rate::FrameRate;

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
pub(crate) fn mkv_colour(source: IoSource, track_id: u32) -> Option<Colour> {
    let mut data = Vec::new();
    let mut prefix = source.take(MKV_PREFIX);
    prefix.read_to_end(&mut data).ok()?;
    mkv_colour_bytes(&data, track_id)
}

/// Reads the `tkhd` display rotation of `track_id` from an MP4/MOV file.
pub(crate) fn mp4_rotation(source: IoSource, track_id: u32) -> Rotation {
    if !source.is_seekable() {
        return Rotation::None;
    }
    let Some(file_len) = source.byte_len() else {
        return Rotation::None;
    };
    let mut file = source;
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

/// A keyframe in an MP4 track's timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Mp4Keyframe {
    pub sample_index: usize,
    pub dts_ticks: u64,
    pub display_nanos: u64,
}

/// Per-sample display times and keyframes parsed from an MP4 `stbl`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Mp4Timeline {
    timescale: u32,
    dts_ticks: Vec<u64>,
    display_nanos: Vec<u64>,
    sync_samples: Vec<usize>,
    total_duration_ticks: u64,
}

impl Mp4Timeline {
    pub(crate) fn sample_count(&self) -> usize {
        self.dts_ticks.len()
    }

    pub(crate) fn display_nanos_for_sample(&self, sample_index: usize) -> Option<u64> {
        self.display_nanos.get(sample_index).copied()
    }

    /// Maps a Symphonia MP4 packet pts (stts dts ticks) to the normalized display time.
    pub(crate) fn display_nanos_for_dts_ticks(&self, dts_ticks: i64) -> Option<u64> {
        let dts = u64::try_from(dts_ticks).ok()?;
        let index = self.dts_ticks.partition_point(|&probe| probe < dts);
        if self.dts_ticks.get(index) != Some(&dts) {
            return None;
        }
        self.display_nanos.get(index).copied()
    }

    /// The latest sync sample whose display time is <= target, or the first sync
    /// sample in decode order if none satisfy.
    pub(crate) fn keyframe_at_or_before(&self, target_nanos: u64) -> Option<Mp4Keyframe> {
        let mut best = None;
        let mut first = None;
        for &sample_index in &self.sync_samples {
            let dts_ticks = *self.dts_ticks.get(sample_index)?;
            let display_nanos = *self.display_nanos.get(sample_index)?;
            let keyframe = Mp4Keyframe {
                sample_index,
                dts_ticks,
                display_nanos,
            };
            if first.is_none() {
                first = Some(keyframe);
            }
            if display_nanos <= target_nanos
                && best.is_none_or(|current: Mp4Keyframe| display_nanos > current.display_nanos)
            {
                best = Some(keyframe);
            }
        }
        best.or(first)
    }

    /// Average frame rate: sample_count * timescale / total stts duration ticks, reduced.
    pub(crate) fn average_rate(&self) -> Option<FrameRate> {
        if self.dts_ticks.is_empty() || self.total_duration_ticks == 0 {
            return None;
        }
        let samples = u64::try_from(self.dts_ticks.len()).ok()?;
        let numerator = u128::from(samples).checked_mul(u128::from(self.timescale))?;
        FrameRate::from_parts(
            i64::try_from(numerator).ok()?,
            i64::try_from(self.total_duration_ticks).ok()?,
        )
    }
}

/// Reads the per-sample MP4 timeline of `track_id` from the `moov` box.
pub(crate) fn mp4_timeline(source: IoSource, track_id: u32) -> Option<Mp4Timeline> {
    if !source.is_seekable() {
        return None;
    }
    let file_len = source.byte_len()?;
    let mut file = source;
    let (start, len) = locate_moov(&mut file, file_len)?;
    let len = usize::try_from(len).ok()?;
    let mut data = vec![0u8; len];
    file.seek(SeekFrom::Start(start)).ok()?;
    file.read_exact(&mut data).ok()?;
    timeline_in_moov(&data, track_id)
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

fn locate_moov<R: Read + Seek>(file: &mut R, file_len: u64) -> Option<(u64, u64)> {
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

const MAX_MP4_SAMPLES: usize = 1_000_000;

fn timeline_in_moov(data: &[u8], track_id: u32) -> Option<Mp4Timeline> {
    let limit = data.len();
    let mut pos = 0usize;
    while pos < limit {
        let trak = read_box(data, pos, limit)?;
        if trak.kind == *b"trak" && track_id_in_trak(data, trak.payload_start, trak.end) == Some(track_id) {
            return timeline_in_trak(data, trak.payload_start, trak.end);
        }
        pos = trak.end;
    }
    None
}

fn track_id_in_trak(data: &[u8], start: usize, end: usize) -> Option<u32> {
    let mut pos = start;
    while pos < end {
        let child = read_box(data, pos, end)?;
        if child.kind == *b"tkhd" {
            let payload = data.get(child.payload_start..child.end)?;
            let version = *payload.first()?;
            let offset = match version {
                0 => 12,
                1 => 20,
                _ => return None,
            };
            return read_u32_be(payload, offset);
        }
        pos = child.end;
    }
    None
}

fn timeline_in_trak(data: &[u8], start: usize, end: usize) -> Option<Mp4Timeline> {
    let mut pos = start;
    while pos < end {
        let child = read_box(data, pos, end)?;
        if child.kind == *b"mdia" {
            return timeline_in_mdia(data, child.payload_start, child.end);
        }
        pos = child.end;
    }
    None
}

fn timeline_in_mdia(data: &[u8], start: usize, end: usize) -> Option<Mp4Timeline> {
    let mut timescale = None;
    let mut stbl = None;
    let mut pos = start;
    while pos < end {
        let child = read_box(data, pos, end)?;
        if child.kind == *b"mdhd" {
            timescale = Some(parse_mdhd(data, child.payload_start, child.end)?);
        } else if child.kind == *b"minf" {
            let stbl_box = find_box(data, child.payload_start, child.end, *b"stbl")?;
            stbl = Some((stbl_box.payload_start, stbl_box.end));
        }
        pos = child.end;
    }
    let (stbl_start, stbl_end) = stbl?;
    timeline_in_stbl(data, stbl_start, stbl_end, timescale?)
}

fn parse_mdhd(data: &[u8], start: usize, end: usize) -> Option<u32> {
    let payload = data.get(start..end)?;
    let version = *payload.first()?;
    let (timescale_offset, min_len) = match version {
        0 => (12usize, 20usize),
        1 => (20usize, 32usize),
        _ => return None,
    };
    if payload.len() < min_len {
        return None;
    }
    let timescale = read_u32_be(payload, timescale_offset)?;
    (timescale != 0).then_some(timescale)
}

fn timeline_in_stbl(data: &[u8], start: usize, end: usize, timescale: u32) -> Option<Mp4Timeline> {
    let mut stts = None;
    let mut ctts = None;
    let mut stss = None;
    let mut pos = start;
    while pos < end {
        let child = read_box(data, pos, end)?;
        if child.kind == *b"stts" {
            stts = Some((child.payload_start, child.end));
        } else if child.kind == *b"ctts" {
            ctts = Some((child.payload_start, child.end));
        } else if child.kind == *b"stss" {
            stss = Some((child.payload_start, child.end));
        }
        pos = child.end;
    }
    let (stts_start, stts_end) = stts?;
    let (dts_ticks, total_duration_ticks) = parse_stts(data, stts_start, stts_end)?;
    let offsets = match ctts {
        Some((ctts_start, ctts_end)) => parse_ctts(data, ctts_start, ctts_end, dts_ticks.len())?,
        None => vec![0i64; dts_ticks.len()],
    };
    let sync_samples = match stss {
        Some((stss_start, stss_end)) => parse_stss(data, stss_start, stss_end, dts_ticks.len())?,
        None => (0..dts_ticks.len()).collect(),
    };

    let mut cts_raw = Vec::with_capacity(dts_ticks.len());
    let mut min_cts = i64::MAX;
    for (dts, offset) in dts_ticks.iter().zip(offsets) {
        let dts = i64::try_from(*dts).ok()?;
        let cts = dts.checked_add(offset)?;
        min_cts = min_cts.min(cts);
        cts_raw.push(cts);
    }

    let mut display_nanos = Vec::with_capacity(cts_raw.len());
    for cts in cts_raw {
        let delta = i128::from(cts) - i128::from(min_cts);
        let nanos = delta.checked_mul(1_000_000_000)?.checked_div(i128::from(timescale))?;
        display_nanos.push(u64::try_from(nanos).ok()?);
    }

    Some(Mp4Timeline {
        timescale,
        dts_ticks,
        display_nanos,
        sync_samples,
        total_duration_ticks,
    })
}

fn parse_stts(data: &[u8], start: usize, end: usize) -> Option<(Vec<u64>, u64)> {
    let payload = data.get(start..end)?;
    if payload.len() < 8 || *payload.first()? != 0 {
        return None;
    }
    let entry_count = usize::try_from(read_u32_be(payload, 4)?).ok()?;
    let available = payload.len().checked_sub(8)? / 8;
    if entry_count > available {
        return None;
    }
    let mut dts_ticks = Vec::new();
    let mut current = 0u64;
    for index in 0..entry_count {
        let offset = 8usize.checked_add(index.checked_mul(8)?)?;
        let sample_count = usize::try_from(read_u32_be(payload, offset)?).ok()?;
        let sample_delta = read_u32_be(payload, offset.checked_add(4)?)?;
        let new_len = dts_ticks.len().checked_add(sample_count)?;
        if new_len > MAX_MP4_SAMPLES {
            return None;
        }
        dts_ticks.try_reserve(sample_count).ok()?;
        for _ in 0..sample_count {
            dts_ticks.push(current);
            current = current.checked_add(u64::from(sample_delta))?;
        }
    }
    Some((dts_ticks, current))
}

fn parse_ctts(data: &[u8], start: usize, end: usize, sample_count: usize) -> Option<Vec<i64>> {
    let payload = data.get(start..end)?;
    if payload.len() < 8 {
        return None;
    }
    let version = *payload.first()?;
    if version > 1 {
        return None;
    }
    let entry_count = usize::try_from(read_u32_be(payload, 4)?).ok()?;
    let available = payload.len().checked_sub(8)? / 8;
    if entry_count > available {
        return None;
    }
    let mut offsets = vec![0i64; sample_count];
    let mut index = 0usize;
    for entry in 0..entry_count {
        let offset = 8usize.checked_add(entry.checked_mul(8)?)?;
        let count = usize::try_from(read_u32_be(payload, offset)?).ok()?;
        let value_offset = offset.checked_add(4)?;
        let delta = if version == 1 {
            i64::from(read_i32_be(payload, value_offset)?)
        } else {
            i64::from(read_u32_be(payload, value_offset)?)
        };
        let next = index.checked_add(count)?;
        if next > sample_count {
            return None;
        }
        for slot in offsets.get_mut(index..next)? {
            *slot = delta;
        }
        index = next;
    }
    Some(offsets)
}

fn parse_stss(data: &[u8], start: usize, end: usize, sample_count: usize) -> Option<Vec<usize>> {
    let payload = data.get(start..end)?;
    if payload.len() < 8 || *payload.first()? != 0 {
        return None;
    }
    let entry_count = usize::try_from(read_u32_be(payload, 4)?).ok()?;
    let available = payload.len().checked_sub(8)? / 4;
    if entry_count > available {
        return None;
    }
    let mut sync_samples = Vec::new();
    sync_samples.try_reserve(entry_count).ok()?;
    for index in 0..entry_count {
        let offset = 8usize.checked_add(index.checked_mul(4)?)?;
        let number = usize::try_from(read_u32_be(payload, offset)?).ok()?;
        if !(1..=sample_count).contains(&number) {
            return None;
        }
        sync_samples.push(number - 1);
    }
    Some(sync_samples)
}

fn find_box(data: &[u8], start: usize, end: usize, kind: [u8; 4]) -> Option<BoxSpan> {
    let mut pos = start;
    while pos < end {
        let span = read_box(data, pos, end)?;
        if span.kind == kind {
            return Some(span);
        }
        pos = span.end;
    }
    None
}

fn read_i32_be(data: &[u8], offset: usize) -> Option<i32> {
    let end = offset.checked_add(4)?;
    let bytes: [u8; 4] = data.get(offset..end)?.try_into().ok()?;
    Some(i32::from_be_bytes(bytes))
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
    use std::path::{Path, PathBuf};

    use super::*;

    fn fixture(relative: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures").join(relative)
    }

    fn source(path: &Path) -> IoSource {
        match io::open(&io::Location::from_path(path)) {
            Ok(source) => source,
            Err(error) => panic!("opening fixture {}: {error}", path.display()),
        }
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
        assert_eq!(mkv_colour(source(&path), 1), Some(colour));
        assert_eq!(hdr(mkv_colour(source(&path), 1)), Some(Hdr::Pq));
    }

    #[test]
    fn a_non_hdr_matroska_track_is_not_hdr() {
        let path = fixture("av1/av1_10bit.mkv");
        assert_eq!(hdr(mkv_colour(source(&path), 1)), None);
    }

    #[test]
    fn mp4_rotation_comes_from_the_tkhd_matrix() {
        assert_eq!(
            mp4_rotation(source(&fixture("testsrc/rotated.mp4")), 1),
            Rotation::Clockwise270
        );
        assert_eq!(mp4_rotation(source(&fixture("testsrc/testsrc.mp4")), 1), Rotation::None);
        assert_eq!(
            mp4_rotation(source(&fixture("testsrc/rotated.mp4")), 99),
            Rotation::None
        );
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

    fn mdhd_v0(timescale: u32) -> Vec<u8> {
        let mut payload = vec![0u8; 24];
        payload[12..16].copy_from_slice(&timescale.to_be_bytes());
        boxed(b"mdhd", &payload)
    }

    fn mdhd_v1(timescale: u32) -> Vec<u8> {
        let mut payload = vec![0u8; 36];
        payload[0] = 1;
        payload[20..24].copy_from_slice(&timescale.to_be_bytes());
        boxed(b"mdhd", &payload)
    }

    fn stts_box(entries: &[(u32, u32)]) -> Vec<u8> {
        let mut payload = vec![0u8; 4];
        payload.extend_from_slice(&(entries.len() as u32).to_be_bytes());
        for &(count, delta) in entries {
            payload.extend_from_slice(&count.to_be_bytes());
            payload.extend_from_slice(&delta.to_be_bytes());
        }
        boxed(b"stts", &payload)
    }

    fn ctts_box(version: u8, entries: &[(u32, i32)]) -> Vec<u8> {
        let mut payload = vec![version, 0, 0, 0];
        payload.extend_from_slice(&(entries.len() as u32).to_be_bytes());
        for &(count, offset) in entries {
            payload.extend_from_slice(&count.to_be_bytes());
            if version == 1 {
                payload.extend_from_slice(&offset.to_be_bytes());
            } else {
                payload.extend_from_slice(&(offset as u32).to_be_bytes());
            }
        }
        boxed(b"ctts", &payload)
    }

    fn stss_box(numbers: &[u32]) -> Vec<u8> {
        let mut payload = vec![0u8; 4];
        payload.extend_from_slice(&(numbers.len() as u32).to_be_bytes());
        for &number in numbers {
            payload.extend_from_slice(&number.to_be_bytes());
        }
        boxed(b"stss", &payload)
    }

    fn synthetic_track(track_id: u32, timescale: u32, stbl_children: &[u8]) -> Vec<u8> {
        let stbl = boxed(b"stbl", stbl_children);
        let minf = boxed(b"minf", &stbl);
        let mut mdia_payload = mdhd_v0(timescale);
        mdia_payload.extend_from_slice(&minf);
        let mdia = boxed(b"mdia", &mdia_payload);
        let mut trak_payload = tkhd_v1(track_id, [0; 9]);
        trak_payload.extend_from_slice(&mdia);
        boxed(b"trak", &trak_payload)
    }

    fn display_ms(timeline: &Mp4Timeline) -> Vec<u64> {
        (0..timeline.sample_count())
            .filter_map(|index| timeline.display_nanos_for_sample(index))
            .map(|nanos| nanos / 1_000_000)
            .collect()
    }

    #[test]
    fn testsrc_mp4_timeline_normalizes_composition_times() {
        let Some(timeline) = mp4_timeline(source(&fixture("testsrc/testsrc.mp4")), 1) else {
            panic!("testsrc timeline");
        };
        assert_eq!(timeline.sample_count(), 10);
        assert_eq!(
            display_ms(&timeline),
            vec![0, 300, 100, 200, 400, 500, 900, 700, 600, 800]
        );
        assert_eq!(
            timeline.dts_ticks,
            (0..10).map(|index| index * 1024).collect::<Vec<_>>()
        );
        assert_eq!(timeline.display_nanos_for_dts_ticks(5120), Some(500_000_000));
        assert_eq!(timeline.display_nanos_for_dts_ticks(7168), Some(700_000_000));
        assert_eq!(
            timeline.keyframe_at_or_before(0),
            Some(Mp4Keyframe {
                sample_index: 0,
                dts_ticks: 0,
                display_nanos: 0,
            })
        );
        assert_eq!(
            timeline.keyframe_at_or_before(500_000_000),
            Some(Mp4Keyframe {
                sample_index: 5,
                dts_ticks: 5120,
                display_nanos: 500_000_000,
            })
        );
        assert_eq!(
            timeline.keyframe_at_or_before(700_000_000).map(|key| key.sample_index),
            Some(5)
        );
        assert_eq!(
            timeline
                .keyframe_at_or_before(2_000_000_000)
                .map(|key| key.sample_index),
            Some(5)
        );
        assert_eq!(timeline.average_rate(), FrameRate::new(10, 1));
        assert_eq!(mp4_timeline(source(&fixture("testsrc/testsrc.mp4")), 99), None);
    }

    #[test]
    fn vfr_mp4_timeline_uses_variable_stts_durations() {
        let Some(timeline) = mp4_timeline(source(&fixture("vfr/vfr.mp4")), 1) else {
            panic!("vfr timeline");
        };
        assert_eq!(timeline.sample_count(), 10);
        assert_eq!(
            display_ms(&timeline),
            vec![0, 300, 100, 200, 400, 500, 1300, 900, 700, 1100]
        );
        assert_eq!(
            timeline.dts_ticks,
            vec![0, 1024, 2048, 3072, 4096, 5120, 6144, 7168, 9216, 11264]
        );
        assert_eq!(timeline.display_nanos_for_dts_ticks(5120), Some(500_000_000));
        assert_eq!(timeline.display_nanos_for_dts_ticks(7168), Some(900_000_000));
        assert_eq!(timeline.display_nanos_for_dts_ticks(6144), Some(1_300_000_000));
        assert_eq!(
            timeline.keyframe_at_or_before(0),
            Some(Mp4Keyframe {
                sample_index: 0,
                dts_ticks: 0,
                display_nanos: 0,
            })
        );
        let expected = Some(Mp4Keyframe {
            sample_index: 5,
            dts_ticks: 5120,
            display_nanos: 500_000_000,
        });
        assert_eq!(timeline.keyframe_at_or_before(500_000_000), expected);
        assert_eq!(timeline.keyframe_at_or_before(550_000_000), expected);
        assert_eq!(timeline.keyframe_at_or_before(700_000_000), expected);
        assert_eq!(timeline.keyframe_at_or_before(1_500_000_000), expected);
        assert_eq!(timeline.average_rate(), FrameRate::new(25, 3));
    }

    #[test]
    fn stts_only_samples_are_all_sync_and_display_at_decode_time() {
        let children = stts_box(&[(3, 100)]);
        let moov = synthetic_track(1, 1000, &children);
        let Some(timeline) = timeline_in_moov(&moov, 1) else {
            panic!("synthetic timeline");
        };
        assert_eq!(timeline.sample_count(), 3);
        assert_eq!(timeline.dts_ticks, vec![0, 100, 200]);
        assert_eq!(timeline.display_nanos_for_sample(0), Some(0));
        assert_eq!(timeline.display_nanos_for_sample(1), Some(100_000_000));
        assert_eq!(timeline.display_nanos_for_sample(2), Some(200_000_000));
        assert_eq!(timeline.display_nanos_for_dts_ticks(100), Some(100_000_000));
        assert_eq!(timeline.display_nanos_for_dts_ticks(101), None);
        assert_eq!(timeline.display_nanos_for_dts_ticks(-1), None);
        assert_eq!(
            timeline.keyframe_at_or_before(150_000_000).map(|key| key.sample_index),
            Some(1)
        );
        assert_eq!(
            timeline
                .keyframe_at_or_before(1_000_000_000)
                .map(|key| key.sample_index),
            Some(2)
        );
        assert_eq!(timeline.average_rate(), FrameRate::new(10, 1));
    }

    #[test]
    fn ctts_version_one_offsets_are_signed() {
        let mut children = stts_box(&[(3, 100)]);
        children.extend_from_slice(&ctts_box(1, &[(2, -50), (1, 100)]));
        let moov = synthetic_track(1, 1000, &children);
        let Some(timeline) = timeline_in_moov(&moov, 1) else {
            panic!("signed ctts timeline");
        };
        assert_eq!(timeline.display_nanos_for_sample(0), Some(0));
        assert_eq!(timeline.display_nanos_for_sample(1), Some(100_000_000));
        assert_eq!(timeline.display_nanos_for_sample(2), Some(350_000_000));
        assert_eq!(timeline.display_nanos_for_dts_ticks(100), Some(100_000_000));
    }

    #[test]
    fn version_one_mdhd_timescale_is_read() {
        let stts = stts_box(&[(2, 500)]);
        let stbl = boxed(b"stbl", &stts);
        let minf = boxed(b"minf", &stbl);
        let mut mdia_payload = mdhd_v1(500);
        mdia_payload.extend_from_slice(&minf);
        let mdia = boxed(b"mdia", &mdia_payload);
        let mut trak_payload = tkhd_v1(1, [0; 9]);
        trak_payload.extend_from_slice(&mdia);
        let trak = boxed(b"trak", &trak_payload);
        let Some(timeline) = timeline_in_moov(&trak, 1) else {
            panic!("mdhd v1 timeline");
        };
        assert_eq!(timeline.dts_ticks, vec![0, 500]);
        assert_eq!(timeline.display_nanos_for_sample(1), Some(1_000_000_000));
    }

    #[test]
    fn malformed_mp4_timelines_are_rejected() {
        assert_eq!(timeline_in_moov(&[], 1), None);
        assert_eq!(timeline_in_moov(&[0u8; 64], 1), None);
        assert_eq!(timeline_in_moov(&[0xFF; 64], 1), None);
        assert_eq!(timeline_in_moov(b"garbage", 1), None);
        assert!(io::open(&io::Location::from_path(Path::new("no-such-file.mp4"))).is_err());

        let no_stts = synthetic_track(1, 1000, &stss_box(&[1]));
        assert_eq!(timeline_in_moov(&no_stts, 1), None);

        let mut truncated_stts = vec![0u8; 4];
        truncated_stts.extend_from_slice(&2u32.to_be_bytes());
        truncated_stts.extend_from_slice(&1u32.to_be_bytes());
        truncated_stts.extend_from_slice(&100u32.to_be_bytes());
        let truncated_stts = boxed(b"stts", &truncated_stts);
        let track = synthetic_track(1, 1000, &truncated_stts);
        assert_eq!(timeline_in_moov(&track, 1), None);

        let truncated_ctts = boxed(b"ctts", &[0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1]);
        let mut children = stts_box(&[(2, 100)]);
        children.extend_from_slice(&truncated_ctts);
        let track = synthetic_track(1, 1000, &children);
        assert_eq!(timeline_in_moov(&track, 1), None);

        let mut children = stts_box(&[(2, 100)]);
        children.extend_from_slice(&stss_box(&[0, 1]));
        let track = synthetic_track(1, 1000, &children);
        assert_eq!(timeline_in_moov(&track, 1), None);

        let mut children = stts_box(&[(2, 100)]);
        children.extend_from_slice(&stss_box(&[1, 3]));
        let track = synthetic_track(1, 1000, &children);
        assert_eq!(timeline_in_moov(&track, 1), None);

        let truncated_stss = boxed(b"stss", &[0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 1]);
        let mut children = stts_box(&[(2, 100)]);
        children.extend_from_slice(&truncated_stss);
        let track = synthetic_track(1, 1000, &children);
        assert_eq!(timeline_in_moov(&track, 1), None);

        let huge_stts = boxed(b"stts", &[0, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF]);
        let track = synthetic_track(1, 1000, &huge_stts);
        assert_eq!(timeline_in_moov(&track, 1), None);

        let huge_samples = boxed(b"stts", &[0, 0, 0, 0, 0, 0, 0, 1, 0xFF, 0xFF, 0xFF, 0xFF, 0, 0, 0, 1]);
        let track = synthetic_track(1, 1000, &huge_samples);
        assert_eq!(timeline_in_moov(&track, 1), None);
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
