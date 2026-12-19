//! End-to-end: the `probe` binary under ConPTY.
//!
//! As in `crates/tmplay/tests/pty_conpty.rs`, ConPTY renders instead of
//! forwarding bytes, so this asserts the plain-text summary and the exit
//! status only: ConPTY answers DA1 without parameter 4 and consumes the
//! kitty query, so the honest answer is `none`.

// ConPTY is the Windows pseudo-terminal; there is no equivalent on Unix.
#![cfg(windows)]
// A test may `expect` with a message; production code may not.
#![allow(clippy::expect_used)]

use std::time::Duration;

use testkit::ConPty;

#[test]
fn the_probe_reads_conptys_answers() {
    let mut terminal = ConPty::spawn(env!("CARGO_BIN_EXE_probe"), &[], 80, 24, (10, 20)).expect("the ConPTY terminal");
    let status = terminal.wait(Duration::from_secs(10)).expect("the probe child");
    let output = terminal.captured_text();

    assert!(status.success(), "probe failed: {output}");
    assert!(output.contains("protocol: none"), "output: {output}");
    // ConPTY reports its own cell metrics, not the requested 80x24.
    assert!(
        output.contains("size: ") && output.contains("cells"),
        "output: {output}"
    );
    assert!(output.contains("transmit=false"), "output: {output}");
}
