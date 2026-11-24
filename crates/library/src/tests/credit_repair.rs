use super::*;

#[test]
fn verified_display_resolution_rebuilds_browse_and_persists_without_changing_media_ids() {
    use redb::ReadableTable;

    let workspace = TestWorkspace::new("verified-display-credit");
    for (file, title) in [("One", "First"), ("Two", "Second")] {
        let path = workspace.path(&format!("root/Files/Purple Rain/{file}.flac"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            path,
            tagged_flac(&[
                "ALBUM=Purple Rain",
                "ALBUMARTIST=Prince, Prince and the Revolution",
                "ARTIST=Prince, Prince and the Revolution",
                &format!("TITLE={title}"),
            ]),
        )
        .unwrap();
    }

    let library = workspace.load_library(&[("", "root")]);
    let album = library.list_albums(None, 10, 0).unwrap().0.remove(0);
    let combined_id = artist_identity_id("Prince, Prince and the Revolution");
    assert_eq!(album.artist_id, combined_id);
    let original_track_ids: HashSet<_> = library.get_album_tracks(&album.id).unwrap().into_iter().map(|track| track.id).collect();
    let original_display = library.raw_album_credits(&album.id).unwrap().display_name;
    assert_eq!(original_display, "Prince, Prince and the Revolution");
    library
        .update_album_enrichment(&album.id, Some("Keep this description".into()), &[], false)
        .unwrap();

    assert!(library.resolve_album_display_credit(&album.id, &prince_provider_credits()).unwrap());
    let resolved = library.get_album(&album.id).unwrap().unwrap();
    assert_eq!(resolved.artist_names, ["Prince", "The Revolution"]);
    assert_eq!(resolved.summary.as_deref(), Some("Keep this description"));
    assert!(library.get_artist(&combined_id).unwrap().is_none());
    assert_eq!(library.list_artists_for_browse(None, 20, 0, false).unwrap().1, 2);
    assert_eq!(library.album_credits(&album.id).unwrap().display_name, "Prince and the Revolution");
    assert_eq!(
        library.raw_album_credits(&album.id).unwrap().display_name,
        original_display,
        "verified presentation repair must not change source fingerprint wording"
    );
    // The presentation correction never overwrites the original source or its
    // verification key, including existing persisted resolutions from before
    // the display cleanup was introduced.
    let read = library.db.begin_read().unwrap();
    let stored: common::ArtistCredits = crate::storage::decode_value(
        read.open_table(crate::storage::ALBUM_CREDITS_TABLE)
            .unwrap()
            .get(album.id.as_str())
            .unwrap()
            .unwrap()
            .value(),
    )
    .unwrap();
    assert_eq!(stored.display_name, "Prince, Prince and the Revolution");
    drop(read);
    for name in ["Prince", "The Revolution"] {
        let relationships = library.artist_release_relationships(&artist_identity_id(name)).unwrap();
        assert_eq!(relationships.collab_albums[0].album.id, album.id);
        assert_eq!(relationships.collab_albums[0].track_ids.len(), 2);
    }

    for track in library.get_album_tracks(&album.id).unwrap() {
        assert!(original_track_ids.contains(&track.id));
        let credits = library.track_credits(&track.id).unwrap();
        assert_eq!(credits.display_name, "Prince and the Revolution");
        assert_eq!(library.raw_track_credits(&track.id).unwrap().display_name, original_display);
        assert_eq!(credits.credits[0].join_phrase, " and ");
        assert_eq!(credits.credits[1].credited_name, "the Revolution");
        assert_eq!(credits.credits[1].role, "track_artist");
        assert_eq!(
            library.track_artist_ids(&track.id).unwrap(),
            [artist_identity_id("Prince"), artist_identity_id("The Revolution")]
        );
    }

    assert!(!library.resolve_album_display_credit(&album.id, &prince_provider_credits()).unwrap());

    // Reusing the same spelling in an explicit identity tag still names one
    // artist. A cached resolution only applies to unstructured display tags.
    let explicit = workspace.path("root/Files/Explicit/Song.flac");
    fs::create_dir_all(explicit.parent().unwrap()).unwrap();
    fs::write(
        explicit,
        tagged_flac(&[
            "ALBUM=Explicit",
            "ALBUMARTIST=Prince, Prince and the Revolution",
            "ALBUMARTISTS=Prince, Prince and the Revolution",
            "TITLE=Song",
            "ARTIST=Prince, Prince and the Revolution",
            "ARTISTS=Prince, Prince and the Revolution",
        ]),
    )
    .unwrap();
    library.incremental_scan().unwrap();
    let explicit_album = library.list_albums(Some("Explicit"), 10, 0).unwrap().0.remove(0);
    assert_eq!(explicit_album.artist_id, combined_id);
    assert_eq!(explicit_album.all_artist_ids().len(), 1);
    assert!(!library
        .resolve_album_display_credit(&explicit_album.id, &prince_provider_credits())
        .unwrap());

    let db = library.db();
    let (reloaded, scanned) = Library::load_or_scan_with_db(vec![LibraryRoot::new("".into(), workspace.path("root"))], db).unwrap();
    assert!(!scanned);
    assert_eq!(reloaded.album_credits(&album.id).unwrap().display_name, "Prince and the Revolution");
    assert_eq!(reloaded.raw_album_credits(&album.id).unwrap().display_name, original_display);
    for _ in 0..2 {
        reloaded.rescan().unwrap();
        assert_eq!(reloaded.album_credits(&album.id).unwrap().display_name, "Prince and the Revolution");
        assert_eq!(reloaded.get_album(&album.id).unwrap().unwrap().artist_names, ["Prince", "The Revolution"]);
        assert_eq!(
            reloaded
                .get_album_tracks(&album.id)
                .unwrap()
                .into_iter()
                .map(|track| track.id)
                .collect::<HashSet<_>>(),
            original_track_ids
        );
        assert_eq!(reloaded.get_album(&explicit_album.id).unwrap().unwrap().all_artist_ids().len(), 1);
    }

    // A different raw display does not inherit this provider resolution.
    let path = workspace.path("root/Files/Purple Rain/One.flac");
    fs::write(
        &path,
        tagged_flac(&[
            "ALBUM=Purple Rain",
            "ALBUMARTIST=Prince & Unknown Band",
            "ARTIST=Prince & Unknown Band",
            "TITLE=First",
        ]),
    )
    .unwrap();
    reloaded.incremental_scan_paths(&[path]).unwrap();
    assert_eq!(reloaded.get_album(&album.id).unwrap().unwrap().artist_names, ["Prince & Unknown Band"]);
}

#[test]
fn explicit_local_credits_clean_redundant_display_without_remote_metadata() {
    let workspace = TestWorkspace::new("local-credit-display");
    let path = workspace.path("root/Files/Expanded/Song.flac");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let bytes = tagged_flac(&[
        "ALBUM=Around The World In A Day (Deluxe Expanded Edition)",
        "ALBUMARTIST=Prince, Prince and the Revolution",
        "ALBUMARTISTS=Prince",
        "ALBUMARTISTS=The Revolution",
        "ARTIST=Prince, Prince and the Revolution",
        "ARTISTS=Prince",
        "ARTISTS=The Revolution",
        "TITLE=Song",
    ]);
    fs::write(&path, &bytes).unwrap();
    let library = workspace.load_library(&[("", "root")]);
    let album = library.list_albums(None, 10, 0).unwrap().0.remove(0);
    let track = library.get_album_tracks(&album.id).unwrap().remove(0);
    let artist_ids = [artist_identity_id("Prince"), artist_identity_id("The Revolution")];
    assert_eq!(album.all_artist_ids(), artist_ids);
    assert!(!library.resolve_album_display_credit(&album.id, &prince_provider_credits()).unwrap());
    for credits in [library.album_credits(&album.id).unwrap(), library.track_credits(&track.id).unwrap()] {
        assert_eq!(credits.display_name, "Prince and the Revolution");
        assert_eq!(credits.credits[0].join_phrase, " and ");
        assert_eq!(credits.credits[1].credited_name, "the Revolution");
        assert!(credits.credits.iter().all(|credit| credit.source == "local_tags_structured"));
    }

    let (reloaded, scanned) = Library::load_or_scan_with_db(vec![LibraryRoot::new("".into(), workspace.path("root"))], library.db()).unwrap();
    assert!(!scanned);
    reloaded.rescan().unwrap();
    assert_eq!(reloaded.get_album(&album.id).unwrap().unwrap().all_artist_ids(), artist_ids);
    assert_eq!(reloaded.get_album_tracks(&album.id).unwrap()[0].id, track.id);
    assert_eq!(reloaded.album_credits(&album.id).unwrap().display_name, "Prince and the Revolution");
    assert_eq!(reloaded.track_credits(&track.id).unwrap().display_name, "Prince and the Revolution");
    assert_eq!(fs::read(path).unwrap(), bytes);
}

#[test]
fn local_display_cleanup_preserves_complete_names_identity_order_and_unknown_credits() {
    for (title, display, names, expected) in [
        (
            "Complete Band",
            "Earth, Wind & Fire & Guest",
            vec!["Earth, Wind & Fire", "Guest"],
            "Earth, Wind & Fire & Guest",
        ),
        (
            "Authoritative Band",
            "Prince, Prince and the Revolution",
            vec!["Prince, Prince and the Revolution"],
            "Prince, Prince and the Revolution",
        ),
        (
            "Unknown",
            "Artist A & Unknown Band",
            vec!["Artist A", "Artist B"],
            "Artist A & Unknown Band",
        ),
        (
            "Repeated Tail",
            "Artist A, Artist B and Artist A",
            vec!["Artist A", "Artist B"],
            "Artist A, Artist B",
        ),
        (
            "Distinct Display Order",
            "Artist B and Artist A",
            vec!["Artist A", "Artist B"],
            "Artist B and Artist A",
        ),
        (
            "Interleaved",
            "Artist A, Artist B, Artist A and Artist C",
            vec!["Artist A", "Artist B", "Artist C"],
            "Artist A; Artist B; Artist C",
        ),
        ("Accented", "Björk, Björk and 東京", vec!["Björk", "東京"], "Björk and 東京"),
    ] {
        let workspace = TestWorkspace::new("credit-display-boundaries");
        let path = workspace.path(&format!("root/Files/{title}/Song.flac"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut tags = vec![
            format!("ALBUM={title}"),
            format!("ALBUMARTIST={display}"),
            format!("ARTIST={display}"),
            "TITLE=Song".into(),
        ];
        tags.extend(names.iter().map(|name| format!("ALBUMARTISTS={name}")));
        tags.extend(names.iter().map(|name| format!("ARTISTS={name}")));
        fs::write(path, tagged_flac(&tags.iter().map(String::as_str).collect::<Vec<_>>())).unwrap();
        let library = workspace.load_library(&[("", "root")]);
        let album = library.list_albums(Some(title), 10, 0).unwrap().0.remove(0);
        assert_eq!(library.album_credits(&album.id).unwrap().display_name, expected, "{title}");
        let track = library.get_album_tracks(&album.id).unwrap().remove(0);
        assert_eq!(library.track_credits(&track.id).unwrap().display_name, expected, "{title}");
        assert_eq!(
            album.all_artist_ids(),
            names.iter().map(|name| artist_identity_id(name)).collect::<Vec<_>>()
        );
    }
}

#[test]
fn verified_display_resolution_cannot_import_unmentioned_artists_or_rename_a_solo_alias() {
    let workspace = TestWorkspace::new("unmentioned-display-credit");
    workspace.write_audio("root/Prince/Album/Song.mp3");
    let library = workspace.load_library(&[("", "root")]);
    let album = library.list_albums(None, 1, 0).unwrap().0.remove(0);
    assert!(!library.resolve_album_display_credit(&album.id, &prince_provider_credits()).unwrap());
    let credits = [ArtistCredit {
        artist_id: "prince".into(),
        name: "A Different Canonical Spelling".into(),
        credited_name: "Prince".into(),
        role: "album_artist".into(),
        join_phrase: String::new(),
        source: "musicbrainz".into(),
    }];
    assert!(!library.resolve_album_display_credit(&album.id, &credits).unwrap());
    assert_eq!(library.get_album(&album.id).unwrap().unwrap().artist_names, ["Prince"]);
}

#[test]
fn pending_verified_resolution_is_applied_on_startup_and_can_restore_one_provider_group() {
    let workspace = TestWorkspace::new("pending-display-credit");
    let path = workspace.path("root/Files/Album/Song.flac");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        path,
        tagged_flac(&["ALBUM=Album", "ALBUMARTIST=Earth, Wind, Fire", "ARTIST=Earth, Wind, Fire", "TITLE=Song"]),
    )
    .unwrap();
    let library = workspace.load_library(&[("", "root")]);
    let album = library.list_albums(None, 1, 0).unwrap().0.remove(0);
    assert_eq!(album.all_artist_ids().len(), 3);
    let track = library.get_album_tracks(&album.id).unwrap().remove(0);
    let credits = [ArtistCredit {
        artist_id: "group-id".into(),
        name: "Earth, Wind & Fire".into(),
        credited_name: "Earth, Wind, Fire".into(),
        role: "album_artist".into(),
        join_phrase: String::new(),
        source: "musicbrainz".into(),
    }];
    let resolution = common::ArtistCredits {
        display_name: "Earth, Wind, Fire".into(),
        credits: crate::resolve_display_credit("Earth, Wind, Fire", &credits).unwrap(),
    };
    let db = library.db();
    let write = db.begin_write().unwrap();

    {
        write
            .open_table(crate::credits::DISPLAY_CREDIT_RESOLUTIONS)
            .unwrap()
            .insert("earth, wind, fire", crate::storage::encode_value(&resolution).unwrap().as_slice())
            .unwrap();
        write
            .open_table(crate::storage::META_TABLE)
            .unwrap()
            .insert(crate::indexing::DISPLAY_CREDIT_RESOLUTIONS_DIRTY, &[1u8][..])
            .unwrap();
    }

    write.commit().unwrap();

    let (recovered, scanned) = Library::load_or_scan_with_db(vec![LibraryRoot::new("".into(), workspace.path("root"))], db.clone()).unwrap();
    assert!(scanned);
    assert_eq!(recovered.get_album(&album.id).unwrap().unwrap().artist_names, ["Earth, Wind & Fire"]);
    assert_eq!(recovered.get_album_tracks(&album.id).unwrap()[0].id, track.id);
    assert_eq!(recovered.stats().unwrap().artists, 1);
    assert_eq!(recovered.track_artist_ids(&track.id).unwrap(), [artist_identity_id("Earth, Wind & Fire")]);
    assert!(
        !Library::load_or_scan_with_db(vec![LibraryRoot::new("".into(), workspace.path("root"))], db,)
            .unwrap()
            .1
    );
}

#[test]
fn billing_policy_upgrade_repairs_old_album_links_and_preserves_metadata_and_media_ids() {
    use crate::storage::{encode_value, ALBUMS_TABLE, META_TABLE};

    let workspace = TestWorkspace::new("billed-artist-policy-upgrade");
    let path = workspace.path("root/Main/Album/Song.flac");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        &path,
        tagged_flac(&[
            "ALBUM=Album",
            "ALBUMARTIST=Main",
            "ARTIST=Main feat. Guest",
            "TITLE=Song",
            "PRODUCER=Producer",
        ]),
    )
    .unwrap();
    let library = workspace.load_library(&[("", "root")]);
    let mut album = library.list_albums(None, 1, 0).unwrap().0.remove(0);
    let track = library.get_album_tracks(&album.id).unwrap().remove(0);
    library
        .update_album_enrichment(&album.id, Some("Album description".into()), &["Jazz".into()], true)
        .unwrap();
    library
        .update_artist_enrichment(
            &album.artist_id,
            Some("Main biography".into()),
            &[],
            Some("main/logo.png".into()),
            None,
            true,
        )
        .unwrap();
    // Simulate an old catalog that promoted a song guest into album ownership.
    album = library.get_album(&album.id).unwrap().unwrap();
    album.artist_ids.push(artist_identity_id("Guest"));
    album.artist_names.push("Guest".into());
    let db = library.db();
    let write = db.begin_write().unwrap();
    write
        .open_table(ALBUMS_TABLE)
        .unwrap()
        .insert(album.id.as_str(), encode_value(&album).unwrap().as_slice())
        .unwrap();
    write
        .open_table(META_TABLE)
        .unwrap()
        .insert("artist_credit_identity_policy", &[1u8][..])
        .unwrap();

    write.commit().unwrap();

    let roots = vec![LibraryRoot::new("".into(), workspace.path("root"))];
    let (repaired, scanned) = Library::load_or_scan_with_db(roots.clone(), db.clone()).unwrap();
    assert!(scanned);
    let restored = repaired.get_album(&album.id).unwrap().unwrap();
    assert_eq!(restored.all_artist_ids(), &[album.artist_id.clone()]);
    assert_eq!(restored.summary.as_deref(), Some("Album description"));
    assert_eq!(restored.genres, ["Jazz"]);
    assert_eq!(repaired.get_album_tracks(&album.id).unwrap()[0].id, track.id);
    let main = repaired.get_artist(&album.artist_id).unwrap().unwrap();
    assert_eq!(main.summary.as_deref(), Some("Main biography"));
    assert_eq!(main.logo_ref.as_deref(), Some("main/logo.png"));
    assert_eq!(repaired.list_artists_for_browse(None, 1, 1, false).unwrap().1, 2);
    assert_eq!(repaired.list_artists_for_browse(None, 20, 0, true).unwrap().1, 3);
    assert_eq!(
        repaired
            .track_credits(&track.id)
            .unwrap()
            .credits
            .iter()
            .filter(|credit| credit.role == "producer")
            .count(),
        1
    );
    assert!(!Library::load_or_scan_with_db(roots, db).unwrap().1);
}

#[test]
fn a_featured_guest_does_not_become_an_album_artist_when_album_artist_is_missing() {
    let workspace = TestWorkspace::new("missing-albumartist-feature");
    workspace.write_audio("root/Artist/Single/Song.mp3");
    let library = workspace.load_library(&[("", "root")]);
    seed_cached_tags(
        &library,
        &workspace.path("root/Artist/Single/Song.mp3"),
        metadata::TagInfo {
            artist: Some("Artist feat. Guest".into()),
            artists: vec!["Artist".into(), "Guest".into()],
            ..Default::default()
        },
        b"cached one song collaboration fixture",
    );
    library.incremental_scan().unwrap();
    assert_eq!(library.list_artists_for_browse(None, 20, 0, false).unwrap().1, 2);
    let guest = library.artist_release_relationships(&artist_identity_id("Guest")).unwrap();
    assert!(guest.albums.is_empty());
    assert_eq!(guest.appears_on[0].track_titles, ["Song"]);
}

#[test]
fn copied_joint_album_preserves_preferred_display_and_primary_across_reordered_credits() {
    let workspace = TestWorkspace::new("copied-joint-album");
    for root in ["root-a", "root-b"] {
        workspace.write_audio(&format!("{root}/A/Joint/Song.mp3"));
    }

    let library = workspace.load_library(&[("", "root-a"), ("b", "root-b")]);
    for (root, display, names) in [("root-a", "A & B", vec!["A", "B"]), ("root-b", "B with A", vec!["B", "A"])] {
        seed_cached_tags(
            &library,
            &workspace.path(&format!("{root}/A/Joint/Song.mp3")),
            metadata::TagInfo {
                album: Some("Joint".into()),
                album_artist: Some(display.into()),
                album_artists: names.iter().map(|name| (*name).into()).collect(),
                artist: Some(display.into()),
                artists: names.iter().map(|name| (*name).into()).collect(),
                title: Some("Song".into()),
                ..Default::default()
            },
            b"cached joint duplicate fixture",
        );
    }

    library.incremental_scan().unwrap();
    let (albums, total) = library.list_albums(None, 20, 0).unwrap();
    assert_eq!(total, 1);
    assert_eq!(library.stats().unwrap().tracks, 1);
    assert_eq!(albums[0].artist_id, artist_identity_id("A"));
    assert_eq!(library.album_credits(&albums[0].id).unwrap().display_name, "A & B");
    assert_eq!(
        library
            .artist_release_relationships(&artist_identity_id("B"))
            .unwrap()
            .collab_albums
            .len(),
        1
    );
}

#[test]
fn compilation_tracks_keep_their_own_artists_during_credit_updates_and_rescans() {
    let workspace = TestWorkspace::new("compilation-track-artists");
    for file in ["01", "02"] {
        workspace.write_audio(&format!("root/Various Artists/Compilation/{file}.mp3"));
    }

    let library = workspace.load_library(&[("", "root")]);
    for (index, artist) in ["Performer One", "Performer Two"].into_iter().enumerate() {
        let tags = metadata::TagInfo {
            title: Some(format!("Song {}", index + 1)),
            album: Some("Compilation".into()),
            artist: Some(artist.into()),
            // The first track has no album-artist tag; a later declared
            // album artist must outrank its track artist for the album.
            album_artist: (index == 1).then(|| "Various Artists".into()),
            track_no: Some((index + 1) as u16),
            genres: vec![if index == 0 { "Classical" } else { "Rock" }.into()],
            ..Default::default()
        };
        seed_cached_tags(
            &library,
            &workspace.path(&format!("root/Various Artists/Compilation/0{}.mp3", index + 1)),
            tags,
            b"cached tagged compilation fixture",
        );
    }

    library.incremental_scan().unwrap();
    let album = library.list_albums(None, 1, 0).unwrap().0.remove(0);
    assert_eq!(album.artist_names, ["Various Artists"]);
    let performer = library.get_artist(&artist_identity_id("Performer One")).unwrap().unwrap();
    let mut primary = library.get_artist(&album.artist_id).unwrap().unwrap();
    primary.name = "VARIOUS ARTISTS".into();
    library.merge_album_artists(&album.id, &[primary.clone(), performer.clone()]).unwrap();
    library.merge_album_artists(&album.id, &[primary]).unwrap();
    let tracks = library.get_album_tracks(&album.id).unwrap();
    assert_eq!(tracks[0].artist_id, performer.id);
    assert_eq!(tracks[1].artist_id, artist_identity_id("Performer Two"));
    assert_eq!(tracks[0].genres, ["Classical"]);
    assert_eq!(tracks[1].genres, ["Rock"]);
    assert_eq!(library.list_tracks(Some("performer one"), 10, 0).unwrap().1, 1);
    assert_eq!(library.list_artist_albums(&performer.id).unwrap().len(), 1);
    assert_eq!(library.list_artists(None, 10, 0).unwrap().1, 3);
    workspace.write_audio("root/Other Artist/Other Album/Song.mp3");
    library.incremental_scan().unwrap();
    assert_eq!(library.get_album_tracks(&album.id).unwrap()[0].artist_id, performer.id);
    assert_eq!(library.list_artist_albums(&performer.id).unwrap().len(), 1);
}
