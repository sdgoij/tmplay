# ADR 015 — macOS ships a `.app` bundle in a `.dmg` and Linux an AppImage

- Status: Accepted
- Date: 2026-12-15
- Related: `xtask/src/release.rs`, `crates/icon`, `packaging/linux/`,
  `.github/workflows/ci.yml`; ADRs 003, 014

## Context

The release archives were bare executables plus notices. On macOS a Mach-O
file opened from Finder starts under Terminal.app and the Dock shows the
generic executable icon; a GUI-capable player should be a Launch Services
bundle with its own icon and media document types. On Linux a single-file
AppImage is the closest equivalent to a macOS app: the binary, desktop entry
and icon in one executable, with no install step.

The tree has no committed image assets: the app icon is drawn by the
dependency-free `tmplay-icon` crate (integer geometry, ICO for Windows, RGBA
for X11). The packaging must reuse that drawing rather than introduce a second
copy or a binary asset.

## Decision

1. **macOS releases are a `tmplay-<version>-<target>.dmg`.** `cargo xtask
   release` stages the executable at `tmplay.app/Contents/MacOS/tmplay`, writes
   `Info.plist` (identifier `io.github.sdgoij.tmplay`, media document types,
   `APPL`, minimum macOS 11, `NSHighResolutionCapable`) and compiles
   `AppIcon.icns` from the ten `.iconset` PNGs (16–1024 with `@2x` pairs)
   rendered by `tmplay-icon::png` with `iconutil`. It ad-hoc signs the bundle
   when `codesign` is available; a signing refusal is a warning, not a failure.
   `hdiutil create -format UDZO` wraps the bundle, the notices and an
   `Applications` shortcut into the disk image and removes the staging tree.
2. **Linux releases also build `tmplay-<version>-<target>.AppImage`.** The
   AppImage is assembled from the same staged tree: `usr/bin/tmplay`, the
   desktop entry in `packaging/linux/tmplay.desktop` (also at the AppDir root),
   a 256×256 PNG from `tmplay-icon::png` (also at the root), the notices under
   `usr/share/doc`, and `packaging/linux/AppRun`. It is built when
   `appimagetool` comes from `APPIMAGETOOL` or `PATH`; without one the tar.gz
   still ships and the task says why. `ARCH` names the target architecture and
   `APPIMAGE_EXTRACT_AND_RUN=1` runs the tool without FUSE.
3. **CI supplies the tool.** Both Linux archive jobs (FFmpeg and pure) download
   `appimagetool-<arch>.AppImage` from the upstream continuous release, as
   winterm's package job does, so a tag always publishes the AppImage.
4. **`--pure` keeps the same packaging.** Pure archives stage the same
   `.app`/AppImage with `NOTICE-pure.md` and the `-pure` archive stem.
5. **`tmplay-icon` gains a dependency-free PNG encoder.** Stored DEFLATE
   blocks with CRC32 and Adler32 keep the crate build-script-safe; no
   compression crate or binary asset enters the tree.

## Consequences

Positive:

- Finder shows a real app with its own icon and media file associations; a
  user mounts the disk image and drags the bundle onto Applications.
- A Linux user downloads one executable that carries the desktop entry and
  icon and runs without installing.
- The same drawing feeds the Windows resource, the X11 icon, the macOS `.icns`
  and the Linux PNG.
- Pure and FFmpeg releases have identical packaging shapes.

Negative:

- `iconutil`, `codesign`, `hdiutil` and `appimagetool` are packaging-time
  tools; the first three ship with macOS, and `appimagetool` is a downloaded
  tool in CI.
- The AppImage is not built on a developer host without `appimagetool`; the
  tarball remains complete.
- The bundle is ad-hoc signed only; Gatekeeper still requires a Developer ID
  and notarization for a quarantined download.
- No AppStream metadata or Linux installer tree is added; the AppImage and
  tar are the release shapes.

## Alternatives considered

| Alternative | Why not |
|---|---|
| Commit an `.icns` and PNG icons | Binary assets with no readable source and a second copy of the drawing |
| A tar of the `.app` bundle | Not the macOS install gesture and it loses the drag-to-Applications shortcut; `hdiutil` is one call in the release task |
| `linuxdeploy` | The AppDir is already staged; appimagetool alone is fewer moving parts |
| Fail the release when `appimagetool` is missing | A contributor's host without the tool must still produce the tarball; CI provides it for tags |
