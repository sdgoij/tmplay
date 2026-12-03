//! The workflow linter: a file GitHub cannot parse fails a run with no jobs at
//! all, so the mistake never shows up as a CI failure to read.

use crate::util;
use anyhow::Result;
use std::env;
use std::path::PathBuf;
use std::process::Command;

/// The external checkers would make the verdict depend on which tools a host
/// happens to have -- the Ubuntu runners ship shellcheck, a developer machine
/// usually does not -- so they stay off and the hook and CI agree.
const ARGS: [&str; 2] = ["-shellcheck=", "-pyflakes="];

pub fn run() -> Result<()> {
    let Some(binary) = find() else {
        eprintln!("actionlint is not installed; install it with");
        eprintln!("  go install github.com/rhysd/actionlint/cmd/actionlint@latest");
        std::process::exit(127);
    };
    let status = Command::new(binary).args(ARGS).status()?;
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

/// `go install` puts the binary in GOBIN, which is not on `PATH` on every
/// host, so the lookup is done here rather than at each call site.
fn find() -> Option<PathBuf> {
    if let Some(binary) = util::find_on_path("actionlint") {
        return Some(binary);
    }
    let bin = env::var_os("GOBIN")
        .map(PathBuf::from)
        .or_else(|| env::var_os("GOPATH").map(PathBuf::from).map(|path| path.join("bin")))
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join("go").join("bin")))?;
    [bin.join("actionlint"), bin.join("actionlint.exe")]
        .into_iter()
        .find(|candidate| candidate.is_file())
}
