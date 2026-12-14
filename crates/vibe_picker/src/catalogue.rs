//! The tracks a session can pick from, with vectors prepared for comparison.

use std::collections::HashMap;

use crate::tuning::{MAX_SECONDS, MIN_SECONDS};

/// Numbers in each VIBE vector: nine facets of eight.
pub const DIMENSIONS: usize = 72;

/// One candidate track, as the caller stores it.
#[derive(Clone, Debug)]
pub struct TrackInput {
    pub id: String,
    /// The opening vector, each number 127 times its value, as stored VIBE vectors are.
    pub opening: [i8; DIMENSIONS],
    /// The body vector, stored the same way.
    pub body: [i8; DIMENSIONS],
    /// Credited artist IDs. Two tracks that share any of them are spaced apart.
    pub artists: Vec<String>,
    /// Length in seconds, when known.
    pub seconds: Option<f32>,
}

/// A track's position in its [`Catalogue`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TrackIndex(pub(crate) usize);

/// Which of a track's two vectors a comparison uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Space {
    Opening,
    Body,
}

/// Every track a session may pick or be told about.
///
/// Vectors are compared after subtracting the catalogue's own mean and scaling each to length 1, so a catalogue of one
/// person's downloads is compared on its own terms.
pub struct Catalogue {
    ids: Vec<String>,
    positions: HashMap<String, usize>,
    opening: Vec<f32>,
    body: Vec<f32>,
    pub(crate) artists: Vec<Vec<u32>>,
    pub(crate) seconds: Vec<Option<f32>>,
    /// Whether a track may be served: between one and twelve minutes long, or of unknown length.
    pub(crate) servable: Vec<bool>,
}

impl Catalogue {
    /// Prepares the tracks for picking. A repeated ID keeps its first track.
    pub fn new(tracks: Vec<TrackInput>) -> Self {
        let mut positions = HashMap::new();
        let mut artist_ids = HashMap::new();
        let mut catalogue = Self {
            ids: Vec::new(),
            positions: HashMap::new(),
            opening: Vec::new(),
            body: Vec::new(),
            artists: Vec::new(),
            seconds: Vec::new(),
            servable: Vec::new(),
        };

        for track in tracks {
            if positions.contains_key(&track.id) {
                continue;
            }

            positions.insert(track.id.clone(), catalogue.ids.len());
            let mut artists = Vec::new();
            for artist in &track.artists {
                let next = artist_ids.len() as u32;
                let id = *artist_ids.entry(artist.clone()).or_insert(next);
                if !artists.contains(&id) {
                    artists.push(id);
                }
            }

            let seconds = track.seconds.filter(|seconds| seconds.is_finite() && *seconds > 0.0);
            catalogue
                .servable
                .push(seconds.is_none_or(|seconds| (MIN_SECONDS..=MAX_SECONDS).contains(&seconds)));
            catalogue.seconds.push(seconds);
            catalogue.artists.push(artists);
            catalogue.opening.extend(track.opening.iter().map(|&value| f32::from(value) / 127.0));
            catalogue.body.extend(track.body.iter().map(|&value| f32::from(value) / 127.0));
            catalogue.ids.push(track.id);
        }

        catalogue.positions = positions;
        centre_and_scale(&mut catalogue.opening);
        centre_and_scale(&mut catalogue.body);

        catalogue
    }

    pub fn len(&self) -> usize {
        self.ids.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    pub fn index_of(&self, id: &str) -> Option<TrackIndex> {
        self.positions.get(id).copied().map(TrackIndex)
    }

    pub fn id(&self, track: TrackIndex) -> &str {
        &self.ids[track.0]
    }

    pub(crate) fn vector(&self, space: Space, track: usize) -> &[f32] {
        let vectors = match space {
            Space::Opening => &self.opening,
            Space::Body => &self.body,
        };

        &vectors[track * DIMENSIONS..(track + 1) * DIMENSIONS]
    }

    /// Every track's similarity to `direction`, which has length 1 for a cosine.
    pub(crate) fn similarities(&self, space: Space, direction: &[f32]) -> Vec<f32> {
        let vectors = match space {
            Space::Opening => &self.opening,
            Space::Body => &self.body,
        };

        vectors.chunks_exact(DIMENSIONS).map(|row| dot(row, direction)).collect()
    }

    pub(crate) fn similarity(&self, space: Space, left: usize, right: usize) -> f32 {
        dot(self.vector(space, left), self.vector(space, right))
    }
}

/// Prints the size only: a catalogue can hold millions of numbers.
impl std::fmt::Debug for Catalogue {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Catalogue").field("tracks", &self.len()).finish_non_exhaustive()
    }
}

pub(crate) fn dot(left: &[f32], right: &[f32]) -> f32 {
    left.iter().zip(right).map(|(left, right)| left * right).sum()
}

/// Subtracts the mean row from every row, then scales each row to length 1.
fn centre_and_scale(rows: &mut [f32]) {
    let count = rows.len() / DIMENSIONS;
    if count == 0 {
        return;
    }

    let mut mean = [0.0f64; DIMENSIONS];
    for row in rows.chunks_exact(DIMENSIONS) {
        mean.iter_mut().zip(row).for_each(|(sum, value)| *sum += f64::from(*value));
    }

    mean.iter_mut().for_each(|sum| *sum /= count as f64);
    for row in rows.chunks_exact_mut(DIMENSIONS) {
        row.iter_mut().zip(&mean).for_each(|(value, mean)| *value -= *mean as f32);
        let length = row.iter().map(|value| value * value).sum::<f32>().sqrt().max(1e-9);
        row.iter_mut().for_each(|value| *value /= length);
    }
}
