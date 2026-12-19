//! End-to-end: `tmplay --demo` under a PTY with a fake kitty terminal.
//!
//! The fake terminal answers the probe and records the child's output. The
//! assertions are on the protocol bytes: the image geometry, the cursor policy,
//! and the deletion on exit. As with the probe test, this is a Unix case;
//! ConPTY consumes the APC probe and has no direct byte pipe.

// ConPTY consumes the APC probe, so the case exists only on a Unix pty.
#![cfg(unix)]
// A test may `expect` with a message; production code may not.
#![allow(clippy::expect_used)]

use std::time::Duration;

use testkit::FakeTerminal;

#[test]
fn the_demo_places_a_frame_and_deletes_it() {
    let mut terminal = FakeTerminal::spawn(
        env!("CARGO_BIN_EXE_tmplay"),
        &["--demo", "--fps", "30", "--frames", "2"],
        80,
        24,
        (10, 20),
    )
    .expect("the fake terminal");

    assert!(
        terminal.pump_until(b"a=T", Duration::from_secs(3)),
        "the demo never placed a frame: {}",
        terminal.captured_text()
    );

    let status = terminal.wait(Duration::from_secs(3)).expect("the demo child");
    let output = terminal.captured_text();

    assert!(status.success(), "demo failed: {output}");
    assert!(output.contains("\x1b[?1049h"), "no alternate screen: {output}");
    assert!(output.contains("a=T,f=24,s=800,v=450"), "wrong frame: {output}");
    assert!(
        output.contains("i=1,p=1,c=80,r=23,C=1,N=1"),
        "wrong placement: {output}"
    );
    assert!(output.contains("a=d,d=I,i=1,q=2"), "no image delete: {output}");
    assert!(output.contains("\x1b[?1049l"), "no alternate-screen exit: {output}");
    assert!(output.contains("> demo 00:00.0"), "no status row: {output}");
}

#[test]
fn the_demo_can_draw_half_blocks_without_kitty() {
    // No frame cap: the demo must stay alive until the reader has seen the
    // drawing. With `--frames 2` the child can exit before macOS hands the pty
    // output over, which made this case fail with an empty capture.
    let mut terminal = FakeTerminal::spawn_plain(
        env!("CARGO_BIN_EXE_tmplay"),
        &["--demo", "--protocol", "halfblock"],
        80,
        24,
        (10, 20),
    )
    .expect("the fake terminal");

    let block = "█";
    assert!(
        terminal.pump_until(block.as_bytes(), Duration::from_secs(3)),
        "the demo never drew a block: {}",
        terminal.captured_text()
    );
    assert!(
        terminal.pump_until(b"halfblock", Duration::from_secs(3)),
        "no half-block status row: {}",
        terminal.captured_text()
    );

    terminal.send(b"q").expect("the quit key");
    let status = terminal.wait(Duration::from_secs(5)).expect("the demo child");
    let output = terminal.captured_text();
    assert!(status.success(), "demo failed: {output}");
    assert!(!output.contains("a=T"), "a kitty transmission was sent");
    assert!(output.contains("\x1b[?1049l"), "no alternate-screen exit: {output}");
}

#[test]
fn the_demo_draws_sixel_when_only_da1_advertises_it() {
    let mut terminal = FakeTerminal::spawn_sixel(
        env!("CARGO_BIN_EXE_tmplay"),
        &["--demo", "--protocol", "auto"],
        80,
        24,
        (10, 20),
    )
    .expect("the fake terminal");

    assert!(
        terminal.pump_until(b"\x1bPq", Duration::from_secs(3)),
        "the demo never drew a sixel frame: {}",
        terminal.captured_text()
    );
    assert!(
        terminal.pump_until(b"sixel", Duration::from_secs(3)),
        "no sixel status row: {}",
        terminal.captured_text()
    );

    terminal.send(b"q").expect("the quit key");
    let status = terminal.wait(Duration::from_secs(5)).expect("the demo child");
    let output = terminal.captured_text();
    assert!(status.success(), "demo failed: {output}");
    assert!(!output.contains("a=T"), "a kitty transmission was sent");
    assert!(output.contains("\x1b[?1049l"), "no alternate-screen exit: {output}");
}

#[test]
fn q_quits_and_deletes_the_image() {
    let mut terminal =
        FakeTerminal::spawn(env!("CARGO_BIN_EXE_tmplay"), &["--demo"], 80, 24, (10, 20)).expect("the fake terminal");

    assert!(
        terminal.pump_until(b"a=T", Duration::from_secs(3)),
        "the demo never placed a frame: {}",
        terminal.captured_text()
    );

    terminal.send(b"q").expect("the quit key");
    let status = terminal.wait(Duration::from_secs(3)).expect("the demo child");
    let output = terminal.captured_text();

    assert!(status.success(), "demo failed after q: {output}");
    assert!(output.contains("a=d,d=I,i=1,q=2"), "no image delete: {output}");
    assert!(output.contains("\x1b[?1049l"), "no alternate-screen exit: {output}");
}
