//! Build and archive a release: one executable per target, packaged for its
//! platform.
//!
//! The default archive links FFmpeg statically. `--pure` builds the pure-Rust
//! backend instead (`--no-default-features --features pure-rust`, ADR 0014),
//! with no FFmpeg prefix and its own notice, and names the archive `-pure` so
//! both can be published from one tag.
//!
//! Windows stages a zip of the executable. macOS stages a `tmplay.app` bundle
//! (Info.plist, `AppIcon.icns` from the drawn icon, and the executable) with an
//! Applications shortcut in a `.dmg`. Linux stages the tar.gz and, when
//! `appimagetool` is available, a single-file AppImage built from the same tree
//! and icon (ADR 0015).

use crate::{ffmpeg, util};
use anyhow::{Context, Result, bail};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// What a target triple is packaged as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetOs {
    Linux,
    MacOs,
    Windows,
}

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
    let target_os = target_os(&target);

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

    let exe_name = if target_os == TargetOs::Windows {
        "tmplay.exe"
    } else {
        "tmplay"
    };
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

    if target_os == TargetOs::MacOs {
        bundle_macos(&stage.join("tmplay.app"), &exe, &expected)?;
    } else {
        util::copy(&exe, &stage.join(exe_name))?;
        util::make_executable(&stage.join(exe_name))?;
    }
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

    let archive = match target_os {
        TargetOs::Windows => archive_with_bsdtar(&dist, &name)?,
        TargetOs::MacOs => {
            let path = make_dmg(&dist, &stage, &name)?;
            path.file_name()
                .map(|file| file.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string())
        }
        TargetOs::Linux => archive_with_tar(&dist, &name)?,
    };

    println!("release: {archive}");

    if target_os == TargetOs::Linux
        && let Some(image) = build_appimage(&root, &dist, &name, &stage, &target, exe_name)?
    {
        let file = image
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| image.display().to_string());
        println!("release: {file}");
    }
    Ok(())
}

/// The archive format for a target; the macOS disk image is made by
/// `hdiutil`, not `tar`.
fn archive_file_name(name: &str, target: TargetOs) -> String {
    match target {
        TargetOs::Windows => format!("{name}.zip"),
        TargetOs::MacOs => format!("{name}.dmg"),
        TargetOs::Linux => format!("{name}.tar.gz"),
    }
}

/// Windows' `bsdtar` writes a zip with `-a`.
fn archive_with_bsdtar(dist: &Path, name: &str) -> Result<String> {
    let archive = archive_file_name(name, TargetOs::Windows);
    let path = dist.join(&archive);
    if path.exists() {
        fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
    }
    let mut tar = Command::new(util::tar());
    tar.arg("-a").arg("-c").arg("-f").arg(&path);
    tar.arg("-C").arg(dist).arg(name);
    util::run(&mut tar, "tar")?;
    Ok(archive)
}

/// GNU tar writes the Unix tarballs.
fn archive_with_tar(dist: &Path, name: &str) -> Result<String> {
    let archive = archive_file_name(name, TargetOs::Linux);
    let path = dist.join(&archive);
    if path.exists() {
        fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
    }
    let mut tar = Command::new(util::tar());
    tar.arg("-czf").arg(&path);
    tar.arg("-C").arg(dist).arg(name);
    util::run(&mut tar, "tar")?;
    Ok(archive)
}

/// Builds the macOS disk image from the staged bundle, adds the Applications
/// shortcut a user drags onto, and removes the staging directory.
fn make_dmg(dist: &Path, stage: &Path, name: &str) -> Result<PathBuf> {
    add_applications_link(stage)?;
    let archive = archive_file_name(name, TargetOs::MacOs);
    let path = dist.join(&archive);
    let mut failure = String::new();
    for attempt in 1..=2 {
        if path.exists() {
            fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
        }
        let output = Command::new("hdiutil")
            .args(["create", "-volname", "tmplay", "-srcfolder"])
            .arg(stage)
            .args(["-ov", "-format", "UDZO"])
            .arg(&path)
            .output()
            .context("running hdiutil")?;
        if output.status.success() {
            util::remove_dir(stage)?;
            return Ok(path);
        }
        failure = format!(
            "{} {}",
            String::from_utf8_lossy(&output.stdout).trim(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
        if attempt == 1 {
            eprintln!(
                "xtask: hdiutil failed ({}): {}; retrying",
                output.status,
                failure.trim()
            );
        }
    }
    bail!("hdiutil failed: {}", failure.trim());
}

#[cfg(unix)]
fn add_applications_link(stage: &Path) -> Result<()> {
    std::os::unix::fs::symlink("/Applications", stage.join("Applications"))
        .with_context(|| format!("linking Applications in {}", stage.display()))
}

#[cfg(not(unix))]
fn add_applications_link(_stage: &Path) -> Result<()> {
    bail!("a macOS disk image can only be built on a Unix host")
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

fn target_os(target: &str) -> TargetOs {
    if target.contains("apple-darwin") {
        TargetOs::MacOs
    } else if target.contains("windows") {
        TargetOs::Windows
    } else {
        TargetOs::Linux
    }
}

/// Assembles `tmplay.app`: the executable, the plist Launch Services reads and
/// the `.icns` compiled from the drawn icon.
fn bundle_macos(app: &Path, exe: &Path, version: &str) -> Result<()> {
    let macos = app.join("Contents").join("MacOS");
    let resources = app.join("Contents").join("Resources");
    util::ensure_dir(&macos)?;
    util::ensure_dir(&resources)?;
    let bundled = macos.join("tmplay");
    util::copy(exe, &bundled)?;
    util::make_executable(&bundled)?;

    let iconset = resources.join("AppIcon.iconset");
    util::ensure_dir(&iconset)?;
    for (file, size) in ICONSET {
        let path = iconset.join(file);
        fs::write(&path, tmplay_icon::png(size)).with_context(|| format!("writing {}", path.display()))?;
    }
    let icns = resources.join("AppIcon.icns");
    let mut iconutil = Command::new("iconutil");
    iconutil.arg("-c").arg("icns").arg(&iconset).arg("-o").arg(&icns);
    util::run(&mut iconutil, "iconutil")?;
    util::remove_dir(&iconset)?;

    let plist = app.join("Contents").join("Info.plist");
    fs::write(&plist, info_plist(version)).with_context(|| format!("writing {}", plist.display()))?;

    // Ad-hoc signing gives the bundle one identity for a local build. It is
    // cosmetic without a Developer ID, so a refusal leaves the bundle as is.
    if let Some(codesign) = util::find_on_path("codesign") {
        let mut sign = Command::new(codesign);
        sign.arg("--force").arg("--sign").arg("-").arg(app);
        if let Ok(status) = sign.status()
            && !status.success()
        {
            eprintln!("xtask: ad-hoc codesign failed ({status}); the bundle is unsigned");
        }
    }
    Ok(())
}

/// The ten PNGs `iconutil` turns into an `.icns`, with the `@2x` pairs macOS
/// picks for a Retina display.
const ICONSET: [(&str, usize); 10] = [
    ("icon_16x16.png", 16),
    ("icon_16x16@2x.png", 32),
    ("icon_32x32.png", 32),
    ("icon_32x32@2x.png", 64),
    ("icon_128x128.png", 128),
    ("icon_128x128@2x.png", 256),
    ("icon_256x256.png", 256),
    ("icon_256x256@2x.png", 512),
    ("icon_512x512.png", 512),
    ("icon_512x512@2x.png", 1024),
];

fn info_plist(version: &str) -> String {
    let display = xml_escape(version);
    let build = xml_escape(&bundle_version(version));
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleDocumentTypes</key>
    <array>
        <dict>
            <key>CFBundleTypeName</key>
            <string>Media</string>
            <key>CFBundleTypeRole</key>
            <string>Viewer</string>
            <key>LSHandlerRank</key>
            <string>Alternate</string>
            <key>LSItemContentTypes</key>
            <array>
                <string>public.movie</string>
                <string>public.audio</string>
                <string>public.audiovisual-content</string>
            </array>
        </dict>
    </array>
    <key>CFBundleDisplayName</key>
    <string>tmplay</string>
    <key>CFBundleExecutable</key>
    <string>tmplay</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>CFBundleIdentifier</key>
    <string>io.github.sdgoij.tmplay</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>tmplay</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>{display}</string>
    <key>CFBundleVersion</key>
    <string>{build}</string>
    <key>LSApplicationCategoryType</key>
    <string>public.app-category.video</string>
    <key>LSMinimumSystemVersion</key>
    <string>11.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSPrincipalClass</key>
    <string>NSApplication</string>
</dict>
</plist>
"#
    )
}

/// CFBundleVersion is a period-separated list of integers; the display string
/// keeps the prerelease suffix that CFBundleShortVersionString may hold.
fn bundle_version(version: &str) -> String {
    let numeric: String = version
        .chars()
        .take_while(|character| character.is_ascii_digit() || *character == '.')
        .collect();
    let trimmed = numeric.trim_end_matches('.');
    if trimmed.is_empty() {
        "0".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Builds the Linux AppImage from the staged tree when `appimagetool` is
/// available (`APPIMAGETOOL` or `PATH`). Without one the tar.gz is still the
/// release, and the log says why the image is absent.
fn build_appimage(
    root: &Path,
    dist: &Path,
    name: &str,
    stage: &Path,
    target: &str,
    binary_name: &str,
) -> Result<Option<PathBuf>> {
    let tool = util::env_nonempty("APPIMAGETOOL")
        .map(PathBuf::from)
        .or_else(|| util::find_on_path("appimagetool"));
    let Some(tool) = tool else {
        eprintln!("xtask: no appimagetool, so no AppImage (set APPIMAGETOOL to one)");
        return Ok(None);
    };

    let appdir = dist.join(format!("{name}.AppDir"));
    util::remove_dir(&appdir)?;
    let bin_dir = appdir.join("usr").join("bin");
    let applications = appdir.join("usr").join("share").join("applications");
    let icons = appdir
        .join("usr")
        .join("share")
        .join("icons")
        .join("hicolor")
        .join("256x256")
        .join("apps");
    let doc = appdir.join("usr").join("share").join("doc").join(name);
    for directory in [&bin_dir, &applications, &icons, &doc] {
        util::ensure_dir(directory)?;
    }

    util::copy(&stage.join(binary_name), &bin_dir.join("tmplay"))?;
    util::make_executable(&bin_dir.join("tmplay"))?;
    let desktop = root.join("packaging").join("linux").join("tmplay.desktop");
    util::copy(&desktop, &applications.join("tmplay.desktop"))?;
    util::copy(&desktop, &appdir.join("tmplay.desktop"))?;
    let icon = tmplay_icon::png(256);
    for path in [appdir.join("tmplay.png"), icons.join("tmplay.png")] {
        fs::write(&path, &icon).with_context(|| format!("writing {}", path.display()))?;
    }
    for file in ["LICENSE.md", "README.md", "NOTICE.md"] {
        let source = stage.join(file);
        if source.is_file() {
            util::copy(&source, &doc.join(file))?;
        }
    }
    for entry in fs::read_dir(stage).with_context(|| format!("reading {}", stage.display()))? {
        let path = entry?.path();
        let Some(file) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if file.starts_with("LICENSE-FFmpeg-") {
            util::copy(&path, &doc.join(file))?;
        }
    }
    util::copy(
        &root.join("packaging").join("linux").join("AppRun"),
        &appdir.join("AppRun"),
    )?;
    util::make_executable(&appdir.join("AppRun"))?;

    let image = dist.join(format!("{name}.AppImage"));
    if image.exists() {
        fs::remove_file(&image).with_context(|| format!("removing {}", image.display()))?;
    }
    let arch = target.split('-').next().unwrap_or("x86_64");
    let mut command = Command::new(&tool);
    command
        .arg(&appdir)
        .arg(&image)
        .env("ARCH", arch)
        // A hosted runner has no FUSE; the tool runs extracted.
        .env("APPIMAGE_EXTRACT_AND_RUN", "1");
    let result = util::run(&mut command, "appimagetool");
    util::remove_dir(&appdir)?;
    result?;
    Ok(Some(image))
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

    #[test]
    fn each_target_names_its_packaging() {
        assert_eq!(target_os("x86_64-unknown-linux-gnu"), TargetOs::Linux);
        assert_eq!(target_os("aarch64-unknown-linux-gnu"), TargetOs::Linux);
        assert_eq!(target_os("x86_64-apple-darwin"), TargetOs::MacOs);
        assert_eq!(target_os("aarch64-apple-darwin"), TargetOs::MacOs);
        assert_eq!(target_os("x86_64-pc-windows-msvc"), TargetOs::Windows);
    }

    #[test]
    fn each_target_names_its_archive_format() {
        assert_eq!(
            archive_file_name("tmplay-0.1.0", TargetOs::Linux),
            "tmplay-0.1.0.tar.gz"
        );
        assert_eq!(archive_file_name("tmplay-0.1.0", TargetOs::MacOs), "tmplay-0.1.0.dmg");
        assert_eq!(archive_file_name("tmplay-0.1.0", TargetOs::Windows), "tmplay-0.1.0.zip");
    }

    #[test]
    fn a_prerelease_bundle_version_keeps_only_the_numbers() {
        assert_eq!(bundle_version("0.1.0-preview.1"), "0.1.0");
        assert_eq!(bundle_version("1.2.3"), "1.2.3");
        assert_eq!(bundle_version("2.0."), "2.0");
        assert_eq!(bundle_version("preview"), "0");
    }

    #[test]
    fn the_plist_names_the_bundle_the_icon_and_the_versions() {
        let plist = info_plist("0.1.0-preview.1");
        for expected in [
            "<key>CFBundleExecutable</key>\n    <string>tmplay</string>",
            "<key>CFBundleIconFile</key>\n    <string>AppIcon</string>",
            "<key>CFBundleIdentifier</key>\n    <string>io.github.sdgoij.tmplay</string>",
            "<key>CFBundlePackageType</key>\n    <string>APPL</string>",
            "<key>CFBundleDocumentTypes</key>",
            "<string>public.movie</string>",
            "<key>CFBundleShortVersionString</key>\n    <string>0.1.0-preview.1</string>",
            "<key>CFBundleVersion</key>\n    <string>0.1.0</string>",
            "<key>LSMinimumSystemVersion</key>\n    <string>11.0</string>",
        ] {
            assert!(plist.contains(expected), "the plist is missing {expected:?}");
        }
    }

    #[test]
    fn the_desktop_entry_matches_the_icon_and_the_executable() {
        let entry = include_str!("../../packaging/linux/tmplay.desktop");
        for expected in [
            "Exec=tmplay %U",
            "Icon=tmplay",
            "Terminal=false",
            "StartupWMClass=tmplay",
            "Categories=AudioVideo;",
        ] {
            assert!(entry.contains(expected), "the desktop entry is missing {expected:?}");
        }
    }
}
