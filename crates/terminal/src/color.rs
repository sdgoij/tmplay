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

/// The xterm cube levels: `0` and `55 + 40 * n` for `n = 1..=5`.
const CUBE_LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];

/// The nearest xterm 256-colour index for `rgb`.
///
/// The cube is tried against the 24-step grey ramp and the closer of the two
/// wins, so a neutral pixel stays neutral instead of snapping to a cube corner.
pub fn index256(rgb: [u8; 3]) -> u8 {
    let component = |value: u8| -> u8 {
        match value {
            0..=47 => 0,
            48..=114 => 1,
            _ => ((u16::from(value) - 35) / 40).min(5) as u8,
        }
    };
    let (red, green, blue) = (component(rgb[0]), component(rgb[1]), component(rgb[2]));
    let cube = [
        CUBE_LEVELS[red as usize],
        CUBE_LEVELS[green as usize],
        CUBE_LEVELS[blue as usize],
    ];

    let average = (u16::from(rgb[0]) + u16::from(rgb[1]) + u16::from(rgb[2])) / 3;
    let grey_index = (average.saturating_sub(8) / 10).min(23) as u8;
    let grey_level = (8 + 10 * u16::from(grey_index)) as u8;
    let grey = [grey_level; 3];

    if distance(rgb, grey) < distance(rgb, cube) {
        232 + grey_index
    } else {
        16 + 36 * red + 6 * green + blue
    }
}

/// The xterm default 16-colour palette.
const ANSI16: [[u8; 3]; 16] = [
    [0, 0, 0],
    [205, 0, 0],
    [0, 205, 0],
    [205, 205, 0],
    [0, 0, 238],
    [205, 0, 205],
    [0, 205, 205],
    [229, 229, 229],
    [127, 127, 127],
    [255, 0, 0],
    [0, 255, 0],
    [255, 255, 0],
    [92, 92, 255],
    [255, 0, 255],
    [0, 255, 255],
    [255, 255, 255],
];

/// The nearest of the 16 ANSI palette entries for `rgb`.
pub fn index16(rgb: [u8; 3]) -> u8 {
    let mut best = 0u8;
    let mut best_distance = u32::MAX;
    for (index, candidate) in ANSI16.iter().enumerate() {
        let candidate_distance = distance(rgb, *candidate);
        if candidate_distance < best_distance {
            best_distance = candidate_distance;
            best = index as u8;
        }
    }
    best
}

fn distance(left: [u8; 3], right: [u8; 3]) -> u32 {
    left.iter()
        .zip(right)
        .map(|(a, b)| {
            let difference = i32::from(*a) - i32::from(b);
            (difference * difference) as u32
        })
        .sum()
}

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

    #[test]
    fn primary_colours_map_to_their_cube_entries() {
        assert_eq!(index256([0, 0, 0]), 16);
        assert_eq!(index256([255, 0, 0]), 196);
        assert_eq!(index256([0, 255, 0]), 46);
        assert_eq!(index256([0, 0, 255]), 21);
        assert_eq!(index256([255, 255, 255]), 231);
    }

    #[test]
    fn neutral_greys_use_the_grey_ramp() {
        assert_eq!(index256([128, 128, 128]), 244);
        assert_eq!(index256([8, 8, 8]), 232);
        assert_eq!(index256([238, 238, 238]), 255);
    }

    #[test]
    fn the_sixteen_palette_snaps_to_basic_and_bright_colours() {
        assert_eq!(index16([0, 0, 0]), 0);
        assert_eq!(index16([200, 0, 0]), 1);
        assert_eq!(index16([255, 0, 0]), 9);
        assert_eq!(index16([255, 255, 255]), 15);
        assert_eq!(index16([128, 128, 128]), 8);
    }
}
