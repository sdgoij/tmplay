//! A GPUI front end for the decoders tmplay uses in a terminal.
//!
//! The same `media` crate, the same `frame` geometry, drawn into a window
//! instead of into a cell grid. This is a spike: it plays a file once, at the
//! stream's own pace, and stops at the end.

use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use frame::{Frame as PixelFrame, Size};
use gpui::{
    App, AsyncApp, Bounds, Context, ImageSource, ObjectFit, Render, RenderImage, WeakEntity, Window, WindowBounds,
    WindowOptions, div, img, prelude::*, px, size,
};
use gpui_platform::application;
use media::{Media, Poll};

/// How often the view checks for a frame. The decoder paces the stream; this
/// is only how late a frame can be noticed.
const TICK: Duration = Duration::from_millis(4);
const WINDOW_MAX_WIDTH: f32 = 1280.0;
const WINDOW_MAX_HEIGHT: f32 = 720.0;

struct Player {
    media: Media,
    /// Decoded ahead of its timestamp, kept until the clock reaches it.
    pending: Option<Due>,
    showing: Option<Arc<RenderImage>>,
    started: Instant,
    size: Size,
}

struct Due {
    image: Arc<RenderImage>,
    at: Duration,
}

impl Player {
    fn open(path: &Path) -> Result<Self, Box<dyn Error>> {
        let mut media = Media::open(path)?;
        let (width, height, codec) = {
            let video = media.info().video.as_ref().ok_or("the file has no video stream")?;
            (video.width, video.height, video.codec)
        };
        let size = Size::new(width, height);
        eprintln!("gui: {} ({width}x{height}, {codec})", path.display());
        media.start(size, false)?;
        Ok(Self {
            media,
            pending: None,
            showing: None,
            started: Instant::now(),
            size,
        })
    }

    /// Advances one frame if its timestamp has arrived.
    fn tick(&mut self) {
        if self.pending.is_none() {
            match self.media.video(Duration::ZERO) {
                Poll::Ready(frame) => {
                    self.pending = Some(Due {
                        image: render_image(&frame.image),
                        at: Duration::from_nanos(frame.pts_nanos),
                    });
                }
                Poll::Empty => return,
                Poll::Failed(error) => {
                    eprintln!("gui: {error}");
                    return;
                }
            }
        }
        if self
            .pending
            .as_ref()
            .is_some_and(|due| self.started.elapsed() >= due.at)
        {
            self.showing = self.pending.take().map(|due| due.image);
        }
    }

    /// The window size: the picture scaled up to fill, within the limits.
    fn window_size(&self) -> (f32, f32) {
        let width = f32::from(u16::try_from(self.size.width).unwrap_or(u16::MAX));
        let height = f32::from(u16::try_from(self.size.height).unwrap_or(u16::MAX));
        let scale = (WINDOW_MAX_WIDTH / width)
            .min(WINDOW_MAX_HEIGHT / height)
            .clamp(1.0, 8.0);
        (width * scale, height * scale)
    }
}

/// A decoded frame as GPUI draws it: BGRA, four bytes a pixel.
fn render_image(image: &PixelFrame) -> Arc<RenderImage> {
    let size = image.size();
    let stride = image.stride();
    let data = image.data();
    let mut bgra = Vec::with_capacity((size.width * size.height * 4) as usize);
    for row in 0..size.height as usize {
        let start = row * stride;
        for column in 0..size.width as usize {
            let at = start + column * 3;
            bgra.extend_from_slice(&[data[at + 2], data[at + 1], data[at], u8::MAX]);
        }
    }
    let buffer = image::RgbaImage::from_raw(size.width, size.height, bgra).expect("a whole frame");
    Arc::new(RenderImage::new([image::Frame::new(buffer)]))
}

impl Render for Player {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let picture = match &self.showing {
            Some(image) => img(ImageSource::Render(image.clone()))
                .size_full()
                .object_fit(ObjectFit::Contain)
                .into_any_element(),
            None => div().size_full().into_any_element(),
        };
        div().size_full().bg(gpui::black()).child(picture)
    }
}

fn main() {
    let path = std::env::args().nth(1).map_or_else(
        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../crates/media/fixtures/av/av.mp4"),
        PathBuf::from,
    );
    let player = match Player::open(&path) {
        Ok(player) => player,
        Err(error) => {
            eprintln!("gui: {error}");
            std::process::exit(1);
        }
    };
    let (width, height) = player.window_size();

    application().run(move |cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(width), px(height)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            move |_window, cx| {
                cx.new(|cx| {
                    cx.spawn(async move |this: WeakEntity<Player>, cx: &mut AsyncApp| {
                        loop {
                            cx.background_executor().timer(TICK).await;
                            let alive = this.update(cx, |player, cx| {
                                player.tick();
                                cx.notify();
                            });
                            if alive.is_err() {
                                break;
                            }
                        }
                    })
                    .detach();
                    player
                })
            },
        )
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}
