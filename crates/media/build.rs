//! Links dav1d beside the FFmpeg static libraries.
//!
//! FFmpeg's `libavcodec.a` carries dav1d's wrapper (`libdav1d.o`), and
//! `ffmpeg-sys-next` links the prefix's five core libraries but not the
//! external ones — its external-library linking covers the build-from-source
//! path only. The prefix stages `libdav1d.a` into `lib/` next to the FFmpeg
//! archives (ADR 009), and the sys crate's own link search names that
//! directory, so one directive puts dav1d on every link that goes through
//! `media`: a build script's link directives ride to the final binary and
//! test, after the sys crate's own, so the static archives resolve left to
//! right.

fn main() {
    println!("cargo:rerun-if-env-changed=FFMPEG_DIR");
    println!("cargo:rustc-link-lib=static=dav1d");
}
