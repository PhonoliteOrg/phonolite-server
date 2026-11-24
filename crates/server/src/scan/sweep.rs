//! Select metadata candidates and run each enrichment phase within its budget.

use std::collections::BTreeSet;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use common::{Album, Artist};
use library::Library;
use reqwest::Client;
use tracing::{info, warn};

use super::{external_attempt_key, fetch_album_enrichment, fetch_artist_enrichment, FetchResult};
use crate::activity_store::ActivityStore;
use crate::external::{ExternalConfig, ExternalSource, Provider};
use crate::metadata_coordinator::Request as MetadataRequest;
use crate::metadata_coordinator::Selection;
use crate::metadata_events::MetadataEventBus;
use crate::metadata_policy::Lookup;
use crate::metadata_progress::{MetadataPhase, MetadataWorkHandle};
use crate::musicbrainz_album_artists::identity_source_fingerprint;
use crate::musicbrainz_album_artists::{MusicBrainzAlbumArtistResolver, ResolveOptions};
use crate::shutdown::Shutdown;

fn selected_artists(
    library: &Library,
    selection: &Selection,
    cursor: &mut Option<String>,
    limit: usize,
) -> Result<(Vec<Artist>, usize), library::LibraryError> {
    match selection {
        Selection::All => library.page_artists(cursor, limit),
        Selection::None => Ok((Vec::new(), 0)),
        Selection::Ids(ids) => {
            let page: Vec<_> = ids
                .iter()
                .filter(|id| cursor.as_ref().is_none_or(|last| *id > last))
                .take(limit)
                .cloned()
                .collect();
            let mut items = Vec::new();
            for id in &page {
                match library.get_artist(id)? {
                    Some(artist) => items.push(artist),
                    None => drop(crate::metadata_coordinator::work_item("artists", id)),
                }
            }

            if let Some(last) = page.last() {
                *cursor = Some(last.clone());
            }

            Ok((items, ids.len()))
        }
    }
}

pub(super) fn selected_albums(
    library: &Library,
    selection: &Selection,
    cursor: &mut Option<String>,
    limit: usize,
    kind: &'static str,
) -> Result<(Vec<Album>, usize), library::LibraryError> {
    match selection {
        Selection::All => library.page_albums(cursor, limit),
        Selection::None => Ok((Vec::new(), 0)),
        Selection::Ids(ids) => {
            let page: Vec<_> = ids
                .iter()
                .filter(|id| cursor.as_ref().is_none_or(|last| *id > last))
                .take(limit)
                .cloned()
                .collect();
            let mut items = Vec::new();
            for id in &page {
                match library.get_album(id)? {
                    Some(album) => items.push(album),
                    None => drop(crate::metadata_coordinator::work_item(kind, id)),
                }
            }

            if let Some(last) = page.last() {
                *cursor = Some(last.clone());
            }

            Ok((items, ids.len()))
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SweepBudget {
    replace_complete: bool,
    per_phase_limit: usize,
}

impl SweepBudget {
    pub(super) fn new(replace_complete: bool, scan_limit: usize) -> Self {
        let per_phase_limit = if replace_complete { usize::MAX } else { scan_limit };
        Self {
            replace_complete,
            per_phase_limit,
        }
    }

    pub(super) fn is_disabled(self) -> bool {
        !self.replace_complete && self.per_phase_limit == 0
    }

    pub(super) fn label(self) -> String {
        if self.per_phase_limit == usize::MAX {
            "unlimited".to_string()
        } else {
            format!("{} per phase", self.per_phase_limit)
        }
    }

    pub(super) fn artist_limit(self) -> usize {
        self.per_phase_limit
    }

    pub(super) fn album_artist_limit(self) -> usize {
        self.per_phase_limit
    }

    pub(super) fn artist_catchup_limit(self) -> usize {
        self.per_phase_limit
    }

    pub(super) fn album_limit(self) -> usize {
        self.per_phase_limit
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct PhaseStats {
    pub(super) attempted: usize,
    pub(super) skipped: usize,
    pub(super) failed: usize,
    pub(super) updated: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PhaseProgress {
    pub(super) remaining: usize,
    pub(super) stats: PhaseStats,
}

impl PhaseProgress {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            remaining: limit,
            stats: PhaseStats::default(),
        }
    }

    pub(super) fn record_fetch(&mut self, result: FetchResult) {
        if result.attempted {
            self.record_attempt(result.updated);
            if result.failed {
                self.stats.failed = self.stats.failed.saturating_add(1);
            }
        } else {
            self.record_skip();
        }
    }

    pub(super) fn record_attempt(&mut self, updated: bool) {
        self.consume_budget();
        self.stats.attempted = self.stats.attempted.saturating_add(1);
        if updated {
            self.stats.updated = self.stats.updated.saturating_add(1);
        }
    }

    fn record_skip(&mut self) {
        self.stats.skipped = self.stats.skipped.saturating_add(1);
    }

    fn record_failed(&mut self) {
        self.stats.failed = self.stats.failed.saturating_add(1);
    }

    fn record_failed_attempt(&mut self) {
        self.consume_budget();
        self.stats.attempted = self.stats.attempted.saturating_add(1);
        self.stats.failed = self.stats.failed.saturating_add(1);
    }

    fn consume_budget(&mut self) {
        if self.remaining != usize::MAX {
            self.remaining = self.remaining.saturating_sub(1);
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct MetadataSweepStats {
    artists: PhaseStats,
    album_artists: PhaseStats,
    artist_catchup: PhaseStats,
    tag_error_albums: PhaseStats,
    albums: PhaseStats,
}

impl MetadataSweepStats {
    fn total_attempted(self) -> usize {
        self.artists.attempted
            + self.album_artists.attempted
            + self.artist_catchup.attempted
            + self.tag_error_albums.attempted
            + self.albums.attempted
    }

    fn total_skipped(self) -> usize {
        self.artists.skipped + self.album_artists.skipped + self.artist_catchup.skipped + self.tag_error_albums.skipped + self.albums.skipped
    }

    fn total_failed(self) -> usize {
        self.artists.failed + self.album_artists.failed + self.artist_catchup.failed + self.tag_error_albums.failed + self.albums.failed
    }
}

pub(super) async fn run_enrichment_sweep(
    library: Library,
    client: Client,
    config: ExternalConfig,
    min_interval: Duration,
    budget: SweepBudget,
    tag_error_first: bool,
    metadata_root: PathBuf,
    replace_complete: bool,
    activity: ActivityStore,
    metadata_events: MetadataEventBus,
    progress: MetadataWorkHandle,
    shutdown: Shutdown,
    scope: &MetadataRequest,
    coordinator: &crate::metadata_coordinator::MetadataCoordinator,
) {
    if library.is_cancelled() {
        return;
    }

    let mut stats = MetadataSweepStats::default();

    let artist_phase = run_artist_enrichment_sweep(
        &library,
        &client,
        &config,
        min_interval,
        &metadata_root,
        budget.artist_limit(),
        replace_complete,
        &activity,
        &metadata_events,
        &progress,
        &scope.artists,
        coordinator,
    )
    .await;

    if library.is_cancelled() {
        return;
    }

    log_metadata_phase("artists", artist_phase.stats);
    stats.artists = artist_phase.stats;

    if scope.credits.is_empty() && scope.albums.is_empty() {
        if !scope.interactive {
            finish_metadata_scan(&activity, stats);
        }

        return;
    }

    let mut catchup = BTreeSet::new();
    progress.set_phase(MetadataPhase::AlbumArtists);
    let album_artist_phase = run_musicbrainz_album_artist_sweep(
        &library,
        &client,
        &config,
        min_interval,
        budget.album_artist_limit(),
        replace_complete,
        &activity,
        &metadata_events,
        &progress,
        Some(&shutdown),
        &scope.credits,
        &mut catchup,
    )
    .await;

    if library.is_cancelled() {
        return;
    }

    log_metadata_phase("album artists", album_artist_phase.stats);
    stats.album_artists = album_artist_phase.stats;

    if album_artist_phase.stats.updated > 0 {
        progress.set_phase(MetadataPhase::Artists);
        let artist_catchup_phase = run_artist_enrichment_sweep(
            &library,
            &client,
            &config,
            min_interval,
            &metadata_root,
            budget.artist_catchup_limit(),
            false,
            &activity,
            &metadata_events,
            &progress,
            &Selection::ids(catchup),
            coordinator,
        )
        .await;
        log_metadata_phase("artist catch-up", artist_catchup_phase.stats);
        stats.artist_catchup = artist_catchup_phase.stats;
    }

    progress.set_phase(MetadataPhase::Albums);
    let mut album_remaining = budget.album_limit();
    let mut visited = HashSet::new();
    if tag_error_first {
        let tag_error_album_phase = run_tag_error_album_enrichment(
            &library,
            &client,
            &config,
            min_interval,
            album_remaining,
            replace_complete,
            &activity,
            &metadata_events,
            &progress,
            Some(&shutdown),
            &scope.albums,
            &mut visited,
        )
        .await;
        log_metadata_phase("tag-error albums", tag_error_album_phase.stats);
        album_remaining = tag_error_album_phase.remaining;
        stats.tag_error_albums = tag_error_album_phase.stats;
    }

    // Both passes share visited IDs, including replacement-mode lookups.
    // Reset the counter for the remaining catalog pass.
    progress.set_phase(MetadataPhase::Albums);
    let album_phase = run_album_enrichment_sweep(
        &library,
        &client,
        &config,
        min_interval,
        album_remaining,
        replace_complete,
        &activity,
        &metadata_events,
        &progress,
        Some(&shutdown),
        &scope.albums,
        &mut visited,
    )
    .await;
    log_metadata_phase("albums", album_phase.stats);
    stats.albums = album_phase.stats;

    log_persisted_album_metadata_totals(&library);
    finish_metadata_scan(&activity, stats);
}

async fn run_artist_enrichment_sweep(
    library: &Library,
    client: &Client,
    config: &ExternalConfig,
    min_interval: Duration,
    metadata_root: &Path,
    limit: usize,
    replace_complete: bool,
    activity: &ActivityStore,
    metadata_events: &MetadataEventBus,
    work: &MetadataWorkHandle,
    selection: &Selection,
    coordinator: &crate::metadata_coordinator::MetadataCoordinator,
) -> PhaseProgress {
    let mut progress = PhaseProgress::new(limit);
    if progress.remaining == 0 || library.is_cancelled() || selection.is_empty() {
        return progress;
    }

    let page_size = 100;
    let billed_artists = match coordinator.billed_artists(library) {
        Ok(ids) => ids,
        Err(err) => {
            warn!(target: "metadata_external",
                "External artist sweep failed to load billed artists: {}",
                err
            );
            return progress;
        }
    };
    work.set_total(selection.total(billed_artists.len()));
    let mut offset = 0usize;
    let mut cursor = None;
    loop {
        if library.is_cancelled() {
            return progress;
        }

        let (items, total) = match selected_artists(library, selection, &mut cursor, page_size) {
            Ok(result) => result,
            Err(err) => {
                warn!(target: "metadata_external", "External artist sweep failed: {}", err);
                return progress;
            }
        };
        for artist in items {
            if library.is_cancelled() {
                return progress;
            }

            if !billed_artists.contains(&artist.id) {
                drop(crate::metadata_coordinator::work_item("artists", &artist.id));
                continue;
            }

            if progress.remaining == 0 {
                break;
            }

            let _completed = crate::metadata_coordinator::work_item("artists", &artist.id);
            let _item = work.item(&artist.name, None);
            let result = fetch_artist_enrichment(
                library,
                client,
                config,
                min_interval,
                metadata_root,
                &artist,
                replace_complete,
                Some(activity),
                Some(metadata_events),
            )
            .await;
            progress.record_fetch(result);
        }

        if progress.remaining == 0 || offset + page_size >= total {
            break;
        }

        offset += page_size;
    }

    progress
}

pub(super) async fn run_album_enrichment_sweep(
    library: &Library,
    client: &Client,
    config: &ExternalConfig,
    min_interval: Duration,
    limit: usize,
    replace_complete: bool,
    activity: &ActivityStore,
    metadata_events: &MetadataEventBus,
    work: &MetadataWorkHandle,
    shutdown: Option<&Shutdown>,
    selection: &Selection,
    visited: &mut HashSet<String>,
) -> PhaseProgress {
    let mut progress = PhaseProgress::new(limit);
    if progress.remaining == 0 || library.is_cancelled() || selection.is_empty() {
        return progress;
    }

    let already_checked = visited.len();
    let page_size = 100;
    let mut offset = 0usize;
    let mut cursor = None;
    loop {
        if library.is_cancelled() {
            return progress;
        }

        let (items, total) = match selected_albums(library, selection, &mut cursor, page_size, "albums") {
            Ok(result) => result,
            Err(err) => {
                warn!(target: "metadata_external", "External album sweep failed: {}", err);
                return progress;
            }
        };
        work.set_total(total.saturating_sub(already_checked));
        for album in items {
            if library.is_cancelled() {
                return progress;
            }

            if progress.remaining == 0 {
                break;
            }

            if !visited.insert(album.id.clone()) {
                continue;
            }

            let _completed = crate::metadata_coordinator::work_item("albums", &album.id);
            let artist_name = library
                .get_artist(&album.artist_id)
                .ok()
                .and_then(|artist| artist.map(|value| value.name))
                .unwrap_or_else(|| "Unknown Artist".to_string());
            let _item = work.item(&artist_name, Some(&album.title));
            let result = fetch_album_enrichment(
                library,
                client,
                config,
                min_interval,
                &album,
                &artist_name,
                replace_complete,
                Some(activity),
                Some(metadata_events),
                shutdown,
            )
            .await;
            progress.record_fetch(result);
        }

        if progress.remaining == 0 || offset + page_size >= total {
            break;
        }

        offset += page_size;
    }

    progress
}

fn finish_metadata_scan(activity: &ActivityStore, stats: MetadataSweepStats) {
    let artist_updates = stats.artists.updated + stats.artist_catchup.updated;
    let album_updates = stats.tag_error_albums.updated + stats.albums.updated;
    let attempts = stats.total_attempted();
    let skipped = stats.total_skipped();
    let failed = stats.total_failed();
    let summary = format!(
        "Metadata scan finished. Updated {} artists, {} albums, and {} collaborative album links. Attempts={}, \
            skipped={}, failed={}.",
        artist_updates, album_updates, stats.album_artists.updated, attempts, skipped, failed
    );
    let _ = activity.add_activity(summary);
}

fn log_metadata_phase(label: &str, stats: PhaseStats) {
    info!(target: "metadata_external",
        "Metadata scan phase '{}' finished: attempted={}, skipped={}, failed={}, updated={}",
        label, stats.attempted, stats.skipped, stats.failed, stats.updated
    );
}

pub(super) fn log_persisted_album_metadata_totals(library: &Library) {
    match library.album_metadata_stats() {
        Ok(stats) => info!(target: "metadata_external",
            event = "album_metadata_completeness",
            complete = stats.completed,
            total = stats.total,
            incomplete = stats.total.saturating_sub(stats.completed),
            "Persisted album metadata completeness after sweep"
        ),
        Err(err) => warn!(target: "metadata_external",
            event = "album_metadata_completeness",
            error = %err,
            "Failed to read persisted album metadata completeness after sweep"
        ),
    }
}

async fn run_musicbrainz_album_artist_sweep(
    library: &Library,
    client: &Client,
    config: &ExternalConfig,
    min_interval: Duration,
    limit: usize,
    replace_complete: bool,
    activity: &ActivityStore,
    metadata_events: &MetadataEventBus,
    work: &MetadataWorkHandle,
    shutdown: Option<&Shutdown>,
    selection: &Selection,
    catchup: &mut BTreeSet<String>,
) -> PhaseProgress {
    let mut progress = PhaseProgress::new(limit);

    if library.is_cancelled() || selection.is_empty() {
        return progress;
    }

    let Some(source) = musicbrainz_source(config) else {
        return progress;
    };

    if progress.remaining == 0 {
        return progress;
    }

    let mut resolver = MusicBrainzAlbumArtistResolver::new(
        client,
        source.user_agent.as_deref().unwrap_or(""),
        source.timeout,
        ResolveOptions::default(),
    );
    if let Some(shutdown) = shutdown {
        resolver = resolver.with_shutdown(shutdown.clone());
    }

    let mut known_artists = None;

    let page_size = 100usize;
    let mut offset = 0usize;
    let mut cursor = None;
    let mut seen_albums = 0usize;
    let mut skipped_albums = 0usize;
    let mut matched_albums = 0usize;
    let mut unmatched_albums = 0usize;
    let mut failed_albums = 0usize;
    let mut updated_albums = 0usize;
    let mut total_albums = None;
    loop {
        if library.is_cancelled() {
            return progress;
        }

        let (albums, total) = match selected_albums(library, selection, &mut cursor, page_size, "credits") {
            Ok(result) => result,
            Err(err) => {
                warn!(target: "metadata_external", "MusicBrainz album-artist sweep failed: {}", err);
                progress.record_failed();
                return progress;
            }
        };
        work.set_total(total);
        if total_albums.is_none() {
            total_albums = Some(total);
            info!(target: "metadata_external",
                "MusicBrainz album-artist sweep starting: total_albums={}, replace_complete={}, limit={}",
                total,
                replace_complete,
                if progress.remaining == usize::MAX {
                    "unlimited".to_string()
                } else {
                    progress.remaining.to_string()
                }
            );
        }

        for album in albums {
            if library.is_cancelled() {
                return progress;
            }

            if progress.remaining == 0 {
                break;
            }

            let _completed = crate::metadata_coordinator::work_item("credits", &album.id);
            seen_albums = seen_albums.saturating_add(1);
            let total = total_albums.unwrap_or(seen_albums);
            let progress_label = format!("[{}/{}]", seen_albums, total);
            let artist_name = album.artist_display_name();
            let artist_name = if artist_name.trim().is_empty() {
                "Unknown Artist"
            } else {
                artist_name.as_str()
            };
            let _item = work.item(artist_name, Some(&album.title));

            let key = external_attempt_key("album_artists", &album.id);
            let tracks = match library.get_album_tracks(&album.id) {
                Ok(tracks) if !tracks.is_empty() => tracks,
                Ok(_) => {
                    progress.record_skip();
                    continue;
                }
                Err(err) => {
                    failed_albums = failed_albums.saturating_add(1);
                    progress.record_failed();
                    warn!(target: "metadata_external",
                        "MusicBrainz album-artist sweep {} failed to load tracks for '{}' (artist='{}'): {}",
                        progress_label,
                        album.title,
                        artist_name,
                        err
                    );
                    continue;
                }
            };

            let fingerprint = match identity_source_fingerprint(library, &album, &tracks) {
                Ok(fingerprint) => fingerprint,
                Err(err) => {
                    warn!(target: "metadata_external", "Cannot fingerprint credit resolution: {}", err);
                    progress.record_failed();
                    continue;
                }
            };
            let policy = Lookup::new(library, "album_artists", &album.id, &fingerprint, min_interval, replace_complete);
            let attempt = match policy.claim(&source) {
                Ok(Some(attempt)) => attempt,
                Ok(None) => {
                    skipped_albums += 1;
                    progress.record_skip();
                    continue;
                }
                Err(err) => {
                    warn!(target: "metadata_external", "Cannot reserve album-credit lookup: {}", err);
                    progress.record_failed();
                    continue;
                }
            };
            if known_artists.is_none() {
                match load_all_artists(library) {
                    Ok(artists) => known_artists = Some(artists),
                    Err(err) => {
                        warn!(target: "metadata_external", "Cannot load artists for credit resolution: {}", err);
                        progress.record_failed();
                        continue;
                    }
                }
            }

            let known_artists = known_artists.as_mut().unwrap();
            info!(target: "metadata_external",
                "MusicBrainz album-artist sweep {} resolving '{}' (artist='{}', tracks={})",
                progress_label,
                album.title,
                artist_name,
                tracks.len()
            );
            let _ = library.record_external_attempt(&key, false);
            let resolved = resolver.resolve_album_artists(library, &album, &tracks, &known_artists).await;

            if library.is_cancelled() {
                return progress;
            }

            let receipt_outcome = match &resolved {
                Ok(Some(_)) => "matched",
                Ok(None) => "no_usable_metadata",
                Err(_) => "request_failed",
            };
            match resolved {
                Ok(Some(resolution)) => {
                    let resolved_artists = resolution.artists;
                    matched_albums = matched_albums.saturating_add(1);
                    match crate::metadata_coordinator::apply_metadata(|| library.merge_album_artists(&album.id, &resolved_artists)) {
                        Ok(updated) => {
                            let updated = updated || resolution.source_credit_repaired;
                            progress.record_attempt(updated);
                            let _ = library.record_external_attempt(&key, true);
                            let associated_artists = resolved_artists.iter().map(|artist| artist.name.clone()).collect::<Vec<_>>();
                            let artist_names = associated_artists.join(", ");
                            if updated {
                                catchup.extend(resolved_artists.iter().map(|artist| artist.id.clone()));
                                updated_albums = updated_albums.saturating_add(1);
                                merge_known_artists(known_artists, &resolved_artists);
                                let artist_id = library
                                    .get_album(&album.id)
                                    .ok()
                                    .flatten()
                                    .map(|album| album.artist_id)
                                    .filter(|value| !value.trim().is_empty());

                                metadata_events.emit_album_artists(&album.id, artist_id);
                                let _ = activity.add_event("metadata", format!("Resolved album artists for '{}' to {}.", album.title, artist_names));
                            }

                            info!(target: "metadata_external",
                                "MusicBrainz album-artist sweep {} resolved '{}' associated_artists={:?} (updated={})",
                                progress_label,
                                album.title,
                                associated_artists,
                                updated
                            );
                        }
                        Err(err) => {
                            failed_albums = failed_albums.saturating_add(1);
                            progress.record_failed_attempt();
                            warn!(target: "metadata_external",
                                "MusicBrainz album-artist sweep {} merge failed for '{}' (artist='{}'): {}",
                                progress_label,
                                album.title,
                                artist_name,
                                err
                            );
                        }
                    }
                }
                Ok(None) => {
                    unmatched_albums = unmatched_albums.saturating_add(1);
                    progress.record_attempt(false);
                    let _ = library.record_external_attempt(&key, false);
                    info!(target: "metadata_external",
                        "MusicBrainz album-artist sweep {} found no usable match for '{}' (artist='{}')",
                        progress_label,
                        album.title,
                        artist_name
                    );
                }
                Err(err) => {
                    failed_albums = failed_albums.saturating_add(1);
                    progress.record_failed_attempt();
                    warn!(target: "metadata_external",
                        "MusicBrainz album-artist sweep {} resolution failed for '{}' (artist='{}'): {}",
                        progress_label,
                        album.title,
                        artist_name,
                        err
                    );
                }
            }

            if crate::metadata_coordinator::apply_metadata(|| Ok(())).is_err() {
                return progress;
            }

            if let Err(err) = attempt.finish(receipt_outcome) {
                warn!(target: "metadata_external", "Credit retry receipt failed: {}", err);
            }
        }

        if progress.remaining == 0 || offset + page_size >= total {
            break;
        }

        offset += page_size;
    }

    info!(target: "metadata_external",
        "MusicBrainz album-artist sweep finished: seen={}, skipped={}, matched={}, unmatched={}, failed={}, updated={}",
        seen_albums,
        skipped_albums,
        matched_albums,
        unmatched_albums,
        failed_albums,
        updated_albums
    );

    progress
}

pub(super) async fn run_tag_error_album_enrichment(
    library: &Library,
    client: &Client,
    config: &ExternalConfig,
    min_interval: Duration,
    limit: usize,
    replace_complete: bool,
    activity: &ActivityStore,
    metadata_events: &MetadataEventBus,
    work: &MetadataWorkHandle,
    shutdown: Option<&Shutdown>,
    selection: &Selection,
    visited: &mut HashSet<String>,
) -> PhaseProgress {
    let mut progress = PhaseProgress::new(limit);
    if progress.remaining == 0 || library.is_cancelled() || selection.is_empty() {
        return progress;
    }

    let page_size = 100;
    let mut offset = 0usize;
    loop {
        if library.is_cancelled() {
            return progress;
        }

        let (items, total) = match match selection {
            Selection::All => library.list_tag_errors(page_size, offset),
            Selection::Ids(ids) => ids
                .iter()
                .skip(offset)
                .take(page_size)
                .map(|id| library.album_tag_error(id))
                .collect::<Result<Vec<_>, _>>()
                .map(|items| (items.into_iter().flatten().collect(), ids.len())),
            Selection::None => Ok((Vec::new(), 0)),
        } {
            Ok(result) => result,
            Err(err) => {
                warn!(target: "metadata_external", "External tag error sweep failed: {}", err);
                progress.record_failed();
                return progress;
            }
        };
        work.set_total(total);
        for info in items {
            if library.is_cancelled() {
                return progress;
            }

            if progress.remaining == 0 {
                break;
            }

            if !selection.contains(&info.album_id) || !visited.insert(info.album_id.clone()) {
                continue;
            }

            let _completed = crate::metadata_coordinator::work_item("albums", &info.album_id);
            let _item = work.item(&info.artist_name, Some(&info.album_title));
            match library.get_album(&info.album_id) {
                Ok(Some(album)) => {
                    let artist_name = if !info.artist_name.trim().is_empty() {
                        info.artist_name.clone()
                    } else {
                        library
                            .get_artist(&info.artist_id)
                            .ok()
                            .and_then(|artist| artist.map(|value| value.name))
                            .unwrap_or_else(|| "Unknown Artist".to_string())
                    };
                    let result = fetch_album_enrichment(
                        library,
                        client,
                        config,
                        min_interval,
                        &album,
                        &artist_name,
                        replace_complete,
                        Some(activity),
                        Some(metadata_events),
                        shutdown,
                    )
                    .await;
                    progress.record_fetch(result);
                }
                Ok(None) => progress.record_skip(),
                Err(err) => {
                    progress.record_failed();
                    warn!(target: "metadata_external", "External tag error album lookup failed: {}", err);
                }
            }
        }

        if progress.remaining == 0 || offset + page_size >= total {
            break;
        }

        offset += page_size;
    }

    progress
}

pub(super) fn musicbrainz_source(config: &ExternalConfig) -> Option<ExternalSource> {
    config
        .sources
        .iter()
        .find(|source| matches!(source.provider, Provider::MusicBrainz))
        .cloned()
}

fn load_all_artists(library: &Library) -> Result<Vec<Artist>, library::LibraryError> {
    let mut items = Vec::new();
    let mut cursor = None;
    let limit = 200usize;
    loop {
        if library.is_cancelled() {
            return Err(library::LibraryError::Cancelled);
        }

        let (mut batch, total) = library.page_artists(&mut cursor, limit)?;
        items.append(&mut batch);

        if items.len() >= total {
            break;
        }
    }

    Ok(items)
}

fn merge_known_artists(target: &mut Vec<Artist>, incoming: &[Artist]) {
    for artist in incoming {
        if target.iter().any(|existing| existing.id == artist.id) {
            continue;
        }

        target.push(artist.clone());
    }
}
