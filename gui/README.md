# tmplay-gui (spike)

A GPUI front end for the same `media` and `frame` crates the terminal player
uses: the decoder is unchanged, and a window replaces the cell grid.

```sh
just gui                       # the committed fixture
just gui path/to/video.mkv     # your own file
```

It has a manifest of its own (`[workspace]` in `Cargo.toml`) and is excluded
from the root workspace, so neither `cargo build` at the root nor any CI job
sees GPUI. Promoting it to a real front end beside `tmplay` is an ADR, not a
directory move: it changes the ring.

What it does today: opens one file, decodes at the stream's own size, and shows
each frame when its timestamp arrives. No audio, no seek, no controls, no
resize handling (the image is letterboxed into whatever the window is).

Known gaps before it could replace anything:

- audio is not started (`Media::start(size, false)`); the player crate owns the
  audio master clock, so a real front end should use it rather than `Instant`
- frames are converted RGB24 → BGRA on the calling thread, and a
  `RenderImage::new` allocates each frame; a ring of reusable textures (or a
  custom element drawing a `wgpu` texture) is the way out
- no input, no OSD, no seek, no loop, no `--probe`/`--demo` parity
