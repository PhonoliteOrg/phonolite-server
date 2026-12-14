//! Rational resampling as scipy's `resample_poly` does it with its default Kaiser window, which vibe.py uses to
//! bring audio to 22.05 kHz. A different filter dulls the top of the spectrum differently and shifts the vectors.

use std::f64::consts::PI;

const KAISER_BETA: f64 = 5.0;

/// `samples` at a rate of `down` becomes the same signal at a rate of `up`, with zeros beyond both ends.
pub(super) fn resample(samples: &[f32], up: usize, down: usize) -> Vec<f32> {
    let divisor = gcd(up, down);
    let (up, down) = (up / divisor, down / divisor);
    if up == 1 && down == 1 {
        return samples.to_vec();
    }

    let filter = design_filter(up, down);
    let half_length = filter.len() / 2;
    let output_length = (samples.len() * up).div_ceil(down);

    // Output sample i is centred on position half_length + i * down of the input stretched by `up` with zeros between
    // samples, so only every `up`-th filter tap meets a real input sample.
    (0..output_length)
        .map(|index| {
            let centre = half_length + index * down;
            let mut tap = centre % up;
            let mut sum = 0.0f64;
            while tap < filter.len() && tap <= centre {
                let source = (centre - tap) / up;
                if source < samples.len() {
                    sum += f64::from(filter[tap]) * f64::from(samples[source]);
                }

                tap += up;
            }

            sum as f32
        })
        .collect()
}

/// scipy's `firwin(2 * half_length + 1, 1 / max(up, down), window=("kaiser", 5.0))` in single precision, scaled by
/// `up`, with half_length ten times the larger rate factor.
pub(super) fn design_filter(up: usize, down: usize) -> Vec<f32> {
    let larger = up.max(down);
    let half_length = 10 * larger;
    let cutoff = 1.0 / larger as f64;

    let mut filter = (0..=2 * half_length)
        .map(|index| {
            let offset = index as f64 - half_length as f64;
            let window = bessel_i0(KAISER_BETA * (1.0 - (offset / half_length as f64).powi(2)).sqrt()) / bessel_i0(KAISER_BETA);

            cutoff * sinc(cutoff * offset) * window
        })
        .collect::<Vec<f64>>();
    let total = filter.iter().sum::<f64>();
    filter.iter_mut().for_each(|tap| *tap /= total);

    filter.into_iter().map(|tap| tap as f32 * up as f32).collect()
}

/// numpy's normalised sinc, sin(πx) / (πx).
fn sinc(x: f64) -> f64 {
    if x == 0.0 {
        1.0
    } else {
        (PI * x).sin() / (PI * x)
    }
}

/// The modified Bessel function of the first kind, order zero, from its power series.
fn bessel_i0(x: f64) -> f64 {
    let quarter_square = x * x / 4.0;
    let mut term = 1.0;
    let mut sum = 1.0;
    let mut k = 1.0;
    while term > sum * 1e-17 {
        term *= quarter_square / (k * k);
        sum += term;
        k += 1.0;
    }

    sum
}

fn gcd(mut a: usize, mut b: usize) -> usize {
    while b != 0 {
        (a, b) = (b, a % b);
    }

    a
}
