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
# The workspace links one FFmpeg: the pinned static prefix (ADR 003), which
# `.cargo/config.toml` names as FFMPEG_DIR. `just` and a bare `cargo` therefore
# agree, and no recipe exports anything. Recipes that build first install the
# prefix.
cargo := "cargo"
xtask := "cargo xtask"

# Install the static prefix the workspace links when it is missing: the
# published asset for this pin and host, or a source build when the pin has
# none yet. A no-op when the prefix is already in place.
_ffmpeg:
    @{{xtask}} ffmpeg fetch || { echo "just: no published prefix for this pin; building it" >&2; {{xtask}} ffmpeg build; }

# List the recipes.
default:
    @just --list

# Run the window front end instead of this terminal. The file is quoted like
# `play`'s: `sh` reads an unquoted `D:\path` as escapes.
gui file *args: _ffmpeg
    {{cargo}} run --release -p tmplay -- --gui {{quote(file)}} {{args}}

# What building the static FFmpeg prefix needs on this host, and what is missing.
doctor:
    {{xtask}} doctor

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
# a run with no jobs, so CI never reports the mistake; `cargo xtask workflows`
# finds the tool wherever `go install` put it.
workflows:
    {{xtask}} workflows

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

# Build the player with the pure-Rust media backend: no FFmpeg/media C build.
# ADR 018's TLS ring may use the host C compiler or assembler (ADR 014).
build-rust:
    {{cargo}} build -p tmplay --no-default-features --features pure-rust

# Lint the pure-Rust backend build with warnings as errors.
clippy-rust:
    {{cargo}} clippy --workspace --all-targets --no-default-features --features pure-rust -- -D warnings

# The workspace suite through the pure-Rust backend.
test-rust:
    {{cargo}} test --workspace --no-default-features --features pure-rust

# Gate for the pure-Rust backend slice.
gate-rust: fmt clippy-rust deny test-rust build-rust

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
# pre-release of it, such as `v0.1.0-preview.1`. The archive links the static
# FFmpeg into the executable. `--target` names another triple, for example the
# other macOS architecture. `--pure` builds the pure-Rust backend instead and
# names the archive `...-pure`.
release *args:
    {{xtask}} release {{args}}

# Build a pure-Rust backend archive for a target (ADR 0014); same tag rules as
# `release`.
release-rust *args:
    {{xtask}} release --pure {{args}}

# Build with FFmpeg linked statically for `target` (default: this host): a
# standalone executable on Linux, Windows and macOS (no DLLs, no distro libav,
# no Homebrew FFmpeg at runtime). Windows needs an x64 Native Tools Command
# Prompt; x86_64 needs nasm. A macOS executable still loads Apple's system
# frameworks, since macOS has no static libSystem. The prefix lives under
# target/ffmpeg-static and is reused until the pin or the build changes;
# `static-fetch` installs the published one instead of building it.
static *target:
    {{xtask}} static {{target}}

alias static-windows := static

# Install the static FFmpeg prefix published for this pin and target, instead of
# building FFmpeg from source (`cargo xtask ffmpeg fetch`). The FFmpeg workflow
# publishes one per pin and target; CI uses this and so can a
# developer.
static-fetch *target:
    {{xtask}} ffmpeg fetch {{target}}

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
