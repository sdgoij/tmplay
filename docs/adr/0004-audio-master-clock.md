# ADR 004 — Audio is the master clock; video follows

- Status: Accepted
- Date: 2026-11-30
- Related: ADR 003, ADR 001

## Context

Video and audio arrive from one demuxer with separate streams and separate
presentation timestamps. The player must decide which one defines "now". The
options are a monotonic clock, the video frame's presentation time, or the
audio device's playhead.

Audio is consumed by a device at a fixed rate and cannot be silently dropped
without an audible click. Video is a sequence of still frames and dropping one
is usually invisible. That asymmetry should decide the clock.

## Decision

- When audio is enabled and the file has an audio stream, the master clock is
  the frame count the audio callback has handed to the device, divided by the
  sample rate, plus the seek base.
- Without audio, the master clock is `Instant::now()` minus a paused base.
- Video frames are selected against the master clock:
  - wait while the next frame is more than half a frame interval ahead;
  - show when it is within the interval;
  - drop when it is more than 1.5 intervals behind and a newer frame is queued.
- If the audio and video positions differ by more than 50 ms, the audio clock
  wins. Video drops or repeats a frame; audio is never resampled, cut or
  stretched to catch up.
- Pause freezes the clock and pauses the device stream. Resume restores both
  bases. Seek sets the clock base to the target and restarts both decoders.
- A `Clock` trait with a monotonic implementation and a fake implementation is
  the test seam. No test sleeps to wait for a frame.

## Rationale

- **Audio errors are audible; a dropped frame is not.** Aligning to the device
  keeps the sound continuous, which is what a viewer notices first.
- **A wall clock drifts against the device.** Device clocks are not the system
  clock; a long file exposes the difference as lip-sync error.
- **Video timestamps are optional.** Rawvideo has no timestamps; a monotonic
  clock plus the decoder's frame index is simple, and the audio playhead is a
  better correction when audio exists.
- **Testability.** A fake clock makes "drop, show, wait" a pure decision with a
  table of cases, not a timing test.

## Consequences

Positive:

- A slow terminal sheds video frames and keeps audio intact.
- The scheduler is small and unit-testable.
- A missing audio device degrades to the monotonic clock with one warning.

Negative:

- Device latency is not the same as the audible position. The callback count
  lags by the device buffer; the plan's 50 ms correction absorbs a typical
  buffer, and `OutputCallbackInfo`'s timestamp is the refinement if a device is
  worse.
- A seek has to flush both decoders to stay aligned; the gap is visible but
  bounded.
- Pausing must coordinate the device, the ring and the clock, which is more
  state than a single "paused" flag.

## Alternatives considered

| Alternative | Why not |
|---|---|
| Video frame time is the clock | Audio gets dropped or repeated, which is the most audible failure |
| Monotonic clock only | Drifts against the audio device; long files lose lip sync |
| Resample audio to match video | Pitch and duration change; a correction becomes an artefact |
| Let the device pull and block the player | No policy for a slow terminal; the queue grows or the UI stalls |

## Amendment log

- 2026-11-30: M4 implemented the decision above. `audio::Playhead` is integer
  arithmetic over the callback's played-frame counter; `player::Clock` stays
  the pure wall clock and `player::pacer::decide` stays the pure video
  selection, which is the test seam ADR 004 asked for. There is no `Clock`
  trait object: the binary's `Master` enum switches between two concrete
  clocks, so the audio crate needs no dependency and the decision table is
  still tested without a device or a sleep.
- 2026-11-30: The seek path discards the ring (`Output::discard`) and stops
  accepting pre-seek chunks by generation, so the device cannot play the old
  position. Samples decoded before the target are skipped to the exact output
  frame, not to the whole chunk. The device may still have one buffer in flight;
  that is the bounded gap this ADR already accepts.
- 2026-11-30: Pause pauses the device stream and the wall clock, and stops
  draining the queue, so the bounded decode queues fill and the decode thread
  blocks; resume drains them and plays on. Mute zeroes the callback's buffer
  after it pops and counts, so a muted file still advances the audio clock.
- 2026-11-30: A device that fails after startup degrades to the wall clock,
  rebased at the current position, with one warning printed after the terminal
  is restored. It is never an exit failure. A repeated frame is not a
  correction: the last picture is already on screen, so the scheduler drops
  late frames and never re-sends one.
- 2026-12-02: An audio-only file keeps the device playhead as the master clock
  and drops the video stream entirely. The visualisation is not a clock source:
  it is drawn at `--fps` from the same chunks the ring receives, so a slow
  terminal cannot slow the audio. Without a device the analyser still consumes
  the decoder's chunks and the monotonic clock runs the screen, which is why
  `Media::start` keeps audio decoding for a file that has no video. The
  analysis (`audio::spectrum`) is the workspace's one float module, named in
  the crate that owns the device samples; the player receives only band
  levels and quantised wave samples.
- 2026-12-14: An audio stream can end before the container's duration (MP3
  frame rounding, resampler delay), and the playhead stops when its ring
  empties. Once the decoder is finished and the feed has drained, the master
  hands the tail over to the wall clock at its current position, so the last
  video frames and the nominal end still arrive; a seek with a healthy device
  returns to its playhead. Without the hand-over a file whose audio is even a
  few milliseconds short never reports ended and the queue stalls on it.
- 2026-12-16: The playhead only advances when the callback consumes a queued
  frame, so an audio underrun froze the clock. Because demux decode and both
  tracks share one thread, blocking that thread on a full video queue stopped
  audio production while the player held a pending frame, the ring dried and
  the frame waited on a clock that could no longer advance: the picture froze
  and the lag was permanent. `send_queued` now leaves a video frame queued and
  keeps demuxing audio until `VIDEO_AHEAD` frames are waiting, and the feed
  tops the ring to 500 ms instead of 150 ms (the ring itself still holds one
  second). The clock semantics are unchanged: no audio is cut, stretched or
  resampled.
- 2026-12-19: An ALSA XRUN after a long run or fast seeks was reported by
  cpal's error callback, and the callback latched it as a fatal device
  failure even though cpal's ALSA worker recovers an XRUN with `prepare()` and
  keeps the stream running. The callback now reports only errors that leave the
  stream stopped (`DeviceNotAvailable`, `BackendError`, `StreamInvalidated`,
  or another unrecovered failure); `Xrun`, `DeviceChanged` and
  `RealtimeDenied` are ignored so sound continues after a transient glitch.
