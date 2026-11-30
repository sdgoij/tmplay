//! Audio device output and the playhead clock.
//!
//! The crate owns the device boundary and the lock-free ring. It sees no
//! workspace crate: the decoder hands it interleaved f32 stereo samples and
//! reads the playhead; it never learns what a frame or a terminal is. The
//! player chooses between this clock and the monotonic one (ADR 004).

mod error;
mod output;
mod playhead;

pub use error::AudioError;
pub use output::{CHANNELS, Output, SAMPLE_RATE, devices};
pub use playhead::Playhead;
