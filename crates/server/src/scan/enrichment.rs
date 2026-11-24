//! Fetch metadata and artwork for an individual artist or album.

use std::future::Future;
use std::path::Path;
use std::time::Duration;

use bytes::Bytes;
use common::{Album, Artist};
use library::{AlbumSourceIdentity, Library};
use reqwest::Client;
use tracing::{info, warn};

use super::coordinator::config_timeout;
use super::external_attempt_key;
use super::sweep::musicbrainz_source;
use crate::activity_store::ActivityStore;
use crate::artist_artwork::ArtistAssetSource;
use crate::assets::{image_ext_from_mime, image_ext_from_url};
use crate::external;
use crate::external::ExternalConfig;
use crate::metadata_events::MetadataEventBus;
use crate::metadata_policy::{Lookup, MissingFields};
use crate::musicbrainz_album_artists::identity_source_fingerprint;
use crate::musicbrainz_album_artists::{AlbumIdentityOutcome, MusicBrainzAlbumArtistResolver, ResolveOptions};
use crate::performance::MetadataTiming;
use crate::shutdown::Shutdown;

pub(super) fn album_metadata_missing_fields(album: &Album) -> &'static str {
    let description_present = album.summary.as_ref().is_some_and(|summary| !summary.trim().is_empty());
    match (description_present, album.genres.is_empty()) {
        (true, false) => "none",
        (false, false) => "description",
        (true, true) => "genres",
        (false, true) => "description, genres",
    }
}

pub(super) fn log_album_metadata_storage_outcome(
    library: &Library,
    album: &Album,
    artist_name: &str,
    replace: bool,
    received_description_present: bool,
    received_genre_count: usize,
    updated: bool,
) {
    // The provider payload can be partial, and replacing metadata preserves
    // previously stored fields when those fields are absent from the response.
    // Read the committed record rather than interpreting the payload as storage.
    match library.get_album(&album.id) {
        Ok(Some(persisted)) => info!(target: "metadata_external",
            event = "album_metadata_storage",
            album_id = %album.id,
            artist = artist_name,
            album = %album.title,
            replace,
            received_description_present,
            received_genre_count,
            updated,
            persisted_description_present = persisted
                .summary
                .as_ref()
                .is_some_and(|summary| !summary.trim().is_empty()),
            persisted_genre_count = persisted.genres.len(),
            persisted_complete = persisted.has_enriched_metadata(),
            missing_fields = album_metadata_missing_fields(&persisted),
            "Album metadata storage result"
        ),
        Ok(None) => warn!(target: "metadata_external",
            event = "album_metadata_storage",
            album_id = %album.id,
            artist = artist_name,
            album = %album.title,
            replace,
            received_description_present,
            received_genre_count,
            updated,
            outcome = "missing_record",
            "Album metadata storage could not be verified: album record is missing"
        ),
        Err(err) => warn!(target: "metadata_external",
            event = "album_metadata_storage",
            album_id = %album.id,
            artist = artist_name,
            album = %album.title,
            replace,
            received_description_present,
            received_genre_count,
            updated,
            outcome = "read_failed",
            error = %err,
            "Album metadata storage could not be verified: persisted record read failed"
        ),
    }
}

#[derive(Clone, Copy)]
pub struct FetchResult {
    pub attempted: bool,
    pub updated: bool,
    pub failed: bool,
}

impl FetchResult {
    fn skipped() -> Self {
        Self {
            attempted: false,
            updated: false,
            failed: false,
        }
    }

    fn attempted(updated: bool) -> Self {
        Self {
            attempted: true,
            updated,
            failed: false,
        }
    }

    pub(super) fn failed() -> Self {
        Self {
            attempted: true,
            updated: false,
            failed: true,
        }
    }
}

pub async fn fetch_artist_enrichment(
    library: &Library,
    client: &Client,
    config: &ExternalConfig,
    min_interval: Duration,
    metadata_root: &Path,
    artist: &Artist,
    replace: bool,
    activity: Option<&ActivityStore>,
    metadata_events: Option<&MetadataEventBus>,
) -> FetchResult {
    if library.is_cancelled() {
        return FetchResult::skipped();
    }

    if !replace && !needs_artist_enrichment(artist) {
        info!(target: "metadata_external",
            "External metadata: skipping artist '{}' (already enriched)",
            artist.name
        );
        return FetchResult::skipped();
    }

    let key = external_attempt_key("artist", &artist.id);
    let fingerprint = common::artist_identity_key(&artist.name);
    let policy = Lookup::new(library, "artist", &artist.id, &fingerprint, min_interval, replace);
    let fetch_config = policy.select(config, missing_artist_fields(artist));
    if fetch_config.sources.is_empty() {
        return FetchResult::skipped();
    }

    let mut timing = MetadataTiming::new("artist");
    let _ = library.record_external_attempt(&key, false);
    if let Some(timing) = timing.as_mut() {
        timing.stage("store_attempt");
    }

    info!(target: "metadata_external", "Fetching external artist metadata for '{}'", artist.name);
    let fetched = external::fetch_artist_with_policy(client, &fetch_config, &artist.name, Some(&policy)).await;

    if library.is_cancelled() {
        return FetchResult::skipped();
    }

    if let Some(timing) = timing.as_mut() {
        timing.stage("fetch");
    }

    let result = match fetched {
        Ok(Some(metadata)) => {
            let summary = metadata.summary.as_deref().filter(|value| !value.trim().is_empty()).unwrap_or("<none>");
            info!(target: "metadata_external",
                "External artist metadata received for '{}': summary='{}', genres={:?}, logo_url={}, banner_url={}",
                artist.name,
                summary,
                metadata.genres,
                metadata.logo_url.as_deref().unwrap_or("<none>"),
                metadata.banner_url.as_deref().unwrap_or("<none>")
            );
            let (logo_ref, banner_ref) = store_artist_assets(metadata_root, client, config, &artist.id, &metadata, replace).await;

            if library.is_cancelled() {
                return FetchResult::skipped();
            }

            if let Some(timing) = timing.as_mut() {
                timing.stage("artwork");
            }

            let mut failed = false;
            let updated = match crate::metadata_coordinator::apply_metadata(|| {
                library.update_artist_enrichment(&artist.id, metadata.summary, &metadata.genres, logo_ref, banner_ref, replace)
            }) {
                Ok(updated) => updated,
                Err(err) => {
                    warn!(target: "metadata_external",
                        "External artist metadata update failed for {}: {}",
                        artist.name, err
                    );
                    failed = true;
                    false
                }
            };
            if updated {
                if let Some(metadata_events) = metadata_events {
                    metadata_events.emit_artist(&artist.id);
                }
            }

            if let Some(activity) = activity {
                let _ = activity.add_event("metadata", format!("Fetched metadata for artist '{}'.", artist.name));
            }

            let _ = library.record_external_attempt(&key, true);
            if let Some(mut timing) = timing {
                timing.stage("store");
                timing.finish(if failed { "error" } else { "ok" }, updated);
            }

            if failed {
                FetchResult::failed()
            } else {
                FetchResult::attempted(updated)
            }
        }
        Ok(None) => {
            info!(target: "metadata_external", "External artist metadata not found for '{}'", artist.name);
            // Keep the cooldown anchored at completion, including slow sources.
            let _ = library.record_external_attempt(&key, false);
            if let Some(timing) = timing {
                timing.finish("not_found", false);
            }

            FetchResult::attempted(false)
        }
        Err(err) => {
            policy.finish();
            warn!(target: "metadata_external", "External artist fetch failed for {}: {}", artist.name, err);
            if let Some(timing) = timing {
                timing.finish("error", false);
            }

            FetchResult::failed()
        }
    };
    if !result.failed {
        policy.finish();
    }

    result
}

#[derive(Default)]
pub(super) struct AlbumMetadataIdentity {
    pub(super) identity: Option<AlbumSourceIdentity>,
    ambiguous: bool,
}

pub(super) async fn resolve_album_metadata_identity(
    library: &Library,
    client: &Client,
    config: &ExternalConfig,
    album: &Album,
    shutdown: Option<&Shutdown>,
    tracks: &[common::Track],
    fingerprint: &str,
    min_interval: Duration,
) -> AlbumMetadataIdentity {
    if library.is_cancelled() {
        return AlbumMetadataIdentity::default();
    }

    let result = async {
        if let Some(identity) = library
            .get_album_source_identity(&album.id, &fingerprint)
            .map_err(|err| err.to_string())?
        {
            info!(target: "metadata_external",
                event = "metadata_source_identity_cache",
                album_id = album.id,
                release_group_id = identity.musicbrainz_release_group_id,
                outcome = "hit"
            );
            return Ok::<_, String>(AlbumMetadataIdentity {
                identity: Some(identity),
                ambiguous: false,
            });
        }

        info!(target: "metadata_external",
            event = "metadata_source_identity_cache",
            album_id = album.id,
            outcome = "miss"
        );
        let Some(source) = musicbrainz_source(config) else {
            return Ok(AlbumMetadataIdentity::default());
        };

        let user_agent = source.user_agent.as_deref().unwrap_or_default().trim();
        if user_agent.is_empty() {
            return Ok(AlbumMetadataIdentity::default());
        }

        let policy = Lookup::new(library, "album_identity", &album.id, &fingerprint, min_interval, false);
        let attempt = match policy.claim(&source)? {
            Some(attempt) => attempt,
            None => {
                return Ok(AlbumMetadataIdentity {
                    identity: None,
                    ambiguous: library
                        .metadata_request_outcome(&policy.key(&source), &fingerprint)
                        .map_err(|err| err.to_string())?
                        .as_deref()
                        == Some("ambiguous"),
                })
            }
        };
        let mut resolver = MusicBrainzAlbumArtistResolver::new(client, user_agent, source.timeout, ResolveOptions::default());
        if let Some(shutdown) = shutdown {
            resolver = resolver.with_shutdown(shutdown.clone());
        }

        let verified = match resolver.resolve_album_identity_outcome(library, album, &tracks).await? {
            AlbumIdentityOutcome::Verified(identity) => identity,
            AlbumIdentityOutcome::NoMatch => {
                attempt.finish("no_match").map_err(|err| err.to_string())?;
                return Ok(AlbumMetadataIdentity::default());
            }
            AlbumIdentityOutcome::Ambiguous => {
                attempt.finish("ambiguous").map_err(|err| err.to_string())?;
                return Ok(AlbumMetadataIdentity {
                    identity: None,
                    ambiguous: true,
                });
            }
        };
        let identity = verified.to_source_identity();
        if let Err(err) = library.set_album_source_identity(&album.id, &identity) {
            // Verified proof remains usable for this request if optional persistence fails.
            warn!(target: "metadata_external", event = "metadata_source_identity_cache", album_id = album.id,
                outcome = "write_failed", error = %err);
        }

        info!(target: "metadata_external",
            event = "metadata_source_identity_cache",
            album_id = album.id,
            release_group_id = identity.musicbrainz_release_group_id,
            outcome = "verified"
        );
        attempt.finish("verified").map_err(|err| err.to_string())?;

        Ok(AlbumMetadataIdentity {
            identity: Some(identity),
            ambiguous: false,
        })
    }
    .await;

    if library.is_cancelled() {
        return AlbumMetadataIdentity::default();
    }

    match result {
        Ok(identity) => identity,
        Err(err) => {
            warn!(target: "metadata_external", event = "metadata_album_identity_failed", album_id = album.id,
                album = album.title, error = %err,
                "Album identity resolution failed; literal provider matching remains available");
            AlbumMetadataIdentity::default()
        }
    }
}

pub async fn fetch_album_enrichment(
    library: &Library,
    client: &Client,
    config: &ExternalConfig,
    min_interval: Duration,
    album: &Album,
    artist_name: &str,
    replace: bool,
    activity: Option<&ActivityStore>,
    metadata_events: Option<&MetadataEventBus>,
    shutdown: Option<&Shutdown>,
) -> FetchResult {
    if library.is_cancelled() {
        return FetchResult::skipped();
    }

    if !replace && !needs_album_enrichment(album) {
        info!(target: "metadata_external",
            album_id = %album.id,
            artist = artist_name,
            "External metadata: skipping album '{}' (already enriched)",
            album.title
        );
        return FetchResult::skipped();
    }

    let key = external_attempt_key("album", &album.id);
    let tracks = match library.get_album_tracks(&album.id) {
        Ok(tracks) => tracks,
        Err(err) => {
            warn!(target: "metadata_external", "Cannot load album identity context: {}", err);
            return FetchResult::failed();
        }
    };
    let fingerprint = match identity_source_fingerprint(library, album, &tracks) {
        Ok(fingerprint) => fingerprint,
        Err(err) => {
            warn!(target: "metadata_external", "Cannot fingerprint album identity: {}", err);
            return FetchResult::failed();
        }
    };
    let policy = Lookup::new(library, "album", &album.id, &fingerprint, min_interval, replace);
    let fetch_config = policy.select(config, missing_album_fields(album));
    if fetch_config.sources.is_empty() {
        return FetchResult::skipped();
    }

    let mut timing = MetadataTiming::new("album");
    let _ = library.record_external_attempt(&key, false);
    if let Some(timing) = timing.as_mut() {
        timing.stage("store_attempt");
    }

    info!(target: "metadata_external",
        album_id = %album.id,
        "Fetching external album metadata for '{}' - '{}'",
        artist_name, album.title
    );
    let identity = resolve_album_metadata_identity(library, client, config, album, shutdown, &tracks, &fingerprint, min_interval).await;

    if library.is_cancelled() {
        return FetchResult::skipped();
    }

    let fetched = if identity.ambiguous {
        info!(target: "metadata_external",
            event = "metadata_lookup_skipped",
            album_id = album.id,
            reason = "ambiguous_verified_album_groups",
            "Conflicting verified album groups prevent literal metadata fallback"
        );

        Ok(None)
    } else {
        external::fetch_album_with_policy(
            client,
            &fetch_config,
            artist_name,
            &album.title,
            identity.identity.as_ref(),
            Some(&policy),
        )
        .await
    };

    if library.is_cancelled() {
        return FetchResult::skipped();
    }

    if let Some(timing) = timing.as_mut() {
        timing.stage("fetch");
    }

    let result = match fetched {
        Ok(Some(metadata)) => {
            let received_description_present = metadata.summary.as_ref().is_some_and(|summary| !summary.trim().is_empty());
            let received_genre_count = metadata.genres.len();
            let summary = metadata.summary.as_deref().filter(|value| !value.trim().is_empty()).unwrap_or("<none>");
            info!(target: "metadata_external",
                album_id = %album.id,
                "External album metadata received for '{} - {}': summary='{}', genres={:?}",
                artist_name, album.title, summary, metadata.genres
            );
            let mut failed = false;
            let updated = match crate::metadata_coordinator::apply_metadata(|| {
                library.update_album_enrichment(&album.id, metadata.summary, &metadata.genres, replace)
            }) {
                Ok(updated) => {
                    log_album_metadata_storage_outcome(
                        library,
                        album,
                        artist_name,
                        replace,
                        received_description_present,
                        received_genre_count,
                        updated,
                    );
                    updated
                }
                Err(err) => {
                    warn!(target: "metadata_external",
                        event = "album_metadata_storage",
                        album_id = %album.id,
                        artist = artist_name,
                        album = %album.title,
                        replace,
                        received_description_present,
                        received_genre_count,
                        outcome = "write_failed",
                        "External album metadata update failed for {} - {}: {}",
                        artist_name, album.title, err
                    );
                    failed = true;
                    false
                }
            };
            if updated {
                if let Some(metadata_events) = metadata_events {
                    metadata_events.emit_album(&album.id, Some(album.artist_id.clone()));
                }
            }

            if let Some(activity) = activity {
                let _ = activity.add_event(
                    "metadata",
                    format!("Fetched metadata for album '{}' ({artist}).", album.title, artist = artist_name),
                );
            }

            let _ = library.record_external_attempt(&key, true);
            if let Some(mut timing) = timing {
                timing.stage("store");
                timing.finish(if failed { "error" } else { "ok" }, updated);
            }

            if failed {
                FetchResult::failed()
            } else {
                FetchResult::attempted(updated)
            }
        }
        Ok(None) => {
            info!(target: "metadata_external",
                album_id = %album.id,
                "External album metadata not found for '{} - {}'",
                artist_name, album.title
            );
            let _ = library.record_external_attempt(&key, false);
            if let Some(timing) = timing {
                timing.finish("not_found", false);
            }

            FetchResult::attempted(false)
        }
        Err(err) => {
            policy.finish();
            warn!(target: "metadata_external",
                album_id = %album.id,
                "External album fetch failed for {} - {}: {}",
                artist_name, album.title, err
            );
            if let Some(timing) = timing {
                timing.finish("error", false);
            }

            FetchResult::failed()
        }
    };
    if !result.failed {
        policy.finish();
    }

    result
}

pub(super) fn missing_artist_fields(artist: &Artist) -> MissingFields {
    MissingFields {
        description: artist.summary.as_ref().is_none_or(|value| value.trim().is_empty()),
        genres: artist.genres.is_empty(),
        artwork: artist.logo_ref.is_none() || artist.banner_ref.is_none(),
    }
}

pub(super) fn missing_album_fields(album: &Album) -> MissingFields {
    MissingFields {
        description: album.summary.as_ref().is_none_or(|value| value.trim().is_empty()),
        genres: album.genres.is_empty(),
        artwork: false,
    }
}

pub(super) fn needs_artist_enrichment(artist: &Artist) -> bool {
    artist.summary.as_ref().map(|value| value.trim().is_empty()).unwrap_or(true)
        || artist.genres.is_empty()
        || artist.logo_ref.is_none()
        || artist.banner_ref.is_none()
}

pub(super) fn needs_album_enrichment(album: &Album) -> bool {
    !album.has_enriched_metadata()
}

async fn store_artist_assets(
    metadata_root: &Path,
    client: &Client,
    config: &ExternalConfig,
    artist_id: &str,
    metadata: &external::ExternalMetadata,
    replace: bool,
) -> (Option<String>, Option<String>) {
    // Independent assets use separate directories; one slow download need not
    // delay starting the other. Verified source-URL cache checks stay first.
    tokio::join!(
        async {
            match metadata.logo_url.as_deref() {
                Some(url) => fetch_and_store_asset(metadata_root, client, config, artist_id, "logo", url, replace).await,
                None => None,
            }
        },
        async {
            match metadata.banner_url.as_deref() {
                Some(url) => fetch_and_store_asset(metadata_root, client, config, artist_id, "banner", url, replace).await,
                None => None,
            }
        }
    )
}

async fn fetch_and_store_asset(
    metadata_root: &Path,
    client: &Client,
    config: &ExternalConfig,
    artist_id: &str,
    label: &str,
    url: &str,
    replace: bool,
) -> Option<String> {
    fetch_and_store_asset_with(metadata_root, artist_id, label, url, replace, || {
        download_image(client, config, url, artist_id, label)
    })
    .await
}

pub(super) async fn fetch_and_store_asset_with<F, Fut>(
    metadata_root: &Path,
    artist_id: &str,
    label: &str,
    url: &str,
    replace: bool,
    download: F,
) -> Option<String>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Option<(Bytes, String)>>,
{
    let started = crate::performance::enabled().then(std::time::Instant::now);
    let (dir_name, _legacy_name) = match label {
        "logo" => ("logos", "logo"),
        "banner" => ("banners", "banner"),
        _ => ("artists", label),
    };
    let base_dir = metadata_root.join(dir_name);
    if let Err(err) = tokio::fs::create_dir_all(&base_dir).await {
        warn!(target: "metadata_external", event = "metadata_artwork_store_failed",
            artist_id, asset = label, stage = "create_directory", error = %err,
            "Cannot prepare provider artwork storage");
        return None;
    }

    let source_record = base_dir.join(format!("{artist_id}.source"));
    if !replace {
        if let Ok(bytes) = tokio::fs::read(&source_record).await {
            if let Ok(cached) = serde_json::from_slice::<ArtistAssetSource>(&bytes) {
                // Older unversioned and legacy assets have no known provider
                // URL. Refresh them once instead of assuming the current URL
                // refers to those bytes.
                if cached.url == url && cached.filename.starts_with(&format!("{artist_id}.")) && Path::new(&cached.filename).components().count() == 1
                {
                    if let Ok(metadata) = tokio::fs::metadata(base_dir.join(&cached.filename)).await {
                        record_asset_timing(started, label, "cache", "ok", Some(metadata.len()));
                        return Some(format!("{dir_name}/{}", cached.filename));
                    }
                }
            }
        }
    }

    let (bytes, ext) = match download().await {
        Some(value) => value,
        None => {
            record_asset_timing(started, label, "network", "error", None);
            return None;
        }
    };
    let byte_count = bytes.len() as u64;
    // A content version changes the stored reference, so metadata listeners
    // can observe replacement artwork even when its provider URL is unchanged.
    let version = blake3::hash(&bytes).to_hex();
    let filename = format!("{artist_id}.{version}.{ext}");
    let path = base_dir.join(&filename);
    if let Err(err) = tokio::fs::write(&path, &bytes).await {
        warn!(target: "metadata_external", event = "metadata_artwork_store_failed",
            artist_id, asset = label, stage = "write_asset", error = %err,
            "Cannot store provider artwork");
        record_asset_timing(started, label, "network", "store_error", Some(byte_count));
        return None;
    }

    if let Ok(record) = serde_json::to_vec(&ArtistAssetSource {
        url: url.to_owned(),
        filename: filename.clone(),
    }) {
        let _ = tokio::fs::write(source_record, record).await;
    }

    record_asset_timing(started, label, "network", "ok", Some(byte_count));

    Some(format!("{}/{}", dir_name, filename))
}

fn record_asset_timing(started: Option<std::time::Instant>, asset: &str, source: &'static str, outcome: &'static str, bytes: Option<u64>) {
    tracing::info!(
        target: "metadata_external",
        event = "metadata_artwork",
        asset,
        source,
        outcome,
        bytes,
        elapsed_ms = started.map(|started| crate::performance::milliseconds(started.elapsed())),
    );
}

async fn download_image(client: &Client, config: &ExternalConfig, url: &str, artist_id: &str, asset: &str) -> Option<(Bytes, String)> {
    let request_id = crate::performance::next_id();
    let started = std::time::Instant::now();
    tracing::debug!(target: "metadata_external", event = "metadata_artwork_request",
        request_id, artist_id, asset, method = "GET", "Sending provider artwork request");
    let mut response = match client.get(url).timeout(config_timeout(config)).send().await {
        Ok(response) => response,
        Err(err) => {
            warn!(target: "metadata_external", event = "metadata_artwork_request_failed",
                request_id, artist_id, asset, stage = "send", error = %err.without_url(),
                "Provider artwork request failed");
            return None;
        }
    };
    info!(target: "metadata_external", event = "metadata_artwork_response",
        request_id, artist_id, asset, http_status = response.status().as_u16(),
        content_length = response.content_length(),
        elapsed_ms = crate::performance::milliseconds(started.elapsed()),
        "Provider artwork returned HTTP response");

    if !response.status().is_success() {
        return None;
    }

    let headers = response.headers().clone();
    const MAX_PROVIDER_ARTWORK_BYTES: usize = 16 * 1024 * 1024;
    if response.content_length().is_some_and(|length| length > MAX_PROVIDER_ARTWORK_BYTES as u64) {
        warn!(target: "metadata_external", event = "metadata_artwork_request_failed",
            request_id, artist_id, asset, reason = "encoded_byte_limit",
            limit_bytes = MAX_PROVIDER_ARTWORK_BYTES, "Provider artwork exceeds size limit");
        return None;
    }

    let mut bytes = Vec::new();
    loop {
        let chunk = match response.chunk().await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(err) => {
                warn!(target: "metadata_external", event = "metadata_artwork_request_failed",
                    request_id, artist_id, asset, stage = "body", error = %err.without_url(),
                    "Provider artwork response could not be read");
                return None;
            }
        };
        if chunk.len() > MAX_PROVIDER_ARTWORK_BYTES.saturating_sub(bytes.len()) {
            warn!(target: "metadata_external", event = "metadata_artwork_request_failed",
                request_id, artist_id, asset, reason = "encoded_byte_limit",
                limit_bytes = MAX_PROVIDER_ARTWORK_BYTES, "Provider artwork exceeds size limit");
            return None;
        }

        bytes.extend_from_slice(&chunk);
    }

    let bytes = Bytes::from(bytes);
    let mut ext = headers
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(image_ext_from_mime);
    if ext.is_none() {
        ext = image_ext_from_url(url);
    }

    let ext = ext.unwrap_or("jpg").to_string();
    info!(target: "metadata_external", event = "metadata_artwork_response_received",
        request_id, artist_id, asset, bytes = bytes.len(), format = ext,
        elapsed_ms = crate::performance::milliseconds(started.elapsed()),
        "Provider artwork response received");

    Some((bytes, ext))
}
