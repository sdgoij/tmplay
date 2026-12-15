//! Raw mode and the alternate screen, with a guard that restores them.

use std::fmt;
use std::io::{self, IsTerminal, Write};
use std::panic;
use std::sync::Once;

use crossterm::terminal;

use crate::size::TerminalSize;

/// Enter the alternate screen, hide the cursor, clear and home.
pub const ENTER_ALTERNATE: &[u8] = b"\x1b[?1049h\x1b[?25l\x1b[2J\x1b[H";
/// Show the cursor and leave the alternate screen.
pub const LEAVE_ALTERNATE: &[u8] = b"\x1b[?25h\x1b[?1049l";
/// The main-screen variant: hide the cursor, clear and home.
pub const ENTER_MAIN: &[u8] = b"\x1b[?25l\x1b[2J\x1b[H";
/// The main-screen teardown: show the cursor, leave the screen alone.
pub const LEAVE_MAIN: &[u8] = b"\x1b[?25h";

#[derive(Debug)]
pub enum SessionError {
    /// Stdin or stdout is a pipe. Writing APC bytes into a log is not a
    /// recoverable state.
    NotATerminal,
    Io(io::Error),
}

impl fmt::Display for SessionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotATerminal => write!(formatter, "tmplay needs a terminal on stdin and stdout"),
            Self::Io(error) => write!(formatter, "terminal I/O failed: {error}"),
        }
    }
}

impl std::error::Error for SessionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::NotATerminal => None,
        }
    }
}

impl From<io::Error> for SessionError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Windows console input mode.
///
/// crossterm 0.29's raw mode clears line, echo and processed input but leaves
/// `ENABLE_VIRTUAL_TERMINAL_INPUT` unset. Without that bit the console gives a
/// byte reader only keys that have a character: arrows and function keys are
/// delivered as key records that `ReadFile` never returns. With it, `ReadFile`
/// receives the `CSI` sequences [`InputParser`](crate::input::InputParser)
/// already understands.
#[cfg(windows)]
mod console {
    use std::io;
    use std::sync::atomic::{AtomicU32, Ordering};

    use crossterm_winapi::{ConsoleMode, Handle, HandleType};

    /// `ENABLE_VIRTUAL_TERMINAL_INPUT` from `wincon.h`.
    pub const ENABLE_VIRTUAL_TERMINAL_INPUT: u32 = 0x0200;
    const NONE: u32 = u32::MAX;

    /// The mode from before raw mode. A process-wide slot so the panic hook
    /// restores the console even when the normal guard never runs.
    static SAVED: AtomicU32 = AtomicU32::new(NONE);

    pub const fn with_vt_input(mode: u32) -> u32 {
        mode | ENABLE_VIRTUAL_TERMINAL_INPUT
    }

    /// Remembers the mode the console had before raw mode. Call it before
    /// crossterm changes the mode, so the saved mode is the console's original
    /// one.
    pub fn save() -> io::Result<()> {
        let console = ConsoleMode::from(Handle::new(HandleType::InputHandle)?);
        let mode = console.mode()?;
        // The first enable owns the saved mode; a nested enable keeps the
        // outer one, which is the mode a restore must return to.
        if SAVED.load(Ordering::Relaxed) == NONE {
            SAVED.store(mode, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Adds the VT-input bit to the current (already raw) mode.
    ///
    /// This runs after crossterm's raw mode on purpose. Some consoles report a
    /// legacy mode with `ECHO_INPUT` set and `LINE_INPUT` clear; crossterm
    /// clears both, while adding the VT bit to the original combination makes
    /// `SetConsoleMode` fail with `ERROR_INVALID_PARAMETER` (os error 87).
    pub fn add_vt_input() -> io::Result<()> {
        let console = ConsoleMode::from(Handle::new(HandleType::InputHandle)?);
        let mode = console.mode()?;
        console.set_mode(with_vt_input(mode))
    }

    /// Puts the saved mode back, dropping the VT-input bit with it.
    pub fn restore() {
        let saved = SAVED.swap(NONE, Ordering::Relaxed);
        if saved == NONE {
            return;
        }
        if let Ok(handle) = Handle::new(HandleType::InputHandle) {
            // Best effort: the caller is leaving raw mode either way.
            let _ = ConsoleMode::from(handle).set_mode(saved);
        }
    }
}

/// Enables raw mode, and on Windows the VT-input bit with it, as one step so a
/// failure leaves neither half applied.
#[cfg(windows)]
fn enable_raw() -> Result<(), SessionError> {
    console::save().map_err(|error| context("save console mode", error))?;
    if let Err(error) = terminal::enable_raw_mode() {
        console::restore();
        return Err(SessionError::Io(context("enable raw mode", error)));
    }
    if let Err(error) = console::add_vt_input() {
        if error.kind() == io::ErrorKind::InvalidInput || error.raw_os_error() == Some(87) {
            // A console that refuses the VT-input bit can still play with
            // crossterm's raw mode; the arrow keys will not arrive as CSI
            // sequences, but character keys still work.
            eprintln!("tmplay: this console refused virtual-terminal input ({error}); arrow keys may not work");
            return Ok(());
        }
        let _ = terminal::disable_raw_mode();
        console::restore();
        return Err(SessionError::Io(context("enable VT input", error)));
    }
    Ok(())
}

/// Adds the step to an I/O error while keeping its kind, so a failure says
/// which console call was refused.
fn context(step: &str, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{step}: {error}"))
}

#[cfg(not(windows))]
fn enable_raw() -> Result<(), SessionError> {
    terminal::enable_raw_mode().map_err(|error| SessionError::Io(context("enable raw mode", error)))
}

/// Raw mode without the alternate screen. The probe uses this because it only
/// needs to read replies without echo.
#[derive(Debug)]
pub struct RawMode {
    active: bool,
}

impl RawMode {
    pub fn enable() -> Result<Self, SessionError> {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return Err(SessionError::NotATerminal);
        }
        enable_raw()?;
        Ok(Self { active: true })
    }

    pub fn disable(&mut self) -> io::Result<()> {
        if !self.active {
            return Ok(());
        }
        self.active = false;
        let result = terminal::disable_raw_mode();
        #[cfg(windows)]
        console::restore();
        result
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        // `Drop` has no error channel; the process is leaving raw mode either
        // way, and a failure here cannot be reported usefully.
        let _ = self.disable();
    }
}

/// How much of the screen the player borrows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    pub alternate_screen: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self { alternate_screen: true }
    }
}

/// The owned terminal session. Dropping it restores the cursor, the screen and
/// the tty mode, in that order.
#[derive(Debug)]
pub struct Session {
    raw: RawMode,
    alternate_screen: bool,
}

impl Session {
    /// Enables raw mode and enters the chosen screen.
    pub fn enter(options: Options) -> Result<Self, SessionError> {
        let raw = RawMode::enable()?;
        let bytes = if options.alternate_screen {
            ENTER_ALTERNATE
        } else {
            ENTER_MAIN
        };
        let mut stdout = io::stdout();
        if let Err(error) = stdout.write_all(bytes).and_then(|_| stdout.flush()) {
            drop(raw);
            return Err(SessionError::Io(context("enter screen", error)));
        }
        Ok(Self {
            raw,
            alternate_screen: options.alternate_screen,
        })
    }

    /// Restores the screen now instead of at drop. The normal path is to drop
    /// the session.
    pub fn leave(mut self) {
        self.finish();
    }

    fn finish(&mut self) {
        if !self.raw.active {
            return;
        }
        let bytes = if self.alternate_screen {
            LEAVE_ALTERNATE
        } else {
            LEAVE_MAIN
        };
        let mut stdout = io::stdout();
        // Best effort: `Drop` and a leaving process cannot report an error.
        let _ = stdout.write_all(bytes).and_then(|_| stdout.flush());
        let _ = self.raw.disable();
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.finish();
    }
}

/// The current text-area size in cells. Pixel fields stay empty until the probe
/// answers `CSI 14 t` or `CSI 16 t`.
pub fn size() -> Result<TerminalSize, SessionError> {
    let (columns, rows) = terminal::size().map_err(|error| context("terminal size", error))?;
    Ok(TerminalSize::cells(columns.into(), rows.into()))
}

/// Installs a one-time panic hook that restores the terminal before the
/// previous hook prints. Call it after [`Session::enter`].
pub fn install_panic_hook() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let previous = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            let mut stdout = io::stdout();
            // The process is already unwinding; nothing here can report.
            let _ = stdout.write_all(LEAVE_ALTERNATE);
            let _ = stdout.flush();
            let _ = terminal::disable_raw_mode();
            #[cfg(windows)]
            console::restore();
            previous(info);
        }));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_alternate_screen_sequence_is_exact() {
        assert_eq!(ENTER_ALTERNATE, b"\x1b[?1049h\x1b[?25l\x1b[2J\x1b[H");
        assert_eq!(LEAVE_ALTERNATE, b"\x1b[?25h\x1b[?1049l");
    }

    #[test]
    fn the_main_screen_sequence_leaves_the_screen_alone() {
        assert_eq!(ENTER_MAIN, b"\x1b[?25l\x1b[2J\x1b[H");
        assert_eq!(LEAVE_MAIN, b"\x1b[?25h");
    }

    #[test]
    fn the_default_session_uses_the_alternate_screen() {
        assert!(Options::default().alternate_screen);
    }

    #[test]
    fn a_non_terminal_is_named() {
        assert_eq!(
            SessionError::NotATerminal.to_string(),
            "tmplay needs a terminal on stdin and stdout"
        );
    }

    #[cfg(windows)]
    #[test]
    fn the_vt_input_bit_is_added_without_clearing_another() {
        use super::console::{ENABLE_VIRTUAL_TERMINAL_INPUT, with_vt_input};

        assert_eq!(with_vt_input(0), ENABLE_VIRTUAL_TERMINAL_INPUT);
        assert_eq!(with_vt_input(0x0080), ENABLE_VIRTUAL_TERMINAL_INPUT | 0x0080);
        assert_eq!(
            with_vt_input(ENABLE_VIRTUAL_TERMINAL_INPUT),
            ENABLE_VIRTUAL_TERMINAL_INPUT
        );
    }

    #[test]
    fn an_io_failure_keeps_its_step_and_kind() {
        let error = context("enable raw mode", io::Error::new(io::ErrorKind::InvalidInput, "boom"));
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(error.to_string(), "enable raw mode: boom");
    }
}
