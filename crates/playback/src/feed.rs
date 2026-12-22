//! The audio ring top-up, the analyser and the first-chunk clock base.
//!
//! One [`Feed`] exists per open item. It pulls decoded chunks from a [`Media`],
//! pushes them into a [`Sink`], feeds the same samples to the visualisation's
//! analyser, and sets the audio clock base from the first chunk after a seek or
//! a start. Without a sink it either drains the audio queue (a video-only
//! playback) or paces the analyser against the clock (an audio-only file with
//! no device).
//!
//! A video with a device first *prerolls*: the decoded audio is held in memory
//! instead of queued, so the device and the clock stay at the item's start while
//! the first video frame decodes. [`Feed::begin`] then bases the clock on the
//! first held chunk and moves the buffer into the ring, which starts the picture
//! and the sound together (ADR 0012).

use std::time::Duration;

use audio::Analyzer;
use media::{AudioChunk, Media, Poll};

use crate::master::Master;
use crate::sink::Sink;

/// Push audio until this much is queued ahead of the device.
///
/// The margin is deliberately seconds-scale rather than one or two callback
/// buffers: the decoder shares one thread between the audio and video tracks,
/// so a slow video frame briefly stops audio production. A deeper ring absorbs
/// that without letting the playhead stall, which would leave the picture
/// waiting on a clock that cannot advance.
const AUDIO_HIGH: Duration = Duration::from_millis(500);

/// Hold back at most this much decoded audio for the first video frame. A
/// longer hold means the decoder is not reaching video, so playback starts
/// anyway rather than buffering without bound.
const PREROLL_MAX: Duration = Duration::from_secs(2);

/// End the hold after this much wall time even if no frame arrived. It bounds
/// the silence before an item whose video stream is failing to decode.
const PREROLL_DEADLINE: Duration = Duration::from_secs(2);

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
    /// Audio held back until the first video frame is ready (ADR 0012).
    preroll: Option<Preroll>,
    /// This item has a picture to wait for: a seek holds the audio again.
    hold_video: bool,
}

/// Decoded audio held back for the first video frame.
#[derive(Default)]
struct Preroll {
    /// Interleaved stereo samples decoded while playback was held.
    samples: Vec<f32>,
    /// How much of `samples` has reached the ring; only moves once begun.
    offset: usize,
    /// The first held chunk's timestamp, the clock's new base.
    first_pts: Option<u64>,
    /// The wall time of the first `feed` that held audio back.
    started: Option<Duration>,
    /// [`Feed::begin`] has based the clock and started draining the buffer.
    begun: bool,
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
            preroll: None,
            hold_video: false,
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

    /// How much audio the device still has queued, including audio held for a
    /// preroll that has not begun.
    pub fn buffered(&self) -> Duration {
        let ring = self.sink.as_ref().map_or(Duration::ZERO, |sink| sink.buffered());
        ring.saturating_add(self.held())
    }

    /// Whether an audio-only playback has consumed every chunk it decoded.
    /// A device-backed playback also has to empty the ring, and a video that is
    /// still waiting for its first frame has not drained.
    pub fn drained(&self) -> bool {
        !self.prerolling() && self.pending.is_none() && self.buffered().is_zero()
    }

    /// Holds decoded audio back until the first video frame is ready, so the
    /// picture and the sound start together (ADR 0012). A no-op without a
    /// device: nothing would consume the held samples. A later seek holds the
    /// audio again, because its first frame is a decode away too.
    pub fn preroll(&mut self) {
        if self.sink.is_none() {
            return;
        }
        self.hold_video = true;
        self.discard();
        self.preroll = Some(Preroll::default());
    }

    /// Whether decoded audio is still held for the first video frame.
    pub fn prerolling(&self) -> bool {
        self.preroll.as_ref().is_some_and(|preroll| !preroll.begun)
    }

    /// Whether the hold must end even if no frame has arrived: the buffer is
    /// full or the first frame took too long.
    pub fn preroll_due(&self, wall: Duration) -> bool {
        match &self.preroll {
            None => false,
            Some(preroll) if preroll.begun => true,
            Some(preroll) => {
                sample_duration(preroll.samples.len()) >= PREROLL_MAX
                    || preroll
                        .started
                        .is_some_and(|start| wall.saturating_sub(start) >= PREROLL_DEADLINE)
            }
        }
    }

    /// Ends the hold: the first held chunk's timestamp becomes the clock base,
    /// the device plays, and as much of the buffer as fits starts the ring.
    pub fn begin(&mut self, master: &mut Master) {
        let Some(preroll) = self.preroll.as_mut() else {
            return;
        };
        if preroll.begun {
            return;
        }
        // Base the clock before the device can consume anything, so the first
        // played samples are counted from the item's start, not before it.
        if let Some(pts) = preroll.first_pts {
            master.set(Duration::from_nanos(pts), Duration::ZERO);
        }
        preroll.begun = true;
        self.awaiting_base = false;
        if let Some(sink) = self.sink.as_ref() {
            let _ = sink.play();
        }
        self.drain_preroll();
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
        self.preroll = None;
    }

    /// Prepares the feed for a seek: drops the queued audio and waits for the
    /// next chunk to rebase the clock. A seek must never play audio from before
    /// the new position, and the first chunk after one defines the new base.
    /// A video item holds the audio again, so its next picture does not start
    /// behind the sound (ADR 0012).
    pub fn begin_seek(&mut self) {
        self.discard();
        if self.hold_video {
            self.preroll();
        }
        self.awaiting_base = self.sink.is_some();
    }

    /// Drops the failed device, the pending chunk and its offset, keeping the
    /// analyser so an audio-only file can still draw its visualisation. The
    /// loop has already switched the master clock to wall time.
    pub fn lose_device(&mut self) {
        self.sink = None;
        self.pending = None;
        self.offset = 0;
        self.preroll = None;
    }

    /// The audio still held for a preroll, as a duration.
    fn held(&self) -> Duration {
        self.preroll.as_ref().map_or(Duration::ZERO, |preroll| {
            sample_duration(preroll.samples.len().saturating_sub(preroll.offset))
        })
    }

    /// Moves held samples into the ring as far as it accepts them, keeping the
    /// rest for the next tick. Once begun, the buffer empties in order, so the
    /// ring receives the audio without a gap.
    fn drain_preroll(&mut self) {
        let Some(preroll) = self.preroll.as_mut() else {
            return;
        };
        if !preroll.begun {
            return;
        }
        let total = preroll.samples.len();
        let mut offset = preroll.offset;
        match self.sink.as_mut() {
            Some(sink) => {
                while offset < total {
                    let accepted = sink.push(&preroll.samples[offset..]);
                    if accepted == 0 {
                        break;
                    }
                    if let Some(analyzer) = self.analyzer.as_mut() {
                        analyzer.push(&preroll.samples[offset..offset.saturating_add(accepted)]);
                    }
                    offset = offset.saturating_add(accepted);
                }
            }
            // The device went away mid-hold: the samples have nowhere to go.
            None => offset = total,
        }
        preroll.offset = offset;
        if offset >= total {
            self.preroll = None;
        }
    }

    /// Buffers decoded audio instead of queueing it. The decoder is fed the
    /// same way, so it still reaches the first video frame; only the device is
    /// held back.
    fn hold(&mut self, media: &Media, wall: Duration) -> Result<(), media::MediaError> {
        let Some(preroll) = self.preroll.as_mut() else {
            return Ok(());
        };
        preroll.started.get_or_insert(wall);
        loop {
            if sample_duration(preroll.samples.len()) >= PREROLL_MAX {
                return Ok(());
            }
            match media.audio(Duration::ZERO) {
                Poll::Ready(chunk) => {
                    preroll.first_pts.get_or_insert(chunk.pts_nanos);
                    preroll.samples.extend_from_slice(&chunk.samples);
                }
                Poll::Failed(error) => return Err(error),
                Poll::Empty => return Ok(()),
            }
        }
    }

    /// Tops the ring up to [`AUDIO_HIGH`], pushing audio before video. While a
    /// preroll holds the item, the audio is buffered instead.
    pub fn feed(&mut self, media: &Media, master: &mut Master, wall: Duration) -> Result<(), media::MediaError> {
        if self.prerolling() {
            return self.hold(media, wall);
        }
        self.drain_preroll();
        if self.preroll.is_some() {
            // The ring is full; the held buffer is retried next tick.
            return Ok(());
        }

        let Self {
            sink,
            analyzer,
            pending,
            offset,
            awaiting_base,
            ..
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

/// The duration of `samples` interleaved stereo samples, in integer arithmetic.
fn sample_duration(samples: usize) -> Duration {
    let frames = u64::try_from(samples / usize::from(audio::CHANNELS)).unwrap_or(u64::MAX);
    let nanos = u128::from(frames) * 1_000_000_000 / u128::from(audio::SAMPLE_RATE);
    Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
}

#[cfg(test)]
// A test may `expect` with a message; production code may not.
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::atomic::Ordering;

    use frame::Size;

    use crate::master::Master;
    use crate::testing::FakeSink;

    const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../media/fixtures/av/av.mp4");

    fn open() -> Media {
        let mut media = Media::open(Path::new(FIXTURE)).expect("the fixture opens");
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

    /// Buffers audio while keeping the decoder's video queue moving, until a
    /// chunk is held. The decoder interleaves the streams, so the video queue
    /// has to be drained for the audio to keep coming.
    fn hold_until_audio(feed: &mut Feed, media: &Media, master: &mut Master) {
        for _ in 0..2000 {
            feed.feed(media, master, Duration::ZERO).expect("the fixture feeds");
            if feed.held() > Duration::ZERO {
                return;
            }
            while let Poll::Ready(_) = media.video(Duration::ZERO) {}
            if media.finished() {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("the decoder did not produce a chunk to hold");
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

        // The pure backend's FFT resampler ramps up from zero, so its first
        // chunk can be below the analyser's floor; stop when a band answers
        // rather than as soon as the ring holds anything.
        pump(&mut feed, &media, &mut master, |feed| {
            feed.analysis().0.iter().any(|&band| band > 0)
        });

        let (bands, _) = feed.analysis();
        assert!(bands.iter().any(|&band| band > 0), "the sine reached the analyser");
    }

    #[test]
    fn the_analyser_does_not_run_far_ahead_of_the_clock() {
        let high = u64::try_from(AUDIO_HIGH.as_nanos()).expect("the high-water mark fits in u64");
        let horizon = analysis_horizon(Duration::ZERO);
        assert!(analysable(0, horizon));
        assert!(analysable(high, horizon));
        assert!(!analysable(high + 1, horizon));

        let offset = Duration::from_millis(500);
        let later = analysis_horizon(offset);
        let limit = u64::try_from((offset + AUDIO_HIGH).as_nanos()).expect("the horizon fits in u64");
        assert!(analysable(limit, later));
        assert!(!analysable(limit + 1, later));
    }

    #[test]
    fn a_preroll_holds_the_ring_empty_until_it_begins() {
        let (state, _, sink) = FakeSink::new();
        let mut master = Master::Audio(sink.playhead());
        let mut feed = Feed::new(Some(Box::new(sink)), false, false);
        let media = open();

        feed.preroll();
        assert!(feed.prerolling());
        assert!(!feed.drained(), "a held item has not drained");

        hold_until_audio(&mut feed, &media, &mut master);
        assert!(feed.prerolling(), "the hold lasts until `begin`");
        assert!(feed.held() > Duration::ZERO, "the decoded audio was held");
        assert_eq!(
            state.lock().expect("the fake state").pushed,
            0,
            "nothing reached the device while the picture was decoding"
        );

        feed.begin(&mut master);

        assert!(!feed.prerolling());
        assert!(feed.held().is_zero(), "the whole buffer moved into the ring");
        assert!(
            state.lock().expect("the fake state").pushed > 0,
            "the held audio followed the first frame"
        );
        assert!(state.lock().expect("the fake state").playing, "the device was started");
    }

    #[test]
    fn begin_bases_the_clock_on_the_first_held_chunk() {
        let (_, _, sink) = FakeSink::new();
        let mut master = Master::Audio(sink.playhead());
        let mut feed = Feed::new(Some(Box::new(sink)), false, false);
        let mut media = open();

        // A seek makes the first chunk's PTS distinguishable from zero.
        media.seek(Duration::from_millis(500));
        feed.preroll();
        hold_until_audio(&mut feed, &media, &mut master);
        let first = feed
            .preroll
            .as_ref()
            .expect("the hold")
            .first_pts
            .expect("a chunk was held");
        assert!(first >= 500_000_000, "the held chunk is after the seek: {first}");

        feed.begin(&mut master);

        assert_eq!(master.now(Duration::ZERO), Duration::from_nanos(first));
    }

    #[test]
    fn a_preroll_ends_at_the_cap_or_the_deadline() {
        let (_, _, sink) = FakeSink::new();
        let mut master = Master::wall(Duration::ZERO);
        let mut feed = Feed::new(Some(Box::new(sink)), false, false);
        let media = open();

        feed.preroll();
        // The deadline runs from the first tick that held audio back.
        feed.feed(&media, &mut master, Duration::from_millis(100))
            .expect("the fixture feeds");
        assert!(!feed.preroll_due(Duration::from_millis(2_099)));
        assert!(feed.preroll_due(Duration::from_millis(2_100)));

        // A full buffer ends the hold even before the deadline.
        let frames = PREROLL_MAX.as_secs() * u64::from(audio::SAMPLE_RATE);
        let needed = usize::try_from(frames).expect("a small cap") * usize::from(audio::CHANNELS);
        feed.preroll.as_mut().expect("the hold").samples = vec![0.0; needed];
        assert!(feed.preroll_due(Duration::ZERO));
    }

    #[test]
    fn a_seek_holds_the_audio_again() {
        let (_, _, sink) = FakeSink::new();
        let mut feed = Feed::new(Some(Box::new(sink)), false, false);
        feed.preroll();
        assert!(feed.prerolling());

        feed.begin_seek();

        assert!(feed.prerolling(), "the next frame is a decode away as well");
        assert_eq!(feed.buffered(), Duration::ZERO);
    }

    #[test]
    fn a_seek_does_not_hold_audio_for_an_item_without_video() {
        let (_, _, sink) = FakeSink::new();
        let mut feed = Feed::new(Some(Box::new(sink)), false, false);

        feed.begin_seek();

        assert!(!feed.prerolling());
        assert_eq!(feed.buffered(), Duration::ZERO);
    }
}
