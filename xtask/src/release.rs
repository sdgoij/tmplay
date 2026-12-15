//! Build and archive a release: one executable per target.
//!
//! The default archive links FFmpeg statically. `--pure` builds the pure-Rust
//! backend instead (`--no-default-features --features pure-rust`, ADR 0014),
//! with no FFmpeg prefix and its own notice, and names the archive `-pure` so
//! both can be published from one tag.

use crate::{ffmpeg, util};
use anyhow::{Context, Result, bail};
use std::fs;
use std::path::Path;
use std::process::Command;

pub fn run(target: Option<String>, tag: Option<String>, pure: bool) -> Result<()> {
    let root = util::root();
    let host_os = util::host_os();
    let host_triple = util::host_triple()?;
    let target = target
        .filter(|target| !target.is_empty())
        .unwrap_or_else(|| host_triple.clone());
    if target != host_triple {
        // A macOS target may be built on either macOS architecture: one SDK
        // holds both slices, which is how the Intel runner also produces the
        // arm64 archive.
        if !(host_os == "macos" && target.ends_with("-apple-darwin")) {
            bail!("{target} cannot be built on {host_triple} (only the macOS architectures cross-compile)");
        }
    }

    let version = workspace_version(&root)?;
    // The binary carries the crate version, not the tag, so a pre-release tag
    // is accepted when its base is the workspace version. Comparing the base
    // still catches a tag on a commit that names a different version.
    let tag = tag.unwrap_or_default();
    let expected = if tag.is_empty() {
        version.clone()
    } else {
        tag.strip_prefix('v').unwrap_or(&tag).to_owned()
    };
    let base = expected.split('-').next().unwrap_or(expected.as_str()).to_owned();

    if pure {
        build_pure(&root, &target)?;
    } else {
        ffmpeg::static_build(Some(&target))?;
    }

    let exe_name = if cfg!(windows) { "tmplay.exe" } else { "tmplay" };
    let exe = root.join("target").join(&target).join("release").join(exe_name);
    if !exe.is_file() {
        bail!("{} was not built", exe.display());
    }
    if target == host_triple {
        let output = Command::new(&exe)
            .arg("--version")
            .output()
            .with_context(|| format!("running {}", exe.display()))?;
        let got = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if got != format!("tmplay {base}") {
            bail!(
                "--version says '{got}', but the release is '{expected}'; tag v{version} or v{version}-<prerelease> of this commit"
            );
        }
    } else if version != base {
        // A binary for another architecture cannot run here, so Cargo.toml's
        // own version is the witness. It is what `--version` reports, and the
        // native archives still run theirs.
        bail!("Cargo.toml names {version}, but the release is '{expected}'");
    }

    let name = archive_name(&expected, &target, pure);
    let dist = root.join("dist");
    let stage = dist.join(&name);
    util::remove_dir(&stage)?;
    util::ensure_dir(&stage)?;

    util::copy(&exe, &stage.join(exe_name))?;
    for file in ["LICENSE.md", "README.md"] {
        util::copy(&root.join(file), &stage.join(file))?;
    }
    let notice = if pure { "NOTICE-pure.md" } else { "NOTICE.md" };
    util::copy(&root.join("packaging").join(notice), &stage.join("NOTICE.md"))?;

    if !pure {
        let prefix = ffmpeg::prefix_path(&target)?;
        for licence in ["COPYING.LGPLv2.1", "COPYING.LGPLv3", "COPYING.dav1d"] {
            let source = prefix.join(licence);
            if !source.is_file() {
                bail!("{} is missing from the static build", source.display());
            }
            util::copy(&source, &stage.join(format!("LICENSE-FFmpeg-{licence}.txt")))?;
        }
    }

    // Windows' `bsdtar` writes a zip with `-a`; GNU tar cannot, and reads a
    // drive letter as a remote host, so `util::tar` gives platform paths.
    let (archive, flag) = if cfg!(windows) {
        (format!("{name}.zip"), "-a")
    } else {
        (format!("{name}.tar.gz"), "-czf")
    };
    let path = dist.join(&archive);
    if path.exists() {
        fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
    }
    let mut tar = Command::new(util::tar());
    if flag == "-a" {
        tar.arg("-a").arg("-c").arg("-f").arg(&path);
    } else {
        tar.arg("-czf").arg(&path);
    }
    tar.arg("-C").arg(&dist).arg(&name);
    util::run(&mut tar, "tar")?;

    println!("release: {archive}");
    Ok(())
}

/// The staging directory and archive stem; the pure build carries a `-pure`
/// suffix so both archives can live in one release.
fn archive_name(version: &str, target: &str, pure: bool) -> String {
    if pure {
        format!("tmplay-{version}-{target}-pure")
    } else {
        format!("tmplay-{version}-{target}")
    }
}

fn build_pure(root: &Path, target: &str) -> Result<()> {
    util::ensure_rust_target(target)?;
    let mut build = Command::new(util::cargo());
    build
        .args([
            "build",
            "--release",
            "-p",
            "tmplay",
            "--no-default-features",
            "--features",
            "pure-rust",
            "--target",
            target,
        ])
        .current_dir(root);
    if util::host_os() == "macos" {
        let deployment = util::env_nonempty("MACOSX_DEPLOYMENT_TARGET")
            .map_or_else(|| "11.0".to_owned(), |value| value.to_string_lossy().into_owned());
        build.env("MACOSX_DEPLOYMENT_TARGET", deployment);
    }
    util::with_msvc_tools(&mut build);
    util::run(&mut build, "cargo build")?;
    eprintln!("xtask: tmplay for {target} is the pure-Rust backend (no FFmpeg)");
    Ok(())
}

fn workspace_version(root: &Path) -> Result<String> {
    let manifest = root.join("Cargo.toml");
    let text = fs::read_to_string(&manifest).with_context(|| format!("reading {}", manifest.display()))?;
    let mut in_section = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_section = line == "[workspace.package]";
            continue;
        }
        if !in_section {
            continue;
        }
        if let Some((key, value)) = line.split_once('=')
            && key.trim() == "version"
        {
            let value = value.trim().trim_matches('"');
            if !value.is_empty() {
                return Ok(value.to_owned());
            }
        }
    }
    bail!("cannot read the workspace version from Cargo.toml");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pure_archive_is_named_beside_the_ffmpeg_one() {
        assert_eq!(
            archive_name("0.1.0", "x86_64-unknown-linux-gnu", false),
            "tmplay-0.1.0-x86_64-unknown-linux-gnu"
        );
        assert_eq!(
            archive_name("0.1.0", "x86_64-unknown-linux-gnu", true),
            "tmplay-0.1.0-x86_64-unknown-linux-gnu-pure"
        );
    }
}
