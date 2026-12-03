#!/bin/sh
# Build and archive a release for a target (ADR 003).
#
# Usage: scripts/release.sh [--target <triple>] [tag]
#
# The tag names the archive. The binary reports the workspace version, so a tag
# is accepted when it is that version or a pre-release of it
# (`v0.1.0-preview.1` packages a `tmplay 0.1.0`); anything else writes nothing.
# Without an argument the workspace version is expected.
#
# The target defaults to this host's triple. A macOS target may be built on
# either macOS architecture, which is how the Intel runner also produces the
# arm64 archive; the archive is named after that triple.
#
# FFmpeg is linked into the executable by scripts/static-ffmpeg.sh on every
# host, so the archive ships no libraries and needs no libav packages. A macOS
# executable still loads Apple's system frameworks, which cannot be linked
# statically, but it no longer needs Homebrew's FFmpeg.
set -eu

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$root"

tag=""
target=""
while [ "$#" -gt 0 ]; do
    case $1 in
        --target)
            if [ "$#" -lt 2 ]; then
                echo "release: --target needs a triple" >&2
                exit 1
            fi
            target=$2
            shift
            ;;
        --*)
            echo "release: unknown option $1" >&2
            exit 1
            ;;
        *)
            if [ -n "$tag" ]; then
                echo "release: only one tag may be given" >&2
                exit 1
            fi
            tag=$1
            ;;
    esac
    shift
done

host=linux
case $(uname -s 2>/dev/null || true) in
    MINGW* | MSYS* | CYGWIN*) host=windows ;;
    Darwin*) host=macos ;;
esac
host_triple=$(rustc -vV 2>/dev/null | sed -n 's/^host: //p')
if [ -z "$host_triple" ]; then
    echo "release: rustc did not report a host triple" >&2
    exit 1
fi
if [ -z "$target" ]; then
    target=$host_triple
fi
if [ "$target" != "$host_triple" ]; then
    case "$host:$target" in
        macos:*-apple-darwin) ;;
        *)
            echo "release: $target cannot be built on $host_triple (only the macOS architectures cross-compile)" >&2
            exit 1
            ;;
    esac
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

sh scripts/static-ffmpeg.sh "$target"

# MSYS resolves `test -f tmplay` to `tmplay.exe`, so the file name cannot
# decide the platform; the host name does. `--target` puts the artefact under
# its triple whether or not it is the host's.
if [ "$host" = windows ]; then
    exe=target/$target/release/tmplay.exe
else
    exe=target/$target/release/tmplay
fi
if [ ! -f "$exe" ]; then
    echo "release: $exe was not built" >&2
    exit 1
fi

if [ "$target" = "$host_triple" ]; then
    got=$("$exe" --version)
    if [ "$got" != "tmplay $base" ]; then
        echo "release: --version says '$got', but the release is '$expected'" >&2
        echo "release: tag v$version or v$version-<prerelease> of this commit" >&2
        exit 1
    fi
else
    # A binary for another architecture cannot run here, so Cargo.toml's own
    # version is the witness. It is what `--version` reports, and the native
    # archives still run theirs.
    if [ "$version" != "$base" ]; then
        echo "release: Cargo.toml names $version, but the release is '$expected'" >&2
        exit 1
    fi
fi

name=tmplay-$expected-$target
stage=dist/$name
rm -rf "$stage"
mkdir -p "$stage"

cp "$exe" "$stage/"
cp LICENSE.md README.md packaging/NOTICE.md "$stage/"

prefix=$(sh "$root/scripts/ffmpeg-stage1.sh" prefix "$target")
for licence in COPYING.LGPLv2.1 COPYING.LGPLv3; do
    if [ ! -f "$prefix/$licence" ]; then
        echo "release: $prefix/$licence is missing from the static build" >&2
        exit 1
    fi
    cp "$prefix/$licence" "$stage/LICENSE-FFmpeg-$licence.txt"
done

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
