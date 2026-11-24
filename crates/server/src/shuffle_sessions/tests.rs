use std::sync::atomic::Ordering;

use redb::{Database, TableDefinition};

use super::*;
use crate::shuffle::ShuffleMode;

const TRACKS: TableDefinition<&str, &[u8]> = TableDefinition::new("tracks");

// Invalid metadata bytes deliberately prove Shuffle All only reads IDs.
// No media files, applications, listeners, or background services are used.
fn catalog(count: usize) -> (Library, Arc<Database>) {
    let db = Arc::new(Database::builder().create_with_backend(redb::backends::InMemoryBackend::new()).unwrap());
    let library = Library::load_or_scan_with_db(Vec::new(), db.clone()).unwrap().0;
    let write = db.begin_write().unwrap();

    {
        let mut tracks = write.open_table(TRACKS).unwrap();
        for index in 0..count {
            tracks.insert(format!("track-{index:06}").as_str(), &[255u8][..]).unwrap();
        }
    }

    write.commit().unwrap();

    (library, db)
}

fn request(mode: &str, id: &str) -> ShuffleSessionRequest {
    ShuffleSessionRequest {
        mode: mode.into(),
        artist_id: None,
        album_id: None,
        artist_ids: Vec::new(),
        genres: Vec::new(),
        playlist_id: None,
        start_track_id: None,
        request_id: id.into(),
        client_id: "client".into(),
        limit: None,
    }
}

async fn create(
    store: &ShuffleSessionStore,
    library: &Library,
    user: &str,
    request: ShuffleSessionRequest,
    ids: Option<Vec<String>>,
) -> Result<ShufflePageIds, ShuffleSessionError> {
    store.create(library.clone(), 0, user.into(), "client".into(), request, ids).await
}

#[tokio::test]
async fn complete_36k_decks_share_ids_and_keep_pages_history_and_owners_separate() {
    let (library, _db) = catalog(36_000);
    let store = ShuffleSessionStore::new();
    let started = Instant::now();
    let (alice, bob) = tokio::join!(
        create(&store, &library, "alice", request("all", "first"), None),
        create(&store, &library, "bob", request("all", "first"), None),
    );
    let alice = alice.unwrap();
    let bob = bob.unwrap();
    println!(
        "36k ID-only cold candidate build and two session first pages: {:.3}ms",
        started.elapsed().as_secs_f64() * 1000.0
    );
    assert_eq!(alice.track_ids.len(), 10);
    assert_eq!(alice.total, 36_000);
    assert_eq!(bob.total, 36_000);
    assert_ne!(alice.session_id, bob.session_id);
    assert_eq!(store.inner.builds.load(Ordering::Relaxed), 1);
    {
        let state = store.inner.state.lock();
        let a = &state.sessions[&alice.session_id];
        let b = &state.sessions[&bob.session_id];
        assert!(Arc::ptr_eq(&a.candidates, &b.candidates));
        assert_eq!(std::mem::size_of_val(&a.order[0]), 4);
    }

    let retry = create(&store, &library, "alice", request("all", "first"), None).await.unwrap();
    assert_eq!(retry, alice);
    let mut seen = HashSet::new();
    let mut offset = 0;
    loop {
        let page = store
            .page("alice".into(), "client".into(), alice.session_id.clone(), offset, 50)
            .await
            .unwrap();
        assert_eq!(page.offset, offset);
        for id in page.track_ids {
            assert!(seen.insert(id), "a shuffle deck repeated a track");
        }

        offset = page.next_offset;

        if !page.has_more {
            break;
        }
    }

    assert_eq!(seen.len(), 36_000);
    assert_eq!(offset, 36_000);
    assert_eq!(
        store
            .page("alice".into(), "client".into(), alice.session_id.clone(), 0, 10)
            .await
            .unwrap(),
        alice
    );
    assert!(matches!(
        store.page("bob".into(), "client".into(), alice.session_id.clone(), 0, 10).await,
        Err(ShuffleSessionError::NotFound)
    ));
    assert!(matches!(
        store.page("alice".into(), "another-client".into(), alice.session_id, 0, 10).await,
        Err(ShuffleSessionError::NotFound)
    ));
}

#[tokio::test]
async fn concurrent_retries_publish_one_session_and_cache_build() {
    let (library, _db) = catalog(100);
    let store = ShuffleSessionStore::new();
    let mut tasks = Vec::new();
    for _ in 0..16 {
        let store = store.clone();
        let library = library.clone();
        tasks.push(tokio::spawn(async move {
            create(&store, &library, "alice", request("all", "retry"), None).await.unwrap()
        }));
    }

    let mut pages = Vec::new();
    for task in tasks {
        pages.push(task.await.unwrap());
    }

    assert!(pages.iter().all(|page| page == &pages[0]));
    assert_eq!(store.inner.state.lock().sessions.len(), 1);
    assert_eq!(store.inner.builds.load(Ordering::Relaxed), 1);
    let mut changed = request("album", "retry");
    changed.album_id = Some("different-scope".into());
    assert!(matches!(
        create(&store, &library, "alice", changed, None).await,
        Err(ShuffleSessionError::Conflict(_))
    ));
}

#[tokio::test]
async fn private_candidates_start_track_and_snapshot_retries_are_account_owned() {
    let (library, _db) = catalog(20);
    let store = ShuffleSessionStore::new();
    let mut liked = request("liked", "personal");
    liked.start_track_id = Some("track-000001".into());
    let first = create(
        &store,
        &library,
        "alice",
        liked.clone(),
        Some(vec![
            "track-000001".into(),
            "track-000002".into(),
            "track-000002".into(),
            "removed-track".into(),
        ]),
    )
    .await
    .unwrap();
    assert_eq!(first.track_ids, ["track-000001", "track-000002"]);
    let retry = create(&store, &library, "alice", liked, Some(vec!["track-000019".into()])).await.unwrap();
    assert_eq!(retry, first);
    let bob = create(&store, &library, "bob", request("liked", "personal"), Some(vec!["track-000019".into()]))
        .await
        .unwrap();

    assert_eq!(bob.track_ids, ["track-000019"]);
    assert_eq!(store.inner.state.lock().candidates.len(), 1, "only the shared catalog ID list is cached");
    let mut outside = request("all", "outside");
    outside.start_track_id = Some("missing-track".into());
    assert_eq!(create(&store, &library, "alice", outside, None).await.unwrap().total, 20);
    let mut playlist = request("playlist", "playlist");
    playlist.playlist_id = Some("my-playlist".into());
    let page = create(&store, &library, "alice", playlist, Some(vec!["track-000003".into()]))
        .await
        .unwrap();
    assert_eq!(page.track_ids, ["track-000003"]);
}

#[tokio::test]
async fn active_reads_refresh_ttl_and_release_is_idempotent_and_owned() {
    let (library, _db) = catalog(10);
    let store = ShuffleSessionStore::new();
    let page = create(&store, &library, "alice", request("all", "ttl"), None).await.unwrap();
    let earlier = Instant::now() - SESSION_TTL + Duration::from_secs(60);
    store.inner.state.lock().sessions.get_mut(&page.session_id).unwrap().last_access = earlier;
    store.page("alice".into(), "client".into(), page.session_id.clone(), 0, 10).await.unwrap();

    assert!(store.inner.state.lock().sessions[&page.session_id].last_access > earlier);
    assert!(matches!(
        store.remove("bob".into(), "client".into(), page.session_id.clone()).await,
        Err(ShuffleSessionError::NotFound)
    ));
    assert!(store.inner.state.lock().sessions.contains_key(&page.session_id));
    store.inner.state.lock().sessions.get_mut(&page.session_id).unwrap().last_access = Instant::now() - SESSION_TTL;
    assert!(matches!(
        store.page("alice".into(), "client".into(), page.session_id.clone(), 0, 10).await,
        Err(ShuffleSessionError::NotFound)
    ));
    assert!(store.inner.state.lock().requests.is_empty());
    assert_eq!(store.inner.state.lock().deck_ids, 0);
    let replacement = create(&store, &library, "alice", request("all", "ttl"), None).await.unwrap();
    assert_ne!(replacement.session_id, page.session_id);
    store
        .remove("alice".into(), "client".into(), replacement.session_id.clone())
        .await
        .unwrap();
    store.remove("alice".into(), "client".into(), replacement.session_id).await.unwrap();
    assert!(store.inner.state.lock().sessions.is_empty());
}

#[tokio::test]
async fn cache_revision_generation_and_memory_bounds_preserve_existing_decks() {
    let (library, _db) = catalog(12);
    let store = ShuffleSessionStore::new();
    let old = create(&store, &library, "alice", request("all", "old"), None).await.unwrap();
    let new = store
        .create(library.clone(), 1, "alice".into(), "client".into(), request("all", "new"), None)
        .await
        .unwrap();

    assert_eq!(old.total, 12);
    assert_eq!(new.total, 12);
    assert_eq!(
        store.inner.builds.load(Ordering::Relaxed),
        1,
        "enrichment revisions reuse all-library IDs"
    );
    assert_eq!(
        store.page("alice".into(), "client".into(), old.session_id, 0, 10).await.unwrap().total,
        12
    );
    let (other, _db) = catalog(3);
    assert_eq!(library.catalog_generation(), library.clone().catalog_generation());
    assert_ne!(library.catalog_generation(), other.catalog_generation());
    assert_eq!(create(&store, &other, "alice", request("all", "other"), None).await.unwrap().total, 3);
    for revision in 2..15 {
        store
            .catalog_candidates(library.clone(), revision, Scope::Album(format!("missing-{revision}")))
            .await
            .unwrap();
    }

    assert!(store.inner.state.lock().candidates.len() <= MAX_CACHE_ENTRIES);
    store.inner.state.lock().deck_ids = MAX_TOTAL_DECK_IDS;
    assert!(matches!(
        create(&store, &library, "alice", request("all", "over-budget"), None).await,
        Err(ShuffleSessionError::Busy)
    ));
    // The admission budget does not remove another account's active deck.
    assert!(!store.inner.state.lock().sessions.is_empty());
}

#[tokio::test]
async fn scans_invalidate_new_decks_across_library_clones_but_preserve_old_history() {
    let path = std::env::temp_dir().join(format!("phonolite-shuffle-generation-{}", uuid::Uuid::new_v4()));
    let music = path.join("music");
    let album = music.join("Artist/Album");
    std::fs::create_dir_all(&album).unwrap();
    std::fs::write(album.join("First.mp3"), b"catalog test fixture").unwrap();
    let library = Library::load_or_scan(vec![library::LibraryRoot::new(String::new(), music)], path.join("library.redb"))
        .unwrap()
        .0;
    let clone = library.clone();
    let before = clone.catalog_generation();
    let store = ShuffleSessionStore::new();
    let old = create(&store, &clone, "alice", request("all", "before-scan"), None).await.unwrap();
    std::fs::remove_file(album.join("First.mp3")).unwrap();
    std::fs::write(album.join("Second.mp3"), b"different catalog test fixture").unwrap();
    library.incremental_scan().unwrap();
    assert_ne!(clone.catalog_generation(), before);
    assert_eq!(clone.catalog_generation(), library.catalog_generation());
    let new = create(&store, &clone, "alice", request("all", "after-scan"), None).await.unwrap();

    assert_eq!(new.total, 1);
    assert_ne!(old.track_ids, new.track_ids);
    assert_eq!(
        store
            .page("alice".into(), "client".into(), old.session_id, 0, 10)
            .await
            .unwrap()
            .track_ids,
        old.track_ids
    );
    drop(store);
    drop(clone);
    drop(library);
    std::fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn page_limits_offsets_and_input_sizes_are_checked() {
    let (library, _db) = catalog(3);
    let store = ShuffleSessionStore::new();
    for limit in [0, 51, usize::MAX] {
        let mut invalid = request("all", "invalid");
        invalid.limit = Some(limit);
        assert!(matches!(
            create(&store, &library, "alice", invalid, None).await,
            Err(ShuffleSessionError::BadRequest(_))
        ));
    }

    let mut invalid = request("custom", "filters");
    invalid.artist_ids = vec!["artist".into(); MAX_FILTERS + 1];
    assert!(invalid.validate().is_err());
    invalid = request("all", "x");
    invalid.request_id = "x".repeat(129);
    assert!(invalid.validate().is_err());
    invalid = request("all", "x");
    invalid.client_id = "x".repeat(129);
    assert!(invalid.validate().is_err());
    let page = create(&store, &library, "alice", request("all", "valid"), None).await.unwrap();
    let end = store.page("alice".into(), "client".into(), page.session_id.clone(), 3, 10).await.unwrap();

    assert!(end.track_ids.is_empty());
    assert!(!end.has_more);
    assert!(matches!(
        store.page("alice".into(), "client".into(), page.session_id, usize::MAX, 10).await,
        Err(ShuffleSessionError::BadRequest(_))
    ));
}

#[test]
fn canonical_rules_share_candidates_without_changing_or_filter_semantics() {
    let mut left = request("custom", "canonical");
    left.artist_ids = vec!["b".into(), "a".into(), "a".into()];
    left.genres = vec![" Jazz ".into(), "jazz".into(), String::new()];
    let mut right = left.clone();
    right.artist_ids = vec!["a".into(), "b".into()];
    right.genres = vec!["jazz".into()];
    assert!(left.scope().unwrap() == right.scope().unwrap());
    assert!(request("custom", "all").scope().unwrap() == Scope::All);
}

fn write_flac(path: &std::path::Path, tags: &[(&str, &str)]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut stream = [0u8; 34];
    stream[..4].copy_from_slice(&[0x10, 0, 0x10, 0]);
    stream[10..18].copy_from_slice(&((44_100_u64 << 44) | (1 << 41) | (15 << 36) | 44_100).to_be_bytes());
    let mut comments = Vec::new();
    comments.extend_from_slice(&4_u32.to_le_bytes());
    comments.extend_from_slice(b"test");
    comments.extend_from_slice(&(tags.len() as u32).to_le_bytes());
    for (key, value) in tags {
        let entry = format!("{key}={value}");
        comments.extend_from_slice(&(entry.len() as u32).to_le_bytes());
        comments.extend_from_slice(entry.as_bytes());
    }

    let mut bytes = b"fLaC".to_vec();
    bytes.extend_from_slice(&[0, 0, 0, 34]);
    bytes.extend_from_slice(&stream);
    bytes.push(0x84);
    bytes.extend_from_slice(&(comments.len() as u32).to_be_bytes()[1..]);
    bytes.extend_from_slice(&comments);
    std::fs::write(path, bytes).unwrap();
}

#[tokio::test]
async fn different_custom_filters_share_one_index_and_match_legacy_guest_genre_and_or_rules() {
    let path = std::env::temp_dir().join(format!("phonolite-custom-rule-index-{}", uuid::Uuid::new_v4()));
    let music = path.join("music");
    for (title, artist, composer, genre) in [
        ("Guest Song", "Main feat. Guest", "", "Rock"),
        ("Composer Song", "Main", "Composer", "Metal"),
        ("Solo Song", "Main", "", ""),
    ] {
        write_flac(
            &music.join(format!("Main/Album/{title}.flac")),
            &[
                ("ALBUM", "Album"),
                ("ALBUMARTIST", "Main"),
                ("ARTIST", artist),
                ("TITLE", title),
                ("COMPOSER", composer),
                ("GENRE", genre),
            ],
        );
    }

    let library = Library::load_or_scan(vec![library::LibraryRoot::new(String::new(), music)], path.join("library.redb"))
        .unwrap()
        .0;
    for (name, genre) in [("Guest", "Jazz"), ("Composer", "Blues")] {
        library
            .update_artist_enrichment(&common::artist_identity_id(name), None, &[genre.into()], None, None, false)
            .unwrap();
    }

    let album = library.list_albums(None, 1, 0).unwrap().0.remove(0);
    library.update_album_enrichment(&album.id, None, &["Classical".into()], false).unwrap();
    let guest = common::artist_identity_id("Guest");
    let composer = common::artist_identity_id("Composer");
    let store = ShuffleSessionStore::new();
    for (artists, genres) in [
        (vec![], vec!["Jazz"]),
        (vec![], vec!["Blues"]),
        (vec![], vec![" Rock "]),
        (vec![], vec!["Classical"]),
        (vec![guest.clone()], vec![]),
        (vec![composer.clone()], vec![]),
        (vec![guest.clone()], vec![" Metal "]),
        (vec![composer.clone()], vec![" JAZZ "]),
        (vec!["unknown-artist".into()], vec!["unknown-genre"]),
    ] {
        let genres = genres.into_iter().map(str::to_owned).collect::<Vec<_>>();
        let expected = crate::shuffle::build_shuffle_queue(&library, ShuffleMode::Custom, None, None, &artists, &genres, &HashSet::new())
            .unwrap()
            .into_iter()
            .map(|track| track.id)
            .collect::<HashSet<_>>();
        let mut rule = request("custom", "rule");
        rule.artist_ids = artists;
        rule.genres = genres;
        let actual = store.catalog_candidates(library.clone(), 1, rule.scope().unwrap()).await.unwrap();
        assert_eq!(actual.iter().cloned().collect::<HashSet<_>>(), expected);
    }

    assert_eq!(store.inner.custom_builds.load(Ordering::Relaxed), 1);
    assert_eq!(store.inner.state.lock().rules.len(), 1);
    assert_eq!(
        store.inner.state.lock().candidates.len(),
        0,
        "filter combinations do not each cache another full candidate list"
    );
    // Different revisions replace enrichment predicates, while completed
    // decks retain only their selected IDs and keep their original order.
    library
        .update_artist_enrichment(&guest, None, &["Soul".into()], None, None, false)
        .unwrap();
    let candidates = store
        .catalog_candidates(library.clone(), 2, Scope::Custom(Vec::new(), vec!["soul".into()]))
        .await
        .unwrap();

    assert_eq!(candidates.len(), 1);
    assert_eq!(store.inner.custom_builds.load(Ordering::Relaxed), 2);
    store
        .catalog_candidates(library.clone(), 3, Scope::Custom(Vec::new(), vec!["soul".into()]))
        .await
        .unwrap();
    assert!(store.inner.state.lock().rules.len() <= MAX_RULE_INDEXES);
    let resumed = store
        .resume_custom_candidates(library.clone(), 3, vec![], vec!["Soul".into()])
        .await
        .unwrap();
    let repeated = store
        .resume_custom_candidates(library.clone(), 3, vec![], vec![" soul ".into()])
        .await
        .unwrap();

    assert_eq!(resumed.len(), 1);
    assert!(Arc::ptr_eq(&resumed, &repeated), "resume pages reuse bounded selected IDs");
    assert!(
        store
            .resume_custom_candidates(library.clone(), 3, vec![], vec![])
            .await
            .unwrap()
            .is_empty(),
        "empty persisted rules never select the full catalog"
    );
    drop(store);
    drop(library);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn custom_rule_posting_budget_rejects_growth_before_insertion() {
    let mut postings = HashMap::new();
    let mut bytes = MAX_RULE_INDEX_BYTES - 4;
    assert!(matches!(
        push_posting(&mut postings, "artist".into(), 0, &mut bytes),
        Err(ShuffleSessionError::Busy)
    ));
    assert!(postings.is_empty());
}

#[tokio::test]
async fn expired_sessions_return_capacity_and_work_admission_is_bounded() {
    let (library, _db) = catalog(3);
    let store = ShuffleSessionStore::new();
    let page = create(&store, &library, "alice", request("all", "expired"), None).await.unwrap();

    {
        let mut state = store.inner.state.lock();
        state.sessions.get_mut(&page.session_id).unwrap().last_access = Instant::now() - SESSION_TTL;
        state.expire(Instant::now());
        assert_eq!(state.deck_ids, 0);
    }

    let _waiting = store.inner.waiting.clone().acquire_many_owned(32).await.unwrap();
    assert!(matches!(store.acquire_work_permit().await, Err(ShuffleSessionError::Busy)));
}

#[tokio::test]
async fn shutdown_releases_a_queued_shuffle_before_existing_work_finishes() {
    let shutdown = crate::shutdown::Shutdown::new();
    let store = ShuffleSessionStore::new().with_shutdown(shutdown.clone());
    let held = store.inner.work.clone().acquire_many_owned(2).await.unwrap();
    let waiter_store = store.clone();
    let waiter = tokio::spawn(async move { waiter_store.acquire_work_permit().await });
    tokio::task::yield_now().await;
    shutdown.cancel();
    let result = tokio::time::timeout(Duration::from_secs(1), waiter).await;
    drop(held);
    assert!(matches!(result.unwrap().unwrap(), Err(ShuffleSessionError::Busy)));
}
