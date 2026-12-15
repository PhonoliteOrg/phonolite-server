use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use redb::{Database, ReadableTable, StorageError, TableDefinition, TableHandle};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::notifications;

pub(crate) const USERS_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("auth_users_v1");
pub(crate) const SESSIONS_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("auth_sessions_v1");
// Keep purpose metadata separate so existing serialized sessions remain readable.
pub(crate) const CONSOLE_SESSIONS_TABLE: TableDefinition<&str, &str> = TableDefinition::new("auth_console_sessions_v1");
pub(crate) const USER_ACTIVITY_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("auth_user_activity_v1");
pub(crate) const SECURITY_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("auth_security_v1");
pub(crate) const OPAQUE_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("auth_opaque_credentials_v1");

/// The expiry of a sign-in that lasts until sign-out: the last second of 9999, which every client can still represent.
pub const NEVER_EXPIRES: u64 = 253_402_300_799;

pub(crate) fn is_unsupported_auth_table(name: &str) -> bool {
    matches!(name, "users" | "sessions" | "security_v1" | "opaque_credentials_v1")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UserRole {
    SuperAdmin,
    Admin,
    User,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthUser {
    pub id: String,
    pub username: String,
    pub role: UserRole,
    pub disabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionToken {
    pub token: String,
    pub user_id: String,
    pub expires_at: u64,
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct StoredSession {
    pub(super) user_id: String,
    pub(super) expires_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserLogin {
    pub logged_in_at: u64,
    pub device: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserActivity {
    pub active_sessions: u64,
    pub last_login: Option<UserLogin>,
}

#[derive(Debug)]
pub enum AuthError {
    UserNotFound,
    InvalidPassword,
    CurrentPasswordMismatch,
    InvalidToken,
    TokenExpired,
    UserExists,
    DbError(String),
    SuperAdminProtected,
    LastAdmin,
    InvalidUsername,
    IncompatibleSchema,
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::IncompatibleSchema => write!(f, "unsupported authentication database format; restore a compatible security backup"),
            _ => write!(f, "{:?}", self),
        }
    }
}

impl std::error::Error for AuthError {}

#[derive(Clone)]
pub struct AuthStore {
    pub(crate) db: Arc<Database>,
    /// Seconds a new sign-in lasts; 0 means until sign-out. Shared by clones, so a saved setting reaches every holder.
    pub(super) session_ttl: Arc<AtomicU64>,
    presence: crate::presence::SessionPresence,
    pub(super) access_changes: notifications::AccountNotifications,
}

// The exact records used for reauthentication are compared again at commit.
// No write transaction is held while the password KDF runs.
struct PasswordChange {
    user: AuthUser,
    session: StoredSession,
    token_digest: String,
    previous_record: Vec<u8>,
    replacement_record: Vec<u8>,
}

impl AuthStore {
    pub fn new(db: Arc<Database>, session_ttl: Duration) -> Self {
        Self {
            db,
            session_ttl: Arc::new(AtomicU64::new(session_ttl.as_secs().max(1))),
            presence: Default::default(),
            access_changes: Default::default(),
        }
    }

    /// Subscribers revalidate their own token against the database after a wake.
    pub(crate) fn subscribe_access_changes(&self, user: &str) -> notifications::Subscription {
        self.access_changes.subscribe(user)
    }

    pub(super) fn notify_access_change(&self, user: &str) {
        self.access_changes.notify(user);
    }

    /// Revoke only this account's app sessions, preserving console logins and
    /// validating the initiating session in the same write transaction.
    pub fn revoke_own_sessions(&self, token: &str, keep_current: bool) -> Result<u64, AuthError> {
        let txn = ::library::begin_write(&self.db).map_err(db_error)?;
        let digest = token_digest(token);
        let session = txn
            .open_table(SESSIONS_TABLE)
            .map_err(db_error)?
            .get(digest.as_str())
            .map_err(db_error)?
            .map(|v| bincode::deserialize::<StoredSession>(v.value()).map_err(db_error))
            .transpose()?
            .ok_or(AuthError::InvalidToken)?;
        if session.expires_at <= unix_seconds() {
            return Err(AuthError::TokenExpired);
        }

        let user = txn
            .open_table(USERS_TABLE)
            .map_err(db_error)?
            .get(session.user_id.as_str())
            .map_err(db_error)?
            .map(|v| bincode::deserialize::<AuthUser>(v.value()).map_err(db_error))
            .transpose()?
            .ok_or(AuthError::InvalidToken)?;
        if user.disabled {
            return Err(AuthError::InvalidToken);
        }

        let count = self.revoke_account_sessions_in(&txn, &session.user_id, keep_current.then_some(digest.as_str()))?;
        txn.commit().map_err(db_error)?;

        self.notify_access_change(&session.user_id);

        Ok(count)
    }

    /// Sign out all app sessions for an account without ending console logins.
    pub fn revoke_account_sessions(&self, user_id: &str) -> Result<u64, AuthError> {
        let txn = ::library::begin_write(&self.db).map_err(db_error)?;
        if txn.open_table(USERS_TABLE).map_err(db_error)?.get(user_id).map_err(db_error)?.is_none() {
            return Err(AuthError::UserNotFound);
        }

        let count = self.revoke_account_sessions_in(&txn, user_id, None)?;
        txn.commit().map_err(db_error)?;

        self.notify_access_change(user_id);

        Ok(count)
    }

    fn revoke_account_sessions_in(&self, txn: &redb::WriteTransaction, user: &str, except_digest: Option<&str>) -> Result<u64, AuthError> {
        let mut table = txn.open_table(SESSIONS_TABLE).map_err(db_error)?;
        let console_sessions = txn.open_table(CONSOLE_SESSIONS_TABLE).map_err(db_error)?;
        let mut keys = Vec::new();
        for item in table.iter().map_err(db_error)? {
            let (key, value) = item.map_err(db_error)?;
            let session: StoredSession = bincode::deserialize(value.value()).map_err(db_error)?;
            if session.user_id == user && Some(key.value()) != except_digest && console_sessions.get(key.value()).map_err(db_error)?.is_none() {
                keys.push(key.value().to_owned());
            }
        }

        let count = keys.len() as u64;
        for key in keys {
            table.remove(key.as_str()).map_err(db_error)?;
        }

        Ok(count)
    }

    /// Observe only authenticated bearer requests from a client, never console
    /// cookie authentication or server-side token validation.
    pub(crate) fn observe_connection(&self, token: &str, connection: &crate::presence::HttpConnection) {
        connection.observe(&self.presence, token_digest(token));
    }

    /// Retain this handle for the lifetime of an authenticated live transport.
    pub(crate) fn connect_session(&self, token: &str) -> crate::presence::SessionConnection {
        self.presence.connect(token_digest(token))
    }

    pub fn init_tables(&self) -> Result<(), AuthError> {
        let write_txn = ::library::begin_write(&self.db).map_err(|e| AuthError::DbError(e.to_string()))?;
        // This is a new authentication schema. Never deserialize or convert
        // accounts, credentials, or sessions from a previous implementation.
        if write_txn
            .list_tables()
            .map_err(db_error)?
            .any(|table| is_unsupported_auth_table(table.name()))
        {
            return Err(AuthError::IncompatibleSchema);
        }

        {
            let users = write_txn.open_table(USERS_TABLE).map_err(|e| AuthError::DbError(e.to_string()))?;
            let sessions = write_txn.open_table(SESSIONS_TABLE).map_err(|e| AuthError::DbError(e.to_string()))?;
            let records = write_txn.open_table(OPAQUE_TABLE).map_err(db_error)?;
            let mut security = write_txn.open_table(SECURITY_TABLE).map_err(db_error)?;
            let profile = security.get("profile").map_err(db_error)?.map(|v| v.value().to_vec());
            match profile.as_deref() {
                Some(value) if value == crate::security_protocol::PROFILE.as_bytes() => {
                    let setup = security
                        .get("opaque_setup")
                        .map_err(db_error)?
                        .ok_or_else(|| db_error("OPAQUE setup is missing; restore a security backup"))?;
                    opaque_ke::ServerSetup::<crate::security_protocol::Suite>::deserialize(setup.value())
                        .map_err(|_| db_error("corrupt OPAQUE setup; restore a security backup"))?;
                }
                Some(_) => return Err(AuthError::IncompatibleSchema),
                None => {
                    if security.len().map_err(db_error)? != 0
                        || users.len().map_err(db_error)? != 0
                        || records.len().map_err(db_error)? != 0
                        || sessions.len().map_err(db_error)? != 0
                    {
                        return Err(AuthError::IncompatibleSchema);
                    }

                    let setup = opaque_ke::ServerSetup::<crate::security_protocol::Suite>::new(&mut rand08::rngs::OsRng);
                    security.insert("opaque_setup", setup.serialize().as_slice()).map_err(db_error)?;
                    security
                        .insert("profile", crate::security_protocol::PROFILE.as_bytes())
                        .map_err(db_error)?;
                }
            }

            if users.len().map_err(db_error)? != records.len().map_err(db_error)? {
                return Err(db_error("OPAQUE credential records are incomplete; restore a security backup"));
            }

            // Activity is additive metadata; existing users and sessions retain
            // their original serialized layouts and need no conversion.
            write_txn.open_table(USER_ACTIVITY_TABLE).map_err(db_error)?;
            write_txn.open_table(CONSOLE_SESSIONS_TABLE).map_err(db_error)?;
        }

        write_txn.commit().map_err(|e| AuthError::DbError(e.to_string()))?;

        Ok(())
    }

    /// Applies to sign-ins from now on; existing sign-ins keep the expiry they were given. `None` means until sign-out.
    pub fn set_session_lifetime(&self, lifetime: Option<Duration>) {
        let seconds = lifetime.map_or(0, |lifetime| lifetime.as_secs().max(1));
        self.session_ttl.store(seconds, Ordering::Release);
    }

    /// When a sign-in made at `now` expires.
    pub(super) fn session_expiry(&self, now: u64) -> u64 {
        match self.session_ttl.load(Ordering::Acquire) {
            0 => NEVER_EXPIRES,
            seconds => now.saturating_add(seconds).min(NEVER_EXPIRES),
        }
    }

    pub fn ensure_superadmin(&self) -> Result<(), AuthError> {
        let read_txn = self.db.begin_read().map_err(|e| AuthError::DbError(e.to_string()))?;
        let table = read_txn.open_table(USERS_TABLE).map_err(|e| AuthError::DbError(e.to_string()))?;
        if table.len().map_err(|e: StorageError| AuthError::DbError(e.to_string()))? > 0 {
            return Ok(());
        }

        // No users, wait for setup
        Ok(())
    }

    pub fn has_any_user(&self) -> Result<bool, AuthError> {
        let read_txn = self.db.begin_read().map_err(|e| AuthError::DbError(e.to_string()))?;
        let table = read_txn.open_table(USERS_TABLE).map_err(|e| AuthError::DbError(e.to_string()))?;

        Ok(table.len().unwrap_or(0) > 0)
    }

    pub fn has_admin(&self) -> Result<bool, AuthError> {
        let read_txn = self.db.begin_read().map_err(|e| AuthError::DbError(e.to_string()))?;
        let table = read_txn.open_table(USERS_TABLE).map_err(|e| AuthError::DbError(e.to_string()))?;

        for item in table.iter().map_err(|e: StorageError| AuthError::DbError(e.to_string()))? {
            let item = item.map_err(|e: StorageError| AuthError::DbError(e.to_string()))?;
            let user: AuthUser = bincode::deserialize(item.1.value()).map_err(|e| AuthError::DbError(e.to_string()))?;
            if matches!(user.role, UserRole::Admin | UserRole::SuperAdmin) && !user.disabled {
                return Ok(true);
            }
        }

        Ok(false)
    }

    pub fn create_superadmin(&self, username: &str, password: &str) -> Result<AuthUser, AuthError> {
        self.create_user_internal(username, password, UserRole::SuperAdmin, true)
    }

    pub fn create_user(&self, username: &str, password: &str, role: UserRole) -> Result<AuthUser, AuthError> {
        self.create_user_internal(username, password, role, false)
    }

    fn create_user_internal(&self, username: &str, password: &str, role: UserRole, require_empty: bool) -> Result<AuthUser, AuthError> {
        let username = username.trim();
        if username.is_empty() || username.len() > 128 {
            return Err(AuthError::InvalidUsername);
        }

        let txn = ::library::begin_write(&self.db).map_err(|e| AuthError::DbError(e.to_string()))?;

        {
            let mut table = txn.open_table(USERS_TABLE).map_err(|e| AuthError::DbError(e.to_string()))?;
            if require_empty && !table.is_empty().map_err(db_error)? {
                return Err(AuthError::UserExists);
            }

            for item in table.iter().map_err(|e: StorageError| AuthError::DbError(e.to_string()))? {
                let item = item.map_err(|e: StorageError| AuthError::DbError(e.to_string()))?;
                let user: AuthUser = bincode::deserialize(item.1.value()).map_err(|e| AuthError::DbError(e.to_string()))?;
                if user.username.eq_ignore_ascii_case(username) {
                    return Err(AuthError::UserExists);
                }
            }

            let id = uuid::Uuid::new_v4().to_string();

            if password.is_empty() || password.len() > 1024 {
                return Err(AuthError::InvalidPassword);
            }

            let record = crate::security_protocol::enroll(&self.opaque_setup()?, id.as_bytes(), password.as_bytes()).map_err(db_error)?;
            txn.open_table(OPAQUE_TABLE)
                .map_err(db_error)?
                .insert(id.as_str(), record.as_slice())
                .map_err(db_error)?;
            let user = AuthUser {
                id: id.clone(),
                username: username.to_string(),
                role,
                disabled: false,
            };

            let bytes = bincode::serialize(&user).map_err(|e| AuthError::DbError(e.to_string()))?;
            table
                .insert(id.as_str(), bytes.as_slice())
                .map_err(|e| AuthError::DbError(e.to_string()))?;
        }

        txn.commit().map_err(|e| AuthError::DbError(e.to_string()))?;

        // Fetch to return
        self.get_user_by_username(username).map(|u| u.unwrap())
    }

    pub fn authenticate(&self, username: &str, password: &str) -> Result<Option<AuthUser>, AuthError> {
        let user = match self.get_user_by_username(username)? {
            Some(u) => u,
            None => return Ok(None),
        };

        if user.disabled {
            return Ok(None);
        }

        Ok(if self.verify_opaque_password(&user.id, password)? {
            Some(user)
        } else {
            None
        })
    }

    pub fn get_user(&self, id: &str) -> Result<Option<AuthUser>, AuthError> {
        let read_txn = self.db.begin_read().map_err(|e| AuthError::DbError(e.to_string()))?;
        let table = read_txn.open_table(USERS_TABLE).map_err(|e| AuthError::DbError(e.to_string()))?;
        let result = table.get(id).map_err(|e: StorageError| AuthError::DbError(e.to_string()))?;
        match result {
            Some(v) => Ok(Some(
                bincode::deserialize(v.value()).map_err(|e: Box<bincode::ErrorKind>| AuthError::DbError(e.to_string()))?,
            )),
            None => Ok(None),
        }
    }

    pub fn get_user_by_username(&self, username: &str) -> Result<Option<AuthUser>, AuthError> {
        let read_txn = self.db.begin_read().map_err(|e| AuthError::DbError(e.to_string()))?;
        let table = read_txn.open_table(USERS_TABLE).map_err(|e| AuthError::DbError(e.to_string()))?;
        for item in table.iter().map_err(|e: StorageError| AuthError::DbError(e.to_string()))? {
            let item = item.map_err(|e: StorageError| AuthError::DbError(e.to_string()))?;
            let user: AuthUser = bincode::deserialize(item.1.value()).map_err(|e| AuthError::DbError(e.to_string()))?;
            if user.username.eq_ignore_ascii_case(username) {
                return Ok(Some(user));
            }
        }

        Ok(None)
    }

    pub fn list_users(&self) -> Result<Vec<AuthUser>, AuthError> {
        let read_txn = self.db.begin_read().map_err(|e| AuthError::DbError(e.to_string()))?;
        let table = read_txn.open_table(USERS_TABLE).map_err(|e| AuthError::DbError(e.to_string()))?;
        let mut users = Vec::new();
        for item in table.iter().map_err(|e: StorageError| AuthError::DbError(e.to_string()))? {
            let item = item.map_err(|e: StorageError| AuthError::DbError(e.to_string()))?;
            let user: AuthUser = bincode::deserialize(item.1.value()).map_err(|e| AuthError::DbError(e.to_string()))?;
            users.push(user);
        }

        Ok(users)
    }

    pub fn user_activity(&self) -> Result<HashMap<String, UserActivity>, AuthError> {
        let txn = self.db.begin_read().map_err(db_error)?;
        let users = txn.open_table(USERS_TABLE).map_err(db_error)?;
        let logins = txn.open_table(USER_ACTIVITY_TABLE).map_err(db_error)?;
        let sessions = txn.open_table(SESSIONS_TABLE).map_err(db_error)?;
        let mut activity = HashMap::new();
        let mut enabled_users = HashSet::new();
        for entry in users.iter().map_err(db_error)? {
            let (id, value) = entry.map_err(db_error)?;
            let user: AuthUser = bincode::deserialize(value.value()).map_err(db_error)?;
            if !user.disabled {
                enabled_users.insert(id.value().to_string());
            }

            let last_login = logins
                .get(id.value())
                .map_err(db_error)?
                .map(|value| bincode::deserialize(value.value()).map_err(db_error))
                .transpose()?;
            activity.insert(
                id.value().to_string(),
                UserActivity {
                    active_sessions: 0,
                    last_login,
                },
            );
        }

        let now = unix_seconds();
        for digest in self.presence.active_sessions() {
            let Some(value) = sessions.get(digest.as_str()).map_err(db_error)? else {
                continue;
            };

            let session: StoredSession = bincode::deserialize(value.value()).map_err(db_error)?;
            if session.expires_at > now && enabled_users.contains(&session.user_id) {
                if let Some(user) = activity.get_mut(&session.user_id) {
                    user.active_sessions += 1;
                }
            }
        }

        Ok(activity)
    }

    pub fn update_user(&self, id: &str, username: &str, password: Option<&str>, role: UserRole) -> Result<(), AuthError> {
        let username = username.trim();
        if username.is_empty() || username.len() > 128 {
            return Err(AuthError::InvalidUsername);
        }

        let txn = ::library::begin_write(&self.db).map_err(|e| AuthError::DbError(e.to_string()))?;

        {
            let mut table = txn.open_table(USERS_TABLE).map_err(|e| AuthError::DbError(e.to_string()))?;
            let mut user: AuthUser = {
                let user_result = table.get(id).map_err(|e: StorageError| AuthError::DbError(e.to_string()))?;
                match user_result {
                    Some(v) => bincode::deserialize(v.value()).map_err(|e: Box<bincode::ErrorKind>| AuthError::DbError(e.to_string()))?,
                    None => return Err(AuthError::UserNotFound),
                }
            };

            // Check username uniqueness if changed
            if !user.username.eq_ignore_ascii_case(username) {
                for item in table.iter().map_err(|e: StorageError| AuthError::DbError(e.to_string()))? {
                    let item = item.map_err(|e: StorageError| AuthError::DbError(e.to_string()))?;
                    let u: AuthUser = bincode::deserialize(item.1.value()).map_err(|e| AuthError::DbError(e.to_string()))?;
                    if u.id != id && u.username.eq_ignore_ascii_case(username) {
                        return Err(AuthError::UserExists);
                    }
                }
            }

            user.username = username.to_string();
            user.role = role;
            if let Some(pw) = password {
                if pw.is_empty() || pw.len() > 1024 {
                    return Err(AuthError::InvalidPassword);
                }

                let record = crate::security_protocol::enroll(&self.opaque_setup()?, id.as_bytes(), pw.as_bytes()).map_err(db_error)?;
                txn.open_table(OPAQUE_TABLE)
                    .map_err(db_error)?
                    .insert(id, record.as_slice())
                    .map_err(db_error)?;
            }

            let bytes = bincode::serialize(&user).map_err(|e| AuthError::DbError(e.to_string()))?;
            table.insert(id, bytes.as_slice()).map_err(|e| AuthError::DbError(e.to_string()))?;
        }

        self.revoke_user_sessions_in(&txn, id)?;

        txn.commit().map_err(|e| AuthError::DbError(e.to_string()))?;

        self.notify_access_change(id);

        Ok(())
    }

    pub fn update_password(&self, id: &str, password: &str) -> Result<(), AuthError> {
        if password.is_empty() || password.len() > 1024 {
            return Err(AuthError::InvalidPassword);
        }

        let record = crate::security_protocol::enroll(&self.opaque_setup()?, id.as_bytes(), password.as_bytes()).map_err(db_error)?;
        let txn = ::library::begin_write(&self.db).map_err(|e| AuthError::DbError(e.to_string()))?;

        {
            let table = txn.open_table(USERS_TABLE).map_err(|e| AuthError::DbError(e.to_string()))?;
            if table.get(id).map_err(db_error)?.is_none() {
                return Err(AuthError::UserNotFound);
            }

            txn.open_table(OPAQUE_TABLE)
                .map_err(db_error)?
                .insert(id, record.as_slice())
                .map_err(db_error)?;
        }

        self.revoke_user_sessions_in(&txn, id)?;

        txn.commit().map_err(|e| AuthError::DbError(e.to_string()))?;

        self.notify_access_change(id);

        Ok(())
    }

    /// Change only the account identified by a live session, with reauthentication.
    /// A concurrent logout, account edit, disable or password reset makes this fail.
    pub fn change_own_password(&self, token: &str, current_password: &str, new_password: &str) -> Result<(), AuthError> {
        let change = self.prepare_password_change(token, current_password, new_password)?;
        self.commit_password_change(change)
    }

    fn prepare_password_change(&self, token: &str, current_password: &str, new_password: &str) -> Result<PasswordChange, AuthError> {
        if current_password.len() > 1024 || new_password.len() > 1024 || new_password.is_empty() {
            return Err(AuthError::InvalidPassword);
        }

        let digest = token_digest(token);
        let (user, session, previous_record) = {
            let txn = self.db.begin_read().map_err(db_error)?;
            let sessions = txn.open_table(SESSIONS_TABLE).map_err(db_error)?;
            let value = sessions.get(digest.as_str()).map_err(db_error)?.ok_or(AuthError::InvalidToken)?;
            let session: StoredSession = bincode::deserialize(value.value()).map_err(db_error)?;
            if session.expires_at <= unix_seconds() {
                return Err(AuthError::InvalidToken);
            }

            let users = txn.open_table(USERS_TABLE).map_err(db_error)?;
            let value = users.get(session.user_id.as_str()).map_err(db_error)?.ok_or(AuthError::InvalidToken)?;
            let user: AuthUser = bincode::deserialize(value.value()).map_err(db_error)?;
            if user.disabled {
                return Err(AuthError::InvalidToken);
            }

            let records = txn.open_table(OPAQUE_TABLE).map_err(db_error)?;
            let record = records.get(user.id.as_str()).map_err(db_error)?.ok_or(AuthError::InvalidToken)?;
            (user, session, record.value().to_vec())
        };
        let setup = self.opaque_setup()?;
        if !Self::verify_password_record(&setup, &user.id, &previous_record, current_password)? {
            return Err(AuthError::CurrentPasswordMismatch);
        }

        let replacement_record = crate::security_protocol::enroll(&setup, user.id.as_bytes(), new_password.as_bytes()).map_err(db_error)?;

        Ok(PasswordChange {
            user,
            session,
            token_digest: digest,
            previous_record,
            replacement_record,
        })
    }

    fn commit_password_change(&self, change: PasswordChange) -> Result<(), AuthError> {
        let txn = ::library::begin_write(&self.db).map_err(db_error)?;

        {
            let users = txn.open_table(USERS_TABLE).map_err(db_error)?;
            let value = users.get(change.user.id.as_str()).map_err(db_error)?.ok_or(AuthError::InvalidToken)?;
            let user: AuthUser = bincode::deserialize(value.value()).map_err(db_error)?;
            if user.disabled || user != change.user {
                return Err(AuthError::InvalidToken);
            }

            let sessions = txn.open_table(SESSIONS_TABLE).map_err(db_error)?;
            let value = sessions
                .get(change.token_digest.as_str())
                .map_err(db_error)?
                .ok_or(AuthError::InvalidToken)?;
            let session: StoredSession = bincode::deserialize(value.value()).map_err(db_error)?;
            if session != change.session || session.expires_at <= unix_seconds() {
                return Err(AuthError::InvalidToken);
            }

            let mut records = txn.open_table(OPAQUE_TABLE).map_err(db_error)?;
            let record = records.get(user.id.as_str()).map_err(db_error)?.ok_or(AuthError::InvalidToken)?;
            if record.value() != change.previous_record.as_slice() {
                return Err(AuthError::InvalidToken);
            }

            drop(record);
            records.insert(user.id.as_str(), change.replacement_record.as_slice()).map_err(db_error)?;
        }

        let console_session = txn
            .open_table(CONSOLE_SESSIONS_TABLE)
            .map_err(db_error)?
            .get(change.token_digest.as_str())
            .map_err(db_error)?
            .is_some();
        self.revoke_user_sessions_in(&txn, &change.user.id)?;

        {
            // This exact session was reauthenticated and checked above. Keep its
            // original expiry, atomically with revoking all other sessions, so
            // the initiating device can continue playback and downloads.
            let mut sessions = txn.open_table(SESSIONS_TABLE).map_err(db_error)?;
            let bytes = bincode::serialize(&change.session).map_err(db_error)?;
            sessions.insert(change.token_digest.as_str(), bytes.as_slice()).map_err(db_error)?;
            if console_session {
                txn.open_table(CONSOLE_SESSIONS_TABLE)
                    .map_err(db_error)?
                    .insert(change.token_digest.as_str(), change.user.id.as_str())
                    .map_err(db_error)?;
            }
        }

        txn.commit().map_err(db_error)?;

        self.notify_access_change(&change.user.id);

        Ok(())
    }

    pub fn delete_user(&self, id: &str) -> Result<(), AuthError> {
        let txn = ::library::begin_write(&self.db).map_err(|e| AuthError::DbError(e.to_string()))?;

        {
            let mut table = txn.open_table(USERS_TABLE).map_err(|e| AuthError::DbError(e.to_string()))?;

            // Check if last admin
            let mut admin_count = 0;
            let mut target_is_admin = false;
            for item in table.iter().map_err(|e: StorageError| AuthError::DbError(e.to_string()))? {
                let item = item.map_err(|e: StorageError| AuthError::DbError(e.to_string()))?;
                let u: AuthUser = bincode::deserialize(item.1.value()).map_err(|e| AuthError::DbError(e.to_string()))?;
                if matches!(u.role, UserRole::SuperAdmin | UserRole::Admin) {
                    admin_count += 1;
                    if u.id == id {
                        target_is_admin = true;
                    }
                }
            }

            if target_is_admin && admin_count <= 1 {
                return Err(AuthError::LastAdmin);
            }

            table.remove(id).map_err(|e| AuthError::DbError(e.to_string()))?;
            txn.open_table(OPAQUE_TABLE).map_err(db_error)?.remove(id).map_err(db_error)?;
            txn.open_table(USER_ACTIVITY_TABLE).map_err(db_error)?.remove(id).map_err(db_error)?;
        }

        self.revoke_user_sessions_in(&txn, id)?;

        txn.commit().map_err(|e| AuthError::DbError(e.to_string()))?;

        self.notify_access_change(id);

        Ok(())
    }

    pub fn opaque_setup(&self) -> Result<opaque_ke::ServerSetup<crate::security_protocol::Suite>, AuthError> {
        let txn = self.db.begin_read().map_err(db_error)?;
        let table = txn.open_table(SECURITY_TABLE).map_err(db_error)?;
        let value = table
            .get("opaque_setup")
            .map_err(db_error)?
            .ok_or_else(|| db_error("OPAQUE setup missing"))?;
        opaque_ke::ServerSetup::deserialize(value.value()).map_err(|_| db_error("corrupt OPAQUE setup; restore backup"))
    }

    pub fn opaque_record(&self, id: &str) -> Result<Option<Vec<u8>>, AuthError> {
        let txn = self.db.begin_read().map_err(db_error)?;
        let table = txn.open_table(OPAQUE_TABLE).map_err(db_error)?;
        let value = table.get(id).map_err(db_error)?.map(|v| v.value().to_vec());

        Ok(value)
    }

    fn verify_opaque_password(&self, id: &str, password: &str) -> Result<bool, AuthError> {
        let Some(record) = self.opaque_record(id)? else {
            return Ok(false);
        };

        Self::verify_password_record(&self.opaque_setup()?, id, &record, password)
    }

    fn verify_password_record(
        setup: &opaque_ke::ServerSetup<crate::security_protocol::Suite>,
        id: &str,
        record: &[u8],
        password: &str,
    ) -> Result<bool, AuthError> {
        use opaque_ke::{ClientLogin, ClientLoginFinishParameters, Identifiers, ServerLogin, ServerLoginParameters, ServerRegistration};

        use crate::security_protocol::{ksf, Suite, SERVER_IDENTITY};

        let mut rng = rand08::rngs::OsRng;
        let first = ClientLogin::<Suite>::start(&mut rng, password.as_bytes()).map_err(db_error)?;
        let response = ServerLogin::start(
            &mut rng,
            setup,
            Some(ServerRegistration::deserialize(record).map_err(db_error)?),
            first.message,
            id.as_bytes(),
            ServerLoginParameters {
                context: Some(b"phonolite-local-admin-v1"),
                identifiers: Identifiers {
                    client: None,
                    server: Some(SERVER_IDENTITY),
                },
            },
        )
        .map_err(db_error)?;
        let hash = ksf();
        let proof = first.state.finish(
            &mut rng,
            password.as_bytes(),
            response.message,
            ClientLoginFinishParameters::new(
                Some(b"phonolite-local-admin-v1"),
                Identifiers {
                    client: None,
                    server: Some(SERVER_IDENTITY),
                },
                Some(&hash),
            ),
        );

        Ok(proof.is_ok_and(|p| {
            response
                .state
                .finish(
                    p.message,
                    ServerLoginParameters {
                        context: Some(b"phonolite-local-admin-v1"),
                        identifiers: Identifiers {
                            client: None,
                            server: Some(SERVER_IDENTITY),
                        },
                    },
                )
                .is_ok()
        }))
    }

    fn revoke_user_sessions_in(&self, txn: &redb::WriteTransaction, id: &str) -> Result<(), AuthError> {
        let mut sessions = txn.open_table(SESSIONS_TABLE).map_err(db_error)?;
        let mut console_sessions = txn.open_table(CONSOLE_SESSIONS_TABLE).map_err(db_error)?;
        remove_sessions(&mut sessions, &mut console_sessions, Some(id))
    }
}

pub(super) fn db_error(error: impl std::fmt::Display) -> AuthError {
    AuthError::DbError(error.to_string())
}

fn unix_seconds() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

pub(super) fn remove_sessions(
    table: &mut redb::Table<&str, &[u8]>,
    console_sessions: &mut redb::Table<&str, &str>,
    user_id: Option<&str>,
) -> Result<(), AuthError> {
    let mut keys = Vec::new();
    for entry in table.iter().map_err(db_error)? {
        let (key, value) = entry.map_err(db_error)?;
        if user_id.is_none() || bincode::deserialize::<StoredSession>(value.value()).map_or(true, |s| Some(s.user_id.as_str()) == user_id) {
            keys.push(key.value().to_string());
        }
    }

    for key in keys {
        table.remove(key.as_str()).map_err(db_error)?;
        console_sessions.remove(key.as_str()).map_err(db_error)?;
    }

    Ok(())
}

pub(super) fn token_digest(token: &str) -> String {
    format!("{:x}", Sha256::digest(token.as_bytes()))
}

pub(super) fn generate_token() -> String {
    use rand08::RngCore;

    let mut bytes = [0u8; 32];
    rand08::rngs::OsRng.fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
