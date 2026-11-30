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
