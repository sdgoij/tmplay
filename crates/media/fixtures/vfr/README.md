# VFR fixture

`vfr.mp4` is a 160×90, ten-frame H.264 clip with variable display durations
generated once from FFmpeg's synthetic `testsrc2` source. It is committed with
the tests, not downloaded, and no test looks for an `ffmpeg` executable.

```
ffmpeg -hide_banner -loglevel error \
  -f lavfi -i "testsrc2=size=160x90:rate=10" \
  -frames:v 10 \
  -vf "setpts='if(lt(N,5),N,5+2*(N-5))'" \
  -fps_mode vfr -pix_fmt yuv420p -c:v libx264 \
  -g 5 -keyint_min 5 -sc_threshold 0 -movflags +faststart \
  crates/media/fixtures/vfr/vfr.mp4
```

The source runs at 10 fps, so its timebase ticks are 100 ms. `setpts` leaves
the first five frames at ticks `0..5` (0–500 ms) and stretches the remaining
five to ticks `7, 9, 11, 13` (700, 900, 1100, 1300 ms). Keeping the expression
in integer ticks avoids a float division truncating 700 ms to 600 ms. The
keyframes land at 0 ms and 500 ms (`stss` sample numbers 1 and 6, in decode
order), so the seek case has a keyframe at 500 ms.

SHA-256:

```
1ae1932cbaceb8fe2fd635ebb7a850f7c154ba78e5ec25f862f7e4fcdbc66eb7  vfr.mp4
```

Notes:

- libx264's default B-frames are kept (`has_b_frames=2`), so the ten packets
  are in decode order but out of PTS order and the file carries a `ctts` atom.
- `stts` is `[(7, 1024), (2, 2048), (1, 1024)]` at `mdhd` timescale 10240
  (stream duration 1.200 s). `ctts` is version 0 with eight entries; the
  smallest composition offset is 2048 ticks (200 ms), which the edit list's
  `media_time` subtracts so the first display time is 0. The derived display
  times are 0, 100, 200, 300, 400, 500, 700, 900, 1100 and 1300 ms.
- ffprobe reports `avg_frame_rate=25/3` (ten frames over the 1.200 s `stts`
  duration); `mvhd`/`tkhd` and the edit list describe a 1.400 s presentation.
- Symphonia 0.6.1's isomp4 reader ignores `ctts` and `stss`: its packet
  timestamps are `stts` decode timestamps and its seeks land on decode order,
  which is why the pure backend needs the composition timing from this fixture
  mapped explicitly.
