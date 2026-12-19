//! Keeps the display and system awake while an item is playing.
//!
//! The OS facility is wrapped behind this small hold so neither surface names
//! a platform API. A host that refuses the request (a headless run, no session
//! bus) keeps playing with one warning, the same way a missing audio device
//! does; pausing releases the lock so an unattended paused picture can sleep.

/// A held wake request; dropping it releases the OS lock.
trait Held {}

impl Held for keepawake::KeepAwake {}

/// Holds the wake lock while playback is running, releases it on pause.
pub struct Awake {
    /// The platform lock, present only while playing and successfully held.
    held: Option<Box<dyn Held>>,
    /// The last requested state, so repeated calls are no-ops.
    playing: bool,
    /// A refused request is not retried, like a missing audio device.
    failed: bool,
    /// The one-time warning from a refused request.
    warning: Option<String>,
    /// Opens the platform lock; the front end passes the real one, a test a fake.
    open: Box<dyn FnMut() -> Result<Box<dyn Held>, String>>,
}

impl Awake {
    /// A hold backed by the platform's display and idle-sleep inhibition.
    pub fn new() -> Self {
        Self::with_opener(|| {
            let guard = keepawake::Builder::default()
                .display(true)
                .idle(true)
                .reason("Playing media")
                .app_name("tmplay")
                .app_reverse_domain("io.github.sdgoij.tmplay")
                .create()
                .map_err(|error| error.to_string())?;
            Ok(Box::new(guard))
        })
    }

    fn with_opener(open: impl FnMut() -> Result<Box<dyn Held>, String> + 'static) -> Self {
        Self {
            held: None,
            playing: false,
            failed: false,
            warning: None,
            open: Box::new(open),
        }
    }

    /// Sets whether playback is running. Acquiring on play and releasing on
    /// pause lets the screen sleep while the user is away from a paused picture.
    pub fn set_playing(&mut self, playing: bool) {
        if playing == self.playing {
            return;
        }
        self.playing = playing;
        if playing {
            if self.held.is_none() && !self.failed {
                match (self.open)() {
                    Ok(held) => self.held = Some(held),
                    Err(error) => {
                        self.failed = true;
                        self.warning = Some(format!("could not keep the display awake ({error}); continuing"));
                    }
                }
            }
        } else {
            self.held = None;
        }
    }

    /// The one-time warning from a refused wake request, if any.
    pub fn take_warning(&mut self) -> Option<String> {
        self.warning.take()
    }
}

impl Default for Awake {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
// A test may `expect` with a message; production code may not.
#[allow(clippy::expect_used)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<&'static str>>>);

    impl Log {
        fn push(&self, entry: &'static str) {
            self.0.lock().expect("the log").push(entry);
        }

        fn entries(&self) -> Vec<&'static str> {
            self.0.lock().expect("the log").clone()
        }
    }

    struct FakeHeld {
        log: Log,
    }

    impl Held for FakeHeld {}

    impl Drop for FakeHeld {
        fn drop(&mut self) {
            self.log.push("release");
        }
    }

    fn counting() -> (Log, Awake) {
        let log = Log::default();
        let opener = log.clone();
        let awake = Awake::with_opener(move || {
            opener.push("acquire");
            Ok(Box::new(FakeHeld { log: opener.clone() }))
        });
        (log, awake)
    }

    #[test]
    fn a_paused_or_repeated_request_is_a_no_op() {
        let (log, mut awake) = counting();
        awake.set_playing(false);
        assert!(log.entries().is_empty());
        awake.set_playing(true);
        awake.set_playing(true);
        assert_eq!(log.entries(), vec!["acquire"]);
        awake.set_playing(false);
        awake.set_playing(false);
        assert_eq!(log.entries(), vec!["acquire", "release"]);
    }

    #[test]
    fn resuming_acquires_again_and_dropping_releases() {
        let (log, mut awake) = counting();
        awake.set_playing(true);
        awake.set_playing(false);
        awake.set_playing(true);
        assert_eq!(log.entries(), vec!["acquire", "release", "acquire"]);
        drop(awake);
        assert_eq!(log.entries(), vec!["acquire", "release", "acquire", "release"]);
    }

    #[test]
    fn a_refused_request_warns_once_and_is_not_retried() {
        let opens = Arc::new(Mutex::new(0usize));
        let counter = Arc::clone(&opens);
        let mut awake = Awake::with_opener(move || {
            *counter.lock().expect("the counter") += 1;
            Err("no session bus".to_owned())
        });

        awake.set_playing(true);
        assert_eq!(
            awake.take_warning(),
            Some("could not keep the display awake (no session bus); continuing".to_owned())
        );
        assert_eq!(awake.take_warning(), None);
        awake.set_playing(false);
        awake.set_playing(true);
        assert_eq!(awake.take_warning(), None);
        assert_eq!(*opens.lock().expect("the counter"), 1);
    }
}
