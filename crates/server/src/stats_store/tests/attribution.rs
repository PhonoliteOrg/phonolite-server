use super::*;
use crate::stats_store::store::STATS_TABLE;

#[test]
fn catalog_genres_reclassify_saved_history_without_changing_raw_events_or_other_accounts() {
    let fixture = Fixture::new();
    let mut song = event("song", "session", 1_735_689_599_995, 30_005);
    song.session_started_at_ms = song.started_at_ms;
    song.genres = vec!["Rock".into(), "Pop".into()];
    for user in ["u", "u:sér"] {
        fixture.store.ingest_events(user, "desktop", 1, &[song.clone()]).unwrap();
    }

    assert_eq!(fixture.store.listening_track_ids("u").unwrap(), ["track"]);
    let immutable_tables = [EVENTS, CHANGES, SESSIONS, TRACK_METADATA, ARTIST_METADATA, PREFERENCES, META, STATS_TABLE];
    let immutable_before: Vec<_> = immutable_tables.iter().map(|table| table_contents(&fixture.store, *table)).collect();
    let periods_before = table_contents(&fixture.store, PERIODS);
    let metadata = HashMap::from([
        (
            "track".into(),
            vec!["acid jazz".into(), "Electronic".into(), "funk".into(), " ACID\tJAZZ ".into()],
        ),
        ("unrecorded".into(), vec!["Never Used".into()]),
    ]);
    fixture.store.update_genre_metadata("u", &metadata).unwrap();
    assert_eq!(
        fixture.store.genre_metadata("u").unwrap(),
        HashMap::from([("track".into(), vec!["Acid Jazz".into(), "Electronic".into(), "Funk".into()])])
    );
    assert!(fixture.store.genre_metadata("u:sér").unwrap().is_empty());
    let old = fixture.store.get_ledger_period("u", 2024, None).unwrap().unwrap();
    assert_eq!(
        old.genre_ms,
        HashMap::from([("Acid Jazz".into(), 2), ("Electronic".into(), 2), ("Funk".into(), 1),])
    );
    let current = fixture.store.get_ledger_period("u", 2025, None).unwrap().unwrap();
    assert_eq!(current.total_ms, 30_000);
    assert_eq!(
        current.genre_ms,
        HashMap::from([("Acid Jazz".into(), 10_000), ("Electronic".into(), 10_000), ("Funk".into(), 10_000),])
    );
    for (key, before) in periods_before {
        let actual = table_contents(&fixture.store, PERIODS)
            .into_iter()
            .find(|(actual_key, _)| actual_key == &key)
            .unwrap()
            .1;
        if stored_period_user(&key).unwrap() != "u" {
            assert_eq!(actual, before);
        } else {
            let mut actual: UserPeriodStats = serde_json::from_slice(&actual).unwrap();
            let mut before: UserPeriodStats = serde_json::from_slice(&before).unwrap();
            actual.genre_ms.clear();
            before.genre_ms.clear();
            assert_eq!(serde_json::to_value(actual).unwrap(), serde_json::to_value(before).unwrap());
        }
    }

    for (table, before) in immutable_tables.iter().zip(immutable_before) {
        assert_eq!(table_contents(&fixture.store, *table), before);
    }

    let periods_after = table_contents(&fixture.store, PERIODS);
    fixture.store.update_genre_metadata("u", &metadata).unwrap();
    assert_eq!(table_contents(&fixture.store, PERIODS), periods_after);
    let page = fixture.store.sync_events("u", 0, 1, true, None).unwrap();
    assert_eq!(page.events[0].event, song);
    assert_eq!(page.genre_metadata, fixture.store.genre_metadata("u").unwrap());
    assert!(fixture.store.sync_events("u", 1, 1, true, None).unwrap().genre_metadata.is_empty());

    // New checkpoints use the persisted projection even if an older client
    // still uploads the original broad file tags.
    let mut next = event("next", "next-session", 1_735_689_640_000, 1_000);
    next.genres = vec!["Rock".into(), "Pop".into()];
    fixture.store.ingest_events("u", "desktop", 1, &[next]).unwrap();
    let current = fixture.store.get_ledger_period("u", 2025, None).unwrap().unwrap();
    assert_eq!(current.genre_ms["Acid Jazz"], 10_334);
    assert_eq!(current.genre_ms["Electronic"], 10_333);
    assert_eq!(current.genre_ms["Funk"], 10_333);
    assert_eq!(current.genre_ms.values().sum::<u64>(), current.total_ms);
    cleanup(fixture);
}

#[test]
fn empty_catalog_genres_remove_old_classification_and_sync_metadata_is_page_bounded() {
    let fixture = Fixture::new();
    let one = event("one", "one-session", 1_735_689_600_000, 30_000);
    let mut two = event("two", "two-session", 1_735_689_640_000, 30_000);
    two.track_id = "second-track".into();
    fixture.store.ingest_events("user", "desktop", 1, &[one, two]).unwrap();
    fixture
        .store
        .update_genre_metadata(
            "user",
            &HashMap::from([("track".into(), Vec::new()), ("second-track".into(), vec!["Metal".into()])]),
        )
        .unwrap();
    let stats = fixture.store.get_ledger_period("user", 2025, None).unwrap().unwrap();
    assert_eq!(stats.total_ms, 60_000);
    assert_eq!(stats.genre_ms, HashMap::from([("Metal".into(), 30_000)]));
    let first = fixture.store.sync_events("user", 0, 1, true, None).unwrap();
    assert_eq!(first.genre_metadata, HashMap::from([("track".into(), Vec::new())]));
    let second = fixture.store.sync_events("user", first.next_cursor, 1, true, None).unwrap();
    assert_eq!(second.genre_metadata, HashMap::from([("second-track".into(), vec!["Metal".into()])]));
    cleanup(fixture);
}

#[test]
fn genre_shares_conserve_duration_and_deduplicate_case_and_whitespace() {
    let fixture = Fixture::new();
    let mut tagged = event("tagged", "tagged-session", 1_735_689_600_000, 30_005);
    tagged.genres = vec![
        " ROCK ".into(),
        "Pop".into(),
        "rock".into(),
        "Acid \t jazz".into(),
        "acid jazz".into(),
        " ".into(),
    ];
    let mut untagged = event("untagged", "untagged-session", 1_735_689_640_000, 10);
    untagged.genres.clear();
    fixture.store.ingest_events("user", "desktop", 1, &[tagged.clone(), untagged]).unwrap();
    let stats = fixture.store.get_period("user", 2025, None).unwrap().unwrap();
    assert_eq!(stats.total_ms, 30_015);
    assert_eq!(stats.genre_ms.len(), 3);
    assert_eq!(stats.genre_ms["Acid Jazz"], 10_002);
    assert_eq!(stats.genre_ms["Pop"], 10_002);
    assert_eq!(stats.genre_ms["Rock"], 10_001);
    assert_eq!(stats.genre_ms.values().sum::<u64>(), tagged.listened_ms);
    let page = fixture.store.sync_events("user", 0, 200, true, None).unwrap();
    assert_eq!(page.events[0].event, tagged);
    cleanup(fixture);
}

#[test]
fn genre_shares_keep_odd_remainders_consistent_across_year_boundary() {
    let fixture = Fixture::new();
    let mut boundary = event("boundary", "session", 1_735_689_599_999, 5);
    boundary.session_started_at_ms = boundary.started_at_ms;
    boundary.genres = vec!["Rock".into(), "Acid Jazz".into(), "Pop".into()];
    fixture.store.ingest_events("user", "desktop", 1, &[boundary]).unwrap();
    let december = fixture.store.get_period("user", 2024, Some(12)).unwrap().unwrap();
    let january = fixture.store.get_period("user", 2025, Some(1)).unwrap().unwrap();
    assert_eq!(december.total_ms, 1);
    assert_eq!(december.genre_ms, HashMap::from([("Acid Jazz".into(), 1)]));
    assert_eq!(january.total_ms, 4);
    assert_eq!(
        january.genre_ms,
        HashMap::from([("Acid Jazz".into(), 1), ("Pop".into(), 2), ("Rock".into(), 1),])
    );
    for (year, month) in [(2024, december), (2025, january)] {
        let annual = fixture.store.get_period("user", year, None).unwrap().unwrap();
        assert_eq!(annual.genre_ms, month.genre_ms);
        assert_eq!(annual.genre_ms.values().sum::<u64>(), annual.total_ms);
    }

    cleanup(fixture);
}

#[test]
fn genre_cumulative_shares_telescope_for_every_chunk_and_empty_tags() {
    let genres = canonical_genres(&["Rock".into(), "Pop".into(), "Jazz".into()]);
    assert!(genre_duration_shares(&[], 0, 10).is_empty());
    assert!(genre_duration_shares(&genres, 3, 3).is_empty());
    for duration in 1..100 {
        let whole = genre_duration_shares(&genres, 0, duration);
        assert_eq!(whole.iter().map(|(_, share)| share).sum::<u64>(), duration);
        for cut in 0..=duration {
            let mut merged = HashMap::new();
            for (genre, share) in genre_duration_shares(&genres, 0, cut)
                .into_iter()
                .chain(genre_duration_shares(&genres, cut, duration))
            {
                add_count(&mut merged, genre, share);
            }

            for (genre, share) in &whole {
                assert_eq!(merged.get(*genre).copied().unwrap_or(0), *share);
            }
        }
    }
}

#[test]
fn catalog_genre_repair_flushes_bounded_batches_and_reloads_revisited_periods() {
    let fixture = Fixture::new();
    for user in ["user-a", "user:b"] {
        let mut history = Vec::new();
        // Each account has 520 period summaries, exceeding the cache limit
        // before the final event revisits its earliest month and year.
        for year in 1970..2010 {
            for month in 1..=12 {
                let start = Date::from_calendar_date(year, Month::try_from(month).unwrap(), 1)
                    .unwrap()
                    .midnight()
                    .assume_utc()
                    .unix_timestamp_nanos()
                    / 1_000_000;
                let id = format!("month-{year}-{month:02}");
                let mut segment = event(&id, &id, start as i64, 60_005);
                segment.session_started_at_ms = segment.started_at_ms;
                segment.genres = vec!["Rock".into(), "Pop".into()];
                history.push(segment);
            }
        }

        let mut revisit = event("zz-revisit", "zz-revisit", 0, 60_005);
        revisit.session_started_at_ms = 0;
        revisit.genres = vec!["Rock".into(), "Pop".into()];
        history.push(revisit);
        for batch in history.chunks(MAX_EVENT_BATCH) {
            let result = fixture.store.ingest_events(user, "desktop", 1, batch).unwrap();
            assert!(result.rejected.is_empty());
            assert_eq!(result.accepted.len(), batch.len());
        }
    }

    let expected: HashMap<String, serde_json::Value> = table_contents(&fixture.store, PERIODS)
        .into_iter()
        .map(|(key, bytes)| (key, serde_json::from_slice(&bytes).unwrap()))
        .collect();
    assert!(expected.len() > GENRE_MIGRATION_CACHE_LIMIT * 2);
    let immutable_events = table_contents(&fixture.store, EVENTS);
    for user in ["user-a", "user:b"] {
        let earliest = fixture.store.get_ledger_period(user, 1970, Some(1)).unwrap().unwrap();
        assert_eq!(earliest.total_ms, 120_010);
        assert_eq!(earliest.track_plays["track"], 2);
        assert_eq!(earliest.genre_ms["Pop"], 60_006);
        assert_eq!(earliest.genre_ms["Rock"], 60_004);
    }

    // An account-only catalog repair must also reload periods after cache
    // flushes, while leaving another account's summaries byte-identical.
    let before_projection = table_contents(&fixture.store, PERIODS);
    fixture
        .store
        .update_genre_metadata("user-a", &HashMap::from([("track".into(), vec!["Acid Jazz".into(), "Funk".into()])]))
        .unwrap();
    let after_projection: HashMap<_, _> = table_contents(&fixture.store, PERIODS).into_iter().collect();
    for (key, before) in before_projection {
        let actual = &after_projection[&key];

        if stored_period_user(&key).unwrap() != "user-a" {
            assert_eq!(actual, &before);
            continue;
        }

        let mut expected: UserPeriodStats = serde_json::from_slice(&before).unwrap();
        expected.genre_ms = HashMap::from([("Acid Jazz".into(), expected.genre_ms["Pop"]), ("Funk".into(), expected.genre_ms["Rock"])]);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(actual).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
    }

    assert_eq!(table_contents(&fixture.store, EVENTS), immutable_events);
    cleanup(fixture);
}
