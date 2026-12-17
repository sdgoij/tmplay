//! Writes one RGB24 frame at a time with the kitty graphics protocol.
//!
//! The renderer owns the image id and the placement id. It moves the cursor to
//! the layout's origin before every transmission because the status row (or a
//! resize) may have moved it; `C=1` then keeps the cursor anchored while the
//! image is placed.

use std::fmt::Write as _;
use std::io::{self, Write};
use std::time::{Duration, Instant};

use frame::{Frame as PixelFrame, PixelFormat};
use kitty::{Compression, Encoder, Format, Frame, ImageId, Placement, PlacementId, Quiet};

use crate::layout::Layout;
use crate::stats::RenderStats;
use crate::status::sanitise;

/// How a frame's pixels are put on the wire.
///
/// `Rgb` is the default: raw RGB24, optionally deflated. `Png` hands the
/// terminal a complete PNG file (`f=100`); the client pays for a deflate, but
/// adaptive filtering usually removes more bytes than plain zlib of the same
/// pixels and the terminal decodes it in one pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ImageEncoding {
    #[default]
    Rgb,
    Png,
}

/// What the playback loop asks a renderer to do.
pub trait Surface {
    /// Places one RGB24 frame at the layout's geometry.
    fn render(&mut self, frame: &PixelFrame, layout: &Layout) -> io::Result<()>;
    /// Writes the status row, if the layout has one.
    fn status(&mut self, layout: &Layout, text: &str) -> io::Result<()>;
    /// Erases the picture. Safe to call when nothing is shown.
    fn clear(&mut self) -> io::Result<()>;
    /// Erases the picture and every text row. A resize uses this because the
    /// status row's address moves with the geometry, so `clear` alone would
    /// leave the old one on screen.
    fn reset(&mut self) -> io::Result<()>;
    /// Erases the video area and writes `lines` centred in it. An empty slice
    /// just erases, which is how the help panel closes.
    fn overlay(&mut self, layout: &Layout, lines: &[&str]) -> io::Result<()>;
    /// Writes `lines` into the rows reserved by the layout's panel, replacing
    /// any previous panel text. An empty slice clears those rows.
    fn panel(&mut self, layout: &Layout, lines: &[&str]) -> io::Result<()>;
    /// Changes the payload encoding, if the surface has one. The half-block
    /// renderer has none and ignores it.
    fn set_compression(&mut self, _compression: Compression) {}
    /// Changes the pixel encoding (`rgb` or `png`), if the surface has one.
    /// The half-block renderer has none and ignores it.
    fn set_encoding(&mut self, _encoding: ImageEncoding) {}
    /// Frame and delete bytes written, and frame encoding time.
    fn stats(&self) -> RenderStats;
}

pub struct KittyRenderer<W: Write> {
    writer: W,
    encoder: Encoder,
    image: ImageId,
    placement: PlacementId,
    compression: Compression,
    encoding: ImageEncoding,
    tmux: bool,
    shown: bool,
    bytes: u64,
    encode: Duration,
    write: Duration,
    frames: u64,
    /// The serialized APC run, refilled in place every frame.
    encoded: Vec<u8>,
    /// The PNG file for a `Png` frame, refilled in place every frame.
    png: Vec<u8>,
    /// The tmux-wrapped run, when the renderer is inside tmux.
    wrapped: Vec<u8>,
    /// The cursor-move sequence, formatted once per geometry.
    cursor: String,
    /// The panel rows last drawn, so `clear` can erase them too.
    panel_layout: Option<Layout>,
}

impl<W: Write> KittyRenderer<W> {
    /// `tmux` wraps every APC in tmux's passthrough (ADR 007); the cursor and
    /// status writes are plain text and go through unchanged.
    pub fn new(writer: W, compression: Compression, tmux: bool) -> Result<Self, kitty::EncodeError> {
        let mut encoder = Encoder::new();
        let image = encoder.allocate();
        let placement = PlacementId::new(1)?;
        Ok(Self {
            writer,
            encoder,
            image,
            placement,
            compression,
            encoding: ImageEncoding::Rgb,
            tmux,
            shown: false,
            bytes: 0,
            encode: Duration::ZERO,
            write: Duration::ZERO,
            frames: 0,
            encoded: Vec::new(),
            png: Vec::new(),
            wrapped: Vec::new(),
            cursor: String::new(),
            panel_layout: None,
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

        let started = Instant::now();
        let width = frame.size().width;
        let height = frame.size().height;
        let placement = Placement::new()
            .with_id(self.placement)
            .cells(layout.image_cells.columns, layout.image_cells.rows)
            .stay()
            .transient();

        // PNG carries its own geometry in IHDR, so the frame's width and height
        // are informational there. A PNG is already deflated, so it is never
        // wrapped in `o=z` again.
        let (image, compression) = match self.encoding {
            ImageEncoding::Rgb => (Frame::new(width, height, Format::Rgb24, frame.data()), self.compression),
            ImageEncoding::Png => {
                kitty::encode_png_into(&mut self.png, width, height, frame.data()).map_err(io::Error::other)?;
                (Frame::new(width, height, Format::Png, &self.png), Compression::None)
            }
        };

        self.encoder
            .encode_transmit_and_display(
                &mut self.encoded,
                self.image,
                image,
                placement,
                compression,
                Quiet::SuppressAll,
            )
            .map_err(io::Error::other)?;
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
        self.shown = true;
        self.frames = self.frames.saturating_add(1);
        Ok(())
    }

    /// Writes the status row, truncated to the terminal width.
    pub fn status(&mut self, layout: &Layout, text: &str) -> io::Result<()> {
        write_status(&mut self.writer, layout, text)
    }

    /// Changes the payload encoding from the next frame on.
    pub fn set_compression(&mut self, compression: Compression) {
        self.compression = compression;
    }

    /// Changes the pixel encoding from the next frame on.
    pub fn set_encoding(&mut self, encoding: ImageEncoding) {
        self.encoding = encoding;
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

    /// Deletes the image and frees its data. Safe to call more than once.
    pub fn clear(&mut self) -> io::Result<()> {
        let mut panel_out = String::new();
        if let Some(layout) = self.panel_layout.take() {
            append_panel(&mut panel_out, &layout, &[]);
        }
        if !self.shown && panel_out.is_empty() {
            return Ok(());
        }
        let writing = Instant::now();
        let mut written = 0usize;
        if self.shown {
            let bytes = self.encoder.delete(self.image, true, Quiet::SuppressAll);
            written = written.saturating_add(if self.tmux {
                kitty::passthrough_into(&mut self.wrapped, &bytes);
                self.writer.write_all(&self.wrapped)?;
                self.wrapped.len()
            } else {
                self.writer.write_all(&bytes)?;
                bytes.len()
            });
            self.shown = false;
        }
        if !panel_out.is_empty() {
            self.writer.write_all(panel_out.as_bytes())?;
            written = written.saturating_add(panel_out.len());
        }
        self.writer.flush()?;
        self.write = self.write.saturating_add(writing.elapsed());
        self.bytes = self.bytes.saturating_add(count(written));
        Ok(())
    }

    /// Deletes the image and erases the screen, so a status row written at the
    /// old geometry cannot survive at a new one.
    pub fn reset(&mut self) -> io::Result<()> {
        self.clear()?;
        let writing = Instant::now();
        self.writer.write_all(CLEAR_SCREEN)?;
        self.writer.flush()?;
        self.write = self.write.saturating_add(writing.elapsed());
        self.bytes = self.bytes.saturating_add(count(CLEAR_SCREEN.len()));
        Ok(())
    }
}

impl<W: Write> Surface for KittyRenderer<W> {
    fn render(&mut self, frame: &PixelFrame, layout: &Layout) -> io::Result<()> {
        KittyRenderer::render(self, frame, layout)
    }

    fn status(&mut self, layout: &Layout, text: &str) -> io::Result<()> {
        KittyRenderer::status(self, layout, text)
    }

    fn clear(&mut self) -> io::Result<()> {
        KittyRenderer::clear(self)
    }

    fn reset(&mut self) -> io::Result<()> {
        KittyRenderer::reset(self)
    }

    fn overlay(&mut self, layout: &Layout, lines: &[&str]) -> io::Result<()> {
        self.clear()?;
        write_overlay(&mut self.writer, layout, lines)
    }

    fn panel(&mut self, layout: &Layout, lines: &[&str]) -> io::Result<()> {
        KittyRenderer::panel(self, layout, lines)
    }

    fn set_compression(&mut self, compression: Compression) {
        KittyRenderer::set_compression(self, compression);
    }

    fn set_encoding(&mut self, encoding: ImageEncoding) {
        KittyRenderer::set_encoding(self, encoding);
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

/// Widens a byte count without a float or a lossy cast.
pub(crate) fn count(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

/// Resets the colours, erases the whole screen and homes the cursor. The first
/// frame and the status row place themselves absolutely, so the home is only
/// for a clean screen.
pub(crate) const CLEAR_SCREEN: &[u8] = b"\x1b[0m\x1b[2J\x1b[H";

/// Writes the status row, truncated to the terminal width.
pub(crate) fn write_status<W: Write>(writer: &mut W, layout: &Layout, text: &str) -> io::Result<()> {
    let Some((row, column)) = layout.status_cursor() else {
        return Ok(());
    };
    write!(writer, "\x1b[{row};{column}H\x1b[2K")?;
    let text = truncate(text, layout.terminal.columns);
    writer.write_all(text.as_bytes())?;
    writer.flush()
}

/// Erases the video area and writes `lines` centred in it.
pub(crate) fn write_overlay<W: Write>(writer: &mut W, layout: &Layout, lines: &[&str]) -> io::Result<()> {
    let mut out = String::from("\x1b[0m");
    for row in 1..=layout.video_area.rows {
        let _ = write!(out, "\x1b[{row};1H\x1b[2K");
    }

    let width = layout.terminal.columns as usize;
    let top = (layout.video_area.rows as usize).saturating_sub(lines.len()) / 2;
    for (index, line) in lines.iter().enumerate() {
        let text = truncate(line, layout.terminal.columns);
        let column = 1 + width.saturating_sub(text.chars().count()) / 2;
        let _ = write!(out, "\x1b[{};{}H{text}", top + index + 1, column);
    }
    out.push_str("\x1b[0m");

    writer.write_all(out.as_bytes())?;
    writer.flush()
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

/// Appends the escape run for the layout's reserved panel rows, each line on
/// one row. An empty slice still clears the rows.
pub(crate) fn append_panel(out: &mut String, layout: &Layout, lines: &[&str]) {
    let Some((row, column)) = layout.panel_cursor() else {
        return;
    };
    out.push_str("\x1b[0m");
    for index in 0..layout.panel_rows {
        let _ = write!(out, "\x1b[{};{}H\x1b[2K", row + index, column);
        if let Some(line) = lines.get(index as usize) {
            let text = sanitise(line);
            out.push_str(truncate(&text, layout.terminal.columns));
        }
    }
    out.push_str("\x1b[0m");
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
            let mut renderer = KittyRenderer::new(&mut writer, Compression::None, false).expect("a renderer");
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
            let mut renderer = KittyRenderer::new(&mut writer, Compression::None, false).expect("a renderer");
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
            let mut renderer = KittyRenderer::new(&mut writer, Compression::None, false).expect("a renderer");
            renderer.status(&layout, "hello").expect("a status");
        }

        assert_eq!(String::from_utf8_lossy(&writer), "\x1b[24;1H\x1b[2Khello");
    }

    #[test]
    fn a_panel_is_written_into_the_reserved_rows_and_cleared() {
        let layout = Layout::compute(
            TerminalSize::cells(80, 24),
            CellMetrics::new(10, 20),
            Size::new(1920, 1080),
            LayoutOptions::new(true, Scale::Fit).with_panel_rows(4),
        )
        .expect("a layout");
        let mut writer = Vec::new();
        {
            let mut renderer = KittyRenderer::new(&mut writer, Compression::None, false).expect("a renderer");
            renderer.panel(&layout, &["hello", "world"]).expect("a panel");
            renderer.clear().expect("a clear");
        }

        let text = String::from_utf8_lossy(&writer);
        // 24 rows - 1 status - 4 panel leaves 19 video rows; the panel starts at row 20.
        assert!(text.contains("\x1b[20;1H\x1b[2Khello"), "{text:?}");
        assert!(text.contains("\x1b[21;1H\x1b[2Kworld"), "{text:?}");
        assert!(
            text.matches("\x1b[20;1H\x1b[2K").count() >= 2,
            "clear erases the panel rows"
        );
    }

    #[test]
    fn a_reset_deletes_the_image_and_erases_the_screen() {
        let layout = layout();
        let mut writer = Vec::new();
        {
            let mut renderer = KittyRenderer::new(&mut writer, Compression::None, false).expect("a renderer");
            renderer.render(&frame(&layout), &layout).expect("a frame");
            renderer.reset().expect("a reset");
        }

        let text = String::from_utf8_lossy(&writer);
        assert!(text.contains("a=d,d=I,i=1,q=2"), "the image is deleted: {text:?}");
        assert!(text.ends_with("\x1b[0m\x1b[2J\x1b[H"), "the screen is erased: {text:?}");
    }

    #[test]
    fn a_status_line_is_truncated_to_the_terminal_width() {
        let layout = layout();
        let mut writer = Vec::new();
        let text = "x".repeat(100);
        {
            let mut renderer = KittyRenderer::new(&mut writer, Compression::None, false).expect("a renderer");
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
            let mut renderer = KittyRenderer::new(&mut writer, Compression::None, false).expect("a renderer");
            renderer.render(&frame(&layout), &layout).expect("a frame");
            renderer.clear().expect("a clear");
        }

        assert!(String::from_utf8_lossy(&writer).ends_with("\x1b_Ga=d,d=I,i=1,q=2\x1b\\"));
    }

    #[test]
    fn inside_tmux_every_apc_is_wrapped() {
        let layout = layout();
        let mut writer = Vec::new();
        {
            let mut renderer = KittyRenderer::new(&mut writer, Compression::None, true).expect("a renderer");
            renderer.render(&frame(&layout), &layout).expect("a frame");
            renderer.clear().expect("a clear");
        }

        let text = String::from_utf8_lossy(&writer);
        // The cursor move is plain text, not inside a passthrough.
        assert!(text.starts_with("\x1b[1;1H\x1bPtmux;"));
        // One wrapped run for the transmission, one for the delete. A run can
        // contain several APCs, so this counts runs, not APCs.
        assert_eq!(text.matches("\x1bPtmux;").count(), 2);
        assert!(text.contains("\x1bPtmux;\x1b\x1b_Ga=d"));
    }

    #[test]
    fn a_frame_of_the_wrong_size_is_refused() {
        let layout = layout();
        let mut writer = Vec::new();
        let mut renderer = KittyRenderer::new(&mut writer, Compression::None, false).expect("a renderer");
        let wrong = PixelFrame::filled(Size::new(10, 10), PixelFormat::Rgb24, [0, 0, 0, 255]).expect("a frame");

        let error = renderer.render(&wrong, &layout).expect_err("a size error");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn switching_compression_changes_the_control_data() {
        let layout = layout();
        let mut writer = Vec::new();
        {
            let mut renderer = KittyRenderer::new(&mut writer, Compression::None, false).expect("a renderer");
            renderer.render(&frame(&layout), &layout).expect("a frame");
            renderer.set_compression(Compression::Zlib { level: 1 });
            renderer.render(&frame(&layout), &layout).expect("a frame");
        }

        let text = String::from_utf8_lossy(&writer);
        assert_eq!(text.matches("o=z").count(), 1, "only the second frame is deflated");
        assert_eq!(text.matches("a=T").count(), 2);
    }

    #[test]
    fn switching_to_png_emits_an_f_100_payload() {
        let layout = layout();
        let mut writer = Vec::new();
        {
            let mut renderer = KittyRenderer::new(&mut writer, Compression::None, false).expect("a renderer");
            renderer.set_encoding(ImageEncoding::Png);
            renderer.render(&frame(&layout), &layout).expect("a frame");
        }

        let text = String::from_utf8_lossy(&writer);
        assert!(text.contains("a=T,f=100"), "the format key names PNG");
        // A PNG carries its size in IHDR, so s/v are omitted.
        assert!(!text.contains(",s="), "no width key for PNG");
        assert!(!text.contains(",v="), "no height key for PNG");
        // The payload is base64 of the PNG signature.
        assert!(text.contains("iVBORw0KGgo"), "the PNG signature in the payload");
    }

    #[test]
    fn png_ignores_the_compression_setting() {
        let layout = layout();
        let mut writer = Vec::new();
        {
            let mut renderer =
                KittyRenderer::new(&mut writer, Compression::Zlib { level: 1 }, false).expect("a renderer");
            renderer.set_encoding(ImageEncoding::Png);
            renderer.render(&frame(&layout), &layout).expect("a frame");
        }

        // An already-deflated PNG is never wrapped in `o=z` again.
        assert!(!String::from_utf8_lossy(&writer).contains("o=z"));
    }

    #[test]
    fn the_renderer_counts_what_it_writes() {
        let layout = layout();
        let mut renderer = KittyRenderer::new(Vec::new(), Compression::None, false).expect("a renderer");
        assert_eq!(Surface::stats(&renderer).bytes, 0);

        renderer.render(&frame(&layout), &layout).expect("a frame");
        let after_render = Surface::stats(&renderer).bytes;
        assert!(after_render > 0, "a frame writes bytes");
        assert_eq!(Surface::stats(&renderer).frames, 1, "the frame is counted");

        renderer.clear().expect("a clear");
        assert!(Surface::stats(&renderer).bytes > after_render, "the delete is counted");
    }

    #[test]
    fn a_frame_that_is_not_rgb24_is_refused() {
        let layout = layout();
        let mut writer = Vec::new();
        let mut renderer = KittyRenderer::new(&mut writer, Compression::None, false).expect("a renderer");
        let wrong = PixelFrame::filled(layout.image_pixels, PixelFormat::Rgba32, [0, 0, 0, 255]).expect("a frame");

        let error = renderer.render(&wrong, &layout).expect_err("a format error");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }
}
