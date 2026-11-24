use std::collections::HashMap;
use std::ops::Bound;

use redb::ReadableTable;

use super::events::{
    account_prefix, add_count, canonical_genres, genre_duration_shares, primary_artist, scoped_key, split_duration, ARTIST_METADATA, EVENTS,
    GENRE_METADATA, GENRE_MIGRATION_CACHE_LIMIT, PERIODS,
};
use super::store::{stats_key, StatsError, UserPeriodStats};
use super::*;

pub(super) fn stored_event_user(key: &str) -> Result<&str, StatsError> {
    let (length, suffix) = key
        .split_once(':')
        .ok_or_else(|| StatsError::Invalid("invalid stored stats account key".into()))?;
    let length = length
        .parse::<usize>()
        .map_err(|_| StatsError::Invalid("invalid stored stats account key".into()))?;
    let user = suffix
        .get(..length)
        .filter(|_| suffix.get(length..).is_some_and(|rest| rest.starts_with(':')))
        .ok_or_else(|| StatsError::Invalid("invalid stored stats account key".into()))?;

    Ok(user)
}

pub(super) fn reporting_genres(metadata: &redb::Table<&str, &[u8]>, user_id: &str, event: &ListeningEvent) -> Result<Vec<String>, StatsError> {
    let key = scoped_key(user_id, &event.track_id);
    match metadata.get(key.as_str())? {
        Some(value) => Ok(serde_json::from_slice(value.value())?),
        None => Ok(canonical_genres(&event.genres)),
    }
}

pub(super) fn stored_period_user(key: &str) -> Result<&str, StatsError> {
    key.rsplit_once(':')
        .and_then(|(prefix, _)| prefix.rsplit_once(':'))
        .map(|(user, _)| user)
        .ok_or_else(|| StatsError::Invalid("invalid stored stats period key".into()))
}

pub(super) fn rebuild_genre_durations(txn: &redb::WriteTransaction, target_user: Option<&str>) -> Result<(), StatsError> {
    let events = txn.open_table(EVENTS)?;
    let mut periods = txn.open_table(PERIODS)?;
    let metadata = txn.open_table(GENRE_METADATA)?;
    // Keyset batches bound decoded summary memory without rescanning earlier
    // periods. Flush each batch before moving on, within the same transaction.
    let mut after_key: Option<String> = None;
    loop {
        let lower = after_key.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
        let mut batch = Vec::new();
        let mut last_key = None;
        for item in periods.range::<&str>((lower, Bound::Unbounded))?.take(GENRE_MIGRATION_CACHE_LIMIT) {
            let (key, value) = item?;
            last_key = Some(key.value().to_owned());

            if target_user.is_some_and(|user| stored_period_user(key.value()).ok() != Some(user)) {
                continue;
            }

            let mut stats: UserPeriodStats = serde_json::from_slice(value.value())?;
            stats.genre_ms.clear();
            batch.push((key.value().to_owned(), stats));
        }

        let Some(last_key) = last_key else {
            break;
        };

        after_key = Some(last_key);
        for (key, stats) in batch {
            let bytes = serde_json::to_vec(&stats)?;
            periods.insert(key.as_str(), bytes.as_slice())?;
        }
    }

    // Read immutable events exactly once. A flushed period can be revisited by
    // later events, so reload its already-rebuilt totals instead of starting over.
    let mut cache = HashMap::new();
    let account_start = target_user.map(account_prefix);
    let lower = account_start.as_deref().map_or(Bound::Unbounded, Bound::Included);
    for item in events.range::<&str>((lower, Bound::Unbounded))? {
        let (key, value) = item?;
        let user_id = stored_event_user(key.value())?;
        if target_user.is_some_and(|user| user != user_id) {
            break;
        }

        let event: ListeningEvent = serde_json::from_slice(value.value())?;
        let genres = reporting_genres(&metadata, user_id, &event)?;
        if genres.is_empty() {
            continue;
        }

        let mut offset = 0;
        for (year, month, milliseconds) in split_duration(&event)? {
            let shares = genre_duration_shares(&genres, offset, offset + milliseconds);
            for period_month in [Some(month), None] {
                let key = stats_key(user_id, year, period_month);
                if !cache.contains_key(&key) {
                    if cache.len() == GENRE_MIGRATION_CACHE_LIMIT {
                        flush_migration_periods(&mut periods, &mut cache)?;
                    }

                    let stats = match periods.get(key.as_str())? {
                        Some(value) => serde_json::from_slice::<UserPeriodStats>(value.value())?,
                        None => UserPeriodStats::default(),
                    };
                    cache.insert(key.clone(), stats);
                }

                let stats = cache.get_mut(&key).expect("period inserted above");
                for (genre, share) in &shares {
                    add_count(&mut stats.genre_ms, genre, *share);
                }
            }

            offset += milliseconds;
        }
    }

    flush_migration_periods(&mut periods, &mut cache)
}

fn flush_migration_periods(periods: &mut redb::Table<&str, &[u8]>, cache: &mut HashMap<String, UserPeriodStats>) -> Result<(), StatsError> {
    for (key, stats) in cache.drain() {
        let bytes = serde_json::to_vec(&stats)?;
        periods.insert(key.as_str(), bytes.as_slice())?;
    }

    Ok(())
}

pub(super) fn rebuild_primary_artist_durations(txn: &redb::WriteTransaction) -> Result<(), StatsError> {
    let events = txn.open_table(EVENTS)?;
    let mut periods = txn.open_table(PERIODS)?;
    let mut artists = txn.open_table(ARTIST_METADATA)?;
    // Clear only ledger artist totals, retaining every other summary field and
    // the original aggregate baseline. Keyset batches bound decoded memory.
    let mut after_key: Option<String> = None;
    loop {
        let lower = after_key.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
        let mut batch = Vec::new();
        for item in periods.range::<&str>((lower, Bound::Unbounded))?.take(GENRE_MIGRATION_CACHE_LIMIT) {
            let (key, value) = item?;
            let mut stats: UserPeriodStats = serde_json::from_slice(value.value())?;
            stats.artist_ms.clear();
            batch.push((key.value().to_owned(), stats));
        }

        let Some((last_key, _)) = batch.last() else {
            break;
        };

        after_key = Some(last_key.clone());
        for (key, stats) in batch {
            let bytes = serde_json::to_vec(&stats)?;
            periods.insert(key.as_str(), bytes.as_slice())?;
        }
    }

    let mut cache = HashMap::new();
    for item in events.iter()? {
        let (key, value) = item?;
        let user_id = stored_event_user(key.value())?;
        let event: ListeningEvent = serde_json::from_slice(value.value())?;
        let Some((artist_id, artist_name)) = primary_artist(&event) else {
            continue;
        };

        // Leave unrelated artist names available for any legacy baseline, and
        // correct only the names used by event-based primary artist rankings.
        let artist_key = scoped_key(user_id, artist_id);
        artists.insert(artist_key.as_str(), artist_name.as_bytes())?;
        for (year, month, milliseconds) in split_duration(&event)? {
            for period_month in [Some(month), None] {
                let key = stats_key(user_id, year, period_month);
                if !cache.contains_key(&key) {
                    if cache.len() == GENRE_MIGRATION_CACHE_LIMIT {
                        flush_migration_periods(&mut periods, &mut cache)?;
                    }

                    let stats = match periods.get(key.as_str())? {
                        Some(value) => serde_json::from_slice::<UserPeriodStats>(value.value())?,
                        None => UserPeriodStats::default(),
                    };
                    cache.insert(key.clone(), stats);
                }

                let stats = cache.get_mut(&key).expect("period inserted above");
                add_count(&mut stats.artist_ms, artist_id, milliseconds);
            }
        }
    }

    flush_migration_periods(&mut periods, &mut cache)
}
