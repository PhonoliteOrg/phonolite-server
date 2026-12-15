//! The owner of VIBE indexing: one pass at a time, a request that arrives during a pass, and what the console shows.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use parking_lot::Mutex;
use serde::Serialize;
use tokio_util::sync::CancellationToken;

use super::embedding::MODEL;
use super::pass::{self, CountChange, PassContext, PassKind, PassProgress, VectorSummary};
use crate::state::AppState;

/// Starts and stops VIBE indexing passes. Clones share one owner.
#[derive(Clone, Default)]
pub(crate) struct VibeIndexer {
    inner: Arc<Inner>,
}

#[derive(Default)]
struct Inner {
    state: Mutex<IndexerState>,
    /// Advances whenever stored vectors change, independently of the catalogue revision, so counts know to refresh
    /// without every app reloading its catalogue.
    vectors_revision: AtomicU64,
    /// Held while counting from the catalogue, so status requests that find the counts stale wait for one count
    /// instead of each reading every track.
    counting: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct IndexerState {
    pass: Option<RunningPass>,
    /// A request that arrived while a pass was running. A manual request outranks an automatic one.
    queued: Option<PassKind>,
    passes_started: u64,
    summary: Option<CachedSummary>,
}

struct RunningPass {
    id: u64,
    kind: PassKind,
    cancel: CancellationToken,
    progress: Arc<PassProgress>,
}

/// A registered pass waiting to be spawned.
struct Launch {
    id: u64,
    kind: PassKind,
    cancel: CancellationToken,
    progress: Arc<PassProgress>,
}

struct CachedSummary {
    catalogue: u64,
    vectors: u64,
    summary: VectorSummary,
}

/// What the console shows about VIBE.
#[derive(Serialize)]
pub(crate) struct VibeStatus {
    pub(crate) enabled: bool,
    /// Indexing was started from the console, so scans and restarts index new and changed tracks.
    pub(crate) indexing: bool,
    pub(crate) running: bool,
    pub(crate) model_name: &'static str,
    pub(crate) model_label: &'static str,
    /// `None` while the library is unavailable or its tracks cannot be read.
    pub(crate) summary: Option<VectorSummary>,
    pub(crate) progress: Option<ProgressView>,
}

#[derive(Serialize)]
pub(crate) struct ProgressView {
    pub(crate) total: usize,
    pub(crate) indexed: usize,
    pub(crate) unreadable: usize,
    /// Estimated seconds left, or `None` until the pass has a pace.
    pub(crate) remaining_seconds: Option<u64>,
}

/// Clears the running pass when its task ends, however it ends, then starts any queued pass.
struct PassFinished {
    indexer: VibeIndexer,
    state: AppState,
    id: u64,
}

impl Drop for PassFinished {
    fn drop(&mut self) {
        self.indexer.finished(&self.state, self.id);
    }
}

impl VibeIndexer {
    /// Starts a pass now, or after the pass that is running.
    pub(crate) fn request(&self, state: &AppState, kind: PassKind) {
        let launch = {
            let mut guard = self.inner.state.lock();
            if guard.pass.is_some() {
                guard.queued = guard.queued.max(Some(kind));
                return;
            }

            Self::register(&mut guard, kind)
        };

        self.launch(state, launch);
    }

    /// Stops the running pass after the tracks already embedded are stored, and drops any queued pass.
    pub(crate) fn stop(&self) {
        let mut guard = self.inner.state.lock();
        guard.queued = None;
        if let Some(pass) = &guard.pass {
            pass.cancel.cancel();
        }
    }

    /// How far the running pass has got, or `None` with no pass running.
    pub(crate) fn progress(&self) -> Option<ProgressView> {
        self.inner.state.lock().pass.as_ref().map(|pass| ProgressView {
            total: pass.progress.total.load(Ordering::Relaxed),
            indexed: pass.progress.indexed.load(Ordering::Relaxed),
            unreadable: pass.progress.unreadable.load(Ordering::Relaxed),
            remaining_seconds: pass.progress.remaining_seconds(),
        })
    }

    pub(crate) async fn status(&self, state: &AppState) -> VibeStatus {
        let (enabled, indexing) = {
            let config = state.config.read();
            (config.vibe_enabled, config.vibe_indexing)
        };
        let progress = self.progress();

        VibeStatus {
            enabled,
            indexing,
            running: progress.is_some(),
            model_name: MODEL.name,
            model_label: MODEL.label,
            summary: self.summary(state).await,
            progress,
        }
    }

    /// Records a new running pass. The caller launches it after releasing the lock.
    fn register(guard: &mut IndexerState, kind: PassKind) -> Launch {
        guard.passes_started += 1;
        let launch = Launch {
            id: guard.passes_started,
            kind,
            cancel: CancellationToken::new(),
            progress: Arc::new(PassProgress::default()),
        };
        guard.pass = Some(RunningPass {
            id: launch.id,
            kind,
            cancel: launch.cancel.clone(),
            progress: Arc::clone(&launch.progress),
        });

        launch
    }

    /// Runs a registered pass on the shutdown owner. Never called with the lock held: a task refused during shutdown
    /// is dropped at once, and its [`PassFinished`] takes the lock.
    fn launch(&self, state: &AppState, launch: Launch) {
        let finished = PassFinished {
            indexer: self.clone(),
            state: state.clone(),
            id: launch.id,
        };
        state.shutdown.spawn_named("VIBE indexing", async move {
            let Launch { kind, cancel, progress, .. } = launch;
            let state = finished.state.clone();
            let indexer = finished.indexer.clone();
            // With no catalogue yet, the scan that loads it requests a pass when it finishes.
            let Some(library) = state.library_state.read().library.clone() else {
                return;
            };

            let context = PassContext {
                library,
                shutdown: state.shutdown.clone(),
                launch_limit: pass::server_launch_limit(&state),
            };
            let started = Instant::now();
            let result = pass::run(&context, kind, &cancel, &progress, |change| indexer.vectors_changed(change)).await;
            report(&state, &result, &progress, cancel.is_cancelled(), started);
            drop(finished);
        });
    }

    fn finished(&self, state: &AppState, id: u64) {
        let launch = {
            let mut guard = self.inner.state.lock();
            if guard.pass.as_ref().is_none_or(|pass| pass.id != id) {
                return;
            }

            guard.pass = None;
            let Some(kind) = guard.queued.take() else {
                return;
            };

            let wanted = {
                let config = state.config.read();
                config.vibe_enabled && config.vibe_indexing
            };
            if !wanted || state.shutdown.is_cancelled() {
                return;
            }

            Self::register(&mut guard, kind)
        };

        self.launch(state, launch);
    }

    /// Advances whenever stored vectors change. Readers compare it to know when their copy is stale.
    pub(crate) fn vectors_revision(&self) -> u64 {
        self.inner.vectors_revision.load(Ordering::Acquire)
    }

    /// Advances the revision. With `change`, counts cached at the previous revision move with it, so a pass does not
    /// make the next status request read every track after each batch.
    fn vectors_changed(&self, change: Option<CountChange>) {
        let mut guard = self.inner.state.lock();
        let revision = self.inner.vectors_revision.fetch_add(1, Ordering::Release) + 1;
        let Some(change) = change else {
            return;
        };

        if let Some(cached) = guard.summary.as_mut().filter(|cached| cached.vectors + 1 == revision) {
            if change.apply(&mut cached.summary) {
                cached.vectors = revision;
            } else {
                guard.summary = None;
            }
        }
    }

    /// Vectors were written outside a pass, by a backup restore. A running pass planned its tracks before that, so it
    /// stops and starts again to skip the tracks that now have vectors.
    pub(crate) fn vectors_restored(&self) {
        self.vectors_changed(None);
        let mut guard = self.inner.state.lock();
        let Some(kind) = guard.pass.as_ref().map(|pass| pass.kind) else {
            return;
        };

        guard.queued = guard.queued.max(Some(kind));
        if let Some(pass) = &guard.pass {
            pass.cancel.cancel();
        }
    }

    /// Counts from the catalogue and the stored rows, recomputed only after either changes.
    async fn summary(&self, state: &AppState) -> Option<VectorSummary> {
        let library = state.library_state.read().library.clone()?;
        if let Some(summary) = self.cached_summary(&library) {
            return Some(summary);
        }

        let _counting = self.inner.counting.lock().await;
        // The count this request waited for may have brought the counts up to date.
        if let Some(summary) = self.cached_summary(&library) {
            return Some(summary);
        }

        // Read before the rows, so counts that include a later batch are only ever labelled older than they are.
        let catalogue = library.catalog_generation();
        let vectors = self.inner.vectors_revision.load(Ordering::Acquire);
        let entries = state
            .shutdown
            .spawn_blocking_named("VIBE vector counts", move || library.track_vector_entries())
            .await;
        let summary = match entries {
            Ok(Ok(entries)) => pass::summarize(&entries),
            Ok(Err(error)) => {
                tracing::debug!("VIBE counts unavailable: {error}");
                return None;
            }
            Err(error) => {
                tracing::debug!("VIBE counts unavailable: {error}");
                return None;
            }
        };

        let mut guard = self.inner.state.lock();
        // A batch stored during the count may have already moved the cached counts past it.
        let newer = guard
            .summary
            .as_ref()
            .is_some_and(|cached| cached.catalogue == catalogue && cached.vectors > vectors);
        if !newer {
            guard.summary = Some(CachedSummary { catalogue, vectors, summary });
        }

        Some(summary)
    }

    fn cached_summary(&self, library: &library::Library) -> Option<VectorSummary> {
        let catalogue = library.catalog_generation();
        let vectors = self.inner.vectors_revision.load(Ordering::Acquire);
        let guard = self.inner.state.lock();

        guard
            .summary
            .as_ref()
            .filter(|cached| cached.catalogue == catalogue && cached.vectors == vectors)
            .map(|cached| cached.summary)
    }
}

/// Indexes new and changed tracks after a library scan finishes, once indexing was started from the console.
pub(crate) fn scan_finished(state: &AppState) {
    let wanted = {
        let config = state.config.read();
        config.vibe_enabled && config.vibe_indexing
    };
    if wanted {
        state.vibe.request(state, PassKind::Automatic);
    }
}

fn report(state: &AppState, result: &Result<(), String>, progress: &PassProgress, stopped: bool, started: Instant) {
    let indexed = progress.indexed.load(Ordering::Relaxed);
    let unreadable = progress.unreadable.load(Ordering::Relaxed);
    match result {
        Ok(()) => {
            let outcome = if stopped { "stopped" } else { "finished" };
            tracing::info!(
                indexed,
                unreadable,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "VIBE indexing {outcome}"
            );
            if indexed + unreadable > 0 {
                let _ = state.activity.add_activity(format!(
                    "VIBE indexing {outcome}: {indexed} tracks indexed, {unreadable} could not be read."
                ));
            }
        }
        Err(error) => {
            tracing::warn!("VIBE indexing failed: {error}");
            let _ = state.activity.add_event("ERROR", format!("VIBE indexing failed: {error}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restored_vectors_restart_a_running_pass_of_the_same_kind() {
        let indexer = VibeIndexer::default();
        indexer.vectors_restored();
        assert_eq!(indexer.vectors_revision(), 1);
        assert!(
            indexer.inner.state.lock().queued.is_none(),
            "with no pass running there is nothing to restart"
        );

        let cancel = {
            let mut guard = indexer.inner.state.lock();
            VibeIndexer::register(&mut guard, PassKind::Manual).cancel
        };
        indexer.vectors_restored();
        assert_eq!(indexer.vectors_revision(), 2);
        assert!(cancel.is_cancelled());
        assert_eq!(indexer.inner.state.lock().queued, Some(PassKind::Manual));
    }

    #[test]
    fn stored_batches_move_cached_counts_instead_of_discarding_them() {
        let indexer = VibeIndexer::default();
        let counts = |indexed, waiting| VectorSummary {
            tracks: 10,
            indexed,
            unreadable: 0,
            waiting,
        };
        let cache = |vectors, summary| {
            indexer.inner.state.lock().summary = Some(CachedSummary {
                catalogue: 0,
                vectors,
                summary,
            });
        };
        let cached = || indexer.inner.state.lock().summary.as_ref().map(|cached| (cached.vectors, cached.summary));
        let three = CountChange {
            from_waiting: 3,
            to_indexed: 3,
            ..CountChange::default()
        };

        cache(0, counts(0, 10));
        indexer.vectors_changed(Some(three));
        assert_eq!(cached(), Some((1, counts(3, 7))));

        // Counts from before an earlier batch stay stale, so the next request counts again.
        cache(0, counts(0, 10));
        indexer.vectors_changed(Some(three));
        assert_eq!(cached(), Some((0, counts(0, 10))));

        // A batch that skipped rows says nothing about the counts.
        cache(2, counts(3, 7));
        indexer.vectors_changed(None);
        assert_eq!(cached(), Some((2, counts(3, 7))));

        cache(3, counts(0, 2));
        indexer.vectors_changed(Some(three));
        assert_eq!(cached(), None, "counts with too few waiting tracks are dropped");
    }
}
