use super::store::{MAX_PLAYLISTS_PER_USER, MAX_PLAYLIST_TRACKS, MAX_PLAYLIST_TRACK_ID_BYTES};
use super::*;

struct TestDb {
    path: std::path::PathBuf,
}

impl Drop for TestDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn test_store() -> (UserDataStore, TestDb) {
    let path = std::env::temp_dir().join(format!("phonolite_user_data_{}.redb", Uuid::new_v4()));
    let db = Arc::new(open_or_create_db(&path).unwrap());
    let store = UserDataStore::new(db);
    store.init_tables().unwrap();
    (store, TestDb { path })
}

#[test]
fn playlists_enforce_account_and_content_limits_before_committing() {
    let (store, _db) = test_store();
    let oversized_ids = (0..=MAX_PLAYLIST_TRACKS).map(|index| format!("track-{index}")).collect();
    assert!(matches!(
        store.create_playlist("alice", "Too large".into(), None, oversized_ids),
        Err(UserDataError::Invalid(_))
    ));
    assert_eq!(store.collection_revision("alice").unwrap(), 0);
    assert!(matches!(
        store.create_playlist("alice", "Still too large".into(), None, vec!["x".repeat(80); 4000]),
        Err(UserDataError::Invalid(_))
    ));
    assert_eq!(store.collection_revision("alice").unwrap(), 0);

    let playlist = store.create_playlist("alice", "Mix".into(), None, vec![]).unwrap();
    assert!(matches!(
        store.change_playlist_tracks("alice", &playlist.id, vec!["x".repeat(MAX_PLAYLIST_TRACK_ID_BYTES + 1)], true),
        Err(UserDataError::Invalid(_))
    ));
    assert!(store.get_playlist("alice", &playlist.id).unwrap().unwrap().track_ids.is_empty());

    for index in 1..MAX_PLAYLISTS_PER_USER {
        store.create_playlist("alice", format!("Mix {index}"), None, vec![]).unwrap();
    }
    assert!(matches!(
        store.create_playlist("alice", "One more".into(), None, vec![]),
        Err(UserDataError::Invalid(_))
    ));
    assert!(store.create_playlist("bob", "Bob's mix".into(), None, vec![]).is_ok());
}

#[test]
fn collection_revisions_notify_all_owner_sessions_after_commit_and_coalesce_batches() {
    let (store, _db) = test_store();
    let mut first = store.subscribe_collections("alice");
    let mut second = store.subscribe_collections("alice");
    let mut other = store.subscribe_collections("bob");
    store.add_like("alice", "a").unwrap();
    assert_eq!(first.receiver.try_recv().unwrap(), 1);
    assert_eq!(second.receiver.try_recv().unwrap(), 1);
    assert!(matches!(other.receiver.try_recv(), Err(broadcast::error::TryRecvError::Empty)));
    assert_eq!(store.collection_snapshot("alice").unwrap().likes[0].track_id, "a");
    store.add_like("alice", "a").unwrap();
    assert_eq!(store.collection_revision("alice").unwrap(), 1);
    assert!(matches!(first.receiver.try_recv(), Err(broadcast::error::TryRecvError::Empty)));
    store
        .set_like_states("alice", vec![("a".into(), false, None), ("b".into(), true, None)])
        .unwrap();
    assert_eq!(first.receiver.try_recv().unwrap(), 2);
    assert!(matches!(first.receiver.try_recv(), Err(broadcast::error::TryRecvError::Empty)));
    let snapshot = store.collection_snapshot("alice").unwrap();
    assert_eq!(snapshot.revision, 2);
    assert!(!snapshot.likes.iter().find(|state| state.track_id == "a").unwrap().liked);
    assert!(store.collection_snapshot("bob").unwrap().likes.is_empty());
}

#[test]
fn concurrent_atomic_playlist_additions_preserve_both_clients_and_retry_is_a_noop() {
    let (store, _db) = test_store();
    let playlist = store.create_playlist("alice", "Mix".into(), None, vec!["original".into()]).unwrap();
    let barrier = Arc::new(std::sync::Barrier::new(3));
    let writers: Vec<_> = ["first", "second"]
        .into_iter()
        .map(|id| {
            let store = store.clone();
            let playlist_id = playlist.id.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                store.change_playlist_tracks("alice", &playlist_id, vec![id.into()], true).unwrap();
            })
        })
        .collect();
    barrier.wait();
    for writer in writers {
        writer.join().unwrap();
    }

    let tracks = store.get_playlist("alice", &playlist.id).unwrap().unwrap().track_ids;
    assert_eq!(tracks.len(), 3);
    assert!(tracks.contains(&"first".to_owned()));
    assert!(tracks.contains(&"second".to_owned()));
    let revision = store.collection_revision("alice").unwrap();
    store
        .change_playlist_tracks("alice", &playlist.id, vec!["first".into(), "second".into()], true)
        .unwrap();
    assert_eq!(store.collection_revision("alice").unwrap(), revision);
    store.change_playlist_tracks("alice", &playlist.id, vec!["first".into()], false).unwrap();
    store.change_playlist_tracks("alice", &playlist.id, vec!["first".into()], false).unwrap();
    assert_eq!(store.collection_revision("alice").unwrap(), revision + 1);
}

#[test]
fn checked_replacement_rejects_missing_and_stale_versions_without_partial_updates() {
    let (store, _db) = test_store();
    let playlist = store.create_playlist("alice", "Original".into(), None, vec!["a".into()]).unwrap();
    assert!(matches!(
        store.update_playlist_checked("alice", &playlist.id, Some("Changed".into()), None, Some(vec![]), None),
        Err(UserDataError::PreconditionRequired)
    ));
    store.change_playlist_tracks("alice", &playlist.id, vec!["b".into()], true).unwrap();
    assert!(matches!(
        store.update_playlist_checked("alice", &playlist.id, Some("Changed".into()), None, Some(vec![]), Some(1)),
        Err(UserDataError::PlaylistConflict)
    ));
    let current = store.versioned_playlist("alice", &playlist.id).unwrap().unwrap();
    assert_eq!(current.revision, 2);
    assert_eq!(current.playlist.name, "Original");
    assert_eq!(current.playlist.track_ids, ["a", "b"]);
    store
        .update_playlist_checked("alice", &playlist.id, None, None, Some(vec!["b".into(), "a".into()]), Some(2))
        .unwrap();
    assert_eq!(store.collection_revision("alice").unwrap(), 3);
    assert!(store
        .update_playlist_checked("bob", &playlist.id, None, None, Some(vec![]), None)
        .unwrap()
        .is_none());
    assert_eq!(store.collection_revision("bob").unwrap(), 0);
}

#[test]
fn snapshots_never_pair_a_partial_like_batch_with_its_revision() {
    let (store, _db) = test_store();
    let writer_store = store.clone();
    let writer = std::thread::spawn(move || {
        for index in 0..20 {
            writer_store
                .set_like_states("alice", vec![(format!("{index}-a"), true, None), (format!("{index}-b"), true, None)])
                .unwrap();
        }
    });
    while !writer.is_finished() {
        let snapshot = store.collection_snapshot("alice").unwrap();
        assert_eq!(snapshot.likes.len() as u64, snapshot.revision * 2);
    }

    writer.join().unwrap();
    assert_eq!(store.collection_snapshot("alice").unwrap().likes.len(), 40);
}

#[test]
fn collection_revisions_survive_reopen_and_legacy_playlist_bytes_stay_compatible() {
    let (store, db) = test_store();
    let legacy = LegacyPlaylist {
        id: "legacy".into(),
        name: "Existing".into(),
        track_ids: vec!["a".into()],
    };
    let bytes = encode_value(&legacy).unwrap();
    let txn = ::library::begin_write(&store.db).unwrap();
    txn.open_table(PLAYLISTS_TABLE)
        .unwrap()
        .insert(user_key("alice", "legacy").as_str(), bytes.as_slice())
        .unwrap();

    txn.commit().unwrap();

    let snapshot = store.collection_snapshot("alice").unwrap();
    assert_eq!(snapshot.revision, 0);
    assert_eq!(snapshot.playlists[0].revision, 0);
    assert_eq!(snapshot.playlists[0].playlist.name, "Existing");
    store
        .update_playlist_checked("alice", "legacy", None, None, Some(vec!["b".into()]), Some(0))
        .unwrap();
    store.add_like("alice", "b").unwrap();
    drop(store);
    let store = UserDataStore::new(Arc::new(open_or_create_db(&db.path).unwrap()));
    store.init_tables().unwrap();
    let snapshot = store.collection_snapshot("alice").unwrap();
    assert_eq!(snapshot.revision, 2);
    assert_eq!(snapshot.playlists[0].revision, 1);
    assert_eq!(snapshot.playlists[0].playlist.track_ids, ["b"]);
}

#[test]
fn lagged_and_reconnected_consumers_recover_from_authoritative_snapshot() {
    let (store, _db) = test_store();
    let mut subscription = store.subscribe_collections("alice");
    for index in 0..70 {
        store.add_like("alice", &format!("track-{index}")).unwrap();
    }

    assert!(matches!(subscription.receiver.try_recv(), Err(broadcast::error::TryRecvError::Lagged(_))));
    drop(subscription);
    store.remove_like("alice", "track-0").unwrap();
    let _subscription = store.subscribe_collections("alice");
    let snapshot = store.collection_snapshot("alice").unwrap();
    assert_eq!(snapshot.revision, 71);
    assert_eq!(snapshot.likes.iter().filter(|state| state.liked).count(), 69);
}

#[test]
fn cover_and_delete_changes_advance_revisions_and_noops_do_not() {
    let (store, _db) = test_store();
    let playlist = store.create_playlist("alice", "Mix".into(), None, vec![]).unwrap();
    store.clear_playlist_image("alice", &playlist.id).unwrap();
    assert_eq!(store.collection_revision("alice").unwrap(), 1);
    store.set_playlist_image("alice", &playlist.id, "image/png".into(), vec![1]).unwrap();
    assert_eq!(store.versioned_playlist("alice", &playlist.id).unwrap().unwrap().revision, 2);
    store.clear_playlist_image("alice", &playlist.id).unwrap();
    assert_eq!(store.collection_revision("alice").unwrap(), 3);
    assert!(!store.delete_playlist("bob", &playlist.id).unwrap());
    assert_eq!(store.collection_revision("bob").unwrap(), 0);
    assert!(store.delete_playlist("alice", &playlist.id).unwrap());
    assert_eq!(store.collection_revision("alice").unwrap(), 4);
    assert!(!store.delete_playlist("alice", &playlist.id).unwrap());
    assert_eq!(store.collection_revision("alice").unwrap(), 4);
}

#[test]
fn legacy_like_rows_decode_as_liked() {
    let state = decode_like_state(&[1]);
    assert!(state.liked);
    assert_eq!(state.updated_at, 0);
}

#[test]
fn unlike_writes_tombstone_and_list_likes_excludes_it() {
    let (store, _db) = test_store();
    store.add_like("alice", "track-1").unwrap();
    assert_eq!(store.list_likes("alice").unwrap(), vec!["track-1"]);

    store.remove_like("alice", "track-1").unwrap();
    assert!(store.list_likes("alice").unwrap().is_empty());
    let states = store.list_like_states("alice").unwrap();
    let (_, state) = states
        .iter()
        .find(|(track_id, _)| track_id == "track-1")
        .expect("tombstone should be preserved");
    assert!(!state.liked);
    assert!(state.updated_at > 0);
}

#[test]
fn list_likes_orders_newest_liked_first() {
    let (store, _db) = test_store();
    let write_txn = ::library::begin_write(&store.db).unwrap();

    {
        let mut table = write_txn.open_table(LIKES_TABLE).unwrap();
        let older = encode_value(&LikeState {
            liked: true,
            updated_at: 1000,
        })
        .unwrap();
        let newer = encode_value(&LikeState {
            liked: true,
            updated_at: 3000,
        })
        .unwrap();
        let tombstone = encode_value(&LikeState {
            liked: false,
            updated_at: 4000,
        })
        .unwrap();
        table.insert(user_key("alice", "older-liked").as_str(), older.as_slice()).unwrap();
        table.insert(user_key("alice", "newer-liked").as_str(), newer.as_slice()).unwrap();
        table.insert(user_key("alice", "newer-unliked").as_str(), tombstone.as_slice()).unwrap();
    }

    write_txn.commit().unwrap();

    assert_eq!(store.list_likes("alice").unwrap(), vec!["newer-liked", "older-liked"]);
}

#[test]
fn set_like_state_returns_updated_state() {
    let (store, _db) = test_store();
    let state = store.set_like_state("alice", "track-2", true).unwrap();
    assert!(state.liked);
    assert!(state.updated_at > 0);
}

#[test]
fn set_like_state_can_preserve_client_like_timestamp() {
    let (store, _db) = test_store();
    let state = store.set_like_state_with_updated_at("alice", "track-3", true, Some(1234)).unwrap();

    assert!(state.liked);
    assert_eq!(state.updated_at, 1234);
    assert_eq!(store.list_likes("alice").unwrap(), vec!["track-3"]);
}

#[test]
fn legacy_playlist_rows_decode_without_image_ref() {
    let legacy = LegacyPlaylist {
        id: "playlist-legacy".to_string(),
        name: "Legacy".to_string(),
        track_ids: vec!["track-1".to_string()],
    };
    let playlist = decode_playlist(&encode_value(&legacy).unwrap()).unwrap();
    assert_eq!(playlist.id, "playlist-legacy");
    assert_eq!(playlist.track_ids, vec!["track-1"]);
    assert_eq!(playlist.description, None);
    assert_eq!(playlist.image_ref, None);
}

#[test]
fn playlist_rows_with_image_ref_decode_without_description() {
    let legacy = PlaylistWithImageRefLegacy {
        id: "playlist-image-legacy".to_string(),
        name: "Legacy Cover".to_string(),
        track_ids: vec!["track-1".to_string()],
        image_ref: Some("cover-rev".to_string()),
    };
    let playlist = decode_playlist(&encode_value(&legacy).unwrap()).unwrap();
    assert_eq!(playlist.description, None);
    assert_eq!(playlist.image_ref.as_deref(), Some("cover-rev"));
}

#[test]
fn playlist_image_lifecycle_updates_ref_and_deletes_blob() {
    let (store, _db) = test_store();
    let playlist = store
        .create_playlist(
            "alice",
            "Mix".to_string(),
            Some("Playlist summary".to_string()),
            vec!["track-1".to_string()],
        )
        .unwrap();
    assert_eq!(playlist.description.as_deref(), Some("Playlist summary"));
    assert_eq!(playlist.image_ref, None);

    let updated = store
        .set_playlist_image("alice", &playlist.id, "image/png".to_string(), vec![1, 2, 3])
        .unwrap()
        .expect("playlist should exist");
    assert!(updated.image_ref.is_some());
    let image = store.get_playlist_image("alice", &playlist.id).unwrap().expect("image should exist");
    assert_eq!(image.content_type, "image/png");
    assert_eq!(image.bytes, vec![1, 2, 3]);

    let cleared = store.clear_playlist_image("alice", &playlist.id).unwrap().expect("playlist should exist");
    assert_eq!(cleared.image_ref, None);
    assert!(store.get_playlist_image("alice", &playlist.id).unwrap().is_none());

    store
        .set_playlist_image("alice", &playlist.id, "image/jpeg".to_string(), vec![4, 5, 6])
        .unwrap();
    assert!(store.delete_playlist("alice", &playlist.id).unwrap());
    assert!(store.get_playlist_image("alice", &playlist.id).unwrap().is_none());
}

#[test]
fn likes_and_tombstones_are_isolated_between_users() {
    let (store, _db) = test_store();
    store.set_like_state_with_updated_at("alice", "shared-track", true, Some(100)).unwrap();
    assert!(store.list_likes("bob").unwrap().is_empty());
    assert!(store.list_like_states("bob").unwrap().is_empty());

    store.set_like_state_with_updated_at("bob", "shared-track", true, Some(200)).unwrap();
    store.remove_like("alice", "shared-track").unwrap();
    assert!(store.list_likes("alice").unwrap().is_empty());
    assert_eq!(store.list_likes("bob").unwrap(), vec!["shared-track"]);
    let bob_states = store.list_like_states("bob").unwrap();
    assert!(bob_states[0].1.liked);
    assert_eq!(bob_states[0].1.updated_at, 200);
    assert!(!store.list_like_states("alice").unwrap()[0].1.liked);
    store.add_like("alice", "alice-only").unwrap();
    store.remove_like("bob", "alice-only").unwrap();
    assert_eq!(store.list_likes("alice").unwrap(), vec!["alice-only"]);
}

#[test]
fn another_user_cannot_read_change_or_delete_a_playlist_or_its_cover() {
    let (store, _db) = test_store();
    let alice = store
        .create_playlist("alice", "Alice mix".into(), Some("Private".into()), vec!["a".into()])
        .unwrap();
    let bob = store.create_playlist("bob", "Bob mix".into(), None, vec!["b".into()]).unwrap();
    store.set_playlist_image("alice", &alice.id, "image/png".into(), vec![1, 2]).unwrap();
    store.set_playlist_image("bob", &bob.id, "image/jpeg".into(), vec![3, 4]).unwrap();
    assert_eq!(store.list_playlists("alice").unwrap()[0].id, alice.id);
    assert_eq!(store.list_playlists("bob").unwrap()[0].id, bob.id);
    assert!(store.get_playlist("bob", &alice.id).unwrap().is_none());
    assert!(store.get_playlist_image("bob", &alice.id).unwrap().is_none());
    assert!(store
        .update_playlist("bob", &alice.id, Some("Stolen".into()), Some("Changed".into()), Some(vec![]))
        .unwrap()
        .is_none());
    assert!(store.set_playlist_image("bob", &alice.id, "image/png".into(), vec![9]).unwrap().is_none());
    assert!(store.clear_playlist_image("bob", &alice.id).unwrap().is_none());
    assert!(!store.delete_playlist("bob", &alice.id).unwrap());
    let unchanged = store.get_playlist("alice", &alice.id).unwrap().unwrap();
    assert_eq!(unchanged.name, "Alice mix");
    assert_eq!(unchanged.description.as_deref(), Some("Private"));
    assert_eq!(unchanged.track_ids, vec!["a"]);
    assert_eq!(store.get_playlist_image("alice", &alice.id).unwrap().unwrap().bytes, vec![1, 2]);
    let updated = store
        .update_playlist("alice", &alice.id, Some("Updated".into()), None, None)
        .unwrap()
        .unwrap();
    assert_eq!(updated.name, "Updated");
    assert!(store.delete_playlist("alice", &alice.id).unwrap());
    assert!(store.get_playlist_image("alice", &alice.id).unwrap().is_none());
    assert_eq!(store.get_playlist("bob", &bob.id).unwrap().unwrap().name, "Bob mix");
    assert_eq!(store.get_playlist_image("bob", &bob.id).unwrap().unwrap().bytes, vec![3, 4]);
}

#[test]
fn cover_blobs_require_an_owned_playlist_even_if_orphaned() {
    let (store, _db) = test_store();
    let key = user_key("alice", "orphan");
    let bytes = encode_value(&PlaylistImage {
        content_type: "image/png".into(),
        bytes: vec![1],
        updated_at: 1,
    })
    .unwrap();
    let txn = ::library::begin_write(&store.db).unwrap();
    txn.open_table(PLAYLIST_IMAGES_TABLE)
        .unwrap()
        .insert(key.as_str(), bytes.as_slice())
        .unwrap();

    txn.commit().unwrap();

    assert!(store.get_playlist_image("alice", "orphan").unwrap().is_none());
    assert!(store
        .set_playlist_image("alice", "orphan", "image/png".into(), vec![2])
        .unwrap()
        .is_none());
    assert!(store.clear_playlist_image("alice", "orphan").unwrap().is_none());
    assert!(!store.delete_playlist("alice", "orphan").unwrap());
    let txn = store.db.begin_read().unwrap();
    let table = txn.open_table(PLAYLIST_IMAGES_TABLE).unwrap();
    assert_eq!(table.get(key.as_str()).unwrap().unwrap().value(), bytes.as_slice());
}

#[test]
fn playback_settings_are_isolated_and_new_users_have_no_override() {
    let (store, _db) = test_store();
    assert!(store.get_playback_settings("alice").unwrap().is_none());
    store
        .set_playback_settings("alice", PlaybackSettings { repeat_mode: "one".into() })
        .unwrap();
    assert!(store.get_playback_settings("bob").unwrap().is_none());
    store
        .set_playback_settings("bob", PlaybackSettings { repeat_mode: "off".into() })
        .unwrap();
    assert_eq!(store.get_playback_settings("alice").unwrap().unwrap().repeat_mode, "one");
    assert_eq!(store.get_playback_settings("bob").unwrap().unwrap().repeat_mode, "off");
    assert!(store.get_playback_settings("new-account").unwrap().is_none());
}

#[test]
fn user_namespaces_resist_prefix_separator_and_unicode_collisions() {
    let (store, _db) = test_store();
    let users = ["a", "ab", "a:", "a:b", "a:b:", "", "é", "é:"];
    for (index, user) in users.iter().enumerate() {
        store
            .set_like_state_with_updated_at(user, ":same:track", true, Some(index as u64 + 1))
            .unwrap();
        store.create_playlist(user, format!("Mix {index}"), None, vec![]).unwrap();
    }

    for (index, user) in users.iter().enumerate() {
        assert_eq!(store.list_likes(user).unwrap(), vec![":same:track"]);
        assert_eq!(store.list_like_states(user).unwrap()[0].1.updated_at, index as u64 + 1);
        let playlists = store.list_playlists(user).unwrap();
        assert_eq!(playlists.len(), 1);
        assert_eq!(playlists[0].name, format!("Mix {index}"));
    }

    // These pairs collide when a plain separator joins user and track IDs.
    store.add_like("a", "b:c").unwrap();
    store.remove_like("a:b", "c").unwrap();
    assert!(store.list_likes("a").unwrap().contains(&"b:c".to_string()));
    assert!(!store.list_likes("a:b").unwrap().contains(&"c".to_string()));
}

#[test]
fn scoped_personal_data_survives_reopening_the_database() {
    let (store, db) = test_store();
    let playlist = store.create_playlist("alice", "Persistent".into(), None, vec![]).unwrap();
    store.set_playlist_image("alice", &playlist.id, "image/png".into(), vec![5]).unwrap();
    store.add_like("alice", "track").unwrap();
    store.remove_like("bob", "track").unwrap();
    store
        .set_playback_settings("alice", PlaybackSettings { repeat_mode: "all".into() })
        .unwrap();
    drop(store);
    let reopened = UserDataStore::new(Arc::new(open_or_create_db(&db.path).unwrap()));
    reopened.init_tables().unwrap();
    assert_eq!(reopened.list_likes("alice").unwrap(), vec!["track"]);
    assert!(reopened.list_likes("bob").unwrap().is_empty());
    assert!(!reopened.list_like_states("bob").unwrap()[0].1.liked);
    assert_eq!(reopened.get_playlist_image("alice", &playlist.id).unwrap().unwrap().bytes, vec![5]);
    assert!(reopened.get_playlist("bob", &playlist.id).unwrap().is_none());
    assert_eq!(reopened.get_playback_settings("alice").unwrap().unwrap().repeat_mode, "all");
    assert!(reopened.get_playback_settings("bob").unwrap().is_none());
    drop(reopened);
}

#[test]
fn legacy_global_data_is_preserved_and_never_assigned_to_users() {
    const LEGACY_TABLES: [TableDefinition<&str, &[u8]>; 4] = [
        TableDefinition::new("playlists"),
        TableDefinition::new("playlist_images"),
        TableDefinition::new("likes"),
        TableDefinition::new("playback_settings"),
    ];
    let (store, _db) = test_store();
    let playlist = Playlist {
        id: "old-playlist".into(),
        name: "Legacy".into(),
        track_ids: vec!["track".into()],
        description: None,
        image_ref: Some("old-image".into()),
    };
    let rows = [
        ("old-playlist", encode_value(&playlist).unwrap()),
        (
            "old-playlist",
            encode_value(&PlaylistImage {
                content_type: "image/png".into(),
                bytes: vec![8],
                updated_at: 1,
            })
            .unwrap(),
        ),
        ("track", encode_value(&LikeState { liked: true, updated_at: 1 }).unwrap()),
        ("global", encode_value(&PlaybackSettings { repeat_mode: "one".into() }).unwrap()),
    ];
    let txn = ::library::begin_write(&store.db).unwrap();
    for (definition, (key, bytes)) in LEGACY_TABLES.into_iter().zip(&rows) {
        txn.open_table(definition).unwrap().insert(*key, bytes.as_slice()).unwrap();
    }

    txn.commit().unwrap();

    store.init_tables().unwrap();
    for user in ["alice", "bob", "global"] {
        assert!(store.list_likes(user).unwrap().is_empty());
        assert!(store.list_like_states(user).unwrap().is_empty());
        assert!(store.list_playlists(user).unwrap().is_empty());
        assert!(store.get_playlist(user, "old-playlist").unwrap().is_none());
        assert!(store.get_playlist_image(user, "old-playlist").unwrap().is_none());
        assert!(store.get_playback_settings(user).unwrap().is_none());
        assert!(store
            .update_playlist(user, "old-playlist", Some("Changed".into()), None, None)
            .unwrap()
            .is_none());
        assert!(!store.delete_playlist(user, "old-playlist").unwrap());
        store.add_like(user, "track").unwrap();
        store.set_playback_settings(user, PlaybackSettings { repeat_mode: "off".into() }).unwrap();
        store.create_playlist(user, "New".into(), None, vec![]).unwrap();
    }

    let txn = store.db.begin_read().unwrap();
    for (definition, (key, bytes)) in LEGACY_TABLES.into_iter().zip(&rows) {
        let table = txn.open_table(definition).unwrap();
        assert_eq!(table.len().unwrap(), 1);
        assert_eq!(table.get(*key).unwrap().unwrap().value(), bytes.as_slice());
    }
}
