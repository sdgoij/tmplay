# tmplay developer tasks.
#
# One place for the commands in CONTRIBUTING.md. `.github/workflows/ci.yml` runs
# the same recipes on every platform; if the two disagree, CI is the truth.
#
#   just            list what is here
#   just gate       everything CI runs, before committing
#   just fast       the inner loop while a change is still in progress

# The recipes are POSIX and every platform runs `sh`, which Git for Windows
# provides. The minimum version makes an older just say so rather than
# mis-parse the file.
set minimum-version := "1.56.0"
set shell := ["sh", "-cu"]

# --- Linked FFmpeg -----------------------------------------------------------
#
# `ffmpeg-sys-next` needs FFMPEG_DIR, and the binary needs the same tree's
# bin/ on PATH for its shared libraries. scripts/cargo.sh discovers the pinned
# CI tree under target/ffmpeg-ci/, so `just` needs no exported environment on
# Windows; an explicit FFMPEG_DIR wins. On Linux and macOS it sets nothing and
# the system pkg-config is used. A bare `cargo` still needs FFMPEG_DIR.
cargo := "sh scripts/cargo.sh"

# Fetch the pinned FFmpeg when it is missing. The pin is scripts/ffmpeg.pin,
# the same one CI uses; this is a no-op on Linux and macOS, where pkg-config
# finds the system packages.
_ffmpeg:
    @sh scripts/ffmpeg-fetch.sh

# Fetch the pinned FFmpeg and print its directory for a bare cargo command.
ffmpeg:
    @sh scripts/ffmpeg-fetch.sh
    @sh scripts/ffmpeg-dir.sh

# List the recipes.
default:
    @just --list

# Check formatting and whitespace. This is the whole gate for docs-only changes.
fmt:
    {{cargo}} fmt --all --check
    @if git rev-parse --is-inside-work-tree >/dev/null 2>&1; then git --no-pager diff --check; fi

# Rewrite formatting in place.
fmt-fix:
    {{cargo}} fmt --all

# Lints, with warnings treated as errors.
clippy: _ffmpeg
    {{cargo}} clippy --workspace --all-targets -- -D warnings

# Licences, advisories, yanked crates and sources (needs `cargo-deny`).
deny:
    {{cargo}} deny check

# Lint the workflow files (needs `actionlint`). A file GitHub cannot parse fails
# a run with no jobs, so CI never reports the mistake; `scripts/actionlint.sh`
# finds the tool wherever `go install` put it.
workflows:
    sh scripts/actionlint.sh

# The workspace suite.
test: _ffmpeg
    {{cargo}} test --workspace

# Release-mode suite with the slow cases. Not part of `gate`: the decoder,
# measurement and benchmark cases need the slower fixtures and a release build,
# and CI runs it in a job of its own. Host-specific cases are compiled out, not
# ignored: the PTY files are Unix-only and the device suite needs `device-tests`,
# so `--include-ignored` never runs a case this host cannot support.
test-long: _ffmpeg
    {{cargo}} test --workspace --release -- --include-ignored

# The real audio device smoke test. Needs an output device, so it is opt-in and
# never part of the gate or `test-long`.
test-device: _ffmpeg
    {{cargo}} test -p audio --features device-tests --test device

# One crate: `just test-crate kitty`.
test-crate crate: _ffmpeg
    {{cargo}} test -p {{crate}}

# Print the terminal's capability and size answers. Run it in the terminal you
# want to test; a pipe is refused because there is no terminal to ask.
probe *args: _ffmpeg
    {{cargo}} run -p tmplay -- --probe {{args}}

# Render the animated test pattern. Needs a kitty-capable terminal.
demo *args: _ffmpeg
    {{cargo}} run -p tmplay -- --demo {{args}}

# Play a file. Extra arguments go to tmplay, for example --protocol halfblock.
play file *args: _ffmpeg
    {{cargo}} run -p tmplay -- {{quote(file)}} {{args}}

# Doc tests. There are none yet; the recipe exists so a broken example fails.
doc: _ffmpeg
    {{cargo}} test --workspace --doc

# Build an archive for a target. The tag must be `tmplay --version` or a
# pre-release of it, such as `v0.1.0-preview.1`. The archive links FFmpeg
# statically; `--dynamic` links the host's shared build instead. `--target`
# names another triple, for example the other macOS architecture.
release *args:
    sh scripts/release.sh {{args}}

# Build with FFmpeg linked statically for `target` (default: this host): a
# standalone executable on Linux, Windows and macOS (no DLLs, no distro libav,
# no Homebrew FFmpeg at runtime). Windows needs an x64 Native Tools Command
# Prompt; x86_64 needs nasm. A macOS executable still loads Apple's system
# frameworks, since macOS has no static libSystem. The prefix lives under
# target/ffmpeg-static and is reused until the pin or the build changes;
# `static-fetch` installs the published one instead of building it.
static *target:
    sh scripts/static-ffmpeg.sh {{target}}

alias static-windows := static

# Install the static FFmpeg prefix published for this pin and target, instead of
# building FFmpeg from source (`scripts/ffmpeg-stage1.sh fetch`). The FFmpeg
# stage1 workflow publishes one per pin and target; CI uses this and so can a
# developer.
static-fetch *target:
    sh scripts/ffmpeg-stage1.sh fetch {{target}}

# The cargo-feature route (Linux/macOS). It does not share the pin cache and is
# slower to iterate; it remains the way to exercise ffmpeg-next's own `build`.
vendored:
    {{cargo}} build --release -p tmplay --features vendored

# Every gate, in the order CI runs them.
gate: fmt clippy deny test doc

# The inner loop. Not the gate.
fast: fmt clippy test

# Build the workspace without optimisation.
build: _ffmpeg
    {{cargo}} build --workspace

# Enable the pre-commit hook for this clone and silence the Windows CRLF warning.
hooks:
    git config core.hooksPath .githooks
    git config core.safecrlf false

# Rewrite tracked files as LF after an editor saved them as CRLF (needs a clean tree).
lf:
    git diff --quiet
    git ls-files -z | xargs -0 touch
    git checkout -- .

# Remove build artefacts.
clean:
    {{cargo}} clean
