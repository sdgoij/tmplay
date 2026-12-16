# ADR 012 — Preroll the first frame so picture and sound start together

- Status: Accepted
- Date: 2026-12-13
- Related: ADR 004 (audio is the master clock), ADR 011 (playback core)

## Context

An item with both a video stream and an audio device started out of sync by up
to a decode's worth of time. The first 1080p H.264 frame takes around 700 ms to
decode; the audio ring was topped up as soon as chunks arrived, so the device
began playing at once and the audio playhead — the master clock — was already
~700 ms ahead when the picture was born.

The decode thread is what makes this a scheduling problem rather than a timing
tweak. `media` demuxes and decodes on one thread whose audio queue is bounded
(eight chunks, about 200 ms). `Feed` tops up a 500 ms ring, and only a playing
device drains it. The thread therefore cannot reach the first video frame
faster than the device consumes audio, so merely delaying the *presentation* of
the frame would leave the sound ahead of it.

Earlier, the terminal dropped a frame that was already late; a fix showed a late
first frame within a bound instead, which removed the black screen but left the
offset. The window inherited the same behaviour from `playback::Core`.

## Decision

A video with a device `preroll`s. `Feed` holds decoded audio in memory instead
of queueing it, keeping the device silent and the audio playhead at the item's
start while the decoder works towards the first frame. When the first frame is
ready, `Feed::begin`:

1. Bases the master clock on the first held chunk's PTS, before the device can
   consume anything, so the first played samples are counted from the item's
   start.
2. Starts the device and moves the held buffer into the ring, in order, for as
   much as the ring accepts. A buffer larger than the ring drains over the next
   ticks without a gap.

The hold ends on the first of: a frame becoming ready, `PREROLL_MAX` (2 s of
audio) being buffered, or `PREROLL_DEADLINE` (2 s of wall time). The last two
bound both memory and the silence before an item whose video stream is failing
to decode. A seek clears the ring and holds the audio again: the first
post-seek frame is a decode away too, so the same rule applies at the new
position. The hold is armed once per item — the surfaces call `preroll` when
the item has both a picture and a device — and `begin_seek` re-arms it.

An audio-only item never prerolls (there is no picture to wait for), and a
video without a device has nothing to hold back. A device that fails mid-hold
drops the buffer and degrades to wall time, as before.

## Consequences

- The first frame and the first sample share the item's start on both surfaces,
  and the same holds after a seek: the picture and the sound land on the seek
  target together. The first-frame `LATE_LIMIT` is only a safety net for a
  genuinely slow decoder rather than the normal path.
- Startup is at most one video decode slower to produce sound: the device stays
  silent until the picture is ready. That is the intended trade — an item
  starts at its beginning, not partway through its audio.
- Memory grows by at most two seconds of stereo f32 (about 750 KiB) while an
  item starts.
- `ended` must not read as drained while audio is held or still draining; the
  feed reports the held buffer as buffered and refuses to be drained mid-hold.
- The terminal composes `Feed` and `Master` directly, so `Player` arms the
  preroll and ends it on the first frame as `Core` does. Both call the same
  `preroll`/`begin` rules.

## Alternatives considered

| Alternative | Why it loses |
|---|---|
| Split demux/decode into audio and video threads | A second thread removes the coupling but changes the decoder's threading model, its bounded queues and the ordering a seek relies on, for one startup edge case |
| Push the audio late by the measured decode time | Needs a measurement before playback and a sleep that reopens the desync whenever the decoder is slower or faster than the estimate |
| Sleep before queueing the first chunk | The decode thread still cannot make progress without audio being consumed; the audio queue would stall once it fills |
| Accept the offset and start the video at its own late position | The sound has already played the item's opening; a user hears the start twice or misses it, and the offset stays for every item |
| Pause the device instead of holding the samples | A paused device does not drain the ring, and the single decode thread then blocks on the audio queue before it reaches the frame |
