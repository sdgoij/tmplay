# HEVC fixtures

Two 160×90, 10 fps, one-second HEVC clips generated once from FFmpeg's
synthetic `testsrc2` source. They are committed with the tests, not
downloaded, and no test looks for an `ffmpeg` executable. The local
FFmpeg's `libx265` encoder made them. Keyframes are forced every five
frames so the seek case has a keyframe at 500 ms.

`hevc_8bit.mkv` is the baseline:

```
ffmpeg -hide_banner -loglevel error \
  -f lavfi -i "testsrc2=size=160x90:rate=10" \
  -t 1 -pix_fmt yuv420p -c:v libx265 \
  -x265-params "log-level=error" \
  -g 5 -keyint_min 5 -sc_threshold 0 -crf 30 \
  crates/media/fixtures/hevc/hevc_8bit.mkv
```

SHA-256:

```
ac584ba7cb768dd6035668a65f58c9872bc656e93f7314d2a74445d4d2024ceb  hevc_8bit.mkv
```

`hevc_10bit.mkv` is the same clip at `yuv420p10le`:

```
ffmpeg -hide_banner -loglevel error \
  -f lavfi -i "testsrc2=size=160x90:rate=10" \
  -t 1 -pix_fmt yuv420p10le -c:v libx265 \
  -x265-params "log-level=error" \
  -g 5 -keyint_min 5 -sc_threshold 0 -crf 30 \
  crates/media/fixtures/hevc/hevc_10bit.mkv
```

SHA-256:

```
bf672e820d9ac0044a0967d6849ac8e472e29bff7b87b7ee0c12290a840849f0  hevc_10bit.mkv
```

Notes:

- `libx265` prints its parameter banner to stderr; `log-level=error`
  keeps the generation quiet and does not affect the bitstream.
- x265 reorders packets when B-frames are used, so `ffprobe -show_packets`
  may list the non-keyframe packets out of PTS order. The keyframe flags
  (`K__`) land at 0.0 s and 0.5 s.
- `nb_read_frames` is 10 for both files, with a container duration of
  1.000 s.
