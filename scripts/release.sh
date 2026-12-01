#!/bin/sh
# Build and archive a release for this host (ADR 003).
#
# Usage: scripts/release.sh [--static|--dynamic] [tag]
#
# The tag names the archive. The binary reports the workspace version, so a tag
# is accepted when it is that version or a pre-release of it
# (`v0.1.0-preview.1` packages a `tmplay 0.1.0`); anything else writes nothing.
# Without an argument the workspace version is expected.
#
# Static is the default on Windows and Linux: FFmpeg is linked into the
# executable by scripts/static-ffmpeg.sh, so the archive ships no DLLs and
# needs no libav packages. Linux can still build the dynamic archive with
# `--dynamic`; Windows bundles the pinned DLLs then. macOS uses Homebrew's
# shared FFmpeg and has no static path (packaging/NOTICE.md).
set -eu

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$root"

static=""
tag=""
for arg in "$@"; do
    case $arg in
        --static) static=1 ;;
        --dynamic) static=0 ;;
        *)
            if [ -n "$tag" ]; then
                echo "release: only one tag may be given" >&2
                exit 1
            fi
            tag=$arg
            ;;
    esac
done

host=linux
case $(uname -s 2>/dev/null || true) in
    MINGW* | MSYS* | CYGWIN*) host=windows ;;
    Darwin*) host=macos ;;
esac
if [ -z "$static" ]; then
    case $host in
        macos) static=0 ;;
        *) static=1 ;;
    esac
fi
if [ "$static" = 1 ] && [ "$host" = macos ]; then
    echo "release: macOS builds against Homebrew FFmpeg; use --dynamic" >&2
    exit 1
fi

version=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
if [ -z "$version" ]; then
    echo "release: cannot read the workspace version from Cargo.toml" >&2
    exit 1
fi

# The binary carries the crate version, not the tag, so a pre-release tag is
# accepted when its base is the workspace version. Comparing the base still
# catches a tag on a commit that names a different version.
expected=${tag#v}
if [ -z "$expected" ]; then
    expected=$version
fi
base=${expected%%-*}

ffmpeg_bin=""
if [ "$static" = 1 ]; then
    sh scripts/static-ffmpeg.sh
else
    # The dynamic Windows build discovers the pinned FFmpeg itself, but the
    # binary needs its bin/ on PATH to load the DLLs when it is run below.
    if [ "$host" = windows ]; then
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
    sh scripts/cargo.sh build --release -p tmplay
fi

# MSYS resolves `test -f tmplay` to `tmplay.exe`, so the file name cannot
# decide the platform; the host name does.
if [ "$host" = windows ]; then
    exe=target/release/tmplay.exe
else
    exe=target/release/tmplay
fi
if [ ! -f "$exe" ]; then
    echo "release: $exe was not built" >&2
    exit 1
fi

got=$("$exe" --version)
if [ "$got" != "tmplay $base" ]; then
    echo "release: --version says '$got', but the release is '$expected'" >&2
    echo "release: tag v$version or v$version-<prerelease> of this commit" >&2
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

if [ "$static" = 1 ]; then
    prefix=${TMPLAY_FFMPEG_STATIC:-target/ffmpeg-static/prefix}
    for licence in COPYING.LGPLv2.1 COPYING.LGPLv3; do
        if [ ! -f "$prefix/$licence" ]; then
            echo "release: $prefix/$licence is missing from the static build" >&2
            exit 1
        fi
        cp "$prefix/$licence" "$stage/LICENSE-FFmpeg-$licence.txt"
    done
elif [ "$host" = windows ]; then
    if [ -z "$ffmpeg_bin" ]; then
        echo "release: the dynamic Windows archive needs the FFmpeg tree for its DLLs" >&2
        exit 1
    fi
    # Only the libraries the media crate links; avdevice and avfilter are not
    # enabled in the ffmpeg-next feature set.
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

if [ "$host" = windows ]; then
    archive=$name.zip
    rm -f "dist/$archive"
    /c/Windows/System32/tar.exe -a -c -f "dist/$archive" -C dist "$name"
else
    archive=$name.tar.gz
    rm -f "dist/$archive"
    tar -czf "dist/$archive" -C dist "$name"
fi

echo "release: $archive"
