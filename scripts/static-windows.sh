#!/bin/sh
# Build tmplay for Windows with FFmpeg linked statically: no DLLs (ADR 003).
#
# Run this from an x64 Native Tools Command Prompt, or from a shell where
# vcvars64.bat has been called: FFmpeg's build needs INCLUDE and LIB from the
# MSVC and Windows SDK environments.
#
# FFmpeg is configured LGPL-only (no GPL, nonfree or version-3 components),
# built with `cl`, and staged by copying the `.lib` files and headers. `make
# install` is deliberately not used: FFmpeg's header-install rule passes a
# command line that Git's `sh` truncates on Windows. The Rust build then links
# the static `.lib`s through FFMPEG_DIR, with `+crt-static` so Rust and FFmpeg
# use the same static CRT.
#
# Set TMPLAY_FFMPEG_STATIC to reuse an already built prefix (CI cache or a
# manual build); the source steps are skipped then.
set -eu

case $(uname -s 2>/dev/null || true) in
    MINGW* | MSYS* | CYGWIN*) ;;
    *)
        echo "static-windows: a Windows host with Git Bash is required" >&2
        exit 1
        ;;
esac
if [ -z "${INCLUDE:-}" ] || [ -z "${LIB:-}" ]; then
    echo "static-windows: INCLUDE and LIB are unset; run from an x64 Native Tools Command Prompt" >&2
    exit 1
fi

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cache=${TMPLAY_FFMPEG_CACHE:-$root/target/ffmpeg-msvc}
src=$cache/src
prefix=${TMPLAY_FFMPEG_STATIC:-}
build_ffmpeg=1
if [ -n "$prefix" ]; then
    build_ffmpeg=0
else
    prefix=$cache/static
fi

native() {
    cygpath -m "$1"
}

pin=$root/scripts/ffmpeg-source.pin
url=$(sed -n 's/^url=//p' "$pin" | head -n 1)
branch=$(sed -n 's/^branch=//p' "$pin" | head -n 1)
commit=$(sed -n 's/^commit=//p' "$pin" | head -n 1)
if [ -z "$url" ] || [ -z "$branch" ]; then
    echo "static-windows: scripts/ffmpeg-source.pin needs url and branch" >&2
    exit 1
fi

if [ "$build_ffmpeg" = 1 ]; then
    mkdir -p "$cache"

    if [ ! -d "$src/.git" ]; then
        echo "static-windows: cloning $url ($branch)" >&2
        # Blobless, not shallow: the pin is a commit behind the branch tip, and
        # GitHub will not serve that commit by hash alone.
        git -c core.autocrlf=false clone --filter=blob:none --single-branch --branch "$branch" "$url" "$src"
    fi
    if [ -n "$commit" ]; then
        if ! git -C "$src" checkout --detach "$commit" >/dev/null 2>&1; then
            echo "static-windows: cannot check out $commit; remove $src and retry" >&2
            exit 1
        fi
    fi

    configure_flags="--toolchain=msvc --enable-static --disable-shared --disable-programs --disable-doc --disable-avdevice --disable-avfilter --disable-network --disable-autodetect --disable-gpl --disable-nonfree --disable-version3"
    prefix_native=$(native "$prefix")
    stamp=$cache/configure.stamp
    want="$configure_flags --prefix=$prefix_native"
    if [ ! -f "$stamp" ] || [ "$(cat "$stamp")" != "$want" ]; then
        (
            cd "$src"
            make distclean >/dev/null 2>&1 || true
            sh ./configure $configure_flags "--prefix=$prefix_native"
        )
        printf '%s' "$want" >"$stamp"
    fi

    echo "static-windows: building FFmpeg" >&2
    (cd "$src" && make -j"${JOBS:-8}")

    rm -rf "$prefix/include"
    mkdir -p "$prefix/lib"
    for lib in avcodec avformat avutil swscale swresample; do
        mkdir -p "$prefix/include/lib$lib"
        cp "$src/lib$lib/$lib.lib" "$prefix/lib/"
        cp "$src/lib$lib"/*.h "$prefix/include/lib$lib/"
    done
    cp "$src/COPYING.LGPLv2.1" "$src/COPYING.LGPLv3" "$prefix/" 2>/dev/null || true
fi

if [ ! -f "$prefix/lib/avcodec.lib" ] || [ ! -f "$prefix/include/libavutil/avutil.h" ]; then
    echo "static-windows: $prefix is missing the static FFmpeg prefix" >&2
    exit 1
fi

# The same system libraries the crate's own `build` path would link. They are
# named here because that path is not used (see the header comment).
FFMPEG_DIR=$(native "$prefix")
RUSTFLAGS="-C target-feature=+crt-static -C link-arg=ole32.lib -C link-arg=oleaut32.lib -C link-arg=gdi32.lib -C link-arg=user32.lib -C link-arg=vfw32.lib -C link-arg=strmiids.lib -C link-arg=bcrypt.lib -C link-arg=shlwapi.lib -C link-arg=shell32.lib"
export FFMPEG_DIR RUSTFLAGS

cd "$root"
cargo build --release -p tmplay

echo "static-windows: target/release/tmplay.exe links FFmpeg statically (prefix $FFMPEG_DIR)" >&2
