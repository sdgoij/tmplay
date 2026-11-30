//! End-to-end: run the real `probe` binary under a PTY and answer it like a
//! terminal.
//!
//! Windows' ConPTY is the child's terminal and does not implement the kitty
//! graphics protocol: it consumes the APC probe before the outer terminal can
//! answer it. A Unix pty is a direct byte pipe, so this case runs there.

// A test may `expect` with a message; production code may not.
#![allow(clippy::expect_used)]

use std::time::Duration;

use testkit::FakeTerminal;

#[cfg_attr(
    windows,
    ignore = "ConPTY consumes the APC probe; the direct byte pipe exists on Unix"
)]
#[test]
fn the_probe_reads_a_terminals_answers_through_a_pty() {
    let mut terminal =
        FakeTerminal::spawn(env!("CARGO_BIN_EXE_probe"), &[], 80, 24, (10, 20)).expect("the fake terminal");

    assert!(
        terminal.pump_until(b"\x1b[c", Duration::from_secs(2)),
        "the probe never sent device attributes: {}",
        terminal.captured_text()
    );

    let status = terminal.wait(Duration::from_secs(2)).expect("the probe child");
    let output = terminal.captured_text();

    assert!(status.success(), "probe failed: {output}");
    assert!(output.contains("protocol: kitty"), "output: {output}");
    assert!(output.contains("size: 80x24 cells"), "output: {output}");
    assert!(output.contains("pixels: 800x480"), "output: {output}");
    assert!(output.contains("cell: 10x20 px"), "output: {output}");
    assert!(output.contains("size source: CsiTextArea"), "output: {output}");
    assert!(output.contains("transmit=true"), "output: {output}");
    assert!(output.contains("placeholders=true"), "output: {output}");
    assert!(output.contains("no-cursor-move=true"), "output: {output}");
}
