# AV1 fixtures

Three 160×90, 10 fps, one-second AV1 clips generated once from FFmpeg's
synthetic `testsrc2` source. They are committed with the tests, not
downloaded, and no test looks for an `ffmpeg` executable. SVT-AV1 4.3.0 —
the local full FFmpeg's encoder — made them, because the LGPL builds the
project links do not include an AV1 encoder. Keyframes are forced every
five frames so the seek case has a keyframe at 500 ms.

`av1_8bit.mkv` is the baseline:

```
ffmpeg -hide_banner -loglevel error \
  -f lavfi -i "testsrc2=size=160x90:rate=10" \
  -t 1 -pix_fmt yuv420p -c:v libsvtav1 \
  -g 5 -keyint_min 5 -sc_threshold 0 \
  crates/media/fixtures/av1/av1_8bit.mkv
```

SHA-256:

```
d639afbeab00f554a10c926927214c011621ce38cebfb3a6d1b0659011e23b74  av1_8bit.mkv
```

`av1_10bit.mkv` is the same clip at `yuv420p10le`:

```
ffmpeg -hide_banner -loglevel error \
  -f lavfi -i "testsrc2=size=160x90:rate=10" \
  -t 1 -pix_fmt yuv420p10le -c:v libsvtav1 \
  -g 5 -keyint_min 5 -sc_threshold 0 \
  crates/media/fixtures/av1/av1_10bit.mkv
```

SHA-256:

```
8e3b430f58e7ebe11391917c6ce602044e8f4d68c12c8904e62a6ee169ec2c54  av1_10bit.mkv
```

`av1_hdr.mkv` is the 10-bit clip with BT.2020 primaries, the SMPTE ST 2084
transfer and a content light level of 1000/1000. SVT-AV1 4.3.0 writes only
the matrix coefficients into the AV1 sequence header — the primaries and
the transfer never reach the bitstream — so the colour description travels
in the container's Colour element instead. The first pass encodes with the
content light level, the second remuxes with the colour options, and that
is what a demuxer reports:

```
ffmpeg -hide_banner -loglevel error \
  -f lavfi -i "testsrc2=size=160x90:rate=10" \
  -t 1 -pix_fmt yuv420p10le \
  -color_primaries bt2020 -color_trc smpte2084 -colorspace bt2020nc \
  -c:v libsvtav1 \
  -svtav1-params "master-display=G(8500,39850)B(13250,920)R(34000,16000)WP(15635,16450)L(10000000,1):content-light=1000,1000" \
  -g 5 -keyint_min 5 -sc_threshold 0 \
  av1_hdr_raw.mkv
ffmpeg -hide_banner -loglevel error \
  -i av1_hdr_raw.mkv -c copy \
  -color_primaries bt2020 -color_trc smpte2084 -colorspace bt2020nc \
  crates/media/fixtures/av1/av1_hdr.mkv
```

SHA-256:

```
633d11534b311f281534b46acdbcd487ee54201c5f338adbb2eb08092ef7453a  av1_hdr.mkv
```