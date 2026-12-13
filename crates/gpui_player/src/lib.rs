//! A GPUI window front end for the decoders the terminal player uses.
//!
//! The decoder, the geometry and the clock are the workspace's; only the
//! surface is new. The terminal player draws into a cell grid, this one into a
//! window, and neither owns any of the others' rules: `media` decodes,
//! `player`'s [`Clock`] says what time it is, `frame` says where a pixel goes.
//!
//! The window is a thin shell around the same poll loop the terminal player
//! runs: ask the decoder for a frame, hold it until the clock reaches its
//! timestamp, paint it, ask again.

use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use frame::{Frame as PixelFrame, Size};
use gpui::{
    App, AsyncApp, Bounds, Context, Decorations, ImageSource, MouseButton, ObjectFit, Render, RenderImage,
    SharedString, TitlebarOptions, WeakEntity, Window, WindowBounds, WindowOptions, div, img, prelude::*, px, size,
};
use media::{Media, Poll};
use player::Clock;

/// How often the view looks for a frame. The decoder paces the stream; this is
/// only how late a frame can be noticed.
const TICK: Duration = Duration::from_millis(4);
/// The window never grows past this, so a 4K file does not open a 4K window.
const WINDOW_MAX_WIDTH: u32 = 1280;
const WINDOW_MAX_HEIGHT: u32 = 720;

/// Why a window could not be opened or played.
#[derive(Debug)]
pub enum Error {
    /// The file, its streams or its codec failed.
    Media(media::MediaError),
    /// The container has no video stream, so there is nothing to draw.
    NoVideo,
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Media(error) => write!(formatter, "{error}"),
            Self::NoVideo => write!(formatter, "the file has no video stream"),
        }
    }
}

impl std::error::Error for Error {}

impl From<media::MediaError> for Error {
    fn from(error: media::MediaError) -> Self {
        Self::Media(error)
    }
}

/// Opens `path` in a window and returns when the window closes.
pub fn play(path: &Path) -> Result<(), Error> {
    let player = Player::open(path)?;
    let title = player.title.clone();
    let (width, height) = window_size(player.size);

    gpui_platform::application().run(move |cx: &mut App| {
        // Closing the last window has to end the process: GPUI keeps its event
        // loop alive otherwise, and `play` would never return.
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();

        let bounds = Bounds::centered(None, size(px(width as f32), px(height as f32)), cx);
        let opened = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some(title.clone()),
                    ..Default::default()
                }),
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
        );

        // `detach_and_log_err` reports through the `log` facade, and a binary
        // this small installs no logger, so a window that cannot open would
        // exit silently. Await the handle and say it on stderr instead.
        cx.spawn(async move |cx: &mut AsyncApp| {
            if let Err(error) = opened.await {
                eprintln!("tmplay: cannot open a window: {error}");
                cx.update(|cx| cx.quit());
            }
        })
        .detach();

        cx.activate(true);
    });
    Ok(())
}

/// The window size for a picture: the largest rectangle with its aspect that
/// fits the limits, by the same integer rule the terminal layout uses.
fn window_size(picture: Size) -> (u32, u32) {
    let rect = frame::fit(
        picture,
        Size::new(WINDOW_MAX_WIDTH, WINDOW_MAX_HEIGHT),
        frame::Fit::Contain,
    );
    (rect.width, rect.height)
}

/// The window's name: the file's name, or the whole path when it has none.
fn title_for(path: &Path) -> SharedString {
    path.file_name()
        .map_or_else(
            || path.display().to_string(),
            |name| name.to_string_lossy().into_owned(),
        )
        .into()
}

/// A decoded frame as GPUI draws it: BGRA, four bytes a pixel.
fn render_image(image: &PixelFrame) -> Option<Arc<RenderImage>> {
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
    let buffer = image::RgbaImage::from_raw(size.width, size.height, bgra)?;
    Some(Arc::new(RenderImage::new([image::Frame::new(buffer)])))
}

struct Player {
    /// What the window is called: the file's name.
    title: SharedString,
    media: Media,
    /// The media clock: 0 at the first frame, advanced by the window's own
    /// wall time. Audio would drive it through `set` once it plays.
    clock: Clock,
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
    fn open(path: &Path) -> Result<Self, Error> {
        let mut media = Media::open(path)?;
        let (width, height) = {
            let video = media.info().video.as_ref().ok_or(Error::NoVideo)?;
            (video.width, video.height)
        };
        let size = Size::new(width, height);
        media.start(size, false)?;
        Ok(Self {
            title: title_for(path),
            media,
            clock: Clock::new(),
            pending: None,
            showing: None,
            started: Instant::now(),
            size,
        })
    }

    /// Advances one frame if the clock has reached its timestamp.
    fn tick(&mut self) {
        if self.pending.is_none() {
            match self.media.video(Duration::ZERO) {
                Poll::Ready(frame) => {
                    if let Some(image) = render_image(&frame.image) {
                        self.pending = Some(Due {
                            image,
                            at: Duration::from_nanos(frame.pts_nanos),
                        });
                    }
                }
                Poll::Empty => return,
                Poll::Failed(error) => {
                    eprintln!("tmplay: {error}");
                    return;
                }
            }
        }
        let now = self.clock.now(self.started.elapsed());
        if self.pending.as_ref().is_some_and(|due| now >= due.at) {
            self.showing = self.pending.take().map(|due| due.image);
        }
    }
}

impl Render for Player {
    fn render(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let picture = match &self.showing {
            Some(image) => img(ImageSource::Render(image.clone()))
                .size_full()
                .object_fit(ObjectFit::Contain)
                .into_any_element(),
            None => div().size_full().into_any_element(),
        };
        let screen = div().size_full().bg(gpui::black()).child(picture);

        // GPUI says who draws the chrome: the platform (Windows, macOS, X11
        // with a window manager) or the application (Wayland and X11 default
        // to client-side). The compositor is under no obligation to decorate a
        // client-side window, and WSLg's does not, so the window would arrive
        // as a bare picture.
        match window.window_decorations() {
            Decorations::Server => screen.into_any_element(),
            Decorations::Client { .. } => div()
                .size_full()
                .flex()
                .flex_col()
                .child(self.title_bar())
                .child(div().flex_1().child(screen))
                .into_any_element(),
        }
    }
}

impl Player {
    /// A title bar for the platforms where the application owns the chrome:
    /// the file's name, a close button, and a drag region like a native one.
    fn title_bar(&self) -> impl IntoElement {
        div()
            .flex()
            .items_center()
            .py_2()
            .px_3()
            .bg(gpui::rgb(0x1e1e1e))
            .child(
                div()
                    .flex_1()
                    .text_sm()
                    .text_color(gpui::rgb(0xd4d4d4))
                    .child(self.title.clone())
                    .on_mouse_down(MouseButton::Left, |_, window, _| window.start_window_move()),
            )
            .child(
                div()
                    .px_2()
                    .text_sm()
                    .text_color(gpui::rgb(0xd4d4d4))
                    .cursor_pointer()
                    .child("×")
                    .on_mouse_down(MouseButton::Left, |_, window, _| window.remove_window()),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_small_picture_is_scaled_to_fill_the_window() {
        assert_eq!(window_size(Size::new(160, 90)), (1280, 720));
    }

    #[test]
    fn a_picture_wider_than_the_limit_keeps_its_aspect() {
        assert_eq!(window_size(Size::new(1920, 1080)), (1280, 720));
    }

    #[test]
    fn a_tall_picture_is_limited_by_height() {
        assert_eq!(window_size(Size::new(720, 1280)), (405, 720));
    }

    #[test]
    fn a_square_picture_is_limited_by_height() {
        assert_eq!(window_size(Size::new(16, 16)), (720, 720));
    }

    #[test]
    fn the_window_is_named_for_the_file_it_plays() {
        assert_eq!(
            title_for(Path::new("/videos/bad.day.2026.mkv")).as_ref(),
            "bad.day.2026.mkv"
        );
        assert_eq!(title_for(Path::new("av.mp4")).as_ref(), "av.mp4");
    }

    #[test]
    fn a_path_without_a_name_is_the_whole_title() {
        assert_eq!(title_for(Path::new("/")).as_ref(), "/");
    }
}
