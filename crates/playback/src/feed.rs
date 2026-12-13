//! The audio ring top-up, the analyser and the first-chunk clock base.
//!
//! One [`Feed`] exists per open item. It pulls decoded chunks from a [`Media`],
//! pushes them into a [`Sink`], feeds the same samples to the visualisation's
//! analyser, and sets the audio clock base from the first chunk after a seek or
//! a start. Without a sink it either drains the audio queue (a video-only
//! playback) or paces the analyser against the clock (an audio-only file with
//! no device).

use std::time::Duration;

use audio::Analyzer;
use media::{AudioChunk, Media, Poll};

use crate::master::Master;
use crate::sink::Sink;

/// Push audio until this much is queued ahead of the device.
const AUDIO_HIGH: Duration = Duration::from_millis(150);

/// The audio ring, its analyser, and what has been decoded but not yet queued.
pub struct Feed {
    sink: Option<Box<dyn Sink>>,
    /// The visualisation's input. An audio-only file needs it even with no
    /// device, so it is independent of `sink`.
    analyzer: Option<Analyzer>,
    pending: Option<AudioChunk>,
    /// Samples of `pending` already accepted by the ring.
    offset: usize,
    /// The next chunk's timestamp becomes the clock base.
    awaiting_base: bool,
}

impl Feed {
    pub fn new(sink: Option<Box<dyn Sink>>, muted: bool, analyze: bool) -> Self {
        if let Some(sink) = &sink {
            sink.set_muted(muted);
            // A device the queue reuses still holds the previous item's tail.
            // A new item must start clean: the tail would otherwise block the
            // first chunk, so the clock would not rebase and the new item's
            // first video frames would look late and be dropped.
            let _ = sink.discard();
        }
        Self {
            awaiting_base: sink.is_some(),
            analyzer: analyze.then(Analyzer::new),
            sink,
            pending: None,
            offset: 0,
        }
    }

    pub fn enabled(&self) -> bool {
        self.sink.is_some()
    }

    /// The device, when one is open, for control that does not touch the queue:
    /// play, pause, mute and gain. The feed keeps ownership of the ring, so the
    /// shared reference cannot `push`.
    pub fn sink(&self) -> Option<&dyn Sink> {
        self.sink.as_deref()
    }

    pub fn take_failure(&self) -> Option<String> {
        self.sink.as_ref().and_then(|sink| sink.take_failure())
    }

    /// How much audio the device still has queued.
    pub fn buffered(&self) -> Duration {
        self.sink.as_ref().map_or(Duration::ZERO, |sink| sink.buffered())
    }

    /// Whether an audio-only playback has consumed every chunk it decoded.
    /// A device-backed playback also has to empty the ring.
    pub fn drained(&self) -> bool {
        self.pending.is_none() && self.buffered().is_zero()
    }

    /// The analyser's latest levels and wave, or empty when there is no
    /// visualisation.
    pub fn analysis(&self) -> (&[u8], [i8; audio::WAVE_SAMPLES]) {
        match &self.analyzer {
            Some(analyzer) => (analyzer.bands().as_slice(), analyzer.wave()),
            None => (&[], [0; audio::WAVE_SAMPLES]),
        }
    }

    /// Drops queued audio; a seek must not play the old position.
    pub fn discard(&mut self) {
        if let Some(sink) = &self.sink {
            let _ = sink.discard();
        }
        if let Some(analyzer) = &mut self.analyzer {
            analyzer.reset();
        }
        self.pending = None;
        self.offset = 0;
    }

    /// Prepares the feed for a seek: drops the queued audio and waits for the
    /// next chunk to rebase the clock. A seek must never play audio from before
    /// the new position, and the first chunk after one defines the new base.
    pub fn begin_seek(&mut self) {
        self.discard();
        self.awaiting_base = self.sink.is_some();
    }

    /// Drops the failed device, the pending chunk and its offset, keeping the
    /// analyser so an audio-only file can still draw its visualisation. The
    /// loop has already switched the master clock to wall time.
    pub fn lose_device(&mut self) {
        self.sink = None;
        self.pending = None;
        self.offset = 0;
    }

    /// Tops the ring up to [`AUDIO_HIGH`], pushing audio before video.
    pub fn feed(&mut self, media: &Media, master: &mut Master, wall: Duration) -> Result<(), media::MediaError> {
        let Self {
            sink,
            analyzer,
            pending,
            offset,
            awaiting_base,
        } = self;

        let Some(sink) = sink.as_mut() else {
            // The thread only decodes audio while a device exists, but a device
            // lost mid-playback leaves chunks in the queue: discard them so the
            // video queue is not starved. An audio-only playback instead feeds
            // them to the analyser, paced against the clock: without a device
            // there is nothing else to throttle the decode thread, and the
            // visualisation would jump to the end of the file.
            if analyzer.is_none() {
                while let Poll::Ready(_) = media.audio(Duration::ZERO) {}
                return Ok(());
            }
            let horizon = analysis_horizon(master.now(wall));
            loop {
                if pending.is_none() {
                    match media.audio(Duration::ZERO) {
                        Poll::Ready(chunk) => *pending = Some(chunk),
                        Poll::Failed(error) => return Err(error),
                        Poll::Empty => return Ok(()),
                    }
                }
                if pending
                    .as_ref()
                    .is_some_and(|chunk| !analysable(chunk.pts_nanos, horizon))
                {
                    return Ok(());
                }
                if let Some(chunk) = pending.take()
                    && let Some(analyzer) = analyzer.as_mut()
                {
                    analyzer.push(&chunk.samples);
                }
            }
        };

        loop {
            if let Some(chunk) = pending.take() {
                let accepted = sink.push(&chunk.samples[*offset..]);
                if let Some(analyzer) = analyzer.as_mut() {
                    analyzer.push(&chunk.samples[*offset..*offset + accepted]);
                }
                *offset = offset.saturating_add(accepted);
                if *offset < chunk.samples.len() {
                    // The ring is full; the rest is retried next iteration.
                    *pending = Some(chunk);
                    return Ok(());
                }
                *offset = 0;
            }

            if sink.buffered() >= AUDIO_HIGH {
                return Ok(());
            }
            match media.audio(Duration::ZERO) {
                Poll::Ready(chunk) => {
                    if *awaiting_base {
                        master.set(Duration::from_nanos(chunk.pts_nanos), wall);
                        *awaiting_base = false;
                    }
                    *pending = Some(chunk);
                }
                Poll::Failed(error) => return Err(error),
                Poll::Empty => return Ok(()),
            }
        }
    }

    /// Returns the device to the queue so the next item reuses it.
    pub fn into_sink(self) -> Option<Box<dyn Sink>> {
        self.sink
    }
}

/// The latest stream time the analyser may run ahead of the clock. Without a
/// device nothing else throttles the decode thread, so this is what keeps an
/// audio-only visualisation at wall speed.
fn analysis_horizon(now: Duration) -> u64 {
    u64::try_from(now.saturating_add(AUDIO_HIGH).as_nanos()).unwrap_or(u64::MAX)
}

fn analysable(pts_nanos: u64, horizon: u64) -> bool {
    pts_nanos <= horizon
}

#[cfg(test)]
// A test may `expect` with a message; production code may not.
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    use frame::Size;

    use crate::master::Master;
    use crate::testing::FakeSink;

    const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../media/fixtures/av/av.mp4");

    fn open() -> Media {
        let mut media = Media::open(FIXTURE).expect("the fixture opens");
        media.start(Size::new(80, 45), true).expect("the decode thread starts");
        media
    }

    /// Feeds audio while keeping the decoder's video queue moving, until `done`
    /// or the decoder ends. Audio is sent before video, so a few frames of
    /// headroom is enough for the audio queue to fill.
    fn pump(feed: &mut Feed, media: &Media, master: &mut Master, done: impl Fn(&Feed) -> bool) {
        let wall = Duration::ZERO;
        for _ in 0..2000 {
            feed.feed(media, master, wall).expect("the fixture feeds");
            if done(feed) {
                return;
            }
            while let Poll::Ready(_) = media.video(Duration::ZERO) {}
            if media.finished() {
                return;
            }
            let _ = media.video(Duration::from_millis(2));
        }
        panic!("the decoder did not produce the audio the test needs");
    }

    #[test]
    fn the_first_chunk_sets_the_audio_clock_base() {
        let (_, consumed, sink) = FakeSink::new();
        let mut master = Master::Audio(sink.playhead());
        let mut feed = Feed::new(Some(Box::new(sink)), false, false);
        let mut media = open();

        // A seek past zero makes the first chunk's PTS distinguishable from the
        // initial base; the feed rebases the playhead from it.
        media.seek(Duration::from_millis(500));
        pump(&mut feed, &media, &mut master, |feed| feed.buffered() > Duration::ZERO);

        let base = master.now(Duration::ZERO);
        assert!(
            base >= Duration::from_millis(500),
            "the seek PTS became the base: {base:?}"
        );
        assert!(
            base < Duration::from_millis(700),
            "the fixture's first PTS is early: {base:?}"
        );

        consumed.store(48_000, Ordering::Relaxed);
        assert_eq!(master.now(Duration::ZERO), base + Duration::from_secs(1));
    }

    #[test]
    fn the_ring_is_filled_to_the_high_water_mark_and_no_further() {
        let (state, _, sink) = FakeSink::new();
        let mut master = Master::wall(Duration::ZERO);
        let mut feed = Feed::new(Some(Box::new(sink)), false, false);
        let media = open();

        pump(&mut feed, &media, &mut master, |feed| feed.buffered() >= AUDIO_HIGH);
        assert!(feed.buffered() >= AUDIO_HIGH);

        let pushed = state.lock().expect("the fake state").pushed;
        feed.feed(&media, &mut master, Duration::ZERO).expect("a second top-up");
        assert_eq!(state.lock().expect("the fake state").pushed, pushed);
    }

    #[test]
    fn discard_clears_what_is_queued() {
        let (state, _, sink) = FakeSink::new();
        let mut master = Master::wall(Duration::ZERO);
        let mut feed = Feed::new(Some(Box::new(sink)), false, false);
        let media = open();

        pump(&mut feed, &media, &mut master, |feed| feed.buffered() > Duration::ZERO);
        assert!(feed.buffered() > Duration::ZERO);

        feed.discard();

        assert_eq!(feed.buffered(), Duration::ZERO);
        let state = state.lock().expect("the fake state");
        assert!(state.discarded > 0, "the ring was cleared");
        assert!(state.queued.is_empty());
    }

    #[test]
    fn a_sink_failure_is_reported_once() {
        let feed = Feed::new(Some(Box::new(FakeSink::failing("the device stopped"))), false, false);
        assert_eq!(feed.take_failure().as_deref(), Some("the device stopped"));
        assert_eq!(feed.take_failure(), None);
    }

    #[test]
    fn a_seek_waits_for_a_new_clock_base() {
        let (_, _, sink) = FakeSink::new();
        let mut feed = Feed::new(Some(Box::new(sink)), false, false);
        feed.awaiting_base = false;
        feed.begin_seek();
        assert!(feed.awaiting_base, "a device waits for the next chunk's PTS");

        let mut feed = Feed::new(None, false, false);
        feed.awaiting_base = true;
        feed.begin_seek();
        assert!(!feed.awaiting_base, "without a device there is no base to set");
    }

    #[test]
    fn losing_the_device_keeps_the_analyser() {
        let (_, _, sink) = FakeSink::new();
        let mut feed = Feed::new(Some(Box::new(sink)), false, true);

        feed.lose_device();

        assert!(!feed.enabled());
        assert!(feed.drained());
        // The analyser is the audio-only path's picture; it still answers, and
        // its band count proves it was kept rather than dropped.
        let (bands, _) = feed.analysis();
        assert_eq!(bands.len(), audio::BANDS);
    }

    #[test]
    fn the_analyser_sees_the_pushed_samples() {
        let (_, _, sink) = FakeSink::new();
        let mut master = Master::wall(Duration::ZERO);
        let mut feed = Feed::new(Some(Box::new(sink)), false, true);
        let media = open();

        pump(&mut feed, &media, &mut master, |feed| feed.buffered() > Duration::ZERO);

        let (bands, _) = feed.analysis();
        assert!(bands.iter().any(|&band| band > 0), "the sine reached the analyser");
    }

    #[test]
    fn the_analyser_does_not_run_far_ahead_of_the_clock() {
        let horizon = analysis_horizon(Duration::ZERO);
        assert!(analysable(0, horizon));
        assert!(analysable(100_000_000, horizon));
        assert!(!analysable(200_000_000, horizon));

        let later = analysis_horizon(Duration::from_millis(500));
        assert!(analysable(600_000_000, later));
        assert!(!analysable(700_000_000, later));
    }
}
