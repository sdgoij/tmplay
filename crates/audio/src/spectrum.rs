//! Spectrum and waveform analysis for the audio-only visualisations.
//!
//! The analysis is the audio DSP this crate owns, so it is the one module that
//! carries the workspace's float exception: the samples are f32 by the device's
//! contract and a windowed FFT is float arithmetic. Nothing here crosses into
//! the player except whole-number band levels and quantised wave samples.
//!
//! The transform is a hand-written radix-2 FFT over one Hann-windowed 1024-frame
//! block. A visualiser only needs tens of bands at a few dozen frames a second,
//! so this is cheaper than a dependency and keeps the ring small.

#![allow(clippy::float_arithmetic)]

use std::f32::consts::PI;

use crate::SAMPLE_RATE;

/// The window the transform sees.
pub const FFT_SIZE: usize = 1024;
/// The number of frequency bands the player draws.
pub const BANDS: usize = 32;
/// The oscilloscope's history, one quantised sample per column at most.
pub const WAVE_SAMPLES: usize = 512;

/// The lowest and highest frequencies the logarithmic bands cover.
const LOW_HZ: f32 = 40.0;
const HIGH_HZ: f32 = 16_000.0;
/// A band's magnitude in decibels is mapped from this floor to 0 dB.
const FLOOR_DB: f32 = -60.0;

/// Turns decoded stereo samples into band levels and a waveform.
///
/// `push` is called with the same interleaved f32 stereo the device receives.
/// The most recent window is transformed, so a visual frame always describes
/// the newest audio; a paused playback simply stops pushing and the last frame
/// stays on screen.
pub struct Analyzer {
    /// The last [`FFT_SIZE`] downmixed samples, oldest at `at` when wrapped.
    history: Vec<f32>,
    at: usize,
    window: Vec<f32>,
    edges: [usize; BANDS + 1],
    bands: [u8; BANDS],
    wave: [i8; WAVE_SAMPLES],
    wave_at: usize,
    real: Vec<f32>,
    imag: Vec<f32>,
}

impl Default for Analyzer {
    fn default() -> Self {
        Self::new()
    }
}

impl Analyzer {
    pub fn new() -> Self {
        let window = (0..FFT_SIZE)
            .map(|index| 0.5 - 0.5 * (2.0 * PI * index as f32 / (FFT_SIZE - 1) as f32).cos())
            .collect();
        let mut edges = [0usize; BANDS + 1];
        for (band, edge) in edges.iter_mut().enumerate() {
            let fraction = band as f32 / BANDS as f32;
            let hz = LOW_HZ * (HIGH_HZ / LOW_HZ).powf(fraction);
            let bin = (hz * FFT_SIZE as f32 / SAMPLE_RATE as f32).round() as usize;
            *edge = bin.clamp(1, FFT_SIZE / 2);
        }
        Self {
            history: vec![0.0; FFT_SIZE],
            at: 0,
            window,
            edges,
            bands: [0; BANDS],
            wave: [0; WAVE_SAMPLES],
            wave_at: 0,
            real: vec![0.0; FFT_SIZE],
            imag: vec![0.0; FFT_SIZE],
        }
    }

    /// Consumes interleaved left/right samples and updates the analysis.
    pub fn push(&mut self, samples: &[f32]) {
        let mut pushed = false;
        for [left, right] in samples.as_chunks::<2>().0 {
            let mono = (left + right) * 0.5;
            self.history[self.at] = mono;
            self.at = (self.at + 1) % FFT_SIZE;
            self.wave[self.wave_at] = quantise(mono);
            self.wave_at = (self.wave_at + 1) % WAVE_SAMPLES;
            pushed = true;
        }
        if pushed {
            self.analyse();
        }
    }

    /// The current level of each band, 0 (silence) to 255 (full scale).
    pub fn bands(&self) -> &[u8; BANDS] {
        &self.bands
    }

    /// The newest [`WAVE_SAMPLES`] mono samples, oldest first.
    pub fn wave(&self) -> [i8; WAVE_SAMPLES] {
        let mut ordered = [0i8; WAVE_SAMPLES];
        for (index, value) in ordered.iter_mut().enumerate() {
            *value = self.wave[(self.wave_at + index) % WAVE_SAMPLES];
        }
        ordered
    }

    /// Drops the history after a seek, so the old position cannot colour the
    /// first frame of the new one.
    pub fn reset(&mut self) {
        self.history.fill(0.0);
        self.at = 0;
        self.bands = [0; BANDS];
        self.wave = [0; WAVE_SAMPLES];
        self.wave_at = 0;
    }

    /// Transforms the newest window and maps the bins onto the bands.
    fn analyse(&mut self) {
        for index in 0..FFT_SIZE {
            let sample = self.history[(self.at + index) % FFT_SIZE] * self.window[index];
            self.real[index] = sample;
            self.imag[index] = 0.0;
        }
        fft(&mut self.real, &mut self.imag);

        for band in 0..BANDS {
            let from = self.edges[band];
            let to = self.edges[band + 1].max(from + 1);
            let mut peak = 0.0f32;
            for bin in from..to.min(FFT_SIZE / 2) {
                let magnitude = (self.real[bin] * self.real[bin] + self.imag[bin] * self.imag[bin]).sqrt();
                peak = peak.max(magnitude);
            }
            // A full-scale sine puts its energy in one bin at about half the
            // transform's length; normalising there makes 0 dB the ceiling.
            let normalised = peak / (FFT_SIZE as f32 * 0.5);
            let db = 20.0 * (normalised + 1e-9).log10();
            let level = (db - FLOOR_DB) / -FLOOR_DB * 255.0;
            self.bands[band] = level.clamp(0.0, 255.0) as u8;
        }
    }
}

/// In-place iterative radix-2 Cooley-Tukey transform.
fn fft(real: &mut [f32], imag: &mut [f32]) {
    let n = real.len();
    let mut reversed = 0usize;
    for index in 1..n {
        let mut bit = n >> 1;
        while reversed & bit != 0 {
            reversed ^= bit;
            bit >>= 1;
        }
        reversed |= bit;
        if index < reversed {
            real.swap(index, reversed);
            imag.swap(index, reversed);
        }
    }

    let mut len = 2;
    while len <= n {
        let angle = -2.0 * PI / len as f32;
        let step_re = angle.cos();
        let step_im = angle.sin();
        for start in (0..n).step_by(len) {
            let mut w_re = 1.0;
            let mut w_im = 0.0;
            for offset in 0..len / 2 {
                let a = start + offset;
                let b = a + len / 2;
                let v_re = real[b] * w_re - imag[b] * w_im;
                let v_im = real[b] * w_im + imag[b] * w_re;
                real[b] = real[a] - v_re;
                imag[b] = imag[a] - v_im;
                real[a] += v_re;
                imag[a] += v_im;
                let next_re = w_re * step_re - w_im * step_im;
                w_im = w_re * step_im + w_im * step_re;
                w_re = next_re;
            }
        }
        len <<= 1;
    }
}

/// Maps a mono sample in `-1..=1` onto the signed byte a renderer can draw.
fn quantise(sample: f32) -> i8 {
    (sample * 127.0).clamp(-127.0, 127.0) as i8
}

#[cfg(test)]
// A test may `expect` with a message; production code may not.
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    fn stereo(mono: &[f32]) -> Vec<f32> {
        mono.iter().flat_map(|sample| [*sample, *sample]).collect()
    }

    fn sine(hz: f32, amplitude: f32, frames: usize) -> Vec<f32> {
        (0..frames)
            .map(|index| amplitude * (2.0 * PI * hz * index as f32 / SAMPLE_RATE as f32).sin())
            .collect()
    }

    fn band_of(analyzer: &Analyzer, hz: f32) -> usize {
        let bin = (hz * FFT_SIZE as f32 / SAMPLE_RATE as f32).round() as usize;
        analyzer.edges.iter().rposition(|edge| *edge <= bin).unwrap_or(0)
    }

    #[test]
    fn silence_has_no_level_and_no_wave() {
        let mut analyzer = Analyzer::new();
        analyzer.push(&vec![0.0; FFT_SIZE * 2]);
        assert_eq!(analyzer.bands(), &[0; BANDS]);
        assert!(analyzer.wave().iter().all(|sample| *sample == 0));
    }

    #[test]
    fn a_sine_peaks_in_its_own_band() {
        let mut analyzer = Analyzer::new();
        analyzer.push(&stereo(&sine(440.0, 0.9, FFT_SIZE)));

        let peak = band_of(&analyzer, 440.0);
        assert!(analyzer.bands()[peak] > 150, "{:?}", analyzer.bands());
        // A pure tone near the floor has nothing in the top of the range.
        let high = band_of(&analyzer, 12_000.0);
        assert!(analyzer.bands()[high] < 40, "{:?}", analyzer.bands());
    }

    #[test]
    fn a_louder_tone_raises_its_band() {
        let mut quiet = Analyzer::new();
        quiet.push(&stereo(&sine(440.0, 0.05, FFT_SIZE)));
        let mut loud = Analyzer::new();
        loud.push(&stereo(&sine(440.0, 0.95, FFT_SIZE)));

        let band = band_of(&quiet, 440.0);
        assert!(loud.bands()[band] > quiet.bands()[band]);
    }

    #[test]
    fn the_wave_tracks_the_newest_samples() {
        let mut analyzer = Analyzer::new();
        analyzer.push(&stereo(&[0.5; 8]));
        let wave = analyzer.wave();
        let newest = wave.iter().rev().take(8);
        assert!(newest.clone().all(|sample| *sample > 60), "{:?}", &wave[..]);
    }

    #[test]
    fn a_reset_clears_the_last_position() {
        let mut analyzer = Analyzer::new();
        analyzer.push(&stereo(&sine(440.0, 0.9, FFT_SIZE)));
        analyzer.reset();
        assert_eq!(analyzer.bands(), &[0; BANDS]);
        assert!(analyzer.wave().iter().all(|sample| *sample == 0));
    }

    #[test]
    fn the_edges_rise_from_the_bass_to_the_treble() {
        let analyzer = Analyzer::new();
        assert!(analyzer.edges.windows(2).all(|pair| pair[0] <= pair[1]));
        assert_eq!(analyzer.edges[0], 1);
        // 16 kHz at 48 kHz over 1024 frames is bin 341, below Nyquist's 512.
        assert_eq!(*analyzer.edges.last().expect("the top edge"), 341);
        assert!(analyzer.edges.iter().all(|edge| *edge < FFT_SIZE / 2));
    }
}
