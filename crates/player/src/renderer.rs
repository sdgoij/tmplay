//! Writes one RGB24 frame at a time with the kitty graphics protocol.
//!
//! The renderer owns the image id and the placement id. It moves the cursor to
//! the layout's origin before every transmission because the status row (or a
//! resize) may have moved it; `C=1` then keeps the cursor anchored while the
//! image is placed.

use std::io::{self, Write};

use frame::{Frame as PixelFrame, PixelFormat};
use kitty::{Compression, Encoder, Format, Frame, ImageId, Placement, PlacementId, Quiet};

use crate::layout::Layout;

pub struct KittyRenderer<W: Write> {
    writer: W,
    encoder: Encoder,
    image: ImageId,
    placement: PlacementId,
    compression: Compression,
    shown: bool,
}

impl<W: Write> KittyRenderer<W> {
    pub fn new(writer: W, compression: Compression) -> Result<Self, kitty::EncodeError> {
        let mut encoder = Encoder::new();
        let image = encoder.allocate();
        let placement = PlacementId::new(1)?;
        Ok(Self {
            writer,
            encoder,
            image,
            placement,
            compression,
            shown: false,
        })
    }

    /// Sends `frame`, which must match the layout's pixel size.
    pub fn render(&mut self, frame: &PixelFrame, layout: &Layout) -> io::Result<()> {
        if frame.format() != PixelFormat::Rgb24 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the kitty renderer needs an RGB24 frame",
            ));
        }
        if frame.size() != layout.image_pixels {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "frame is {}x{}, layout expects {}x{}",
                    frame.size().width,
                    frame.size().height,
                    layout.image_pixels.width,
                    layout.image_pixels.height
                ),
            ));
        }

        let (row, column) = layout.cursor();
        write!(self.writer, "\x1b[{row};{column}H")?;

        let image = Frame::new(frame.size().width, frame.size().height, Format::Rgb24, frame.data());
        let placement = Placement::new()
            .with_id(self.placement)
            .cells(layout.image_cells.columns, layout.image_cells.rows)
            .stay()
            .transient();

        let bytes = self
            .encoder
            .transmit_and_display(self.image, image, placement, self.compression, Quiet::SuppressAll)
            .map_err(io::Error::other)?;

        self.writer.write_all(&bytes)?;
        self.writer.flush()?;
        self.shown = true;
        Ok(())
    }

    /// Writes the status row, truncated to the terminal width.
    pub fn status(&mut self, layout: &Layout, text: &str) -> io::Result<()> {
        let Some((row, column)) = layout.status_cursor() else {
            return Ok(());
        };
        write!(self.writer, "\x1b[{row};{column}H\x1b[2K")?;
        let text = truncate(text, layout.terminal.columns);
        self.writer.write_all(text.as_bytes())?;
        self.writer.flush()
    }

    /// Deletes the image and frees its data. Safe to call more than once.
    pub fn clear(&mut self) -> io::Result<()> {
        if !self.shown {
            return Ok(());
        }
        let bytes = self.encoder.delete(self.image, true, Quiet::SuppressAll);
        self.writer.write_all(&bytes)?;
        self.writer.flush()?;
        self.shown = false;
        Ok(())
    }
}

impl<W: Write> Drop for KittyRenderer<W> {
    fn drop(&mut self) {
        // `Drop` has no error channel; the session teardown follows and the
        // alternate screen clears images on its own in the normal path.
        let _ = self.clear();
    }
}

fn truncate(text: &str, columns: u32) -> &str {
    let limit = columns as usize;
    let end = text
        .char_indices()
        .nth(limit)
        .map(|(index, _)| index)
        .unwrap_or(text.len());
    &text[..end]
}

// A test may `expect` with a message; production code may not.
#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use frame::{CellMetrics, Size};
    use terminal::TerminalSize;

    use super::*;
    use crate::layout::{LayoutOptions, Scale};

    fn layout() -> Layout {
        Layout::compute(
            TerminalSize::cells(80, 24),
            CellMetrics::new(10, 20),
            Size::new(1920, 1080),
            LayoutOptions::new(true, Scale::Fit),
        )
        .expect("a layout")
    }

    fn frame(layout: &Layout) -> PixelFrame {
        PixelFrame::filled(layout.image_pixels, PixelFormat::Rgb24, [10, 20, 30, 255]).expect("a frame")
    }

    #[test]
    fn a_frame_is_placed_with_the_layout_geometry() {
        let layout = layout();
        let mut writer = Vec::new();
        {
            let mut renderer = KittyRenderer::new(&mut writer, Compression::None).expect("a renderer");
            renderer.render(&frame(&layout), &layout).expect("a rendered frame");
        }

        let text = String::from_utf8_lossy(&writer);
        assert!(text.starts_with("\x1b[1;1H"));
        assert!(text.contains("a=T,f=24,s=800,v=450"));
        assert!(text.contains("i=1,p=1,c=80,r=23,C=1,N=1"));
        assert!(text.contains("q=2"));
    }

    #[test]
    fn every_frame_returns_the_cursor_to_the_origin_first() {
        let layout = layout();
        let mut writer = Vec::new();
        {
            let mut renderer = KittyRenderer::new(&mut writer, Compression::None).expect("a renderer");
            renderer.render(&frame(&layout), &layout).expect("a frame");
            renderer.render(&frame(&layout), &layout).expect("a frame");
        }

        let text = String::from_utf8_lossy(&writer);
        assert_eq!(text.matches("\x1b[1;1H").count(), 2);
        assert_eq!(text.matches("a=T").count(), 2);
    }

    #[test]
    fn the_status_row_is_cleared_and_written() {
        let layout = layout();
        let mut writer = Vec::new();
        {
            let mut renderer = KittyRenderer::new(&mut writer, Compression::None).expect("a renderer");
            renderer.status(&layout, "hello").expect("a status");
        }

        assert_eq!(String::from_utf8_lossy(&writer), "\x1b[24;1H\x1b[2Khello");
    }

    #[test]
    fn a_status_line_is_truncated_to_the_terminal_width() {
        let layout = layout();
        let mut writer = Vec::new();
        let text = "x".repeat(100);
        {
            let mut renderer = KittyRenderer::new(&mut writer, Compression::None).expect("a renderer");
            renderer.status(&layout, &text).expect("a status");
        }

        let output = String::from_utf8_lossy(&writer);
        assert!(output.ends_with(&"x".repeat(80)));
        assert!(!output.contains(&"x".repeat(81)));
    }

    #[test]
    fn clearing_deletes_the_image_and_frees_its_data() {
        let layout = layout();
        let mut writer = Vec::new();
        {
            let mut renderer = KittyRenderer::new(&mut writer, Compression::None).expect("a renderer");
            renderer.render(&frame(&layout), &layout).expect("a frame");
            renderer.clear().expect("a clear");
        }

        assert!(String::from_utf8_lossy(&writer).ends_with("\x1b_Ga=d,d=I,i=1,q=2\x1b\\"));
    }

    #[test]
    fn a_frame_of_the_wrong_size_is_refused() {
        let layout = layout();
        let mut writer = Vec::new();
        let mut renderer = KittyRenderer::new(&mut writer, Compression::None).expect("a renderer");
        let wrong = PixelFrame::filled(Size::new(10, 10), PixelFormat::Rgb24, [0, 0, 0, 255]).expect("a frame");

        let error = renderer.render(&wrong, &layout).expect_err("a size error");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn a_frame_that_is_not_rgb24_is_refused() {
        let layout = layout();
        let mut writer = Vec::new();
        let mut renderer = KittyRenderer::new(&mut writer, Compression::None).expect("a renderer");
        let wrong = PixelFrame::filled(layout.image_pixels, PixelFormat::Rgba32, [0, 0, 0, 255]).expect("a frame");

        let error = renderer.render(&wrong, &layout).expect_err("a format error");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }
}
