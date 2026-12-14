# av fixture

`av.mp4` is a 160×90, 10 fps, one-second H.264 clip with one second of
44.1 kHz stereo AAC. The audio deliberately is not 48 kHz: the decoder must
resample it to the device's format, and a fixture already at 48 kHz would not
exercise `swresample`.

It is generated once from FFmpeg's synthetic sources and committed with the
tests; no test looks for an `ffmpeg` executable.

```
ffmpeg -hide_banner -loglevel error \
  -f lavfi -i "testsrc2=size=160x90:rate=10" \
  -f lavfi -i "sine=frequency=440:sample_rate=44100:duration=1" \
  -t 1 -pix_fmt yuv420p -c:v libx264 \
  -g 5 -keyint_min 5 -sc_threshold 0 -movflags +faststart \
  -c:a aac -b:a 64k -ac 2 -ar 44100 -shortest \
  crates/media/fixtures/av/av.mp4
```

`unsupported-audio.mkv` is a 160×90, 10 fps, one-second H.264 clip with DTS
audio. The pure-Rust build has no DTS decoder and skips the audio track to play
the video silently, while FFmpeg decodes both. It exists to pin that fallback:

```
ffmpeg -hide_banner -loglevel error \
  -f lavfi -i "testsrc2=size=160x90:rate=10" \
  -f lavfi -i "sine=frequency=440:sample_rate=48000:duration=1" \
  -t 1 -pix_fmt yuv420p -c:v libx264 \
  -g 5 -keyint_min 5 -sc_threshold 0 \
  -c:a dca -strict -2 -b:a 384k \
  crates/media/fixtures/av/unsupported-audio.mkv
```

SHA-256:

```
b53f7a391b4f9e8ce83a08614180c792ce5e474e53e5134c7b7d4030afb70b9a  av.mp4
cf8d70b7350bc8ad1953bafc9cb6c7bb767250afc73c4a788f859f4526a57d08  unsupported-audio.mkv
```
