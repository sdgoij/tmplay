#!/bin/sh
# Build and archive a release for this host (ADR 003).
#
# Usage: scripts/release.sh [--static] [tag]
#
# With a tag such as `v0.1.0` the built binary's `--version` must match it, or
# nothing is written; without an argument the workspace version is expected.
#
# `--static` is Windows-only: it builds through scripts/static-windows.sh so
# FFmpeg is linked into tmplay.exe and the archive carries no DLLs. Without it
# the Windows build links the pinned shared tree and bundles those DLLs. Linux
# and macOS always link the system FFmpeg, which the distribution keeps
# (packaging/NOTICE.md).
set -eu

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$root"

static=0
tag=""
for arg in "$@"; do
    case $arg in
        --static) static=1 ;;
        *)
            if [ -n "$tag" ]; then
                echo "release: only one tag may be given" >&2
                exit 1
            fi
            tag=$arg
            ;;
    esac
done

expected=${tag#v}
if [ -z "$expected" ]; then
    expected=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
fi
if [ -z "$expected" ]; then
    echo "release: cannot read the workspace version from Cargo.toml" >&2
    exit 1
fi

# MSYS resolves `test -f tmplay` to `tmplay.exe`, so the file name cannot
# decide the platform; the host name does.
windows=0
case $(uname -s 2>/dev/null || true) in
    MINGW* | MSYS* | CYGWIN*) windows=1 ;;
esac
if [ "$static" = 1 ] && [ "$windows" = 0 ]; then
    echo "release: --static builds the Windows archive; use just vendored on this host" >&2
    exit 1
fi

# The shared Windows build discovers FFmpeg itself, but the binary needs its
# bin/ on PATH to load the DLLs when it is run below. The static build has no
# such requirement.
ffmpeg_bin=""
if [ "$static" = 0 ]; then
    ffmpeg=$(sh scripts/ffmpeg-dir.sh)
    if [ -n "$ffmpeg" ]; then
        if command -v cygpath >/dev/null 2>&1; then
            ffmpeg_bin=$(cygpath -u "$ffmpeg")/bin
        else
            ffmpeg_bin=$ffmpeg/bin
        fi
        PATH=$ffmpeg_bin:$PATH
        export PATH
    fi
fi

if [ "$static" = 1 ]; then
    sh scripts/static-windows.sh
else
    sh scripts/cargo.sh build --release -p tmplay
fi

if [ "$windows" = 1 ]; then
    exe=target/release/tmplay.exe
else
    exe=target/release/tmplay
fi
if [ ! -f "$exe" ]; then
    echo "release: $exe was not built" >&2
    exit 1
fi

got=$("$exe" --version)
if [ "$got" != "tmplay $expected" ]; then
    echo "release: --version says '$got', but the release is '$expected'" >&2
    echo "release: bump [workspace.package] version or tag the matching commit" >&2
    exit 1
fi

triple=$(rustc -vV | sed -n 's/^host: //p')
if [ -z "$triple" ]; then
    echo "release: rustc did not report a host triple" >&2
    exit 1
fi

name=tmplay-$expected-$triple
stage=dist/$name
rm -rf "$stage"
mkdir -p "$stage"

cp "$exe" "$stage/"
cp LICENSE.md README.md packaging/NOTICE.md "$stage/"

case $windows in
    1)
        if [ "$static" = 1 ]; then
            prefix=${TMPLAY_FFMPEG_STATIC:-target/ffmpeg-msvc/static}
            for licence in COPYING.LGPLv2.1 COPYING.LGPLv3; do
                if [ ! -f "$prefix/$licence" ]; then
                    echo "release: $prefix/$licence is missing from the static build" >&2
                    exit 1
                fi
                cp "$prefix/$licence" "$stage/LICENSE-FFmpeg-$licence.txt"
            done
        else
            if [ -z "$ffmpeg_bin" ]; then
                echo "release: the Windows archive needs the FFmpeg tree for its DLLs" >&2
                exit 1
            fi
            # Only the libraries the media crate links; avdevice and avfilter
            # are not enabled in the ffmpeg-next feature set.
            for lib in avcodec avformat avutil swscale swresample; do
                found=$(ls "$ffmpeg_bin"/$lib-*.dll 2>/dev/null | head -n 1)
                if [ -z "$found" ]; then
                    echo "release: $lib-*.dll is missing from $ffmpeg_bin" >&2
                    exit 1
                fi
                cp "$found" "$stage/"
            done
            if [ ! -f "$ffmpeg/LICENSE.txt" ]; then
                echo "release: $ffmpeg/LICENSE.txt is missing" >&2
                exit 1
            fi
            cp "$ffmpeg/LICENSE.txt" "$stage/LICENSE-FFmpeg.txt"
        fi
        ;;
esac

case $windows in
    1)
        archive=$name.zip
        rm -f "dist/$archive"
        /c/Windows/System32/tar.exe -a -c -f "dist/$archive" -C dist "$name"
        ;;
    *)
        archive=$name.tar.gz
        rm -f "dist/$archive"
        tar -czf "dist/$archive" -C dist "$name"
        ;;
esac

echo "release: $archive"
