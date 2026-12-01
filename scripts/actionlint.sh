#!/bin/sh
# Run actionlint wherever it was installed.
#
# A workflow file GitHub cannot parse fails the whole run with no jobs at all,
# so the mistake never shows up as a CI failure to read -- it costs a push and a
# debug cycle. That is why the workflow files get a linter of their own.
#
# `go install` puts the binary in GOBIN (usually ~/go/bin), which is not on PATH
# on every host, so the lookup is done here rather than at each call site.
# Exits 127 when the tool is missing, so a caller can skip it with a warning
# instead of failing the commit.
set -eu

# The external checkers would make the verdict depend on which tools a host
# happens to have -- the Ubuntu runners ship shellcheck, a developer machine
# usually does not -- so they stay off and the hook and CI agree.

if command -v actionlint >/dev/null 2>&1; then
    exec actionlint -shellcheck= -pyflakes= "$@"
fi
bin=${GOBIN:-${GOPATH:-${HOME:-/nonexistent}/go}/bin}
if [ -x "$bin/actionlint" ]; then
    exec "$bin/actionlint" -shellcheck= -pyflakes= "$@"
fi
if [ -x "$bin/actionlint.exe" ]; then
    exec "$bin/actionlint.exe" -shellcheck= -pyflakes= "$@"
fi

echo "actionlint is not installed; install it with" >&2
echo "  go install github.com/rhysd/actionlint/cmd/actionlint@latest" >&2
exit 127
