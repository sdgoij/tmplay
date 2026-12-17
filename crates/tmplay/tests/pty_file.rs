//! End-to-end: `tmplay file.mp4` under a PTY with a fake kitty terminal.
//!
//! The fixture is the committed `media` clip. The assertions are on the
//! protocol bytes and the status row, so this is the only case that proves the
//! binary's decode, layout, render and input paths meet. ConPTY consumes the
//! APC probe and has no direct byte pipe, so the case is Unix-only.

// ConPTY consumes the APC probe, so the case exists only on a Unix pty.
#![cfg(unix)]
// A test may `expect` with a message; production code may not.
#![allow(clippy::expect_used)]

use std::time::{Duration, Instant};

use testkit::FakeTerminal;

const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../media/fixtures/testsrc/testsrc.mp4");
const AV_FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../media/fixtures/av/av.mp4");
// Five seconds long, so the queue case has time to send its keys before an item
// ends on its own.
const LONG_FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../media/fixtures/testsrc/1080p30.mp4");
const AV1_FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../media/fixtures/av1/av1_10bit.mkv");
const AV1_HDR_FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../media/fixtures/av1/av1_hdr.mkv");
const AUDIO_FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../media/fixtures/audio/tone.flac");
const COVER_FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../media/fixtures/audio/tone-cover.mp3");

#[test]
fn a_file_places_frames_and_deletes_the_image() {
    let mut terminal = FakeTerminal::spawn(env!("CARGO_BIN_EXE_tmplay"), &[FIXTURE, "--loop"], 80, 24, (10, 20))
        .expect("the fake terminal");

    assert!(
        terminal.pump_until(b"a=T", Duration::from_secs(5)),
        "the file never placed a frame: {}",
        terminal.captured_text()
    );
    // The status row is written after the frame it belongs to. Waiting for it
    // is what the case is about; asserting it after the quit would race the
    // render, and its elapsed field is a tenth of a second that depends on when
    // the runner got to the first frame.
    assert!(
        terminal.pump_until(b"> testsrc.mp4 ", Duration::from_secs(10)),
        "no status row: {}",
        terminal.captured_text()
    );
    // Quit from a paused player. On macOS a pty hands the reader less than what
    // the child wrote once the child exits, and a playing file keeps a frame
    // backlog in that buffer -- the captures of this case failing there ended
    // in the middle of a frame and held neither the delete nor the restore,
    // while the child exited 0. Pausing drains the buffer first, so the exit
    // sequence is what the reader gets next. `space_pauses_the_file` quits the
    // same way and has never lost it.
    terminal.send(b" ").expect("the pause key");
    assert!(
        terminal.pump_until(b" paused ", Duration::from_secs(10)),
        "no paused row: {}",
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
    assert!(output.contains("a=d,d=I,i=1,q=2"), "no image delete: {output}");
    assert!(output.contains("\x1b[?1049l"), "no alternate-screen exit: {output}");
}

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
    assert!(
        terminal.pump_until(b"> av.mp4 ", Duration::from_secs(10)),
        "no status row: {}",
        terminal.captured_text()
    );
    // Paused before the quit for the reason the first case gives: the pty loses
    // the tail of a busy player when the child exits.
    terminal.send(b" ").expect("the pause key");
    assert!(
        terminal.pump_until(b" paused ", Duration::from_secs(10)),
        "no paused row: {}",
        terminal.captured_text()
    );

    terminal.send(b"q").expect("the quit key");
    let status = terminal.wait(Duration::from_secs(5)).expect("the player");
    let output = terminal.captured_text();

    assert!(status.success(), "playback failed: {output}");
    assert!(output.contains("a=d,d=I,i=1,q=2"), "no image delete: {output}");
    assert!(output.contains("\x1b[?1049l"), "no alternate-screen exit: {output}");
}

#[test]
fn the_volume_keys_change_the_status_row() {
    // `--mute` keeps a real device quiet and gives the case a starting row
    // with the mute marker. The gain starts at full, so Down is the step that
    // can move it; Up's mapping and the step clamp are unit cases.
    let mut terminal = FakeTerminal::spawn(
        env!("CARGO_BIN_EXE_tmplay"),
        &[AV_FIXTURE, "--mute", "--loop"],
        80,
        24,
        (10, 20),
    )
    .expect("the fake terminal");

    assert!(
        terminal.pump_until(b"> av.mp4 ", Duration::from_secs(10)),
        "no status row: {}",
        terminal.captured_text()
    );

    terminal.send(b"\x1b[B").expect("the volume-down key");
    assert!(
        terminal.pump_until(b"vol:95%", Duration::from_secs(10)),
        "the volume-down key did not reach the status row: {}",
        terminal.captured_text()
    );
    terminal.send(b"\x1b[B").expect("the second volume-down key");
    assert!(
        terminal.pump_until(b"vol:90%", Duration::from_secs(10)),
        "the second volume-down key did not reach the status row: {}",
        terminal.captured_text()
    );

    // Pause before quitting for the reason the other video cases give: the pty
    // loses the tail of a busy player when the child exits.
    terminal.send(b" ").expect("the pause key");
    assert!(
        terminal.pump_until(b" paused ", Duration::from_secs(10)),
        "no paused row: {}",
        terminal.captured_text()
    );

    terminal.send(b"q").expect("the quit key");
    let status = terminal.wait(Duration::from_secs(5)).expect("the player");
    let output = terminal.captured_text();

    assert!(status.success(), "playback failed: {output}");
    assert!(output.contains("a=d,d=I,i=1,q=2"), "no image delete: {output}");
    assert!(output.contains("\x1b[?1049l"), "no alternate-screen exit: {output}");
}

#[test]
fn an_audio_file_draws_a_visualisation_and_deletes_it() {
    // `--mute` keeps a real device quiet; a host without one warns once and
    // draws on wall time, which is the same loop.
    let mut terminal = FakeTerminal::spawn(
        env!("CARGO_BIN_EXE_tmplay"),
        &[AUDIO_FIXTURE, "--mute", "--loop"],
        80,
        24,
        (10, 20),
    )
    .expect("the fake terminal");

    assert!(
        terminal.pump_until(b"a=T", Duration::from_secs(10)),
        "the audio file never drew a frame: {}",
        terminal.captured_text()
    );
    assert!(
        terminal.pump_until(b"viz:spectrum", Duration::from_secs(10)),
        "no visualisation status row: {}",
        terminal.captured_text()
    );

    terminal.send(b"v").expect("the next-visual key");
    assert!(
        terminal.pump_until(b"viz:scope", Duration::from_secs(10)),
        "the key did not change the visualisation: {}",
        terminal.captured_text()
    );

    // Pause before quitting for the reason the video cases give: the pty loses
    // the tail of a busy player when the child exits.
    terminal.send(b" ").expect("the pause key");
    assert!(
        terminal.pump_until(b" paused ", Duration::from_secs(10)),
        "no paused row: {}",
        terminal.captured_text()
    );

    terminal.send(b"q").expect("the quit key");
    let status = terminal.wait(Duration::from_secs(5)).expect("the player");
    let output = terminal.captured_text();

    assert!(status.success(), "playback failed: {output}");
    assert!(output.contains("a=d,d=I,i=1,q=2"), "no image delete: {output}");
    assert!(output.contains("\x1b[?1049l"), "no alternate-screen exit: {output}");
}

#[test]
fn an_audio_file_takes_its_playing_time_to_end() {
    // No key is sent and no loop is requested: the child must end the one-second
    // fixture on its own. A device-backed run plays the ring dry; a host with no
    // device paces the analyser against the wall clock. Either way, an
    // immediate exit would mean the decode raced ahead of the playback.
    let started = Instant::now();
    let mut terminal = FakeTerminal::spawn(
        env!("CARGO_BIN_EXE_tmplay"),
        &[AUDIO_FIXTURE, "--mute"],
        80,
        24,
        (10, 20),
    )
    .expect("the fake terminal");

    assert!(
        terminal.pump_until(b"a=T", Duration::from_secs(10)),
        "the audio file never drew a frame: {}",
        terminal.captured_text()
    );
    let status = terminal.wait(Duration::from_secs(5)).expect("the player exits");
    let output = terminal.captured_text();
    let played = started.elapsed();

    assert!(status.success(), "playback failed: {output}");
    assert!(
        played >= Duration::from_millis(400),
        "the one-second file ended after {played:?}"
    );
    assert!(output.contains("a=d,d=I,i=1,q=2"), "no image delete: {output}");
    assert!(output.contains("\x1b[?1049l"), "no alternate-screen exit: {output}");
}

#[test]
fn a_cover_art_file_offers_the_cover_visualisation() {
    let mut terminal = FakeTerminal::spawn(
        env!("CARGO_BIN_EXE_tmplay"),
        &[COVER_FIXTURE, "--mute", "--loop"],
        80,
        24,
        (10, 20),
    )
    .expect("the fake terminal");

    // Cover art is the default visualisation when the file has artwork.
    assert!(
        terminal.pump_until(b"viz:cover", Duration::from_secs(10)),
        "no cover status row: {}",
        terminal.captured_text()
    );

    // Cover -> spectrum -> scope -> starfield -> cover. `v` cycles every mode
    // the file offers; the wait between keys keeps the parser from folding
    // several `v` events into one action.
    for needle in [
        &b"viz:spectrum"[..],
        &b"viz:scope"[..],
        &b"viz:starfield"[..],
        &b"viz:cover"[..],
    ] {
        terminal.send(b"v").expect("the next-visual key");
        assert!(
            terminal.pump_until(needle, Duration::from_secs(10)),
            "no {} row: {}",
            String::from_utf8_lossy(needle),
            terminal.captured_text()
        );
    }

    terminal.send(b" ").expect("the pause key");
    assert!(
        terminal.pump_until(b" paused ", Duration::from_secs(10)),
        "no paused row: {}",
        terminal.captured_text()
    );

    terminal.send(b"q").expect("the quit key");
    let status = terminal.wait(Duration::from_secs(5)).expect("the player");
    let output = terminal.captured_text();

    assert!(status.success(), "playback failed: {output}");
    assert!(output.contains("a=d,d=I,i=1,q=2"), "no image delete: {output}");
    assert!(output.contains("\x1b[?1049l"), "no alternate-screen exit: {output}");
}

#[test]
fn a_terminal_without_kitty_falls_back_to_half_blocks() {
    let mut terminal = FakeTerminal::spawn_plain(env!("CARGO_BIN_EXE_tmplay"), &[FIXTURE, "--loop"], 80, 24, (10, 20))
        .expect("the fake terminal");

    let half = "▀";
    assert!(
        terminal.pump_until(half.as_bytes(), Duration::from_secs(5)),
        "the file never drew a half block: {}",
        terminal.captured_text()
    );
    assert!(
        terminal.pump_until(b"halfblock", Duration::from_secs(10)),
        "no half-block status row: {}",
        terminal.captured_text()
    );
    let output = terminal.captured_text();
    assert!(!output.contains("a=T"), "a kitty transmission was sent");

    terminal.send(b"q").expect("the quit key");
    let status = terminal.wait(Duration::from_secs(5)).expect("the player");
    assert!(status.success(), "playback failed: {}", terminal.captured_text());
}

#[test]
fn a_resize_recomputes_the_placement() {
    let mut terminal = FakeTerminal::spawn(env!("CARGO_BIN_EXE_tmplay"), &[FIXTURE, "--loop"], 80, 24, (10, 20))
        .expect("the fake terminal");

    assert!(
        terminal.pump_until(b"c=80,r=23", Duration::from_secs(5)),
        "the first frame never used the wide layout: {}",
        terminal.captured_text()
    );

    let before_resize = terminal.captured().len();
    terminal.resize(40, 12, (10, 20)).expect("a resize");
    assert!(
        terminal.pump_until(b"c=40,r=11", Duration::from_secs(5)),
        "no frame used the resized layout: {}",
        terminal.captured_text()
    );
    // The status row moves with the geometry; the whole screen is erased so the
    // old row cannot survive at its old address. The session entry also sends
    // `2J`, so only the bytes written after the resize count.
    let after_resize = String::from_utf8_lossy(&terminal.captured()[before_resize..]).into_owned();
    assert!(
        after_resize.contains("\x1b[2J"),
        "the resize did not clear the screen: {after_resize}"
    );

    terminal.send(b"q").expect("the quit key");
    let status = terminal.wait(Duration::from_secs(5)).expect("the player");
    assert!(status.success(), "playback failed after resizing");
}

#[test]
fn a_tmux_pane_gets_every_apc_wrapped() {
    let mut terminal = FakeTerminal::spawn_tmux(env!("CARGO_BIN_EXE_tmplay"), &[FIXTURE, "--loop"], 80, 24, (10, 20))
        .expect("the fake terminal");

    assert!(
        terminal.pump_until(b"a=T", Duration::from_secs(5)),
        "the pane never placed a frame: {}",
        terminal.captured_text()
    );
    terminal.send(b"q").expect("the quit key");
    let status = terminal.wait(Duration::from_secs(5)).expect("the player");
    let output = terminal.captured_text();

    assert!(status.success(), "playback failed: {output}");
    // The probe's queries and every frame run are wrapped; the first APC must
    // not precede the first passthrough.
    let first_wrap = output.find("\x1bPtmux;").expect("a passthrough");
    let first_apc = output.find("\x1b_G").expect("an APC");
    assert!(first_wrap < first_apc, "an APC was sent outside a passthrough");
    assert!(output.contains("\x1bPtmux;\x1b\x1b_G"));
    assert!(output.contains("\x1bPtmux;\x1b\x1b_Ga=d"), "no wrapped delete");
    assert!(output.contains("\x1b[?1049l"), "no alternate-screen exit");
}

#[test]
fn the_help_panel_opens_and_closes() {
    let mut terminal = FakeTerminal::spawn(env!("CARGO_BIN_EXE_tmplay"), &[FIXTURE, "--loop"], 80, 24, (10, 20))
        .expect("the fake terminal");

    assert!(terminal.pump_until(b"a=T", Duration::from_secs(5)), "no frame");
    terminal.send(b"?").expect("the help key");
    // A loaded runner can take seconds to reach the render after the key, and
    // the window is a failure bound rather than a wait.
    assert!(
        terminal.pump_until(b"seek 5 s", Duration::from_secs(10)),
        "the help panel never appeared: {}",
        terminal.captured_text()
    );

    terminal.send(b"?").expect("the close key");
    terminal.send(b"q").expect("the quit key");
    let status = terminal.wait(Duration::from_secs(5)).expect("the player");
    assert!(status.success(), "playback failed after the help panel");
}

#[test]
fn the_stats_for_nerds_overlay_opens_and_closes() {
    let mut terminal = FakeTerminal::spawn(
        env!("CARGO_BIN_EXE_tmplay"),
        &[AV_FIXTURE, "--mute", "--loop"],
        80,
        24,
        (10, 20),
    )
    .expect("the fake terminal");

    assert!(
        terminal.pump_until(b"> av.mp4 ", Duration::from_secs(10)),
        "no status row: {}",
        terminal.captured_text()
    );
    terminal.send(b"i").expect("the stats key");
    assert!(
        terminal.pump_until(b"stats for nerds", Duration::from_secs(10)),
        "the stats overlay never appeared: {}",
        terminal.captured_text()
    );
    assert!(
        terminal.pump_until(b"aac 44100 Hz 2 ch", Duration::from_secs(10)),
        "the audio row is missing: {}",
        terminal.captured_text()
    );

    terminal.send(b"i").expect("the close key");
    // Wait for the restored layout's status row before sending the next key:
    // two keys in one read apply only the last action.
    let after = terminal.captured().len();
    assert!(
        terminal.pump_until_after(after, b"800x450", Duration::from_secs(10)),
        "the layout was not restored: {}",
        terminal.captured_text()
    );
    terminal.send(b" ").expect("the pause key");
    assert!(
        terminal.pump_until(b" paused ", Duration::from_secs(10)),
        "no paused row: {}",
        terminal.captured_text()
    );
    terminal.send(b"q").expect("the quit key");
    let status = terminal.wait(Duration::from_secs(5)).expect("the player");
    assert!(status.success(), "playback failed after the stats overlay");
}

#[test]
fn a_directory_queues_its_files_and_the_keys_move_between_them() {
    let directory = std::env::temp_dir().join(format!("tmplay-queue-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).expect("a queue directory");
    std::fs::copy(LONG_FIXTURE, directory.join("a.mp4")).expect("the first copy");
    std::fs::copy(LONG_FIXTURE, directory.join("b.mp4")).expect("the second copy");

    let mut terminal = FakeTerminal::spawn(
        env!("CARGO_BIN_EXE_tmplay"),
        &[directory.to_str().expect("a UTF-8 path"), "--loop"],
        80,
        24,
        (10, 20),
    )
    .expect("the fake terminal");

    assert!(
        terminal.pump_until(b"> 1/2 a.mp4 ", Duration::from_secs(10)),
        "the directory did not queue its first file: {}",
        terminal.captured_text()
    );
    terminal.send(b">").expect("the next key");
    assert!(
        terminal.pump_until(b"> 2/2 b.mp4 ", Duration::from_secs(10)),
        "the next key did not move to the second file: {}",
        terminal.captured_text()
    );
    let mark = terminal.captured().len();
    terminal.send(b"<").expect("the previous key");
    assert!(
        terminal.pump_until_after(mark, b"> 1/2 a.mp4 ", Duration::from_secs(10)),
        "the previous key did not move back: {}",
        terminal.captured_text()
    );

    // Pause before quitting for the reason the other video cases give: the pty
    // loses the tail of a busy player when the child exits.
    terminal.send(b" ").expect("the pause key");
    assert!(
        terminal.pump_until(b" paused ", Duration::from_secs(10)),
        "no paused row: {}",
        terminal.captured_text()
    );

    terminal.send(b"q").expect("the quit key");
    let status = terminal.wait(Duration::from_secs(5)).expect("the player");
    let output = terminal.captured_text();
    let _ = std::fs::remove_dir_all(&directory);

    assert!(status.success(), "playback failed: {output}");
    assert!(output.contains("a=d,d=I,i=1,q=2"), "no image delete: {output}");
    assert!(output.contains("\x1b[?1049l"), "no alternate-screen exit: {output}");
}

#[test]
fn an_escape_in_a_file_name_cannot_reach_the_terminal() {
    let path = std::env::temp_dir().join("evil\x1b[31m.mp4");
    std::fs::copy(FIXTURE, &path).expect("a copy of the fixture");

    let mut terminal = FakeTerminal::spawn(
        env!("CARGO_BIN_EXE_tmplay"),
        &[path.to_str().expect("a UTF-8 name"), "--loop"],
        80,
        24,
        (10, 20),
    )
    .expect("the fake terminal");

    assert!(terminal.pump_until(b"a=T", Duration::from_secs(5)), "no frame");
    terminal.send(b"q").expect("the quit key");
    let status = terminal.wait(Duration::from_secs(5)).expect("the player");
    let output = terminal.captured_text();
    let _ = std::fs::remove_file(&path);

    assert!(status.success(), "playback failed: {output}");
    assert!(output.contains("evil?[31m.mp4"), "the label is missing: {output}");
    assert!(!output.contains("evil\x1b[31m.mp4"), "the escape escaped: {output}");
}

#[test]
fn an_av1_ten_bit_file_plays_end_to_end() {
    let mut terminal = FakeTerminal::spawn(env!("CARGO_BIN_EXE_tmplay"), &[AV1_FIXTURE, "--loop"], 80, 24, (10, 20))
        .expect("the fake terminal");

    assert!(
        terminal.pump_until(b"a=T", Duration::from_secs(5)),
        "the AV1 file never placed a frame: {}",
        terminal.captured_text()
    );
    assert!(
        terminal.pump_until(b"> av1_10bit.mkv ", Duration::from_secs(10)),
        "no status row: {}",
        terminal.captured_text()
    );
    // Pause before quitting for the reason the other video cases give: the pty
    // loses the tail of a busy player when the child exits.
    terminal.send(b" ").expect("the pause key");
    assert!(
        terminal.pump_until(b" paused ", Duration::from_secs(10)),
        "no paused row: {}",
        terminal.captured_text()
    );

    terminal.send(b"q").expect("the quit key");
    let status = terminal.wait(Duration::from_secs(5)).expect("the player");
    let output = terminal.captured_text();

    assert!(status.success(), "playback failed: {output}");
    assert!(
        output.contains("a=T,f=24,s=800,v=450"),
        "wrong frame geometry: {output}"
    );
    assert!(output.contains("a=d,d=I,i=1,q=2"), "no image delete: {output}");
    assert!(output.contains("\x1b[?1049l"), "no alternate-screen exit: {output}");
}

#[test]
fn an_hdr_file_warns_once_and_plays() {
    let mut terminal = FakeTerminal::spawn(
        env!("CARGO_BIN_EXE_tmplay"),
        &[AV1_HDR_FIXTURE, "--loop"],
        80,
        24,
        (10, 20),
    )
    .expect("the fake terminal");

    assert!(
        terminal.pump_until(b"a=T", Duration::from_secs(5)),
        "the HDR file never placed a frame: {}",
        terminal.captured_text()
    );
    // Pause before quitting for the reason the other video cases give: the pty
    // loses the tail of a busy player when the child exits.
    terminal.send(b" ").expect("the pause key");
    assert!(
        terminal.pump_until(b" paused ", Duration::from_secs(10)),
        "no paused row: {}",
        terminal.captured_text()
    );

    terminal.send(b"q").expect("the quit key");
    let status = terminal.wait(Duration::from_secs(5)).expect("the player");
    let output = terminal.captured_text();

    assert!(status.success(), "playback failed: {output}");
    // The warning lands on stderr before the alternate screen, and the pty
    // merges stderr with stdout.
    assert!(
        output.contains("tmplay: this file is HDR (SMPTE ST 2084)"),
        "no HDR warning: {output}"
    );
}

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
        terminal.pump_until(b" paused ", Duration::from_secs(10)),
        "the pause never reached the status row: {}",
        terminal.captured_text()
    );

    terminal.send(b"q").expect("the quit key");
    let status = terminal.wait(Duration::from_secs(5)).expect("the player");
    let output = terminal.captured_text();
    assert!(status.success(), "playback failed after q: {output}");
    assert!(output.contains("a=d,d=I,i=1,q=2"), "no image delete: {output}");
}
