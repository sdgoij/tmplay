//! The device a playback pushes audio into.
//!
//! A [`Feed`](crate::Feed) tops a ring up and reads a playhead, but it does not
//! know whether the ring is a cpal stream or a fake. This port is that seam:
//! `audio::Output` is the production implementation, and a test supplies one
//! whose sample counter advances on demand.

use std::time::Duration;

/// The audio device a [`Feed`](crate::Feed) writes to.
///
/// There is deliberately no [`Send`] bound. A cpal stream is bound to the
/// thread that opened it, and both surfaces drive the sink from that same
/// thread — the terminal from its playback loop, a window from its render
/// thread — so a `Send` promise would be one neither a real device nor the
/// fakes behind a different surface can keep.
pub trait Sink {
    /// Queues interleaved stereo samples; returns how many were accepted.
    ///
    /// A short push means the ring is full; the caller keeps the remainder and
    /// retries after the device has consumed some.
    fn push(&mut self, samples: &[f32]) -> usize;

    /// The audio queued ahead of the device.
    fn buffered(&self) -> Duration;

    /// Drops every queued sample; returns how many were discarded.
    fn discard(&self) -> usize;

    fn play(&self) -> Result<(), audio::AudioError>;
    fn pause(&self) -> Result<(), audio::AudioError>;

    /// Sets the device gain as a percentage, clamped to `0..=100`.
    fn set_volume(&self, percent: u32);
    fn set_muted(&self, muted: bool);
    fn volume(&self) -> u32;

    /// The device clock: the media position of the next frame it will play.
    fn playhead(&self) -> audio::Playhead;

    /// A device error reported from the callback, if one has happened.
    fn take_failure(&self) -> Option<String>;
}

/// Opens the default output device as the playback's sink.
///
/// A front end asks this crate for a device rather than calling `audio`
/// itself: the [`Sink`] port stays the one place a surface learns what a sink
/// is, so the window and the terminal open the same device through the same
/// seam and neither names cpal.
pub fn open_sink() -> Result<Box<dyn Sink>, audio::AudioError> {
    audio::Output::open().map(|output| Box::new(output) as Box<dyn Sink>)
}

impl Sink for audio::Output {
    fn push(&mut self, samples: &[f32]) -> usize {
        audio::Output::push(self, samples)
    }

    fn buffered(&self) -> Duration {
        audio::Output::buffered(self)
    }

    fn discard(&self) -> usize {
        audio::Output::discard(self)
    }

    fn play(&self) -> Result<(), audio::AudioError> {
        audio::Output::play(self)
    }

    fn pause(&self) -> Result<(), audio::AudioError> {
        audio::Output::pause(self)
    }

    fn set_volume(&self, percent: u32) {
        audio::Output::set_volume(self, percent);
    }

    fn set_muted(&self, muted: bool) {
        audio::Output::set_muted(self, muted);
    }

    fn volume(&self) -> u32 {
        audio::Output::volume(self)
    }

    fn playhead(&self) -> audio::Playhead {
        audio::Output::playhead(self)
    }

    fn take_failure(&self) -> Option<String> {
        audio::Output::take_failure(self)
    }
}
