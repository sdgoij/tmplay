#!/bin/sh
# Run cargo with the discovered FFmpeg in the environment.
#
# The Justfile uses this instead of a bare `cargo` so a Windows checkout links
# the pinned tree under target/ffmpeg-ci/ and finds its DLLs with no exported
# variables. On a platform where pkg-config finds FFmpeg, ffmpeg-env.sh sets
# nothing and this is a plain `cargo`.
set -eu

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
TMPLAY_ROOT=$root
export TMPLAY_ROOT
. "$root/scripts/ffmpeg-env.sh"

exec cargo "$@"
