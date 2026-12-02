//! A writer thread in front of a [`Surface`].
//!
//! Encoding and writing a frame can block on the terminal for tens of
//! milliseconds. On the player's loop that stalls audio feeding and makes the
//! scheduler miss deadlines. This wrapper owns the real surface on its own
//! thread and keeps at most one pending frame: a newer frame replaces an
//! unwritten older one, so a slow terminal drops stale pictures instead of
//! backing the loop up.
//!
//! Status text rides with the frame it describes. Clear and overlay wait for
//! the worker, because exit and the help panel must be ordered after the frame
//! they replace.

use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

use frame::Frame as PixelFrame;
use kitty::Compression;

use crate::layout::Layout;
use crate::renderer::Surface;
use crate::stats::RenderStats;

pub struct ThreadedSurface {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
}

struct Shared {
    state: Mutex<State>,
    ready: Condvar,
    stats: Mutex<RenderStats>,
}

#[derive(Default)]
struct State {
    /// The latest frame not yet picked up. A new frame replaces it.
    frame: Option<FrameJob>,
    /// Low-rate jobs in order: status, overlay, clear, compression.
    queue: VecDeque<Job>,
    shutdown: bool,
    /// Set when the worker finishes a [`ThreadedSurface::synchronise`] job.
    acknowledged: bool,
}

struct FrameJob {
    image: PixelFrame,
    layout: Layout,
    status: Option<String>,
}

enum Job {
    Frame(FrameJob),
    Status { layout: Layout, text: String },
    Overlay { layout: Layout, lines: Vec<String> },
    Clear,
    SetCompression(Compression),
}

impl State {
    /// Queues a job that supersedes any pending picture and marks it to be
    /// acknowledged from the worker.
    fn push_synchronised(&mut self, job: Job) {
        self.frame = None;
        self.queue.push_back(job);
        self.acknowledged = false;
    }
}

impl ThreadedSurface {
    /// Starts a writer thread that owns `inner`.
    pub fn new(inner: Box<dyn Surface + Send>) -> io::Result<Self> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            ready: Condvar::new(),
            stats: Mutex::new(RenderStats::default()),
        });
        let worker = {
            let shared = Arc::clone(&shared);
            thread::Builder::new()
                .name("tmplay-writer".to_owned())
                .spawn(move || run(inner, shared))?
        };
        Ok(Self {
            shared,
            worker: Some(worker),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.shared.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Queues a control job and waits until the worker has executed it.
    fn synchronise(&self, make: impl FnOnce() -> Job) {
        let mut state = self.lock();
        // A pending picture is superseded: a clear or an overlay covers it.
        state.push_synchronised(make());
        drop(state);
        self.shared.ready.notify_one();

        let mut state = self.lock();
        while !state.acknowledged && !state.shutdown {
            state = self.shared.ready.wait(state).unwrap_or_else(|error| error.into_inner());
        }
    }
}

impl Surface for ThreadedSurface {
    fn render(&mut self, frame: &PixelFrame, layout: &Layout) -> io::Result<()> {
        // The player reuses its decode buffer, so the worker needs its own copy.
        // A copy is a memcpy, not the encode and write this thread is removing.
        let image = PixelFrame::new(frame.size(), frame.format(), frame.data().to_vec()).map_err(io::Error::other)?;
        let mut state = self.lock();
        state.frame = Some(FrameJob {
            image,
            layout: *layout,
            status: None,
        });
        drop(state);
        self.shared.ready.notify_one();
        Ok(())
    }

    fn status(&mut self, layout: &Layout, text: &str) -> io::Result<()> {
        let mut state = self.lock();
        if let Some(frame) = &mut state.frame {
            // The status belongs after the frame it describes.
            frame.status = Some(text.to_owned());
        } else {
            state.queue.push_back(Job::Status {
                layout: *layout,
                text: text.to_owned(),
            });
        }
        drop(state);
        self.shared.ready.notify_one();
        Ok(())
    }

    fn clear(&mut self) -> io::Result<()> {
        self.synchronise(|| Job::Clear);
        Ok(())
    }

    fn overlay(&mut self, layout: &Layout, lines: &[&str]) -> io::Result<()> {
        let layout = *layout;
        let lines: Vec<String> = lines.iter().map(|line| (*line).to_owned()).collect();
        self.synchronise(|| Job::Overlay { layout, lines });
        Ok(())
    }

    fn set_compression(&mut self, compression: Compression) {
        let mut state = self.lock();
        state.queue.push_back(Job::SetCompression(compression));
        drop(state);
        self.shared.ready.notify_one();
    }

    fn stats(&self) -> RenderStats {
        *self.shared.stats.lock().unwrap_or_else(|error| error.into_inner())
    }
}

impl Drop for ThreadedSurface {
    fn drop(&mut self) {
        {
            let mut state = self.lock();
            state.shutdown = true;
        }
        self.shared.ready.notify_all();
        if let Some(worker) = self.worker.take() {
            // The worker drains what is queued and clears the picture on its way
            // out, so the terminal is restored before the session guard runs.
            let _ = worker.join();
        }
    }
}

/// One job: control first, then the latest frame.
fn next(state: &mut State) -> Option<Job> {
    state.queue.pop_front().or_else(|| state.frame.take().map(Job::Frame))
}

fn run(mut inner: Box<dyn Surface + Send>, shared: Arc<Shared>) {
    loop {
        let job = {
            let mut state = shared.state.lock().unwrap_or_else(|error| error.into_inner());
            loop {
                if let Some(job) = next(&mut state) {
                    break Some(job);
                }
                if state.shutdown {
                    break None;
                }
                state = shared.ready.wait(state).unwrap_or_else(|error| error.into_inner());
            }
        };
        let Some(job) = job else {
            break;
        };

        let acknowledge = match job {
            Job::Frame(job) => {
                let _ = inner.render(&job.image, &job.layout);
                if let Some(status) = job.status {
                    let _ = inner.status(&job.layout, &status);
                }
                false
            }
            Job::Status { layout, text } => {
                let _ = inner.status(&layout, &text);
                false
            }
            Job::Overlay { layout, lines } => {
                let references: Vec<&str> = lines.iter().map(String::as_str).collect();
                let _ = inner.overlay(&layout, &references);
                true
            }
            Job::Clear => {
                let _ = inner.clear();
                true
            }
            Job::SetCompression(compression) => {
                inner.set_compression(compression);
                false
            }
        };

        *shared.stats.lock().unwrap_or_else(|error| error.into_inner()) = inner.stats();

        if acknowledge {
            let mut state = shared.state.lock().unwrap_or_else(|error| error.into_inner());
            state.acknowledged = true;
            drop(state);
            shared.ready.notify_all();
        }
    }
}

#[cfg(test)]
// A test may `expect` with a message; production code may not.
#[allow(clippy::expect_used)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use frame::{CellMetrics, PixelFormat, Size};
    use terminal::TerminalSize;

    use super::*;
    use crate::layout::{LayoutOptions, Scale};

    fn layout() -> Layout {
        Layout::compute(
            TerminalSize::cells(4, 2),
            CellMetrics::new(1, 1),
            Size::new(4, 2),
            LayoutOptions::new(false, Scale::Stretch),
        )
        .expect("a layout")
    }

    fn frame(marker: u8) -> PixelFrame {
        PixelFrame::filled(Size::new(4, 2), PixelFormat::Rgb24, [marker, 0, 0, 255]).expect("a frame")
    }

    fn frame_job(marker: u8) -> FrameJob {
        FrameJob {
            image: frame(marker),
            layout: layout(),
            status: None,
        }
    }

    #[test]
    fn a_newer_frame_replaces_an_unwritten_one() {
        let mut state = State {
            frame: Some(frame_job(1)),
            ..State::default()
        };
        state.frame = Some(frame_job(2));

        let Some(Job::Frame(job)) = next(&mut state) else {
            panic!("the latest frame");
        };
        assert_eq!(job.image.data()[0], 2, "the older frame was dropped");
        assert!(next(&mut state).is_none());
    }

    #[test]
    fn a_control_is_taken_before_a_frame() {
        let mut state = State {
            frame: Some(frame_job(1)),
            ..State::default()
        };
        state.queue.push_back(Job::SetCompression(Compression::None));

        assert!(matches!(next(&mut state), Some(Job::SetCompression(_))));
        assert!(matches!(next(&mut state), Some(Job::Frame(_))));
    }

    #[test]
    fn clear_drops_the_pending_frame() {
        let mut state = State {
            frame: Some(frame_job(1)),
            ..State::default()
        };
        state.push_synchronised(Job::Clear);

        assert!(matches!(next(&mut state), Some(Job::Clear)));
        assert!(next(&mut state).is_none(), "the superseded frame was dropped");
    }

    /// A surface whose `render` blocks until the test releases it, so the test
    /// can prove `render` returns before the writer does.
    struct Blocker {
        entered: mpsc::Sender<()>,
        release: Arc<(Mutex<bool>, Condvar)>,
        log: Arc<Mutex<Vec<&'static str>>>,
    }

    impl Surface for Blocker {
        fn render(&mut self, _frame: &PixelFrame, _layout: &Layout) -> io::Result<()> {
            self.log
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push("render");
            let _ = self.entered.send(());
            let (lock, ready) = &*self.release;
            let mut open = lock.lock().unwrap_or_else(|error| error.into_inner());
            while !*open {
                open = ready.wait(open).unwrap_or_else(|error| error.into_inner());
            }
            Ok(())
        }

        fn status(&mut self, _layout: &Layout, _text: &str) -> io::Result<()> {
            self.log
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push("status");
            Ok(())
        }

        fn clear(&mut self) -> io::Result<()> {
            self.log.lock().unwrap_or_else(|error| error.into_inner()).push("clear");
            Ok(())
        }

        fn overlay(&mut self, _layout: &Layout, _lines: &[&str]) -> io::Result<()> {
            Ok(())
        }

        fn stats(&self) -> RenderStats {
            RenderStats::default()
        }
    }

    #[test]
    fn render_returns_while_the_writer_is_blocked() {
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let log = Arc::new(Mutex::new(Vec::new()));
        let (entered, entered_rx) = mpsc::channel();
        let fake = Blocker {
            entered,
            release: Arc::clone(&release),
            log: Arc::clone(&log),
        };

        let (done, done_rx) = mpsc::channel();
        thread::scope(|scope| {
            let release = Arc::clone(&release);
            let log = Arc::clone(&log);
            scope.spawn(move || {
                let mut surface = ThreadedSurface::new(Box::new(fake)).expect("a writer");
                surface.render(&frame(1), &layout()).expect("a frame");
                // If `render` were synchronous this would never be reached.
                entered_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("the writer started");
                *release.0.lock().unwrap_or_else(|error| error.into_inner()) = true;
                release.1.notify_all();
                surface.clear().expect("a clear");
                assert_eq!(
                    log.lock().unwrap_or_else(|error| error.into_inner()).last().copied(),
                    Some("clear"),
                    "the clear is written last"
                );
                let _ = done.send(());
            });
            done_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("the writer finished");
        });
    }
}
