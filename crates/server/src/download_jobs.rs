use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use redb::{Database, ReadableTable, TableDefinition, TableError};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::download_profile::DownloadProfile;

const RECORD_JSON_PREFIX: &[u8] = b"phonolite-download-json-v1\0";

// Version 2 snapshots may contain likes, playlist membership, and scope item
// lists captured from the old shared personalization store. Preserve those
// tables for recovery, but never serve their jobs, indexes, or event snapshots
// through the account-isolated store. The HTTP download protocol remains v2.
const DOWNLOAD_JOBS_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("download_jobs_v3");
const DOWNLOAD_JOB_REQUEST_INDEX: TableDefinition<&str, &[u8]> = TableDefinition::new("download_job_request_index_v3");
const DOWNLOAD_JOB_SCOPE_INDEX: TableDefinition<&str, &[u8]> = TableDefinition::new("download_job_scope_index_v3");
const DOWNLOAD_JOB_EVENTS_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("download_job_events_v3");
const MAX_JOBS_PER_USER: usize = 128;
const MAX_EVENTS_PER_JOB: u64 = 64;
const MAX_JOB_BYTES_PER_USER: usize = 32 * 1024 * 1024;

#[derive(Clone)]
pub struct DownloadJobStore {
    db: Arc<Database>,
}

impl DownloadJobStore {
    pub fn new(db: Arc<Database>) -> Self {
        Self { db }
    }

    pub fn init_tables(&self) -> Result<(), String> {
        let write_txn = ::library::begin_write(&self.db).map_err(|err| err.to_string())?;

        {
            let _ = write_txn.open_table(DOWNLOAD_JOBS_TABLE).map_err(|err| err.to_string())?;
            let _ = write_txn.open_table(DOWNLOAD_JOB_REQUEST_INDEX).map_err(|err| err.to_string())?;
            let _ = write_txn.open_table(DOWNLOAD_JOB_SCOPE_INDEX).map_err(|err| err.to_string())?;
            let _ = write_txn.open_table(DOWNLOAD_JOB_EVENTS_TABLE).map_err(|err| err.to_string())?;
        }

        write_txn.commit().map_err(|err| err.to_string())?;
        self.compact_events()
    }

    fn compact_events(&self) -> Result<(), String> {
        let read_txn = self.db.begin_read().map_err(|err| err.to_string())?;
        let jobs = read_txn.open_table(DOWNLOAD_JOBS_TABLE).map_err(|err| err.to_string())?;
        let mut job_cursors = HashMap::new();
        for entry in jobs.iter().map_err(|err| err.to_string())? {
            let (_, value) = entry.map_err(|err| err.to_string())?;
            let job: DownloadJob = decode_value(value.value())?;
            job_cursors.insert(job.job_id, job.event_cursor);
        }
        drop(jobs);
        let events = read_txn.open_table(DOWNLOAD_JOB_EVENTS_TABLE).map_err(|err| err.to_string())?;
        let mut remove = Vec::new();
        for entry in events.iter().map_err(|err| err.to_string())? {
            let (key, value) = entry.map_err(|err| err.to_string())?;
            let key = key.value().to_string();
            let event: DownloadJobEvent = decode_value(value.value())?;
            if job_cursors
                .get(&event.job_id)
                .is_none_or(|cursor| event.cursor <= cursor.saturating_sub(MAX_EVENTS_PER_JOB))
            {
                remove.push(key);
            }
        }
        drop(events);
        drop(read_txn);

        if remove.is_empty() {
            return Ok(());
        }
        let write_txn = ::library::begin_write(&self.db).map_err(|err| err.to_string())?;
        {
            let mut events = write_txn.open_table(DOWNLOAD_JOB_EVENTS_TABLE).map_err(|err| err.to_string())?;
            for key in remove {
                events.remove(key.as_str()).map_err(|err| err.to_string())?;
            }
        }
        write_txn.commit().map_err(|err| err.to_string())
    }

    #[cfg(test)]
    pub fn create_record(
        &self,
        user_id: String,
        client_id: String,
        client_request_id: String,
        scope: DownloadJobScope,
        items: Vec<DownloadJobItem>,
    ) -> DownloadJob {
        self.create_record_with_profile(user_id, client_id, client_request_id, scope, items, DownloadProfile::Original)
    }

    pub fn create_record_with_profile(
        &self,
        user_id: String,
        client_id: String,
        client_request_id: String,
        scope: DownloadJobScope,
        items: Vec<DownloadJobItem>,
        profile: DownloadProfile,
    ) -> DownloadJob {
        let now = now_millis();
        let ready_count = items.iter().filter(|item| item.status == DownloadJobItemStatus::ReadyToDownload).count();
        let failed_count = items.iter().filter(|item| item.status == DownloadJobItemStatus::MetadataFailed).count();
        let status = if ready_count > 0 {
            DownloadJobStatus::ReadyToDownload
        } else if failed_count > 0 {
            DownloadJobStatus::MetadataFailed
        } else {
            DownloadJobStatus::Queued
        };

        DownloadJob {
            profile,
            job_id: Uuid::new_v4().to_string(),
            user_id,
            client_id,
            client_request_id,
            scope_key: scope_index_key(&scope),
            request_key: String::new(),
            scope,
            status,
            created_at: now,
            updated_at: now,
            total_count: items.len(),
            ready_count,
            completed_count: 0,
            failed_count,
            event_cursor: 0,
            items,
        }
    }

    pub fn get_job(&self, job_id: &str) -> Result<Option<DownloadJob>, String> {
        let read_txn = self.db.begin_read().map_err(|err| err.to_string())?;
        let table = match read_txn.open_table(DOWNLOAD_JOBS_TABLE) {
            Ok(table) => table,
            Err(TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(err) => return Err(err.to_string()),
        };

        let value = table
            .get(job_id)
            .map_err(|err| err.to_string())?
            .map(|value| decode_value(value.value()))
            .transpose()?;

        Ok(value)
    }

    pub fn get_by_request(&self, user_id: &str, client_id: &str, client_request_id: &str) -> Result<Option<DownloadJob>, String> {
        let request_key = request_index_key(user_id, client_id, client_request_id);
        let Some(job_id) = self.lookup_index(DOWNLOAD_JOB_REQUEST_INDEX, &request_key)? else {
            return Ok(None);
        };

        self.get_job(&job_id)
    }

    #[cfg(test)]
    pub fn get_by_scope(&self, user_id: &str, client_id: &str, scope: &DownloadJobScope) -> Result<Option<DownloadJob>, String> {
        self.get_by_scope_profile(user_id, client_id, scope, DownloadProfile::Original)
    }

    pub fn get_by_scope_profile(
        &self,
        user_id: &str,
        client_id: &str,
        scope: &DownloadJobScope,
        profile: DownloadProfile,
    ) -> Result<Option<DownloadJob>, String> {
        let scope_key = profile_scoped_index_key(user_id, client_id, scope, profile);
        let Some(job_id) = self.lookup_index(DOWNLOAD_JOB_SCOPE_INDEX, &scope_key)? else {
            return Ok(None);
        };
        let Some(job) = self.get_job(&job_id)? else {
            return Ok(None);
        };

        if job.status.blocks_new_queue() {
            Ok(Some(job))
        } else {
            Ok(None)
        }
    }

    pub fn list_jobs(
        &self,
        user_id: &str,
        client_id: Option<&str>,
        scope_kind: Option<&str>,
        scope_id: Option<&str>,
    ) -> Result<Vec<DownloadJob>, String> {
        let read_txn = self.db.begin_read().map_err(|err| err.to_string())?;
        let table = match read_txn.open_table(DOWNLOAD_JOBS_TABLE) {
            Ok(table) => table,
            Err(TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
            Err(err) => return Err(err.to_string()),
        };

        let mut jobs = Vec::new();
        for entry in table.iter().map_err(|err| err.to_string())? {
            let entry = entry.map_err(|err| err.to_string())?;
            let job: DownloadJob = decode_value(entry.1.value())?;
            if job.user_id != user_id {
                continue;
            }

            if client_id.map(|client_id| job.client_id != client_id).unwrap_or(false) {
                continue;
            }

            if scope_kind.map(|scope_kind| job.scope.kind != scope_kind).unwrap_or(false) {
                continue;
            }

            if scope_id.map(|scope_id| job.scope.id.as_deref() != Some(scope_id)).unwrap_or(false) {
                continue;
            }

            jobs.push(job);
        }

        jobs.sort_by(|left, right| right.updated_at.cmp(&left.updated_at));

        Ok(jobs)
    }

    pub fn upsert_job(&self, mut job: DownloadJob) -> Result<DownloadJob, String> {
        job.updated_at = now_millis();
        job.scope_key = scope_index_key(&job.scope);
        job.request_key = request_index_key(&job.user_id, &job.client_id, &job.client_request_id);
        let scoped_key = profile_scoped_index_key(&job.user_id, &job.client_id, &job.scope, job.profile);
        let bytes = encode_value(&job)?;
        let write_txn = ::library::begin_write(&self.db).map_err(|err| err.to_string())?;

        {
            let mut jobs = write_txn.open_table(DOWNLOAD_JOBS_TABLE).map_err(|err| err.to_string())?;
            let is_new = jobs.get(job.job_id.as_str()).map_err(|err| err.to_string())?.is_none();
            let mut own_jobs = 0;
            let mut own_bytes = bytes.len();
            for entry in jobs.iter().map_err(|err| err.to_string())? {
                let (key, value) = entry.map_err(|err| err.to_string())?;
                let existing: DownloadJob = decode_value(value.value())?;
                if existing.user_id == job.user_id && key.value() != job.job_id {
                    own_jobs += 1;
                    own_bytes = own_bytes
                        .checked_add(value.value().len())
                        .ok_or_else(|| "download job storage limit exceeded".to_string())?;
                    if own_bytes > MAX_JOB_BYTES_PER_USER {
                        return Err("download job storage limit exceeded".to_string());
                    }
                }
            }
            if is_new && own_jobs >= MAX_JOBS_PER_USER {
                return Err("download job limit exceeded".to_string());
            }
            if own_bytes > MAX_JOB_BYTES_PER_USER {
                return Err("download job storage limit exceeded".to_string());
            }
            jobs.insert(job.job_id.as_str(), bytes.as_slice()).map_err(|err| err.to_string())?;
        }

        {
            let mut requests = write_txn.open_table(DOWNLOAD_JOB_REQUEST_INDEX).map_err(|err| err.to_string())?;
            requests
                .insert(job.request_key.as_str(), job.job_id.as_bytes())
                .map_err(|err| err.to_string())?;
        }

        {
            let mut scopes = write_txn.open_table(DOWNLOAD_JOB_SCOPE_INDEX).map_err(|err| err.to_string())?;
            if job.status.blocks_new_queue() {
                scopes.insert(scoped_key.as_str(), job.job_id.as_bytes()).map_err(|err| err.to_string())?;
            } else {
                let _ = scopes.remove(scoped_key.as_str());
            }
        }

        write_txn.commit().map_err(|err| err.to_string())?;

        Ok(job)
    }

    pub fn delete_job(&self, job: &DownloadJob) -> Result<(), String> {
        let scoped_key = profile_scoped_index_key(&job.user_id, &job.client_id, &job.scope, job.profile);
        let write_txn = ::library::begin_write(&self.db).map_err(|err| err.to_string())?;

        {
            let mut jobs = write_txn.open_table(DOWNLOAD_JOBS_TABLE).map_err(|err| err.to_string())?;
            let _ = jobs.remove(job.job_id.as_str());
        }

        {
            let mut requests = write_txn.open_table(DOWNLOAD_JOB_REQUEST_INDEX).map_err(|err| err.to_string())?;
            let _ = requests.remove(job.request_key.as_str());
        }

        {
            let mut scopes = write_txn.open_table(DOWNLOAD_JOB_SCOPE_INDEX).map_err(|err| err.to_string())?;
            let _ = scopes.remove(scoped_key.as_str());
        }

        {
            let mut events = write_txn.open_table(DOWNLOAD_JOB_EVENTS_TABLE).map_err(|err| err.to_string())?;
            let prefix = format!("{}:", job.job_id);
            let mut keys = Vec::new();
            for entry in events.range(prefix.as_str()..).map_err(|err| err.to_string())? {
                let (key, _) = entry.map_err(|err| err.to_string())?;
                if !key.value().starts_with(&prefix) {
                    break;
                }
                keys.push(key.value().to_string());
            }
            for key in keys {
                events.remove(key.as_str()).map_err(|err| err.to_string())?;
            }
        }

        write_txn.commit().map_err(|err| err.to_string())?;

        Ok(())
    }

    pub fn append_event(&self, mut job: DownloadJob, kind: impl Into<String>, message: impl Into<String>) -> Result<DownloadJobEvent, String> {
        job.event_cursor = job.event_cursor.saturating_add(1);
        job.updated_at = now_millis();
        let event = DownloadJobEvent {
            cursor: job.event_cursor,
            job_id: job.job_id.clone(),
            kind: kind.into(),
            message: message.into(),
            created_at: job.updated_at,
            // Clients can fetch the current job by ID; event history must not duplicate its full item list.
            job: None,
        };
        let event_key = job_event_key(&job.job_id, event.cursor);
        let event_bytes = encode_value(&event)?;
        let job_bytes = encode_value(&job)?;
        let scoped_key = profile_scoped_index_key(&job.user_id, &job.client_id, &job.scope, job.profile);
        let write_txn = ::library::begin_write(&self.db).map_err(|err| err.to_string())?;

        {
            let mut jobs = write_txn.open_table(DOWNLOAD_JOBS_TABLE).map_err(|err| err.to_string())?;
            let mut own_jobs = 0;
            let mut own_bytes = job_bytes.len();
            for entry in jobs.iter().map_err(|err| err.to_string())? {
                let (key, value) = entry.map_err(|err| err.to_string())?;
                let existing: DownloadJob = decode_value(value.value())?;
                if existing.user_id == job.user_id && key.value() != job.job_id {
                    own_jobs += 1;
                    own_bytes = own_bytes
                        .checked_add(value.value().len())
                        .ok_or_else(|| "download job storage limit exceeded".to_string())?;
                    if own_bytes > MAX_JOB_BYTES_PER_USER {
                        return Err("download job storage limit exceeded".to_string());
                    }
                }
            }
            if jobs.get(job.job_id.as_str()).map_err(|err| err.to_string())?.is_none() && own_jobs >= MAX_JOBS_PER_USER {
                return Err("download job limit exceeded".to_string());
            }
            if own_bytes > MAX_JOB_BYTES_PER_USER {
                return Err("download job storage limit exceeded".to_string());
            }
            jobs.insert(job.job_id.as_str(), job_bytes.as_slice()).map_err(|err| err.to_string())?;
        }

        {
            let mut events = write_txn.open_table(DOWNLOAD_JOB_EVENTS_TABLE).map_err(|err| err.to_string())?;
            events.insert(event_key.as_str(), event_bytes.as_slice()).map_err(|err| err.to_string())?;
            if event.cursor > MAX_EVENTS_PER_JOB {
                let oldest = job_event_key(&job.job_id, event.cursor - MAX_EVENTS_PER_JOB);
                events.remove(oldest.as_str()).map_err(|err| err.to_string())?;
            }
        }

        {
            let mut scopes = write_txn.open_table(DOWNLOAD_JOB_SCOPE_INDEX).map_err(|err| err.to_string())?;
            if job.status.blocks_new_queue() {
                scopes.insert(scoped_key.as_str(), job.job_id.as_bytes()).map_err(|err| err.to_string())?;
            } else {
                let _ = scopes.remove(scoped_key.as_str());
            }
        }

        write_txn.commit().map_err(|err| err.to_string())?;

        Ok(event)
    }

    pub fn events_after(&self, job_id: &str, cursor: u64) -> Result<Vec<DownloadJobEvent>, String> {
        let read_txn = self.db.begin_read().map_err(|err| err.to_string())?;
        let table = match read_txn.open_table(DOWNLOAD_JOB_EVENTS_TABLE) {
            Ok(table) => table,
            Err(TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
            Err(err) => return Err(err.to_string()),
        };

        let mut events = Vec::new();
        let start = job_event_key(job_id, cursor.saturating_add(1));
        let prefix = format!("{}:", job_id);
        for entry in table.range(start.as_str()..).map_err(|err| err.to_string())? {
            let entry = entry.map_err(|err| err.to_string())?;
            let key = entry.0.value();
            if !key.starts_with(&prefix) {
                break;
            }

            let event: DownloadJobEvent = decode_value(entry.1.value())?;
            if event.cursor > cursor {
                events.push(event);
            }
        }

        events.sort_by(|left, right| left.cursor.cmp(&right.cursor));

        Ok(events)
    }

    fn lookup_index(&self, table_def: TableDefinition<&str, &[u8]>, key: &str) -> Result<Option<String>, String> {
        let read_txn = self.db.begin_read().map_err(|err| err.to_string())?;
        let table = match read_txn.open_table(table_def) {
            Ok(table) => table,
            Err(TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(err) => return Err(err.to_string()),
        };

        let value = table
            .get(key)
            .map_err(|err| err.to_string())?
            .map(|value| String::from_utf8_lossy(value.value()).to_string());

        Ok(value)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DownloadJob {
    #[serde(default)]
    pub profile: DownloadProfile,
    pub job_id: String,
    pub user_id: String,
    pub client_id: String,
    pub client_request_id: String,
    pub request_key: String,
    pub scope_key: String,
    pub scope: DownloadJobScope,
    pub status: DownloadJobStatus,
    pub created_at: u64,
    pub updated_at: u64,
    pub total_count: usize,
    pub ready_count: usize,
    pub completed_count: usize,
    pub failed_count: usize,
    pub event_cursor: u64,
    pub items: Vec<DownloadJobItem>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DownloadJobScope {
    pub kind: String,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub track_ids: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadJobStatus {
    Queued,
    ResolvingMetadata,
    ReadyToDownload,
    Downloading,
    Paused,
    Complete,
    Failed,
    MetadataFailed,
    Canceled,
    Removing,
}

impl DownloadJobStatus {
    pub fn blocks_new_queue(&self) -> bool {
        !matches!(
            self,
            DownloadJobStatus::Failed | DownloadJobStatus::MetadataFailed | DownloadJobStatus::Canceled | DownloadJobStatus::Removing
        )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DownloadJobItem {
    #[serde(default)]
    pub profile: DownloadProfile,
    #[serde(default)]
    pub rendition_id: Option<String>,
    pub position: usize,
    pub track_id: String,
    pub status: DownloadJobItemStatus,
    #[serde(default)]
    pub download_url: Option<String>,
    #[serde(default)]
    pub offline_metadata: Option<crate::offline_metadata::OfflineTrackMetadata>,
    #[serde(default)]
    pub byte_length: Option<u64>,
    #[serde(default)]
    pub content_type: Option<String>,
    #[serde(default)]
    pub etag: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadJobItemStatus {
    Queued,
    ResolvingMetadata,
    ReadyToDownload,
    Downloading,
    Paused,
    Verifying,
    Complete,
    Failed,
    MetadataFailed,
    Canceled,
    Removing,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DownloadJobEvent {
    pub cursor: u64,
    pub job_id: String,
    pub kind: String,
    pub message: String,
    pub created_at: u64,
    #[serde(default)]
    pub job: Option<DownloadJob>,
}

pub fn scoped_index_key(user_id: &str, client_id: &str, scope: &DownloadJobScope) -> String {
    format!("{}\u{1f}{}\u{1f}{}", user_id, client_id.trim(), scope_index_key(scope))
}

fn profile_scoped_index_key(user_id: &str, client_id: &str, scope: &DownloadJobScope, profile: DownloadProfile) -> String {
    let original = scoped_index_key(user_id, client_id, scope);
    // Preserve every existing Original index key across upgrades.
    if profile == DownloadProfile::Original {
        original
    } else {
        format!("{}\u{1f}{}", original, profile.id())
    }
}

fn request_index_key(user_id: &str, client_id: &str, client_request_id: &str) -> String {
    format!("{}\u{1f}{}\u{1f}{}", user_id, client_id.trim(), client_request_id.trim())
}

fn scope_index_key(scope: &DownloadJobScope) -> String {
    let kind = scope.kind.trim().to_ascii_lowercase();
    if kind == "track_set" {
        let mut ids = scope
            .track_ids
            .iter()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .collect::<Vec<_>>();
        ids.sort();
        ids.dedup();
        return format!("track_set:{}", ids.join(","));
    }

    format!("{}:{}", kind, scope.id.as_deref().unwrap_or("").trim())
}

fn job_event_key(job_id: &str, cursor: u64) -> String {
    format!("{}:{:020}", job_id, cursor)
}

fn encode_value<T: Serialize>(value: &T) -> Result<Vec<u8>, String> {
    let payload = serde_json::to_vec(value).map_err(|err| err.to_string())?;
    let mut bytes = Vec::with_capacity(RECORD_JSON_PREFIX.len() + payload.len());
    bytes.extend_from_slice(RECORD_JSON_PREFIX);
    bytes.extend_from_slice(&payload);

    Ok(bytes)
}

fn decode_value<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> Result<T, String> {
    let payload = bytes
        .strip_prefix(RECORD_JSON_PREFIX)
        .ok_or_else(|| "download record is not in the current format".to_string())?;
    serde_json::from_slice(payload).map_err(|err| err.to_string())
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDb {
        path: std::path::PathBuf,
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn test_store() -> (DownloadJobStore, TempDb) {
        let path = std::env::temp_dir().join(format!("phonolite_download_jobs_{}.redb", Uuid::new_v4()));
        let db = Arc::new(Database::create(&path).unwrap());
        let store = DownloadJobStore::new(db);
        store.init_tables().unwrap();
        (store, TempDb { path })
    }

    #[test]
    fn indexes_active_jobs_by_request_and_scope() {
        let (store, _db) = test_store();
        let scope = DownloadJobScope {
            kind: "artist".to_string(),
            id: Some("artist-1".to_string()),
            track_ids: Vec::new(),
        };
        let job = store.create_record(
            "user-1".to_string(),
            "client-1".to_string(),
            "request-1".to_string(),
            scope.clone(),
            vec![DownloadJobItem {
                profile: DownloadProfile::Original,
                rendition_id: None,
                position: 0,
                track_id: "track-1".to_string(),
                status: DownloadJobItemStatus::ReadyToDownload,
                download_url: Some("/api/download/tracks/track-1/file".to_string()),
                offline_metadata: None,
                byte_length: Some(123),
                content_type: Some("audio/mpeg".to_string()),
                etag: Some("\"track-1\"".to_string()),
                sha256: None,
                error: None,
            }],
        );
        let stored = store.upsert_job(job).unwrap();

        assert_eq!(
            store.get_by_request("user-1", "client-1", "request-1").unwrap().unwrap().job_id,
            stored.job_id
        );
        assert_eq!(store.get_by_scope("user-1", "client-1", &scope).unwrap().unwrap().job_id, stored.job_id);
    }

    #[test]
    fn terminal_jobs_stop_blocking_new_scope_queues() {
        let (store, _db) = test_store();
        let scope = DownloadJobScope {
            kind: "album".to_string(),
            id: Some("album-1".to_string()),
            track_ids: Vec::new(),
        };
        let mut job = store.create_record(
            "user-1".to_string(),
            "client-1".to_string(),
            "request-1".to_string(),
            scope.clone(),
            Vec::new(),
        );
        job.status = DownloadJobStatus::Canceled;
        store.upsert_job(job).unwrap();

        assert!(store.get_by_scope("user-1", "client-1", &scope).unwrap().is_none());
    }

    #[test]
    fn scope_deduplication_keeps_original_and_each_compressed_profile_separate() {
        let (store, _db) = test_store();
        let scope = DownloadJobScope {
            kind: "album".into(),
            id: Some("album".into()),
            track_ids: vec![],
        };
        let mut ids = Vec::new();
        for (request, profile) in [DownloadProfile::Original, DownloadProfile::Opus64, DownloadProfile::Opus128]
            .into_iter()
            .enumerate()
        {
            let job = store.create_record_with_profile("alice".into(), "phone".into(), request.to_string(), scope.clone(), vec![], profile);
            let job = store.upsert_job(job).unwrap();
            assert_eq!(
                store.get_by_scope_profile("alice", "phone", &scope, profile).unwrap().unwrap().job_id,
                job.job_id
            );
            assert!(store.get_by_scope_profile("bob", "phone", &scope, profile).unwrap().is_none());
            ids.push(job.job_id);
        }

        assert_eq!(ids.iter().collect::<std::collections::HashSet<_>>().len(), 3);
        assert_eq!(store.get_by_scope("alice", "phone", &scope).unwrap().unwrap().job_id, ids[0]);
        assert_eq!(
            store
                .get_by_scope_profile("alice", "phone", &scope, DownloadProfile::Opus64)
                .unwrap()
                .unwrap()
                .job_id,
            ids[1]
        );
    }

    #[test]
    fn job_events_replay_after_cursor() {
        let (store, _db) = test_store();
        let scope = DownloadJobScope {
            kind: "track".to_string(),
            id: Some("track-1".to_string()),
            track_ids: Vec::new(),
        };
        let job = store
            .upsert_job(store.create_record("user-1".to_string(), "client-1".to_string(), "request-1".to_string(), scope, Vec::new()))
            .unwrap();
        let first = store.append_event(job.clone(), "created", "created").unwrap();
        let second = store
            .append_event(store.get_job(&job.job_id).unwrap().unwrap(), "updated", "updated")
            .unwrap();

        let replay = store.events_after(&job.job_id, first.cursor).unwrap();
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].cursor, second.cursor);
        assert_eq!(replay[0].kind, "updated");
    }

    #[test]
    fn job_events_keep_bounded_history_and_delete_with_the_job() {
        let (store, _db) = test_store();
        let scope = DownloadJobScope {
            kind: "track".into(),
            id: Some("track-1".into()),
            track_ids: Vec::new(),
        };
        let job = store
            .upsert_job(store.create_record("alice".into(), "client".into(), "request".into(), scope, Vec::new()))
            .unwrap();
        for _ in 0..MAX_EVENTS_PER_JOB + 5 {
            let current = store.get_job(&job.job_id).unwrap().unwrap();
            store.append_event(current, "changed", "changed").unwrap();
        }
        let events = store.events_after(&job.job_id, 0).unwrap();
        assert_eq!(events.len() as u64, MAX_EVENTS_PER_JOB);
        assert!(events.iter().all(|event| event.job.is_none()));
        store.delete_job(&store.get_job(&job.job_id).unwrap().unwrap()).unwrap();
        assert!(store.events_after(&job.job_id, 0).unwrap().is_empty());
    }

    #[test]
    fn startup_removes_orphan_events() {
        let (store, _db) = test_store();
        let scope = DownloadJobScope {
            kind: "track".into(),
            id: Some("track-1".into()),
            track_ids: Vec::new(),
        };
        let job = store
            .upsert_job(store.create_record("alice".into(), "client".into(), "request".into(), scope, Vec::new()))
            .unwrap();
        let current = store.append_event(job, "created", "created").unwrap();
        let orphan = DownloadJobEvent {
            job_id: "deleted-job".into(),
            ..current.clone()
        };
        let write = ::library::begin_write(&store.db).unwrap();
        {
            let mut table = write.open_table(DOWNLOAD_JOB_EVENTS_TABLE).unwrap();
            table
                .insert(
                    job_event_key(&orphan.job_id, orphan.cursor).as_str(),
                    encode_value(&orphan).unwrap().as_slice(),
                )
                .unwrap();
        }
        write.commit().unwrap();

        store.init_tables().unwrap();
        assert_eq!(store.events_after(&current.job_id, 0).unwrap().len(), 1);
        assert!(store.events_after(&orphan.job_id, 0).unwrap().is_empty());
    }

    #[test]
    fn account_job_quota_rejects_new_jobs_but_allows_updates() {
        let (store, _db) = test_store();
        let scope = DownloadJobScope {
            kind: "track".into(),
            id: Some("track-1".into()),
            track_ids: Vec::new(),
        };
        let mut first = None;
        for index in 0..MAX_JOBS_PER_USER {
            let job = store
                .upsert_job(store.create_record("alice".into(), "client".into(), format!("request-{index}"), scope.clone(), Vec::new()))
                .unwrap();
            first.get_or_insert(job);
        }
        assert_eq!(
            store
                .upsert_job(store.create_record("alice".into(), "client".into(), "overflow".into(), scope.clone(), Vec::new()))
                .unwrap_err(),
            "download job limit exceeded"
        );
        store.upsert_job(first.unwrap()).unwrap();
        store
            .upsert_job(store.create_record("bob".into(), "client".into(), "request".into(), scope, Vec::new()))
            .unwrap();
    }
}
