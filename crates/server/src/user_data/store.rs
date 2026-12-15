use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use redb::{CommitError, Database, DatabaseError, ReadableTable, StorageError, TableDefinition, TableError, TransactionError};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use uuid::Uuid;

use super::*;
use crate::state::Playlist;

// The original, unscoped tables deliberately remain untouched. Their records do
// not identify an owner, so assigning them to any account would disclose data.
const PLAYLISTS_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("user_playlists_v2");
const PLAYLIST_IMAGES_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("user_playlist_images_v2");
const LIKES_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("user_likes_v2");
const PLAYBACK_SETTINGS_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("user_playback_settings_v2");
// Revisions live outside bincode playlist records so existing databases retain
// their exact serialization format across upgrades.
const COLLECTION_REVISIONS: TableDefinition<&str, u64> = TableDefinition::new("user_collection_revisions_v1");
const PLAYLIST_REVISIONS: TableDefinition<&str, u64> = TableDefinition::new("user_playlist_revisions_v1");
pub(super) const MAX_PLAYLISTS_PER_USER: usize = 100;
pub(super) const MAX_PLAYLIST_TRACKS: usize = 5000;
pub(super) const MAX_PLAYLIST_TRACK_ID_BYTES: usize = 128;
const MAX_PLAYLIST_NAME_BYTES: usize = 256;
const MAX_PLAYLIST_DESCRIPTION_BYTES: usize = 2048;
const MAX_PLAYLIST_RECORD_BYTES: usize = 256 * 1024;

#[derive(Clone, Debug, Serialize)]
pub struct VersionedPlaylist {
    #[serde(flatten)]
    pub playlist: Playlist,
    pub revision: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct CollectionLikeState {
    pub track_id: String,
    pub liked: bool,
    pub updated_at: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct CollectionSnapshot {
    pub user_id: String,
    pub revision: u64,
    pub likes: Vec<CollectionLikeState>,
    pub playlists: Vec<VersionedPlaylist>,
}

/// Owns a subscriber's channel lifetime. The store retains only weak channel
/// references, so disconnected accounts do not accumulate queues in memory.
pub struct CollectionSubscription {
    pub receiver: broadcast::Receiver<u64>,
    _sender: Arc<broadcast::Sender<u64>>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct PlaybackSettings {
    pub repeat_mode: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LikeState {
    #[serde(default = "default_liked")]
    pub liked: bool,
    #[serde(default)]
    pub updated_at: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlaylistImage {
    pub content_type: String,
    pub bytes: Vec<u8>,
    pub updated_at: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct LegacyPlaylist {
    id: String,
    name: String,
    #[serde(default)]
    track_ids: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PlaylistWithImageRefLegacy {
    id: String,
    name: String,
    #[serde(default)]
    track_ids: Vec<String>,
    #[serde(default)]
    image_ref: Option<String>,
}

impl LikeState {
    pub fn with_state(liked: bool) -> Self {
        Self {
            liked,
            updated_at: now_millis(),
        }
    }
}

#[derive(Clone)]
pub struct UserDataStore {
    pub(super) db: Arc<Database>,
    subscribers: Arc<Mutex<HashMap<String, Weak<broadcast::Sender<u64>>>>>,
}

impl UserDataStore {
    pub fn new(db: Arc<Database>) -> Self {
        Self {
            db,
            subscribers: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn init_tables(&self) -> Result<(), UserDataError> {
        let write_txn = ::library::begin_write(&self.db)?;

        {
            let _ = write_txn.open_table(PLAYLISTS_TABLE)?;
            let _ = write_txn.open_table(PLAYLIST_IMAGES_TABLE)?;
            let _ = write_txn.open_table(LIKES_TABLE)?;
            let _ = write_txn.open_table(PLAYBACK_SETTINGS_TABLE)?;
            let _ = write_txn.open_table(COLLECTION_REVISIONS)?;
            let _ = write_txn.open_table(PLAYLIST_REVISIONS)?;
            account_data::init_tables(&write_txn)?;
            playback_data::init_tables(&write_txn)?;
        }

        write_txn.commit()?;

        let read_txn = self.db.begin_read()?;
        let mut legacy_rows = 0;
        for table_name in ["playlists", "playlist_images", "likes", "playback_settings"] {
            match read_txn.open_table(TableDefinition::<&str, &[u8]>::new(table_name)) {
                Ok(table) => legacy_rows += table.len()?,
                Err(TableError::TableDoesNotExist(_)) => {}
                Err(err) => return Err(err.into()),
            }
        }

        if legacy_rows > 0 {
            tracing::warn!(
                legacy_rows,
                "Legacy shared personalization data has no account owner; preserved unassigned and inaccessible to \
                    accounts. Ownership must be explicitly resolved before any migration."
            );
        }

        Ok(())
    }

    pub fn subscribe_collections(&self, user_id: &str) -> CollectionSubscription {
        let mut subscribers = self.subscribers.lock().unwrap_or_else(|err| err.into_inner());
        subscribers.retain(|_, sender| sender.strong_count() > 0);
        let sender = subscribers.get(user_id).and_then(Weak::upgrade).unwrap_or_else(|| {
            let (sender, _) = broadcast::channel(64);
            let sender = Arc::new(sender);
            subscribers.insert(user_id.to_owned(), Arc::downgrade(&sender));
            sender
        });

        CollectionSubscription {
            receiver: sender.subscribe(),
            _sender: sender,
        }
    }

    pub fn collection_revision(&self, user_id: &str) -> Result<u64, UserDataError> {
        let txn = self.db.begin_read()?;
        let revision = match txn.open_table(COLLECTION_REVISIONS) {
            Ok(table) => Ok(table.get(user_id)?.map(|value| value.value()).unwrap_or(0)),
            Err(TableError::TableDoesNotExist(_)) => Ok(0),
            Err(err) => Err(err.into()),
        };
        revision
    }

    /// All personal state and its revision come from a single database snapshot.
    pub fn collection_snapshot(&self, user_id: &str) -> Result<CollectionSnapshot, UserDataError> {
        let txn = self.db.begin_read()?;
        let revision = txn
            .open_table(COLLECTION_REVISIONS)?
            .get(user_id)?
            .map(|value| value.value())
            .unwrap_or(0);
        let revisions = txn.open_table(PLAYLIST_REVISIONS)?;
        let playlists_table = txn.open_table(PLAYLISTS_TABLE)?;
        let likes_table = txn.open_table(LIKES_TABLE)?;
        let prefix = user_prefix(user_id);
        let mut playlists = Vec::new();
        let mut likes = Vec::new();
        for entry in playlists_table.range(prefix.as_str()..)? {
            let (key, value) = entry?;
            if !key.value().starts_with(&prefix) {
                break;
            }

            playlists.push(VersionedPlaylist {
                playlist: decode_playlist(value.value())?,
                revision: revisions.get(key.value())?.map(|value| value.value()).unwrap_or(0),
            });
        }

        for entry in likes_table.range(prefix.as_str()..)? {
            let (key, value) = entry?;
            let Some(track_id) = key.value().strip_prefix(&prefix) else {
                break;
            };

            let state = decode_like_state(value.value());
            likes.push(CollectionLikeState {
                track_id: track_id.to_owned(),
                liked: state.liked,
                updated_at: state.updated_at,
            });
        }

        Ok(CollectionSnapshot {
            user_id: user_id.to_owned(),
            revision,
            likes,
            playlists,
        })
    }

    pub fn versioned_playlist(&self, user_id: &str, playlist_id: &str) -> Result<Option<VersionedPlaylist>, UserDataError> {
        let txn = self.db.begin_read()?;
        let key = user_key(user_id, playlist_id);
        let table = txn.open_table(PLAYLISTS_TABLE)?;
        let playlist = match table.get(key.as_str())? {
            Some(value) => decode_playlist(value.value())?,
            None => return Ok(None),
        };

        let revisions = txn.open_table(PLAYLIST_REVISIONS)?;
        let revision = revisions.get(key.as_str())?.map(|value| value.value()).unwrap_or(0);

        Ok(Some(VersionedPlaylist { playlist, revision }))
    }

    pub(super) fn notify_account_change(&self, user_id: &str, revision: u64) {
        let sender = self
            .subscribers
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .get(user_id)
            .and_then(Weak::upgrade);
        if let Some(sender) = sender {
            let _ = sender.send(revision);
        }
    }

    fn commit_collections(
        &self,
        txn: ::library::AdmittedWriteTransaction<'_>,
        user_id: &str,
        playlist_id: Option<&str>,
    ) -> Result<(), UserDataError> {
        let revision = {
            let mut revisions = txn.open_table(COLLECTION_REVISIONS)?;
            let current = revisions.get(user_id)?.map(|value| value.value()).unwrap_or(0);
            let revision = current.checked_add(1).ok_or(UserDataError::RevisionExhausted)?;
            revisions.insert(user_id, revision)?;
            revision
        };
        if let Some(playlist_id) = playlist_id {
            txn.open_table(PLAYLIST_REVISIONS)?
                .insert(user_key(user_id, playlist_id).as_str(), revision)?;
        }

        txn.commit()?;

        // Runs in the committing store operation, including when its requesting
        // HTTP future is dropped. SSE revision checks also repair notification loss.
        let sender = self
            .subscribers
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .get(user_id)
            .and_then(Weak::upgrade);
        if let Some(sender) = sender {
            let _ = sender.send(revision);
        }

        Ok(())
    }

    pub fn list_playlists(&self, user_id: &str) -> Result<Vec<Playlist>, UserDataError> {
        let read_txn = self.db.begin_read()?;
        let table = match read_txn.open_table(PLAYLISTS_TABLE) {
            Ok(table) => table,
            Err(TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
            Err(err) => return Err(err.into()),
        };

        let mut items = Vec::new();
        let prefix = user_prefix(user_id);
        for entry in table.range(prefix.as_str()..)? {
            let entry = entry?;
            if !entry.0.value().starts_with(&prefix) {
                break;
            }

            let playlist = decode_playlist(entry.1.value())?;
            items.push(playlist);
        }

        Ok(items)
    }

    pub fn get_playlist(&self, user_id: &str, playlist_id: &str) -> Result<Option<Playlist>, UserDataError> {
        let read_txn = self.db.begin_read()?;
        let table = match read_txn.open_table(PLAYLISTS_TABLE) {
            Ok(table) => table,
            Err(TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(err) => return Err(err.into()),
        };

        let key = user_key(user_id, playlist_id);
        let playlist = match table.get(key.as_str())? {
            Some(value) => Some(decode_playlist(value.value())?),
            None => None,
        };

        Ok(playlist)
    }

    pub fn create_playlist(
        &self,
        user_id: &str,
        name: String,
        description: Option<String>,
        track_ids: Vec<String>,
    ) -> Result<Playlist, UserDataError> {
        validate_playlist_input(Some(&name), description.as_deref(), Some(&track_ids))?;
        let playlist = Playlist {
            id: Uuid::new_v4().to_string(),
            name,
            track_ids,
            description: normalize_optional_text(description),
            image_ref: None,
        };
        let write_txn = ::library::begin_write(&self.db)?;

        {
            let mut table = write_txn.open_table(PLAYLISTS_TABLE)?;
            let prefix = user_prefix(user_id);
            let mut own_playlists = 0;
            for entry in table.range(prefix.as_str()..)? {
                let (key, _) = entry?;
                if !key.value().starts_with(&prefix) {
                    break;
                }
                own_playlists += 1;
                if own_playlists >= MAX_PLAYLISTS_PER_USER {
                    return Err(UserDataError::Invalid("playlist limit exceeded".into()));
                }
            }
            let bytes = encode_playlist_with_limit(&playlist)?;
            let key = user_key(user_id, &playlist.id);
            table.insert(key.as_str(), bytes.as_slice())?;
        }

        self.commit_collections(write_txn, user_id, Some(&playlist.id))?;

        Ok(playlist)
    }

    #[cfg(test)]
    pub fn update_playlist(
        &self,
        user_id: &str,
        playlist_id: &str,
        name: Option<String>,
        description: Option<String>,
        track_ids: Option<Vec<String>>,
    ) -> Result<Option<Playlist>, UserDataError> {
        self.update_playlist_inner(user_id, playlist_id, name, description, track_ids, None, false)
    }

    pub fn update_playlist_checked(
        &self,
        user_id: &str,
        playlist_id: &str,
        name: Option<String>,
        description: Option<String>,
        track_ids: Option<Vec<String>>,
        expected_revision: Option<u64>,
    ) -> Result<Option<Playlist>, UserDataError> {
        self.update_playlist_inner(user_id, playlist_id, name, description, track_ids, expected_revision, true)
    }

    fn update_playlist_inner(
        &self,
        user_id: &str,
        playlist_id: &str,
        name: Option<String>,
        description: Option<String>,
        track_ids: Option<Vec<String>>,
        expected_revision: Option<u64>,
        require_precondition: bool,
    ) -> Result<Option<Playlist>, UserDataError> {
        validate_playlist_input(name.as_deref(), description.as_deref(), track_ids.as_deref())?;
        let write_txn = ::library::begin_write(&self.db)?;
        let updated = {
            let mut table = match write_txn.open_table(PLAYLISTS_TABLE) {
                Ok(table) => table,
                Err(TableError::TableDoesNotExist(_)) => return Ok(None),
                Err(err) => return Err(err.into()),
            };

            let key = user_key(user_id, playlist_id);
            let mut playlist = match table.get(key.as_str())? {
                Some(value) => decode_playlist(value.value())?,
                None => return Ok(None),
            };

            if require_precondition && track_ids.is_some() && expected_revision.is_none() {
                return Err(UserDataError::PreconditionRequired);
            }

            if let Some(expected) = expected_revision {
                let current = write_txn
                    .open_table(PLAYLIST_REVISIONS)?
                    .get(key.as_str())?
                    .map(|value| value.value())
                    .unwrap_or(0);
                if expected != current {
                    return Err(UserDataError::PlaylistConflict);
                }
            }

            let previous = encode_value(&playlist)?;
            if let Some(name) = name {
                playlist.name = name;
            }

            if let Some(description) = description {
                playlist.description = normalize_optional_text(Some(description));
            }

            if let Some(track_ids) = track_ids {
                playlist.track_ids = track_ids;
            }

            let bytes = encode_playlist_with_limit(&playlist)?;
            if previous == bytes {
                return Ok(Some(playlist));
            }

            table.insert(key.as_str(), bytes.as_slice())?;
            playlist
        };

        self.commit_collections(write_txn, user_id, Some(playlist_id))?;

        Ok(Some(updated))
    }

    /// Adds/removes tracks against the current committed playlist, without
    /// replacing another client's edits. Repeating an operation is a no-op.
    pub fn change_playlist_tracks(
        &self,
        user_id: &str,
        playlist_id: &str,
        track_ids: Vec<String>,
        add: bool,
    ) -> Result<Option<Playlist>, UserDataError> {
        validate_track_ids(&track_ids)?;
        let txn = ::library::begin_write(&self.db)?;
        let key = user_key(user_id, playlist_id);
        let updated = {
            let mut table = txn.open_table(PLAYLISTS_TABLE)?;
            let mut playlist = match table.get(key.as_str())? {
                Some(value) => decode_playlist(value.value())?,
                None => return Ok(None),
            };

            let previous = playlist.track_ids.clone();
            if add {
                let mut existing: HashSet<String> = playlist.track_ids.iter().cloned().collect();
                for id in track_ids {
                    if !id.trim().is_empty() && existing.insert(id.clone()) {
                        playlist.track_ids.push(id);
                    }
                }
                if playlist.track_ids.len() > MAX_PLAYLIST_TRACKS {
                    return Err(UserDataError::Invalid("playlist track limit exceeded".into()));
                }
            } else {
                let removed: HashSet<String> = track_ids.into_iter().collect();
                playlist.track_ids.retain(|id| !removed.contains(id));
            }

            if previous == playlist.track_ids {
                return Ok(Some(playlist));
            }

            table.insert(key.as_str(), encode_playlist_with_limit(&playlist)?.as_slice())?;
            playlist
        };

        self.commit_collections(txn, user_id, Some(playlist_id))?;

        Ok(Some(updated))
    }

    pub fn get_playlist_image(&self, user_id: &str, playlist_id: &str) -> Result<Option<PlaylistImage>, UserDataError> {
        let read_txn = self.db.begin_read()?;
        let key = user_key(user_id, playlist_id);
        let playlists = match read_txn.open_table(PLAYLISTS_TABLE) {
            Ok(table) => table,
            Err(TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        if playlists.get(key.as_str())?.is_none() {
            return Ok(None);
        }

        let table = match read_txn.open_table(PLAYLIST_IMAGES_TABLE) {
            Ok(table) => table,
            Err(TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(err) => return Err(err.into()),
        };

        let image = match table.get(key.as_str())? {
            Some(value) => Some(decode_value(value.value())?),
            None => None,
        };

        Ok(image)
    }

    pub fn set_playlist_image(
        &self,
        user_id: &str,
        playlist_id: &str,
        content_type: String,
        bytes: Vec<u8>,
    ) -> Result<Option<Playlist>, UserDataError> {
        let updated_at = now_millis();
        let image = PlaylistImage {
            content_type,
            bytes,
            updated_at,
        };
        let write_txn = ::library::begin_write(&self.db)?;
        let key = user_key(user_id, playlist_id);
        let updated = {
            let playlist = {
                let mut table = match write_txn.open_table(PLAYLISTS_TABLE) {
                    Ok(table) => table,
                    Err(TableError::TableDoesNotExist(_)) => return Ok(None),
                    Err(err) => return Err(err.into()),
                };

                let mut playlist = match table.get(key.as_str())? {
                    Some(value) => decode_playlist(value.value())?,
                    None => return Ok(None),
                };

                playlist.image_ref = Some(format!("{}-{}", updated_at, Uuid::new_v4()));
                let playlist_bytes = encode_playlist_with_limit(&playlist)?;
                table.insert(key.as_str(), playlist_bytes.as_slice())?;
                playlist
            };

            {
                let mut table = write_txn.open_table(PLAYLIST_IMAGES_TABLE)?;
                let image_bytes = encode_value(&image)?;
                table.insert(key.as_str(), image_bytes.as_slice())?;
            }

            playlist
        };

        self.commit_collections(write_txn, user_id, Some(playlist_id))?;

        Ok(Some(updated))
    }

    pub fn clear_playlist_image(&self, user_id: &str, playlist_id: &str) -> Result<Option<Playlist>, UserDataError> {
        let write_txn = ::library::begin_write(&self.db)?;
        let key = user_key(user_id, playlist_id);
        let updated = {
            let playlist = {
                let mut table = match write_txn.open_table(PLAYLISTS_TABLE) {
                    Ok(table) => table,
                    Err(TableError::TableDoesNotExist(_)) => return Ok(None),
                    Err(err) => return Err(err.into()),
                };

                let mut playlist = match table.get(key.as_str())? {
                    Some(value) => decode_playlist(value.value())?,
                    None => return Ok(None),
                };
                if playlist.image_ref.is_none() {
                    return Ok(Some(playlist));
                }

                playlist.image_ref = None;
                let playlist_bytes = encode_value(&playlist)?;
                table.insert(key.as_str(), playlist_bytes.as_slice())?;
                playlist
            };

            {
                let mut table = write_txn.open_table(PLAYLIST_IMAGES_TABLE)?;
                let _ = table.remove(key.as_str())?;
            }

            playlist
        };

        self.commit_collections(write_txn, user_id, Some(playlist_id))?;

        Ok(Some(updated))
    }

    pub fn delete_playlist(&self, user_id: &str, playlist_id: &str) -> Result<bool, UserDataError> {
        let write_txn = ::library::begin_write(&self.db)?;
        let key = user_key(user_id, playlist_id);
        let deleted = {
            let removed = {
                let mut table = match write_txn.open_table(PLAYLISTS_TABLE) {
                    Ok(table) => table,
                    Err(TableError::TableDoesNotExist(_)) => return Ok(false),
                    Err(err) => return Err(err.into()),
                };

                let removed = table.remove(key.as_str())?.is_some();
                removed
            };
            if removed {
                let mut images = write_txn.open_table(PLAYLIST_IMAGES_TABLE)?;
                let _ = images.remove(key.as_str())?;
            }

            removed
        };
        if !deleted {
            return Ok(false);
        }

        self.commit_collections(write_txn, user_id, Some(playlist_id))?;

        Ok(deleted)
    }

    pub fn list_likes(&self, user_id: &str) -> Result<Vec<String>, UserDataError> {
        let mut liked_states: Vec<_> = self.list_like_states(user_id)?.into_iter().filter(|(_, state)| state.liked).collect();
        liked_states.sort_by(|left, right| right.1.updated_at.cmp(&left.1.updated_at).then_with(|| left.0.cmp(&right.0)));

        Ok(liked_states.into_iter().map(|(track_id, _)| track_id).collect())
    }

    pub fn list_like_states(&self, user_id: &str) -> Result<Vec<(String, LikeState)>, UserDataError> {
        let read_txn = self.db.begin_read()?;
        let table = match read_txn.open_table(LIKES_TABLE) {
            Ok(table) => table,
            Err(TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
            Err(err) => return Err(err.into()),
        };

        let mut states = Vec::new();
        let prefix = user_prefix(user_id);
        for entry in table.range(prefix.as_str()..)? {
            let entry = entry?;
            let Some(track_id) = entry.0.value().strip_prefix(&prefix) else {
                break;
            };

            states.push((track_id.to_string(), decode_like_state(entry.1.value())));
        }

        Ok(states)
    }

    /// Personal flags for a small playback window. Read only the requested like
    /// keys and retain only requested playlist memberships, rather than copying
    /// an account's entire collection into every shuffle response.
    pub fn track_membership(&self, user_id: &str, track_ids: &[String]) -> Result<(HashSet<String>, HashSet<String>), UserDataError> {
        let wanted: HashSet<&str> = track_ids.iter().map(String::as_str).collect();
        let mut liked = HashSet::new();
        let mut in_playlists = HashSet::new();

        if wanted.is_empty() {
            return Ok((liked, in_playlists));
        }

        let txn = self.db.begin_read()?;
        match txn.open_table(LIKES_TABLE) {
            Ok(table) => {
                for id in &wanted {
                    let key = user_key(user_id, id);
                    if let Some(value) = table.get(key.as_str())? {
                        if decode_like_state(value.value()).liked {
                            liked.insert((*id).to_string());
                        }
                    }
                }
            }
            Err(TableError::TableDoesNotExist(_)) => {}
            Err(err) => return Err(err.into()),
        }

        match txn.open_table(PLAYLISTS_TABLE) {
            Ok(table) => {
                let prefix = user_prefix(user_id);
                for entry in table.range(prefix.as_str()..)? {
                    let (key, value) = entry?;
                    if !key.value().starts_with(&prefix) {
                        break;
                    }

                    for id in decode_playlist(value.value())?.track_ids {
                        if wanted.contains(id.as_str()) {
                            in_playlists.insert(id);
                        }
                    }

                    if in_playlists.len() == wanted.len() {
                        break;
                    }
                }
            }
            Err(TableError::TableDoesNotExist(_)) => {}
            Err(err) => return Err(err.into()),
        }

        Ok((liked, in_playlists))
    }

    pub fn add_like(&self, user_id: &str, track_id: &str) -> Result<(), UserDataError> {
        self.set_like_state(user_id, track_id, true).map(|_| ())
    }

    pub fn remove_like(&self, user_id: &str, track_id: &str) -> Result<(), UserDataError> {
        self.set_like_state(user_id, track_id, false).map(|_| ())
    }

    pub fn set_like_state(&self, user_id: &str, track_id: &str, liked: bool) -> Result<LikeState, UserDataError> {
        self.set_like_state_with_updated_at(user_id, track_id, liked, None)
    }

    pub fn set_like_state_with_updated_at(
        &self,
        user_id: &str,
        track_id: &str,
        liked: bool,
        updated_at: Option<u64>,
    ) -> Result<LikeState, UserDataError> {
        let states = self.set_like_states(user_id, vec![(track_id.to_owned(), liked, updated_at)])?;
        Ok(states.into_iter().next().expect("one valid like update").1)
    }

    pub fn set_like_states(&self, user_id: &str, items: Vec<(String, bool, Option<u64>)>) -> Result<Vec<(String, LikeState)>, UserDataError> {
        let write_txn = ::library::begin_write(&self.db)?;
        let mut states = Vec::new();
        let mut changed = false;

        {
            let mut table = write_txn.open_table(LIKES_TABLE)?;
            for (track_id, liked, updated_at) in items {
                let key = user_key(user_id, &track_id);
                let previous = table.get(key.as_str())?.map(|value| decode_like_state(value.value()));
                if let Some(previous) = previous {
                    if previous.liked == liked && updated_at.filter(|value| *value > 0).is_none_or(|value| value == previous.updated_at) {
                        states.push((track_id, previous));
                        continue;
                    }
                }

                let state = updated_at
                    .filter(|value| *value > 0)
                    .map(|updated_at| LikeState { liked, updated_at })
                    .unwrap_or_else(|| LikeState::with_state(liked));
                table.insert(key.as_str(), encode_value(&state)?.as_slice())?;
                states.push((track_id, state));
                changed = true;
            }
        }

        if changed {
            self.commit_collections(write_txn, user_id, None)?;
        }

        Ok(states)
    }

    pub fn get_playback_settings(&self, user_id: &str) -> Result<Option<PlaybackSettings>, UserDataError> {
        let read_txn = self.db.begin_read()?;
        let table = match read_txn.open_table(PLAYBACK_SETTINGS_TABLE) {
            Ok(table) => table,
            Err(TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(err) => return Err(err.into()),
        };

        let settings = match table.get(user_id)? {
            Some(value) => Some(decode_value(value.value())?),
            None => None,
        };

        Ok(settings)
    }

    pub fn set_playback_settings(&self, user_id: &str, settings: PlaybackSettings) -> Result<(), UserDataError> {
        let write_txn = ::library::begin_write(&self.db)?;

        {
            let mut table = write_txn.open_table(PLAYBACK_SETTINGS_TABLE)?;
            let bytes = encode_value(&settings)?;
            table.insert(user_id, bytes.as_slice())?;
        }

        write_txn.commit()?;

        Ok(())
    }
}

#[cfg(test)]
pub fn open_or_create_db(path: &Path) -> Result<Database, UserDataError> {
    open_or_create_db_with_cache(path, 8 * 1024 * 1024)
}

pub fn open_or_create_db_with_cache(path: &Path, cache_bytes: usize) -> Result<Database, UserDataError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    if path.exists() {
        Ok(Database::builder().set_cache_size(cache_bytes).open(path)?)
    } else {
        Ok(Database::builder().set_cache_size(cache_bytes).create(path)?)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum UserDataError {
    #[error("expected_revision is required when replacing playlist tracks")]
    PreconditionRequired,
    #[error("playlist changed; refresh before replacing tracks")]
    PlaylistConflict,
    #[error("collection revision exhausted")]
    RevisionExhausted,
    #[error("{0}")]
    Invalid(String),
    #[error("shuffle preset changed; reload before saving")]
    PresetConflict,
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("redb error: {0}")]
    Redb(#[from] redb::Error),
    #[error("redb database error: {0}")]
    Database(#[from] DatabaseError),
    #[error("redb table error: {0}")]
    Table(#[from] TableError),
    #[error("redb transaction error: {0}")]
    Transaction(#[from] TransactionError),
    #[error("redb storage error: {0}")]
    Storage(#[from] StorageError),
    #[error("redb commit error: {0}")]
    Commit(#[from] CommitError),
    #[error("bincode error: {0}")]
    Bincode(#[from] Box<bincode::ErrorKind>),
}

// A byte-length prefix makes this namespace unambiguous even when user IDs or
// item IDs contain separators or one user ID is a prefix of another.
pub(super) fn user_prefix(user_id: &str) -> String {
    format!("{}:{}:", user_id.len(), user_id)
}

pub(super) fn user_key(user_id: &str, item_id: &str) -> String {
    format!("{}{item_id}", user_prefix(user_id))
}

fn encode_value<T: Serialize>(value: &T) -> Result<Vec<u8>, UserDataError> {
    Ok(bincode::serialize(value)?)
}

fn decode_value<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> Result<T, UserDataError> {
    Ok(bincode::deserialize(bytes)?)
}

fn decode_playlist(bytes: &[u8]) -> Result<Playlist, UserDataError> {
    match bincode::deserialize::<Playlist>(bytes) {
        Ok(playlist) => Ok(playlist),
        Err(_) => {
            if let Ok(legacy) = bincode::deserialize::<PlaylistWithImageRefLegacy>(bytes) {
                return Ok(Playlist {
                    id: legacy.id,
                    name: legacy.name,
                    track_ids: legacy.track_ids,
                    description: None,
                    image_ref: legacy.image_ref,
                });
            }

            let legacy: LegacyPlaylist = decode_value(bytes)?;

            Ok(Playlist {
                id: legacy.id,
                name: legacy.name,
                track_ids: legacy.track_ids,
                description: None,
                image_ref: None,
            })
        }
    }
}

fn validate_playlist_input(name: Option<&str>, description: Option<&str>, track_ids: Option<&[String]>) -> Result<(), UserDataError> {
    if name.is_some_and(|name| name.trim().is_empty() || name.len() > MAX_PLAYLIST_NAME_BYTES) {
        return Err(UserDataError::Invalid("playlist name must be 1 to 256 UTF-8 bytes".into()));
    }
    if description.is_some_and(|description| description.len() > MAX_PLAYLIST_DESCRIPTION_BYTES) {
        return Err(UserDataError::Invalid("playlist description exceeds 2048 UTF-8 bytes".into()));
    }
    if let Some(track_ids) = track_ids {
        validate_track_ids(track_ids)?;
    }
    Ok(())
}

fn validate_track_ids(track_ids: &[String]) -> Result<(), UserDataError> {
    if track_ids.len() > MAX_PLAYLIST_TRACKS || track_ids.iter().any(|id| id.is_empty() || id.len() > MAX_PLAYLIST_TRACK_ID_BYTES) {
        return Err(UserDataError::Invalid("playlist tracks exceed their count or ID limits".into()));
    }
    Ok(())
}

fn encode_playlist_with_limit(playlist: &Playlist) -> Result<Vec<u8>, UserDataError> {
    let bytes = encode_value(playlist)?;
    if bytes.len() > MAX_PLAYLIST_RECORD_BYTES {
        return Err(UserDataError::Invalid("playlist exceeds its 256 KiB storage limit".into()));
    }
    Ok(bytes)
}

fn normalize_optional_text(value: Option<String>) -> Option<String> {
    value.map(|value| value.trim().to_string()).filter(|value| !value.is_empty())
}

fn decode_like_state(bytes: &[u8]) -> LikeState {
    match bincode::deserialize::<LikeState>(bytes) {
        Ok(state) => state,
        Err(_) if !bytes.is_empty() => LikeState { liked: true, updated_at: 0 },
        Err(_) => LikeState { liked: false, updated_at: 0 },
    }
}

pub(super) fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

fn default_liked() -> bool {
    true
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
