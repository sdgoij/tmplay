---
name: media-pipeline
description: Work on the in-process FFmpeg pipeline in tmplay. Use when adding a decode fixture, changing the demux/decode loop, debugging frame count, timing, rotation or seek accuracy, choosing a swscale/swresample format, or deciding whether a media test belongs in the gate.
---

# The media pipeline

`CONTRIBUTING.md` states the rules; this is the procedure. Decoding is
in-process through `ffmpeg-next` (ADR 003). There is no `ffmpeg`/`ffprobe`
child process, no rawvideo pipe and no external media binary.

## The shape

```text
crates/media
  input     ffmpeg::format::input(path), the streams and MediaInfo
  media     Media: one decode thread, two bounded queues, Poll reads
  video     VideoTrack (decoder) + VideoFilter (scaler, on the thread)
  audio     AudioTrack (decoder) + AudioFilter (resampler, on the thread)
  frames    VideoFrame { pts_nanos: u64, image: frame::Frame } -> player
            AudioChunk { pts_nanos, samples: Vec<f32> }     -> audio ring
```

The decode thread owns every `ffmpeg` context. The scaler
(`software::scaling::Context`) and the resampler (`software::resampling::Context`
plus its `ChannelLayout`) are **not** `Send`; keep them inside the thread, in
`VideoFilter`/`AudioFilter`, and move only the decoders and the demuxer into the
thread. Send owned data to the player; do not move a borrowed `ffmpeg::Frame`
across a thread boundary.

`Media::open` probes and builds the decoders on the calling thread, so a
missing file (5) or missing codec (4) is synchronous; `Media::start(target,
with_audio)` spawns the thread once the layout knows the pixel target.

## Reads

The player polls rather than blocks:

```rust
match media.video(Duration::ZERO) {
    Poll::Ready(frame) => ...,
    Poll::Empty => ...,        // the thread is alive, nothing queued
    Poll::Failed(error) => ..., // the thread reported and stopped
}
```

`Media::audio` is the same shape. `Media::finished()` means the demuxer reached
EOF and the tail is queued; the thread then waits for a `Seek` (loop) or `Stop`
(drop), so `--loop` never restarts a decoder. Every queued item carries a
seek generation; `Media` discards items from an older generation instead of
racing a drain after a seek.

## Probe

Open the container with `ffmpeg::format::input(path)` and read:

- `input.duration()` (in `AV_TIME_BASE` units) and the format metadata;
- each video stream's `parameters()` (width, height, pixel format),
  `time_base()`, `avg_frame_rate()`, `r_frame_rate()`, and the display-matrix
  or `rotate` metadata;
- each audio stream's `rate()`, `channels()`, `channel_layout()`, `format()`;
- `codec::decoder::find(codec_id)` before calling any decoder.

Rotation ±90° swaps the display width and height. The decoder's own output is
used as-is; no autorotate filter.

## Decode loop

One packet at a time, with the decoders drained after each:

```rust
loop {
    let packet = input.packets().next();       // None is EOF
    if let Some((stream, packet)) = packet {
        let returned = route(&mut state, stream.index(), packet)?;
        produced += state.video.drain(&mut filters.video, &mut queue.video)?;
        produced += state.audio.drain(&mut filters.audio, &mut queue.audio)?;
        if let Some(packet) = returned { ... } // EAGAIN: drain, then resend
    }
    push(queue, &mut player)?;                 // blocks on a full queue
}
```

`drain` loops `receive_frame` until `EAGAIN`, which means "send another packet",
not "end of stream". `send_eof` and the final drain are how the tail frames
leave the decoder; `AudioTrack` also flushes the resampler's delay. A missing
flush loses the last frames and can leak a delay. `VideoTrack::send` and
`AudioTrack::send` return the packet back when the decoder is full: hold it,
drain, and try again. A packet that is refused while the drain produced nothing
is `MediaError::Stalled`, so a broken decoder fails instead of spinning.

A full queue is the backpressure. Audio is pushed before video in each batch, so
a video frame never starves the audio ring; if the player is paused and stops
draining, both queues fill and the thread sleeps, which is the pause.

## Video

Build one `software::scaling::Context` per geometry:

```rust
Context::get(
    frame.format(), frame.width(), frame.height(),
    Pixel::RGB24, target_width, target_height,
    Flags::BILINEAR,
)?
```

`target_width`/`target_height` come from `frame::fit` and the terminal layout;
the encoder never rescales. Run the scaler into an output `ffmpeg::Frame`, then
copy its plane 0 into the owned `Vec<u8>`: the decoder reuses frame buffers, so
a pointer into the old frame is not stable across `receive_frame`. Copy row by
row honouring `stride(0)`; a stride wider than the row is normal.

Rotation is metadata, not decoder output. Scale to the *swapped* geometry when
the rotation is a quarter turn (the scaler cannot rotate), then call
`frame::Frame::rotated`. The final size must equal the layout's target; a
mismatch is an error, not a resize.

## Audio

Resample with `software::resampling::Context::get` to f32, **packed** stereo,
48 kHz. Do not assume packed input: a decoder hands out planar f32, s16 or s32
in different layouts. `swresample` converts layout, format and rate together,
and its output is the only shape the cpal callback sees (`audio::SAMPLE_RATE`
and `audio::CHANNELS`; `media` has its own copies, and `tmplay`'s tests keep
them equal).

`swr_convert_frame` needs an **allocated** output frame; an empty one is
rejected as `AVERROR_OUTPUT_CHANGED` ("Output changed"). Allocate with
`frame::Audio::new(Sample::F32(Type::Packed), frames, ChannelLayout::STEREO)`
and give it room: upsampling 44.1 kHz to 48 kHz yields more samples than the
input frame had. The flush path needs the same allocation.

An audio chunk's PTS is the timestamp of its first output sample. After a seek,
drop whole frames before the target and then the leading `frames_between`
samples of the straddling frame, so the first post-seek chunk starts at or
after the target rather than up to a chunk early.

## Seek

```text
input.seek(target_microseconds, ..target)?   // stream_index = -1 reads AV_TIME_BASE
video_decoder.flush(); audio_decoder.flush();
resampler = None                            // no pre-seek interpolation history
video: discard frames with pts < target
audio: skip samples before target to the exact output frame
```

`avformat_seek_file` with `stream_index = -1` reads its target in `AV_TIME_BASE`
(microseconds), **not** the stream's timebase. `seek_timestamp` converts
nanoseconds to microseconds with integer division. The range end keeps the
demuxer at or before the target; the floor does the rest.

The first frame after the target resets the clock base (the player uses the
first audio chunk when audio is the clock). Seeking is a command to the decode
thread, not a new thread and not a process restart; queued items from before
the seek are discarded by generation, and the player clears the device ring
with `Output::discard()`.

## Resize

`Media::set_target(Size)` changes the video filter's rectangle and nothing
else: no demux seek, no decoder flush, no audio change. Frames already queued
at the old size arrive first; the player drops any frame whose size is not the
layout's target, so the picture switches over within the queue depth. Do not
implement a resize as a seek: a seek flushes audio and would audibly restart
it, and the clock would need a rebase it does not need.

## Add a fixture and a test

1. Generate the fixture once from a synthetic source and commit it under
   `crates/media/fixtures/<case>/`. Pin its hash next to it. The test does not
   run a media binary.
2. Write the integration case against the linked decoder: frame count, width,
   height, pixel format, first-frame colour within tolerance, seek's first
   PTS, audio sample count and channel layout.
3. Mark a slow case `#[ignore]` with the reason; `just test-long` and CI's
   `Full tests` job run it.
4. Run:

   ```sh
   just test-crate media
   just test-crate media -- --ignored --nocapture
   ```

## Traps

- **`EAGAIN` is not EOF.** Loop `receive_frame` until it returns `EAGAIN`; flush
  with `send_eof` and a final receive loop. A refused `send_packet` returns the
  packet; hold it and drain, do not drop it.
- **`Send` is a type property.** `scaling::Context` and `ChannelLayout` are not
  `Send`; a struct that contains either is not `Send` even when the field is
  `None`. Keep them in thread-local filters.
- **Empty frames are not buffers.** `swr_convert_frame` rejects an unallocated
  output frame; allocate one (with slack for upsampling) in `run` and `flush`.
- **A seek target is in microseconds**, not the stream timebase, when the
  stream index is `-1`.
- **The timebase is per stream.** `frame.pts()` is in the stream's timebase;
  rescale to nanoseconds with that stream's `time_base`, not a global constant.
- **A copy after `receive_frame`.** The decoder reuses its frame buffers. Copy
  plane data before the next receive.
- **Planar versus packed audio.** `swresample` is the conversion; a hand-written
  interleave is where channel order and layout bugs live.
- **The scaler's source format changes.** Rebuild the scaler when the decoder's
  pixel format, the source size or the target geometry changes.
- **Seek flushes both decoders and the resampler.** A flush on video only leaves
  audio ahead of the new position.
- **A resize is not a seek.** `set_target` keeps the demuxer and audio where
  they are; the player drops the queued frames at the old size.
- **Rotation is metadata.** Read the display matrix or `rotate`; the decoder
  may not have applied it.
- **A rolling FFmpeg snapshot outruns the wrapper.** A nightly FFmpeg can add a
  side-data enum value before `ffmpeg-next` gates it for a release, and the
  wrapper's exhaustive match then fails to compile. The workspace enables
  `non-exhaustive-enums` for that case. Its wildcard arm panics on an unknown
  type, so `media` checks a side data's payload length first and only converts
  a known 36-byte display matrix.
- **AV1 decodes through vendored dav1d.** The pinned static FFmpeg enables
  `libdav1d` (ADR 009); building the prefix needs meson, ninja and pkg-config
  beside the C toolchain. The fixtures are `crates/media/fixtures/av1/`:
  8-bit, 10-bit and an HDR clip whose colour lives in the container, because
  SVT-AV1 writes only the matrix coefficients into the sequence header — the
  fixture README records both generation passes.
- **`unsafe` stays out of our code.** Use the safe wrapper. A direct
  `ffmpeg::ffi` call needs an ADR, a scoped allow and a `SAFETY:` note.
- **The build links one static FFmpeg.** The prefix is
  `target/ffmpeg-static/prefix`, named by `.cargo/config.toml`; `just
  static-fetch` installs it. A missing prefix is a build error, a codec missing
  at runtime is exit 4, and `--probe` prints the linked version.

## Verify

```sh
just test-crate media
just test-crate media -- --ignored
just test-long
```

A fixture that arrives from a download is not a fixture; generate it from a
synthetic source and commit it with its hash.
