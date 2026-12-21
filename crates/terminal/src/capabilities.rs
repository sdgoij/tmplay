//! What the terminal answered, and what that means for the player.

use frame::CellMetrics;
use kitty::SUPPORT_ID as KITTY_SUPPORT_ID;

use crate::reply::{KittyReply, Reply};
use crate::size::TerminalSize;

/// The support query's image id.
pub const SUPPORT_QUERY_ID: u32 = KITTY_SUPPORT_ID;
/// The feature query for `a=T` plus placeholders and the cursor policy.
pub const FEATURE_TRANSMIT_ID: u32 = 32;
/// The feature query for animation-frame loading (`e=f`).
pub const FEATURE_FRAMES_ID: u32 = 33;
/// The feature query for animation control (`e=a`).
pub const FEATURE_CONTROL_ID: u32 = 34;
/// The feature query for frame composition (`e=c`).
pub const FEATURE_COMPOSE_ID: u32 = 35;
/// The feature query for PNG transmission (`f=100`).
pub const FEATURE_PNG_ID: u32 = 36;

/// The renderer the terminal can host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Protocol {
    /// No graphics protocol was confirmed.
    #[default]
    None,
    /// The kitty graphics protocol answered the support query.
    Kitty,
    /// Primary device attributes advertised sixel graphics (parameter `4`)
    /// and kitty was not confirmed.
    Sixel,
}

impl std::fmt::Display for Protocol {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::None => write!(formatter, "none"),
            Self::Kitty => write!(formatter, "kitty"),
            Self::Sixel => write!(formatter, "sixel"),
        }
    }
}

/// The protocol features a feature query confirmed. `false` means "not
/// confirmed", not "known absent": an old terminal may not answer feature
/// queries at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Features {
    pub transmit_and_display: bool,
    pub placeholders: bool,
    pub no_cursor_move: bool,
    pub animation_frames: bool,
    pub animation_control: bool,
    pub animation_compose: bool,
    /// `f=100`: the terminal decodes a PNG payload.
    pub png_frames: bool,
}

/// Where the cell and pixel sizes came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SizeSource {
    /// `CSI 14 t`: the text area in pixels.
    CsiTextArea,
    /// `CSI 16 t`: one cell in pixels.
    CsiCell,
    /// `CSI 18 t`: the text area in cells.
    CsiGrid,
    /// `crossterm` / `TIOCGWINSZ` / the documented default.
    #[default]
    Fallback,
}

/// The result of a capability probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Capabilities {
    pub protocol: Protocol,
    /// Whether sixel is confirmed independently of the selected protocol.
    pub sixel_confirmed: bool,
    pub features: Features,
    pub size: TerminalSize,
    pub cell: Option<CellMetrics>,
    pub size_source: SizeSource,
}

impl Capabilities {
    /// Folds the replies into a decision. The support reply counts only when it
    /// arrives before primary device attributes; that ordering is the
    /// specification's test for a terminal that silently ignores the query.
    pub fn from_replies(replies: &[Reply], fallback: TerminalSize) -> Self {
        let mut capabilities = Self {
            protocol: Protocol::None,
            sixel_confirmed: false,
            features: Features::default(),
            size: fallback,
            cell: None,
            size_source: SizeSource::Fallback,
        };
        let mut device_attributes = false;
        let mut kitty_supported = false;
        let mut sixel_supported = false;
        let mut graphics_attributes = false;
        let mut open_console_da1 = false;

        for reply in replies {
            match reply {
                Reply::Kitty(kitty) => match kitty.id {
                    SUPPORT_QUERY_ID => {
                        if !device_attributes && kitty.status == "OK" {
                            kitty_supported = true;
                        }
                    }
                    FEATURE_TRANSMIT_ID => {
                        let ok = kitty.status == "OK";
                        capabilities.features.transmit_and_display = ok && has(kitty, 'e', "T");
                        capabilities.features.placeholders = ok && has(kitty, 'U', "1");
                        capabilities.features.no_cursor_move = ok && has(kitty, 'C', "1");
                    }
                    FEATURE_FRAMES_ID => {
                        capabilities.features.animation_frames = kitty.status == "OK" && has(kitty, 'e', "f");
                    }
                    FEATURE_CONTROL_ID => {
                        capabilities.features.animation_control = kitty.status == "OK" && has(kitty, 'e', "a");
                    }
                    FEATURE_COMPOSE_ID => {
                        capabilities.features.animation_compose = kitty.status == "OK" && has(kitty, 'e', "c");
                    }
                    FEATURE_PNG_ID => {
                        capabilities.features.png_frames = kitty.status == "OK" && has(kitty, 'f', "100");
                    }
                    _ => {}
                },
                Reply::DeviceAttributes(parameters) => {
                    device_attributes = true;
                    sixel_supported = parameters.contains(&4);
                    // ConPTY's OpenConsole answers DA1 with `?61;4c` whether
                    // or not the client (xterm.js without its image addon,
                    // for example) can render sixel. A real terminal reports
                    // its own parameter list; for this fallback shape the
                    // XTSMGRAPHICS answer decides.
                    open_console_da1 = parameters.as_slice() == [61, 4];
                }
                Reply::GraphicsAttributes(parameters) => {
                    graphics_attributes = parameters.get(1) == Some(&0);
                }
                Reply::TextAreaPixels(size) => {
                    capabilities.size.pixels = Some(*size);
                    capabilities.size_source = SizeSource::CsiTextArea;
                }
                Reply::CellPixels(size) => {
                    capabilities.cell = Some(CellMetrics::new(size.width, size.height));
                    if capabilities.size_source == SizeSource::Fallback {
                        capabilities.size_source = SizeSource::CsiCell;
                    }
                }
                Reply::TextAreaCells { columns, rows } => {
                    capabilities.size.columns = *columns;
                    capabilities.size.rows = *rows;
                    if capabilities.size_source == SizeSource::Fallback {
                        capabilities.size_source = SizeSource::CsiGrid;
                    }
                }
            }
        }

        let sixel_confirmed = sixel_supported && (graphics_attributes || !open_console_da1);
        capabilities.sixel_confirmed = sixel_confirmed;
        if kitty_supported {
            capabilities.protocol = Protocol::Kitty;
        } else if sixel_confirmed {
            capabilities.protocol = Protocol::Sixel;
        }
        capabilities
    }

    /// The cell metrics to use: the explicit `CSI 16 t` answer first, then the
    /// division of the text area by the cell grid.
    pub fn cell_metrics(self) -> Option<CellMetrics> {
        self.cell.or_else(|| self.size.cell_metrics())
    }
}

fn has(reply: &KittyReply, key: char, value: &str) -> bool {
    reply
        .keys
        .iter()
        .any(|(candidate, candidate_value)| *candidate == key && candidate_value == value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kitty(id: u32, status: &str, keys: &[(char, &str)]) -> Reply {
        Reply::Kitty(KittyReply {
            id,
            placement_id: None,
            status: status.to_owned(),
            keys: keys.iter().map(|(key, value)| (*key, (*value).to_owned())).collect(),
        })
    }

    fn fallback() -> TerminalSize {
        TerminalSize::cells(80, 24)
    }

    #[test]
    fn support_before_device_attributes_selects_kitty() {
        let replies = [kitty(SUPPORT_QUERY_ID, "OK", &[]), Reply::DeviceAttributes(vec![62])];
        let capabilities = Capabilities::from_replies(&replies, fallback());
        assert_eq!(capabilities.protocol, Protocol::Kitty);
    }

    #[test]
    fn device_attributes_alone_do_not_select_kitty() {
        let replies = [Reply::DeviceAttributes(vec![62])];
        let capabilities = Capabilities::from_replies(&replies, fallback());
        assert_eq!(capabilities.protocol, Protocol::None);
    }

    #[test]
    fn device_attributes_with_parameter_four_select_sixel() {
        let replies = [Reply::DeviceAttributes(vec![1, 4, 62])];
        let capabilities = Capabilities::from_replies(&replies, fallback());
        assert_eq!(capabilities.protocol, Protocol::Sixel);
    }

    #[test]
    fn open_console_da1_alone_does_not_select_sixel() {
        let replies = [Reply::DeviceAttributes(vec![61, 4])];
        let capabilities = Capabilities::from_replies(&replies, fallback());
        assert_eq!(capabilities.protocol, Protocol::None);
    }

    #[test]
    fn open_console_da1_with_a_graphics_answer_selects_sixel() {
        let replies = [
            Reply::GraphicsAttributes(vec![1, 0, 4096]),
            Reply::DeviceAttributes(vec![61, 4]),
        ];
        let capabilities = Capabilities::from_replies(&replies, fallback());
        assert_eq!(capabilities.protocol, Protocol::Sixel);
    }

    #[test]
    fn a_failed_graphics_answer_does_not_confirm_sixel() {
        let replies = [
            Reply::GraphicsAttributes(vec![1, 2]),
            Reply::DeviceAttributes(vec![61, 4]),
        ];
        let capabilities = Capabilities::from_replies(&replies, fallback());
        assert_eq!(capabilities.protocol, Protocol::None);
    }

    #[test]
    fn kitty_still_wins_over_sixel() {
        let replies = [
            kitty(SUPPORT_QUERY_ID, "OK", &[]),
            Reply::DeviceAttributes(vec![1, 4, 62]),
        ];
        let capabilities = Capabilities::from_replies(&replies, fallback());
        assert_eq!(capabilities.protocol, Protocol::Kitty);
        assert!(capabilities.sixel_confirmed);
    }

    #[test]
    fn a_support_reply_after_device_attributes_does_not_count() {
        let replies = [Reply::DeviceAttributes(vec![62]), kitty(SUPPORT_QUERY_ID, "OK", &[])];
        let capabilities = Capabilities::from_replies(&replies, fallback());
        assert_eq!(capabilities.protocol, Protocol::None);
    }

    #[test]
    fn a_failed_support_reply_does_not_count() {
        let replies = [
            kitty(SUPPORT_QUERY_ID, "ENOENT:no", &[]),
            Reply::DeviceAttributes(vec![62]),
        ];
        let capabilities = Capabilities::from_replies(&replies, fallback());
        assert_eq!(capabilities.protocol, Protocol::None);
    }

    #[test]
    fn the_transmit_feature_sets_placeholders_and_the_cursor_policy() {
        let replies = [kitty(FEATURE_TRANSMIT_ID, "OK", &[('e', "T"), ('U', "1"), ('C', "1")])];
        let capabilities = Capabilities::from_replies(&replies, fallback());
        assert!(capabilities.features.transmit_and_display);
        assert!(capabilities.features.placeholders);
        assert!(capabilities.features.no_cursor_move);
    }

    #[test]
    fn an_error_reply_clears_the_feature() {
        let replies = [kitty(FEATURE_TRANSMIT_ID, "EINVAL:no", &[('e', "T")])];
        let capabilities = Capabilities::from_replies(&replies, fallback());
        assert!(!capabilities.features.transmit_and_display);
    }

    #[test]
    fn the_png_feature_reports_f_100_support() {
        let replies = [kitty(FEATURE_PNG_ID, "OK", &[('e', "T"), ('f', "100")])];
        let capabilities = Capabilities::from_replies(&replies, fallback());
        assert!(capabilities.features.png_frames);

        let unsupported = [kitty(FEATURE_PNG_ID, "EINVAL:no", &[('e', "T"), ('f', "100")])];
        let capabilities = Capabilities::from_replies(&unsupported, fallback());
        assert!(!capabilities.features.png_frames);
    }

    #[test]
    fn the_animation_features_are_reported_separately() {
        let replies = [
            kitty(FEATURE_FRAMES_ID, "OK", &[('e', "f")]),
            kitty(FEATURE_CONTROL_ID, "OK", &[('e', "a")]),
            kitty(FEATURE_COMPOSE_ID, "OK", &[('e', "c")]),
        ];
        let capabilities = Capabilities::from_replies(&replies, fallback());
        assert!(capabilities.features.animation_frames);
        assert!(capabilities.features.animation_control);
        assert!(capabilities.features.animation_compose);
    }

    #[test]
    fn the_pixel_and_grid_replies_fill_the_size() {
        let replies = [
            Reply::TextAreaCells { columns: 100, rows: 40 },
            Reply::TextAreaPixels(frame::Size::new(1000, 800)),
        ];
        let capabilities = Capabilities::from_replies(&replies, fallback());
        assert_eq!(capabilities.size.columns, 100);
        assert_eq!(capabilities.size.rows, 40);
        assert_eq!(capabilities.size.pixels, Some(frame::Size::new(1000, 800)));
        assert_eq!(capabilities.size_source, SizeSource::CsiTextArea);
        assert_eq!(capabilities.cell_metrics(), Some(CellMetrics::new(10, 20)));
    }

    #[test]
    fn an_explicit_cell_reply_wins_over_dividing_the_text_area() {
        let replies = [
            Reply::TextAreaPixels(frame::Size::new(1000, 800)),
            Reply::CellPixels(frame::Size::new(12, 22)),
        ];
        let capabilities = Capabilities::from_replies(&replies, fallback());
        assert_eq!(capabilities.cell_metrics(), Some(CellMetrics::new(12, 22)));
    }

    #[test]
    fn the_fallback_keeps_its_pixels_and_source() {
        let fallback = TerminalSize::cells(80, 24).with_pixels(frame::Size::new(800, 480));
        let capabilities = Capabilities::from_replies(&[], fallback);
        assert_eq!(capabilities.size_source, SizeSource::Fallback);
        assert_eq!(capabilities.cell_metrics(), Some(CellMetrics::new(10, 20)));
    }
}
