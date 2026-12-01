//! The real-output-device smoke test.
//!
//! A headless runner has no device, so this target is compiled only with the
//! `device-tests` feature (`just test-device`). The gate and `test-long` never
//! touch hardware. With the feature on, a missing device is a named failure,
//! because the operator asked for that path. The stream is muted before
//! anything is pushed, so the test is silent.

// ConPTY is irrelevant here, but the feature is how a host opts in.
#![cfg(feature = "device-tests")]
// A test may `expect` with a message; production code may not.
#![allow(clippy::expect_used)]

use std::time::Duration;

use audio::Output;

#[test]
fn the_default_device_accepts_f32_stereo_48k_and_counts_played_frames() {
    let mut output = Output::open().expect("a default output device");
    output.set_muted(true);

    // 100 ms of silence; muting keeps the count and silences the speakers.
    let silence = vec![0.0f32; 4_800 * 2];
    assert_eq!(output.push(&silence), silence.len());
    assert!(output.buffered() >= Duration::from_millis(90));

    std::thread::sleep(Duration::from_millis(300));

    let played = output.playhead().now();
    assert!(played >= Duration::from_millis(50), "the device played only {played:?}");
    assert!(output.take_failure().is_none());
}
