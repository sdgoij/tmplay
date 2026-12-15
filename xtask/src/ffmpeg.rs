//! The pinned static FFmpeg: where the prefix lives, how it is built, packed,
//! published and installed, and how a build links it.

use crate::util;
use anyhow::{Context, Result, bail};
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The revision the static prefix is built from. Embedded so every task finds
/// it from any directory.
const PIN: &str = include_str!("../ffmpeg-source.pin");

/// The dav1d revision the prefix links, pinned like the FFmpeg source.
const DAV1D_PIN: &str = include_str!("../dav1d-source.pin");

/// Part of the release name. Bump it when the configure flags or the staged
/// files change: the pin alone does not describe those.
const RECIPE: u32 = 2;

/// The file in a prefix that names the release it was built or installed from.
/// A prefix at another tag is stale, whatever its libraries look like.
const MARKER: &str = ".ffmpeg-static";

const PARTS: [&str; 5] = ["avcodec", "avformat", "avutil", "swscale", "swresample"];

const CONFIGURE: [&str; 13] = [
    "--enable-static",
    "--disable-shared",
    "--enable-pic",
    "--enable-libdav1d",
    "--disable-programs",
    "--disable-doc",
    "--disable-avdevice",
    "--disable-avfilter",
    "--disable-network",
    "--disable-autodetect",
    "--disable-gpl",
    "--disable-nonfree",
    "--disable-version3",
];

struct Pin {
    url: String,
    branch: String,
    commit: String,
}

struct Identity {
    url: String,
    branch: String,
    commit: String,
    target: String,
    tag: String,
    asset: String,
}

fn pin_from(name: &str, text: &str) -> Result<Pin> {
    let mut url = None;
    let mut branch = None;
    let mut commit = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim().to_owned();
        match key.trim() {
            "url" => url = Some(value),
            "branch" => branch = Some(value),
            "commit" => commit = Some(value),
            _ => {}
        }
    }
    Ok(Pin {
        url: url.context(format!("{name} has no url line"))?,
        branch: branch.context(format!("{name} has no branch line"))?,
        commit: commit.context(format!("{name} has no commit line"))?,
    })
}

/// The FFmpeg revision the prefix is built from.
fn pin() -> Result<Pin> {
    pin_from("ffmpeg-source.pin", PIN)
}

/// The dav1d revision the prefix links.
fn dav1d_pin() -> Result<Pin> {
    pin_from("dav1d-source.pin", DAV1D_PIN)
}

fn target_arg(target: Option<&str>) -> Result<String> {
    match target {
        Some(target) if !target.is_empty() => Ok(target.to_owned()),
        _ => util::host_triple(),
    }
}

/// Refuses a target this host cannot build. Cross-compiling is set up for the
/// two macOS architectures only; a Linux or Windows prefix is native.
fn check_target(target: &str) -> Result<()> {
    let host = util::host_triple()?;
    if target == host {
        return Ok(());
    }
    if util::host_os() == "macos" && matches!(target, "aarch64-apple-darwin" | "x86_64-apple-darwin") {
        return Ok(());
    }
    bail!("{target} is not buildable on {host} (only the native triple and the two macOS architectures are supported)")
}

/// Sets the identity for a target: the pin, the triple the release names, and
/// the tag and asset that carry it.
fn identity(target: Option<&str>) -> Result<Identity> {
    let pin = pin()?;
    let target = target_arg(target)?;
    let tag = format!("ffmpeg-{}-{target}-r{RECIPE}", pin.commit);
    let asset = format!("ffmpeg-static-{}-{target}-r{RECIPE}.tar.gz", pin.commit);
    Ok(Identity {
        url: pin.url,
        branch: pin.branch,
        commit: pin.commit,
        target,
        tag,
        asset,
    })
}

fn cache_dir() -> Result<PathBuf> {
    let dir = util::env_nonempty("TMPLAY_FFMPEG_CACHE")
        .map_or_else(|| util::root().join("target").join("ffmpeg-static"), PathBuf::from);
    Ok(if dir.is_absolute() { dir } else { util::root().join(dir) })
}

fn prefix_for(target: &str) -> Result<PathBuf> {
    if let Some(prefix) = util::env_nonempty("TMPLAY_FFMPEG_STATIC") {
        let prefix = PathBuf::from(prefix);
        return Ok(if prefix.is_absolute() {
            prefix
        } else {
            util::root().join(prefix)
        });
    }
    let cache = cache_dir()?;
    Ok(if target == util::host_triple()? {
        cache.join("prefix")
    } else {
        cache.join(format!("prefix-{target}"))
    })
}

/// Where dav1d's source, build tree and staged prefix live. dav1d is a
/// dependency of the FFmpeg configure, so it gets its own trees under the
/// cache, one pair per target like the prefix.
fn dav1d_dir() -> Result<PathBuf> {
    Ok(cache_dir()?.join("dav1d"))
}

fn dav1d_src() -> Result<PathBuf> {
    Ok(dav1d_dir()?.join("src"))
}

fn dav1d_prefix(target: &str) -> Result<PathBuf> {
    let dir = dav1d_dir()?;
    Ok(if target == util::host_triple()? {
        dir.join("prefix")
    } else {
        dir.join(format!("prefix-{target}"))
    })
}

fn dav1d_build_dir(target: &str) -> Result<PathBuf> {
    let dir = dav1d_dir()?;
    Ok(if target == util::host_triple()? {
        dir.join("build")
    } else {
        dir.join(format!("build-{target}"))
    })
}

fn dav1d_lib_name() -> &'static str {
    if cfg!(windows) { "dav1d.lib" } else { "libdav1d.a" }
}

/// Meson installs a static target as `lib<name>.a` on every host, and its
/// pkg-config file asks for `-l<name>`, which an MSVC link reads as
/// `<name>.lib`. The two names coincide everywhere else, so the archive is
/// renamed here instead of leaving configure to fail its link test with
/// "dav1d >= 1.0.0 not found using pkg-config".
fn name_staged_library(lib_dir: &Path) -> Result<()> {
    let installed = lib_dir.join("libdav1d.a");
    let wanted = lib_dir.join(dav1d_lib_name());
    if installed == wanted || !installed.is_file() || wanted.is_file() {
        return Ok(());
    }
    fs::rename(&installed, &wanted).with_context(|| format!("renaming {} to {}", installed.display(), wanted.display()))
}

/// A dav1d stage carrying the pinned revision. The stamp is what makes a pin
/// bump rebuild the library: an unrelated recipe bump cannot copy the previous
/// revision's archive into the new prefix.
fn dav1d_ready(prefix: &Path, commit: &str) -> bool {
    prefix.join("lib").join(dav1d_lib_name()).is_file()
        && prefix.join("include").join("dav1d").join("dav1d.h").is_file()
        && fs::read_to_string(prefix.join(".dav1d-revision")).is_ok_and(|stamp| stamp.trim() == commit)
}

/// The directory everything else must agree on. `release` asks rather than
/// spelling it out, because a second idea of where the prefix lives is how the
/// licence copy once looked under `target/` while the fetch had installed it
/// under the runner's temp directory.
pub fn prefix_path(target: &str) -> Result<PathBuf> {
    check_target(target)?;
    prefix_for(target)
}

fn lib_name() -> &'static str {
    if cfg!(windows) { "avcodec.lib" } else { "libavcodec.a" }
}

fn ready(prefix: &Path) -> bool {
    prefix.join("lib").join(lib_name()).is_file() && prefix.join("include").join("libavutil").join("avutil.h").is_file()
}

/// The marker that records the tag a prefix holds for `target`. One prefix
/// directory can hold several targets' archives side by side -- a `.lib` and a
/// `.a` do not collide -- so the tag is per target, and a checkout whose
/// `target/` is shared between two operating systems does not reinstall one to
/// use the other.
fn marker_name(target: &str) -> String {
    format!("{MARKER}-{target}")
}

/// The tag a prefix was built or installed at for `target`, when it says. A
/// marker from before the split still names its target in the tag itself.
fn installed_tag(prefix: &Path, target: &str) -> Option<String> {
    let marker = prefix.join(marker_name(target));
    let marker = if marker.is_file() { marker } else { prefix.join(MARKER) };
    fs::read_to_string(marker).ok().map(|tag| tag.trim().to_owned())
}

/// A prefix that is complete and current: the recipe that built it is the
/// one that links it, so a configure change never relinks a stale one.
fn fresh(prefix: &Path, id: &Identity) -> bool {
    ready(prefix)
        && prefix.join("lib").join(dav1d_lib_name()).is_file()
        && installed_tag(prefix, &id.target).as_deref() == Some(id.tag.as_str())
}

/// Copies `from` over `to`, creating directories. A prefix from another target
/// adds files with other names -- `avcodec.lib` sits beside `libavcodec.a` -- so
/// a merge keeps both. The files whose names do collide are the headers and the
/// licence copies, which are the same text either way.
fn merge_into(from: &Path, to: &Path) -> Result<()> {
    util::ensure_dir(to)?;
    for entry in fs::read_dir(from).with_context(|| format!("reading {}", from.display()))? {
        let entry = entry?;
        // The archive carries the marker of the target that packed it. Copying
        // it would claim the prefix for that target and send the other one
        // back to the download, which is the turn-taking the merge removes.
        if entry.file_name().to_string_lossy().starts_with(MARKER) {
            continue;
        }
        let path = entry.path();
        let destination = to.join(entry.file_name());
        if path.is_dir() {
            merge_into(&path, &destination)?;
        } else {
            util::copy(&path, &destination)?;
        }
    }
    Ok(())
}

/// Prints `tag=` and `asset=` for a target, which is what the workflow reads.
pub fn resolve(target: Option<&str>) -> Result<()> {
    let id = identity(target)?;
    println!("tag={}", id.tag);
    println!("asset={}", id.asset);
    Ok(())
}

pub fn prefix(target: Option<&str>) -> Result<()> {
    let target = target_arg(target)?;
    println!("{}", prefix_path(&target)?.display());
    Ok(())
}

pub fn build(target: Option<&str>) -> Result<()> {
    let target = target_arg(target)?;
    check_target(&target)?;
    let prefix = prefix_for(&target)?;
    let id = identity(Some(&target))?;
    if id.url.is_empty() || id.branch.is_empty() {
        bail!("ffmpeg-source.pin needs url and branch");
    }
    // An explicit TMPLAY_FFMPEG_STATIC asks for a rebuild into that directory,
    // even when it already holds a prefix. A prefix at another recipe is not
    // current: a configure change must not link the objects a previous
    // recipe staged.
    if util::env_nonempty("TMPLAY_FFMPEG_STATIC").is_none() && fresh(&prefix, &id) {
        eprintln!("xtask: {} is already built", prefix.display());
        return Ok(());
    }
    if !util::msvc_ready() {
        bail!(
            "no MSVC build environment: install Visual Studio's \"Desktop development with C++\" workload \
             (cl, INCLUDE and LIB), or run from an x64 Native Tools Command Prompt"
        );
    }

    // Pin what the archive will run on. Without this the minimum macOS follows
    // the runner's SDK, so a release would quietly stop running on older
    // systems when GitHub moves its Xcode. 11.0 is Apple silicon's floor, and
    // x86_64 matches it.
    let deployment = (util::host_os() == "macos").then(|| {
        util::env_nonempty("MACOSX_DEPLOYMENT_TARGET")
            .map_or_else(|| "11.0".to_owned(), |value| value.to_string_lossy().into_owned())
    });

    // x86 FFmpeg's assembly needs an assembler. Configure falls back to
    // `--disable-x86asm` without one, which is a crippled build a release
    // should not ship.
    if util::host_os() == "macos" && target.starts_with("x86_64-") {
        let assembler = util::find_on_path("nasm").or_else(|| util::find_on_path("yasm"));
        if assembler.is_none() {
            bail!("nasm or yasm is required for {target} (brew install nasm)");
        }
    }

    let cache = cache_dir()?;
    util::ensure_dir(&cache)?;
    let src = cache.join("src");
    clone_source(&id, &src)?;
    checkout_pin(&id, &src)?;

    // dav1d before FFmpeg: the configure below links it through pkg-config,
    // and configure fails outright without it.
    build_dav1d(&dav1d_pin()?, &target, deployment.as_deref())?;

    let mut flags: Vec<String> = CONFIGURE.iter().map(|flag| (*flag).to_owned()).collect();
    if let Some(deployment) = &deployment {
        flags.push(format!("--extra-cflags=-mmacosx-version-min={deployment}"));
        flags.push(format!("--extra-ldflags=-mmacosx-version-min={deployment}"));
    }
    if target != util::host_triple()? {
        // One SDK, two architectures: clang selects the slice with `--target`,
        // and `--arch` tells FFmpeg which assembly to assemble.
        let arch = match target.as_str() {
            "aarch64-apple-darwin" => "aarch64",
            "x86_64-apple-darwin" => "x86_64",
            _ => bail!("no configure mapping for {target}"),
        };
        flags.push("--enable-cross-compile".to_owned());
        flags.push(format!("--arch={arch}"));
        flags.push("--target-os=darwin".to_owned());
        flags.push(format!("--extra-cflags=--target={target}"));
        flags.push(format!("--extra-ldflags=--target={target}"));
    }

    // A stale Makefile from another configure is worse than a rebuild.
    let mut distclean = Command::new("make");
    distclean
        .arg("distclean")
        .current_dir(&src)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // distclean fails on a fresh clone; the configure below is what matters.
    let _ = distclean.status();

    let mut configure = if cfg!(windows) {
        let mut command = Command::new("sh");
        command.arg("./configure").arg("--toolchain=msvc");
        command
    } else {
        Command::new("./configure")
    };
    configure
        .args(&flags)
        .arg(format!("--prefix={}", util::msys(&prefix)))
        .current_dir(&src);
    if let Some(deployment) = &deployment {
        configure.env("MACOSX_DEPLOYMENT_TARGET", deployment);
    }
    // FFmpeg's configure finds libdav1d through pkg-config, and the staged
    // dav1d.pc names its own stage directory.
    configure.env(
        "PKG_CONFIG_PATH",
        util::msys(&dav1d_prefix(&target)?.join("lib").join("pkgconfig")),
    );
    util::with_msvc_tools(&mut configure);
    util::run(&mut configure, "configure")?;

    let jobs = env::var("JOBS")
        .ok()
        .filter(|jobs| !jobs.is_empty())
        .unwrap_or_else(|| "8".to_owned());
    eprintln!("xtask: building FFmpeg");
    let mut make = Command::new("make");
    make.arg(format!("-j{jobs}")).current_dir(&src);
    if let Some(deployment) = &deployment {
        make.env("MACOSX_DEPLOYMENT_TARGET", deployment);
    }
    util::with_msvc_tools(&mut make);
    util::run(&mut make, "make")?;

    // `make install` is not used: FFmpeg's header-install rule passes a
    // command line Git's `sh` truncates, and copying is uniform on both hosts.
    let include = prefix.join("include");
    util::remove_dir(&include)?;
    util::ensure_dir(&prefix.join("lib"))?;
    for part in PARTS {
        let source = src.join(format!("lib{part}"));
        let staged_include = include.join(format!("lib{part}"));
        util::ensure_dir(&staged_include)?;
        let library = if cfg!(windows) {
            source.join(format!("{part}.lib"))
        } else {
            source.join(format!("lib{part}.a"))
        };
        let name = library.file_name().context("library has no file name")?;
        util::copy(&library, &prefix.join("lib").join(name))?;
        for entry in fs::read_dir(&source).with_context(|| format!("reading {}", source.display()))? {
            let entry = entry?;
            if entry.path().extension() == Some(OsStr::new("h")) {
                util::copy(&entry.path(), &staged_include.join(entry.file_name()))?;
            }
        }
    }
    for licence in ["COPYING.LGPLv2.1", "COPYING.LGPLv3"] {
        util::copy(&src.join(licence), &prefix.join(licence))?;
    }
    // dav1d is BSD-2-Clause; its text travels under its own name.
    util::copy(&dav1d_src()?.join("COPYING"), &prefix.join("COPYING.dav1d"))?;
    // FFmpeg's libavcodec.a carries dav1d's wrapper, and the sys crate links
    // the prefix's five core libraries but not dav1d; media's build script
    // links it from this same directory, so it travels in the prefix.
    util::copy(
        &dav1d_prefix(&target)?.join("lib").join(dav1d_lib_name()),
        &prefix.join("lib").join(dav1d_lib_name()),
    )?;
    let marker = prefix.join(marker_name(&id.target));
    fs::write(&marker, format!("{}\n", id.tag)).with_context(|| format!("writing {}", marker.display()))?;
    // A rebuild in place must relink even though the tag did not move: the
    // configure line may have changed while the release name did not.
    relink(&id, true)?;

    eprintln!("xtask: {} is ready for {}", prefix.display(), id.tag);
    Ok(())
}

/// The prefix a `target/` directory was last linked against. One per target: a
/// checkout shared between two operating systems records both, so switching
/// does not clean a crate that does not need cleaning.
fn linked_stamp(target: &str) -> PathBuf {
    util::root().join("target").join(format!(".ffmpeg-prefix-{target}"))
}

/// Whether the tree has to relink: a prefix at another tag, or none recorded.
fn needs_relink(linked: Option<&str>, tag: &str, force: bool) -> bool {
    force || linked.map(str::trim) != Some(tag)
}

/// Drops the sys crate so the next build links this prefix.
///
/// `FFMPEG_DIR` keeps its path when a prefix is republished -- only the files
/// change -- so cargo sees no reason to relink. A `target/` restored from a
/// cache then keeps a binary linked against the previous archive, which is how
/// a cached CI target ran its AV1 tests against an r1-era binary and reported
/// `Function not implemented`.
fn relink(id: &Identity, force: bool) -> Result<()> {
    let tag = id.tag.as_str();
    let stamp = linked_stamp(&id.target);
    let linked = fs::read_to_string(&stamp).ok();
    if !needs_relink(linked.as_deref(), tag, force) {
        return Ok(());
    }
    // Best effort: the `cargo run` that started this task may hold the lock, and
    // nothing to clean is not a failure. Only a clean that ran records the tag,
    // so a skipped one is retried next time.
    let mut clean = Command::new(util::cargo());
    clean
        .args(["clean", "-p", "ffmpeg-sys-next"])
        .current_dir(util::root())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if !clean.status().is_ok_and(|status| status.success()) {
        return Ok(());
    }
    fs::write(&stamp, format!("{tag}\n")).with_context(|| format!("writing {}", stamp.display()))
}

/// Builds dav1d for a target and stages its static library and headers.
///
/// dav1d is meson-based and pinned like FFmpeg. The stage is what
/// `PKG_CONFIG_PATH` points at when FFmpeg's configure looks for it, and
/// the library is what the FFmpeg link then resolves `-ldav1d` against.
fn build_dav1d(pin: &Pin, target: &str, deployment: Option<&str>) -> Result<()> {
    let stage = dav1d_prefix(target)?;
    if dav1d_ready(&stage, &pin.commit) {
        eprintln!("xtask: {} is already built", stage.display());
        return Ok(());
    }
    for tool in ["meson", "ninja", "pkg-config"] {
        if util::find_on_path(tool).is_none() {
            bail!(
                "{tool} is required to build dav1d. Install meson, ninja and pkg-config: \
                 `apt-get install meson ninja-build pkg-config` on Debian, \
                 `brew install meson ninja pkg-config` on macOS, \
                 `python -m pip install meson ninja` and `choco install pkgconfiglite` on Windows"
            );
        }
    }

    let dir = dav1d_dir()?;
    let src = dav1d_src()?;
    util::ensure_dir(&dir)?;
    let id = Identity {
        url: pin.url.clone(),
        branch: pin.branch.clone(),
        commit: pin.commit.clone(),
        target: target.to_owned(),
        tag: String::new(),
        asset: String::new(),
    };
    clone_source(&id, &src)?;
    checkout_pin(&id, &src)?;

    let build_dir = dav1d_build_dir(target)?;
    util::remove_dir(&build_dir)?;
    util::remove_dir(&stage)?;
    let mut setup = Command::new("meson");
    setup
        .arg("setup")
        .arg(util::msys(&build_dir))
        .arg(util::msys(&src))
        .arg(format!("--prefix={}", util::msys(&stage)))
        .arg("--libdir=lib")
        .arg("--buildtype=release")
        .arg("-Ddefault_library=static")
        // Only the library is vendored. Leaving tools and tests on makes a
        // cross build link dav1d's test executables with the host clang, which
        // rejects the target's objects (observed for aarch64 on the Intel
        // macOS runner).
        .arg("-Denable_tools=false")
        .arg("-Denable_tests=false");
    // The prefix is linked into a `crt-static` Rust binary and FFmpeg's own
    // objects use the static CRT, so dav1d has to as well. meson's release
    // default is `/MD`, which leaves every CRT symbol in the archive imported
    // from the DLL; FFmpeg's configure then fails its link test on
    // `__imp__aligned_malloc` and reports dav1d missing rather than mismatched.
    if cfg!(windows) {
        setup.arg("-Db_vscrt=mt");
    }
    if target != util::host_triple()? {
        let cross = dir.join(format!("meson-{target}.ini"));
        fs::write(&cross, meson_cross_file(target, deployment)?)
            .with_context(|| format!("writing {}", cross.display()))?;
        setup.arg(format!("--cross-file={}", util::msys(&cross)));
    }
    if let Some(deployment) = deployment {
        setup.env("MACOSX_DEPLOYMENT_TARGET", deployment);
    }
    util::with_msvc_tools(&mut setup);
    util::run(&mut setup, "meson setup")?;

    let mut compile = Command::new("meson");
    compile.arg("compile").arg("-C").arg(util::msys(&build_dir));
    util::with_msvc_tools(&mut compile);
    util::run(&mut compile, "meson compile")?;

    let mut install = Command::new("meson");
    install.arg("install").arg("-C").arg(util::msys(&build_dir));
    util::with_msvc_tools(&mut install);
    util::run(&mut install, "meson install")?;
    name_staged_library(&stage.join("lib"))?;
    let stamp = stage.join(".dav1d-revision");
    fs::write(&stamp, format!("{}\n", pin.commit)).with_context(|| format!("writing {}", stamp.display()))?;
    eprintln!("xtask: dav1d is staged at {}", stage.display());
    Ok(())
}

/// A meson cross file for the second macOS architecture, the same one-SDK,
/// two-slices trick the FFmpeg configure uses: clang selects the slice with
/// `--target`, and the deployment floor travels with it.
fn meson_cross_file(target: &str, deployment: Option<&str>) -> Result<String> {
    let (family, cpu) = match target {
        "aarch64-apple-darwin" => ("aarch64", "aarch64"),
        "x86_64-apple-darwin" => ("x86_64", "x86_64"),
        _ => bail!("no meson cross mapping for {target}"),
    };
    let min = deployment.unwrap_or("11.0");
    // `c_link_args` carries the target too: clang selects the slice at link
    // time as well, so an executable built during the cross configure does not
    // fall back to the host architecture.
    Ok(format!(
        "[binaries]\nc = 'clang'\nar = 'ar'\nstrip = 'strip'\n\n[host_machine]\nsystem = 'darwin'\ncpu_family = '{family}'\ncpu = '{cpu}'\nendian = 'little'\n\n[built-in options]\nc_args = ['--target={target}', '-mmacosx-version-min={min}']\nc_link_args = ['--target={target}', '-mmacosx-version-min={min}']\n"
    ))
}

fn clone_source(id: &Identity, src: &Path) -> Result<()> {
    if src.join(".git").is_dir() {
        return Ok(());
    }
    eprintln!("xtask: cloning {} ({})", id.url, id.branch);
    // Blobless, not shallow: the pin is a commit behind the branch tip, and
    // GitHub will not serve that commit by hash alone to a shallow clone.
    let mut clone = Command::new("git");
    clone
        .arg("-c")
        .arg("core.autocrlf=false")
        .arg("clone")
        .arg("--filter=blob:none")
        .arg("--single-branch")
        .arg("--branch")
        .arg(&id.branch)
        .arg(&id.url)
        .arg(src);
    util::run(&mut clone, "git clone")
}

fn checkout(src: &Path, commit: &str) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(src)
        .arg("checkout")
        .arg("--detach")
        .arg(commit)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn fetch_commit(src: &Path, commit: &str) {
    // A partial clone may not serve the pin; asking by the full id is the
    // retry, and a clone that still lacks it is removed and made again.
    let _ = Command::new("git")
        .arg("-C")
        .arg(src)
        .arg("fetch")
        .arg("--filter=blob:none")
        .arg("origin")
        .arg(commit)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn checkout_pin(id: &Identity, src: &Path) -> Result<()> {
    if checkout(src, &id.commit) {
        return Ok(());
    }
    eprintln!("xtask: {} has no {}; fetching it", src.display(), id.commit);
    fetch_commit(src, &id.commit);
    if checkout(src, &id.commit) {
        return Ok(());
    }
    eprintln!("xtask: cloning again");
    util::remove_dir(src)?;
    clone_source(id, src)?;
    fetch_commit(src, &id.commit);
    if !checkout(src, &id.commit) {
        bail!("{} does not serve {} on {}", id.url, id.commit, id.branch);
    }
    Ok(())
}

pub fn pack(target: Option<&str>) -> Result<()> {
    let target = target_arg(target)?;
    check_target(&target)?;
    let prefix = prefix_for(&target)?;
    let id = identity(Some(&target))?;
    if !fresh(&prefix, &id) {
        bail!(
            "{} has no current {} prefix; run `cargo xtask ffmpeg build` first",
            prefix.display(),
            id.tag
        );
    }
    // `target/`, not `dist/`: the archive jobs upload `dist/*` for the release,
    // and a packed prefix in there would be published as a release asset. The
    // name is not `ffmpeg-static`: that is the source and prefix cache.
    let out = util::root().join("target").join("ffmpeg-asset");
    util::remove_dir(&out)?;
    util::ensure_dir(&out)?;
    let asset = out.join(&id.asset);
    let parent = prefix.parent().context("the prefix has no parent")?;
    let name = prefix.file_name().context("the prefix has no file name")?;
    let mut tar = Command::new(util::tar());
    tar.arg("-czf").arg(&asset).arg("-C").arg(parent).arg(name);
    util::run(&mut tar, "tar")?;
    let digest = util::sha256_file(&asset)?;
    let sums = out.join("SHA256SUMS");
    fs::write(&sums, format!("{digest}  {}\n", id.asset)).with_context(|| format!("writing {}", sums.display()))?;
    eprintln!("xtask: {}", asset.display());
    Ok(())
}

pub fn publish(target: Option<&str>) -> Result<()> {
    let id = identity(target)?;
    let out = util::root().join("target").join("ffmpeg-asset");
    let asset = out.join(&id.asset);
    let sums = out.join("SHA256SUMS");
    if !asset.is_file() || !sums.is_file() {
        bail!("run `cargo xtask ffmpeg pack` first");
    }
    let short: String = id.commit.chars().take(12).collect();
    let notes = format!(
        "Static FFmpeg prefix for tmplay, built from commit `{}` on `{}` with the `xtask` crate.\n\n- source: `{}`, `{}`\n- payload: the prefix directory (`include/`, `lib/` and the licence copies)\n- consumed by the archive jobs in `ci.yml` and by `cargo xtask ffmpeg fetch`",
        id.commit, id.target, id.url, id.branch
    );
    let exists = Command::new("gh")
        .arg("release")
        .arg("view")
        .arg(&id.tag)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    let mut gh = Command::new("gh");
    gh.arg("release");
    if exists {
        gh.arg("upload").arg(&id.tag).arg(&asset).arg(&sums).arg("--clobber");
    } else {
        gh.arg("create")
            .arg(&id.tag)
            .arg(&asset)
            .arg(&sums)
            .arg("--prerelease")
            .arg("--title")
            .arg(format!("FFmpeg static {short} ({})", id.target))
            .arg("--notes")
            .arg(&notes);
    }
    util::run(&mut gh, "gh release")?;
    eprintln!("xtask: published {}", id.tag);
    Ok(())
}

pub fn fetch(target: Option<&str>) -> Result<()> {
    let target = target_arg(target)?;
    check_target(&target)?;
    let prefix = prefix_for(&target)?;
    let id = identity(Some(&target))?;
    let installed = installed_tag(&prefix, &id.target).unwrap_or_default();
    if installed == id.tag && ready(&prefix) {
        relink(&id, false)?;
        eprintln!("xtask: {} is already installed at {}", id.tag, prefix.display());
        return Ok(());
    }

    let base = match util::env_nonempty("TMPLAY_FFMPEG_BASE") {
        Some(base) => base.to_string_lossy().into_owned(),
        None => {
            let repo = env::var("GITHUB_REPOSITORY").unwrap_or_else(|_| "sdgoij/tmplay".to_owned());
            format!("https://github.com/{repo}/releases/download/{}", id.tag)
        }
    };
    let base = base.trim_end_matches('/').to_owned();

    let tmp = cache_dir()?.join("download");
    util::remove_dir(&tmp)?;
    util::ensure_dir(&tmp)?;
    eprintln!("xtask: fetching {}", id.asset);
    let asset = tmp.join(&id.asset);
    let url = format!("{base}/{}", id.asset);
    let downloaded = Command::new("curl")
        .args(["--silent", "--show-error", "--location", "--fail", "--output"])
        .arg(&asset)
        .arg(&url)
        .status()
        .is_ok_and(|status| status.success());
    if !downloaded {
        util::remove_dir(&tmp)?;
        bail!(
            "no published prefix at {url}; build one with `cargo xtask static`, or publish this pin with the FFmpeg workflow"
        );
    }
    let sums = tmp.join("SHA256SUMS");
    let sums_url = format!("{base}/SHA256SUMS");
    let downloaded = Command::new("curl")
        .args(["--silent", "--show-error", "--location", "--fail", "--output"])
        .arg(&sums)
        .arg(&sums_url)
        .status()
        .is_ok_and(|status| status.success());
    if !downloaded {
        util::remove_dir(&tmp)?;
        bail!("{base} has no SHA256SUMS");
    }
    let text = fs::read_to_string(&sums).with_context(|| format!("reading {}", sums.display()))?;
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let Some((expected, name)) = line.split_once(char::is_whitespace) else {
            bail!("malformed SHA256SUMS line: {line}");
        };
        let name = name.trim().trim_start_matches('*');
        let path = tmp.join(name);
        if !path.is_file() {
            bail!("SHA256SUMS names {name}, which is not in the download");
        }
        if !util::sha256_file(&path)?.eq_ignore_ascii_case(expected) {
            util::remove_dir(&tmp)?;
            bail!("checksum mismatch for {name}");
        }
    }

    // The archive and the prefix share a name, so it is unpacked beside the
    // prefix and copied in. A second target's fetch must not delete the first
    // one's archives and headers.
    let unpack = tmp.join("unpack");
    util::ensure_dir(&unpack)?;
    let mut tar = Command::new(util::tar());
    tar.arg("-xzf").arg(&asset).arg("-C").arg(&unpack);
    util::run(&mut tar, "tar")?;
    let staged = staged_prefix_dir(&unpack, &target);
    if !ready(&staged) {
        bail!("{} did not contain lib/{}", id.asset, lib_name());
    }
    if !staged.join("lib").join(dav1d_lib_name()).is_file() {
        bail!("{} did not contain lib/{}", id.asset, dav1d_lib_name());
    }
    merge_into(&staged, &prefix)?;
    util::remove_dir(&tmp)?;
    let marker = prefix.join(marker_name(&id.target));
    fs::write(&marker, format!("{}\n", id.tag)).with_context(|| format!("writing {}", marker.display()))?;
    relink(&id, false)?;
    eprintln!("xtask: installed {} at {}", id.tag, prefix.display());
    Ok(())
}

/// The prefix directory inside a packed archive. A host build packs `prefix`;
/// a cross build's cache lives in `prefix-<target>`, and `pack` archives that
/// directory under its own name.
fn staged_prefix_dir(unpack: &Path, target: &str) -> PathBuf {
    let host = unpack.join("prefix");
    if ready(&host) {
        host
    } else {
        unpack.join(format!("prefix-{target}"))
    }
}

/// Reports what the prefix needs on this host and which of it is missing.
///
/// The fetch path needs almost nothing and a source build needs a C toolchain,
/// so a missing tool is reported rather than treated as an error: which of the
/// two a caller wants is theirs to decide.
pub fn doctor() -> Result<()> {
    let target = util::host_triple()?;
    println!("host: {target}");
    let prefix = prefix_for(&target)?;
    let id = identity(Some(&target))?;
    println!("prefix: {} ({})", prefix.display(), state(&prefix, &id));

    let mut missing = Vec::new();
    println!("fetch: {}", report(&["curl", "tar"], &mut missing));
    let mut tools = vec!["meson", "ninja", "pkg-config"];
    if target.starts_with("x86_64") {
        tools.push("nasm");
    }
    if cfg!(windows) {
        tools.extend(["cl", "sh", "make"]);
    }
    let mut missing = Vec::new();
    println!("build: {}", report(&tools, &mut missing));
    if !missing.is_empty() {
        println!("install: {}", install_hint());
    }
    Ok(())
}

fn state(prefix: &Path, id: &Identity) -> &'static str {
    if fresh(prefix, id) {
        "current"
    } else if ready(prefix) {
        "stale: another pin or recipe"
    } else {
        "absent"
    }
}

fn report(tools: &[&str], missing: &mut Vec<String>) -> String {
    tools
        .iter()
        .map(|tool| match util::find_on_path(tool) {
            Some(_) => format!("{tool} ok"),
            None => {
                missing.push((*tool).to_owned());
                format!("{tool} MISSING")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn install_hint() -> &'static str {
    match util::host_os() {
        "windows" => {
            "Visual Studio's \"Desktop development with C++\" for cl; py -m pip install meson ninja; \
             choco install pkgconfiglite nasm make"
        }
        "macos" => "brew install meson ninja pkg-config nasm",
        _ => "sudo apt-get install meson ninja-build pkg-config nasm yasm",
    }
}

/// Build tmplay with the static FFmpeg for a target (default: the host).
pub fn static_build(target: Option<&str>) -> Result<()> {
    let target = target_arg(target)?;
    check_target(&target)?;
    let prefix = prefix_for(&target)?;
    let id = identity(Some(&target))?;
    if !fresh(&prefix, &id) {
        build(Some(&target))?;
    }
    if !ready(&prefix) {
        bail!("{} is missing the static FFmpeg prefix", prefix.display());
    }

    util::ensure_rust_target(&target)?;

    let mut build = Command::new(util::cargo());
    build
        .args(["build", "--release", "-p", "tmplay", "--target", &target])
        .current_dir(util::root())
        // `.cargo/config.toml` already names the host prefix; this wins over
        // `[env]` so a cross target gets its own `prefix-<triple>`.
        .env("FFMPEG_DIR", util::msys(&prefix));
    if util::host_os() == "macos" {
        let deployment = util::env_nonempty("MACOSX_DEPLOYMENT_TARGET")
            .map_or_else(|| "11.0".to_owned(), |value| value.to_string_lossy().into_owned());
        build.env("MACOSX_DEPLOYMENT_TARGET", deployment);
    }
    util::with_msvc_tools(&mut build);
    util::run(&mut build, "cargo build")?;
    eprintln!(
        "xtask: tmplay for {target} links FFmpeg statically (prefix {})",
        prefix.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dav1d_stage_at_another_revision_is_not_ready() {
        let dir = env::temp_dir().join(format!("tmplay-dav1d-stage-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("lib")).expect("a lib directory");
        fs::create_dir_all(dir.join("include").join("dav1d")).expect("a header directory");
        fs::write(dir.join("lib").join(dav1d_lib_name()), b"").expect("an archive");
        fs::write(dir.join("include").join("dav1d").join("dav1d.h"), b"").expect("a header");
        fs::write(dir.join(".dav1d-revision"), "aaa\n").expect("a stamp");

        assert!(dav1d_ready(&dir, "aaa"), "the staged revision is current");
        assert!(!dav1d_ready(&dir, "bbb"), "another revision rebuilds");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cross_target_archive_unpacks_its_own_prefix_directory() {
        let dir = env::temp_dir().join(format!("tmplay-fetch-unpack-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let target = "aarch64-apple-darwin";
        let staged = dir.join(format!("prefix-{target}"));
        fs::create_dir_all(staged.join("lib")).expect("a lib directory");
        fs::create_dir_all(staged.join("include").join("libavutil")).expect("an include directory");
        fs::write(staged.join("lib").join(lib_name()), b"").expect("an archive");
        fs::write(staged.join("include").join("libavutil").join("avutil.h"), b"").expect("a header");

        assert_eq!(staged_prefix_dir(&dir, target), staged);

        let host = dir.join("prefix");
        fs::create_dir_all(host.join("lib")).expect("a lib directory");
        fs::create_dir_all(host.join("include").join("libavutil")).expect("an include directory");
        fs::write(host.join("lib").join(lib_name()), b"").expect("an archive");
        fs::write(host.join("include").join("libavutil").join("avutil.h"), b"").expect("a header");
        assert_eq!(staged_prefix_dir(&dir, target), host);

        let _ = fs::remove_dir_all(&dir);
    }

    /// A job that can build the prefix can build dav1d too, so it has to install
    /// the tools that build takes. The gate installed `nasm` and `make` only, so
    /// moving the pin to a recipe with dav1d in it failed every runner at
    /// `meson is required` instead of building the prefix.
    #[test]
    fn a_job_that_builds_the_prefix_installs_the_dav1d_tools() {
        let workflows = [
            ("ci.yml", include_str!("../../.github/workflows/ci.yml")),
            ("ffmpeg.yml", include_str!("../../.github/workflows/ffmpeg.yml")),
        ];
        let mut checked = 0;
        for (file, text) in workflows {
            for (job, body) in job_blocks(text) {
                if !body.contains("xtask ffmpeg build") {
                    continue;
                }
                checked += 1;
                for tool in ["meson", "ninja", "pkg-config"] {
                    assert!(
                        installs(&body, tool),
                        "`{file}` job `{job}` runs `cargo xtask ffmpeg build` but never installs {tool}"
                    );
                }
            }
        }
        assert!(checked > 0, "no job builds the prefix, so the scan proves nothing");
    }

    /// The pure-Rust jobs exist to prove the backend builds and archives with
    /// no FFmpeg tools, prefix or fetch. If one of them starts installing the
    /// FFmpeg toolchain or asking `xtask` for a prefix, the job stops proving
    /// that a clean Rust checkout is enough.
    #[test]
    fn the_pure_jobs_stay_free_of_ffmpeg() {
        let text = include_str!("../../.github/workflows/ci.yml");
        let jobs = job_blocks(text);
        let mut checked = 0;
        for (job, body) in &jobs {
            if job != "pure" && job != "archive_pure" {
                continue;
            }
            checked += 1;
            let lower = body.to_lowercase();
            for forbidden in ["ffmpeg", "nasm", "yasm", "meson", "ninja"] {
                assert!(
                    !lower.contains(forbidden),
                    "`ci.yml` job `{job}` mentions {forbidden}; it must not use the FFmpeg toolchain"
                );
            }
        }
        assert_eq!(checked, 2, "expected the `pure` and `archive_pure` jobs in ci.yml");
    }

    /// Every recipe that compiles or runs the workspace links the static prefix,
    /// so each one has to install it first. `gui` was added without `_ffmpeg`,
    /// and the first Linux run died at the link with "could not find native
    /// static library `avcodec`". The recipe list is data, so a test can hold
    /// it.
    #[test]
    fn a_recipe_that_builds_the_workspace_installs_the_prefix() {
        let mut checked = 0;
        for (name, dependencies, body) in recipe_blocks(include_str!("../../Justfile")) {
            let runs_cargo = ["{{cargo}} run", "{{cargo}} build", "{{cargo}} test", "{{cargo}} clippy"]
                .iter()
                .any(|command| body.contains(command));
            if !runs_cargo {
                continue;
            }
            // The pure-Rust recipes are the exception (ADR 014): they must
            // never install or link the FFmpeg prefix.
            if body.contains("--features pure-rust") {
                assert!(
                    body.contains("--no-default-features"),
                    "recipe `{name}` enables pure-rust without --no-default-features"
                );
                assert!(
                    !dependencies
                        .split_whitespace()
                        .any(|dependency| dependency == "_ffmpeg"),
                    "recipe `{name}` builds the pure backend but depends on `_ffmpeg`"
                );
                continue;
            }
            checked += 1;
            assert!(
                dependencies
                    .split_whitespace()
                    .any(|dependency| dependency == "_ffmpeg"),
                "recipe `{name}` runs cargo but does not depend on `_ffmpeg`"
            );
        }
        assert!(checked > 0, "no recipe runs cargo, so the scan proves nothing");
    }

    /// `sh` reads an unquoted `D:\downloads\file.mkv` as escape sequences, so
    /// the player was asked for `D:downloadsfile.mkv`. `play` quotes its file;
    /// `gui` passed its arguments through raw until it learned to as well.
    #[test]
    fn the_window_recipe_quotes_the_file_it_opens() {
        let gui = recipe_blocks(include_str!("../../Justfile"))
            .into_iter()
            .find(|(name, _, _)| name == "gui")
            .expect("a `gui` recipe");
        assert!(
            gui.2.contains("quote(file)"),
            "`just gui` hands its file to sh unquoted, so a Windows path loses its backslashes"
        );
    }

    /// A shared `target/` used to make the two operating systems take turns:
    /// each fetch deleted the other's prefix, so `just play` re-downloaded
    /// FFmpeg on every switch. Each target records its own tag instead.
    #[test]
    fn each_target_keeps_its_own_marker() {
        let dir = env::temp_dir().join(format!("tmplay-prefix-markers-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("a prefix directory");
        let windows = "x86_64-pc-windows-msvc";
        let linux = "x86_64-unknown-linux-gnu";
        fs::write(dir.join(marker_name(windows)), "ffmpeg-a-windows\n").expect("a marker");
        fs::write(dir.join(marker_name(linux)), "ffmpeg-a-linux\n").expect("a marker");

        assert_eq!(installed_tag(&dir, windows).as_deref(), Some("ffmpeg-a-windows"));
        assert_eq!(installed_tag(&dir, linux).as_deref(), Some("ffmpeg-a-linux"));
        assert_eq!(
            installed_tag(&dir, "aarch64-apple-darwin"),
            None,
            "a target that never installed anything"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// A prefix installed before the marker was per target names its target in
    /// the tag, so the old marker still answers for the target that wrote it and
    /// not for the other one.
    #[test]
    fn a_marker_from_before_the_split_still_names_its_target() {
        let dir = env::temp_dir().join(format!("tmplay-prefix-legacy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("a prefix directory");
        let linux = "x86_64-unknown-linux-gnu";
        fs::write(dir.join(MARKER), "ffmpeg-a-linux\n").expect("a marker");

        assert_eq!(installed_tag(&dir, linux).as_deref(), Some("ffmpeg-a-linux"));

        fs::write(dir.join(marker_name(linux)), "ffmpeg-b-linux\n").expect("a marker");
        assert_eq!(
            installed_tag(&dir, linux).as_deref(),
            Some("ffmpeg-b-linux"),
            "the new marker wins"
        );
        assert_eq!(
            installed_tag(&dir, "x86_64-pc-windows-msvc").as_deref(),
            Some("ffmpeg-a-linux"),
            "the old marker is all another target has, and its tag names the Linux target"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fetching_another_target_keeps_the_first_ones_archives() {
        let dir = env::temp_dir().join(format!("tmplay-prefix-merge-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let staged = dir.join("staged");
        let prefix = dir.join("prefix");
        fs::create_dir_all(prefix.join("lib")).expect("a lib directory");
        fs::write(prefix.join("lib").join("avcodec.lib"), b"windows").expect("an archive");
        fs::create_dir_all(staged.join("lib")).expect("a lib directory");
        fs::write(staged.join("lib").join("libavcodec.a"), b"linux").expect("an archive");
        fs::write(staged.join("COPYING.LGPLv3"), b"licence").expect("a licence");
        fs::write(staged.join(MARKER), "ffmpeg-a-linux\n").expect("the packed tag");
        fs::write(prefix.join(MARKER), "ffmpeg-a-windows\n").expect("the installed tag");

        merge_into(&staged, &prefix).expect("a merge");

        assert!(
            prefix.join("lib").join("avcodec.lib").is_file(),
            "the first target's archive"
        );
        assert!(
            prefix.join("lib").join("libavcodec.a").is_file(),
            "the second target's archive"
        );
        assert!(prefix.join("COPYING.LGPLv3").is_file(), "the licence copy");
        assert_eq!(
            fs::read_to_string(prefix.join(MARKER)).expect("the marker"),
            "ffmpeg-a-windows\n",
            "the packed marker must not claim the prefix"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// The Justfile's recipes: name, declared dependencies and body. A recipe
    /// header starts in the first column and ends at a `:`; assignments and
    /// `set` lines also hold a colon and are skipped, and an indented line
    /// belongs to the recipe above it.
    fn recipe_blocks(text: &str) -> Vec<(String, String, String)> {
        let mut recipes: Vec<(String, String, String)> = Vec::new();
        for line in text.lines() {
            if line.starts_with([' ', '\t']) {
                if let Some((_, _, body)) = recipes.last_mut() {
                    body.push_str(line);
                    body.push('\n');
                }
                continue;
            }
            if line.trim().is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((head, dependencies)) = line.split_once(':') else {
                continue;
            };
            if head.contains('=') || head.starts_with("set ") || head.starts_with("export ") {
                continue;
            }
            let Some(name) = head.split_whitespace().next() else {
                continue;
            };
            recipes.push((name.to_owned(), dependencies.trim().to_owned(), String::new()));
        }
        recipes
    }

    /// The workflow's jobs with their own bodies. A job is a key at the file's
    /// second indentation, `  gate:`, so a step's `name:` is not one. Comments
    /// are dropped: one that mentions the build is not a build, and one that
    /// mentions a tool does not install it.
    fn job_blocks(text: &str) -> Vec<(String, String)> {
        let mut jobs: Vec<(String, String)> = Vec::new();
        for line in text.lines() {
            if line.trim_start().starts_with('#') {
                continue;
            }
            let header = line
                .strip_prefix("  ")
                .and_then(|rest| rest.strip_suffix(':'))
                .filter(|name| !name.is_empty() && !name.contains(' ') && !name.starts_with('#'));
            match header {
                Some(name) => jobs.push((name.to_owned(), String::new())),
                None => {
                    if let Some((_, body)) = jobs.last_mut() {
                        body.push_str(line);
                        body.push('\n');
                    }
                }
            }
        }
        jobs
    }

    #[test]
    fn a_prefix_at_another_tag_relinks_the_tree() {
        assert!(needs_relink(None, "ffmpeg-a", false), "no stamp was recorded");
        assert!(!needs_relink(Some("ffmpeg-a\n"), "ffmpeg-a", false), "the same prefix");
        assert!(
            needs_relink(Some("ffmpeg-a\n"), "ffmpeg-b", false),
            "a republished prefix"
        );
        assert!(needs_relink(Some("ffmpeg-a\n"), "ffmpeg-a", true), "a rebuild in place");
    }

    /// `pkgconfiglite` is the Windows package that provides `pkg-config`.
    fn installs(body: &str, tool: &str) -> bool {
        body.contains(tool) || (tool == "pkg-config" && body.contains("pkgconfiglite"))
    }

    #[test]
    fn a_staged_dav1d_archive_is_named_for_the_linker() {
        let dir = env::temp_dir().join(format!("tmplay-dav1d-name-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("a lib directory");
        fs::write(dir.join("libdav1d.a"), b"").expect("an archive");

        name_staged_library(&dir).expect("a staged archive");

        assert!(
            dir.join(dav1d_lib_name()).is_file(),
            "the archive is staged as {}, the name an MSVC link asks for",
            dav1d_lib_name()
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
