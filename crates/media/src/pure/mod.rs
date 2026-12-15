//! The pure-Rust media backend (ADR 0014).
//!
//! Symphonia demuxes the container, `rusty_h264`, `rust_h265`, `fabric_av1`
//! and `rusty_vp9` decode the video packets (H.264, HEVC, AV1 and VP9),
//! Symphonia decodes most audio, `opus-decoder` handles Opus,
//! `filmcraft-ac3` decodes AC-3/E-AC-3 and is downmixed to stereo,
//! `yuv`/`pic-scale` convert and resize pictures, and `rubato` resamples audio
//! to the device rate. Container metadata that Symphonia drops (Matroska
//! colour, MP4 rotation) is read directly. No C toolchain or FFmpeg library is
//! involved.

mod audio;
mod metadata;
mod mkv;
mod video;

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};
use std::time::Duration;

use symphonia::core::codecs::CodecParameters;
use symphonia::core::codecs::audio::well_known::{CODEC_ID_AC3, CODEC_ID_EAC3};
use symphonia::core::codecs::video::well_known::CODEC_ID_VP9;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, Track, TrackFlags};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::{Time, TimeBase, Timestamp};

use crate::error::MediaError;
use crate::media::{AudioInfo, Command, Engine, MediaInfo, Opened, Queued, Queues, Sent, Step, VideoInfo, send_item};
use crate::rate::FrameRate;
use crate::types::{AudioChunk, VideoFrame};

use audio::AudioTrack;
use video::{VideoTiming, VideoTrack};

pub(crate) fn open(path: &Path) -> Result<Opened, MediaError> {
    let mut format = open_format(path)?;
    let tracks = format.tracks().to_vec();
    let video_choice = video_track(&tracks);
    let audio_choice = audio_track(&tracks);
    if video_choice.is_none() && audio_choice.is_none() {
        return Err(MediaError::no_stream(path));
    }

    let video = match &video_choice {
        Some((id, params, time_base)) => {
            let probe = probe_video(format.as_mut(), *id, *time_base)?;
            let rotation = metadata::mp4_rotation(path, *id);
            let hdr = metadata::hdr(metadata::mkv_colour(path, *id));
            let timeline = metadata::mp4_timeline(path, *id);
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
        Some((id, params, time_base, delay)) => {
            let mut supported = true;
            if matches!(params.codec, CODEC_ID_AC3 | CODEC_ID_EAC3) {
                supported = probe_ac3_supported(format.as_mut(), *id)?;
                if !supported && video.is_none() {
                    return Err(MediaError::codec_unavailable(audio::audio_codec_name(params.codec)));
                }
                // Reopen so playback starts at the beginning with the container's
                // original packet timestamps; seeking to zero drops Matroska's
                // negative encoder-delay timestamp on the first packet.
                format = open_format(path)?;
            }
            if !supported {
                // A video file with an audio profile this build cannot decode
                // still plays silently rather than refusing to open at all.
                None
            } else {
                match AudioTrack::new(*id, params, *time_base, *delay) {
                    Ok(track) => Some(track),
                    // A video file with an audio codec this build cannot decode still
                    // plays silently rather than refusing to open at all.
                    Err(MediaError::CodecUnavailable { .. }) if video.is_some() => None,
                    Err(error) => return Err(error),
                }
            }
        }
        None => None,
    };
    // Only an audio-only file can show the artwork; a real video has its own
    // picture and does not need a second pass over the file.
    let cover = if video.is_none() {
        crate::cover::load_lofty(path)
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
            path: path.to_path_buf(),
            format,
            video,
            audio,
            generation: 0,
            at_eof: false,
        }),
        info,
        cover,
    })
}

fn open_format(path: &Path) -> Result<Box<dyn FormatReader>, MediaError> {
    let file = File::open(path).map_err(|error| MediaError::Open {
        path: path.to_path_buf(),
        message: error.to_string(),
    })?;
    let source = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(extension) = path.extension().and_then(|extension| extension.to_str()) {
        hint.with_extension(extension);
    }
    symphonia::default::get_probe()
        .probe(&hint, source, FormatOptions::default(), MetadataOptions::default())
        .map_err(|error| MediaError::Open {
            path: path.to_path_buf(),
            message: error.to_string(),
        })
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

/// Reads the first AC-3/E-AC-3 packet to check for a tool `filmcraft-ac3`
/// refuses (E-AC-3 adaptive hybrid transform). The caller reopens the reader
/// afterwards so playback starts at the beginning.
fn probe_ac3_supported(format: &mut dyn FormatReader, track_id: u32) -> Result<bool, MediaError> {
    loop {
        match format.next_packet() {
            Ok(Some(packet)) if packet.track_id == track_id => return Ok(audio::ac3_supported(&packet.data)),
            Ok(Some(_)) => continue,
            Ok(None) => return Ok(true),
            Err(error) => {
                return Err(MediaError::Decode {
                    codec: "demuxer".to_owned(),
                    message: error.to_string(),
                });
            }
        }
    }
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
    path: PathBuf,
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
            if self.at_eof {
                self.format = open_format(&self.path)?;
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
            } else {
                let time = Time::try_from_nanos_u128(u128::from(position_nanos)).unwrap_or(Time::MAX);
                self.format
                    .seek(SeekMode::Accurate, SeekTo::Time { time, track_id: None })
                    .map_err(MediaError::seek)?;
            }
        } else if short_name == "matroska" {
            // Symphonia's Matroska seeker miscomputes cue timestamps after the
            // first cluster; the cue index picks a cluster and a virtual stream
            // reopens a fresh reader there.
            let opened = self.video.as_ref().and_then(|video| {
                let index = mkv::mkv_seek_index(&self.path, video.track_id)?;
                let keyframe = index.target_at_or_before(position_nanos)?;
                mkv::open_mkv_at_cluster(&self.path, keyframe.cluster_offset).ok()
            });
            if let Some(opened) = opened {
                self.format = opened.reader;
            } else {
                // No cue index or an unreadable cluster: restart from the
                // beginning and let the presentation floor drop earlier frames.
                self.format = open_format(&self.path)?;
            }
            self.at_eof = false;
        } else {
            if self.at_eof {
                self.format = open_format(&self.path)?;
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
        loop {
            if let Some(chunk) = queue.audio.pop_front() {
                let queued = Queued {
                    generation: self.generation,
                    item: chunk,
                };
                match send_item(audio_tx, commands, queued) {
                    Sent::Item => {}
                    Sent::Closed => return Ok(Step::Stop),
                    Sent::Command(command) => return self.handle(command, queue),
                }
                continue;
            }
            if let Some(frame) = queue.video.pop_front() {
                let queued = Queued {
                    generation: self.generation,
                    item: frame,
                };
                match send_item(video_tx, commands, queued) {
                    Sent::Item => {}
                    Sent::Closed => return Ok(Step::Stop),
                    Sent::Command(command) => return self.handle(command, queue),
                }
                continue;
            }
            return Ok(Step::Continue);
        }
    }
}
