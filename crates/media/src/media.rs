//! The playback: one decode thread, two bounded queues, and the commands that
//! steer it.
//!
//! The public [`Media`] wrapper and the threading seam are backend-agnostic;
//! `ffmpeg_backend` and `pure` are the two demux/decode engines behind it
//! (ADR 0014). The player sees owned frames, owned audio chunks, and three
//! states: an item, "not yet", or "failed". A bounded queue is the
//! backpressure: a full audio queue stalls the demuxer (audio is never
//! dropped, ADR 004), and a full video queue stalls it too once
//! [`VIDEO_AHEAD`] decoded frames are also waiting.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use frame::{Frame, PixelFormat, Rotation, Size};

use crate::error::MediaError;
use crate::rate::FrameRate;
use crate::types::{AudioChunk, VideoFrame};

/// Three frames is a frame's worth of decode ahead plus one to drop into.
pub(crate) const VIDEO_QUEUE: usize = 3;
/// Decoded video frames the decode thread may buffer while the player's video
/// queue is full, before it blocks and stops demuxing audio as well. Keeping a
/// few frames here lets the decoder keep producing audio across a pending
/// frame's wait instead of stalling the shared decode thread on the first full
/// video queue.
pub(crate) const VIDEO_AHEAD: usize = 4;
/// Eight chunks is roughly 200 ms of audio decoded ahead of the device.
pub(crate) const AUDIO_QUEUE: usize = 8;
/// How often a blocked send re-checks the command channel.
pub(crate) const SEND_POLL: Duration = Duration::from_millis(20);

/// What a playback needs to know before the first frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaInfo {
    /// The container's duration, when the format reports one.
    pub duration: Option<Duration>,
    /// The video stream, when the container has one.
    pub video: Option<VideoInfo>,
    /// The first audio stream, when the container has one.
    pub audio: Option<AudioInfo>,
}

/// The stream properties of the video track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoInfo {
    /// The display width after the container's rotation is applied.
    pub width: u32,
    /// The display height after the container's rotation is applied.
    pub height: u32,
    /// The average frame rate, when the container reports one.
    pub frame_rate: Option<FrameRate>,
    /// The clockwise rotation the container asks the display to apply.
    pub rotation: Rotation,
    /// The video codec's short name, for a status line or an error.
    pub codec: &'static str,
    /// The sample depth of the decoded picture: 8, 10 or 12.
    pub bit_depth: u8,
    /// The wide-gamut transfer the stream carries, when it carries one.
    pub hdr: Option<Hdr>,
}

/// A wide-gamut transfer the pipeline names but does not tone-map.
///
/// The detection reads the stream's colour description at open, so the
/// player can warn before the first frame; the picture plays as it decodes
/// (M9, ADR 009).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hdr {
    /// SMPTE ST 2084 (PQ).
    Pq,
    /// ARIB STD-B67 (HLG).
    Hlg,
}

/// The stream properties of the audio track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioInfo {
    /// The stream's own sample rate; the decoder resamples to 48 kHz.
    pub rate: u32,
    /// The stream's own channel count; the decoder mixes to stereo.
    pub channels: u16,
    /// The audio codec's short name.
    pub codec: &'static str,
}

/// One non-blocking read from a decode queue.
#[derive(Debug)]
pub enum Poll<T> {
    /// An item is ready.
    Ready(T),
    /// The thread is running but has nothing queued right now.
    Empty,
    /// Decoding failed; the playback cannot continue.
    Failed(MediaError),
}

/// What a backend opens for a path.
pub(crate) struct Opened {
    pub engine: Box<dyn Engine>,
    pub info: MediaInfo,
    pub cover: Option<Frame>,
    pub stats: Option<io::IoStatsHandle>,
}

/// The decode loop of one backend, run on the decode thread.
pub(crate) trait Engine: Send {
    fn run(
        self: Box<Self>,
        commands: &Receiver<Command>,
        video_tx: &SyncSender<Queued<VideoFrame>>,
        audio_tx: &SyncSender<Queued<AudioChunk>>,
        finished: &AtomicBool,
    ) -> Result<(), MediaError>;
}

/// An opened file with its decoders, before the target geometry is known.
///
/// The split matters: the layout needs the coded size, and the decoder needs
/// the layout's target. [`open`](Self::open) probes and builds the decoders on
/// the calling thread, so a missing file, a missing codec or a container with
/// neither audio nor video fails before the terminal is touched;
/// [`start`](Self::start) spawns the thread once the target exists.
pub struct Media {
    info: MediaInfo,
    /// The container's attached picture, when it has a decodable one.
    cover: Option<Frame>,
    /// Live transport telemetry, shared with the demuxer's source.
    stats: Option<io::IoStatsHandle>,
    remote: bool,
    /// Items inspected by [`drained`] are retained here, not discarded.
    prefetch: Mutex<Prefetch>,
    commands: Sender<Command>,
    video: Receiver<Queued<VideoFrame>>,
    audio: Receiver<Queued<AudioChunk>>,
    error: Arc<Mutex<Option<MediaError>>>,
    finished: Arc<AtomicBool>,
    generation: u64,
    worker: Option<JoinHandle<()>>,
    started: bool,
}

#[derive(Default)]
struct Prefetch {
    video: Option<Queued<VideoFrame>>,
    audio: Option<Queued<AudioChunk>>,
}

impl Media {
    /// Opens `location`, probes its streams and builds the decoders.
    pub fn open(location: impl Into<io::Location>) -> Result<Self, MediaError> {
        Self::open_inner(location.into(), None)
    }

    /// Opens a remote location with a specific HTTP cache budget. Local files
    /// retain their existing source behavior.
    pub fn open_with_cache_bytes(location: impl Into<io::Location>, cache_bytes: u64) -> Result<Self, MediaError> {
        Self::open_inner(location.into(), Some(cache_bytes))
    }

    fn open_inner(location: io::Location, cache_bytes: Option<u64>) -> Result<Self, MediaError> {
        crate::init()?;
        let remote = location.is_remote();
        let Opened {
            engine,
            info,
            cover,
            stats,
        } = match cache_bytes {
            Some(cache_bytes) => crate::backend::open_with_cache_bytes(&location, cache_bytes)?,
            None => crate::backend::open(&location)?,
        };

        let (video_tx, video) = mpsc::sync_channel(VIDEO_QUEUE);
        let (audio_tx, audio) = mpsc::sync_channel(AUDIO_QUEUE);
        let (commands, command_rx) = mpsc::channel();
        let error = Arc::new(Mutex::new(None));
        let finished = Arc::new(AtomicBool::new(false));

        let worker = {
            let error = Arc::clone(&error);
            let finished = Arc::clone(&finished);
            thread::Builder::new()
                .name("tmplay-decode".to_owned())
                .spawn(move || {
                    if let Err(failure) = engine.run(&command_rx, &video_tx, &audio_tx, &finished)
                        && let Ok(mut slot) = error.lock()
                    {
                        *slot = Some(failure);
                    }
                })
                .map_err(|error| MediaError::Worker {
                    message: error.to_string(),
                })?
        };

        Ok(Self {
            info,
            cover,
            stats,
            remote,
            prefetch: Mutex::new(Prefetch::default()),
            commands,
            video,
            audio,
            error,
            finished,
            generation: 0,
            worker: Some(worker),
            started: false,
        })
    }

    pub const fn info(&self) -> &MediaInfo {
        &self.info
    }

    /// A live, immutable snapshot of the source's transport statistics.
    pub fn stats(&self) -> io::IoStats {
        self.stats
            .as_ref()
            .map_or(io::IoStats::default(), |stats| stats.snapshot())
    }

    /// Transport statistics for non-local sources, without exposing local-file
    /// cache rows in the stats-for-nerds overlay.
    pub fn transport_stats(&self) -> Option<io::IoStats> {
        self.remote.then(|| self.stats())
    }

    /// Whether both decoder channels are empty. Items inspected here remain in
    /// `prefetch` and are returned by the next `video` or `audio` poll.
    pub fn drained(&self) -> bool {
        self.prefetch_video() && self.prefetch_audio()
    }

    /// Whether the container carries an attached picture the player can show.
    pub fn has_cover(&self) -> bool {
        self.cover.is_some()
    }

    /// Moves the decoded cover to the player, which owns the visualisation.
    pub fn take_cover(&mut self) -> Option<Frame> {
        self.cover.take()
    }

    /// Starts decoding at `target`, the layout's exact pixel rectangle, in
    /// RGB24 (the terminal's byte order).
    ///
    /// `with_audio` is false when the player has no device: the thread then
    /// drops the audio track entirely, because decoding samples nobody will
    /// play only fills a queue that nothing drains.
    pub fn start(&mut self, target: Size, with_audio: bool) -> Result<(), MediaError> {
        self.start_format(target, with_audio, PixelFormat::Rgb24)
    }

    /// Starts decoding at `target` in `format`, the byte order the surface
    /// uploads. A window asks for BGRA so its frames reach the renderer without
    /// a conversion pass (ADR 0013).
    pub fn start_format(&mut self, target: Size, with_audio: bool, format: PixelFormat) -> Result<(), MediaError> {
        if self.started {
            return Ok(());
        }
        self.commands
            .send(Command::Start {
                target,
                with_audio,
                format,
            })
            .map_err(|_| MediaError::Worker {
                message: "the decode thread stopped before playback began".to_owned(),
            })?;
        self.started = true;
        Ok(())
    }

    /// Seeks to `position`; queued pre-seek items are discarded by generation.
    pub fn seek(&mut self, position: Duration) {
        self.generation = self.generation.wrapping_add(1);
        self.finished.store(false, Ordering::SeqCst);
        let nanos = u64::try_from(position.as_nanos()).unwrap_or(u64::MAX);
        let _ = self.commands.send(Command::Seek {
            generation: self.generation,
            position_nanos: nanos,
        });
    }

    /// Changes the decoder's target rectangle without moving the demuxer.
    ///
    /// A resize is a new picture size, not a new position: audio keeps
    /// playing, and the frames already queued at the old size are dropped by
    /// the player's size check. The scaler is rebuilt for the new rectangle on
    /// the next decoded frame.
    pub fn set_target(&mut self, target: Size) {
        let _ = self.commands.send(Command::Target(target));
    }

    /// Polls the video queue, waiting at most `timeout` for an item.
    pub fn video(&self, timeout: Duration) -> Poll<VideoFrame> {
        if timeout.is_zero() {
            self.read_video(|| self.video.try_recv().map_err(ReadError::try_recv))
        } else {
            self.read_video(|| self.video.recv_timeout(timeout).map_err(ReadError::recv_timeout))
        }
    }

    /// Polls the audio queue, waiting at most `timeout` for a chunk.
    pub fn audio(&self, timeout: Duration) -> Poll<AudioChunk> {
        if timeout.is_zero() {
            self.read_audio(|| self.audio.try_recv().map_err(ReadError::try_recv))
        } else {
            self.read_audio(|| self.audio.recv_timeout(timeout).map_err(ReadError::recv_timeout))
        }
    }

    /// Whether the thread has demuxed every packet and queued the tail.
    ///
    /// A seek clears it. The thread stays alive at the end so a loop can seek
    /// without restarting the decoder.
    pub fn finished(&self) -> bool {
        self.finished.load(Ordering::SeqCst)
    }

    fn read_video<F>(&self, read: F) -> Poll<VideoFrame>
    where
        F: Fn() -> Result<Queued<VideoFrame>, ReadError>,
    {
        loop {
            if let Some(queued) = self.lock_prefetch().video.take() {
                if queued.generation == self.generation {
                    return Poll::Ready(queued.item);
                }
                continue;
            }
            match read() {
                Ok(queued) if queued.generation == self.generation => {
                    return Poll::Ready(queued.item);
                }
                // A frame from before the last seek is not part of this
                // playback any more.
                Ok(_) => {}
                Err(ReadError::Empty) => {
                    return self.failure().map_or(Poll::Empty, Poll::Failed);
                }
                Err(ReadError::End) => return Poll::Failed(self.stopped()),
            }
        }
    }

    fn read_audio<F>(&self, read: F) -> Poll<AudioChunk>
    where
        F: Fn() -> Result<Queued<AudioChunk>, ReadError>,
    {
        loop {
            if let Some(queued) = self.lock_prefetch().audio.take() {
                if queued.generation == self.generation {
                    return Poll::Ready(queued.item);
                }
                continue;
            }
            match read() {
                Ok(queued) if queued.generation == self.generation => {
                    return Poll::Ready(queued.item);
                }
                Ok(_) => {}
                Err(ReadError::Empty) => {
                    return self.failure().map_or(Poll::Empty, Poll::Failed);
                }
                Err(ReadError::End) => return Poll::Failed(self.stopped()),
            }
        }
    }

    fn lock_prefetch(&self) -> std::sync::MutexGuard<'_, Prefetch> {
        match self.prefetch.lock() {
            Ok(prefetch) => prefetch,
            Err(poison) => poison.into_inner(),
        }
    }

    fn prefetch_video(&self) -> bool {
        if self.lock_prefetch().video.is_some() {
            return false;
        }
        match self.video.try_recv() {
            Ok(queued) => {
                self.lock_prefetch().video = Some(queued);
                false
            }
            Err(TryRecvError::Empty) => true,
            Err(TryRecvError::Disconnected) => false,
        }
    }

    fn prefetch_audio(&self) -> bool {
        if self.lock_prefetch().audio.is_some() {
            return false;
        }
        match self.audio.try_recv() {
            Ok(queued) => {
                self.lock_prefetch().audio = Some(queued);
                false
            }
            Err(TryRecvError::Empty) => true,
            Err(TryRecvError::Disconnected) => false,
        }
    }

    fn failure(&self) -> Option<MediaError> {
        self.error.lock().ok().and_then(|slot| slot.clone())
    }

    /// The error to report when the channel closed without one.
    ///
    /// The thread only drops its senders by returning, and the player only
    /// asks that of it through `Drop`; a live playback that sees a closed
    /// channel has lost its worker (a panic, for example) and must fail rather
    /// than wait forever.
    fn stopped(&self) -> MediaError {
        self.failure().unwrap_or_else(|| MediaError::Worker {
            message: "the decode thread stopped".to_owned(),
        })
    }
}

impl Drop for Media {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Stop);
        if let Some(worker) = self.worker.take() {
            // A blocked send notices the stop within `SEND_POLL`.
            let _ = worker.join();
        }
    }
}

/// A queue item with the seek generation it belongs to.
pub(crate) struct Queued<T> {
    pub generation: u64,
    pub item: T,
}

/// The two ways a channel read can say "nothing now".
enum ReadError {
    Empty,
    End,
}

impl ReadError {
    fn try_recv(error: TryRecvError) -> Self {
        match error {
            TryRecvError::Empty => Self::Empty,
            TryRecvError::Disconnected => Self::End,
        }
    }

    fn recv_timeout(error: RecvTimeoutError) -> Self {
        match error {
            RecvTimeoutError::Timeout => Self::Empty,
            RecvTimeoutError::Disconnected => Self::End,
        }
    }
}

pub(crate) enum Command {
    Start {
        target: Size,
        with_audio: bool,
        format: PixelFormat,
    },
    Target(Size),
    Seek {
        generation: u64,
        position_nanos: u64,
    },
    Stop,
}

/// What a command made the decode thread do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    Continue,
    Seeked,
    Stop,
}

/// The decoded items waiting to be pushed to the player.
#[derive(Default)]
pub(crate) struct Queues {
    pub video: std::collections::VecDeque<VideoFrame>,
    pub audio: std::collections::VecDeque<AudioChunk>,
}

impl Queues {
    pub(crate) fn clear(&mut self) {
        self.video.clear();
        self.audio.clear();
    }
}

pub(crate) enum Sent {
    Item,
    Command(Command),
    Closed,
}

/// What flushing the decoded queues did.
pub(crate) enum Flushed {
    /// Every item that fits was sent.
    Sent,
    /// The player sent a command while a channel was full.
    Command(Command),
    /// The player dropped its receiver.
    Closed,
}

/// Pushes decoded items to the player, audio first.
///
/// A video frame that does not fit in its channel is kept at the head of the
/// queue and the call returns instead of blocking, as long as the queue is
/// below [`VIDEO_AHEAD`]. Returning lets the decoder keep demuxing and
/// delivering audio while the player holds a video frame; blocking here would
/// stop audio production and the audio master clock with it. Once the queue
/// reaches [`VIDEO_AHEAD`], the sender blocks on the channel so a paused player
/// still bounds memory.
pub(crate) fn send_queued(
    queue: &mut Queues,
    generation: u64,
    commands: &Receiver<Command>,
    video_tx: &SyncSender<Queued<VideoFrame>>,
    audio_tx: &SyncSender<Queued<AudioChunk>>,
) -> Flushed {
    loop {
        if let Some(chunk) = queue.audio.pop_front() {
            let queued = Queued {
                generation,
                item: chunk,
            };
            match send_item(audio_tx, commands, queued) {
                Sent::Item => continue,
                Sent::Closed => return Flushed::Closed,
                Sent::Command(command) => return Flushed::Command(command),
            }
        }
        if queue.video.is_empty() {
            return Flushed::Sent;
        }
        if queue.video.len() >= VIDEO_AHEAD {
            let Some(frame) = queue.video.pop_front() else {
                return Flushed::Sent;
            };
            let queued = Queued {
                generation,
                item: frame,
            };
            match send_item(video_tx, commands, queued) {
                Sent::Item => continue,
                Sent::Closed => return Flushed::Closed,
                Sent::Command(command) => return Flushed::Command(command),
            }
        }
        let Some(frame) = queue.video.pop_front() else {
            return Flushed::Sent;
        };
        let queued = Queued {
            generation,
            item: frame,
        };
        match video_tx.try_send(queued) {
            Ok(()) => continue,
            Err(TrySendError::Full(queued)) => {
                queue.video.push_front(queued.item);
                return Flushed::Sent;
            }
            Err(TrySendError::Disconnected(_)) => return Flushed::Closed,
        }
    }
}

/// Pushes one item to a bounded queue while watching the command channel, so
/// a full queue never hides a seek or a stop.
pub(crate) fn send_item<T>(channel: &SyncSender<T>, commands: &Receiver<Command>, item: T) -> Sent {
    let mut item = item;
    loop {
        match channel.try_send(item) {
            Ok(()) => return Sent::Item,
            Err(TrySendError::Full(returned)) => {
                item = returned;
                match commands.try_recv() {
                    Ok(command) => return Sent::Command(command),
                    Err(TryRecvError::Empty) => {}
                    Err(TryRecvError::Disconnected) => return Sent::Closed,
                }
                // The queue is the backpressure: wait for the player to make
                // room, checking the command channel on the way.
                thread::sleep(SEND_POLL);
            }
            Err(TrySendError::Disconnected(_)) => return Sent::Closed,
        }
    }
}

#[cfg(test)]
// A test may `expect` with a message; production code may not.
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    fn video(pts_nanos: u64) -> VideoFrame {
        let image = frame::Frame::new(Size::new(1, 1), PixelFormat::Rgb24, vec![0; 3]).expect("a one pixel frame");
        VideoFrame { pts_nanos, image }
    }

    fn audio(pts_nanos: u64) -> AudioChunk {
        AudioChunk {
            pts_nanos,
            samples: vec![0.0, 0.0],
        }
    }

    #[test]
    fn audio_keeps_flowing_while_the_video_channel_is_full() {
        let (video_tx, video_rx) = mpsc::sync_channel(1);
        let (audio_tx, audio_rx) = mpsc::sync_channel(4);
        let (_command_tx, command_rx) = mpsc::channel();
        // The player's video queue is full, holding the frame the decoder
        // cannot deliver yet.
        video_tx
            .send(Queued {
                generation: 0,
                item: video(0),
            })
            .expect("a prefill");
        let mut queue = Queues::default();
        queue.video.push_back(video(1));
        queue.audio.push_back(audio(10));

        let flushed = send_queued(&mut queue, 0, &command_rx, &video_tx, &audio_tx);

        assert!(matches!(flushed, Flushed::Sent), "the flush returns while video waits");
        assert_eq!(audio_rx.try_recv().expect("the audio chunk").item.pts_nanos, 10);
        assert_eq!(queue.video.len(), 1, "the video frame stays at the head");
        assert_eq!(queue.video.front().expect("the head").pts_nanos, 1);
        assert_eq!(video_rx.try_recv().expect("the prefilled frame").item.pts_nanos, 0);
    }

    #[test]
    fn a_full_video_queue_and_channel_block_but_still_take_a_command() {
        let (video_tx, _video_rx) = mpsc::sync_channel(1);
        let (audio_tx, _audio_rx) = mpsc::sync_channel(4);
        let (command_tx, command_rx) = mpsc::channel();
        video_tx
            .send(Queued {
                generation: 0,
                item: video(0),
            })
            .expect("a prefill");
        let mut queue = Queues::default();
        for index in 0..VIDEO_AHEAD {
            queue.video.push_back(video(index as u64 + 1));
        }
        command_tx.send(Command::Stop).expect("a stop command");

        let flushed = send_queued(&mut queue, 0, &command_rx, &video_tx, &audio_tx);

        assert!(matches!(flushed, Flushed::Command(Command::Stop)));
        assert_eq!(
            queue.video.len(),
            VIDEO_AHEAD - 1,
            "the blocked frame was taken for the command"
        );
    }
}
