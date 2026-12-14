//! The VIBE v1 network: a strided stem, five residual stages and one linear layer, as vibe.py's `FacetNet` with
//! width 16 and the fast stem. Batch normalisation is already folded into each convolution's weights and bias.

use super::spectrogram::{BANDS, FRAMES};
use super::weights::Weights;

pub(crate) const FACETS: usize = 9;
pub(crate) const PER_FACET: usize = 8;
pub(crate) const DIMENSIONS: usize = FACETS * PER_FACET;

const WIDTH: usize = 16;
/// Input and output channels of each residual stage.
const STAGES: [(usize, usize); 5] = [
    (WIDTH, WIDTH),
    (WIDTH, 2 * WIDTH),
    (2 * WIDTH, 4 * WIDTH),
    (4 * WIDTH, 8 * WIDTH),
    (8 * WIDTH, 8 * WIDTH),
];
/// The stages after which the picture is halved in both directions.
const POOLED_STAGES: usize = 4;

pub(super) struct Network {
    stem: Convolution,
    stages: Vec<Stage>,
    embed_weight: Vec<f32>,
    embed_bias: Vec<f32>,
}

/// One residual stage: two 3×3 convolutions, plus a 1×1 projection where the channel count changes.
struct Stage {
    first: Convolution,
    second: Convolution,
    projection: Option<Convolution>,
}

/// A square convolution with padding `size / 2`, its weights laid out output, input, row, column.
struct Convolution {
    outputs: usize,
    inputs: usize,
    size: usize,
    stride: usize,
    weight: Vec<f32>,
    bias: Option<Vec<f32>>,
}

/// One weight of a kernel and where it reads relative to the output position.
#[derive(Clone, Copy)]
struct Tap {
    weight: f32,
    row_shift: isize,
    column_shift: isize,
}

/// Channels of equal-sized planes, each stored row by row.
struct Planes {
    channels: usize,
    height: usize,
    width: usize,
    values: Vec<f32>,
}

impl Network {
    pub(super) fn load(weights: &mut Weights) -> Result<Self, String> {
        let stem = Convolution::load(weights, "stem", 1, WIDTH, 3, 2, true)?;
        let stages = STAGES
            .iter()
            .enumerate()
            .map(|(index, &(inputs, outputs))| {
                let name = format!("stages.{index}");

                Ok(Stage {
                    first: Convolution::load(weights, &format!("{name}.a"), inputs, outputs, 3, 1, true)?,
                    second: Convolution::load(weights, &format!("{name}.b"), outputs, outputs, 3, 1, true)?,
                    projection: (inputs != outputs)
                        .then(|| Convolution::load(weights, &format!("{name}.skip"), inputs, outputs, 1, 1, false))
                        .transpose()?,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        let features = 2 * STAGES[STAGES.len() - 1].1;

        Ok(Self {
            stem,
            stages,
            embed_weight: weights.floats("embed.weight", &[DIMENSIONS, features])?,
            embed_bias: weights.floats("embed.bias", &[DIMENSIONS])?,
        })
    }

    /// The 72 numbers for one excerpt's spectrogram levels, each facet of eight scaled to length 1.
    pub(super) fn embed(&self, levels: &[u8]) -> [f32; DIMENSIONS] {
        let mut planes = Planes::from_levels(levels);
        planes = self.stem.apply(&planes);
        planes.relu();

        for (index, stage) in self.stages.iter().enumerate() {
            planes = stage.apply(&planes);
            if index < POOLED_STAGES {
                planes = planes.max_pool();
            }
        }

        let features = planes.mean_and_max();
        let mut vector = [0.0; DIMENSIONS];
        for (output, (row, bias)) in vector
            .iter_mut()
            .zip(self.embed_weight.chunks_exact(features.len()).zip(&self.embed_bias))
        {
            *output = bias + row.iter().zip(&features).map(|(weight, feature)| weight * feature).sum::<f32>();
        }

        for facet in vector.chunks_exact_mut(PER_FACET) {
            let length = facet.iter().map(|value| value * value).sum::<f32>().sqrt().max(1e-12);
            facet.iter_mut().for_each(|value| *value /= length);
        }

        vector
    }
}

impl Stage {
    fn apply(&self, input: &Planes) -> Planes {
        let mut inner = self.first.apply(input);
        inner.relu();
        let mut output = self.second.apply(&inner);

        match &self.projection {
            Some(projection) => output.add(&projection.apply(input)),
            None => output.add(input),
        }

        output.relu();

        output
    }
}

impl Convolution {
    fn load(weights: &mut Weights, name: &str, inputs: usize, outputs: usize, size: usize, stride: usize, biased: bool) -> Result<Self, String> {
        Ok(Self {
            outputs,
            inputs,
            size,
            stride,
            weight: weights.floats(&format!("{name}.weight"), &[outputs, inputs, size, size])?,
            bias: biased.then(|| weights.floats(&format!("{name}.bias"), &[outputs])).transpose()?,
        })
    }

    fn apply(&self, input: &Planes) -> Planes {
        debug_assert_eq!(input.channels, self.inputs);
        let pad = self.size / 2;
        let height = (input.height + 2 * pad - self.size) / self.stride + 1;
        let width = (input.width + 2 * pad - self.size) / self.stride + 1;
        let mut output = Planes::zeros(self.outputs, height, width);

        for channel in 0..self.outputs {
            let plane = &mut output.values[channel * height * width..(channel + 1) * height * width];
            if let Some(bias) = &self.bias {
                plane.fill(bias[channel]);
            }

            for source in 0..self.inputs {
                let kernel = &self.weight[(channel * self.inputs + source) * self.size * self.size..][..self.size * self.size];
                for (offset, &weight) in kernel.iter().enumerate() {
                    let tap = Tap {
                        weight,
                        row_shift: (offset / self.size) as isize - pad as isize,
                        column_shift: (offset % self.size) as isize - pad as isize,
                    };
                    input.accumulate(source, plane, width, tap, self.stride);
                }
            }
        }

        output
    }
}

impl Planes {
    fn zeros(channels: usize, height: usize, width: usize) -> Self {
        Self {
            channels,
            height,
            width,
            values: vec![0.0; channels * height * width],
        }
    }

    /// The network's input: one channel of bands by frames, scaled as vibe.py's `to_input`.
    fn from_levels(levels: &[u8]) -> Self {
        debug_assert_eq!(levels.len(), BANDS * FRAMES);

        Self {
            channels: 1,
            height: BANDS,
            width: FRAMES,
            values: levels.iter().map(|&level| (f32::from(level) / 255.0 - 0.5) / 0.2).collect(),
        }
    }

    fn plane(&self, channel: usize) -> &[f32] {
        &self.values[channel * self.height * self.width..(channel + 1) * self.height * self.width]
    }

    /// Adds one kernel tap of this channel to an output plane, reading every `stride`-th sample. Taps outside the input
    /// read zero, which is the convolution's padding.
    fn accumulate(&self, channel: usize, output: &mut [f32], output_width: usize, tap: Tap, stride: usize) {
        let input = self.plane(channel);

        for (row, output_row) in output.chunks_exact_mut(output_width).enumerate() {
            let input_row = (row * stride) as isize + tap.row_shift;
            if input_row < 0 || input_row >= self.height as isize {
                continue;
            }

            let input_row = &input[input_row as usize * self.width..][..self.width];
            if stride == 1 {
                // The contiguous form lets the compiler vectorise the inner loop.
                let first = (-tap.column_shift).max(0) as usize;
                let last = (self.width as isize - tap.column_shift).min(output_width as isize).max(0) as usize;
                if first >= last {
                    continue;
                }

                let shifted = &input_row[(first as isize + tap.column_shift) as usize..(last as isize + tap.column_shift) as usize];
                for (value, &sample) in output_row[first..last].iter_mut().zip(shifted) {
                    *value += tap.weight * sample;
                }
            } else {
                for (column, value) in output_row.iter_mut().enumerate() {
                    let input_column = (column * stride) as isize + tap.column_shift;
                    if input_column >= 0 && input_column < self.width as isize {
                        *value += tap.weight * input_row[input_column as usize];
                    }
                }
            }
        }
    }

    fn relu(&mut self) {
        self.values.iter_mut().for_each(|value| *value = value.max(0.0));
    }

    fn add(&mut self, other: &Planes) {
        debug_assert_eq!(self.values.len(), other.values.len());
        self.values.iter_mut().zip(&other.values).for_each(|(value, other)| *value += other);
    }

    /// The largest of each 2×2 block, halving both directions.
    fn max_pool(&self) -> Planes {
        let (height, width) = (self.height / 2, self.width / 2);
        let mut output = Planes::zeros(self.channels, height, width);

        for channel in 0..self.channels {
            let input = self.plane(channel);
            for row in 0..height {
                for column in 0..width {
                    let top = (2 * row) * self.width + 2 * column;
                    let bottom = top + self.width;
                    output.values[(channel * height + row) * width + column] =
                        input[top].max(input[top + 1]).max(input[bottom]).max(input[bottom + 1]);
                }
            }
        }

        output
    }

    /// Each channel's mean, then each channel's largest value.
    fn mean_and_max(&self) -> Vec<f32> {
        let count = (self.height * self.width) as f32;
        let means = (0..self.channels).map(|channel| self.plane(channel).iter().sum::<f32>() / count);
        let maxima = (0..self.channels).map(|channel| self.plane(channel).iter().copied().fold(f32::NEG_INFINITY, f32::max));

        means.chain(maxima).collect()
    }
}
