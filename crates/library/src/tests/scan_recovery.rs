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
