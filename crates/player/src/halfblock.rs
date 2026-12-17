//! The half-block fallback renderer.
//!
//! A terminal without the kitty graphics protocol can still show a picture: one
//! cell holds two vertical pixels, the upper one as the foreground of `▀` and
//! the lower one as its background. The layout therefore asks the decoder for
//! `columns` by `2 * rows` pixels, one square pixel per half cell, and the
//! renderer emits truecolor SGR only when a colour changes.

use std::fmt::Write as _;
use std::io::{self, Write};
use std::time::{Duration, Instant};

use frame::{Frame as PixelFrame, Grid, PixelFormat, Size};
use terminal::TerminalSize;
use terminal::color::{Depth, index16, index256};

use crate::layout::{Layout, LayoutOptions};
use crate::renderer::{CLEAR_SCREEN, Surface, append_panel, count, write_overlay, write_status};
use crate::stats::RenderStats;

/// Half a character cell is one pixel, so the decoder's rectangle has the
/// terminal's cell aspect without any extra scaling.
const HALF_CELL: frame::CellMetrics = frame::CellMetrics::new(1, 2);

/// The layout the half-block renderer needs.
///
/// It is the ordinary layout computed against a virtual 1x2 cell, with the
/// pixel rectangle then fixed to exactly two pixels per image cell: the
/// renderer cannot rescale what the decoder produced.
pub fn layout(terminal: TerminalSize, source: Size, options: LayoutOptions) -> Option<Layout> {
    let mut layout = Layout::compute(terminal, HALF_CELL, source, options)?;
    layout.image_pixels = Size::new(layout.image_cells.columns, layout.image_cells.rows.saturating_mul(2));
    Some(layout)
}

/// A pixel colour quantised for the terminal's colour depth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ink {
    True([u8; 3]),
    Palette(u8),
}

/// Writes the foreground part of an SGR for `ink`.
fn write_foreground(out: &mut String, ink: Ink) {
    match ink {
        Ink::True([r, g, b]) => {
            let _ = write!(out, "\x1b[38;2;{r};{g};{b}m");
        }
        Ink::Palette(index) if index >= 16 => {
            let _ = write!(out, "\x1b[38;5;{index}m");
        }
        Ink::Palette(index) if index < 8 => {
            let _ = write!(out, "\x1b[{}m", 30 + index);
        }
        Ink::Palette(index) => {
            let _ = write!(out, "\x1b[{}m", 90 + index - 8);
        }
    }
}

/// Writes the background part of an SGR for `ink`.
fn write_background(out: &mut String, ink: Ink) {
    match ink {
        Ink::True([r, g, b]) => {
            let _ = write!(out, "\x1b[48;2;{r};{g};{b}m");
        }
        Ink::Palette(index) if index >= 16 => {
            let _ = write!(out, "\x1b[48;5;{index}m");
        }
        Ink::Palette(index) if index < 8 => {
            let _ = write!(out, "\x1b[{}m", 40 + index);
        }
        Ink::Palette(index) => {
            let _ = write!(out, "\x1b[{}m", 100 + index - 8);
        }
    }
}

/// Writes one SGR that sets both colours for `top` and `bottom`.
fn write_foreground_background(out: &mut String, top: Ink, bottom: Ink) {
    match (top, bottom) {
        (Ink::True([tr, tg, tb]), Ink::True([br, bg, bb])) => {
            let _ = write!(out, "\x1b[38;2;{tr};{tg};{tb};48;2;{br};{bg};{bb}m");
        }
        (Ink::Palette(top), Ink::Palette(bottom)) if top >= 16 && bottom >= 16 => {
            let _ = write!(out, "\x1b[38;5;{top};48;5;{bottom}m");
        }
        (Ink::Palette(top), Ink::Palette(bottom)) if top < 16 && bottom < 16 => {
            let foreground = if top < 8 { 30 + top } else { 90 + top - 8 };
            let background = if bottom < 8 { 40 + bottom } else { 100 + bottom - 8 };
            let _ = write!(out, "\x1b[{foreground};{background}m");
        }
        (top, bottom) => {
            write_foreground(out, top);
            write_background(out, bottom);
        }
    }
}

pub struct HalfBlockRenderer<W: Write> {
    writer: W,
    /// The colour depth the terminal's SGR parser accepts.
    depth: Depth,
    /// The cells the last picture covered, so `clear` erases exactly those.
    shown: Option<(Grid, Grid)>,
    /// The pixels of the last frame at the same geometry. A cell whose two
    /// halves are unchanged is skipped instead of repainted, which is what
    /// keeps a mostly-static picture cheap to send.
    previous: Option<(Size, Vec<u8>)>,
    /// The escape run, refilled in place every frame.
    buffer: String,
    bytes: u64,
    encode: Duration,
    write: Duration,
    frames: u64,
    /// The panel rows last drawn, so `clear` and `overlay` can erase them.
    panel_layout: Option<Layout>,
}

impl<W: Write> HalfBlockRenderer<W> {
    pub fn new(writer: W, depth: Depth) -> Self {
        Self {
            writer,
            depth,
            shown: None,
            previous: None,
            buffer: String::new(),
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

impl<W: Write> Surface for HalfBlockRenderer<W> {
    fn render(&mut self, frame: &PixelFrame, layout: &Layout) -> io::Result<()> {
        if frame.format() != PixelFormat::Rgb24 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the half-block renderer needs an RGB24 frame",
            ));
        }

        let cells = layout.image_cells;
        let expected = Size::new(cells.columns, cells.rows.saturating_mul(2));
        if frame.size() != expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "frame is {}x{}, the half-block layout expects {}x{}",
                    frame.size().width,
                    frame.size().height,
                    expected.width,
                    expected.height
                ),
            ));
        }

        let (row, column) = layout.cursor();
        let width = frame.size().width;
        let data = frame.data();
        let previous = match &self.previous {
            Some((size, pixels)) if *size == frame.size() => Some(pixels.as_slice()),
            _ => None,
        };

        let started = Instant::now();
        let depth = self.depth;
        let out = &mut self.buffer;
        out.clear();
        let mut foreground: Option<Ink> = None;
        let mut background: Option<Ink> = None;
        // A first frame, or one after a clear or a resize, has nothing to
        // compare against and is drawn in full.
        let mut written = previous.is_none();
        if written {
            out.push_str("\x1b[0m");
        }

        for line in 0..cells.rows {
            // Skip a row outright when no cell in it changed: the terminal still
            // shows the previous frame there.
            if let Some(previous) = previous
                && (0..cells.columns).all(|x| same_cell(previous, data, width, x, line))
            {
                continue;
            }

            let _ = write!(out, "\x1b[{};{}H", row + line, column);
            let mut skip = 0u32;
            for x in 0..cells.columns {
                if let Some(previous) = previous
                    && same_cell(previous, data, width, x, line)
                {
                    // Advance over the untouched cell only when something later
                    // in the row needs repainting; a trailing run is dropped
                    // because the next row moves the cursor anyway.
                    skip += 1;
                    continue;
                }

                written = true;
                if skip > 0 {
                    let _ = write!(out, "\x1b[{skip}C");
                    skip = 0;
                }

                let top = ink(depth, cell(data, width, x, line * 2));
                let bottom = ink(depth, cell(data, width, x, line * 2 + 1));
                if top == bottom {
                    // One colour fills the cell, so a full block needs only the
                    // foreground and leaves the background untouched.
                    if foreground != Some(top) {
                        write_foreground(out, top);
                        foreground = Some(top);
                    }
                    out.push('█');
                    continue;
                }

                if foreground != Some(top) {
                    if background != Some(bottom) {
                        // Both halves changed: one CSI sets both colours and
                        // saves the second `CSI` introducer and terminators.
                        write_foreground_background(out, top, bottom);
                        foreground = Some(top);
                        background = Some(bottom);
                    } else {
                        write_foreground(out, top);
                        foreground = Some(top);
                    }
                } else if background != Some(bottom) {
                    write_background(out, bottom);
                    background = Some(bottom);
                }
                out.push('▀');
            }
        }
        if written {
            // Leave the terminal in its default colours for the status row.
            out.push_str("\x1b[0m");
        }
        self.encode = self.encode.saturating_add(started.elapsed());

        if !out.is_empty() {
            let writing = Instant::now();
            self.writer.write_all(out.as_bytes())?;
            self.writer.flush()?;
            self.write = self.write.saturating_add(writing.elapsed());
            self.bytes = self.bytes.saturating_add(count(out.len()));
        }
        if written {
            self.previous = Some((frame.size(), data.to_vec()));
        }
        self.shown = Some((layout.origin, cells));
        self.frames = self.frames.saturating_add(1);
        Ok(())
    }

    fn status(&mut self, layout: &Layout, text: &str) -> io::Result<()> {
        write_status(&mut self.writer, layout, text)
    }

    fn clear(&mut self) -> io::Result<()> {
        self.previous = None;
        let out = &mut self.buffer;
        out.clear();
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
            append_panel(out, &layout, &[]);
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
        self.previous = None;
        self.shown = None;
        self.panel_layout = None;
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
        self.previous = None;
        write_overlay(&mut self.writer, layout, lines)
    }

    fn panel(&mut self, layout: &Layout, lines: &[&str]) -> io::Result<()> {
        HalfBlockRenderer::panel(self, layout, lines)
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

/// Quantises one pixel for the renderer's colour depth.
fn ink(depth: Depth, rgb: [u8; 3]) -> Ink {
    match depth {
        Depth::TrueColor => Ink::True(rgb),
        Depth::Ansi256 => Ink::Palette(index256(rgb)),
        Depth::Ansi16 => Ink::Palette(index16(rgb)),
    }
}

/// Whether the cell's two pixels match the previous frame's.
fn same_cell(previous: &[u8], current: &[u8], width: u32, x: u32, line: u32) -> bool {
    let stride = width as usize * 3;
    let top = line as usize * 2 * stride + x as usize * 3;
    let bottom = top + stride;
    previous[top..top + 3] == current[top..top + 3] && previous[bottom..bottom + 3] == current[bottom..bottom + 3]
}

/// The RGB bytes of the pixel at `(x, y)`. The caller has checked the frame's
/// size against the layout, so every index is in range.
fn cell(data: &[u8], width: u32, x: u32, y: u32) -> [u8; 3] {
    let index = (y as usize * width as usize + x as usize) * 3;
    [data[index], data[index + 1], data[index + 2]]
}

impl<W: Write> Drop for HalfBlockRenderer<W> {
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

    use terminal::TerminalSize;

    use super::*;
    use crate::layout::Scale;

    /// A writer the test can read while the renderer still holds a clone.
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
        layout(
            TerminalSize::cells(2, 2),
            Size::new(16, 9),
            LayoutOptions::new(false, Scale::Stretch),
        )
        .expect("a half-block layout")
    }

    fn frame() -> PixelFrame {
        // 2x4: two cells stacked, one column each.
        let data = vec![
            255, 0, 0, 0, 0, 255, // row 0: the top halves of line 0
            0, 255, 0, 255, 255, 0, // row 1: the bottom halves
            10, 20, 30, 40, 50, 60, // row 2: the top halves of line 1
            70, 80, 90, 100, 110, 120, // row 3: the bottom halves
        ];
        PixelFrame::new(Size::new(2, 4), PixelFormat::Rgb24, data).expect("a frame")
    }

    #[test]
    fn a_panel_draws_in_the_reserved_rows_and_survives_a_frame() {
        let layout = layout(
            TerminalSize::cells(2, 4),
            Size::new(16, 9),
            LayoutOptions::new(false, Scale::Stretch).with_panel_rows(2),
        )
        .expect("a half-block layout");
        let sink = Recorder::default();
        let mut renderer = HalfBlockRenderer::new(sink.clone(), Depth::TrueColor);
        renderer.render(&frame(), &layout).expect("a frame");
        sink.clear();

        renderer.panel(&layout, &["hi", "there"]).expect("a panel");
        let text = String::from_utf8_lossy(&sink.bytes()).into_owned();
        assert!(text.contains("\x1b[3;1H\x1b[2Khi"), "{text:?}");
        assert!(text.contains("\x1b[4;1H\x1b[2Kth"), "the panel is truncated: {text:?}");

        // The frame writes only its own cells; the panel rows are untouched.
        sink.clear();
        renderer.render(&frame(), &layout).expect("the same frame");
        assert!(sink.len() == 0, "the panel rows are not repainted by frames");

        sink.clear();
        renderer.clear().expect("a clear");
        let text = String::from_utf8_lossy(&sink.bytes()).into_owned();
        assert!(
            text.contains("\x1b[3;1H\x1b[2K"),
            "clear erases the panel rows: {text:?}"
        );
    }

    #[test]
    fn an_unchanged_frame_is_not_repainted() {
        let layout = example();
        let sink = Recorder::default();
        let mut renderer = HalfBlockRenderer::new(sink.clone(), Depth::TrueColor);
        renderer.render(&frame(), &layout).expect("a frame");
        let after_first = sink.len();
        assert!(after_first > 0);

        renderer.render(&frame(), &layout).expect("the same frame");
        assert_eq!(sink.len(), after_first, "an identical frame writes nothing");
    }

    #[test]
    fn only_the_changed_cell_is_repainted() {
        let layout = example();
        let sink = Recorder::default();
        let mut renderer = HalfBlockRenderer::new(sink.clone(), Depth::TrueColor);
        renderer.render(&frame(), &layout).expect("a frame");
        sink.clear();

        // Change the bottom half of the second cell on the first line only.
        let mut data = frame().data().to_vec();
        data[9..12].copy_from_slice(&[0, 0, 0]);
        let changed = PixelFrame::new(Size::new(2, 4), PixelFormat::Rgb24, data).expect("a frame");
        renderer.render(&changed, &layout).expect("a frame");

        let text = String::from_utf8_lossy(&sink.bytes()).into_owned();
        assert!(text.contains("\x1b[1;1H"), "the touched row is moved to");
        assert!(!text.contains("\x1b[2;1H"), "the untouched row is skipped");
        // The first cell did not change, so the cursor skips one cell.
        assert!(text.contains("\x1b[1C"), "the unchanged cell is skipped");
        assert_eq!(text.matches('▀').count() + text.matches('█').count(), 1);
    }

    #[test]
    fn a_clear_forces_the_next_frame_to_be_drawn_in_full() {
        let layout = example();
        let sink = Recorder::default();
        let mut renderer = HalfBlockRenderer::new(sink.clone(), Depth::TrueColor);
        renderer.render(&frame(), &layout).expect("a frame");
        renderer.clear().expect("a clear");
        sink.clear();

        renderer.render(&frame(), &layout).expect("the same frame");
        let text = String::from_utf8_lossy(&sink.bytes()).into_owned();
        assert_eq!(text.matches('▀').count() + text.matches('█').count(), 4);
    }

    #[test]
    fn a_reset_erases_the_screen_and_forces_a_full_repaint() {
        let layout = example();
        let sink = Recorder::default();
        let mut renderer = HalfBlockRenderer::new(sink.clone(), Depth::TrueColor);
        renderer.render(&frame(), &layout).expect("a frame");
        sink.clear();

        renderer.reset().expect("a reset");
        let text = String::from_utf8_lossy(&sink.bytes()).into_owned();
        assert!(text.contains("\x1b[2J"), "the screen is erased: {text:?}");

        sink.clear();
        renderer.render(&frame(), &layout).expect("the same frame");
        let text = String::from_utf8_lossy(&sink.bytes()).into_owned();
        assert_eq!(text.matches('▀').count() + text.matches('█').count(), 4);
    }

    #[test]
    fn the_layout_asks_for_two_pixels_per_cell() {
        let layout = example();
        assert_eq!(layout.image_cells, Grid::new(2, 2));
        assert_eq!(layout.image_pixels, Size::new(2, 4));
        assert_eq!(layout.origin, Grid::new(0, 0));
    }

    #[test]
    fn a_frame_is_drawn_as_two_half_blocks_per_cell() {
        let layout = example();
        let mut writer = Vec::new();
        {
            let mut renderer = HalfBlockRenderer::new(&mut writer, Depth::TrueColor);
            renderer.render(&frame(), &layout).expect("a frame");
        }

        let text = String::from_utf8_lossy(&writer);
        // One combined SGR sets the upper pixel as foreground and the lower as
        // background when both change.
        assert!(text.contains("\x1b[38;2;255;0;0;48;2;0;255;0m▀"));
        assert!(text.contains("\x1b[38;2;0;0;255;48;2;255;255;0m▀"));
        assert!(text.contains("\x1b[38;2;10;20;30;48;2;70;80;90m▀"));
        assert_eq!(text.matches('▀').count(), 4);
        assert!(text.ends_with("\x1b[0m"));
    }

    #[test]
    fn the_256_palette_replaces_truecolor_sgr() {
        let layout = example();
        let mut writer = Vec::new();
        {
            let mut renderer = HalfBlockRenderer::new(&mut writer, Depth::Ansi256);
            renderer.render(&frame(), &layout).expect("a frame");
        }

        let text = String::from_utf8_lossy(&writer);
        assert!(text.contains("\x1b[38;5;196;48;5;46m▀"), "{text:?}");
        assert!(text.contains("\x1b[38;5;21;48;5;226m▀"), "{text:?}");
        assert!(text.contains("\x1b[38;5;233;48;5;239m▀"), "{text:?}");
        assert!(text.contains("\x1b[38;5;236;48;5;242m▀"), "{text:?}");
        assert!(
            !text.contains("38;2;") && !text.contains("48;2;"),
            "no 24-bit SGR: {text:?}"
        );
        assert_eq!(text.matches('▀').count(), 4);
    }

    #[test]
    fn the_16_palette_uses_basic_and_bright_sgr() {
        let layout = example();
        let mut writer = Vec::new();
        {
            let mut renderer = HalfBlockRenderer::new(&mut writer, Depth::Ansi16);
            renderer.render(&frame(), &layout).expect("a frame");
        }

        let text = String::from_utf8_lossy(&writer);
        assert!(text.contains("\x1b[91;102m▀"), "{text:?}");
        assert!(text.contains("\x1b[34;103m▀"), "{text:?}");
        assert!(text.contains("\x1b[30;100m▀"), "{text:?}");
        assert!(
            !text.contains("38;2;") && !text.contains("48;2;"),
            "no 24-bit SGR: {text:?}"
        );
        assert!(
            !text.contains("38;5;") && !text.contains("48;5;"),
            "no 256-colour SGR: {text:?}"
        );
        assert_eq!(text.matches('▀').count(), 4);
    }

    #[test]
    fn a_uniform_cell_uses_a_full_block_in_the_16_palette() {
        let layout = example();
        let data = [255u8, 0, 0].repeat(8);
        let uniform = PixelFrame::new(Size::new(2, 4), PixelFormat::Rgb24, data).expect("a frame");
        let mut writer = Vec::new();
        {
            let mut renderer = HalfBlockRenderer::new(&mut writer, Depth::Ansi16);
            renderer.render(&uniform, &layout).expect("a frame");
        }

        let text = String::from_utf8_lossy(&writer);
        assert!(text.contains("\x1b[91m█"), "{text:?}");
        assert_eq!(text.matches('█').count(), 4);
    }

    #[test]
    fn a_frame_of_the_wrong_size_is_refused() {
        let layout = example();
        let mut renderer = HalfBlockRenderer::new(Vec::new(), Depth::TrueColor);
        let wrong = PixelFrame::filled(Size::new(2, 2), PixelFormat::Rgb24, [0, 0, 0, 255]).expect("a frame");
        let error = renderer.render(&wrong, &layout).expect_err("a size error");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn clearing_blanks_only_the_drawn_cells() {
        let layout = example();
        let mut writer = Vec::new();
        {
            let mut renderer = HalfBlockRenderer::new(&mut writer, Depth::TrueColor);
            renderer.render(&frame(), &layout).expect("a frame");
            renderer.clear().expect("a clear");
        }
        let text = String::from_utf8_lossy(&writer);
        assert!(text.ends_with("\x1b[0m"));
        assert_eq!(text.matches(' ').count(), 4);
    }

    #[test]
    fn an_overlay_erases_the_video_area_and_names_the_keys() {
        let layout = layout(
            TerminalSize::cells(80, 24),
            Size::new(1920, 1080),
            LayoutOptions::new(true, Scale::Fit),
        )
        .expect("a layout");
        let mut writer = Vec::new();
        {
            let mut renderer = HalfBlockRenderer::new(&mut writer, Depth::TrueColor);
            renderer
                .overlay(&layout, &["tmplay", "space pause"])
                .expect("an overlay");
        }
        let text = String::from_utf8_lossy(&writer);
        assert!(text.contains("tmplay"));
        assert!(text.contains("space pause"));
        assert!(text.contains("\x1b[2K"));
    }

    #[test]
    fn the_renderer_counts_frames_and_blanks() {
        let layout = example();
        let mut renderer = HalfBlockRenderer::new(Vec::new(), Depth::TrueColor);
        assert_eq!(Surface::stats(&renderer).bytes, 0);

        renderer.render(&frame(), &layout).expect("a frame");
        let after_render = Surface::stats(&renderer).bytes;
        assert!(after_render > 0, "a frame writes bytes");

        renderer.clear().expect("a clear");
        assert!(Surface::stats(&renderer).bytes > after_render, "the blank is counted");
    }

    #[test]
    fn the_half_block_layout_is_fitted_like_the_kitty_one() {
        let layout = layout(
            TerminalSize::cells(80, 24),
            Size::new(1920, 1080),
            LayoutOptions::new(true, Scale::Fit),
        )
        .expect("a layout");
        assert_eq!(layout.image_cells, Grid::new(80, 23));
        assert_eq!(layout.image_pixels, Size::new(80, 46));
        assert_eq!(layout.status_row, Some(23));
    }

    #[test]
    fn a_zero_terminal_cannot_have_a_layout() {
        assert_eq!(
            layout(TerminalSize::cells(0, 0), Size::new(16, 9), LayoutOptions::default()),
            None
        );
    }
}
