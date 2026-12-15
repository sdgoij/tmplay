//! Embeds the icon in the Windows executable.
//!
//! The pixels come from the `tmplay-icon` crate, the same drawing the GPUI
//! window hands X11, so Explorer's file icon and the window's title-bar icon
//! cannot drift. GPUI's Windows platform loads resource id 1 for its window
//! class, which is the icon this script writes.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../icon/src/lib.rs");

    #[cfg(windows)]
    embed();
}

/// Generates the ICO and links it into the binary.
#[cfg(windows)]
fn embed() {
    use std::path::PathBuf;

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let Some(out) = std::env::var_os("OUT_DIR").map(PathBuf::from) else {
        panic!("OUT_DIR is not set");
    };
    let icon = out.join("tmplay.ico");
    if let Err(error) = std::fs::write(&icon, tmplay_icon::ico(&[16, 32, 48, 64, 256])) {
        panic!("writing {}: {error}", icon.display());
    }

    let resource = out.join("tmplay.rc");
    let icon_path = icon.display().to_string().replace('\\', "\\\\");
    if let Err(error) = std::fs::write(&resource, format!("1 ICON \"{icon_path}\"\n")) {
        panic!("writing {}: {error}", resource.display());
    }

    if let Err(error) = embed_resource::compile(&resource, embed_resource::NONE).manifest_optional() {
        panic!("embedding the icon resource failed: {error:?}");
    }
}
