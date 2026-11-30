//! End-to-end: `tmplay --probe` prints the diagnostic contract.
//!
//! As with the other PTY cases, this is a Unix test; ConPTY consumes the APC
//! probe and has no direct byte pipe.

// A test may `expect` with a message; production code may not.
#![allow(clippy::expect_used)]

use std::time::Duration;

use testkit::FakeTerminal;

#[cfg_attr(
    windows,
    ignore = "ConPTY consumes the APC probe; the direct byte pipe exists on Unix"
)]
#[test]
fn the_probe_names_the_codecs_the_audio_and_the_video_area() {
    let mut terminal =
        FakeTerminal::spawn(env!("CARGO_BIN_EXE_tmplay"), &["--probe"], 80, 24, (10, 20)).expect("the fake terminal");

    // The probe has its own timeout, but a reply is what a kitty terminal
    // sends; waiting for the last line also proves the report was flushed.
    assert!(
        terminal.pump_until(b"video area:", Duration::from_secs(5)),
        "the probe never reached the layout: {}",
        terminal.captured_text()
    );
    let status = terminal.wait(Duration::from_secs(5)).expect("the probe child");
    let output = terminal.captured_text();

    assert!(status.success(), "probe failed: {output}");
    assert!(output.contains("protocol: kitty"), "no protocol: {output}");
    assert!(output.contains("ffmpeg: libavformat"), "no FFmpeg line: {output}");
    assert!(output.contains("codecs: h264=yes"), "no codec list: {output}");
    assert!(output.contains("aac=yes"), "AAC missing: {output}");
    assert!(output.contains("audio:"), "no audio line: {output}");
    assert!(
        output.contains("video area: 80x23 cells (800x460 px)"),
        "wrong video area: {output}"
    );
}
