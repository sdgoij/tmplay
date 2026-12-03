//! Shared paths, commands and hashing for the build tasks.

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The workspace root: the parent of this crate's manifest directory.
pub fn root() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest
        .parent()
        .map_or_else(|| manifest.to_path_buf(), Path::to_path_buf)
}

/// The triple rustc reports, which is also the default build target.
pub fn host_triple() -> Result<String> {
    let output = Command::new("rustc")
        .arg("-vV")
        .output()
        .context("running `rustc -vV`")?;
    if !output.status.success() {
        bail!("`rustc -vV` failed");
    }
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines()
        .find_map(|line| line.strip_prefix("host: "))
        .map(str::to_owned)
        .context("rustc did not report a host triple")
}

/// `windows`, `macos` or `linux`, from the compiler's own target.
pub fn host_os() -> &'static str {
    env::consts::OS
}

/// The cargo that launched this task, or a `cargo` on `PATH`.
pub fn cargo() -> PathBuf {
    env::var_os("CARGO").map_or_else(|| PathBuf::from("cargo"), PathBuf::from)
}

/// An environment variable, treating an empty value as unset.
pub fn env_nonempty(name: &str) -> Option<OsString> {
    env::var_os(name).filter(|value| !value.is_empty())
}

/// A path a MSYS tool (`sh`, `configure`) reads without guessing: forward
/// slashes, so a drive letter is not mistaken for a tar remote host.
pub fn msys(path: &Path) -> String {
    if cfg!(windows) {
        path.to_string_lossy().replace('\\', "/")
    } else {
        path.to_string_lossy().into_owned()
    }
}

/// The tar to use. Windows' `bsdtar` reads native paths and writes zip with
/// `-a`; GNU tar reads a drive letter as a remote host.
pub fn tar() -> PathBuf {
    if cfg!(windows) {
        let system_root = env::var_os("SystemRoot").unwrap_or_else(|| OsString::from("C:\\Windows"));
        PathBuf::from(system_root).join("System32").join("tar.exe")
    } else {
        PathBuf::from("tar")
    }
}

/// Run a command, failing with its name when it does not succeed.
pub fn run(command: &mut Command, what: &str) -> Result<()> {
    let status = command.status().with_context(|| format!("running {what}"))?;
    if !status.success() {
        bail!("{what} failed ({status})");
    }
    Ok(())
}

/// Prefix a child's `PATH` with the directory holding the MSVC compiler.
///
/// Git for Windows ships its own `link.exe` (the hardlink helper) in
/// `/usr/bin` and puts it ahead of the toolset `vcvars` selected; rustc calls
/// `link.exe` by name, so every link would run the hardlink helper. The
/// compiler's own directory has to come first. A no-op elsewhere, and when
/// `cl` is not on `PATH`.
pub fn with_msvc_tools(command: &mut Command) {
    if !cfg!(windows) {
        return;
    }
    let Some(compiler) = find_on_path("cl") else {
        return;
    };
    let Some(dir) = compiler.parent() else {
        return;
    };
    let mut entries = vec![dir.to_path_buf()];
    let existing = env::var_os("PATH").unwrap_or_default();
    entries.extend(env::split_paths(&existing).filter(|path| !path.as_os_str().is_empty()));
    if let Ok(path) = env::join_paths(entries) {
        command.env("PATH", path);
    }
}

/// Find an executable on `PATH`, with the `.exe` suffix on Windows.
pub fn find_on_path(name: &str) -> Option<PathBuf> {
    let names: Vec<String> = if cfg!(windows) {
        vec![format!("{name}.exe"), name.to_owned()]
    } else {
        vec![name.to_owned()]
    };
    for dir in env::split_paths(&env::var_os("PATH")?) {
        for candidate in &names {
            let path = dir.join(candidate);
            if path.is_file() {
                return Some(path);
            }
        }
    }
    None
}

/// Copy a file, naming both ends when it fails.
pub fn copy(from: &Path, to: &Path) -> Result<()> {
    fs::copy(from, to).with_context(|| format!("copying {} to {}", from.display(), to.display()))?;
    Ok(())
}

/// Create a directory and its parents.
pub fn ensure_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path).with_context(|| format!("creating {}", path.display()))?;
    Ok(())
}

/// Remove a directory tree when it exists.
pub fn remove_dir(path: &Path) -> Result<()> {
    if path.exists() {
        fs::remove_dir_all(path).with_context(|| format!("removing {}", path.display()))?;
    }
    Ok(())
}

/// The SHA-256 of a file, as lowercase hex.
pub fn sha256_file(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .with_context(|| format!("reading {}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect())
}
