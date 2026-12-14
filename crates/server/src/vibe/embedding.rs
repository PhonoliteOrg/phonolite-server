//! A track's two VIBE vectors, computed from its audio file with the model built into the server.

use std::path::Path;

use library::{StoredTrackVectors, TrackVectorRecord};

use super::excerpts::Excerpts;
use super::network::{Network, DIMENSIONS};
use super::spectrogram::MelSpectrogram;
use super::weights::Weights;

/// Which model produced a stored row, and the names the console shows for it.
pub(crate) struct ModelIdentity {
    /// The number stored in each row. A new model takes the next number, so rows an older model wrote read as stale.
    pub(crate) id: u8,
    pub(crate) name: &'static str,
    pub(crate) label: &'static str,
}

/// The model offline metadata carries vectors from: the built-in one while VIBE is turned on, otherwise none.
pub(crate) fn offline_model(state: &crate::state::AppState) -> Option<crate::offline_metadata::VibeModel> {
    state.config.read().vibe_enabled.then_some(crate::offline_metadata::VibeModel {
        id: MODEL.id,
        name: MODEL.name,
    })
}

/// The model built into this server.
pub(crate) const MODEL: ModelIdentity = ModelIdentity {
    id: 1,
    name: "vibe-small-v1",
    label: "VIBE v1",
};

/// How a track sounds: nine facets of eight numbers, for its opening and for its body.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TrackEmbedding {
    /// The first 12 seconds, which is what a listener heard before an early skip. Each facet has length 1.
    pub(crate) opening: [f32; DIMENSIONS],
    /// The average of four 12-second excerpts spread from 30 seconds to the end. As an average of unit-length
    /// facets, each facet has length 1 or less.
    pub(crate) body: [f32; DIMENSIONS],
}

impl TrackEmbedding {
    /// Rebuilds an embedding from its two vectors, as they cross the worker boundary. `None` unless both vectors have
    /// 72 finite numbers.
    pub(crate) fn from_vectors(opening: &[f32], body: &[f32]) -> Option<Self> {
        let finite = |vector: &[f32]| vector.iter().all(|value| value.is_finite());
        if !finite(opening) || !finite(body) {
            return None;
        }

        Some(Self {
            opening: opening.try_into().ok()?,
            body: body.try_into().ok()?,
        })
    }

    /// The row to store for this embedding of a file with `file_stamp`. Every number lies within ±1, so each is kept
    /// as a signed byte of 127 times its value, an error far below the model's own variation between training runs.
    pub(crate) fn stored(&self, file_stamp: u32) -> StoredTrackVectors {
        StoredTrackVectors {
            model: MODEL.id,
            file_stamp,
            record: TrackVectorRecord::Vectors {
                opening: quantized(&self.opening),
                body: quantized(&self.body),
            },
        }
    }
}

fn quantized(vector: &[f32; DIMENSIONS]) -> [i8; DIMENSIONS] {
    std::array::from_fn(|index| (vector[index] * 127.0).round().clamp(-127.0, 127.0) as i8)
}

/// The VIBE embedding of one audio file.
///
/// Decodes the file once and runs the network on each distinct excerpt. This is sustained CPU work of a fraction of a
/// second per track, so the server runs it in a background worker process.
///
/// # Errors
///
/// Returns a description when the file cannot be decoded.
pub(crate) fn embed_file(source: &Path) -> Result<TrackEmbedding, String> {
    let model = Model::builtin()?;
    let excerpts = Excerpts::read(source)?;
    let vectors = excerpts
        .distinct_starts()
        .map(|start| (start, model.embed(excerpts.samples(start))))
        .collect::<Vec<_>>();
    let vector = |start: usize| {
        vectors
            .iter()
            .find(|(distinct, _)| *distinct == start)
            .expect("every start was embedded")
            .1
    };

    let [opening, body @ ..] = excerpts.starts;
    let mut average = [0.0; DIMENSIONS];
    for start in body {
        average.iter_mut().zip(vector(start)).for_each(|(sum, value)| *sum += value);
    }

    average.iter_mut().for_each(|sum| *sum /= body.len() as f32);

    Ok(TrackEmbedding {
        opening: vector(opening),
        body: average,
    })
}

/// The spectrogram and network of VIBE v1, loaded from the weights built into the server.
pub(super) struct Model {
    spectrogram: MelSpectrogram,
    network: Network,
}

impl Model {
    pub(super) fn builtin() -> Result<Self, String> {
        let mut weights = Weights::builtin()?;
        let model = Self {
            spectrogram: MelSpectrogram::load(&mut weights)?,
            network: Network::load(&mut weights)?,
        };
        weights.finish()?;

        Ok(model)
    }

    /// The 72 numbers for one excerpt of `EXCERPT_SAMPLES` samples at 22.05 kHz.
    pub(super) fn embed(&self, samples: &[f32]) -> [f32; DIMENSIONS] {
        self.network.embed(&self.spectrogram.levels(samples))
    }
}
