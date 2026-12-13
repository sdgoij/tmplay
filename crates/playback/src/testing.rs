//! Fakes shared by the playback tests.
//!
//! A device is the one part of the pipeline CI cannot open, so the feed, the
//! clock switch and the degrade path are exercised through a fake ring whose
//! sample counter the test advances by hand.

// A test may `expect` with a message; production code may not.
#![allow(clippy::expect_used)]

use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use audio::Playhead;

use crate::sink::Sink;

#[derive(Default)]
pub(crate) struct FakeState {
    pub(crate) queued: Vec<f32>,
    pub(crate) pushed: usize,
    pub(crate) discarded: usize,
    pub(crate) failure: Option<String>,
    pub(crate) volume: u32,
    pub(crate) muted: bool,
    pub(crate) playing: bool,
}

pub(crate) struct FakeSink {
    state: Arc<Mutex<FakeState>>,
    playhead: Playhead,
}

impl FakeSink {
    pub(crate) fn new() -> (Arc<Mutex<FakeState>>, Arc<AtomicU64>, Self) {
        let state = Arc::new(Mutex::new(FakeState {
            volume: 100,
            ..FakeState::default()
        }));
        let consumed = Arc::new(AtomicU64::new(0));
        let sink = Self {
            state: Arc::clone(&state),
            playhead: Playhead::new(Arc::clone(&consumed), 48_000),
        };
        (state, consumed, sink)
    }

    pub(crate) fn failing(failure: &str) -> Self {
        let (_, _, sink) = Self::new();
        sink.state.lock().expect("the fake state").failure = Some(failure.to_owned());
        sink
    }
}

impl Sink for FakeSink {
    fn push(&mut self, samples: &[f32]) -> usize {
        let mut state = self.state.lock().expect("the fake state");
        state.queued.extend_from_slice(samples);
        state.pushed = state.pushed.saturating_add(samples.len());
        samples.len()
    }

    fn buffered(&self) -> Duration {
        let state = self.state.lock().expect("the fake state");
        let frames = u64::try_from(state.queued.len() / usize::from(audio::CHANNELS)).unwrap_or(u64::MAX);
        Duration::from_nanos(frames.saturating_mul(1_000_000_000) / u64::from(audio::SAMPLE_RATE))
    }

    fn discard(&self) -> usize {
        let mut state = self.state.lock().expect("the fake state");
        let dropped = state.queued.len();
        state.queued.clear();
        state.discarded = state.discarded.saturating_add(dropped);
        dropped
    }

    fn play(&self) -> Result<(), audio::AudioError> {
        self.state.lock().expect("the fake state").playing = true;
        Ok(())
    }

    fn pause(&self) -> Result<(), audio::AudioError> {
        self.state.lock().expect("the fake state").playing = false;
        Ok(())
    }

    fn set_volume(&self, percent: u32) {
        self.state.lock().expect("the fake state").volume = percent.min(100);
    }

    fn set_muted(&self, muted: bool) {
        self.state.lock().expect("the fake state").muted = muted;
    }

    fn volume(&self) -> u32 {
        self.state.lock().expect("the fake state").volume
    }

    fn playhead(&self) -> Playhead {
        self.playhead.clone()
    }

    fn take_failure(&self) -> Option<String> {
        self.state.lock().expect("the fake state").failure.take()
    }
}
