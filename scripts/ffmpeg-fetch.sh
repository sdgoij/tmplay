#!/bin/sh
# Fetch the pinned FFmpeg build into target/ffmpeg-ci/.
#
# The pin in scripts/ffmpeg.pin is the one CI uses. The script is a no-op on a
# platform where pkg-config finds FFmpeg, when FFMPEG_DIR is already set, or
# when the tree is already unpacked, so it is safe to run on every build: the
# fast path is one directory test.
#
# In CI, `GITHUB_ENV`/`GITHUB_PATH` are present and the script exports
# FFMPEG_DIR and the tree's bin the way the old workflow step did. Locally it
# prints the path; the Justfile's discovery finds it from there.
set -eu

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)

# Only Windows links this prebuilt MSVC tree. A WSL checkout can see it under
# /mnt/c and must not link it.
case $(uname -s 2>/dev/null || true) in
    MINGW* | MSYS* | CYGWIN*) ;;
    *) exit 0 ;;
esac

if [ -n "${FFMPEG_DIR:-}" ]; then
    # CI before this script, or someone who chose a tree deliberately.
    exit 0
fi

pin=$root/scripts/ffmpeg.pin
url=$(sed -n 's/^url=//p' "$pin" | head -n 1)
sha256=$(sed -n 's/^sha256=//p' "$pin" | head -n 1)
if [ -z "$url" ] || [ -z "$sha256" ]; then
    echo "ffmpeg-fetch: scripts/ffmpeg.pin needs url and sha256" >&2
    exit 1
fi

name=${url##*/}
dir_name=${name%.zip}
cache=${TMPLAY_FFMPEG_CACHE:-$root/target/ffmpeg-ci}
if command -v cygpath >/dev/null 2>&1; then
    # CI may pass a Windows path; the extraction below is POSIX.
    cache=$(cygpath -u "$cache")
fi
dir=$cache/$dir_name

if [ -d "$dir/include" ] && [ -d "$dir/lib" ]; then
    exit 0
fi

native() {
    if command -v cygpath >/dev/null 2>&1; then
        cygpath -m "$1"
    else
        printf '%s\n' "$1"
    fi
}

mkdir -p "$cache"
zip=$cache/ffmpeg.zip

matches() {
    [ -f "$zip" ] && [ "$(sha256sum "$zip" | cut -d' ' -f1)" = "$sha256" ]
}

if ! matches; then
    echo "ffmpeg-fetch: downloading $url" >&2
    rm -f "$zip"
    if ! curl -fL --retry 3 --output "$zip" "$url"; then
        rm -f "$zip"
        if [ -n "$(sh "$root/scripts/ffmpeg-dir.sh")" ]; then
            # A local install is a documented fallback (README), so an offline
            # machine with one still builds.
            echo "ffmpeg-fetch: download failed; using the FFmpeg already found" >&2
            exit 0
        fi
        exit 1
    fi
    got=$(sha256sum "$zip" | cut -d' ' -f1)
    if [ "$got" != "$sha256" ]; then
        # An integrity failure is not a fallback: never link an unexpected tree.
        rm -f "$zip"
        echo "ffmpeg-fetch: checksum mismatch (expected $sha256, got $got)" >&2
        exit 1
    fi
fi

echo "ffmpeg-fetch: unpacking into $cache" >&2
rm -rf "$dir"
if command -v unzip >/dev/null 2>&1; then
    unzip -q -o "$zip" -d "$cache"
elif [ -x /c/Windows/System32/tar.exe ]; then
    /c/Windows/System32/tar.exe -xf "$zip" -C "$cache"
else
    echo "ffmpeg-fetch: needs unzip or C:\\Windows\\System32\\tar.exe" >&2
    exit 1
fi

if [ ! -d "$dir/include" ] || [ ! -d "$dir/lib" ]; then
    echo "ffmpeg-fetch: $dir_name has no include/ or lib/ after unpacking" >&2
    exit 1
fi

exported=$(native "$dir")
if [ -n "${GITHUB_ENV:-}" ]; then
    printf 'FFMPEG_DIR=%s\n' "$exported" >> "$GITHUB_ENV"
fi
if [ -n "${GITHUB_PATH:-}" ]; then
    printf '%s/bin\n' "$exported" >> "$GITHUB_PATH"
fi

echo "ffmpeg-fetch: $exported" >&2
