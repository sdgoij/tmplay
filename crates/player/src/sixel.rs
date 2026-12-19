//! The sixel fallback renderer.
//!
//! A terminal that advertises sixel graphics (DA1 parameter `4`) but not the
//! kitty protocol gets a true pixel bitmap instead of half blocks: the
//! renderer moves the cursor to the layout's origin and writes one `ESC P q`
//! DCS per frame, built by the pure [`sixel`] crate. There is no delete
//! command in sixel, so `clear` blanks the image's cell rectangle with
//! spaces and the next frame overwrites the picture from the cursor.
//!
//! Like the half-block renderer, this one writes through the writer thread
//! that owns the terminal directly: encoding is a single pass over the
//! frame, so there is no drain thread to overlap it with yet.

use std::fmt::Write as _;
use std::io::{self, Write};
use std::time::{Duration, Instant};

use frame::{CellMetrics, Frame as PixelFrame, Grid, PixelFormat, Size};
use terminal::TerminalSize;

use crate::layout::{Layout, LayoutOptions};
use crate::renderer::{CLEAR_SCREEN, Surface, append_panel, count, write_overlay, write_status};
use crate::stats::RenderStats;

/// The layout the sixel renderer needs.
///
/// The ordinary layout against the measured cell metrics, with the pixel
/// height rounded to a multiple of one six-pixel band: rounding up would
/// exceed the fitted height, so the height rounds down instead, and a
/// height below one band keeps its fitted size (the encoder pads the last
/// band with off-pixels). The width and the cell rectangle are unchanged;
/// the terminal draws the bands at the cell aspect from the origin.
pub fn layout(terminal: TerminalSize, cell: CellMetrics, source: Size, options: LayoutOptions) -> Option<Layout> {
    let mut layout = Layout::compute(terminal, cell, source, options)?;
    layout.image_pixels.height = band_height(layout.image_pixels.height);
    Some(layout)
}

/// The height rounded to a multiple of [`sixel::BAND_HEIGHT`], never above
/// the fitted height and never emptied by the rounding.
fn band_height(height: u32) -> u32 {
    if height == 0 {
        return 0;
    }
    let rounded = height.div_ceil(sixel::BAND_HEIGHT) * sixel::BAND_HEIGHT;
    let rounded = if rounded > height {
        height - height % sixel::BAND_HEIGHT
    } else {
        rounded
    };
    if rounded == 0 { height } else { rounded }
}

pub struct SixelRenderer<W: Write> {
    writer: W,
    /// The origin and cells of the last picture, so `clear` blanks exactly
    /// those cells.
    shown: Option<(Grid, Grid)>,
    /// The encoded DCS, refilled in place every frame.
    encoded: Vec<u8>,
    /// Whether the DCS is wrapped in tmux's passthrough.
    tmux: bool,
    /// The tmux-wrapped DCS, when the renderer is inside tmux.
    wrapped: Vec<u8>,
    /// The cursor-move sequence, formatted once per geometry.
    cursor: String,
    bytes: u64,
    encode: Duration,
    write: Duration,
    frames: u64,
    /// The panel rows last drawn, so `clear` and `overlay` can erase them.
    panel_layout: Option<Layout>,
}

impl<W: Write> SixelRenderer<W> {
    /// `tmux` wraps every DCS in tmux's passthrough (ADR 007); the cursor and
    /// status writes are plain text and go through unchanged.
    pub fn new(writer: W, tmux: bool) -> Self {
        Self {
            writer,
            shown: None,
            tmux,
            encoded: Vec::new(),
            wrapped: Vec::new(),
            cursor: String::new(),
            bytes: 0,
            encode: Duration::ZERO,
            write: Duration::ZERO,
            frames: 0,
            panel_layout: None,
        }
    }

    /// Writes the panel rows and remembers their layout so `clear` erases them.
    pub fn panel(&mut self, layout: &Layout, lines: &[&str]) -> io::Result<()> {
        let mut out = String::new();
        if let Some(old) = self.panel_layout
            && old != *layout
        {
            append_panel(&mut out, &old, &[]);
        }
        if layout.panel_rows > 0 {
            self.panel_layout = Some(*layout);
            append_panel(&mut out, layout, lines);
        } else {
            self.panel_layout = None;
        }
        if out.is_empty() {
            return Ok(());
        }
        let writing = Instant::now();
        self.writer.write_all(out.as_bytes())?;
        self.writer.flush()?;
        self.write = self.write.saturating_add(writing.elapsed());
        self.bytes = self.bytes.saturating_add(count(out.len()));
        Ok(())
    }
}

impl<W: Write> Surface for SixelRenderer<W> {
    fn render(&mut self, frame: &PixelFrame, layout: &Layout) -> io::Result<()> {
        if frame.format() != PixelFormat::Rgb24 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the sixel renderer needs an RGB24 frame",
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

        // `encode_into` appends: the buffer is reused between frames, so the
        // previous frame's DCS must be dropped before the next one is built.
        self.encoded.clear();
        let started = Instant::now();
        sixel::encode_into(&mut self.encoded, frame).map_err(io::Error::other)?;
        self.encode = self.encode.saturating_add(started.elapsed());

        let payload: &[u8] = if self.tmux {
            kitty::passthrough_into(&mut self.wrapped, &self.encoded);
            &self.wrapped
        } else {
            &self.encoded
        };

        self.cursor.clear();
        // Writing to a String cannot fail.
        let _ = write!(self.cursor, "\x1b[{row};{column}H");
        let writing = Instant::now();
        self.writer.write_all(self.cursor.as_bytes())?;
        self.writer.write_all(payload)?;
        self.writer.flush()?;
        self.write = self.write.saturating_add(writing.elapsed());
        self.bytes = self
            .bytes
            .saturating_add(count(self.cursor.len()).saturating_add(count(payload.len())));
        self.shown = Some((layout.origin, layout.image_cells));
        self.frames = self.frames.saturating_add(1);
        Ok(())
    }

    fn status(&mut self, layout: &Layout, text: &str) -> io::Result<()> {
        write_status(&mut self.writer, layout, text)
    }

    fn clear(&mut self) -> io::Result<()> {
        let mut out = String::new();
        if let Some((origin, cells)) = self.shown.take() {
            out.push_str("\x1b[0m");
            for line in 0..cells.rows {
                let _ = write!(out, "\x1b[{};{}H", origin.rows + 1 + line, origin.columns + 1);
                for _ in 0..cells.columns {
                    out.push(' ');
                }
            }
            out.push_str("\x1b[0m");
        }
        if let Some(layout) = self.panel_layout.take() {
            append_panel(&mut out, &layout, &[]);
        }
        if out.is_empty() {
            return Ok(());
        }
        let writing = Instant::now();
        self.writer.write_all(out.as_bytes())?;
        self.writer.flush()?;
        self.write = self.write.saturating_add(writing.elapsed());
        self.bytes = self.bytes.saturating_add(count(out.len()));
        Ok(())
    }

    fn reset(&mut self) -> io::Result<()> {
        self.clear()?;
        let writing = Instant::now();
        self.writer.write_all(CLEAR_SCREEN)?;
        self.writer.flush()?;
        self.write = self.write.saturating_add(writing.elapsed());
        self.bytes = self.bytes.saturating_add(count(CLEAR_SCREEN.len()));
        Ok(())
    }

    fn overlay(&mut self, layout: &Layout, lines: &[&str]) -> io::Result<()> {
        if let Some(panel_layout) = self.panel_layout.take() {
            let mut out = String::new();
            append_panel(&mut out, &panel_layout, &[]);
            if !out.is_empty() {
                self.writer.write_all(out.as_bytes())?;
                self.writer.flush()?;
            }
        }
        self.shown = None;
        write_overlay(&mut self.writer, layout, lines)
    }

    fn panel(&mut self, layout: &Layout, lines: &[&str]) -> io::Result<()> {
        SixelRenderer::panel(self, layout, lines)
    }

    fn stats(&self) -> RenderStats {
        RenderStats {
            bytes: self.bytes,
            encode: self.encode,
            write: self.write,
            frames: self.frames,
        }
    }
}

impl<W: Write> Drop for SixelRenderer<W> {
    fn drop(&mut self) {
        // A panic path has no other chance to erase the picture.
        let _ = Surface::clear(self);
    }
}

#[cfg(test)]
// A test may `expect` with a message; production code may not.
#[allow(clippy::expect_used)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;
    use crate::Scale;
    use frame::Frame as PixelFrame;

    #[derive(Clone, Default)]
    struct Recorder(Rc<RefCell<Vec<u8>>>);

    impl std::io::Write for Recorder {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(buffer);
            Ok(buffer.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Recorder {
        fn len(&self) -> usize {
            self.0.borrow().len()
        }
        fn clear(&self) {
            self.0.borrow_mut().clear();
        }
        fn bytes(&self) -> Vec<u8> {
            self.0.borrow().clone()
        }
    }

    fn example() -> Layout {
        super::layout(
            TerminalSize::cells(2, 2),
            CellMetrics::new(10, 20),
            Size::new(16, 9),
            LayoutOptions::new(false, Scale::Fit),
        )
        .expect("a sixel layout")
    }

    fn frame() -> PixelFrame {
        // 20x6: one band, a red row over green rows, so two registers appear.
        let mut data = Vec::new();
        for _ in 0..20 {
            data.extend_from_slice(&[255, 0, 0]);
        }
        for _ in 0..5 * 20 {
            data.extend_from_slice(&[0, 255, 0]);
        }
        PixelFrame::new(Size::new(20, 6), PixelFormat::Rgb24, data).expect("a frame")
    }

    #[test]
    fn the_layout_rounds_the_pixel_height_to_a_band() {
        // 80x24 at 10x20 cells, 16:9 source: 800x450 fitted, already a band.
        let fitted = super::layout(
            TerminalSize::cells(80, 24),
            CellMetrics::new(10, 20),
            Size::new(16, 9),
            LayoutOptions::new(true, Scale::Fit),
        )
        .expect("a layout");
        assert_eq!(fitted.image_pixels.height % 6, 0);

        // Stretch fills 80x23 cells at 10x20: 800x460, rounded down to 456.
        let stretched = super::layout(
            TerminalSize::cells(80, 24),
            CellMetrics::new(10, 20),
            Size::new(16, 9),
            LayoutOptions::new(true, Scale::Stretch),
        )
        .expect("a stretched layout");
        assert_eq!(stretched.image_pixels, Size::new(800, 456));
    }

    #[test]
    fn a_frame_is_moved_to_the_origin_and_encoded_as_one_dcs() {
        let sink = Recorder::default();
        let mut renderer = SixelRenderer::new(sink.clone(), false);
        renderer.render(&frame(), &example()).expect("a frame");
        let bytes = sink.bytes();
        assert!(bytes.starts_with(b"\x1b[1;1H\x1bPq\"1;1;"), "wrong prefix: {bytes:?}");
        assert!(bytes.ends_with(b"\x1b\\"), "no terminator: {bytes:?}");
        assert!(
            bytes.windows(12).any(|window| window == b"#0;2;0;100;0"),
            "no palette: {bytes:?}"
        );
    }

    #[test]
    fn a_second_frame_replaces_the_first_instead_of_appending() {
        let sink = Recorder::default();
        let mut renderer = SixelRenderer::new(sink.clone(), false);
        renderer.render(&frame(), &example()).expect("a frame");
        let first = sink.len();
        sink.clear();
        renderer.render(&frame(), &example()).expect("a frame");
        let bytes = sink.bytes();
        assert_eq!(bytes.len(), first, "the second frame grew: {bytes:?}");
        let dcs = bytes.windows(3).filter(|window| *window == b"\x1bPq").count();
        assert_eq!(dcs, 1, "more than one DCS in the second frame: {bytes:?}");
        assert!(bytes.starts_with(b"\x1b[1;1H\x1bPq\"1;1;"), "wrong prefix: {bytes:?}");
    }

    #[test]
    fn inside_tmux_the_dcs_is_wrapped_in_passthrough() {
        let sink = Recorder::default();
        let mut renderer = SixelRenderer::new(sink.clone(), true);
        renderer.render(&frame(), &example()).expect("a frame");
        let bytes = sink.bytes();
        assert!(
            bytes.starts_with(b"\x1b[1;1H\x1bPtmux;\x1b\x1bPq"),
            "not wrapped: {bytes:?}"
        );
        assert!(bytes.ends_with(b"\x1b\x1b\\\x1b\\"), "wrong terminator: {bytes:?}");
    }

    #[test]
    fn a_frame_of_the_wrong_size_is_refused() {
        let sink = Recorder::default();
        let mut renderer = SixelRenderer::new(sink.clone(), false);
        let wrong = PixelFrame::new(Size::new(1, 1), PixelFormat::Rgb24, vec![255, 0, 0]).expect("a frame");
        assert!(renderer.render(&wrong, &example()).is_err());
        assert_eq!(sink.len(), 0);
    }

    #[test]
    fn clearing_blanks_the_shown_cells() {
        let sink = Recorder::default();
        let mut renderer = SixelRenderer::new(sink.clone(), false);
        renderer.render(&frame(), &example()).expect("a frame");
        sink.clear();
        renderer.clear().expect("a clear");
        let text = String::from_utf8_lossy(&sink.bytes()).into_owned();
        assert!(text.contains("\x1b[1;1H  "), "cells not blanked: {text:?}");
    }

    #[test]
    fn a_clear_with_nothing_shown_writes_nothing() {
        let sink = Recorder::default();
        let mut renderer = SixelRenderer::new(sink.clone(), false);
        renderer.clear().expect("a clear");
        assert_eq!(sink.len(), 0);
    }
}
