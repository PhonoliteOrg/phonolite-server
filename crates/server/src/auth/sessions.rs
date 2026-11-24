use std::time::{SystemTime, UNIX_EPOCH};

use redb::{ReadableTable, StorageError, TableHandle};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::store::{
    db_error, generate_token, remove_sessions, token_digest, StoredSession, CONSOLE_SESSIONS_TABLE, OPAQUE_TABLE, SESSIONS_TABLE, USERS_TABLE,
    USER_ACTIVITY_TABLE,
};
use super::{AuthError, AuthStore, AuthUser, SessionToken, UserLogin};

impl AuthStore {
    pub fn create_session(&self, user_id: &str) -> Result<SessionToken, AuthError> {
        self.create_session_with_device(user_id, "Unknown device")
    }

    pub fn create_session_with_device(&self, user_id: &str, device: &str) -> Result<SessionToken, AuthError> {
        self.create_session_inner(user_id, None, Some(device))
    }

    /// Console authentication does not update the client's login/device history.
    pub fn create_console_session(&self, user_id: &str) -> Result<SessionToken, AuthError> {
        self.create_session_inner(user_id, None, None)
    }

    pub fn create_bound_session(&self, user_id: &str, record_hash: &[u8]) -> Result<SessionToken, AuthError> {
        self.create_bound_session_with_device(user_id, record_hash, "Unknown device")
    }

    pub fn create_bound_session_with_device(&self, user_id: &str, record_hash: &[u8], device: &str) -> Result<SessionToken, AuthError> {
        self.create_session_inner(user_id, Some(record_hash), Some(device))
    }

    fn create_session_inner(&self, user_id: &str, record_hash: Option<&[u8]>, device: Option<&str>) -> Result<SessionToken, AuthError> {
        let token_str = generate_token();
        let txn = ::library::begin_write(&self.db).map_err(|e| AuthError::DbError(e.to_string()))?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        let expires_at = now + self.session_ttl.as_secs();

        let session = SessionToken {
            token: token_str.clone(),
            user_id: user_id.to_string(),
            expires_at,
        };

        {
            // Validate under the same write transaction that creates the session.
            // A concurrent password reset cannot mint a session from an old proof.
            let users = txn.open_table(USERS_TABLE).map_err(db_error)?;
            let value = users.get(user_id).map_err(db_error)?.ok_or(AuthError::UserNotFound)?;
            let user: AuthUser = bincode::deserialize(value.value()).map_err(db_error)?;
            if user.disabled {
                return Err(AuthError::InvalidPassword);
            }

            if let Some(expected) = record_hash {
                let records = txn.open_table(OPAQUE_TABLE).map_err(db_error)?;
                let current = records.get(user_id).map_err(db_error)?.ok_or(AuthError::InvalidPassword)?;
                if Sha256::digest(current.value()).as_slice() != expected {
                    return Err(AuthError::InvalidPassword);
                }
            }

            let mut table = txn.open_table(SESSIONS_TABLE).map_err(|e| AuthError::DbError(e.to_string()))?;
            let bytes = bincode::serialize(&StoredSession {
                user_id: session.user_id.clone(),
                expires_at,
            })
            .map_err(|e| AuthError::DbError(e.to_string()))?;
            table
                .insert(token_digest(&token_str).as_str(), bytes.as_slice())
                .map_err(|e| AuthError::DbError(e.to_string()))?;

            if device.is_none() {
                txn.open_table(CONSOLE_SESSIONS_TABLE)
                    .map_err(db_error)?
                    .insert(token_digest(&token_str).as_str(), user_id)
                    .map_err(db_error)?;
            }

            if let Some(device) = device {
                let device: String = device.chars().filter(|character| !character.is_control()).take(256).collect();
                let device = device.trim();
                let login = UserLogin {
                    logged_in_at: now,
                    device: if device.is_empty() {
                        "Unknown device".to_string()
                    } else {
                        device.to_string()
                    },
                };
                let bytes = bincode::serialize(&login).map_err(db_error)?;
                txn.open_table(USER_ACTIVITY_TABLE)
                    .map_err(db_error)?
                    .insert(user_id, bytes.as_slice())
                    .map_err(db_error)?;
            }
        }

        txn.commit().map_err(|e| AuthError::DbError(e.to_string()))?;

        Ok(session)
    }

    pub fn revoke_session(&self, token: &str) -> Result<(), AuthError> {
        let txn = ::library::begin_write(&self.db).map_err(|e| AuthError::DbError(e.to_string()))?;
        txn.open_table(CONSOLE_SESSIONS_TABLE)
            .map_err(db_error)?
            .remove(token_digest(token).as_str())
            .map_err(db_error)?;

        let user = {
            let mut table = txn.open_table(SESSIONS_TABLE).map_err(|e| AuthError::DbError(e.to_string()))?;
            let removed = table.remove(token_digest(token).as_str()).map_err(db_error)?;
            removed
                .map(|value| bincode::deserialize::<StoredSession>(value.value()).map(|s| s.user_id).map_err(db_error))
                .transpose()?
        };

        txn.commit().map_err(|e| AuthError::DbError(e.to_string()))?;

        if let Some(user) = user {
            self.notify_access_change(&user);
        }

        Ok(())
    }

    pub fn clear_sessions(&self) -> Result<(), AuthError> {
        let txn = ::library::begin_write(&self.db).map_err(|e| AuthError::DbError(e.to_string()))?;

        {
            let mut table = txn.open_table(SESSIONS_TABLE).map_err(|e| AuthError::DbError(e.to_string()))?;
            let mut console_sessions = txn.open_table(CONSOLE_SESSIONS_TABLE).map_err(db_error)?;
            remove_sessions(&mut table, &mut console_sessions, None)?;
        }

        txn.commit().map_err(|e| AuthError::DbError(e.to_string()))?;

        self.access_changes.notify_all();

        Ok(())
    }

    pub fn user_from_token(&self, token: &str) -> Result<Option<AuthUser>, AuthError> {
        let read_txn = self.db.begin_read().map_err(|e| AuthError::DbError(e.to_string()))?;
        let sessions = read_txn.open_table(SESSIONS_TABLE).map_err(|e| AuthError::DbError(e.to_string()))?;

        let session = match sessions
            .get(token_digest(token).as_str())
            .map_err(|e: StorageError| AuthError::DbError(e.to_string()))?
        {
            Some(v) => {
                let s: StoredSession = bincode::deserialize(v.value()).map_err(|e: Box<bincode::ErrorKind>| AuthError::DbError(e.to_string()))?;
                s
            }
            None => return Ok(None),
        };

        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        if session.expires_at <= now {
            // Expired
            return Ok(None);
        }

        let users = read_txn.open_table(USERS_TABLE).map_err(|e| AuthError::DbError(e.to_string()))?;
        let user_result = users
            .get(session.user_id.as_str())
            .map_err(|e: StorageError| AuthError::DbError(e.to_string()))?;
        match user_result {
            Some(v) => {
                let user: AuthUser = bincode::deserialize(v.value()).map_err(|e: Box<bincode::ErrorKind>| AuthError::DbError(e.to_string()))?;
                if user.disabled {
                    Ok(None)
                } else {
                    Ok(Some(user))
                }
            }
            None => Ok(None),
        }
    }
}
