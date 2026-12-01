#!/bin/sh
# Put the discovered FFmpeg into the environment for a linked build.
#
# Usage: . scripts/ffmpeg-env.sh
#
# The caller exports TMPLAY_ROOT (or is already at the repository root). The
# dot command does not pass arguments under every /bin/sh (dash takes the
# caller's positional parameters), so the root travels in a variable.
#
# A platform where pkg-config finds FFmpeg gets an empty answer, and this leaves
# FFMPEG_DIR unset so the system packages are used.
set -eu

root=${TMPLAY_ROOT:-$(pwd)}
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
