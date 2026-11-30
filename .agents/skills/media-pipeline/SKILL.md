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
  input     ffmpeg::format::input(path)
  streams   video index + decoder, audio index + decoder
  thread    packets -> decoders -> swscale/swresample -> queues
  frames    VideoFrame { pts_nanos: u64, image: frame::Frame } -> player
            interleaved f32 stereo 48 kHz              -> audio ring
```

The decode thread owns every `ffmpeg` context. It sends plain owned data to the
player; do not move a borrowed `ffmpeg::Frame` across a thread boundary.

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

```rust
for (stream, packet) in input.packets() {
    match stream.index() {
        video_index => video_decoder.send_packet(&packet)?,
        audio_index => audio_decoder.send_packet(&packet)?,
        _ => {}
    }
    drain(&mut video_decoder, ...)?;
    drain(&mut audio_decoder, ...)?;
}
video_decoder.send_eof()?;
audio_decoder.send_eof()?;
drain(...)?;
```

`drain` loops `receive_frame` until `EAGAIN`, which means "send another packet",
not "end of stream". `send_eof` and the final drain are how the tail frames
leave the decoder. A missing flush loses the last frames and can leak a delay.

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

Resample with `software::resampling::Context::get` to f32, stereo, 48 kHz. Do
not assume packed samples: a decoder hands out planar f32, s16 or s32 in
different layouts. `swresample` converts layout, format and rate together, and
its output is the only shape the cpal callback sees.

## Seek

```text
input.seek(target_in_stream_timebase, AVSEEK_FLAG_BACKWARD)?
video_decoder.flush()?
audio_decoder.flush()?
decode and discard every frame with pts < target
```

The first frame after the target resets the clock base. Seeking is a command to
the decode thread, not a new thread and not a process restart.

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
  with `send_eof` and a final receive loop.
- **The timebase is per stream.** `frame.pts()` is in the stream's timebase;
  rescale to microseconds with that stream's `time_base`, not with a global
  constant.
- **A copy after `receive_frame`.** The decoder reuses its frame buffers. Copy
  plane data before the next receive.
- **Planar versus packed audio.** `swresample` is the conversion; a hand-written
  interleave is where channel order and layout bugs live.
- **The scaler's source format changes.** Rebuild the scaler when the decoder's
  pixel format or the target geometry changes.
- **Seek flushes both decoders.** A flush on video only leaves audio ahead of
  the new position.
- **Rotation is metadata.** Read the display matrix or `rotate`; the decoder
  may not have applied it.
- **A rolling FFmpeg snapshot outruns the wrapper.** A nightly FFmpeg can add a
  side-data enum value before `ffmpeg-next` gates it for a release, and the
  wrapper's exhaustive match then fails to compile. The workspace enables
  `non-exhaustive-enums` for that case. Its wildcard arm panics on an unknown
  type, so `media` checks a side data's payload length first and only converts
  a known 36-byte display matrix.
- **`unsafe` stays out of our code.** Use the safe wrapper. A direct
  `ffmpeg::ffi` call needs an ADR, a scoped allow and a `SAFETY:` note.
- **The build links FFmpeg.** A missing dev package is a build error; a codec
  missing at runtime is exit 4. `--probe` prints the linked version.

## Verify

```sh
just test-crate media
just test-crate media -- --ignored
just test-long
```

A fixture that arrives from a download is not a fixture; generate it from a
synthetic source and commit it with its hash.
