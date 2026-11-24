use super::*;

#[test]
fn numbered_tracks_with_different_titles_durations_or_artists_are_not_duplicates() {
    let workspace = TestWorkspace::new("numbered-track-identity");
    for (root, file) in [
        ("root-a", "Original"),
        ("root-b", "Other Title"),
        ("root-c", "Longer"),
        ("root-d", "Other Performer"),
    ] {
        workspace.write_audio(&format!("{root}/Artist/Album/{file}.mp3"));
    }

    let library = workspace.load_library(&[("", "root-a"), ("b", "root-b"), ("c", "root-c"), ("d", "root-d")]);
    for (root, file, title, duration, artist) in [
        ("root-a", "Original", "Song", 120_000, "Artist"),
        ("root-b", "Other Title", "Different Song", 120_000, "Artist"),
        ("root-c", "Longer", "Song", 180_000, "Artist"),
        ("root-d", "Other Performer", "Song", 120_000, "Guest Artist"),
    ] {
        seed_cached_tags(
            &library,
            &workspace.path(&format!("{root}/Artist/Album/{file}.mp3")),
            metadata::TagInfo {
                album: Some("Album".into()),
                album_artist: Some("Artist".into()),
                title: Some(title.into()),
                artist: Some(artist.into()),
                track_no: Some(1),
                duration_ms: Some(duration),
                ..Default::default()
            },
            b"cached numbered track identity fixture",
        );
    }

    library.incremental_scan().unwrap();
    assert_eq!(library.stats().unwrap().tracks, 4);
    let album = library.list_albums(None, 1, 0).unwrap().0.remove(0);
    assert_eq!(library.get_album_tracks(&album.id).unwrap().len(), 4);
}

#[test]
fn duplicate_album_year_updates_every_track_artist_browse_index() {
    let workspace = TestWorkspace::new("compilation-year-index");
    for root in ["root-a", "root-b"] {
        workspace.write_audio(&format!("{root}/Various Artists/Compilation/Song.mp3"));
    }

    let library = workspace.load_library(&[("", "root-a"), ("b", "root-b")]);
    for (root, year) in [("root-a", None), ("root-b", Some(2005))] {
        seed_cached_tags(
            &library,
            &workspace.path(&format!("{root}/Various Artists/Compilation/Song.mp3")),
            metadata::TagInfo {
                title: Some("Song".into()),
                album: Some("Compilation".into()),
                artist: Some("Performer".into()),
                album_artist: Some("Various Artists".into()),
                year,
                track_no: Some(1),
                ..Default::default()
            },
            b"cached compilation year fixture",
        );
    }

    library.incremental_scan().unwrap();
    let albums = library.list_artist_albums(&artist_identity_id("Performer")).unwrap();
    assert_eq!(albums.len(), 1);
    assert_eq!(albums[0].year, Some(2005));
    assert_eq!(
        library.artist_album_counts(&[artist_identity_id("Performer")]).unwrap()[&artist_identity_id("Performer")],
        1
    );
}

#[test]
fn non_latin_artist_album_and_song_names_remain_distinct() {
    let workspace = TestWorkspace::new("unicode-catalog");
    for relpath in [
        "root/東京/東京/春.mp3",
        "root/東京/東京/夏.mp3",
        "root/東京/大阪/春.mp3",
        "root/大阪/東京/春.mp3",
    ] {
        workspace.write_audio(relpath);
    }

    let library = workspace.load_library(&[("", "root")]);
    assert_eq!(library.stats().unwrap().artists, 2);
    assert_eq!(library.stats().unwrap().albums, 3);
    assert_eq!(library.stats().unwrap().tracks, 4);
    assert_eq!(library.list_tracks(Some("夏"), 10, 0).unwrap().1, 1);
}

#[test]
fn artist_folder_sidecar_does_not_describe_a_different_tagged_artist() {
    let workspace = TestWorkspace::new("sidecar-artist-identity");
    workspace.write_audio("root/Folder Artist/Album/Song.mp3");
    fs::write(
        workspace.path("root/Folder Artist/artist.json"),
        br#"{"summary":"Folder artist biography","genres":["Jazz"]}"#,
    )
    .unwrap();
    let library = workspace.load_library(&[("", "root")]);
    seed_cached_tags(
        &library,
        &workspace.path("root/Folder Artist/Album/Song.mp3"),
        metadata::TagInfo {
            album_artist: Some("Tagged Artist".into()),
            artist: Some("Tagged Artist".into()),
            genres: vec!["Classical".into()],
            ..Default::default()
        },
        b"cached different tagged artist fixture",
    );
    library.incremental_scan().unwrap();
    let artist = library.get_artist(&artist_identity_id("Tagged Artist")).unwrap().unwrap();
    assert_eq!(artist.summary, None);
    assert_eq!(artist.genres, ["Classical"]);
}

#[test]
fn metadata_policy_upgrade_rereads_files_instead_of_reusing_old_tag_cache() {
    let workspace = TestWorkspace::new("tag-cache-upgrade");
    workspace.write_audio("root/Correct Artist/Album/Song.mp3");
    let library = workspace.load_library(&[("", "root")]);
    let path = workspace.path("root/Correct Artist/Album/Song.mp3");
    let fingerprint = fs::metadata(&path).unwrap();
    let old_tags = metadata::TagInfo {
        artist: Some("Wrong Cached Artist".into()),
        album: Some("Wrong Cached Album".into()),
        ..Default::default()
    };
    let bytes = bincode::serialize(&(fingerprint.len(), fingerprint.modified().ok(), old_tags)).unwrap();
    let db = library.db();
    let write = db.begin_write().unwrap();

    {
        write
            .open_table(redb::TableDefinition::<&str, &[u8]>::new("file_tags_v1"))
            .unwrap()
            .insert(path.to_string_lossy().as_ref(), bytes.as_slice())
            .unwrap();
        write
            .open_table(crate::storage::META_TABLE)
            .unwrap()
            .insert("external_metadata_identity_policy", &[1u8][..])
            .unwrap();
    }

    write.commit().unwrap();

    let (reloaded, scanned) = Library::load_or_scan_with_db(vec![LibraryRoot::new("".into(), workspace.path("root"))], db.clone()).unwrap();
    assert!(scanned);
    let album = reloaded.list_albums(None, 1, 0).unwrap().0.remove(0);
    assert_eq!(album.artist_names, ["Correct Artist"]);
    assert_eq!(album.title, "Album");
    assert!(matches!(
        db.begin_read()
            .unwrap()
            .open_table(redb::TableDefinition::<&str, &[u8]>::new("file_tags_v1")),
        Err(redb::TableError::TableDoesNotExist(_))
    ));
}

#[test]
fn cursor_pages_visit_each_track_once() {
    let workspace = TestWorkspace::new("cursor-pages");
    for name in ["One", "Two", "Three"] {
        workspace.write_audio(&format!("root/Artist/Album/{name}.mp3"));
    }

    let library = workspace.load_library(&[("", "root")]);
    let mut cursor = None;
    let mut ids = HashSet::new();
    for _ in 0..3 {
        let (page, total) = library.page_tracks(&mut cursor, 1).unwrap();
        assert_eq!(total, 3);
        assert_eq!(page.len(), 1);
        assert!(ids.insert(page[0].id.clone()));
    }

    assert!(library.page_tracks(&mut cursor, 1).unwrap().0.is_empty());
}

#[test]
fn targeted_directory_rename_reconciles_multidisc_album() {
    let workspace = TestWorkspace::new("targeted-rename");
    workspace.write_audio("root/Artist/Old/CD1/First.mp3");
    workspace.write_audio("root/Artist/Old/CD2/Second.mp3");
    let library = workspace.load_library(&[("", "root")]);
    let old = workspace.path("root/Artist/Old");
    let new = workspace.path("root/Artist/New");
    fs::rename(&old, &new).unwrap();
    let stats = library.incremental_scan_paths(&[old, new]).unwrap();
    assert_eq!(stats.albums, 1);
    assert_eq!(stats.tracks, 2);
    let (tracks, _) = library.list_tracks(None, 20, 0).unwrap();
    assert!(tracks.iter().all(|track| track.file_relpath.contains("/New/")));
    assert!(tracks.iter().any(|track| track.disc_no == Some(1)));
    assert!(tracks.iter().any(|track| track.disc_no == Some(2)));
}

#[test]
fn conflicting_non_empty_album_years_do_not_merge() {
    let workspace = TestWorkspace::new("year-conflict");
    workspace.write_audio("root-a/Artist/Album (1999)/Song.mp3");
    workspace.write_audio("root-b/Artist/Album (2000)/Song.mp3");

    let library = workspace.load_library(&[("", "root-a"), ("root-b", "root-b")]);
    let (albums, total) = library.list_albums(None, 20, 0).unwrap();
    let mut years = albums.into_iter().map(|album| album.year).collect::<Vec<_>>();
    years.sort();

    assert_eq!(total, 2);
    assert_eq!(years, vec![Some(1999), Some(2000)]);
}

#[test]
fn artist_and_album_cursors_preserve_order_and_zero_limit_position() {
    let workspace = TestWorkspace::new("catalog-cursors");
    for name in ["Charlie", "Alpha", "Bravo"] {
        workspace.write_audio(&format!("root/{name}/{name}/Song.mp3"));
    }

    let library = workspace.load_library(&[("", "root")]);
    let mut artist_cursor = None;
    let mut album_cursor = None;
    assert!(library.page_artists(&mut artist_cursor, 0).unwrap().0.is_empty());
    assert!(library.page_albums(&mut album_cursor, 0).unwrap().0.is_empty());
    assert!(artist_cursor.is_none());
    assert!(album_cursor.is_none());

    for expected in ["Alpha", "Bravo", "Charlie"] {
        let (artists, total) = library.page_artists(&mut artist_cursor, 1).unwrap();
        assert_eq!(total, 3);
        assert_eq!(artists.len(), 1);
        assert_eq!(artists[0].name, expected);
        let (albums, total) = library.page_albums(&mut album_cursor, 1).unwrap();
        assert_eq!(total, 3);
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].title, expected);
    }

    let last_artist = artist_cursor.clone();
    let last_album = album_cursor.clone();
    assert!(library.page_artists(&mut artist_cursor, 1).unwrap().0.is_empty());
    assert!(library.page_albums(&mut album_cursor, 1).unwrap().0.is_empty());
    assert_eq!(artist_cursor, last_artist);
    assert_eq!(album_cursor, last_album);
}

#[test]
fn filtered_queries_count_matches_independently_of_page_size_and_offset() {
    let workspace = TestWorkspace::new("filtered-pages");
    workspace.write_audio("root/Artist/Alpha/One.mp3");
    workspace.write_audio("root/Artist/Alpha/Two.mp3");
    workspace.write_audio("root/Band/Beta/Three.mp3");
    let library = workspace.load_library(&[("", "root")]);

    let (artists, total) = library.list_artists(Some(" ARTIST "), 0, 0).unwrap();
    assert!(artists.is_empty());
    assert_eq!(total, 1);
    let (albums, total) = library.list_albums(Some(" AlPhA "), 1, 1).unwrap();
    assert!(albums.is_empty());
    assert_eq!(total, 1);
    let (tracks, total) = library.list_tracks(Some(" ALPHA "), 1, 1).unwrap();
    assert_eq!(tracks.len(), 1);
    assert_eq!(tracks[0].title, "Two");
    assert_eq!(total, 2);
    let (tracks, total) = library.list_tracks(Some("   "), 1, 99).unwrap();
    assert!(tracks.is_empty());
    assert_eq!(total, 3);
    assert_eq!(library.list_artists(None, 20, 0).unwrap().1, 2);
    assert_eq!(library.list_albums(None, 20, 0).unwrap().1, 2);
}

#[test]
fn album_enrichment_distinguishes_merge_replace_and_empty_updates() {
    let workspace = TestWorkspace::new("album-enrichment");
    workspace.write_audio("root/Artist/Album/Song.mp3");
    let library = workspace.load_library(&[("", "root")]);
    let album_id = library.list_albums(None, 1, 0).unwrap().0[0].id.clone();
    assert!(library
        .update_album_enrichment(&album_id, Some("  Original  ".into()), &["Rock".into()], false)
        .unwrap());
    assert!(library
        .update_album_enrichment(&album_id, Some("Ignored".into()), &["rock".into(), "Blues".into()], false)
        .unwrap());
    let album = library.get_album(&album_id).unwrap().unwrap();
    assert_eq!(album.summary.as_deref(), Some("Original"));
    assert_eq!(album.genres, ["Rock", "Blues"]);
    assert!(!library
        .update_album_enrichment(&album_id, Some("Ignored".into()), &["Rock".into()], false)
        .unwrap());
    assert!(library
        .update_album_enrichment(&album_id, Some(" Replacement ".into()), &["Jazz".into()], true)
        .unwrap());
    assert!(!library.update_album_enrichment(&album_id, Some("  ".into()), &[], true).unwrap());
    let album = library.get_album(&album_id).unwrap().unwrap();
    assert_eq!(album.summary.as_deref(), Some("Replacement"));
    assert_eq!(album.genres, ["Jazz"]);
    assert!(!library.update_album_enrichment("missing", Some("unused".into()), &[], true).unwrap());
}

#[test]
fn artist_enrichment_preserves_summary_and_updates_artwork_without_replace() {
    let workspace = TestWorkspace::new("artist-enrichment");
    workspace.write_audio("root/Artist/Album/Song.mp3");
    let library = workspace.load_library(&[("", "root")]);
    let artist_id = library.list_artists(None, 1, 0).unwrap().0[0].id.clone();
    assert!(library
        .update_artist_enrichment(
            &artist_id,
            Some(" Original ".into()),
            &["Rock".into()],
            Some("old-logo".into()),
            None,
            false
        )
        .unwrap());
    assert!(library
        .update_artist_enrichment(
            &artist_id,
            Some("Ignored".into()),
            &["rock".into()],
            Some("new-logo".into()),
            Some("banner".into()),
            false
        )
        .unwrap());
    let artist = library.get_artist(&artist_id).unwrap().unwrap();
    assert_eq!(artist.summary.as_deref(), Some("Original"));
    assert_eq!(artist.genres, ["Rock"]);
    assert_eq!(artist.logo_ref.as_deref(), Some("new-logo"));
    assert_eq!(artist.banner_ref.as_deref(), Some("banner"));
    assert!(!library.update_artist_enrichment(&artist_id, None, &[], None, None, true).unwrap());
    assert!(library
        .update_artist_enrichment(&artist_id, Some(" Replacement ".into()), &["Jazz".into()], None, None, true)
        .unwrap());
    let artist = library.get_artist(&artist_id).unwrap().unwrap();
    assert_eq!(artist.summary.as_deref(), Some("Replacement"));
    assert_eq!(artist.genres, ["Jazz"]);
}

#[test]
fn external_attempts_throttle_successes_and_failures_per_key() {
    let workspace = TestWorkspace::new("external-attempts");
    workspace.write_audio("root/Artist/Album/Song.mp3");
    let library = workspace.load_library(&[("", "root")]);
    let interval = Duration::from_secs(86_400);
    assert!(library.should_attempt_external("artist:one", interval).unwrap());
    library.record_external_attempt("artist:one", false).unwrap();
    assert!(!library.should_attempt_external("artist:one", interval).unwrap());
    assert!(library.should_attempt_external("artist:one", Duration::ZERO).unwrap());
    assert!(library.should_attempt_external("artist:two", interval).unwrap());
    library.record_external_attempt("artist:one", true).unwrap();
    assert!(!library.should_attempt_external("artist:one", interval).unwrap());
}

#[test]
fn rooted_paths_resolve_named_roots_and_preserve_legacy_default_fallback() {
    let workspace = TestWorkspace::new("root-paths");
    workspace.write_audio("primary/Artist/Album/Song.mp3");
    workspace.write_audio("secondary/Artist/Album/Song.mp3");
    let library = workspace.load_library(&[("second", "secondary"), ("", "primary")]);
    assert_eq!(library.root(), workspace.path("primary"));
    assert_eq!(
        library.resolve_relpath("second::Artist/Album/Song.mp3"),
        Some(workspace.path("secondary/Artist/Album/Song.mp3"))
    );
    assert_eq!(
        library.resolve_relpath("Artist/Album/Song.mp3"),
        Some(workspace.path("primary/Artist/Album/Song.mp3"))
    );
    // Unknown prefixes are kept verbatim for backwards compatibility.
    assert_eq!(
        library.resolve_relpath("unknown::Song.mp3"),
        Some(workspace.path("primary/unknown::Song.mp3"))
    );
}
