//! Links dav1d beside the FFmpeg static libraries.
//!
//! FFmpeg's `libavcodec.a` carries dav1d's wrapper (`libdav1d.o`), and
//! `ffmpeg-sys-next` links the prefix's five core libraries but not the
//! external ones — its external-library linking covers the build-from-source
//! path only. The prefix stages `libdav1d.a` into `lib/` next to the FFmpeg
//! archives (ADR 009), and the sys crate's own link search names that
//! directory, so one directive puts dav1d on every link that goes through
//! `media`.
//!
//! The archive is taken whole (`+whole-archive`) because GNU ld resolves
//! archives left to right: a build script's `-l` lands before the rlibs, so a
//! plain `-ldav1d` is scanned while nothing references dav1d yet and its
//! objects are dropped, leaving `libdav1d.o` from `ffmpeg_sys_next` with every
//! `dav1d_*` undefined. Including the whole archive defines them first, and
//! `--gc-sections` still drops what nothing uses.

fn main() {
    println!("cargo:rerun-if-env-changed=FFMPEG_DIR");
    // Only the linked-FFmpeg backend links the vendored dav1d (ADR 009, 0014).
    if std::env::var_os("CARGO_FEATURE_FFMPEG").is_some() {
        println!("cargo:rustc-link-lib=static:+whole-archive=dav1d");
    }
}
