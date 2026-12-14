//! Synthetic catalogues for behaviour tests: clusters of tracks that sound alike within a cluster and different across
//! clusters, and listeners who like one cluster.

use std::sync::Arc;

use vibe_picker::{Catalogue, Outcome, Session, TrackIndex, TrackInput, DIMENSIONS};

pub const CLUSTERS: usize = 4;
pub const PER_CLUSTER: usize = 30;
pub const SECONDS: f32 = 200.0;

/// A deterministic source of test vectors.
struct Noise(u64);

impl Noise {
    fn next(&mut self) -> f32 {
        self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
    }

    fn vector(&mut self) -> [f32; DIMENSIONS] {
        std::array::from_fn(|_| self.next())
    }
}

/// A catalogue of `CLUSTERS` clusters of `PER_CLUSTER` tracks each. Track `n` of cluster `c` has the ID `c{c}-{n}` and
/// sits at index `c * PER_CLUSTER + n`. Every track has its own artist unless `artist` names one.
pub fn clustered(artist: impl Fn(usize, usize) -> Option<String>) -> Arc<Catalogue> {
    let mut noise = Noise(42);
    let centres = (0..CLUSTERS).map(|_| noise.vector()).collect::<Vec<_>>();
    let mut tracks = Vec::new();
    for (cluster, centre) in centres.iter().enumerate() {
        for number in 0..PER_CLUSTER {
            let near = |noise: &mut Noise| -> [i8; DIMENSIONS] {
                let offset = noise.vector();
                std::array::from_fn(|index| ((centre[index] + 0.3 * offset[index]) * 0.75 * 127.0).round().clamp(-127.0, 127.0) as i8)
            };
            tracks.push(TrackInput {
                id: format!("c{cluster}-{number}"),
                opening: near(&mut noise),
                body: near(&mut noise),
                artists: vec![artist(cluster, number).unwrap_or_else(|| format!("artist-{cluster}-{number}"))],
                seconds: Some(SECONDS),
            });
        }
    }

    Arc::new(Catalogue::new(tracks))
}

pub fn catalogue() -> Arc<Catalogue> {
    clustered(|_, _| None)
}

pub fn cluster(track: TrackIndex, catalogue: &Catalogue) -> usize {
    catalogue.id(track)[1..].split('-').next().unwrap().parse().unwrap()
}

pub fn track(catalogue: &Catalogue, cluster: usize, number: usize) -> TrackIndex {
    catalogue.index_of(&format!("c{cluster}-{number}")).unwrap()
}

/// A listener who hears songs from `liked` through and skips everything else after eight seconds.
pub fn listener(liked: usize) -> impl Fn(TrackIndex, &Catalogue) -> Outcome {
    move |track, catalogue| {
        if cluster(track, catalogue) == liked {
            Outcome::Finished
        } else {
            Outcome::Skipped { heard_seconds: 8.0 }
        }
    }
}

/// Plays `steps` songs, telling the session how each ended, and returns the clusters played.
pub fn play(session: &mut Session, catalogue: &Catalogue, steps: usize, listener: &impl Fn(TrackIndex, &Catalogue) -> Outcome) -> Vec<usize> {
    (0..steps)
        .map(|_| {
            let track = session.pick().expect("the catalogue has songs left");
            session.record(track, listener(track, catalogue));
            cluster(track, catalogue)
        })
        .collect()
}
