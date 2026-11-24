use super::*;

#[test]
fn headline_albums_do_not_repeat_in_other_credits() {
    use crate::storage::{encode_value, ALBUM_CREDITS_TABLE};

    for shared in [false, true] {
        let workspace = TestWorkspace::new("headline-other-credits");
        workspace.write_audio("root/Main/Album/01.mp3");
        let library = workspace.load_library(&[("", "root")]);
        let names = if shared { vec!["Main", "Partner"] } else { vec!["Main"] };
        seed_cached_tags(
            &library,
            &workspace.path("root/Main/Album/01.mp3"),
            metadata::TagInfo {
                album_artist: Some(names.join(" & ")),
                album_artists: names.iter().map(|name| (*name).into()).collect(),
                artist: Some("Main".into()),
                artists: vec!["Main".into()],
                title: Some("Song".into()),
                contributions: vec![
                    metadata::TagContribution {
                        name: "Main".into(),
                        role: "composer".into(),
                    },
                    metadata::TagContribution {
                        name: "Partner".into(),
                        role: "producer".into(),
                    },
                ],
                ..Default::default()
            },
            b"headline supporting roles fixture",
        );
        library.incremental_scan().unwrap();
        let album = library.list_albums(None, 1, 0).unwrap().0.remove(0);
        let mut credits = library.album_credits(&album.id).unwrap();
        credits
            .credits
            .extend(crate::credits::source_credits("Main", &["Main".into()], "producer", "local_tags").credits);
        let db = library.db();
        let write = db.begin_write().unwrap();
        write
            .open_table(ALBUM_CREDITS_TABLE)
            .unwrap()
            .insert(album.id.as_str(), encode_value(&credits).unwrap().as_slice())
            .unwrap();

        write.commit().unwrap();

        for name in &names {
            let releases = library.artist_release_relationships(&artist_identity_id(name)).unwrap();
            assert_eq!(releases.albums.len(), usize::from(!shared));
            assert_eq!(releases.collab_albums.len(), usize::from(shared));
            assert!(releases.appears_on.is_empty());
            assert!(releases.other_credits.is_empty(), "{name} is billed on the album");
        }

        if !shared {
            let partner = library.artist_release_relationships(&artist_identity_id("Partner")).unwrap();
            assert_eq!(partner.other_credits[0].album.id, album.id);
            assert_eq!(partner.other_credits[0].roles, ["producer"]);
        }

        assert!(library
            .album_credits(&album.id)
            .unwrap()
            .credits
            .iter()
            .any(|credit| credit.artist_id == artist_identity_id("Main") && credit.role == "producer"));
        let track = library.get_album_tracks(&album.id).unwrap().remove(0);
        assert!(library
            .track_credits(&track.id)
            .unwrap()
            .credits
            .iter()
            .any(|credit| credit.artist_id == artist_identity_id("Main") && credit.role == "composer"));
    }
}

#[test]
fn song_appearances_and_supporting_roles_do_not_become_joint_albums() {
    use crate::storage::{
        album_index_key, artist_name_key, encode_value, ALBUM_CREDITS_TABLE, ARTISTS_BY_NAME_TABLE, ARTISTS_TABLE, ARTIST_ALBUMS_TABLE,
    };

    let workspace = TestWorkspace::new("collaboration-role-union");
    workspace.write_audio("root/Main/Album/01.mp3");
    workspace.write_audio("root/Main/Album/02.mp3");
    let library = workspace.load_library(&[("", "root")]);
    for (number, featured) in [("01", true), ("02", false)] {
        seed_cached_tags(
            &library,
            &workspace.path(&format!("root/Main/Album/{number}.mp3")),
            metadata::TagInfo {
                album_artist: Some("Main".into()),
                artist: Some(if featured { "Main feat. Guest" } else { "Main" }.into()),
                artists: if featured {
                    vec!["Main".into(), "Guest".into()]
                } else {
                    vec!["Main".into()]
                },
                title: Some(if featured { "Guest Song" } else { "Solo Song" }.into()),
                track_no: number.parse().ok(),
                contributions: if featured {
                    vec![
                        metadata::TagContribution {
                            name: "Guest".into(),
                            role: "composer".into(),
                        },
                        metadata::TagContribution {
                            name: "Guest".into(),
                            role: "producer".into(),
                        },
                    ]
                } else {
                    Vec::new()
                },
                ..Default::default()
            },
            b"collaboration roles fixture",
        );
    }

    library.incremental_scan().unwrap();
    let album = library.list_albums(None, 1, 0).unwrap().0.remove(0);
    let mut credits = library.album_credits(&album.id).unwrap();
    for (name, role) in [("Guest", "arranger"), ("Album Producer", "producer")] {
        credits
            .credits
            .extend(crate::credits::source_credits(name, &[name.into()], role, "local_tags").credits);
    }

    let album_only = Artist {
        id: artist_identity_id("Album Producer"),
        name: "Album Producer".into(),
        genres: Vec::new(),
        summary: None,
        logo_ref: None,
        banner_ref: None,
    };
    let db = library.db();
    let write = db.begin_write().unwrap();

    {
        write
            .open_table(ALBUM_CREDITS_TABLE)
            .unwrap()
            .insert(album.id.as_str(), encode_value(&credits).unwrap().as_slice())
            .unwrap();
        write
            .open_table(ARTISTS_TABLE)
            .unwrap()
            .insert(album_only.id.as_str(), encode_value(&album_only).unwrap().as_slice())
            .unwrap();
        write
            .open_table(ARTISTS_BY_NAME_TABLE)
            .unwrap()
            .insert(artist_name_key(&album_only.name, &album_only.id).as_str(), album_only.id.as_bytes())
            .unwrap();
        write
            .open_table(ARTIST_ALBUMS_TABLE)
            .unwrap()
            .insert(album_index_key(&album_only.id, &album).as_str(), album.id.as_bytes())
            .unwrap();
    }

    write.commit().unwrap();

    let guest = library.artist_release_relationships(&artist_identity_id("Guest")).unwrap();
    assert!(guest.collab_albums.is_empty());
    assert_eq!(guest.appears_on[0].track_titles, ["Guest Song"]);
    assert_eq!(guest.appears_on[0].roles, ["featured_artist"]);
    assert_eq!(guest.other_credits[0].roles, ["arranger", "composer", "producer"]);
    let producer = library.artist_release_relationships(&album_only.id).unwrap();
    assert!(producer.albums.is_empty());
    assert!(producer.collab_albums.is_empty());
    assert!(producer.other_credits[0].track_ids.is_empty());
    assert_eq!(producer.other_credits[0].roles, ["producer"]);
}

#[test]
fn artist_browse_separates_joint_albums_song_guests_and_explicit_roles() {
    let workspace = TestWorkspace::new("artist-collaborations");
    for file in ["Joint/01", "Solo/01", "Solo/02"] {
        workspace.write_audio(&format!("root/Artist A/{file}.mp3"));
    }

    let library = workspace.load_library(&[("", "root")]);
    for (folder, number, title, album_display, album_names, display, names, composer) in [
        (
            "Joint",
            "01",
            "Duet",
            "Artist A & Artist B",
            vec!["Artist A", "Artist B"],
            "Artist A & Artist B",
            vec!["Artist A", "Artist B"],
            false,
        ),
        (
            "Solo",
            "01",
            "Guest Song",
            "Artist A",
            vec!["Artist A"],
            "Artist A feat. Guest",
            vec!["Artist A", "Guest"],
            true,
        ),
        (
            "Solo",
            "02",
            "Solo Song",
            "Artist A",
            vec!["Artist A"],
            "Artist A",
            vec!["Artist A"],
            false,
        ),
    ] {
        seed_cached_tags(
            &library,
            &workspace.path(&format!("root/Artist A/{folder}/{number}.mp3")),
            metadata::TagInfo {
                album: Some(folder.into()),
                title: Some(title.into()),
                album_artist: Some(album_display.into()),
                album_artists: album_names.into_iter().map(str::to_owned).collect(),
                artist: Some(display.into()),
                artists: names.into_iter().map(str::to_owned).collect(),
                track_no: number.parse().ok(),
                contributions: if composer {
                    vec![metadata::TagContribution {
                        name: "Composer".into(),
                        role: "composer".into(),
                    }]
                } else {
                    Vec::new()
                },
                ..Default::default()
            },
            b"cached collaboration fixture",
        );
    }

    library.incremental_scan().unwrap();
    let artist_a = artist_identity_id("Artist A");
    let artist_b = artist_identity_id("Artist B");
    let guest = artist_identity_id("Guest");
    let composer = artist_identity_id("Composer");
    let (browse, total) = library.list_artists_for_browse(None, 20, 0, false).unwrap();
    assert_eq!(total, 3);
    assert_eq!(
        browse.iter().map(|artist| artist.name.as_str()).collect::<Vec<_>>(),
        ["Artist A", "Artist B", "Guest"]
    );
    assert_eq!(library.list_artists_for_browse(None, 20, 0, true).unwrap().1, 4);
    assert_eq!(library.list_artists_for_browse(Some("guest"), 20, 0, false).unwrap().0[0].id, guest);
    assert_eq!(library.list_artists_for_browse(None, 1, 1, false).unwrap().0[0].id, artist_b);
    let joint = library.artist_release_relationships(&artist_b).unwrap();
    assert!(joint.albums.is_empty());
    assert_eq!(joint.collab_albums.len(), 1);
    assert_eq!(joint.collab_albums[0].album.title, "Joint");
    assert!(joint.appears_on.is_empty());
    let credits = library.album_credits(&joint.collab_albums[0].album.id).unwrap();
    assert_eq!(credits.display_name, "Artist A & Artist B");
    assert_eq!(credits.credits[0].join_phrase, " & ");
    let appearance = library.artist_release_relationships(&guest).unwrap();
    assert!(appearance.albums.is_empty());
    assert_eq!(appearance.appears_on.len(), 1);
    assert_eq!(appearance.appears_on[0].track_titles, ["Guest Song"]);
    assert_eq!(appearance.appears_on[0].roles, ["featured_artist"]);
    assert!(appearance.collab_albums.is_empty());
    let role = library.artist_release_relationships(&composer).unwrap();
    assert!(role.albums.is_empty());
    assert!(role.appears_on.is_empty());
    assert_eq!(role.other_credits[0].track_titles, ["Guest Song"]);
    assert_eq!(role.other_credits[0].roles, ["composer"]);
    assert!(role.collab_albums.is_empty());
    assert!(!library.billed_artist_ids().unwrap().contains(&composer));
    assert_eq!(library.list_artists_for_browse(Some("composer"), 20, 0, false).unwrap().1, 0);
    assert_eq!(library.list_artists_for_browse(None, 1, 2, false).unwrap().0[0].id, guest);
    let counts = library
        .headline_album_counts(&[artist_a.clone(), artist_b.clone(), guest.clone(), composer])
        .unwrap();
    assert_eq!(counts[&artist_a], 2);
    assert_eq!(counts[&artist_b], 1);
    assert_eq!(counts[&guest], 0);
    let guest_track = &appearance.appears_on[0].track_ids[0];
    assert_eq!(library.list_tracks(Some("Guest"), 20, 0).unwrap().1, 1);
    assert_eq!(library.list_tracks(Some("Composer"), 20, 0).unwrap().1, 0);
    assert_eq!(library.track_artist_ids(guest_track).unwrap(), [artist_a.clone(), guest.clone()]);
    let primary = library.get_artist(&artist_a).unwrap().unwrap();
    let guest_artist = library.get_artist(&guest).unwrap().unwrap();
    library
        .merge_album_artists(&appearance.appears_on[0].album.id, &[primary.clone(), guest_artist])
        .unwrap();
    assert_eq!(
        library.get_album(&appearance.appears_on[0].album.id).unwrap().unwrap().all_artist_ids(),
        &[artist_a.clone()]
    );
    library.merge_album_artists(&joint.collab_albums[0].album.id, &[primary]).unwrap();
    assert_eq!(
        library.get_album(&joint.collab_albums[0].album.id).unwrap().unwrap().all_artist_ids(),
        &[artist_a, artist_b]
    );
    assert!(library.get_artist(&artist_identity_id("Artist A & Artist B")).unwrap().is_none());
    workspace.write_audio("root/Unrelated/New/Song.mp3");
    library.incremental_scan().unwrap();
    assert_eq!(
        library.artist_release_relationships(&guest).unwrap().appears_on[0].track_ids,
        appearance.appears_on[0].track_ids
    );
    assert_eq!(
        library
            .artist_release_relationships(&artist_identity_id("Composer"))
            .unwrap()
            .other_credits[0]
            .roles,
        ["composer"]
    );
}

#[test]
fn songs_with_the_same_primary_artist_and_different_guests_are_distinct() {
    let workspace = TestWorkspace::new("guest-track-identity");
    for root in ["root-a", "root-b"] {
        workspace.write_audio(&format!("{root}/Artist/Album/Song.mp3"));
    }

    let library = workspace.load_library(&[("", "root-a"), ("b", "root-b")]);
    for (root, guest) in [("root-a", "Guest One"), ("root-b", "Guest Two")] {
        seed_cached_tags(
            &library,
            &workspace.path(&format!("{root}/Artist/Album/Song.mp3")),
            metadata::TagInfo {
                album: Some("Album".into()),
                album_artist: Some("Artist".into()),
                title: Some("Song".into()),
                artist: Some(format!("Artist feat. {guest}")),
                artists: vec!["Artist".into(), guest.into()],
                track_no: Some(1),
                duration_ms: Some(180_000),
                ..Default::default()
            },
            b"cached guest version fixture",
        );
    }

    library.incremental_scan().unwrap();
    assert_eq!(library.stats().unwrap().albums, 1);
    assert_eq!(library.stats().unwrap().tracks, 2);
    for guest in ["Guest One", "Guest Two"] {
        assert_eq!(
            library.artist_release_relationships(&artist_identity_id(guest)).unwrap().appears_on[0]
                .track_ids
                .len(),
            1
        );
    }
}

#[test]
fn policy_upgrade_and_force_scan_recover_structured_credits_from_real_flac_tags() {
    use redb::{ReadableTable, TableDefinition};

    let workspace = TestWorkspace::new("structured-credit-upgrade");
    let path = workspace.path("root/Folders/Album/Song.flac");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        &path,
        tagged_flac(&[
            "ALBUM=Joint",
            "ALBUMARTIST=Artist A & Artist B",
            "ALBUMARTISTS=Artist A",
            "ALBUMARTISTS=Artist B",
            "TITLE=Song",
            "ARTIST=Artist A feat. Guest",
            "ARTISTS=Artist A",
            "ARTISTS=Guest",
            "PERFORMER=Soloist (violin)",
        ]),
    )
    .unwrap();
    let library = workspace.load_library(&[("", "root")]);
    let album = library.list_albums(None, 1, 0).unwrap().0.remove(0);
    let before = library.get_album_tracks(&album.id).unwrap().remove(0);
    assert_eq!(library.stats().unwrap().artists, 4);
    let db = library.db();
    let write = db.begin_write().unwrap();

    {
        write
            .open_table(crate::storage::META_TABLE)
            .unwrap()
            .insert("external_metadata_identity_policy", &[2u8][..])
            .unwrap();
        write.delete_table(crate::storage::ALBUM_CREDITS_TABLE).unwrap();
        write.delete_table(crate::storage::TRACK_CREDITS_TABLE).unwrap();
        let fingerprint = fs::metadata(&path).unwrap();
        let wrong_tags = metadata::TagInfo {
            artist: Some("Wrong Flattened Artist".into()),
            ..Default::default()
        };
        let value = bincode::serialize(&(fingerprint.len(), fingerprint.modified().ok(), wrong_tags)).unwrap();
        write
            .open_table(TableDefinition::<&str, &[u8]>::new("file_tags_v2"))
            .unwrap()
            .insert(path.to_string_lossy().as_ref(), value.as_slice())
            .unwrap();
        // A policy upgrade reparses even an unchanged file and discards any
        // cache produced before independent credits were available.
        write.delete_table(TableDefinition::<&str, &[u8]>::new("file_tags_v5")).unwrap();
    }

    write.commit().unwrap();

    let (recovered, scanned) = Library::load_or_scan_with_db(vec![LibraryRoot::new("".into(), workspace.path("root"))], db).unwrap();
    assert!(scanned);
    assert_eq!(recovered.album_credits(&album.id).unwrap().credits.len(), 2);
    assert_eq!(
        recovered.track_artist_ids(&before.id).unwrap(),
        [artist_identity_id("Artist A"), artist_identity_id("Guest")]
    );
    assert_eq!(
        recovered
            .artist_release_relationships(&artist_identity_id("Soloist"))
            .unwrap()
            .other_credits[0]
            .roles,
        ["violin"]
    );
    assert!(recovered
        .db()
        .begin_read()
        .unwrap()
        .open_table(TableDefinition::<&str, &[u8]>::new("file_tags_v2"))
        .is_err());
    recovered.rescan().unwrap();
    assert_eq!(recovered.get_album_tracks(&album.id).unwrap()[0].id, before.id);
    assert_eq!(
        recovered.artist_release_relationships(&artist_identity_id("Guest")).unwrap().appears_on[0].track_ids,
        [before.id]
    );
    assert_eq!(recovered.list_artists_for_browse(None, 20, 0, false).unwrap().1, 3);
    let read = recovered.db();
    let read = read.begin_read().unwrap();
    assert_eq!(read.open_table(crate::storage::ALBUM_CREDITS_TABLE).unwrap().len().unwrap(), 1);
}
