//! A fake terminal on the other end of a PTY.
//!
//! It answers the capability probe the way a kitty terminal would, records the
//! child's bytes, and can send a key. It is a reply state machine, not a screen
//! emulator. Only tests depend on this crate.

mod loopback_http;

pub use loopback_http::{HttpRequest, HttpResponse, HttpServer, StallGate};

use std::ffi::OsStr;
use std::io::{Read, Write};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use portable_pty::{ChildKiller, CommandBuilder, ExitStatus, MasterPty, PtyPair, PtySize, native_pty_system};

pub use portable_pty::ExitStatus as PtyExitStatus;

/// How many already-queued chunks one [`FakeTerminal::pump`] takes before it
/// returns. A pty hands a frame over in kilobyte reads, so the backlog is
/// drained in batches rather than one scheduler round trip per read; the cap
/// keeps a producer that never pauses from keeping the pump from returning.
const DRAIN_BATCH: usize = 256;

/// One less than the longest handshake reply the fake terminal looks for --
/// `\x1b[6n`, four bytes -- so a reply split across two reads is not missed.
const HANDSHAKE_OVERLAP: usize = b"\x1b[6n".len() - 1;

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
    answers_sixel: bool,
    answered_probe: bool,
    reported_cursor: bool,
    /// How far into `captured` the handshake replies have been searched.
    handshake_scanned: usize,
    finished: bool,
}

impl FakeTerminal {
    /// Spawns `binary` under a `columns`x`rows` pty with the given cell size
    /// and answers its kitty probe.
    pub fn spawn(binary: impl AsRef<OsStr>, args: &[&str], columns: u16, rows: u16, cell: (u16, u16)) -> Result<Self> {
        Self::with_graphics(
            binary,
            args,
            columns,
            rows,
            cell,
            Mode {
                kitty: true,
                ..Default::default()
            },
        )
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
        Self::with_graphics(binary, args, columns, rows, cell, Mode::default())
    }

    /// Spawns a terminal that answers the size queries and DA1 with
    /// parameter `4`, but no kitty reply, so the player sees sixel.
    pub fn spawn_sixel(
        binary: impl AsRef<OsStr>,
        args: &[&str],
        columns: u16,
        rows: u16,
        cell: (u16, u16),
    ) -> Result<Self> {
        Self::with_graphics(
            binary,
            args,
            columns,
            rows,
            cell,
            Mode {
                sixel: true,
                ..Default::default()
            },
        )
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
        Self::with_graphics(
            binary,
            args,
            columns,
            rows,
            cell,
            Mode {
                kitty: true,
                tmux: true,
                ..Default::default()
            },
        )
    }

    fn with_graphics(
        binary: impl AsRef<OsStr>,
        args: &[&str],
        columns: u16,
        rows: u16,
        cell: (u16, u16),
        mode: Mode,
    ) -> Result<Self> {
        let answers_kitty = mode.kitty;
        let tmux = mode.tmux;
        let answers_sixel = mode.sixel;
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
            answers_sixel,
            answered_probe: false,
            reported_cursor: false,
            handshake_scanned: 0,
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

    /// Reads the queued chunks, answers any pending terminal handshake, and
    /// returns whether a chunk arrived before the timeout.
    ///
    /// Every chunk already queued is appended before returning. A pty hands the
    /// child's writes over about a kilobyte at a time, and one scheduler
    /// round trip per kilobyte does not keep up with a player writing 300 kB a
    /// frame: the pty fills, the child blocks on its stdout with a key still
    /// unread, and the pause a case waits for arrives after its window. Taking
    /// the backlog in one visit keeps the fake terminal ahead of the child.
    pub fn pump(&mut self, timeout: Duration) -> bool {
        let Ok(Some(chunk)) = self.chunks.recv_timeout(timeout) else {
            return false;
        };
        self.captured.extend_from_slice(&chunk);
        // Bounded so a producer that never pauses cannot keep `pump` from
        // returning; the caller's timeout is checked between calls.
        for _ in 0..DRAIN_BATCH {
            let Ok(Some(chunk)) = self.chunks.try_recv() else {
                break;
            };
            self.captured.extend_from_slice(&chunk);
        }

        // The handshakes arrive in the first few hundred bytes; only the bytes
        // that have arrived since are searched for them, so a terminal that
        // never sends `CSI 6 n` does not cost a scan of the whole capture on
        // every pump.
        let overlap = self.handshake_scanned.saturating_sub(HANDSHAKE_OVERLAP);
        if !self.reported_cursor && contains_from(&self.captured, b"\x1b[6n", overlap) {
            // ConPTY waits for the cursor position before it forwards output.
            let _ = self.send(b"\x1b[1;1R");
            self.reported_cursor = true;
        }
        if !self.answered_probe && contains_from(&self.captured, b"\x1b[c", overlap) {
            let _ = self.send(&probe_replies(self.answers_kitty, self.answers_sixel));
            self.answered_probe = true;
        }
        self.handshake_scanned = self.captured.len();

        true
    }

    /// Pumps until `needle` appears in the captured bytes or the timeout
    /// expires.
    ///
    /// Only the bytes that arrived since the last look are searched. A player
    /// writes about 300 kB a frame at ten a second, in kilobyte reads;
    /// rescanning the whole multi-megabyte capture for each of them is
    /// quadratic and burns the CPU the child needs on a loaded runner.
    pub fn pump_until(&mut self, needle: &[u8], timeout: Duration) -> bool {
        self.pump_until_after(0, needle, timeout)
    }

    /// Pumps until `needle` appears after `after` in the captured bytes.
    ///
    /// A queue case uses this so a status row from an earlier item cannot
    /// satisfy a wait for the row the key it just sent should produce.
    pub fn pump_until_after(&mut self, after: usize, needle: &[u8], timeout: Duration) -> bool {
        if needle.is_empty() {
            return true;
        }
        let start = Instant::now();
        let mut searched = after;
        loop {
            if contains_from(&self.captured, needle, searched) {
                return true;
            }
            let before = self.captured.len();
            let remaining = timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() || !self.pump(remaining) {
                return contains_from(&self.captured, needle, searched);
            }
            // A match can straddle the boundary between the bytes already
            // searched and the ones just appended, so the next scan restarts
            // one needle short of the end.
            searched = before.saturating_sub(needle.len().saturating_sub(1));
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

/// A child running under ConPTY, Windows' pseudo-terminal.
///
/// ConPTY is not a byte pipe: it is a terminal emulator between the test
/// and the child. It answers `CSI 18t` and DA1 itself, consumes the kitty
/// APC probe, and renders graphics output instead of forwarding it, so no
/// reply injection reaches the child and no graphics byte is observable.
/// What a case can assert here is what survives that rendering: plain text
/// the child prints (the probe summary) and the child's exit status (a
/// forced protocol ConPTY does not confirm is exit 3). The one handshake
/// that does reach the master is `CSI 6n`, which ConPTY waits on before it
/// forwards output, so [`pump`](Self::pump) answers it like
/// [`FakeTerminal`] does.
#[cfg(windows)]
pub struct ConPty {
    // Kept alive only: dropping the master closes the pty under the child.
    // `Option` so teardown can leak them instead of blocking on close.
    _master: Option<Box<dyn MasterPty + Send>>,
    writer: Option<Box<dyn Write + Send>>,
    chunks: Receiver<Option<Vec<u8>>>,
    status: Receiver<std::io::Result<ExitStatus>>,
    killer: Option<Box<dyn ChildKiller + Send + Sync>>,
    captured: Vec<u8>,
    reported_cursor: bool,
    /// How far into `captured` the cursor handshake has been searched.
    handshake_scanned: usize,
    finished: bool,
}

#[cfg(windows)]
impl ConPty {
    /// Spawns `binary` under a `columns`x`rows` ConPTY with the given cell
    /// size. No replies are injected; ConPTY answers what it answers.
    pub fn spawn(binary: impl AsRef<OsStr>, args: &[&str], columns: u16, rows: u16, cell: (u16, u16)) -> Result<Self> {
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
        command.env("TERM", "xterm-256color");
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
            _master: Some(master),
            writer: Some(writer),
            chunks,
            status,
            killer: Some(killer),
            captured: Vec::new(),
            reported_cursor: false,
            handshake_scanned: 0,
            finished: false,
        })
    }

    /// Reads the queued chunks and answers a pending `CSI 6n`, the one
    /// handshake ConPTY forwards to the master. Returns whether a chunk
    /// arrived before the timeout.
    pub fn pump(&mut self, timeout: Duration) -> bool {
        let Ok(Some(chunk)) = self.chunks.recv_timeout(timeout) else {
            return false;
        };
        self.captured.extend_from_slice(&chunk);
        for _ in 0..DRAIN_BATCH {
            let Ok(Some(chunk)) = self.chunks.try_recv() else {
                break;
            };
            self.captured.extend_from_slice(&chunk);
        }
        let overlap = self.handshake_scanned.saturating_sub(HANDSHAKE_OVERLAP);
        if !self.reported_cursor && contains_from(&self.captured, b"\x1b[6n", overlap) {
            let _ = self.send(b"\x1b[1;1R");
            self.reported_cursor = true;
        }
        self.handshake_scanned = self.captured.len();
        true
    }

    pub fn send(&mut self, bytes: &[u8]) -> Result<()> {
        let Some(writer) = self.writer.as_mut() else {
            return Err(anyhow::anyhow!("the pty writer was taken"));
        };
        writer.write_all(bytes).context("writing to the pty")?;
        writer.flush().context("flushing the pty")
    }

    pub fn captured(&self) -> &[u8] {
        &self.captured
    }

    pub fn captured_text(&self) -> String {
        String::from_utf8_lossy(&self.captured).into_owned()
    }

    /// Waits for the child to exit, then drains the bytes that raced the
    /// exit status. A child that outlives `timeout` is killed, so a hung
    /// child fails the test instead of hanging it.
    pub fn wait(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                // A child that outlives `timeout` is killed, so a hung
                // child fails the test instead of hanging it.
                self.finished = true;
                self.kill();
                return None;
            }
            match self.status.recv_timeout(remaining.min(Duration::from_millis(50))) {
                Ok(result) => {
                    self.finished = true;
                    self.drain(Duration::from_secs(2), Duration::from_millis(250));
                    return result.ok();
                }
                // The status thread is gone without a report.
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return None,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    // Pump between status polls: answering `CSI 6n` is what
                    // lets ConPTY forward the child's output at all.
                    self.pump(Duration::from_millis(10));
                }
            }
        }
    }

    /// Drains forwarded output after the child exits. ConPTY flushes the
    /// rendered text after the exit status arrives, so the first chunk gets
    /// `first`, then the drain ends after `idle` with nothing new.
    fn drain(&mut self, first: Duration, idle: Duration) {
        if !self.pump(first) {
            return;
        }
        while self.pump(idle) {}
    }

    pub fn kill(&mut self) {
        if let Some(mut killer) = self.killer.take() {
            let _ = killer.kill();
        }
    }
}

#[cfg(windows)]
impl Drop for ConPty {
    fn drop(&mut self) {
        // Teardown happens off the test thread and the handles are leaked
        // rather than closed: closing a ConPTY master under a killed child
        // stalls teardown for tens of seconds, and the test process exits
        // with the test binary anyway.
        let killer = self.killer.take();
        let master = self._master.take();
        let writer = self.writer.take();
        thread::spawn(move || {
            if let Some(mut killer) = killer {
                let _ = killer.kill();
            }
            std::mem::forget((master, writer));
        });
    }
}

/// Whether `needle` occurs in `haystack` at or after `from`.
///
/// An empty needle matches nothing here, unlike `str::contains`, whose empty
/// needle always matches; `pump_until` returns `true` for one before it ever
/// calls this, so the two agree where it matters.
fn contains_from(haystack: &[u8], needle: &[u8], from: usize) -> bool {
    if needle.is_empty() {
        return false;
    }
    haystack
        .get(from..)
        .is_some_and(|rest| rest.windows(needle.len()).any(|window| window == needle))
}

/// What the fake terminal answers the probe with.
#[derive(Debug, Default, Clone, Copy)]
struct Mode {
    kitty: bool,
    sixel: bool,
    tmux: bool,
}

fn probe_replies(kitty: bool, sixel: bool) -> Vec<u8> {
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
    if sixel {
        // Parameter 4: sixel graphics.
        replies.extend_from_slice(b"\x1b[?1;4;62c");
    } else {
        replies.extend_from_slice(b"\x1b[?62c");
    }
    replies
}

#[cfg(test)]
mod tests {
    use super::contains_from;

    #[test]
    fn a_needle_at_or_after_the_offset_is_found() {
        assert!(contains_from(b"one paused two", b" paused ", 0));
        assert!(contains_from(b"one paused two", b" paused ", 3));
    }

    #[test]
    fn a_needle_that_begins_before_the_offset_is_not_searched_again() {
        assert!(!contains_from(b"one paused two", b" paused ", 4));
    }

    #[test]
    fn a_needle_straddling_the_boundary_is_found_when_the_search_restarts_one_short() {
        // `pump_until` keeps one needle of overlap so a match split across two
        // reads is not lost; this is that offset.
        let haystack = b"0123456789";
        let needle = b"456";
        let already_searched = 5;
        assert!(!contains_from(haystack, needle, already_searched));
        let restart = already_searched - (needle.len() - 1);
        assert!(contains_from(haystack, needle, restart));
    }

    #[test]
    fn an_offset_past_the_end_and_an_empty_needle_find_nothing() {
        assert!(!contains_from(b"short", b"or", 4));
        assert!(!contains_from(b"short", b"or", usize::MAX));
        assert!(!contains_from(b"short", b"", 0));
    }
}
