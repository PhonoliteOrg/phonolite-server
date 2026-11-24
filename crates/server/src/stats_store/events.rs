//! Legacy v1 migration adapter. Ingestion also updates the v2 monthly counters
//! in the same durable redb transaction until each old device completes handoff.
//! The original `stats` table remains a legacy baseline and is never replayed as events.

use std::collections::{BTreeSet, HashMap};

use redb::{ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};
use time::{Date, Month, OffsetDateTime};

use super::migrations::{rebuild_genre_durations, rebuild_primary_artist_durations, reporting_genres, stored_period_user};
use super::store::{stats_key, StatsError, StatsStore, UserPeriodStats};
use super::*;

pub(super) const META: TableDefinition<&str, &[u8]> = TableDefinition::new("listening_meta_v1");
pub(super) const EVENTS: TableDefinition<&str, &[u8]> = TableDefinition::new("listening_events_v1");
pub(super) const CHANGES: TableDefinition<&str, &[u8]> = TableDefinition::new("listening_changes_v1");
pub(super) const SESSIONS: TableDefinition<&str, &[u8]> = TableDefinition::new("listening_sessions_v1");
pub(super) const PERIODS: TableDefinition<&str, &[u8]> = TableDefinition::new("listening_periods_v1");
pub(super) const PREFERENCES: TableDefinition<&str, &[u8]> = TableDefinition::new("listening_preferences_v1");
pub(super) const TRACK_METADATA: TableDefinition<&str, &[u8]> = TableDefinition::new("listening_tracks_v1");
pub(super) const ARTIST_METADATA: TableDefinition<&str, &[u8]> = TableDefinition::new("listening_artists_v1");
pub(super) const GENRE_METADATA: TableDefinition<&str, &[u8]> = TableDefinition::new("listening_genre_metadata_v1");
const GENRE_DURATION_POLICY: &str = "genre_duration_policy_v2";
const PRIMARY_ARTIST_POLICY: &str = "primary_artist_policy_v2";
pub(super) const GENRE_MIGRATION_CACHE_LIMIT: usize = 512;
pub const MAX_EVENT_BATCH: usize = 200;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct ListeningArtist {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ListeningEvent {
    pub event_id: String,
    pub session_id: String,
    pub device_id: String,
    pub track_id: String,
    pub title: String,
    pub artist_id: String,
    pub artist_name: String,
    pub album_id: String,
    pub album_title: String,
    #[serde(default)]
    pub artists: Vec<ListeningArtist>,
    #[serde(default)]
    pub genres: Vec<String>,
    pub track_duration_ms: u64,
    pub session_started_at_ms: i64,
    pub started_at_ms: i64,
    pub ended_at_ms: i64,
    pub listened_ms: u64,
    pub rule_version: u32,
    #[serde(default)]
    pub end_reason: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct DevicePreference {
    pub device_id: String,
    pub enabled: bool,
    pub revision: u64,
}

#[derive(Debug, Serialize)]
pub struct EventRejection {
    pub event_id: String,
    pub reason: String,
}

#[derive(Debug, Default, Serialize)]
pub struct EventBatchResult {
    pub accepted: Vec<String>,
    pub rejected: Vec<EventRejection>,
}

#[derive(Debug, Serialize)]
pub struct ListeningChange {
    pub cursor: u64,
    pub event: ListeningEvent,
}

#[derive(Debug, Serialize)]
pub struct StatsSyncPage {
    pub server_id: String,
    pub user_id: String,
    pub collection_enabled: bool,
    pub history_generation: u64,
    pub events: Vec<ListeningChange>,
    pub next_cursor: u64,
    pub has_more: bool,
    pub genre_metadata: HashMap<String, Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preference_revision: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct StatsResetResult {
    pub server_id: String,
    pub user_id: String,
    pub history_generation: u64,
}

#[derive(Debug, Default, Deserialize, Serialize)]
pub(super) struct AccountState {
    cursor: u64,
    // Never remove this marker: disconnected clients must retire old uploads.
    pub(super) generation: u64,
}

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct SessionState {
    device_id: String,
    pub(super) track_id: String,
    pub(super) started_at_ms: i64,
    pub(super) track_duration_ms: u64,
    listened_ms: u64,
    pub(super) qualified: bool,
    pub(super) metadata: String,
}

impl StatsStore {
    /// Delete one account's history atomically. Retrying an old generation is
    /// harmless and cannot delete listening recorded after the first reset.
    pub fn reset_history(&self, user_id: &str, expected_generation: u64) -> Result<StatsResetResult, StatsError> {
        if expected_generation == 0 {
            return Err(StatsError::Invalid("invalid history generation".into()));
        }

        let txn = ::library::begin_write(&self.db)?;
        let result;
        let mut changed = false;

        {
            let mut meta = txn.open_table(META)?;
            let key = scoped_key(user_id, "account");
            let mut account = match meta.get(key.as_str())? {
                Some(value) => serde_json::from_slice::<AccountState>(value.value())?,
                None => AccountState { cursor: 0, generation: 1 },
            };
            if expected_generation > account.generation {
                return Err(StatsError::GenerationMismatch);
            }

            if expected_generation == account.generation {
                changed = true;
                account.generation = account
                    .generation
                    .checked_add(1)
                    .ok_or_else(|| StatsError::Invalid("history generation exhausted".into()))?;
                account.cursor = 0;
                let prefix = account_prefix(user_id);
                for definition in [EVENTS, CHANGES, SESSIONS, TRACK_METADATA, ARTIST_METADATA, GENRE_METADATA] {
                    let mut table = txn.open_table(definition)?;
                    for removed in table.drain_filter::<&str, _>(.., |key, _| key.starts_with(&prefix))? {
                        removed?;
                    }
                }

                for definition in [PERIODS, super::store::STATS_TABLE] {
                    let mut table = txn.open_table(definition)?;
                    for removed in table.drain_filter::<&str, _>(.., |key, _| stored_period_user(key).ok() == Some(user_id))? {
                        removed?;
                    }
                }

                counters::reset(&txn, user_id)?;
                let bytes = serde_json::to_vec(&account)?;
                meta.insert(key.as_str(), bytes.as_slice())?;
            }

            let server_id = meta
                .get("server_id")?
                .map(|value| String::from_utf8_lossy(value.value()).into_owned())
                .ok_or_else(|| StatsError::Invalid("stats store identity is missing".into()))?;
            result = StatsResetResult {
                server_id,
                user_id: user_id.into(),
                history_generation: account.generation,
            };
        }

        if changed {
            self.advance_notification(&txn, user_id)?;
        }

        txn.commit()?;

        if changed {
            self.notify_committed(user_id);
        }

        Ok(result)
    }

    pub(super) fn init_ledger(&self) -> Result<(), StatsError> {
        let txn = ::library::begin_write(&self.db)?;

        {
            let mut meta = txn.open_table(META)?;
            if meta.get("server_id")?.is_none() {
                let id = uuid::Uuid::new_v4().to_string();
                meta.insert("server_id", id.as_bytes())?;
            }

            txn.open_table(EVENTS)?;
            txn.open_table(CHANGES)?;
            txn.open_table(SESSIONS)?;
            txn.open_table(PERIODS)?;
            txn.open_table(PREFERENCES)?;
            txn.open_table(TRACK_METADATA)?;
            txn.open_table(ARTIST_METADATA)?;
            txn.open_table(GENRE_METADATA)?;
            if meta.get(GENRE_DURATION_POLICY)?.is_none() {
                // Only derived genre totals change. Immutable events, account
                // cursors, consent, and the aggregate-only legacy baseline stay
                // intact, including on a failed or interrupted migration.
                rebuild_genre_durations(&txn, None)?;
                meta.insert(GENRE_DURATION_POLICY, b"2".as_slice())?;
            }

            if meta.get(PRIMARY_ARTIST_POLICY)?.is_none() {
                // Artist credits in older snapshots can include band members
                // and production contributors. Rebuild their derived rankings
                // using the saved primary identity without changing history.
                rebuild_primary_artist_durations(&txn)?;
                meta.insert(PRIMARY_ARTIST_POLICY, b"2".as_slice())?;
            }
        }

        txn.commit()?;

        Ok(())
    }

    /// Revision numbers make preference retries safe. A stale enable cannot
    /// overwrite a newer disable delivered by this installation.
    pub fn set_device_preference(&self, user_id: &str, preference: DevicePreference) -> Result<DevicePreference, StatsError> {
        validate_id(&preference.device_id)?;
        let txn = ::library::begin_write(&self.db)?;
        let key = scoped_key(user_id, &preference.device_id);
        let result;
        let mut changed = false;

        {
            let mut table = txn.open_table(PREFERENCES)?;
            let existing = table
                .get(key.as_str())?
                .map(|value| serde_json::from_slice::<DevicePreference>(value.value()))
                .transpose()?;
            result = match existing {
                Some(existing) if existing.revision >= preference.revision => existing,
                _ => {
                    changed = true;
                    let bytes = serde_json::to_vec(&preference)?;
                    table.insert(key.as_str(), bytes.as_slice())?;
                    preference
                }
            };
        }

        if changed {
            self.advance_notification(&txn, user_id)?;
        }

        txn.commit()?;

        if changed {
            self.notify_committed(user_id);
        }

        Ok(result)
    }

    pub fn ingest_events(&self, user_id: &str, device_id: &str, generation: u64, batch: &[ListeningEvent]) -> Result<EventBatchResult, StatsError> {
        validate_id(device_id)?;

        if batch.len() > MAX_EVENT_BATCH {
            return Err(StatsError::Invalid("at most 200 listening events per batch".into()));
        }

        let txn = ::library::begin_write(&self.db)?;
        counters::check_legacy(&txn, user_id, device_id)?;
        let mut result = EventBatchResult::default();

        {
            let preferences = txn.open_table(PREFERENCES)?;
            let pref_key = scoped_key(user_id, device_id);
            if let Some(value) = preferences.get(pref_key.as_str())? {
                let preference: DevicePreference = serde_json::from_slice(value.value())?;
                if !preference.enabled {
                    return Err(StatsError::DeviceDisabled);
                }
            }

            let mut meta = txn.open_table(META)?;
            let account_key = scoped_key(user_id, "account");
            let mut account = match meta.get(account_key.as_str())? {
                Some(value) => serde_json::from_slice::<AccountState>(value.value())?,
                None => AccountState { cursor: 0, generation: 1 },
            };
            if generation != account.generation {
                return Err(StatsError::GenerationMismatch);
            }

            let mut events = txn.open_table(EVENTS)?;
            let mut changes = txn.open_table(CHANGES)?;
            let mut sessions = txn.open_table(SESSIONS)?;
            let mut periods = txn.open_table(PERIODS)?;
            // Decode each affected monthly/annual summary once per batch,
            // instead of repeatedly serializing large track maps per checkpoint.
            let mut period_cache = HashMap::new();
            let mut tracks = txn.open_table(TRACK_METADATA)?;
            let mut artists = txn.open_table(ARTIST_METADATA)?;
            let genre_metadata = txn.open_table(GENRE_METADATA)?;
            for event in batch {
                let validation = validate_event(event, device_id);
                if let Err(reason) = validation {
                    result.rejected.push(EventRejection {
                        event_id: event.event_id.clone(),
                        reason,
                    });
                    continue;
                }

                let event_key = scoped_key(user_id, &event.event_id);
                let existing = events
                    .get(event_key.as_str())?
                    .map(|value| serde_json::from_slice::<ListeningEvent>(value.value()))
                    .transpose()?;
                if let Some(existing) = existing {
                    if existing == *event {
                        result.accepted.push(event.event_id.clone());
                    } else {
                        result.rejected.push(EventRejection {
                            event_id: event.event_id.clone(),
                            reason: "event_id already exists with different contents".into(),
                        });
                    }

                    continue;
                }

                let session_key = scoped_key(user_id, &event.session_id);
                let metadata = session_metadata(event)?;
                let mut session = match sessions.get(session_key.as_str())? {
                    Some(value) => serde_json::from_slice::<SessionState>(value.value())?,
                    None => SessionState {
                        device_id: event.device_id.clone(),
                        track_id: event.track_id.clone(),
                        started_at_ms: event.session_started_at_ms,
                        track_duration_ms: event.track_duration_ms,
                        listened_ms: 0,
                        qualified: false,
                        metadata: metadata.clone(),
                    },
                };
                if session.device_id != event.device_id
                    || session.track_id != event.track_id
                    || session.started_at_ms != event.session_started_at_ms
                    || session.track_duration_ms != event.track_duration_ms
                    || session.metadata != metadata
                {
                    result.rejected.push(EventRejection {
                        event_id: event.event_id.clone(),
                        reason: "session identity or metadata does not match existing session".into(),
                    });
                    continue;
                }

                let genres = reporting_genres(&genre_metadata, user_id, event)?;
                let mut genre_offset = 0;
                for (year, month, milliseconds) in split_duration(event)? {
                    let genre_shares = genre_duration_shares(&genres, genre_offset, genre_offset + milliseconds);
                    update_ledger_period(
                        &mut periods,
                        &mut period_cache,
                        user_id,
                        year,
                        Some(month),
                        event,
                        milliseconds,
                        0,
                        &genre_shares,
                    )?;
                    update_ledger_period(
                        &mut periods,
                        &mut period_cache,
                        user_id,
                        year,
                        None,
                        event,
                        milliseconds,
                        0,
                        &genre_shares,
                    )?;
                    genre_offset += milliseconds;
                }

                session.listened_ms = session.listened_ms.saturating_add(event.listened_ms);
                let threshold = if session.track_duration_ms == 0 {
                    30_000
                } else {
                    30_000.min((session.track_duration_ms.saturating_add(1) / 2).max(1))
                };
                let newly_qualified = !session.qualified && session.listened_ms >= threshold;
                if newly_qualified {
                    // Attribute the single play to the session start, independent
                    // of which checkpoint arrives first or crosses the threshold.
                    let at = datetime(session.started_at_ms)?;
                    update_ledger_period(
                        &mut periods,
                        &mut period_cache,
                        user_id,
                        at.year(),
                        Some(at.month() as u8),
                        event,
                        0,
                        1,
                        &[],
                    )?;
                    update_ledger_period(&mut periods, &mut period_cache, user_id, at.year(), None, event, 0, 1, &[])?;
                    session.qualified = true;
                }

                counters::add_legacy(&txn, user_id, event, newly_qualified)?;
                let bytes = serde_json::to_vec(event)?;
                events.insert(event_key.as_str(), bytes.as_slice())?;
                account.cursor = account
                    .cursor
                    .checked_add(1)
                    .ok_or_else(|| StatsError::Invalid("stats cursor exhausted".into()))?;
                let change_key = cursor_key(user_id, account.cursor);
                changes.insert(change_key.as_str(), event.event_id.as_bytes())?;
                let session_bytes = serde_json::to_vec(&session)?;
                sessions.insert(session_key.as_str(), session_bytes.as_slice())?;
                let track_key = scoped_key(user_id, &event.track_id);
                tracks.insert(track_key.as_str(), bytes.as_slice())?;
                if let Some((id, name)) = primary_artist(event) {
                    let key = scoped_key(user_id, id);
                    artists.insert(key.as_str(), name.as_bytes())?;
                }

                result.accepted.push(event.event_id.clone());
            }

            for (key, stats) in period_cache {
                let bytes = serde_json::to_vec(&stats)?;
                periods.insert(key.as_str(), bytes.as_slice())?;
            }

            let bytes = serde_json::to_vec(&account)?;
            meta.insert(account_key.as_str(), bytes.as_slice())?;
        }

        // Acknowledgments are only returned after a successful durable commit.
        if !result.accepted.is_empty() {
            self.advance_notification(&txn, user_id)?;
        }

        txn.commit()?;

        if !result.accepted.is_empty() {
            self.notify_committed(user_id);
        }

        Ok(result)
    }

    pub fn sync_events(
        &self,
        user_id: &str,
        after: u64,
        limit: usize,
        collection_enabled: bool,
        device_id: Option<&str>,
    ) -> Result<StatsSyncPage, StatsError> {
        if let Some(device_id) = device_id {
            validate_id(device_id)?;
        }

        let txn = self.db.begin_read()?;
        if counters::legacy_retired(&txn, user_id)? {
            return Err(StatsError::ProtocolRetired);
        }

        let meta = txn.open_table(META)?;
        let server_id = meta
            .get("server_id")?
            .map(|value| String::from_utf8_lossy(value.value()).into_owned())
            .ok_or_else(|| StatsError::Invalid("stats store identity is missing".into()))?;
        let key = scoped_key(user_id, "account");
        let account = match meta.get(key.as_str())? {
            Some(value) => serde_json::from_slice::<AccountState>(value.value())?,
            None => AccountState { cursor: 0, generation: 1 },
        };
        if after > account.cursor {
            return Err(StatsError::Invalid("stats cursor is ahead of account history".into()));
        }

        let mut page = StatsSyncPage {
            server_id,
            user_id: user_id.into(),
            collection_enabled,
            history_generation: account.generation,
            events: Vec::new(),
            next_cursor: after,
            has_more: false,
            genre_metadata: HashMap::new(),
            device_enabled: None,
            preference_revision: None,
        };
        if let Some(device_id) = device_id {
            let table = txn.open_table(PREFERENCES)?;
            let key = scoped_key(user_id, device_id);
            let preference = match table.get(key.as_str())? {
                Some(value) => serde_json::from_slice::<DevicePreference>(value.value())?,
                None => DevicePreference {
                    device_id: device_id.into(),
                    enabled: true,
                    revision: 0,
                },
            };
            page.device_enabled = Some(preference.enabled);
            page.preference_revision = Some(preference.revision);
        }

        let changes = txn.open_table(CHANGES)?;
        let stored_events = txn.open_table(EVENTS)?;
        let prefix = account_prefix(user_id);
        let start = cursor_key(user_id, after.saturating_add(1));
        for item in changes.range(start.as_str()..)? {
            let (key, value) = item?;
            if !key.value().starts_with(&prefix) {
                break;
            }

            if page.events.len() >= limit.clamp(1, MAX_EVENT_BATCH) {
                page.has_more = true;
                break;
            }

            let cursor = key.value()[prefix.len()..]
                .parse::<u64>()
                .map_err(|_| StatsError::Invalid("invalid stored stats cursor".into()))?;
            let event_id = std::str::from_utf8(value.value()).map_err(|_| StatsError::Invalid("invalid stored event reference".into()))?;
            let event_key = scoped_key(user_id, event_id);
            let stored_event = stored_events
                .get(event_key.as_str())?
                .ok_or_else(|| StatsError::Invalid("stored stats event is missing".into()))?;
            page.events.push(ListeningChange {
                cursor,
                event: serde_json::from_slice(stored_event.value())?,
            });
            page.next_cursor = cursor;
        }

        let genre_metadata = txn.open_table(GENRE_METADATA)?;
        for change in &page.events {
            let track_id = &change.event.track_id;
            if page.genre_metadata.contains_key(track_id) {
                continue;
            }

            let key = scoped_key(user_id, track_id);
            if let Some(value) = genre_metadata.get(key.as_str())? {
                page.genre_metadata.insert(track_id.clone(), serde_json::from_slice(value.value())?);
            }
        }

        Ok(page)
    }

    pub(super) fn get_ledger_period(&self, user_id: &str, year: i32, month: Option<u8>) -> Result<Option<UserPeriodStats>, StatsError> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(PERIODS)?;
        let key = stats_key(user_id, year, month);
        let result = table
            .get(key.as_str())?
            .map(|value| serde_json::from_slice(value.value()).map_err(StatsError::from))
            .transpose();
        result
    }

    pub fn track_snapshot(&self, user_id: &str, track_id: &str) -> Result<Option<ListeningEvent>, StatsError> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(TRACK_METADATA)?;
        let key = scoped_key(user_id, track_id);
        let result = table
            .get(key.as_str())?
            .map(|value| serde_json::from_slice(value.value()).map_err(StatsError::from))
            .transpose();
        result
    }

    pub fn artist_snapshot(&self, user_id: &str, artist_id: &str) -> Result<Option<String>, StatsError> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(ARTIST_METADATA)?;
        let key = scoped_key(user_id, artist_id);
        let result = table.get(key.as_str())?.map(|value| String::from_utf8_lossy(value.value()).into_owned());

        Ok(result)
    }

    /// These IDs come from this account's immutable history, including tracks
    /// no longer in the library. Callers must only resolve exact catalog matches.
    pub fn listening_track_ids(&self, user_id: &str) -> Result<Vec<String>, StatsError> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(TRACK_METADATA)?;
        let prefix = account_prefix(user_id);
        let mut ids = Vec::new();
        for item in table.range(prefix.as_str()..)? {
            let (key, _) = item?;
            let Some(id) = key.value().strip_prefix(&prefix) else {
                break;
            };

            ids.push(id.to_owned());
        }

        Ok(ids)
    }

    /// Replace only the reporting projection, preserving original event/session
    /// snapshots and deduplication identities. Empty metadata is a valid override.
    pub fn update_genre_metadata(&self, user_id: &str, metadata: &HashMap<String, Vec<String>>) -> Result<(), StatsError> {
        if metadata.is_empty() {
            return Ok(());
        }

        let txn = ::library::begin_write(&self.db)?;
        let mut changed = false;

        {
            let tracks = txn.open_table(TRACK_METADATA)?;
            let mut genres = txn.open_table(GENRE_METADATA)?;
            for (track_id, raw) in metadata {
                let key = scoped_key(user_id, track_id);
                if tracks.get(key.as_str())?.is_none() {
                    continue;
                }

                let canonical = canonical_genres(raw);
                let existing = genres
                    .get(key.as_str())?
                    .map(|value| serde_json::from_slice::<Vec<String>>(value.value()))
                    .transpose()?;
                if existing.as_ref() == Some(&canonical) {
                    continue;
                }

                let bytes = serde_json::to_vec(&canonical)?;
                genres.insert(key.as_str(), bytes.as_slice())?;
                changed = true;
            }
        }

        if changed {
            rebuild_genre_durations(&txn, Some(user_id))?;
            counters::genres_changed(&txn, user_id)?;
            self.advance_notification(&txn, user_id)?;
        }

        txn.commit()?;

        if changed {
            self.notify_committed(user_id);
        }

        Ok(())
    }

    pub fn genre_metadata(&self, user_id: &str) -> Result<HashMap<String, Vec<String>>, StatsError> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(GENRE_METADATA)?;
        let prefix = account_prefix(user_id);
        let mut metadata = HashMap::new();
        for item in table.range(prefix.as_str()..)? {
            let (key, value) = item?;
            let Some(id) = key.value().strip_prefix(&prefix) else {
                break;
            };

            metadata.insert(id.to_owned(), serde_json::from_slice(value.value())?);
        }

        Ok(metadata)
    }
}

pub(super) fn account_prefix(user_id: &str) -> String {
    format!("{}:{}:", user_id.len(), user_id)
}

pub(super) fn scoped_key(user_id: &str, id: &str) -> String {
    format!("{}{id}", account_prefix(user_id))
}

fn cursor_key(user_id: &str, cursor: u64) -> String {
    format!("{}{:020}", account_prefix(user_id), cursor)
}

pub(super) fn validate_id(id: &str) -> Result<(), StatsError> {
    if id.is_empty() || id.len() > 256 || id.chars().any(char::is_control) {
        return Err(StatsError::Invalid("invalid stats identifier".into()));
    }

    Ok(())
}

pub(super) fn validate_event(event: &ListeningEvent, device_id: &str) -> Result<(), String> {
    for id in [&event.event_id, &event.session_id, &event.device_id, &event.track_id] {
        validate_id(id).map_err(|err| err.to_string())?;
    }

    if event.device_id != device_id {
        return Err("event device does not match request device".into());
    }

    if event.rule_version != 1 {
        return Err("unsupported listening rule version".into());
    }

    if event.title.len() > 4096
        || event.artist_name.len() > 4096
        || event.album_title.len() > 4096
        || event.artist_id.len() > 256
        || event.album_id.len() > 256
        || event.genres.len() > 64
        || event.genres.iter().any(|genre| genre.len() > 256)
        || event.artists.len() > 64
        || event.artists.iter().any(|artist| artist.id.len() > 256 || artist.name.len() > 4096)
    {
        return Err("listening metadata exceeds size limits".into());
    }

    if event
        .end_reason
        .as_deref()
        .is_some_and(|reason| !matches!(reason, "finished" | "skipped" | "stopped" | "interrupted"))
    {
        return Err("invalid session end reason".into());
    }

    if event.session_started_at_ms > event.started_at_ms
        || event.started_at_ms > event.ended_at_ms
        || event.session_started_at_ms < 0
        || datetime(event.session_started_at_ms).is_err()
        || datetime(event.ended_at_ms).is_err()
    {
        return Err("invalid listening timestamps".into());
    }

    let interval = event.ended_at_ms - event.started_at_ms;
    if event.listened_ms > 3_600_000
        || interval > 86_400_000
        || event.track_duration_ms > 604_800_000
        || (event.listened_ms == 0 && event.end_reason.is_none())
        || (event.listened_ms > 0 && interval == 0)
        || event.listened_ms > interval as u64 + 5_000
    {
        return Err("invalid listening duration".into());
    }

    Ok(())
}

pub(super) fn datetime(ms: i64) -> Result<OffsetDateTime, StatsError> {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .map_err(|_| StatsError::Invalid("timestamp is outside supported calendar range".into()))
}

fn session_metadata(event: &ListeningEvent) -> Result<String, StatsError> {
    // Match the client database's fixed session snapshot. Changing a snapshot
    // midway through a session would make the replay impossible to reconcile.
    Ok(serde_json::to_string(&(
        &event.title,
        &event.artist_id,
        &event.artist_name,
        &event.album_id,
        &event.album_title,
        &event.artists,
        &event.genres,
    ))?)
}

pub(super) fn primary_artist(event: &ListeningEvent) -> Option<(&str, &str)> {
    let id = event.artist_id.trim();
    let name = event.artist_name.trim();

    if !id.is_empty() {
        // Display metadata may contain a joined credit string. The matching
        // primary credit supplies the band's name without adding contributors.
        let display_name = event
            .artists
            .iter()
            .find(|artist| artist.id.trim() == id && !artist.name.trim().is_empty())
            .map(|artist| artist.name.trim())
            .unwrap_or(if name.is_empty() { id } else { name });
        return Some((id, display_name));
    }

    if !name.is_empty() {
        return Some((name, name));
    }

    event.artists.iter().find_map(|artist| {
        let id = artist.id.trim();
        let name = artist.name.trim();
        if id.is_empty() && name.is_empty() {
            None
        } else {
            Some((if id.is_empty() { name } else { id }, if name.is_empty() { id } else { name }))
        }
    })
}

/// Proportionally distribute consumed duration across UTC month boundaries.
/// Integer allocation preserves the event's exact total even at a year boundary.
pub(super) fn split_duration(event: &ListeningEvent) -> Result<Vec<(i32, u8, u64)>, StatsError> {
    if event.listened_ms == 0 {
        return Ok(Vec::new());
    }

    let elapsed = (event.ended_at_ms - event.started_at_ms) as u64;
    let mut output = Vec::new();
    let mut position = event.started_at_ms;
    let mut assigned = 0;
    while position < event.ended_at_ms {
        let at = datetime(position)?;
        let (year, month) = if at.month() == Month::December {
            (at.year() + 1, Month::January)
        } else {
            (at.year(), at.month().next())
        };
        let boundary = Date::from_calendar_date(year, month, 1)
            .map(|date| date.midnight().assume_utc().unix_timestamp_nanos() / 1_000_000)
            .unwrap_or(i128::from(event.ended_at_ms));
        let end = event.ended_at_ms.min(boundary as i64);
        let milliseconds = if end == event.ended_at_ms {
            event.listened_ms - assigned
        } else {
            (u128::from(event.listened_ms) * (end - position) as u128 / u128::from(elapsed)) as u64
        };
        assigned += milliseconds;
        output.push((at.year(), at.month() as u8, milliseconds));
        position = end;
    }

    Ok(output)
}

/// Canonicalize labels only for reporting; raw session snapshots retain their
/// original labels so retries and replication keep the same event identity.
pub(super) fn canonical_genres(raw: &[String]) -> Vec<String> {
    let normalized: BTreeSet<String> = raw
        .iter()
        .map(|genre| genre.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase())
        .filter(|genre| !genre.is_empty())
        .collect();
    normalized
        .into_iter()
        .map(|genre| {
            genre
                .split(' ')
                .map(|word| {
                    let mut chars = word.chars();
                    let first = chars.next().expect("canonical words are not empty");
                    first.to_uppercase().collect::<String>() + chars.as_str()
                })
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect()
}

/// Allocate an event's finite duration once across its distinct tags. Using
/// differences of cumulative shares also preserves each tag's exact total when
/// that event is split between monthly and annual reporting periods.
pub(super) fn genre_duration_shares(genres: &[String], start: u64, end: u64) -> Vec<(&str, u64)> {
    if genres.is_empty() || start == end {
        return Vec::new();
    }

    let count = genres.len() as u64;
    genres
        .iter()
        .enumerate()
        .map(|(index, genre)| {
            let index = index as u64;
            let before = start / count + u64::from(index < start % count);
            let after = end / count + u64::from(index < end % count);
            (genre.as_str(), after - before)
        })
        .collect()
}

fn update_ledger_period(
    table: &mut redb::Table<&str, &[u8]>,
    cache: &mut HashMap<String, UserPeriodStats>,
    user_id: &str,
    year: i32,
    month: Option<u8>,
    event: &ListeningEvent,
    milliseconds: u64,
    plays: u64,
    genre_shares: &[(&str, u64)],
) -> Result<(), StatsError> {
    let key = stats_key(user_id, year, month);
    if !cache.contains_key(&key) {
        let stats = match table.get(key.as_str())? {
            Some(value) => serde_json::from_slice::<UserPeriodStats>(value.value())?,
            None => UserPeriodStats::default(),
        };
        cache.insert(key.clone(), stats);
    }

    let stats = cache.get_mut(&key).expect("period inserted above");
    stats.total_ms = stats.total_ms.saturating_add(milliseconds);
    add_count(&mut stats.track_ms, &event.track_id, milliseconds);
    if let Some((artist, _)) = primary_artist(event) {
        add_count(&mut stats.artist_ms, artist, milliseconds);
    }

    for (genre, share) in genre_shares {
        add_count(&mut stats.genre_ms, genre, *share);
    }

    add_count(&mut stats.track_plays, &event.track_id, plays);

    Ok(())
}

pub(super) fn add_count(map: &mut std::collections::HashMap<String, u64>, id: &str, value: u64) {
    if value == 0 || id.is_empty() {
        return;
    }

    let total = map.entry(id.into()).or_default();
    *total = total.saturating_add(value);
}

#[cfg(test)]
#[path = "tests/mod.rs"]
mod tests;
