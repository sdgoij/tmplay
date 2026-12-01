# Put the toolset vcvars selected ahead of Git's /usr/bin, on an MSVC host.
#
# Git for Windows installs its own `link.exe` (the hardlink helper) in /usr/bin,
# and a shell started by Git's bash puts that directory ahead of the MSVC one
# vcvars prepends. rustc trusts a developer environment -- `cl` is on PATH -- and
# calls `link.exe` by name, so the compiler's own directory has to come first or
# every link runs the hardlink helper.
#
# Sourced, not executed: it edits the caller's PATH.
compiler=$(command -v cl 2>/dev/null || true)
if [ -n "$compiler" ]; then
    PATH=$(dirname "$compiler"):$PATH
    export PATH
fi
