#!/bin/sh
# Print the FFmpeg prefix the linked build should use, or nothing.
#
# Precedence: an explicit FFMPEG_DIR, then the project's pinned CI tree under
# target/ffmpeg-ci/, then the usual Windows install. Every candidate must hold
# include/ and lib/. On a platform where pkg-config finds FFmpeg (Linux,
# macOS) nothing is printed and the caller leaves the environment alone.
#
# The printed path is native: `C:/...` on Windows, POSIX elsewhere. A `/c/...`
# path would not resolve in a native Rust `PathBuf`.
set -eu

if [ -n "${FFMPEG_DIR:-}" ]; then
    printf '%s\n' "$FFMPEG_DIR"
    exit 0
fi

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)

# The pinned tree is an MSVC build: a Linux or macOS host must not link it, even
# though a WSL checkout can see it under /mnt/c.
windows=0
if command -v cygpath >/dev/null 2>&1; then
    windows=1
else
    case $(uname -s 2>/dev/null || true) in
        MINGW* | MSYS* | CYGWIN*) windows=1 ;;
    esac
fi

native() {
    if command -v cygpath >/dev/null 2>&1; then
        cygpath -m "$1"
    else
        printf '%s\n' "$1"
    fi
}

if [ "$windows" = 1 ]; then
    # `current` first, then every pin in name order; the last valid one wins,
    # so a newer pin beside an old extraction is what gets linked.
    found=""
    for candidate in "$root"/target/ffmpeg-ci/current "$root"/target/ffmpeg-ci/ffmpeg-*; do
        if [ -d "$candidate/include" ] && [ -d "$candidate/lib" ]; then
            found=$candidate
        fi
    done

    if [ -n "$found" ]; then
        native "$found"
        exit 0
    fi

    if [ -d "/c/Program Files/ffmpeg/include" ] && [ -d "/c/Program Files/ffmpeg/lib" ]; then
        printf '%s\n' "C:/Program Files/ffmpeg"
        exit 0
    fi
fi
