#!/bin/sh
# The static FFmpeg prefix: build it once, publish it, install it (ADR 003).
#
#   resolve  print `tag=` and `asset=` for the pinned commit and this host
#   prefix   print the directory the built or fetched prefix lives in
#   build    build the prefix for this host from scripts/ffmpeg-source.pin
#   pack     write target/ffmpeg-stage1/<asset> and SHA256SUMS from a built prefix
#   publish  create or update the release that carries them
#   fetch    install the published prefix for this pin and host
#
# FFmpeg is linked statically on Linux, Windows and macOS, and the prefix that
# makes that work is the expensive part of a release: a clone, a configure and a
# multi-minute build. Publishing it once per pin and host turns every later run
# into a download -- the `stage1` idea in minixrs, where an artifact keyed by
# its pinned inputs is built once and consumed everywhere else.
#
# The release is tagged by the things the asset depends on: the pin commit, the
# host triple and the build recipe,
# `ffmpeg-stage1-<commit>-<host>-r<recipe>`. A host whose release already exists
# skips the build, a moved pin publishes a new tag, and the prefix carries
# `.ffmpeg-stage1` so `fetch` can tell a published prefix from a local build of
# another pin.
#
#   TMPLAY_FFMPEG_CACHE        parent of src/ and prefix/ (target/ffmpeg-static)
#   TMPLAY_FFMPEG_STATIC       an existing prefix; `build` reuses it
#   TMPLAY_FFMPEG_STAGE1_BASE  a base URL holding <asset> and SHA256SUMS
set -eu

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$root"

pin=$root/scripts/ffmpeg-source.pin

# Part of the release name. Bump it when the configure flags or the staged
# files change: the pin alone does not describe those, so without it a run
# would fetch a prefix built by the recipe this script no longer uses.
recipe=1

case $(uname -s 2>/dev/null || true) in
    MINGW* | MSYS* | CYGWIN*) host=windows ;;
    Linux*) host=linux ;;
    Darwin*) host=macos ;;
    *)
        echo "ffmpeg-stage1: a Linux, Windows or macOS host is supported" >&2
        exit 1
        ;;
esac
if [ "$host" = windows ]; then
    lib_name=avcodec.lib
else
    lib_name=libavcodec.a
fi

native() {
    if command -v cygpath >/dev/null 2>&1; then
        cygpath -m "$1"
    else
        printf '%s\n' "$1"
    fi
}

# The reverse of `native`: a Windows path from the environment (`runner.temp` is
# `D:\a\_temp`) has to be POSIX before `mkdir`, a test or `tar` sees it. GNU tar
# reads the colon in `D:\...` as a remote host, so `-C D:\a\_temp/x` tries to
# connect to a machine called `D`.
posix() {
    if command -v cygpath >/dev/null 2>&1; then
        cygpath -u "$1"
    else
        printf '%s\n' "$1"
    fi
}

cache=$(posix "${TMPLAY_FFMPEG_CACHE:-$root/target/ffmpeg-static}")
src=$cache/src
prefix=$(posix "${TMPLAY_FFMPEG_STATIC:-$cache/prefix}")

# Pin what the archive will run on. Without this the minimum macOS follows the
# runner's SDK, so a release would quietly stop running on older systems when
# GitHub moves its Xcode. 11.0 is Apple silicon's floor, and x86_64 matches it.
if [ "$host" = macos ] && [ -z "${MACOSX_DEPLOYMENT_TARGET:-}" ]; then
    MACOSX_DEPLOYMENT_TARGET=11.0
    export MACOSX_DEPLOYMENT_TARGET
fi

ready() {
    [ -f "$prefix/lib/$lib_name" ] && [ -f "$prefix/include/libavutil/avutil.h" ]
}

pin_commit() {
    found=$(sed -n 's/^commit=//p' "$pin" | head -n 1)
    if [ -z "$found" ]; then
        echo "ffmpeg-stage1: $pin has no commit line" >&2
        exit 1
    fi
    printf '%s\n' "$found"
}

triple() {
    found=$(rustc -vV 2>/dev/null | sed -n 's/^host: //p')
    if [ -z "$found" ]; then
        echo "ffmpeg-stage1: rustc did not report a host triple" >&2
        exit 1
    fi
    printf '%s\n' "$found"
}

# Sets commit, url, branch, host_triple, tag and asset. The tag names the
# release; the asset names the tarball inside it, which unpacks as `prefix/`.
#
# An argument names another host, for a caller that has to know about a prefix
# it cannot build itself (`ci.yml` decides about the Windows one from Linux).
identity() {
    commit=$(pin_commit)
    url=$(sed -n 's/^url=//p' "$pin" | head -n 1)
    branch=$(sed -n 's/^branch=//p' "$pin" | head -n 1)
    if [ -n "${1:-}" ]; then
        host_triple=$1
    else
        host_triple=$(triple)
    fi
    tag=ffmpeg-stage1-$commit-$host_triple-r$recipe
    asset=ffmpeg-static-$commit-$host_triple-r$recipe.tar.gz
}

cmd_resolve() {
    identity "${1:-}"
    echo "tag=$tag"
    echo "asset=$asset"
}

# The directory everything else must agree on. `release.sh` asks rather than
# spelling it out, because a second idea of where the prefix lives is how the
# licence copy looked under `target/` while the fetch had installed it under the
# runner's temp directory.
cmd_prefix() {
    printf '%s\n' "$prefix"
}

clone_source() {
    if [ ! -d "$src/.git" ]; then
        echo "ffmpeg-stage1: cloning $url ($branch)" >&2
        # Blobless, not shallow: the pin is a commit behind the branch tip, and
        # GitHub will not serve that commit by hash alone to a shallow clone.
        git -c core.autocrlf=false clone --filter=blob:none --single-branch \
            --branch "$branch" "$url" "$src"
    fi
}

checkout_pin() {
    if git -C "$src" checkout --detach "$commit" >/dev/null 2>&1; then
        return 0
    fi
    # The commit can be missing from an existing clone (a branch that moved, or
    # a tree that came back from a cache in an unknown state). Ask for it by the
    # full id, then retry; a clone that still lacks it is removed and made
    # again, so a broken source cache heals itself instead of failing a run.
    echo "ffmpeg-stage1: $src has no $commit; fetching it" >&2
    git -C "$src" fetch --filter=blob:none origin "$commit" >/dev/null 2>&1 || true
    if git -C "$src" checkout --detach "$commit" >/dev/null 2>&1; then
        return 0
    fi
    echo "ffmpeg-stage1: cloning again" >&2
    rm -rf "$src"
    clone_source
    git -C "$src" fetch --filter=blob:none origin "$commit" >/dev/null 2>&1 || true
    git -C "$src" checkout --detach "$commit" >/dev/null 2>&1
}

cmd_build() {
    if [ -z "${TMPLAY_FFMPEG_STATIC:-}" ] && ready; then
        echo "ffmpeg-stage1: $prefix is already built" >&2
        return 0
    fi
    identity
    if [ -z "$url" ] || [ -z "$branch" ]; then
        echo "ffmpeg-stage1: $pin needs url and branch" >&2
        exit 1
    fi
    if [ "$host" = windows ]; then
        if [ -z "${INCLUDE:-}" ] || [ -z "${LIB:-}" ]; then
            echo "ffmpeg-stage1: INCLUDE and LIB are unset; run from an x64 Native Tools Command Prompt" >&2
            exit 1
        fi
        . "$root/scripts/msvc-env.sh"
    fi
    # x86 FFmpeg's assembly needs an assembler. Configure falls back to
    # `--disable-x86asm` without one, which is a crippled build a release
    # should not ship.
    if [ "$host" = macos ]; then
        case $host_triple in
            x86_64-*)
                if ! command -v nasm >/dev/null 2>&1 && ! command -v yasm >/dev/null 2>&1; then
                    echo "ffmpeg-stage1: nasm or yasm is required for $host_triple (brew install nasm)" >&2
                    exit 1
                fi
                ;;
        esac
    fi

    mkdir -p "$cache"
    clone_source
    checkout_pin || {
        echo "ffmpeg-stage1: $url does not serve $commit on $branch" >&2
        exit 1
    }

    configure_flags="--enable-static --disable-shared --enable-pic --disable-programs --disable-doc --disable-avdevice --disable-avfilter --disable-network --disable-autodetect --disable-gpl --disable-nonfree --disable-version3"
    if [ "$host" = macos ]; then
        # The same floor for FFmpeg's objects, so the final link does not warn
        # about a library built for a newer macOS than the executable.
        configure_flags="$configure_flags --extra-cflags=-mmacosx-version-min=$MACOSX_DEPLOYMENT_TARGET --extra-ldflags=-mmacosx-version-min=$MACOSX_DEPLOYMENT_TARGET"
    fi
    (
        cd "$src"
        make distclean >/dev/null 2>&1 || true
        if [ "$host" = windows ]; then
            sh ./configure --toolchain=msvc $configure_flags "--prefix=$(native "$prefix")"
        else
            ./configure $configure_flags "--prefix=$(native "$prefix")"
        fi
    )
    echo "ffmpeg-stage1: building FFmpeg" >&2
    (cd "$src" && make -j"${JOBS:-8}")

    # `make install` is not used: FFmpeg's header-install rule passes a command
    # line Git's `sh` truncates, and copying is uniform on both hosts.
    rm -rf "$prefix/include"
    mkdir -p "$prefix/lib"
    for part in avcodec avformat avutil swscale swresample; do
        mkdir -p "$prefix/include/lib$part"
        if [ "$host" = windows ]; then
            cp "$src/lib$part/$part.lib" "$prefix/lib/"
        else
            cp "$src/lib$part/lib$part.a" "$prefix/lib/"
        fi
        cp "$src/lib$part"/*.h "$prefix/include/lib$part/"
    done
    cp "$src/COPYING.LGPLv2.1" "$src/COPYING.LGPLv3" "$prefix/"
    identity
    printf '%s\n' "$tag" >"$prefix/.ffmpeg-stage1"

    # The sys crate bundles the archives into its rlib. A prefix rebuilt after a
    # configure change (PIC, flags) must not relink the old objects, so drop it
    # and let the build regenerate the bindings and the bundle.
    cargo clean -p ffmpeg-sys-next >/dev/null 2>&1 || true
    echo "ffmpeg-stage1: $prefix is ready for $tag" >&2
}

# `sha256sum` is GNU coreutils; macOS ships Perl's `shasum`, which writes and
# checks the same `<hex>  <name>` lines.
write_sums() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" >SHA256SUMS
    else
        shasum -a 256 "$1" >SHA256SUMS
    fi
}

check_sums() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum -c --quiet SHA256SUMS
    else
        shasum -a 256 -c SHA256SUMS >/dev/null
    fi
}

cmd_pack() {
    identity
    if ! ready; then
        echo "ffmpeg-stage1: $prefix has no static FFmpeg to pack" >&2
        exit 1
    fi
    # `target/`, not `dist/`: the archive jobs upload `dist/*` for the release,
    # and a packed prefix in there would be published as a release asset.
    out=$root/target/ffmpeg-stage1
    rm -rf "$out"
    mkdir -p "$out"
    # The archive holds `prefix/`, so `fetch` extracts it into the cache parent.
    tar -czf "$out/$asset" -C "$(dirname -- "$prefix")" "$(basename -- "$prefix")"
    (cd "$out" && write_sums "$asset")
    echo "ffmpeg-stage1: target/ffmpeg-stage1/$asset" >&2
}

cmd_publish() {
    identity
    short=$(printf '%s' "$commit" | cut -c1-12)
    out=$root/target/ffmpeg-stage1
    if [ ! -f "$out/$asset" ] || [ ! -f "$out/SHA256SUMS" ]; then
        echo "ffmpeg-stage1: run \`pack\` first" >&2
        exit 1
    fi
    notes="Static FFmpeg prefix for tmplay, built from commit \`$commit\` on
\`$host_triple\` with \`scripts/ffmpeg-stage1.sh\`.

- source: \`$url\`, \`$branch\`
- payload: \`prefix/{include,lib,COPYING.LGPLv2.1,COPYING.LGPLv3}\`
- consumed by the archive jobs in \`ci.yml\` and by \`just static-fetch\`"
    if gh release view "$tag" >/dev/null 2>&1; then
        gh release upload "$tag" "$out/$asset" "$out/SHA256SUMS" --clobber
    else
        gh release create "$tag" "$out/$asset" "$out/SHA256SUMS" \
            --prerelease \
            --title "FFmpeg static $short ($host_triple)" \
            --notes "$notes"
    fi
    echo "ffmpeg-stage1: published $tag" >&2
}

cmd_fetch() {
    identity
    installed=$(cat "$prefix/.ffmpeg-stage1" 2>/dev/null || true)
    if [ "$installed" = "$tag" ] && ready; then
        echo "ffmpeg-stage1: $tag is already installed at $prefix" >&2
        return 0
    fi

    base=${TMPLAY_FFMPEG_STAGE1_BASE:-}
    if [ -z "$base" ]; then
        base=https://github.com/${GITHUB_REPOSITORY:-sdgoij/tmplay}/releases/download/$tag
    fi
    base=${base%/}

    tmp=$cache/download
    rm -rf "$tmp"
    mkdir -p "$tmp"
    echo "ffmpeg-stage1: fetching $asset" >&2
    if ! curl --silent --show-error --location --fail \
        --output "$tmp/$asset" "$base/$asset"; then
        rm -rf "$tmp"
        echo "ffmpeg-stage1: no published prefix at $base/$asset" >&2
        echo "ffmpeg-stage1: build one with \`just static\`, or publish this pin with the FFmpeg stage1 workflow" >&2
        exit 1
    fi
    if ! curl --silent --show-error --location --fail \
        --output "$tmp/SHA256SUMS" "$base/SHA256SUMS"; then
        rm -rf "$tmp"
        echo "ffmpeg-stage1: $base has no SHA256SUMS" >&2
        exit 1
    fi
    (cd "$tmp" && check_sums)

    rm -rf "$prefix"
    mkdir -p "$cache"
    tar -xzf "$tmp/$asset" -C "$cache"
    rm -rf "$tmp"
    if ! ready; then
        echo "ffmpeg-stage1: $asset did not contain prefix/lib/$lib_name" >&2
        exit 1
    fi
    # Written here as well as by `build`: the marker is what makes a second run
    # a no-op, and an asset packed from a source build may predate it.
    printf '%s\n' "$tag" >"$prefix/.ffmpeg-stage1"
    echo "ffmpeg-stage1: installed $tag at $prefix" >&2
}

command=${1:-}
case $command in
    resolve | prefix | build | pack | publish | fetch) ;;
    *)
        echo "usage: scripts/ffmpeg-stage1.sh resolve [host]|prefix|build|pack|publish|fetch" >&2
        exit 2
        ;;
esac
if [ "$#" -gt 0 ]; then
    shift
fi
"cmd_$command" "$@"
