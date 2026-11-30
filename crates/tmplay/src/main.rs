//! The `tmplay` binary.
//!
//! M2 ships the diagnostic `--probe` and the animated `--demo`; the media
//! pipeline adds the positional file in M3. The probe and demo share the same
//! terminal session, capability query and renderer the video path will use.

use std::fmt;
use std::io::{self, IsTerminal, Write};
use std::process::ExitCode;
use std::time::Instant;

use clap::{Parser, ValueEnum};
use frame::CellMetrics;
use kitty::Compression;
use player::demo;
use player::layout::{Layout, LayoutOptions, Scale};
use player::pacer::frame_time;
use player::renderer::KittyRenderer;
use player::status::Status;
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
    group = clap::ArgGroup::new("mode").required(true).args(["demo", "probe"])
)]
struct Cli {
    /// Render the animated test pattern.
    #[arg(long, conflicts_with = "probe")]
    demo: bool,

    /// Print terminal capabilities and exit.
    #[arg(long)]
    probe: bool,

    /// Maximum frame rate for the demo.
    #[arg(
        long,
        default_value_t = 30,
        value_parser = clap::value_parser!(u32).range(1..=240)
    )]
    fps: u32,

    /// Override the cell size, for example 10x20.
    #[arg(long, value_parser = parse_cell_size)]
    cell_size: Option<CellMetrics>,

    /// Stop the demo after this many frames.
    #[arg(
        long,
        requires = "demo",
        conflicts_with = "probe",
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    frames: Option<u64>,

    /// Do not reserve the last row for the status line.
    #[arg(long)]
    no_status: bool,

    /// Draw on the main screen instead of the alternate screen.
    #[arg(long)]
    no_alt_screen: bool,

    /// How the demo fills the video area.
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
    if cli.probe { run_probe() } else { run_demo(&cli) }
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
            elapsed: target,
            fps: cli.fps,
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
        Self::new(1, format!("I/O failed: {error}"))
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
    fn a_mode_is_required() {
        assert!(Cli::try_parse_from(["tmplay"]).is_err());
    }

    #[test]
    fn probe_and_demo_conflict() {
        assert!(Cli::try_parse_from(["tmplay", "--probe", "--demo"]).is_err());
    }

    #[test]
    fn a_frame_limit_requires_the_demo() {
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
    fn compression_names_its_payload() {
        assert_eq!(CompressionArg::Off.label(), "none");
        assert_eq!(CompressionArg::Fast.compression(), Compression::Zlib { level: 1 });
        assert_eq!(CompressionArg::Best.compression(), Compression::Zlib { level: 9 });
    }
}
