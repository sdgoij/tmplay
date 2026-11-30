//! The audio output's error type.
//!
//! A missing device or an unsupported format is not fatal: the player warns
//! once and schedules against the monotonic clock instead (ADR 004).

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioError {
    /// The host has no default output device.
    NoDevice,
    /// The device cannot provide f32, stereo, 48 kHz output.
    Unsupported { description: String },
    /// The stream could not be built or started.
    Device { message: String },
}

impl fmt::Display for AudioError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoDevice => formatter.write_str("no default audio output device"),
            Self::Unsupported { description } => write!(
                formatter,
                "the audio device has no f32 stereo 48 kHz output ({description})"
            ),
            Self::Device { message } => write!(formatter, "the audio device failed: {message}"),
        }
    }
}

impl std::error::Error for AudioError {}
