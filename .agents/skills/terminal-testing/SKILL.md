---
name: terminal-testing
description: Test tmplay's terminal behaviour under a PTY. Use when adding an end-to-end case for the probe, alternate screen, frame placement or cleanup, building the fake terminal in crates/testkit, or debugging a test that hangs waiting for a terminal reply.
---

# End-to-end tests under a PTY

`CONTRIBUTING.md` states the rules; this is the procedure. The harness is
`crates/testkit`: it owns the fake terminal, the PTY and the ConPTY handshake.
`crates/terminal/tests/pty_probe.rs` and `crates/tmplay/tests/pty_demo.rs` use
it; production crates never depend on it.

## The shape

```text
test thread                         child: tmplay
    spawn in a pty  <-------------->  stdin/stdout are the pty
    fake terminal loop:
      read bytes
      classify input events and replies
      answer CSI 14 t / 16 t / 18 t
      answer the kitty query with ESC_Gi=31;OK ESC\     (spawn)
      or answer only the sizes and CSI c                      (spawn_plain)
      answer CSI c with CSI ?62;c
      capture every APC
      optionally resize the pty
    send "q"
    wait with a timeout
    assert the captured stream and the child's exit status
```

The fake terminal is a small state machine over bytes, not a terminal emulator.
It needs only the replies tmplay asks for, plus enough buffering to keep a
partial APC across reads.

## Add a case

1. Add the case to `crates/player/tests/pty/` (or the crate that owns the
   behaviour). The fixture is a generated media file or `--demo`.
2. Spawn with the minimum terminal size the case needs and a fake cell size
   (for example 80×24 cells, 10×20 px).
3. Answer the probe in the order tmplay sends it. Record the raw bytes before
   parsing; a failing case should print them.
4. Drive one behaviour: first frame, pause, seek, resize, help, quit, decoder
   missing. `FakeTerminal::spawn_plain` answers the size queries but not the
   graphics ones, which is the half-block case; `FakeTerminal::resize` updates
   the pty's `TIOCGWINSZ` for the resize case.
5. Assert the sequence and the exit code. For a frame, parse the APC and check
   `a`, `f`, `s`, `v`, `c`, `r`, `i`, and the payload length; do not assert the
   whole payload.
6. Assert cleanup: the delete APC, the cursor-show sequence, the alternate-screen
   exit and raw-mode restoration all appear before the child exits.
7. Run it:

   ```sh
   just test-crate player -- --ignored --nocapture
   ```

## Traps

- **A sleep is not synchronisation.** Read until the expected sequence or a
  channel signal; use a bounded timeout as a verdict, never as the wait.
- **Replies and keys share the stream.** The parser must buffer a partial
  `CSI`/APC and classify it; do not throw away bytes while waiting for a reply.
- **The DA1 reply is the probe's full stop.** Without `CSI c`, a missing
  graphics reply is indistinguishable from a slow one.
- **The APC terminator is `ESC \`.** `BEL`-terminated APC is not this protocol.
- **The alternate screen is `CSI ? 1049 h` and `CSI ? 1049 l`.** A test that
  only looks for `CSI ? 1049 h` misses a cleanup regression.
- **Windows ConPTY is not a Unix pty.** It emits `CSI ?9001h`, `CSI ?1004h`
  and `CSI 6n` on startup; answer the cursor report (`CSI 1;1R`) or it stalls
  the child's first output. It also answers `CSI 18t` and DA1 itself, consumes
  APC probes, and renders graphics instead of forwarding them, so the
  `FakeTerminal` cases are `#![cfg(unix)]`. The Windows cases use
  `testkit::ConPty` (`crates/tmplay/tests/pty_conpty.rs`,
  `crates/terminal/tests/pty_conpty.rs`): no reply injection, `wait` pumps
  between status polls to answer `CSI 6n`, and assertions are only what
  survives the rendering — exit status, and the console-subsystem `probe`
  binary's summary. `tmplay` itself is a GUI-subsystem binary whose standard
  handles are the parent console's under ConPTY, so its output never reaches
  the pty master. Teardown must not close the master/writer handles on the
  test thread: closing them under a killed child stalls for tens of seconds;
  `ConPty` leaks them from a detached thread.
- **A Unix pty is a direct byte pipe.** The probe test's fake terminal can
  answer APCs and `CSI` replies in the order the child writes them.
- **Assert on the child's byte stream**, not on a screen model. The fake
  terminal is a reply state machine, not an emulator.
- **A panic still owes cleanup.** Add a case that makes the child panic and
  asserts the hook's delete/show/leave sequences; a normal `Drop` test does not
  cover it.
- **Output buffering hides the first frame.** The session writes one coalesced
  buffer per frame; if a case hangs, check that the writer is flushed before
  the next read, not that the frame is missing.
- **The exit status races the final bytes.** The delete sequence is often the
  last write before exit. `FakeTerminal::wait` drains the PTY after the status;
  a test that waits only for the status can miss the cleanup it asserts.
- **The harness has to keep up with a player.** A frame is ~300 kB of APC
  payload, and a pty hands it over a kilobyte at a time. `pump` takes every
  chunk already queued and `pump_until` searches only the bytes that arrived
  since the last look; a wait that rescans the whole capture per chunk is
  quadratic and starves the child, which then blocks on its stdout with the key
  still unread (this is what made the macOS gate fail at "no paused row").

## Verify

```sh
just test-crate terminal
just test-crate terminal --test pty_probe -- --nocapture
just test-crate tmplay --test pty_demo -- --nocapture
just test-crate tmplay --test pty_file -- --nocapture
just test-long
```

On Windows the `FakeTerminal` cases compile out (`#![cfg(unix)]`); run them
under WSL or another Unix pty. The `ConPty` cases run natively on Windows:

```sh
just test-crate terminal --test pty_conpty -- --nocapture
just test-crate tmplay --test pty_conpty -- --nocapture
```

A PTY case that uses `--demo` is testing the render loop, not the media
pipeline; name it accordingly. A case that asserts exit 4 must use a fixture
whose codec is not compiled in; it is not testing a missing executable, because
there is no sidecar binary.
