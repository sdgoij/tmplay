# testsrc fixture

`testsrc.mp4` is a 160×90, 10 fps, one-second H.264 clip generated once from
FFmpeg's synthetic `testsrc2` source. It is committed with the tests, not
downloaded, and no test looks for an `ffmpeg` executable.

```
ffmpeg -hide_banner -loglevel error \
  -f lavfi -i "testsrc2=size=160x90:rate=10" \
  -t 1 -pix_fmt yuv420p -c:v libx264 \
  -g 5 -keyint_min 5 -sc_threshold 0 -movflags +faststart \
  crates/media/fixtures/testsrc/testsrc.mp4
```

Keyframes are forced every five frames so the seek case has a keyframe at
500 ms.

SHA-256:

```
0bb8eb8c0126406a5fde45e1d04de8256730b01829b6cdda4b104e5a74d55339  testsrc.mp4
```

`rotated.mp4` is the same clip with a 90° counter-clockwise display matrix, so
the display geometry swaps to 90×160 and the player must turn each frame 270°
clockwise. It is a stream copy, made with:

```
ffmpeg -display_rotation 90 -i testsrc.mp4 -c copy rotated.mp4
```

SHA-256:

```
be87c7a07850117994fe24f3b0f0b0bedf4fa6a01c1d2a3e560cf5879a400dcb  rotated.mp4
```

`1080p30.mp4` is a 1920x1080, 30 fps, five-second H.264 clip (150 frames) for
the pipeline measurement in `crates/tmplay/tests/measure.rs`. It was generated
once with a local full FFmpeg, because the LGPL builds the project links do not
include an H.264 encoder:

```
ffmpeg -hide_banner -loglevel error \
  -f lavfi -i "testsrc2=size=1920x1080:rate=30" \
  -t 5 -pix_fmt yuv420p -c:v libx264 -preset veryfast -crf 30 \
  -g 30 -keyint_min 30 -sc_threshold 0 -movflags +faststart \
  crates/media/fixtures/testsrc/1080p30.mp4
```

Keyframes every 30 frames. SHA-256:

```
8cb1f1b4f47d25ddd82b31c7bdbf71c328b9970e8a35f051639e7feba7227319  1080p30.mp4
```
