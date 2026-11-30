//! The `tmplay` binary.
//!
//! `tmplay file.mp4` plays a file without audio (M3). `--demo` renders the
//! test pattern and `--probe` prints the terminal's answers; all three share
//! the same session, capability query and renderer.

use std::fmt;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use clap::{Parser, ValueEnum};
use frame::CellMetrics;
use kitty::Compression;
use media::{FrameRate, MediaError, VideoDecoder};
use player::Clock;
use player::demo;
use player::layout::{Layout, LayoutOptions, Scale};
use player::pacer::{Decision, decide, frame_time};
use player::renderer::KittyRenderer;
use player::status::{Status, sanitise};
use terminal::TerminalSize;
use terminal::capabilities::Protocol;
use terminal::input::{InputEvent, InputParser, InputReader, Key};
use terminal::probe::{MAX_PROBE_TIMEOUT, probe};
use terminal::session::{Options as SessionOptions, RawMode, Session, install_panic_hook, size as terminal_size};

#[derive(Debug, Parser)]
#[command(
    name = "tmplay",
    version,
    about = "Play media in a terminal with the kitty graphics protocol",
    group = clap::ArgGroup::new("mode").required(true).args(["demo", "probe", "file"])
)]
struct Cli {
    /// The media file to play.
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
    #[arg(long, value_parser = parse_cell_size)]
    cell_size: Option<CellMetrics>,

    /// Start at this position, as seconds or HH:MM:SS.
    #[arg(
        long,
        conflicts_with_all = ["demo", "probe"],
        value_parser = parse_position
    )]
    start: Option<Duration>,

    /// Restart at the beginning when the file ends.
    #[arg(long = "loop", conflicts_with_all = ["demo", "probe"])]
    r#loop: bool,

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
    #[arg(long)]
    no_alt_screen: bool,

    /// How the picture fills the video area.
    #[arg(long, value_enum, default_value_t = ScaleArg::Fit)]
    scale: ScaleArg,

    /// The kitty payload compression.
    #[arg(long, value_enum, default_value_t = CompressionArg::Fast)]
    compress: CompressionArg,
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
    Off,
    Fast,
    Best,
}

impl CompressionArg {
    fn compression(self) -> Compression {
        match self {
            Self::Off => Compression::None,
            Self::Fast => Compression::Zlib { level: 1 },
            Self::Best => Compression::Zlib { level: 9 },
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Off => "none",
            Self::Fast => "zlib-1",
            Self::Best => "zlib-9",
        }
    }
}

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
        return run_probe();
    }
    if cli.demo {
        return run_demo(&cli);
    }
    if let Some(file) = cli.file.clone() {
        return run_file(&cli, &file);
    }
    Err(Failure::new(2, "no file to play"))
}

fn run_probe() -> Result<(), Failure> {
    require_terminal()?;
    let fallback = terminal_size()?;
    let raw = RawMode::enable()?;
    let reader = InputReader::spawn()?;
    let result = probe(
        &mut io::stdout(),
        |timeout| reader.recv_timeout(timeout),
        fallback,
        MAX_PROBE_TIMEOUT,
    )?;
    drop(raw);

    print!("{}", result.summary());
    println!("ffmpeg: {}", media::version());
    io::stdout().flush()?;
    Ok(())
}

fn run_demo(cli: &Cli) -> Result<(), Failure> {
    require_terminal()?;
    let fallback = terminal_size()?;

    let raw = RawMode::enable()?;
    let reader = InputReader::spawn()?;
    let probed = probe(
        &mut io::stdout(),
        |timeout| reader.recv_timeout(timeout),
        fallback,
        MAX_PROBE_TIMEOUT,
    )?;
    drop(raw);

    if probed.capabilities.protocol != Protocol::Kitty {
        return Err(Failure::unsupported());
    }

    let mut parser = InputParser::new();
    if parser.feed(&probed.input).into_iter().any(is_quit) {
        return Ok(());
    }

    let cell = cli
        .cell_size
        .or_else(|| probed.capabilities.cell_metrics())
        .unwrap_or(CellMetrics::FALLBACK);
    let source = frame::Size::new(16, 9);
    let options = LayoutOptions::new(!cli.no_status, cli.scale.into());
    let terminal = TerminalSize::cells(fallback.columns, fallback.rows);
    let mut layout = Layout::compute(terminal, cell, source, options)
        .ok_or_else(|| Failure::new(1, "the terminal is too small to draw a frame"))?;

    let _session = Session::enter(SessionOptions {
        alternate_screen: !cli.no_alt_screen,
    })?;
    install_panic_hook();

    let compression = cli.compress.compression();
    let mut renderer = KittyRenderer::new(io::stdout(), compression)?;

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
            if let Some(new_layout) = Layout::compute(resized, cell, source, options) {
                renderer.clear()?;
                layout = new_layout;
            }
        }

        let frame = demo::frame(layout.image_pixels, index)?;
        renderer.render(&frame, &layout)?;

        let status = Status {
            label: "demo".to_owned(),
            elapsed: target,
            duration: None,
            fps: cli.fps,
            paused: false,
            protocol: "kitty",
            compression: cli.compress.label(),
            size: layout.image_pixels,
        };
        renderer.status(&layout, &status.line())?;

        index = index.saturating_add(1);
        if cli.frames.is_some_and(|limit| index >= limit) {
            break;
        }
    }

    renderer.clear()?;
    Ok(())
}

/// How long an input poll may block before the loop re-checks the clock.
const INPUT_POLL: Duration = Duration::from_millis(50);
/// One left or right arrow moves the clock by this much.
const SEEK_STEP: i64 = 5;

fn run_file(cli: &Cli, path: &Path) -> Result<(), Failure> {
    require_terminal()?;
    let fallback = terminal_size()?;

    let mut decoder = VideoDecoder::open(path)?;
    let info = decoder.info();
    let source = frame::Size::new(info.width, info.height);

    let raw = RawMode::enable()?;
    let reader = InputReader::spawn()?;
    let probed = probe(
        &mut io::stdout(),
        |timeout| reader.recv_timeout(timeout),
        fallback,
        MAX_PROBE_TIMEOUT,
    )?;
    drop(raw);

    if probed.capabilities.protocol != Protocol::Kitty {
        return Err(Failure::unsupported());
    }

    let mut parser = InputParser::new();
    if parser.feed(&probed.input).into_iter().any(is_quit) {
        return Ok(());
    }

    let cell = cli
        .cell_size
        .or_else(|| probed.capabilities.cell_metrics())
        .unwrap_or(CellMetrics::FALLBACK);
    let options = LayoutOptions::new(!cli.no_status, cli.scale.into());
    let terminal = TerminalSize::cells(fallback.columns, fallback.rows);
    let layout = Layout::compute(terminal, cell, source, options)
        .ok_or_else(|| Failure::new(1, "the terminal is too small to draw a frame"))?;
    decoder.set_target(layout.image_pixels)?;

    let label = path
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_else(|| path.to_string_lossy());
    let presentation = Presentation {
        info,
        layout,
        label: sanitise(&label),
    };

    let _session = Session::enter(SessionOptions {
        alternate_screen: !cli.no_alt_screen,
    })?;
    install_panic_hook();

    let mut renderer = KittyRenderer::new(io::stdout(), cli.compress.compression())?;
    let played = play(cli, &mut decoder, &presentation, &reader, &mut parser, &mut renderer);
    let cleared = renderer.clear();
    played?;
    cleared?;
    Ok(())
}

/// The parts of a file playback that do not change while it runs.
struct Presentation {
    info: media::MediaInfo,
    layout: Layout,
    label: String,
}

fn play(
    cli: &Cli,
    decoder: &mut VideoDecoder,
    presentation: &Presentation,
    reader: &InputReader,
    parser: &mut InputParser,
    renderer: &mut KittyRenderer<io::Stdout>,
) -> Result<(), Failure> {
    let info = presentation.info;
    let layout = presentation.layout;
    let rate = info.frame_rate.unwrap_or(FrameRate::FALLBACK);
    let interval = rate.interval();
    let cap = Duration::from_nanos(1_000_000_000 / u64::from(cli.fps));
    let status_fps = rate.fps().min(cli.fps);

    let origin = Instant::now();
    let mut clock = Clock::new();
    let mut paused = false;
    let mut first = true;
    let mut pending: Option<media::VideoFrame> = None;
    let mut last_shown: Option<Duration> = None;
    let mut seek_to = cli.start;

    let status_line = |elapsed: Duration, paused: bool| {
        Status {
            label: presentation.label.clone(),
            elapsed,
            duration: info.duration,
            fps: status_fps,
            paused,
            protocol: "kitty",
            compression: cli.compress.label(),
            size: layout.image_pixels,
        }
        .line()
    };

    loop {
        if let Some(target) = seek_to.take() {
            let target = clamp_position(target, info.duration);
            decoder.seek(target)?;
            clock.set(target, origin.elapsed());
            first = false;
            pending = None;
            last_shown = None;
        }

        if paused {
            if let Some(bytes) = reader.recv_timeout(INPUT_POLL) {
                let performed = action(parser, &bytes);
                let before = paused;
                if apply(
                    performed,
                    &mut paused,
                    &mut seek_to,
                    &mut clock,
                    origin.elapsed(),
                    info.duration,
                ) {
                    break;
                }
                if paused != before {
                    renderer.status(&layout, &status_line(clock.now(origin.elapsed()), paused))?;
                }
            }
            continue;
        }

        if pending.is_none() {
            match decoder.next_frame()? {
                Some(frame) => pending = Some(frame),
                None => {
                    if cli.r#loop {
                        seek_to = Some(Duration::ZERO);
                        continue;
                    }
                    break;
                }
            }
        }

        let Some(frame) = pending.take() else {
            continue;
        };
        let due = Duration::from_nanos(frame.pts_nanos);
        if first {
            clock.set(due, origin.elapsed());
            first = false;
        }

        if let Some(last) = last_shown
            && due < last.saturating_add(cap)
        {
            continue;
        }

        match decide(clock.now(origin.elapsed()), due, interval) {
            Decision::Drop => {}
            Decision::Show => {
                renderer.render(&frame.image, &layout)?;
                renderer.status(&layout, &status_line(due, paused))?;
                last_shown = Some(due);
            }
            Decision::Wait(wait) => {
                pending = Some(frame);
                let timeout = wait.min(INPUT_POLL);
                if let Some(bytes) = reader.recv_timeout(timeout) {
                    let performed = action(parser, &bytes);
                    let before = paused;
                    if apply(
                        performed,
                        &mut paused,
                        &mut seek_to,
                        &mut clock,
                        origin.elapsed(),
                        info.duration,
                    ) {
                        break;
                    }
                    if paused != before {
                        renderer.status(&layout, &status_line(clock.now(origin.elapsed()), paused))?;
                    }
                }
            }
        }
    }

    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    None,
    Quit,
    TogglePause,
    Seek(i64),
}

fn action(parser: &mut InputParser, bytes: &[u8]) -> Action {
    let mut result = Action::None;
    for event in parser.feed(bytes) {
        let InputEvent::Key(key) = event;
        match key {
            Key::Char('q') | Key::Escape | Key::CtrlC => return Action::Quit,
            Key::Char(' ') => result = Action::TogglePause,
            Key::Left => result = Action::Seek(-SEEK_STEP),
            Key::Right => result = Action::Seek(SEEK_STEP),
            _ => {}
        }
    }
    result
}

/// Applies one key; returns `true` when the player must quit.
fn apply(
    performed: Action,
    paused: &mut bool,
    seek_to: &mut Option<Duration>,
    clock: &mut Clock,
    wall: Duration,
    duration: Option<Duration>,
) -> bool {
    match performed {
        Action::Quit => return true,
        Action::TogglePause => {
            *paused = !*paused;
            if *paused {
                clock.pause(wall);
            } else {
                clock.resume(wall);
            }
        }
        Action::Seek(seconds) => {
            let position = clock.now(wall);
            let step = Duration::from_secs(seconds.unsigned_abs());
            let target = if seconds < 0 {
                position.saturating_sub(step)
            } else {
                position.saturating_add(step)
            };
            *seek_to = Some(clamp_position(target, duration));
        }
        Action::None => {}
    }
    false
}

fn clamp_position(position: Duration, duration: Option<Duration>) -> Duration {
    duration.map_or(position, |end| position.min(end))
}

fn require_terminal() -> Result<(), Failure> {
    if io::stdin().is_terminal() && io::stdout().is_terminal() {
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

    fn unsupported() -> Self {
        Self::new(
            3,
            "the kitty graphics protocol was not confirmed; try kitty, Ghostty or WezTerm, or run --probe",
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
            MediaError::Open { .. } | MediaError::NoVideoStream { .. } => 5,
            MediaError::CodecUnavailable { .. } | MediaError::Decoder { .. } | MediaError::Decode { .. } => 4,
            MediaError::Init { .. }
            | MediaError::Seek { .. }
            | MediaError::TargetMissing
            | MediaError::EmptyTarget
            | MediaError::Geometry { .. }
            | MediaError::Surface { .. }
            | MediaError::Image(_) => 1,
        };
        Self::new(code, error.to_string())
    }
}

// A test may `expect` with a message; production code may not.
#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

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
    }

    #[test]
    fn a_mode_is_required() {
        assert!(Cli::try_parse_from(["tmplay"]).is_err());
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
        assert_eq!(action(&mut parser, b"\x1b[D"), Action::Seek(-SEEK_STEP));
        assert_eq!(action(&mut parser, b"\x1b[C"), Action::Seek(SEEK_STEP));
    }

    #[test]
    fn compression_names_its_payload() {
        assert_eq!(CompressionArg::Off.label(), "none");
        assert_eq!(CompressionArg::Fast.compression(), Compression::Zlib { level: 1 });
        assert_eq!(CompressionArg::Best.compression(), Compression::Zlib { level: 9 });
    }
}
