//! One open item and the rules that drive it.
//!
//! [`Core`] is the surface-independent half of a playback: the decoder, the
//! clock, the audio feed, the pending frame and the controls. A terminal and a
//! window each keep their own loop, renderer and key map, and delegate to this
//! type so the same key means the same thing on either.
//!
//! The wall time is an argument to every call that reads the clock. A surface
//! supplies `Instant::elapsed`; a test supplies numbers. No [`Instant`] is
//! hidden here, which is what makes the scheduler testable without a sleep.
//!
//! [`Instant`]: std::time::Instant

use std::time::Duration;

use media::{Media, MediaInfo, Poll, VideoFrame};

use crate::action::{Action, VOLUME_STEP, clamp_position, stepped_volume};
use crate::feed::Feed;
use crate::master::Master;
use crate::sink::Sink;

/// A decoded frame held until the clock reaches its timestamp.
struct Pending {
    frame: VideoFrame,
    at: Duration,
}

/// The state of one open item, independent of how its frames are presented.
pub struct Core {
    media: Media,
    info: MediaInfo,
    /// The rectangle the decoder currently produces. A frame of any other size
    /// was decoded before a resize and is dropped rather than presented.
    target: frame::Size,
    /// Built by [`Core::start`], because the surface chooses the device only
    /// after it has seen [`Core::info`].
    feed: Option<Feed>,
    master: Master,
    pending: Option<Pending>,
    paused: bool,
    /// An urgent transport miss is holding the picture without stopping the
    /// audio device stream.
    buffering: bool,
    muted: bool,
    volume: u8,
    /// The next frame becomes the wall clock's base when no device is playing.
    first: bool,
    started: bool,
    /// A device failure already degraded to wall time, said once.
    warning: Option<String>,
    /// Frames released for display since [`Core::open`].
    shown: u64,
    /// Frames discarded because they were decoded for a superseded rectangle.
    drops: u64,
}

impl Core {
    /// Opens a location and probes it. No decode thread yet.
    pub fn open(location: impl Into<io::Location>) -> Result<Self, media::MediaError> {
        Self::open_inner(location.into(), None)
    }

    /// Opens a location with a specific HTTP cache budget.
    pub fn open_with_cache_bytes(
        location: impl Into<io::Location>,
        cache_bytes: u64,
    ) -> Result<Self, media::MediaError> {
        Self::open_inner(location.into(), Some(cache_bytes))
    }

    fn open_inner(location: io::Location, cache_bytes: Option<u64>) -> Result<Self, media::MediaError> {
        let media = match cache_bytes {
            Some(cache_bytes) => Media::open_with_cache_bytes(location, cache_bytes)?,
            None => Media::open(location)?,
        };
        let info = media.info().clone();
        Ok(Self {
            media,
            info,
            target: frame::Size::ZERO,
            feed: None,
            master: Master::wall(Duration::ZERO),
            pending: None,
            paused: false,
            buffering: false,
            muted: false,
            volume: 100,
            first: true,
            started: false,
            warning: None,
            shown: 0,
            drops: 0,
        })
    }

    pub fn info(&self) -> &MediaInfo {
        &self.info
    }

    /// A live transport snapshot for the stats-for-nerds overlay.
    pub fn stats(&self) -> io::IoStats {
        self.media.stats()
    }

    /// Transport rows are exposed only for non-local sources.
    pub fn transport_stats(&self) -> Option<io::IoStats> {
        self.media.transport_stats()
    }

    /// Whether an urgent page miss is holding the playback.
    pub const fn buffering(&self) -> bool {
        self.buffering
    }

    /// The audio queued ahead of the device, including a preroll hold.
    pub fn buffered(&self) -> Duration {
        self.feed.as_ref().map_or(Duration::ZERO, Feed::buffered)
    }

    /// Builds the feed and starts the decode thread. `sink` is the device the
    /// surface opened (it decided after seeing `info().audio`); `muted` is the
    /// starting state. A sink starts the audio track; without one the thread
    /// decodes video only.
    pub fn start(
        &mut self,
        target: frame::Size,
        sink: Option<Box<dyn Sink>>,
        muted: bool,
    ) -> Result<(), media::MediaError> {
        if self.started {
            return Ok(());
        }

        self.target = target;
        // A reused device's playhead counts from earlier items. Start this
        // item at zero so a frame polled before the first audio chunk is not
        // judged late against the previous item's position.
        let mut master = match &sink {
            Some(sink) => Master::Audio(sink.playhead()),
            None => Master::wall(Duration::ZERO),
        };
        master.set(Duration::ZERO, Duration::ZERO);
        // The device outlives the item: a queue reuses it, so the gain it
        // already carries is the volume this item starts at.
        let volume = match &sink {
            Some(sink) => u8::try_from(sink.volume()).unwrap_or(100),
            None => self.volume,
        };
        let feed = Feed::new(sink, muted, self.info.video.is_none());

        // A window uploads BGRA, so the decoder scales straight into that byte
        // order and the owned buffer becomes the render image without a copy
        // (ADR 0013). The terminal has its own loop and keeps RGB24.
        self.media
            .start_format(target, feed.enabled(), frame::PixelFormat::Bgra32)?;
        self.feed = Some(feed);
        // Audio and picture share an item start: hold the decoded audio until
        // the first video frame is ready, or the first frame would arrive a
        // decode behind the playing sound (ADR 0012).
        if self.info.video.is_some()
            && let Some(feed) = self.feed.as_mut()
        {
            feed.preroll();
        }
        self.master = master;
        self.volume = volume;
        self.muted = muted;
        self.started = true;
        Ok(())
    }

    /// Changes the rectangle frames are decoded for without moving the
    /// demuxer. A resize is a new picture size, not a new position: audio keeps
    /// playing, and the frame decoded for the old rectangle is dropped, because
    /// it was sized for a window that is gone. The next decoded frame is scaled
    /// to `target`.
    pub fn set_target(&mut self, target: frame::Size) {
        self.target = target;
        self.media.set_target(target);
        self.pending = None;
    }

    /// One tick at wall time `wall`: degrade a failed device once, top the
    /// audio ring up, poll the decoder, and release the pending frame when the
    /// master clock reaches it. `Ok(None)` means "nothing due yet".
    pub fn tick(&mut self, wall: Duration) -> Result<Option<VideoFrame>, media::MediaError> {
        self.degrade(wall);

        let rebuffering = self.media.stats().rebuffering;
        if self.buffering && !rebuffering && !self.paused {
            self.resume_buffering(wall);
        }

        // Audio keeps draining during a rebuffer hold. The callback counts only
        // delivered frames, so the audio playhead stops when the ring empties.
        if !self.paused
            && let Some(feed) = self.feed.as_mut()
        {
            feed.feed(&self.media, &mut self.master, wall)?;
        }

        // A paused or buffering core keeps whatever it already holds and never
        // polls: the decoder must not run ahead of a stopped picture.
        if !self.paused && !self.buffering && self.pending.is_none() {
            loop {
                match self.media.video(Duration::ZERO) {
                    // A frame decoded for an earlier rectangle must never reach
                    // the surface; drop it and keep polling, the same rule the
                    // terminal's `poll_frame` follows.
                    Poll::Ready(frame) if frame.image.size() != self.target => {
                        self.drops = self.drops.saturating_add(1);
                    }
                    Poll::Ready(frame) => {
                        self.pending = Some(Pending {
                            at: Duration::from_nanos(frame.pts_nanos),
                            frame,
                        });
                        break;
                    }
                    Poll::Empty => break,
                    Poll::Failed(error) => return Err(error),
                }
            }
        }

        // Without a device the first frame defines zero, so a file whose first
        // PTS is not zero still starts at once.
        if let Some(pending) = &self.pending
            && self.first
            && !self.feed_enabled()
        {
            self.master.set(pending.at, wall);
            self.first = false;
        }

        // A video with audio was prerolling: the first frame is here, so base
        // the clock on the held audio and start the ring. If the frame is
        // taking too long, `preroll_due` ends the hold so the sound is not
        // stuck silent behind a slow decoder (ADR 0012).
        if let Some(feed) = self.feed.as_mut()
            && !self.paused
            && feed.prerolling()
            && (self.pending.is_some() || feed.preroll_due(wall))
        {
            feed.begin(&mut self.master);
        }

        // Enter only after the player has no pending frame and both decoder
        // channels are drained. The prefetch check retains any item it inspects.
        // Do this before the audio-to-wall tail hand-over: a held audio master
        // must remain attached to the device while its ring drains.
        if !self.paused
            && !self.buffering
            && self.media.stats().rebuffering
            && self.pending.is_none()
            && self.media.drained()
        {
            self.begin_buffering(wall);
        }

        // An audio stream can end a few milliseconds before the container's
        // duration (frame rounding, resampler delay), and the playhead stops
        // when its ring empties. Once the decoder is done and the feed has
        // played out, carry the tail on the wall clock so the last frames and
        // the nominal end still arrive. A rebuffer hold must not hand over the
        // audio clock while its ring is still draining.
        if !self.paused
            && !self.buffering
            && self.feed_enabled()
            && self.media.finished()
            && self.feed.as_ref().is_some_and(Feed::drained)
        {
            self.master.hand_over(wall);
        }

        if !self.buffering
            && let Some(pending) = &self.pending
            && pending.at <= self.master.now(wall)
        {
            let frame = self.pending.take().map(|pending| pending.frame);
            if frame.is_some() {
                self.shown = self.shown.saturating_add(1);
            }
            return Ok(frame);
        }

        Ok(None)
    }

    /// The media position for the OSD and a relative seek, never past the
    /// container's end.
    ///
    /// The clock keeps running so the frame gate stays monotonic, but a
    /// finished file must not report more than it holds: the status row would
    /// read `00:03.9 / 00:01.0` for a one-second clip, and a seek from that
    /// position would push further past the end.
    pub fn position(&self, wall: Duration) -> Duration {
        let now = self.master.now(wall);
        self.info.duration.map_or(now, |duration| now.min(duration))
    }

    /// Whether the item has played to its end: the decoder is finished, no
    /// frame is held, the feed has drained and the clock has reached the
    /// duration (or there is no duration to reach). This is the terminal's end
    /// condition, shared with the window.
    pub fn ended(&self, wall: Duration) -> bool {
        !self.buffering
            && self.media.finished()
            && self.pending.is_none()
            && self.feed.as_ref().is_none_or(Feed::drained)
            && self
                .info
                .duration
                .is_none_or(|duration| self.position(wall) >= duration)
    }

    pub const fn paused(&self) -> bool {
        self.paused
    }

    pub const fn muted(&self) -> bool {
        self.muted
    }

    pub const fn volume(&self) -> u8 {
        self.volume
    }

    /// Frames released for display since the core opened.
    pub const fn shown(&self) -> u64 {
        self.shown
    }

    /// Frames discarded because they were decoded for a superseded rectangle.
    pub const fn drops(&self) -> u64 {
        self.drops
    }

    /// Applies the actions playback owns (pause, mute, volume, the two seeks)
    /// and returns `None`; returns `Some(action)` for the ones the surface owns
    /// (quit, help, fullscreen, scale, status, visuals, queue).
    pub fn apply(&mut self, action: Action, wall: Duration) -> Option<Action> {
        match action {
            Action::TogglePause => {
                self.toggle_pause(wall);
                None
            }
            Action::ToggleMute => {
                self.toggle_mute();
                None
            }
            Action::VolumeUp => {
                self.adjust_volume(VOLUME_STEP);
                None
            }
            Action::VolumeDown => {
                self.adjust_volume(-VOLUME_STEP);
                None
            }
            Action::Seek(seconds) => {
                self.seek_by(seconds, wall);
                None
            }
            Action::SeekFraction(n) => {
                self.seek_fraction(n, wall);
                None
            }
            other => Some(other),
        }
    }

    /// A device failure that has already degraded playback to wall time, said
    /// once. The surface warns with it.
    pub fn take_warning(&mut self) -> Option<String> {
        self.warning.take()
    }

    pub fn take_cover(&mut self) -> Option<frame::Frame> {
        self.media.take_cover()
    }

    pub fn analysis(&self) -> (&[u8], [i8; audio::WAVE_SAMPLES]) {
        match &self.feed {
            Some(feed) => feed.analysis(),
            None => (&[], [0; audio::WAVE_SAMPLES]),
        }
    }

    pub fn finished(&self) -> bool {
        self.media.finished()
    }

    pub fn into_sink(self) -> Option<Box<dyn Sink>> {
        self.feed.and_then(Feed::into_sink)
    }

    fn feed_enabled(&self) -> bool {
        self.feed.as_ref().is_some_and(Feed::enabled)
    }

    /// Loses a failed device and keeps playing on wall time from here.
    fn degrade(&mut self, wall: Duration) {
        let Some(failure) = self.feed.as_ref().and_then(Feed::take_failure) else {
            return;
        };
        let position = self.master.now(wall);
        self.master = Master::wall(position);
        // Anchor the new clock at this moment so it continues from the
        // position the device reached, not from the wall origin.
        self.master.set(position, wall);
        if let Some(feed) = self.feed.as_mut() {
            feed.lose_device();
        }
        self.warning = Some(format!("the audio device failed ({failure}); continuing without sound"));
        // The position already reached is the base; a later first frame must
        // not move it back to its own PTS.
        self.first = false;
    }

    fn begin_buffering(&mut self, wall: Duration) {
        self.buffering = true;
        // The wall clock freezes. An audio master remains attached to the
        // device: its callback keeps counting delivered ring frames, and the
        // stream is deliberately not paused or restarted for this stall.
        self.master.pause(wall);
    }

    fn resume_buffering(&mut self, wall: Duration) {
        // For a wall clock this is the frozen held position. For an audio
        // master it is the position reached by delivered ring frames. Rebasing
        // at that current position prevents the hold from becoming A/V drift.
        let position = self.master.now(wall);
        self.master.set(position, wall);
        self.master.resume(wall);
        self.buffering = false;
    }

    fn toggle_pause(&mut self, wall: Duration) {
        self.paused = !self.paused;
        if self.paused {
            self.master.pause(wall);
            if let Some(sink) = self.feed.as_ref().and_then(Feed::sink) {
                // A device that cannot pause is left playing; the clock still
                // stops, and the next tick stops feeding it.
                let _ = sink.pause();
            }
        } else if self.buffering {
            // A user resume does not end an urgent transport hold. Keep the
            // wall clock frozen and leave the device stream running.
            self.master.pause(wall);
        } else {
            self.master.resume(wall);
            if let Some(sink) = self.feed.as_ref().and_then(Feed::sink) {
                // A device that cannot resume stays silent; the clock still
                // advances and a later tick retries the feed.
                let _ = sink.play();
            }
        }
    }

    fn toggle_mute(&mut self) {
        self.muted = !self.muted;
        if let Some(sink) = self.feed.as_ref().and_then(Feed::sink) {
            sink.set_muted(self.muted);
        }
    }

    /// Steps the device gain and unmutes, so the change is audible. A file with
    /// no audio stream has no control to move.
    fn adjust_volume(&mut self, delta: i16) {
        if self.info.audio.is_none() {
            return;
        }
        let volume = stepped_volume(self.volume, delta);
        self.volume = volume;
        self.muted = false;
        if let Some(sink) = self.feed.as_ref().and_then(Feed::sink) {
            sink.set_volume(u32::from(volume));
            sink.set_muted(false);
        }
    }

    fn seek_by(&mut self, seconds: i64, wall: Duration) {
        let position = self.position(wall);
        let step = Duration::from_secs(seconds.unsigned_abs());
        let target = if seconds >= 0 {
            position.saturating_add(step)
        } else {
            position.saturating_sub(step)
        };
        let target = clamp_position(target, self.info.duration);
        self.seek(target, wall);
    }

    /// Lands on `n` tenths of the duration with integer arithmetic.
    fn seek_fraction(&mut self, n: u8, wall: Duration) {
        let Some(duration) = self.info.duration else {
            return;
        };
        let nanos = duration.as_nanos() * u128::from(n) / 10;
        let target = Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX));
        self.seek(target, wall);
    }

    /// Applies a seek to both decoders, the ring and the clock. This is the
    /// surface's `--start`: the window opens the first item at this position.
    pub fn seek(&mut self, target: Duration, wall: Duration) {
        let was_buffering = self.buffering;
        self.buffering = false;
        if let Some(feed) = self.feed.as_mut() {
            feed.begin_seek();
        }
        self.media.seek(target);
        // A seek after the tail handed over to wall time returns to the
        // device's playhead while the device is still healthy.
        if let Some(sink) = self.feed.as_ref().and_then(Feed::sink) {
            self.master = Master::Audio(sink.playhead());
        }
        self.master.set(target, wall);
        if was_buffering && !self.paused {
            self.master.resume(wall);
        }
        self.pending = None;
        self.first = true;
    }
}

#[cfg(test)]
// A test may `expect` with a message; production code may not.
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    use testkit::{HttpRequest, HttpResponse, HttpServer, StallGate};

    use crate::testing::FakeSink;

    const AV: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../media/fixtures/av/av.mp4");
    const TONE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../media/fixtures/audio/tone.flac");
    const TONE_OGG: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../media/fixtures/audio/tone.ogg");
    const TARGET: frame::Size = frame::Size::new(80, 45);
    const WAIT: Duration = Duration::from_secs(10);
    const PAGE_BYTES: u64 = 256 * 1024;
    const TRANSPORT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../media/fixtures/transport/moov_tail.mp4");

    fn open(path: &str) -> Core {
        Core::open(Path::new(path)).expect("the fixture opens")
    }

    fn parse_range(value: &str) -> Option<(u64, u64)> {
        let rest = value.trim().strip_prefix("bytes=")?;
        let (start, end) = rest.split_once('-')?;
        Some((start.parse().ok()?, end.parse().ok()?))
    }

    fn range_response(request: &HttpRequest, bytes: &[u8]) -> HttpResponse {
        let Some(range) = request.range.as_ref() else {
            return HttpResponse::new(200, bytes.to_vec()).header("Accept-Ranges", "bytes");
        };
        let Some((start, end)) = parse_range(range) else {
            return HttpResponse::new(400, Vec::new());
        };
        if bytes.is_empty() || start >= bytes.len() as u64 {
            return HttpResponse::new(416, Vec::new());
        }
        let end = end.min(bytes.len() as u64 - 1);
        let body = bytes[start as usize..=end as usize].to_vec();
        HttpResponse::new(206, body)
            .header("Accept-Ranges", "bytes")
            .header("Content-Range", format!("bytes {start}-{end}/{}", bytes.len()))
    }

    /// Ticks at `wall` until a frame becomes due, or fails the deadline.
    fn wait_for_frame(core: &mut Core, wall: Duration) -> VideoFrame {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(frame) = core.tick(wall).expect("the playback ticks") {
                return frame;
            }
            assert!(
                Instant::now() < deadline,
                "no frame became due at {wall:?} before the deadline"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Ticks at `wall` until a decoded frame is held but not yet released.
    fn wait_pending(core: &mut Core, wall: Duration) {
        let deadline = Instant::now() + WAIT;
        loop {
            core.tick(wall).expect("the playback ticks");
            if core.pending.is_some() {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "no frame was decoded at {wall:?} before the deadline"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn a_first_frame_at_wall_zero_becomes_position_zero_when_no_audio() {
        let mut core = open(AV);
        core.start(TARGET, None, false).expect("the decode thread starts");

        let frame = wait_for_frame(&mut core, Duration::ZERO);

        assert_eq!(frame.pts_nanos, 0, "the first frame is at the start");
        assert_eq!(
            core.position(Duration::ZERO),
            Duration::ZERO,
            "the first frame defines zero"
        );
        assert_eq!(
            core.position(Duration::from_secs(1)),
            Duration::from_secs(1),
            "the wall clock advances from the first frame"
        );
    }

    #[test]
    fn a_finished_file_never_reports_a_position_past_its_end() {
        let mut core = open(AV);
        core.start(TARGET, None, false).expect("the decode thread starts");
        let _ = wait_for_frame(&mut core, Duration::ZERO);

        let duration = core.info().duration.expect("the fixture has a duration");
        let wall = Duration::from_secs(5);
        let _ = core.tick(wall).expect("the playback ticks");

        assert!(duration < wall, "the fixture ends before the wall time");
        assert_eq!(
            core.position(wall),
            duration,
            "a finished file reports its end, not the wall clock"
        );
    }

    #[test]
    fn ended_waits_for_the_decoder_and_the_end_of_the_clock() {
        let mut core = open(AV);
        core.start(TARGET, None, false).expect("the decode thread starts");
        let duration = core.info().duration.expect("the fixture has a duration");

        // Release frames until the decoder reports the end. The video queue is
        // bounded, so the thread only finishes once the surface has taken every
        // frame; the wall only has to pass each frame's timestamp. The deadline
        // turns a stalled decoder into a failure rather than a hang.
        let deadline = Instant::now() + WAIT;
        let mut wall = Duration::ZERO;
        while !core.finished() {
            let _ = core.tick(wall).expect("the playback ticks");
            wall = wall.saturating_add(Duration::from_millis(10));
            assert!(
                Instant::now() < deadline,
                "the decoder did not finish before the deadline"
            );
            std::thread::sleep(Duration::from_millis(1));
        }

        // A finished decoder may still hold tail frames in its queue; drain them
        // at a wall past the end so no frame is held.
        let end = duration + Duration::from_secs(1);
        while core.tick(end).expect("the playback ticks").is_some() {}

        assert!(
            !core.ended(duration / 2),
            "the clock is not at the end yet, so the item is not over"
        );
        assert!(core.ended(end), "the decoder finished and the clock passed the end");
    }

    #[test]
    fn an_item_whose_audio_ends_before_its_duration_still_ends() {
        // tone.ogg reports 1.0065 s but decodes to 1.000 s of audio, so the
        // audio clock freezes short of the duration when the ring empties.
        // The tail moves to the wall clock and the item ends.
        use std::sync::atomic::Ordering;

        let (state, consumed, sink) = FakeSink::new();
        let mut core = open(TONE_OGG);
        core.start(TARGET, Some(Box::new(sink)), false)
            .expect("the decode thread starts");

        let mut wall = Duration::ZERO;
        let deadline = Instant::now() + WAIT;
        loop {
            let _ = core.tick(wall).expect("the playback ticks");
            // Model a device that drains everything queued at once.
            {
                let mut state = state.lock().expect("the fake state");
                let frames = state.queued.len() / 2;
                state.queued.clear();
                consumed.fetch_add(u64::try_from(frames).expect("a frame count"), Ordering::Relaxed);
            }
            if core.ended(wall) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the item never ended; position {:?} of {:?}",
                core.position(wall),
                core.info().duration
            );
            wall = wall.saturating_add(Duration::from_millis(4));
            std::thread::sleep(Duration::from_millis(1));
        }

        // A seek while the device is still healthy returns the clock to its
        // playhead; the hand-over is only for the end of the audio stream.
        core.seek(Duration::from_millis(500), wall);
        assert!(
            matches!(core.master, Master::Audio(_)),
            "a seek returns to the device clock"
        );
    }

    #[test]
    fn a_frame_is_released_only_when_the_clock_reaches_its_pts() {
        let mut core = open(AV);
        core.start(TARGET, None, false).expect("the decode thread starts");

        let first = wait_for_frame(&mut core, Duration::ZERO);
        assert_eq!(first.pts_nanos, 0);

        wait_pending(&mut core, Duration::ZERO);
        assert_eq!(
            core.pending.as_ref().expect("a pending frame").at,
            Duration::from_millis(100)
        );

        assert!(
            core.tick(Duration::from_millis(99))
                .expect("the playback ticks")
                .is_none(),
            "a frame is not early"
        );
        let frame = core
            .tick(Duration::from_millis(100))
            .expect("the playback ticks")
            .expect("the frame is due");
        assert_eq!(frame.pts_nanos, 100_000_000);
    }

    #[test]
    fn pause_freezes_the_position_and_stops_new_frames() {
        let mut core = open(AV);
        core.start(TARGET, None, false).expect("the decode thread starts");
        let _ = wait_for_frame(&mut core, Duration::ZERO);
        wait_pending(&mut core, Duration::ZERO);

        assert_eq!(core.apply(Action::TogglePause, Duration::ZERO), None);
        assert!(core.paused());
        assert_eq!(
            core.position(Duration::from_secs(10)),
            Duration::ZERO,
            "the frozen position ignores wall time"
        );
        assert!(
            core.tick(Duration::from_secs(10))
                .expect("the playback ticks")
                .is_none(),
            "a paused core hands out no frame"
        );
        assert!(core.pending.is_some(), "the held frame is not released");

        // Resuming continues from the paused position, so the held frame falls
        // due one interval later in wall time.
        assert_eq!(core.apply(Action::TogglePause, Duration::from_secs(10)), None);
        assert!(!core.paused());
        let wall = Duration::from_secs(10) + Duration::from_millis(100);
        let frame = wait_for_frame(&mut core, wall);
        assert_eq!(frame.pts_nanos, 100_000_000);
    }

    #[test]
    fn a_seek_moves_the_position_and_the_next_frame_starts_at_the_target() {
        let mut core = open(AV);
        core.start(TARGET, None, false).expect("the decode thread starts");
        let _ = wait_for_frame(&mut core, Duration::ZERO);

        let duration = core.info().duration.expect("the fixture has a duration");
        assert_eq!(core.apply(Action::Seek(5), Duration::ZERO), None);
        assert_eq!(
            core.position(Duration::ZERO),
            duration,
            "a step past the end is clamped to the duration"
        );

        let target = Duration::from_nanos(u64::try_from(duration.as_nanos() * 6 / 10).expect("the target fits in u64"));
        assert_eq!(core.apply(Action::SeekFraction(6), Duration::ZERO), None);
        assert_eq!(core.position(Duration::ZERO), target);

        let frame = wait_for_frame(&mut core, Duration::ZERO);
        let at = Duration::from_nanos(frame.pts_nanos);
        assert!(at >= target, "the first post-seek frame is {at:?}, before {target:?}");
        assert!(
            at < target + Duration::from_millis(100),
            "the first post-seek frame is {at:?}, well past {target:?}"
        );
    }

    #[test]
    fn a_volume_step_with_a_sink_unmutes_and_stops_at_the_ends() {
        let (state, _, sink) = FakeSink::new();
        let mut core = open(AV);
        core.start(TARGET, Some(Box::new(sink)), true)
            .expect("the decode thread starts");

        assert!(core.muted(), "the starting state is muted");
        assert_eq!(core.volume(), 100);

        assert_eq!(core.apply(Action::VolumeUp, Duration::ZERO), None);
        assert!(!core.muted(), "a volume step unmutes");
        assert_eq!(core.volume(), 100, "the step is clamped at the top");
        {
            let state = state.lock().expect("the fake state");
            assert_eq!(state.volume, 100);
            assert!(!state.muted);
        }

        for _ in 0..40 {
            assert_eq!(core.apply(Action::VolumeDown, Duration::ZERO), None);
        }
        assert_eq!(core.volume(), 0, "the step is clamped at the bottom");
        assert_eq!(core.apply(Action::VolumeDown, Duration::ZERO), None);
        assert_eq!(core.volume(), 0);
    }

    #[test]
    fn a_reused_device_starts_the_next_item_at_zero_and_drops_its_tail() {
        // A device the queue reuses has already played an earlier item: its
        // playhead reads that item's position and the ring still holds its
        // tail. Both would make the new item's first video frames look late.
        let (state, consumed, sink) = FakeSink::new();
        consumed.store(48_000 * 300, std::sync::atomic::Ordering::Relaxed);
        state.lock().expect("the fake state").queued = vec![0.0; 9_600]; // 100 ms stereo tail

        let mut core = open(AV);
        core.start(TARGET, Some(Box::new(sink)), false)
            .expect("the decode thread starts");

        let buffered = core.feed.as_ref().expect("the feed").buffered();
        assert!(
            buffered.is_zero(),
            "the previous item's tail was discarded: {buffered:?}"
        );
        assert_eq!(
            core.position(Duration::ZERO),
            Duration::ZERO,
            "the clock rebased to the new item's zero, not the old position"
        );
    }

    #[test]
    fn a_video_holds_its_audio_until_the_first_frame_is_ready() {
        let (state, _, sink) = FakeSink::new();
        let mut core = open(AV);
        core.start(TARGET, Some(Box::new(sink)), false)
            .expect("the decode thread starts");

        // Until the first frame has decoded, nothing may reach the device: the
        // sound would otherwise start a decode ahead of the picture (ADR 0012).
        let deadline = Instant::now() + WAIT;
        let frame = loop {
            match core.tick(Duration::ZERO).expect("the playback ticks") {
                Some(frame) => break frame,
                None => {
                    assert!(
                        state.lock().expect("the fake state").queued.is_empty(),
                        "audio reached the device before the first frame"
                    );
                }
            }
            assert!(Instant::now() < deadline, "no first frame before the deadline");
            std::thread::sleep(Duration::from_millis(2));
        };

        assert_eq!(frame.pts_nanos, 0, "the first frame is at the start");
        assert!(
            !core.feed.as_ref().expect("the feed").prerolling(),
            "the first frame ended the hold"
        );

        // Audio that decodes after the frame still reaches the device. The
        // decoder may produce the frame before any chunk is queued, so this is
        // a wait rather than an assertion at the frame's tick.
        let deadline = Instant::now() + WAIT;
        while state.lock().expect("the fake state").queued.is_empty() {
            let _ = core.tick(Duration::ZERO).expect("the playback ticks");
            assert!(Instant::now() < deadline, "the ring never received audio");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn a_seek_holds_the_audio_again_for_the_next_frame() {
        let (state, _, sink) = FakeSink::new();
        let mut core = open(AV);
        core.start(TARGET, Some(Box::new(sink)), false)
            .expect("the decode thread starts");
        let _ = wait_for_frame(&mut core, Duration::ZERO);

        let target = Duration::from_millis(500);
        core.seek(target, Duration::ZERO);
        assert!(
            state.lock().expect("the fake state").queued.is_empty(),
            "the seek cleared the ring"
        );
        assert!(
            core.feed.as_ref().expect("the feed").prerolling(),
            "the seek armed the hold for the next frame"
        );

        // The post-seek frame is another decode away, so the sound waits for it
        // instead of running ahead (ADR 0012).
        let deadline = Instant::now() + WAIT;
        let frame = loop {
            match core.tick(Duration::ZERO).expect("the playback ticks") {
                Some(frame) => break frame,
                None => {
                    assert!(
                        state.lock().expect("the fake state").queued.is_empty(),
                        "audio reached the device before the post-seek frame"
                    );
                }
            }
            assert!(Instant::now() < deadline, "no post-seek frame before the deadline");
            std::thread::sleep(Duration::from_millis(2));
        };

        let at = Duration::from_nanos(frame.pts_nanos);
        assert!(at >= target, "the post-seek frame is {at:?}, before {target:?}");
        assert!(
            !core.feed.as_ref().expect("the feed").prerolling(),
            "the post-seek frame ended the hold"
        );

        // Audio that decodes after the frame still reaches the device; the
        // decoder may queue the frame first.
        let deadline = Instant::now() + WAIT;
        while state.lock().expect("the fake state").queued.is_empty() {
            let _ = core.tick(Duration::ZERO).expect("the playback ticks");
            assert!(Instant::now() < deadline, "the ring never received audio");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn a_window_core_decodes_in_the_renderers_bgra_order() {
        let mut core = open(AV);
        core.start(TARGET, None, false).expect("the decode thread starts");

        let frame = wait_for_frame(&mut core, Duration::ZERO);

        assert_eq!(
            frame.image.format(),
            frame::PixelFormat::Bgra32,
            "the window core asks the decoder for BGRA (ADR 0013)"
        );
    }

    #[test]
    fn a_failed_sink_degrades_once_to_wall_time() {
        let mut core = open(AV);
        core.start(TARGET, Some(Box::new(FakeSink::failing("the device stopped"))), false)
            .expect("the decode thread starts");

        let first = wait_for_frame(&mut core, Duration::ZERO);
        assert_eq!(first.pts_nanos, 0);

        let warning = core.take_warning().expect("a warning");
        assert!(warning.contains("the device stopped"), "{warning}");
        assert!(
            !core.feed.as_ref().expect("the feed").enabled(),
            "the failed device was dropped"
        );
        assert_eq!(core.take_warning(), None, "the warning is said once");

        // Wall time now drives the frames, and they keep coming.
        let second = wait_for_frame(&mut core, Duration::from_millis(100));
        assert_eq!(second.pts_nanos, 100_000_000);
        assert_eq!(core.take_warning(), None, "a later tick does not warn again");
    }

    #[test]
    fn apply_returns_only_the_actions_the_surface_owns() {
        let mut core = open(AV);
        core.start(TARGET, None, false).expect("the decode thread starts");

        for action in [
            Action::Help,
            Action::Next,
            Action::Previous,
            Action::ToggleFullscreen,
            Action::ToggleScale,
            Action::ToggleStatus,
            Action::NextVisual,
            Action::Quit,
        ] {
            assert_eq!(core.apply(action, Duration::ZERO), Some(action));
        }

        for action in [
            Action::TogglePause,
            Action::ToggleMute,
            Action::VolumeUp,
            Action::VolumeDown,
            Action::Seek(5),
            Action::SeekFraction(6),
        ] {
            assert_eq!(core.apply(action, Duration::ZERO), None);
        }
    }

    #[test]
    fn start_with_a_sink_enables_the_feed_and_without_one_does_not() {
        let (_, _, sink) = FakeSink::new();
        let mut core = open(TONE);
        assert!(core.info().video.is_none(), "the fixture is audio only");
        core.start(TARGET, Some(Box::new(sink)), false)
            .expect("the decode thread starts");
        assert!(core.feed.as_ref().expect("the feed").enabled());
        assert_eq!(core.analysis().0.len(), audio::BANDS);

        let mut silent = open(TONE);
        silent.start(TARGET, None, false).expect("the decode thread starts");
        assert!(!silent.feed.as_ref().expect("the feed").enabled());
        assert_eq!(silent.analysis().0.len(), audio::BANDS);

        // A file with a picture has no visualisation to analyse.
        let mut video = open(AV);
        video.start(TARGET, None, false).expect("the decode thread starts");
        assert!(video.analysis().0.is_empty());
    }

    #[test]
    fn the_audio_buffer_is_reported() {
        let (_, _, sink) = FakeSink::new();
        let mut core = open(TONE);
        core.start(TARGET, Some(Box::new(sink)), false)
            .expect("the decode thread starts");

        let deadline = Instant::now() + WAIT;
        while core.buffered() == Duration::ZERO {
            core.tick(Duration::ZERO).expect("the playback ticks");
            assert!(Instant::now() < deadline, "no audio reached the sink");
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(core.buffered() >= Duration::from_millis(1));
    }

    #[test]
    fn buffering_keeps_the_audio_stream_running_and_rebases_delivered_frames() {
        let (state, consumed, sink) = FakeSink::new();
        let mut core = open(AV);
        core.start(TARGET, Some(Box::new(sink)), false)
            .expect("the decode thread starts");
        {
            let mut state = state.lock().expect("the fake state");
            state.playing = true;
            state.queued = vec![0.0; 96_000]; // one second of stereo ring
        }

        let wall = Duration::from_millis(100);
        core.master.set(Duration::from_millis(500), Duration::ZERO);
        core.begin_buffering(wall);
        assert!(core.buffering());
        assert!(
            state.lock().expect("the fake state").playing,
            "the hold does not pause cpal"
        );

        // Model the callback delivering the ring: only delivered frames move
        // the audio playhead while the transport hold is active.
        {
            let mut state = state.lock().expect("the fake state");
            let frames = state.queued.len() / 2;
            state.queued.clear();
            consumed.fetch_add(u64::try_from(frames).expect("a frame count"), Ordering::Relaxed);
        }
        let held = core.master.now(wall);
        assert!(
            held > Duration::from_millis(500),
            "delivered frames advance the playhead"
        );

        let resume_wall = wall + Duration::from_secs(1);
        core.resume_buffering(resume_wall);
        assert!(!core.buffering());
        assert!(
            state.lock().expect("the fake state").playing,
            "resume does not restart cpal"
        );
        assert_eq!(
            core.master.now(resume_wall),
            held,
            "delivered frames are not counted twice"
        );
        consumed.fetch_add(48_000, Ordering::Relaxed);
        assert_eq!(
            core.master.now(resume_wall),
            held + Duration::from_secs(1),
            "only newly delivered frames advance after resume"
        );
    }

    #[test]
    fn a_loopback_stall_holds_the_clock_without_drops_and_resumes_without_drift() {
        let bytes = std::fs::read(TRANSPORT).expect("read the transport fixture");
        let gate = StallGate::new();
        let stalled = Arc::new(AtomicBool::new(false));
        let server_bytes = bytes.clone();
        let server_stalled = Arc::clone(&stalled);
        let server_gate = Arc::clone(&gate);
        let server = HttpServer::spawn(move |request| {
            let response = range_response(&request, &server_bytes);
            if server_stalled.load(Ordering::Relaxed) && request.range.is_some() {
                return response.hold_until(Arc::clone(&server_gate));
            }
            response
        })
        .expect("loopback range server");
        let location = io::Location::Http(server.url_for("moov_tail.mp4"));
        let mut core = Core::open_with_cache_bytes(location, PAGE_BYTES).expect("the remote fixture opens");
        assert!(core.transport_stats().is_some(), "remote sources expose transport rows");
        core.start(TARGET, None, false).expect("the decode thread starts");

        // Drain the decode queue with bounded channel waits, not sleeps. The
        // seek then forces an urgent page miss in the one-page cache.
        for _ in 0..150 {
            match core.media.video(WAIT) {
                Poll::Ready(_) => {}
                other => panic!("a frame is missing: {other:?}"),
            }
        }
        let requests_before = server.requests().expect("request snapshot").len();
        stalled.store(true, Ordering::Relaxed);
        let seek = Duration::from_secs(2);
        let wall = Duration::from_secs(2);
        core.seek(seek, wall);
        server
            .wait_for_requests(requests_before + 1)
            .expect("the urgent request reaches the loopback server");

        let held_wall = wall + Duration::from_millis(100);
        let _ = core.tick(held_wall).expect("the playback ticks");
        assert!(core.buffering(), "the urgent miss must enter the hold");
        let held_position = core.position(held_wall);
        let drops = core.drops();
        let later = held_wall + Duration::from_secs(5);
        let _ = core.tick(later).expect("the held playback ticks");
        assert_eq!(core.position(later), held_position, "the wall clock is frozen");
        assert_eq!(core.drops(), drops, "late-frame drops are suppressed");
        assert_eq!(core.apply(Action::Quit, later), Some(Action::Quit));

        gate.release();
        stalled.store(false, Ordering::Relaxed);
        match core.media.video(WAIT) {
            Poll::Ready(_) => {}
            other => panic!("the released response did not produce a frame: {other:?}"),
        }
        let resume_wall = later + Duration::from_millis(100);
        let _ = core.tick(resume_wall).expect("the resumed playback ticks");
        assert!(
            !core.buffering(),
            "the released response must end the hold: {:?}",
            core.stats()
        );
        assert_eq!(
            core.position(resume_wall),
            held_position,
            "resume rebases at the held position"
        );
        let after = resume_wall + Duration::from_millis(100);
        assert_eq!(
            core.position(after),
            held_position + Duration::from_millis(100),
            "only post-resume wall time advances"
        );
    }

    #[test]
    fn a_resize_drops_the_pending_frame_and_decodes_the_new_rectangle() {
        let mut core = open(AV);
        core.start(TARGET, None, false).expect("the decode thread starts");
        let _ = wait_for_frame(&mut core, Duration::ZERO);
        assert_eq!(core.shown(), 1, "the released frame is counted");
        wait_pending(&mut core, Duration::ZERO);
        assert_eq!(
            core.pending.as_ref().expect("a pending frame").frame.image.size(),
            TARGET,
            "the held frame was decoded for the starting rectangle"
        );
        assert_eq!(core.shown(), 1, "a held frame is not yet shown");

        let target = frame::Size::new(160, 90);
        core.set_target(target);
        assert!(
            core.pending.is_none(),
            "the frame decoded for the old rectangle is dropped"
        );

        let frame = wait_for_frame(&mut core, Duration::from_secs(2));
        assert_eq!(
            frame.image.size(),
            target,
            "the next frame that becomes due has the new size"
        );
        assert_eq!(
            core.shown(),
            2,
            "only the released frame is shown, not the discarded ones"
        );
        assert!(
            core.drops() > 0,
            "the frames decoded for the old rectangle are counted as drops"
        );
    }
}
