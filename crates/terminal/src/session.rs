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
        terminal::enable_raw_mode().map_err(SessionError::Io)?;
        Ok(Self { active: true })
    }

    pub fn disable(&mut self) -> io::Result<()> {
        if !self.active {
            return Ok(());
        }
        self.active = false;
        terminal::disable_raw_mode()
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
            return Err(SessionError::Io(error));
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
    let (columns, rows) = terminal::size().map_err(SessionError::Io)?;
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
}
