//! The mel spectrogram VIBE was trained on: 64 bands by 256 frames for each 12-second excerpt, as in vibe.py.

use std::f64::consts::PI;

use super::weights::Weights;

pub(super) const SAMPLE_RATE: u32 = 22_050;
pub(super) const FFT_SIZE: usize = 2048;
pub(super) const HOP: usize = 1024;
pub(super) const BANDS: usize = 64;
pub(super) const FRAMES: usize = 256;
/// Samples one excerpt covers: the last frame's window ends here.
pub(super) const EXCERPT_SAMPLES: usize = (FRAMES - 1) * HOP + FFT_SIZE;

const BINS: usize = FFT_SIZE / 2 + 1;
const DB_LOW: f64 = -50.0;
const DB_HIGH: f64 = 50.0;

/// Turns excerpts into the byte levels the network reads.
pub(super) struct MelSpectrogram {
    window: Vec<f32>,
    fft: Fft,
    bands: Vec<Band>,
}

/// One mel filter: its weights over a contiguous run of frequency bins.
struct Band {
    first_bin: usize,
    weights: Vec<f64>,
}

impl MelSpectrogram {
    pub(super) fn load(weights: &mut Weights) -> Result<Self, String> {
        let ranges = weights.indices("mel.ranges", &[BANDS, 2])?;
        let total = ranges.chunks_exact(2).map(|range| usize::from(range[1])).sum::<usize>();
        let values = weights.floats("mel.weights", &[total])?;

        let mut bands = Vec::with_capacity(BANDS);
        let mut offset = 0;
        for range in ranges.chunks_exact(2) {
            let (first_bin, length) = (usize::from(range[0]), usize::from(range[1]));
            if first_bin + length > BINS {
                return Err("VIBE mel band lies outside the spectrum".into());
            }

            bands.push(Band {
                first_bin,
                weights: values[offset..offset + length].iter().map(|&weight| f64::from(weight)).collect(),
            });
            offset += length;
        }

        // scipy's periodic Hann window, rounded to single precision as vibe.py stores it.
        let window = (0..FFT_SIZE)
            .map(|n| (0.5 - 0.5 * (2.0 * PI * n as f64 / FFT_SIZE as f64).cos()) as f32)
            .collect();

        Ok(Self {
            window,
            fft: Fft::new(FFT_SIZE),
            bands,
        })
    }

    /// Levels 0 to 255 for one excerpt of `EXCERPT_SAMPLES` samples at 22.05 kHz, laid out band by band.
    pub(super) fn levels(&self, samples: &[f32]) -> Vec<u8> {
        debug_assert_eq!(samples.len(), EXCERPT_SAMPLES);
        let mut levels = vec![0; BANDS * FRAMES];
        let mut real = vec![0.0; FFT_SIZE];
        let mut imaginary = vec![0.0; FFT_SIZE];
        let mut power = vec![0.0; BINS];

        for frame in 0..FRAMES {
            let segment = &samples[frame * HOP..frame * HOP + FFT_SIZE];
            for ((value, &sample), &window) in real.iter_mut().zip(segment).zip(&self.window) {
                // The product is single precision and the transform double precision, as numpy computes them.
                *value = f64::from(sample * window);
            }

            imaginary.fill(0.0);
            self.fft.transform(&mut real, &mut imaginary);
            for (bin, value) in power.iter_mut().enumerate() {
                *value = real[bin] * real[bin] + imaginary[bin] * imaginary[bin];
            }

            for (band, filter) in self.bands.iter().enumerate() {
                let energy = filter
                    .weights
                    .iter()
                    .zip(&power[filter.first_bin..])
                    .map(|(weight, power)| weight * power)
                    .sum::<f64>();
                levels[band * FRAMES + frame] = level(energy);
            }
        }

        levels
    }
}

/// Decibels clipped to -50..50 and mapped to 0..255, truncating as numpy's conversion to bytes does.
fn level(energy: f64) -> u8 {
    let decibels = 10.0 * (energy + 1e-10).log10();

    (((decibels - DB_LOW) / (DB_HIGH - DB_LOW)).clamp(0.0, 1.0) * 255.0) as u8
}

/// An in-place radix-2 complex transform of a fixed power-of-two size.
struct Fft {
    reversed: Vec<usize>,
    cosines: Vec<f64>,
    sines: Vec<f64>,
}

impl Fft {
    fn new(size: usize) -> Self {
        debug_assert!(size.is_power_of_two());
        let bits = size.trailing_zeros();

        Self {
            reversed: (0..size).map(|index| index.reverse_bits() >> (usize::BITS - bits)).collect(),
            cosines: (0..size / 2).map(|k| (2.0 * PI * k as f64 / size as f64).cos()).collect(),
            sines: (0..size / 2).map(|k| -(2.0 * PI * k as f64 / size as f64).sin()).collect(),
        }
    }

    fn transform(&self, real: &mut [f64], imaginary: &mut [f64]) {
        let size = real.len();
        for (index, &target) in self.reversed.iter().enumerate() {
            if target > index {
                real.swap(index, target);
                imaginary.swap(index, target);
            }
        }

        let mut length = 2;
        while length <= size {
            let half = length / 2;
            let stride = size / length;
            for start in (0..size).step_by(length) {
                for k in 0..half {
                    let (cos, sin) = (self.cosines[k * stride], self.sines[k * stride]);
                    let (even, odd) = (start + k, start + k + half);
                    let odd_real = real[odd] * cos - imaginary[odd] * sin;
                    let odd_imaginary = real[odd] * sin + imaginary[odd] * cos;
                    real[odd] = real[even] - odd_real;
                    imaginary[odd] = imaginary[even] - odd_imaginary;
                    real[even] += odd_real;
                    imaginary[even] += odd_imaginary;
                }
            }

            length *= 2;
        }
    }
}
