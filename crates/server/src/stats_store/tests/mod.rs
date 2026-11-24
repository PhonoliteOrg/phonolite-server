mod attribution;

use std::{path::PathBuf, sync::Arc};

use super::*;
use crate::stats_store::store::STATS_TABLE;

struct Fixture {
    store: StatsStore,
    path: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("phonolite-stats-{}.redb", uuid::Uuid::new_v4()));
        let store = StatsStore::new(Arc::new(redb::Database::create(&path).unwrap()));
        store.init_tables().unwrap();

        Self { store, path }
    }
}

fn event(id: &str, session: &str, start: i64, milliseconds: u64) -> ListeningEvent {
    ListeningEvent {
        event_id: id.into(),
        session_id: session.into(),
        device_id: "desktop".into(),
        track_id: "track".into(),
        title: "Track".into(),
        artist_id: "artist".into(),
        artist_name: "Artist".into(),
        album_id: "album".into(),
        album_title: "Album".into(),
        artists: Vec::new(),
        genres: vec!["Rock".into()],
        track_duration_ms: 120_000,
        session_started_at_ms: 1_735_689_600_000,
        started_at_ms: start,
        ended_at_ms: start + milliseconds as i64,
        listened_ms: milliseconds,
        rule_version: 1,
        end_reason: None,
    }
}

fn cleanup(fixture: Fixture) {
    let path = fixture.path.clone();
    drop(fixture);
    std::fs::remove_file(path).unwrap();
}

fn table_contents(store: &StatsStore, definition: TableDefinition<&str, &[u8]>) -> Vec<(String, Vec<u8>)> {
    let txn = store.db.begin_read().unwrap();
    let table = txn.open_table(definition).unwrap();
    table
        .iter()
        .unwrap()
        .map(|item| {
            let (key, value) = item.unwrap();
            (key.value().to_owned(), value.value().to_vec())
        })
        .collect()
}

#[test]
fn reset_deletes_only_target_account_history_including_legacy_and_preserves_consent() {
    let fixture = Fixture::new();
    let user = "user:one";
    let other = "user:one:other";
    let song = event("song", "session", 1_735_689_600_000, 60_000);
    for owner in [user, other] {
        fixture.store.ingest_events(owner, "desktop", 1, &[song.clone()]).unwrap();
        fixture
            .store
            .update_genre_metadata(owner, &HashMap::from([("track".into(), vec!["Jazz".into()])]))
            .unwrap();
        let txn = ::library::begin_write(&fixture.store.db).unwrap();

        {
            let mut legacy = txn.open_table(STATS_TABLE).unwrap();
            let bytes = bincode::serialize(&UserPeriodStats {
                total_ms: 123,
                ..Default::default()
            })
            .unwrap();
            legacy.insert(stats_key(owner, 2024, None).as_str(), bytes.as_slice()).unwrap();
        }

        txn.commit().unwrap();
    }

    fixture
        .store
        .set_device_preference(
            user,
            DevicePreference {
                device_id: "desktop".into(),
                enabled: false,
                revision: 3,
            },
        )
        .unwrap();
    let preferences = table_contents(&fixture.store, PREFERENCES);
    let server_id = fixture.store.sync_events(user, 0, 1, false, None).unwrap().server_id;
    let reset = fixture.store.reset_history(user, 1).unwrap();
    assert_eq!(reset.history_generation, 2);
    assert_eq!(reset.user_id, user);
    assert_eq!(reset.server_id, server_id);
    for definition in [EVENTS, CHANGES, SESSIONS, TRACK_METADATA, ARTIST_METADATA, GENRE_METADATA] {
        let contents = table_contents(&fixture.store, definition);
        assert!(!contents.iter().any(|(key, _)| key.starts_with(&account_prefix(user))));
        assert!(!contents.is_empty());
    }

    for definition in [PERIODS, STATS_TABLE] {
        let contents = table_contents(&fixture.store, definition);
        assert!(!contents.iter().any(|(key, _)| stored_period_user(key).unwrap() == user));
        assert!(!contents.is_empty());
    }

    assert!(fixture.store.get_period(user, 2025, None).unwrap().is_none());
    assert!(fixture.store.get_period(user, 2024, None).unwrap().is_none());
    assert_eq!(fixture.store.get_period(other, 2025, None).unwrap().unwrap().total_ms, 60_000);
    assert_eq!(table_contents(&fixture.store, PREFERENCES), preferences);
    let state = fixture.store.sync_events(user, 0, 1, false, Some("desktop")).unwrap();
    assert_eq!(state.device_enabled, Some(false));
    assert_eq!(state.preference_revision, Some(3));
    assert_eq!(state.next_cursor, 0);
    cleanup(fixture);
}

#[test]
fn reset_retries_preserve_fresh_listening_and_persist_generation() {
    let fixture = Fixture::new();
    let song = event("song", "session", 1_735_689_600_000, 60_000);
    fixture.store.ingest_events("user", "desktop", 1, &[song.clone()]).unwrap();
    fixture.store.reset_history("user", 1).unwrap();
    assert!(matches!(
        fixture.store.ingest_events("user", "desktop", 1, &[song.clone()]),
        Err(StatsError::GenerationMismatch)
    ));
    fixture.store.ingest_events("user", "desktop", 2, &[song.clone()]).unwrap();
    assert_eq!(fixture.store.reset_history("user", 1).unwrap().history_generation, 2);
    assert_eq!(fixture.store.get_period("user", 2025, None).unwrap().unwrap().total_ms, 60_000);
    assert!(matches!(fixture.store.reset_history("user", 99), Err(StatsError::GenerationMismatch)));
    assert!(matches!(fixture.store.reset_history("user", 0), Err(StatsError::Invalid(_))));
    let path = fixture.path.clone();
    drop(fixture);
    let store = StatsStore::new(Arc::new(redb::Database::create(&path).unwrap()));
    store.init_tables().unwrap();
    assert_eq!(store.sync_events("user", 0, 1, true, None).unwrap().history_generation, 2);
    assert!(matches!(
        store.ingest_events("user", "desktop", 1, &[song]),
        Err(StatsError::GenerationMismatch)
    ));
    cleanup(Fixture { store, path });
}

#[test]
fn primary_band_receives_time_without_credited_members() {
    let fixture = Fixture::new();
    let mut song = event("song", "jamiroquai-session", 1_735_689_600_000, 30_005);
    song.artist_id = " jamiroquai ".into();
    song.artist_name = "Jamiroquai, Jason Kay, Sola Akingbola".into();
    song.artists = vec![
        ListeningArtist {
            id: "jason-kay".into(),
            name: "Jason Kay".into(),
        },
        ListeningArtist {
            id: "jamiroquai".into(),
            name: " Jamiroquai ".into(),
        },
        ListeningArtist {
            id: "sola-akingbola".into(),
            name: "Sola Akingbola".into(),
        },
    ];
    fixture.store.ingest_events("user", "desktop", 1, &[song.clone()]).unwrap();
    let stats = fixture.store.get_ledger_period("user", 2025, None).unwrap().unwrap();
    assert_eq!(stats.artist_ms, HashMap::from([("jamiroquai".into(), 30_005)]));
    assert_eq!(stats.artist_ms.values().sum::<u64>(), stats.total_ms);
    assert_eq!(fixture.store.artist_snapshot("user", "jamiroquai").unwrap(), Some("Jamiroquai".into()));
    assert_eq!(fixture.store.artist_snapshot("user", "jason-kay").unwrap(), None);
    assert_eq!(fixture.store.sync_events("user", 0, 200, true, None).unwrap().events[0].event, song);
    cleanup(fixture);
}

#[test]
fn primary_artist_fallbacks_match_client_without_multiple_credit_totals() {
    let mut song = event("song", "session", 1_735_689_600_000, 30_000);
    song.artists = vec![
        ListeningArtist {
            id: " ".into(),
            name: " ".into(),
        },
        ListeningArtist {
            id: " secondary ".into(),
            name: " Contributor ".into(),
        },
    ];
    assert_eq!(primary_artist(&song), Some(("artist", "Artist")));
    song.artist_name.clear();
    assert_eq!(primary_artist(&song), Some(("artist", "artist")));
    song.artist_id.clear();
    song.artist_name = " Primary Artist ".into();
    assert_eq!(primary_artist(&song), Some(("Primary Artist", "Primary Artist")));
    song.artist_name.clear();
    assert_eq!(primary_artist(&song), Some(("secondary", "Contributor")));
    song.artists[1].name.clear();
    assert_eq!(primary_artist(&song), Some(("secondary", "secondary")));
    song.artists[1].id.clear();
    song.artists[1].name = " Name Only ".into();
    assert_eq!(primary_artist(&song), Some(("Name Only", "Name Only")));
    song.artists.clear();
    assert_eq!(primary_artist(&song), None);
}

#[test]
fn retry_conflict_and_out_of_order_session_are_idempotent() {
    let fixture = Fixture::new();
    let first = event("first", "session", 1_735_689_600_000, 15_000);
    let second = event("second", "session", 1_735_689_615_000, 15_000);
    fixture
        .store
        .ingest_events("user", "desktop", 1, &[second.clone(), first.clone()])
        .unwrap();
    let retry = fixture.store.ingest_events("user", "desktop", 1, &[first.clone(), second]).unwrap();
    assert_eq!(retry.accepted.len(), 2);
    let mut conflicting = first;
    conflicting.title = "Different".into();
    assert_eq!(
        fixture.store.ingest_events("user", "desktop", 1, &[conflicting]).unwrap().rejected.len(),
        1
    );
    let stats = fixture.store.get_period("user", 2025, None).unwrap().unwrap();
    assert_eq!(stats.total_ms, 30_000);
    assert_eq!(stats.track_plays["track"], 1);
    let page = fixture.store.sync_events("user", 0, 200, true, None).unwrap();
    assert_eq!(page.next_cursor, 2);
    cleanup(fixture);
}

#[test]
fn account_partition_device_disable_and_stale_preferences() {
    let fixture = Fixture::new();
    let event = event("same-id", "session", 1_735_689_600_000, 30_000);
    fixture.store.ingest_events("alice", "desktop", 1, &[event.clone()]).unwrap();
    fixture.store.ingest_events("bob", "desktop", 1, &[event.clone()]).unwrap();
    let off = DevicePreference {
        device_id: "desktop".into(),
        enabled: false,
        revision: 2,
    };
    fixture.store.set_device_preference("alice", off.clone()).unwrap();
    let stale = DevicePreference {
        device_id: "desktop".into(),
        enabled: true,
        revision: 1,
    };
    assert_eq!(fixture.store.set_device_preference("alice", stale).unwrap(), off);
    assert!(matches!(
        fixture.store.ingest_events("alice", "desktop", 1, &[event.clone()]),
        Err(StatsError::DeviceDisabled)
    ));
    fixture.store.ingest_events("bob", "desktop", 1, &[event]).unwrap();
    assert_eq!(
        fixture.store.sync_events("alice", 0, 200, false, Some("desktop")).unwrap().device_enabled,
        Some(false)
    );
    assert_eq!(fixture.store.sync_events("bob", 0, 200, true, None).unwrap().events.len(), 1);
    cleanup(fixture);
}

#[test]
fn late_year_boundary_and_cursor_pagination_preserve_totals() {
    let fixture = Fixture::new();
    let mut boundary = event("year", "session", 1_735_689_590_000, 20_000);
    boundary.session_started_at_ms = boundary.started_at_ms;
    fixture.store.ingest_events("user", "desktop", 1, &[boundary]).unwrap();
    let subsequent = event("next", "next-session", 1_735_689_630_000, 30_000);
    fixture.store.ingest_events("user", "desktop", 1, &[subsequent]).unwrap();
    assert_eq!(fixture.store.get_period("user", 2024, None).unwrap().unwrap().total_ms, 10_000);
    assert_eq!(fixture.store.get_period("user", 2025, None).unwrap().unwrap().total_ms, 40_000);
    let one = fixture.store.sync_events("user", 0, 1, true, None).unwrap();
    assert!(one.has_more);
    let two = fixture.store.sync_events("user", one.next_cursor, 1, true, None).unwrap();
    assert!(!two.has_more);
    assert_eq!(two.next_cursor, 2);
    assert_eq!(one.server_id, two.server_id);
    assert!(matches!(
        fixture.store.ingest_events("user", "desktop", 2, &[]),
        Err(StatsError::GenerationMismatch)
    ));
    cleanup(fixture);
}

#[test]
fn invalid_record_isolated_and_end_marker_never_adds_time() {
    let fixture = Fixture::new();
    let valid = event("valid", "session", 1_735_689_600_000, 20_000);
    let mut invalid = valid.clone();
    invalid.event_id = "bad".into();
    invalid.device_id = "other-device".into();
    let mut end = event("end", "session", 1_735_689_620_000, 0);
    end.end_reason = Some("finished".into());
    let result = fixture.store.ingest_events("user", "desktop", 1, &[invalid, valid, end.clone()]).unwrap();

    assert_eq!(result.accepted.len(), 2);
    assert_eq!(result.rejected.len(), 1);
    fixture.store.ingest_events("user", "desktop", 1, &[end]).unwrap();
    let stats = fixture.store.get_period("user", 2025, None).unwrap().unwrap();
    assert_eq!(stats.total_ms, 20_000);
    assert!(stats.track_plays.is_empty());
    assert_eq!(fixture.store.sync_events("user", 0, 200, true, None).unwrap().events.len(), 2);
    cleanup(fixture);
}

#[test]
fn device_partition_unknown_duration_and_short_track_threshold() {
    let fixture = Fixture::new();
    let mut desktop = event("desktop", "desktop-session", 1_735_689_600_000, 10_000);
    desktop.track_duration_ms = 20_000;
    let mut mobile = event("mobile", "mobile-session", 1_735_689_600_000, 30_000);
    mobile.device_id = "mobile".into();
    mobile.track_duration_ms = 0;
    fixture
        .store
        .set_device_preference(
            "user",
            DevicePreference {
                device_id: "mobile".into(),
                enabled: false,
                revision: 1,
            },
        )
        .unwrap();
    fixture.store.ingest_events("user", "desktop", 1, &[desktop]).unwrap();
    assert!(matches!(
        fixture.store.ingest_events("user", "mobile", 1, &[mobile.clone()]),
        Err(StatsError::DeviceDisabled)
    ));
    fixture
        .store
        .set_device_preference(
            "user",
            DevicePreference {
                device_id: "mobile".into(),
                enabled: true,
                revision: 2,
            },
        )
        .unwrap();
    fixture.store.ingest_events("user", "mobile", 1, &[mobile]).unwrap();
    let stats = fixture.store.get_period("user", 2025, None).unwrap().unwrap();
    assert_eq!(stats.total_ms, 40_000);
    assert_eq!(stats.track_plays["track"], 2);
    cleanup(fixture);
}

#[test]
fn legacy_baseline_is_preserved_but_never_replicated() {
    let fixture = Fixture::new();
    let txn = ::library::begin_write(&fixture.store.db).unwrap();

    {
        let mut table = txn.open_table(STATS_TABLE).unwrap();
        let mut legacy = UserPeriodStats {
            total_ms: 60_000,
            ..Default::default()
        };
        legacy.track_ms.insert("old-track".into(), 60_000);
        let bytes = bincode::serialize(&legacy).unwrap();
        table.insert("user:2025:00", bytes.as_slice()).unwrap();
    }

    txn.commit().unwrap();

    fixture
        .store
        .ingest_events("user", "desktop", 1, &[event("new", "session", 1_735_689_600_000, 30_000)])
        .unwrap();
    assert_eq!(fixture.store.get_period("user", 2025, None).unwrap().unwrap().total_ms, 90_000);
    let page = fixture.store.sync_events("user", 0, 200, true, None).unwrap();
    assert_eq!(page.events.len(), 1);
    assert_eq!(page.events[0].event.event_id, "new");
    cleanup(fixture);
}

#[test]
fn ledger_identity_and_acknowledged_records_survive_reopen() {
    let Fixture { store, path } = Fixture::new();
    let checkpoint = event("durable", "session", 1_735_689_600_000, 30_000);
    store.ingest_events("user", "desktop", 1, &[checkpoint.clone()]).unwrap();
    let identity = store.sync_events("user", 0, 200, true, None).unwrap().server_id;
    drop(store);
    let store = StatsStore::new(Arc::new(redb::Database::create(&path).unwrap()));
    store.init_tables().unwrap();
    assert_eq!(store.sync_events("user", 0, 200, true, None).unwrap().server_id, identity);
    assert_eq!(store.ingest_events("user", "desktop", 1, &[checkpoint]).unwrap().accepted.len(), 1);
    assert_eq!(store.get_period("user", 2025, None).unwrap().unwrap().total_ms, 30_000);
    drop(store);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn metadata_fallback_and_odd_duration_match_client_rules() {
    let fixture = Fixture::new();
    let mut first = event("one", "session", 1_735_689_600_000, 10_000);
    first.track_duration_ms = 20_001;
    first.artist_id.clear();
    first.genres = vec![" Rock ".into(), "Rock".into(), " ".into()];
    fixture.store.ingest_events("user", "desktop", 1, &[first.clone()]).unwrap();
    let stats = fixture.store.get_period("user", 2025, None).unwrap().unwrap();
    assert!(stats.track_plays.is_empty());
    assert_eq!(stats.artist_ms["Artist"], 10_000);
    assert_eq!(stats.genre_ms["Rock"], 10_000);
    assert_eq!(stats.genre_ms.len(), 1);
    let mut second = first;
    second.event_id = "two".into();
    second.started_at_ms += 10_000;
    second.ended_at_ms = second.started_at_ms + 1;
    second.listened_ms = 1;
    fixture.store.ingest_events("user", "desktop", 1, &[second.clone()]).unwrap();
    let stats = fixture.store.get_period("user", 2025, None).unwrap().unwrap();
    assert_eq!(stats.track_plays["track"], 1);
    second.event_id = "metadata-change".into();
    second.artist_name = "Changed artist".into();
    assert_eq!(fixture.store.ingest_events("user", "desktop", 1, &[second]).unwrap().rejected.len(), 1);
    cleanup(fixture);
}
