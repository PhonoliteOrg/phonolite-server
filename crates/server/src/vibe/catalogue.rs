//! The picker's view of the library: every track with current VIBE vectors, its credited artists and its length.
//!
//! Building it reads every track, so sessions share one snapshot. A new snapshot is built in the background once the
//! catalogue or the stored vectors change, at most every few minutes while indexing runs. A session keeps the snapshot
//! it started with.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use library::{file_stamp, Library, TrackVectorRecord};
use parking_lot::Mutex;
use vibe_picker::{Catalogue, TrackInput};

use super::embedding::MODEL;
use crate::state::AppState;

/// The shortest time between two snapshots while vectors keep changing.
const REFRESH_AFTER: Duration = Duration::from_secs(5 * 60);

/// Shares one picker catalogue between sessions. Clones share the snapshot.
#[derive(Clone, Default)]
pub(crate) struct CatalogueSnapshots {
    current: Arc<Mutex<Option<Snapshot>>>,
    refreshing: Arc<AtomicBool>,
}

struct Snapshot {
    catalogue: Arc<Catalogue>,
    /// The catalogue generation and stored-vector revision it was built from.
    source: (u64, u64),
    built: Instant,
}

impl CatalogueSnapshots {
    /// The latest snapshot. With none yet, builds one and waits for it; with a stale one, returns it and starts a
    /// rebuild in the background.
    ///
    /// # Errors
    ///
    /// Returns a description when the library is unavailable or cannot be read.
    pub(crate) async fn latest(&self, state: &AppState) -> Result<Arc<Catalogue>, String> {
        let library = state.library_state.read().library.clone().ok_or("the library is not ready")?;
        let source = (library.catalog_generation(), state.vibe.vectors_revision());
        let stale = {
            let current = self.current.lock();
            match current.as_ref() {
                Some(snapshot) if snapshot.source == source || snapshot.built.elapsed() < REFRESH_AFTER => {
                    return Ok(Arc::clone(&snapshot.catalogue));
                }
                Some(snapshot) => Some(Arc::clone(&snapshot.catalogue)),
                None => None,
            }
        };

        match stale {
            Some(catalogue) => {
                self.refresh_in_background(state, library, source);
                Ok(catalogue)
            }
            None => self.rebuild(state, library, source).await,
        }
    }

    /// Drops the snapshot, for when VIBE is turned off.
    pub(crate) fn clear(&self) {
        *self.current.lock() = None;
    }

    fn refresh_in_background(&self, state: &AppState, library: Library, source: (u64, u64)) {
        if self.refreshing.swap(true, Ordering::AcqRel) {
            return;
        }

        let snapshots = self.clone();
        let task_state = state.clone();
        state.shutdown.spawn_named("VIBE catalogue refresh", async move {
            if let Err(error) = snapshots.rebuild(&task_state, library, source).await {
                tracing::warn!("VIBE catalogue refresh failed: {error}");
            }

            snapshots.refreshing.store(false, Ordering::Release);
        });
    }

    async fn rebuild(&self, state: &AppState, library: Library, source: (u64, u64)) -> Result<Arc<Catalogue>, String> {
        let catalogue = state
            .shutdown
            .spawn_blocking_named("VIBE catalogue build", move || build(&library))
            .await
            .map_err(|error| error.to_string())??;
        let catalogue = Arc::new(catalogue);
        *self.current.lock() = Some(Snapshot {
            catalogue: Arc::clone(&catalogue),
            source,
            built: Instant::now(),
        });

        Ok(catalogue)
    }
}

/// The picker catalogue for every track whose stored vectors the built-in model wrote for its current file.
pub(crate) fn build(library: &Library) -> Result<Catalogue, String> {
    let mut vectors = HashMap::new();
    for entry in library.track_vector_entries().map_err(|error| error.to_string())? {
        let Some(stored) = entry.stored else {
            continue;
        };
        if stored.model != MODEL.id || stored.file_stamp != file_stamp(entry.file_size) {
            continue;
        }

        if let TrackVectorRecord::Vectors { opening, body } = stored.record {
            vectors.insert(entry.track_id, (opening, body));
        }
    }

    let ids = vectors.keys().cloned().collect::<Vec<_>>();
    let tracks = library.tracks_by_ids(&ids).map_err(|error| error.to_string())?;
    let mut album_artists = HashMap::new();
    let mut inputs = Vec::with_capacity(tracks.len());
    for track in tracks {
        let Some((opening, body)) = vectors.remove(&track.id) else {
            continue;
        };

        let artists = crate::shuffle::credited_artist_ids(library, &track, &mut album_artists).map_err(|error| format!("{error:?}"))?;
        inputs.push(TrackInput {
            seconds: (track.duration_ms > 0).then(|| track.duration_ms as f32 / 1000.0),
            id: track.id,
            opening,
            body,
            artists,
        });
    }

    // A stable order keeps a session's picks reproducible for one catalogue.
    inputs.sort_by(|left, right| left.id.cmp(&right.id));

    Ok(Catalogue::new(inputs))
}
