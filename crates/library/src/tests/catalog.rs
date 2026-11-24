use super::*;

#[test]
fn scans_and_persists_all_music_formats_with_the_actual_codec() {
    use common::Codec;

    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../server/tests/fixtures/formats");
    for (name, expected) in [
        ("aac.m4a", Codec::Aac),
        ("aac.mp4", Codec::Aac),
        ("tone.aac", Codec::Aac),
        ("alac.m4a", Codec::Alac),
        ("alac.mp4", Codec::Alac),
        ("opus.opus", Codec::Opus),
        ("opus.ogg", Codec::Opus),
        ("opus.oga", Codec::Opus),
        ("vorbis.ogg", Codec::Vorbis),
        ("vorbis.oga", Codec::Vorbis),
        ("tone.wav", Codec::Pcm),
        ("tone.aif", Codec::Pcm),
        ("tone.aiff", Codec::Pcm),
    ] {
        let workspace = TestWorkspace::new(name);
        let relpath = format!("root/Artist/Album/{}", name.to_ascii_uppercase());
        workspace.write_audio(&relpath);
        fs::copy(fixtures.join(name), workspace.path(&relpath)).unwrap();
        // Mixed-case extensions are discovered, and Ogg's actual content selects
        // Opus versus Vorbis regardless of whether the extension is OGG or OGA.
        let library = workspace.load_library(&[("", "root")]);
        let mut albums = library.list_albums(None, 10, 0).unwrap().0;
        assert_eq!(albums.len(), 1, "{name}");
        let album = albums.remove(0);
        let tracks = library.get_album_tracks(&album.id).unwrap();
        assert_eq!(tracks.len(), 1, "{name}");
        assert_eq!(tracks[0].codec, expected, "{name}");
        assert_eq!(tracks[0].sample_rate, Some(48_000), "{name}");
        assert_eq!(tracks[0].channels, Some(2), "{name}");
        assert!(tracks[0].duration_ms > 0, "{name}");
        drop(library);
        let reopened = workspace.load_library(&[("", "root")]);
        assert_eq!(reopened.get_album_tracks(&album.id).unwrap()[0].codec, expected, "{name}");
    }
}

#[test]
fn original_codec_discriminants_and_api_names_remain_stable() {
    use common::Codec;

    assert_eq!(bincode::deserialize::<Codec>(&0u32.to_le_bytes()).unwrap(), Codec::Mp3);
    assert_eq!(bincode::deserialize::<Codec>(&1u32.to_le_bytes()).unwrap(), Codec::Flac);
    for (codec, name) in [
        (Codec::Mp3, "mp3"),
        (Codec::Flac, "flac"),
        (Codec::Aac, "aac"),
        (Codec::Alac, "alac"),
        (Codec::Opus, "opus"),
        (Codec::Vorbis, "vorbis"),
        (Codec::Pcm, "pcm"),
    ] {
        assert_eq!(serde_json::to_string(&codec).unwrap(), format!("\"{name}\""));
    }
}

#[test]
fn audio_format_upgrade_reparses_unchanged_files_once() {
    use common::Codec;
    use redb::{TableDefinition, TableError};

    use crate::storage::{encode_value, META_TABLE, TRACKS_TABLE};

    let workspace = TestWorkspace::new("audio-format-upgrade");
    let path = workspace.path("root/Artist/Album/Song.m4a");
    workspace.write_audio("root/Artist/Album/Song.m4a");
    let bytes = fs::read(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../server/tests/fixtures/formats/alac.m4a")).unwrap();
    fs::write(&path, &bytes).unwrap();
    let library = workspace.load_library(&[("", "root")]);
    let mut track = library.list_tracks(None, 10, 0).unwrap().0.remove(0);
    track.codec = Codec::Mp3;
    let mut stale_tags = metadata::read_tags(&path).unwrap();
    stale_tags.codec = Some(Codec::Mp3);
    let properties = fs::metadata(&path).unwrap();
    let stale_cache = bincode::serialize(&(properties.len(), properties.modified().ok(), stale_tags)).unwrap();
    let db = library.db();
    let write = db.begin_write().unwrap();

    {
        write
            .open_table(TRACKS_TABLE)
            .unwrap()
            .insert(track.id.as_str(), encode_value(&track).unwrap().as_slice())
            .unwrap();
        write.open_table(META_TABLE).unwrap().remove("audio_format_policy").unwrap();
        write
            .open_table(TableDefinition::<&str, &[u8]>::new("file_tags_v5"))
            .unwrap()
            .insert(path.to_string_lossy().as_ref(), stale_cache.as_slice())
            .unwrap();
        write
            .open_table(TableDefinition::<&str, &[u8]>::new("file_tags_v4"))
            .unwrap()
            .insert("legacy-cache", b"old schema".as_slice())
            .unwrap();
    }

    write.commit().unwrap();

    let (recovered, scanned) = Library::load_or_scan_with_db(library.roots().to_vec(), db.clone()).unwrap();
    assert!(scanned, "the unchanged manifest must not hide new codec support");
    assert_eq!(recovered.get_track(&track.id).unwrap().unwrap().codec, Codec::Alac);
    let read = db.begin_read().unwrap();
    assert!(matches!(
        read.open_table(TableDefinition::<&str, &[u8]>::new("file_tags_v4")),
        Err(TableError::TableDoesNotExist(_))
    ));
    drop(read);
    let (_, scanned_again) = Library::load_or_scan_with_db(library.roots().to_vec(), db).unwrap();
    assert!(!scanned_again, "format recovery only runs once");
}

#[test]
fn album_metadata_counts_only_complete_stored_records_and_survives_reload_and_rescans() {
    let workspace = TestWorkspace::new("metadata-counts");
    workspace.write_audio("root/Artist/First/One.mp3");
    workspace.write_audio("root/Artist/Second/Two.mp3");
    let library = workspace.load_library(&[("", "root")]);
    let albums = library.list_albums(None, 10, 0).unwrap().0;
    let first = &albums[0].id;
    let second = &albums[1].id;
    assert_eq!(
        library.album_metadata_stats().unwrap(),
        crate::AlbumMetadataStats { completed: 0, total: 2 }
    );
    library
        .update_album_enrichment(first, Some("First album description.".into()), &[], false)
        .unwrap();
    assert_eq!(
        library.album_metadata_stats().unwrap().completed,
        0,
        "a partial provider response is incomplete"
    );
    library.update_album_enrichment(first, None, &["Jazz".into()], false).unwrap();
    assert_eq!(library.album_metadata_stats().unwrap().completed, 1);
    assert!(!library
        .update_album_enrichment(first, Some("First album description.".into()), &["Jazz".into()], false)
        .unwrap());
    assert_eq!(
        library.album_metadata_stats().unwrap().completed,
        1,
        "duplicate results must not count twice"
    );
    library.update_album_enrichment(second, None, &["Rock".into()], false).unwrap();
    assert_eq!(library.album_metadata_stats().unwrap().completed, 1);
    library
        .update_album_enrichment(second, Some("Second album description.".into()), &[], false)
        .unwrap();
    assert_eq!(library.album_metadata_stats().unwrap().completed, 2);
    library.update_album_enrichment(second, None, &[" ".into()], true).unwrap();
    assert_eq!(
        library.album_metadata_stats().unwrap().completed,
        1,
        "completion follows the stored record when fields become missing"
    );

    fs::remove_file(workspace.path("root/Artist/Second/Two.mp3")).unwrap();
    library.incremental_scan().unwrap();
    assert_eq!(
        library.album_metadata_stats().unwrap(),
        crate::AlbumMetadataStats { completed: 1, total: 1 }
    );
    drop(library);
    let reloaded = workspace.load_library(&[("", "root")]);
    assert_eq!(
        reloaded.album_metadata_stats().unwrap(),
        crate::AlbumMetadataStats { completed: 1, total: 1 }
    );
    reloaded.rescan().unwrap();
    assert_eq!(
        reloaded.album_metadata_stats().unwrap(),
        crate::AlbumMetadataStats { completed: 0, total: 1 },
        "a full reindex clears old enrichment and its completion count"
    );
}

#[test]
fn legacy_metadata_count_upgrade_serializes_with_concurrent_enrichments() {
    let workspace = TestWorkspace::new("metadata-upgrade");
    workspace.write_audio("root/Artist/First/One.mp3");
    workspace.write_audio("root/Artist/Second/Two.mp3");
    let library = workspace.load_library(&[("", "root")]);
    let albums = library.list_albums(None, 10, 0).unwrap().0;

    {
        let db = library.db();
        let write = db.begin_write().unwrap();
        write
            .open_table(crate::storage::META_TABLE)
            .unwrap()
            .remove(crate::storage::META_ALBUM_METADATA_KEY)
            .unwrap();

        write.commit().unwrap();
    }

    std::thread::scope(|scope| {
        for album in &albums {
            scope.spawn(|| {
                library
                    .update_album_enrichment(&album.id, Some("Stored album description.".into()), &["Jazz".into()], false)
                    .unwrap();
            });
        }

        let snapshot = library.album_metadata_stats().unwrap();
        assert_eq!(snapshot.total, 2);
        assert!(snapshot.completed <= 2);
    });
    assert_eq!(
        library.album_metadata_stats().unwrap(),
        crate::AlbumMetadataStats { completed: 2, total: 2 }
    );
}

#[test]
fn scan_progress_tracks_files_and_groups_multidisc_albums_before_commit() {
    let workspace = TestWorkspace::new("scan-progress");
    workspace.write_audio("root/Artist/First/CD1/One.mp3");
    workspace.write_audio("root/Artist/First/CD2/Two.mp3");
    workspace.write_audio("root/Artist/Second/Three.mp3");
    let events = std::sync::Mutex::new(Vec::new());
    let observer = |progress| events.lock().unwrap().push(progress);
    let db = Library::open_db(&workspace.path("library.redb")).unwrap();
    let (library, scanned) =
        Library::load_or_scan_with_db_and_progress(vec![LibraryRoot::new("".into(), workspace.path("root"))], db, &observer).unwrap();
    assert!(scanned);
    assert_eq!(library.stats().unwrap().albums, 2);
    let progress = events.lock().unwrap();
    assert_eq!(progress.first(), Some(&ScanProgress::Discovering));
    assert_eq!(progress.last(), Some(&ScanProgress::Committing));
    let tracks: Vec<_> = progress
        .iter()
        .filter_map(|event| match event {
            ScanProgress::ReadingTracks { completed, total } => {
                assert_eq!(*total, 3);

                Some(*completed)
            }
            _ => None,
        })
        .collect();
    assert_eq!(tracks, vec![0, 1, 2, 3]);
    let albums: Vec<_> = progress
        .iter()
        .filter_map(|event| match event {
            ScanProgress::IndexingAlbums { completed, total } => {
                assert_eq!(*total, 2);

                Some(*completed)
            }
            _ => None,
        })
        .collect();
    assert_eq!(albums.first(), Some(&0));
    assert_eq!(albums.last(), Some(&2));
    assert!(albums.windows(2).all(|pair| pair[0] <= pair[1]));
    drop(progress);

    events.lock().unwrap().clear();
    library.scan_with_progress(false, None, &observer).unwrap();
    assert_eq!(
        *events.lock().unwrap(),
        vec![ScanProgress::Discovering],
        "an unchanged index does not report catalog work that was skipped"
    );
    workspace.write_audio("root/Artist/Third/Four.mp3");
    let stats = library
        .scan_with_progress(false, Some(&[workspace.path("root/Artist/Third")]), &observer)
        .unwrap();
    assert_eq!(stats.albums, 3);
    assert!(events.lock().unwrap().contains(&ScanProgress::IndexingAlbums { completed: 3, total: 3 }));
}

#[test]
fn empty_scan_progress_finishes_with_zero_totals() {
    let workspace = TestWorkspace::new("empty-scan-progress");
    fs::create_dir_all(workspace.path("root")).unwrap();
    let library = workspace.load_library(&[("", "root")]);
    let events = std::sync::Mutex::new(Vec::new());
    let stats = library
        .scan_with_progress(true, None, &|progress| events.lock().unwrap().push(progress))
        .unwrap();
    assert_eq!(stats.albums, 0);
    let events = events.lock().unwrap();
    assert!(events.contains(&ScanProgress::ReadingTracks { completed: 0, total: 0 }));
    assert!(events.contains(&ScanProgress::IndexingAlbums { completed: 0, total: 0 }));
    assert_eq!(events.last(), Some(&ScanProgress::Committing));
}

#[test]
fn merge_genres_splits_bullet_mojibake_and_dedupes() {
    let mut genres = vec!["Rock \u{00C2}\u{20AC}\u{00A2} Alternative Rock".to_string(), "rock".to_string()];
    let incoming = vec!["Industrial Rock \u{2022} Alternative Rock".to_string()];

    merge_genres(&mut genres, &incoming);

    assert_eq!(genres, vec!["Rock", "Alternative Rock", "Industrial Rock"]);
}

#[test]
fn genre_cleanup_preserves_subgenres_and_compound_labels() {
    let mut genres = Vec::new();
    merge_genres(
        &mut genres,
        &[
            "Contemporary classical".into(),
            "Instrumental rock".into(),
            "Electronic rock".into(),
            "Dark ambient".into(),
            "funk / soul".into(),
            "Musique classique".into(),
        ],
    );
    assert_eq!(
        genres,
        [
            "Contemporary classical",
            "Instrumental rock",
            "Electronic rock",
            "Dark ambient",
            "funk / soul",
            "Classical"
        ]
    );
}

#[test]
fn copied_album_across_roots_collapses_to_one_catalog_entry() {
    let workspace = TestWorkspace::new("copied-album");
    workspace.write_audio("root-a/Artist/Album/Song.mp3");
    workspace.write_audio("root-b/Artist/Album/Song.mp3");

    let library = workspace.load_library(&[("", "root-a"), ("root-b", "root-b")]);
    let stats = library.stats().unwrap();

    assert_eq!(stats.artists, 1);
    assert_eq!(stats.albums, 1);
    assert_eq!(stats.tracks, 1);
}

#[test]
fn normalized_artist_names_share_one_artist_with_distinct_albums() {
    let workspace = TestWorkspace::new("artist-merge");
    workspace.write_audio("root-a/Jay-Z/First/Song.mp3");
    workspace.write_audio("root-b/jay z/Second/Song.mp3");

    let library = workspace.load_library(&[("", "root-a"), ("root-b", "root-b")]);
    let (artists, total) = library.list_artists(None, 20, 0).unwrap();

    assert_eq!(total, 1);
    assert_eq!(artists.len(), 1);
    let albums = library.list_artist_albums(&artists[0].id).unwrap();
    let mut titles = albums.into_iter().map(|album| album.title).collect::<Vec<_>>();
    titles.sort();
    assert_eq!(titles, vec!["First", "Second"]);
}

#[test]
fn canonical_album_artist_merge_reuses_local_artist_identity() {
    let workspace = TestWorkspace::new("canonical-album-artist");
    workspace.write_audio("root/System Of A Down/System Of A Down (Deluxe)/Song.mp3");
    workspace.write_audio("root/System Of A Down/Toxicity/Song.mp3");

    let library = workspace.load_library(&[("", "root")]);
    let (albums, total_albums) = library.list_albums(None, 20, 0).unwrap();
    let toxicity = albums.iter().find(|album| album.title == "Toxicity").expect("toxicity album");

    assert_eq!(total_albums, 2);
    assert!(library
        .merge_album_artists(
            &toxicity.id,
            &[Artist {
                id: artist_identity_id("System of a Down"),
                name: "System of a Down".to_string(),
                genres: Vec::new(),
                summary: None,
                logo_ref: None,
                banner_ref: None,
            }],
        )
        .unwrap());

    let (artists, total_artists) = library.list_artists(None, 20, 0).unwrap();
    assert_eq!(total_artists, 1);
    assert_eq!(artists[0].name, "System of a Down");
    assert_eq!(library.list_artist_albums(&artists[0].id).unwrap().len(), 2);
}

#[test]
fn external_album_credits_require_and_preserve_local_primary() {
    let workspace = TestWorkspace::new("credit-primary");
    workspace.write_audio("root/Janine Jansen/The Four Seasons/Song.mp3");
    let library = workspace.load_library(&[("", "root")]);
    let album = library.list_albums(None, 1, 0).unwrap().0.remove(0);
    let mut primary = library.get_artist(&album.artist_id).unwrap().unwrap();
    let unrelated = Artist {
        id: artist_identity_id("Jacques Loussier Trio"),
        name: "Jacques Loussier Trio".into(),
        genres: Vec::new(),
        summary: None,
        logo_ref: None,
        banner_ref: None,
    };

    assert!(!library.merge_album_artists(&album.id, &[unrelated.clone()]).unwrap());
    assert!(library.get_artist(&unrelated.id).unwrap().is_none());
    assert_eq!(library.stats().unwrap().artists, 1);
    assert_eq!(library.get_album(&album.id).unwrap().unwrap().artist_id, album.artist_id);

    // Provider IDs and order cannot change the identity from local files.
    primary.id = "provider-specific-id".into();
    primary.name = "JANINE JANSEN".into();
    assert!(library.merge_album_artists(&album.id, &[unrelated.clone(), primary]).unwrap());
    let enriched = library.get_album(&album.id).unwrap().unwrap();
    assert_eq!(enriched.artist_id, album.artist_id);
    assert_eq!(enriched.all_artist_ids(), &[album.artist_id.clone(), unrelated.id.clone()]);
    assert_eq!(library.get_album_tracks(&album.id).unwrap()[0].artist_id, album.artist_id);
    assert_eq!(library.list_tracks(Some("janine"), 10, 0).unwrap().1, 1);
    assert_eq!(library.list_tracks(Some("loussier"), 10, 0).unwrap().1, 0);
    assert!(library.get_artist("provider-specific-id").unwrap().is_none());
    let local = library.get_local_album(&album.id).unwrap().unwrap();
    assert_eq!(local.artist_names, ["Janine Jansen"]);
    assert_eq!(local.all_artist_ids(), &[album.artist_id]);
}

#[test]
fn duplicate_album_can_contribute_extra_tracks() {
    let workspace = TestWorkspace::new("extra-track");
    workspace.write_audio("root-a/Artist/Album/Song.mp3");
    workspace.write_audio("root-b/Artist/Album/Song.mp3");
    workspace.write_audio("root-b/Artist/Album/Bonus.mp3");

    let library = workspace.load_library(&[("", "root-a"), ("root-b", "root-b")]);
    let (albums, total) = library.list_albums(None, 20, 0).unwrap();
    let tracks = library.get_album_tracks(&albums[0].id).unwrap();
    let mut titles = tracks.into_iter().map(|track| track.title).collect::<Vec<_>>();
    titles.sort();

    assert_eq!(total, 1);
    assert_eq!(titles, vec!["Bonus", "Song"]);
}

#[test]
fn incremental_scan_merges_duplicate_album_from_later_root() {
    let workspace = TestWorkspace::new("incremental-extra-track");
    workspace.write_audio("root-a/Artist/Album/Song.mp3");
    let library = workspace.load_library(&[("", "root-a"), ("root-b", "root-b")]);

    workspace.write_audio("root-b/Artist/Album/Song.mp3");
    workspace.write_audio("root-b/Artist/Album/Bonus.mp3");
    let stats = library.incremental_scan().unwrap();
    let (albums, total) = library.list_albums(None, 20, 0).unwrap();
    let tracks = library.get_album_tracks(&albums[0].id).unwrap();

    assert_eq!(stats.artists, 1);
    assert_eq!(stats.albums, 1);
    assert_eq!(stats.tracks, 2);
    assert_eq!(total, 1);
    assert_eq!(tracks.len(), 2);
}

#[test]
fn first_configured_root_wins_duplicate_track_source() {
    let workspace = TestWorkspace::new("root-order");
    workspace.write_audio("root-a/Artist/Album/Song.mp3");
    workspace.write_audio("root-b/Artist/Album/Song.mp3");

    let library = workspace.load_library(&[("preferred", "root-b"), ("", "root-a")]);
    let (tracks, total) = library.list_tracks(None, 20, 0).unwrap();

    assert_eq!(total, 1);
    assert_eq!(tracks[0].file_relpath, "preferred::Artist/Album/Song.mp3");
}

#[test]
fn incremental_scan_reconciles_edits_additions_and_deletions_in_existing_album() {
    let workspace = TestWorkspace::new("incremental-edits");
    workspace.write_audio("root/Artist/Album/First.mp3");
    workspace.write_audio("root/Artist/Album/Deleted.mp3");
    let library = workspace.load_library(&[("", "root")]);
    fs::write(workspace.path("root/Artist/Album/First.mp3"), b"changed source bytes").unwrap();
    fs::remove_file(workspace.path("root/Artist/Album/Deleted.mp3")).unwrap();
    workspace.write_audio("root/Artist/Album/Added.mp3");
    let stats = library
        .incremental_scan_paths(&[
            workspace.path("root/Artist/Album/First.mp3"),
            workspace.path("root/Artist/Album/Deleted.mp3"),
            workspace.path("root/Artist/Album/Added.mp3"),
        ])
        .unwrap();
    let (tracks, _) = library.list_tracks(None, 20, 0).unwrap();
    assert_eq!(stats.tracks, 2);
    assert!(tracks.iter().all(|track| track.title != "Deleted"));
    assert_eq!(tracks.iter().find(|track| track.title == "First").unwrap().file_size, 20);
    assert!(tracks.iter().any(|track| track.title == "Added"));
}

#[test]
fn unchanged_incremental_scan_does_not_rebuild_catalog() {
    let workspace = TestWorkspace::new("unchanged-scan");
    workspace.write_audio("root/Artist/Album/Song.mp3");
    let library = workspace.load_library(&[("", "root")]);
    let (albums, _) = library.list_albums(None, 20, 0).unwrap();
    library
        .update_album_enrichment(&albums[0].id, Some("Retained enrichment".into()), &[], false)
        .unwrap();
    library.incremental_scan().unwrap();
    assert_eq!(
        library.get_album(&albums[0].id).unwrap().unwrap().summary.as_deref(),
        Some("Retained enrichment")
    );
}

#[test]
fn detailed_scans_report_only_affected_albums_and_preserve_noop_generation() {
    let workspace = TestWorkspace::new("scan-changes");
    workspace.write_audio("root/Artist/Changed/First.mp3");
    workspace.write_audio("root/Artist/Untouched/First.mp3");
    let library = workspace.load_library(&[("", "root")]);
    let generation = library.catalog_generation();
    let publications = std::sync::atomic::AtomicUsize::new(0);
    let before_commit = || {
        publications.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    };
    let noop = library.scan_with_changes_and_prepare(false, None, &|_| {}, &before_commit).unwrap();
    assert_eq!(publications.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(noop.changes, crate::ScanChanges::default());
    assert_eq!(library.catalog_generation(), generation);
    let albums = library.list_albums(None, 10, 0).unwrap().0;
    let changed = albums.iter().find(|album| album.title == "Changed").unwrap();
    let untouched = albums.iter().find(|album| album.title == "Untouched").unwrap();
    workspace.write_audio("root/Artist/Changed/Second.mp3");
    let outcome = library
        .scan_with_changes_and_prepare(false, Some(&[workspace.path("root/Artist/Changed/Second.mp3")]), &|_| {}, &before_commit)
        .unwrap();

    assert!(outcome.changes.changed);
    assert_eq!(publications.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(outcome.changes.albums.contains(&changed.id));
    assert!(!outcome.changes.albums.contains(&untouched.id));
    assert_ne!(library.catalog_generation(), generation);
}

#[test]
fn detailed_scans_remove_deleted_identities_from_metadata_targets() {
    let workspace = TestWorkspace::new("scan-removals");
    workspace.write_audio("root/Artist/Album/First.mp3");
    let library = workspace.load_library(&[("", "root")]);
    let album = library.list_albums(None, 10, 0).unwrap().0.remove(0);
    let retry_key = serde_json::to_string(&("album", &album.id, "test-source")).unwrap();
    library
        .claim_metadata_request(&retry_key, "source", Duration::from_secs(3600), false)
        .unwrap()
        .unwrap()
        .finish("no_usable_metadata")
        .unwrap();
    let file = workspace.path("root/Artist/Album/First.mp3");
    fs::remove_file(&file).unwrap();
    let outcome = library.scan_with_changes(false, Some(&[file]), &|_| {}).unwrap();

    assert!(library.metadata_request_outcome(&retry_key, "source").unwrap().is_none());
    assert!(outcome.changes.removed_albums.contains(&album.id));
    assert!(!outcome.changes.albums.contains(&album.id));
    assert!(outcome.changes.removed_artists.contains(&album.artist_id));
    assert!(!outcome.changes.artists.contains(&album.artist_id));
}

#[test]
fn metadata_credit_application_guard_follows_the_source_scan_lock() {
    let workspace = TestWorkspace::new("credit-guard-order");
    workspace.write_audio("root/Artist/Album/First.mp3");
    let library = workspace.load_library(&[("", "root")]);
    let source_lock = crate::indexing::scan_lock(&library.cancellation).unwrap();
    let applied = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let checked = applied.clone();
    let repair_library = library.clone();
    let (started, ready) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        started.send(()).unwrap();
        repair_library
            .resolve_album_display_credit_with_guard("missing", &[], || {
                checked.store(true, std::sync::atomic::Ordering::SeqCst);

                Ok(())
            })
            .unwrap()
    });
    ready.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(!applied.load(std::sync::atomic::Ordering::SeqCst));
    drop(source_lock);
    assert!(!thread.join().unwrap());
    assert!(applied.load(std::sync::atomic::Ordering::SeqCst));
    let rejected = library.resolve_album_display_credit_with_guard("missing", &[], || Err::<(), _>(crate::LibraryError::Cancelled));
    assert!(matches!(rejected, Err(crate::LibraryError::Cancelled)));
}
