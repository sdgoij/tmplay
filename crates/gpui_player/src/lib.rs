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
    MouseButton, MouseMoveEvent, ObjectFit, Pixels, Render, RenderImage, ScrollDelta, ScrollEvent, SharedString,
    TitlebarOptions, WeakEntity, Window, WindowBounds, WindowOptions, div, img, prelude::*, px, rgba, size,
};
use playback::{Action, Core, LONG_SEEK_STEP, SEEK_STEP, SHORT_SEEK_STEP};
use player::status;

/// How often the view looks for a frame. The decoder paces the stream; this is
/// only how late a frame can be noticed.
const TICK: Duration = Duration::from_millis(4);
/// The window never grows past this, so a 4K file does not open a 4K window.
const WINDOW_MAX_WIDTH: u32 = 1280;
const WINDOW_MAX_HEIGHT: u32 = 720;
/// The OSD hides this long after the last input while playing.
const OSD_TIMEOUT: Duration = Duration::from_millis(2_500);
/// The progress bar leaves 24 px of the viewport at each side.
const OSD_BAR_INSET: u32 = 48;
/// The progress bar never grows past this, however wide the window is.
const OSD_BAR_MAX: u32 = 720;
/// The measured height of the client title bar (`py_2` plus `text_sm`), so the
/// drawn bar and the content height below it agree and the OSD is not clipped.
const TITLE_BAR_HEIGHT: u64 = 31;
/// The most pixels the decoder produces for one frame. This is the CLI's
/// default; `--max-pixels` is wired in M10.9.
const MAX_PIXELS: u64 = 1_000_000;

/// The window's key map, shown by `?`. It differs from the terminal's, so it is
/// a `const` here rather than the binary's help panel.
const HELP: &[&str] = &[
    "tmplay",
    "",
    "q / Ctrl+Q / Esc   close",
    "Esc (fullscreen)   leave fullscreen",
    "space / p / click  pause",
    "left / right       seek 5 s",
    "shift+left/right   seek 1 s",
    "j / l              seek 10 s",
    "0-9                seek 0-90 %",
    "up / down          volume 5 %",
    "m                  mute",
    "v                  next visual",
    "f                  fit / stretch",
    "F / double-click   fullscreen",
    "s                  toggle OSD",
    "< / > / PgUp/PgDn  previous / next",
    "?                  close help",
];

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
    let (width, height) = window_size(opened.picture);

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

/// The decode rectangle for a content area: the picture fitted within it (or
/// stretched to it), then capped to the frame budget. Fit keeps the picture's
/// aspect, stretch uses the content area as it is, and the cap bounds the
/// pixels the decoder produces however large the window grows.
fn decode_target(content: Size, picture: Size, fit: bool) -> Size {
    let size = if fit {
        let rect = frame::fit(picture, content, frame::Fit::Contain);
        Size::new(rect.width, rect.height)
    } else {
        content
    };
    frame::cap_pixels(size, MAX_PIXELS)
}

/// Whether the application draws its own title bar: GPUI says the client owns
/// the chrome and the window is not fullscreen.
fn app_draws_chrome(window: &Window) -> bool {
    matches!(window.window_decorations(), Decorations::Client { .. }) && !window.is_fullscreen()
}

/// The logical height below the drawn title bar: the picture's height in the
/// viewport.
fn content_height(window: &Window) -> u64 {
    let viewport = u64::from(u32::from(window.viewport_size().height));
    if app_draws_chrome(window) {
        viewport.saturating_sub(TITLE_BAR_HEIGHT)
    } else {
        viewport
    }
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

/// Whether the OSD should be drawn: enabled, not covered by the help overlay,
/// and either paused or inside the idle window after the last input.
fn osd_visible(enabled: bool, paused: bool, help: bool, idle: Duration) -> bool {
    enabled && !help && (paused || idle < OSD_TIMEOUT)
}

/// An item opened before a window exists: a `FocusHandle` needs an `App`, which
/// `play` has only inside the event loop, so the entity is built there.
struct Opened {
    core: Core,
    title: SharedString,
    /// The picture's own size, before the window fits it.
    picture: Size,
    /// The rectangle the first render fits; the window corrects it for its
    /// chrome before the first frame arrives.
    target: Size,
}

impl Opened {
    fn into_player(self, cx: &mut Context<Player>) -> Player {
        Player {
            core: self.core,
            title: self.title,
            picture: self.picture,
            target: self.target,
            focus: cx.focus_handle(),
            fit: true,
            frame: None,
            wall: Instant::now(),
            error: None,
            notice: None,
            osd: true,
            help: false,
            resume_after_help: false,
            last_input: Instant::now(),
            osd_shown: false,
            osd_tenths: 0,
        }
    }
}

struct Player {
    core: Core,
    /// What the window is called: the file's name.
    title: SharedString,
    /// The picture's own size, which [`decode_target`] fits into the content
    /// area.
    picture: Size,
    /// The rectangle the decoder is currently producing. A resize that changes
    /// it only retargets the decoder; it never restarts it.
    target: Size,
    /// Receives the keys while the picture has focus.
    focus: FocusHandle,
    /// `true` draws the whole picture (contain), `false` stretches it (fill).
    fit: bool,
    frame: Option<Arc<RenderImage>>,
    /// The wall origin every [`Core`] call is measured from.
    wall: Instant,
    /// A decode failure, shown in place of the picture.
    error: Option<String>,
    /// A one-time device warning, shown as a banner over the picture. Distinct
    /// from `error`, which replaces the picture and stops the loop.
    notice: Option<String>,
    /// Whether `s` has left the OSD enabled.
    osd: bool,
    /// Whether the help overlay covers the window.
    help: bool,
    /// The file the help overlay paused, so closing it resumes only that one.
    resume_after_help: bool,
    /// When the last mouse or key input arrived; the OSD's idle clock.
    last_input: Instant,
    /// The OSD visibility at the last tick, so an unchanged one does not notify.
    osd_shown: bool,
    /// The tenth of a second the OSD last showed, for the same reason.
    osd_tenths: u128,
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
        let picture = Size::new(width, height);
        // The first decode fits the picture to the window it will open; the
        // first render corrects it for the title bar the window draws.
        let (window_width, window_height) = window_size(picture);
        let target = decode_target(Size::new(window_width, window_height), picture, true);
        // Open the device only for a file with an audio stream, and let a
        // missing one degrade to silent playback rather than failing the run
        // (ADR 004). The terminal prints the same line before its screen
        // changes.
        let sink = if core.info().audio.is_some() {
            match playback::open_sink() {
                Ok(sink) => Some(sink),
                Err(error) => {
                    eprintln!("tmplay: {error}; continuing without sound");
                    None
                }
            }
        } else {
            None
        };
        core.start(target, sink, false)?;
        Ok(Opened {
            core,
            title: title_for(path),
            picture,
            target,
        })
    }

    /// One tick at the window's wall clock. Returns `false` once the decoder
    /// has failed and the loop should stop.
    fn tick(&mut self, cx: &mut Context<Self>) -> bool {
        let wall = self.wall.elapsed();
        let mut changed = false;
        match self.core.tick(wall) {
            Ok(Some(frame)) => {
                if let Some(image) = render_image(&frame.image) {
                    self.frame = Some(image);
                }
                changed = true;
            }
            Ok(None) => {}
            Err(error) => {
                self.error = Some(error.to_string());
                cx.notify();
                return false;
            }
        }

        // A device that failed after start degrades once to wall time; the
        // core hands the warning back here exactly once.
        if let Some(warning) = self.core.take_warning() {
            self.notice = Some(warning);
            cx.notify();
        }

        // The OSD shows a tenth of a second and its own visibility. Repaint only
        // when one of those changes, so the 4 ms tick is not a redraw per frame.
        let position = self.core.position(wall);
        let visible = osd_visible(self.osd, self.core.paused(), self.help, self.last_input.elapsed());
        let tenths = position.as_millis() / 100;
        let visibility_changed = self.osd_shown != visible;
        let tenth_changed = visible && self.osd_tenths != tenths;
        self.osd_shown = visible;
        self.osd_tenths = tenths;
        if changed || visibility_changed || tenth_changed {
            cx.notify();
        }
        true
    }

    /// Routes a key: `Esc` closes the help first, then leaves fullscreen, then
    /// closes the window; every other key goes through the action map.
    fn handle_key(&mut self, keystroke: &Keystroke, window: &mut Window, cx: &mut Context<Self>) {
        if keystroke.key == "escape" {
            if self.help {
                self.set_help(false, cx);
            } else if window.is_fullscreen() {
                window.toggle_fullscreen();
                cx.notify();
            } else {
                window.remove_window();
            }
            return;
        }
        if let Some(action) = action_for(keystroke) {
            self.handle(action, window, cx);
        }
    }

    /// Applies an action, handling the ones the surface owns and handing the
    /// rest to the core.
    fn handle(&mut self, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        self.last_input = Instant::now();
        match action {
            Action::Quit => {
                window.remove_window();
                return;
            }
            Action::Help => self.set_help(!self.help, cx),
            // The audio-only analyser is M10.7; the key exists so the map is
            // the whole set.
            Action::NextVisual => {}
            // One file per window until the queue lands in M10.6.
            Action::Next | Action::Previous => {}
            Action::ToggleFullscreen => window.toggle_fullscreen(),
            Action::ToggleScale => self.fit = !self.fit,
            Action::ToggleStatus => self.osd = !self.osd,
            other => {
                // Pause, mute, volume and the seeks are the core's.
                let _unhandled = self.core.apply(other, self.wall.elapsed());
            }
        }
        cx.notify();
    }

    /// Opens or closes the help overlay. Opening pauses a playing file and
    /// remembers it; closing resumes only a file the overlay paused.
    fn set_help(&mut self, open: bool, cx: &mut Context<Self>) {
        if open == self.help {
            return;
        }
        if open {
            self.resume_after_help = !self.core.paused();
            if !self.core.paused() {
                let _unhandled = self.core.apply(Action::TogglePause, self.wall.elapsed());
            }
        } else if self.resume_after_help && self.core.paused() {
            let _unhandled = self.core.apply(Action::TogglePause, self.wall.elapsed());
        }
        self.help = open;
        self.last_input = Instant::now();
        cx.notify();
    }
}

impl Render for Player {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The decoder must produce frames at the size the window shows. The
        // content area is the viewport in device pixels, minus the title bar
        // the application draws when it owns the chrome; a change retargets the
        // decoder without restarting it. This render is already happening, so
        // no notify: the next frame decoded at the new size will notify.
        let viewport = window.viewport_size();
        let scale = window.scale_factor();
        let content = Size::new(
            u32::from(viewport.width * scale),
            u32::from(px(content_height(window) as f32) * scale),
        );
        let target = decode_target(content, self.picture, self.fit);
        if target != self.target {
            self.target = target;
            self.core.set_target(target);
        }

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

        // A `%` height inside the `flex_1` wrapper resolves against the column,
        // so the picture would span the full viewport and push the bottom-anchored
        // OSD under the edge when the client bar is drawn. Give the screen the
        // exact content height instead: bar + screen sum to the viewport.
        let draws_chrome = app_draws_chrome(window);
        let content_height = content_height(window);

        let mut screen = div()
            .relative()
            .w_full()
            .h(px(content_height as f32))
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
            }))
            .on_mouse_move(cx.listener(|this, _event: &MouseMoveEvent, _window, cx| {
                this.last_input = Instant::now();
                cx.notify();
            }));

        if osd_visible(self.osd, self.core.paused(), self.help, self.last_input.elapsed()) {
            screen = screen.child(self.osd(window));
        }

        // The banner sits over the picture, unlike `error`, which replaces it.
        if let Some(notice) = &self.notice {
            screen = screen.child(self.notice_banner(notice));
        }

        // GPUI says who draws the chrome: the platform (Windows, macOS, X11
        // with a window manager) or the application (Wayland and X11 default
        // to client-side). The compositor is under no obligation to decorate a
        // client-side window, and WSLg's does not, so the window would arrive
        // as a bare picture. Fullscreen hides the application's bar.
        let body = if draws_chrome {
            div()
                .size_full()
                .flex()
                .flex_col()
                .child(self.title_bar())
                .child(div().flex_1().child(screen))
                .into_any_element()
        } else {
            screen.into_any_element()
        };

        let focus = self.focus.clone();
        let mut root = div()
            .relative()
            .size_full()
            .track_focus(&focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.handle_key(&event.keystroke, window, cx);
            }))
            .child(body);

        if self.help {
            root = root.child(self.help_overlay());
        }
        root.into_any_element()
    }
}

impl Player {
    /// The bottom overlay: state mark, position and duration, audio state, and a
    /// progress bar. The bar's track and fill are integers; the only cast is at
    /// `px(...)`, so no float operator enters this crate.
    fn osd(&self, window: &Window) -> impl IntoElement {
        let position = self.core.position(self.wall.elapsed());
        let duration = self.core.info().duration;

        let mark = if self.core.paused() { "||" } else { ">" };
        let mut line = format!("{mark} {}", status::clock(position));
        if let Some(duration) = duration {
            line.push_str(" / ");
            line.push_str(&status::clock(duration));
        }
        if self.core.muted() {
            line.push_str("  muted");
        } else if self.core.volume() < 100 {
            line.push_str(&format!("  vol:{}%", self.core.volume()));
        }

        let viewport = u32::from(window.viewport_size().width);
        let track = u64::from(viewport.saturating_sub(OSD_BAR_INSET).min(OSD_BAR_MAX));
        let permille = status::progress_permille(position, duration).unwrap_or(0);
        let fill = track * u64::from(permille) / 1000;

        div()
            .absolute()
            .left_0()
            .right_0()
            .bottom_0()
            .flex()
            .flex_col()
            .gap_2()
            .px_6()
            .py_3()
            .bg(rgba(0x000000cc))
            .child(
                div()
                    .text_sm()
                    .text_color(gpui::rgb(0xf0f0f0))
                    .child(SharedString::from(line)),
            )
            .child(
                div()
                    .h(px(4.0))
                    .w(px(track as f32))
                    .rounded_full()
                    .bg(rgba(0xffffff33))
                    .child(div().h_full().w(px(fill as f32)).rounded_full().bg(rgba(0xffffffff))),
            )
    }

    /// The device-degrade warning: a small banner centred at the top of the
    /// picture. It is the window's equivalent of the terminal's stderr line and
    /// stays distinct from `error`, which replaces the picture entirely.
    fn notice_banner(&self, notice: &str) -> impl IntoElement {
        div()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .flex()
            .justify_center()
            .pt_2()
            .child(
                div()
                    .px_3()
                    .py_1()
                    .rounded_md()
                    .bg(rgba(0x000000cc))
                    .text_sm()
                    .text_color(gpui::rgb(0xf0f0f0))
                    .child(SharedString::from(notice)),
            )
    }

    /// The full-window help panel `?` toggles: a dark sheet centred over the
    /// picture, listing this window's keys.
    fn help_overlay(&self) -> impl IntoElement {
        div()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(0x000000e6))
            .child(
                div().flex().flex_col().gap_1().children(
                    HELP.iter()
                        .map(|line| div().text_sm().text_color(gpui::rgb(0xe8e8e8)).child(*line)),
                ),
            )
    }

    /// A title bar for the platforms where the application owns the chrome:
    /// the file's name, a close button, and a drag region like a native one.
    fn title_bar(&self) -> impl IntoElement {
        div()
            .flex()
            .items_center()
            .h(px(TITLE_BAR_HEIGHT as f32))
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
    fn the_osd_shows_within_the_timeout() {
        assert!(osd_visible(true, false, false, Duration::from_millis(100)));
    }

    #[test]
    fn the_osd_hides_after_the_timeout() {
        assert!(!osd_visible(true, false, false, Duration::from_millis(3_000)));
    }

    #[test]
    fn a_paused_window_keeps_the_osd() {
        assert!(osd_visible(true, true, false, Duration::from_secs(60)));
    }

    #[test]
    fn a_disabled_osd_stays_hidden() {
        assert!(!osd_visible(false, false, false, Duration::ZERO));
    }

    #[test]
    fn the_help_overlay_hides_the_osd() {
        assert!(!osd_visible(true, true, true, Duration::ZERO));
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
    fn a_wide_picture_is_letterboxed_in_the_content_area() {
        let target = decode_target(Size::new(1280, 689), Size::new(1920, 1080), true);
        assert_eq!(target, Size::new(1225, 689), "16:9 fits the content height");
    }

    #[test]
    fn stretch_uses_the_content_area_as_it_is() {
        assert_eq!(
            decode_target(Size::new(1280, 689), Size::new(1920, 1080), false),
            Size::new(1280, 689)
        );
    }

    #[test]
    fn a_large_content_area_is_capped_to_the_pixel_budget() {
        let target = decode_target(Size::new(2560, 1440), Size::new(2560, 1440), true);
        assert_eq!(target, Size::new(1333, 749), "the cap keeps the 16:9 shape");
        assert!(target.area() <= MAX_PIXELS, "{target:?} is over the budget");
    }

    #[test]
    fn an_empty_content_area_has_no_decode_target() {
        assert_eq!(decode_target(Size::ZERO, Size::new(1920, 1080), true), Size::ZERO);
        assert_eq!(decode_target(Size::ZERO, Size::new(1920, 1080), false), Size::ZERO);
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
