use super::*;

#[test]
fn unrelated_source_change_preserves_enrichment_credits_and_retry_state() {
    let workspace = TestWorkspace::new("enriched-incremental");
    workspace.write_audio("root/Artist/Album/Song.mp3");
    let library = workspace.load_library(&[("", "root")]);
    let album = library.list_albums(None, 1, 0).unwrap().0.remove(0);
    let artist = library.get_artist(&album.artist_id).unwrap().unwrap();
    library
        .update_artist_enrichment(
            &artist.id,
            Some("Provider artist".into()),
            &["Jazz".into()],
            Some("logo.webp".into()),
            Some("banner.webp".into()),
            true,
        )
        .unwrap();
    library
        .update_album_enrichment(&album.id, Some("Provider album".into()), &["Rock".into()], true)
        .unwrap();
    let guest = Artist {
        id: artist_identity_id("Guest"),
        name: "Guest".into(),
        genres: vec!["Blues".into()],
        summary: Some("Provider guest".into()),
        logo_ref: None,
        banner_ref: None,
    };
    library.merge_album_artists(&album.id, &[guest.clone(), artist.clone()]).unwrap();
    let keys = [
        format!("artist:{}", artist.id),
        format!("album:{}", album.id),
        format!("album_artists:{}", album.id),
    ];
    for key in &keys {
        library.record_external_attempt(key, true).unwrap();
    }

    workspace.write_audio("root/Other/New/Song.mp3");
    library.incremental_scan().unwrap();
    let retained = library.get_album(&album.id).unwrap().unwrap();
    assert_eq!(retained.summary.as_deref(), Some("Provider album"));
    assert_eq!(retained.genres, ["Rock"]);
    assert_eq!(retained.artist_id, artist.id);
    assert_eq!(retained.all_artist_ids(), &[artist.id.clone(), guest.id.clone()]);
    assert_eq!(library.get_album_tracks(&album.id).unwrap()[0].artist_id, artist.id);
    assert_eq!(library.list_artist_albums(&guest.id).unwrap()[0].id, album.id);
    assert_eq!(library.list_albums(Some("guest"), 10, 0).unwrap().1, 1);
    assert_eq!(library.list_tracks(Some("guest"), 10, 0).unwrap().1, 0);
    assert_eq!(library.list_tracks(Some("artist"), 10, 0).unwrap().1, 1);
    assert_eq!(library.stats().unwrap().artists, 3);
    let retained_artist = library.get_artist(&artist.id).unwrap().unwrap();
    assert_eq!(retained_artist.summary.as_deref(), Some("Provider artist"));
    assert_eq!(retained_artist.logo_ref.as_deref(), Some("logo.webp"));
    assert_eq!(retained_artist.banner_ref.as_deref(), Some("banner.webp"));
    assert_eq!(library.get_artist(&guest.id).unwrap().unwrap().summary.as_deref(), Some("Provider guest"));
    for key in &keys {
        assert!(!library.should_attempt_external(key, Duration::from_secs(86_400)).unwrap());
    }
}

#[test]
fn startup_identity_recovery_rebuilds_local_metadata_once() {
    use crate::storage::{
        album_name_key, album_search_artist_text, encode_value, track_name_key, ALBUMS_BY_NAME_TABLE, ALBUMS_TABLE, META_TABLE, TRACKS_BY_NAME_TABLE,
        TRACKS_TABLE,
    };

    let workspace = TestWorkspace::new("legacy-credit-recovery");
    workspace.write_audio("root/Tagged Artist/Album/Song.mp3");
    fs::write(
        workspace.path("root/Tagged Artist/artist.json"),
        br#"{"summary":"Local artist description","genres":["Classical"]}"#,
    )
    .unwrap();
    fs::write(
        workspace.path("root/Tagged Artist/Album/album.json"),
        br#"{"summary":"Local album description","genres":["Classical"]}"#,
    )
    .unwrap();
    let library = workspace.load_library(&[("", "root")]);
    let album = library.list_albums(None, 1, 0).unwrap().0.remove(0);
    let primary = library.get_artist(&album.artist_id).unwrap().unwrap();
    let guest = Artist {
        id: artist_identity_id("Unrelated Trio"),
        name: "Unrelated Trio".into(),
        genres: Vec::new(),
        summary: Some("Guest biography".into()),
        logo_ref: None,
        banner_ref: None,
    };
    library
        .update_artist_enrichment(
            &primary.id,
            Some("Old unverified artist description".into()),
            &["Jazz".into()],
            Some("logo.webp".into()),
            Some("banner.webp".into()),
            true,
        )
        .unwrap();
    library
        .update_album_enrichment(&album.id, Some("Old unverified album description".into()), &["Jazz".into()], true)
        .unwrap();
    library.merge_album_artists(&album.id, &[primary.clone(), guest.clone()]).unwrap();
    let old = library.get_album(&album.id).unwrap().unwrap();
    let mut corrupted = old.clone();
    corrupted.artist_id = guest.id.clone();
    corrupted.artist_ids = vec![guest.id.clone(), primary.id.clone()];
    corrupted.artist_names = vec![guest.name.clone(), primary.name.clone()];
    let tracks = library.get_album_tracks(&album.id).unwrap();
    let db = library.db();
    let write = db.begin_write().unwrap();

    {
        // Reproduce the persisted catalog written by the former policy,
        // including its primary-based track and search indexes.
        let mut albums = write.open_table(ALBUMS_TABLE).unwrap();
        albums.insert(album.id.as_str(), encode_value(&corrupted).unwrap().as_slice()).unwrap();
        let mut album_names = write.open_table(ALBUMS_BY_NAME_TABLE).unwrap();
        album_names
            .remove(album_name_key(&album_search_artist_text(&old), &old).as_str())
            .unwrap();
        album_names
            .insert(
                album_name_key(&album_search_artist_text(&corrupted), &corrupted).as_str(),
                album.id.as_bytes(),
            )
            .unwrap();
        let mut track_values = write.open_table(TRACKS_TABLE).unwrap();
        let mut track_names = write.open_table(TRACKS_BY_NAME_TABLE).unwrap();
        for mut track in tracks {
            track_names
                .remove(track_name_key(&primary.name, &album.title, track.disc_no, track.track_no, &track.title, &track.id).as_str())
                .unwrap();
            track_names
                .insert(
                    track_name_key(&guest.name, &album.title, track.disc_no, track.track_no, &track.title, &track.id).as_str(),
                    track.id.as_bytes(),
                )
                .unwrap();
            track.artist_id = guest.id.clone();
            track_values.insert(track.id.as_str(), encode_value(&track).unwrap().as_slice()).unwrap();
        }

        write.open_table(META_TABLE).unwrap().remove("external_metadata_identity_policy").unwrap();
    }

    write.commit().unwrap();

    let old_retry_keys = [
        format!("artist:{}", primary.id),
        format!("album:{}", album.id),
        format!("album_artists:{}", album.id),
        format!("artist:{}", guest.id),
    ];
    for key in &old_retry_keys {
        library.record_external_attempt(key, true).unwrap();
    }

    assert_eq!(library.list_tracks(Some("unrelated"), 10, 0).unwrap().1, 1);

    let (recovered, scanned) = Library::load_or_scan_with_db(vec![LibraryRoot::new("".into(), workspace.path("root"))], library.db()).unwrap();
    assert!(scanned);
    let restored = recovered.get_album(&album.id).unwrap().unwrap();
    assert_eq!(restored.artist_id, primary.id);
    assert_eq!(restored.all_artist_ids(), &[primary.id.clone()]);
    assert_eq!(restored.artist_names, [primary.name.clone()]);
    assert_eq!(restored.summary.as_deref(), Some("Local album description"));
    assert_eq!(restored.genres, ["Classical"]);
    let artist = recovered.get_artist(&primary.id).unwrap().unwrap();
    assert_eq!(artist.summary.as_deref(), Some("Local artist description"));
    assert_eq!(artist.genres, ["Classical"]);
    assert!(artist.logo_ref.is_none());
    assert!(artist.banner_ref.is_none());
    assert_eq!(recovered.get_album_tracks(&album.id).unwrap()[0].artist_id, primary.id);
    assert_eq!(recovered.stats().unwrap().artists, 1);
    assert!(recovered.get_artist(&guest.id).unwrap().is_none());
    assert!(recovered.list_artist_albums(&guest.id).unwrap().is_empty());
    assert_eq!(recovered.list_albums(Some("unrelated"), 10, 0).unwrap().1, 0);
    assert_eq!(recovered.list_tracks(Some("unrelated"), 10, 0).unwrap().1, 0);
    assert_eq!(recovered.list_tracks(Some("tagged"), 10, 0).unwrap().1, 1);
    for key in &old_retry_keys {
        assert!(recovered.should_attempt_external(key, Duration::from_secs(86_400)).unwrap());
    }

    // The one-time repair must not erase newly verified enrichment thereafter.
    recovered
        .update_album_enrichment(&album.id, Some("Verified album description".into()), &["Verified genre".into()], true)
        .unwrap();
    recovered.merge_album_artists(&album.id, &[primary.clone(), guest.clone()]).unwrap();
    workspace.write_audio("root/Other Artist/New Album/Song.mp3");
    recovered.incremental_scan().unwrap();
    let retained = recovered.get_album(&album.id).unwrap().unwrap();
    assert_eq!(retained.summary.as_deref(), Some("Verified album description"));
    assert_eq!(retained.genres, ["Verified genre"]);
    assert_eq!(recovered.get_album(&album.id).unwrap().unwrap().all_artist_ids(), &[primary.id, guest.id]);
    let (_, rescanned) = Library::load_or_scan_with_db(vec![LibraryRoot::new("".into(), workspace.path("root"))], recovered.db()).unwrap();
    assert!(!rescanned);
}

#[test]
fn local_metadata_edits_override_retained_provider_fields_without_losing_external_genres() {
    let workspace = TestWorkspace::new("local-source-precedence");
    workspace.write_audio("root/Artist/Album/Song.mp3");
    for source in ["root/Artist/artist.json", "root/Artist/Album/album.json"] {
        fs::write(workspace.path(source), br#"{"summary":"Local original","genres":["Rock"]}"#).unwrap();
    }

    let library = workspace.load_library(&[("", "root")]);
    let album = library.list_albums(None, 1, 0).unwrap().0.remove(0);
    library
        .update_album_enrichment(&album.id, Some("Provider override".into()), &["Jazz".into()], true)
        .unwrap();
    library
        .update_artist_enrichment(&album.artist_id, Some("Provider override".into()), &["Jazz".into()], None, None, true)
        .unwrap();
    for source in ["root/Artist/artist.json", "root/Artist/Album/album.json"] {
        fs::write(workspace.path(source), br#"{"summary":"Local revised","genres":["Country"]}"#).unwrap();
    }

    library.incremental_scan().unwrap();
    let retained_album = library.get_album(&album.id).unwrap().unwrap();
    let retained_artist = library.get_artist(&album.artist_id).unwrap().unwrap();
    assert_eq!(retained_album.summary.as_deref(), Some("Local revised"));
    assert_eq!(retained_artist.summary.as_deref(), Some("Local revised"));
    assert_eq!(retained_album.genres, ["Country", "Jazz"]);
    assert_eq!(retained_artist.genres, ["Country", "Jazz"]);
    // Removing a populated local field must clear it rather than resurrecting
    // the previous local value from the enriched catalog.
    for source in ["root/Artist/artist.json", "root/Artist/Album/album.json"] {
        fs::write(workspace.path(source), br#"{"genres":["Country"]}"#).unwrap();
    }

    library.incremental_scan().unwrap();
    assert!(library.get_album(&album.id).unwrap().unwrap().summary.is_none());
    assert!(library.get_artist(&album.artist_id).unwrap().unwrap().summary.is_none());
}

#[test]
fn removed_sources_prune_enriched_credit_artists_and_retry_keys() {
    let workspace = TestWorkspace::new("enrichment-delete");
    workspace.write_audio("root/Artist/Album/Song.mp3");
    let library = workspace.load_library(&[("", "root")]);
    let album = library.list_albums(None, 1, 0).unwrap().0.remove(0);
    let keys = [
        format!("artist:{}", album.artist_id),
        format!("album:{}", album.id),
        format!("album_artists:{}", album.id),
    ];
    for key in &keys {
        library.record_external_attempt(key, false).unwrap();
    }

    fs::remove_file(workspace.path("root/Artist/Album/Song.mp3")).unwrap();
    library.incremental_scan().unwrap();
    assert_eq!(library.stats().unwrap().artists, 0);
    assert!(library.get_album(&album.id).unwrap().is_none());
    for key in &keys {
        assert!(library.should_attempt_external(key, Duration::from_secs(86_400)).unwrap());
    }
}

#[test]
fn force_rescan_discards_enrichment_and_retry_state() {
    let workspace = TestWorkspace::new("enrichment-force");
    workspace.write_audio("root/Artist/Album/Song.mp3");
    let library = workspace.load_library(&[("", "root")]);
    let album = library.list_albums(None, 1, 0).unwrap().0.remove(0);
    library
        .update_album_enrichment(&album.id, Some("Provider".into()), &["Jazz".into()], false)
        .unwrap();
    let key = format!("album:{}", album.id);
    library.record_external_attempt(&key, true).unwrap();
    library.rescan().unwrap();
    let reset = library.get_album(&album.id).unwrap().unwrap();
    assert!(reset.summary.is_none());
    assert!(reset.genres.is_empty());
    assert!(library.should_attempt_external(&key, Duration::from_secs(86_400)).unwrap());
}

#[test]
fn legacy_catalog_without_local_snapshots_retains_missing_enrichment() {
    let workspace = TestWorkspace::new("enrichment-upgrade");
    workspace.write_audio("root/Artist/Album/Song.mp3");
    let library = workspace.load_library(&[("", "root")]);
    let album = library.list_albums(None, 1, 0).unwrap().0.remove(0);
    library
        .update_album_enrichment(&album.id, Some("Provider".into()), &["Jazz".into()], false)
        .unwrap();
    let db = library.db();
    let write = db.begin_write().unwrap();
    write.delete_table(redb::TableDefinition::<&str, &[u8]>::new("local_artists_v1")).unwrap();
    write.delete_table(redb::TableDefinition::<&str, &[u8]>::new("local_albums_v1")).unwrap();

    write.commit().unwrap();

    assert!(library.get_local_album(&album.id).unwrap().is_none());
    workspace.write_audio("root/Other/New/Song.mp3");
    library.incremental_scan().unwrap();
    let retained = library.get_album(&album.id).unwrap().unwrap();
    assert_eq!(retained.summary.as_deref(), Some("Provider"));
    assert_eq!(retained.genres, ["Jazz"]);
}

#[test]
fn retagging_album_in_place_resets_provider_metadata_credits_and_retry_state() {
    for (label, new_title, new_artist, new_year) in [
        ("retag-title", "Different release", "Original Artist", 2025),
        ("retag-artist", "Original release", "Different Artist", 2001),
    ] {
        let workspace = TestWorkspace::new(label);
        workspace.write_audio("root/Folder Artist/Folder Album/Song.mp3");
        let library = workspace.load_library(&[("", "root")]);
        let path = workspace.path("root/Folder Artist/Folder Album/Song.mp3");
        seed_cached_local_tags(&library, &path, "Original release", "Original Artist", 2001, b"original tag fixture");
        library.incremental_scan().unwrap();
        let album = library.list_albums(None, 1, 0).unwrap().0.remove(0);
        let original_artist = library.get_artist(&album.artist_id).unwrap().unwrap();
        library
            .update_album_enrichment(&album.id, Some("Old release description".into()), &["Provider genre".into()], false)
            .unwrap();
        let guest = Artist {
            id: artist_identity_id("Old Guest"),
            name: "Old Guest".into(),
            genres: Vec::new(),
            summary: None,
            logo_ref: None,
            banner_ref: None,
        };
        library.merge_album_artists(&album.id, &[guest.clone(), original_artist]).unwrap();
        let keys = [format!("album:{}", album.id), format!("album_artists:{}", album.id)];
        for key in &keys {
            library.record_external_attempt(key, true).unwrap();
        }

        seed_cached_local_tags(&library, &path, new_title, new_artist, new_year, b"different retagged source fixture");
        library.incremental_scan().unwrap();
        let retagged = library.get_album(&album.id).unwrap().unwrap();
        assert_eq!(retagged.title, new_title);
        assert_eq!(retagged.year, Some(new_year));
        assert_eq!(retagged.artist_id, artist_identity_id(new_artist));
        assert_eq!(retagged.all_artist_ids(), &[artist_identity_id(new_artist)]);
        assert!(retagged.summary.is_none());
        assert!(retagged.genres.is_empty());
        assert!(library.get_artist(&guest.id).unwrap().is_none());
        assert_eq!(library.get_album_tracks(&album.id).unwrap()[0].artist_id, retagged.artist_id);
        for key in &keys {
            assert!(library.should_attempt_external(key, Duration::from_secs(86_400)).unwrap());
        }
    }
}

#[test]
fn track_count_change_allows_fresh_credit_resolution_and_keeps_album_metadata_retry() {
    let workspace = TestWorkspace::new("credit-track-count");
    workspace.write_audio("root/Artist/Album/Song.mp3");
    let library = workspace.load_library(&[("", "root")]);
    let album = library.list_albums(None, 1, 0).unwrap().0.remove(0);
    let album_key = format!("album:{}", album.id);
    let credits_key = format!("album_artists:{}", album.id);
    library.record_external_attempt(&album_key, true).unwrap();
    library.record_external_attempt(&credits_key, true).unwrap();
    workspace.write_audio("root/Artist/Album/Bonus.mp3");
    library.incremental_scan().unwrap();
    assert!(!library.should_attempt_external(&album_key, Duration::from_secs(86_400)).unwrap());
    assert!(library.should_attempt_external(&credits_key, Duration::from_secs(86_400)).unwrap());
}

#[test]
fn startup_repairs_composite_artists_once_without_copying_their_metadata() {
    use crate::storage::{
        album_index_key, artist_name_key, encode_value, ALBUMS_TABLE, ALBUM_CREDITS_TABLE, ARTISTS_BY_NAME_TABLE, ARTISTS_TABLE, ARTIST_ALBUMS_TABLE,
        META_TABLE, TRACKS_TABLE, TRACK_CREDITS_TABLE,
    };

    let workspace = TestWorkspace::new("composite-credit-startup-repair");
    for (path, comments) in [
        (
            "root/Artist A/Joint/Song.flac",
            vec!["ALBUM=Joint", "ALBUMARTIST=Artist A, Artist B", "ARTIST=Artist A, Artist B", "TITLE=Duet"],
        ),
        (
            "root/Artist A/Solo/Song.flac",
            vec!["ALBUM=Solo", "ALBUMARTIST=Artist A", "ARTIST=Artist A", "TITLE=Solo Song"],
        ),
    ] {
        let path = workspace.path(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, tagged_flac(&comments)).unwrap();
    }

    let library = workspace.load_library(&[("", "root")]);
    let artist_a = artist_identity_id("Artist A");
    let artist_b = artist_identity_id("Artist B");
    library
        .update_artist_enrichment(
            &artist_a,
            Some("Artist A's own biography".into()),
            &[],
            Some("own-portrait".into()),
            None,
            true,
        )
        .unwrap();
    let mut album = library.list_albums(Some("Joint"), 1, 0).unwrap().0.remove(0);
    let mut track = library.get_album_tracks(&album.id).unwrap().remove(0);
    let composite = Artist {
        id: artist_identity_id("Artist A, Artist B"),
        name: "Artist A, Artist B".into(),
        genres: Vec::new(),
        summary: Some("Incorrect combined biography".into()),
        logo_ref: Some("incorrect-combined-portrait".into()),
        banner_ref: None,
    };
    let credits = crate::credits::source_credits(&composite.name, &[composite.name.clone()], "album_artist", "local_tags");
    let mut track_credits = credits.clone();
    track_credits.credits[0].role = "track_artist".into();
    let db = library.db();
    let write = db.begin_write().unwrap();

    {
        // Reproduce an existing catalog written before display credits were
        // resolved into independent identities. Only this temporary DB is used.
        let mut artists = write.open_table(ARTISTS_TABLE).unwrap();
        artists.remove(artist_b.as_str()).unwrap();
        artists
            .insert(composite.id.as_str(), encode_value(&composite).unwrap().as_slice())
            .unwrap();
        let mut names = write.open_table(ARTISTS_BY_NAME_TABLE).unwrap();
        names.remove(artist_name_key("Artist B", &artist_b).as_str()).unwrap();
        names
            .insert(artist_name_key(&composite.name, &composite.id).as_str(), composite.id.as_bytes())
            .unwrap();
        let mut links = write.open_table(ARTIST_ALBUMS_TABLE).unwrap();
        links.remove(album_index_key(&artist_a, &album).as_str()).unwrap();
        links.remove(album_index_key(&artist_b, &album).as_str()).unwrap();
        links
            .insert(album_index_key(&composite.id, &album).as_str(), album.id.as_bytes())
            .unwrap();
        album.artist_id = composite.id.clone();
        album.artist_ids = vec![composite.id.clone()];
        album.artist_names = vec![composite.name.clone()];
        write
            .open_table(ALBUMS_TABLE)
            .unwrap()
            .insert(album.id.as_str(), encode_value(&album).unwrap().as_slice())
            .unwrap();
        write
            .open_table(crate::indexing::LOCAL_ALBUMS)
            .unwrap()
            .insert(album.id.as_str(), encode_value(&album).unwrap().as_slice())
            .unwrap();
        write
            .open_table(ALBUM_CREDITS_TABLE)
            .unwrap()
            .insert(album.id.as_str(), encode_value(&credits).unwrap().as_slice())
            .unwrap();
        track.artist_id = composite.id.clone();
        write
            .open_table(TRACKS_TABLE)
            .unwrap()
            .insert(track.id.as_str(), encode_value(&track).unwrap().as_slice())
            .unwrap();
        write
            .open_table(TRACK_CREDITS_TABLE)
            .unwrap()
            .insert(track.id.as_str(), encode_value(&track_credits).unwrap().as_slice())
            .unwrap();
        write.open_table(META_TABLE).unwrap().remove("artist_credit_identity_policy").unwrap();
        write
            .open_table(redb::TableDefinition::<&str, &[u8]>::new("file_tags_v3"))
            .unwrap()
            .insert("old-cache", &[0u8][..])
            .unwrap();
    }

    write.commit().unwrap();

    let roots = vec![LibraryRoot::new("".into(), workspace.path("root"))];
    let (repaired, scanned) = Library::load_or_scan_with_db(roots.clone(), db.clone()).unwrap();
    assert!(scanned);
    assert_eq!(repaired.stats().unwrap().artists, 2);
    assert!(repaired.get_artist(&composite.id).unwrap().is_none());
    let retained = repaired.get_artist(&artist_a).unwrap().unwrap();
    assert_eq!(retained.summary.as_deref(), Some("Artist A's own biography"));
    assert_eq!(retained.logo_ref.as_deref(), Some("own-portrait"));
    let individual_b = repaired.get_artist(&artist_b).unwrap().unwrap();
    assert!(individual_b.summary.is_none());
    assert!(individual_b.logo_ref.is_none());
    let repaired_album = repaired.get_album(&album.id).unwrap().unwrap();
    assert_eq!(repaired_album.all_artist_ids(), &[artist_a.clone(), artist_b.clone()]);
    assert_eq!(repaired.get_album_tracks(&album.id).unwrap()[0].id, track.id);
    let relationships = repaired.artist_release_relationships(&artist_a).unwrap();
    assert_eq!(relationships.albums.len(), 1);
    assert_eq!(relationships.collab_albums[0].album.id, album.id);
    assert_eq!(
        repaired.artist_release_relationships(&artist_b).unwrap().collab_albums[0].track_ids,
        [track.id]
    );
    assert!(db
        .begin_read()
        .unwrap()
        .open_table(redb::TableDefinition::<&str, &[u8]>::new("file_tags_v3"))
        .is_err());
    assert!(!Library::load_or_scan_with_db(roots, db).unwrap().1);
}
