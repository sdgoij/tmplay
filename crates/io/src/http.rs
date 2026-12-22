use std::collections::{BTreeSet, HashMap, VecDeque};
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use ureq::ResponseExt;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
use ureq::{Agent, Body};
use url::Url;

use crate::source::{DEFAULT_CACHE_BUDGET_PAGES, PAGE_BYTES, Stats, UNCACHED_BUDGET_PAGES, cache_budget_pages};
use crate::{IoError, IoStats, IoStatsHandle, Location, MediaSource};

const PAGE_SHIFT: u64 = 18;
const PAGE_MASK: u64 = PAGE_BYTES - 1;
const LOOKAHEAD_PAGES: usize = 4;
const MAX_REQUEST_BYTES: u64 = PAGE_BYTES * LOOKAHEAD_PAGES as u64;
const SEQUENTIAL_RING_BYTES: usize = PAGE_BYTES as usize;

/// HTTP transport settings. The cache budget is rounded down to whole pages,
/// with a minimum of one page; pinned pages are never LRU eviction candidates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HttpOptions {
    pub cache_bytes: u64,
    pub connect_timeout: Duration,
    pub read_timeout: Duration,
}

impl Default for HttpOptions {
    fn default() -> Self {
        Self {
            cache_bytes: DEFAULT_CACHE_BUDGET_PAGES as u64 * PAGE_BYTES,
            connect_timeout: Duration::from_secs(5),
            read_timeout: Duration::from_secs(10),
        }
    }
}

/// An HTTP or HTTPS byte stream. Range resources use a shared paged cache;
/// non-range responses use a bounded sequential ring instead.
pub struct HttpSource {
    shared: Arc<Shared>,
    cursor: u64,
    pending_error: Option<PendingError>,
}

struct PendingError {
    kind: io::ErrorKind,
    message: String,
}

impl PendingError {
    fn new(error: io::Error) -> Self {
        Self {
            kind: error.kind(),
            message: error.to_string(),
        }
    }

    fn into_error(self) -> io::Error {
        io::Error::new(self.kind, self.message)
    }
}

struct Shared {
    core: Arc<Core>,
    _worker: Option<Worker>,
}

struct Core {
    agent: Agent,
    url: Url,
    len: Option<u64>,
    mode: Mode,
    content_hint: Option<String>,
    content_type: Option<String>,
    state: Mutex<CacheState>,
    condvar: Condvar,
    stats: Arc<Stats>,
}

impl Drop for Core {
    fn drop(&mut self) {
        let state = match self.state.get_mut() {
            Ok(state) => state,
            Err(_) => return,
        };
        for (_, page) in std::mem::take(&mut state.pages) {
            self.stats.cache_removed(page.bytes.len() as u64);
        }
        for (_, bytes) in std::mem::take(&mut state.uncached) {
            self.stats.uncached_removed(bytes.len() as u64);
        }
    }
}

struct Worker {
    core: Arc<Core>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        if let Ok(mut state) = self.core.state.lock() {
            state.shutdown = true;
        }
        self.core.condvar.notify_all();
        // The last source handle shuts down its shared connection pool so a
        // stalled request cannot keep the worker alive during drop.
        let agent = self.core.agent.clone();
        agent.shutdown();
        if let Some(handle) = self.handle.take()
            && let Ok(()) = handle.join()
        {}
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Range,
    Sequential,
}

struct CacheState {
    generation: u64,
    shutdown: bool,
    pages: HashMap<u64, Page>,
    // A pinned fetch that cannot fit the configured cache is a transient
    // read, not an LRU entry; it is cleared on the next generation.
    uncached: HashMap<u64, Vec<u8>>,
    pinned: BTreeSet<u64>,
    wanted: BTreeSet<u64>,
    urgent: Option<u64>,
    failures: HashMap<u64, Failure>,
    next_use: u64,
    budget_pages: usize,
    sequential: Option<SequentialState>,
}

struct Page {
    bytes: Vec<u8>,
    last_used: u64,
}

struct Failure {
    generation: u64,
    message: String,
}

struct SequentialState {
    reader: ureq::BodyReader<'static>,
    ring: VecDeque<u8>,
    fill: Vec<u8>,
    eof: bool,
}

struct RangeRequest {
    start: u64,
    end: u64,
    pages: Vec<u64>,
    generation: u64,
}

impl RangeRequest {
    fn bytes(&self) -> u64 {
        self.end - self.start + 1
    }
}

struct ContentRange {
    start: u64,
    end: u64,
    total: Option<u64>,
}

enum Probe {
    Range {
        bytes: Vec<u8>,
        range: ContentRange,
        content_type: Option<String>,
    },
    Full {
        response: ureq::http::Response<Body>,
        len: Option<u64>,
    },
    Fallback,
}

impl HttpSource {
    /// Opens an HTTP location with the ADR default cache and timeout budgets.
    pub fn open(location: &Location) -> Result<Self, IoError> {
        Self::open_with_options(location, HttpOptions::default())
    }

    /// Opens an HTTP location with a configurable cache budget in bytes.
    pub fn open_with_cache_bytes(location: &Location, cache_bytes: u64) -> Result<Self, IoError> {
        Self::open_with_options(
            location,
            HttpOptions {
                cache_bytes,
                ..HttpOptions::default()
            },
        )
    }

    /// Opens an HTTP location with explicit cache and timeout settings.
    pub fn open_with_options(location: &Location, options: HttpOptions) -> Result<Self, IoError> {
        let stats = Arc::new(Stats::with_cache_bytes(options.cache_bytes));
        Self::open_with_options_and_stats(location, options, stats)
    }

    pub(crate) fn open_with_options_and_stats(
        location: &Location,
        options: HttpOptions,
        stats: Arc<Stats>,
    ) -> Result<Self, IoError> {
        let uri = location.uri().ok_or_else(|| IoError::Unsupported {
            location: location.clone(),
            message: "HTTP transport requires an HTTP or HTTPS location".to_owned(),
        })?;
        let url = Url::parse(uri).map_err(|error| open_error(location, format!("invalid HTTP URL: {error}")))?;
        let agent = make_agent(location, &options)?;
        let budget_pages = cache_budget_pages(options.cache_bytes);
        match probe_range(location, &agent, &url)? {
            Probe::Full { response, len } => {
                let content_type = header(&response, "Content-Type");
                sequential_source(location, agent, response, len, budget_pages, content_type, stats)
            }
            Probe::Fallback => {
                let response = send(&agent, &url, None).map_err(|message| open_error(location, message))?;
                validate_response(location, &response, &url)?;
                if response.status() != 200 {
                    return Err(open_error(
                        location,
                        format!("sequential GET returned HTTP {}", response.status()),
                    ));
                }
                let len = response.body().content_length();
                let content_type = header(&response, "Content-Type");
                sequential_source(location, agent, response, len, budget_pages, content_type, stats)
            }
            Probe::Range {
                bytes,
                range,
                content_type,
            } => {
                let len = range
                    .total
                    .ok_or_else(|| open_error(location, "range response has no total length"))?;
                range_source(location, agent, bytes, len, budget_pages, content_type, stats)
            }
        }
    }
}

impl Read for HttpSource {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        if let Some(error) = self.pending_error.take() {
            return Err(error.into_error());
        }
        let before = self.cursor;
        let result = match self.shared.core.mode {
            Mode::Range => self.read_range(buffer),
            Mode::Sequential => self.read_sequential(buffer),
        };
        match result {
            Ok(written) => {
                self.shared.core.stats.add_bytes_read(written as u64);
                Ok(written)
            }
            Err(error) => {
                let written = self.cursor.saturating_sub(before);
                if written > 0 {
                    self.shared.core.stats.add_bytes_read(written);
                    self.pending_error = Some(PendingError::new(error));
                    Ok(written as usize)
                } else {
                    Err(error)
                }
            }
        }
    }
}

impl Seek for HttpSource {
    fn seek(&mut self, whence: SeekFrom) -> io::Result<u64> {
        self.pending_error = None;
        match self.shared.core.mode {
            Mode::Range => self.seek_range(whence),
            Mode::Sequential => Err(unsupported_seek()),
        }
    }
}

impl MediaSource for HttpSource {
    fn byte_len(&self) -> Option<u64> {
        self.shared.core.len
    }

    fn is_seekable(&self) -> bool {
        self.shared.core.mode == Mode::Range
    }

    fn content_hint(&self) -> Option<&str> {
        self.shared.core.content_hint.as_deref()
    }

    fn content_type(&self) -> Option<&str> {
        self.shared.core.content_type.as_deref()
    }

    fn stats(&self) -> IoStats {
        self.shared.core.stats.snapshot()
    }

    fn stats_handle(&self) -> Option<IoStatsHandle> {
        Some(IoStatsHandle::new(Arc::clone(&self.shared.core.stats)))
    }

    fn reopen(&self) -> Option<Box<dyn MediaSource>> {
        if self.shared.core.mode != Mode::Range {
            // A sequential response has one consumable reader; a second handle
            // cannot independently replay it without another network request.
            return None;
        }
        Some(Box::new(Self {
            shared: Arc::clone(&self.shared),
            cursor: 0,
            pending_error: None,
        }))
    }
}

impl HttpSource {
    fn read_range(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let len = self
            .shared
            .core
            .len
            .ok_or_else(|| io::Error::other("range source has no length"))?;
        if self.cursor >= len {
            return Ok(0);
        }
        let remaining = len - self.cursor;
        let target = if remaining < buffer.len() as u64 {
            remaining as usize
        } else {
            buffer.len()
        };
        let mut written = 0;
        while written < target {
            let page = self.cursor >> PAGE_SHIFT;
            let within = (self.cursor & PAGE_MASK) as usize;
            let page_end = ((page + 1) << PAGE_SHIFT).min(len);
            let available = (page_end - self.cursor) as usize;
            let count = (target - written).min(available);
            let mut state = state_guard(&self.shared.core)?;
            let from_uncached = !state.pages.contains_key(&page) && state.uncached.contains_key(&page);
            let cached = if from_uncached {
                state.uncached.get(&page).map(|bytes| bytes.as_slice())
            } else {
                state.pages.get(&page).map(|cached| cached.bytes.as_slice())
            };
            if let Some(cached) = cached {
                if within >= cached.len() {
                    return Err(io::Error::other("cached page is shorter than its range"));
                }
                let count = count.min(cached.len() - within);
                let finished = from_uncached && within + count == cached.len();
                buffer[written..written + count].copy_from_slice(&cached[within..within + count]);
                if !from_uncached {
                    state.touch(page);
                    self.shared.core.stats.cache_hit();
                }
                self.cursor += count as u64;
                written += count;
                if finished {
                    state.remove_uncached(&self.shared.core.stats, page);
                }
                continue;
            }
            self.shared.core.stats.cache_miss();
            self.shared.core.stats.set_rebuffering(true);
            drop(state);
            let result = self.wait_for_page(page);
            self.shared.core.stats.set_rebuffering(false);
            result?;
        }
        Ok(written)
    }

    fn wait_for_page(&self, page: u64) -> io::Result<()> {
        let len = self
            .shared
            .core
            .len
            .ok_or_else(|| io::Error::other("range source has no length"))?;
        let mut generation = {
            let mut state = state_guard(&self.shared.core)?;
            state.generation = state.generation.wrapping_add(1);
            state.clear_uncached(&self.shared.core.stats);
            state.failures.clear();
            mark_urgent(&mut state, page);
            add_lookahead(&mut state, page, len);
            state.generation
        };
        self.shared.core.condvar.notify_all();
        loop {
            let mut state = state_guard(&self.shared.core)?;
            if state.pages.contains_key(&page) || state.uncached.contains_key(&page) {
                return Ok(());
            }
            if state.shutdown {
                return Err(io::Error::other("HTTP cache worker stopped"));
            }
            let failure = state
                .failures
                .get(&page)
                .map(|failure| (failure.generation, failure.message.clone()));
            if let Some((failure_generation, message)) = failure {
                if failure_generation == state.generation {
                    return Err(io::Error::other(message));
                }
                state.failures.remove(&page);
            }
            if state.generation != generation {
                generation = state.generation;
                mark_urgent(&mut state, page);
                add_lookahead(&mut state, page, len);
                self.shared.core.condvar.notify_all();
            }
            drop(wait_state(&self.shared.core, state)?);
        }
    }

    fn seek_range(&mut self, whence: SeekFrom) -> io::Result<u64> {
        let len = self
            .shared
            .core
            .len
            .ok_or_else(|| io::Error::other("range source has no length"))?;
        let target = match whence {
            SeekFrom::Start(offset) => i128::from(offset),
            SeekFrom::End(offset) => i128::from(len) + i128::from(offset),
            SeekFrom::Current(offset) => i128::from(self.cursor) + i128::from(offset),
        };
        if target < 0 || target > i128::from(len) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "HTTP seek is outside the resource",
            ));
        }
        let target = target as u64;
        {
            let mut state = state_guard(&self.shared.core)?;
            state.generation = state.generation.wrapping_add(1);
            state.urgent = None;
            state.failures.clear();
            state.clear_uncached(&self.shared.core.stats);
            let pinned = state.pinned.clone();
            state.wanted.retain(|page| pinned.contains(page));
        }
        self.shared.core.condvar.notify_all();
        self.cursor = target;
        if target < len {
            let page = target >> PAGE_SHIFT;
            let last_page = (len - 1) >> PAGE_SHIFT;
            let mut state = state_guard(&self.shared.core)?;
            if !state.pages.contains_key(&page) {
                for offset in 0..LOOKAHEAD_PAGES as u64 {
                    let candidate = page + offset;
                    if candidate > last_page || state.pages.contains_key(&candidate) {
                        break;
                    }
                    state.wanted.insert(candidate);
                }
            }
        }
        self.shared.core.condvar.notify_all();
        Ok(target)
    }

    fn read_sequential(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let target = if let Some(len) = self.shared.core.len {
            if self.cursor >= len {
                return Ok(0);
            }
            let remaining = len - self.cursor;
            if remaining < buffer.len() as u64 {
                remaining as usize
            } else {
                buffer.len()
            }
        } else {
            buffer.len()
        };
        let mut state = state_guard(&self.shared.core)?;
        let sequential = state
            .sequential
            .as_mut()
            .ok_or_else(|| io::Error::other("sequential HTTP state is missing"))?;
        let mut written = 0;
        while written < target {
            if sequential.ring.is_empty() {
                if sequential.eof {
                    break;
                }
                fill_sequential(&self.shared.core, sequential)?;
            }
            let contiguous = sequential.ring.make_contiguous();
            let count = (target - written).min(contiguous.len());
            if count == 0 {
                break;
            }
            buffer[written..written + count].copy_from_slice(&contiguous[..count]);
            sequential.ring.drain(..count);
            written += count;
            self.cursor += count as u64;
        }
        Ok(written)
    }
}

impl CacheState {
    fn new(pinned: BTreeSet<u64>, sequential: Option<SequentialState>, budget_pages: usize) -> Self {
        Self {
            generation: 0,
            shutdown: false,
            pages: HashMap::new(),
            uncached: HashMap::new(),
            pinned,
            wanted: BTreeSet::new(),
            urgent: None,
            failures: HashMap::new(),
            next_use: 0,
            budget_pages,
            sequential,
        }
    }

    fn touch(&mut self, page: u64) {
        if let Some(cached) = self.pages.get_mut(&page) {
            cached.last_used = self.next_use;
            self.next_use = self.next_use.wrapping_add(1);
        }
    }

    fn clear_uncached(&mut self, stats: &Stats) {
        for (_, bytes) in std::mem::take(&mut self.uncached) {
            stats.uncached_removed(bytes.len() as u64);
        }
    }

    fn remove_uncached(&mut self, stats: &Stats, page: u64) {
        if let Some(bytes) = self.uncached.remove(&page) {
            stats.uncached_removed(bytes.len() as u64);
        }
    }

    fn insert_uncached(&mut self, stats: &Stats, page: u64, bytes: Vec<u8>) {
        while self.uncached.len() >= UNCACHED_BUDGET_PAGES {
            let Some(old_page) = self.uncached.keys().next().copied() else {
                break;
            };
            self.remove_uncached(stats, old_page);
        }
        let bytes_len = bytes.len() as u64;
        self.uncached.insert(page, bytes);
        stats.uncached_inserted(bytes_len);
    }

    fn prune_wanted(&mut self) {
        let wanted = std::mem::take(&mut self.wanted);
        self.wanted = wanted
            .into_iter()
            .filter(|page| !self.pages.contains_key(page) && !self.uncached.contains_key(page))
            .collect();
    }

    fn insert(&mut self, stats: &Stats, page: u64, bytes: Vec<u8>) -> Option<Vec<u8>> {
        if let Some(cached) = self.pages.get_mut(&page) {
            let old_bytes = cached.bytes.len() as u64;
            let new_bytes = bytes.len() as u64;
            cached.bytes = bytes;
            self.touch(page);
            stats.cache_replaced(old_bytes, new_bytes);
            return None;
        }
        while self.pages.len() >= self.budget_pages {
            let candidate = self
                .pages
                .iter()
                .filter(|(candidate, _)| !self.pinned.contains(candidate))
                .min_by_key(|(_, cached)| cached.last_used)
                .map(|(candidate, _)| *candidate);
            if let Some(candidate) = candidate {
                if let Some(removed) = self.pages.remove(&candidate) {
                    stats.cache_removed(removed.bytes.len() as u64);
                }
            } else {
                return Some(bytes);
            }
        }
        let last_used = self.next_use;
        self.next_use = self.next_use.wrapping_add(1);
        let bytes_len = bytes.len() as u64;
        self.pages.insert(page, Page { bytes, last_used });
        stats.cache_inserted(bytes_len);
        None
    }
}

fn state_guard(core: &Core) -> io::Result<MutexGuard<'_, CacheState>> {
    core.state
        .lock()
        .map_err(|_| io::Error::other("HTTP cache lock is poisoned"))
}

fn wait_state<'a>(core: &Core, state: MutexGuard<'a, CacheState>) -> io::Result<MutexGuard<'a, CacheState>> {
    core.condvar
        .wait(state)
        .map_err(|_| io::Error::other("HTTP cache lock is poisoned"))
}

fn unsupported_seek() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "sequential HTTP source does not support seeking",
    )
}

fn open_error(location: &Location, message: impl Into<String>) -> IoError {
    IoError::Open {
        location: location.clone(),
        message: message.into(),
    }
}

#[allow(deprecated)]
fn make_agent(location: &Location, options: &HttpOptions) -> Result<Agent, IoError> {
    // The ring provider is intentional despite rustls marking its convenience
    // constructor deprecated for post-quantum algorithm support.
    let root_store = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let client_config = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|error| open_error(location, format!("TLS provider configuration: {error}")))?
        .with_root_certificates(root_store)
        .with_no_client_auth();
    // ureq 3 builds its own ClientConfig; its public boundary accepts the
    // provider from this explicitly configured ring ClientConfig.
    let provider = client_config.crypto_provider().clone();
    let tls = TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        .root_certs(RootCerts::WebPki)
        .unversioned_rustls_crypto_provider(provider)
        .build();
    let config = Agent::config_builder()
        .proxy(None)
        .http_status_as_error(false)
        .max_redirects(0)
        .save_redirect_history(true)
        .accept_encoding("identity")
        .tls_config(tls)
        .timeout_resolve(Some(options.connect_timeout))
        .timeout_connect(Some(options.connect_timeout))
        .timeout_per_read(Some(options.read_timeout))
        .timeout_recv_response(Some(options.read_timeout))
        .timeout_recv_body(None)
        .timeout_global(None)
        .build();
    Ok(config.new_agent())
}

fn send(agent: &Agent, url: &Url, range: Option<(u64, u64)>) -> Result<ureq::http::Response<Body>, String> {
    send_with_total_timeout(agent, url, range, None)
}

// Sequential bodies can outlive a total budget; range fetches keep one.
fn send_range(agent: &Agent, url: &Url, range: (u64, u64)) -> Result<ureq::http::Response<Body>, String> {
    send_with_total_timeout(agent, url, Some(range), agent.config().timeout_per_read())
}

fn send_with_total_timeout(
    agent: &Agent,
    url: &Url,
    range: Option<(u64, u64)>,
    total_timeout: Option<Duration>,
) -> Result<ureq::http::Response<Body>, String> {
    let mut request = agent.get(url.as_str()).header("Accept-Encoding", "identity");
    if let Some((start, end)) = range {
        request = request.header("Range", format!("bytes={start}-{end}"));
    }
    request
        .config()
        .timeout_recv_body(total_timeout)
        .timeout_global(total_timeout)
        .build()
        .call()
        .map_err(|error| error.to_string())
}

fn validate_response(location: &Location, response: &ureq::http::Response<Body>, url: &Url) -> Result<(), IoError> {
    validate_response_message(response, url).map_err(|message| open_error(location, message))
}

fn validate_response_message(response: &ureq::http::Response<Body>, url: &Url) -> Result<(), String> {
    let status = response.status();
    if status.is_redirection() {
        return Err(format!("HTTP redirect {status} is not accepted for a byte source"));
    }
    if response.get_uri() != url.as_str() {
        return Err("HTTP response URI differs after a redirect".to_owned());
    }
    Ok(())
}

fn header(response: &ureq::http::Response<Body>, name: &str) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.trim().to_owned())
}

fn accepts_ranges(response: &ureq::http::Response<Body>) -> bool {
    header(response, "Accept-Ranges").is_some_and(|value| value.eq_ignore_ascii_case("bytes"))
}

fn read_body(response: &mut ureq::http::Response<Body>, limit: u64) -> Result<Vec<u8>, String> {
    response
        .body_mut()
        .with_config()
        .limit(limit)
        .read_to_vec()
        .map_err(|error| error.to_string())
}

fn parse_content_range(value: &str) -> Result<ContentRange, String> {
    let rest = value
        .trim()
        .strip_prefix("bytes")
        .ok_or_else(|| "Content-Range has no bytes unit".to_owned())?
        .trim_start();
    let (range, total) = rest
        .split_once('/')
        .ok_or_else(|| "Content-Range has no total length field".to_owned())?;
    let (start, end) = range
        .trim()
        .split_once('-')
        .ok_or_else(|| "Content-Range has no byte range".to_owned())?;
    let start = start
        .trim()
        .parse::<u64>()
        .map_err(|_| "Content-Range start is not a number".to_owned())?;
    let end = end
        .trim()
        .parse::<u64>()
        .map_err(|_| "Content-Range end is not a number".to_owned())?;
    let total = if total.trim() == "*" {
        None
    } else {
        Some(
            total
                .trim()
                .parse::<u64>()
                .map_err(|_| "Content-Range total is not a number".to_owned())?,
        )
    };
    if start > end {
        return Err("Content-Range start is after its end".to_owned());
    }
    if let Some(total) = total
        && (total == 0 || end >= total)
    {
        return Err("Content-Range end is outside the total length".to_owned());
    }
    Ok(ContentRange { start, end, total })
}

fn probe_range(location: &Location, agent: &Agent, url: &Url) -> Result<Probe, IoError> {
    let mut response = send(agent, url, Some((0, PAGE_BYTES - 1))).map_err(|message| open_error(location, message))?;
    validate_response(location, &response, url)?;
    let status = response.status();
    if status == 200 {
        let len = response.body().content_length();
        return Ok(Probe::Full { response, len });
    }
    if status != 206 {
        return Err(open_error(location, format!("range probe returned HTTP {status}")));
    }
    if !accepts_ranges(&response) || response.body().content_length().is_none() {
        return Ok(Probe::Fallback);
    }
    let content_range = header(&response, "Content-Range")
        .ok_or_else(|| open_error(location, "range response has no Content-Range"))?;
    let range = parse_content_range(&content_range).map_err(|message| open_error(location, message))?;
    if range.start != 0 || range.end > PAGE_BYTES - 1 {
        return Err(open_error(location, "range probe returned an unexpected byte range"));
    }
    let expected = range.end - range.start + 1;
    let content_length = response
        .body()
        .content_length()
        .ok_or_else(|| open_error(location, "range response has no Content-Length"))?;
    if content_length != expected {
        return Err(open_error(
            location,
            "range response Content-Length does not match Content-Range",
        ));
    }
    let bytes = read_body(&mut response, expected).map_err(|message| open_error(location, message))?;
    if bytes.len() as u64 != expected {
        return Err(open_error(
            location,
            "range response body is shorter than Content-Range",
        ));
    }
    let Some(len) = range.total else {
        return Ok(Probe::Fallback);
    };
    let expected_end = (PAGE_BYTES - 1).min(len - 1);
    if range.end != expected_end {
        return Err(open_error(location, "range probe returned a partial page"));
    }
    Ok(Probe::Range {
        bytes,
        range,
        content_type: header(&response, "Content-Type"),
    })
}

fn sequential_source(
    location: &Location,
    agent: Agent,
    response: ureq::http::Response<Body>,
    len: Option<u64>,
    budget_pages: usize,
    content_type: Option<String>,
    stats: Arc<Stats>,
) -> Result<HttpSource, IoError> {
    let reader = response.into_parts().1.into_reader();
    let sequential = SequentialState {
        reader,
        ring: VecDeque::with_capacity(SEQUENTIAL_RING_BYTES),
        fill: vec![0; SEQUENTIAL_RING_BYTES],
        eof: false,
    };
    let core = Arc::new(Core {
        agent,
        url: Url::parse(
            location
                .uri()
                .ok_or_else(|| open_error(location, "HTTP URL is missing"))?,
        )
        .map_err(|error| open_error(location, format!("invalid HTTP URL: {error}")))?,
        len,
        mode: Mode::Sequential,
        content_hint: location.extension(),
        content_type,
        state: Mutex::new(CacheState::new(BTreeSet::new(), Some(sequential), budget_pages)),
        condvar: Condvar::new(),
        stats,
    });
    Ok(HttpSource {
        shared: Arc::new(Shared { core, _worker: None }),
        cursor: 0,
        pending_error: None,
    })
}

fn range_source(
    location: &Location,
    agent: Agent,
    bytes: Vec<u8>,
    len: u64,
    budget_pages: usize,
    content_type: Option<String>,
    stats: Arc<Stats>,
) -> Result<HttpSource, IoError> {
    if len == 0 {
        return Err(open_error(location, "range resource has an empty total length"));
    }
    let last_page = (len - 1) >> PAGE_SHIFT;
    let mut pinned = BTreeSet::new();
    pinned.insert(0);
    pinned.insert(last_page);
    if last_page > 0 {
        pinned.insert(last_page - 1);
    }
    let mut state = CacheState::new(pinned, None, budget_pages);
    let bytes_len = bytes.len() as u64;
    state.pages.insert(0, Page { bytes, last_used: 0 });
    state.next_use = 1;
    stats.cache_inserted(bytes_len);
    for page in &state.pinned {
        if *page != 0 && !state.pages.contains_key(page) {
            state.wanted.insert(*page);
        }
    }
    let core = Arc::new(Core {
        agent,
        url: Url::parse(
            location
                .uri()
                .ok_or_else(|| open_error(location, "HTTP URL is missing"))?,
        )
        .map_err(|error| open_error(location, format!("invalid HTTP URL: {error}")))?,
        len: Some(len),
        mode: Mode::Range,
        content_hint: location.extension(),
        content_type,
        state: Mutex::new(state),
        condvar: Condvar::new(),
        stats,
    });
    let worker = start_worker(Arc::clone(&core), location)?;
    Ok(HttpSource {
        shared: Arc::new(Shared {
            core,
            _worker: Some(worker),
        }),
        cursor: 0,
        pending_error: None,
    })
}

fn start_worker(core: Arc<Core>, location: &Location) -> Result<Worker, IoError> {
    let worker_core = Arc::clone(&core);
    let handle = thread::Builder::new()
        .name("tmplay-http-cache".to_owned())
        .spawn(move || worker_loop(worker_core))
        .map_err(|error| open_error(location, format!("cannot start HTTP cache worker: {error}")))?;
    Ok(Worker {
        core,
        handle: Some(handle),
    })
}

fn worker_loop(core: Arc<Core>) {
    loop {
        let request = {
            let mut state = match core.state.lock() {
                Ok(state) => state,
                Err(_) => return,
            };
            if state.shutdown || core.mode != Mode::Range {
                return;
            }
            let Some(request) = build_request(&core, &mut state) else {
                let waited = match core.condvar.wait(state) {
                    Ok(state) => state,
                    Err(_) => return,
                };
                drop(waited);
                continue;
            };
            core.stats.set_bytes_in_flight(request.bytes());
            request
        };
        let result = fetch_range(&core, &request);
        let mut state = match core.state.lock() {
            Ok(state) => state,
            Err(_) => return,
        };
        core.stats.set_bytes_in_flight(0);
        if state.shutdown {
            return;
        }
        match result {
            Ok(bytes) if state.generation == request.generation => {
                cache_response(&core, &mut state, &request, bytes);
            }
            Ok(bytes) => {
                // Pinned tail pages are independent of the old cursor. Keep
                // them when a seek changed the generation; non-pinned
                // lookahead is still discarded with the old cursor.
                if request
                    .pages
                    .iter()
                    .all(|page| state.pinned.contains(page) && state.wanted.contains(page))
                {
                    cache_response(&core, &mut state, &request, bytes);
                }
            }
            Err(message) if state.generation == request.generation => {
                for page in &request.pages {
                    state.wanted.remove(page);
                    state.failures.insert(
                        *page,
                        Failure {
                            generation: request.generation,
                            message: message.clone(),
                        },
                    );
                }
                if state.urgent.is_some_and(|page| request.pages.contains(&page)) {
                    state.urgent = None;
                }
            }
            Err(_) => {}
        }
        core.condvar.notify_all();
    }
}

fn mark_urgent(state: &mut CacheState, page: u64) {
    let pinned = state.pinned.clone();
    state.wanted.retain(|candidate| pinned.contains(candidate));
    state.wanted.insert(page);
    state.urgent = Some(page);
}

fn add_lookahead(state: &mut CacheState, page: u64, len: u64) {
    let last_page = (len - 1) >> PAGE_SHIFT;
    for offset in 0..LOOKAHEAD_PAGES as u64 {
        let candidate = page + offset;
        if candidate > last_page || state.pages.contains_key(&candidate) || state.uncached.contains_key(&candidate) {
            break;
        }
        state.wanted.insert(candidate);
    }
}

fn build_request(core: &Core, state: &mut CacheState) -> Option<RangeRequest> {
    let len = core.len?;
    state.prune_wanted();
    if let Some(page) = state.urgent {
        if state.pages.contains_key(&page) || state.uncached.contains_key(&page) {
            state.urgent = None;
        } else {
            state.wanted.insert(page);
        }
    }
    let start = request_start(state)?;
    let last_page = (len - 1) >> PAGE_SHIFT;
    let mut pages = Vec::new();
    let mut candidate = start;
    while pages.len() < LOOKAHEAD_PAGES && candidate <= last_page {
        if state.pages.contains_key(&candidate) || !state.wanted.contains(&candidate) {
            break;
        }
        pages.push(candidate);
        candidate += 1;
    }
    let first = pages.first().copied()?;
    let last = pages.last().copied()?;
    let start_byte = first << PAGE_SHIFT;
    let end_byte = ((last + 1) << PAGE_SHIFT).min(len) - 1;
    if end_byte - start_byte + 1 > MAX_REQUEST_BYTES {
        return None;
    }
    Some(RangeRequest {
        start: start_byte,
        end: end_byte,
        pages,
        generation: state.generation,
    })
}

fn request_start(state: &CacheState) -> Option<u64> {
    if let Some(urgent) = state.urgent {
        let mut start = urgent;
        for offset in 1..LOOKAHEAD_PAGES as u64 {
            let Some(candidate) = urgent.checked_sub(offset) else {
                break;
            };
            if !state.wanted.contains(&candidate)
                || state.pages.contains_key(&candidate)
                || state.uncached.contains_key(&candidate)
            {
                break;
            }
            start = candidate;
        }
        Some(start)
    } else {
        state.wanted.iter().next().copied()
    }
}

fn fetch_range(core: &Core, request: &RangeRequest) -> Result<Vec<u8>, String> {
    let mut response = send_range(&core.agent, &core.url, (request.start, request.end))?;
    validate_response_message(&response, &core.url)?;
    if response.status() != 206 {
        return Err(format!("range request returned HTTP {}", response.status()));
    }
    if !accepts_ranges(&response) || response.body().content_length().is_none() {
        return Err("range request omitted Accept-Ranges or Content-Length".to_owned());
    }
    let content_range =
        header(&response, "Content-Range").ok_or_else(|| "range response has no Content-Range".to_owned())?;
    let range = parse_content_range(&content_range)?;
    if range.start != request.start || range.end != request.end {
        return Err("range response does not match the requested range".to_owned());
    }
    if range.total != core.len {
        return Err("range response total length changed".to_owned());
    }
    let expected = request.bytes();
    let content_length = response
        .body()
        .content_length()
        .ok_or_else(|| "range response has no Content-Length".to_owned())?;
    if content_length != expected {
        return Err("range response Content-Length does not match Content-Range".to_owned());
    }
    let bytes = read_body(&mut response, expected)?;
    if bytes.len() as u64 != expected {
        return Err("range response body is shorter than Content-Range".to_owned());
    }
    Ok(bytes)
}

fn cache_response(core: &Core, state: &mut CacheState, request: &RangeRequest, bytes: Vec<u8>) {
    let len = core.len.unwrap_or(0);
    let urgent = state.urgent;
    let mut offset = request.start;
    for page in &request.pages {
        let page_start = page << PAGE_SHIFT;
        let page_end = ((page + 1) << PAGE_SHIFT).min(len);
        let page_bytes = (page_end - page_start) as usize;
        let start = (offset - request.start) as usize;
        let page_bytes = bytes[start..start + page_bytes].to_vec();
        let uncached = state.insert(&core.stats, *page, page_bytes);
        match uncached {
            // Only the urgent page needs a transient buffer when every pinned
            // page exceeds the LRU budget. Other read-ahead can be fetched
            // again when it is actually requested.
            Some(bytes) if urgent == Some(*page) => {
                state.insert_uncached(&core.stats, *page, bytes);
            }
            Some(_) | None => {
                state.remove_uncached(&core.stats, *page);
            }
        }
        state.wanted.remove(page);
        state.failures.remove(page);
        offset += page_end - page_start;
    }
    if state.urgent.is_some_and(|page| {
        request.pages.contains(&page) && (state.pages.contains_key(&page) || state.uncached.contains_key(&page))
    }) {
        state.urgent = None;
    }
}

fn fill_sequential(core: &Core, state: &mut SequentialState) -> io::Result<usize> {
    let free = SEQUENTIAL_RING_BYTES - state.ring.len();
    core.stats.set_rebuffering(true);
    core.stats.set_bytes_in_flight(free as u64);
    let result = state.reader.read(&mut state.fill[..free]);
    core.stats.set_rebuffering(false);
    core.stats.set_bytes_in_flight(0);
    let read = result?;
    if read == 0 {
        state.eof = true;
        return Ok(0);
    }
    state.ring.extend(&state.fill[..read]);
    Ok(read)
}

#[cfg(test)]
// A test may `expect` with a message; production code may not.
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use testkit::{HttpRequest, HttpResponse, HttpServer, StallGate};

    fn test_bytes(len: u64) -> Vec<u8> {
        (0..len).map(|index| (index % 251) as u8).collect()
    }

    fn parse_range(value: &str) -> Option<(u64, u64)> {
        let rest = value.trim().strip_prefix("bytes=")?;
        let (start, end) = rest.split_once('-')?;
        Some((start.parse().ok()?, end.parse().ok()?))
    }

    fn range_response(request: &HttpRequest, bytes: &[u8]) -> HttpResponse {
        let Some(range) = request.range.as_ref() else {
            return HttpResponse::new(200, bytes.to_vec()).header("Accept-Ranges", "bytes");
        };
        let Some((start, end)) = parse_range(range) else {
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
    fn range_pages_are_cached_and_reopened_without_new_reads() {
        let bytes = test_bytes(4 * PAGE_BYTES);
        let server_bytes = bytes.clone();
        let server =
            HttpServer::spawn(move |request| range_response(&request, &server_bytes)).expect("loopback server");
        let location = Location::Http(server.url());
        let mut source = HttpSource::open(&location).expect("range source");
        assert_eq!(source.byte_len(), Some(4 * PAGE_BYTES));
        assert!(source.is_seekable());

        source.seek(SeekFrom::Start(PAGE_BYTES)).expect("seek page one");
        let mut page = vec![0; PAGE_BYTES as usize];
        source.read_exact(&mut page).expect("read page one");
        assert_eq!(page, bytes[PAGE_BYTES as usize..(2 * PAGE_BYTES) as usize]);

        source.seek(SeekFrom::Start(2 * PAGE_BYTES)).expect("seek tail pages");
        let mut tail = Vec::new();
        source.read_to_end(&mut tail).expect("read tail pages");
        assert_eq!(tail, bytes[(2 * PAGE_BYTES) as usize..]);

        let requests = server.requests().expect("request snapshot").len();
        source
            .seek(SeekFrom::Start(PAGE_BYTES + 7))
            .expect("seek inside cached page");
        let mut cached = [0u8; 8];
        source.read_exact(&mut cached).expect("read cached bytes");
        assert_eq!(server.requests().expect("request snapshot").len(), requests);

        let mut reopened = source.reopen().expect("shared reopen");
        reopened.seek(SeekFrom::Start(PAGE_BYTES)).expect("seek reopened page");
        let mut reopened_page = vec![0; PAGE_BYTES as usize];
        reopened.read_exact(&mut reopened_page).expect("read reopened page");
        assert_eq!(reopened_page, page);
        assert_eq!(server.requests().expect("request snapshot").len(), requests);
        let stats = source.stats();
        assert!(stats.cached_pages <= stats.cache_budget_pages);
        assert!(stats.cache_bytes <= stats.cache_budget_bytes);
    }

    #[test]
    fn a_tiny_budget_stays_bounded_while_pinned_pages_are_read() {
        let bytes = test_bytes(4 * PAGE_BYTES);
        let server_bytes = bytes.clone();
        let server =
            HttpServer::spawn(move |request| range_response(&request, &server_bytes)).expect("loopback server");
        let location = Location::Http(server.url());
        let mut source = HttpSource::open_with_cache_bytes(&location, PAGE_BYTES).expect("tiny-budget source");
        let mut read = Vec::new();
        source.read_to_end(&mut read).expect("read every page");
        assert_eq!(read, bytes);
        let stats = source.stats();
        assert!(stats.cached_pages <= 1);
        assert_eq!(stats.cache_bytes, PAGE_BYTES);
    }

    #[test]
    fn transient_pinned_pages_have_a_bounded_accounted_budget() {
        let bytes = test_bytes(4 * PAGE_BYTES);
        let server_bytes = bytes.clone();
        let server =
            HttpServer::spawn(move |request| range_response(&request, &server_bytes)).expect("loopback server");
        let location = Location::Http(server.url());
        let mut source = HttpSource::open_with_cache_bytes(&location, PAGE_BYTES).expect("tiny-budget source");
        source.seek(SeekFrom::Start(PAGE_BYTES)).expect("seek pinned page");
        let mut byte = [0u8; 1];
        source.read_exact(&mut byte).expect("read part of the transient page");

        let stats = source.stats();
        assert_eq!(stats.cached_pages, 1, "{stats:?}");
        assert_eq!(stats.cache_bytes, PAGE_BYTES, "{stats:?}");
        assert_eq!(stats.uncached_pages, 1, "{stats:?}");
        assert_eq!(stats.uncached_bytes, PAGE_BYTES, "{stats:?}");
        assert!(stats.uncached_pages <= stats.uncached_budget_pages, "{stats:?}");
        assert!(stats.uncached_bytes <= stats.uncached_budget_bytes, "{stats:?}");

        let mut rest = vec![0; PAGE_BYTES as usize - 1];
        source.read_exact(&mut rest).expect("finish the transient page");
        let stats = source.stats();
        assert_eq!(stats.uncached_pages, 0, "{stats:?}");
        assert_eq!(stats.uncached_bytes, 0, "{stats:?}");
    }

    #[test]
    fn dropping_retained_pages_updates_shared_accounting() {
        let bytes = test_bytes(4 * PAGE_BYTES);
        let server_bytes = bytes.clone();
        let server =
            HttpServer::spawn(move |request| range_response(&request, &server_bytes)).expect("loopback server");
        let location = Location::Http(server.url());
        let mut source = HttpSource::open_with_cache_bytes(&location, PAGE_BYTES).expect("tiny-budget source");
        let stats = source.stats_handle().expect("shared stats handle");
        source.seek(SeekFrom::Start(PAGE_BYTES)).expect("seek pinned page");
        let mut byte = [0u8; 1];
        source.read_exact(&mut byte).expect("retain a transient page");
        assert_eq!(stats.snapshot().uncached_pages, 1);

        drop(source);
        let stats = stats.snapshot();
        assert_eq!(stats.cached_pages, 0, "{stats:?}");
        assert_eq!(stats.cache_bytes, 0, "{stats:?}");
        assert_eq!(stats.uncached_pages, 0, "{stats:?}");
        assert_eq!(stats.uncached_bytes, 0, "{stats:?}");
    }

    #[test]
    fn cached_wanted_pages_are_pruned_and_urgent_reads_drop_old_lookahead() {
        let mut pinned = BTreeSet::new();
        pinned.insert(0);
        let mut state = CacheState::new(pinned, None, 2);
        state.pages.insert(
            0,
            Page {
                bytes: vec![1],
                last_used: 0,
            },
        );
        state.wanted.insert(0);
        state.wanted.insert(1);
        state.wanted.insert(2);

        state.prune_wanted();
        assert_eq!(state.wanted.iter().copied().collect::<Vec<_>>(), vec![1, 2]);

        mark_urgent(&mut state, 1);
        assert_eq!(state.wanted.iter().copied().collect::<Vec<_>>(), vec![1]);
        assert_eq!(state.urgent, Some(1));
    }

    #[test]
    fn build_request_ignores_cached_wanted_pages() {
        let mut pinned = BTreeSet::new();
        pinned.insert(0);
        let mut state = CacheState::new(pinned, None, 2);
        state.pages.insert(
            0,
            Page {
                bytes: vec![1],
                last_used: 0,
            },
        );
        state.wanted.insert(0);
        state.wanted.insert(1);
        let location = Location::Http("http://127.0.0.1/media".to_owned());
        let core = Core {
            agent: make_agent(&location, &HttpOptions::default()).expect("an HTTP agent"),
            url: Url::parse("http://127.0.0.1/media").expect("a loopback URL"),
            len: Some(4 * PAGE_BYTES),
            mode: Mode::Range,
            content_hint: None,
            content_type: None,
            state: Mutex::new(state),
            condvar: Condvar::new(),
            stats: Arc::new(Stats::with_budget(2)),
        };
        let mut state = core.state.lock().expect("cache state");

        let request = build_request(&core, &mut state).expect("a missing wanted page");
        assert_eq!(request.pages, vec![1]);

        state.urgent = Some(2);
        state.wanted.insert(2);
        let request = build_request(&core, &mut state).expect("an urgent page with lookahead");
        assert_eq!(request.pages, vec![1, 2]);
    }

    #[test]
    fn cache_replacement_updates_byte_accounting() {
        let stats = Stats::with_budget(1);
        let mut state = CacheState::new(BTreeSet::new(), None, 1);
        assert!(state.insert(&stats, 0, vec![1; 8]).is_none());
        assert!(state.insert(&stats, 0, vec![2; 16]).is_none());

        let snapshot = stats.snapshot();
        assert_eq!(snapshot.cached_pages, 1);
        assert_eq!(snapshot.cache_bytes, 16);
    }

    #[test]
    fn adjacent_tail_pages_are_coalesced_into_one_capped_range() {
        let bytes = test_bytes(6 * PAGE_BYTES);
        let server = HttpServer::spawn(move |request| range_response(&request, &bytes)).expect("loopback server");
        let location = Location::Http(server.url());
        let source = HttpSource::open(&location).expect("range source");
        server.wait_for_requests(2).expect("initial and tail requests");
        let requests = server.requests().expect("request snapshot");
        assert_eq!(requests.len(), 2);
        let tail_range = format!("bytes={}-{}", 4 * PAGE_BYTES, 6 * PAGE_BYTES - 1);
        assert!(
            requests
                .iter()
                .any(|request| request.range.as_deref() == Some(tail_range.as_str()))
        );
        assert!(
            requests
                .iter()
                .all(|request| request.accept_encoding.as_deref() == Some("identity"))
        );
        drop(source);
    }

    #[test]
    fn a_200_response_is_sequential_and_cannot_seek() {
        let bytes = test_bytes(1000);
        let server_bytes = bytes.clone();
        let server = HttpServer::spawn(move |_| HttpResponse::new(200, server_bytes.clone())).expect("loopback server");
        let location = Location::Http(server.url());
        let mut source = HttpSource::open(&location).expect("sequential source");
        assert!(!source.is_seekable());
        assert_eq!(source.byte_len(), Some(1000));
        let mut read = Vec::new();
        source.read_to_end(&mut read).expect("read sequential body");
        assert_eq!(read, bytes);
        let error = source.seek(SeekFrom::Start(0)).expect_err("seek must fail");
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert!(source.reopen().is_none());
    }

    #[test]
    fn missing_range_headers_use_a_fresh_sequential_get() {
        let bytes = test_bytes(1000);
        let server_bytes = bytes.clone();
        let server = HttpServer::spawn(move |request| {
            if request.range.is_some() {
                return HttpResponse::new(206, server_bytes[..100].to_vec())
                    .header("Content-Range", "bytes 0-99/1000")
                    .omit_content_length();
            }
            HttpResponse::new(200, server_bytes.clone())
        })
        .expect("loopback server");
        let location = Location::Http(server.url());
        let mut source = HttpSource::open(&location).expect("sequential fallback");
        assert!(!source.is_seekable());
        let mut read = Vec::new();
        source.read_to_end(&mut read).expect("read fallback body");
        assert_eq!(read, bytes);
        assert_eq!(
            source.seek(SeekFrom::Start(0)).expect_err("seek must fail").kind(),
            io::ErrorKind::Unsupported
        );
        server.wait_for_requests(2).expect("probe and sequential GET");
    }

    #[test]
    fn an_invalid_content_range_is_an_open_error() {
        let server = HttpServer::spawn(|_| {
            HttpResponse::new(206, vec![7; 50])
                .header("Accept-Ranges", "bytes")
                .header("Content-Range", "bytes 50-99/1000")
        })
        .expect("loopback server");
        let location = Location::Http(server.url());
        let error = match HttpSource::open(&location) {
            Err(error) => error,
            Ok(_) => panic!("invalid range must not open"),
        };
        assert!(matches!(error, IoError::Open { .. }));
        assert!(error.to_string().contains("unexpected byte range"));
    }

    #[test]
    fn a_redirect_is_rejected_before_caching() {
        let server = HttpServer::spawn(|_| {
            HttpResponse::new(302, Vec::new())
                .header("Location", "/elsewhere")
                .omit_content_length()
        })
        .expect("loopback server");
        let location = Location::Http(server.url());
        let error = match HttpSource::open(&location) {
            Err(error) => error,
            Ok(_) => panic!("redirect must not open"),
        };
        assert!(matches!(error, IoError::Open { .. }));
        assert!(error.to_string().contains("redirect"));
    }

    #[test]
    fn an_unknown_length_200_response_reads_to_eof_without_seeking() {
        let server = HttpServer::spawn(|_| HttpResponse::new(200, b"abcdef".to_vec()).omit_content_length())
            .expect("loopback server");
        let location = Location::Http(server.url());
        let mut source = HttpSource::open(&location).expect("unknown-length sequential source");
        assert_eq!(source.byte_len(), None);
        assert!(!source.is_seekable());
        let mut read = Vec::new();
        source.read_to_end(&mut read).expect("read to EOF");
        assert_eq!(read, b"abcdef");
        assert_eq!(
            source.seek(SeekFrom::Start(0)).expect_err("seek must fail").kind(),
            io::ErrorKind::Unsupported
        );
    }

    #[test]
    fn seek_cancels_a_stale_tail_response_and_preempts_it_for_an_urgent_read() {
        let bytes = test_bytes(6 * PAGE_BYTES);
        let tail_range = format!("bytes={}-{}", 4 * PAGE_BYTES, 6 * PAGE_BYTES - 1);
        let server_bytes = bytes.clone();
        let server = HttpServer::spawn(move |request| {
            if request.range.as_deref() == Some(tail_range.as_str()) {
                return HttpResponse::stall();
            }
            range_response(&request, &server_bytes)
        })
        .expect("loopback server");
        let location = Location::Http(server.url());
        let options = HttpOptions {
            cache_bytes: DEFAULT_CACHE_BUDGET_PAGES as u64 * PAGE_BYTES,
            connect_timeout: Duration::from_millis(50),
            read_timeout: Duration::from_millis(50),
        };
        let mut source = HttpSource::open_with_options(&location, options).expect("range source");
        server.wait_for_requests(2).expect("probe and stalled tail request");
        source.seek(SeekFrom::Start(PAGE_BYTES)).expect("seek preempts tail");
        let mut page = vec![0; PAGE_BYTES as usize];
        source.read_exact(&mut page).expect("urgent page read");
        assert_eq!(page, bytes[PAGE_BYTES as usize..(2 * PAGE_BYTES) as usize]);
    }

    #[test]
    fn sequential_requests_ignore_total_timeouts() {
        let server = HttpServer::spawn(|_| HttpResponse::new(200, b"abcdef".to_vec())).expect("loopback server");
        let url = Url::parse(&server.url()).expect("loopback URL");
        let config = Agent::config_builder()
            .proxy(None)
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_per_read(Some(Duration::from_millis(50)))
            .timeout_recv_response(Some(Duration::from_millis(50)))
            .timeout_recv_body(Some(Duration::ZERO))
            .timeout_global(Some(Duration::ZERO))
            .build();
        let agent = config.new_agent();
        let response = send(&agent, &url, None).expect("sequential request");
        assert_eq!(response.status(), 200);
        let mut bytes = Vec::new();
        response
            .into_parts()
            .1
            .into_reader()
            .read_to_end(&mut bytes)
            .expect("read sequential body");
        assert_eq!(bytes, b"abcdef");
    }

    #[test]
    fn a_stalled_response_uses_the_bounded_read_timeout() {
        let server = HttpServer::spawn(|_| HttpResponse::stall()).expect("loopback server");
        let location = Location::Http(server.url());
        let options = HttpOptions {
            cache_bytes: PAGE_BYTES,
            connect_timeout: Duration::from_millis(50),
            read_timeout: Duration::from_millis(50),
        };
        let error = match HttpSource::open_with_options(&location, options) {
            Err(error) => error,
            Ok(_) => panic!("stalled probe must fail"),
        };
        assert!(matches!(error, IoError::Open { .. }));
        assert!(error.to_string().contains("timeout"));
    }

    #[test]
    fn a_two_page_read_preserves_progress_when_the_second_page_stalls() {
        let bytes = test_bytes(2 * PAGE_BYTES);
        let gate = StallGate::new();
        let server_bytes = bytes.clone();
        let server_gate = Arc::clone(&gate);
        let server = HttpServer::spawn(move |request| {
            let response = range_response(&request, &server_bytes);
            let Some(range) = request.range.as_deref() else {
                return response;
            };
            let Some((start, _)) = parse_range(range) else {
                return response;
            };
            if start == PAGE_BYTES {
                return response.hold_until(Arc::clone(&server_gate));
            }
            response
        })
        .expect("loopback server");
        let location = Location::Http(server.url());
        let options = HttpOptions {
            cache_bytes: 2 * PAGE_BYTES,
            connect_timeout: Duration::from_millis(50),
            read_timeout: Duration::from_millis(50),
        };
        let mut source = HttpSource::open_with_options(&location, options).expect("range source");
        server.wait_for_requests(2).expect("probe and tail request");

        let mut buffer = vec![0; 2 * PAGE_BYTES as usize];
        let written = source.read(&mut buffer).expect("partial read before the stall");
        assert_eq!(written, PAGE_BYTES as usize);
        assert_eq!(source.cursor, PAGE_BYTES);
        assert_eq!(source.stats().bytes_read, PAGE_BYTES);

        let error = source.read(&mut [0u8; 1]).expect_err("deferred stall error");
        assert!(error.to_string().contains("timeout"), "{error}");
        gate.release();
        let mut byte = [0u8; 1];
        source.read_exact(&mut byte).expect("read after the stall is released");
        assert_eq!(byte[0], bytes[PAGE_BYTES as usize]);
    }

    #[test]
    fn pinned_pages_are_retained_while_lru_pages_are_evicted() {
        let stats = Stats::with_budget(2);
        let mut pinned = BTreeSet::new();
        pinned.insert(0);
        let mut state = CacheState::new(pinned, None, 2);
        assert!(state.insert(&stats, 0, vec![1; PAGE_BYTES as usize]).is_none());
        assert!(state.insert(&stats, 1, vec![2; PAGE_BYTES as usize]).is_none());
        assert!(state.insert(&stats, 2, vec![3; PAGE_BYTES as usize]).is_none());
        assert!(state.pages.contains_key(&0));
        assert!(!state.pages.contains_key(&1));
        assert!(state.pages.contains_key(&2));
        assert_eq!(state.pages.len(), 2);
    }

    #[test]
    fn page_arithmetic_uses_the_adr_page_size() {
        assert_eq!(PAGE_BYTES, 256 * 1024);
        assert_eq!(0u64 >> PAGE_SHIFT, 0);
        assert_eq!((PAGE_BYTES - 1) >> PAGE_SHIFT, 0);
        assert_eq!(PAGE_BYTES >> PAGE_SHIFT, 1);
        assert_eq!((PAGE_BYTES - 1) & PAGE_MASK, PAGE_BYTES - 1);
    }

    #[test]
    fn content_range_validation_rejects_bad_ranges() {
        let range = parse_content_range("bytes 0-99/1000").expect("a valid range");
        assert_eq!(range.start, 0);
        assert_eq!(range.end, 99);
        assert_eq!(range.total, Some(1000));
        assert!(parse_content_range("bytes 100-99/1000").is_err());
        assert!(parse_content_range("bytes 0-1000/1000").is_err());
        assert!(parse_content_range("bytes 0-99").is_err());
    }

    #[test]
    fn cache_budget_has_a_minimum_of_one_page() {
        assert_eq!(cache_budget_pages(0), 1);
        assert_eq!(cache_budget_pages(PAGE_BYTES - 1), 1);
        assert_eq!(cache_budget_pages(PAGE_BYTES * 2), 2);
        assert_eq!(cache_budget_pages(DEFAULT_CACHE_BUDGET_PAGES as u64 * PAGE_BYTES), 128);
    }
}
