//! One VIBE indexing pass: find the tracks without current vectors, embed them in background worker processes, and
//! store the results in batches.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use library::{file_stamp, Library, StoredTrackVectors, TrackVectorEntry, TrackVectorRecord};
use parking_lot::Mutex;
use serde::Serialize;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::embedding::MODEL;
use crate::config::MAX_VIBE_INDEX_WORKERS;
use crate::shutdown::Shutdown;
use crate::state::{AppState, LibraryStatus};

/// Rows stored per write transaction: few enough that other catalogue writers wait only briefly.
const BATCH: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum PassKind {
    /// After a scan or at startup: tracks that are new, changed or have only an older model's vectors.
    Automatic,
    /// From the console's index button: the same, and also files that could not be read before.
    Manual,
}

/// Counts for a running pass, which the console reads while it works.
#[derive(Default)]
pub(super) struct PassProgress {
    pub(super) total: AtomicUsize,
    pub(super) indexed: AtomicUsize,
    pub(super) unreadable: AtomicUsize,
    pace: Mutex<Pace>,
}

/// How far back the time estimate looks, so it follows the worker limit as listening starts and stops.
const PACE_WINDOW: Duration = Duration::from_secs(5 * 60);
/// Tracks finished inside the window before there is an estimate.
const PACE_MIN_SAMPLES: usize = 3;

#[derive(Default)]
struct Pace {
    /// When embedding began, after the survey.
    started: Option<Instant>,
    /// When each track inside the window finished, oldest first.
    finished: VecDeque<Instant>,
}

impl Pace {
    fn prune(&mut self, now: Instant) {
        while self.finished.front().is_some_and(|&at| now.duration_since(at) > PACE_WINDOW) {
            self.finished.pop_front();
        }
    }
}

impl PassProgress {
    pub(super) fn begin(&self, total: usize) {
        self.total.store(total, Ordering::Relaxed);
        self.pace.lock().started = Some(Instant::now());
    }

    pub(super) fn finished_one(&self) {
        let now = Instant::now();
        let mut pace = self.pace.lock();
        pace.prune(now);
        pace.finished.push_back(now);
    }

    /// Seconds left at the pace of the last few minutes, or `None` until enough tracks have finished.
    pub(super) fn remaining_seconds(&self) -> Option<u64> {
        let total = self.total.load(Ordering::Relaxed);
        let done = self.indexed.load(Ordering::Relaxed) + self.unreadable.load(Ordering::Relaxed);
        let remaining = total.saturating_sub(done);
        let now = Instant::now();
        let mut pace = self.pace.lock();
        pace.prune(now);
        let started = pace.started?;
        let samples = pace.finished.len();
        if remaining == 0 || samples < PACE_MIN_SAMPLES {
            return None;
        }

        // Time without a finished track counts too, so a stalled pass shows a growing estimate.
        let span = now.duration_since(started).min(PACE_WINDOW).as_secs_f64();
        #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let seconds = (span / samples as f64 * remaining as f64).ceil() as u64;
        Some(seconds)
    }
}

/// How the stored rows compare with the catalogue.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct VectorSummary {
    pub(crate) tracks: usize,
    /// Tracks with vectors from the built-in model for their current file.
    pub(crate) indexed: usize,
    /// Tracks the built-in model could not read in their current file.
    pub(crate) unreadable: usize,
    /// Tracks with no row, a row for an older file, or a row from another model.
    pub(crate) waiting: usize,
}

/// How a committed batch moved tracks between the counts of a [`VectorSummary`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct CountChange {
    pub(super) from_waiting: usize,
    pub(super) from_unreadable: usize,
    pub(super) to_indexed: usize,
    pub(super) to_unreadable: usize,
}

impl CountChange {
    fn add(&mut self, was_unreadable: bool, record: &TrackVectorRecord) {
        if was_unreadable {
            self.from_unreadable += 1;
        } else {
            self.from_waiting += 1;
        }

        match record {
            TrackVectorRecord::Vectors { .. } => self.to_indexed += 1,
            TrackVectorRecord::Unreadable => self.to_unreadable += 1,
        }
    }

    /// Moves the tracks in `summary`. Returns `false`, leaving `summary` unusable, when it has fewer tracks to move
    /// than the change says, which means it was counted from different rows.
    pub(super) fn apply(&self, summary: &mut VectorSummary) -> bool {
        let moved = (|| {
            summary.waiting = summary.waiting.checked_sub(self.from_waiting)?;
            summary.unreadable = summary.unreadable.checked_sub(self.from_unreadable)?.checked_add(self.to_unreadable)?;
            summary.indexed = summary.indexed.checked_add(self.to_indexed)?;
            Some(())
        })();

        moved.is_some()
    }
}

/// One track to embed.
struct WorkItem {
    track_id: String,
    source: PathBuf,
    file_stamp: u32,
    /// The track counts as unreadable until this pass stores its row, otherwise as waiting.
    was_unreadable: bool,
}

pub(super) fn summarize(entries: &[TrackVectorEntry]) -> VectorSummary {
    let mut summary = VectorSummary {
        tracks: entries.len(),
        ..VectorSummary::default()
    };
    for entry in entries {
        match current(entry).map(|stored| &stored.record) {
            Some(TrackVectorRecord::Vectors { .. }) => summary.indexed += 1,
            Some(TrackVectorRecord::Unreadable) => summary.unreadable += 1,
            None => summary.waiting += 1,
        }
    }

    summary
}

/// Whether a pass of `kind` should embed this track.
pub(super) fn needs_work(entry: &TrackVectorEntry, kind: PassKind) -> bool {
    match current(entry).map(|stored| &stored.record) {
        None => true,
        Some(TrackVectorRecord::Unreadable) => kind == PassKind::Manual,
        Some(TrackVectorRecord::Vectors { .. }) => false,
    }
}

fn is_unreadable(entry: &TrackVectorEntry) -> bool {
    matches!(current(entry).map(|stored| &stored.record), Some(TrackVectorRecord::Unreadable))
}

/// The stored row, when the built-in model wrote it for the track's current file.
fn current(entry: &TrackVectorEntry) -> Option<&StoredTrackVectors> {
    entry
        .stored
        .as_ref()
        .filter(|stored| stored.model == MODEL.id && stored.file_stamp == file_stamp(entry.file_size))
}

/// What a pass works with: the catalogue, the owner of its tasks, and how many worker processes it may run at once.
pub(super) struct PassContext<L> {
    pub(super) library: Library,
    pub(super) shutdown: Shutdown,
    /// Read before every launch, so indexing backs off as soon as someone starts listening.
    pub(super) launch_limit: L,
}

/// The launch limit for a server: the administrator's idle limit, or one while anyone listens or a scan runs.
pub(super) fn server_launch_limit(state: &AppState) -> impl Fn() -> usize {
    let state = state.clone();

    move || {
        let scanning = matches!(state.library_state.read().status, LibraryStatus::Scanning { .. });
        let idle_limit = state.config.read().vibe_index_workers;

        crate::workers::embedding_limit(idle_limit, scanning)
    }
}

/// Runs one pass until every planned track is done or `cancel` fires. `stored` runs after each batch is committed,
/// with how the batch moved tracks between the counts, or `None` when it skipped rows for tracks a scan removed.
///
/// Embedding runs in background worker processes. A file that fails to embed is recorded as unreadable, so automatic
/// passes skip it until its file changes or an administrator presses the index button again.
///
/// # Errors
///
/// Returns a description when the catalogue cannot be read or written.
pub(super) async fn run<L: Fn() -> usize>(
    context: &PassContext<L>,
    kind: PassKind,
    cancel: &CancellationToken,
    progress: &PassProgress,
    stored: impl Fn(Option<CountChange>),
) -> Result<(), String> {
    let PassContext {
        library,
        shutdown,
        launch_limit,
    } = context;
    let survey = library.clone();
    let entries = shutdown
        .spawn_blocking_named("VIBE vector survey", move || {
            survey.prune_track_vectors()?;
            survey.track_vector_entries()
        })
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;
    let work = entries
        .into_iter()
        .filter(|entry| needs_work(entry, kind))
        .filter_map(|entry| {
            Some(WorkItem {
                source: library.resolve_relpath(&entry.file_relpath)?,
                file_stamp: file_stamp(entry.file_size),
                was_unreadable: is_unreadable(&entry),
                track_id: entry.track_id,
            })
        })
        .collect::<Vec<_>>();
    progress.begin(work.len());

    let capacity = Arc::new(Semaphore::new(MAX_VIBE_INDEX_WORKERS));
    let mut pending = work.into_iter();
    let mut running = JoinSet::new();
    let mut batch = Vec::new();
    let mut change = CountChange::default();
    loop {
        while !cancel.is_cancelled() && running.len() < launch_limit() {
            let Some(item) = pending.next() else {
                break;
            };

            let permit = Arc::clone(&capacity)
                .acquire_owned()
                .await
                .expect("the pass owns this semaphore and never closes it");
            let shutdown = shutdown.clone();
            running.spawn(async move {
                let result = crate::workers::embed(&shutdown, &item.source, permit).await;
                (item, result)
            });
        }

        if running.is_empty() {
            break;
        }

        let joined = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            joined = running.join_next() => joined,
        };
        let Some(Ok((item, result))) = joined else {
            continue;
        };

        let record = match result {
            Ok(embedding) => {
                progress.indexed.fetch_add(1, Ordering::Relaxed);
                progress.finished_one();
                embedding.stored(item.file_stamp)
            }
            // A stopped pass or server says nothing about the file.
            Err(_) if cancel.is_cancelled() || shutdown.is_cancelled() => continue,
            Err(error) if is_transient(&error) => {
                tracing::warn!("VIBE indexing could not start a worker: {error}");
                continue;
            }
            Err(error) => {
                tracing::debug!(track_id = %item.track_id, "VIBE could not read a track: {error}");
                progress.unreadable.fetch_add(1, Ordering::Relaxed);
                progress.finished_one();
                StoredTrackVectors {
                    model: MODEL.id,
                    file_stamp: item.file_stamp,
                    record: TrackVectorRecord::Unreadable,
                }
            }
        };
        change.add(item.was_unreadable, &record.record);
        batch.push((item.track_id, record));

        if batch.len() >= BATCH {
            let complete = store(shutdown, library, std::mem::take(&mut batch)).await?;
            stored(complete.then_some(std::mem::take(&mut change)));
        }
    }

    // Dropping the remaining jobs cancels them; their supervisors kill and reap the worker processes.
    drop(running);
    if !batch.is_empty() {
        let complete = store(shutdown, library, batch).await?;
        stored(complete.then_some(change));
    }

    Ok(())
}

/// A failure to start the worker process says nothing about the file, so the track stays waiting.
fn is_transient(error: &str) -> bool {
    error.starts_with("source worker launch failed")
}

/// Stores one batch and returns whether every row was written.
async fn store(shutdown: &Shutdown, library: &Library, rows: Vec<(String, StoredTrackVectors)>) -> Result<bool, String> {
    let library = library.clone();
    let count = rows.len();
    let written = shutdown
        .spawn_blocking_named("VIBE vector batch", move || library.put_track_vectors(&rows))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;

    Ok(written == count)
}
