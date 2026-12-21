# Architecture decision records

A decision that constrains future code lives here. The plan describes what is
being built; an ADR records why a boundary, a format or a dependency was chosen,
and what was rejected.

| ADR | Decision |
|---|---|
| [001](0001-workspace-layering.md) | The crate dependency ring and the "first real content" rule |
| [002](0002-one-home-per-type.md) | One home per type; re-export, never redefine |
| [003](0003-in-process-ffmpeg.md) | Decode in-process with linked FFmpeg; no sidecar binaries |
| [004](0004-audio-master-clock.md) | Audio is the master clock; video follows |
| [005](0005-terminal-detection.md) | Detect the graphics protocol by query; fall back in a fixed order |
| [006](0006-kitty-encoding.md) | The encoder's protocol subset and per-frame strategy |
| [007](0007-tmux-passthrough.md) | Wrap each APC in tmux's DCS passthrough; never guess a pane's terminal |
| [008](0008-audio-visualisation.md) | Analyse audio in `audio`, draw the visualisation in `player`, keep the float there |
| [009](0009-av1-dav1d.md) | AV1 decodes through vendored dav1d in the static build |
| [010](0010-gpui-front-end.md) | A GPUI window front end beside the terminal player |
| [011](0011-playback-core.md) | A playback core shared by both surfaces |
| [012](0012-av-start-alignment.md) | Preroll the first frame so picture and sound start together |
| [013](0013-window-frame-format.md) | Decode directly into the window's BGRA byte order |
| [014](0014-pure-rust-media-backend.md) | A pure-Rust media backend behind a build-time feature |
| [015](0015-macos-app-and-linux-appimage.md) | macOS ships a `.app` bundle in a `.dmg` and Linux an AppImage, from the drawn icon |
| [016](0016-sixel-fallback.md) | Sixel as the middle fallback, behind its own pure encoder (proposed) |
| [017](0017-explicit-protocol-requests.md) | Explicit protocol requests use independent capability confirmation |
| [018](0018-transport-and-stream-cache.md) | A unified transport layer and paged stream cache (proposed) |

A superseded ADR stays in the tree with its status changed; the replacement
names it. Do not silently edit an accepted decision: write the new one and link
both.
