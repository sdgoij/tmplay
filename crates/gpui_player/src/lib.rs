//! A GPUI window front end for the decoders the terminal player uses.
//!
//! The decoder, the geometry and the playback rules are the workspace's; only
//! the surface is new. The terminal player draws into a cell grid, this one into
//! a window, and neither owns any of the others' rules: `media` decodes,
//! `playback`'s [`Core`] schedules and applies the controls, `frame` says where
//! a pixel goes.
//!
//! The window is a thin shell around the same poll loop the terminal player
//! runs: ask the core for a frame, paint it, ask again.

use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use frame::{Frame as PixelFrame, Size};
use gpui::{
    App, AsyncApp, Bounds, ClickEvent, Context, Decorations, FocusHandle, ImageSource, KeyDownEvent, Keystroke,
    MouseButton, ObjectFit, Pixels, Render, RenderImage, ScrollDelta, ScrollEvent, SharedString, TitlebarOptions,
    WeakEntity, Window, WindowBounds, WindowOptions, div, img, prelude::*, px, size,
};
use playback::{Action, Core, LONG_SEEK_STEP, SEEK_STEP, SHORT_SEEK_STEP};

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
    let opened = Player::open(path)?;
    let title = opened.title.clone();
    let (width, height) = window_size(opened.size);

    gpui_platform::application().run(move |cx: &mut App| {
        // Closing the last window has to end the process: GPUI keeps its event
        // loop alive otherwise, and `play` would never return.
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();

        let player = cx.new(|cx| {
            let player = opened.into_player(cx);
            cx.spawn(async move |this: WeakEntity<Player>, cx: &mut AsyncApp| {
                loop {
                    cx.background_executor().timer(TICK).await;
                    let alive = this.update(cx, |player, cx| player.tick(cx));
                    match alive {
                        Ok(true) => {}
                        Ok(false) | Err(_) => break,
                    }
                }
            })
            .detach();
            player
        });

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
            {
                let player = player.clone();
                move |window, cx| {
                    // A window without a focused view receives no keys.
                    let handle = player.read(cx).focus.clone();
                    window.focus(&handle, cx);
                    player.clone()
                }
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

/// The actions the window's keys ask for. `key` is the printed character, and
/// `shift` separates the fine seek from the coarse one (and `f` from `F`).
fn action_for(keystroke: &Keystroke) -> Option<Action> {
    let shift = keystroke.modifiers.shift;
    match keystroke.key.as_str() {
        "q" | "escape" => Some(Action::Quit),
        "space" | "p" => Some(Action::TogglePause),
        "m" => Some(Action::ToggleMute),
        "v" => Some(Action::NextVisual),
        "s" => Some(Action::ToggleStatus),
        "?" => Some(Action::Help),
        "f" if shift => Some(Action::ToggleFullscreen),
        "f" => Some(Action::ToggleScale),
        "left" if shift => Some(Action::Seek(-SHORT_SEEK_STEP)),
        "left" => Some(Action::Seek(-SEEK_STEP)),
        "right" if shift => Some(Action::Seek(SHORT_SEEK_STEP)),
        "right" => Some(Action::Seek(SEEK_STEP)),
        "j" => Some(Action::Seek(-LONG_SEEK_STEP)),
        "l" => Some(Action::Seek(LONG_SEEK_STEP)),
        "0" => Some(Action::SeekFraction(0)),
        "1" => Some(Action::SeekFraction(1)),
        "2" => Some(Action::SeekFraction(2)),
        "3" => Some(Action::SeekFraction(3)),
        "4" => Some(Action::SeekFraction(4)),
        "5" => Some(Action::SeekFraction(5)),
        "6" => Some(Action::SeekFraction(6)),
        "7" => Some(Action::SeekFraction(7)),
        "8" => Some(Action::SeekFraction(8)),
        "9" => Some(Action::SeekFraction(9)),
        "up" => Some(Action::VolumeUp),
        "down" => Some(Action::VolumeDown),
        "<" => Some(Action::Previous),
        ">" => Some(Action::Next),
        "," if shift => Some(Action::Previous),
        "." if shift => Some(Action::Next),
        "pageup" => Some(Action::Previous),
        "pagedown" => Some(Action::Next),
        _ => None,
    }
}

/// The action a wheel event asks for. No vertical motion is ignored; shift
/// steps the volume and the bare wheel seeks. A positive vertical delta is a
/// wheel turned away from the user, which seeks forward.
fn scroll_action(event: &ScrollEvent) -> Option<Action> {
    let forward = match event.delta {
        ScrollDelta::Lines(delta) => {
            if delta.y > 0.0 {
                true
            } else if delta.y < 0.0 {
                false
            } else {
                return None;
            }
        }
        ScrollDelta::Pixels(delta) => {
            if delta.y > Pixels::ZERO {
                true
            } else if delta.y < Pixels::ZERO {
                false
            } else {
                return None;
            }
        }
    };
    if event.modifiers.shift {
        Some(if forward { Action::VolumeUp } else { Action::VolumeDown })
    } else {
        Some(Action::Seek(if forward { SEEK_STEP } else { -SEEK_STEP }))
    }
}

/// An item opened before a window exists: a `FocusHandle` needs an `App`, which
/// `play` has only inside the event loop, so the entity is built there.
struct Opened {
    core: Core,
    title: SharedString,
    size: Size,
}

impl Opened {
    fn into_player(self, cx: &mut Context<Player>) -> Player {
        Player {
            core: self.core,
            title: self.title,
            focus: cx.focus_handle(),
            fit: true,
            frame: None,
            wall: Instant::now(),
            error: None,
        }
    }
}

struct Player {
    core: Core,
    /// What the window is called: the file's name.
    title: SharedString,
    /// Receives the keys while the picture has focus.
    focus: FocusHandle,
    /// `true` draws the whole picture (contain), `false` stretches it (fill).
    fit: bool,
    frame: Option<Arc<RenderImage>>,
    /// The wall origin every [`Core`] call is measured from.
    wall: Instant,
    /// A decode failure, shown in place of the picture.
    error: Option<String>,
}

impl Player {
    /// Opens the file and starts the decoder before a window exists, so a
    /// failure is reported to the caller rather than in the tick loop.
    fn open(path: &Path) -> Result<Opened, Error> {
        let mut core = Core::open(path)?;
        let (width, height) = {
            let video = core.info().video.as_ref().ok_or(Error::NoVideo)?;
            (video.width, video.height)
        };
        let size = Size::new(width, height);
        core.start(size, None, false)?;
        Ok(Opened {
            core,
            title: title_for(path),
            size,
        })
    }

    /// One tick at the window's wall clock. Returns `false` once the decoder
    /// has failed and the loop should stop.
    fn tick(&mut self, cx: &mut Context<Self>) -> bool {
        match self.core.tick(self.wall.elapsed()) {
            Ok(Some(frame)) => {
                if let Some(image) = render_image(&frame.image) {
                    self.frame = Some(image);
                }
                cx.notify();
                true
            }
            // No OSD yet, so nothing changes while a frame is not due.
            Ok(None) => true,
            Err(error) => {
                self.error = Some(error.to_string());
                cx.notify();
                false
            }
        }
    }

    /// Applies an action, handling the ones the surface owns and handing the
    /// rest to the core.
    fn handle(&mut self, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        match action {
            Action::Quit => {
                window.remove_window();
                return;
            }
            // D2 adds the help overlay and the visualiser; D6 adds the queue.
            // The keys are accepted now so the map is the whole set.
            Action::Help | Action::NextVisual | Action::Next | Action::Previous => {}
            Action::ToggleFullscreen => window.toggle_fullscreen(),
            Action::ToggleScale => self.fit = !self.fit,
            other => {
                // D2's OSD and the queue consume what `apply` returns; until
                // then the surface owns nothing else.
                let _unhandled = self.core.apply(other, self.wall.elapsed());
            }
        }
        cx.notify();
    }
}

impl Render for Player {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let picture = match &self.error {
            Some(message) => div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(gpui::black())
                .child(
                    div()
                        .text_sm()
                        .text_color(gpui::white())
                        .child(SharedString::from(message.clone())),
                )
                .into_any_element(),
            None => match &self.frame {
                Some(image) => img(ImageSource::Render(image.clone()))
                    .size_full()
                    .object_fit(if self.fit { ObjectFit::Contain } else { ObjectFit::Fill })
                    .into_any_element(),
                None => div().size_full().into_any_element(),
            },
        };

        let screen = div()
            .size_full()
            .bg(gpui::black())
            .child(picture)
            .id("picture")
            .on_click(cx.listener(|this, event: &ClickEvent, window, cx| {
                if event.click_count() >= 2 {
                    this.handle(Action::ToggleFullscreen, window, cx);
                } else {
                    this.handle(Action::TogglePause, window, cx);
                }
            }))
            .on_scroll(cx.listener(|this, event: &ScrollEvent, window, cx| {
                if let Some(action) = scroll_action(event) {
                    this.handle(action, window, cx);
                }
            }));

        // GPUI says who draws the chrome: the platform (Windows, macOS, X11
        // with a window manager) or the application (Wayland and X11 default
        // to client-side). The compositor is under no obligation to decorate a
        // client-side window, and WSLg's does not, so the window would arrive
        // as a bare picture.
        let body = match window.window_decorations() {
            Decorations::Server => screen.into_any_element(),
            Decorations::Client { .. } => div()
                .size_full()
                .flex()
                .flex_col()
                .child(self.title_bar())
                .child(div().flex_1().child(screen))
                .into_any_element(),
        };

        let focus = self.focus.clone();
        div()
            .size_full()
            .track_focus(&focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if let Some(action) = action_for(&event.keystroke) {
                    this.handle(action, window, cx);
                }
            }))
            .child(body)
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

    fn keystroke(source: &'static str) -> Keystroke {
        match Keystroke::parse(source) {
            Ok(keystroke) => keystroke,
            Err(error) => panic!("{source} is not a keystroke: {error}"),
        }
    }

    fn action(source: &'static str) -> Option<Action> {
        action_for(&keystroke(source))
    }

    #[test]
    fn every_window_key_maps_to_its_action() {
        let bindings = [
            ("q", Action::Quit),
            ("ctrl-q", Action::Quit),
            ("cmd-q", Action::Quit),
            ("escape", Action::Quit),
            ("space", Action::TogglePause),
            ("p", Action::TogglePause),
            ("m", Action::ToggleMute),
            ("v", Action::NextVisual),
            ("f", Action::ToggleScale),
            ("F", Action::ToggleFullscreen),
            ("s", Action::ToggleStatus),
            ("?", Action::Help),
            ("left", Action::Seek(-SEEK_STEP)),
            ("right", Action::Seek(SEEK_STEP)),
            ("shift-left", Action::Seek(-SHORT_SEEK_STEP)),
            ("shift-right", Action::Seek(SHORT_SEEK_STEP)),
            ("j", Action::Seek(-LONG_SEEK_STEP)),
            ("l", Action::Seek(LONG_SEEK_STEP)),
            ("up", Action::VolumeUp),
            ("down", Action::VolumeDown),
            ("<", Action::Previous),
            (">", Action::Next),
            ("shift-,", Action::Previous),
            ("shift-.", Action::Next),
            ("pageup", Action::Previous),
            ("pagedown", Action::Next),
        ];
        for (source, expected) in bindings {
            assert_eq!(action(source), Some(expected), "{source}");
        }
    }

    #[test]
    fn each_digit_seeks_to_its_tenth() {
        let digits = [
            ("0", 0u8),
            ("1", 1u8),
            ("2", 2u8),
            ("3", 3u8),
            ("4", 4u8),
            ("5", 5u8),
            ("6", 6u8),
            ("7", 7u8),
            ("8", 8u8),
            ("9", 9u8),
        ];
        for (source, digit) in digits {
            assert_eq!(action(source), Some(Action::SeekFraction(digit)), "{source}");
        }
    }

    #[test]
    fn an_unbound_key_is_ignored() {
        assert_eq!(action("x"), None);
        assert_eq!(action("ctrl-x"), None);
    }

    #[test]
    fn shift_left_is_a_short_seek() {
        assert_eq!(action("shift-left"), Some(Action::Seek(-SHORT_SEEK_STEP)));
    }

    #[test]
    fn nine_seeks_to_ninety_percent() {
        assert_eq!(action("9"), Some(Action::SeekFraction(9)));
    }

    #[test]
    fn ctrl_q_quits() {
        assert_eq!(action("ctrl-q"), Some(Action::Quit));
    }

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
