use std::fmt;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use crate::Location;

/// The default paged-cache budget from ADR 018.
pub const DEFAULT_CACHE_BUDGET_PAGES: usize = 128;
pub const PAGE_BYTES: u64 = 256 * 1024;
pub(crate) const UNCACHED_BUDGET_PAGES: usize = 1;
pub(crate) const UNCACHED_BUDGET_BYTES: u64 = PAGE_BYTES;

pub(crate) fn cache_budget_pages(cache_bytes: u64) -> usize {
    let pages = cache_bytes / PAGE_BYTES;
    let pages = if pages == 0 { 1 } else { pages };
    usize::try_from(pages).unwrap_or(usize::MAX)
}

/// A non-blocking snapshot of transport statistics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IoStats {
    pub rebuffering: bool,
    pub bytes_read: u64,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub cached_pages: usize,
    pub cache_budget_pages: usize,
    pub cache_bytes: u64,
    pub cache_budget_bytes: u64,
    pub uncached_pages: usize,
    pub uncached_bytes: u64,
    pub uncached_budget_pages: usize,
    pub uncached_budget_bytes: u64,
    pub bytes_in_flight: u64,
}

/// A shared handle to the source's atomic telemetry.
///
/// The handle remains live after the original source moves into a demuxer;
/// `snapshot` reads atomics and never takes the transport lock.
#[derive(Clone)]
pub struct IoStatsHandle {
    stats: Arc<Stats>,
}

impl IoStatsHandle {
    pub(crate) fn new(stats: Arc<Stats>) -> Self {
        Self { stats }
    }

    pub fn snapshot(&self) -> IoStats {
        self.stats.snapshot()
    }
}

impl Default for IoStats {
    fn default() -> Self {
        Self {
            rebuffering: false,
            bytes_read: 0,
            cache_hits: 0,
            cache_misses: 0,
            cached_pages: 0,
            cache_budget_pages: DEFAULT_CACHE_BUDGET_PAGES,
            cache_bytes: 0,
            cache_budget_bytes: DEFAULT_CACHE_BUDGET_PAGES as u64 * PAGE_BYTES,
            uncached_pages: 0,
            uncached_bytes: 0,
            uncached_budget_pages: UNCACHED_BUDGET_PAGES,
            uncached_budget_bytes: UNCACHED_BUDGET_BYTES,
            bytes_in_flight: 0,
        }
    }
}

pub(crate) struct Stats {
    rebuffering: AtomicBool,
    bytes_read: AtomicU64,
    cache_hits: AtomicU64,
    cache_misses: AtomicU64,
    cached_pages: AtomicUsize,
    cache_budget_pages: AtomicUsize,
    cache_bytes: AtomicU64,
    cache_budget_bytes: AtomicU64,
    uncached_pages: AtomicUsize,
    uncached_bytes: AtomicU64,
    bytes_in_flight: AtomicU64,
}

impl Stats {
    pub(crate) fn new() -> Self {
        Self::with_budget(DEFAULT_CACHE_BUDGET_PAGES)
    }

    pub(crate) fn with_cache_bytes(cache_bytes: u64) -> Self {
        Self::with_budget(cache_budget_pages(cache_bytes))
    }

    pub(crate) fn with_budget(pages: usize) -> Self {
        let budget_bytes = u64::try_from(pages).unwrap_or(u64::MAX).saturating_mul(PAGE_BYTES);
        Self {
            rebuffering: AtomicBool::new(false),
            bytes_read: AtomicU64::new(0),
            cache_hits: AtomicU64::new(0),
            cache_misses: AtomicU64::new(0),
            cached_pages: AtomicUsize::new(0),
            cache_budget_pages: AtomicUsize::new(pages),
            cache_bytes: AtomicU64::new(0),
            cache_budget_bytes: AtomicU64::new(budget_bytes),
            uncached_pages: AtomicUsize::new(0),
            uncached_bytes: AtomicU64::new(0),
            bytes_in_flight: AtomicU64::new(0),
        }
    }

    pub(crate) fn snapshot(&self) -> IoStats {
        IoStats {
            rebuffering: self.rebuffering.load(Ordering::Relaxed),
            bytes_read: self.bytes_read.load(Ordering::Relaxed),
            cache_hits: self.cache_hits.load(Ordering::Relaxed),
            cache_misses: self.cache_misses.load(Ordering::Relaxed),
            cached_pages: self.cached_pages.load(Ordering::Relaxed),
            cache_budget_pages: self.cache_budget_pages.load(Ordering::Relaxed),
            cache_bytes: self.cache_bytes.load(Ordering::Relaxed),
            cache_budget_bytes: self.cache_budget_bytes.load(Ordering::Relaxed),
            uncached_pages: self.uncached_pages.load(Ordering::Relaxed),
            uncached_bytes: self.uncached_bytes.load(Ordering::Relaxed),
            uncached_budget_pages: UNCACHED_BUDGET_PAGES,
            uncached_budget_bytes: UNCACHED_BUDGET_BYTES,
            bytes_in_flight: self.bytes_in_flight.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn set_rebuffering(&self, value: bool) {
        self.rebuffering.store(value, Ordering::Relaxed);
    }

    pub(crate) fn add_bytes_read(&self, bytes: u64) {
        self.bytes_read.fetch_add(bytes, Ordering::Relaxed);
    }

    pub(crate) fn cache_hit(&self) {
        self.cache_hits.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn cache_miss(&self) {
        self.cache_misses.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn cache_inserted(&self, bytes: u64) {
        self.cached_pages.fetch_add(1, Ordering::Relaxed);
        self.cache_bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    pub(crate) fn cache_replaced(&self, old_bytes: u64, new_bytes: u64) {
        if new_bytes >= old_bytes {
            self.cache_bytes.fetch_add(new_bytes - old_bytes, Ordering::Relaxed);
        } else {
            self.cache_bytes.fetch_sub(old_bytes - new_bytes, Ordering::Relaxed);
        }
    }

    pub(crate) fn cache_removed(&self, bytes: u64) {
        self.cached_pages.fetch_sub(1, Ordering::Relaxed);
        self.cache_bytes.fetch_sub(bytes, Ordering::Relaxed);
    }

    pub(crate) fn uncached_inserted(&self, bytes: u64) {
        self.uncached_pages.fetch_add(1, Ordering::Relaxed);
        self.uncached_bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    pub(crate) fn uncached_removed(&self, bytes: u64) {
        self.uncached_pages.fetch_sub(1, Ordering::Relaxed);
        self.uncached_bytes.fetch_sub(bytes, Ordering::Relaxed);
    }

    pub(crate) fn set_bytes_in_flight(&self, bytes: u64) {
        self.bytes_in_flight.store(bytes, Ordering::Relaxed);
    }
}

/// The common byte-stream contract consumed by both media backends.
pub trait MediaSource: Read + Seek + Send + Sync {
    /// Total byte length when known; `None` for a live or chunked stream.
    fn byte_len(&self) -> Option<u64>;

    /// Whether random seeking is supported.
    fn is_seekable(&self) -> bool;

    /// A container-probing extension hint.
    fn content_hint(&self) -> Option<&str> {
        None
    }

    /// The HTTP response content type, when one is available.
    fn content_type(&self) -> Option<&str> {
        None
    }

    /// A snapshot for the stats-for-nerds overlay.
    fn stats(&self) -> IoStats;

    /// Shared telemetry for the surface after this source moves into a demuxer.
    /// Sources without shared state return `None`; their direct snapshots remain
    /// available through `stats`.
    fn stats_handle(&self) -> Option<IoStatsHandle> {
        None
    }

    /// A fresh read cursor over the same resource, sharing any cache.
    fn reopen(&self) -> Option<Box<dyn MediaSource>>;
}

/// A local file source, the M1 parity path.
pub struct FileSource {
    file: File,
    path: PathBuf,
    len: u64,
    stats: Arc<Stats>,
}

impl FileSource {
    pub fn open(path: &Path) -> Result<Self, IoError> {
        Self::open_with_stats(path, Arc::new(Stats::new()))
    }

    fn open_with_stats(path: &Path, stats: Arc<Stats>) -> Result<Self, IoError> {
        let location = Location::from_path(path);
        let file = File::open(path).map_err(|error| IoError::Open {
            location: location.clone(),
            message: error.to_string(),
        })?;
        let len = file
            .metadata()
            .map_err(|error| IoError::Open {
                location: location.clone(),
                message: error.to_string(),
            })?
            .len();
        Ok(Self {
            file,
            path: path.to_path_buf(),
            len,
            stats,
        })
    }
}

impl Read for FileSource {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let read = self.file.read(buffer)?;
        self.stats.add_bytes_read(read as u64);
        Ok(read)
    }
}

impl Seek for FileSource {
    fn seek(&mut self, whence: SeekFrom) -> std::io::Result<u64> {
        self.file.seek(whence)
    }
}

impl MediaSource for FileSource {
    fn byte_len(&self) -> Option<u64> {
        Some(self.len)
    }

    fn is_seekable(&self) -> bool {
        true
    }

    fn content_hint(&self) -> Option<&str> {
        self.path.extension().and_then(|extension| extension.to_str())
    }

    fn stats(&self) -> IoStats {
        self.stats.snapshot()
    }

    fn stats_handle(&self) -> Option<IoStatsHandle> {
        Some(IoStatsHandle::new(Arc::clone(&self.stats)))
    }

    fn reopen(&self) -> Option<Box<dyn MediaSource>> {
        let source = Self::open_with_stats(&self.path, Arc::clone(&self.stats)).ok()?;
        Some(Box::new(source))
    }
}

/// Why a location could not be opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IoError {
    Open { location: Location, message: String },
    Unsupported { location: Location, message: String },
}

impl fmt::Display for IoError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Open { location, message } | Self::Unsupported { location, message } => {
                write!(formatter, "cannot open {}: {message}", location.display())
            }
        }
    }
}

impl std::error::Error for IoError {}

/// Opens a location as a byte stream with the default HTTP cache budget.
pub fn open(location: &Location) -> Result<Box<dyn MediaSource>, IoError> {
    open_with_cache_bytes(location, DEFAULT_CACHE_BUDGET_PAGES as u64 * PAGE_BYTES)
}

/// Opens a location with a configurable HTTP cache budget in bytes.
///
/// Local files ignore the budget and retain their M1 behaviour. HLS manifests
/// are detected here and become one segment source.
pub fn open_with_cache_bytes(location: &Location, cache_bytes: u64) -> Result<Box<dyn MediaSource>, IoError> {
    crate::hls::open_location(location, cache_bytes)
}

/// Opens the underlying byte resource without manifest expansion.
pub(crate) fn open_raw(location: &Location, cache_bytes: u64) -> Result<Box<dyn MediaSource>, IoError> {
    let stats = Arc::new(Stats::with_cache_bytes(cache_bytes));
    open_raw_with_stats(location, cache_bytes, stats)
}

pub(crate) fn open_raw_with_stats(
    location: &Location,
    cache_bytes: u64,
    stats: Arc<Stats>,
) -> Result<Box<dyn MediaSource>, IoError> {
    match location {
        Location::Path(path) | Location::File(path) => {
            let source = FileSource::open_with_stats(path, stats)?;
            Ok(Box::new(source))
        }
        Location::Http(_) | Location::Https(_) => {
            let options = crate::http::HttpOptions {
                cache_bytes,
                ..crate::http::HttpOptions::default()
            };
            let source = crate::http::HttpSource::open_with_options_and_stats(location, options, stats)?;
            Ok(Box::new(source))
        }
    }
}

/// Reads a playlist resource without expanding it into an HLS segment stream.
pub fn read_bytes(location: &Location) -> Result<Vec<u8>, IoError> {
    let mut source = open_raw(location, DEFAULT_CACHE_BUDGET_PAGES as u64 * PAGE_BYTES)?;
    let mut bytes = Vec::new();
    source.read_to_end(&mut bytes).map_err(|error| IoError::Open {
        location: location.clone(),
        message: error.to_string(),
    })?;
    Ok(bytes)
}

#[cfg(test)]
// A test may `expect` with a message; production code may not.
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn a_file_source_reads_and_reopens() {
        let path = std::env::temp_dir().join(format!("tmplay-io-source-{}", std::process::id()));
        std::fs::write(&path, b"media bytes").expect("a source fixture");
        let mut source = FileSource::open(&path).expect("a file source");
        assert_eq!(source.byte_len(), Some(11));
        assert!(source.is_seekable());
        assert_eq!(source.content_hint(), None);
        let mut bytes = Vec::new();
        source.read_to_end(&mut bytes).expect("read the source");
        assert_eq!(bytes, b"media bytes");
        let mut reopened = source.reopen().expect("a reopened source");
        reopened.seek(SeekFrom::Start(6)).expect("seek the reopened source");
        let mut tail = Vec::new();
        reopened.read_to_end(&mut tail).expect("read the reopened source");
        assert_eq!(tail, b"bytes");
        // The fixture is test-owned and removed on every exit path.
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn an_invalid_remote_location_has_an_open_error_without_network_io() {
        let location = Location::Http("http://[invalid".to_owned());
        let error = match open(&location) {
            Err(error) => error,
            Ok(_) => panic!("an invalid remote source unexpectedly opened"),
        };
        assert!(matches!(error, IoError::Open { .. }));
        assert!(error.to_string().contains("http://[invalid"));
    }
}
