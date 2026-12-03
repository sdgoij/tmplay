//! Retro audio visualisations for a file without a video stream.
//!
//! The renderer is integer-only, like the rest of the player: the audio crate
//! hands over quantised band levels and wave samples, and this module turns
//! them into an RGB24 frame. The three modes are deliberately different shapes
//! rather than recolourings of one: a spectrum analyser, an oscilloscope and a
//! warp-speed starfield.
//!
//! Every frame is a pure function of the size, the analysis and the tick,
//! except the peak caps and the stars, which have to remember the frame before.

use frame::{Filter, Fit, Frame, FrameError, PixelFormat, Size};

/// The visualisation a file without video shows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Mode {
    /// Bars over a logarithmic frequency axis, with falling peak caps.
    #[default]
    Spectrum,
    /// The waveform drawn as a phosphor trace.
    Scope,
    /// A starfield whose speed follows the music's level.
    Starfield,
    /// The container's embedded artwork, letterboxed in the video area.
    Cover,
}

impl Mode {
    pub const ALL: [Self; 4] = [Self::Spectrum, Self::Scope, Self::Starfield, Self::Cover];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Spectrum => "spectrum",
            Self::Scope => "scope",
            Self::Starfield => "starfield",
            Self::Cover => "cover",
        }
    }

    /// The next mode, wrapping at the end; `v` cycles through [`Self::ALL`].
    pub const fn next(self) -> Self {
        match self {
            Self::Spectrum => Self::Scope,
            Self::Scope => Self::Starfield,
            Self::Starfield => Self::Cover,
            Self::Cover => Self::Spectrum,
        }
    }
}

/// One star's position in a cube in front of the viewer.
#[derive(Debug, Clone, Copy)]
struct Star {
    x: i64,
    y: i64,
    z: i64,
}

const STAR_COUNT: usize = 180;
const STAR_DEPTH: i64 = 1024;

/// The state a visualisation keeps between frames.
pub struct Visualizer {
    mode: Mode,
    /// The peak cap for each band, in the same units as the analyser's levels.
    peaks: Vec<u8>,
    stars: Vec<Star>,
    seed: u32,
    /// The decoded attached picture, when the container had one.
    cover: Option<Frame>,
    /// The cover at the last requested geometry; a resize rescales it once.
    cover_scaled: Option<(Size, Frame)>,
}

impl Visualizer {
    pub fn new(mode: Mode) -> Self {
        Self::with_cover(mode, None)
    }

    /// Builds a visualiser with the container's artwork, if there was any.
    ///
    /// `Mode::Cover` is unavailable without a picture, so an explicit request
    /// falls back to the spectrum.
    pub fn with_cover(mode: Mode, cover: Option<Frame>) -> Self {
        let mode = if mode == Mode::Cover && cover.is_none() {
            Mode::Spectrum
        } else {
            mode
        };
        let mut visualizer = Self {
            mode,
            peaks: Vec::new(),
            stars: vec![
                Star {
                    x: 0,
                    y: 0,
                    z: STAR_DEPTH,
                };
                STAR_COUNT
            ],
            seed: 0x5eed_1234,
            cover,
            cover_scaled: None,
        };
        for index in 0..STAR_COUNT {
            visualizer.stars[index] = visualizer.spawn((index as u32).wrapping_mul(2_654_435_761).wrapping_add(1));
        }
        visualizer
    }

    pub const fn mode(&self) -> Mode {
        self.mode
    }

    pub fn set_mode(&mut self, mode: Mode) {
        self.mode = if mode == Mode::Cover && self.cover.is_none() {
            Mode::Spectrum
        } else {
            mode
        };
    }

    /// The next mode, skipping the cover when the file has no artwork.
    pub fn next_mode(&mut self) {
        loop {
            self.mode = self.mode.next();
            if self.mode != Mode::Cover || self.cover.is_some() {
                break;
            }
        }
    }

    /// Draws one frame from the analyser's latest bands and wave.
    pub fn render(&mut self, size: Size, bands: &[u8], wave: &[i8], tick: u64) -> Result<Frame, FrameError> {
        let mut data = background(size, tick);
        if !size.is_empty() {
            match self.mode {
                Mode::Spectrum => self.spectrum(&mut data, size, bands),
                Mode::Scope => scope(&mut data, size, wave),
                Mode::Starfield => self.starfield(&mut data, size, bands),
                Mode::Cover => self.draw_cover(&mut data, size)?,
            }
        }
        Frame::new(size, PixelFormat::Rgb24, data)
    }

    fn spectrum(&mut self, data: &mut [u8], size: Size, bands: &[u8]) {
        if self.peaks.len() != bands.len() {
            self.peaks.resize(bands.len(), 0);
        }
        let width = size.width as i64;
        let height = size.height as i64;
        let count = bands.len().max(1) as i64;
        let gap = i64::from(width >= count * 3);
        let bar = ((width - gap * (count - 1)) / count).max(1);
        let bottom = height - 1;
        let full = (height * 3 / 4).max(1);

        for (index, level) in bands.iter().enumerate() {
            let x0 = index as i64 * (bar + gap);
            if x0 >= width {
                break;
            }
            let height_at = i64::from(*level) * full / 255;
            for step in 0..=height_at {
                let y = bottom - step;
                let shade = ((step * 255) / full).min(255) as u8;
                fill_row(data, size, x0, x0 + bar, y, neon(shade));
            }

            // The cap falls towards the bar instead of snapping to it, which is
            // what makes the display read as motion rather than redrawing.
            let peak = self.peaks[index].max(*level).saturating_sub(2);
            self.peaks[index] = peak;
            if peak > 2 {
                let y = bottom - i64::from(peak) * full / 255;
                fill_row(data, size, x0, x0 + bar, y, [255, 255, 255]);
            }
        }
    }

    fn starfield(&mut self, data: &mut [u8], size: Size, bands: &[u8]) {
        let width = size.width as i64;
        let height = size.height as i64;
        if width == 0 || height == 0 {
            return;
        }
        let level = if bands.is_empty() {
            0
        } else {
            bands.iter().map(|band| u32::from(*band)).sum::<u32>() / bands.len() as u32
        };
        let speed = 4 + i64::from(level) * 56 / 255;
        let scale = width.min(height).max(8);
        let (centre_x, centre_y) = (width / 2, height / 2);

        for index in 0..self.stars.len() {
            if self.stars[index].z <= 8 {
                let fresh = self.spawn(index as u32);
                self.stars[index] = fresh;
            }
            let star = &mut self.stars[index];
            star.z -= speed;
            if star.z <= 8 {
                star.z = STAR_DEPTH;
            }
            let x = centre_x + star.x * scale / (star.z * 2);
            let y = centre_y + star.y * scale / (star.z * 2);
            let brightness = (255 - star.z * 180 / STAR_DEPTH).clamp(0, 255) as u8;
            put(data, size, x, y, [brightness / 2, brightness / 2, brightness]);
        }
    }

    /// Draws the embedded artwork, preserving its aspect ratio.
    fn draw_cover(&mut self, data: &mut [u8], size: Size) -> Result<(), FrameError> {
        let Some(cover) = self.cover.as_ref() else {
            return Ok(());
        };
        if cover.size().is_empty() {
            return Ok(());
        }
        let rect = frame::fit(cover.size(), size, Fit::Contain);
        if rect.is_empty() {
            return Ok(());
        }
        let target = Size::new(rect.width, rect.height);

        // The cover is fixed; scale it once per geometry, not once per frame.
        if !matches!(&self.cover_scaled, Some((cached, _)) if *cached == target) {
            let filter = if target.area() <= cover.size().area() {
                Filter::Area
            } else {
                Filter::Nearest
            };
            let scaled = cover.scaled(target, filter)?;
            self.cover_scaled = Some((target, scaled));
        }
        let Some((_, scaled)) = &self.cover_scaled else {
            return Ok(());
        };

        let row_bytes = target.width as usize * 3;
        for y in 0..target.height as usize {
            let source = y * row_bytes;
            let destination = ((rect.y as usize + y) * size.width as usize + rect.x as usize) * 3;
            data[destination..destination + row_bytes].copy_from_slice(&scaled.data()[source..source + row_bytes]);
        }
        Ok(())
    }

    /// A fresh star at a deterministic pseudo-random position.
    fn spawn(&mut self, salt: u32) -> Star {
        self.seed = self
            .seed
            .wrapping_mul(1_664_525)
            .wrapping_add(1_013_904_223)
            .wrapping_add(salt);
        let x = i64::from((self.seed >> 8) & 0x7ff) - 1024;
        self.seed = self.seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let y = i64::from((self.seed >> 8) & 0x7ff) - 1024;
        Star { x, y, z: STAR_DEPTH }
    }
}

/// A dark vertical gradient with a faint grid and a moving scan line.
fn background(size: Size, tick: u64) -> Vec<u8> {
    let width = size.width as usize;
    let height = size.height as usize;
    let mut data = Vec::with_capacity(width.saturating_mul(height).saturating_mul(3));
    let scan = if height == 0 {
        0
    } else {
        usize::try_from(tick.saturating_mul(height as u64) / 48 % height as u64).unwrap_or(0)
    };
    for y in 0..height {
        let depth = if height > 1 { (y * 24 / (height - 1)) as u8 } else { 0 };
        for x in 0..width {
            let grid = if x % 32 == 0 || y % 16 == 0 { 6 } else { 0 };
            let glow = if y == scan { 12 } else { 0 };
            data.extend_from_slice(&[6 + depth / 2 + grid, 6 + depth / 3 + grid, 18 + depth + grid + glow]);
        }
    }
    data
}

/// Draws the newest waveform as a connected phosphor trace.
fn scope(data: &mut [u8], size: Size, wave: &[i8]) {
    let width = size.width as i64;
    let height = size.height as i64;
    if width == 0 || height == 0 || wave.is_empty() {
        return;
    }
    let middle = height / 2;
    let amplitude = (height / 2).max(1);
    let mut previous = middle;
    for x in 0..width {
        let sample = wave[(x as usize * wave.len() / width as usize).min(wave.len() - 1)];
        let offset = i64::from(sample) * amplitude / 127;
        let y = middle - offset;
        let colour = if sample.unsigned_abs() > 90 {
            [220, 255, 160]
        } else if sample.unsigned_abs() > 30 {
            [80, 255, 140]
        } else {
            [30, 180, 90]
        };
        let (from, to) = if previous <= y { (previous, y) } else { (y, previous) };
        for row in from..=to {
            put(data, size, x, row, colour);
        }
        previous = y;
    }
}

/// A colour ramp from aqua through violet to hot pink.
fn neon(shade: u8) -> [u8; 3] {
    match shade {
        0..=63 => [0, 220, 190],
        64..=127 => [0, 160, 255],
        128..=191 => [190, 60, 255],
        _ => [255, 70, 190],
    }
}

fn fill_row(data: &mut [u8], size: Size, from: i64, to: i64, y: i64, colour: [u8; 3]) {
    if y < 0 || y >= i64::from(size.height) || from >= to {
        return;
    }
    let width = size.width as i64;
    let start = from.clamp(0, width);
    let end = to.clamp(0, width);
    if start >= end {
        return;
    }
    let row = y as usize * size.width as usize;
    for x in start as usize..end as usize {
        let offset = (row + x) * 3;
        data[offset..offset + 3].copy_from_slice(&colour);
    }
}

fn put(data: &mut [u8], size: Size, x: i64, y: i64, colour: [u8; 3]) {
    if x < 0 || y < 0 || x >= i64::from(size.width) || y >= i64::from(size.height) {
        return;
    }
    let offset = (y as usize * size.width as usize + x as usize) * 3;
    data[offset..offset + 3].copy_from_slice(&colour);
}

// A test may `expect` with a message; production code may not.
#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    fn bands(level: u8) -> Vec<u8> {
        vec![level; 16]
    }

    fn wave(value: i8) -> Vec<i8> {
        vec![value; 64]
    }

    #[test]
    fn every_mode_produces_the_requested_geometry() {
        for mode in Mode::ALL {
            let mut visualizer = Visualizer::new(mode);
            let frame = visualizer
                .render(Size::new(40, 20), &bands(0), &wave(0), 0)
                .expect("a frame");
            assert_eq!(frame.size(), Size::new(40, 20), "{mode:?}");
            assert_eq!(frame.data().len(), 40 * 20 * 3, "{mode:?}");
        }
    }

    #[test]
    fn a_signal_draws_where_silence_does_not() {
        for mode in [Mode::Spectrum, Mode::Scope] {
            let mut silent = Visualizer::new(mode);
            let quiet = silent
                .render(Size::new(40, 20), &bands(0), &wave(0), 0)
                .expect("a silent frame");
            let mut loud = Visualizer::new(mode);
            let noisy = loud
                .render(Size::new(40, 20), &bands(220), &wave(100), 0)
                .expect("a loud frame");
            assert_ne!(quiet.data(), noisy.data(), "{mode:?}");
        }
    }

    #[test]
    fn a_peak_cap_falls_between_frames() {
        let mut visualizer = Visualizer::new(Mode::Spectrum);
        let size = Size::new(40, 20);
        let _ = visualizer.render(size, &bands(255), &[], 0).expect("a loud frame");
        assert!(visualizer.peaks.iter().all(|peak| *peak > 0));

        let first: Vec<u8> = visualizer.peaks.clone();
        let _ = visualizer.render(size, &bands(0), &[], 1).expect("a silent frame");
        assert!(visualizer.peaks.iter().zip(&first).all(|(now, was)| now < was));
        assert!(
            visualizer.peaks.iter().any(|peak| *peak > 0),
            "the cap vanished at once"
        );
    }

    #[test]
    fn the_modes_cycle_through_all_of_them() {
        let mut mode = Mode::Spectrum;
        for expected in [Mode::Scope, Mode::Starfield, Mode::Cover, Mode::Spectrum] {
            mode = mode.next();
            assert_eq!(mode, expected);
        }
        assert_eq!(Mode::ALL.map(Mode::name), ["spectrum", "scope", "starfield", "cover"]);
    }

    #[test]
    fn a_cover_is_drawn_centred_and_skipped_without_artwork() {
        let cover = Frame::new(Size::new(2, 1), PixelFormat::Rgb24, vec![255, 0, 0, 0, 255, 0]).expect("a cover");
        let mut visualizer = Visualizer::with_cover(Mode::Cover, Some(cover));
        assert_eq!(visualizer.mode(), Mode::Cover);

        let frame = visualizer
            .render(Size::new(4, 4), &bands(0), &wave(0), 0)
            .expect("a frame");
        // A 2x1 cover fitted into 4x4 is a 4x2 rectangle centred at y=1.
        assert_eq!(frame.pixel(0, 1), Some([255, 0, 0, 255]));
        assert_eq!(frame.pixel(3, 1), Some([0, 255, 0, 255]));
        assert_ne!(frame.pixel(0, 0), Some([255, 0, 0, 255]));
    }

    #[test]
    fn the_cover_mode_needs_artwork_to_be_offered() {
        assert_eq!(Visualizer::new(Mode::Cover).mode(), Mode::Spectrum);

        let mut without = Visualizer::new(Mode::Starfield);
        without.next_mode();
        assert_eq!(without.mode(), Mode::Spectrum, "the cover was not skipped");

        let cover = Frame::new(Size::new(1, 1), PixelFormat::Rgb24, vec![0, 0, 0]).expect("a cover");
        let mut with = Visualizer::with_cover(Mode::Starfield, Some(cover));
        with.next_mode();
        assert_eq!(with.mode(), Mode::Cover);
    }

    #[test]
    fn the_starfield_moves_between_ticks() {
        let mut visualizer = Visualizer::new(Mode::Starfield);
        let size = Size::new(60, 30);
        let first = visualizer.render(size, &bands(0), &[], 0).expect("a frame");
        let second = visualizer.render(size, &bands(0), &[], 1).expect("a frame");
        assert_ne!(first.data(), second.data());
    }

    #[test]
    fn silence_is_a_flat_line_on_the_scope() {
        let mut visualizer = Visualizer::new(Mode::Scope);
        let frame = visualizer
            .render(Size::new(8, 9), &bands(0), &[0i8; 32], 0)
            .expect("a frame");
        // The middle row is the trace; the row above is background.
        assert_eq!(frame.pixel(0, 4), Some([30, 180, 90, 255]));
        assert_ne!(frame.pixel(0, 3), Some([30, 180, 90, 255]));
    }

    #[test]
    fn a_one_pixel_canvas_is_valid() {
        for mode in Mode::ALL {
            let mut visualizer = Visualizer::new(mode);
            let frame = visualizer
                .render(Size::new(1, 1), &bands(128), &wave(10), 3)
                .expect("a frame");
            assert_eq!(frame.data().len(), 3, "{mode:?}");
        }
    }
}
