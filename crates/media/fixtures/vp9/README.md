# VP9 fixtures

Two 160×90, 10 fps, one-second VP9 clips generated once from FFmpeg's
synthetic `testsrc2` source. They are committed with the tests, not
downloaded, and no test looks for an `ffmpeg` executable. The local
FFmpeg's `libvpx-vp9` encoder made them. Keyframes are forced every five
frames so the seek case has a keyframe at 500 ms.

`vp9_8bit.mkv` is the baseline:

```
ffmpeg -hide_banner -loglevel error \
  -f lavfi -i "testsrc2=size=160x90:rate=10" \
  -t 1 -pix_fmt yuv420p -c:v libvpx-vp9 \
  -crf 30 -b:v 0 -g 5 -keyint_min 5 \
  -auto-alt-ref 0 -lag-in-frames 0 \
  crates/media/fixtures/vp9/vp9_8bit.mkv
```

SHA-256:

```
dc762a2229569951ff5accbd1b0b42faac30ca2749c2ef3c0088204fa38b4107  vp9_8bit.mkv
```

`vp9_10bit.mkv` is the same clip at `yuv420p10le`:

```
ffmpeg -hide_banner -loglevel error \
  -f lavfi -i "testsrc2=size=160x90:rate=10" \
  -t 1 -pix_fmt yuv420p10le -c:v libvpx-vp9 \
  -crf 30 -b:v 0 -g 5 -keyint_min 5 \
  -auto-alt-ref 0 -lag-in-frames 0 \
  crates/media/fixtures/vp9/vp9_10bit.mkv
```

SHA-256:

```
deb819e2dcf5808b437826521d0e60bf3624b2012710876365a185461a8d112e  vp9_10bit.mkv
```

Notes:

- `-auto-alt-ref 0 -lag-in-frames 0` disables hidden alt-ref frames and
  lookahead buffering, so every packet is a displayed frame and the clip
  produces exactly 10 frames. Without them libvpx-vp9 folds some frames
  into invisible alt-ref frames and the frame count drops.
- `-crf 30 -b:v 0` selects constant-quality mode at a fixed CRF.
- `nb_read_frames` is 10 for both files, packets are in PTS order, and
  the keyframe flags (`K__`) land at 0.0 s and 0.5 s; the container
  duration is 1.000 s.
