//! Pixel frames, integer geometry, and scaling.
//!
//! Every rectangle the player computes is an integer. A float would make the
//! same terminal size fit differently on two hosts, and one pixel at a cell
//! boundary is visible. Rounding is explicit here and tested.
//!
//! Nothing in this crate touches a terminal, a decoder, or a clock.

use std::fmt;

/// A width and height in pixels or cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

impl Size {
    pub const ZERO: Self = Self { width: 0, height: 0 };

    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }

    pub const fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }

    pub const fn area(self) -> u64 {
        self.width as u64 * self.height as u64
    }
}

/// A rectangle in a target space. The origin is the top-left corner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    pub const fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self { x, y, width, height }
    }

    pub const fn right(self) -> u32 {
        self.x.saturating_add(self.width)
    }

    pub const fn bottom(self) -> u32 {
        self.y.saturating_add(self.height)
    }

    pub const fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }
}

/// The pixel size of one terminal cell.
///
/// The fallback is deliberately conservative: a terminal that answers neither
/// `CSI 16 t` nor `TIOCGWINSZ`'s pixel fields still gets a usable, slightly
/// letterboxed picture, and `--cell-size` overrides the guess.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellMetrics {
    pub width: u32,
    pub height: u32,
}

impl CellMetrics {
    pub const FALLBACK: Self = Self { width: 10, height: 20 };

    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }

    pub const fn is_zero(self) -> bool {
        self.width == 0 || self.height == 0
    }
}

impl Default for CellMetrics {
    fn default() -> Self {
        Self::FALLBACK
    }
}

/// A terminal rectangle measured in cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Grid {
    pub columns: u32,
    pub rows: u32,
}

impl Grid {
    pub const fn new(columns: u32, rows: u32) -> Self {
        Self { columns, rows }
    }

    pub const fn is_empty(self) -> bool {
        self.columns == 0 || self.rows == 0
    }
}

/// How a source rectangle is placed inside a target rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Fit {
    /// The whole source is visible; the shorter axis is letterboxed.
    #[default]
    Contain,
    /// The source is stretched to the target, changing its aspect ratio.
    Stretch,
}

/// Places `source` inside `target`, centring it and preserving the aspect ratio
/// unless [`Fit::Stretch`] says otherwise.
pub fn fit(source: Size, target: Size, fit: Fit) -> Rect {
    if source.is_empty() || target.is_empty() {
        return Rect::default();
    }

    if fit == Fit::Stretch {
        return Rect::new(0, 0, target.width, target.height);
    }

    // Cross-multiply instead of dividing: 1920x1080 and 2560x1440 are the same
    // aspect, and integer division would round one of them to a different rect.
    let source_wide =
        u128::from(source.width) * u128::from(target.height) > u128::from(target.width) * u128::from(source.height);

    let (width, height) = if source_wide {
        (
            target.width,
            round_div(
                u128::from(source.height) * u128::from(target.width),
                u128::from(source.width),
            ),
        )
    } else {
        (
            round_div(
                u128::from(source.width) * u128::from(target.height),
                u128::from(source.height),
            ),
            target.height,
        )
    };

    let width = width.clamp(1, target.width);
    let height = height.clamp(1, target.height);
    Rect::new((target.width - width) / 2, (target.height - height) / 2, width, height)
}

/// The cell rectangle a source occupies in a terminal area.
///
/// The terminal scales an image to the `c`/`r` cells it is given, so the image
/// is measured in whole cells after the pixel fit: a picture that needs 22.5
/// rows occupies 23 and the terminal letterboxes the half row.
pub fn fit_cells(source: Size, area: Grid, cell: CellMetrics) -> Grid {
    if source.is_empty() || area.is_empty() || cell.is_zero() {
        return Grid::default();
    }

    let target = Size::new(
        area.columns.saturating_mul(cell.width),
        area.rows.saturating_mul(cell.height),
    );
    let pixels = fit(source, target, Fit::Contain);

    Grid::new(
        pixels.width.div_ceil(cell.width).min(area.columns),
        pixels.height.div_ceil(cell.height).min(area.rows),
    )
}

fn round_div(numerator: u128, denominator: u128) -> u32 {
    debug_assert!(denominator > 0);
    let rounded = (numerator + denominator / 2) / denominator;
    rounded.min(u128::from(u32::MAX)) as u32
}

/// Shrinks `size` until its area is at most `max_pixels`, preserving the aspect
/// ratio as closely as integer truncation allows.
///
/// This bounds the pixels the decoder produces and the encoder transmits when
/// the terminal's cell grid asks for more than the frame budget can afford. The
/// terminal scales the smaller image back up to the placement rectangle, so a
/// capped frame looks the same shape, only softer. A `max_pixels` of zero means
/// no limit.
pub fn cap_pixels(size: Size, max_pixels: u64) -> Size {
    if size.is_empty() || max_pixels == 0 {
        return size;
    }
    let area = u64::from(size.width) * u64::from(size.height);
    if area <= max_pixels {
        return size;
    }

    // The area ratio's square root is the linear factor. Work in millionths so
    // the result stays an integer; truncating both sides keeps the area under
    // the budget, and the ratio changes by at most a pixel.
    let scale = (u128::from(max_pixels) * 1_000_000_000_000 / u128::from(area)).isqrt();
    let mut width = u32::try_from(u128::from(size.width) * scale / 1_000_000)
        .unwrap_or(1)
        .max(1);
    let mut height = u32::try_from(u128::from(size.height) * scale / 1_000_000)
        .unwrap_or(1)
        .max(1);

    // Truncation keeps the area under the budget, except when an extreme aspect
    // ratio clamps the short side to one pixel. Trim the long side in that case
    // so the guarantee holds for every input.
    let budget = u32::try_from(max_pixels).unwrap_or(u32::MAX);
    if u64::from(width) * u64::from(height) > max_pixels {
        if width >= height {
            width = (budget / height).max(1);
        } else {
            height = (budget / width).max(1);
        }
    }

    Size::new(width, height)
}

/// How the bytes of a pixel are stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    Rgb24,
    Rgba32,
    /// Four bytes per pixel in blue-green-red-alpha order, the byte order
    /// surfaces like GPUI's `RenderImage` upload directly.
    Bgra32,
}

impl PixelFormat {
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Rgb24 => 3,
            Self::Rgba32 | Self::Bgra32 => 4,
        }
    }

    /// A pixel given as RGBA, laid out in this format's byte order. The RGB24
    /// layout ignores the alpha byte when written.
    const fn encode(self, rgba: [u8; 4]) -> [u8; 4] {
        match self {
            Self::Rgb24 => rgba,
            Self::Rgba32 => rgba,
            Self::Bgra32 => [rgba[2], rgba[1], rgba[0], rgba[3]],
        }
    }
}

/// An owned, tightly packed pixel buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    size: Size,
    format: PixelFormat,
    data: Vec<u8>,
}

impl Frame {
    /// Builds a frame from tightly packed bytes. A length that does not match
    /// the geometry is an error, not something to pad or truncate.
    pub fn new(size: Size, format: PixelFormat, data: Vec<u8>) -> Result<Self, FrameError> {
        let expected = expected_len(size, format);
        if data.len() != expected {
            return Err(FrameError::LengthMismatch {
                expected,
                actual: data.len(),
            });
        }
        Ok(Self { size, format, data })
    }

    /// Builds a frame where every pixel is `color`. RGB24 ignores the alpha
    /// byte; RGBA32 keeps it and BGRA32 lays the same color out in its own
    /// byte order.
    pub fn filled(size: Size, format: PixelFormat, color: [u8; 4]) -> Result<Self, FrameError> {
        let len = expected_len(size, format);
        if len == usize::MAX {
            return Err(FrameError::LengthMismatch {
                expected: usize::MAX,
                actual: 0,
            });
        }
        let bpp = format.bytes_per_pixel();
        let encoded = format.encode(color);
        let mut data = Vec::with_capacity(len);
        for _ in 0..(len / bpp) {
            data.extend_from_slice(&encoded[..bpp]);
        }
        Self::new(size, format, data)
    }

    pub const fn size(&self) -> Size {
        self.size
    }

    pub const fn format(&self) -> PixelFormat {
        self.format
    }

    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Consumes the frame and returns its tightly packed bytes. A surface that
    /// uploads the same format takes ownership instead of copying.
    pub fn into_data(self) -> Vec<u8> {
        self.data
    }

    pub fn stride(&self) -> usize {
        self.size.width as usize * self.format.bytes_per_pixel()
    }

    /// Rotates the pixels clockwise. A quarter turn swaps the dimensions.
    pub fn rotated(&self, rotation: Rotation) -> Result<Self, FrameError> {
        if rotation == Rotation::None || self.size.is_empty() {
            return Ok(self.clone());
        }

        let (width, height) = if rotation.swaps_dimensions() {
            (self.size.height, self.size.width)
        } else {
            (self.size.width, self.size.height)
        };
        let bpp = self.format.bytes_per_pixel();
        let mut data = Vec::with_capacity(
            usize::try_from(Size::new(width, height).area())
                .unwrap_or(0)
                .saturating_mul(bpp),
        );

        for y in 0..height {
            for x in 0..width {
                let (source_x, source_y) = match rotation {
                    Rotation::None => (x, y),
                    Rotation::Clockwise90 => (y, self.size.height - 1 - x),
                    Rotation::Clockwise180 => (self.size.width - 1 - x, self.size.height - 1 - y),
                    Rotation::Clockwise270 => (self.size.width - 1 - y, x),
                };
                if let Some(pixel) = self.pixel(source_x, source_y) {
                    data.extend_from_slice(&self.format.encode(pixel)[..bpp]);
                }
            }
        }

        Self::new(Size::new(width, height), self.format, data)
    }

    /// Reads one pixel as RGBA, with 255 for the alpha of an RGB source.
    pub fn pixel(&self, x: u32, y: u32) -> Option<[u8; 4]> {
        if x >= self.size.width || y >= self.size.height {
            return None;
        }
        let bpp = self.format.bytes_per_pixel();
        let index = (y as usize * self.size.width as usize + x as usize) * bpp;
        let bytes = &self.data[index..index + bpp];
        match self.format {
            PixelFormat::Rgb24 => Some([bytes[0], bytes[1], bytes[2], 255]),
            PixelFormat::Rgba32 => Some([bytes[0], bytes[1], bytes[2], bytes[3]]),
            PixelFormat::Bgra32 => Some([bytes[2], bytes[1], bytes[0], bytes[3]]),
        }
    }

    /// Resamples the frame to `target`.
    ///
    /// `Nearest` is for exact integer enlargements and for a fast preview.
    /// `Area` averages each destination pixel's source rectangle, which is the
    /// right filter when a 1080p frame is reduced to a terminal's 800x450.
    pub fn scaled(&self, target: Size, filter: Filter) -> Result<Self, FrameError> {
        if target == self.size {
            return Ok(self.clone());
        }
        if target.is_empty() || self.size.is_empty() {
            return Self::new(target, self.format, Vec::new());
        }

        let len = expected_len(target, self.format);
        if len == usize::MAX {
            return Err(FrameError::LengthMismatch {
                expected: usize::MAX,
                actual: 0,
            });
        }
        let bpp = self.format.bytes_per_pixel();
        let mut data = vec![0u8; len];
        match filter {
            Filter::Nearest => self.scale_nearest(target, bpp, &mut data),
            Filter::Area => self.scale_area(target, bpp, &mut data),
        }
        Self::new(target, self.format, data)
    }

    fn scale_nearest(&self, target: Size, bpp: usize, out: &mut [u8]) {
        let source_width = self.size.width as usize;
        let target_width = target.width as usize;

        for y in 0..target.height as usize {
            let source_y = y * self.size.height as usize / target.height as usize;
            let source_row = (source_y * source_width) * bpp;
            let destination_row = (y * target_width) * bpp;
            let source_pixels = &self.data[source_row..source_row + source_width * bpp];
            let destination_pixels = &mut out[destination_row..destination_row + target_width * bpp];

            for (x, destination) in destination_pixels.chunks_exact_mut(bpp).enumerate() {
                let source_x = x * source_width / target_width;
                let source = &source_pixels[source_x * bpp..source_x * bpp + bpp];
                destination.copy_from_slice(source);
            }
        }
    }

    fn scale_area(&self, target: Size, bpp: usize, out: &mut [u8]) {
        let source_width = self.size.width as usize;
        let source_height = self.size.height as usize;
        let target_width = target.width as usize;
        let target_height = target.height as usize;

        for y in 0..target_height {
            let source_y0 = y * source_height / target_height;
            let source_y1 = ((y + 1) * source_height)
                .div_ceil(target_height)
                .max(source_y0 + 1)
                .min(source_height);
            let destination_row = y * target_width * bpp;
            let destination_pixels = &mut out[destination_row..destination_row + target_width * bpp];

            for (x, destination) in destination_pixels.chunks_exact_mut(bpp).enumerate() {
                let source_x0 = x * source_width / target_width;
                let source_x1 = ((x + 1) * source_width)
                    .div_ceil(target_width)
                    .max(source_x0 + 1)
                    .min(source_width);

                let mut sums = [0u64; 4];
                for source_y in source_y0..source_y1 {
                    let row = source_y * source_width * bpp;
                    for source_x in source_x0..source_x1 {
                        let pixel = row + source_x * bpp;
                        for (channel, sum) in sums.iter_mut().take(bpp).enumerate() {
                            *sum += u64::from(self.data[pixel + channel]);
                        }
                    }
                }

                let samples = ((source_y1 - source_y0) * (source_x1 - source_x0)) as u64;
                for (channel, destination) in destination.iter_mut().enumerate() {
                    *destination = ((sums[channel] + samples / 2) / samples) as u8;
                }
            }
        }
    }
}

fn expected_len(size: Size, format: PixelFormat) -> usize {
    usize::try_from(size.area())
        .ok()
        .and_then(|pixels| pixels.checked_mul(format.bytes_per_pixel()))
        .unwrap_or(usize::MAX)
}

/// How [`Frame::scaled`] resamples.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Filter {
    #[default]
    Nearest,
    Area,
}

/// A clockwise display rotation from the container's metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Rotation {
    #[default]
    None,
    Clockwise90,
    Clockwise180,
    Clockwise270,
}

impl Rotation {
    /// Rounds an arbitrary metadata angle to the nearest quarter turn.
    pub fn from_degrees(degrees: i32) -> Self {
        match degrees.rem_euclid(360) {
            45..=134 => Self::Clockwise90,
            135..=224 => Self::Clockwise180,
            225..=314 => Self::Clockwise270,
            _ => Self::None,
        }
    }

    pub const fn swaps_dimensions(self) -> bool {
        matches!(self, Self::Clockwise90 | Self::Clockwise270)
    }
}

/// A bad frame is a length that disagrees with its geometry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameError {
    LengthMismatch { expected: usize, actual: usize },
}

impl fmt::Display for FrameError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LengthMismatch { expected, actual } => {
                write!(formatter, "frame length is {actual} bytes, expected {expected}")
            }
        }
    }
}

impl std::error::Error for FrameError {}

/// The xterm cube levels: `0` and `55 + 40 * n` for `n = 1..=5`.
const CUBE_LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];

/// The nearest xterm 256-colour index for `rgb`.
///
/// The cube is tried against the 24-step grey ramp and the closer of the two
/// wins, so a neutral pixel stays neutral instead of snapping to a cube corner.
/// The result is always in `16..=255`: the first sixteen entries are the ANSI
/// palette, which this mapping never selects.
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

/// The canonical RGB of an xterm 256-colour index in `16..=255`: the cube
/// entry or the grey-ramp step that [`index256`] selects.
///
/// `None` for the first sixteen indices, which are terminal-defined ANSI
/// colours rather than fixed RGB values.
pub fn palette_rgb(index: u8) -> Option<[u8; 3]> {
    match index {
        16..=231 => {
            let n = u16::from(index - 16);
            Some([
                CUBE_LEVELS[(n / 36) as usize],
                CUBE_LEVELS[((n / 6) % 6) as usize],
                CUBE_LEVELS[(n % 6) as usize],
            ])
        }
        232..=255 => {
            let level = (8 + 10 * u16::from(index - 232)) as u8;
            Some([level; 3])
        }
        _ => None,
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

// A test may `expect` with a message; production code may not.
#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn rgb(size: Size, data: Vec<u8>) -> Frame {
        Frame::new(size, PixelFormat::Rgb24, data).expect("a valid RGB frame")
    }

    #[test]
    fn primary_colours_map_to_their_cube_entries() {
        assert_eq!(index256([0, 0, 0]), 16);
        assert_eq!(index256([255, 0, 0]), 196);
        assert_eq!(index256([255, 255, 255]), 231);
    }

    #[test]
    fn neutral_greys_use_the_grey_ramp() {
        assert_eq!(index256([128, 128, 128]), 244);
        assert_eq!(index256([8, 8, 8]), 232);
        assert_eq!(index256([238, 238, 238]), 255);
    }

    #[test]
    fn palette_rgb_inverts_the_cube_and_grey_ramp() {
        assert_eq!(palette_rgb(16), Some([0, 0, 0]));
        assert_eq!(palette_rgb(196), Some([255, 0, 0]));
        assert_eq!(palette_rgb(231), Some([255, 255, 255]));
        assert_eq!(palette_rgb(232), Some([8, 8, 8]));
        assert_eq!(palette_rgb(255), Some([238, 238, 238]));
        assert_eq!(palette_rgb(0), None);
        assert_eq!(palette_rgb(15), None);
    }

    #[test]
    fn the_sixteen_palette_snaps_to_basic_and_bright_colours() {
        assert_eq!(index16([0, 0, 0]), 0);
        assert_eq!(index16([200, 0, 0]), 1);
        assert_eq!(index16([255, 0, 0]), 9);
        assert_eq!(index16([255, 255, 255]), 15);
        assert_eq!(index16([128, 128, 128]), 8);
    }

    #[test]
    fn a_wide_source_letterboxes_at_the_top_and_bottom() {
        let rect = fit(Size::new(1920, 1080), Size::new(800, 600), Fit::Contain);
        assert_eq!(rect, Rect::new(0, 75, 800, 450));
    }

    #[test]
    fn a_tall_source_letterboxes_at_the_left_and_right() {
        let rect = fit(Size::new(1080, 1920), Size::new(800, 600), Fit::Contain);
        assert_eq!(rect, Rect::new(231, 0, 338, 600));
    }

    #[test]
    fn an_exact_aspect_ratio_uses_the_whole_target() {
        let rect = fit(Size::new(1600, 1200), Size::new(800, 600), Fit::Contain);
        assert_eq!(rect, Rect::new(0, 0, 800, 600));
    }

    #[test]
    fn a_stretch_ignores_the_source_aspect_ratio() {
        let rect = fit(Size::new(1920, 1080), Size::new(800, 600), Fit::Stretch);
        assert_eq!(rect, Rect::new(0, 0, 800, 600));
    }

    #[test]
    fn an_empty_source_has_no_rectangle() {
        assert_eq!(fit(Size::ZERO, Size::new(800, 600), Fit::Contain), Rect::default());
        assert_eq!(fit(Size::new(1920, 1080), Size::ZERO, Fit::Contain), Rect::default());
    }

    #[test]
    fn cells_cover_the_fitted_pixels() {
        let grid = fit_cells(Size::new(1920, 1080), Grid::new(80, 24), CellMetrics::new(10, 20));
        assert_eq!(grid, Grid::new(80, 23));
    }

    #[test]
    fn a_size_under_the_pixel_budget_is_unchanged() {
        let size = Size::new(1920, 1080);
        assert_eq!(cap_pixels(size, 1920 * 1080), size);
        assert_eq!(cap_pixels(size, 0), size, "zero means no limit");
    }

    #[test]
    fn a_capped_size_fits_the_budget_and_keeps_its_shape() {
        let size = Size::new(3200, 1800);
        let capped = cap_pixels(size, 2_073_600);
        assert!(capped.area() <= 2_073_600, "{capped:?} exceeds the budget");
        // 16:9 within one column or row of truncation.
        let width = u64::from(capped.width);
        let height = u64::from(capped.height);
        assert!(
            (width * 9).abs_diff(height * 16) <= 16,
            "{capped:?} changed the aspect ratio"
        );
    }

    #[test]
    fn a_tiny_budget_still_leaves_one_pixel() {
        let capped = cap_pixels(Size::new(3200, 1800), 1);
        assert_eq!(capped, Size::new(1, 1));
    }

    #[test]
    fn an_extreme_aspect_ratio_still_fits_the_budget() {
        assert!(cap_pixels(Size::new(1_000_000, 3), 1_000).area() <= 1_000);
        assert!(cap_pixels(Size::new(3, 1_000_000), 1_000).area() <= 1_000);
        assert!(cap_pixels(Size::new(4000, 1), 1).area() <= 1);
    }

    #[test]
    fn an_empty_size_has_nothing_to_cap() {
        assert_eq!(cap_pixels(Size::ZERO, 1), Size::ZERO);
    }

    #[test]
    fn cells_are_zero_without_an_area_or_a_cell() {
        let source = Size::new(1920, 1080);
        assert_eq!(
            fit_cells(source, Grid::default(), CellMetrics::default()),
            Grid::default()
        );
        assert_eq!(
            fit_cells(source, Grid::new(80, 24), CellMetrics::new(0, 0)),
            Grid::default()
        );
        assert_eq!(
            fit_cells(Size::ZERO, Grid::new(80, 24), CellMetrics::default()),
            Grid::default()
        );
    }

    #[test]
    fn a_frame_rejects_a_length_that_does_not_match_its_geometry() {
        let error = Frame::new(Size::new(2, 2), PixelFormat::Rgb24, vec![0; 11]);
        assert_eq!(
            error,
            Err(FrameError::LengthMismatch {
                expected: 12,
                actual: 11
            })
        );
    }

    #[test]
    fn a_filled_rgb_frame_ignores_the_alpha_byte() {
        let frame = Frame::filled(Size::new(2, 1), PixelFormat::Rgb24, [1, 2, 3, 4]).expect("a filled frame");
        assert_eq!(frame.data(), &[1, 2, 3, 1, 2, 3]);
    }

    #[test]
    fn pixels_are_read_as_rgba() {
        let frame = rgb(Size::new(2, 1), vec![10, 20, 30, 40, 50, 60]);
        assert_eq!(frame.pixel(0, 0), Some([10, 20, 30, 255]));
        assert_eq!(frame.pixel(1, 0), Some([40, 50, 60, 255]));
        assert_eq!(frame.pixel(2, 0), None);
    }

    #[test]
    fn a_bgra_frame_stores_blue_green_red_alpha() {
        let frame = Frame::filled(Size::new(2, 1), PixelFormat::Bgra32, [10, 20, 30, 40]).expect("a filled frame");
        assert_eq!(frame.data(), &[30, 20, 10, 40, 30, 20, 10, 40]);
        assert_eq!(frame.pixel(0, 0), Some([10, 20, 30, 40]));
    }

    #[test]
    fn a_bgra_frame_rotates_without_swapping_its_channels() {
        // Two pixels stacked vertically: the quarter turn lands them side by
        // side, bottom first, each still in BGRA order.
        let frame = Frame::new(
            Size::new(1, 2),
            PixelFormat::Bgra32,
            vec![30, 20, 10, 40, 60, 50, 40, 70],
        )
        .expect("a frame");
        let rotated = frame.rotated(Rotation::Clockwise90).expect("a rotation");
        assert_eq!(rotated.format(), PixelFormat::Bgra32);
        assert_eq!(rotated.size(), Size::new(2, 1));
        assert_eq!(rotated.data(), &[60, 50, 40, 70, 30, 20, 10, 40]);
        assert_eq!(rotated.pixel(0, 0), Some([40, 50, 60, 70]));
        assert_eq!(rotated.pixel(1, 0), Some([10, 20, 30, 40]));
    }

    #[test]
    fn a_frame_hands_out_its_own_bytes() {
        let frame = rgb(Size::new(2, 1), vec![10, 20, 30, 40, 50, 60]);
        assert_eq!(frame.into_data(), vec![10, 20, 30, 40, 50, 60]);
    }

    #[test]
    fn nearest_repeats_a_single_pixel() {
        let frame = rgb(Size::new(1, 1), vec![9, 8, 7]);
        let scaled = frame.scaled(Size::new(2, 2), Filter::Nearest).expect("scaled");
        assert_eq!(scaled.data(), &[9, 8, 7, 9, 8, 7, 9, 8, 7, 9, 8, 7]);
    }

    #[test]
    fn the_area_filter_averages_a_two_by_two_block() {
        let frame = rgb(
            Size::new(2, 2),
            vec![
                255, 0, 0, // red
                0, 255, 0, // green
                0, 0, 255, // blue
                255, 255, 255, // white
            ],
        );
        let scaled = frame.scaled(Size::new(1, 1), Filter::Area).expect("scaled");
        assert_eq!(scaled.data(), &[128, 128, 128]);
    }

    #[test]
    fn a_quarter_turn_swaps_the_dimensions() {
        let frame = rgb(Size::new(2, 1), vec![10, 20, 30, 40, 50, 60]);
        let rotated = frame.rotated(Rotation::Clockwise90).expect("a rotation");
        assert_eq!(rotated.size(), Size::new(1, 2));
        assert_eq!(rotated.data(), &[10, 20, 30, 40, 50, 60]);
    }

    #[test]
    fn a_half_turn_reverses_the_pixels() {
        let frame = rgb(Size::new(2, 1), vec![10, 20, 30, 40, 50, 60]);
        let rotated = frame.rotated(Rotation::Clockwise180).expect("a rotation");
        assert_eq!(rotated.size(), Size::new(2, 1));
        assert_eq!(rotated.data(), &[40, 50, 60, 10, 20, 30]);
    }

    #[test]
    fn a_three_quarter_turn_is_the_counter_clockwise_quarter() {
        let frame = rgb(Size::new(2, 1), vec![10, 20, 30, 40, 50, 60]);
        let rotated = frame.rotated(Rotation::Clockwise270).expect("a rotation");
        assert_eq!(rotated.size(), Size::new(1, 2));
        assert_eq!(rotated.data(), &[40, 50, 60, 10, 20, 30]);
    }

    #[test]
    fn four_quarter_turns_return_the_original() {
        let frame = rgb(Size::new(3, 2), (0..18).collect::<Vec<u8>>());
        let mut rotated = frame.clone();
        for _ in 0..4 {
            rotated = rotated.rotated(Rotation::Clockwise90).expect("a rotation");
        }
        assert_eq!(rotated, frame);
    }

    #[test]
    fn rotation_keeps_the_alpha_channel() {
        let frame = Frame::new(Size::new(2, 1), PixelFormat::Rgba32, vec![1, 2, 3, 4, 5, 6, 7, 8]).expect("a frame");
        let rotated = frame.rotated(Rotation::Clockwise90).expect("a rotation");
        assert_eq!(rotated.size(), Size::new(1, 2));
        assert_eq!(rotated.data(), &[1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn metadata_angles_round_to_quarter_turns() {
        assert_eq!(Rotation::from_degrees(0), Rotation::None);
        assert_eq!(Rotation::from_degrees(44), Rotation::None);
        assert_eq!(Rotation::from_degrees(45), Rotation::Clockwise90);
        assert_eq!(Rotation::from_degrees(90), Rotation::Clockwise90);
        assert_eq!(Rotation::from_degrees(135), Rotation::Clockwise180);
        assert_eq!(Rotation::from_degrees(225), Rotation::Clockwise270);
        assert_eq!(Rotation::from_degrees(-90), Rotation::Clockwise270);
        assert_eq!(Rotation::from_degrees(315), Rotation::None);
    }

    #[test]
    fn an_empty_frame_rotates_to_an_empty_frame() {
        let frame = Frame::filled(Size::ZERO, PixelFormat::Rgb24, [0; 4]).expect("a frame");
        let rotated = frame.rotated(Rotation::Clockwise90).expect("a rotation");
        assert!(rotated.size().is_empty());
    }

    #[test]
    fn scaling_to_the_same_size_is_a_copy() {
        let frame = rgb(Size::new(2, 1), vec![1, 2, 3, 4, 5, 6]);
        let scaled = frame.scaled(frame.size(), Filter::Area).expect("scaled");
        assert_eq!(scaled, frame);
    }

    #[test]
    fn scaling_to_an_empty_size_produces_an_empty_frame() {
        let frame = rgb(Size::new(2, 1), vec![1, 2, 3, 4, 5, 6]);
        let scaled = frame.scaled(Size::ZERO, Filter::Area).expect("scaled");
        assert!(scaled.size().is_empty());
        assert!(scaled.data().is_empty());
    }

    proptest! {
        #[test]
        fn scaling_always_produces_the_requested_geometry(
            width in 1u32..64,
            height in 1u32..64,
            target_width in 1u32..64,
            target_height in 1u32..64,
            seed in any::<u8>(),
        ) {
            let size = Size::new(width, height);
            let data: Vec<u8> = (0..size.area())
                .flat_map(|index| {
                    let value = (index as u8).wrapping_add(seed);
                    [value, value.wrapping_add(1), value.wrapping_add(2)]
                })
                .collect();
            let frame = Frame::new(size, PixelFormat::Rgb24, data).expect("a valid frame");
            let target = Size::new(target_width, target_height);

            for filter in [Filter::Nearest, Filter::Area] {
                let scaled = frame.scaled(target, filter).expect("a scaled frame");
                prop_assert_eq!(scaled.size(), target);
                prop_assert_eq!(
                    scaled.data().len(),
                    usize::try_from(target.area()).expect("a small target") * 3
                );
            }
        }
    }
}
