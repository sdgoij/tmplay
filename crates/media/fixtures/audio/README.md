# audio fixtures

The four files are the same one-second, 440 Hz sine at 22.05 kHz mono, encoded
once in each audio container the README claims. They exist for the audio-only
playback path: a file with no video stream still probes, decodes and resamples
to the device's 48 kHz stereo contract. Opus is defined at 48 kHz, so its probe
reports 48 kHz rather than the 22.05 kHz the sine was generated at.

`tone-ac3.mkv` and `tone-eac3.mkv` are the same one-second, 440 Hz sine at
48 kHz, encoded as stereo AC-3 and 5.1 E-AC-3 in Matroska. They cover the
pure-Rust AC-3/E-AC-3 decoder and the stereo downmix of a 5.1 source: AC-3
reports two channels, E-AC-3 reports six and must decode to stereo pairs at
48 kHz. The E-AC-3 fixture is 5.1 (side) as reported by its container.
`tone-eac3-aht.mkv` is the same 5.1 E-AC-3 sine encoded with the oxideav-ac3
adaptive hybrid transform encoder (384 kbps) and muxed to Matroska; it covers
decoding E-AC-3 AHT rather than skipping or muting the track.
`tone-aac51.m4a` is the same 5.1 sine encoded as AAC-LC (384 kbps) in M4A,
covering multichannel AAC decoding and stereo downmix.

They were generated once from FFmpeg's synthetic `sine` source and committed
with the tests; no test looks for an `ffmpeg` executable.

```
ffmpeg -hide_banner -loglevel error \
  -f lavfi -i "sine=frequency=440:sample_rate=22050:duration=1" \
  -ac 1 -c:a pcm_s16le tone.wav
ffmpeg -hide_banner -loglevel error -i tone.wav -c:a flac tone.flac
ffmpeg -hide_banner -loglevel error -i tone.wav -c:a libmp3lame -b:a 64k tone.mp3
ffmpeg -hide_banner -loglevel error -i tone.wav -c:a libopus -b:a 48k tone.ogg
ffmpeg -hide_banner -loglevel error \
  -f lavfi -i "sine=frequency=440:sample_rate=48000:duration=1" \
  -af "pan=5.1|FL=c0|FR=c0|FC=c0|LFE=c0|BL=c0|BR=c0,volume=0.1" \
  -c:a eac3 -b:a 384k tone-eac3.mkv
ffmpeg -hide_banner -loglevel error \
  -f lavfi -i "sine=frequency=440:sample_rate=48000:duration=1" \
  -af "volume=0.1" -ac 2 -c:a ac3 -b:a 192k tone-ac3.mkv
```

`tone-eac3-aht.mkv` was generated once from the same 5.1 sine through
`oxideav-ac3`'s `eac3::make_encoder_with_aht` encoder and remuxed to Matroska
with `ffmpeg -f eac3 -i tone-eac3-aht.eac3 -c copy tone-eac3-aht.mkv`.

```
ffmpeg -hide_banner -loglevel error \
  -f lavfi -i "sine=frequency=440:sample_rate=48000:duration=1" \
  -af "pan=5.1(side)|FL=c0|FR=c0|FC=c0|LFE=c0|SL=c0|SR=c0,volume=0.1" \
  -c:a aac -b:a 384k tone-aac51.m4a
```

`tone-cover.mp3` is the same MP3 with a 16x16 attached picture as its cover
art. It exists to prove that the player treats an `attached_pic` video stream
as artwork, not as a picture to play:

```
ffmpeg -hide_banner -loglevel error -f lavfi -i color=c=red:s=16x16 \
  -frames:v 1 cover.png
ffmpeg -hide_banner -loglevel error -i tone.mp3 -i cover.png \
  -map 0:a -map 1:v -c:a copy -c:v mjpeg -disposition:v attached_pic \
  -id3v2_version 3 -write_id3v1 0 tone-cover.mp3
```

`tone-cover-png.mp3` is the same MP3 with a 16x16 PNG cover instead. It exists
because the static FFmpeg is built without zlib, so its PNG decoder is absent;
the cover is decoded with the `image` crate. The test would fail if that path
reverted to FFmpeg:

```
ffmpeg -hide_banner -loglevel error -f lavfi -i color=c=blue:s=16x16 \
  -frames:v 1 cover-blue.png
ffmpeg -hide_banner -loglevel error -i tone.mp3 -i cover-blue.png \
  -map 0:a -map 1:v -c copy -disposition:v:0 attached_pic \
  -id3v2_version 3 tone-cover-png.mp3
```

SHA-256:

```
0705fc1fda8ae1dfbf16bdc0b71df527f9fe79992872b76592c97e8d6f471043  tone-ac3.mkv
cf5e3d33f173e39a1e1b80b2fa3774729b7a53a200bd87f494b31acc35b3bb3e  tone-aac51.m4a
29145404c047bdaf817a04660540b09d847afc24be3c0b94d6090ca5dfd82d5b  tone-eac3-aht.mkv
0d21141265a02a9614931ba93a617a721cbfa9e8306fe0ff87e2e7d13416ec4b  tone.flac
b2cddd3281672c22e19c54d549d5f5d75e720fb65f037fb162f2564cfd4ad5cb  tone-eac3.mkv
37ea9c059027a9e07a30a942f8551ee1389679f3f0cec046edc449ba829fab21  tone-cover.mp3
64debcb2b70c9d44ae31c252e6689fce48bfc8d876a22dfba5d469ee9445e35a  tone-cover-png.mp3
4d4fcb3a80ade59d76c5caab33a4b078e34a604a0f71087a48de5c479eee0659  tone.mp3
6878bb83b28edb764f541ffc7ed238ffab24519a71f485b0eac0f8515aa728a6  tone.ogg
ea0304e8d0e075cfb7f539e22109d0939a00d1ab551b6beede09421e38697180  tone.wav
```

`tone.mp3` starts at 26.122448 ms because LAME records its encoder delay
there. The decoder must shift the first frame past those skipped samples, which
is only possible when its packet timebase is the stream's own timebase.
