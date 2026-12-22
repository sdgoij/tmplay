//! Matroska seek index and virtual cluster stream for the pure backend.
//!
//! Symphonia 0.6.1 stores raw Matroska cue times in segment ticks and converts
//! them as if they were nanoseconds, so clusters after the first seek to the
//! the wrong frame. This module reads the cue index itself and reopens a fresh
//! Symphonia reader over a synthetic stream that starts at the chosen cluster.

// The index diagnostics and cluster timestamps are also inspected by unit tests.
#![allow(dead_code)]

use std::io::{self, Read, Seek, SeekFrom};

use ::io as media_io;

use crate::types::IoSource;

use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;

use crate::error::MediaError;

const ID_EBML: u64 = 0x1A45_DFA3;
const ID_SEGMENT: u64 = 0x1853_8067;
const ID_SEEK_HEAD: u64 = 0x114D_9B74;
const ID_SEEK: u64 = 0x4DBB;
const ID_SEEK_ID: u64 = 0x53AB;
const ID_SEEK_POSITION: u64 = 0x53AC;
const ID_INFO: u64 = 0x1549_A966;
const ID_TIMESTAMP_SCALE: u64 = 0x002A_D7B1;
const ID_TRACKS: u64 = 0x1654_AE6B;
const ID_TAGS: u64 = 0x1254_C367;
const ID_ATTACHMENTS: u64 = 0x1941_A469;
const ID_CHAPTERS: u64 = 0x1043_A770;
const ID_CLUSTER: u64 = 0x1F43_B675;
const ID_CLUSTER_TIMESTAMP: u64 = 0xE7;
const ID_CUES: u64 = 0x1C53_BB6B;
const ID_CUE_POINT: u64 = 0xBB;
const ID_CUE_TIME: u64 = 0xB3;
const ID_CUE_TRACK_POSITIONS: u64 = 0xB7;
const ID_CUE_TRACK: u64 = 0xF7;
const ID_CUE_CLUSTER_POSITION: u64 = 0xF1;
const ID_CUE_RELATIVE_POSITION: u64 = 0xF0;

const DEFAULT_TIMESTAMP_SCALE: u64 = 1_000_000;
const MAX_DEFINITE_SEGMENT_SIZE: u64 = (1u64 << 56) - 1;

/// A cue point for the indexed track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MkvKeyframe {
    /// Cue point time in nanoseconds.
    pub time_ns: u64,
    /// Absolute file offset of the Cluster element.
    pub cluster_offset: u64,
    /// The Cluster's own Timestamp scaled to nanoseconds.
    pub cluster_timestamp_ns: u64,
}

/// The Matroska cue index for one track, sorted by time.
#[derive(Debug, Clone)]
pub(crate) struct MkvSeekIndex {
    track_id: u32,
    keyframes: Vec<MkvKeyframe>,
}

impl MkvSeekIndex {
    /// The last keyframe at or before `target_ns`, or the first keyframe when
    /// the target precedes the whole index.
    pub(crate) fn target_at_or_before(&self, target_ns: u64) -> Option<MkvKeyframe> {
        let mut chosen = None;
        for keyframe in &self.keyframes {
            if keyframe.time_ns <= target_ns {
                chosen = Some(*keyframe);
            } else {
                break;
            }
        }
        chosen.or_else(|| self.keyframes.first().copied())
    }
}

/// A fresh reader positioned at a Cluster and that Cluster's timestamp.
pub(crate) struct MkvAtCluster {
    pub reader: Box<dyn FormatReader>,
    pub cluster_timestamp_ns: u64,
}

#[derive(Debug, Clone, Copy)]
struct Header {
    id: u64,
    size: Option<u64>,
    header_len: u64,
}

#[derive(Debug, Clone, Copy)]
struct Container {
    ebml_end: u64,
    segment_data_start: u64,
    segment_end: Option<u64>,
}

#[derive(Debug, Clone, Copy)]
struct SliceHeader {
    id: u64,
    size: Option<u64>,
    header_len: usize,
}

/// Reads the cue index of `track_id` from a Matroska file.
///
/// Returns `None` when the file is malformed, has no Cues element, or has no
/// cue point for `track_id`.
pub(crate) fn mkv_seek_index(source: IoSource, track_id: u32) -> Option<MkvSeekIndex> {
    if !source.is_seekable() {
        return None;
    }
    let file_len = source.byte_len()?;
    let mut file = source;
    let container = parse_container(&mut file, file_len)?;
    let scan_limit = container.segment_end.map_or(file_len, |end| end.min(file_len));
    if container.segment_data_start > scan_limit {
        return None;
    }

    let mut timestamp_scale = DEFAULT_TIMESTAMP_SCALE;
    let mut cue_positions = Vec::new();
    let mut direct_cues_offset = None;

    let mut pos = container.segment_data_start;
    while pos < scan_limit {
        let Ok(Some(header)) = read_header_at(&mut file, pos) else {
            break;
        };
        if header.id == ID_CLUSTER {
            break;
        }
        let Some(size) = header.size else {
            break;
        };
        let Some(data_start) = pos.checked_add(header.header_len) else {
            break;
        };
        let Some(end) = data_start.checked_add(size) else {
            break;
        };
        if end > scan_limit || end <= pos {
            break;
        }
        match header.id {
            ID_INFO => {
                if let Ok(payload) = read_bytes_at(&mut file, data_start, size)
                    && let Some(scale) = parse_timestamp_scale(&payload)
                {
                    timestamp_scale = scale;
                }
            }
            ID_SEEK_HEAD => {
                if let Ok(payload) = read_bytes_at(&mut file, data_start, size) {
                    let _ = parse_seek_head(&payload, &mut cue_positions);
                }
            }
            ID_CUES => {
                direct_cues_offset = Some(pos);
                break;
            }
            _ => {}
        }
        pos = end;
    }

    let mut cues_offset = None;
    for relative in cue_positions {
        let Some(absolute) = container.segment_data_start.checked_add(relative) else {
            continue;
        };
        if absolute < scan_limit && is_cues_at(&mut file, absolute) {
            cues_offset = Some(absolute);
            break;
        }
    }
    if cues_offset.is_none()
        && let Some(direct) = direct_cues_offset
        && is_cues_at(&mut file, direct)
    {
        cues_offset = Some(direct);
    }
    if cues_offset.is_none() {
        cues_offset = scan_for_cues(
            &mut file,
            container.segment_data_start,
            scan_limit,
            &mut timestamp_scale,
        );
    }
    let cues_offset = cues_offset?;

    let cues_header = read_header_at(&mut file, cues_offset).ok()??;
    if cues_header.id != ID_CUES {
        return None;
    }
    let cues_size = cues_header.size?;
    let cues_data_start = cues_offset.checked_add(cues_header.header_len)?;
    let cues_end = cues_data_start.checked_add(cues_size)?;
    if cues_end > scan_limit {
        return None;
    }
    let payload = read_bytes_at(&mut file, cues_data_start, cues_size).ok()?;
    let mut keyframes = parse_cues(
        &payload,
        track_id,
        timestamp_scale,
        container.segment_data_start,
        &mut file,
        file_len,
    )?;
    keyframes.sort_by_key(|keyframe| keyframe.time_ns);
    keyframes.dedup();
    if keyframes.is_empty() {
        return None;
    }
    Some(MkvSeekIndex { track_id, keyframes })
}

/// Opens a fresh Symphonia reader over a virtual Matroska stream beginning at
/// `cluster_offset`.
pub(crate) fn open_mkv_at_cluster(
    source: IoSource,
    location: &media_io::Location,
    cluster_offset: u64,
) -> Result<MkvAtCluster, MediaError> {
    if !source.is_seekable() {
        return Err(open_error(location, "the media source is not seekable"));
    }
    let file_len = source
        .byte_len()
        .ok_or_else(|| open_error(location, "the media source has no byte length"))?;
    let mut file = source;
    let container =
        parse_container(&mut file, file_len).ok_or_else(|| open_error(location, "malformed Matroska header"))?;

    let ebml_raw =
        read_bytes_at(&mut file, 0, container.ebml_end).map_err(|error| open_error(location, error.to_string()))?;

    let scan_limit = container.segment_end.map_or(file_len, |end| end.min(file_len));
    if container.segment_data_start > scan_limit {
        return Err(open_error(location, "malformed Matroska segment"));
    }

    let mut pre_bytes = Vec::new();
    let mut timestamp_scale = DEFAULT_TIMESTAMP_SCALE;
    let mut saw_tracks = false;

    let mut pos = container.segment_data_start;
    while pos < scan_limit {
        let header = read_header_at(&mut file, pos)
            .map_err(|error| open_error(location, error.to_string()))?
            .ok_or_else(|| open_error(location, "truncated Matroska element"))?;
        if header.id == ID_CLUSTER {
            break;
        }
        let size = header
            .size
            .ok_or_else(|| open_error(location, "unsupported unknown-size Matroska element"))?;
        let data_start = pos
            .checked_add(header.header_len)
            .ok_or_else(|| open_error(location, "Matroska element offset overflow"))?;
        let end = data_start
            .checked_add(size)
            .ok_or_else(|| open_error(location, "Matroska element size overflow"))?;
        if end > scan_limit || end <= pos {
            return Err(open_error(location, "truncated Matroska element"));
        }
        if is_metadata_element(header.id) {
            let raw_len = header
                .header_len
                .checked_add(size)
                .ok_or_else(|| open_error(location, "Matroska element size overflow"))?;
            let raw =
                read_bytes_at(&mut file, pos, raw_len).map_err(|error| open_error(location, error.to_string()))?;
            if header.id == ID_INFO {
                let header_len = usize::try_from(header.header_len)
                    .map_err(|_| open_error(location, "Matroska element header too large"))?;
                if let Some(payload) = raw.get(header_len..)
                    && let Some(scale) = parse_timestamp_scale(payload)
                {
                    timestamp_scale = scale;
                }
            } else if header.id == ID_TRACKS {
                saw_tracks = true;
            }
            pre_bytes.extend_from_slice(&raw);
        }
        pos = end;
    }
    if !saw_tracks {
        return Err(open_error(location, "Matroska file has no Tracks element"));
    }

    if cluster_offset >= file_len {
        return Err(open_error(location, "cluster offset is past end of file"));
    }
    let cluster_header = read_header_at(&mut file, cluster_offset)
        .map_err(|error| open_error(location, error.to_string()))?
        .ok_or_else(|| open_error(location, "truncated Matroska cluster"))?;
    if cluster_header.id != ID_CLUSTER {
        return Err(open_error(location, "offset is not a Matroska cluster"));
    }
    let cluster_data_start = cluster_offset
        .checked_add(cluster_header.header_len)
        .ok_or_else(|| open_error(location, "Matroska cluster offset overflow"))?;
    let cluster_limit = match cluster_header.size {
        Some(size) => {
            let end = cluster_data_start
                .checked_add(size)
                .ok_or_else(|| open_error(location, "Matroska cluster size overflow"))?;
            if end > file_len {
                return Err(open_error(location, "truncated Matroska cluster"));
            }
            end
        }
        None => file_len,
    };

    let mut cluster_ticks = None;
    let mut child_pos = cluster_data_start;
    while child_pos < cluster_limit {
        let child = read_header_at(&mut file, child_pos)
            .map_err(|error| open_error(location, error.to_string()))?
            .ok_or_else(|| open_error(location, "truncated Matroska cluster child"))?;
        let child_size = child
            .size
            .ok_or_else(|| open_error(location, "unsupported unknown-size cluster child"))?;
        let child_data = child_pos
            .checked_add(child.header_len)
            .ok_or_else(|| open_error(location, "Matroska cluster child offset overflow"))?;
        let child_end = child_data
            .checked_add(child_size)
            .ok_or_else(|| open_error(location, "Matroska cluster child size overflow"))?;
        if child_end > cluster_limit {
            return Err(open_error(location, "truncated Matroska cluster child"));
        }
        if child.id == ID_CLUSTER_TIMESTAMP {
            let raw = read_uint_at(&mut file, child_data, child_size)
                .map_err(|error| open_error(location, error.to_string()))?;
            cluster_ticks = Some(raw);
            break;
        }
        child_pos = child_end;
    }
    let cluster_ticks = cluster_ticks.ok_or_else(|| open_error(location, "Matroska cluster has no Timestamp"))?;
    let cluster_timestamp_ns = cluster_ticks
        .checked_mul(timestamp_scale)
        .ok_or_else(|| open_error(location, "Matroska cluster timestamp overflow"))?;

    let tail_len = file_len
        .checked_sub(cluster_offset)
        .ok_or_else(|| open_error(location, "cluster offset is past end of file"))?;
    let pre_len = u64::try_from(pre_bytes.len()).map_err(|_| open_error(location, "Matroska metadata too large"))?;
    let segment_size = pre_len
        .checked_add(tail_len)
        .ok_or_else(|| open_error(location, "Matroska segment size overflow"))?;
    if segment_size >= MAX_DEFINITE_SEGMENT_SIZE {
        return Err(open_error(location, "Matroska segment is too large"));
    }

    let mut prefix = Vec::with_capacity(ebml_raw.len().saturating_add(12).saturating_add(pre_bytes.len()));
    prefix.extend_from_slice(&ebml_raw);
    prefix.extend_from_slice(&[0x18, 0x53, 0x80, 0x67]);
    let mut size_bytes = [0u8; 8];
    size_bytes[0] = 0x01;
    size_bytes[1..8].copy_from_slice(&segment_size.to_be_bytes()[1..8]);
    prefix.extend_from_slice(&size_bytes);
    prefix.extend_from_slice(&pre_bytes);

    let prefix_len = u64::try_from(prefix.len()).map_err(|_| open_error(location, "Matroska prefix too large"))?;
    let virtual_len = prefix_len
        .checked_add(tail_len)
        .ok_or_else(|| open_error(location, "Matroska stream length overflow"))?;
    let virtual_mkv = VirtualMkv {
        file,
        prefix,
        tail_offset: cluster_offset,
        pos: 0,
        len: virtual_len,
        file_pos: None,
    };
    let source = MediaSourceStream::new(Box::new(virtual_mkv), Default::default());
    let mut hint = Hint::new();
    hint.with_extension("mkv");
    let reader = symphonia::default::get_probe()
        .probe(&hint, source, FormatOptions::default(), MetadataOptions::default())
        .map_err(|error| open_error(location, error.to_string()))?;
    Ok(MkvAtCluster {
        reader,
        cluster_timestamp_ns,
    })
}

fn open_error(location: &media_io::Location, message: impl Into<String>) -> MediaError {
    MediaError::Open {
        location: location.clone(),
        message: message.into(),
    }
}

fn parse_container(file: &mut IoSource, file_len: u64) -> Option<Container> {
    if file_len == 0 {
        return None;
    }
    let ebml = read_header_at(file, 0).ok()??;
    if ebml.id != ID_EBML {
        return None;
    }
    let ebml_end = ebml.header_len.checked_add(ebml.size?)?;
    if ebml_end > file_len {
        return None;
    }
    let segment = read_header_at(file, ebml_end).ok()??;
    if segment.id != ID_SEGMENT {
        return None;
    }
    let segment_data_start = ebml_end.checked_add(segment.header_len)?;
    if segment_data_start > file_len {
        return None;
    }
    let segment_end = match segment.size {
        Some(size) => Some(segment_data_start.checked_add(size)?),
        None => None,
    };
    Some(Container {
        ebml_end,
        segment_data_start,
        segment_end,
    })
}

fn is_metadata_element(id: u64) -> bool {
    matches!(id, ID_INFO | ID_TRACKS | ID_TAGS | ID_ATTACHMENTS | ID_CHAPTERS)
}

fn is_top_level_id(id: u64) -> bool {
    matches!(
        id,
        ID_SEEK_HEAD | ID_INFO | ID_TRACKS | ID_TAGS | ID_ATTACHMENTS | ID_CHAPTERS | ID_CLUSTER | ID_CUES
    )
}

fn is_cues_at(file: &mut IoSource, offset: u64) -> bool {
    match read_header_at(file, offset) {
        Ok(Some(header)) => header.id == ID_CUES && header.size.is_some(),
        _ => false,
    }
}

fn scan_for_cues(
    file: &mut IoSource,
    segment_data_start: u64,
    scan_limit: u64,
    timestamp_scale: &mut u64,
) -> Option<u64> {
    let mut pos = segment_data_start;
    while pos < scan_limit {
        let header = read_header_at(file, pos).ok()??;
        let data_start = pos.checked_add(header.header_len)?;
        if header.id == ID_CUES {
            return Some(pos);
        }
        let end = match header.size {
            Some(size) => {
                let end = data_start.checked_add(size)?;
                if end > scan_limit || end <= pos {
                    return None;
                }
                if header.id == ID_INFO
                    && let Ok(payload) = read_bytes_at(file, data_start, size)
                    && let Some(scale) = parse_timestamp_scale(&payload)
                {
                    *timestamp_scale = scale;
                }
                end
            }
            None if header.id == ID_CLUSTER => skip_unknown_cluster(file, data_start, scan_limit)?,
            None => return None,
        };
        if end <= pos || end > scan_limit {
            return None;
        }
        pos = end;
    }
    None
}

fn skip_unknown_cluster(file: &mut IoSource, start: u64, limit: u64) -> Option<u64> {
    let mut pos = start;
    while pos < limit {
        let header = read_header_at(file, pos).ok()??;
        if is_top_level_id(header.id) {
            return Some(pos);
        }
        let data_start = pos.checked_add(header.header_len)?;
        let size = header.size?;
        let end = data_start.checked_add(size)?;
        if end > limit || end <= pos {
            return None;
        }
        pos = end;
    }
    Some(limit)
}

fn parse_cues(
    payload: &[u8],
    track_id: u32,
    timestamp_scale: u64,
    segment_data_start: u64,
    file: &mut IoSource,
    file_len: u64,
) -> Option<Vec<MkvKeyframe>> {
    let limit = payload.len();
    let mut pos = 0usize;
    let mut keyframes = Vec::new();
    while pos < limit {
        let (header, start, end) = slice_child(payload, pos, limit)?;
        if header.id == ID_CUE_POINT
            && let Some(keyframe) = parse_cue_point(
                payload.get(start..end)?,
                track_id,
                timestamp_scale,
                segment_data_start,
                file,
                file_len,
            )
        {
            keyframes.push(keyframe);
        }
        pos = end;
    }
    Some(keyframes)
}

fn parse_cue_point(
    data: &[u8],
    track_id: u32,
    timestamp_scale: u64,
    segment_data_start: u64,
    file: &mut IoSource,
    file_len: u64,
) -> Option<MkvKeyframe> {
    let limit = data.len();
    let mut pos = 0usize;
    let mut time_ticks = None;
    let mut cluster_relative = None;
    while pos < limit {
        let (header, start, end) = slice_child(data, pos, limit)?;
        let child = data.get(start..end)?;
        match header.id {
            ID_CUE_TIME => time_ticks = Some(parse_uint_slice(data, start, end)?),
            ID_CUE_TRACK_POSITIONS => {
                if let Some(cluster_pos) = parse_cue_track_positions(child, track_id) {
                    cluster_relative = Some(cluster_pos);
                }
            }
            ID_CUE_RELATIVE_POSITION => {}
            _ => {}
        }
        pos = end;
    }
    let time_ticks = time_ticks?;
    let cluster_relative = cluster_relative?;
    let time_ns = time_ticks.checked_mul(timestamp_scale)?;
    let cluster_offset = segment_data_start.checked_add(cluster_relative)?;
    let cluster_timestamp_ns = read_cluster_timestamp_ns(file, file_len, cluster_offset, timestamp_scale, time_ns)?;
    Some(MkvKeyframe {
        time_ns,
        cluster_offset,
        cluster_timestamp_ns,
    })
}

fn parse_cue_track_positions(data: &[u8], track_id: u32) -> Option<u64> {
    let limit = data.len();
    let mut pos = 0usize;
    let mut track = None;
    let mut cluster_position = None;
    while pos < limit {
        let (header, start, end) = slice_child(data, pos, limit)?;
        match header.id {
            ID_CUE_TRACK => track = parse_uint_slice(data, start, end),
            ID_CUE_CLUSTER_POSITION => cluster_position = parse_uint_slice(data, start, end),
            _ => {}
        }
        pos = end;
    }
    if track == Some(u64::from(track_id)) {
        cluster_position
    } else {
        None
    }
}

fn read_cluster_timestamp_ns(
    file: &mut IoSource,
    file_len: u64,
    cluster_offset: u64,
    timestamp_scale: u64,
    fallback_ns: u64,
) -> Option<u64> {
    if cluster_offset >= file_len {
        return None;
    }
    let header = read_header_at(file, cluster_offset).ok()??;
    if header.id != ID_CLUSTER {
        return None;
    }
    let data_start = cluster_offset.checked_add(header.header_len)?;
    let limit = match header.size {
        Some(size) => {
            let end = data_start.checked_add(size)?;
            if end > file_len {
                return None;
            }
            end
        }
        None => file_len,
    };
    let mut pos = data_start;
    while pos < limit {
        let child = read_header_at(file, pos).ok()??;
        let child_size = child.size?;
        let child_data = pos.checked_add(child.header_len)?;
        let child_end = child_data.checked_add(child_size)?;
        if child_end > limit {
            return None;
        }
        if child.id == ID_CLUSTER_TIMESTAMP {
            let raw = read_uint_at(file, child_data, child_size).ok()?;
            return Some(raw.checked_mul(timestamp_scale).unwrap_or(fallback_ns));
        }
        pos = child_end;
    }
    Some(fallback_ns)
}

fn parse_timestamp_scale(payload: &[u8]) -> Option<u64> {
    let limit = payload.len();
    let mut pos = 0usize;
    let mut scale = None;
    while pos < limit {
        let (header, start, end) = slice_child(payload, pos, limit)?;
        if header.id == ID_TIMESTAMP_SCALE {
            scale = Some(parse_uint_slice(payload, start, end)?);
        }
        pos = end;
    }
    scale
}

fn parse_seek_head(payload: &[u8], cue_positions: &mut Vec<u64>) -> Option<()> {
    let limit = payload.len();
    let mut pos = 0usize;
    while pos < limit {
        let (header, start, end) = slice_child(payload, pos, limit)?;
        if header.id == ID_SEEK {
            parse_seek(payload.get(start..end)?, cue_positions)?;
        }
        pos = end;
    }
    Some(())
}

fn parse_seek(payload: &[u8], cue_positions: &mut Vec<u64>) -> Option<()> {
    let limit = payload.len();
    let mut pos = 0usize;
    let mut seek_id = None;
    let mut seek_position = None;
    while pos < limit {
        let (header, start, end) = slice_child(payload, pos, limit)?;
        match header.id {
            ID_SEEK_ID => seek_id = parse_uint_slice(payload, start, end),
            ID_SEEK_POSITION => seek_position = parse_uint_slice(payload, start, end),
            _ => {}
        }
        pos = end;
    }
    if seek_id == Some(ID_CUES)
        && let Some(position) = seek_position
    {
        cue_positions.push(position);
    }
    Some(())
}

fn parse_uint_slice(data: &[u8], start: usize, end: usize) -> Option<u64> {
    if start > end || end > data.len() {
        return None;
    }
    let len = end - start;
    if len > 8 {
        return None;
    }
    let mut value = 0u64;
    for &byte in data.get(start..end)? {
        value = (value << 8) | u64::from(byte);
    }
    Some(value)
}

fn slice_child(data: &[u8], pos: usize, limit: usize) -> Option<(SliceHeader, usize, usize)> {
    let header = read_slice_header(data, pos, limit)?;
    let start = pos.checked_add(header.header_len)?;
    let end = slice_payload_end(&header, start, limit)?;
    Some((header, start, end))
}

fn read_slice_header(data: &[u8], pos: usize, limit: usize) -> Option<SliceHeader> {
    if limit > data.len() {
        return None;
    }
    let (id, id_len) = parse_slice_id(data, pos, limit)?;
    let size_pos = pos.checked_add(id_len)?;
    let (size, size_len) = parse_slice_size(data, size_pos, limit)?;
    let header_len = id_len.checked_add(size_len)?;
    Some(SliceHeader { id, size, header_len })
}

fn slice_payload_end(header: &SliceHeader, payload_start: usize, limit: usize) -> Option<usize> {
    let size = usize::try_from(header.size?).ok()?;
    let end = payload_start.checked_add(size)?;
    if end > limit { None } else { Some(end) }
}

fn parse_slice_id(data: &[u8], pos: usize, limit: usize) -> Option<(u64, usize)> {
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
    Some((value, len))
}

fn parse_slice_size(data: &[u8], pos: usize, limit: usize) -> Option<(Option<u64>, usize)> {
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
    let rest_start = pos.checked_add(1)?;
    for &byte in data.get(rest_start..end)? {
        value = (value << 8) | u64::from(byte);
    }
    let unknown = (1u64 << (7 * len)) - 1;
    let size = if value == unknown { None } else { Some(value) };
    Some((size, len))
}

fn read_header_at(file: &mut IoSource, offset: u64) -> io::Result<Option<Header>> {
    file.seek(SeekFrom::Start(offset))?;
    read_header(file)
}

fn read_header<R: Read>(reader: &mut R) -> io::Result<Option<Header>> {
    let Some((id, id_len)) = read_id(reader)? else {
        return Ok(None);
    };
    let (size, size_len) = read_size(reader)?;
    Ok(Some(Header {
        id,
        size,
        header_len: u64::from(id_len) + u64::from(size_len),
    }))
}

fn read_id<R: Read>(reader: &mut R) -> io::Result<Option<(u64, u8)>> {
    let mut first = [0u8; 1];
    loop {
        match reader.read(&mut first) {
            Ok(0) => return Ok(None),
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    let marker = first[0];
    if marker == 0 {
        return Err(invalid_data("Matroska element ID is zero"));
    }
    let len = (marker.leading_zeros() as usize) + 1;
    if len > 4 {
        return Err(invalid_data("Matroska element ID is too long"));
    }
    let mut value = u64::from(marker);
    if len > 1 {
        let mut rest = [0u8; 3];
        let tail = rest
            .get_mut(..len - 1)
            .ok_or_else(|| invalid_data("Matroska element ID is too long"))?;
        reader.read_exact(tail)?;
        for &byte in tail.iter() {
            value = (value << 8) | u64::from(byte);
        }
    }
    Ok(Some((value, len as u8)))
}

fn read_size<R: Read>(reader: &mut R) -> io::Result<(Option<u64>, u8)> {
    let mut first = [0u8; 1];
    reader.read_exact(&mut first)?;
    let marker = first[0];
    if marker == 0 {
        return Err(invalid_data("Matroska element size is zero"));
    }
    let len = (marker.leading_zeros() as usize) + 1;
    if len > 8 {
        return Err(invalid_data("Matroska element size is too long"));
    }
    let mask = (0x80u8 >> (len - 1)) - 1;
    let mut value = u64::from(marker & mask);
    if len > 1 {
        let mut rest = [0u8; 7];
        let tail = rest
            .get_mut(..len - 1)
            .ok_or_else(|| invalid_data("Matroska element size is too long"))?;
        reader.read_exact(tail)?;
        for &byte in tail.iter() {
            value = (value << 8) | u64::from(byte);
        }
    }
    let unknown = (1u64 << (7 * len)) - 1;
    let size = if value == unknown { None } else { Some(value) };
    Ok((size, len as u8))
}

fn read_bytes_at(file: &mut IoSource, offset: u64, len: u64) -> io::Result<Vec<u8>> {
    let len = usize::try_from(len).map_err(|_| invalid_data("Matroska element is too large"))?;
    let mut data = vec![0u8; len];
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(&mut data)?;
    Ok(data)
}

fn read_uint_at(file: &mut IoSource, offset: u64, len: u64) -> io::Result<u64> {
    if len > 8 {
        return Err(invalid_data("Matroska integer is too long"));
    }
    let len = usize::try_from(len).map_err(|_| invalid_data("Matroska integer is too long"))?;
    let mut buffer = [0u8; 8];
    let slice = buffer
        .get_mut(..len)
        .ok_or_else(|| invalid_data("Matroska integer is too long"))?;
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(slice)?;
    let mut value = 0u64;
    for &byte in slice.iter() {
        value = (value << 8) | u64::from(byte);
    }
    Ok(value)
}

fn invalid_data(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

struct VirtualMkv {
    file: IoSource,
    /// Unknown until the first tail read establishes the underlying cursor.
    file_pos: Option<u64>,
    prefix: Vec<u8>,
    tail_offset: u64,
    pos: u64,
    len: u64,
}

impl Read for VirtualMkv {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.pos >= self.len {
            return Ok(0);
        }
        let prefix_len =
            u64::try_from(self.prefix.len()).map_err(|_| invalid_data("synthetic Matroska prefix is too large"))?;
        let mut written = 0usize;
        if self.pos < prefix_len {
            let prefix_pos =
                usize::try_from(self.pos).map_err(|_| invalid_data("synthetic Matroska position is too large"))?;
            let available = self.prefix.len().saturating_sub(prefix_pos);
            let take = available.min(buf.len());
            if take > 0 {
                buf[..take].copy_from_slice(&self.prefix[prefix_pos..prefix_pos + take]);
                self.pos += take as u64;
                written += take;
            }
        }
        if written < buf.len() && self.pos < self.len {
            let tail_pos = self
                .pos
                .checked_sub(prefix_len)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid synthetic stream position"))?;
            let remaining = self.len.saturating_sub(self.pos);
            let max_take = buf.len() - written;
            let remaining_usize = usize::try_from(remaining).unwrap_or(usize::MAX);
            let take = max_take.min(remaining_usize);
            if take > 0 {
                let file_offset = self
                    .tail_offset
                    .checked_add(tail_pos)
                    .ok_or_else(|| invalid_data("synthetic Matroska offset overflow"))?;
                if self.file_pos != Some(file_offset) {
                    self.file_pos = Some(self.file.seek(SeekFrom::Start(file_offset))?);
                }
                let read = self.file.read(&mut buf[written..written + take])?;
                let file_pos = self.file_pos.unwrap_or(file_offset);
                self.file_pos = Some(file_pos + read as u64);
                self.pos += read as u64;
                written += read;
            }
        }
        Ok(written)
    }
}

impl Seek for VirtualMkv {
    fn seek(&mut self, whence: SeekFrom) -> io::Result<u64> {
        let target = match whence {
            SeekFrom::Start(offset) => i128::from(offset),
            SeekFrom::Current(offset) => i128::from(self.pos) + i128::from(offset),
            SeekFrom::End(offset) => i128::from(self.len) + i128::from(offset),
        };
        if target < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot seek before start of stream",
            ));
        }
        let position =
            u64::try_from(target).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "seek position overflow"))?;
        self.pos = position;
        Ok(position)
    }
}

impl MediaSource for VirtualMkv {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.len)
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use std::io::Cursor;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use symphonia::core::units::TimeBase;

    use super::*;

    #[derive(Debug, PartialEq, Eq)]
    struct PacketRecord {
        track_id: u32,
        pts: i64,
        dur: u64,
        data: Vec<u8>,
    }

    #[derive(Debug, PartialEq, Eq)]
    struct FormatShape {
        tracks: Vec<(u32, Option<TimeBase>)>,
        time_base: Option<TimeBase>,
        duration: Option<u64>,
    }

    struct TestSource {
        cursor: Cursor<Vec<u8>>,
        seekable: bool,
        len: Option<u64>,
        seek_count: Arc<AtomicUsize>,
    }

    impl std::io::Read for TestSource {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            std::io::Read::read(&mut self.cursor, buffer)
        }
    }

    impl std::io::Seek for TestSource {
        fn seek(&mut self, whence: std::io::SeekFrom) -> std::io::Result<u64> {
            self.seek_count.fetch_add(1, Ordering::Relaxed);
            std::io::Seek::seek(&mut self.cursor, whence)
        }
    }

    impl media_io::MediaSource for TestSource {
        fn byte_len(&self) -> Option<u64> {
            self.len
        }

        fn is_seekable(&self) -> bool {
            self.seekable
        }

        fn stats(&self) -> media_io::IoStats {
            media_io::IoStats::default()
        }

        fn reopen(&self) -> Option<IoSource> {
            None
        }
    }

    fn fixture(relative: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures").join(relative)
    }

    fn source(path: &Path) -> IoSource {
        match media_io::open(&media_io::Location::from_path(path)) {
            Ok(source) => source,
            Err(error) => panic!("opening fixture {}: {error}", path.display()),
        }
    }

    fn seek_index(path: &Path, track_id: u32) -> Option<MkvSeekIndex> {
        mkv_seek_index(source(path), track_id)
    }

    fn open_cluster(path: &Path, offset: u64) -> Result<MkvAtCluster, MediaError> {
        open_mkv_at_cluster(source(path), &media_io::Location::from_path(path), offset)
    }

    fn open_fixture(path: &Path) -> Box<dyn FormatReader> {
        let source = source(path);
        let source = MediaSourceStream::new(Box::new(crate::pure::SymphoniaSource(source)), Default::default());
        let mut hint = Hint::new();
        hint.with_extension("mkv");
        match symphonia::default::get_probe().probe(&hint, source, FormatOptions::default(), MetadataOptions::default())
        {
            Ok(reader) => reader,
            Err(error) => panic!("probing fixture {}: {error}", path.display()),
        }
    }

    fn shape(reader: &dyn FormatReader) -> FormatShape {
        let media_info = reader.media_info();
        FormatShape {
            tracks: reader
                .tracks()
                .iter()
                .map(|track| (track.id, track.time_base))
                .collect(),
            time_base: media_info.time_base,
            duration: media_info.duration.map(|duration| duration.get()),
        }
    }

    fn collect_packets(reader: &mut dyn FormatReader) -> Vec<PacketRecord> {
        let mut packets = Vec::new();
        loop {
            match reader.next_packet() {
                Ok(Some(packet)) => packets.push(PacketRecord {
                    track_id: packet.track_id,
                    pts: packet.pts.get(),
                    dur: packet.dur.get(),
                    data: packet.data.to_vec(),
                }),
                Ok(None) => break,
                Err(error) => panic!("reading packets failed: {error}"),
            }
        }
        packets
    }

    fn temp_path(name: &str) -> PathBuf {
        let pid = std::process::id();
        let mut path = std::env::temp_dir();
        path.push(format!("tmplay-mkv-{pid}-{name}.mkv"));
        path
    }

    fn assert_rejected(name: &str, bytes: &[u8]) {
        let path = temp_path(name);
        assert!(std::fs::write(&path, bytes).is_ok(), "writing temporary input");
        assert!(seek_index(&path, 1).is_none());
        assert!(open_cluster(&path, 0).is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn virtual_stream_seeks_only_when_the_tail_cursor_changes() {
        let seeks = Arc::new(AtomicUsize::new(0));
        let tail = b"tail bytes".to_vec();
        let source: IoSource = Box::new(TestSource {
            cursor: Cursor::new(tail.clone()),
            seekable: true,
            len: Some(tail.len() as u64),
            seek_count: Arc::clone(&seeks),
        });
        let prefix = b"pre".to_vec();
        let len = (prefix.len() + tail.len()) as u64;
        let mut stream = VirtualMkv {
            file: source,
            file_pos: None,
            prefix,
            tail_offset: 0,
            pos: 0,
            len,
        };

        let mut bytes = Vec::new();
        let mut buffer = [0u8; 2];
        loop {
            let read = stream.read(&mut buffer).expect("reading the virtual stream");
            if read == 0 {
                break;
            }
            bytes.extend_from_slice(&buffer[..read]);
        }
        assert_eq!(bytes, b"pretail bytes");
        assert_eq!(seeks.load(Ordering::Relaxed), 1);

        stream.seek(SeekFrom::Start(3)).expect("seeking the virtual stream");
        let mut byte = [0u8; 1];
        stream.read_exact(&mut byte).expect("reading the first tail byte");
        assert_eq!(byte[0], b't');
        assert_eq!(seeks.load(Ordering::Relaxed), 2);
        stream.read_exact(&mut byte).expect("reading the next tail byte");
        assert_eq!(byte[0], b'a');
        assert_eq!(seeks.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn vp9_seek_index_lists_cues_and_picks_clusters() {
        let path = fixture("vp9/vp9_10bit.mkv");
        let Some(index) = seek_index(&path, 1) else {
            panic!("vp9 seek index");
        };
        assert_eq!(index.track_id, 1);
        assert_eq!(index.keyframes.len(), 2);
        let Some(first) = index.keyframes.first() else {
            panic!("first vp9 keyframe");
        };
        assert_eq!(first.time_ns, 0);
        assert_eq!(first.cluster_offset, 528);
        assert_eq!(first.cluster_timestamp_ns, 0);
        let Some(second) = index.keyframes.get(1) else {
            panic!("second vp9 keyframe");
        };
        assert_eq!(second.time_ns, 500_000_000);
        assert_eq!(second.cluster_offset, 6303);
        assert_eq!(second.cluster_timestamp_ns, 500_000_000);

        let Some(at_zero) = index.target_at_or_before(0) else {
            panic!("target at zero");
        };
        assert_eq!(at_zero.cluster_offset, 528);
        assert_eq!(at_zero.time_ns, 0);
        let Some(at_500) = index.target_at_or_before(500_000_000) else {
            panic!("target at 500ms");
        };
        assert_eq!(at_500.cluster_offset, 6303);
        assert_eq!(at_500.time_ns, 500_000_000);
        let Some(at_700) = index.target_at_or_before(700_000_000) else {
            panic!("target at 700ms");
        };
        assert_eq!(at_700.cluster_offset, 6303);
        let Some(at_10s) = index.target_at_or_before(10_000_000_000) else {
            panic!("target at 10s");
        };
        assert_eq!(at_10s.cluster_offset, 6303);
    }

    #[test]
    fn av1_and_hevc_cues_share_one_cluster() {
        let av1 = fixture("av1/av1_10bit.mkv");
        let Some(av1_index) = seek_index(&av1, 1) else {
            panic!("av1 seek index");
        };
        assert_eq!(av1_index.keyframes.len(), 2);
        for keyframe in &av1_index.keyframes {
            assert_eq!(keyframe.cluster_offset, 550);
            assert_eq!(keyframe.cluster_timestamp_ns, 0);
        }
        let Some(av1_target) = av1_index.target_at_or_before(500_000_000) else {
            panic!("av1 target at 500ms");
        };
        assert_eq!(av1_target.cluster_offset, 550);
        assert_eq!(av1_target.time_ns, 500_000_000);

        let hevc = fixture("hevc/hevc_10bit.mkv");
        let Some(hevc_index) = seek_index(&hevc, 1) else {
            panic!("hevc seek index");
        };
        assert_eq!(hevc_index.keyframes.len(), 2);
        for keyframe in &hevc_index.keyframes {
            assert_eq!(keyframe.cluster_offset, 2988);
            assert_eq!(keyframe.cluster_timestamp_ns, 0);
        }
        let Some(hevc_target) = hevc_index.target_at_or_before(500_000_000) else {
            panic!("hevc target at 500ms");
        };
        assert_eq!(hevc_target.cluster_offset, 2988);
        assert_eq!(hevc_target.time_ns, 500_000_000);
    }

    #[test]
    fn vp9_virtual_stream_starts_at_second_cluster() {
        let path = fixture("vp9/vp9_10bit.mkv");
        let mut original_reader = open_fixture(&path);
        let original_shape = shape(original_reader.as_ref());
        let original_packets = collect_packets(original_reader.as_mut());

        let MkvAtCluster {
            mut reader,
            cluster_timestamp_ns,
        } = match open_cluster(&path, 6303) {
            Ok(opened) => opened,
            Err(error) => panic!("opening vp9 cluster failed: {error}"),
        };
        assert_eq!(cluster_timestamp_ns, 500_000_000);
        assert_eq!(shape(reader.as_ref()), original_shape);

        let packets = collect_packets(reader.as_mut());
        assert_eq!(packets.len(), 5);
        for (index, packet) in packets.iter().enumerate() {
            let offset = i64::try_from(index).unwrap_or(i64::MAX);
            assert_eq!(packet.track_id, 1);
            assert_eq!(packet.pts, 500 + 100 * offset);
            assert_eq!(packet.dur, 100);
        }
        let Some(tail) = original_packets.get(5..) else {
            panic!("original vp9 has ten packets");
        };
        assert_eq!(packets, tail);
    }

    #[test]
    fn av1_and_hevc_virtual_streams_read_all_packets() {
        let av1 = fixture("av1/av1_10bit.mkv");
        let mut av1_original_reader = open_fixture(&av1);
        let av1_original_packets = collect_packets(av1_original_reader.as_mut());
        let MkvAtCluster {
            mut reader,
            cluster_timestamp_ns,
        } = match open_cluster(&av1, 550) {
            Ok(opened) => opened,
            Err(error) => panic!("opening av1 cluster failed: {error}"),
        };
        assert_eq!(cluster_timestamp_ns, 0);
        let av1_packets = collect_packets(reader.as_mut());
        assert_eq!(av1_packets.len(), 10);
        assert_eq!(av1_packets, av1_original_packets);

        let hevc = fixture("hevc/hevc_10bit.mkv");
        let mut hevc_original_reader = open_fixture(&hevc);
        let hevc_original_packets = collect_packets(hevc_original_reader.as_mut());
        let MkvAtCluster {
            mut reader,
            cluster_timestamp_ns,
        } = match open_cluster(&hevc, 2988) {
            Ok(opened) => opened,
            Err(error) => panic!("opening hevc cluster failed: {error}"),
        };
        assert_eq!(cluster_timestamp_ns, 0);
        let hevc_packets = collect_packets(reader.as_mut());
        assert_eq!(hevc_packets.len(), 10);
        assert_eq!(hevc_packets, hevc_original_packets);
    }

    #[test]
    fn cluster_open_rejects_sources_without_seek_or_length() {
        let location = media_io::Location::from_path(Path::new("clip.mkv"));
        let non_seekable: IoSource = Box::new(TestSource {
            cursor: Cursor::new(Vec::new()),
            seekable: false,
            len: Some(0),
            seek_count: Arc::new(AtomicUsize::new(0)),
        });
        let error = match open_mkv_at_cluster(non_seekable, &location, 0) {
            Ok(_) => panic!("a non-seekable source must not open a cluster"),
            Err(error) => error,
        };
        assert!(
            matches!(&error, MediaError::Open { location: reported, .. } if reported == &location),
            "{error:?}"
        );
        assert!(error.to_string().contains("not seekable"));

        let unknown_length: IoSource = Box::new(TestSource {
            cursor: Cursor::new(Vec::new()),
            seekable: true,
            len: None,
            seek_count: Arc::new(AtomicUsize::new(0)),
        });
        let error = match open_mkv_at_cluster(unknown_length, &location, 0) {
            Ok(_) => panic!("an unknown-length source must not open a cluster"),
            Err(error) => error,
        };
        assert!(
            matches!(&error, MediaError::Open { location: reported, .. } if reported == &location),
            "{error:?}"
        );
        assert!(error.to_string().contains("no byte length"));
    }

    #[test]
    fn malformed_and_missing_matroska_inputs_fail_cleanly() {
        let missing = Path::new("no-such-matroska-file.mkv");
        assert!(media_io::open(&media_io::Location::from_path(missing)).is_err());

        let vp9 = fixture("vp9/vp9_10bit.mkv");
        assert!(seek_index(&vp9, 99).is_none());
        assert!(open_cluster(&vp9, 0).is_err());
        assert!(open_cluster(&vp9, 52).is_err());
        assert!(open_cluster(&vp9, u64::MAX).is_err());

        let garbage = [0xFFu8; 32];
        assert!(slice_child(&garbage, 0, garbage.len()).is_none());
        assert!(parse_uint_slice(&garbage, 0, 9).is_none());
        assert!(parse_timestamp_scale(&garbage).is_none());
        let mut positions = Vec::new();
        assert!(parse_seek_head(&garbage, &mut positions).is_none());

        assert_rejected("empty", &[]);
        assert_rejected("zeroed", &[0u8; 64]);
        assert_rejected("garbage", &garbage);

        let Ok(bytes) = std::fs::read(&vp9) else {
            panic!("reading vp9 fixture");
        };
        assert_rejected("truncated-ebml", bytes.get(..20).unwrap_or(&[]));
        assert_rejected("truncated-vp9", bytes.get(..60).unwrap_or(&[]));
    }
}
