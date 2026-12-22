//! The pure-Rust media backend (ADR 0014).
//!
//! Symphonia demuxes the container, `rusty_h264`, `rust_h265`, `fabric_av1`
//! and `rusty_vp9` decode the video packets (H.264, HEVC, AV1 and VP9),
//! Symphonia decodes most audio, `rusty_aac` decodes AAC (mono through 7.1),
//! `opus-decoder` handles Opus, `oxideav-ac3` decodes AC-3/E-AC-3 (including
//! E-AC-3 adaptive hybrid transform) and downmixes it to stereo,
//! `yuv`/`pic-scale` convert and resize pictures, and `rubato` resamples audio
//! to the device rate. Container metadata that Symphonia drops (Matroska
//! colour, MP4 rotation) is read directly. No FFmpeg/media C build is involved;
//! ADR 018's TLS ring may use the host C compiler or assembler.

mod audio;
mod metadata;
mod mkv;
mod video;

use std::io::{Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};
use std::thread;
use std::time::Duration;

use symphonia::core::codecs::CodecParameters;
use symphonia::core::codecs::video::well_known::CODEC_ID_VP9;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, Track, TrackFlags};
use symphonia::core::io::{MediaSource as SymphoniaMediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::{Time, TimeBase, Timestamp};

use io as media_io;
use media_io::Location;

use crate::error::MediaError;
use crate::media::{
    AudioInfo, Command, Engine, Flushed, MediaInfo, Opened, Queued, Queues, SEND_POLL, Step, VideoInfo, send_queued,
};
use crate::rate::FrameRate;
use crate::types::{AudioChunk, IoSource, VideoFrame};

use audio::AudioTrack;
use video::{VideoTiming, VideoTrack};

pub(crate) struct SymphoniaSource(pub(crate) IoSource);

impl Read for SymphoniaSource {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buffer)
    }
}

impl Seek for SymphoniaSource {
    fn seek(&mut self, whence: SeekFrom) -> std::io::Result<u64> {
        self.0.seek(whence)
    }
}

impl SymphoniaMediaSource for SymphoniaSource {
    fn is_seekable(&self) -> bool {
        self.0.is_seekable()
    }

    fn byte_len(&self) -> Option<u64> {
        self.0.byte_len()
    }
}

fn reopen_handle(source: &Option<IoSource>) -> Option<IoSource> {
    source.as_ref().and_then(|source| source.reopen())
}

fn open_reopened_format(source: &Option<IoSource>, location: &Location) -> Result<Box<dyn FormatReader>, MediaError> {
    let Some(source) = reopen_handle(source) else {
        return Err(MediaError::open(location, "the media source cannot be reopened"));
    };
    open_format(source, location)
}

pub(crate) fn open(location: &Location) -> Result<Opened, MediaError> {
    let source = media_io::open(location).map_err(|error| MediaError::open(location, error))?;
    open_source(location, source)
}

pub(crate) fn open_with_cache_bytes(location: &Location, cache_bytes: u64) -> Result<Opened, MediaError> {
    let source =
        media_io::open_with_cache_bytes(location, cache_bytes).map_err(|error| MediaError::open(location, error))?;
    open_source(location, source)
}

fn open_source(location: &Location, source: IoSource) -> Result<Opened, MediaError> {
    if source.content_hint() == Some("ts") {
        return Err(MediaError::codec_unavailable("mpeg-ts"));
    }
    let stats = source.stats_handle();
    let reopen_source = source.reopen();
    let mut format = open_format(source, location)?;
    let tracks = format.tracks().to_vec();
    let video_choice = video_track(&tracks);
    let audio_choice = audio_track(&tracks);
    if video_choice.is_none() && audio_choice.is_none() {
        return Err(MediaError::no_stream(location));
    }

    let video = match &video_choice {
        Some((id, params, time_base)) => {
            let timeline = match reopen_handle(&reopen_source) {
                Some(source) => metadata::mp4_timeline(source, *id),
                None => None,
            };
            let timeline_rate = timeline.as_ref().and_then(metadata::Mp4Timeline::average_rate);
            let probe = if timeline_rate.is_some() && params.codec != CODEC_ID_VP9 {
                // VideoTrack already prefers the MP4 timeline's average rate.
                // Avoid reading the first packet solely to rediscover it; this
                // keeps a remote moov-at-tail probe bounded.
                format
                    .as_mut()
                    .seek(
                        SeekMode::Accurate,
                        SeekTo::Time {
                            time: Time::ZERO,
                            track_id: None,
                        },
                    )
                    .map_err(MediaError::seek)?;
                VideoProbe {
                    rate: timeline_rate,
                    first_packet: Vec::new(),
                }
            } else {
                probe_video(format.as_mut(), *id, *time_base)?
            };
            let rotation = match reopen_handle(&reopen_source) {
                Some(source) => metadata::mp4_rotation(source, *id),
                None => frame::Rotation::None,
            };
            let colour = match reopen_handle(&reopen_source) {
                Some(source) => metadata::mkv_colour(source, *id),
                None => None,
            };
            let hdr = metadata::hdr(colour);
            let vp9_bit_depth = if params.codec == CODEC_ID_VP9 {
                vp9_header_bit_depth(&probe.first_packet)
            } else {
                None
            };
            Some(VideoTrack::new(
                *id,
                params,
                *time_base,
                VideoTiming {
                    rate: probe.rate,
                    timeline,
                },
                vp9_bit_depth,
                rotation,
                hdr,
            )?)
        }
        None => None,
    };
    let audio = match &audio_choice {
        Some((id, params, time_base, delay)) => match AudioTrack::new(*id, params, *time_base, *delay) {
            Ok(track) => Some(track),
            // A video file with an audio codec this build cannot decode still
            // plays silently rather than refusing to open at all.
            Err(MediaError::CodecUnavailable { .. }) if video.is_some() => None,
            Err(error) => return Err(error),
        },
        None => None,
    };
    // Only an audio-only file can show the artwork; a real video has its own
    // picture and does not need a second pass over the file.
    let cover = if crate::cover::should_probe(location, video.is_some()) {
        match reopen_handle(&reopen_source) {
            Some(source) => crate::cover::load_lofty(source),
            None => None,
        }
    } else {
        None
    };

    let info = MediaInfo {
        duration: container_duration(format.as_ref()),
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

    Ok(Opened {
        engine: Box::new(PureEngine {
            location: location.clone(),
            reopen_source,
            format,
            video,
            audio,
            generation: 0,
            at_eof: false,
        }),
        info,
        cover,
        stats,
    })
}

fn open_format(source: IoSource, location: &Location) -> Result<Box<dyn FormatReader>, MediaError> {
    let mut hint = Hint::new();
    if let Some(extension) = source.content_hint() {
        hint.with_extension(extension);
    }
    let source = MediaSourceStream::new(Box::new(SymphoniaSource(source)), Default::default());
    symphonia::default::get_probe()
        .probe(&hint, source, FormatOptions::default(), MetadataOptions::default())
        .map_err(|error| MediaError::open(location, error))
}

fn container_duration(format: &dyn FormatReader) -> Option<Duration> {
    let info = format.media_info();
    let time_base = info.time_base?;
    let duration = info.duration?;
    let time = time_base.calc_duration(duration)?;
    let nanos = time.as_nanos();
    if nanos <= 0 {
        None
    } else {
        u64::try_from(nanos).ok().map(Duration::from_nanos)
    }
}

fn video_track(tracks: &[Track]) -> Option<(u32, symphonia::core::codecs::video::VideoCodecParameters, TimeBase)> {
    let matching = |track: &&Track| track.codec_params.as_ref().and_then(CodecParameters::video).is_some();
    let track = tracks
        .iter()
        .filter(matching)
        .find(|track| track.flags.contains(TrackFlags::DEFAULT))
        .or_else(|| tracks.iter().find(matching))?;
    let params = track.codec_params.as_ref()?.video()?.clone();
    Some((track.id, params, track.time_base.unwrap_or_default()))
}

fn audio_track(
    tracks: &[Track],
) -> Option<(
    u32,
    symphonia::core::codecs::audio::AudioCodecParameters,
    TimeBase,
    Option<u32>,
)> {
    let matching = |track: &&Track| track.codec_params.as_ref().and_then(CodecParameters::audio).is_some();
    let track = tracks
        .iter()
        .filter(matching)
        .find(|track| track.flags.contains(TrackFlags::DEFAULT))
        .or_else(|| tracks.iter().find(matching))?;
    let params = track.codec_params.as_ref()?.audio()?.clone();
    Some((track.id, params, track.time_base.unwrap_or_default(), track.delay))
}

/// What the first video packet reveals before playback starts: the frame rate
/// and the packet bytes (used to read VP9's bit depth at open).
struct VideoProbe {
    rate: Option<FrameRate>,
    first_packet: Vec<u8>,
}

/// Reads the first video packet's duration to learn the frame rate, keeps its
/// bytes for codec-specific probing, then rewinds the reader so playback starts
/// at the beginning.
fn probe_video(format: &mut dyn FormatReader, track_id: u32, time_base: TimeBase) -> Result<VideoProbe, MediaError> {
    let (duration, first_packet) = loop {
        match format.next_packet() {
            Ok(Some(packet)) if packet.track_id == track_id => break (packet.dur.get(), packet.data.to_vec()),
            Ok(Some(_)) => continue,
            Ok(None) => break (0, Vec::new()),
            Err(error) => {
                return Err(MediaError::Decode {
                    codec: "demuxer".to_owned(),
                    message: error.to_string(),
                });
            }
        }
    };
    format
        .seek(
            SeekMode::Accurate,
            SeekTo::Time {
                time: Time::ZERO,
                track_id: None,
            },
        )
        .map_err(MediaError::seek)?;
    let rate = if duration == 0 {
        None
    } else {
        let numerator = i64::from(time_base.denom.get());
        let Ok(duration) = i64::try_from(duration) else {
            return Ok(VideoProbe {
                rate: None,
                first_packet,
            });
        };
        let Some(denominator) = i64::from(time_base.numer.get()).checked_mul(duration) else {
            return Ok(VideoProbe {
                rate: None,
                first_packet,
            });
        };
        FrameRate::from_parts(numerator, denominator)
    };
    Ok(VideoProbe { rate, first_packet })
}

/// Reads the VP9 uncompressed header's bit depth from the first packet, falling
/// back to eight bits when it cannot be parsed.
fn vp9_header_bit_depth(packet: &[u8]) -> Option<u8> {
    let mut reader = rusty_vp9::BitReader::new(packet);
    rusty_vp9::parse_uncompressed_header(&mut reader, &[(0, 0); 8])
        .ok()
        .and_then(|header| u8::try_from(header.bit_depth).ok())
        .filter(|depth| matches!(depth, 8 | 10 | 12))
}

struct PureEngine {
    location: Location,
    reopen_source: Option<IoSource>,
    format: Box<dyn FormatReader>,
    video: Option<VideoTrack>,
    audio: Option<AudioTrack>,
    generation: u64,
    at_eof: bool,
}

impl Engine for PureEngine {
    fn run(
        self: Box<Self>,
        commands: &Receiver<Command>,
        video_tx: &SyncSender<Queued<VideoFrame>>,
        audio_tx: &SyncSender<Queued<AudioChunk>>,
        finished: &AtomicBool,
    ) -> Result<(), MediaError> {
        let mut this = *self;
        let mut queue = Queues::default();

        let target = loop {
            match commands.recv() {
                Ok(Command::Start {
                    target,
                    with_audio,
                    format,
                }) => {
                    if !with_audio {
                        this.audio = None;
                    }
                    if let Some(video) = &mut this.video {
                        video.set_format(format);
                    }
                    break target;
                }
                Ok(Command::Stop) | Err(_) => return Ok(()),
                Ok(Command::Seek {
                    generation,
                    position_nanos,
                }) => this.apply_seek(generation, position_nanos)?,
                Ok(Command::Target(_)) => {}
            }
        };
        if let Some(video) = &mut this.video {
            video.set_target(target);
        }

        'playing: loop {
            loop {
                if this.apply_pending(commands, &mut queue)? == Step::Stop {
                    return Ok(());
                }

                match this.format.next_packet() {
                    Ok(Some(packet)) => {
                        this.route(&packet, &mut queue)?;
                    }
                    Ok(None) => {
                        this.at_eof = true;
                        break;
                    }
                    Err(SymphoniaError::ResetRequired) => {
                        this.at_eof = true;
                        break;
                    }
                    Err(error) => {
                        return Err(MediaError::Decode {
                            codec: "demuxer".to_owned(),
                            message: error.to_string(),
                        });
                    }
                }

                match this.send_queue(commands, &mut queue, video_tx, audio_tx)? {
                    Step::Continue => {}
                    Step::Seeked => continue 'playing,
                    Step::Stop => return Ok(()),
                }
                match this.apply_pending(commands, &mut queue)? {
                    Step::Continue => {}
                    Step::Seeked => continue 'playing,
                    Step::Stop => return Ok(()),
                }
            }

            let mut flushed = false;
            loop {
                if !flushed {
                    if let Some(video) = &mut this.video {
                        video.finish(&mut queue.video)?;
                    }
                    if let Some(audio) = &mut this.audio {
                        audio.finish(&mut queue.audio)?;
                    }
                    flushed = true;
                }
                match this.send_queue(commands, &mut queue, video_tx, audio_tx)? {
                    Step::Continue => {}
                    Step::Seeked => continue 'playing,
                    Step::Stop => return Ok(()),
                }
                match this.apply_pending(commands, &mut queue)? {
                    Step::Continue => {}
                    Step::Seeked => continue 'playing,
                    Step::Stop => return Ok(()),
                }
                if queue.video.is_empty() && queue.audio.is_empty() {
                    break;
                }
                // A frame that did not fit stays queued above; give the player
                // a turn instead of spinning on the tail while its queue is
                // full.
                if !queue.video.is_empty() {
                    thread::sleep(SEND_POLL);
                }
            }

            finished.store(true, Ordering::SeqCst);

            loop {
                match commands.recv() {
                    Ok(Command::Seek {
                        generation,
                        position_nanos,
                    }) => {
                        queue.clear();
                        this.apply_seek(generation, position_nanos)?;
                        finished.store(false, Ordering::SeqCst);
                        continue 'playing;
                    }
                    Ok(Command::Stop) | Err(_) => return Ok(()),
                    Ok(Command::Start { .. }) => {}
                    Ok(Command::Target(target)) => {
                        if let Some(video) = &mut this.video {
                            video.set_target(target);
                        }
                    }
                }
            }
        }
    }
}

impl PureEngine {
    fn reopen_format(&self) -> Result<Box<dyn FormatReader>, MediaError> {
        open_reopened_format(&self.reopen_source, &self.location)
    }

    fn route(&mut self, packet: &symphonia::core::packet::Packet, queue: &mut Queues) -> Result<(), MediaError> {
        if let Some(video) = &mut self.video
            && packet.track_id == video.track_id
        {
            return video.send_packet(packet, &mut queue.video);
        }
        if let Some(audio) = &mut self.audio
            && packet.track_id == audio.track_id
        {
            return audio.send_packet(packet, &mut queue.audio);
        }
        Ok(())
    }

    fn apply_seek(&mut self, generation: u64, position_nanos: u64) -> Result<(), MediaError> {
        let short_name = self.format.format_info().short_name;
        if short_name == "isomp4" {
            // Symphonia's isomp4 reader drops its pending mdat atom when it reaches
            // EOF, so a later seek needs a fresh reader to read samples again.
            let reopened = self.at_eof;
            if reopened {
                self.format = self.reopen_format()?;
                self.at_eof = false;
            }
            // Symphonia's seek iterates stts decode timestamps and ignores stss,
            // so select the real sync sample ourselves and seek to its dts.
            let keyframe = self.video.as_ref().and_then(|video| {
                video
                    .mp4_keyframe_at_or_before(position_nanos)
                    .map(|keyframe| (video.track_id, keyframe))
            });
            if let Some((track_id, keyframe)) = keyframe
                && let Ok(ts) = Timestamp::try_from(keyframe.dts_ticks)
            {
                self.format
                    .seek(SeekMode::Accurate, SeekTo::Timestamp { ts, track_id })
                    .map_err(MediaError::seek)?;
            } else if !reopened {
                // Fragmented MP4 has no regular stts sample table. A fresh reader
                // plus the presentation floor is the reliable seek path; asking
                // Symphonia to seek before it has read a fragment can reach EOF.
                self.format = self.reopen_format()?;
                self.at_eof = false;
            }
        } else if short_name == "matroska" {
            // Symphonia's Matroska seeker miscomputes cue timestamps after the
            // first cluster; the cue index picks a cluster and a virtual stream
            // reopens a fresh reader there.
            let opened = self.video.as_ref().and_then(|video| {
                let index_source = reopen_handle(&self.reopen_source)?;
                let index = mkv::mkv_seek_index(index_source, video.track_id)?;
                let keyframe = index.target_at_or_before(position_nanos)?;
                let cluster_source = reopen_handle(&self.reopen_source)?;
                mkv::open_mkv_at_cluster(cluster_source, &self.location, keyframe.cluster_offset).ok()
            });
            if let Some(opened) = opened {
                self.format = opened.reader;
            } else {
                // No cue index or an unreadable cluster: restart from the
                // beginning and let the presentation floor drop earlier frames.
                self.format = self.reopen_format()?;
            }
            self.at_eof = false;
        } else {
            if self.at_eof {
                self.format = self.reopen_format()?;
                self.at_eof = false;
            }
            let time = Time::try_from_nanos_u128(u128::from(position_nanos)).unwrap_or(Time::MAX);
            self.format
                .seek(SeekMode::Accurate, SeekTo::Time { time, track_id: None })
                .map_err(MediaError::seek)?;
        }
        if let Some(video) = &mut self.video {
            video.seek(position_nanos);
        }
        if let Some(audio) = &mut self.audio {
            audio.seek(position_nanos);
        }
        self.generation = generation;
        Ok(())
    }

    fn apply_pending(&mut self, commands: &Receiver<Command>, queue: &mut Queues) -> Result<Step, MediaError> {
        let mut step = Step::Continue;
        while let Ok(command) = commands.try_recv() {
            match self.handle(command, queue)? {
                Step::Stop => return Ok(Step::Stop),
                Step::Seeked => step = Step::Seeked,
                Step::Continue => {}
            }
        }
        Ok(step)
    }

    fn handle(&mut self, command: Command, queue: &mut Queues) -> Result<Step, MediaError> {
        match command {
            Command::Stop => Ok(Step::Stop),
            Command::Target(target) => {
                if let Some(video) = &mut self.video {
                    video.set_target(target);
                }
                Ok(Step::Continue)
            }
            Command::Seek {
                generation,
                position_nanos,
            } => {
                queue.clear();
                self.apply_seek(generation, position_nanos)?;
                Ok(Step::Seeked)
            }
            Command::Start { .. } => Ok(Step::Continue),
        }
    }

    fn send_queue(
        &mut self,
        commands: &Receiver<Command>,
        queue: &mut Queues,
        video_tx: &SyncSender<Queued<VideoFrame>>,
        audio_tx: &SyncSender<Queued<AudioChunk>>,
    ) -> Result<Step, MediaError> {
        match send_queued(queue, self.generation, commands, video_tx, audio_tx) {
            Flushed::Sent => Ok(Step::Continue),
            Flushed::Closed => Ok(Step::Stop),
            Flushed::Command(command) => self.handle(command, queue),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    struct NoReopen(Cursor<Vec<u8>>);

    impl std::io::Read for NoReopen {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            std::io::Read::read(&mut self.0, buffer)
        }
    }

    impl std::io::Seek for NoReopen {
        fn seek(&mut self, whence: std::io::SeekFrom) -> std::io::Result<u64> {
            std::io::Seek::seek(&mut self.0, whence)
        }
    }

    impl media_io::MediaSource for NoReopen {
        fn byte_len(&self) -> Option<u64> {
            Some(0)
        }

        fn is_seekable(&self) -> bool {
            true
        }

        fn stats(&self) -> media_io::IoStats {
            media_io::IoStats::default()
        }

        fn reopen(&self) -> Option<IoSource> {
            None
        }
    }

    #[test]
    fn a_missing_reopen_handle_is_an_open_error() {
        let source: IoSource = Box::new(NoReopen(Cursor::new(Vec::new())));
        let reopen_source = source.reopen();
        let location = Location::from_path(std::path::Path::new("clip.mp4"));
        let error = match open_reopened_format(&reopen_source, &location) {
            Ok(_) => panic!("a missing reopen handle must not open a reader"),
            Err(error) => error,
        };
        assert!(
            matches!(&error, MediaError::Open { location: reported, .. } if reported == &location),
            "{error:?}"
        );
        assert!(error.to_string().contains("cannot be reopened"));
    }
}
