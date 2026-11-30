//! The terminal's cell and pixel dimensions.

use frame::CellMetrics;

/// A terminal rectangle in cells, with the text area's pixel size when the
/// terminal reports one.
///
/// `pixels` is the whole text area, not one cell; `cell_metrics` derives the
/// cell. A terminal that answers only `CSI 18 t` has no pixel size here and the
/// player falls back to `--cell-size` or the documented default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TerminalSize {
    pub columns: u32,
    pub rows: u32,
    pub pixels: Option<frame::Size>,
}

impl TerminalSize {
    pub const fn cells(columns: u32, rows: u32) -> Self {
        Self {
            columns,
            rows,
            pixels: None,
        }
    }

    pub const fn with_pixels(mut self, pixels: frame::Size) -> Self {
        self.pixels = Some(pixels);
        self
    }

    pub const fn is_empty(self) -> bool {
        self.columns == 0 || self.rows == 0
    }

    /// One cell in pixels, rounded up so a fractional cell still has room for
    /// its last pixel.
    pub fn cell_metrics(self) -> Option<CellMetrics> {
        let pixels = self.pixels?;
        if self.columns == 0 || self.rows == 0 {
            return None;
        }
        Some(CellMetrics::new(
            pixels.width.div_ceil(self.columns),
            pixels.height.div_ceil(self.rows),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pixel_area_divides_into_cells() {
        let size = TerminalSize::cells(80, 24).with_pixels(frame::Size::new(800, 480));
        assert_eq!(size.cell_metrics(), Some(CellMetrics::new(10, 20)));
    }

    #[test]
    fn a_fractional_cell_rounds_up() {
        let size = TerminalSize::cells(3, 2).with_pixels(frame::Size::new(10, 5));
        assert_eq!(size.cell_metrics(), Some(CellMetrics::new(4, 3)));
    }

    #[test]
    fn no_pixels_means_no_cell_metrics() {
        assert_eq!(TerminalSize::cells(80, 24).cell_metrics(), None);
    }

    #[test]
    fn zero_cells_mean_no_cell_metrics() {
        let size = TerminalSize::cells(0, 24).with_pixels(frame::Size::new(800, 480));
        assert_eq!(size.cell_metrics(), None);
        assert!(size.is_empty());
    }
}
