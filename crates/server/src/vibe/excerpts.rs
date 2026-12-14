//! The five excerpts VIBE reads from a track, at 22.05 kHz mono: the opening, then four spread over the body.
//!
//! Positions, margins and rounding follow vibe.py's `excerpt_frames` and `_read_excerpt`, so an excerpt starts on the
//! same sample the model saw in training.

use std::f32::consts::FRAC_1_SQRT_2;
use std::path::Path;

use super::resample::resample;
use super::spectrogram::{EXCERPT_SAMPLES, FFT_SIZE, FRAMES, HOP, SAMPLE_RATE};
use crate::transcode::{PcmBlock, PcmReader};

pub(super) const EXCERPTS: usize = 5;

/// The frame where the body of a track starts, 30 seconds in.
const BODY_FROM: usize = 30 * SAMPLE_RATE as usize / HOP;
/// Source samples read beyond each end of an excerpt, so the resampling filter has real audio under it.
const MARGIN: i64 = 2048;

/// The audio of one track's excerpts. Short tracks repeat a start, and each distinct start is read once.
pub(super) struct Excerpts {
    pub(super) starts: [usize; EXCERPTS],
    distinct: Vec<(usize, Vec<f32>)>,
}

impl Excerpts {
    /// Reads the excerpts of one source file.
    ///
    /// # Errors
    ///
    /// Returns a description when the file cannot be decoded, has no sample rate, or changes rate partway.
    pub(super) fn read(source: &Path) -> Result<Self, String> {
        let mut reader = PcmReader::open(source)?;
        let (rate, frames) = match reader.declared_rate().zip(reader.declared_frames()) {
            Some(declared) => declared,
            None => {
                let measured = measure(&mut reader)?;
                reader = PcmReader::open(source)?;
                measured
            }
        };
        if rate == 0 {
            return Err("source has no sample rate".into());
        }

        // As vibe.py: int(frames * SR / rate) // HOP + 1, with the division in double precision.
        let spectrogram_frames = ((frames * u64::from(SAMPLE_RATE)) as f64 / f64::from(rate)) as usize / HOP + 1;
        let starts = excerpt_starts(spectrogram_frames);
        let mut windows = Vec::<Window>::new();
        for &start in &starts {
            if !windows.iter().any(|window| window.start == start) {
                windows.push(Window::new(start, rate));
            }
        }

        fill(&mut reader, rate, &mut windows)?;

        Ok(Self {
            starts,
            distinct: windows.into_iter().map(|window| (window.start, window.into_excerpt(rate))).collect(),
        })
    }

    /// The `EXCERPT_SAMPLES` samples of the excerpt that begins at spectrogram frame `start`.
    pub(super) fn samples(&self, start: usize) -> &[f32] {
        &self
            .distinct
            .iter()
            .find(|(distinct, _)| *distinct == start)
            .expect("every start was read")
            .1
    }

    pub(super) fn distinct_starts(&self) -> impl Iterator<Item = usize> + '_ {
        self.distinct.iter().map(|(start, _)| *start)
    }
}

/// Start frames of the excerpts for a track of `frames` spectrogram frames: the opening, then four evenly spread from
/// 30 seconds to the end. A track shorter than about 42 seconds uses its last 12 seconds for the body.
pub(super) fn excerpt_starts(frames: usize) -> [usize; EXCERPTS] {
    let last = frames.saturating_sub(FRAMES);
    let first = BODY_FROM.min(last);
    let mut starts = [0; EXCERPTS];
    for (index, start) in starts.iter_mut().skip(1).enumerate() {
        let fraction = (index as f64 + 0.5) / (EXCERPTS - 1) as f64;
        *start = (first as f64 + (last - first) as f64 * fraction) as usize;
    }

    starts
}

/// The rate and length in frames of a source that does not declare them, by decoding it once.
fn measure(reader: &mut PcmReader) -> Result<(u32, u64), String> {
    let mut rate = 0;
    let mut frames = 0;
    while let Some(block) = reader.next_block()? {
        rate = block.rate;
        frames += (block.samples.len() / block.channels) as u64;
    }

    Ok((rate, frames))
}

/// Decodes the source from the start until every window is filled, mixing each block down to mono once.
fn fill(reader: &mut PcmReader, rate: u32, windows: &mut [Window]) -> Result<(), String> {
    let end = windows.iter().map(|window| window.end).max().unwrap_or(0);
    let mut position = 0i64;
    let mut mono = Vec::new();

    while position < end {
        let Some(block) = reader.next_block()? else {
            break;
        };
        if block.rate != rate {
            return Err("source sample rate differs from its declared rate".into());
        }

        mix_down(&block, &mut mono);
        for window in windows.iter_mut() {
            window.copy_from(position, &mono);
        }

        position += mono.len() as i64;
    }

    Ok(())
}

/// One channel as vibe.py makes it: stereo is the sum times 1/√2, more channels their mean. vibe.py writes the factor as
/// `np.float32(0.70710678)`, which is the same single-precision value as `FRAC_1_SQRT_2`.
fn mix_down(block: &PcmBlock<'_>, mono: &mut Vec<f32>) {
    mono.clear();
    match block.channels {
        1 => mono.extend_from_slice(block.samples),
        2 => mono.extend(block.samples.chunks_exact(2).map(|pair| (pair[0] + pair[1]) * FRAC_1_SQRT_2)),
        channels => mono.extend(
            block
                .samples
                .chunks_exact(channels)
                .map(|frame| frame.iter().sum::<f32>() / channels as f32),
        ),
    }
}

/// The source samples one excerpt needs, with margins, and where the excerpt begins among them after resampling.
struct Window {
    start: usize,
    /// First source sample, which may be before the start of the file.
    first: i64,
    /// One past the last source sample.
    end: i64,
    samples: Vec<f32>,
    skip: usize,
}

impl Window {
    fn new(start: usize, rate: u32) -> Self {
        let rate = i64::from(rate);
        let target = i64::from(SAMPLE_RATE);
        let low = (start * HOP) as i64 - (FFT_SIZE / 2) as i64;
        let high = low + EXCERPT_SAMPLES as i64;
        let first = ((low * rate) as f64 / target as f64).floor() as i64 - MARGIN;
        let end = ((high * rate) as f64 / target as f64).ceil() as i64 + MARGIN;
        // vibe.py rounds with Python's round(), which takes halves to the even neighbour.
        let skip = (low as f64 - (first * target) as f64 / rate as f64).round_ties_even().max(0.0) as usize;

        Self {
            start,
            first,
            end,
            samples: vec![0.0; (end - first) as usize],
            skip,
        }
    }

    /// Copies the part of a mono block starting at source sample `position` that falls inside this window.
    fn copy_from(&mut self, position: i64, mono: &[f32]) {
        let from = position.max(self.first);
        let to = (position + mono.len() as i64).min(self.end);
        if from >= to {
            return;
        }

        let destination = (from - self.first) as usize..(to - self.first) as usize;
        self.samples[destination].copy_from_slice(&mono[(from - position) as usize..(to - position) as usize]);
    }

    /// The excerpt at 22.05 kHz. Samples the file does not have are zero, as vibe.py pads them.
    fn into_excerpt(self, rate: u32) -> Vec<f32> {
        let resampled = if rate == SAMPLE_RATE {
            self.samples
        } else {
            resample(&self.samples, SAMPLE_RATE as usize, rate as usize)
        };

        let mut excerpt = vec![0.0; EXCERPT_SAMPLES];
        if self.skip < resampled.len() {
            let available = &resampled[self.skip..resampled.len().min(self.skip + EXCERPT_SAMPLES)];
            excerpt[..available.len()].copy_from_slice(available);
        }

        excerpt
    }
}
