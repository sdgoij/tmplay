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
use terminal::probe::{MAX_PROBE_TIMEOUT, probe};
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
    let tmux = std::env::var_os("TMUX").is_some();

    let result = probe(
        &mut stdout,
        |timeout| reader.recv_timeout(timeout),
        fallback,
        MAX_PROBE_TIMEOUT,
        tmux,
    )?;

    drop(raw);
    print!("{}", result.summary());
    if tmux {
        println!("tmux: yes; the graphics queries are wrapped for passthrough");
    }
    println!("color: {}", terminal::Depth::detect());
    Ok(())
}
