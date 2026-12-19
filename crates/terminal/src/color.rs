//! Terminal colour depth and palette quantisation.
//!
//! The kitty graphics path carries truecolor pixels in its payload. The
//! half-block renderer writes SGR sequences instead, and a terminal that does
//! not parse 24-bit SGR (`38;2` / `48;2`) ignores the colour parameters and
//! draws the blocks in its default foreground and background. [`Depth::detect`]
//! picks a palette those terminals understand; `--color` overrides it.

use std::fmt;

/// How many colours the half-block renderer's SGR may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Depth {
    /// 24-bit `38;2;r;g;b` / `48;2;r;g;b`.
    #[default]
    TrueColor,
    /// 256-colour `38;5;n` / `48;5;n`.
    Ansi256,
    /// The 16 ANSI palette entries (`30`–`37`/`90`–`97`, `40`–`47`/`100`–`107`).
    Ansi16,
}

impl fmt::Display for Depth {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TrueColor => write!(formatter, "truecolor"),
            Self::Ansi256 => write!(formatter, "256"),
            Self::Ansi16 => write!(formatter, "16"),
        }
    }
}

impl Depth {
    /// Reads the environment once.
    pub fn detect() -> Self {
        Self::detect_from(|name| std::env::var(name).ok())
    }

    /// Pure form for tests: `get` returns the value of an environment variable.
    pub fn detect_from(get: impl Fn(&str) -> Option<String>) -> Self {
        let lower = |name: &str| get(name).map(|value| value.to_ascii_lowercase());

        if lower("COLORTERM").is_some_and(|value| value.contains("truecolor") || value.contains("24bit")) {
            return Self::TrueColor;
        }
        if get("WT_SESSION").is_some()
            || get("WEZTERM_EXECUTABLE").is_some()
            || get("KITTY_WINDOW_ID").is_some()
            || get("ITERM_SESSION_ID").is_some()
            || get("KONSOLE_VERSION").is_some()
            || get("VTE_VERSION")
                .and_then(|value| value.parse::<u32>().ok())
                .is_some_and(|version| version >= 3600)
        {
            return Self::TrueColor;
        }
        if let Some(program) = lower("TERM_PROGRAM")
            && matches!(
                program.as_str(),
                "iterm.app"
                    | "wezterm"
                    | "vscode"
                    | "ghostty"
                    | "hyper"
                    | "tabby"
                    | "apple_terminal"
                    | "windows_terminal"
                    | "mintty"
                    | "warpterminal"
                    | "rio"
            )
        {
            return Self::TrueColor;
        }

        let term = lower("TERM").unwrap_or_default();
        if term.contains("truecolor")
            || term.contains("direct")
            || term.contains("24bit")
            || term.contains("kitty")
            || term.contains("wezterm")
            || term.contains("alacritty")
            || term.contains("ghostty")
            || term.contains("foot")
            || term.contains("contour")
            || term.contains("terminology")
            || term.contains("rio")
        {
            return Self::TrueColor;
        }
        if term.contains("256color") || term.contains("256") {
            return Self::Ansi256;
        }
        Self::Ansi16
    }
}

/// Palette quantisation lives in `frame`, beside the pixel types it
/// quantises. Re-exported here so the half-block renderer keeps one import
/// path; `sixel` uses `frame` directly, so the encoder stays a leaf.
pub use frame::{index16, index256};

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_owned())
        }
    }

    #[test]
    fn colorterm_truecolor_selects_truecolor() {
        assert_eq!(Depth::detect_from(env(&[("COLORTERM", "truecolor")])), Depth::TrueColor);
        assert_eq!(Depth::detect_from(env(&[("COLORTERM", "24bit")])), Depth::TrueColor);
    }

    #[test]
    fn known_terminal_programs_select_truecolor() {
        for program in ["Apple_Terminal", "iTerm.app", "WezTerm", "vscode", "Windows_Terminal"] {
            assert_eq!(
                Depth::detect_from(env(&[("TERM_PROGRAM", program)])),
                Depth::TrueColor,
                "{program}"
            );
        }
    }

    #[test]
    fn terminal_markers_select_truecolor() {
        assert_eq!(Depth::detect_from(env(&[("WT_SESSION", "x")])), Depth::TrueColor);
        assert_eq!(
            Depth::detect_from(env(&[("KONSOLE_VERSION", "230800")])),
            Depth::TrueColor
        );
        assert_eq!(Depth::detect_from(env(&[("VTE_VERSION", "7603")])), Depth::TrueColor);
        assert_eq!(Depth::detect_from(env(&[("TERM", "xterm-kitty")])), Depth::TrueColor);
        assert_eq!(Depth::detect_from(env(&[("TERM", "xterm-direct")])), Depth::TrueColor);
        assert_eq!(Depth::detect_from(env(&[("TERM", "alacritty")])), Depth::TrueColor);
    }

    #[test]
    fn a_256_colour_term_selects_the_256_palette() {
        assert_eq!(Depth::detect_from(env(&[("TERM", "xterm-256color")])), Depth::Ansi256);
        assert_eq!(Depth::detect_from(env(&[("TERM", "screen-256color")])), Depth::Ansi256);
        assert_eq!(
            Depth::detect_from(env(&[("TERM", "rxvt-unicode-256color")])),
            Depth::Ansi256
        );
    }

    #[test]
    fn a_basic_term_selects_the_16_palette() {
        assert_eq!(Depth::detect_from(env(&[("TERM", "linux")])), Depth::Ansi16);
        assert_eq!(Depth::detect_from(env(&[("TERM", "vt100")])), Depth::Ansi16);
        assert_eq!(Depth::detect_from(env(&[("TERM", "xterm")])), Depth::Ansi16);
        assert_eq!(Depth::detect_from(env(&[])), Depth::Ansi16);
    }

    #[test]
    fn an_old_vte_stays_on_a_smaller_palette() {
        assert_eq!(
            Depth::detect_from(env(&[("VTE_VERSION", "3000"), ("TERM", "xterm-256color")])),
            Depth::Ansi256
        );
    }
}
