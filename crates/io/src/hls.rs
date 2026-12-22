//! HLS manifest parsing and a sequential VOD segment source (ADR 018 M4).
//!
//! The source owns its segment readers; it never downloads the whole playlist
//! or the whole media stream. A byte-range segment is a bounded view of its
//! underlying source, and a virtual seek maps back to the owning segment.

use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::Location;
use crate::playlist;
use crate::source::{DEFAULT_CACHE_BUDGET_PAGES, PAGE_BYTES, Stats, open_raw, open_raw_with_stats};
use crate::{IoError, IoStats, IoStatsHandle, MediaSource};

const MAX_MANIFEST_BYTES: usize = 1024 * 1024;
const SNIFF_BYTES: usize = 64 * 1024;
const MAX_PLAYLIST_DEPTH: usize = 8;
const MAX_VARIANT_ATTEMPTS: usize = 2;

/// An HLS byte range, with an absolute offset and length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    pub start: u64,
    pub len: u64,
}

/// One resolved segment or initialization resource.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentSpec {
    pub location: Location,
    pub range: Option<ByteRange>,
}

/// A master-playlist variant after URI resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Variant {
    pub bandwidth: u64,
    pub location: Location,
    pub codecs: Option<String>,
}

/// The VOD media playlist's initialization and media segments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaPlaylist {
    pub initialization: Option<SegmentSpec>,
    pub segments: Vec<SegmentSpec>,
}

/// A parsed HLS playlist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Playlist {
    Master(Vec<Variant>),
    Media(MediaPlaylist),
}

/// Whether `text` carries HLS tags rather than a file-list playlist.
pub fn is_manifest(text: &str) -> bool {
    text.lines().any(|line| {
        line.trim_start()
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("#EXT-X-"))
    })
}

/// Whether a response content type identifies an HLS manifest.
pub fn is_hls_mime(content_type: &str) -> bool {
    let mime = content_type.split(';').next().unwrap_or(content_type).trim();
    mime.eq_ignore_ascii_case("application/vnd.apple.mpegurl") || mime.eq_ignore_ascii_case("application/x-mpegurl")
}

/// Parses a master or VOD media playlist and resolves its resource locations.
pub fn parse(location: &Location, text: &str) -> Result<Playlist, IoError> {
    let lines = text
        .lines()
        .map(|line| line.trim_start_matches('\u{feff}').trim())
        .collect::<Vec<_>>();
    if lines.iter().any(|line| line.starts_with("#EXT-X-STREAM-INF:")) {
        return parse_master(location, &lines);
    }
    parse_media(location, &lines)
}

/// Selects the highest-bandwidth usable variant. Deferred live, discontinuity
/// and encrypted forms are rejected when the selected media playlist is read.
pub fn select_variant(variants: &[Variant]) -> Option<&Variant> {
    variants
        .iter()
        .filter(|variant| variant.bandwidth > 0)
        .max_by_key(|variant| variant.bandwidth)
}

/// A VOD HLS stream made of bounded segment readers.
pub struct HlsSource {
    segments: Mutex<Vec<Segment>>,
    cursor: u64,
    current: usize,
    stats: Arc<Stats>,
    content_hint: Option<String>,
}

struct Segment {
    spec: SegmentSpec,
    source: Option<Box<dyn MediaSource>>,
    len: Option<u64>,
    hint: Option<String>,
    is_initialization: bool,
    cache_bytes: u64,
    stats: Arc<Stats>,
}

impl Segment {
    fn new(spec: &SegmentSpec, cache_bytes: u64, stats: Arc<Stats>, is_initialization: bool) -> Result<Self, IoError> {
        if let Some(range) = spec.range {
            range
                .start
                .checked_add(range.len)
                .ok_or_else(|| invalid(&spec.location, "HLS byte range offset overflows"))?;
        }
        let extension = spec.location.extension();
        let hint = segment_hint(&spec.location, extension.as_deref(), None);
        Ok(Self {
            spec: spec.clone(),
            source: None,
            len: spec.range.map(|range| range.len),
            hint,
            is_initialization,
            cache_bytes,
            stats,
        })
    }

    fn ensure_source(&mut self) -> Result<(), IoError> {
        if self.source.is_some() {
            return Ok(());
        }
        let mut source = open_raw_with_stats(&self.spec.location, self.cache_bytes, Arc::clone(&self.stats))?;
        let hint = segment_hint(&self.spec.location, source.content_hint(), source.content_type());
        let len = if let Some(range) = self.spec.range {
            if !source.is_seekable() {
                return Err(unsupported(
                    &self.spec.location,
                    "HLS byte-range segments require a seekable underlying source",
                ));
            }
            let underlying_len = source
                .byte_len()
                .ok_or_else(|| invalid(&self.spec.location, "HLS byte ranges require a known underlying length"))?;
            let end = range
                .start
                .checked_add(range.len)
                .ok_or_else(|| invalid(&self.spec.location, "HLS byte range offset overflows"))?;
            if end > underlying_len {
                return Err(invalid(
                    &self.spec.location,
                    format!("HLS byte range ends at {end}, beyond underlying length {underlying_len}"),
                ));
            }
            source
                .seek(SeekFrom::Start(range.start))
                .map_err(|error| open_error(&self.spec.location, error))?;
            let source = BoundedSource::new(source, range);
            (Some(range.len), Box::new(source) as Box<dyn MediaSource>)
        } else {
            (source.byte_len(), source)
        };
        if len.0 == Some(0) {
            return Err(unsupported(&self.spec.location, "HLS segments must not be empty"));
        }
        self.len = len.0;
        self.hint = hint;
        self.source = Some(len.1);
        Ok(())
    }

    fn source_mut(&mut self) -> io::Result<&mut Box<dyn MediaSource>> {
        self.ensure_source().map_err(segment_io_error)?;
        match self.source.as_mut() {
            Some(source) => Ok(source),
            None => Err(io::Error::other("HLS segment source is missing")),
        }
    }
}

impl HlsSource {
    /// Opens a parsed manifest with the default HTTP cache budget.
    pub fn open(location: &Location, text: &str) -> Result<Self, IoError> {
        Self::open_with_cache_bytes(location, text, DEFAULT_CACHE_BUDGET_PAGES as u64 * PAGE_BYTES)
    }

    /// Opens a manifest, following its selected master variant when needed.
    pub fn open_with_cache_bytes(location: &Location, text: &str, cache_bytes: u64) -> Result<Self, IoError> {
        let mut visiting = HashSet::new();
        Self::open_playlist(location, text, cache_bytes, &mut visiting)
    }

    fn open_playlist(
        location: &Location,
        text: &str,
        cache_bytes: u64,
        visiting: &mut HashSet<Location>,
    ) -> Result<Self, IoError> {
        if visiting.len() >= MAX_PLAYLIST_DEPTH {
            return Err(unsupported(
                location,
                "HLS playlist nesting exceeds the bounded variant depth",
            ));
        }
        if !visiting.insert(location.clone()) {
            return Err(unsupported(location, "HLS playlist variant cycle is unsupported"));
        }
        let result = match parse(location, text) {
            Ok(Playlist::Master(variants)) => Self::open_master(location, variants, cache_bytes, visiting),
            Ok(Playlist::Media(media)) => Self::from_media(location, media, cache_bytes),
            Err(error) => Err(error),
        };
        visiting.remove(location);
        result
    }

    fn open_master(
        location: &Location,
        mut variants: Vec<Variant>,
        cache_bytes: u64,
        visiting: &mut HashSet<Location>,
    ) -> Result<Self, IoError> {
        variants.retain(|variant| variant.bandwidth > 0);
        variants.sort_by_key(|variant| std::cmp::Reverse(variant.bandwidth));
        let mut first_failure = None;
        for variant in variants.into_iter().take(MAX_VARIANT_ATTEMPTS) {
            let result = read_manifest_location(&variant.location, cache_bytes)
                .and_then(|media_text| Self::open_playlist(&variant.location, &media_text, cache_bytes, visiting));
            match result {
                Ok(source) => return Ok(source),
                Err(error) => {
                    if first_failure.is_none() {
                        first_failure = Some(error);
                    }
                }
            }
        }
        match first_failure {
            Some(error) => Err(error),
            None => Err(invalid(location, "the master playlist has no usable variant")),
        }
    }

    fn from_media(location: &Location, media: MediaPlaylist, cache_bytes: u64) -> Result<Self, IoError> {
        let stats = Arc::new(Stats::with_cache_bytes(cache_bytes));
        let mut segments = Vec::new();
        if let Some(initialization) = media.initialization {
            segments.push(open_segment(&initialization, cache_bytes, Arc::clone(&stats), true)?);
        }
        for spec in &media.segments {
            segments.push(open_segment(spec, cache_bytes, Arc::clone(&stats), false)?);
        }
        if media.segments.is_empty() {
            return Err(invalid(location, "the HLS media playlist has no segments"));
        }
        // Bound metadata work to the first segment; later segments stay lazy.
        if let Some(first) = segments.first_mut() {
            first.ensure_source()?;
        }
        let mut content_hint = segment_content_hint(&segments);
        if content_hint.is_none() {
            // One bounded probe recovers a MIME hint when the URI has no
            // extension; every other segment remains lazy.
            if let Some(segment) = segments.iter_mut().find(|segment| !segment.is_initialization) {
                segment.ensure_source()?;
            }
            content_hint = segment_content_hint(&segments);
        }
        Ok(Self {
            segments: Mutex::new(segments),
            cursor: 0,
            current: 0,
            stats,
            content_hint,
        })
    }

    fn layout(&self) -> Option<(Vec<u64>, u64)> {
        let segments = self.segments.lock().ok()?;
        let mut offsets = Vec::with_capacity(segments.len());
        let mut total = 0u64;
        for segment in segments.iter() {
            let len = segment.len?;
            offsets.push(total);
            total = total.checked_add(len)?;
        }
        Some((offsets, total))
    }

    fn segment_guard(segments: &Mutex<Vec<Segment>>) -> io::Result<MutexGuard<'_, Vec<Segment>>> {
        segments
            .lock()
            .map_err(|_| io::Error::other("HLS segment lock is poisoned"))
    }
}

impl Read for HlsSource {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let mut segments = Self::segment_guard(&self.segments)?;
        while self.current < segments.len() {
            let segment = segments
                .get_mut(self.current)
                .ok_or_else(|| io::Error::other("HLS segment index is out of bounds"))?;
            let read = segment.source_mut()?.read(buffer)?;
            if read > 0 {
                self.cursor = self.cursor.saturating_add(read as u64);
                return Ok(read);
            }
            self.current += 1;
        }
        Ok(0)
    }
}

impl Seek for HlsSource {
    fn seek(&mut self, whence: SeekFrom) -> io::Result<u64> {
        if !self.is_seekable() {
            return Err(unsupported_seek());
        }
        let mut segments = Self::segment_guard(&self.segments)?;
        let total = if matches!(whence, SeekFrom::End(_)) {
            Some(ensure_layout(&mut segments)?)
        } else {
            None
        };
        let target = seek_target(self.cursor, total, whence)?;
        let mut index = 0;
        let mut offset = 0u64;
        let mut found = None;
        while index < segments.len() {
            let segment = segments
                .get_mut(index)
                .ok_or_else(|| io::Error::other("HLS segment index is out of bounds"))?;
            segment.ensure_source().map_err(segment_io_error)?;
            let len = segment
                .len
                .ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "HLS segment length is unknown"))?;
            let end = offset
                .checked_add(len)
                .ok_or_else(|| io::Error::other("HLS segment offset overflows"))?;
            if target < end {
                found = Some((index, offset));
                break;
            }
            offset = end;
            index += 1;
        }
        reset_opened_segments(&mut segments)?;
        match found {
            Some((index, offset)) => {
                let within = target - offset;
                let segment = segments
                    .get_mut(index)
                    .ok_or_else(|| io::Error::other("HLS segment index is out of bounds"))?;
                segment.source_mut()?.seek(SeekFrom::Start(within))?;
                self.current = index;
                self.cursor = target;
                Ok(target)
            }
            None if target == offset => {
                self.current = segments.len();
                self.cursor = target;
                Ok(target)
            }
            None => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "HLS seek target is outside the segment stream",
            )),
        }
    }
}

impl MediaSource for HlsSource {
    fn byte_len(&self) -> Option<u64> {
        self.layout().map(|(_, total)| total)
    }

    fn is_seekable(&self) -> bool {
        let mut segments = match self.segments.lock() {
            Ok(segments) => segments,
            Err(_) => return false,
        };
        let Some(first) = segments.first_mut() else {
            return false;
        };
        // Only the current segment is probed. Later segments remain lazy and
        // are validated when a seek actually crosses into them.
        if first.ensure_source().is_err() {
            return false;
        }
        segments.iter().all(|segment| match &segment.source {
            Some(source) => source.is_seekable(),
            None => true,
        })
    }

    fn content_hint(&self) -> Option<&str> {
        self.content_hint.as_deref()
    }

    fn stats(&self) -> IoStats {
        self.stats.snapshot()
    }

    fn stats_handle(&self) -> Option<IoStatsHandle> {
        Some(IoStatsHandle::new(Arc::clone(&self.stats)))
    }

    fn reopen(&self) -> Option<Box<dyn MediaSource>> {
        let segments = match self.segments.lock() {
            Ok(segments) => segments,
            Err(_) => return None,
        };
        let mut reopened = Vec::with_capacity(segments.len());
        for segment in segments.iter() {
            let source = match &segment.source {
                Some(source) => Some(source.reopen()?),
                None => None,
            };
            reopened.push(Segment {
                spec: segment.spec.clone(),
                source,
                len: segment.len,
                hint: segment.hint.clone(),
                is_initialization: segment.is_initialization,
                cache_bytes: segment.cache_bytes,
                stats: Arc::clone(&segment.stats),
            });
        }
        Some(Box::new(Self {
            segments: Mutex::new(reopened),
            cursor: 0,
            current: 0,
            stats: Arc::clone(&self.stats),
            content_hint: self.content_hint.clone(),
        }))
    }
}

fn ensure_layout(segments: &mut [Segment]) -> io::Result<u64> {
    let mut total = 0u64;
    for segment in segments {
        segment.ensure_source().map_err(segment_io_error)?;
        let len = segment
            .len
            .ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "HLS segment length is unknown"))?;
        total = total
            .checked_add(len)
            .ok_or_else(|| io::Error::other("HLS segment offset overflows"))?;
    }
    Ok(total)
}

fn reset_opened_segments(segments: &mut [Segment]) -> io::Result<()> {
    for segment in segments {
        if let Some(source) = segment.source.as_mut() {
            source.seek(SeekFrom::Start(0))?;
        }
    }
    Ok(())
}

fn segment_io_error(error: IoError) -> io::Error {
    let kind = match &error {
        IoError::Open { .. } => io::ErrorKind::Other,
        IoError::Unsupported { .. } => io::ErrorKind::Unsupported,
    };
    io::Error::new(kind, error.to_string())
}

/// A bounded view of one byte-range resource.
struct BoundedSource {
    source: Box<dyn MediaSource>,
    range: ByteRange,
    position: u64,
}

impl BoundedSource {
    fn new(source: Box<dyn MediaSource>, range: ByteRange) -> Self {
        Self {
            source,
            range,
            position: 0,
        }
    }
}

impl Read for BoundedSource {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.position >= self.range.len {
            return Ok(0);
        }
        let remaining = self.range.len - self.position;
        let wanted = match usize::try_from(remaining) {
            Ok(remaining) => buffer.len().min(remaining),
            Err(_) => buffer.len(),
        };
        let read = self.source.read(&mut buffer[..wanted])?;
        self.position = self.position.saturating_add(read as u64);
        Ok(read)
    }
}

impl Seek for BoundedSource {
    fn seek(&mut self, whence: SeekFrom) -> io::Result<u64> {
        let target = seek_target(self.position, Some(self.range.len), whence)?;
        let start = self
            .range
            .start
            .checked_add(target)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "HLS byte range offset overflows"))?;
        self.source.seek(SeekFrom::Start(start))?;
        self.position = target;
        Ok(target)
    }
}

impl MediaSource for BoundedSource {
    fn byte_len(&self) -> Option<u64> {
        Some(self.range.len)
    }

    fn is_seekable(&self) -> bool {
        self.source.is_seekable()
    }

    fn content_hint(&self) -> Option<&str> {
        self.source.content_hint()
    }

    fn content_type(&self) -> Option<&str> {
        self.source.content_type()
    }

    fn stats(&self) -> IoStats {
        self.source.stats()
    }

    fn stats_handle(&self) -> Option<IoStatsHandle> {
        self.source.stats_handle()
    }

    fn reopen(&self) -> Option<Box<dyn MediaSource>> {
        let source = self.source.reopen()?;
        let mut bounded = Self::new(source, self.range);
        bounded.source.seek(SeekFrom::Start(self.range.start)).ok()?;
        Some(Box::new(bounded))
    }
}

/// A non-seekable source with a sniffed prefix already consumed.
struct PrefixedSource {
    source: Box<dyn MediaSource>,
    prefix: Vec<u8>,
    position: usize,
}

impl PrefixedSource {
    fn new(source: Box<dyn MediaSource>, prefix: Vec<u8>) -> Self {
        Self {
            source,
            prefix,
            position: 0,
        }
    }
}

impl Read for PrefixedSource {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.position < self.prefix.len() {
            let wanted = buffer.len().min(self.prefix.len() - self.position);
            buffer[..wanted].copy_from_slice(&self.prefix[self.position..self.position + wanted]);
            self.position += wanted;
            return Ok(wanted);
        }
        self.source.read(buffer)
    }
}

impl Seek for PrefixedSource {
    fn seek(&mut self, _whence: SeekFrom) -> io::Result<u64> {
        Err(unsupported_seek())
    }
}

impl MediaSource for PrefixedSource {
    fn byte_len(&self) -> Option<u64> {
        self.source.byte_len()
    }

    fn is_seekable(&self) -> bool {
        false
    }

    fn content_hint(&self) -> Option<&str> {
        self.source.content_hint()
    }

    fn content_type(&self) -> Option<&str> {
        self.source.content_type()
    }

    fn stats(&self) -> IoStats {
        self.source.stats()
    }

    fn stats_handle(&self) -> Option<IoStatsHandle> {
        self.source.stats_handle()
    }

    fn reopen(&self) -> Option<Box<dyn MediaSource>> {
        None
    }
}

/// Opens a location, returning an HLS source only when the resource is a manifest.
pub(crate) fn open_location(location: &Location, cache_bytes: u64) -> Result<Box<dyn MediaSource>, IoError> {
    let mut source = open_raw(location, cache_bytes)?;
    let extension_manifest = location
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("m3u8"));
    let mime_manifest = source.content_type().is_some_and(is_hls_mime);
    let sniff = location.local_path().is_some()
        || location.extension().is_none()
        || source
            .content_type()
            .is_some_and(|content_type| content_type.starts_with("text/"));

    if extension_manifest || mime_manifest {
        let (text, bytes) = read_manifest_source(&mut source, location)?;
        if is_manifest(&text) {
            let source = HlsSource::open_with_cache_bytes(location, &text, cache_bytes)?;
            return Ok(Box::new(source));
        }
        return Ok(fallback_source(source, bytes));
    }

    if sniff {
        let prefix = read_limited(&mut source, SNIFF_BYTES).map_err(|error| open_error(location, error))?;
        let text = String::from_utf8_lossy(&prefix);
        if is_manifest(&text) {
            let text = read_manifest_source_with_prefix(&mut source, prefix, location)?;
            let source = HlsSource::open_with_cache_bytes(location, &text, cache_bytes)?;
            return Ok(Box::new(source));
        }
        return Ok(fallback_source(source, prefix));
    }
    Ok(source)
}

fn fallback_source(source: Box<dyn MediaSource>, prefix: Vec<u8>) -> Box<dyn MediaSource> {
    let mut source = source;
    if source.is_seekable() && source.seek(SeekFrom::Start(0)).is_ok() {
        return source;
    }
    Box::new(PrefixedSource::new(source, prefix))
}

fn read_manifest_location(location: &Location, cache_bytes: u64) -> Result<String, IoError> {
    let mut source = open_raw(location, cache_bytes)?;
    let bytes = read_limited(&mut source, MAX_MANIFEST_BYTES + 1).map_err(|error| open_error(location, error))?;
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(invalid(location, "the HLS manifest exceeds the bounded read size"));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn read_manifest_source(source: &mut Box<dyn MediaSource>, location: &Location) -> Result<(String, Vec<u8>), IoError> {
    let bytes = read_limited(source, MAX_MANIFEST_BYTES + 1).map_err(|error| open_error(location, error))?;
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(invalid(location, "the HLS manifest exceeds the bounded read size"));
    }
    Ok((String::from_utf8_lossy(&bytes).into_owned(), bytes))
}

fn read_manifest_source_with_prefix(
    source: &mut Box<dyn MediaSource>,
    prefix: Vec<u8>,
    location: &Location,
) -> Result<String, IoError> {
    let mut bytes = prefix;
    let remaining = MAX_MANIFEST_BYTES + 1 - bytes.len();
    let tail = read_limited(source, remaining).map_err(|error| open_error(location, error))?;
    bytes.extend_from_slice(&tail);
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(invalid(location, "the HLS manifest exceeds the bounded read size"));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn read_limited(reader: &mut Box<dyn MediaSource>, limit: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(limit);
    let mut buffer = [0u8; 8192];
    while bytes.len() < limit {
        let wanted = buffer.len().min(limit - bytes.len());
        let read = reader.read(&mut buffer[..wanted])?;
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..read]);
    }
    Ok(bytes)
}

fn open_segment(
    spec: &SegmentSpec,
    cache_bytes: u64,
    stats: Arc<Stats>,
    is_initialization: bool,
) -> Result<Segment, IoError> {
    Segment::new(spec, cache_bytes, stats, is_initialization)
}

fn segment_content_hint(segments: &[Segment]) -> Option<String> {
    segments
        .iter()
        .find(|segment| !segment.is_initialization)
        .and_then(|segment| segment.hint.clone())
        .or_else(|| segments.iter().find_map(|segment| segment.hint.clone()))
}

fn segment_hint(location: &Location, fallback: Option<&str>, content_type: Option<&str>) -> Option<String> {
    let extension = location.extension();
    let normalized = extension.as_deref().map(|extension| {
        if extension.eq_ignore_ascii_case("mp4")
            || extension.eq_ignore_ascii_case("m4v")
            || extension.eq_ignore_ascii_case("m4a")
            || extension.eq_ignore_ascii_case("m4s")
            || extension.eq_ignore_ascii_case("mov")
            || extension.eq_ignore_ascii_case("cmaf")
        {
            "mp4"
        } else if extension.eq_ignore_ascii_case("ts")
            || extension.eq_ignore_ascii_case("m2ts")
            || extension.eq_ignore_ascii_case("mts")
        {
            "ts"
        } else {
            extension
        }
    });
    normalized
        .map(str::to_owned)
        .or_else(|| {
            content_type.and_then(|content_type| {
                let mime = content_type.split(';').next().unwrap_or(content_type).trim();
                if mime.eq_ignore_ascii_case("video/mp2t") {
                    Some("ts".to_owned())
                } else if mime.eq_ignore_ascii_case("video/mp4") || mime.eq_ignore_ascii_case("audio/mp4") {
                    Some("mp4".to_owned())
                } else {
                    None
                }
            })
        })
        .or_else(|| fallback.map(str::to_owned))
}

fn parse_master(location: &Location, lines: &[&str]) -> Result<Playlist, IoError> {
    let mut variants = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        if let Some(attributes) = lines[index].strip_prefix("#EXT-X-STREAM-INF:") {
            let attributes = parse_attributes(attributes).map_err(|message| invalid(location, message))?;
            let bandwidth = attributes
                .get("BANDWIDTH")
                .ok_or_else(|| invalid(location, "EXT-X-STREAM-INF has no BANDWIDTH"))?
                .parse::<u64>()
                .map_err(|_| invalid(location, "EXT-X-STREAM-INF BANDWIDTH is not a number"))?;
            let uri_index =
                next_uri(lines, index + 1).ok_or_else(|| invalid(location, "EXT-X-STREAM-INF has no variant URI"))?;
            let variant_location =
                playlist::resolve_against(location, lines[uri_index]).map_err(|message| invalid(location, message))?;
            variants.push(Variant {
                bandwidth,
                location: variant_location,
                codecs: attributes.get("CODECS").cloned(),
            });
            index = uri_index + 1;
        } else {
            index += 1;
        }
    }
    if variants.is_empty() {
        return Err(invalid(location, "the master playlist has no variants"));
    }
    Ok(Playlist::Master(variants))
}

fn parse_media(location: &Location, lines: &[&str]) -> Result<Playlist, IoError> {
    let mut initialization = None;
    let mut segments = Vec::new();
    let mut pending_range = None;
    let mut pending_segment = false;
    let mut end_list = false;
    let mut playlist_type = None;
    let mut previous_range: Option<(Location, u64)> = None;

    for line in lines {
        if let Some(attributes) = line.strip_prefix("#EXT-X-MAP:") {
            let attributes = parse_attributes(attributes).map_err(|message| invalid(location, message))?;
            let uri = attributes
                .get("URI")
                .ok_or_else(|| invalid(location, "EXT-X-MAP has no URI"))?;
            let map_location =
                playlist::resolve_against(location, uri).map_err(|message| invalid(location, message))?;
            let range = attributes
                .get("BYTERANGE")
                .map(|value| {
                    parse_byte_range(value)
                        .map(|range| ByteRange {
                            start: range.offset.unwrap_or(0),
                            len: range.len,
                        })
                        .map_err(|message| invalid(location, message))
                })
                .transpose()?;
            initialization = Some(SegmentSpec {
                location: map_location,
                range,
            });
        } else if let Some(value) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            pending_range = Some(parse_byte_range(value).map_err(|message| invalid(location, message))?);
        } else if line.starts_with("#EXTINF:") {
            pending_segment = true;
        } else if line.starts_with("#EXT-X-ENDLIST") {
            end_list = true;
        } else if let Some(kind) = line.strip_prefix("#EXT-X-PLAYLIST-TYPE:") {
            playlist_type = Some(kind);
        } else if line.starts_with("#EXT-X-DISCONTINUITY") {
            return Err(unsupported(location, "HLS discontinuity handling is deferred"));
        } else if let Some(attributes) = line
            .strip_prefix("#EXT-X-KEY:")
            .or_else(|| line.strip_prefix("#EXT-X-SESSION-KEY:"))
        {
            let attributes = parse_attributes(attributes).map_err(|message| invalid(location, message))?;
            let method = attributes.get("METHOD").map(String::as_str).unwrap_or("NONE");
            if !method.eq_ignore_ascii_case("NONE") {
                return Err(unsupported(location, "encrypted HLS segments are deferred"));
            }
        } else if line.is_empty() || line.starts_with('#') {
            continue;
        } else {
            if !pending_segment && pending_range.is_none() {
                continue;
            }
            let segment_location =
                playlist::resolve_against(location, line).map_err(|message| invalid(location, message))?;
            let range = pending_range.take().map(|range| {
                let start = range.offset.unwrap_or_else(|| {
                    previous_range
                        .as_ref()
                        .filter(|(previous, _)| previous == &segment_location)
                        .map(|(_, end)| *end)
                        .unwrap_or(0)
                });
                ByteRange { start, len: range.len }
            });
            if let Some(range) = range {
                let end = range
                    .start
                    .checked_add(range.len)
                    .ok_or_else(|| invalid(location, "HLS byte range offset overflows"))?;
                previous_range = Some((segment_location.clone(), end));
            } else {
                previous_range = None;
            }
            segments.push(SegmentSpec {
                location: segment_location,
                range,
            });
            pending_segment = false;
        }
    }

    if pending_range.is_some() {
        return Err(invalid(location, "EXT-X-BYTERANGE has no following segment URI"));
    }
    if playlist_type.is_some_and(|kind| kind.eq_ignore_ascii_case("EVENT")) || !end_list {
        return Err(unsupported(
            location,
            "live HLS playlist reload is deferred; only VOD playlists with ENDLIST are supported",
        ));
    }
    if segments.is_empty() {
        return Err(invalid(location, "the HLS media playlist has no segments"));
    }
    Ok(Playlist::Media(MediaPlaylist {
        initialization,
        segments,
    }))
}

#[derive(Debug, Clone, Copy)]
struct ParsedRange {
    len: u64,
    offset: Option<u64>,
}

fn parse_byte_range(text: &str) -> Result<ParsedRange, String> {
    let (length, offset) = text
        .split_once('@')
        .map_or((text, None), |(length, offset)| (length, Some(offset)));
    let len = length
        .trim()
        .parse::<u64>()
        .map_err(|_| "HLS byte range length is not a number".to_owned())?;
    if len == 0 {
        return Err("HLS byte range length must be non-zero".to_owned());
    }
    let offset = offset
        .map(|offset| {
            offset
                .trim()
                .parse::<u64>()
                .map_err(|_| "HLS byte range offset is not a number".to_owned())
        })
        .transpose()?;
    Ok(ParsedRange { len, offset })
}

fn parse_attributes(text: &str) -> Result<HashMap<String, String>, String> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut quoted = false;
    let mut escaped = false;
    for (index, character) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if character == '\\' && quoted {
            escaped = true;
            continue;
        }
        if character == '"' {
            quoted = !quoted;
        } else if character == ',' && !quoted {
            parts.push(&text[start..index]);
            start = index + 1;
        }
    }
    if quoted {
        return Err("HLS attributes have an unterminated quoted value".to_owned());
    }
    parts.push(&text[start..]);
    let mut attributes = HashMap::new();
    for part in parts {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (key, value) = part
            .split_once('=')
            .ok_or_else(|| "HLS attribute is missing =".to_owned())?;
        let value = value.trim();
        let value = if value.starts_with('"') && value.ends_with('"') && value.len() >= 2 {
            &value[1..value.len() - 1]
        } else {
            value
        };
        attributes.insert(key.trim().to_ascii_uppercase(), value.to_owned());
    }
    Ok(attributes)
}

fn next_uri(lines: &[&str], start: usize) -> Option<usize> {
    (start..lines.len()).find(|index| !lines[*index].is_empty() && !lines[*index].starts_with('#'))
}

fn seek_target(cursor: u64, len: Option<u64>, whence: SeekFrom) -> io::Result<u64> {
    let target = match whence {
        SeekFrom::Start(offset) => i128::from(offset),
        SeekFrom::Current(offset) => i128::from(cursor) + i128::from(offset),
        SeekFrom::End(offset) => {
            let len =
                len.ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "HLS segment lengths are unknown"))?;
            i128::from(len) + i128::from(offset)
        }
    };
    if target < 0 || len.is_some_and(|len| target > i128::from(len)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "HLS seek target is outside the segment stream",
        ));
    }
    u64::try_from(target).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "HLS seek target overflows"))
}

fn unsupported_seek() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "HLS sequential segments cannot be randomly sought",
    )
}

fn invalid(location: &Location, message: impl Into<String>) -> IoError {
    IoError::Open {
        location: location.clone(),
        message: message.into(),
    }
}

fn unsupported(location: &Location, message: impl Into<String>) -> IoError {
    IoError::Unsupported {
        location: location.clone(),
        message: message.into(),
    }
}

fn open_error(location: &Location, error: impl std::fmt::Display) -> IoError {
    invalid(location, error.to_string())
}

#[cfg(test)]
// A test may `expect` with a message; production code may not.
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use testkit::{HttpRequest, HttpResponse, HttpServer};

    #[test]
    fn manifest_detection_names_hls_tags() {
        assert!(is_manifest("#EXTM3U\n#EXT-X-ENDLIST\n"));
        assert!(!is_manifest("#EXTM3U\none.mp4\n"));
        assert!(is_hls_mime("application/vnd.apple.mpegurl"));
        assert!(is_hls_mime("application/vnd.apple.mpegurl; charset=utf-8"));
        assert!(!is_hls_mime("video/mp4"));
    }

    #[test]
    fn master_selects_the_highest_bandwidth_variant() {
        let base = Location::from_path(&PathBuf::from("master.m3u8"));
        let playlist = parse(
            &base,
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=100\nlow.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=900,CODECS=\"avc1.64001e\"\nhigh.m3u8\n",
        )
        .expect("master playlist");
        let Playlist::Master(variants) = playlist else {
            panic!("master playlist expected");
        };
        let selected = select_variant(&variants).expect("a selected variant");
        assert_eq!(selected.bandwidth, 900);
        assert_eq!(selected.location, Location::from_path(&PathBuf::from("high.m3u8")));
        assert_eq!(selected.codecs.as_deref(), Some("avc1.64001e"));
    }

    #[test]
    fn media_ranges_and_map_resolve_against_the_playlist() {
        let base = Location::from_path(&PathBuf::from("media/list.m3u8"));
        let playlist = parse(
            &base,
            "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"32@0\"\n#EXTINF:1,\n#EXT-X-BYTERANGE:100@32\nsegment.mp4\n#EXT-X-ENDLIST\n",
        )
        .expect("media playlist");
        let Playlist::Media(media) = playlist else {
            panic!("media playlist expected");
        };
        let map = media.initialization.expect("an initialization segment");
        assert_eq!(map.range, Some(ByteRange { start: 0, len: 32 }));
        assert_eq!(media.segments[0].range, Some(ByteRange { start: 32, len: 100 }));
        assert_eq!(
            media.segments[0].location,
            Location::from_path(&PathBuf::from("media/segment.mp4"))
        );
    }

    fn range_response(request: &HttpRequest, bytes: &[u8]) -> HttpResponse {
        let Some(range) = request.range.as_deref() else {
            return HttpResponse::new(200, bytes.to_vec()).header("Accept-Ranges", "bytes");
        };
        let Some(rest) = range.trim().strip_prefix("bytes=") else {
            return HttpResponse::new(400, Vec::new());
        };
        let Some((start, end)) = rest.split_once('-') else {
            return HttpResponse::new(400, Vec::new());
        };
        let Some(start) = start.parse::<u64>().ok() else {
            return HttpResponse::new(400, Vec::new());
        };
        let Some(end) = end.parse::<u64>().ok() else {
            return HttpResponse::new(400, Vec::new());
        };
        if bytes.is_empty() || start >= bytes.len() as u64 {
            return HttpResponse::new(416, Vec::new());
        }
        let end = end.min(bytes.len() as u64 - 1);
        let body = bytes[start as usize..=end as usize].to_vec();
        HttpResponse::new(206, body)
            .header("Accept-Ranges", "bytes")
            .header("Content-Range", format!("bytes {start}-{end}/{}", bytes.len()))
    }

    #[test]
    fn many_segments_fetch_only_the_first_and_leave_the_rest_lazy() {
        let segment_count = 32;
        let playlist = format!(
            "#EXTM3U\n{}#EXT-X-ENDLIST\n",
            (0..segment_count)
                .map(|index| format!("#EXTINF:1,\nseg{index}.mp4\n"))
                .collect::<String>()
        );
        let server_playlist = playlist.clone();
        let server = HttpServer::spawn(move |request| {
            if request.path == "/list.m3u8" {
                return HttpResponse::new(200, server_playlist.as_bytes().to_vec())
                    .header("Content-Type", "application/vnd.apple.mpegurl");
            }
            range_response(&request, b"segment bytes")
        })
        .expect("loopback server");
        let location = Location::Http(server.url_for("list.m3u8"));
        let cache_bytes = PAGE_BYTES;
        let mut source = crate::open_with_cache_bytes(&location, cache_bytes).expect("HLS source");
        let mut byte = [0u8; 1];
        source.read_exact(&mut byte).expect("read the first segment");

        let requests = server.requests().expect("request snapshot");
        assert!(requests.len() <= 2, "{requests:?}");
        assert!(
            !requests.iter().any(|request| request.path == "/seg1.mp4"),
            "unused segments must not be fetched: {requests:?}"
        );
        assert!(requests.iter().any(|request| request.path == "/seg0.mp4"));
        assert_eq!(source.stats().cache_budget_bytes, cache_bytes);
    }

    #[test]
    fn master_variant_attempts_are_bounded() {
        let master = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=400\nv0.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=300\nv1.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=200\nv2.m3u8\n";
        let server = HttpServer::spawn(|request| {
            let text = match request.path.as_str() {
                "/v0.m3u8" | "/v1.m3u8" => "#EXTM3U\n#EXTINF:1,\nsegment.ts\n",
                "/v2.m3u8" => "#EXTM3U\n#EXTINF:1,\nsegment.ts\n#EXT-X-ENDLIST\n",
                _ => return HttpResponse::new(404, Vec::new()),
            };
            HttpResponse::new(200, text.as_bytes().to_vec()).header("Content-Type", "application/vnd.apple.mpegurl")
        })
        .expect("loopback server");
        let location = Location::Http(server.url_for("master.m3u8"));
        let error = match HlsSource::open_with_cache_bytes(&location, master, PAGE_BYTES) {
            Err(error) => error,
            Ok(_) => panic!("bounded master variants must not open the third variant"),
        };
        assert!(matches!(error, IoError::Unsupported { .. }), "{error:?}");
        let requests = server.requests().expect("request snapshot");
        assert_eq!(
            requests.iter().map(|request| request.path.as_str()).collect::<Vec<_>>(),
            vec!["/v0.m3u8", "/v1.m3u8"]
        );
        assert!(!requests.iter().any(|request| request.path == "/v2.m3u8"));
    }

    #[test]
    fn a_local_manifest_shares_remote_segment_telemetry() {
        let bytes = b"remote segment".to_vec();
        let server_bytes = bytes.clone();
        let server =
            HttpServer::spawn(move |request| range_response(&request, &server_bytes)).expect("loopback server");
        let segment_url = server.url_for("remote.mp4");
        let manifest = format!("#EXTM3U\n#EXTINF:1,\n{segment_url}\n#EXT-X-ENDLIST\n");
        let path = std::env::temp_dir().join(format!("tmplay-io-local-hls-{}.m3u8", std::process::id()));
        std::fs::write(&path, manifest).expect("local manifest fixture");
        let location = Location::from_path(&path);
        let cache_bytes = PAGE_BYTES;
        let mut source = crate::open_with_cache_bytes(&location, cache_bytes).expect("local HLS source");
        let mut byte = [0u8; 1];
        source.read_exact(&mut byte).expect("read the remote segment");

        let stats = source.stats();
        assert_eq!(stats.cache_budget_bytes, cache_bytes, "{stats:?}");
        assert!(stats.cache_hits > 0, "{stats:?}");
        assert_eq!(stats.bytes_read, 1, "{stats:?}");
        assert!(source.stats_handle().is_some());
        assert!(location.is_remote(), "an HLS manifest is transport-backed");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn truncated_ranges_are_rejected_for_init_and_media() {
        let bytes = b"short".to_vec();
        let server_bytes = bytes.clone();
        let server = HttpServer::spawn(move |request| {
            if request.path == "/list.m3u8" {
                return HttpResponse::new(200, Vec::new());
            }
            range_response(&request, &server_bytes)
        })
        .expect("loopback server");
        let location = Location::Http(server.url_for("list.m3u8"));

        let init_text =
            "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"6@0\"\n#EXTINF:1,\nmedia.mp4\n#EXT-X-ENDLIST\n";
        let error = match HlsSource::open_with_cache_bytes(&location, init_text, PAGE_BYTES) {
            Err(error) => error,
            Ok(_) => panic!("truncated initialization range must not open"),
        };
        assert!(error.to_string().contains("underlying length"), "{error}");

        let media_text = "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"1@0\"\n#EXTINF:1,\n#EXT-X-BYTERANGE:6@0\nmedia.mp4\n#EXT-X-ENDLIST\n";
        let mut media_source =
            HlsSource::open_with_cache_bytes(&location, media_text, PAGE_BYTES).expect("lazy media source");
        let mut byte = [0u8; 1];
        media_source
            .read_exact(&mut byte)
            .expect("read the valid initialization range");
        let error = media_source.read(&mut [0u8; 1]).expect_err("truncated media range");
        assert!(error.to_string().contains("underlying length"), "{error}");
    }

    #[test]
    fn deferred_forms_have_explicit_errors() {
        let base = Location::from_path(&PathBuf::from("live.m3u8"));
        let error = parse(&base, "#EXTM3U\n#EXTINF:1,\nsegment.ts\n").expect_err("live playlist");
        assert!(matches!(error, IoError::Unsupported { .. }));
        assert!(error.to_string().contains("live HLS"));

        let error = parse(
            &base,
            "#EXTM3U\n#EXT-X-DISCONTINUITY\n#EXTINF:1,\nsegment.ts\n#EXT-X-ENDLIST\n",
        )
        .expect_err("discontinuity");
        assert!(matches!(error, IoError::Unsupported { .. }));
        assert!(error.to_string().contains("discontinuity"));

        let error = parse(
            &base,
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key\"\n#EXTINF:1,\nsegment.ts\n#EXT-X-ENDLIST\n",
        )
        .expect_err("encrypted playlist");
        assert!(matches!(error, IoError::Unsupported { .. }));
        assert!(error.to_string().contains("encrypted"));
    }
}
