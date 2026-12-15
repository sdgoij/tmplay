//! Shared paths, commands and hashing for the build tasks.

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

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

/// Install the standard library for a cross target when rustup does not have
/// it yet. A host target is a no-op.
pub fn ensure_rust_target(target: &str) -> Result<()> {
    if target == host_triple()? {
        return Ok(());
    }
    let listed = Command::new("rustup")
        .args(["target", "list", "--installed"])
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .unwrap_or_default();
    if listed.lines().any(|line| line.trim() == target) {
        return Ok(());
    }
    eprintln!("xtask: installing the {target} standard library");
    let mut add = Command::new("rustup");
    add.args(["target", "add", target]);
    run(&mut add, "rustup target add")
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

/// Prefix a child's `PATH` with the directory holding the MSVC compiler, and
/// give it the environment that compiler needs.
///
/// A developer's ordinary shell has no `INCLUDE`, `LIB` or SDK paths, so the
/// C steps of the prefix build would fail unless the shell happens to be an x64
/// Native Tools prompt. `vcvars64.bat` is located through `vswhere` and its
/// environment is adopted, so `cargo xtask ffmpeg build` works from any shell.
///
/// The compiler's own directory also has to come first: Git for Windows ships
/// its own `link.exe` (the hardlink helper) and puts it ahead of the toolset
/// `vcvars` selected, and rustc calls `link.exe` by name, so every link would
/// run the hardlink helper instead.
pub fn with_msvc_tools(command: &mut Command) {
    if !cfg!(windows) {
        return;
    }
    if let Some(environment) = msvc_environment() {
        merge_environment(command, environment);
    }
    let Some(dir) = find_on_path("cl").and_then(|compiler| compiler.parent().map(Path::to_path_buf)) else {
        return;
    };
    let mut entries = vec![dir];
    let existing = env::var_os("PATH").unwrap_or_default();
    entries.extend(env::split_paths(&existing).filter(|path| !path.as_os_str().is_empty()));
    if let Ok(path) = env::join_paths(entries) {
        command.env("PATH", path);
    }
}

/// Applies the variables vcvars printed without overwriting one the caller set
/// explicitly: cargo's `[env]` can leak into the xtask process and from there
/// into vcvars' inherited `set` output.
fn merge_environment(command: &mut Command, environment: &[(OsString, OsString)]) {
    let explicit: Vec<OsString> = command
        .get_envs()
        .filter_map(|(name, value)| value.map(|_| name.to_os_string()))
        .collect();
    for (name, value) in environment {
        if explicit.iter().any(|explicit| explicit.eq_ignore_ascii_case(name)) {
            continue;
        }
        command.env(name, value);
    }
}

/// Whether an MSVC build environment can be had at all: either this process
/// already has one, or `vcvars64.bat` can supply it.
pub fn msvc_ready() -> bool {
    !cfg!(windows)
        || (env_nonempty("INCLUDE").is_some() && env_nonempty("LIB").is_some())
        || msvc_environment().is_some()
}

/// The environment `vcvars64.bat` produces, resolved once per process. `None`
/// when Visual Studio's C++ toolset is not installed.
pub fn msvc_environment() -> Option<&'static [(OsString, OsString)]> {
    static ENVIRONMENT: OnceLock<Option<Vec<(OsString, OsString)>>> = OnceLock::new();
    ENVIRONMENT.get_or_init(resolve_msvc_environment).as_deref()
}

fn resolve_msvc_environment() -> Option<Vec<(OsString, OsString)>> {
    let vcvars = vcvars_path()?;
    // A script rather than one command line: the path holds spaces, and `cmd`
    // has no useful way to quote a `call` and `&&` in a single argument.
    let script = env::temp_dir().join(format!("tmplay-vcvars-{}.cmd", std::process::id()));
    fs::write(&script, format!("@call \"{}\" >nul\n@set\n", vcvars.display())).ok()?;
    let output = Command::new("cmd").arg("/d").arg("/c").arg(&script).output().ok();
    let _ = fs::remove_file(&script);
    let output = output?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let environment = parse_set_output(&text);
    (!environment.is_empty()).then_some(environment)
}

/// `set` prints `NAME=value`; a pseudo-variable's name starts with `=`
/// (`=C:=C:\...`) and is dropped.
fn parse_set_output(text: &str) -> Vec<(OsString, OsString)> {
    text.lines()
        .filter(|line| !line.starts_with('='))
        .filter_map(|line| line.split_once('='))
        .filter(|(name, _)| !name.is_empty())
        .map(|(name, value)| (OsString::from(name), OsString::from(value)))
        .collect()
}

fn vcvars_path() -> Option<PathBuf> {
    let vswhere = env::var_os("ProgramFiles(x86)")
        .or_else(|| env::var_os("ProgramFiles"))
        .map(PathBuf::from)?
        .join("Microsoft Visual Studio")
        .join("Installer")
        .join("vswhere.exe");
    if !vswhere.is_file() {
        return None;
    }
    let output = Command::new(vswhere)
        .args([
            "-latest",
            "-products",
            "*",
            "-requires",
            "Microsoft.VisualStudio.Component.VC.Tools.x86.x64",
            "-property",
            "installationPath",
            "-nologo",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let install = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if install.is_empty() {
        return None;
    }
    let vcvars = Path::new(&install)
        .join("VC")
        .join("Auxiliary")
        .join("Build")
        .join("vcvars64.bat");
    vcvars.is_file().then_some(vcvars)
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

/// Mark a copied file executable on Unix hosts; other hosts have no mode bit.
pub fn make_executable(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(path)
            .with_context(|| format!("reading {}", path.display()))?
            .permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).with_context(|| format!("chmod {}", path.display()))?;
    }
    #[cfg(not(unix))]
    let _ = path;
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A drive's current directory is printed as `=C:=C:\...`, which is not an
    /// environment variable and must not become one.
    #[test]
    fn a_vcvars_dump_keeps_the_variables_and_drops_the_drive_states() {
        let text = "=C:=C:\\work\r\nINCLUDE=C:\\SDK\\include\r\nLIB=C:\\SDK\\lib;D:\\other\r\n\r\n";
        let environment = parse_set_output(text);

        let names: Vec<&str> = environment
            .iter()
            .map(|(name, _)| name.to_str().unwrap_or(""))
            .collect();
        assert_eq!(names, ["INCLUDE", "LIB"]);
        assert_eq!(environment[1].1, OsString::from("C:\\SDK\\lib;D:\\other"));
    }

    #[test]
    fn an_explicit_command_environment_wins_over_vcvars() {
        let mut command = Command::new("cargo");
        command.env("FFMPEG_DIR", "runner-temp/prefix");
        merge_environment(
            &mut command,
            &[
                (
                    OsString::from("FFMPEG_DIR"),
                    OsString::from("target/ffmpeg-static/prefix"),
                ),
                (OsString::from("INCLUDE"), OsString::from("C:\\SDK\\include")),
            ],
        );

        let values: Vec<(String, String)> = command
            .get_envs()
            .filter_map(|(name, value)| Some((name.to_str()?.to_owned(), value?.to_str()?.to_owned())))
            .collect();
        assert!(values.contains(&("FFMPEG_DIR".to_owned(), "runner-temp/prefix".to_owned())));
        assert!(values.contains(&("INCLUDE".to_owned(), "C:\\SDK\\include".to_owned())));
    }
}
