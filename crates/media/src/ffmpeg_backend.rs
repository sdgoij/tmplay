//! The linked-FFmpeg backend (ADR 003).
//!
//! Everything here owns FFmpeg contexts; the shared `media` module owns the
//! public wrapper, the bounded channels and the seek generations.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};

use ffmpeg::Packet;
use ffmpeg::format::context::{Input, StreamIo};
use ffmpeg_next as ffmpeg;
use io::Location;

use crate::audio::{AudioFilter, AudioTrack};
use crate::cover;
use crate::error::MediaError;
use crate::input::{self, Streams};
use crate::media::{
    AudioInfo, Command, Engine, Flushed, MediaInfo, Opened, Queued, Queues, SEND_POLL, Step, VideoInfo, send_queued,
};
use crate::types::{AudioChunk, IoSource, VideoFrame};
use crate::video::{VideoFilter, VideoTrack};

pub(crate) fn open(location: &Location) -> Result<Opened, MediaError> {
    let source = io::open(location).map_err(|error| MediaError::open(location, error))?;
    open_source(location, source)
}

pub(crate) fn open_with_cache_bytes(location: &Location, cache_bytes: u64) -> Result<Opened, MediaError> {
    let source = io::open_with_cache_bytes(location, cache_bytes).map_err(|error| MediaError::open(location, error))?;
    open_source(location, source)
}

fn open_source(location: &Location, source: IoSource) -> Result<Opened, MediaError> {
    let stats = source.stats_handle();
    let reopened = source.reopen();
    let input = input_from_source(source, location)?;
    let streams = input::probe(&input, location)?;
    // Only an audio-only file can show the artwork; a real video has its
    // own picture and does not need a second pass over the container.
    let cover = if cover::should_probe(location, streams.video.is_some()) {
        match reopened {
            Some(source) => input_from_source(source, location).ok().and_then(cover::load_attached),
            None => None,
        }
    } else {
        None
    };
    let (state, info) = State::new(input, streams)?;
    Ok(Opened {
        engine: Box::new(FfmpegEngine { state }),
        info,
        cover,
        stats,
    })
}

pub(crate) fn input_from_source(source: IoSource, location: &Location) -> Result<Input, MediaError> {
    // A manifest filename would make FFmpeg probe its own HLS demuxer. The
    // segment source already exposes the container bytes, so use its hint.
    let filename = source
        .content_hint()
        .map(|extension| format!("tmplay.{extension}"))
        .unwrap_or(location.display());
    let io = if source.is_seekable() {
        StreamIo::from_read_seek_with_capacity(source, 64 * 1024)
    } else {
        StreamIo::from_read_with_capacity(source, 64 * 1024)
    }
    .map_err(|error| MediaError::open(location, error))?;
    ffmpeg::format::input_from_stream(io, Some(filename.as_str()), None)
        .map_err(|error| MediaError::open(location, error))
}

struct FfmpegEngine {
    state: State,
}

impl Engine for FfmpegEngine {
    fn run(
        self: Box<Self>,
        commands: &Receiver<Command>,
        video_tx: &SyncSender<Queued<VideoFrame>>,
        audio_tx: &SyncSender<Queued<AudioChunk>>,
        finished: &AtomicBool,
    ) -> Result<(), MediaError> {
        drive(self.state, commands, video_tx, audio_tx, finished)
    }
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

/// The filters the decode thread owns.
///
/// A scaler and a resampler hold non-`Send` FFmpeg contexts, so they are built
/// on the decode thread rather than carried there inside a track.
struct Filters {
    video: VideoFilter,
    audio: AudioFilter,
}

impl Filters {
    fn new() -> Self {
        Self {
            video: VideoFilter::new(),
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
            match apply_pending(&mut state, &mut filters, commands, &mut queue)? {
                Step::Continue => {}
                Step::Seeked => continue 'playing,
                Step::Stop => return Ok(()),
            }
            if video_finished && audio_finished && produced == 0 && queue.video.is_empty() && queue.audio.is_empty() {
                break;
            }
            // A frame that did not fit stays queued above; give the player a
            // turn instead of spinning on the tail while its queue is full.
            if !queue.video.is_empty() {
                std::thread::sleep(SEND_POLL);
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
    match send_queued(queue, state.generation, commands, video_tx, audio_tx) {
        Flushed::Sent => Ok(Step::Continue),
        Flushed::Closed => Ok(Step::Stop),
        Flushed::Command(command) => handle(state, filters, queue, command),
    }
}
