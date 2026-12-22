# ADR 018 — A unified transport layer and paged stream cache

- Status: Proposed (M1–M4 landed; M5 deferred)
- Date: 2026-12-21
- Related: ADR 001 (workspace layering), ADR 003 (in-process FFmpeg), ADR 004
  (audio master clock), ADR 014 (pure-Rust media backend)

## Context

`tmplay` opens media from local paths only. `media::Media::open` takes a
`Path`, the FFmpeg backend calls `ffmpeg::format::input(path)`, and the pure
backend opens `std::fs::File` directly and reopens the path for its metadata,
Matroska cue and cover helpers. The pinned FFmpeg prefix is configured
`--disable-network` (and `--disable-autodetect`), so libavformat has no
networking protocols at all. Playlist parsers live in
`crates/playback/src/queue/format.rs`; they resolve `file://` URIs and reject
network schemes. A local `.m3u8` carrying `#EXT-X-` tags is passed through as
one path; remote playlist entries and URLs are skipped.

Remote playback creates two architectural problems:

1. **Backend divergence.** Enabling libavformat networking would require
   libcurl and a TLS stack in the static FFmpeg prefix, would not help the
   `--no-default-features --features pure-rust` build, and would leave two
   different transport implementations. The pure build would also gain a C
   networking dependency that ADR 014 was created to avoid.
2. **Seek latency and clock jitter.** Containers store seek tables at the tail
   (MP4 `moov` after `mdat`, Matroska `Cues`) and issue scattered reads while
   opening and scrubbing. Unbuffered HTTP reads stall the single demux/decode
   thread, which can starve the audio ring and work against the audio master
   clock (ADR 004).

Three constraints shape the design:

- `playback::queue::format` owns the playlist parsers, not `tmplay`; the queue
  items are `PathBuf`s, so supporting remote playlist entries changes the
  queue's item type too.
- `ffmpeg-next` 9.1 already exposes a safe `StreamIo`/`input_from_stream`
  wrapper that owns the `AVIOContext` and the stream. A custom backend wrapper
  does not need `unsafe` or direct `ffi` calls.
- A "pure-Rust" TLS stack is not available with `rustls`'s standard providers:
  `ring` (or `aws-lc-rs`) compiles C/assembly crypto code. The claim is
  "no OpenSSL, no libcurl, no FFmpeg C build", not "no C compiler on any
  target".

## Decision

### A new leaf crate, `crates/io`

Add `crates/io` below `crates/media`. It sees no workspace crate; it owns
byte-stream acquisition, URI resolution, playlist parsing, read-ahead caching
and transport telemetry. `crates/media` and `crates/playback` depend on it.
Playlist parsing moves from `crates/playback/src/queue/format.rs` to
`io::playlist`; `playback` keeps directory walking, queue order, shuffle,
sanitising and the queue policy.

The ring becomes:

```text
frame   kitty   sixel   terminal -> frame, kitty
audio   io                    (no workspace edges)
media   -> frame, io
player  -> frame, kitty, sixel, terminal
playback -> frame, player, media, audio, io
gpui-player -> frame, media, playback, player, tmplay-icon
tmplay  -> frame, kitty, audio, media, player, playback, gpui-player, terminal
testkit -> dev-only fakes
```

`io` also owns a `Location` value (local path, `file://`, `http://`,
`https://`; future schemes add variants) and the resolution of playlist
entries against the playlist's own location. Windows drive letters remain
paths, not schemes, as the current tests require. Queue entries become
`Location`s rather than `PathBuf`s; display labels are sanitised by the
existing `player::status::sanitise` at the surface, so `io` keeps no `player`
edge.

### Dependencies and the TLS trade

`io` depends on `std`, `url` (MIT/Apache-2.0), `ureq` 3 (MIT/Apache-2.0) and
`rustls` 0.23 (Apache-2.0/ISC/MIT).

- Build `ureq` with `default-features = false` and `rustls-no-provider`. Its
  default `rustls` feature selects `aws-lc-rs` (a large C/CMake build) and gzip
  (which is wrong for a Range source: transparent decompression breaks
  `Content-Length` and byte offsets). Use `Accept-Encoding: identity` and
  configure a custom `rustls::ClientConfig` with the `ring` provider.
- `ring` is ISC-licensed and carries small C/assembly crypto cores. The pure
  media build therefore still has no FFmpeg or media C build, but may require a
  C compiler/assembler for TLS. ADR 014's "no C toolchain" wording must be
  amended to say "no FFmpeg/media toolchain" when this lands; if a fully
  toolchain-free build is ever required, networking gets a non-default feature
  and the pure build runs without `http`/`https`.
- Trust roots come from `webpki-roots` (CDLA-Permissive-2.0). That licence is
  permissive but not currently in `deny.toml`; the dependency commit adds it to
  the allow list with this reason. `rustls-platform-verifier` (OS trust store)
  is a later option for corporate CAs, not the first cut.
- No `bytes` dependency initially: pages own `Vec<u8>`; add `bytes` only if
  zero-copy page slices prove necessary.

### The `MediaSource` contract

```rust
pub trait MediaSource: Read + Seek + Send + Sync {
    /// Total byte length when known; `None` for a live or chunked stream.
    fn byte_len(&self) -> Option<u64>;

    /// Whether random seeking is supported.
    fn is_seekable(&self) -> bool;

    /// MIME type or extension hint for container probing.
    fn content_hint(&self) -> Option<&str> {
        None
    }

    /// A snapshot for the stats-for-nerds overlay.
    fn stats(&self) -> IoStats;

    /// A fresh read cursor over the same resource, sharing any cache;
    /// `None` when a second handle is not possible.
    fn reopen(&self) -> Option<Box<dyn MediaSource>>;
}
```

`Send + Sync` matches Symphonia's `MediaSource` supertraits, so the pure
backend's adapter is a thin newtype rather than a mutex wrapper. `reopen` is
needed because the pure backend's metadata, cue and cover helpers currently
open the path again (and `pure::mkv` opens a virtual cluster stream); a remote
source must let those handles share one page cache rather than create
independent requests. `io::open(&Location)` is the entry point and returns
`Result<Box<dyn MediaSource>, IoError>`.

`IoStats` is a cheap snapshot (atomics or a short try-lock, never blocking the
read path) carrying at least: `rebuffering`, bytes read, cache hits/misses,
cached pages versus the budget, and bytes in flight.

### Sources and the paged cache

- **`FileSource`**: `std::fs::File`; length from metadata; always seekable;
  `reopen` opens the path again. This is the M1 parity path.
- **`HttpSource`**: for seekable HTTP/HTTPS resources (a `206` range answer
  with a valid `Content-Range` and `Content-Length`), the byte space is split
  into fixed 256 KiB pages (`page = offset >> 18`, `within = offset & (256K -
  1)`), with a default LRU budget of 128 pages (32 MiB), configurable with
  `--cache-bytes` (minimum one page). Page 0 and the final two pages are pinned
  when the length is known. Those pages cover common small indices; a larger
  `moov` or `Cues` still spans more pages and remains subject to LRU — raise
  `--cache-bytes` for a large index rather than claiming the whole atom is
  resident. A dedicated worker thread wakes on a `(Mutex<CacheState>,
  Condvar)`, coalesces adjacent missing pages in a bounded lookahead window
  into one `Range` request (capped request size), and preempts the current
  lookahead when a read marks a page urgent. Each seek bumps a generation so
  an in-flight response for the old cursor is discarded. Reads of cached pages
  take no network traffic. Requests have bounded connect/read timeouts, and
  redirects and `Content-Range` are validated before bytes enter the cache.
  `reopen` shares the cache, worker and generation state.
- **Sequential fallback**: if the server omits `Accept-Ranges`/`Content-Length`
  or answers `200` instead of `206`, `HttpSource` becomes a bounded
  sequential ring buffer: `is_seekable()` is false, `byte_len()` is `None`
  when unknown, and `Seek` returns `io::ErrorKind::Unsupported`. FFmpeg gets
  `StreamIo::from_read` in this case instead of the seek variant. Sequential
  responses disable ureq's total-body/global budgets, while response-header
  and per-read timeouts remain bounded; range fetches retain their total/body
  budgets for bounded page requests.
- **`HlsSource`**: detects a manifest by `#EXT-X-` tags or
  `application/vnd.apple.mpegurl`, parses master/media playlists, selects the
  highest-bandwidth compatible variant and exposes the segment stream as one
  `MediaSource`. VOD fMP4/CMAF segments work in both backends; MPEG-TS
  segments are FFmpeg-backend only because Symphonia has no MPEG-TS demuxer.
  Master/media playlist details, `EXT-X-MAP`, `EXT-X-BYTERANGE`, live reload
  and encryption are phased; see M4. This is a manifest/segment reader, not
  libavformat's HLS demuxer doing network I/O.

### Backend integration

- **FFmpeg**: wrap the `MediaSource` in
  `ffmpeg::format::StreamIo::from_read_seek_with_capacity(source, 64 * 1024)`
  and open it with `ffmpeg::format::input_from_stream(io, hint, options)`
  (or `from_read` for a non-seekable source). `ffmpeg-next` 9.1 owns the
  `AVIOContext` and the boxed stream and frees both on every drop path, so
  `media` stays free of `unsafe` and direct `ffi` calls. The pinned FFmpeg
  remains `--disable-network`: every byte still comes from our binding. The
  backend's separate cover probe reads the attached picture from the same
  opened input where possible, or uses `reopen`.
- **Pure Rust**: implement `symphonia::core::io::MediaSource` for a wrapper
  around `Box<dyn MediaSource>` and hand it to `MediaSourceStream`. The
  metadata helpers, `pure::mkv`'s cue index and virtual cluster stream, and
  the Matroska colour reader take `MediaSource` handles (usually from
  `reopen`) instead of a path. `open_mkv_at_cluster` reopens the source at the
  virtual offset. The pure backend reads the source once at open and keeps it
  seekable when the source is. `lofty`'s cover reader only accepts a concrete
  `File` path; remote audio files skip the embedded cover for now and fall
  back to the spectrum rather than introducing a temp-file cache.
- **`Media` API**: `Media::open` accepts an `io::Location` (or a source) and
  `MediaError` carries the location/display name instead of assuming
  `PathBuf`. The binary's exit-code mapping is unchanged (open/no stream 5,
  codec 4).

### Rebuffer hold

`IoStats::rebuffering` means an urgent page miss is blocking the demux thread.
When the player sees that state with no pending frame and the decoder queues
drained, it enters a buffering hold:

- The wall clock pauses; with the audio master, the audio ring drains normally
  and the playhead stops advancing when the ring empties because the callback
  counts only delivered frames. The cpal stream is not paused or restarted on
  every stall, so a rebuffer cannot add another XRUN/restart failure mode.
- Late-frame drop accounting is suppressed while held, and the status row/OSD
  names the buffering state.
- On resume the clock is rebased at the held position (the existing wall-clock
  pause/resume and playhead-base rules, ADR 004), and playing continues with no
  accumulated A/V drift.

This will amend ADR 004's clock rules when it lands and is tested with a
simulated stall in M3, not a wall-clock sleep.

### Telemetry

The stats-for-nerds overlay (`i`) gains rows from `IoStats` when the source is
not a plain local file: cache bytes/pages, hits and misses, bytes read, and a
`buffering` marker while `rebuffering` is true. The snapshot crosses threads as
an immutable value; no transport lock is held while drawing.

### SMB is not part of this decision

`smb://` shares need authentication (NTLMv2/Kerberos), signing/encryption,
share/directory listing and a large protocol surface. Writing an SMB2/3 client
inside `io` is not a milestone of this ADR. A separate ADR must evaluate a
pure-Rust SMB crate (or another concrete approach) against the security and
licence rules before any `smb://` work starts.

## Consequences

Positive:

- Both media backends consume one byte-stream contract and one transport
  implementation; the FFmpeg backend never opens a socket itself and the pure
  backend gains the same HTTP/range/HLS path.
- Local playback stays on `FileSource`, so existing fixtures and the inner loop
  do not depend on the network.
- The paged cache absorbs tail-index probes and scrubbing without blocking on
  every HTTP round trip, and `IoStats` makes the transport visible.
- Tests can run against an in-process loopback HTTP server on `127.0.0.1` port
  `0`: deterministic range faults, stalls, redirects and non-seekable responses
  with no external network, no sleeps and no shared state. The "no network"
  test rule is preserved in spirit: loopback only, each test owns its server.

Negative and risks:

- `rustls` + `ring` is not a zero-C build. The pure archive's toolchain story
  must be checked on all four release targets; if `ring`'s build is a problem,
  networking becomes an opt-out feature and CI tests both forms.
- `webpki-roots` adds CDLA-Permissive-2.0 to `deny.toml`. A system trust store
  (`rustls-platform-verifier`) is deferred, so private corporate CAs are not
  trusted in the first cut.
- The queue/`Location` change touches `playback`, `gpui_player` and `tmplay`'s
  argument and playlist handling; local path diagnostics must remain readable
  and sanitised.
- The pure backend's path-reopening helpers (`metadata`, `mkv`, cover) are a
  real refactor to `MediaSource` handles, not a wrapper-only change.
- HLS scope is constrained by what the pure demuxer supports: MPEG-TS is
  FFmpeg-only until a pure TS demuxer exists; encrypted/live HLS needs its own
  phase.
- Cache/worker bugs can deadlock or corrupt reads; generation-based
  cancellation, bounded requests, timeouts and a page-granular unit test suite
  are required before backend wiring.
- Rebuffering hold can mask a permanently stalled source if it never times
  out; the hold reports buffering and keeps input/quit responsive, and tests
  cover a server that never answers.

## Alternatives considered

| Alternative | Why not |
|---|---|
| Enable libavformat's HTTP/TLS/HLS protocols | The static FFmpeg is deliberately `--disable-network`; enabling it adds libcurl/TLS C dependencies, leaves the pure backend with a second transport, and makes the encoder/decoder boundary depend on a network stack |
| `reqwest`/`tokio` HTTP client | Brings an async runtime and a much larger dependency tree into a decode thread that is already blocking; ureq is a small blocking client with an explicit TLS feature set |
| `native-tls` / OpenSSL | External C libraries and inconsistent cross-platform behaviour; ADR 014 keeps the pure build free of them |
| Unbuffered ranged GETs with no cache | Every metadata probe and seek becomes an HTTP round trip; tail indices and scrubbing stall the demux thread and shake the audio clock |
| Download the whole file to a temp file first | Defers playback until the transfer completes and doubles disk use; a live/streaming HLS source cannot be downloaded as one file |
| Put playlist parsing in `tmplay` or keep it in `playback` | URI and playlist resolution belong with the transport; keeping duplicate scheme/path rules in two crates is the error ADR 001 exists to prevent |
| Write SMB2/3 from scratch in `io` | Too large and security-sensitive for this change; a separate dependency/ADR decision is needed |
| A global shared cache keyed by URL in `io` | Hidden shared state across players/tests; the cache is owned by a source/opener and shared only through `reopen` |

## Phases and exit criteria

- **M1 — `crates/io` foundation and local parity.** Create the crate, `Location`,
  `MediaSource`, `IoStats`, `FileSource`, move playlist parsing and URI
  resolution from `playback::queue::format` to `io::playlist`, change queue
  items to `Location`, add the FFmpeg `StreamIo` and Symphonia adapters, and
  convert the pure backend's metadata/mkv/cover helpers to `MediaSource`
  handles. Update `deny.toml` for `webpki-roots` and record the dependency
  rationale. Exit: `just gate` and `just gate-rust` pass; existing media
  fixtures produce identical decoded output; playlist/URI tests (including
  Windows drive letters and `file://`) move to `io` and pass; no new `unsafe`,
  no `ffmpeg::ffi` call, and FFmpeg still has `--disable-network`.
- **M2 — `HttpSource` paged cache.** Implement the 256 KiB LRU cache, pinned
  page 0/tail, request coalescing, urgent-miss preemption, generation cancel,
  timeouts, sequential fallback and `reopen`; add the loopback HTTP server to
  `crates/testkit` (ephemeral `127.0.0.1` port, no external network). Exit:
  both backends play and seek a moov-at-tail MP4 and a Matroska file over
  loopback HTTP; the fixture's initial open uses a bounded number of range
  requests (target: at most three including the tail probe); sequential reads
  do not thrash the cache; a seek inside cached pages issues zero requests;
  cache memory stays within the budget; a `200`/no-range server plays
  sequentially and `Seek` returns `Unsupported`.
- **M3 — rebuffer hold and telemetry.** Wire `IoStats` through `media` into
  `playback`/`tmplay`/`gpui-player`; implement the hold described above and the
  stats rows. Exit: a deterministic loopback stall pauses the clock and names
  buffering, counts no late-frame drops while held, and resumes with no drift
  (fake-clock or barrier-driven tests, no sleeps); `i` shows cache and
  buffering data; `just gate` passes.
- **M4 — HLS (staged).** Add manifest parsing/variant selection and a
  sequential segment `MediaSource`. First exit: VOD fMP4/CMAF HLS fixtures play
  and seek in both backends over loopback HTTP; MPEG-TS segments play in the
  FFmpeg backend and produce a clear unsupported/codec error in the pure
  backend; `EXT-X-MAP` and byte-range segments are covered. Later exit (can be
  a follow-up): live playlist reload, discontinuities and encrypted segments;
  each gets its own fixture and an explicit decision about unsupported forms.
- **M5 — `smb://` (deferred, not this ADR).** Evaluate an existing pure-Rust
  SMB2/3 crate or another approach in a separate ADR; acceptance is share
  browsing and playback with the same `MediaSource` contract, not a
  hand-written protocol.
