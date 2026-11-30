//! A smoke test for the real output device.
//!
//! The gate cannot assume a device: a headless runner has none, and a CI
//! container may expose a dummy. The test therefore returns quietly when the
//! device cannot be opened, and only asserts the contract when it can. It is
//! silent by design: the stream is muted before anything is pushed.

use std::time::Duration;

use audio::Output;

#[ignore = "needs a default output device; run with --ignored on a desktop"]
#[test]
fn the_default_device_accepts_f32_stereo_48k_and_counts_played_frames() {
    let Ok(mut output) = Output::open() else {
        // No device, or no device with the one format the decoder produces.
        // That is the documented degradation, not a test failure (ADR 004).
        return;
    };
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
