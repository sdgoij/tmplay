//! Where the image goes, in cells and pixels.
//!
//! The layout is the one place that turns a terminal size and a source aspect
//! into the rectangle the renderer places. The status row is reserved before
//! the image is fitted, so the picture never overlaps the text.

use frame::{CellMetrics, Grid, Size};
use terminal::TerminalSize;

/// How the source fills the video area.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Scale {
    /// Preserve the aspect ratio and letterbox.
    #[default]
    Fit,
    /// Fill the area, changing the aspect ratio.
    Stretch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LayoutOptions {
    pub status_row: bool,
    pub scale: Scale,
    /// The most pixels the image may have, or zero for no limit.
    ///
    /// The placement still covers the whole cell rectangle; the terminal scales
    /// the smaller image up, so a cap trades sharpness for a bounded decode,
    /// encode and payload size. A terminal that sizes up faster than the frame
    /// budget can encode is the reason it exists.
    pub max_pixels: u64,
}

impl LayoutOptions {
    pub fn new(status_row: bool, scale: Scale) -> Self {
        Self {
            status_row,
            scale,
            max_pixels: 0,
        }
    }

    pub const fn with_max_pixels(mut self, max_pixels: u64) -> Self {
        self.max_pixels = max_pixels;
        self
    }
}

/// The resolved geometry for one terminal size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    pub terminal: TerminalSize,
    pub cell: CellMetrics,
    /// The cells available to the image, status row excluded.
    pub video_area: Grid,
    /// The cells the image is placed in.
    pub image_cells: Grid,
    /// The pixels the decoder or demo must produce.
    pub image_pixels: Size,
    /// The image's top-left cell, 0-based.
    pub origin: Grid,
    /// The status row, 0-based, when one is reserved.
    pub status_row: Option<u32>,
}

impl Layout {
    pub fn compute(terminal: TerminalSize, cell: CellMetrics, source: Size, options: LayoutOptions) -> Option<Self> {
        if terminal.is_empty() || cell.is_zero() || source.is_empty() {
            return None;
        }

        let status = options.status_row && terminal.rows > 1;
        let video_rows = if status { terminal.rows - 1 } else { terminal.rows };
        if video_rows == 0 || terminal.columns == 0 {
            return None;
        }

        let video_area = Grid::new(terminal.columns, video_rows);
        let area_pixels = Size::new(
            terminal.columns.saturating_mul(cell.width),
            video_rows.saturating_mul(cell.height),
        );
        if area_pixels.is_empty() {
            return None;
        }
        // Cap the pixels the decoder produces; the cells keep the full area, so
        // the terminal upscales rather than showing a smaller picture.
        let area_pixels = frame::cap_pixels(area_pixels, options.max_pixels);

        let (image_cells, image_pixels) = match options.scale {
            Scale::Fit => {
                let rect = frame::fit(source, area_pixels, frame::Fit::Contain);
                (
                    frame::fit_cells(source, video_area, cell),
                    Size::new(rect.width, rect.height),
                )
            }
            Scale::Stretch => (video_area, area_pixels),
        };
        if image_cells.is_empty() || image_pixels.is_empty() {
            return None;
        }

        let origin = Grid::new(
            (terminal.columns - image_cells.columns) / 2,
            (video_rows - image_cells.rows) / 2,
        );

        Some(Self {
            terminal,
            cell,
            video_area,
            image_cells,
            image_pixels,
            origin,
            status_row: status.then_some(terminal.rows - 1),
        })
    }

    /// The 1-based `(row, column)` for `CSI row ; column H`.
    pub fn cursor(self) -> (u32, u32) {
        (self.origin.rows + 1, self.origin.columns + 1)
    }

    /// The 1-based `(row, column)` of the status row, when one exists.
    pub fn status_cursor(self) -> Option<(u32, u32)> {
        self.status_row.map(|row| (row + 1, 1))
    }
}

// A test may `expect` with a message; production code may not.
#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    fn terminal() -> TerminalSize {
        TerminalSize::cells(80, 24)
    }

    fn cell() -> CellMetrics {
        CellMetrics::new(10, 20)
    }

    #[test]
    fn a_wide_source_fits_the_status_row_excluded_area() {
        let layout = Layout::compute(
            terminal(),
            cell(),
            Size::new(1920, 1080),
            LayoutOptions::new(true, Scale::Fit),
        )
        .expect("a layout");

        assert_eq!(layout.video_area, Grid::new(80, 23));
        assert_eq!(layout.image_pixels, Size::new(800, 450));
        assert_eq!(layout.image_cells, Grid::new(80, 23));
        assert_eq!(layout.origin, Grid::new(0, 0));
        assert_eq!(layout.status_row, Some(23));
        assert_eq!(layout.cursor(), (1, 1));
        assert_eq!(layout.status_cursor(), Some((24, 1)));
    }

    #[test]
    fn a_tall_source_is_centred_horizontally() {
        let layout = Layout::compute(
            terminal(),
            cell(),
            Size::new(1080, 1920),
            LayoutOptions::new(true, Scale::Fit),
        )
        .expect("a layout");

        assert_eq!(layout.image_cells.columns, 26);
        assert_eq!(layout.image_cells.rows, 23);
        assert_eq!(layout.origin, Grid::new(27, 0));
        assert_eq!(layout.cursor(), (1, 28));
    }

    #[test]
    fn no_status_row_gives_the_image_the_whole_terminal() {
        let layout = Layout::compute(
            terminal(),
            cell(),
            Size::new(1920, 1080),
            LayoutOptions::new(false, Scale::Fit),
        )
        .expect("a layout");

        assert_eq!(layout.video_area, Grid::new(80, 24));
        assert_eq!(layout.image_cells, Grid::new(80, 23));
        assert_eq!(layout.origin, Grid::new(0, 0));
        assert_eq!(layout.status_row, None);
        assert_eq!(layout.status_cursor(), None);
    }

    #[test]
    fn stretch_uses_the_whole_video_area() {
        let layout = Layout::compute(
            terminal(),
            cell(),
            Size::new(1080, 1920),
            LayoutOptions::new(true, Scale::Stretch),
        )
        .expect("a layout");

        assert_eq!(layout.image_cells, Grid::new(80, 23));
        assert_eq!(layout.image_pixels, Size::new(800, 460));
        assert_eq!(layout.origin, Grid::new(0, 0));
    }

    #[test]
    fn a_single_row_cannot_reserve_a_status_row() {
        let layout = Layout::compute(
            TerminalSize::cells(10, 1),
            CellMetrics::new(10, 20),
            Size::new(16, 9),
            LayoutOptions::new(true, Scale::Fit),
        )
        .expect("a layout");

        assert_eq!(layout.status_row, None);
        assert_eq!(layout.video_area.rows, 1);
    }

    #[test]
    fn a_pixel_budget_shrinks_the_image_but_not_the_cells() {
        let full = Layout::compute(
            TerminalSize::cells(320, 100),
            cell(),
            Size::new(1920, 1080),
            LayoutOptions::new(true, Scale::Fit),
        )
        .expect("a layout");
        let capped = Layout::compute(
            TerminalSize::cells(320, 100),
            cell(),
            Size::new(1920, 1080),
            LayoutOptions::new(true, Scale::Fit).with_max_pixels(1_000_000),
        )
        .expect("a layout");

        assert!(capped.image_pixels.area() <= 1_000_000);
        assert!(full.image_pixels.area() > 1_000_000);
        assert_eq!(capped.image_cells, full.image_cells, "the placement keeps its cells");
        assert_eq!(capped.origin, full.origin);
    }

    #[test]
    fn zero_geometry_has_no_layout() {
        assert_eq!(
            Layout::compute(
                TerminalSize::cells(0, 24),
                cell(),
                Size::new(16, 9),
                LayoutOptions::default()
            ),
            None
        );
        assert_eq!(
            Layout::compute(
                terminal(),
                CellMetrics::new(0, 0),
                Size::new(16, 9),
                LayoutOptions::default()
            ),
            None
        );
        assert_eq!(
            Layout::compute(terminal(), cell(), Size::ZERO, LayoutOptions::default()),
            None
        );
    }
}
