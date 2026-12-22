//! The types both backends produce and the player consumes.

use frame::Frame;

/// A transport source owned by one demuxer or metadata helper.
pub(crate) type IoSource = Box<dyn io::MediaSource>;

/// The rate the device plays. The decoder resamples; the device never converts.
pub const SAMPLE_RATE: u32 = 48_000;
/// Interleaved stereo is the one channel count the device sees.
pub const CHANNELS: usize = 2;

/// One decoded frame with its presentation time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoFrame {
    /// Nanoseconds in the stream's own timeline, not rebased by the player.
    pub pts_nanos: u64,
    /// Pixels in the requested format at the size passed to `set_target`.
    pub image: Frame,
}

/// One block of interleaved stereo samples and where they start.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioChunk {
    /// Nanoseconds in the stream's own timeline, not rebased by the player.
    pub pts_nanos: u64,
    /// Interleaved left/right samples at [`SAMPLE_RATE`].
    pub samples: Vec<f32>,
}
