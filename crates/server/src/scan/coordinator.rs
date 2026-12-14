use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use common::{Album, Artist};
use library::{Library, LibraryRoot, LibraryStats, ScanProgress};
use tracing::{info, warn};

use super::enrichment::{missing_album_fields, missing_artist_fields, needs_album_enrichment, needs_artist_enrichment};
use super::sweep::SweepBudget;
use super::sweep::{run_enrichment_sweep, selected_albums};
use crate::assets::{
    clear_metadata_assets, clear_provider_metadata_assets, prune_stale_metadata_assets, resolve_cover_source, warm_cover_cache, CoverCacheKey,
};
use crate::config::{resolve_music_roots, resolve_path, MusicRootConfig};
use crate::external::ExternalConfig;
use crate::metadata_coordinator::Request as MetadataRequest;
use crate::metadata_coordinator::Selection;
use crate::metadata_policy::Lookup;
use crate::metadata_progress::MetadataPhase;
use crate::metadata_sources::external_config_from_settings;
use crate::musicbrainz_album_artists::identity_source_fingerprint;
use crate::state::{AppState, LibraryStatus};
use crate::watch::{clear_watcher, configure_watcher};

pub fn start_index(state: AppState, roots: Vec<LibraryRoot>, force_rescan: bool) {
    if state.shutdown.is_cancelled() {
        return;
    }

    let metadata_pause = MetadataScanPause::new(&state, true);
    let progress = Arc::new(parking_lot::RwLock::new(ScanProgress::Discovering));

    {
        let mut guard = state.library_state.write();
        guard.library = None;
        guard.metadata_work = Default::default();
        guard.status = LibraryStatus::Scanning {
            started: SystemTime::now(),
            progress: Arc::clone(&progress),
        };
    }

    clear_watcher(&state);

    state.shutdown.clone().spawn(async move {
        let _metadata_pause = metadata_pause;
        let _ = state.activity.add_activity("Library rescan started.");
        if force_rescan {
            if let Err(e) = clear_provider_metadata_assets(&state).await {
                warn!(target: "metadata_external", "Failed to clear metadata: {}", e);
            }
        }

        let db = Arc::clone(&state.db);
        let roots_clone = roots.clone();
        let cancellation = state.shutdown.flag();
        let result = state
            .shutdown
            .spawn_blocking(move || {
                let update_progress = |value| {
                    *progress.write() = value;
                };
                let (library, mut scanned) = Library::load_or_scan_with_db_and_progress_cancellable_with_reader(
                    roots_clone,
                    db,
                    &update_progress,
                    cancellation,
                    Arc::new(crate::workers::read_tags_blocking),
                )?;
                let library = library.with_cancellable_reads();
                // Policy repairs reparse unchanged source tags. An explicit reindex
                // also resets provider metadata and must reread every source file.
                let stats = if force_rescan {
                    scanned = true;
                    library.scan_with_progress(true, None, &update_progress)?
                } else {
                    library.stats()?
                };
                Ok::<(Library, LibraryStats, bool), library::LibraryError>((library, stats, scanned))
            })
            .await;

        if state.shutdown.is_cancelled() {
            return;
        }

        match result {
            Ok(Ok((library, stats, scanned))) => {
                {
                    let mut guard = state.library_state.write();
                    guard.library = Some(library.clone());
                    guard.status = LibraryStatus::Ready(stats.clone());
                }

                state.metadata_events.emit_catalogue(library.browse_revision());
                info!(
                    "Library ready: {} artists, {} albums, {} tracks",
                    stats.artists, stats.albums, stats.tracks
                );
                let _ = state.activity.add_activity(format!(
                    "Library scan finished: {} artists, {} albums, {} tracks.",
                    stats.artists, stats.albums, stats.tracks
                ));
                configure_watcher(&state, &library);
                crate::vibe::scan_finished(&state);
                if scanned && !force_rescan {
                    match prune_stale_metadata_assets(&state, &library).await {
                        Ok(pruned) if pruned.removed_files > 0 || pruned.removed_dirs > 0 => {
                            info!(
                                target: "metadata_external",
                                "Metadata asset GC removed {} files and {} directories",
                                pruned.removed_files, pruned.removed_dirs
                            );
                        }
                        Ok(_) => {}
                        Err(e) => warn!(target: "metadata_external", "Metadata asset GC failed: {}", e),
                    }
                }

                if scanned {
                    // Startup policy repairs rebuild from local metadata. Use
                    // normal enrichment so source descriptions survive; only
                    // an explicitly requested reindex uses replacement mode.
                    start_enrichment_sweep(state.clone(), library.clone(), force_rescan);
                } else {
                    info!(target: "metadata_external", "External metadata sweep skipped (no new scan)");
                }

                start_cover_sweep(state.clone(), library);
            }
            Ok(Err(err)) => {
                let message = err.to_string();

                {
                    let mut guard = state.library_state.write();
                    guard.library = None;
                    guard.status = LibraryStatus::Error(message.clone());
                }

                warn!("Library scan failed: {}", message);
                let _ = state.activity.add_event("ERROR", format!("Library scan failed: {}", message));
            }
            Err(err) => {
                let message = err.to_string();

                {
                    let mut guard = state.library_state.write();
                    guard.library = None;
                    guard.status = LibraryStatus::Error(message.clone());
                }

                warn!("Library scan join error: {}", message);
                let _ = state.activity.add_event("ERROR", format!("Library scan failed: {}", message));
            }
        }
    });
}

pub fn start_rescan(state: AppState, library: Library, replace_complete: bool) -> tokio::task::JoinHandle<()> {
    start_rescan_inner(state, library, replace_complete, None, false)
}

pub fn start_changed_scan(state: AppState, library: Library, paths: Option<Vec<PathBuf>>) -> tokio::task::JoinHandle<()> {
    start_rescan_inner(state, library, false, paths, true)
}

fn start_rescan_inner(
    state: AppState,
    library: Library,
    replace_complete: bool,
    changed_paths: Option<Vec<PathBuf>>,
    automatic: bool,
) -> tokio::task::JoinHandle<()> {
    if state.shutdown.is_cancelled() {
        return state.shutdown.spawn(async {});
    }

    let metadata_pause = if replace_complete {
        MetadataScanPause::new(&state, true)
    } else {
        MetadataScanPause::deferred(&state, false)
    };
    let progress = Arc::new(parking_lot::RwLock::new(ScanProgress::Discovering));

    {
        let mut guard = state.library_state.write();
        if replace_complete {
            guard.metadata_work = Default::default();
        }

        guard.status = LibraryStatus::Scanning {
            started: SystemTime::now(),
            progress: Arc::clone(&progress),
        };
    }

    let library_clone = library.clone();
    state.shutdown.clone().spawn(async move {
        let commit_pause = metadata_pause.clone();
        let _metadata_pause = metadata_pause;
        let _ = state.activity.add_activity("Library scan started.");
        if replace_complete {
            if let Err(e) = clear_metadata_assets(&state).await {
                warn!(target: "metadata_external", "Failed to clear metadata: {}", e);
            }
        }

        let result = state
            .shutdown
            .spawn_blocking(move || {
                library.scan_with_changes_and_prepare(
                    replace_complete,
                    changed_paths.as_deref(),
                    &|value| {
                        *progress.write() = value;
                    },
                    &|| commit_pause.arm(),
                )
            })
            .await;

        if state.shutdown.is_cancelled() {
            return;
        }

        match result {
            Ok(Ok(outcome)) => {
                let stats = outcome.stats;

                {
                    let mut guard = state.library_state.write();
                    guard.status = LibraryStatus::Ready(stats.clone());
                }

                state.metadata_events.emit_catalogue(library_clone.browse_revision());
                crate::vibe::scan_finished(&state);
                info!(
                    "Library rescan complete: {} artists, {} albums, {} tracks",
                    stats.artists, stats.albums, stats.tracks
                );
                let _ = state.activity.add_activity(format!(
                    "Library scan finished: {} artists, {} albums, {} tracks.",
                    stats.artists, stats.albums, stats.tracks
                ));
                if !replace_complete {
                    match prune_stale_metadata_assets(&state, &library_clone).await {
                        Ok(pruned) if pruned.removed_files > 0 || pruned.removed_dirs > 0 => {
                            info!(
                                target: "metadata_external",
                                "Metadata asset GC removed {} files and {} directories",
                                pruned.removed_files, pruned.removed_dirs
                            );
                        }
                        Ok(_) => {}
                        Err(e) => {
                            warn!(target: "metadata_external", "Metadata asset GC failed: {}", e)
                        }
                    }
                }

                if automatic {
                    let changes = outcome.changes;
                    let albums = Selection::ids(changes.albums);
                    submit_metadata(
                        &state,
                        MetadataRequest {
                            artists: Selection::ids(changes.artists),
                            credits: albums.clone(),
                            albums: albums.clone(),
                            covers: albums,
                            ..MetadataRequest::default()
                        },
                    );
                } else {
                    start_enrichment_sweep(state.clone(), library_clone.clone(), replace_complete);
                    start_cover_sweep(state.clone(), library_clone);
                }
            }
            Ok(Err(err)) => {
                let message = err.to_string();
                let mut guard = state.library_state.write();
                guard.status = LibraryStatus::Error(message.clone());
                warn!("Library rescan failed: {}", message);
                let _ = state.activity.add_event("ERROR", format!("Library scan failed: {}", message));
            }
            Err(err) => {
                let message = err.to_string();
                let mut guard = state.library_state.write();
                guard.status = LibraryStatus::Error(message.clone());
                warn!("Library rescan join error: {}", message);
                let _ = state.activity.add_event("ERROR", format!("Library scan failed: {}", message));
            }
        }
    })
}

pub fn set_library_missing(state: &AppState, path: PathBuf) {
    let mut guard = state.library_state.write();
    guard.library = None;
    guard.metadata_work = Default::default();
    guard.status = LibraryStatus::Missing(path);
    clear_watcher(state);
}

pub fn set_library_unconfigured(state: &AppState) {
    let mut guard = state.library_state.write();
    guard.library = None;
    guard.metadata_work = Default::default();
    guard.status = LibraryStatus::Unconfigured;
    clear_watcher(state);
}

pub fn apply_music_roots_update(state: AppState, roots: &[MusicRootConfig], force: bool) -> String {
    let resolved = resolve_music_roots(&state.config_path, roots);
    if resolved.is_empty() {
        set_library_unconfigured(&state);
        return "Music directory not configured.".to_string();
    }

    if let Some(missing) = resolved.iter().find(|root| !root.path.exists()) {
        set_library_missing(&state, missing.path.clone());
        return format!("Music directory not found: {}", missing.path.display());
    }

    start_index(state, resolved, force);
    "Scanning started.".to_string()
}

pub fn start_cover_sweep(state: AppState, library: Library) {
    let _ = library;
    submit_metadata(
        &state,
        MetadataRequest {
            covers: Selection::All,
            ..MetadataRequest::default()
        },
    );
}

async fn run_cover_sweep(state: AppState, library: Library, selection: &Selection) {
    let page_size = 50;
    let mut offset = 0;
    let mut cursor = None;
    let mut count = 0;
    loop {
        if state.shutdown.is_cancelled() {
            return;
        }

        let (albums, total) = match selected_albums(&library, selection, &mut cursor, page_size, "covers") {
            Ok(res) => res,
            Err(e) => {
                warn!("Cover sweep failed to list albums: {}", e);
                break;
            }
        };

        if albums.is_empty() {
            break;
        }

        for album in albums {
            if state.shutdown.is_cancelled() {
                return;
            }

            let _completed = crate::metadata_coordinator::work_item("covers", &album.id);
            if let Some(cover_ref) = album.cover_ref {
                if let Ok(Some(source)) = resolve_cover_source(&library, &cover_ref) {
                    let key = CoverCacheKey::Album(album.id);
                    if let Err(e) = warm_cover_cache(&state, &key, source).await {
                        warn!("Failed to warm cover cache: {}", e);
                    } else {
                        count += 1;
                    }
                }
            }
        }

        if offset + page_size >= total {
            break;
        }

        offset += page_size;
    }

    if count > 0 {
        info!("Cover sweep completed: {} covers processed", count);
    }
}

pub fn start_enrichment_sweep(state: AppState, library: Library, replace_complete: bool) {
    let _ = library;
    submit_metadata(&state, MetadataRequest::sweep(replace_complete));
}

#[derive(Clone)]
pub(crate) struct MetadataScanPause(Arc<MetadataPauseState>);

struct MetadataPauseState {
    state: AppState,
    armed: std::sync::atomic::AtomicBool,
    reset: bool,
}

impl MetadataScanPause {
    pub(crate) fn new(state: &AppState, reset: bool) -> Self {
        let pause = Self::deferred(state, reset);
        pause.arm();
        pause
    }

    fn deferred(state: &AppState, reset: bool) -> Self {
        Self(Arc::new(MetadataPauseState {
            state: state.clone(),
            armed: false.into(),
            reset,
        }))
    }

    fn arm(&self) {
        if !self.0.state.shutdown.is_cancelled() && !self.0.armed.swap(true, std::sync::atomic::Ordering::AcqRel) {
            self.0.state.metadata_coordinator.pause(self.0.reset);
        }
    }
}

impl Drop for MetadataPauseState {
    fn drop(&mut self) {
        if self.armed.load(std::sync::atomic::Ordering::Acquire) && self.state.metadata_coordinator.resume() {
            start_metadata_worker(&self.state);
        }
    }
}

fn submit_metadata(state: &AppState, mut request: MetadataRequest) {
    if !request.replace && !request.interactive && state.config.read().external_metadata_scan_limit == 0 {
        request.artists = Selection::None;
        request.credits = Selection::None;
        request.albums = Selection::None;
    }

    if !state.shutdown.is_cancelled() && state.metadata_coordinator.submit(request) {
        start_metadata_worker(state);
    }
}

fn start_metadata_worker(state: &AppState) {
    let state = state.clone();
    state.shutdown.clone().spawn(async move {
        while let Some((request, cancellation)) = state.metadata_coordinator.next() {
            let library = state.library_state.read().library.clone();
            if let Some(library) = library {
                let context = state.metadata_coordinator.context(cancellation.clone(), request.refresh);
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => {},
                    _ = crate::metadata_coordinator::APPLY_CONTEXT.scope(
                        context,
                        run_metadata_request(state.clone(), library, request),
                    ) => {},
                }
            }

            let db = state.db.clone();
            let flag = state.shutdown.flag();
            let _ = state
                .shutdown
                .spawn_cleanup("metadata_retry_cleanup", move || library::flush_cancelled_metadata_attempts(&db, &flag))
                .await;
            state.metadata_coordinator.complete();
        }
    });
}

async fn run_metadata_request(state: AppState, library: Library, request: MetadataRequest) {
    let config = state.config.read().clone();
    let replace_complete = request.replace;
    let budget = SweepBudget::new(
        replace_complete,
        if request.interactive { 16 } else { config.external_metadata_scan_limit },
    );
    let has_metadata = !request.artists.is_empty() || !request.credits.is_empty() || !request.albums.is_empty();
    if has_metadata && !budget.is_disabled() {
        if let Some(fetch_config) = external_config_from_settings(&config) {
            let min_interval = Duration::from_secs(config.external_metadata_min_interval_secs.max(60));
            let request = if request.interactive {
                eligible_interactive_request(&library, request.clone(), &fetch_config, min_interval)
            } else {
                request.clone()
            };
            if request.is_empty() {
                tracing::debug!(target: "metadata_external", event = "metadata_sweep_skipped",
                    reason = "no_eligible_interactive_targets", "External metadata sweep skipped");
                return;
            }

            info!(target: "metadata_external", "External metadata sweep starting: sources={}, phase_limit={}, \
                min_interval_secs={}, replace_complete={}",
                fetch_config.sources.len(), budget.label(), min_interval.as_secs(), replace_complete);
            let _ = state.activity.add_activity("Metadata scan started.");
            let progress = state.library_state.read().metadata_work.start(MetadataPhase::Artists);
            progress.set_interactive(request.interactive);
            run_enrichment_sweep(
                library.clone(),
                state.external_client.clone(),
                fetch_config,
                min_interval,
                budget,
                config.external_metadata_on_tag_error,
                resolve_path(&state.config_path, &config.metadata_path),
                replace_complete,
                state.activity.clone(),
                state.metadata_events.clone(),
                progress,
                state.shutdown.clone(),
                &request,
                &state.metadata_coordinator,
            )
            .await;
        } else {
            tracing::debug!(target: "metadata_external", event = "metadata_sweep_skipped",
                reason = "no_enabled_configured_sources", "External metadata sweep skipped");
        }
    } else if has_metadata {
        tracing::debug!(target: "metadata_external", event = "metadata_sweep_skipped",
            reason = "scan_budget_disabled", "External metadata sweep skipped");
    }

    if !request.covers.is_empty() {
        run_cover_sweep(state, library, &request.covers).await;
    }
}

fn eligible_interactive_request(library: &Library, mut request: MetadataRequest, config: &ExternalConfig, interval: Duration) -> MetadataRequest {
    if let Selection::Ids(ids) = &mut request.artists {
        ids.retain(|id| {
            let eligible = (|| {
                let Ok(Some(artist)) = library.get_artist(id) else {
                    return false;
                };

                if !needs_artist_enrichment(&artist) {
                    return false;
                }

                let fingerprint = common::artist_identity_key(&artist.name);
                !Lookup::new(library, "artist", id, &fingerprint, interval, false)
                    .select(config, missing_artist_fields(&artist))
                    .sources
                    .is_empty()
            })();
            if !eligible {
                drop(crate::metadata_coordinator::work_item("artists", id));
            }

            eligible
        });
        request.artists = Selection::ids(std::mem::take(ids));
    }

    if let Selection::Ids(ids) = &mut request.albums {
        ids.retain(|id| {
            let eligible = (|| {
                let Ok(Some(album)) = library.get_album(id) else {
                    return false;
                };

                if !needs_album_enrichment(&album) {
                    return false;
                }

                let Ok(tracks) = library.get_album_tracks(id) else {
                    return false;
                };
                let Ok(fingerprint) = identity_source_fingerprint(library, &album, &tracks) else {
                    return false;
                };

                !Lookup::new(library, "album", id, &fingerprint, interval, false)
                    .select(config, missing_album_fields(&album))
                    .sources
                    .is_empty()
            })();
            if !eligible {
                drop(crate::metadata_coordinator::work_item("albums", id));
            }

            eligible
        });
        request.albums = Selection::ids(std::mem::take(ids));
    }

    request
}

pub fn schedule_artist_enrichment(state: &AppState, library: &Library, artist: &Artist) {
    if state.shutdown.is_cancelled() || !needs_artist_enrichment(artist) {
        tracing::debug!(target: "metadata_external", event = "metadata_lookup_schedule_skipped",
            kind = "artist", id = %artist.id,
            reason = if state.shutdown.is_cancelled() { "shutdown" } else { "already_enriched" },
            "Interactive artist metadata lookup skipped");
        return;
    }

    let Some(config) = external_config(state) else {
        tracing::debug!(target: "metadata_external", event = "metadata_lookup_schedule_skipped",
            kind = "artist", id = %artist.id, reason = "no_enabled_configured_sources",
            "Interactive artist metadata lookup skipped");
        return;
    };

    let fingerprint = common::artist_identity_key(&artist.name);
    let policy = Lookup::new(library, "artist", &artist.id, &fingerprint, external_min_interval(state), false);
    if policy.select(&config, missing_artist_fields(artist)).sources.is_empty() {
        return;
    }

    match state.metadata_coordinator.billed_artists(library) {
        Ok(ids) if ids.contains(&artist.id) => {}
        Ok(_) => {
            tracing::debug!(target: "metadata_external", event = "metadata_lookup_schedule_skipped",
                kind = "artist", id = %artist.id, reason = "artist_not_billed",
                "Interactive artist metadata lookup skipped");
            return;
        }
        Err(err) => {
            warn!(target: "metadata_external", "Cannot determine artist billing for metadata: {}", err);
            return;
        }
    }

    submit_metadata(
        state,
        MetadataRequest {
            artists: Selection::ids([artist.id.clone()]),
            interactive: true,
            ..MetadataRequest::default()
        },
    );
}

pub fn schedule_album_enrichment(state: &AppState, library: &Library, album: &Album, _artist_name: &str) {
    if state.shutdown.is_cancelled() || !needs_album_enrichment(album) {
        tracing::debug!(target: "metadata_external", event = "metadata_lookup_schedule_skipped",
            kind = "album", id = %album.id,
            reason = if state.shutdown.is_cancelled() { "shutdown" } else { "already_enriched" },
            "Interactive album metadata lookup skipped");
        return;
    }

    let Some(config) = external_config(state) else {
        tracing::debug!(target: "metadata_external", event = "metadata_lookup_schedule_skipped",
            kind = "album", id = %album.id, reason = "no_enabled_configured_sources",
            "Interactive album metadata lookup skipped");
        return;
    };

    let tracks = match library.get_album_tracks(&album.id) {
        Ok(tracks) => tracks,
        Err(err) => {
            warn!(target: "metadata_external", event = "metadata_lookup_schedule_failed",
                kind = "album", id = %album.id, reason = "album_tracks_unavailable", error = %err,
                "Cannot schedule interactive album metadata lookup");
            return;
        }
    };
    let fingerprint = match identity_source_fingerprint(library, album, &tracks) {
        Ok(fingerprint) => fingerprint,
        Err(err) => {
            warn!(target: "metadata_external", event = "metadata_lookup_schedule_failed",
                kind = "album", id = %album.id, reason = "identity_fingerprint_unavailable", error = %err,
                "Cannot schedule interactive album metadata lookup");
            return;
        }
    };
    let policy = Lookup::new(library, "album", &album.id, &fingerprint, external_min_interval(state), false);
    if policy.select(&config, missing_album_fields(album)).sources.is_empty() {
        return;
    }

    submit_metadata(
        state,
        MetadataRequest {
            albums: Selection::ids([album.id.clone()]),
            interactive: true,
            ..MetadataRequest::default()
        },
    );
}

pub(super) fn config_timeout(config: &ExternalConfig) -> Duration {
    config
        .sources
        .first()
        .map(|source| source.timeout)
        .unwrap_or_else(|| Duration::from_secs(8))
}

pub fn external_config(state: &AppState) -> Option<ExternalConfig> {
    let config = state.config.read().clone();
    external_config_from_settings(&config)
}

pub fn external_min_interval(state: &AppState) -> Duration {
    let config = state.config.read();
    let secs = config.external_metadata_min_interval_secs.max(60);
    Duration::from_secs(secs)
}

pub fn external_attempt_key(kind: &str, id: &str) -> String {
    format!("{}:{}", kind, id)
}
