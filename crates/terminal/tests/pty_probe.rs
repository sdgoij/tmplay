//! End-to-end: run the real `probe` binary under a PTY and answer it like a
//! terminal.
//!
//! The fake terminal does not emulate a screen. It reads the child's byte
//! stream, waits for the device-attributes request, and writes the replies the
//! probe sequence asks for. That is enough to prove the probe, the reader and
//! the reply parser agree on a real tty.

// A test may `expect` with a message; production code may not.
#![allow(clippy::expect_used)]

use std::io::{Read, Write};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use portable_pty::{CommandBuilder, PtyPair, PtySize, native_pty_system};

fn receive(reader: &Receiver<Option<Vec<u8>>>, timeout: Duration) -> Option<Vec<u8>> {
    match reader.recv_timeout(timeout) {
        Ok(Some(bytes)) => Some(bytes),
        _ => None,
    }
}

fn replies() -> Vec<u8> {
    let mut replies = Vec::new();
    replies.extend_from_slice(b"\x1b_Gi=31;OK\x1b\\");
    replies.extend_from_slice(b"\x1b_Gi=32,e=T,U=1,C=1;OK\x1b\\");
    replies.extend_from_slice(b"\x1b_Gi=33,e=f;OK\x1b\\");
    replies.extend_from_slice(b"\x1b_Gi=34,e=a;OK\x1b\\");
    replies.extend_from_slice(b"\x1b_Gi=35,e=c;OK\x1b\\");
    replies.extend_from_slice(b"\x1b[4;480;800t");
    replies.extend_from_slice(b"\x1b[6;20;10t");
    replies.extend_from_slice(b"\x1b[8;24;80t");
    replies.extend_from_slice(b"\x1b[?62;c");
    replies
}

// Windows' ConPTY is the child's terminal and does not implement the kitty
// graphics protocol: it consumes the APC probe before the outer terminal can
// answer it. A Unix pty is a direct byte pipe, so this case runs there.
#[cfg_attr(
    windows,
    ignore = "ConPTY consumes the APC probe; the direct byte pipe exists on Unix"
)]
#[test]
fn the_probe_reads_a_terminals_answers_through_a_pty() {
    let pty_system = native_pty_system();
    let PtyPair { slave, master } = pty_system
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 10,
            pixel_height: 20,
        })
        .expect("a pty pair");

    let mut command = CommandBuilder::new(env!("CARGO_BIN_EXE_probe"));
    command.env("TERM", "xterm-kitty");
    let child = slave.spawn_command(command).expect("the probe child");
    drop(slave);

    let mut killer = child.clone_killer();
    let mut reader = master.try_clone_reader().expect("a pty reader");
    let mut writer = master.take_writer().expect("a pty writer");

    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut buffer = [0u8; 4096];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => {
                    let _ = sender.send(None);
                    break;
                }
                Ok(read) => {
                    if sender.send(Some(buffer[..read].to_vec())).is_err() {
                        break;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    let _ = sender.send(None);
                    break;
                }
            }
        }
    });

    let (status_sender, status_receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut child = child;
        let status = child.wait();
        let _ = status_sender.send(status);
    });

    let mut captured = Vec::new();
    let mut answered = false;
    let mut cursor_reported = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(2);

    while std::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let Some(chunk) = receive(&receiver, remaining) else {
            break;
        };
        captured.extend_from_slice(&chunk);

        // ConPTY asks its terminal for the cursor position before it will
        // forward the child's first frame.
        if !cursor_reported && captured.windows(4).any(|window| window == b"\x1b[6n") {
            writer.write_all(b"\x1b[1;1R").expect("the cursor report");
            writer.flush().expect("the cursor flush");
            cursor_reported = true;
        }

        if !answered && captured.windows(3).any(|window| window == b"\x1b[c") {
            writer.write_all(&replies()).expect("the replies");
            writer.flush().expect("the reply flush");
            answered = true;
        }
    }

    let status = match status_receiver.recv_timeout(Duration::from_secs(2)) {
        Ok(status) => status.expect("the child status"),
        Err(_) => {
            let _ = killer.kill();
            panic!(
                "the probe child did not exit; output: {}",
                String::from_utf8_lossy(&captured)
            );
        }
    };

    let output = String::from_utf8_lossy(&captured);
    assert!(status.success(), "probe failed: {output}");
    assert!(answered, "the probe never sent device attributes: {output}");
    assert!(output.contains("protocol: kitty"), "output: {output}");
    assert!(output.contains("size: 80x24 cells"), "output: {output}");
    assert!(output.contains("pixels: 800x480"), "output: {output}");
    assert!(output.contains("cell: 10x20 px"), "output: {output}");
    assert!(output.contains("size source: CsiTextArea"), "output: {output}");
    assert!(output.contains("transmit=true"), "output: {output}");
    assert!(output.contains("placeholders=true"), "output: {output}");
    assert!(output.contains("no-cursor-move=true"), "output: {output}");
}
