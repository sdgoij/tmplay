//! The `tmplay` binary.
//!
//! `tmplay file.mp4` plays a file: video through the kitty protocol, audio
//! through the default output device. A directory becomes a queue of its
//! playable files, a playlist file expands into its entries, and `<` and `>`
//! move between them. `--demo` renders the test
//! pattern and `--probe` prints the terminal's answers; all three share the
//! same session, capability query and renderer.
//!
//! On Windows the binary is a GUI-subsystem application so a double-click opens
//! the window without a console; launched from a prompt it attaches to the
//! parent console for the terminal path (`console::attach_parent`).

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::fmt;
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use clap::{Parser, ValueEnum};
use frame::{CellMetrics, Size};
use kitty::Compression;
use media::{FrameRate, Hdr, Media, MediaError, Poll, VideoFrame};
use playback::queue::{Options, Queue, queue, shuffle};
use playback::streams;
use playback::{
    Action, Awake, Departure, Feed, Location, Master, SEEK_STEP, Sink, VOLUME_STEP, advance, clamp_position,
    item_label, starts_new_cycle, stepped_volume,
};
use player::demo;
use player::halfblock::{self, HalfBlockRenderer};
use player::layout::{Layout, LayoutOptions, Scale};
use player::pacer::{Decision, decide, frame_time};
use player::renderer::{ImageEncoding, KittyRenderer, Surface};
use player::report::Report;
use player::sixel::{self, SixelRenderer};
use player::stats::Stats;
use player::status::{Status, sanitise};
use player::visual::{self, Visualizer};
use player::writer::{ThreadedSurface, spawn_output};
use terminal::Features;
use terminal::TerminalSize;
use terminal::capabilities::{Capabilities, Protocol};
use terminal::color::Depth;
use terminal::input::{InputEvent, InputParser, InputReader, Key};
use terminal::probe::{MAX_PROBE_TIMEOUT, probe};
use terminal::session::{Options as SessionOptions, RawMode, Session, install_panic_hook, size as terminal_size};

#[cfg(windows)]
mod console;

#[derive(Debug, Parser)]
#[command(
    name = "tmplay",
    version,
    about = "Play media in a terminal with the kitty graphics protocol"
)]
struct Cli {
    /// The media file, playlist, or directory to play.
    #[arg(value_name = "FILE", conflicts_with_all = ["demo", "probe"])]
    file: Option<PathBuf>,

    /// Render the animated test pattern.
    #[arg(long, conflicts_with = "probe")]
    demo: bool,

    /// Print terminal capabilities and exit.
    #[arg(long)]
    probe: bool,

    /// Maximum presentation rate.
    #[arg(
        long,
        default_value_t = 30,
        value_parser = clap::value_parser!(u32).range(1..=240)
    )]
    fps: u32,

    /// Override the cell size, for example 10x20.
    ///
    /// Terminal only.
    #[arg(long, value_parser = parse_cell_size, conflicts_with = "gui")]
    cell_size: Option<CellMetrics>,

    /// Start at this position, as seconds or HH:MM:SS.
    #[arg(
        long,
        conflicts_with_all = ["demo", "probe"],
        value_parser = parse_position
    )]
    start: Option<Duration>,

    /// Restart the queue when its last item ends.
    #[arg(long = "loop", conflicts_with_all = ["demo", "probe"])]
    r#loop: bool,

    /// Walk this many levels below a named directory; 0 plays only its own
    /// files. Without it the walk goes to the bottom.
    #[arg(long, value_name = "LEVELS", conflicts_with_all = ["demo", "probe"])]
    depth: Option<usize>,

    /// Shuffle a directory's queue; a looped queue is drawn again each cycle.
    #[arg(long, conflicts_with_all = ["demo", "probe"])]
    shuffle: bool,

    /// Stop the demo after this many frames.
    #[arg(
        long,
        conflicts_with_all = ["file", "probe"],
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    frames: Option<u64>,

    /// Do not reserve the last row for the status line.
    #[arg(long)]
    no_status: bool,

    /// Draw on the main screen instead of the alternate screen.
    ///
    /// Terminal only.
    #[arg(long, conflicts_with = "gui")]
    no_alt_screen: bool,

    /// Play video without sound; the audio clock still advances.
    #[arg(long, conflicts_with_all = ["demo", "probe"])]
    mute: bool,

    /// Print playback counters when playback ends.
    #[arg(long, conflicts_with = "probe")]
    stats: bool,

    /// HTTP cache budget in bytes; values below one page use one page.
    #[arg(long, value_name = "BYTES", conflicts_with_all = ["demo", "probe"])]
    cache_bytes: Option<u64>,

    /// How the picture fills the video area.
    #[arg(long, value_enum, default_value_t = ScaleArg::Fit)]
    scale: ScaleArg,

    /// The kitty payload compression.
    ///
    /// Terminal only.
    #[arg(long, value_enum, default_value_t = CompressionArg::Auto, conflicts_with = "gui")]
    compress: CompressionArg,

    /// How the frame's pixels are encoded on the wire.
    ///
    /// `auto` uses PNG when the terminal confirms `f=100` (fewer bytes and a
    /// cheaper decode), otherwise raw RGB24. `png` needs such a terminal; a
    /// terminal without `f=100` drops the frame.
    ///
    /// Terminal only.
    #[arg(long, value_enum, default_value_t = EncodeArg::Auto, conflicts_with = "gui")]
    encode: EncodeArg,

    /// The most pixels a frame may have; `0` removes the limit.
    ///
    /// The terminal scales the image to the cell rectangle, so a cap trades
    /// sharpness for a bounded decode, encode and payload. The default keeps a
    /// resized window inside the frame budget.
    #[arg(long, default_value_t = 1_000_000)]
    max_pixels: u64,

    /// How the picture reaches the terminal.
    ///
    /// Terminal only.
    #[arg(
        long,
        value_enum,
        default_value_t = ProtocolArg::Auto,
        conflicts_with_all = ["probe", "gui"]
    )]
    protocol: ProtocolArg,

    /// The SGR colour depth for the half-block renderer.
    ///
    /// `auto` uses 24-bit colour when the terminal advertises it, 256 colours
    /// on a 256-colour terminal, and 16 colours otherwise. The kitty graphics
    /// path always carries truecolor and ignores this.
    ///
    /// Terminal only.
    #[arg(long, value_enum, default_value_t = ColorArg::Auto, conflicts_with = "gui")]
    color: ColorArg,

    /// The starting visualisation for a file without video.
    ///
    /// Defaults to the embedded cover art when the file has it, and to the
    /// spectrum when it does not.
    #[arg(long, value_enum, conflicts_with = "probe")]
    viz: Option<VizArg>,

    /// Draw in a window instead of on this terminal.
    ///
    /// Without this flag the mode follows the process: a terminal gets the
    /// terminal player, a launch with no terminal to draw on gets a window.
    #[arg(long, conflicts_with_all = ["demo", "probe", "terminal"])]
    gui: bool,

    /// Draw on this terminal even when the process has no terminal attached.
    #[arg(long)]
    terminal: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ScaleArg {
    Fit,
    Stretch,
}

impl From<ScaleArg> for Scale {
    fn from(value: ScaleArg) -> Self {
        match value {
            ScaleArg::Fit => Self::Fit,
            ScaleArg::Stretch => Self::Stretch,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum CompressionArg {
    /// Deflate a frame that fits the encode budget; send a larger one raw.
    Auto,
    Off,
    Fast,
    Best,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum EncodeArg {
    /// PNG when the terminal confirms `f=100`, otherwise RGB24.
    Auto,
    /// Raw RGB24, deflated when `--compress` asks for it.
    Rgb,
    /// A complete PNG file (`f=100`); the terminal decodes it.
    Png,
}

impl EncodeArg {
    /// Resolves `auto` against what the probe confirmed. A forced choice is
    /// honoured even if the terminal did not claim support, like `--protocol`.
    fn resolve(self, features: &Features) -> ImageEncoding {
        match self {
            Self::Auto if features.png_frames => ImageEncoding::Png,
            Self::Auto | Self::Rgb => ImageEncoding::Rgb,
            Self::Png => ImageEncoding::Png,
        }
    }
}

/// The status-row name of the payload actually sent. A PNG is always deflated
/// by the PNG encoder itself, so `--compress` does not name it.
fn encoding_label(encoding: ImageEncoding, compression: CompressionArg, pixels: Size) -> &'static str {
    match encoding {
        ImageEncoding::Png => "png",
        ImageEncoding::Rgb => compression.label(pixels),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ColorArg {
    /// Truecolor when advertised, otherwise 256 or 16 colours.
    Auto,
    /// 24-bit SGR (`38;2;r;g;b` / `48;2;r;g;b`).
    Truecolor,
    /// 256-colour SGR (`38;5;n` / `48;5;n`).
    #[value(name = "256")]
    Ansi256,
    /// Basic 16-colour SGR (`30`-`37`/`90`-`97` and `40`-`47`/`100`-`107`).
    #[value(name = "16")]
    Ansi16,
}

impl ColorArg {
    fn resolve(self) -> Depth {
        match self {
            Self::Auto => Depth::detect(),
            Self::Truecolor => Depth::TrueColor,
            Self::Ansi256 => Depth::Ansi256,
            Self::Ansi16 => Depth::Ansi16,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ProtocolArg {
    /// Use kitty when the terminal confirms it, sixel next, otherwise half blocks.
    Auto,
    /// Require the kitty graphics protocol.
    Kitty,
    /// Require sixel graphics (DA1 parameter `4`).
    Sixel,
    /// Draw with truecolor half blocks, even in a kitty terminal.
    #[value(name = "halfblock")]
    HalfBlock,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum VizArg {
    /// Logarithmic frequency bars with falling peak caps.
    Spectrum,
    /// The waveform as an oscilloscope trace.
    Scope,
    /// A starfield whose speed follows the level.
    Starfield,
    /// The container's embedded cover art, when it has one.
    Cover,
}

impl From<VizArg> for visual::Mode {
    fn from(value: VizArg) -> Self {
        match value {
            VizArg::Spectrum => Self::Spectrum,
            VizArg::Scope => Self::Scope,
            VizArg::Starfield => Self::Starfield,
            VizArg::Cover => Self::Cover,
        }
    }
}

impl Cli {
    /// The starting visualisation: `--viz` when given, else the cover art.
    ///
    /// `Visualizer::with_cover` falls back to the spectrum when the file has no
    /// artwork, so an unset flag means "the cover when there is one".
    fn viz_mode(&self) -> visual::Mode {
        self.viz.unwrap_or(VizArg::Cover).into()
    }
}

impl CompressionArg {
    /// The encoding for a frame of this size.
    ///
    /// Deflate scans every byte of the frame, so its cost grows with the
    /// picture. Above the budget the CPU saved by sending raw is worth more
    /// than the bytes zlib would remove, and the pacer already drops frames a
    /// slow terminal cannot take.
    fn compression(self, pixels: Size) -> Compression {
        match self {
            Self::Auto if pixels.area() <= AUTO_ZLIB_PIXELS => Compression::Zlib { level: 1 },
            Self::Auto | Self::Off => Compression::None,
            Self::Fast => Compression::Zlib { level: 1 },
            Self::Best => Compression::Zlib { level: 9 },
        }
    }

    fn label(self, pixels: Size) -> &'static str {
        match self.compression(pixels) {
            Compression::None => "none",
            Compression::Zlib { level: 9 } => "zlib-9",
            Compression::Zlib { .. } => "zlib-1",
        }
    }
}

/// The most pixels `--compress auto` will deflate. It matches the default
/// `--max-pixels`, so the default pipeline always deflates: a deflated frame is
/// far fewer bytes to write, and the cap keeps the deflate cost bounded. A
/// user who lifts the cap gets raw frames above this size instead of a slow
/// encode.
const AUTO_ZLIB_PIXELS: u64 = 1_000_000;

fn parse_cell_size(value: &str) -> Result<CellMetrics, String> {
    let (width, height) = value
        .split_once('x')
        .ok_or_else(|| "expected WIDTHxHEIGHT, for example 10x20".to_owned())?;
    let width = width
        .parse::<u32>()
        .map_err(|_| "the cell width is not a number".to_owned())?;
    let height = height
        .parse::<u32>()
        .map_err(|_| "the cell height is not a number".to_owned())?;
    if width == 0 || height == 0 {
        return Err("the cell size must be non-zero".to_owned());
    }
    Ok(CellMetrics::new(width, height))
}

fn parse_position(value: &str) -> Result<Duration, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err("expected SECONDS or HH:MM:SS".to_owned());
    }
    let parts: Vec<&str> = value.split(':').collect();
    if parts.len() > 3 {
        return Err("expected SECONDS or HH:MM:SS".to_owned());
    }

    let mut seconds = 0u64;
    let mut nanos = 0u32;
    for (index, part) in parts.iter().enumerate() {
        let last = index + 1 == parts.len();
        let (whole, fraction) = match part.split_once('.') {
            Some((whole, fraction)) if last => (whole, Some(fraction)),
            Some(_) => return Err("only the seconds may have a fraction".to_owned()),
            None => (*part, None),
        };
        let whole = if whole.is_empty() {
            0
        } else {
            whole
                .parse::<u64>()
                .map_err(|_| "the position is not a number".to_owned())?
        };
        seconds = seconds
            .checked_mul(60)
            .and_then(|value| value.checked_add(whole))
            .ok_or_else(|| "the position is too large".to_owned())?;
        if last {
            nanos = fraction_nanos(fraction.unwrap_or(""))?;
        }
    }

    Ok(Duration::new(seconds, nanos))
}

fn fraction_nanos(fraction: &str) -> Result<u32, String> {
    if !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("the fraction is not a number".to_owned());
    }
    let mut nanos = 0u32;
    for (index, digit) in fraction.bytes().take(9).enumerate() {
        nanos += u32::from(digit - b'0') * 10u32.pow(8 - index as u32);
    }
    Ok(nanos)
}

fn main() -> ExitCode {
    #[cfg(windows)]
    console::attach_parent();
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            eprintln!("tmplay: {}", failure.message);
            ExitCode::from(failure.code)
        }
    }
}

fn run(cli: Cli) -> Result<(), Failure> {
    if cli.probe {
        return run_probe(&cli);
    }
    if cli.demo {
        return run_demo(&cli);
    }
    if let Some(file) = cli.file.clone() {
        let location = command_line_location(file).map_err(|error| Failure::new(2, sanitise(&error)))?;
        return run_file(&cli, &location);
    }
    // A launch from Finder, an AppImage menu entry or a double-click has no
    // file argument: open the window with its drop target instead of exiting.
    if cli.terminal || (at_a_terminal() && !cli.gui) {
        return Err(Failure::new(2, "no file to play"));
    }
    if !a_window_is_possible() {
        return Err(Failure::new(
            1,
            "no display for a window; pass a file to play in this terminal",
        ));
    }
    run_gui(&cli, None)
}

fn run_probe(cli: &Cli) -> Result<(), Failure> {
    require_terminal()?;
    let fallback = terminal_size()?;
    let raw = RawMode::enable()?;
    let reader = InputReader::spawn()?;
    let tmux = in_tmux();
    let result = probe(
        &mut io::stdout(),
        |timeout| reader.recv_timeout(timeout),
        fallback,
        MAX_PROBE_TIMEOUT,
        tmux,
    )?;
    drop(raw);

    print!("{}", result.summary());
    media::init()?;
    #[cfg(feature = "ffmpeg")]
    println!("ffmpeg: {}", media::version());
    #[cfg(feature = "pure-rust")]
    println!("media: {}", media::version());

    let codecs = media::codecs()
        .iter()
        .map(|codec| format!("{}={}", codec.name, if codec.available { "yes" } else { "no" }))
        .collect::<Vec<_>>()
        .join(" ");
    println!("codecs: {codecs}");

    match audio::devices() {
        Ok(devices) if devices.is_empty() => println!("audio: no output devices"),
        Ok(devices) => println!(
            "audio: {} device(s): {}",
            devices.len(),
            devices.iter().map(|name| sanitise(name)).collect::<Vec<_>>().join(", ")
        ),
        Err(error) => println!("audio: unavailable ({error})"),
    }

    // The area a picture would get here, before any file's aspect ratio
    // decides the fitted rectangle inside it.
    let cell = cli
        .cell_size
        .or_else(|| result.capabilities.cell_metrics())
        .unwrap_or(CellMetrics::FALLBACK);
    let columns = result.capabilities.size.columns;
    let rows = result
        .capabilities
        .size
        .rows
        .saturating_sub(if cli.no_status { 0 } else { 1 })
        .max(1);
    println!(
        "video area: {columns}x{rows} cells ({}x{} px)",
        columns.saturating_mul(cell.width),
        rows.saturating_mul(cell.height)
    );

    if tmux {
        println!("tmux: yes; the graphics queries are wrapped for passthrough");
    }
    println!("color: {}", cli.color.resolve());
    io::stdout().flush()?;
    Ok(())
}

fn run_demo(cli: &Cli) -> Result<(), Failure> {
    require_terminal()?;
    let fallback = terminal_size()?;
    let tmux = in_tmux();

    let raw = RawMode::enable()?;
    let reader = InputReader::spawn()?;
    let probed = probe(
        &mut io::stdout(),
        |timeout| reader.recv_timeout(timeout),
        fallback,
        MAX_PROBE_TIMEOUT,
        tmux,
    )?;
    drop(raw);

    let kind = choose_protocol(cli.protocol, probed.capabilities)?;
    tmux_note(tmux, cli.protocol, kind);
    let encoding = cli.encode.resolve(&probed.capabilities.features);
    let depth = cli.color.resolve();

    let mut parser = InputParser::new();
    if parser.feed(&probed.input).into_iter().any(is_quit) {
        return Ok(());
    }

    let cell = cli
        .cell_size
        .or_else(|| probed.capabilities.cell_metrics())
        .unwrap_or(CellMetrics::FALLBACK);
    let source = frame::Size::new(16, 9);
    let options = LayoutOptions::new(!cli.no_status, cli.scale.into()).with_max_pixels(cli.max_pixels);
    let terminal = TerminalSize::cells(fallback.columns, fallback.rows);
    let mut layout = compute_layout(kind, terminal, cell, source, options)
        .ok_or_else(|| Failure::new(1, "the terminal is too small to draw a frame"))?;

    let mut awake = Awake::new();
    awake.set_playing(true);
    let stats = {
        let _session = Session::enter(SessionOptions {
            alternate_screen: !cli.no_alt_screen,
        })?;
        install_panic_hook();

        let mut renderer = open_surface(
            kind,
            cli.compress.compression(layout.image_pixels),
            encoding,
            tmux,
            depth,
        )?;
        let protocol = match kind {
            Kind::Kitty => "kitty",
            Kind::Sixel => "sixel",
            Kind::HalfBlock => "halfblock",
        };

        let start = Instant::now();
        let mut index = 0u64;

        loop {
            let target = frame_time(index, cli.fps);
            let remaining = target.saturating_sub(start.elapsed());

            let mut quit = false;
            if let Some(bytes) = reader.recv_timeout(remaining) {
                quit |= process(&mut parser, &bytes);
            }
            while let Some(bytes) = reader.try_recv() {
                quit |= process(&mut parser, &bytes);
            }
            if quit {
                break;
            }
            if start.elapsed() < target {
                continue;
            }

            if let Ok(current) = terminal_size()
                && (current.columns != layout.terminal.columns || current.rows != layout.terminal.rows)
            {
                let resized = TerminalSize::cells(current.columns, current.rows);
                if let Some(new_layout) = compute_layout(kind, resized, cell, source, options) {
                    renderer.clear()?;
                    layout = new_layout;
                    renderer.set_compression(cli.compress.compression(layout.image_pixels));
                    renderer.set_encoding(encoding);
                }
            }

            let frame = demo::frame(layout.image_pixels, index)?;
            renderer.render(&frame, &layout)?;

            let compression = match kind {
                Kind::Kitty => encoding_label(encoding, cli.compress, layout.image_pixels),
                Kind::Sixel => "rgb",
                Kind::HalfBlock => "sgr",
            };
            let status = Status {
                label: "demo".to_owned(),
                elapsed: target,
                buffering: false,
                duration: None,
                fps: cli.fps,
                paused: false,
                muted: false,
                volume: 100,
                protocol,
                compression,
                visual: None,
                size: layout.image_pixels,
            };
            renderer.status(&layout, &status.line())?;

            index = index.saturating_add(1);
            if cli.frames.is_some_and(|limit| index >= limit) {
                break;
            }
        }

        renderer.clear()?;
        cli.stats.then(|| {
            let render = renderer.stats();
            let coalesced = index.saturating_sub(render.frames);
            Stats::with_render(render.frames, coalesced, render).line()
        })
    };
    awake.set_playing(false);
    if let Some(warning) = awake.take_warning() {
        eprintln!("tmplay: {warning}");
    }
    if let Some(stats) = stats {
        eprintln!("{stats}");
    }
    Ok(())
}

/// How long an input poll may block when nothing else is imminent.
const INPUT_POLL: Duration = Duration::from_millis(50);
/// How often the loop wakes while it waits for the next frame.
const AUDIO_POLL: Duration = Duration::from_millis(10);
/// How often the open stats overlay refreshes its lifetime counters.
const NERDS_REFRESH: Duration = Duration::from_millis(250);
/// How late a frame may be and still be shown. A slow first frame leaves the
/// audio clock ahead of the video; within this bound the frame is presented (the
/// video is behind but visible, as the window presents it), and past it the
/// surface cannot keep up and the frame is dropped to bound the backlog.
const LATE_LIMIT: Duration = Duration::from_secs(2);

/// Whether a frame the pacer would drop is still within the late limit.
fn show_late(late: Duration) -> bool {
    late <= LATE_LIMIT
}

fn run_file(cli: &Cli, location: &Location) -> Result<(), Failure> {
    let window_possible = a_window_is_possible();
    if cli.gui && !window_possible {
        return Err(Failure::new(
            1,
            "no display for a window; --terminal draws on this terminal instead",
        ));
    }
    if mode(cli.gui, cli.terminal, at_a_terminal(), window_possible) == Mode::Window {
        return run_gui(cli, Some(location));
    }
    require_terminal()?;
    let fallback = terminal_size()?;
    let tmux = in_tmux();

    let Queue {
        files: mut queue,
        mut warnings,
    } = queue(
        location.clone(),
        Options {
            depth: cli.depth,
            shuffle: cli.shuffle,
            cache_bytes: cli.cache_bytes,
        },
    )?;
    let total = queue.len();

    // Opening the first item and building its decoders happens before raw
    // mode, so a missing file (5) or a missing codec (4) is reported on a
    // clean screen. Later items open as their turn arrives: the queue only
    // exists once the first one plays.
    let mut item = Item::open(&queue[0], cli.cache_bytes)?;
    note_missing_cover(cli, &item, &mut warnings);
    note_hdr(&item, &mut warnings);

    // The device is opened before the alternate screen so a missing one is one
    // line on the normal screen, never a mid-playback surprise (ADR 004). A
    // video-only queue never touches the device at all.
    let mut device = playback::Device::new(|| playback::open_sink().map_err(|error| error.to_string()));
    device.prepare(item.info.audio.is_some(), cli.mute, &mut warnings);
    for warning in warnings.drain(..) {
        eprintln!("tmplay: {warning}");
    }

    let raw = RawMode::enable()?;
    let reader = InputReader::spawn()?;
    let probed = probe(
        &mut io::stdout(),
        |timeout| reader.recv_timeout(timeout),
        fallback,
        MAX_PROBE_TIMEOUT,
        tmux,
    )?;
    drop(raw);

    let kind = choose_protocol(cli.protocol, probed.capabilities)?;
    tmux_note(tmux, cli.protocol, kind);
    let encoding = cli.encode.resolve(&probed.capabilities.features);
    let depth = cli.color.resolve();

    let mut parser = InputParser::new();
    if parser.feed(&probed.input).into_iter().any(is_quit) {
        return Ok(());
    }

    let cell = cli
        .cell_size
        .or_else(|| probed.capabilities.cell_metrics())
        .unwrap_or(CellMetrics::FALLBACK);
    let terminal = TerminalSize::cells(fallback.columns, fallback.rows);
    let mut presentation = prepare(
        cli,
        kind,
        &item.info,
        item_label(&queue[0], 0, total),
        cell,
        terminal,
        encoding,
    )?;

    let mut index = 0;
    let mut first_item = true;
    let mut frames = 0u64;
    let mut drops = 0u64;
    let mut awake = Awake::new();

    let stats = {
        let _session = Session::enter(SessionOptions {
            alternate_screen: !cli.no_alt_screen,
        })?;
        install_panic_hook();

        let mut renderer = open_surface(
            kind,
            cli.compress.compression(presentation.layout.image_pixels),
            encoding,
            tmux,
            depth,
        )?;

        loop {
            let audio = device.take(item.info.audio.is_some(), cli.mute, &mut warnings);
            // An audio-only file keeps decoding even with no device: the
            // analyser is what draws the screen, and a silent visualisation is
            // still a playback.
            let with_audio = item.info.audio.is_some() && (audio.is_some() || item.info.video.is_none());
            item.media.start(presentation.layout.image_pixels, with_audio)?;

            // `--start` names the first position to play; the next item in a
            // queue, and a later pass of a looped queue, starts at the item's
            // own beginning.
            let start = first_item.then_some(cli.start).flatten();
            first_item = false;
            let mut player = Player::new(
                cli,
                &mut item.media,
                audio,
                presentation,
                Handles {
                    reader: &reader,
                    parser: &mut parser,
                    renderer: &mut *renderer,
                    awake: &mut awake,
                },
            );
            player.seek_to = start.filter(|start| !start.is_zero());
            // A queue of one loops by seeking, which keeps the visualisation
            // mode and the decoded stream; a longer queue ends each item so the
            // next one can open.
            player.restart_at_end = cli.r#loop && total == 1;
            let played = player.run();
            let departure = player.departure();
            let item_frames = player.frames();
            let item_drops = player.drops();
            let sink = player.into_sink();
            awake.set_playing(false);
            if let Some(warning) = awake.take_warning() {
                warnings.push(warning);
            }
            frames = frames.saturating_add(item_frames);
            drops = drops.saturating_add(item_drops);
            device.restore(sink);
            let cleared = renderer.clear();

            match played {
                Ok(warning) => {
                    cleared?;
                    if let Some(warning) = warning {
                        warnings.push(warning);
                    }
                }
                Err(failure) => {
                    // The session guard restores the screen on the way out; a
                    // failed clear must not hide the playback failure.
                    let _ = cleared;
                    return Err(failure);
                }
            }

            let reshuffle = starts_new_cycle(departure, index, total, cli.r#loop);
            let Some(next) = advance(departure, index, total, cli.r#loop) else {
                break;
            };
            index = next;
            if reshuffle && cli.shuffle {
                shuffle(&mut queue);
            }

            item = Item::open(&queue[index], cli.cache_bytes)?;
            note_missing_cover(cli, &item, &mut warnings);
            note_hdr(&item, &mut warnings);
            presentation = prepare(
                cli,
                kind,
                &item.info,
                item_label(&queue[index], index, total),
                cell,
                terminal,
                encoding,
            )?;
            renderer.set_compression(cli.compress.compression(presentation.layout.image_pixels));
            renderer.set_encoding(encoding);
        }

        // Read the renderer after the final clear so the delete is counted;
        // the input is taken above to end its borrow. Frames handed to the
        // writer but coalesced are reported as drops.
        cli.stats.then(|| {
            let render = renderer.stats();
            let coalesced = frames.saturating_sub(render.frames);
            Stats::with_render(render.frames, drops.saturating_add(coalesced), render).line()
        })
    };

    for warning in warnings {
        eprintln!("tmplay: {warning}");
    }
    if let Some(stats) = stats {
        eprintln!("{stats}");
    }
    Ok(())
}

/// One file from the queue, opened and probed but not yet started.
struct Item {
    media: Media,
    info: media::MediaInfo,
}

impl Item {
    fn open(location: &Location, cache_bytes: Option<u64>) -> Result<Self, Failure> {
        let media = match cache_bytes {
            Some(cache_bytes) => Media::open_with_cache_bytes(location.clone(), cache_bytes)?,
            None => Media::open(location.clone())?,
        };
        let info = media.info().clone();
        Ok(Self { media, info })
    }
}

/// Builds the per-item layout; the aspect ratio is the item's own.
fn prepare(
    cli: &Cli,
    kind: Kind,
    info: &media::MediaInfo,
    label: String,
    cell: CellMetrics,
    terminal: TerminalSize,
    encoding: ImageEncoding,
) -> Result<Presentation, Failure> {
    let video = info.video.is_some();
    let source = match &info.video {
        Some(video) => frame::Size::new(video.width, video.height),
        None => frame::Size::new(16, 9),
    };
    let options = LayoutOptions::new(!cli.no_status, if video { cli.scale.into() } else { Scale::Stretch })
        .with_max_pixels(cli.max_pixels);
    let layout = compute_layout(kind, terminal, cell, source, options)
        .ok_or_else(|| Failure::new(1, "the terminal is too small to draw a frame"))?;
    Ok(Presentation {
        info: info.clone(),
        label,
        kind,
        cell,
        source,
        options,
        layout,
        encoding,
    })
}

fn note_missing_cover(cli: &Cli, item: &Item, warnings: &mut Vec<String>) {
    if item.info.video.is_none() && cli.viz == Some(VizArg::Cover) && !item.media.has_cover() {
        warnings.push("this file has no embedded cover; using the spectrum visualisation".to_owned());
    }
}

/// Notes a file that opens as HDR. The pipeline plays the picture as it
/// decodes, so the warning is the player telling the truth about the one
/// thing it does not yet do: tone-map it.
fn note_hdr(item: &Item, warnings: &mut Vec<String>) {
    let transfer = match item.info.video.as_ref().and_then(|video| video.hdr) {
        Some(Hdr::Pq) => "SMPTE ST 2084",
        Some(Hdr::Hlg) => "HLG",
        None => return,
    };
    warnings.push(format!("this file is HDR ({transfer}) and plays without tone mapping"));
}

/// The renderer a playback uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Kitty,
    Sixel,
    HalfBlock,
}

/// Resolves `--protocol` against what the terminal actually confirmed.
fn choose_protocol(requested: ProtocolArg, capabilities: Capabilities) -> Result<Kind, Failure> {
    let confirmed = capabilities.protocol;
    match requested {
        ProtocolArg::Auto => Ok(if confirmed == Protocol::Kitty {
            Kind::Kitty
        } else if confirmed == Protocol::Sixel {
            Kind::Sixel
        } else {
            Kind::HalfBlock
        }),
        ProtocolArg::Kitty => {
            if confirmed == Protocol::Kitty {
                Ok(Kind::Kitty)
            } else {
                Err(Failure::unsupported("kitty"))
            }
        }
        ProtocolArg::Sixel => {
            if capabilities.sixel_confirmed {
                Ok(Kind::Sixel)
            } else {
                Err(Failure::unsupported("sixel"))
            }
        }
        ProtocolArg::HalfBlock => Ok(Kind::HalfBlock),
    }
}

fn compute_layout(
    kind: Kind,
    terminal: TerminalSize,
    cell: CellMetrics,
    source: frame::Size,
    options: LayoutOptions,
) -> Option<Layout> {
    match kind {
        Kind::Kitty => Layout::compute(terminal, cell, source, options),
        Kind::Sixel => sixel::layout(terminal, cell, source, options),
        Kind::HalfBlock => halfblock::layout(terminal, source, options),
    }
}

fn open_surface(
    kind: Kind,
    compression: Compression,
    encoding: ImageEncoding,
    tmux: bool,
    depth: Depth,
) -> Result<Box<dyn Surface>, Failure> {
    // The kitty renderer writes through a drain thread, so encoding the next
    // frame overlaps writing the previous one. The half-block encode is cheap
    // enough that its writer thread owns the terminal directly.
    let surface: Box<dyn Surface> = match kind {
        Kind::Kitty => {
            let (writer, control, output) = spawn_output()?;
            let mut renderer = KittyRenderer::new(writer, compression, tmux)?;
            renderer.set_encoding(encoding);
            let renderer: Box<dyn Surface + Send> = Box::new(renderer);
            Box::new(ThreadedSurface::with_output(renderer, control, output)?)
        }
        Kind::Sixel => {
            let renderer: Box<dyn Surface + Send> = Box::new(SixelRenderer::new(io::stdout(), tmux));
            Box::new(ThreadedSurface::new(renderer)?)
        }
        Kind::HalfBlock => {
            let renderer: Box<dyn Surface + Send> = Box::new(HalfBlockRenderer::new(io::stdout(), depth));
            Box::new(ThreadedSurface::new(renderer)?)
        }
    };
    Ok(surface)
}

/// Whether this process is a pane inside tmux.
fn in_tmux() -> bool {
    std::env::var_os("TMUX").is_some()
}

/// Names the tmux requirement when an automatic choice had to fall back.
fn tmux_note(tmux: bool, requested: ProtocolArg, kind: Kind) {
    if tmux && requested == ProtocolArg::Auto && kind == Kind::HalfBlock {
        eprintln!(
            "tmplay: inside tmux the kitty and sixel protocols were not confirmed; tmux 3.3+ with `set -g allow-passthrough on` is required. Using half blocks."
        );
    }
}

/// The help panel, centred by the renderer's overlay.
const HELP: &[&str] = &[
    "tmplay",
    "",
    "q / Esc     quit",
    "space       pause",
    "m           mute",
    "up/down     volume 5%",
    "left/right  seek 5 s",
    "< / >       previous / next",
    "v           next visual",
    "i           stats for nerds",
    "?           close help",
];

/// What a file playback shows, and the geometry it currently draws at.
struct Presentation {
    info: media::MediaInfo,
    label: String,
    kind: Kind,
    cell: CellMetrics,
    source: frame::Size,
    options: LayoutOptions,
    layout: Layout,
    /// Resolved once from the probe; a resize keeps it.
    encoding: ImageEncoding,
}

impl Presentation {
    fn relayout(&self, terminal: TerminalSize, panel_rows: u32) -> Option<Layout> {
        let options = self.options.with_panel_rows(panel_rows);
        compute_layout(self.kind, terminal, self.cell, self.source, options)
    }
}

/// The reader, input parser, surface and wake handle one item borrows.
struct Handles<'a> {
    reader: &'a InputReader,
    parser: &'a mut InputParser,
    renderer: &'a mut dyn Surface,
    awake: &'a mut Awake,
}

/// The file playback loop.
struct Player<'a> {
    cli: &'a Cli,
    media: &'a mut Media,
    audio: Feed,
    master: Master,
    /// The playback's wall origin; every `Master` reading is relative to it.
    started: Instant,
    presentation: Presentation,
    reader: &'a InputReader,
    parser: &'a mut InputParser,
    renderer: &'a mut dyn Surface,
    awake: &'a mut Awake,
    paused: bool,
    /// An urgent transport miss is holding the picture.
    buffering: bool,
    muted: bool,
    /// The device gain in percent; the output keeps the authoritative copy.
    volume: u8,
    /// Why the playback loop ended; the queue reads it to pick the next item.
    departure: Departure,
    /// Restart this item at its end instead of advancing. Set for a looped
    /// queue of one, where a seek is cheaper and keeps the chosen
    /// visualisation mode.
    restart_at_end: bool,
    help: bool,
    resume_after_help: bool,
    /// Whether the stats-for-nerds overlay covers the video area.
    nerds: bool,
    /// When the overlay last redrew, on the playback's wall origin.
    nerds_updated: Duration,
    seek_to: Option<Duration>,
    pending: Option<VideoFrame>,
    last_shown: Option<Duration>,
    first_video: bool,
    /// The audio visualisation, when the file has no video stream.
    visual: Option<Visualizer>,
    /// The frame index the visualisation draws; it drives the scan line.
    visual_tick: u64,
    frames: u64,
    drops: u64,
}

impl<'a> Player<'a> {
    fn new(
        cli: &'a Cli,
        media: &'a mut Media,
        audio: Option<Box<dyn Sink>>,
        presentation: Presentation,
        handles: Handles<'a>,
    ) -> Self {
        let started = Instant::now();
        // A reused device's playhead counts from earlier items. Start this
        // item at zero so a frame polled before the first audio chunk is not
        // judged late against the previous item's position.
        let mut master = match &audio {
            Some(sink) => Master::Audio(sink.playhead()),
            None => Master::wall(Duration::ZERO),
        };
        master.set(Duration::ZERO, Duration::ZERO);
        // The device outlives the item: a queue reuses it, so the gain it
        // already carries is the volume the next item starts at.
        let volume = audio
            .as_ref()
            .map_or(100, |sink| u8::try_from(sink.volume()).unwrap_or(100));
        let analyze = presentation.info.video.is_none();
        let cover = media.take_cover();
        let visual = analyze.then(|| Visualizer::with_cover(cli.viz_mode(), cover));
        let mut audio = Feed::new(audio, cli.mute, analyze);
        // Audio and picture share an item start: hold the decoded audio until
        // the first video frame is ready, or the first frame would arrive a
        // decode behind the playing sound (ADR 0012).
        if !analyze {
            audio.preroll();
        }
        Self {
            cli,
            media,
            audio,
            master,
            started,
            presentation,
            reader: handles.reader,
            parser: handles.parser,
            renderer: handles.renderer,
            awake: handles.awake,
            paused: false,
            buffering: false,
            muted: cli.mute,
            volume,
            departure: Departure::End,
            restart_at_end: false,
            help: false,
            resume_after_help: false,
            nerds: false,
            nerds_updated: Duration::ZERO,
            seek_to: None,
            pending: None,
            last_shown: None,
            first_video: true,
            visual,
            visual_tick: 0,
            frames: 0,
            drops: 0,
        }
    }

    /// Frames placed on screen.
    fn frames(&self) -> u64 {
        self.frames
    }

    /// Decoded frames that were not placed: late, over the rate cap, or stale
    /// after a resize.
    fn drops(&self) -> u64 {
        self.drops
    }

    /// Why the loop ended; the queue reads it after [`Player::run`].
    fn departure(&self) -> Departure {
        self.departure
    }

    /// Returns the device to the queue so the next item reuses it.
    fn into_sink(self) -> Option<Box<dyn Sink>> {
        self.audio.into_sink()
    }

    fn run(&mut self) -> Result<Option<String>, Failure> {
        self.awake.set_playing(true);
        if self.visual.is_some() {
            self.run_visual()
        } else {
            self.run_video()
        }
    }

    fn run_video(&mut self) -> Result<Option<String>, Failure> {
        let rate = self
            .presentation
            .info
            .video
            .as_ref()
            .and_then(|video| video.frame_rate)
            .unwrap_or(FrameRate::FALLBACK);
        let interval = rate.interval();
        let cap = Duration::from_nanos(1_000_000_000 / u64::from(self.cli.fps));
        let mut warning = None;
        let mut timeout = Duration::ZERO;

        loop {
            self.resize()?;

            if let Some(target) = self.seek_to.take() {
                let target = clamp_position(target, self.presentation.info.duration);
                self.seek(target);
                timeout = Duration::ZERO;
            }

            if let Some(failure) = self.audio.take_failure() {
                warning = Some(format!("the audio device failed ({failure}); continuing without sound"));
                self.degrade(self.started.elapsed());
            }

            if self.buffering && !self.media.stats().rebuffering && !self.paused {
                self.resume_buffering(self.started.elapsed())?;
            }

            if !self.paused {
                self.audio.feed(self.media, &mut self.master, self.started.elapsed())?;
            }

            if self.handle_input(timeout)? {
                break;
            }
            if self.nerds && self.started.elapsed().saturating_sub(self.nerds_updated) >= NERDS_REFRESH {
                self.draw_nerds()?;
            }
            if self.paused {
                timeout = INPUT_POLL;
                continue;
            }

            if !self.buffering && self.pending.is_none() {
                self.poll_frame()?;
            }

            if !self.buffering && self.media.stats().rebuffering && self.pending.is_none() && self.media.drained() {
                self.begin_buffering(self.started.elapsed())?;
            }
            if self.buffering {
                // Keep input and quit responsive while the demux is blocked.
                timeout = INPUT_POLL;
                continue;
            }

            // A video with audio was prerolling: the first frame is here, so
            // base the clock on the held audio and start the ring. If the frame
            // is taking too long, `preroll_due` ends the hold so the sound is
            // not stuck silent behind a slow decoder (ADR 0012).
            if self.audio.prerolling() && (self.pending.is_some() || self.audio.preroll_due(self.started.elapsed())) {
                self.audio.begin(&mut self.master);
            }

            if self.pending.is_none() {
                if self.media.finished() && self.audio.drained() {
                    if self.restart_at_end {
                        self.seek_to = Some(Duration::ZERO);
                    } else {
                        break;
                    }
                }
                timeout = AUDIO_POLL;
                continue;
            }

            // An audio stream can end before the last video frame (or before
            // the container's duration); its playhead stops when the ring
            // empties. Once the decoder and the feed are done, the tail runs
            // on the wall clock so the remaining frames still come due.
            let wall = self.started.elapsed();
            if self.audio.enabled() && self.media.finished() && self.audio.drained() {
                self.master.hand_over(wall);
            }

            let Some(frame) = self.pending.take() else {
                continue;
            };
            let due = Duration::from_nanos(frame.pts_nanos);
            let now = self.master.now(self.started.elapsed());

            // Without audio the first frame defines zero, so a file whose
            // first PTS is not zero still starts at once.
            if self.first_video && !self.audio.enabled() {
                self.master.set(due, self.started.elapsed());
                self.first_video = false;
            }

            if let Some(last) = self.last_shown
                && due < last.saturating_add(cap)
            {
                self.drops = self.drops.saturating_add(1);
                timeout = Duration::ZERO;
                continue;
            }

            match decide(now, due, interval) {
                Decision::Wait(_) => {
                    self.pending = Some(frame);
                    timeout = AUDIO_POLL;
                }
                decision => {
                    // Show a late frame within the bound: a first frame slower
                    // than realtime leaves the clock ahead, and dropping would
                    // black the video entirely.
                    let late = now.saturating_sub(due);
                    if matches!(decision, Decision::Drop) && !show_late(late) {
                        self.drops = self.drops.saturating_add(1);
                        timeout = Duration::ZERO;
                    } else {
                        self.renderer.render(&frame.image, &self.presentation.layout)?;
                        self.frames = self.frames.saturating_add(1);
                        self.write_status()?;
                        self.last_shown = Some(due);
                        timeout = Duration::ZERO;
                    }
                }
            }
        }

        Ok(warning)
    }

    /// The audio-only loop: render the visualisation at `--fps`, whether or
    /// not a device is present.
    fn run_visual(&mut self) -> Result<Option<String>, Failure> {
        let interval = Duration::from_nanos(1_000_000_000 / u64::from(self.cli.fps.max(1)));
        let mut next = self.started.elapsed();
        let mut warning = None;

        loop {
            self.resize()?;

            if let Some(target) = self.seek_to.take() {
                let target = clamp_position(target, self.presentation.info.duration);
                self.seek(target);
                next = self.started.elapsed();
            }

            if let Some(failure) = self.audio.take_failure() {
                warning = Some(format!("the audio device failed ({failure}); continuing without sound"));
                self.degrade(self.started.elapsed());
            }

            if self.buffering && !self.media.stats().rebuffering && !self.paused {
                self.resume_buffering(self.started.elapsed())?;
                next = self.started.elapsed();
            }

            if !self.paused {
                self.audio.feed(self.media, &mut self.master, self.started.elapsed())?;
            }

            if !self.buffering && self.media.stats().rebuffering && self.pending.is_none() && self.media.drained() {
                self.begin_buffering(self.started.elapsed())?;
            }

            let now = self.started.elapsed();
            let timeout = if self.paused || self.buffering {
                INPUT_POLL
            } else {
                next.saturating_sub(now).min(INPUT_POLL)
            };
            if self.handle_input(timeout)? {
                break;
            }
            if self.nerds && self.started.elapsed().saturating_sub(self.nerds_updated) >= NERDS_REFRESH {
                self.draw_nerds()?;
            }
            if self.paused || self.buffering || self.started.elapsed() < next {
                continue;
            }

            // Let the device finish the ring, or the analyser finish the
            // queue, before ending: stopping early cuts audible audio or the
            // last band of the visualisation. Without a device the wall clock
            // is the length authority, because the decode thread can queue a
            // short file long before its playing time has elapsed; at least one
            // frame is always drawn.
            let at_end = self.audio.enabled()
                || self
                    .presentation
                    .info
                    .duration
                    .is_none_or(|duration| self.master.now(self.started.elapsed()) >= duration);
            if self.frames > 0 && at_end && self.media.finished() && self.audio.drained() {
                if self.restart_at_end {
                    self.seek_to = Some(Duration::ZERO);
                    next = self.started.elapsed();
                    continue;
                }
                break;
            }

            self.render_visual()?;
            self.frames = self.frames.saturating_add(1);
            self.visual_tick = self.visual_tick.wrapping_add(1);
            self.write_status()?;

            // Coalesce missed deadlines instead of rendering faster than
            // `--fps` to catch up.
            next = next
                .checked_add(interval)
                .unwrap_or_else(|| self.started.elapsed() + interval);
            if next < self.started.elapsed() {
                next = self.started.elapsed();
            }
        }

        Ok(warning)
    }

    fn render_visual(&mut self) -> Result<(), Failure> {
        let (bands, wave) = self.audio.analysis();
        let Some(visual) = &mut self.visual else {
            return Ok(());
        };
        let frame = visual.render(self.presentation.layout.image_pixels, bands, &wave, self.visual_tick)?;
        Ok(self.renderer.render(&frame, &self.presentation.layout)?)
    }

    /// Recomputes the layout when the terminal changed, and restarts the
    /// picture at the new target without touching the clock or the demuxer.
    fn resize(&mut self) -> Result<(), Failure> {
        let Ok(current) = terminal_size() else {
            return Ok(());
        };
        let terminal = TerminalSize::cells(current.columns, current.rows);
        if terminal.columns == self.presentation.layout.terminal.columns
            && terminal.rows == self.presentation.layout.terminal.rows
        {
            return Ok(());
        }

        // A terminal with no room keeps the last usable picture; the next
        // resize will fit again.
        let panel_rows = if self.nerds {
            u32::try_from(self.nerds_report().lines().len()).unwrap_or(u32::MAX)
        } else {
            0
        };
        let Some(layout) = self.presentation.relayout(terminal, panel_rows) else {
            return Ok(());
        };

        // The status row moves with the geometry; `clear` would leave the old
        // one behind, so the whole screen is reset before the new layout is
        // drawn.
        self.set_layout(layout)?;
        if self.help {
            self.renderer.overlay(&self.presentation.layout, HELP)?;
        } else if self.nerds {
            self.draw_nerds()?;
        }
        Ok(())
    }

    /// Fetches the next frame at the current target, dropping queued frames
    /// that were decoded before a resize.
    fn poll_frame(&mut self) -> Result<(), Failure> {
        loop {
            match self.media.video(Duration::ZERO) {
                Poll::Ready(frame) => {
                    if frame.image.size() == self.presentation.layout.image_pixels {
                        self.pending = Some(frame);
                        return Ok(());
                    }
                    // Decoded before a resize: the target no longer matches.
                    self.drops = self.drops.saturating_add(1);
                }
                Poll::Failed(error) => return Err(Failure::from(error)),
                Poll::Empty => return Ok(()),
            }
        }
    }

    /// Applies a seek to both decoders, the ring and the clock.
    fn seek(&mut self, target: Duration) {
        let was_buffering = self.buffering;
        self.buffering = false;
        self.audio.begin_seek();
        self.media.seek(target);
        // A seek after the tail handed over to wall time returns to the
        // device's playhead while the device is still healthy.
        if let Some(sink) = self.audio.sink() {
            self.master = Master::Audio(sink.playhead());
        }
        self.master.set(target, self.started.elapsed());
        if was_buffering && !self.paused {
            self.master.resume(self.started.elapsed());
        }
        self.pending = None;
        self.last_shown = None;
        self.first_video = true;
    }

    /// Loses the device and keeps playing on wall time from here.
    fn degrade(&mut self, wall: Duration) {
        let position = self.master.now(wall);
        self.audio.lose_device();
        self.master = Master::wall(position);
        // Re-anchor the new wall clock at this moment so it continues from the
        // position the audio clock reached, not from the wall origin.
        self.master.set(position, wall);
        self.first_video = false;
    }

    fn begin_buffering(&mut self, wall: Duration) -> Result<(), Failure> {
        self.buffering = true;
        // Do not pause or restart cpal for an automatic stall. The audio ring
        // continues to drain and its callback counts delivered frames only.
        self.master.pause(wall);
        self.write_status()
    }

    fn resume_buffering(&mut self, wall: Duration) -> Result<(), Failure> {
        // Rebase at the current held position. For audio this includes only
        // frames the callback delivered; for a wall clock it is the frozen base.
        let position = self.master.now(wall);
        self.master.set(position, wall);
        self.master.resume(wall);
        self.buffering = false;
        self.write_status()
    }

    fn toggle_pause(&mut self) {
        self.paused = !self.paused;
        self.awake.set_playing(!self.paused);
        if self.paused {
            self.master.pause(self.started.elapsed());
            if let Some(sink) = self.audio.sink() {
                let _ = sink.pause();
            }
        } else if self.buffering {
            // A user resume does not end an urgent transport hold.
            self.master.pause(self.started.elapsed());
        } else {
            self.master.resume(self.started.elapsed());
            if let Some(sink) = self.audio.sink() {
                let _ = sink.play();
            }
        }
    }

    fn toggle_mute(&mut self) {
        self.muted = !self.muted;
        if let Some(sink) = self.audio.sink() {
            sink.set_muted(self.muted);
        }
    }

    /// Steps the device gain and unmutes, so the change is audible.
    fn adjust_volume(&mut self, delta: i16) {
        if self.presentation.info.audio.is_none() {
            return;
        }
        let volume = stepped_volume(self.volume, delta);
        self.volume = volume;
        self.muted = false;
        if let Some(sink) = self.audio.sink() {
            sink.set_volume(u32::from(volume));
            sink.set_muted(false);
        }
    }

    fn open_help(&mut self) -> Result<(), Failure> {
        if self.nerds {
            self.toggle_nerds()?;
        }
        self.help = true;
        self.resume_after_help = !self.paused;
        if !self.paused {
            self.toggle_pause();
        }
        self.write_status()?;
        Ok(self.renderer.overlay(&self.presentation.layout, HELP)?)
    }

    fn close_help(&mut self) -> Result<(), Failure> {
        self.help = false;
        self.renderer.overlay(&self.presentation.layout, &[])?;
        if self.resume_after_help && self.paused {
            self.toggle_pause();
        }
        self.pending = None;
        self.last_shown = None;
        self.write_status()?;
        Ok(())
    }

    /// Opens or closes the stats-for-nerds panel under the picture. Playback
    /// keeps running; the picture is refitted into the rows above the panel.
    fn toggle_nerds(&mut self) -> Result<(), Failure> {
        let open = !self.nerds;
        let report = self.nerds_report();
        let lines = report.lines();
        let panel_rows = if open {
            u32::try_from(lines.len()).unwrap_or(u32::MAX)
        } else {
            0
        };
        let terminal = self.presentation.layout.terminal;
        let Some(layout) = self.presentation.relayout(terminal, panel_rows) else {
            return Ok(());
        };
        self.nerds = open;
        self.set_layout(layout)?;
        if open {
            let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
            self.renderer.panel(&self.presentation.layout, &refs)?;
            self.nerds_updated = self.started.elapsed();
        }
        Ok(())
    }

    /// Installs a new geometry: resets the screen, retargets the decoder and
    /// redraws the status row. Used by both resize and the panel toggle.
    fn set_layout(&mut self, layout: Layout) -> Result<(), Failure> {
        self.renderer.reset()?;
        self.media.set_target(layout.image_pixels);
        self.presentation.layout = layout;
        self.renderer
            .set_compression(self.cli.compress.compression(layout.image_pixels));
        self.renderer.set_encoding(self.presentation.encoding);
        self.pending = None;
        self.last_shown = None;
        self.write_status()?;
        Ok(())
    }

    fn draw_nerds(&mut self) -> Result<(), Failure> {
        let report = self.nerds_report();
        let lines = report.lines();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        self.renderer.panel(&self.presentation.layout, &refs)?;
        self.nerds_updated = self.started.elapsed();
        Ok(())
    }

    fn nerds_report(&self) -> Report {
        let info = &self.presentation.info;
        let (protocol, compression) = match self.presentation.kind {
            Kind::Kitty => (
                "kitty",
                encoding_label(
                    self.presentation.encoding,
                    self.cli.compress,
                    self.presentation.layout.image_pixels,
                ),
            ),
            Kind::Sixel => ("sixel", "rgb"),
            Kind::HalfBlock => ("halfblock", "sgr"),
        };
        let render = self.renderer.stats();
        let millis = |value: Duration| u64::try_from(value.as_millis()).unwrap_or(u64::MAX);
        Report {
            title: self.presentation.label.clone(),
            queue: None,
            elapsed: self.master.now(self.started.elapsed()),
            duration: info.duration,
            paused: self.paused,
            buffering: self.buffering,
            transport: self.media.transport_stats().map(playback::transport_report),
            muted: self.muted,
            volume: self.volume,
            video: info.video.as_ref().map(streams::video),
            audio: info.audio.as_ref().map(streams::audio),
            visual: self.visual.as_ref().map(|visual| visual.mode().name()),
            buffered: info.audio.as_ref().map(|_| self.audio.buffered()),
            target: self.presentation.layout.image_pixels,
            frames: self.frames,
            drops: self.drops,
            backend: media::version(),
            extra: vec![
                (
                    "output",
                    format!(
                        "{protocol}  {compression}  {}x{} cells",
                        self.presentation.layout.terminal.columns, self.presentation.layout.terminal.rows
                    ),
                ),
                (
                    "render",
                    format!(
                        "written={}  bytes={}  encode={}ms  write={}ms",
                        render.frames,
                        render.bytes,
                        millis(render.encode),
                        millis(render.write)
                    ),
                ),
            ],
        }
    }

    fn write_status(&mut self) -> Result<(), Failure> {
        let (protocol, compression) = match self.presentation.kind {
            Kind::Kitty => (
                "kitty",
                encoding_label(
                    self.presentation.encoding,
                    self.cli.compress,
                    self.presentation.layout.image_pixels,
                ),
            ),
            Kind::Sixel => ("sixel", "rgb"),
            Kind::HalfBlock => ("halfblock", "sgr"),
        };
        let fps = self
            .presentation
            .info
            .video
            .as_ref()
            .and_then(|video| video.frame_rate)
            .map_or(self.cli.fps, FrameRate::fps)
            .min(self.cli.fps);
        let status = Status {
            label: self.presentation.label.clone(),
            elapsed: self.master.now(self.started.elapsed()),
            duration: self.presentation.info.duration,
            fps,
            paused: self.paused,
            buffering: self.buffering,
            muted: self.muted,
            volume: self.volume,
            protocol,
            compression,
            visual: self.visual.as_ref().map(|visual| visual.mode().name()),
            size: self.presentation.layout.image_pixels,
        };
        Ok(self.renderer.status(&self.presentation.layout, &status.line())?)
    }

    fn handle_input(&mut self, timeout: Duration) -> Result<bool, Failure> {
        let mut quit = false;
        if let Some(bytes) = self.reader.recv_timeout(timeout) {
            quit |= self.perform_input(&bytes)?;
        }
        while let Some(bytes) = self.reader.try_recv() {
            quit |= self.perform_input(&bytes)?;
        }
        Ok(quit)
    }

    fn perform_input(&mut self, bytes: &[u8]) -> Result<bool, Failure> {
        let action = action(self.parser, bytes);
        self.perform(action)
    }

    /// Applies one key; returns `true` when the player must quit.
    fn perform(&mut self, action: Action) -> Result<bool, Failure> {
        if self.help {
            match action {
                Action::Quit => {
                    self.departure = Departure::Quit;
                    return Ok(true);
                }
                Action::Help => self.close_help()?,
                Action::ToggleStats => {
                    self.close_help()?;
                    self.toggle_nerds()?;
                }
                Action::ToggleMute => {
                    self.toggle_mute();
                    self.write_status()?;
                }
                Action::VolumeUp => {
                    self.adjust_volume(VOLUME_STEP);
                    self.write_status()?;
                }
                Action::VolumeDown => {
                    self.adjust_volume(-VOLUME_STEP);
                    self.write_status()?;
                }
                // Everything else stays out of the way of the panel.
                _ => {}
            }
            return Ok(false);
        }

        match action {
            Action::Quit => {
                self.departure = Departure::Quit;
                return Ok(true);
            }
            Action::Next => {
                self.departure = Departure::Next;
                return Ok(true);
            }
            Action::Previous => {
                self.departure = Departure::Previous;
                return Ok(true);
            }
            Action::TogglePause => {
                self.toggle_pause();
                self.write_status()?;
            }
            Action::ToggleMute => {
                self.toggle_mute();
                self.write_status()?;
            }
            Action::VolumeUp => {
                self.adjust_volume(VOLUME_STEP);
                self.write_status()?;
            }
            Action::VolumeDown => {
                self.adjust_volume(-VOLUME_STEP);
                self.write_status()?;
            }
            Action::Help => self.open_help()?,
            Action::ToggleStats => self.toggle_nerds()?,
            Action::NextVisual => {
                if let Some(visual) = &mut self.visual {
                    visual.next_mode();
                    self.write_status()?;
                }
            }
            Action::Seek(seconds) => {
                let position = self.master.now(self.started.elapsed());
                let step = Duration::from_secs(seconds.unsigned_abs());
                let target = if seconds < 0 {
                    position.saturating_sub(step)
                } else {
                    position.saturating_add(step)
                };
                self.seek_to = Some(clamp_position(target, self.presentation.info.duration));
            }
            // The terminal's key map produces none of these yet; the loop
            // ignores them rather than growing behaviour the terminal lacks.
            Action::None
            | Action::SeekFraction(_)
            | Action::ToggleScale
            | Action::ToggleStatus
            | Action::ToggleFullscreen => {}
        }
        Ok(false)
    }
}

fn action(parser: &mut InputParser, bytes: &[u8]) -> Action {
    let mut result = Action::None;
    for event in parser.feed(bytes) {
        let InputEvent::Key(key) = event;
        match key {
            Key::Char('q') | Key::Escape | Key::CtrlC => return Action::Quit,
            Key::Char(' ') => result = Action::TogglePause,
            Key::Char('m') => result = Action::ToggleMute,
            Key::Char('v') => result = Action::NextVisual,
            Key::Char('i') => result = Action::ToggleStats,
            Key::Char('?') => result = Action::Help,
            Key::Left => result = Action::Seek(-SEEK_STEP),
            Key::Right => result = Action::Seek(SEEK_STEP),
            Key::Char('<') => result = Action::Previous,
            Key::Char('>') => result = Action::Next,
            Key::Up => result = Action::VolumeUp,
            Key::Down => result = Action::VolumeDown,
            _ => {}
        }
    }
    result
}

/// Repairs a path mangled by a Windows shell's argument binder.
///
/// Windows PowerShell 5.1 turns a quoted argument that ends in a separator
/// into one that ends in `"`: the backslash is consumed as an escape and the
/// closing quote becomes part of the argument. Tab completion appends that
/// separator, so `tmplay "D:\Music\Album\"` arrives as `D:\Music\Album"`.
/// A Windows file name cannot contain `"`, so dropping one trailing quote
/// cannot hide a real file and restores the path the user meant. On other
/// platforms a quote is a legal name byte, so the path is untouched.
fn command_line_location(path: PathBuf) -> Result<Location, String> {
    let path = command_line_path(path);
    let text = path.to_string_lossy();
    // Keep the historical empty-path fallback, but propagate URI errors.
    match Location::parse(&text) {
        Ok(location) => Ok(location),
        Err(_) if text.is_empty() => Ok(Location::from_path(&path)),
        Err(error) => Err(error),
    }
}

fn command_line_path(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    if let Some(text) = path.to_str()
        && let Some(repaired) = text.strip_suffix('"')
    {
        return PathBuf::from(repaired);
    }
    path
}

fn run_gui(cli: &Cli, path: Option<&Location>) -> Result<(), Failure> {
    use gpui_player::Options as PlayerOptions;
    use playback::queue::Options as QueueOptions;

    // The window takes the same queue as the terminal, so a directory walks the
    // same way and a playlist expands the same way. No path is the empty
    // window that accepts dropped files.
    let (files, warnings) = match path {
        Some(path) => {
            let Queue { files, warnings } = queue(
                path.clone(),
                QueueOptions {
                    depth: cli.depth,
                    shuffle: cli.shuffle,
                    cache_bytes: cli.cache_bytes,
                },
            )?;
            (files, warnings)
        }
        None => (Vec::new(), Vec::new()),
    };
    for warning in warnings {
        eprintln!("tmplay: {warning}");
    }

    gpui_player::play_queue(
        files,
        PlayerOptions {
            looping: cli.r#loop,
            shuffle: cli.shuffle,
            muted: cli.mute,
            start: cli.start,
            viz: cli.viz_mode(),
            fps: cli.fps,
            fit: matches!(cli.scale, ScaleArg::Fit),
            max_pixels: cli.max_pixels,
            osd: !cli.no_status,
            stats: cli.stats,
            cache_bytes: cli.cache_bytes,
        },
    )
    .map_err(|error| match error {
        gpui_player::Error::Media(error) => Failure::from(error),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Terminal,
    Window,
}

/// Which surface to draw on, from the flags and the process.
///
/// The flags win. Without one, a terminal attached to both ends is a person
/// who asked for the terminal player; anything else wanted a window, and gets
/// the terminal's own "not a terminal" error when no window can exist — a
/// headless machine, or a pipe under a session with no display.
fn mode(gui: bool, terminal: bool, at_a_terminal: bool, window_possible: bool) -> Mode {
    if gui {
        Mode::Window
    } else if terminal || at_a_terminal {
        Mode::Terminal
    } else if window_possible {
        Mode::Window
    } else {
        Mode::Terminal
    }
}

/// Whether this process was started at a prompt.
///
/// Without one there is no terminal to draw on: naming a file from a shell
/// association, or from an editor's "open with", has to open the window
/// instead. `--terminal` and `--gui` override the guess either way.
fn at_a_terminal() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

/// Whether a window could be opened here at all.
///
/// Windows and macOS always have a surface; X11 and Wayland name theirs in the
/// environment, and a host that names neither would hang in the window's event
/// loop rather than say so.
fn a_window_is_possible() -> bool {
    if cfg!(any(target_os = "windows", target_os = "macos")) {
        return true;
    }
    std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some()
}

fn require_terminal() -> Result<(), Failure> {
    if at_a_terminal() {
        Ok(())
    } else {
        Err(Failure::not_a_terminal())
    }
}

fn process(parser: &mut InputParser, bytes: &[u8]) -> bool {
    parser.feed(bytes).into_iter().any(is_quit)
}

fn is_quit(event: InputEvent) -> bool {
    matches!(event, InputEvent::Key(Key::Char('q') | Key::Escape | Key::CtrlC))
}

#[derive(Debug)]
struct Failure {
    code: u8,
    message: String,
}

impl Failure {
    fn new(code: u8, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn not_a_terminal() -> Self {
        Self::new(2, "tmplay needs a terminal on stdin and stdout")
    }

    fn unsupported(protocol: &str) -> Self {
        let hint = match protocol {
            "kitty" => "; try kitty, Ghostty or WezTerm",
            _ => "",
        };
        Self::new(
            3,
            format!("the {protocol} graphics protocol was not confirmed{hint}, or run --probe"),
        )
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.message)
    }
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        if error.kind() == io::ErrorKind::BrokenPipe {
            Self::new(141, "the terminal closed the output")
        } else {
            Self::new(1, format!("I/O failed: {error}"))
        }
    }
}

impl From<terminal::SessionError> for Failure {
    fn from(error: terminal::SessionError) -> Self {
        match error {
            terminal::SessionError::NotATerminal => Self::not_a_terminal(),
            terminal::SessionError::Io(error) => Self::from(error),
        }
    }
}

impl From<terminal::ProbeError> for Failure {
    fn from(error: terminal::ProbeError) -> Self {
        Self::new(1, error.to_string())
    }
}

impl From<frame::FrameError> for Failure {
    fn from(error: frame::FrameError) -> Self {
        Self::new(1, error.to_string())
    }
}

impl From<kitty::EncodeError> for Failure {
    fn from(error: kitty::EncodeError) -> Self {
        Self::new(1, error.to_string())
    }
}

impl From<MediaError> for Failure {
    fn from(error: MediaError) -> Self {
        let code = match &error {
            MediaError::Open { .. } | MediaError::NoStream { .. } => 5,
            MediaError::CodecUnavailable { .. }
            | MediaError::Decoder { .. }
            | MediaError::Decode { .. }
            | MediaError::Stalled { .. } => 4,
            MediaError::Init { .. }
            | MediaError::Seek { .. }
            | MediaError::TargetMissing
            | MediaError::EmptyTarget
            | MediaError::Geometry { .. }
            | MediaError::Surface { .. }
            | MediaError::Worker { .. }
            | MediaError::Image(_) => 1,
        };
        Self::new(code, error.to_string())
    }
}

impl From<playback::queue::Error> for Failure {
    fn from(error: playback::queue::Error) -> Self {
        match error {
            playback::queue::Error::Empty(message) => Self::new(2, message),
            playback::queue::Error::Unreadable(message) => Self::new(5, message),
            playback::queue::Error::Io(error) => Self::from(error),
        }
    }
}

// A test may `expect` with a message; production code may not.
#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn the_demo_mode_parses_its_options() {
        let cli = Cli::try_parse_from([
            "tmplay",
            "--demo",
            "--fps",
            "24",
            "--cell-size",
            "12x24",
            "--frames",
            "5",
            "--no-status",
            "--scale",
            "stretch",
            "--compress",
            "best",
        ])
        .expect("a demo cli");

        assert!(cli.demo);
        assert_eq!(cli.fps, 24);
        assert_eq!(cli.cell_size, Some(CellMetrics::new(12, 24)));
        assert_eq!(cli.frames, Some(5));
        assert!(cli.no_status);
        assert_eq!(cli.scale, ScaleArg::Stretch);
        assert_eq!(cli.compress, CompressionArg::Best);
    }

    #[test]
    fn a_file_is_a_mode() {
        let cli = Cli::try_parse_from(["tmplay", "clip.mp4"]).expect("a file cli");
        assert_eq!(cli.file, Some(PathBuf::from("clip.mp4")));
        assert!(!cli.demo);
        assert!(!cli.probe);
    }

    #[test]
    fn a_file_parses_the_playback_options() {
        let cli = Cli::try_parse_from(["tmplay", "clip.mp4", "--start", "1:30", "--loop"]).expect("a file cli");
        assert_eq!(cli.start, Some(Duration::from_secs(90)));
        assert!(cli.r#loop);
        assert_eq!(cli.protocol, ProtocolArg::Auto);
    }

    #[test]
    fn cache_bytes_parse_and_belong_to_a_file() {
        let cli = Cli::try_parse_from(["tmplay", "clip.mp4", "--cache-bytes", "0"]).expect("a cache budget");
        assert_eq!(cli.cache_bytes, Some(0));
        assert!(Cli::try_parse_from(["tmplay", "--demo", "--cache-bytes", "4096"]).is_err());
    }

    #[test]
    fn command_line_locations_keep_remote_urls_and_local_paths() {
        let remote = command_line_location(PathBuf::from("http://127.0.0.1/song.mp4")).expect("a remote URL");
        assert_eq!(remote, Location::Http("http://127.0.0.1/song.mp4".to_owned()));
        let local = command_line_location(PathBuf::from("music/song.mp4")).expect("a local path");
        assert_eq!(local, Location::from_path(Path::new("music/song.mp4")));
    }

    #[test]
    fn command_line_uri_errors_are_not_converted_to_paths() {
        let error = match command_line_location(PathBuf::from("smb://server/share/song.mp3")) {
            Ok(location) => panic!("an unsupported scheme became {location:?}"),
            Err(error) => error,
        };
        assert!(error.contains("unsupported media location scheme smb"), "{error}");
    }

    #[test]
    fn the_protocol_can_be_forced() {
        let cli = Cli::try_parse_from(["tmplay", "clip.mp4", "--protocol", "halfblock"]).expect("a forced protocol");
        assert_eq!(cli.protocol, ProtocolArg::HalfBlock);
        assert!(Cli::try_parse_from(["tmplay", "clip.mp4", "--protocol", "kitty"]).is_ok());
        assert_eq!(
            Cli::try_parse_from(["tmplay", "clip.mp4", "--protocol", "sixel"])
                .expect("a forced protocol")
                .protocol,
            ProtocolArg::Sixel
        );
        assert!(Cli::try_parse_from(["tmplay", "clip.mp4", "--protocol", "none"]).is_err());
        assert!(Cli::try_parse_from(["tmplay", "--probe", "--protocol", "auto"]).is_err());
    }

    #[test]
    fn the_color_depth_can_be_forced() {
        let cli = Cli::try_parse_from(["tmplay", "clip.mp4", "--color", "256"]).expect("a forced colour depth");
        assert_eq!(cli.color, ColorArg::Ansi256);
        assert_eq!(cli.color.resolve(), Depth::Ansi256);
        assert_eq!(
            Cli::try_parse_from(["tmplay", "clip.mp4", "--color", "16"])
                .expect("16 colours")
                .color
                .resolve(),
            Depth::Ansi16
        );
        assert_eq!(
            Cli::try_parse_from(["tmplay", "clip.mp4", "--color", "truecolor"])
                .expect("truecolor")
                .color
                .resolve(),
            Depth::TrueColor
        );
        assert!(Cli::try_parse_from(["tmplay", "clip.mp4", "--color", "88"]).is_err());
        assert!(Cli::try_parse_from(["tmplay", "--gui", "--color", "16"]).is_err());
    }

    #[test]
    fn protocol_requests_use_confirmed_capabilities() {
        let capabilities = |protocol, sixel_confirmed| Capabilities {
            protocol,
            sixel_confirmed,
            ..Capabilities::default()
        };

        assert_eq!(
            choose_protocol(ProtocolArg::Auto, capabilities(Protocol::None, false)).expect("a fallback"),
            Kind::HalfBlock
        );
        assert_eq!(
            choose_protocol(ProtocolArg::Auto, capabilities(Protocol::Kitty, true)).expect("a confirmed terminal"),
            Kind::Kitty
        );
        assert_eq!(
            choose_protocol(ProtocolArg::HalfBlock, capabilities(Protocol::Kitty, true)).expect("a forced fallback"),
            Kind::HalfBlock
        );
        assert_eq!(
            choose_protocol(ProtocolArg::Kitty, capabilities(Protocol::Kitty, true)).expect("a forced kitty"),
            Kind::Kitty
        );
        assert!(choose_protocol(ProtocolArg::Kitty, capabilities(Protocol::None, false)).is_err());
        assert_eq!(
            choose_protocol(ProtocolArg::Auto, capabilities(Protocol::Sixel, true)).expect("a sixel terminal"),
            Kind::Sixel
        );
        assert_eq!(
            choose_protocol(ProtocolArg::Sixel, capabilities(Protocol::Sixel, true)).expect("a forced sixel"),
            Kind::Sixel
        );
        assert_eq!(
            choose_protocol(ProtocolArg::Sixel, capabilities(Protocol::Kitty, true))
                .expect("forced sixel with kitty also confirmed"),
            Kind::Sixel
        );
        assert!(choose_protocol(ProtocolArg::Sixel, capabilities(Protocol::Kitty, false)).is_err());
        assert!(choose_protocol(ProtocolArg::Sixel, capabilities(Protocol::None, false)).is_err());
    }

    #[test]
    fn no_file_opens_the_empty_window() {
        let cli = Cli::try_parse_from(["tmplay"]).expect("an empty launch");
        assert!(cli.file.is_none());
        assert!(!cli.demo);
        assert!(!cli.probe);
    }

    #[test]
    fn probe_and_demo_conflict() {
        assert!(Cli::try_parse_from(["tmplay", "--probe", "--demo"]).is_err());
    }

    #[test]
    fn a_file_conflicts_with_the_demo() {
        assert!(Cli::try_parse_from(["tmplay", "--demo", "clip.mp4"]).is_err());
    }

    #[test]
    fn the_playback_options_belong_to_a_file() {
        assert!(Cli::try_parse_from(["tmplay", "--demo", "--start", "5"]).is_err());
        assert!(Cli::try_parse_from(["tmplay", "--demo", "--loop"]).is_err());
    }

    #[test]
    fn a_frame_limit_is_demo_only() {
        assert!(Cli::try_parse_from(["tmplay", "clip.mp4", "--frames", "2"]).is_err());
        assert!(Cli::try_parse_from(["tmplay", "--probe", "--frames", "2"]).is_err());
    }

    #[test]
    fn the_frame_rate_is_bounded() {
        assert!(Cli::try_parse_from(["tmplay", "--demo", "--fps", "0"]).is_err());
        assert!(Cli::try_parse_from(["tmplay", "--demo", "--fps", "241"]).is_err());
    }

    #[test]
    fn the_gui_rejects_terminal_only_flags() {
        let file = "crates/media/fixtures/av/av.mp4";
        assert!(Cli::try_parse_from(["tmplay", "--gui", "--protocol", "kitty", file]).is_err());
        assert!(Cli::try_parse_from(["tmplay", "--gui", "--encode", "png", file]).is_err());
        assert!(Cli::try_parse_from(["tmplay", "--gui", "--compress", "off", file]).is_err());
        assert!(Cli::try_parse_from(["tmplay", "--gui", "--cell-size", "10x20", file]).is_err());
        assert!(Cli::try_parse_from(["tmplay", "--gui", "--no-alt-screen", file]).is_err());
    }

    #[test]
    fn the_gui_parses_the_window_options() {
        let cli = Cli::try_parse_from([
            "tmplay",
            "--gui",
            "--scale",
            "stretch",
            "--max-pixels",
            "500000",
            "--no-status",
            "crates/media/fixtures/av/av.mp4",
        ])
        .expect("a window cli");

        assert_eq!(cli.scale, ScaleArg::Stretch);
        assert_eq!(cli.max_pixels, 500_000);
        assert!(cli.no_status);
    }

    #[test]
    fn a_cell_size_parses_and_rejects_zero() {
        assert_eq!(parse_cell_size("10x20"), Ok(CellMetrics::new(10, 20)));
        assert_eq!(
            parse_cell_size("10"),
            Err("expected WIDTHxHEIGHT, for example 10x20".to_owned())
        );
        assert_eq!(
            parse_cell_size("0x20"),
            Err("the cell size must be non-zero".to_owned())
        );
    }

    #[test]
    fn a_position_parses_seconds_and_clocks() {
        assert_eq!(parse_position("90"), Ok(Duration::from_secs(90)));
        assert_eq!(parse_position("1:30"), Ok(Duration::from_secs(90)));
        assert_eq!(parse_position("01:02:03"), Ok(Duration::from_secs(3_723)));
        assert_eq!(parse_position("1.25"), Ok(Duration::from_millis(1_250)));
        assert_eq!(parse_position("01:02:03.5"), Ok(Duration::from_millis(3_723_500)));
        assert_eq!(parse_position(".5"), Ok(Duration::from_millis(500)));
    }

    #[test]
    fn a_bad_position_is_rejected() {
        assert!(parse_position("").is_err());
        assert!(parse_position("soon").is_err());
        assert!(parse_position("1:xx").is_err());
        assert!(parse_position("1:2:3:4").is_err());
        assert!(parse_position("1.2.3").is_err());
    }

    #[test]
    fn a_quit_key_is_recognised() {
        let mut parser = InputParser::new();
        assert_eq!(action(&mut parser, b"q"), Action::Quit);
        assert_eq!(action(&mut parser, b" "), Action::TogglePause);
        assert_eq!(action(&mut parser, b"m"), Action::ToggleMute);
        assert_eq!(action(&mut parser, b"v"), Action::NextVisual);
        assert_eq!(action(&mut parser, b"i"), Action::ToggleStats);
        assert_eq!(action(&mut parser, b"?"), Action::Help);
        assert_eq!(action(&mut parser, b"\x1b[D"), Action::Seek(-SEEK_STEP));
        assert_eq!(action(&mut parser, b"\x1b[C"), Action::Seek(SEEK_STEP));
        assert_eq!(action(&mut parser, b"\x1b[A"), Action::VolumeUp);
        assert_eq!(action(&mut parser, b"\x1b[B"), Action::VolumeDown);
    }

    #[cfg(windows)]
    #[test]
    fn a_powershell_trailing_quote_is_repaired() {
        // The mangled form tab completion produces for a quoted directory.
        assert_eq!(
            command_line_path(PathBuf::from(r#"D:\Music\Album""#)),
            PathBuf::from(r"D:\Music\Album")
        );
        // A clean path, and a quote that is not trailing, stay as they are.
        assert_eq!(
            command_line_path(PathBuf::from(r"D:\Music\Album")),
            PathBuf::from(r"D:\Music\Album")
        );
        assert_eq!(
            command_line_path(PathBuf::from(r#"D:\a"b"#)),
            PathBuf::from(r#"D:\a"b"#)
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn a_trailing_quote_is_a_legal_unix_name() {
        assert_eq!(
            command_line_path(PathBuf::from("/music/album\"")),
            PathBuf::from("/music/album\"")
        );
    }

    #[test]
    fn the_queue_keys_are_recognised() {
        let mut parser = InputParser::new();
        assert_eq!(action(&mut parser, b"<"), Action::Previous);
        assert_eq!(action(&mut parser, b">"), Action::Next);
    }

    #[test]
    fn the_queue_walk_options_parse() {
        let cli = Cli::try_parse_from(["tmplay", "album", "--depth", "0", "--shuffle"]).expect("a queue cli");
        assert_eq!(cli.depth, Some(0));
        assert!(cli.shuffle);

        let default = Cli::try_parse_from(["tmplay", "album"]).expect("a queue cli");
        assert_eq!(default.depth, None);
        assert!(!default.shuffle);

        // The queue options belong to a file, not to the demo or the probe.
        assert!(Cli::try_parse_from(["tmplay", "--demo", "--depth", "1"]).is_err());
        assert!(Cli::try_parse_from(["tmplay", "--probe", "--shuffle"]).is_err());
    }

    #[test]
    fn codec_errors_map_to_exit_four() {
        let failure = Failure::from(MediaError::CodecUnavailable {
            codec: "mpeg-ts".to_owned(),
        });
        assert_eq!(failure.code, 4);
    }

    #[test]
    fn an_io_queue_error_keeps_the_binary_io_mapping() {
        let failure = Failure::from(playback::queue::Error::from(io::Error::other("boom")));

        assert_eq!(failure.code, 1);
        assert!(failure.message.starts_with("I/O failed:"), "{}", failure.message);
    }

    #[test]
    fn a_file_can_start_muted() {
        let cli = Cli::try_parse_from(["tmplay", "clip.mp4", "--mute"]).expect("a muted cli");
        assert!(cli.mute);
        assert!(Cli::try_parse_from(["tmplay", "--demo", "--mute"]).is_err());
        assert!(Cli::try_parse_from(["tmplay", "--probe", "--mute"]).is_err());
    }

    #[test]
    fn a_file_parses_the_visualisation() {
        let cli = Cli::try_parse_from(["tmplay", "song.mp3", "--viz", "scope"]).expect("a visualisation");
        assert_eq!(cli.viz, Some(VizArg::Scope));
        assert_eq!(cli.viz_mode(), visual::Mode::Scope);
        let cover = Cli::try_parse_from(["tmplay", "song.mp3", "--viz", "cover"]).expect("a cover");
        assert_eq!(cover.viz, Some(VizArg::Cover));
        let default = Cli::try_parse_from(["tmplay", "song.mp3"]).expect("no flag is the cover default");
        assert_eq!(default.viz, None);
        assert_eq!(
            default.viz_mode(),
            visual::Mode::Cover,
            "an unset --viz asks for the cover, which falls back to the spectrum without artwork"
        );
        assert!(Cli::try_parse_from(["tmplay", "song.mp3", "--viz", "bars"]).is_err());
    }

    #[test]
    fn a_late_frame_is_shown_within_the_limit() {
        // A 1080p first frame slower than realtime leaves the clock ~700 ms
        // ahead; the frame must still be shown, not dropped into a black video.
        assert!(
            show_late(Duration::from_millis(700)),
            "a slow first frame stays visible"
        );
        assert!(show_late(LATE_LIMIT), "the limit itself is shown");
        assert!(
            !show_late(LATE_LIMIT + Duration::from_millis(1)),
            "a bigger backlog is dropped so a slow surface cannot fall behind"
        );
    }

    #[test]
    fn a_device_is_not_opened_without_an_audio_stream() {
        // The device built on the shared sink is never opened speculatively
        // (ADR 004), so a video-only item leaves it for the next one. The
        // opener is not called, so this touches no real output device.
        let mut device = playback::Device::new(|| playback::open_sink().map_err(|error| error.to_string()));
        let mut warnings = Vec::new();
        assert!(device.take(false, false, &mut warnings).is_none());
        assert!(warnings.is_empty());
    }

    #[test]
    fn stats_works_for_a_file_and_the_demo() {
        let cli = Cli::try_parse_from(["tmplay", "clip.mp4", "--stats"]).expect("a stats cli");
        assert!(cli.stats);
        assert!(!cli.mute);
        assert!(Cli::try_parse_from(["tmplay", "--demo", "--stats"]).is_ok());
        assert!(Cli::try_parse_from(["tmplay", "--probe", "--stats"]).is_err());
    }

    #[test]
    fn the_media_and_audio_crates_agree_on_the_output_format() {
        assert_eq!(media::SAMPLE_RATE, audio::SAMPLE_RATE);
        assert_eq!(usize::from(audio::CHANNELS), media::CHANNELS);
    }

    #[test]
    fn compression_names_its_payload() {
        let small = Size::new(800, 450);
        assert_eq!(CompressionArg::Off.label(small), "none");
        assert_eq!(CompressionArg::Fast.compression(small), Compression::Zlib { level: 1 });
        assert_eq!(CompressionArg::Best.compression(small), Compression::Zlib { level: 9 });
    }

    #[test]
    fn auto_deflates_a_small_frame_and_sends_a_large_one_raw() {
        let small = Size::new(800, 450);
        let large = Size::new(3200, 1800);
        assert_eq!(CompressionArg::Auto.compression(small), Compression::Zlib { level: 1 });
        assert_eq!(CompressionArg::Auto.compression(large), Compression::None);
        assert_eq!(CompressionArg::Auto.label(large), "none");
    }

    #[test]
    fn the_pixel_budget_defaults_to_a_megapixel_and_can_be_removed() {
        let default = Cli::try_parse_from(["tmplay", "clip.mp4"]).expect("a file cli");
        assert_eq!(default.max_pixels, 1_000_000);
        let unlimited = Cli::try_parse_from(["tmplay", "--demo", "--max-pixels", "0"]).expect("a demo cli");
        assert_eq!(unlimited.max_pixels, 0);
    }

    #[test]
    fn the_pixel_encoding_defaults_to_auto_and_resolves_against_the_probe() {
        let default = Cli::try_parse_from(["tmplay", "clip.mp4"]).expect("a file cli");
        assert_eq!(default.encode, EncodeArg::Auto);

        let no_png = Features::default();
        let with_png = Features {
            png_frames: true,
            ..Features::default()
        };
        assert_eq!(EncodeArg::Auto.resolve(&no_png), ImageEncoding::Rgb);
        assert_eq!(EncodeArg::Auto.resolve(&with_png), ImageEncoding::Png);
        assert_eq!(EncodeArg::Rgb.resolve(&with_png), ImageEncoding::Rgb);
        assert_eq!(EncodeArg::Png.resolve(&no_png), ImageEncoding::Png);

        let forced = Cli::try_parse_from(["tmplay", "clip.mp4", "--encode", "png"]).expect("a png cli");
        assert_eq!(forced.encode, EncodeArg::Png);
        assert!(Cli::try_parse_from(["tmplay", "clip.mp4", "--encode", "jpeg"]).is_err());
    }

    #[test]
    fn the_status_row_names_the_actual_payload() {
        let pixels = Size::new(800, 450);
        assert_eq!(
            encoding_label(ImageEncoding::Rgb, CompressionArg::Fast, pixels),
            "zlib-1"
        );
        assert_eq!(encoding_label(ImageEncoding::Png, CompressionArg::Fast, pixels), "png");
        assert_eq!(encoding_label(ImageEncoding::Png, CompressionArg::Off, pixels), "png");
    }

    #[test]
    fn a_flag_names_the_surface_it_asks_for() {
        assert_eq!(mode(true, false, true, true), Mode::Window);
        assert_eq!(mode(false, true, true, true), Mode::Terminal);
        assert_eq!(mode(false, true, false, false), Mode::Terminal);
    }

    #[test]
    fn the_terminal_wins_when_both_ends_are_one() {
        assert_eq!(mode(false, false, true, true), Mode::Terminal);
    }

    #[test]
    fn a_launch_without_a_terminal_opens_a_window_when_it_can() {
        assert_eq!(mode(false, false, false, true), Mode::Window);
    }

    #[test]
    fn a_launch_without_a_terminal_or_a_display_draws_where_it_cannot_draw() {
        // The caller reports "not a terminal" rather than hanging in a window
        // event loop that will never see a surface.
        assert_eq!(mode(false, false, false, false), Mode::Terminal);
    }

    #[test]
    fn gui_and_terminal_are_mutually_exclusive() {
        assert!(Cli::try_parse_from(["tmplay", "clip.mp4", "--gui", "--terminal"]).is_err());
        assert!(Cli::try_parse_from(["tmplay", "clip.mp4", "--gui", "--probe"]).is_err());
    }
}
