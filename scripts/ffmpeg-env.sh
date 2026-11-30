#!/bin/sh
# Put the discovered FFmpeg into the environment for a linked build.
#
# Usage: . scripts/ffmpeg-env.sh [repo-root]
#
# A POSIX shell does not tell a sourced file its own path, so the caller passes
# the repository root (or accepts the current directory). The pre-commit hook
# and scripts/cargo.sh both pass it explicitly.
#
# A platform where pkg-config finds FFmpeg gets an empty answer, and this leaves
# FFMPEG_DIR unset so the system packages are used.
set -eu

root=${1:-$(pwd)}
dir=$(sh "$root/scripts/ffmpeg-dir.sh")

if [ -n "$dir" ]; then
    FFMPEG_DIR=$dir
    # PATH is a POSIX list even where the loader is Windows: a `C:/...` entry
    # would be split at the drive colon when the shell converts it for a
    # native child. FFMPEG_DIR itself stays native for Rust's PathBuf.
    if command -v cygpath >/dev/null 2>&1; then
        bin=$(cygpath -u "$dir")/bin
    else
        bin=$dir/bin
    fi
    PATH=$bin:$PATH
    export FFMPEG_DIR PATH
fi
