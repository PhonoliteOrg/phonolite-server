use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use redb::{Database, TableDefinition};
use serde::{Deserialize, Serialize};
use tracing::info;
use uuid::Uuid;

const ACTIVITY_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("activity");

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ActivityEntry {
    pub id: String,
    pub message: String,
    pub created_at: u64,
    pub kind: String,
}

#[derive(Clone)]
pub struct ActivityStore {
    db: Arc<Database>,
}

impl ActivityStore {
    pub fn new(db: Arc<Database>) -> Self {
        Self { db }
    }

    pub fn init_tables(&self) -> Result<(), String> {
        let write_txn = ::library::begin_write(&self.db).map_err(|e| e.to_string())?;
        let _ = write_txn.open_table(ACTIVITY_TABLE).map_err(|e| e.to_string())?;
        write_txn.commit().map_err(|e| e.to_string())?;

        Ok(())
    }

    pub fn add_event(&self, kind: &str, message: impl Into<String>) -> Result<(), String> {
        let created_at = now_secs();
        let id = format!("{}-{}", created_at, Uuid::new_v4());
        let entry = ActivityEntry {
            id: id.clone(),
            message: message.into(),
            created_at,
            kind: kind.to_string(),
        };
        let bytes = bincode::serialize(&entry).map_err(|e| e.to_string())?;
        let write_txn = ::library::begin_write(&self.db).map_err(|e| e.to_string())?;

        {
            let mut table = write_txn.open_table(ACTIVITY_TABLE).map_err(|e| e.to_string())?;
            table.insert(id.as_str(), bytes.as_slice()).map_err(|e| e.to_string())?;
        }

        write_txn.commit().map_err(|e| e.to_string())?;

        Ok(())
    }

    pub fn add_activity(&self, message: impl Into<String>) -> Result<(), String> {
        let message = message.into();
        info!(target: "activity", "{}", message);
        self.add_event("ACTIVITY", message)
    }
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|value| value.as_secs()).unwrap_or(0)
}
