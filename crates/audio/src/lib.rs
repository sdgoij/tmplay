//! Audio device output, the playhead clock, and the spectrum analysis.
//!
//! The crate owns the device boundary, the lock-free ring and the one audio
//! analysis the visualisations draw. It sees no workspace crate: the decoder
//! hands it interleaved f32 stereo samples and reads the playhead; it never
//! learns what a frame or a terminal is. The player chooses between this clock
//! and the monotonic one (ADR 004).

mod error;
mod output;
mod playhead;
mod spectrum;

pub use error::AudioError;
pub use output::{CHANNELS, Output, SAMPLE_RATE, devices};
pub use playhead::Playhead;
pub use spectrum::{Analyzer, BANDS, WAVE_SAMPLES};
