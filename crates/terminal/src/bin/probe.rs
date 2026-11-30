//! A diagnostic probe: print what the terminal answers, then exit.
//!
//! Run it in the terminal you want to test:
//!
//! ```sh
//! cargo run -p terminal --bin probe
//! ```

use std::error::Error;
use std::io::{self, IsTerminal};
use std::process::ExitCode;

use terminal::input::InputReader;
use terminal::probe::{MAX_PROBE_TIMEOUT, ProbeResult, probe};
use terminal::session::{RawMode, size};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("probe: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(Box::new(io::Error::other("probe needs a terminal on stdin and stdout")));
    }

    let fallback = size()?;
    let raw = RawMode::enable()?;
    let reader = InputReader::spawn()?;
    let mut stdout = io::stdout();

    let result = probe(
        &mut stdout,
        |timeout| reader.recv_timeout(timeout),
        fallback,
        MAX_PROBE_TIMEOUT,
    )?;

    drop(raw);
    print_result(&result);
    Ok(())
}

fn print_result(result: &ProbeResult) {
    let capabilities = &result.capabilities;
    let features = &capabilities.features;

    println!("protocol: {}", capabilities.protocol);
    println!(
        "features: transmit={} placeholders={} no-cursor-move={} animation={}/{}/{}",
        features.transmit_and_display,
        features.placeholders,
        features.no_cursor_move,
        features.animation_frames,
        features.animation_control,
        features.animation_compose,
    );
    println!("size: {}x{} cells", capabilities.size.columns, capabilities.size.rows);
    if let Some(pixels) = capabilities.size.pixels {
        println!("pixels: {}x{}", pixels.width, pixels.height);
    }
    if let Some(cell) = capabilities.cell_metrics() {
        println!("cell: {}x{} px", cell.width, cell.height);
    }
    println!("size source: {:?}", capabilities.size_source);

    if !result.input.is_empty() {
        println!("pending input: {} bytes", result.input.len());
    }
}
