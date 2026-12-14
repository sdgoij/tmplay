//! The playback: one decode thread, two bounded queues, and the commands that
//! steer it.
//!
//! Every FFmpeg context lives on the decode thread. The player sees owned
//! frames, owned audio chunks, and three states: an item, "not yet", or
//! "failed". A bounded queue is the backpressure: a full video queue stalls the
//! demuxer, and a full audio queue stalls it too, because audio is never
//! dropped (ADR 004).

use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use ffmpeg::Packet;
use ffmpeg::format::context::Input;
use ffmpeg_next as ffmpeg;
use frame::{Frame, PixelFormat, Rotation, Size};

use crate::audio::{AudioChunk, AudioFilter, AudioTrack};
use crate::error::MediaError;
use crate::input::{self, Streams};
use crate::rate::FrameRate;
use crate::video::{VideoFrame, VideoTrack};

/// Three frames is a frame's worth of decode ahead plus one to drop into.
const VIDEO_QUEUE: usize = 3;
/// Eight chunks is roughly 200 ms of audio decoded ahead of the device.
const AUDIO_QUEUE: usize = 8;
/// How often a blocked send re-checks the command channel.
const SEND_POLL: Duration = Duration::from_millis(20);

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
    commands: Sender<Command>,
    video: Receiver<Queued<VideoFrame>>,
    audio: Receiver<Queued<AudioChunk>>,
    error: Arc<Mutex<Option<MediaError>>>,
    finished: Arc<AtomicBool>,
    generation: u64,
    worker: Option<JoinHandle<()>>,
    started: bool,
}

impl Media {
    /// Opens `path`, probes its streams and builds the decoders.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, MediaError> {
        crate::init()?;
        let path = path.as_ref();
        let input = ffmpeg::format::input(path).map_err(|error| MediaError::open(path, error))?;
        let streams = input::probe(&input, path)?;
        // Only an audio-only file can show the artwork; a real video has its
        // own picture and does not need a second pass over the container.
        let cover = if streams.video.is_none() {
            crate::cover::load(path)
        } else {
            None
        };
        let (state, info) = State::new(input, streams)?;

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
                    if let Err(failure) = drive(state, &command_rx, &video_tx, &audio_tx, &finished)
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
struct Queued<T> {
    generation: u64,
    item: T,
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

enum Command {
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

/// The decode thread's context: everything FFmpeg owns.
struct State {
    input: Input,
    video: Option<VideoTrack>,
    audio: Option<AudioTrack>,
    generation: u64,
}

impl State {
    /// Builds the decoders and the metadata the player shows.
    ///
    /// The coded size is a decoder property, so the streams are consumed here
    /// and `MediaInfo` is filled from the constructed tracks.
    fn new(input: Input, streams: Streams) -> Result<(Self, MediaInfo), MediaError> {
        let duration = streams.duration;
        let video = match streams.video {
            Some(stream) => Some(VideoTrack::new(
                stream.index,
                stream.parameters,
                stream.time_base,
                stream.rate,
                stream.rotation,
            )?),
            None => None,
        };
        let audio = match streams.audio {
            Some(stream) => Some(AudioTrack::new(stream.index, stream.parameters, stream.time_base)?),
            None => None,
        };

        let info = MediaInfo {
            duration,
            video: video.as_ref().map(|track| {
                let coded = track.coded_size();
                let rotation = track.rotation();
                let (width, height) = if rotation.swaps_dimensions() {
                    (coded.height, coded.width)
                } else {
                    (coded.width, coded.height)
                };
                VideoInfo {
                    width,
                    height,
                    frame_rate: track.rate(),
                    rotation,
                    codec: track.codec(),
                    bit_depth: track.bit_depth(),
                    hdr: track.hdr(),
                }
            }),
            audio: audio.as_ref().map(|track| AudioInfo {
                rate: track.rate(),
                channels: track.channels(),
                codec: track.codec(),
            }),
        };

        Ok((
            Self {
                input,
                video,
                audio,
                generation: 0,
            },
            info,
        ))
    }

    /// The codec a stall is attributed to.
    fn codec(&self) -> &'static str {
        self.video
            .as_ref()
            .map(VideoTrack::codec)
            .or_else(|| self.audio.as_ref().map(AudioTrack::codec))
            .unwrap_or("media")
    }
}

/// What a command made the thread do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Continue,
    Seeked,
    Stop,
}

/// The filters the decode thread owns.
///
/// A scaler and a resampler hold non-`Send` FFmpeg contexts, so they are built
/// on the decode thread rather than carried there inside a track.
struct Filters {
    video: crate::video::VideoFilter,
    audio: AudioFilter,
}

impl Filters {
    fn new() -> Self {
        Self {
            video: crate::video::VideoFilter::new(),
            audio: AudioFilter::new(),
        }
    }

    /// Drops filter state that belongs to a position the playback left.
    fn reset(&mut self) {
        self.video.reset();
        self.audio.reset();
    }
}

fn drive(
    mut state: State,
    commands: &Receiver<Command>,
    video_tx: &SyncSender<Queued<VideoFrame>>,
    audio_tx: &SyncSender<Queued<AudioChunk>>,
    finished: &AtomicBool,
) -> Result<(), MediaError> {
    let mut queue = Queues::default();
    let mut filters = Filters::new();

    // Decoding cannot start before the layout supplies a target.
    let target = loop {
        match commands.recv() {
            Ok(Command::Start {
                target,
                with_audio,
                format,
            }) => {
                if !with_audio {
                    state.audio = None;
                }
                filters.video.set_format(format);
                break target;
            }
            Ok(Command::Stop) | Err(_) => return Ok(()),
            Ok(Command::Seek {
                generation,
                position_nanos,
            }) => {
                // A seek can arrive while the layout is still being computed;
                // it only needs the demuxer and the decoders.
                apply_seek(&mut state, &mut filters, generation, position_nanos)?;
            }
            // A target before the start is superseded by `Start`'s target.
            Ok(Command::Target(_)) => {}
        }
    };
    filters.video.set_target(target);

    'playing: loop {
        if apply_pending(&mut state, &mut filters, commands, &mut queue)? == Step::Stop {
            return Ok(());
        }

        // Hold at most one packet: a decoder that answers EAGAIN gets its
        // packet back after the drain below.
        let mut pending: Option<(usize, Packet)> = None;

        loop {
            if pending.is_none() {
                match read_packet(&mut state.input) {
                    Some(packet) => pending = Some(packet),
                    None => break,
                }
            }
            let Some((index, packet)) = pending.take() else {
                break;
            };

            let returned = route(&mut state, index, packet)?;
            let mut produced = drain_video(&mut state, &mut filters, &mut queue)?;
            if let Some(audio) = &mut state.audio {
                produced = produced.saturating_add(audio.drain(&mut filters.audio, &mut queue.audio)?);
            }
            if let Some(packet) = returned {
                if produced == 0 {
                    return Err(MediaError::Stalled {
                        codec: state.codec().to_owned(),
                    });
                }
                pending = Some((index, packet));
            }

            match send_queue(&mut state, &mut filters, &mut queue, commands, video_tx, audio_tx)? {
                Step::Continue => {}
                Step::Seeked => continue 'playing,
                Step::Stop => return Ok(()),
            }
            match apply_pending(&mut state, &mut filters, commands, &mut queue)? {
                Step::Continue => {}
                Step::Seeked => continue 'playing,
                Step::Stop => return Ok(()),
            }
        }

        // End of file: flush both decoders and push the tail.
        loop {
            let video_finished = finish_video(&mut state)?;
            let mut produced = drain_video(&mut state, &mut filters, &mut queue)?;
            let audio_finished = match &mut state.audio {
                Some(audio) => {
                    let accepted = audio.finish()?;
                    produced = produced.saturating_add(audio.drain(&mut filters.audio, &mut queue.audio)?);
                    accepted
                }
                None => true,
            };
            if !video_finished && produced == 0 {
                return Err(MediaError::Stalled {
                    codec: state.codec().to_owned(),
                });
            }

            match send_queue(&mut state, &mut filters, &mut queue, commands, video_tx, audio_tx)? {
                Step::Continue => {}
                Step::Seeked => continue 'playing,
                Step::Stop => return Ok(()),
            }
            if video_finished && audio_finished && produced == 0 {
                break;
            }
        }

        finished.store(true, Ordering::SeqCst);

        // Wait for a loop's seek or the player's stop. The thread must stay
        // alive: a seek after the end is how `--loop` restarts without a new
        // decoder.
        loop {
            match commands.recv() {
                Ok(Command::Seek {
                    generation,
                    position_nanos,
                }) => {
                    queue.clear();
                    apply_seek(&mut state, &mut filters, generation, position_nanos)?;
                    finished.store(false, Ordering::SeqCst);
                    continue 'playing;
                }
                Ok(Command::Stop) | Err(_) => return Ok(()),
                Ok(Command::Start { .. }) => {}
                // A resize at the end has no picture to redraw, but the next
                // loop's frames must use the new target.
                Ok(Command::Target(target)) => filters.video.set_target(target),
            }
        }
    }
}

fn read_packet(input: &mut Input) -> Option<(usize, Packet)> {
    input.packets().next().map(|(stream, packet)| (stream.index(), packet))
}

/// Sends one packet to the decoder that owns its stream.
///
/// A packet for a stream this playback ignores is dropped: the container may
/// carry subtitles or a second audio track.
fn route(state: &mut State, index: usize, packet: Packet) -> Result<Option<Packet>, MediaError> {
    if let Some(video) = &mut state.video
        && video.stream == index
    {
        return video.send(packet);
    }
    if let Some(audio) = state.audio.as_mut()
        && audio.stream == index
    {
        return audio.send(packet);
    }
    Ok(None)
}

/// Emits queued frames from the video decoder, or nothing for an audio-only
/// file.
fn drain_video(state: &mut State, filters: &mut Filters, queue: &mut Queues) -> Result<usize, MediaError> {
    match &mut state.video {
        Some(video) => video.drain(&mut filters.video, &mut queue.video),
        None => Ok(0),
    }
}

/// Signals end of stream to the video decoder; an absent track is finished.
fn finish_video(state: &mut State) -> Result<bool, MediaError> {
    match &mut state.video {
        Some(video) => video.finish(),
        None => Ok(true),
    }
}

/// Applies every queued command without blocking.
fn apply_pending(
    state: &mut State,
    filters: &mut Filters,
    commands: &Receiver<Command>,
    queue: &mut Queues,
) -> Result<Step, MediaError> {
    let mut step = Step::Continue;
    while let Ok(command) = commands.try_recv() {
        match handle(state, filters, queue, command)? {
            Step::Stop => return Ok(Step::Stop),
            Step::Seeked => step = Step::Seeked,
            Step::Continue => {}
        }
    }
    Ok(step)
}

fn handle(state: &mut State, filters: &mut Filters, queue: &mut Queues, command: Command) -> Result<Step, MediaError> {
    match command {
        Command::Stop => Ok(Step::Stop),
        Command::Target(target) => {
            filters.video.set_target(target);
            Ok(Step::Continue)
        }
        Command::Seek {
            generation,
            position_nanos,
        } => {
            queue.clear();
            apply_seek(state, filters, generation, position_nanos)?;
            Ok(Step::Seeked)
        }
        // The start command is consumed before the loop begins.
        Command::Start { .. } => Ok(Step::Continue),
    }
}

fn apply_seek(
    state: &mut State,
    filters: &mut Filters,
    generation: u64,
    position_nanos: u64,
) -> Result<(), MediaError> {
    let timestamp = input::seek_timestamp(position_nanos);
    // A negative stream index reads the target in AV_TIME_BASE; the range's
    // end keeps the demuxer at or before it (a backward keyframe seek).
    state.input.seek(timestamp, ..timestamp).map_err(MediaError::seek)?;
    if let Some(video) = &mut state.video {
        video.seek(position_nanos);
    }
    if let Some(audio) = &mut state.audio {
        audio.seek(position_nanos);
    }
    filters.reset();
    state.generation = generation;
    Ok(())
}

/// Pushes the decoded queues to the player, blocking on a full queue.
fn send_queue(
    state: &mut State,
    filters: &mut Filters,
    queue: &mut Queues,
    commands: &Receiver<Command>,
    video_tx: &SyncSender<Queued<VideoFrame>>,
    audio_tx: &SyncSender<Queued<AudioChunk>>,
) -> Result<Step, MediaError> {
    // Audio goes first: a video frame is large enough that the audio queue
    // would otherwise wait behind it on every packet.
    loop {
        if let Some(chunk) = queue.audio.pop_front() {
            let queued = Queued {
                generation: state.generation,
                item: chunk,
            };
            match send_item(audio_tx, commands, queued) {
                Sent::Item => {}
                Sent::Closed => return Ok(Step::Stop),
                // The item was already dropped: a command can only have
                // arrived when the queue was full, and every queued item is
                // stale after a seek or irrelevant after a stop.
                Sent::Command(command) => return handle(state, filters, queue, command),
            }
            continue;
        }
        if let Some(frame) = queue.video.pop_front() {
            let queued = Queued {
                generation: state.generation,
                item: frame,
            };
            match send_item(video_tx, commands, queued) {
                Sent::Item => {}
                Sent::Closed => return Ok(Step::Stop),
                Sent::Command(command) => return handle(state, filters, queue, command),
            }
            continue;
        }
        return Ok(Step::Continue);
    }
}

enum Sent {
    Item,
    Command(Command),
    Closed,
}

fn send_item<T>(channel: &SyncSender<T>, commands: &Receiver<Command>, item: T) -> Sent {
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

#[derive(Default)]
struct Queues {
    video: VecDeque<VideoFrame>,
    audio: VecDeque<AudioChunk>,
}

impl Queues {
    fn clear(&mut self) {
        self.video.clear();
        self.audio.clear();
    }
}
