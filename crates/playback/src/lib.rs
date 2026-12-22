//! The playback core both of tmplay's surfaces share.
//!
//! A terminal and a window present the same player differently, but the rules
//! behind a key are the same on either: what "seek" means, how far a step
//! moves, how a volume change clamps. This crate owns that vocabulary so each
//! front end keeps only its own key map and its own drawing.
//!
//! It also owns the clock switch, the audio feed and the device port they write
//! to. The wall time is an argument, never an `Instant` hidden in the shared
//! types, so a surface supplies `Instant::elapsed` and a test supplies numbers.

pub mod action;
pub mod awake;
pub mod core;
pub mod device;
pub mod feed;
pub mod master;
pub mod queue;
pub mod sink;
pub mod streams;

#[cfg(test)]
pub(crate) mod testing;

pub use action::{Action, LONG_SEEK_STEP, SEEK_STEP, SHORT_SEEK_STEP, VOLUME_STEP, clamp_position, stepped_volume};
pub use awake::Awake;
pub use core::Core;
pub use device::Device;
pub use feed::Feed;
pub use io::Location;
pub use master::Master;
pub use queue::{Departure, Error, Options, Queue, advance, item_label, queue, shuffle, starts_new_cycle};
pub use sink::{Sink, open_sink};

/// Maps live transport telemetry to the plain value owned by the shared report.
pub fn transport_report(stats: io::IoStats) -> player::report::Transport {
    player::report::Transport {
        cache_bytes: stats.cache_bytes,
        cached_pages: stats.cached_pages,
        cache_budget_pages: stats.cache_budget_pages,
        cache_budget_bytes: stats.cache_budget_bytes,
        hits: stats.cache_hits,
        misses: stats.cache_misses,
        bytes_read: stats.bytes_read,
        bytes_in_flight: stats.bytes_in_flight,
        rebuffering: stats.rebuffering,
    }
}
