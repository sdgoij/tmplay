//! The output device slot a playback holds across items.
//!
//! One device is opened for a queue and reused between its items; the opener
//! is injected so a surface supplies [`open_sink`](crate::open_sink) while a
//! test supplies a fake. Neither a terminal nor a window names a backend here.

use crate::sink::Sink;

/// The output device, opened once and reused by every queued item.
pub struct Device {
    sink: Option<Box<dyn Sink>>,
    /// A device that failed to open is not retried for the next item.
    failed: bool,
    /// Opens a fresh sink; the front end passes the real one, a test a fake.
    open: Box<dyn FnMut() -> Result<Box<dyn Sink>, String>>,
}

impl Device {
    /// Builds a device that opens through `open` the first time an item needs
    /// sound.
    pub fn new(open: impl FnMut() -> Result<Box<dyn Sink>, String> + 'static) -> Self {
        Self {
            sink: None,
            failed: false,
            open: Box::new(open),
        }
    }

    /// Opens the device before the screen changes, so a missing one is one
    /// line on the normal screen (ADR 004).
    pub fn prepare(&mut self, needs: bool, mute: bool, warnings: &mut Vec<String>) {
        if !needs || self.sink.is_some() || self.failed {
            return;
        }
        match (self.open)() {
            Ok(sink) => {
                sink.set_muted(mute);
                self.sink = Some(sink);
            }
            Err(error) => {
                self.failed = true;
                warnings.push(format!("{error}; continuing without sound"));
            }
        }
    }

    /// The device for one item; a file with no audio leaves it for the next.
    pub fn take(&mut self, needs: bool, mute: bool, warnings: &mut Vec<String>) -> Option<Box<dyn Sink>> {
        self.prepare(needs, mute, warnings);
        needs.then(|| self.sink.take()).flatten()
    }

    /// Returns the device after an item, dropping audio that belongs to the
    /// file that queued it.
    pub fn restore(&mut self, sink: Option<Box<dyn Sink>>) {
        if let Some(sink) = sink {
            sink.discard();
            self.sink = Some(sink);
        }
    }
}

#[cfg(test)]
// A test may `expect` with a message; production code may not.
#[allow(clippy::expect_used)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::testing::FakeSink;

    /// A device over a counting opener that hands out a fresh fake each time.
    fn counting() -> (Arc<AtomicUsize>, Device) {
        let opens = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&opens);
        let device = Device::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(FakeSink::new().2) as Box<dyn Sink>)
        });
        (opens, device)
    }

    #[test]
    fn a_video_only_item_never_opens_the_device() {
        // A video-only item leaves the device for the next one, and a missing
        // device is never opened speculatively (ADR 004).
        let (opens, mut device) = counting();
        let mut warnings = Vec::new();
        assert!(device.take(false, false, &mut warnings).is_none());
        assert_eq!(opens.load(Ordering::SeqCst), 0);
        assert!(warnings.is_empty());
    }

    #[test]
    fn two_audio_items_open_the_device_once() {
        // The queue opens one device and holds the same sink between items.
        let (opens, mut device) = counting();
        let mut warnings = Vec::new();
        let first = device.take(true, false, &mut warnings).expect("the first sink");
        device.restore(Some(first));
        let second = device.take(true, false, &mut warnings).expect("the next sink");
        device.restore(Some(second));
        assert_eq!(opens.load(Ordering::SeqCst), 1);
        assert!(warnings.is_empty());
    }

    #[test]
    fn a_failed_opener_warns_once_and_is_not_retried() {
        let opens = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&opens);
        let mut device = Device::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            Err("no output device".to_owned())
        });
        let mut warnings = Vec::new();
        assert!(device.take(true, false, &mut warnings).is_none());
        assert_eq!(warnings, vec!["no output device; continuing without sound".to_owned()]);
        // A later item is left silent: the failed open is not tried again.
        assert!(device.take(true, false, &mut warnings).is_none());
        assert_eq!(warnings.len(), 1);
        assert_eq!(opens.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn restore_keeps_the_sink_for_the_next_item() {
        // The gain set on the first item survives, so the next `take` returns
        // the same sink rather than opening a new one.
        let (opens, mut device) = counting();
        let mut warnings = Vec::new();
        let first = device.take(true, false, &mut warnings).expect("a sink");
        first.set_volume(37);
        device.restore(Some(first));
        // A video-only item leaves the held sink untouched.
        assert!(device.take(false, false, &mut warnings).is_none());
        let again = device.take(true, false, &mut warnings).expect("the held sink");
        assert_eq!(again.volume(), 37);
        assert_eq!(opens.load(Ordering::SeqCst), 1);
        device.restore(Some(again));
    }
}
