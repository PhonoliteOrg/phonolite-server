use std::collections::HashMap;
use std::sync::Arc;

use redb::{CommitError, Database, ReadableTable, StorageError, TableDefinition, TableError, TransactionError};
use serde::{Deserialize, Serialize};
use tracing::warn;

use super::notifications;

const NOTIFICATION_REVISIONS: TableDefinition<&str, u64> = TableDefinition::new("stats_notification_revisions_v1");

pub(super) const STATS_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("stats");

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct UserPeriodStats {
    pub total_ms: u64,
    #[serde(default)]
    pub track_plays: HashMap<String, u64>,
    #[serde(default)]
    pub track_ms: HashMap<String, u64>,
    #[serde(default)]
    pub artist_ms: HashMap<String, u64>,
    #[serde(default)]
    pub genre_ms: HashMap<String, u64>,
}

#[derive(Clone)]
pub struct StatsStore {
    pub(super) db: Arc<Database>,
    notifications: notifications::AccountNotifications,
}

impl StatsStore {
    pub fn new(db: Arc<Database>) -> Self {
        Self {
            db,
            notifications: Default::default(),
        }
    }

    pub fn init_tables(&self) -> Result<(), StatsError> {
        let write_txn = ::library::begin_write(&self.db)?;

        {
            let _ = write_txn.open_table(STATS_TABLE)?;
            let _ = write_txn.open_table(NOTIFICATION_REVISIONS)?;
        }

        write_txn.commit()?;

        self.init_ledger()?;
        self.init_counters()?;

        Ok(())
    }

    pub(crate) fn subscribe_changes(&self, user: &str) -> notifications::Subscription {
        self.notifications.subscribe(user)
    }

    pub fn notification_revision(&self, user: &str) -> Result<u64, StatsError> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(NOTIFICATION_REVISIONS)?;
        let revision = table.get(user)?.map(|v| v.value()).unwrap_or(0);

        Ok(revision)
    }

    pub(super) fn advance_notification(&self, txn: &redb::WriteTransaction, user: &str) -> Result<(), StatsError> {
        let mut table = txn.open_table(NOTIFICATION_REVISIONS)?;
        let next = table
            .get(user)?
            .map(|v| v.value())
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| StatsError::Invalid("statistics notification revision exhausted".into()))?;
        table.insert(user, next)?;

        Ok(())
    }

    pub(super) fn notify_committed(&self, user: &str) {
        self.notifications.notify(user);
    }

    pub fn get_period(&self, user_id: &str, year: i32, month: Option<u8>) -> Result<Option<UserPeriodStats>, StatsError> {
        let mut stats = self.get_legacy_period(user_id, year, month)?;
        if let Some(ledger) = self.get_counter_period(user_id, year, month)? {
            let combined = stats.get_or_insert_with(UserPeriodStats::default);
            combined.total_ms = combined.total_ms.saturating_add(ledger.total_ms);
            merge_counts(&mut combined.track_plays, ledger.track_plays);
            merge_counts(&mut combined.track_ms, ledger.track_ms);
            merge_counts(&mut combined.artist_ms, ledger.artist_ms);
            merge_counts(&mut combined.genre_ms, ledger.genre_ms);
        }

        Ok(stats)
    }

    fn get_legacy_period(&self, user_id: &str, year: i32, month: Option<u8>) -> Result<Option<UserPeriodStats>, StatsError> {
        let read_txn = self.db.begin_read()?;
        let table = match read_txn.open_table(STATS_TABLE) {
            Ok(table) => table,
            Err(TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(err) => return Err(err.into()),
        };

        let key = stats_key(user_id, year, month);
        let mut should_clear = false;
        let stats = {
            let Some(value) = table.get(key.as_str())? else {
                return Ok(None);
            };

            match bincode::deserialize::<UserPeriodStats>(value.value()) {
                Ok(stats) => Some(stats),
                Err(err) => {
                    warn!("stats decode failed for key {}: {}; clearing entry", key, err);
                    should_clear = true;
                    None
                }
            }
        };
        drop(table);
        drop(read_txn);
        if should_clear {
            let _ = self.clear_entry(&key);
        }

        Ok(stats)
    }

    fn clear_entry(&self, key: &str) -> Result<(), StatsError> {
        let write_txn = ::library::begin_write(&self.db)?;

        {
            let mut table = write_txn.open_table(STATS_TABLE)?;
            let _ = table.remove(key)?;
        }

        write_txn.commit()?;

        Ok(())
    }
}

fn merge_counts(target: &mut HashMap<String, u64>, source: HashMap<String, u64>) {
    for (id, value) in source {
        let total = target.entry(id).or_default();
        *total = total.saturating_add(value);
    }
}

pub(super) fn stats_key(user_id: &str, year: i32, month: Option<u8>) -> String {
    let month_value = month.unwrap_or(0);
    format!("{}:{}:{:02}", user_id, year, month_value)
}

#[derive(Debug, thiserror::Error)]
pub enum StatsError {
    #[error("redb error: {0}")]
    Redb(#[from] redb::Error),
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
    #[error("stats JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("stats collection disabled for device")]
    DeviceDisabled,
    #[error("stats history generation mismatch")]
    GenerationMismatch,
    #[error("{0}")]
    Conflict(String),
    #[error("update this client to use listening statistics protocol v2")]
    ProtocolRetired,
    #[error("{0}")]
    Invalid(String),
}
