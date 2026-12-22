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
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use frame::{Frame as PixelFrame, Size};
use gpui::{
    App, AsyncApp, Bounds, ClickEvent, Context, CursorStyle, Decorations, ExternalPaths, FocusHandle, ImageSource,
    KeyDownEvent, Keystroke, MouseButton, MouseDownEvent, MouseMoveEvent, ObjectFit, Pixels, Point, Render,
    RenderImage, ResizeEdge, ScrollDelta, ScrollEvent, SharedString, TitlebarOptions, WeakEntity, Window, WindowBounds,
    WindowOptions, div, img, prelude::*, px, rgba, size,
};
use playback::streams;
use playback::{Action, Awake, Core, Departure, LONG_SEEK_STEP, Location, SEEK_STEP, SHORT_SEEK_STEP};
use player::report::Report;
use player::status;
use player::visual::{Mode, Visualizer};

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
/// How close to the picture's edge a press must be to grab a resize handle.
const RESIZE_MARGIN: f32 = 6.0;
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
    "f / double-click   fullscreen",
    "F                  fit / stretch",
    "s                  toggle OSD",
    "i                  stats for nerds",
    "< / > / PgUp/PgDn  previous / next",
    "?                  close help",
];

/// Why a window could not be opened or played.
#[derive(Debug)]
pub enum Error {
    /// The file, its streams or its codec failed.
    Media(media::MediaError),
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Media(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<media::MediaError> for Error {
    fn from(error: media::MediaError) -> Self {
        Self::Media(error)
    }
}

/// How a queue of files plays in the window.
pub struct Options {
    /// Wrap from the last item back to the first.
    pub looping: bool,
    /// Shuffle the queue again at each loop boundary.
    pub shuffle: bool,
    /// Start muted.
    pub muted: bool,
    /// The position the first item opens at.
    pub start: Option<Duration>,
    /// The visualisation an audio-only item starts in. `Mode::Cover` falls
    /// back to the spectrum when the file has no artwork, so it is the default
    /// that shows a cover when there is one.
    pub viz: Mode,
    /// The rate an audio-only item's visualisation is drawn at.
    pub fps: u32,
    /// `true` fits the picture inside the content area (contain), `false`
    /// stretches it to fill (stretch).
    pub fit: bool,
    /// The most pixels the decoder produces for one frame, or `0` for no cap.
    pub max_pixels: u64,
    /// Whether the on-screen display starts shown.
    pub osd: bool,
    /// Show frame counters and print a summary on close.
    pub stats: bool,
    /// HTTP cache budget in bytes; local files ignore it.
    pub cache_bytes: Option<u64>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            looping: false,
            shuffle: false,
            muted: false,
            start: None,
            viz: Mode::Cover,
            fps: 30,
            fit: true,
            max_pixels: 1_000_000,
            osd: true,
            stats: false,
            cache_bytes: None,
        }
    }
}

/// Opens `files` in a window and returns when the window closes. The queue is
/// built by the caller; this only plays it.
pub fn play_queue(files: Vec<Location>, options: Options) -> Result<(), Error> {
    let stats_enabled = options.stats;
    let device = playback::Device::new(|| playback::open_sink().map_err(|error| error.to_string()));
    let opened = Player::load(files, options, device)?;
    let title = opened.title.clone();
    let (width, height) = window_size(opened.picture);
    // The tick loop keeps the summary line current for the caller to print once
    // the window closes; the player holds a clone as its sink.
    let summary: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let sink = summary.clone();
    // A failure after the window opened travels out the same way, so the caller
    // can exit with the terminal's media code instead of silently succeeding.
    let failure: Arc<Mutex<Option<Error>>> = Arc::new(Mutex::new(None));
    let failure_sink = failure.clone();

    gpui_platform::application().run(move |cx: &mut App| {
        // Closing the last window has to end the process: GPUI keeps its event
        // loop alive otherwise, and `play_queue` would never return.
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();

        let player = cx.new(|cx| {
            let mut player = opened.into_player(cx);
            player.stats_sink = Some(sink.clone());
            player.error_sink = Some(failure_sink.clone());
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
                // X11 takes the drawn icon directly; on Wayland the app id
                // names the desktop entry, and the Windows executable carries
                // the same drawing as its embedded icon resource.
                icon: window_icon(),
                app_id: Some("tmplay".to_owned()),
                // A player's cadence is the stream's, whether or not it has
                // focus; do not fall to GPUI's default 30 fps while inactive.
                inactive_frame_interval: None,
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

    // The summary is updated by the tick loop only when `--stats` is on.
    if stats_enabled
        && let Ok(slot) = summary.lock()
        && let Some(line) = slot.as_deref()
    {
        eprintln!("{line}");
    }
    // The tick loop records the first post-open failure; report it so `main`
    // exits with the same code the terminal would have used.
    if let Ok(mut slot) = failure.lock()
        && let Some(error) = slot.take()
    {
        return Err(error);
    }
    Ok(())
}

/// The drawn window icon as GPUI's image buffer; `None` only if the pixel
/// count disagrees with the size, which the icon crate makes impossible.
fn window_icon() -> Option<Arc<image::RgbaImage>> {
    let side = u32::try_from(tmplay_icon::SIZE).ok()?;
    image::RgbaImage::from_raw(side, side, tmplay_icon::rgba(tmplay_icon::SIZE)).map(Arc::new)
}

/// Expands dropped paths into the queue the window plays: a directory walks
/// like the command line does, playlists expand, and files stand alone.
fn expand_dropped(paths: &[PathBuf], shuffle: bool, cache_bytes: Option<u64>) -> (Vec<Location>, Vec<String>) {
    let mut files = Vec::new();
    let mut warnings = Vec::new();
    for path in paths {
        match playback::queue::queue(
            path,
            playback::queue::Options {
                depth: None,
                shuffle: false,
                cache_bytes,
            },
        ) {
            Ok(queue) => {
                files.extend(queue.files);
                warnings.extend(queue.warnings);
            }
            Err(error) => warnings.push(error.to_string()),
        }
    }
    if shuffle {
        playback::shuffle(&mut files);
    }
    (files, warnings)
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
fn decode_target(content: Size, picture: Size, fit: bool, max_pixels: u64) -> Size {
    let size = if fit {
        let rect = frame::fit(picture, content, frame::Fit::Contain);
        Size::new(rect.width, rect.height)
    } else {
        content
    };
    frame::cap_pixels(size, max_pixels)
}

/// Whether the picture keeps its aspect. An audio-only item has none to keep:
/// the visualisation fills the content area, so a video's 16:9 window is not
/// letterboxed around a square spectrum.
fn keeps_aspect(fit: bool, audio_only: bool) -> bool {
    fit && !audio_only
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

/// Which resize edge or corner `point` (relative to the picture area) is
/// within `margin` of. Corners win over edges; the middle is `None`.
fn edge_at(point: Point<Pixels>, area: gpui::Size<Pixels>, margin: Pixels) -> Option<ResizeEdge> {
    let left = point.x < margin;
    let right = point.x >= area.width - margin;
    let top = point.y < margin;
    let bottom = point.y >= area.height - margin;
    match (left, right, top, bottom) {
        (true, _, true, _) => Some(ResizeEdge::TopLeft),
        (_, true, true, _) => Some(ResizeEdge::TopRight),
        (true, _, _, true) => Some(ResizeEdge::BottomLeft),
        (_, true, _, true) => Some(ResizeEdge::BottomRight),
        (_, _, true, _) => Some(ResizeEdge::Top),
        (_, _, _, true) => Some(ResizeEdge::Bottom),
        (true, _, _, _) => Some(ResizeEdge::Left),
        (_, true, _, _) => Some(ResizeEdge::Right),
        _ => None,
    }
}

/// The cursor a resize edge shows: the axis, or both axes at a corner.
fn cursor_for(edge: ResizeEdge) -> CursorStyle {
    match edge {
        ResizeEdge::Top | ResizeEdge::Bottom => CursorStyle::ResizeUpDown,
        ResizeEdge::Left | ResizeEdge::Right => CursorStyle::ResizeLeftRight,
        ResizeEdge::TopLeft | ResizeEdge::BottomRight => CursorStyle::ResizeUpLeftDownRight,
        ResizeEdge::TopRight | ResizeEdge::BottomLeft => CursorStyle::ResizeUpRightDownLeft,
    }
}

/// The window's name: the file's name, or the whole path when it has none.
fn title_for(location: &Location) -> SharedString {
    location
        .local_path()
        .and_then(|path| path.file_name())
        .map_or_else(|| location.display(), |name| name.to_string_lossy().into_owned())
        .into()
}

/// The window's `--stats` line: frames shown, frames the decoder dropped
/// (stale after a resize) and the decode target.
fn stats_line(frames: u64, drops: u64, target: Size) -> String {
    format!(
        "stats: frames={frames} drops={drops} target={}x{}",
        target.width, target.height
    )
}

/// A decoded frame as GPUI draws it: BGRA, four bytes a pixel.
///
/// The window's decoder produces BGRA already (ADR 0013), so the owned buffer
/// becomes the render image without a copy. The audio visualisation still draws
/// RGB24; it is converted here, only for the frames it shows.
fn render_image(image: PixelFrame) -> Option<Arc<RenderImage>> {
    let size = image.size();
    let data = match image.format() {
        frame::PixelFormat::Bgra32 => image.into_data(),
        frame::PixelFormat::Rgb24 => convert_rgb24(&image),
        frame::PixelFormat::Rgba32 => convert_rgba(&image),
    };
    let buffer = image::RgbaImage::from_raw(size.width, size.height, data)?;
    Some(Arc::new(RenderImage::new([image::Frame::new(buffer)])))
}

/// Converts an RGB24 frame to BGRA. The rows are walked in fixed chunks so the
/// channel shuffle and the bounds checks are resolved together.
fn convert_rgb24(image: &PixelFrame) -> Vec<u8> {
    let size = image.size();
    let stride = image.stride();
    let data = image.data();
    let width = size.width as usize;
    let mut out = vec![0u8; usize::try_from(size.area()).unwrap_or(0) * 4];
    for row in 0..size.height as usize {
        let start = row * stride;
        let source = &data[start..start + width * 3];
        let destination = &mut out[row * width * 4..(row + 1) * width * 4];
        for (pixel, target) in source
            .as_chunks::<3>()
            .0
            .iter()
            .zip(destination.as_chunks_mut::<4>().0.iter_mut())
        {
            *target = [pixel[2], pixel[1], pixel[0], 255];
        }
    }
    out
}

/// Converts an RGBA32 frame to BGRA.
fn convert_rgba(image: &PixelFrame) -> Vec<u8> {
    let mut out = image.data().to_vec();
    for pixel in out.as_chunks_mut::<4>().0.iter_mut() {
        pixel.swap(0, 2);
    }
    out
}

/// The actions the window's keys ask for. `key` is the printed character, and
/// `shift` separates the fine seek from the coarse one (and `f` from `F`).
/// Other modifiers do not fall through to an unmodified binding: a platform
/// chord such as macOS's Ctrl+Cmd+F must not toggle fit/stretch through `f`.
fn action_for(keystroke: &Keystroke) -> Option<Action> {
    let modifiers = keystroke.modifiers;
    let shift = modifiers.shift;
    if modifiers.control || modifiers.alt || modifiers.platform || modifiers.function {
        let plain = !modifiers.alt && !modifiers.function;
        return match keystroke.key.as_str() {
            "q" if plain => Some(Action::Quit),
            _ => None,
        };
    }
    match keystroke.key.as_str() {
        "q" | "escape" => Some(Action::Quit),
        "space" | "p" => Some(Action::TogglePause),
        "m" => Some(Action::ToggleMute),
        "v" => Some(Action::NextVisual),
        "s" => Some(Action::ToggleStatus),
        "i" => Some(Action::ToggleStats),
        "?" => Some(Action::Help),
        "f" if shift => Some(Action::ToggleScale),
        "f" => Some(Action::ToggleFullscreen),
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

/// The queue position for the OSD, `2/3  `, or `None` when there is only one
/// item and the position would say nothing.
fn queue_label(index: usize, total: usize) -> Option<String> {
    (total > 1).then(|| format!("{}/{}  ", index + 1, total))
}

/// One item, opened and started, before a window exists: a `FocusHandle` needs
/// an `App`, which only exists inside the event loop, so the entity is built
/// there.
struct OpenedItem {
    core: Core,
    index: usize,
    title: SharedString,
    /// The picture's own size, before the window fits it.
    picture: Size,
    /// The rectangle the decoder is currently producing.
    target: Size,
    /// The content area `target` was fitted into.
    content: Size,
    /// The audio-only visualisation, `None` when the item has video.
    visual: Option<Visualizer>,
    /// The rate an audio-only item draws at.
    fps: u32,
    /// The mode an audio-only item starts in.
    viz: Mode,
}

/// A queue with its first item loaded before the window opens.
struct Opened {
    core: Option<Core>,
    files: Vec<Location>,
    index: usize,
    looping: bool,
    shuffle: bool,
    muted: bool,
    start: Option<Duration>,
    device: playback::Device,
    content: Size,
    title: SharedString,
    picture: Size,
    target: Size,
    visual: Option<Visualizer>,
    fps: u32,
    viz: Mode,
    /// `true` fits the picture (contain), `false` stretches it (fill).
    fit: bool,
    /// The most pixels the decoder produces, or `0` for no cap.
    max_pixels: u64,
    /// Whether the OSD starts shown.
    osd: bool,
    /// Whether the `--stats` overlay shows and a summary prints on close.
    stats: bool,
    /// HTTP cache budget shared by every item in this queue.
    cache_bytes: Option<u64>,
}

impl Opened {
    fn into_player(self, cx: &mut Context<Player>) -> Player {
        let title = self.title;
        Player {
            core: self.core,
            files: self.files,
            index: self.index,
            looping: self.looping,
            shuffle: self.shuffle,
            muted: self.muted,
            start: self.start,
            device: self.device,
            content: self.content,
            title: title.clone(),
            shown_title: title,
            picture: self.picture,
            target: self.target,
            visual: self.visual,
            fps: self.fps,
            viz: self.viz,
            visual_tick: 0,
            next_visual: Duration::ZERO,
            focus: cx.focus_handle(),
            fit: self.fit,
            max_pixels: self.max_pixels,
            frame: None,
            wall: Instant::now(),
            error: None,
            notice: None,
            osd: self.osd,
            awake: Awake::new(),
            stats: self.stats,
            cache_bytes: self.cache_bytes,
            frames: 0,
            stats_sink: None,
            error_sink: None,
            help: false,
            resume_after_help: false,
            nerds: self.stats,
            buffering_shown: false,
            last_input: Instant::now(),
            hover_edge: None,
            osd_shown: false,
            osd_tenths: 0,
        }
    }
}

/// How an item opens: the decode rectangle, the inherited fit and mute state,
/// the `--start` position, and the visualisation settings.
struct StartPlan {
    content: Option<Size>,
    fit: bool,
    max_pixels: u64,
    muted: bool,
    start: Option<Duration>,
    viz: Mode,
    fps: u32,
    cache_bytes: Option<u64>,
}

/// Starts one item: opens the file, fits the decoder to the content area, takes
/// the shared device, and applies `--start` once. A file with no video stream
/// opens as an audio-only visualisation rather than being skipped.
fn open_item(
    files: &[Location],
    index: usize,
    plan: StartPlan,
    device: &mut playback::Device,
    wall: Duration,
) -> Result<OpenedItem, Error> {
    let mut core = match plan.cache_bytes {
        Some(cache_bytes) => Core::open_with_cache_bytes(files[index].clone(), cache_bytes)?,
        None => Core::open(files[index].clone())?,
    };
    let picture = core
        .info()
        .video
        .as_ref()
        .map_or(Size::new(720, 720), |video| Size::new(video.width, video.height));
    // The cover is taken at open, before the decoder moves: only an audio-only
    // item draws it. A file with video keeps `None`.
    let visual = if core.info().video.is_none() {
        Some(Visualizer::with_cover(plan.viz, core.take_cover()))
    } else {
        None
    };
    let content = plan.content.unwrap_or_else(|| {
        let (width, height) = window_size(picture);
        Size::new(width, height)
    });
    // An audio-only item has no aspect to preserve: the visualisation fills the
    // content area, as the terminal stretches it. Otherwise a video's 16:9
    // window would letterbox the square `picture` around the spectrum.
    let fit = keeps_aspect(plan.fit, visual.is_some());
    let target = decode_target(content, picture, fit, plan.max_pixels);
    let needs = core.info().audio.is_some();
    let mut warnings = Vec::new();
    let sink = device.take(needs, plan.muted, &mut warnings);
    for warning in warnings {
        eprintln!("tmplay: {warning}");
    }
    core.start(target, sink, plan.muted)?;
    if let Some(position) = plan.start {
        core.seek(position, wall);
    }
    Ok(OpenedItem {
        core,
        index,
        title: title_for(&files[index]),
        picture,
        target,
        content,
        visual,
        fps: plan.fps,
        viz: plan.viz,
    })
}

struct Player {
    core: Option<Core>,
    files: Vec<Location>,
    index: usize,
    looping: bool,
    shuffle: bool,
    muted: bool,
    /// The `--start` position, consumed by the first item that opens.
    start: Option<Duration>,
    device: playback::Device,
    /// The device-pixel content area last seen, which a new item decodes for.
    content: Size,
    /// What the window is called: the item's name.
    title: SharedString,
    /// The title last written to the native caption, so an unchanged one is not
    /// written again.
    shown_title: SharedString,
    /// The picture's own size, which [`decode_target`] fits into the content
    /// area.
    picture: Size,
    /// The rectangle the decoder is currently producing. A resize that changes
    /// it only retargets the decoder; it never restarts it.
    target: Size,
    /// The audio-only visualisation; `None` for a file with video.
    visual: Option<Visualizer>,
    /// The rate the visualisation draws at.
    fps: u32,
    /// The mode a newly opened audio-only item starts in.
    viz: Mode,
    /// The frame index the visualisation draws; it drives the scan line.
    visual_tick: u64,
    /// The wall time the next visualisation frame is due.
    next_visual: Duration,
    /// Receives the keys while the picture has focus.
    focus: FocusHandle,
    /// `true` draws the whole picture (contain), `false` stretches it (fill).
    fit: bool,
    /// The most pixels the decoder produces, or `0` for no cap.
    max_pixels: u64,
    frame: Option<Arc<RenderImage>>,
    /// The wall origin every [`Core`] call is measured from. It is reset when a
    /// new item opens, so its first frame anchors near zero.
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
    /// Whether the stats-for-nerds overlay is open.
    nerds: bool,
    /// The OSD's last buffering state, so entering a hold repaints it.
    buffering_shown: bool,
    /// When the last mouse or key input arrived; the OSD's idle clock.
    last_input: Instant,
    /// The resize edge the pointer is over, or `None`; it drives the cursor.
    hover_edge: Option<ResizeEdge>,
    /// The OSD visibility at the last tick, so an unchanged one does not notify.
    osd_shown: bool,
    /// The tenth of a second the OSD last showed, for the same reason.
    osd_tenths: u128,
    /// Whether the `--stats` overlay shows and a summary prints on close.
    stats: bool,
    /// HTTP cache budget shared by every item in this queue.
    cache_bytes: Option<u64>,
    /// Keeps the display awake while the current item is playing.
    awake: Awake,
    /// Frames shown since the current item was installed.
    frames: u64,
    /// Where the `--stats` summary is written for the caller to print on close.
    stats_sink: Option<Arc<Mutex<Option<String>>>>,
    /// Where a post-open failure is recorded for the caller's exit code.
    error_sink: Option<Arc<Mutex<Option<Error>>>>,
}

impl Player {
    /// Opens the first playable item of a queue before a window exists, so a
    /// missing file or codec is reported to the caller rather than in the tick
    /// loop.
    fn load(files: Vec<Location>, options: Options, mut device: playback::Device) -> Result<Opened, Error> {
        if files.is_empty() {
            // A double-clicked app opens a window with a drop target rather
            // than failing before it is shown.
            let picture = Size::new(960, 540);
            return Ok(Opened {
                core: None,
                files: Vec::new(),
                index: 0,
                looping: options.looping,
                shuffle: options.shuffle,
                muted: options.muted,
                start: options.start,
                device,
                content: picture,
                title: SharedString::from("tmplay"),
                picture,
                target: picture,
                visual: None,
                fps: options.fps,
                viz: options.viz,
                fit: options.fit,
                max_pixels: options.max_pixels,
                osd: options.osd,
                stats: options.stats,
                cache_bytes: options.cache_bytes,
            });
        }
        let item = open_item(
            &files,
            0,
            StartPlan {
                content: None,
                fit: options.fit,
                max_pixels: options.max_pixels,
                muted: options.muted,
                start: options.start,
                viz: options.viz,
                fps: options.fps,
                cache_bytes: options.cache_bytes,
            },
            &mut device,
            Duration::ZERO,
        )?;
        Ok(Opened {
            core: Some(item.core),
            files,
            index: item.index,
            looping: options.looping,
            shuffle: options.shuffle,
            muted: options.muted,
            // The first open consumed `--start`; later items start at zero.
            start: None,
            device,
            content: item.content,
            title: item.title,
            picture: item.picture,
            target: item.target,
            visual: item.visual,
            fps: item.fps,
            viz: item.viz,
            fit: options.fit,
            max_pixels: options.max_pixels,
            osd: options.osd,
            stats: options.stats,
            cache_bytes: options.cache_bytes,
        })
    }

    /// Places a freshly started item in the window and resets the per-item
    /// surface state: the picture, the OSD caches and the wall origin.
    fn install(&mut self, item: OpenedItem) {
        self.core = Some(item.core);
        self.index = item.index;
        self.title = item.title;
        self.picture = item.picture;
        self.target = item.target;
        self.visual = item.visual;
        self.fps = item.fps;
        self.viz = item.viz;
        // The first visualisation frame draws at once.
        self.visual_tick = 0;
        self.next_visual = Duration::ZERO;
        self.frame = None;
        self.frames = 0;
        self.wall = Instant::now();
        // The OSD shows the new item without waiting for a pointer move.
        self.last_input = Instant::now();
        self.osd_shown = false;
        self.osd_tenths = 0;
        self.buffering_shown = false;
    }

    /// Leaves the current item for `departure`. The device is returned before
    /// the range check, so a queue that ends still hands its sink back. Returns
    /// `true` when a new item started.
    fn advance(&mut self, departure: Departure, cx: &mut Context<Self>) -> Result<bool, media::MediaError> {
        if let Some(core) = self.core.take() {
            self.device.restore(core.into_sink());
        }
        if self.shuffle && playback::starts_new_cycle(departure, self.index, self.files.len(), self.looping) {
            playback::shuffle(&mut self.files);
        }
        let Some(next) = playback::advance(departure, self.index, self.files.len(), self.looping) else {
            return Ok(false);
        };
        let plan = StartPlan {
            content: Some(self.content),
            fit: self.fit,
            max_pixels: self.max_pixels,
            muted: self.muted,
            start: self.start.take(),
            viz: self.viz,
            fps: self.fps,
            cache_bytes: self.cache_bytes,
        };
        match open_item(&self.files, next, plan, &mut self.device, Duration::ZERO) {
            Ok(item) => {
                self.install(item);
                cx.notify();
                Ok(true)
            }
            Err(Error::Media(error)) => Err(error),
        }
    }

    /// One tick at the window's wall clock. Returns `false` once the decoder
    /// has failed and the loop should stop.
    fn tick(&mut self, cx: &mut Context<Self>) -> bool {
        let wall = self.wall.elapsed();
        let mut changed = false;
        let mut ended = false;

        let playing = self
            .core
            .as_ref()
            .is_some_and(|core| !core.paused() && !core.buffering());
        self.awake.set_playing(playing);
        if let Some(warning) = self.awake.take_warning() {
            self.notice = Some(warning);
            cx.notify();
        }

        if let Some(core) = self.core.as_mut() {
            match core.tick(wall) {
                Ok(Some(frame)) => {
                    if let Some(image) = render_image(frame.image) {
                        self.frame = Some(image);
                        self.frames = self.frames.saturating_add(1);
                    }
                    changed = true;
                }
                Ok(None) => {}
                Err(error) => {
                    self.fail(error);
                    cx.notify();
                    return false;
                }
            }

            // An audio-only item draws the visualisation at `--fps`; `core.tick`
            // above only fed the analyser and advanced the audio clock, so the
            // picture comes from here. A video item leaves `visual` `None`.
            if !core.paused()
                && !core.buffering()
                && wall >= self.next_visual
                && let Some(visual) = self.visual.as_mut()
            {
                let interval = Duration::from_nanos(1_000_000_000 / u64::from(self.fps.max(1)));
                let (bands, wave) = core.analysis();
                match visual.render(self.target, bands, &wave, self.visual_tick) {
                    Ok(frame) => {
                        if let Some(image) = render_image(frame) {
                            self.frame = Some(image);
                            self.frames = self.frames.saturating_add(1);
                        }
                        self.visual_tick = self.visual_tick.wrapping_add(1);
                        // Coalesce missed deadlines rather than drawing
                        // faster than `--fps` to catch up.
                        self.next_visual = self
                            .next_visual
                            .checked_add(interval)
                            .unwrap_or_else(|| wall + interval);
                        if self.next_visual < wall {
                            self.next_visual = wall;
                        }
                        changed = true;
                    }
                    Err(error) => {
                        self.error = Some(error.to_string());
                        cx.notify();
                        return false;
                    }
                }
            }

            // A device that failed after start degrades once to wall time; the
            // core hands the warning back here exactly once.
            if let Some(warning) = core.take_warning() {
                self.notice = Some(warning);
                cx.notify();
            }

            // The OSD shows a tenth of a second and its own visibility. Repaint
            // only when one of those changes, so the 4 ms tick is not a redraw
            // per frame.
            let position = core.position(wall);
            let visible = osd_visible(
                self.osd,
                core.paused() || core.buffering(),
                self.help,
                self.last_input.elapsed(),
            );
            let tenths = position.as_millis() / 100;
            let visibility_changed = self.osd_shown != visible;
            let tenth_changed = visible && self.osd_tenths != tenths;
            let buffering_changed = self.buffering_shown != core.buffering();
            self.osd_shown = visible;
            self.osd_tenths = tenths;
            self.buffering_shown = core.buffering();
            if changed || visibility_changed || tenth_changed || buffering_changed {
                cx.notify();
            }

            ended = core.ended(wall);
        }

        // Keep the close summary current. Guarded by `stats`, so an ordinary
        // window never takes the lock on the 4 ms tick.
        if self.stats
            && let Some(core) = self.core.as_ref()
            && let Some(sink) = self.stats_sink.as_ref()
            && let Ok(mut slot) = sink.lock()
        {
            *slot = Some(stats_line(self.frames, core.drops(), self.target));
        }

        if ended {
            // The end of an item is the queue's decision, never the core's.
            if let Err(error) = self.advance(Departure::End, cx) {
                self.fail(error);
                cx.notify();
                return false;
            }
        }
        true
    }

    /// Routes a key: `Esc` closes the help first, then the stats overlay, then
    /// leaves fullscreen, then closes the window; every other key goes through
    /// the action map.
    fn handle_key(&mut self, keystroke: &Keystroke, window: &mut Window, cx: &mut Context<Self>) {
        if keystroke.key == "escape" {
            if self.help {
                self.set_help(false, cx);
            } else if self.nerds {
                self.nerds = false;
                cx.notify();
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
            cx.stop_propagation();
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
            Action::ToggleStats => self.nerds = !self.nerds,
            // Cycle the audio-only visualisation; a video item has none.
            Action::NextVisual => {
                if let Some(visual) = self.visual.as_mut() {
                    visual.next_mode();
                }
            }
            Action::Next => self.navigate(Departure::Next, cx),
            Action::Previous => self.navigate(Departure::Previous, cx),
            Action::ToggleFullscreen => window.toggle_fullscreen(),
            Action::ToggleScale => self.fit = !self.fit,
            Action::ToggleStatus => self.osd = !self.osd,
            other => {
                // Pause, mute, volume and the seeks are the core's.
                if let Some(core) = self.core.as_mut() {
                    let _unhandled = core.apply(other, self.wall.elapsed());
                }
            }
        }
        cx.notify();
    }

    /// Replaces the queue with paths dropped on the window, including a
    /// directory or playlist, and starts the first playable item.
    fn open_dropped(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        if paths.is_empty() {
            return;
        }
        let (files, warnings) = expand_dropped(paths, self.shuffle, self.cache_bytes);
        for warning in warnings {
            eprintln!("tmplay: {warning}");
        }
        if files.is_empty() {
            let message = "no playable media in the dropped item".to_owned();
            if self.core.is_some() {
                self.notice = Some(message);
            } else {
                self.error = Some(message);
            }
            cx.notify();
            return;
        }
        if let Some(core) = self.core.take() {
            self.device.restore(core.into_sink());
        }
        let plan = StartPlan {
            content: Some(self.content),
            fit: self.fit,
            max_pixels: self.max_pixels,
            muted: self.muted,
            start: self.start.take(),
            viz: self.viz,
            fps: self.fps,
            cache_bytes: self.cache_bytes,
        };
        match open_item(&files, 0, plan, &mut self.device, Duration::ZERO) {
            Ok(item) => {
                self.files = files;
                self.error = None;
                self.notice = None;
                self.install(item);
                if let Some(sink) = self.error_sink.as_ref()
                    && let Ok(mut slot) = sink.lock()
                {
                    *slot = None;
                }
                cx.notify();
            }
            Err(Error::Media(error)) => {
                self.files.clear();
                self.index = 0;
                self.fail(error);
                cx.notify();
            }
        }
    }

    /// Moves to another item for an explicit key; a media error is shown in
    /// place of the picture and stops the window.
    fn navigate(&mut self, departure: Departure, cx: &mut Context<Self>) {
        if let Err(error) = self.advance(departure, cx) {
            self.fail(error);
            cx.notify();
        }
    }

    /// Records a failure: the picture shows it, and the caller exits with the
    /// media code when the window closes.
    fn fail(&mut self, error: media::MediaError) {
        self.error = Some(error.to_string());
        if let Some(sink) = self.error_sink.as_ref()
            && let Ok(mut slot) = sink.lock()
            && slot.is_none()
        {
            *slot = Some(Error::Media(error));
        }
    }

    /// Opens or closes the help overlay. Opening pauses a playing file and
    /// remembers it; closing resumes only a file the overlay paused.
    fn set_help(&mut self, open: bool, cx: &mut Context<Self>) {
        if open == self.help {
            return;
        }
        let paused = self.core.as_ref().is_some_and(Core::paused);
        if open {
            self.resume_after_help = !paused;
            if !paused && let Some(core) = self.core.as_mut() {
                let _unhandled = core.apply(Action::TogglePause, self.wall.elapsed());
            }
        } else if self.resume_after_help
            && self.core.as_ref().is_some_and(Core::paused)
            && let Some(core) = self.core.as_mut()
        {
            let _unhandled = core.apply(Action::TogglePause, self.wall.elapsed());
        }
        self.help = open;
        self.last_input = Instant::now();
        cx.notify();
    }
}

impl Render for Player {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The native caption follows the item; write it only when it changes.
        if self.title != self.shown_title {
            window.set_window_title(self.title.as_ref());
            self.shown_title = self.title.clone();
        }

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
        self.content = content;
        // Audio-only fills the content area (see `open_item`); video keeps the
        // fit/stretch choice.
        let fit = keeps_aspect(self.fit, self.visual.is_some());
        let target = decode_target(content, self.picture, fit, self.max_pixels);
        if target != self.target {
            self.target = target;
            if let Some(core) = self.core.as_mut() {
                core.set_target(target);
            }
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
            None if self.core.is_none() => div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_3()
                .bg(gpui::rgb(0x101822))
                .child(
                    div()
                        .text_2xl()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(gpui::rgb(0x22d3ee))
                        .child("tmplay"),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(gpui::rgb(0xe8e8e8))
                        .child("Drop a video or audio file here"),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(gpui::rgb(0x9ca3af))
                        .child("or run: tmplay <file>"),
                )
                .into_any_element(),
            None => match &self.frame {
                Some(image) => img(ImageSource::Render(image.clone()))
                    .size_full()
                    .object_fit(if fit { ObjectFit::Contain } else { ObjectFit::Fill })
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

        // The picture's rectangle in window coordinates, so a press near an edge
        // can grab a resize handle. On a client-decorated window the picture
        // sits below the drawn title bar; otherwise it fills the window.
        let viewport_size = window.viewport_size();
        let screen_height = px(content_height as f32);
        let screen_origin = Point::new(px(0.0), px(if draws_chrome { TITLE_BAR_HEIGHT as f32 } else { 0.0 }));
        let screen_area = gpui::Size::new(viewport_size.width, screen_height);

        let mut screen = div()
            .relative()
            .w_full()
            .h(screen_height)
            .bg(gpui::black())
            .child(picture)
            .id("picture")
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |_this, event: &MouseDownEvent, window, _cx| {
                    if app_draws_chrome(window)
                        && let Some(edge) = edge_at(event.position - screen_origin, screen_area, px(RESIZE_MARGIN))
                    {
                        window.start_window_resize(edge);
                    }
                }),
            )
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                // A press on a resize handle is a resize, not a pause or a
                // fullscreen toggle.
                if app_draws_chrome(window)
                    && edge_at(event.position() - screen_origin, screen_area, px(RESIZE_MARGIN)).is_some()
                {
                    return;
                }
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
            .on_mouse_move(cx.listener(move |this, event: &MouseMoveEvent, window, cx| {
                this.hover_edge = app_draws_chrome(window)
                    .then(|| edge_at(event.position - screen_origin, screen_area, px(RESIZE_MARGIN)))
                    .flatten();
                this.last_input = Instant::now();
                cx.notify();
            }));

        if let Some(core) = self.core.as_ref()
            && osd_visible(
                self.osd,
                core.paused() || core.buffering(),
                self.help,
                self.last_input.elapsed(),
            )
        {
            screen = screen.child(self.osd(core, window));
        }

        // The banner sits over the picture, unlike `error`, which replaces it.
        if let Some(notice) = &self.notice {
            screen = screen.child(self.notice_banner(notice));
        }

        // The stats-for-nerds panel sits at the top-left, over the picture,
        // where it cannot be clipped: `screen` has an explicit content height.
        if self.nerds
            && let Some(core) = self.core.as_ref()
        {
            screen = screen.child(self.nerds_overlay(core));
        }

        // Show a resize cursor while the pointer is over a handle. `hover_edge`
        // is only set when the application draws the chrome, so a native frame
        // keeps its own cursors.
        if let Some(edge) = self.hover_edge {
            screen = screen.cursor(cursor_for(edge));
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
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _window, cx| {
                this.open_dropped(paths.paths(), cx);
            }))
            .child(body);

        if self.help {
            root = root.child(self.help_overlay());
        }
        root.into_any_element()
    }
}

impl Player {
    /// The bottom overlay: the queue position, state mark, position and
    /// duration, audio state, and a progress bar. The bar's track and fill are
    /// integers; the only cast is at `px(...)`, so no float operator enters this
    /// crate.
    fn osd(&self, core: &Core, window: &Window) -> impl IntoElement {
        let position = core.position(self.wall.elapsed());
        let duration = core.info().duration;

        let mark = if core.buffering() {
            "buffering"
        } else if core.paused() {
            "||"
        } else {
            ">"
        };
        let mut line = queue_label(self.index, self.files.len()).unwrap_or_default();
        line.push_str(mark);
        line.push(' ');
        line.push_str(&status::clock(position));
        if let Some(duration) = duration {
            line.push_str(" / ");
            line.push_str(&status::clock(duration));
        }
        if core.muted() {
            line.push_str("  muted");
        } else if core.volume() < 100 {
            line.push_str(&format!("  vol:{}%", core.volume()));
        }
        if let Some(visual) = &self.visual {
            line.push_str(&format!("  viz:{}", visual.mode().name()));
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

    /// Everything the stats-for-nerds overlay shows for the current item.
    fn nerds_report(&self, core: &Core) -> Report {
        let info = core.info();
        Report {
            title: self.title.to_string(),
            queue: (self.files.len() > 1).then(|| (self.index + 1, self.files.len())),
            elapsed: core.position(self.wall.elapsed()),
            duration: info.duration,
            paused: core.paused(),
            buffering: core.buffering(),
            transport: core.transport_stats().map(playback::transport_report),
            muted: core.muted(),
            volume: core.volume(),
            video: info.video.as_ref().map(streams::video),
            audio: info.audio.as_ref().map(streams::audio),
            visual: self.visual.as_ref().map(|visual| visual.mode().name()),
            buffered: info.audio.as_ref().map(|_| core.buffered()),
            target: self.target,
            frames: self.frames,
            drops: core.drops(),
            backend: media::version(),
            extra: vec![(
                "output",
                format!(
                    "window  {}  tick={} ms",
                    if keeps_aspect(self.fit, self.visual.is_some()) {
                        "fit"
                    } else {
                        "stretch"
                    },
                    TICK.as_millis()
                ),
            )],
        }
    }

    /// The top-left stats-for-nerds panel `i` toggles and `--stats` opens.
    fn nerds_overlay(&self, core: &Core) -> impl IntoElement {
        let report = self.nerds_report(core);
        let heading = report.heading();
        let fields = report.fields();
        div()
            .absolute()
            .top_0()
            .left_0()
            .flex()
            .flex_col()
            .gap_1()
            .px_3()
            .py_2()
            .bg(rgba(0x000000cc))
            .child(
                div()
                    .text_sm()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(gpui::rgb(0xf0f0f0))
                    .child(SharedString::from(heading)),
            )
            .children(fields.into_iter().map(|(key, value)| {
                div()
                    .flex()
                    .gap_2()
                    .child(
                        div()
                            .w(px(64.0))
                            .text_sm()
                            .text_color(gpui::rgb(0x9ca3af))
                            .child(SharedString::from(key)),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(gpui::rgb(0xf0f0f0))
                            .child(SharedString::from(value)),
                    )
            }))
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
                    .on_mouse_down(MouseButton::Left, |event, window, _| {
                        if event.click_count >= 2 {
                            window.zoom_window();
                        } else {
                            window.start_window_move();
                        }
                    }),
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
    use std::path::Path;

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
    fn the_window_icon_is_drawn_at_the_icon_size() {
        let Some(icon) = window_icon() else {
            panic!("the drawn icon is not a valid image");
        };
        assert_eq!(icon.dimensions(), (tmplay_icon::SIZE as u32, tmplay_icon::SIZE as u32,));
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
            ("f", Action::ToggleFullscreen),
            ("F", Action::ToggleScale),
            ("s", Action::ToggleStatus),
            ("i", Action::ToggleStats),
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
    fn a_modified_shortcut_does_not_fall_through() {
        for source in [
            "ctrl-f",
            "cmd-f",
            "alt-f",
            "cmd-ctrl-f",
            "ctrl-space",
            "ctrl-v",
            "ctrl-s",
        ] {
            assert_eq!(action(source), None, "{source}");
        }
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
        let target = decode_target(Size::new(1280, 689), Size::new(1920, 1080), true, 1_000_000);
        assert_eq!(target, Size::new(1225, 689), "16:9 fits the content height");
    }

    #[test]
    fn stretch_uses_the_content_area_as_it_is() {
        assert_eq!(
            decode_target(Size::new(1280, 689), Size::new(1920, 1080), false, 1_000_000),
            Size::new(1280, 689)
        );
    }

    #[test]
    fn a_large_content_area_is_capped_to_the_pixel_budget() {
        let target = decode_target(Size::new(2560, 1440), Size::new(2560, 1440), true, 1_000_000);
        assert_eq!(target, Size::new(1333, 749), "the cap keeps the 16:9 shape");
        assert!(target.area() <= 1_000_000, "{target:?} is over the budget");
    }

    #[test]
    fn a_smaller_pixel_budget_caps_a_large_content_area() {
        let target = decode_target(Size::new(2560, 1440), Size::new(2560, 1440), true, 250_000);
        assert!(target.area() <= 250_000, "{target:?} is over the budget");
        assert_eq!(target, Size::new(666, 374), "the cap keeps the 16:9 shape");
    }

    #[test]
    fn a_zero_pixel_budget_removes_the_cap() {
        let capped = decode_target(Size::new(2560, 1440), Size::new(2560, 1440), true, 1_000_000);
        let uncapped = decode_target(Size::new(2560, 1440), Size::new(2560, 1440), true, 0);
        assert_eq!(uncapped, Size::new(2560, 1440), "zero means no cap");
        assert_ne!(uncapped, capped);
    }

    #[test]
    fn an_empty_content_area_has_no_decode_target() {
        assert_eq!(
            decode_target(Size::ZERO, Size::new(1920, 1080), true, 1_000_000),
            Size::ZERO
        );
        assert_eq!(
            decode_target(Size::ZERO, Size::new(1920, 1080), false, 1_000_000),
            Size::ZERO
        );
    }

    #[test]
    fn an_audio_only_visualisation_fills_the_content_area() {
        // The window can stay 16:9 after a video; the spectrum must fill it
        // rather than letterbox a square, so audio-only ignores fit.
        assert!(!keeps_aspect(true, true), "audio-only stretches even with fit on");
        assert!(keeps_aspect(true, false), "video keeps its aspect when fitting");
        assert!(!keeps_aspect(false, false), "stretch stays stretch");

        let target = decode_target(
            Size::new(1280, 689),
            Size::new(720, 720),
            keeps_aspect(true, true),
            1_000_000,
        );
        assert_eq!(target, Size::new(1280, 689), "the square fills the 16:9 content");
    }

    #[test]
    fn the_window_is_named_for_the_file_it_plays() {
        assert_eq!(
            title_for(&Location::from_path(Path::new("/videos/bad.day.2026.mkv"))).as_ref(),
            "bad.day.2026.mkv"
        );
        assert_eq!(title_for(&Location::from_path(Path::new("av.mp4"))).as_ref(), "av.mp4");
    }

    #[test]
    fn a_path_without_a_name_is_the_whole_title() {
        assert_eq!(title_for(&Location::from_path(Path::new("/"))).as_ref(), "/");
    }

    #[test]
    fn a_dropped_file_becomes_a_queue() {
        let (files, warnings) = expand_dropped(&[PathBuf::from(AV)], false, None);
        assert_eq!(files, vec![Location::from_path(Path::new(AV))]);
        assert!(warnings.is_empty());

        let (empty, warnings) = expand_dropped(&[], true, None);
        assert!(empty.is_empty());
        assert!(warnings.is_empty());
    }

    #[test]
    fn an_empty_queue_opens_an_empty_player() {
        let device = playback::Device::new(|| playback::open_sink().map_err(|error| error.to_string()));
        let opened = match Player::load(Vec::new(), Options::default(), device) {
            Ok(opened) => opened,
            Err(error) => panic!("the empty window failed to load: {error}"),
        };
        assert!(opened.core.is_none());
        assert!(opened.files.is_empty());
        assert_eq!(opened.title.as_ref(), "tmplay");
    }

    #[test]
    fn the_osd_names_the_queue_position() {
        assert_eq!(queue_label(1, 3).as_deref(), Some("2/3  "));
        assert_eq!(queue_label(0, 3).as_deref(), Some("1/3  "));
        assert_eq!(queue_label(0, 1), None, "one item needs no position");
        assert_eq!(queue_label(0, 0), None, "an empty queue has no position");
    }

    /// The edge under a point in a 1000x600 picture, with the real margin.
    fn edge_in_picture(x: f32, y: f32) -> Option<ResizeEdge> {
        edge_at(
            Point::new(px(x), px(y)),
            gpui::Size::new(px(1000.0), px(600.0)),
            px(RESIZE_MARGIN),
        )
    }

    #[test]
    fn the_corners_resize_both_ways() {
        assert_eq!(edge_in_picture(2.0, 2.0), Some(ResizeEdge::TopLeft));
        assert_eq!(edge_in_picture(998.0, 2.0), Some(ResizeEdge::TopRight));
        assert_eq!(edge_in_picture(2.0, 598.0), Some(ResizeEdge::BottomLeft));
        assert_eq!(edge_in_picture(998.0, 598.0), Some(ResizeEdge::BottomRight));
    }

    #[test]
    fn the_edges_resize_one_way() {
        assert_eq!(edge_in_picture(500.0, 2.0), Some(ResizeEdge::Top));
        assert_eq!(edge_in_picture(500.0, 598.0), Some(ResizeEdge::Bottom));
        assert_eq!(edge_in_picture(2.0, 300.0), Some(ResizeEdge::Left));
        assert_eq!(edge_in_picture(998.0, 300.0), Some(ResizeEdge::Right));
    }

    #[test]
    fn the_middle_is_not_an_edge() {
        assert_eq!(edge_in_picture(500.0, 300.0), None);
    }

    #[test]
    fn a_point_on_the_margin_is_not_an_edge() {
        // `left` is `point.x < margin`, so exactly at the margin is outside; a
        // point one pixel inside is a handle.
        assert_eq!(edge_in_picture(RESIZE_MARGIN, 300.0), None);
        assert_eq!(edge_in_picture(5.0, 300.0), Some(ResizeEdge::Left));
    }

    #[test]
    fn each_edge_has_its_cursor() {
        assert_eq!(cursor_for(ResizeEdge::Top), CursorStyle::ResizeUpDown);
        assert_eq!(cursor_for(ResizeEdge::Bottom), CursorStyle::ResizeUpDown);
        assert_eq!(cursor_for(ResizeEdge::Left), CursorStyle::ResizeLeftRight);
        assert_eq!(cursor_for(ResizeEdge::Right), CursorStyle::ResizeLeftRight);
        assert_eq!(cursor_for(ResizeEdge::TopLeft), CursorStyle::ResizeUpLeftDownRight);
        assert_eq!(cursor_for(ResizeEdge::BottomRight), CursorStyle::ResizeUpLeftDownRight);
        assert_eq!(cursor_for(ResizeEdge::TopRight), CursorStyle::ResizeUpRightDownLeft);
        assert_eq!(cursor_for(ResizeEdge::BottomLeft), CursorStyle::ResizeUpRightDownLeft);
    }

    const AV: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../media/fixtures/av/av.mp4");
    const TONE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../media/fixtures/audio/tone.flac");
    const COVER: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../media/fixtures/audio/tone-cover-png.mp3"
    );

    /// A device whose opener fails, so a load test never touches hardware.
    fn no_device() -> playback::Device {
        playback::Device::new(|| Err("no device".to_owned()))
    }

    #[test]
    fn an_audio_only_file_opens_with_a_visualiser() {
        let opened = match Player::load(
            vec![Location::from_path(Path::new(TONE))],
            Options::default(),
            no_device(),
        ) {
            Ok(opened) => opened,
            Err(error) => panic!("an audio-only file opens: {error}"),
        };

        assert!(opened.visual.is_some(), "the visualisation is the picture");
        assert_eq!(
            opened.visual.as_ref().map(Visualizer::mode),
            Some(Mode::Spectrum),
            "a file with no artwork falls back from the cover default"
        );
        assert_eq!(opened.picture, Size::new(720, 720), "there is no aspect to follow");
        assert_eq!(opened.title.as_ref(), "tone.flac");
        assert!(opened.core.is_some(), "the analyser was started");
    }

    #[test]
    fn an_audio_file_with_cover_starts_in_cover() {
        let opened = match Player::load(
            vec![Location::from_path(Path::new(COVER))],
            Options::default(),
            no_device(),
        ) {
            Ok(opened) => opened,
            Err(error) => panic!("a cover-art file opens: {error}"),
        };

        assert_eq!(
            opened.visual.as_ref().map(Visualizer::mode),
            Some(Mode::Cover),
            "the embedded PNG artwork is the starting mode"
        );
        assert_eq!(opened.picture, Size::new(720, 720), "there is no aspect to follow");
    }

    #[test]
    fn a_video_file_opens_without_a_visualiser() {
        let opened = match Player::load(
            vec![Location::from_path(Path::new(AV))],
            Options::default(),
            no_device(),
        ) {
            Ok(opened) => opened,
            Err(error) => panic!("the video file opens: {error}"),
        };

        assert!(opened.visual.is_none(), "the video is the picture");
        assert_eq!(opened.title.as_ref(), "av.mp4");
    }

    #[test]
    fn a_queue_keeps_an_audio_item_first() {
        let files = vec![Location::from_path(Path::new(TONE)), Location::from_path(Path::new(AV))];
        let opened = match Player::load(files, Options::default(), no_device()) {
            Ok(opened) => opened,
            Err(error) => panic!("the first item opens: {error}"),
        };

        assert_eq!(opened.index, 0, "the audio-only first item is not skipped");
        assert!(opened.visual.is_some(), "the first item is the visualisation");
        assert_eq!(opened.title.as_ref(), "tone.flac");
    }

    #[test]
    fn the_stats_line_names_the_counters_and_the_target() {
        assert_eq!(
            stats_line(300, 4, Size::new(1280, 720)),
            "stats: frames=300 drops=4 target=1280x720"
        );
    }

    fn frame_bytes(format: frame::PixelFormat, bytes: Vec<u8>) -> PixelFrame {
        match PixelFrame::new(Size::new(2, 1), format, bytes) {
            Ok(frame) => frame,
            Err(error) => panic!("the test frame is well formed: {error}"),
        }
    }

    fn rendered_bytes(image: &RenderImage) -> Vec<u8> {
        image.as_bytes(0).unwrap_or_default().to_vec()
    }

    #[test]
    fn an_rgb24_frame_is_converted_to_bgra() {
        let frame = frame_bytes(frame::PixelFormat::Rgb24, vec![10, 20, 30, 40, 50, 60]);
        let Some(image) = render_image(frame) else {
            panic!("a render image")
        };
        assert_eq!(rendered_bytes(&image), vec![30, 20, 10, 255, 60, 50, 40, 255]);
    }

    #[test]
    fn a_bgra_frame_reaches_the_render_image_in_its_own_order() {
        let frame = frame_bytes(frame::PixelFormat::Bgra32, vec![30, 20, 10, 40, 60, 50, 40, 70]);
        let Some(image) = render_image(frame) else {
            panic!("a render image")
        };
        assert_eq!(rendered_bytes(&image), vec![30, 20, 10, 40, 60, 50, 40, 70]);
    }

    #[test]
    fn an_rgba_frame_is_swapped_to_bgra() {
        let frame = frame_bytes(frame::PixelFormat::Rgba32, vec![10, 20, 30, 40, 50, 60, 70, 80]);
        let Some(image) = render_image(frame) else {
            panic!("a render image")
        };
        assert_eq!(rendered_bytes(&image), vec![30, 20, 10, 40, 70, 60, 50, 80]);
    }

    /// A synthetic RGB24 frame of `size`, for the visualisation conversion
    /// measurement without decoding anything.
    fn synthetic(size: Size) -> PixelFrame {
        let len = usize::try_from(size.area()).unwrap_or(usize::MAX) * 3;
        let mut data = vec![0u8; len];
        for (index, byte) in data.iter_mut().enumerate() {
            *byte = u8::try_from(index % 251).unwrap_or(0);
        }
        match PixelFrame::new(size, frame::PixelFormat::Rgb24, data) {
            Ok(frame) => frame,
            Err(error) => panic!("the {size:?} frame is well formed: {error}"),
        }
    }

    #[test]
    #[ignore = "a wall-clock measurement; run with --ignored --nocapture"]
    fn measure_the_visualisation_conversion_at_4k() {
        const FRAMES: u32 = 30;
        for size in [Size::new(1280, 720), Size::new(1920, 1080), Size::new(3840, 2160)] {
            let picture = synthetic(size);
            let started = Instant::now();
            let mut best = Duration::MAX;
            for _ in 0..FRAMES {
                let tick = Instant::now();
                let out = convert_rgb24(&picture);
                best = best.min(tick.elapsed());
                drop(out);
            }
            println!(
                "rgb24->bgra {}x{} ({} px): {} us/frame, best {} us",
                size.width,
                size.height,
                size.area(),
                (started.elapsed() / FRAMES).as_micros(),
                best.as_micros(),
            );
        }
    }

    #[test]
    #[ignore = "a wall-clock measurement; run with --ignored --nocapture"]
    fn measure_the_window_delivery_at_4k() {
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../media/fixtures/testsrc/1080p30.mp4");
        for size in [Size::new(1280, 720), Size::new(1920, 1080), Size::new(3840, 2160)] {
            let mut media = match media::Media::open(&fixture) {
                Ok(media) => media,
                Err(error) => panic!("the fixture opens: {error}"),
            };
            if let Err(error) = media.start_format(size, false, frame::PixelFormat::Bgra32) {
                panic!("the decode thread starts: {error}");
            }
            let mut frames = 0u32;
            let mut wrapped = Duration::ZERO;
            let mut current: Option<Arc<RenderImage>> = None;
            let started = Instant::now();
            loop {
                match media.video(Duration::from_millis(100)) {
                    media::Poll::Ready(frame) => {
                        assert_eq!(
                            frame.image.format(),
                            frame::PixelFormat::Bgra32,
                            "the window asks the decoder for BGRA"
                        );
                        let tick = Instant::now();
                        current = render_image(frame.image);
                        wrapped = wrapped.saturating_add(tick.elapsed());
                        frames = frames.saturating_add(1);
                    }
                    media::Poll::Empty => {
                        if media.finished() {
                            break;
                        }
                    }
                    media::Poll::Failed(error) => panic!("decode failed: {error}"),
                }
            }
            let total = started.elapsed();
            let count = frames.max(1);
            println!(
                "deliver {}x{} ({} px): {} frames, {} us/frame total, {} us/frame wrap",
                size.width,
                size.height,
                size.area(),
                frames,
                (total / count).as_micros(),
                (wrapped / count).as_micros(),
            );
            drop(current);
        }
    }
}
