//! A fake terminal on the other end of a PTY.
//!
//! It answers the capability probe the way a kitty terminal would, records the
//! child's bytes, and can send a key. It is a reply state machine, not a screen
//! emulator. Only tests depend on this crate.

use std::ffi::OsStr;
use std::io::{Read, Write};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use portable_pty::{ChildKiller, CommandBuilder, ExitStatus, MasterPty, PtyPair, PtySize, native_pty_system};

pub use portable_pty::ExitStatus as PtyExitStatus;

/// A child running under a PTY, with a fake kitty terminal answering it.
pub struct FakeTerminal {
    // The master keeps the pty open; the reader and writer are clones.
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    chunks: Receiver<Option<Vec<u8>>>,
    status: Receiver<std::io::Result<ExitStatus>>,
    killer: Box<dyn ChildKiller + Send + Sync>,
    captured: Vec<u8>,
    answers_kitty: bool,
    answered_probe: bool,
    reported_cursor: bool,
    finished: bool,
}

impl FakeTerminal {
    /// Spawns `binary` under a `columns`x`rows` pty with the given cell size
    /// and answers its kitty probe.
    pub fn spawn(binary: impl AsRef<OsStr>, args: &[&str], columns: u16, rows: u16, cell: (u16, u16)) -> Result<Self> {
        Self::with_graphics(binary, args, columns, rows, cell, true, false)
    }

    /// Spawns the same terminal but answers the size queries only, so the
    /// player sees a terminal without the kitty graphics protocol.
    pub fn spawn_plain(
        binary: impl AsRef<OsStr>,
        args: &[&str],
        columns: u16,
        rows: u16,
        cell: (u16, u16),
    ) -> Result<Self> {
        Self::with_graphics(binary, args, columns, rows, cell, false, false)
    }

    /// Spawns a kitty terminal with `TMUX` set in the child, as a pane does;
    /// the fake answers the wrapped query the way the outer terminal would.
    pub fn spawn_tmux(
        binary: impl AsRef<OsStr>,
        args: &[&str],
        columns: u16,
        rows: u16,
        cell: (u16, u16),
    ) -> Result<Self> {
        Self::with_graphics(binary, args, columns, rows, cell, true, true)
    }

    fn with_graphics(
        binary: impl AsRef<OsStr>,
        args: &[&str],
        columns: u16,
        rows: u16,
        cell: (u16, u16),
        answers_kitty: bool,
        tmux: bool,
    ) -> Result<Self> {
        let pty_system = native_pty_system();
        let PtyPair { slave, master } = pty_system
            .openpty(PtySize {
                rows,
                cols: columns,
                pixel_width: cell.0,
                pixel_height: cell.1,
            })
            .context("opening the pty")?;

        let mut command = CommandBuilder::new(binary.as_ref());
        for arg in args {
            command.arg(*arg);
        }
        command.env("TERM", "xterm-kitty");
        if tmux {
            command.env("TMUX", "/tmp/tmux-1000/default,1,0");
        }

        let mut child = slave.spawn_command(command).context("spawning the child")?;
        drop(slave);

        let killer = child.clone_killer();
        let mut reader = master.try_clone_reader().context("cloning the pty reader")?;
        let writer = master.take_writer().context("taking the pty writer")?;

        let (chunk_sender, chunks) = mpsc::channel();
        thread::spawn(move || {
            let mut buffer = [0u8; 4096];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) => {
                        let _ = chunk_sender.send(None);
                        break;
                    }
                    Ok(read) => {
                        if chunk_sender.send(Some(buffer[..read].to_vec())).is_err() {
                            break;
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        let _ = chunk_sender.send(None);
                        break;
                    }
                }
            }
        });

        let (status_sender, status) = mpsc::channel();
        thread::spawn(move || {
            let status = child.wait();
            let _ = status_sender.send(status);
        });

        Ok(Self {
            master,
            writer,
            chunks,
            status,
            killer,
            captured: Vec::new(),
            answers_kitty,
            answered_probe: false,
            reported_cursor: false,
            finished: false,
        })
    }

    /// Resizes the pty, which updates the child's `TIOCGWINSZ`.
    pub fn resize(&mut self, columns: u16, rows: u16, cell: (u16, u16)) -> Result<()> {
        self.master
            .resize(PtySize {
                rows,
                cols: columns,
                pixel_width: cell.0,
                pixel_height: cell.1,
            })
            .context("resizing the pty")
    }

    /// Reads one chunk, answers any pending terminal handshake, and returns
    /// whether a chunk arrived before the timeout.
    pub fn pump(&mut self, timeout: Duration) -> bool {
        let Ok(Some(chunk)) = self.chunks.recv_timeout(timeout) else {
            return false;
        };
        self.captured.extend_from_slice(&chunk);

        if !self.reported_cursor && contains(&self.captured, b"\x1b[6n") {
            // ConPTY waits for the cursor position before it forwards output.
            let _ = self.send(b"\x1b[1;1R");
            self.reported_cursor = true;
        }
        if !self.answered_probe && contains(&self.captured, b"\x1b[c") {
            let _ = self.send(&probe_replies(self.answers_kitty));
            self.answered_probe = true;
        }

        true
    }

    /// Pumps until `needle` appears in the captured bytes or the timeout
    /// expires.
    pub fn pump_until(&mut self, needle: &[u8], timeout: Duration) -> bool {
        if needle.is_empty() {
            return true;
        }
        let start = Instant::now();
        loop {
            if contains(&self.captured, needle) {
                return true;
            }
            let remaining = timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() || !self.pump(remaining) {
                return contains(&self.captured, needle);
            }
        }
    }

    pub fn send(&mut self, bytes: &[u8]) -> Result<()> {
        self.writer.write_all(bytes).context("writing to the pty")?;
        self.writer.flush().context("flushing the pty")
    }

    pub fn captured(&self) -> &[u8] {
        &self.captured
    }

    pub fn captured_text(&self) -> String {
        String::from_utf8_lossy(&self.captured).into_owned()
    }

    /// Waits for the child to exit, then drains the bytes that raced the exit
    /// status (the delete sequence is often the last thing written).
    pub fn wait(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let result = self.status.recv_timeout(timeout).ok();
        if result.is_some() {
            self.finished = true;
            self.drain(Duration::from_millis(250));
        }
        result?.ok()
    }

    fn drain(&mut self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() || !self.pump(remaining) {
                break;
            }
        }
    }

    pub fn kill(&mut self) {
        let _ = self.killer.kill();
    }
}

impl Drop for FakeTerminal {
    fn drop(&mut self) {
        if !self.finished {
            // A failed test must not leave a child reading the terminal.
            let _ = self.killer.kill();
        }
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|window| window == needle)
}

fn probe_replies(kitty: bool) -> Vec<u8> {
    let mut replies = Vec::new();
    if kitty {
        replies.extend_from_slice(b"\x1b_Gi=31;OK\x1b\\");
        replies.extend_from_slice(b"\x1b_Gi=32,e=T,U=1,C=1;OK\x1b\\");
        replies.extend_from_slice(b"\x1b_Gi=33,e=f;OK\x1b\\");
        replies.extend_from_slice(b"\x1b_Gi=34,e=a;OK\x1b\\");
        replies.extend_from_slice(b"\x1b_Gi=35,e=c;OK\x1b\\");
    }
    replies.extend_from_slice(b"\x1b[4;480;800t");
    replies.extend_from_slice(b"\x1b[6;20;10t");
    replies.extend_from_slice(b"\x1b[8;24;80t");
    replies.extend_from_slice(b"\x1b[?62;c");
    replies
}
