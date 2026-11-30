//! End-to-end: `tmplay file.mp4` under a PTY with a fake kitty terminal.
//!
//! The fixture is the committed `media` clip. The assertions are on the
//! protocol bytes and the status row, so this is the only case that proves the
//! binary's decode, layout, render and input paths meet. ConPTY consumes the
//! APC probe and has no direct byte pipe, so the case is Unix-only.

// A test may `expect` with a message; production code may not.
#![allow(clippy::expect_used)]

use std::time::Duration;

use testkit::FakeTerminal;

const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../media/fixtures/testsrc/testsrc.mp4");
const AV_FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../media/fixtures/av/av.mp4");

#[cfg_attr(
    windows,
    ignore = "ConPTY consumes the APC probe; the direct byte pipe exists on Unix"
)]
#[test]
fn a_file_places_frames_and_deletes_the_image() {
    let mut terminal = FakeTerminal::spawn(env!("CARGO_BIN_EXE_tmplay"), &[FIXTURE, "--loop"], 80, 24, (10, 20))
        .expect("the fake terminal");

    assert!(
        terminal.pump_until(b"a=T", Duration::from_secs(5)),
        "the file never placed a frame: {}",
        terminal.captured_text()
    );

    terminal.send(b"q").expect("the quit key");
    let status = terminal.wait(Duration::from_secs(5)).expect("the player");
    let output = terminal.captured_text();

    assert!(status.success(), "playback failed: {output}");
    assert!(output.contains("\x1b[?1049h"), "no alternate screen: {output}");
    assert!(
        output.contains("a=T,f=24,s=800,v=450"),
        "wrong frame geometry: {output}"
    );
    assert!(output.contains("> testsrc.mp4 00:00.0"), "no status row: {output}");
    assert!(output.contains("a=d,d=I,i=1,q=2"), "no image delete: {output}");
    assert!(output.contains("\x1b[?1049l"), "no alternate-screen exit: {output}");
}

#[cfg_attr(
    windows,
    ignore = "ConPTY consumes the APC probe; the direct byte pipe exists on Unix"
)]
#[test]
fn an_av_file_plays_through_the_audio_and_monotonic_paths() {
    // `--mute` keeps a real device quiet and still lets it be the clock. On a
    // host with no device the binary warns once and plays on wall time, which
    // is the same loop; either path must show a frame and quit cleanly.
    let mut terminal = FakeTerminal::spawn(
        env!("CARGO_BIN_EXE_tmplay"),
        &[AV_FIXTURE, "--mute", "--loop"],
        80,
        24,
        (10, 20),
    )
    .expect("the fake terminal");

    assert!(
        terminal.pump_until(b"a=T", Duration::from_secs(5)),
        "the A/V file never placed a frame: {}",
        terminal.captured_text()
    );

    terminal.send(b"q").expect("the quit key");
    let status = terminal.wait(Duration::from_secs(5)).expect("the player");
    let output = terminal.captured_text();

    assert!(status.success(), "playback failed: {output}");
    assert!(output.contains("> av.mp4 00:00.0"), "no status row: {output}");
    assert!(output.contains("a=d,d=I,i=1,q=2"), "no image delete: {output}");
    assert!(output.contains("\x1b[?1049l"), "no alternate-screen exit: {output}");
}

#[cfg_attr(
    windows,
    ignore = "ConPTY consumes the APC probe; the direct byte pipe exists on Unix"
)]
#[test]
fn space_pauses_the_file() {
    let mut terminal = FakeTerminal::spawn(env!("CARGO_BIN_EXE_tmplay"), &[FIXTURE, "--loop"], 80, 24, (10, 20))
        .expect("the fake terminal");

    assert!(
        terminal.pump_until(b"a=T", Duration::from_secs(5)),
        "the file never placed a frame: {}",
        terminal.captured_text()
    );

    terminal.send(b" ").expect("the pause key");
    assert!(
        terminal.pump_until(b" paused ", Duration::from_secs(3)),
        "the pause never reached the status row: {}",
        terminal.captured_text()
    );

    terminal.send(b"q").expect("the quit key");
    let status = terminal.wait(Duration::from_secs(5)).expect("the player");
    let output = terminal.captured_text();
    assert!(status.success(), "playback failed after q: {output}");
    assert!(output.contains("a=d,d=I,i=1,q=2"), "no image delete: {output}");
}
