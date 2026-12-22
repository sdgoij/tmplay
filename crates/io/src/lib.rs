//! Transport-independent media locations and byte-stream sources.
//!
//! The local source is the parity path for ADR 018 M1. HTTP/HTTPS sources
//! implement the paged transport cache from ADR 018 M2.

mod hls;
mod http;
mod location;
pub mod playlist;
mod source;

pub use hls::{
    ByteRange, HlsSource, MediaPlaylist, Playlist, SegmentSpec, Variant, is_hls_mime, is_manifest, parse,
    select_variant,
};
pub use http::{HttpOptions, HttpSource};
pub use location::Location;
pub use source::{FileSource, IoError, IoStats, IoStatsHandle, MediaSource, open, open_with_cache_bytes, read_bytes};
