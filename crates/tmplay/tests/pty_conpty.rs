//! End-to-end: `tmplay` under ConPTY, Windows' pseudo-terminal.
//!
//! ConPTY is a terminal emulator, not a byte pipe, so the `FakeTerminal`
//! reply injection used by the Unix cases never reaches the child and no
//! graphics byte is forwarded. These cases assert only the child's exit
//! status: a forced protocol ConPTY does not confirm is exit 3, and the
//! automatic fallback runs to completion. The summary text is not asserted
//! here: `tmplay` is a GUI-subsystem binary, and under ConPTY its standard
//! handles are the parent console's, so its output does not reach the pty
//! master (the console-subsystem `probe` binary's summary is asserted in
//! `crates/terminal/tests/pty_conpty.rs`). The graphics paths themselves
//! are covered by the Unix PTY cases and by the unit and conformance
//! tests, which run on Windows too.

// ConPTY is the Windows pseudo-terminal; there is no equivalent on Unix.
#![cfg(windows)]
// A test may `expect` with a message; production code may not.
#![allow(clippy::expect_used)]

use std::time::Duration;

use testkit::ConPty;

#[test]
fn the_probe_exits_successfully_under_conpty() {
    // Only the exit status is asserted: ConPTY answers DA1 without
    // parameter 4 and consumes the kitty query, and the summary goes to the
    // parent console rather than the pty master (see the file header).
    let mut terminal =
        ConPty::spawn(env!("CARGO_BIN_EXE_tmplay"), &["--probe"], 80, 24, (10, 20)).expect("the ConPTY terminal");
    let status = terminal.wait(Duration::from_secs(10)).expect("the probe child");
    assert!(status.success(), "probe failed under ConPTY");
}

#[test]
fn a_forced_sixel_is_exit_3_under_conpty() {
    let mut terminal = ConPty::spawn(
        env!("CARGO_BIN_EXE_tmplay"),
        &["--demo", "--protocol", "sixel", "--fps", "30", "--frames", "2"],
        80,
        24,
        (10, 20),
    )
    .expect("the ConPTY terminal");
    let status = terminal.wait(Duration::from_secs(10)).expect("the demo child");

    assert_eq!(
        status.exit_code(),
        3,
        "forced sixel must be exit 3, not a silent downgrade"
    );
}

#[test]
fn a_forced_kitty_is_exit_3_under_conpty() {
    let mut terminal = ConPty::spawn(
        env!("CARGO_BIN_EXE_tmplay"),
        &["--demo", "--protocol", "kitty", "--fps", "30", "--frames", "2"],
        80,
        24,
        (10, 20),
    )
    .expect("the ConPTY terminal");
    let status = terminal.wait(Duration::from_secs(10)).expect("the demo child");

    assert_eq!(
        status.exit_code(),
        3,
        "forced kitty must be exit 3, not a silent downgrade"
    );
}

#[test]
fn an_auto_demo_runs_to_completion_on_the_half_block_fallback() {
    // The frames are rendered by ConPTY and never reach the capture, so this
    // asserts only that the probe, fallback choice, render loop and cleanup
    // complete without a failure on a real Windows terminal.
    let mut terminal = ConPty::spawn(
        env!("CARGO_BIN_EXE_tmplay"),
        &["--demo", "--fps", "30", "--frames", "2"],
        80,
        24,
        (10, 20),
    )
    .expect("the ConPTY terminal");
    let status = terminal.wait(Duration::from_secs(10)).expect("the demo child");

    assert!(status.success(), "demo failed under ConPTY");
}
