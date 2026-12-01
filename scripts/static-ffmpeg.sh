#!/bin/sh
# Build tmplay with FFmpeg linked statically (ADR 003).
#
# Usage: scripts/static-ffmpeg.sh [target]
#
# The target defaults to this host's triple. A macOS target may be built on
# either macOS architecture -- one SDK holds both slices -- which is how the
# Intel release runner also produces the arm64 archive.
#
# Linux: a native gcc build; the executable needs no libav packages at runtime.
# Windows: an MSVC build; run from an x64 Native Tools Command Prompt, or a
# shell where vcvars64.bat has been called.
# macOS: a native clang build. Apple ships no static libSystem, so the binary
# still loads the system frameworks; what it does not need is Homebrew's
# libav*.dylib set.
#
# The prefix itself comes from `scripts/ffmpeg-stage1.sh build`, which is reused
# when it is already in place. CI publishes that prefix once per pin and target
# as a release and fetches it, so this script is the local source build and the
# caller that links tmplay against whatever prefix is there.
#
# The prefix is `target/ffmpeg-static/prefix` for the host and
# `target/ffmpeg-static/prefix-<triple>` for a cross target; `TMPLAY_FFMPEG_CACHE`
# moves them and `TMPLAY_FFMPEG_STATIC` reuses one, never building.
set -eu

case $(uname -s 2>/dev/null || true) in
    MINGW* | MSYS* | CYGWIN*) host=windows ;;
    Linux*) host=linux ;;
    Darwin*) host=macos ;;
    *)
        echo "static-ffmpeg: a Linux, Windows or macOS host is supported" >&2
        exit 1
        ;;
esac

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)

# The same floor `scripts/ffmpeg-stage1.sh` builds the prefix with, so Rust's
# objects and FFmpeg's match; see the comment there.
if [ "$host" = macos ] && [ -z "${MACOSX_DEPLOYMENT_TARGET:-}" ]; then
    MACOSX_DEPLOYMENT_TARGET=11.0
    export MACOSX_DEPLOYMENT_TARGET
fi

host_triple() {
    found=$(rustc -vV 2>/dev/null | sed -n 's/^host: //p')
    if [ -z "$found" ]; then
        echo "static-ffmpeg: rustc did not report a host triple" >&2
        exit 1
    fi
    printf '%s\n' "$found"
}

target=$(host_triple)
if [ -n "${1:-}" ]; then
    target=$1
fi

if [ "$host" = windows ]; then
    lib_name=avcodec.lib
else
    lib_name=libavcodec.a
fi

native() {
    if command -v cygpath >/dev/null 2>&1; then
        cygpath -m "$1"
    else
        printf '%s\n' "$1"
    fi
}

# One home for the path: the stage1 script also decides where `fetch` installs
# and where `release.sh` looks for the licence texts.
prefix=$(sh "$root/scripts/ffmpeg-stage1.sh" prefix "$target")

ready() {
    [ -f "$prefix/lib/$lib_name" ] && [ -f "$prefix/include/libavutil/avutil.h" ]
}

if [ "$host" = windows ]; then
    if [ -z "${INCLUDE:-}" ] || [ -z "${LIB:-}" ]; then
        echo "static-ffmpeg: INCLUDE and LIB are unset; run from an x64 Native Tools Command Prompt" >&2
        exit 1
    fi
    . "$root/scripts/msvc-env.sh"
fi

if ! ready; then
    sh "$root/scripts/ffmpeg-stage1.sh" build "$target"
fi
if ! ready; then
    echo "static-ffmpeg: $prefix is missing the static FFmpeg prefix" >&2
    exit 1
fi

# A cross target needs its standard library; installing one is a no-op otherwise.
if [ "$target" != "$(host_triple)" ]; then
    case " $(rustup target list --installed 2>/dev/null || true) " in
        *" $target "*) ;;
        *)
            echo "static-ffmpeg: installing the $target standard library" >&2
            rustup target add "$target"
            ;;
    esac
fi

if [ "$host" = windows ]; then
    FFMPEG_DIR=$(native "$prefix")
    # The same system libraries the crate's own `build` path would link. They
    # are named here because that path is not used (see the header comment).
    # `+crt-static` matches FFmpeg's LIBCMT and makes the executable standalone.
    RUSTFLAGS="-C target-feature=+crt-static -C link-arg=ole32.lib -C link-arg=oleaut32.lib -C link-arg=gdi32.lib -C link-arg=user32.lib -C link-arg=vfw32.lib -C link-arg=strmiids.lib -C link-arg=bcrypt.lib -C link-arg=shlwapi.lib -C link-arg=shell32.lib"
    export FFMPEG_DIR RUSTFLAGS
else
    FFMPEG_DIR=$prefix
    export FFMPEG_DIR
fi

cd "$root"
if [ "$host" = windows ]; then
    cargo build --release -p tmplay --target "$target"
else
    # `static-link` makes rustc request the prefix's archives as static libs;
    # otherwise `-lavcodec` resolves to a system `.so` that is searched first.
    cargo build --release -p tmplay --target "$target" --features static-link
fi

echo "static-ffmpeg: tmplay for $target links FFmpeg statically (prefix $FFMPEG_DIR)" >&2
