use super::*;

fn write_backup_track(workspace: &TestWorkspace, path: &str) {
    workspace.write_audio(path);
    fs::write(
        workspace.path(path),
        tagged_flac(&[
            "TITLE=One",
            "ALBUM=Portable Release",
            "ALBUMARTIST=Portable Artist",
            "ARTIST=Portable Artist",
            "TRACKNUMBER=1",
            "DATE=2024",
        ]),
    )
    .unwrap();
}

fn enriched_backup(workspace: &TestWorkspace) -> (Library, Vec<crate::backup::CatalogBackup>) {
    write_backup_track(workspace, "old/Portable Artist/Portable Release/One.flac");
    let library = workspace.load_library(&[("old-root", "old")]);
    let album = library.list_albums(None, 10, 0).unwrap().0.remove(0);
    library
        .update_album_enrichment(&album.id, Some("Saved release description".into()), &["Jazz".into()], false)
        .unwrap();
    library
        .update_artist_enrichment(&album.artist_id, Some("Saved biography".into()), &["Jazz".into()], None, None, false)
        .unwrap();
    library
        .set_album_source_identity(
            &album.id,
            &crate::AlbumSourceIdentity {
                schema_version: 1,
                context_fingerprint: "backup-test-source-context".into(),
                musicbrainz_release_id: "11111111-1111-4111-8111-111111111111".into(),
                musicbrainz_release_group_id: "22222222-2222-4222-8222-222222222222".into(),
                canonical_title: "Portable Release".into(),
                artist_names: vec!["Portable Artist".into()],
                artist_ids: vec!["33333333-3333-4333-8333-333333333333".into()],
                verified_at_ms: 123,
                evidence: "Verified test programme".into(),
            },
        )
        .unwrap();
    let backup = library.export_metadata().unwrap();
    (library, backup)
}

#[test]
fn metadata_backup_matches_renamed_paths_and_root_ids_without_replacing_local_fields() {
    let source = TestWorkspace::new("backup-source");
    let (old, backup) = enriched_backup(&source);
    let target = TestWorkspace::new("backup-moved");
    write_backup_track(&target, "new/renamed artist/renamed folder/renamed file.flac");
    let library = target.load_library(&[("new-root", "new")]);
    let album = library.list_albums(None, 10, 0).unwrap().0.remove(0);
    let original_id = old.list_albums(None, 10, 0).unwrap().0.remove(0).id;
    assert_ne!(album.id, original_id);
    let preview = library.preview_metadata(&backup).unwrap();
    let before_metadata = library.metadata_revision();
    let before_ordering = library.browse_revision();
    let before_summaries = library.artist_browse_page(10, 0).unwrap().0;
    assert!(!before_summaries[0].genres.contains(&"Jazz".to_owned()));
    assert_eq!(preview.matched_albums, 1);
    assert!(library.get_album(&album.id).unwrap().unwrap().summary.is_none());
    assert_eq!(library.export_metadata().unwrap().len(), 1, "preview must not retain the upload");
    let report = library.restore_metadata(&backup).unwrap();
    assert_eq!(report.updated_albums, 1);
    assert_eq!(report.updated_artists, 1);
    assert_ne!(library.metadata_revision(), before_metadata);
    assert_eq!(library.browse_revision(), before_ordering);
    assert!(library.artist_browse_page(10, 0).unwrap().0[0].genres.contains(&"Jazz".to_owned()));
    let restored = library.get_album(&album.id).unwrap().unwrap();
    assert_eq!(restored.summary.as_deref(), Some("Saved release description"));
    assert_eq!(restored.folder_relpath, album.folder_relpath);
    assert_eq!(library.album_metadata_stats().unwrap().completed, 1);
    assert_eq!(
        library.get_artist(&album.artist_id).unwrap().unwrap().summary.as_deref(),
        Some("Saved biography")
    );
    assert!(library
        .get_album_source_identity(&album.id, "backup-test-source-context")
        .unwrap()
        .is_some());
    assert!(library.get_album_source_identity(&album.id, "changed-source-context").unwrap().is_none());
    assert_eq!(library.restore_metadata(&backup).unwrap().updated_albums, 0);
    assert_eq!(library.export_metadata().unwrap().len(), 2, "repeated uploads are deduplicated");
    library
        .update_album_enrichment(&album.id, Some("New local description".into()), &["Rock".into()], true)
        .unwrap();
    library.restore_metadata(&backup).unwrap();
    assert_eq!(
        library.get_album(&album.id).unwrap().unwrap().summary.as_deref(),
        Some("New local description")
    );
    assert_eq!(library.get_album(&album.id).unwrap().unwrap().genres, ["Rock"]);
}

#[test]
fn metadata_backup_retains_missing_music_across_restart_export_and_later_scan() {
    let source = TestWorkspace::new("backup-missing-source");
    let (_old, backup) = enriched_backup(&source);
    let target = TestWorkspace::new("backup-missing-target");
    target.write_audio("new/Unrelated/Other/Two.mp3");
    let library = target.load_library(&[("new-root", "new")]);
    let report = library.restore_metadata(&backup).unwrap();
    assert_eq!(report.unmatched_albums, 1);
    assert_eq!(report.unmatched_artists, 1);
    assert_eq!(report.library_albums_without_backup, 1);
    assert_eq!(library.stats().unwrap().albums, 1, "unmatched records are never ghost albums");
    assert_eq!(
        library.export_metadata().unwrap()[1].albums[0].metadata.summary.as_deref(),
        Some("Saved release description")
    );
    drop(library);
    let library = target.load_library(&[("new-root", "new")]);
    write_backup_track(&target, "new/moved/Returned/One.flac");
    library.incremental_scan().unwrap();
    let restored = library
        .list_albums(None, 10, 0)
        .unwrap()
        .0
        .into_iter()
        .find(|album| album.title == "Portable Release")
        .unwrap();
    assert_eq!(restored.summary.as_deref(), Some("Saved release description"));
    assert_eq!(restored.genres, ["Jazz"]);
    assert!(library
        .get_album_source_identity(&restored.id, "backup-test-source-context")
        .unwrap()
        .is_some());
    assert_eq!(library.album_metadata_stats().unwrap().completed, 1);
    // A future export carries unresolved imports too, enabling another redeploy.
    assert!(library.export_metadata().unwrap().len() >= 2);
    fs::remove_file(target.path("new/moved/Returned/One.flac")).unwrap();
    library.incremental_scan().unwrap();
    write_backup_track(&target, "new/moved/Returned/One.flac");
    library.incremental_scan().unwrap();
    assert!(library
        .list_albums(None, 10, 0)
        .unwrap()
        .0
        .iter()
        .any(|album| album.summary.as_deref() == Some("Saved release description")));
    library.scan_with_progress(true, None, &|_| {}).unwrap();
    assert!(library.export_metadata().unwrap().len() >= 2, "root/schema rebuilds retain imports");
    assert!(library
        .list_albums(None, 10, 0)
        .unwrap()
        .0
        .iter()
        .any(|album| album.summary.as_deref() == Some("Saved release description")));
    library.rescan().unwrap();
    assert_eq!(library.export_metadata().unwrap().len(), 1, "explicit reindex clears retained imports");
}

#[test]
fn metadata_backup_rejects_same_path_with_changed_release_or_tracklist() {
    let source = TestWorkspace::new("backup-identity");
    let (library, mut backup) = enriched_backup(&source);
    let album = library.list_albums(None, 10, 0).unwrap().0.remove(0);
    backup[0].albums[0].tracks[0].track.title = "A different song".into();
    assert_eq!(library.preview_metadata(&backup).unwrap().unmatched_albums, 1);
    backup[0].albums[0].tracks[0].track.title = "One".into();
    backup[0].albums[0].source.year = Some(2001);
    assert_eq!(library.preview_metadata(&backup).unwrap().unmatched_albums, 1);
    assert_eq!(
        library.get_album(&album.id).unwrap().unwrap().summary.as_deref(),
        Some("Saved release description")
    );
}

#[test]
fn metadata_backup_keeps_ambiguous_editions_unattached() {
    let source = TestWorkspace::new("backup-ambiguous-source");
    let (_old, mut backup) = enriched_backup(&source);
    let target = TestWorkspace::new("backup-ambiguous-target");
    write_backup_track(&target, "new/artist/release/One.flac");
    let library = target.load_library(&[("new-root", "new")]);
    let mut album = library.list_albums(None, 10, 0).unwrap().0.remove(0);
    let mut track = library.get_album_tracks(&album.id).unwrap().remove(0);
    album.id = "other-edition".into();
    album.folder_relpath = "new-root::artist/other release".into();
    track.id = "other-track".into();
    track.album_id = album.id.clone();
    let db = library.db();
    let write = db.begin_write().unwrap();
    write
        .open_table(crate::storage::ALBUMS_TABLE)
        .unwrap()
        .insert(album.id.as_str(), crate::storage::encode_value(&album).unwrap().as_slice())
        .unwrap();
    write
        .open_table(crate::storage::TRACKS_TABLE)
        .unwrap()
        .insert(track.id.as_str(), crate::storage::encode_value(&track).unwrap().as_slice())
        .unwrap();

    write.commit().unwrap();

    backup[0].albums[0].source.folder_relpath = "old-root::no current path hint".into();
    let report = library.restore_metadata(&backup).unwrap();
    assert_eq!(report.ambiguous_albums, 1);
    assert_eq!(report.matched_albums, 0);
    assert!(library.get_album(&album.id).unwrap().unwrap().summary.is_none());
}

#[test]
fn metadata_backup_restores_verified_credit_repairs_through_the_regular_catalog_builder() {
    let source = TestWorkspace::new("backup-credit-source");
    let target = TestWorkspace::new("backup-credit-target");
    let tags = tagged_flac(&["TITLE=Song", "ALBUM=Album", "ARTIST=Earth, Wind, Fire", "ALBUMARTIST=Earth, Wind, Fire"]);
    for (workspace, path) in [(&source, "root/Old/Album/Song.flac"), (&target, "root/New/Album/Song.flac")] {
        workspace.write_audio(path);
        fs::write(workspace.path(path), &tags).unwrap();
    }

    let old = source.load_library(&[("old", "root")]);
    let album = old.list_albums(None, 1, 0).unwrap().0.remove(0);
    assert!(old
        .resolve_album_display_credit(
            &album.id,
            &[ArtistCredit {
                artist_id: "verified-provider-group-id".into(),
                name: "Earth, Wind & Fire".into(),
                credited_name: "Earth, Wind, Fire".into(),
                role: "album_artist".into(),
                join_phrase: String::new(),
                source: "musicbrainz".into(),
            }]
        )
        .unwrap());
    let album = old.get_album(&album.id).unwrap().unwrap();
    old.update_album_enrichment(&album.id, Some("Verified release".into()), &["Soul".into()], false)
        .unwrap();
    old.update_artist_enrichment(&album.artist_id, Some("Verified group biography".into()), &[], None, None, false)
        .unwrap();
    let backup = old.export_metadata().unwrap();
    let library = target.load_library(&[("new", "root")]);
    let report = library.restore_metadata(&backup).unwrap();
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    assert_eq!(report.restored_credit_resolutions, 1);
    assert_eq!(report.matched_albums, 1);
    assert_eq!(report.matched_artists, 1);
    let restored = library.list_albums(None, 1, 0).unwrap().0.remove(0);
    assert_eq!(restored.artist_names, ["Earth, Wind & Fire"]);
    assert_eq!(restored.summary.as_deref(), Some("Verified release"));
    assert_eq!(
        library.get_artist(&restored.artist_id).unwrap().unwrap().summary.as_deref(),
        Some("Verified group biography")
    );
    assert_eq!(library.restore_metadata(&backup).unwrap().restored_credit_resolutions, 0);
}

fn saved_vectors(file_stamp: u32, seed: i8) -> crate::StoredTrackVectors {
    crate::StoredTrackVectors {
        model: 1,
        file_stamp,
        record: crate::TrackVectorRecord::Vectors {
            opening: [seed; crate::TRACK_VECTOR_LENGTH],
            body: std::array::from_fn(|index| if index % 2 == 0 { -127 } else { 127 }),
        },
    }
}

/// The backup as its file carries it, so the hex encoding is part of every assertion.
fn through_json(backup: &[crate::backup::CatalogBackup]) -> Vec<crate::backup::CatalogBackup> {
    serde_json::from_slice(&serde_json::to_vec(backup).unwrap()).unwrap()
}

#[test]
fn metadata_backup_restores_vibe_vectors_to_the_same_file_without_replacing_current_ones() {
    let source = TestWorkspace::new("backup-vectors-source");
    write_backup_track(&source, "old/Portable Artist/Portable Release/One.flac");
    let old = source.load_library(&[("old-root", "old")]);
    let entry = old.track_vector_entries().unwrap().remove(0);
    let saved = saved_vectors(crate::file_stamp(entry.file_size), -3);
    old.put_track_vectors(&[(entry.track_id.clone(), saved.clone())]).unwrap();
    let backup = through_json(&old.export_metadata().unwrap());
    assert_eq!(backup[0].albums[0].tracks[0].vibe_vectors.as_ref(), Some(&saved));

    let target = TestWorkspace::new("backup-vectors-moved");
    write_backup_track(&target, "new/renamed artist/renamed folder/renamed file.flac");
    let library = target.load_library(&[("new-root", "new")]);
    let track_id = library.track_vector_entries().unwrap().remove(0).track_id;
    assert_eq!(library.preview_metadata(&backup).unwrap().restored_track_vectors, 1);
    assert_eq!(library.track_vectors(&track_id).unwrap(), None, "preview must not write vectors");
    assert_eq!(library.restore_metadata(&backup).unwrap().restored_track_vectors, 1);
    assert_eq!(library.track_vectors(&track_id).unwrap(), Some(saved.clone()));
    assert_eq!(library.restore_metadata(&backup).unwrap().restored_track_vectors, 0);

    // The track's own row for its current file wins over the backup.
    let own = saved_vectors(saved.file_stamp, 9);
    library.put_track_vectors(&[(track_id.clone(), own.clone())]).unwrap();
    assert_eq!(library.restore_metadata(&backup).unwrap().restored_track_vectors, 0);
    assert_eq!(library.track_vectors(&track_id).unwrap(), Some(own));

    // Vectors saved for a file of another size are never applied.
    let other = TestWorkspace::new("backup-vectors-other-file");
    write_backup_track(&other, "new/One.flac");
    let fresh = other.load_library(&[("new-root", "new")]);
    let mut changed = backup.clone();
    changed[0].albums[0].tracks[0].vibe_vectors.as_mut().unwrap().file_stamp ^= 1;
    assert_eq!(fresh.restore_metadata(&changed).unwrap().restored_track_vectors, 0);
    assert_eq!(fresh.track_vectors(&fresh.track_vector_entries().unwrap()[0].track_id).unwrap(), None);
}

#[test]
fn metadata_backup_leaves_out_unreadable_and_stale_vectors_and_tolerates_damaged_ones() {
    let workspace = TestWorkspace::new("backup-vectors-excluded");
    write_backup_track(&workspace, "music/Portable Artist/Portable Release/One.flac");
    let library = workspace.load_library(&[("root", "music")]);
    let entry = library.track_vector_entries().unwrap().remove(0);
    let stamp = crate::file_stamp(entry.file_size);
    let exported = |row: crate::StoredTrackVectors| {
        library.put_track_vectors(&[(entry.track_id.clone(), row)]).unwrap();
        through_json(&library.export_metadata().unwrap())[0].albums[0].tracks[0]
            .vibe_vectors
            .clone()
    };
    let unreadable = crate::StoredTrackVectors {
        model: 1,
        file_stamp: stamp,
        record: crate::TrackVectorRecord::Unreadable,
    };
    assert_eq!(exported(unreadable), None);
    assert_eq!(exported(saved_vectors(stamp ^ 1, 4)), None);
    assert!(exported(saved_vectors(stamp, 4)).is_some());

    let mut value = serde_json::to_value(library.export_metadata().unwrap()).unwrap();
    value[0]["albums"][0]["tracks"][0]["vibe_vectors"] = "not hex".into();
    let damaged: Vec<crate::backup::CatalogBackup> = serde_json::from_value(value.clone()).unwrap();
    assert!(damaged[0].albums[0].tracks[0].vibe_vectors.is_none());
    value[0]["albums"][0]["tracks"][0].as_object_mut().unwrap().remove("vibe_vectors");
    let older: Vec<crate::backup::CatalogBackup> = serde_json::from_value(value).unwrap();
    assert!(older[0].albums[0].tracks[0].vibe_vectors.is_none(), "backups made before VIBE still read");
}
