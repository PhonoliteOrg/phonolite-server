use std::collections::HashSet;

use super::enrichment::{
    album_metadata_missing_fields, fetch_and_store_asset_with, log_album_metadata_storage_outcome, resolve_album_metadata_identity,
};
use super::sweep::{log_persisted_album_metadata_totals, run_album_enrichment_sweep, run_tag_error_album_enrichment, PhaseProgress};
use super::{sweep::SweepBudget, FetchResult};
use crate::metadata_coordinator::Selection;
use crate::musicbrainz_album_artists::identity_source_fingerprint;

fn metadata_album(summary: Option<&str>, genres: &[&str]) -> common::Album {
    serde_json::from_value(serde_json::json!({
        "id": "diagnostic-album", "artist_id": "artist", "artist_names": ["Artist"],
        "title": "Diagnostic Album", "year": null, "folder_relpath": "Artist/Album",
        "cover_ref": null, "summary": summary, "genres": genres
    }))
    .unwrap()
}

fn metadata_test_library(album: Option<&common::Album>) -> library::Library {
    let db = std::sync::Arc::new(
        redb::Database::builder()
            .create_with_backend(redb::backends::InMemoryBackend::new())
            .unwrap(),
    );
    let library = library::Library::load_or_scan_with_db(Vec::new(), db.clone()).unwrap().0;
    if let Some(album) = album {
        let transaction = db.begin_write().unwrap();

        {
            let mut albums = transaction.open_table(redb::TableDefinition::<&str, &[u8]>::new("albums")).unwrap();
            let encoded = bincode::serialize(album).unwrap();
            albums.insert(album.id.as_str(), encoded.as_slice()).unwrap();
            let mut meta = transaction.open_table(redb::TableDefinition::<&str, &[u8]>::new("meta")).unwrap();
            let counts = bincode::serialize(&library::AlbumMetadataStats {
                completed: usize::from(album.has_enriched_metadata()),
                total: 1,
            })
            .unwrap();
            meta.insert("album_metadata_stats_v1", counts.as_slice()).unwrap();
        }

        transaction.commit().unwrap();
    }

    library
}

#[tokio::test]
async fn metadata_identity_cache_reuses_proof_without_enabling_musicbrainz_requests() {
    let album = metadata_album(None, &[]);
    let library = metadata_test_library(Some(&album));
    let fingerprint = identity_source_fingerprint(&library, &album, &[]).unwrap();
    let identity = library::AlbumSourceIdentity {
        schema_version: library::ALBUM_SOURCE_IDENTITY_SCHEMA_VERSION,
        context_fingerprint: fingerprint.clone(),
        musicbrainz_release_id: "c547b57a-0cf7-4fbe-85d4-759a1193a6f8".into(),
        musicbrainz_release_group_id: "4587e021-3f9d-43a6-81f3-50505e05fbd3".into(),
        canonical_title: "Diagnostic Album".into(),
        artist_names: vec!["Artist".into()],
        artist_ids: vec!["070d193a-845c-479f-980e-bef15710653e".into()],
        verified_at_ms: 1,
        evidence: "previously verified test proof".into(),
    };
    library.set_album_source_identity(&album.id, &identity).unwrap();
    // No providers configured: this must be a cache-only path.
    let config = crate::external::ExternalConfig { sources: Vec::new() };
    let client = reqwest::Client::new();
    assert_eq!(
        resolve_album_metadata_identity(
            &library,
            &client,
            &config,
            &album,
            None,
            &[],
            &fingerprint,
            std::time::Duration::from_secs(3600)
        )
        .await
        .identity,
        Some(identity)
    );
    let mut changed = album;
    changed.title = "A different source album".into();
    assert!(resolve_album_metadata_identity(
        &library,
        &client,
        &config,
        &changed,
        None,
        &[],
        &identity_source_fingerprint(&library, &changed, &[]).unwrap(),
        std::time::Duration::from_secs(3600)
    )
    .await
    .identity
    .is_none());
}

#[derive(Clone)]
struct MetadataLogWriter(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for MetadataLogWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);

        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn capture_metadata_logs(action: impl FnOnce()) -> String {
    let output = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let writer = MetadataLogWriter(output.clone());
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, action);
    let bytes = output.lock().unwrap().clone();
    String::from_utf8(bytes).unwrap()
}

#[test]
fn metadata_missing_field_diagnostics_distinguish_each_incomplete_state() {
    for (summary, genres, expected) in [
        (None, Vec::new(), "description, genres"),
        (Some(" \n\t"), vec!["Rock"], "description"),
        (Some("Description"), Vec::new(), "genres"),
        (Some("Description"), vec!["Rock"], "none"),
    ] {
        let album = metadata_album(summary, &genres);
        assert_eq!(album_metadata_missing_fields(&album), expected);
        assert_eq!(album.has_enriched_metadata(), expected == "none");
    }
}

#[test]
fn metadata_storage_diagnostics_read_committed_fields_and_report_cached_completeness() {
    let album = metadata_album(Some("Existing description"), &["Rock"]);
    let library = metadata_test_library(Some(&album));
    let updated = library.update_album_enrichment(&album.id, None, &["Jazz".into()], true).unwrap();
    assert!(updated);
    let logs = capture_metadata_logs(|| {
        log_album_metadata_storage_outcome(&library, &album, "Artist", true, false, 1, updated);
        log_persisted_album_metadata_totals(&library);
    });
    for field in [
        "album_id=diagnostic-album",
        "received_description_present=false",
        "received_genre_count=1",
        "updated=true",
        "persisted_description_present=true",
        "persisted_genre_count=1",
        "persisted_complete=true",
        "missing_fields=\"none\"",
        "complete=1 total=1 incomplete=0",
    ] {
        assert!(logs.contains(field), "{logs}");
    }

    assert_eq!(
        library.get_album(&album.id).unwrap().unwrap().summary.as_deref(),
        Some("Existing description")
    );

    // A received genre can normalize away. The committed record and cached
    // count, rather than raw payload size or updated=true, define completion.
    let updated = library.update_album_enrichment(&album.id, None, &[" \t".into()], true).unwrap();
    assert!(updated);
    let logs = capture_metadata_logs(|| {
        log_album_metadata_storage_outcome(&library, &album, "Artist", true, false, 1, updated);
        log_persisted_album_metadata_totals(&library);
    });
    for field in [
        "received_genre_count=1",
        "updated=true",
        "persisted_genre_count=0",
        "persisted_complete=false",
        "missing_fields=\"genres\"",
        "complete=0 total=1 incomplete=1",
    ] {
        assert!(logs.contains(field), "{logs}");
    }
}

#[test]
fn metadata_storage_diagnostics_do_not_claim_completeness_when_verification_fails() {
    let album = metadata_album(None, &[]);
    let library = metadata_test_library(None);
    let missing = capture_metadata_logs(|| {
        log_album_metadata_storage_outcome(&library, &album, "Artist", false, true, 1, false);
    });
    assert!(missing.contains("outcome=\"missing_record\""), "{missing}");
    assert!(!missing.contains("persisted_complete="), "{missing}");

    let db = library.db();
    let transaction = db.begin_write().unwrap();

    {
        let mut albums = transaction.open_table(redb::TableDefinition::<&str, &[u8]>::new("albums")).unwrap();
        albums.insert(album.id.as_str(), &[0xff_u8][..]).unwrap();
    }

    transaction.commit().unwrap();

    let failed = capture_metadata_logs(|| {
        log_album_metadata_storage_outcome(&library, &album, "Artist", false, true, 1, false);
    });
    assert!(failed.contains("outcome=\"read_failed\""), "{failed}");
    assert!(!failed.contains("persisted_complete="), "{failed}");
}

struct AssetTestDirectory(std::path::PathBuf);

impl AssetTestDirectory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("phonolite-artist-assets-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for AssetTestDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn metadata_sweep_checks_advance_without_claiming_unmatched_or_deferred_albums_complete() {
    let dir = AssetTestDirectory::new();
    for title in ["First", "Second"] {
        let folder = dir.0.join("Artist").join(title);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("Track.mp3"), b"untagged audio fixture").unwrap();
    }

    let db = std::sync::Arc::new(
        redb::Database::builder()
            .create_with_backend(redb::backends::InMemoryBackend::new())
            .unwrap(),
    );
    let library = library::Library::load_or_scan_with_db(
        vec![library::LibraryRoot {
            id: String::new(),
            path: dir.0.clone(),
        }],
        db.clone(),
    )
    .unwrap()
    .0;
    let albums = library.list_albums(None, 10, 0).unwrap().0;
    assert_eq!(albums.len(), 2);
    library
        .record_external_attempt(&super::external_attempt_key("album", &albums[0].id), false)
        .unwrap();
    let activity = crate::activity_store::ActivityStore::new(db);
    activity.init_tables().unwrap();
    let events = crate::metadata_events::MetadataEventBus::new(16);
    let work = std::sync::Arc::new(crate::metadata_progress::MetadataWork::default());
    let job = work.start(crate::metadata_progress::MetadataPhase::Albums);
    // No providers: the other album is unmatched without any network requests.
    let phase = run_album_enrichment_sweep(
        &library,
        &reqwest::Client::new(),
        &crate::external::ExternalConfig { sources: Vec::new() },
        std::time::Duration::from_secs(3600),
        usize::MAX,
        false,
        &activity,
        &events,
        &job,
        None,
        &Selection::All,
        &mut HashSet::new(),
    )
    .await;

    assert_eq!(phase.stats.skipped, 2);
    assert_eq!(phase.stats.attempted, 0);
    let progress = work.snapshot().unwrap();
    assert_eq!(progress.checked, 2);
    assert_eq!(progress.total, Some(2));
    let stored = library.album_metadata_stats().unwrap();
    assert_eq!(stored.completed, 0);
    assert_eq!(stored.total, 2);
}

#[tokio::test]
async fn forced_tag_error_and_catalog_passes_check_each_album_once() {
    let dir = AssetTestDirectory::new();
    let folder = dir.0.join("Artist").join("Album");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("Track.mp3"), b"untagged audio fixture").unwrap();
    let db = std::sync::Arc::new(
        redb::Database::builder()
            .create_with_backend(redb::backends::InMemoryBackend::new())
            .unwrap(),
    );
    let library = library::Library::load_or_scan_with_db(
        vec![library::LibraryRoot {
            id: String::new(),
            path: dir.0.clone(),
        }],
        db.clone(),
    )
    .unwrap()
    .0;
    assert_eq!(library.list_tag_errors(10, 0).unwrap().1, 1);
    let activity = crate::activity_store::ActivityStore::new(db);
    activity.init_tables().unwrap();
    let events = crate::metadata_events::MetadataEventBus::new(16);
    let work = std::sync::Arc::new(crate::metadata_progress::MetadataWork::default());
    let job = work.start(crate::metadata_progress::MetadataPhase::Albums);
    let config = crate::external::ExternalConfig { sources: Vec::new() };
    let client = reqwest::Client::new();
    let mut visited = HashSet::new();
    run_tag_error_album_enrichment(
        &library,
        &client,
        &config,
        std::time::Duration::from_secs(3600),
        usize::MAX,
        true,
        &activity,
        &events,
        &job,
        None,
        &Selection::All,
        &mut visited,
    )
    .await;
    assert_eq!(work.snapshot().unwrap().checked, 1);
    let phase = run_album_enrichment_sweep(
        &library,
        &client,
        &config,
        std::time::Duration::from_secs(3600),
        usize::MAX,
        true,
        &activity,
        &events,
        &job,
        None,
        &Selection::All,
        &mut visited,
    )
    .await;

    assert_eq!(work.snapshot().unwrap().checked, 1);
    assert_eq!(phase.stats.attempted, 0);
    assert_eq!(visited.len(), 1);
}

#[tokio::test]
async fn artist_artwork_reuses_verified_url_cache_and_refreshes_changed_urls_or_replacements() {
    let dir = AssetTestDirectory::new();
    let first = fetch_and_store_asset_with(&dir.0, "artist", "logo", "https://example.test/old", false, || async {
        Some((bytes::Bytes::from_static(b"first logo"), "png".to_owned()))
    })
    .await
    .unwrap();
    assert_eq!(tokio::fs::read(dir.0.join(&first)).await.unwrap(), b"first logo");

    let reused = fetch_and_store_asset_with(&dir.0, "artist", "logo", "https://example.test/old", false, || async {
        panic!("unchanged provider URL should reuse verified artwork")
    })
    .await
    .unwrap();
    assert_eq!(reused, first);

    let new_url = fetch_and_store_asset_with(&dir.0, "artist", "logo", "https://example.test/new", false, || async {
        Some((bytes::Bytes::from_static(b"new provider logo"), "webp".to_owned()))
    })
    .await
    .unwrap();

    assert_ne!(new_url, first);
    assert_eq!(tokio::fs::read(dir.0.join(&new_url)).await.unwrap(), b"new provider logo");

    let replacement = fetch_and_store_asset_with(&dir.0, "artist", "logo", "https://example.test/new", true, || async {
        Some((bytes::Bytes::from_static(b"corrected same URL logo"), "webp".to_owned()))
    })
    .await
    .unwrap();

    assert_ne!(replacement, new_url);
    assert_eq!(tokio::fs::read(dir.0.join(&replacement)).await.unwrap(), b"corrected same URL logo");
    let unchanged_bytes = fetch_and_store_asset_with(&dir.0, "artist", "logo", "https://example.test/new", true, || async {
        Some((bytes::Bytes::from_static(b"corrected same URL logo"), "webp".to_owned()))
    })
    .await
    .unwrap();
    assert_eq!(unchanged_bytes, replacement);
}

#[tokio::test]
async fn artwork_refresh_rejects_unverified_legacy_cache_and_failed_download_keeps_previous_asset() {
    let dir = AssetTestDirectory::new();
    let logos = dir.0.join("logos");
    tokio::fs::create_dir_all(&logos).await.unwrap();
    tokio::fs::write(logos.join("artist.jpg"), b"unverified wrong artist").await.unwrap();
    let corrected = fetch_and_store_asset_with(&dir.0, "artist", "logo", "https://example.test/correct", false, || async {
        Some((bytes::Bytes::from_static(b"verified new artist"), "jpg".to_owned()))
    })
    .await
    .unwrap();

    assert_eq!(tokio::fs::read(dir.0.join(&corrected)).await.unwrap(), b"verified new artist");

    assert!(
        fetch_and_store_asset_with(&dir.0, "artist", "logo", "https://example.test/correct", true, || async { None })
            .await
            .is_none()
    );
    assert_eq!(tokio::fs::read(dir.0.join(&corrected)).await.unwrap(), b"verified new artist");
    let retained = fetch_and_store_asset_with(&dir.0, "artist", "logo", "https://example.test/correct", false, || async {
        panic!("a failed refresh must leave the previous verified cache usable")
    })
    .await
    .unwrap();
    assert_eq!(retained, corrected);
}

#[test]
fn normal_sweep_budget_applies_limit_per_phase() {
    let budget = SweepBudget::new(false, 7);

    assert!(!budget.is_disabled());
    assert_eq!(budget.artist_limit(), 7);
    assert_eq!(budget.album_artist_limit(), 7);
    assert_eq!(budget.artist_catchup_limit(), 7);
    assert_eq!(budget.album_limit(), 7);
    assert_eq!(budget.label(), "7 per phase");
}

#[test]
fn zero_normal_sweep_budget_disables_external_scan() {
    let budget = SweepBudget::new(false, 0);

    assert!(budget.is_disabled());
    assert_eq!(budget.artist_limit(), 0);
    assert_eq!(budget.album_limit(), 0);
}

#[test]
fn full_reindex_sweep_budget_is_unlimited() {
    let budget = SweepBudget::new(true, 0);

    assert!(!budget.is_disabled());
    assert_eq!(budget.artist_limit(), usize::MAX);
    assert_eq!(budget.album_artist_limit(), usize::MAX);
    assert_eq!(budget.artist_catchup_limit(), usize::MAX);
    assert_eq!(budget.album_limit(), usize::MAX);
    assert_eq!(budget.label(), "unlimited");
}

#[test]
fn album_artist_attempts_do_not_consume_album_phase_budget() {
    let budget = SweepBudget::new(false, 2);
    let mut album_artist_phase = PhaseProgress::new(budget.album_artist_limit());
    album_artist_phase.record_attempt(false);
    album_artist_phase.record_attempt(true);

    assert_eq!(album_artist_phase.remaining, 0);
    assert_eq!(budget.album_limit(), 2);
}

#[test]
fn failed_fetches_consume_phase_budget_and_are_counted() {
    let mut progress = PhaseProgress::new(2);

    progress.record_fetch(FetchResult::failed());

    assert_eq!(progress.remaining, 1);
    assert_eq!(progress.stats.attempted, 1);
    assert_eq!(progress.stats.failed, 1);
    assert_eq!(progress.stats.skipped, 0);
}
