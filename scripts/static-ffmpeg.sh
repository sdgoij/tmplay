#!/bin/sh
# Build tmplay with FFmpeg linked statically (ADR 003).
#
# Linux: a native gcc build; the executable needs no libav packages at runtime.
# Windows: an MSVC build; run from an x64 Native Tools Command Prompt, or a
# shell where vcvars64.bat has been called.
#
# FFmpeg is configured LGPL-only, built from the revision in
# `scripts/ffmpeg-source.pin`, and staged by copying the libraries and headers.
# `make install` is not used on Windows: FFmpeg's header-install rule passes a
# command line Git's `sh` truncates. Copying is uniform on both hosts.
#
# The prefix is `target/ffmpeg-static/prefix`. CI caches it under a key built
# from the pin and this script, so FFmpeg is built once per pin rather than once
# per run — the `stage1` idea from minixrs: an artifact keyed by its pinned
# inputs.
#
# `TMPLAY_FFMPEG_STATIC` reuses an existing prefix and skips the source steps.
set -eu

case $(uname -s 2>/dev/null || true) in
    MINGW* | MSYS* | CYGWIN*) host=windows ;;
    Linux*) host=linux ;;
    *)
        echo "static-ffmpeg: a Linux or Windows host is supported" >&2
        exit 1
        ;;
esac
if [ "$host" = windows ] && { [ -z "${INCLUDE:-}" ] || [ -z "${LIB:-}" ]; }; then
    echo "static-ffmpeg: INCLUDE and LIB are unset; run from an x64 Native Tools Command Prompt" >&2
    exit 1
fi
if [ "$host" = windows ]; then
    # Git for Windows installs its own `link.exe` (the hardlink helper) in
    # /usr/bin, and a shell started by Git's bash puts that directory ahead of
    # the MSVC one from vcvars. rustc trusts a developer environment and calls
    # `link.exe` by name, so the compiler's own directory has to come first or
    # every link runs the hardlink helper.
    compiler=$(command -v cl 2>/dev/null || true)
    if [ -n "$compiler" ]; then
        PATH=$(dirname "$compiler"):$PATH
        export PATH
    fi
fi

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cache=${TMPLAY_FFMPEG_CACHE:-$root/target/ffmpeg-static}
src=$cache/src
prefix=${TMPLAY_FFMPEG_STATIC:-$cache/prefix}

native() {
    if command -v cygpath >/dev/null 2>&1; then
        cygpath -m "$1"
    else
        printf '%s\n' "$1"
    fi
}

if [ "$host" = windows ]; then
    lib_name=avcodec.lib
else
    lib_name=libavcodec.a
fi
ready() {
    [ -f "$prefix/lib/$lib_name" ] && [ -f "$prefix/include/libavutil/avutil.h" ]
}

if [ -z "${TMPLAY_FFMPEG_STATIC:-}" ] && ! ready; then
    pin=$root/scripts/ffmpeg-source.pin
    url=$(sed -n 's/^url=//p' "$pin" | head -n 1)
    branch=$(sed -n 's/^branch=//p' "$pin" | head -n 1)
    commit=$(sed -n 's/^commit=//p' "$pin" | head -n 1)
    if [ -z "$url" ] || [ -z "$branch" ]; then
        echo "static-ffmpeg: scripts/ffmpeg-source.pin needs url and branch" >&2
        exit 1
    fi

    mkdir -p "$cache"
    if [ ! -d "$src/.git" ]; then
        echo "static-ffmpeg: cloning $url ($branch)" >&2
        # Blobless, not shallow: the pin is a commit behind the branch tip, and
        # GitHub will not serve that commit by hash alone.
        git -c core.autocrlf=false clone --filter=blob:none --single-branch --branch "$branch" "$url" "$src"
    fi
    if [ -n "$commit" ] && ! git -C "$src" checkout --detach "$commit" >/dev/null 2>&1; then
        echo "static-ffmpeg: cannot check out $commit; remove $src and retry" >&2
        exit 1
    fi

    configure_flags="--enable-static --disable-shared --enable-pic --disable-programs --disable-doc --disable-avdevice --disable-avfilter --disable-network --disable-autodetect --disable-gpl --disable-nonfree --disable-version3"
    (
        cd "$src"
        make distclean >/dev/null 2>&1 || true
        if [ "$host" = windows ]; then
            sh ./configure --toolchain=msvc $configure_flags "--prefix=$(native "$prefix")"
        else
            ./configure $configure_flags "--prefix=$(native "$prefix")"
        fi
    )
    echo "static-ffmpeg: building FFmpeg" >&2
    (cd "$src" && make -j"${JOBS:-8}")

    rm -rf "$prefix/include"
    mkdir -p "$prefix/lib"
    for lib in avcodec avformat avutil swscale swresample; do
        mkdir -p "$prefix/include/lib$lib"
        if [ "$host" = windows ]; then
            cp "$src/lib$lib/$lib.lib" "$prefix/lib/"
        else
            cp "$src/lib$lib/lib$lib.a" "$prefix/lib/"
        fi
        cp "$src/lib$lib"/*.h "$prefix/include/lib$lib/"
    done
    cp "$src/COPYING.LGPLv2.1" "$src/COPYING.LGPLv3" "$prefix/" 2>/dev/null || true

    # The sys crate bundles the archives into its rlib. A prefix rebuilt after a
    # configure change (PIC, flags) must not relink the old objects, so drop it
    # and let the build below regenerate the bindings and the bundle.
    cargo clean -p ffmpeg-sys-next >/dev/null 2>&1 || true
fi

if ! ready; then
    echo "static-ffmpeg: $prefix is missing the static FFmpeg prefix" >&2
    exit 1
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
    cargo build --release -p tmplay
else
    # `static-link` makes rustc request the prefix's archives as static libs;
    # otherwise `-lavcodec` resolves to a system `.so` that is searched first.
    cargo build --release -p tmplay --features static-link
fi

echo "static-ffmpeg: target/release/tmplay links FFmpeg statically (prefix $FFMPEG_DIR)" >&2
