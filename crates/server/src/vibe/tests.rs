use std::path::PathBuf;

use super::embedding::Model;
use super::excerpts::excerpt_starts;
use super::network::PER_FACET;
use super::resample::{design_filter, resample};
use super::{embed_file, TrackEmbedding};

/// scipy's 41-tap filter for halving the sample rate, as the VIBE demo's embed.js lists it, in single precision: the
/// centre tap, then the odd taps either side of it. The even taps are zero.
const HALF_RATE_CENTRE: f32 = 0.500_258_74;
const HALF_RATE_ODD_TAPS: [f32; 10] = [
    0.316_700_34,
    -0.100_930_2,
    0.055_288_285,
    -0.034_340_18,
    0.022_023_12,
    -0.013_989_973,
    0.008_556_559,
    -0.004_894_834_5,
    0.002_508_966_7,
    -0.001_051_458_8,
];

/// VIBE v1's vectors for `test_signal`, from `python -I scripts/vibe_model.py reference`. That script follows vibe.py
/// with the published single-precision weights, so these check the built-in blob, spectrogram and network together.
const REFERENCE_OPENING: [f32; 72] = [
    0.371583, -0.134574, -0.499011, 0.623709, -0.066355, 0.147933, -0.166246, 0.389701, //
    -0.205631, -0.299220, -0.312054, 0.538096, 0.118388, 0.138778, -0.642510, -0.187523, //
    0.235165, -0.206306, 0.605693, 0.033589, 0.680166, 0.061771, -0.061885, -0.252728, //
    0.022695, 0.363717, 0.072664, -0.361335, 0.231845, 0.737718, -0.145757, 0.334852, //
    -0.305022, 0.294182, 0.412127, 0.609140, 0.297634, -0.234370, 0.017128, 0.368388, //
    -0.611843, -0.141932, 0.082773, -0.509587, -0.339196, 0.469193, 0.048055, -0.038311, //
    -0.013906, 0.142241, 0.362747, -0.260257, -0.537001, 0.670914, -0.144052, 0.144945, //
    0.112647, -0.156986, 0.351756, 0.591266, -0.463234, -0.119141, 0.488202, -0.149052, //
    -0.251443, -0.096247, -0.249683, 0.466930, -0.670801, -0.407064, 0.060276, 0.166853, //
];
const REFERENCE_BODY: [f32; 72] = [
    0.099298, -0.054506, -0.525172, 0.509280, -0.083868, 0.311715, 0.126574, 0.563336, //
    -0.206444, -0.194620, -0.158940, 0.610349, 0.096368, 0.115281, -0.615691, -0.304813, //
    0.066519, -0.292093, 0.375992, -0.250526, 0.751118, -0.088732, 0.122214, -0.307485, //
    0.028546, 0.221878, 0.097368, -0.292129, 0.215902, 0.824698, -0.279820, 0.163946, //
    -0.296377, 0.303138, 0.439590, 0.658034, -0.263625, -0.176931, 0.166363, 0.194656, //
    -0.426435, 0.270941, 0.017315, -0.614697, -0.471792, 0.226892, -0.113549, 0.221378, //
    -0.049882, 0.182799, 0.243268, -0.245660, -0.510388, 0.711269, -0.180916, 0.190211, //
    0.126109, -0.256605, 0.559277, 0.287505, -0.230021, -0.278394, 0.598597, -0.016461, //
    -0.110127, -0.026507, -0.594722, 0.406642, -0.349275, -0.377612, 0.313037, -0.220546, //
];

const TEST_RATE: usize = 22_050;
const TEST_SECONDS: usize = 70;

/// A removable file for one test.
struct TemporaryFile(PathBuf);

impl Drop for TemporaryFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// 70 seconds of 16-bit mono at 22.05 kHz: a sawtooth whose pitch drops every seven seconds, quiet noise, and a burst
/// of loud noise every half second. Integer arithmetic only, matching `test_signal` in scripts/vibe_model.py.
fn test_signal() -> Vec<i16> {
    let mut state = 1u64;

    (0..TEST_RATE * TEST_SECONDS)
        .map(|index| {
            state = (state * 1_103_515_245 + 12_345) % (1 << 31);
            let noise = ((state >> 15) % 4096) as i64;
            let period = 40 + 13 * (index / (TEST_RATE * 7)) as i64;
            let saw = (index as i64 % period) * 12_000 / period - 6_000;
            let burst = index % (TEST_RATE / 2) < TEST_RATE / 16;
            let value = saw + if burst { noise * 4 - 8_192 } else { noise / 2 - 1_024 };

            value.clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16
        })
        .collect()
}

fn write_wave(samples: &[i16], rate: u32) -> TemporaryFile {
    let data = samples.iter().flat_map(|sample| sample.to_le_bytes()).collect::<Vec<_>>();
    let mut bytes = Vec::with_capacity(44 + data.len());
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&rate.to_le_bytes());
    bytes.extend_from_slice(&(rate * 2).to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&(data.len() as u32).to_le_bytes());
    bytes.extend(data);

    let file = TemporaryFile(std::env::temp_dir().join(format!("phonolite-vibe-{}.wav", uuid::Uuid::new_v4())));
    std::fs::write(&file.0, bytes).unwrap();

    file
}

fn assert_unit_facets(vector: &[f32]) {
    for facet in vector.chunks_exact(PER_FACET) {
        let length = facet.iter().map(|value| value * value).sum::<f32>().sqrt();
        assert!((length - 1.0).abs() < 1e-4, "facet length {length}");
    }
}

/// The built-in weights are half precision, so values may differ from the single-precision reference in the third
/// decimal place.
fn assert_close(label: &str, actual: &[f32], expected: &[f32]) {
    let worst = actual
        .iter()
        .zip(expected)
        .map(|(actual, expected)| (actual - expected).abs())
        .fold(0.0, f32::max);
    assert!(worst < 0.005, "{label} differs from the reference by up to {worst}");
}

#[test]
fn halving_filter_matches_scipy() {
    let filter = design_filter(1, 2);
    assert_eq!(filter.len(), 41);
    assert!((filter[20] - HALF_RATE_CENTRE).abs() < 1e-6);

    for (index, expected) in HALF_RATE_ODD_TAPS.iter().enumerate() {
        let distance = 2 * index + 1;
        assert!((filter[20 - distance] - expected).abs() < 1e-6, "tap -{distance}");
        assert!((filter[20 + distance] - expected).abs() < 1e-6, "tap +{distance}");
    }

    for distance in (2..=20).step_by(2) {
        assert!(
            filter[20 - distance].abs() < 1e-6 && filter[20 + distance].abs() < 1e-6,
            "tap ±{distance}"
        );
    }
}

#[test]
fn resampling_keeps_a_steady_level_and_the_expected_length() {
    for rate in [44_100usize, 48_000, 96_000] {
        let input = vec![0.5f32; rate];
        let output = resample(&input, TEST_RATE, rate);
        assert_eq!(output.len(), TEST_RATE, "{rate} Hz");

        // Away from both ends, where the filter reaches past the signal, the level is unchanged.
        for value in &output[1_000..TEST_RATE - 1_000] {
            assert!((value - 0.5).abs() < 1e-3, "{rate} Hz gives {value}");
        }
    }
}

#[test]
fn excerpts_start_where_vibe_py_places_them() {
    assert_eq!(excerpt_starts(100), [0; 5]);
    assert_eq!(excerpt_starts(646), [0, 390, 390, 390, 390]);
    assert_eq!(excerpt_starts(5_000), [0, 1_157, 2_182, 3_206, 4_231]);
}

#[test]
fn builtin_weights_load_completely() {
    assert!(Model::builtin().is_ok());
}

#[test]
fn embedding_matches_the_published_model() {
    let file = write_wave(&test_signal(), TEST_RATE as u32);

    let TrackEmbedding { opening, body } = embed_file(&file.0).unwrap();

    assert_unit_facets(&opening);
    assert_close("opening", &opening, &REFERENCE_OPENING);
    assert_close("body", &body, &REFERENCE_BODY);
}
