use std::path::PathBuf;
use std::sync::{Arc, Barrier};
use std::time::Duration;

use redb::{Database, ReadableTable};

use super::{AuthStore, UserRole};

struct TestDb {
    path: PathBuf,
}

impl Drop for TestDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn test_store() -> (AuthStore, TestDb) {
    let path = std::env::temp_dir().join(format!("phonolite-auth-test-{}.redb", uuid::Uuid::new_v4()));
    let db = Arc::new(Database::create(&path).unwrap());
    let store = AuthStore::new(db, Duration::from_secs(60));
    store.init_tables().unwrap();
    (store, TestDb { path })
}

fn set_disabled(store: &AuthStore, user_id: &str, disabled: bool) {
    let txn = ::library::begin_write(&store.db).unwrap();

    {
        let mut table = txn.open_table(super::USERS_TABLE).unwrap();
        let bytes = table.get(user_id).unwrap().unwrap().value().to_vec();
        let mut user: super::AuthUser = bincode::deserialize(&bytes).unwrap();
        user.disabled = disabled;
        let bytes = bincode::serialize(&user).unwrap();
        table.insert(user_id, bytes.as_slice()).unwrap();
    }

    txn.commit().unwrap();
}

#[test]
fn concurrent_initial_setup_creates_exactly_one_superadmin() {
    let (store, _db) = test_store();
    let store = Arc::new(store);
    let barrier = Arc::new(Barrier::new(8));
    let workers = (0..8)
        .map(|index| {
            let store = Arc::clone(&store);
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                store.create_superadmin(&format!("owner-{index}"), "password")
            })
        })
        .collect::<Vec<_>>();

    let outcomes = workers.into_iter().map(|worker| worker.join().unwrap()).collect::<Vec<_>>();
    assert_eq!(outcomes.iter().filter(|result| result.is_ok()).count(), 1);
    assert!(outcomes
        .iter()
        .filter_map(|result| result.as_ref().err())
        .all(|error| matches!(error, super::AuthError::UserExists)));
    let users = store.list_users().unwrap();
    assert_eq!(users.len(), 1);
    assert_eq!(users[0].role, UserRole::SuperAdmin);
}

#[test]
fn account_revocation_is_atomic_scoped_and_wakes_live_subscribers() {
    let (store, _db) = test_store();
    let user = store.create_user("alice", "password", UserRole::Admin).unwrap();
    let other = store.create_user("bob", "password", UserRole::User).unwrap();
    let current = store.create_session(&user.id).unwrap();
    let second = store.create_session(&user.id).unwrap();
    let foreign = store.create_session(&other.id).unwrap();
    let console = store.create_console_session(&user.id).unwrap();
    let second_console = store.create_console_session(&user.id).unwrap();
    let mut access = store.subscribe_access_changes(&user.id);
    assert_eq!(store.revoke_own_sessions(&current.token, true).unwrap(), 1);
    assert!(access.has_changed().unwrap());
    access.borrow_and_update();
    assert!(store.user_from_token(&current.token).unwrap().is_some());
    assert!(store.user_from_token(&second.token).unwrap().is_none());
    assert!(store.user_from_token(&console.token).unwrap().is_some());
    assert!(store.user_from_token(&second_console.token).unwrap().is_some());
    assert!(store.user_from_token(&foreign.token).unwrap().is_some());
    assert!(store.revoke_own_sessions(&second.token, false).is_err());
    assert!(!access.has_changed().unwrap());
    assert_eq!(store.revoke_own_sessions(&current.token, false).unwrap(), 1);
    assert!(store.user_from_token(&current.token).unwrap().is_none());
    assert!(store.user_from_token(&console.token).unwrap().is_some());
    assert!(store.user_from_token(&second_console.token).unwrap().is_some());
    assert!(store.user_from_token(&foreign.token).unwrap().is_some());
    assert_eq!(store.revoke_account_sessions(&other.id).unwrap(), 1);
    assert!(store.user_from_token(&foreign.token).unwrap().is_none());
}

#[test]
fn console_revocation_preserves_console_sessions_across_reopening() {
    let (store, db) = test_store();
    let user = store.create_superadmin("admin", "password").unwrap();
    let other = store.create_user("other", "password", UserRole::Admin).unwrap();
    let client = store.create_session(&user.id).unwrap();
    let console = store.create_console_session(&user.id).unwrap();
    let second_console = store.create_console_session(&user.id).unwrap();
    let foreign = store.create_session(&other.id).unwrap();
    let foreign_console = store.create_console_session(&other.id).unwrap();
    drop(store);

    let reopened = AuthStore::new(Arc::new(Database::open(&db.path).unwrap()), Duration::from_secs(60));
    reopened.init_tables().unwrap();
    assert_eq!(reopened.revoke_account_sessions(&user.id).unwrap(), 1);
    assert!(reopened.user_from_token(&client.token).unwrap().is_none());
    for token in [&console, &second_console, &foreign, &foreign_console] {
        assert!(reopened.user_from_token(&token.token).unwrap().is_some());
    }

    assert_eq!(reopened.revoke_account_sessions(&user.id).unwrap(), 0);
    reopened.revoke_session(&console.token).unwrap();
    assert!(reopened.user_from_token(&console.token).unwrap().is_none());
    assert!(reopened.user_from_token(&second_console.token).unwrap().is_some());
    let read = reopened.db.begin_read().unwrap();
    let markers = read.open_table(super::CONSOLE_SESSIONS_TABLE).unwrap();
    assert!(markers.get(super::token_digest(&console.token).as_str()).unwrap().is_none());
}

#[test]
fn security_mutations_still_revoke_console_sessions_and_remove_markers() {
    let (store, _db) = test_store();
    store.create_superadmin("owner", "password").unwrap();
    for action in ["password", "update", "delete", "clear"] {
        let user = store.create_user(action, "password", UserRole::Admin).unwrap();
        let client = store.create_session(&user.id).unwrap();
        let console = store.create_console_session(&user.id).unwrap();
        match action {
            "password" => store.update_password(&user.id, "replacement").unwrap(),
            "update" => store.update_user(&user.id, action, None, UserRole::User).unwrap(),
            "delete" => store.delete_user(&user.id).unwrap(),
            "clear" => store.clear_sessions().unwrap(),
            _ => unreachable!(),
        }

        assert!(store.user_from_token(&client.token).unwrap().is_none());
        assert!(store.user_from_token(&console.token).unwrap().is_none());
        let read = store.db.begin_read().unwrap();
        let markers = read.open_table(super::CONSOLE_SESSIONS_TABLE).unwrap();
        assert!(markers.is_empty().unwrap());
    }
}

#[test]
fn password_change_preserves_only_the_reauthenticated_session_and_its_purpose() {
    let (store, _db) = test_store();
    let user = store.create_superadmin("admin", "password").unwrap();
    let console = store.create_console_session(&user.id).unwrap();
    let second_console = store.create_console_session(&user.id).unwrap();
    let client = store.create_session(&user.id).unwrap();
    store.change_own_password(&console.token, "password", "replacement").unwrap();
    assert!(store.user_from_token(&console.token).unwrap().is_some());
    assert!(store.user_from_token(&second_console.token).unwrap().is_none());
    assert!(store.user_from_token(&client.token).unwrap().is_none());
    assert_eq!(store.revoke_account_sessions(&user.id).unwrap(), 0);
    assert!(store.user_from_token(&console.token).unwrap().is_some());

    let client = store.create_session(&user.id).unwrap();
    store.change_own_password(&client.token, "replacement", "next password").unwrap();
    assert!(store.user_from_token(&console.token).unwrap().is_none());
    assert!(store.user_from_token(&client.token).unwrap().is_some());
    assert_eq!(store.revoke_account_sessions(&user.id).unwrap(), 1);
}

#[test]
fn authenticate_and_session_round_trip() {
    let (store, _db) = test_store();
    let user = store.create_superadmin("admin", "hunter2").unwrap();

    let authenticated = store.authenticate("admin", "hunter2").unwrap().unwrap();
    let session = store.create_session(&user.id).unwrap();
    let from_token = store.user_from_token(&session.token).unwrap().unwrap();

    assert_eq!(authenticated.id, user.id);
    assert_eq!(from_token.username, "admin");
    assert_eq!(from_token.role, UserRole::SuperAdmin);
}

#[test]
fn a_saved_sign_in_length_applies_to_new_sign_ins_only() {
    let (store, _db) = test_store();
    let user = store.create_superadmin("admin", "hunter2").unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let hourly = store.create_session(&user.id).unwrap();
    assert!((now + 60..=now + 61).contains(&hourly.expires_at));

    store.set_session_lifetime(None);
    let lasting = store.create_session(&user.id).unwrap();
    assert_eq!(lasting.expires_at, super::NEVER_EXPIRES);
    assert!(store.user_from_token(&lasting.token).unwrap().is_some());

    store.set_session_lifetime(Some(Duration::from_secs(2 * 24 * 60 * 60)));
    let daily = store.create_session(&user.id).unwrap();
    assert!((now + 2 * 24 * 60 * 60..=now + 2 * 24 * 60 * 60 + 1).contains(&daily.expires_at));
    assert!(
        store.user_from_token(&lasting.token).unwrap().is_some(),
        "turning expiry back on leaves lasting sign-ins valid"
    );
}

#[test]
fn console_sign_ins_do_not_create_or_overwrite_client_activity() {
    let (store, _db) = test_store();
    let user = store.create_superadmin("admin", "hunter2").unwrap();
    let console = store.create_console_session(&user.id).unwrap();
    assert_eq!(store.user_from_token(&console.token).unwrap(), Some(user.clone()));
    assert_eq!(store.user_activity().unwrap()[&user.id], super::UserActivity::default());

    let client = store.create_session_with_device(&user.id, "Phonolite on Android").unwrap();
    let connection = crate::presence::HttpConnection::default();
    store.observe_connection(&client.token, &connection);
    let client_activity = store.user_activity().unwrap().remove(&user.id).unwrap();
    assert_eq!(client_activity.active_sessions, 1);
    assert_eq!(client_activity.last_login.as_ref().unwrap().device, "Phonolite on Android");

    let second_console = store.create_console_session(&user.id).unwrap();
    assert!(store.user_from_token(&second_console.token).unwrap().is_some());
    assert_eq!(store.user_activity().unwrap()[&user.id], client_activity);
    store.revoke_session(&console.token).unwrap();
    assert_eq!(store.user_activity().unwrap()[&user.id], client_activity);

    connection.close();
    let offline = store.user_activity().unwrap().remove(&user.id).unwrap();
    assert_eq!(offline.active_sessions, 0);
    assert_eq!(offline.last_login, client_activity.last_login);
    assert!(store.user_from_token(&second_console.token).unwrap().is_some());
}

#[test]
fn user_activity_counts_live_sessions_and_preserves_last_login_on_revocation() {
    let (store, _db) = test_store();
    let user = store.create_superadmin("admin", "hunter2").unwrap();
    let empty = store.user_activity().unwrap();
    assert_eq!(empty[&user.id], super::UserActivity::default());

    let first = store.create_session_with_device(&user.id, "Firefox on Windows").unwrap();
    let second = store.create_session_with_device(&user.id, "Phonolite on Android").unwrap();
    assert_eq!(store.user_activity().unwrap()[&user.id].active_sessions, 0);
    let first_connection = store.connect_session(&first.token);
    let _second_connection = store.connect_session(&second.token);
    let duplicate_transport = store.connect_session(&second.token);
    assert_eq!(store.clone().user_activity().unwrap()[&user.id].active_sessions, 2);
    drop(duplicate_transport);
    drop(first_connection);
    assert_eq!(store.user_activity().unwrap()[&user.id].active_sessions, 1);
    let _first_connection = store.connect_session(&first.token);
    let _expired_connection = store.connect_session("expired-token");
    let txn = ::library::begin_write(&store.db).unwrap();

    {
        let bytes = bincode::serialize(&super::StoredSession {
            user_id: user.id.clone(),
            expires_at: super::unix_seconds(),
        })
        .unwrap();
        txn.open_table(super::SESSIONS_TABLE)
            .unwrap()
            .insert(super::token_digest("expired-token").as_str(), bytes.as_slice())
            .unwrap();
    }

    txn.commit().unwrap();

    let activity = store.user_activity().unwrap().remove(&user.id).unwrap();
    assert_eq!(activity.active_sessions, 2);
    let login = activity.last_login.unwrap();
    assert_eq!(login.device, "Phonolite on Android");
    assert_eq!(login.logged_in_at, second.expires_at - 60);

    store.revoke_session(&first.token).unwrap();
    let activity = store.user_activity().unwrap().remove(&user.id).unwrap();
    assert_eq!(activity.active_sessions, 1);
    assert_eq!(activity.last_login.as_ref(), Some(&login));
    store.clear_sessions().unwrap();
    let activity = store.user_activity().unwrap().remove(&user.id).unwrap();
    assert_eq!(activity.active_sessions, 0);
    assert_eq!(activity.last_login.as_ref(), Some(&login));
}

#[test]
fn user_activity_is_additive_to_existing_accounts_and_sessions_and_survives_reopen() {
    let (store, db) = test_store();
    let user = store.create_superadmin("admin", "hunter2").unwrap();
    let session = store.create_session(&user.id).unwrap();
    // Simulate a database written before activity tracking existed.
    let txn = ::library::begin_write(&store.db).unwrap();
    txn.delete_table(super::USER_ACTIVITY_TABLE).unwrap();

    txn.commit().unwrap();

    drop(store);

    let store = AuthStore::new(Arc::new(Database::open(&db.path).unwrap()), Duration::from_secs(60));
    store.init_tables().unwrap();
    assert_eq!(store.user_from_token(&session.token).unwrap(), Some(user.clone()));
    let activity = store.user_activity().unwrap().remove(&user.id).unwrap();
    assert_eq!(activity.active_sessions, 0, "persisted tokens are offline after restart");
    assert!(activity.last_login.is_none());
    let _connection = store.connect_session(&session.token);
    assert_eq!(store.user_activity().unwrap()[&user.id].active_sessions, 1);

    store.create_session_with_device(&user.id, "Safari on iPhone").unwrap();
    store.clear_sessions().unwrap();
    drop(store);
    let store = AuthStore::new(Arc::new(Database::open(&db.path).unwrap()), Duration::from_secs(60));
    store.init_tables().unwrap();
    let activity = store.user_activity().unwrap().remove(&user.id).unwrap();
    assert_eq!(activity.active_sessions, 0);
    assert_eq!(activity.last_login.unwrap().device, "Safari on iPhone");
}

#[test]
fn user_activity_excludes_disabled_accounts_and_rejected_logins_and_cleans_deleted_users() {
    let (store, _db) = test_store();
    let user = store.create_user("listener", "hunter2", UserRole::User).unwrap();
    let session = store.create_session_with_device(&user.id, "Firefox on Linux").unwrap();
    let _connection = store.connect_session(&session.token);
    let original = store.user_activity().unwrap().remove(&user.id).unwrap();
    assert!(matches!(
        store.create_bound_session_with_device(&user.id, &[0; 32], "bad proof"),
        Err(super::AuthError::InvalidPassword)
    ));
    assert_eq!(store.user_activity().unwrap()[&user.id], original);

    set_disabled(&store, &user.id, true);
    assert!(store.create_session_with_device(&user.id, "disabled").is_err());
    let activity = store.user_activity().unwrap().remove(&user.id).unwrap();
    assert_eq!(activity.active_sessions, 0);
    assert_eq!(activity.last_login, original.last_login);

    store.delete_user(&user.id).unwrap();
    assert!(!store.user_activity().unwrap().contains_key(&user.id));
    let txn = store.db.begin_read().unwrap();
    assert!(txn
        .open_table(super::USER_ACTIVITY_TABLE)
        .unwrap()
        .get(user.id.as_str())
        .unwrap()
        .is_none());
}

#[test]
fn usernames_are_unique_case_insensitively() {
    let (store, _db) = test_store();
    store.create_superadmin("Admin", "hunter2").unwrap();

    let err = store.create_user("admin", "secret", UserRole::User).unwrap_err();

    assert!(matches!(err, super::AuthError::UserExists));
}

#[test]
fn update_password_preserves_username_and_role() {
    let (store, _db) = test_store();
    let user = store.create_superadmin("root", "old-password").unwrap();

    store.update_password(&user.id, "new-password").unwrap();

    let updated = store.get_user(&user.id).unwrap().unwrap();
    let authenticated = store.authenticate("root", "new-password").unwrap().unwrap();

    assert_eq!(updated.username, "root");
    assert_eq!(updated.role, UserRole::SuperAdmin);
    assert_eq!(authenticated.id, user.id);
}

#[test]
fn self_service_change_reauthenticates_and_preserves_exact_password() {
    let (store, _db) = test_store();
    let user = store.create_user("listener", "old-password", UserRole::User).unwrap();
    let session = store.create_session(&user.id).unwrap();
    let second_session = store.create_session(&user.id).unwrap();
    assert!(matches!(
        store.change_own_password(&session.token, "incorrect", "replacement password"),
        Err(super::AuthError::CurrentPasswordMismatch)
    ));
    assert!(store.user_from_token(&session.token).unwrap().is_some());
    // Leading/trailing spaces are part of the password, never normalized away.
    let replacement = "  replacement password  ";
    store.change_own_password(&session.token, "old-password", replacement).unwrap();
    assert!(store.authenticate("listener", "old-password").unwrap().is_none());
    assert!(store.authenticate("listener", replacement).unwrap().is_some());
    assert!(store.authenticate("listener", replacement.trim()).unwrap().is_none());
    assert!(store.user_from_token(&session.token).unwrap().is_some());
    let read = store.db.begin_read().unwrap();
    let sessions = read.open_table(super::SESSIONS_TABLE).unwrap();
    let preserved = sessions.get(super::token_digest(&session.token).as_str()).unwrap().unwrap();
    let preserved: super::StoredSession = bincode::deserialize(preserved.value()).unwrap();
    assert_eq!(preserved.expires_at, session.expires_at);
    assert!(store.user_from_token(&second_session.token).unwrap().is_none());
    assert_eq!(store.get_user(&user.id).unwrap().unwrap(), user);
}

#[test]
fn self_service_policy_rejects_empty_or_oversized_passwords() {
    let (store, _db) = test_store();
    // Invalid requests fail before any expensive KDF or database lookup.
    for (current, replacement) in [
        ("old".to_owned(), String::new()),
        ("old".to_owned(), "a".repeat(1025)),
        ("old".to_owned(), "界".repeat(342)),
        ("a".repeat(1025), "replacement password".to_owned()),
    ] {
        assert!(matches!(
            store.change_own_password("absent", &current, &replacement),
            Err(super::AuthError::InvalidPassword)
        ));
    }

    // There is no character-count minimum; the byte limit still applies.
    for replacement in ["a".to_owned(), "界".to_owned(), "a".repeat(1024)] {
        assert!(matches!(
            store.change_own_password("absent", "old", &replacement),
            Err(super::AuthError::InvalidToken)
        ));
    }
}

#[test]
fn self_service_change_accepts_single_character_and_unchanged_passwords() {
    for replacement in ["a", "界", "old-password"] {
        let (store, _db) = test_store();
        let user = store.create_user("listener", "old-password", UserRole::User).unwrap();
        let session = store.create_session(&user.id).unwrap();
        let second_session = store.create_session(&user.id).unwrap();
        store.change_own_password(&session.token, "old-password", replacement).unwrap();
        assert!(store.authenticate("listener", replacement).unwrap().is_some());
        assert_eq!(
            store.authenticate("listener", "old-password").unwrap().is_some(),
            replacement == "old-password"
        );
        assert!(store.user_from_token(&session.token).unwrap().is_some());
        assert!(store.user_from_token(&second_session.token).unwrap().is_none());
    }
}

#[test]
fn self_service_commit_rejects_concurrent_logout_reset_account_edit_disable_and_expiry() {
    for mutation in ["logout", "reset", "edit", "disable", "expiry", "delete"] {
        let (store, _db) = test_store();
        let user = store.create_user("listener", "old-password", UserRole::User).unwrap();
        let session = store.create_session(&user.id).unwrap();
        let pending = store
            .prepare_password_change(&session.token, "old-password", "replacement password")
            .unwrap();
        match mutation {
            "logout" => store.revoke_session(&session.token).unwrap(),
            "reset" => store.update_password(&user.id, "administrator replacement").unwrap(),
            "edit" => store.update_user(&user.id, "renamed", None, UserRole::Admin).unwrap(),
            "disable" => set_disabled(&store, &user.id, true),
            "delete" => store.delete_user(&user.id).unwrap(),
            "expiry" => {
                let txn = ::library::begin_write(&store.db).unwrap();

                {
                    let expired = bincode::serialize(&super::StoredSession {
                        user_id: user.id.clone(),
                        expires_at: 0,
                    })
                    .unwrap();
                    txn.open_table(super::SESSIONS_TABLE)
                        .unwrap()
                        .insert(super::token_digest(&session.token).as_str(), expired.as_slice())
                        .unwrap();
                }

                txn.commit().unwrap();
            }
            _ => unreachable!(),
        }

        assert!(
            matches!(store.commit_password_change(pending), Err(super::AuthError::InvalidToken)),
            "{mutation}"
        );
        if let Some(record) = store.opaque_record(&user.id).unwrap() {
            assert!(
                !super::AuthStore::verify_password_record(&store.opaque_setup().unwrap(), &user.id, &record, "replacement password").unwrap(),
                "{mutation}"
            );
        }
    }
}

#[test]
fn concurrent_self_service_changes_only_commit_once() {
    let (store, _db) = test_store();
    let user = store.create_user("listener", "old-password", UserRole::User).unwrap();
    let session = store.create_session(&user.id).unwrap();
    let first = store
        .prepare_password_change(&session.token, "old-password", "first replacement password")
        .unwrap();
    let second = store
        .prepare_password_change(&session.token, "old-password", "second replacement password")
        .unwrap();
    store.commit_password_change(first).unwrap();
    assert!(matches!(store.commit_password_change(second), Err(super::AuthError::InvalidToken)));
    assert!(store.authenticate("listener", "first replacement password").unwrap().is_some());
    assert!(store.authenticate("listener", "second replacement password").unwrap().is_none());
}

#[test]
fn disabled_users_are_rejected_by_authentication_and_session_lookup() {
    let (store, _db) = test_store();
    let user = store.create_user("listener", "secret", UserRole::User).unwrap();
    let session = store.create_session(&user.id).unwrap();

    set_disabled(&store, &user.id, true);

    assert!(store.authenticate("listener", "secret").unwrap().is_none());
    assert!(store.user_from_token(&session.token).unwrap().is_none());
    assert!(!store.has_admin().unwrap());
}

#[test]
fn delete_user_rejects_last_admin_but_allows_deletion_after_replacement() {
    let (store, _db) = test_store();
    let superadmin = store.create_superadmin("root", "secret").unwrap();

    let err = store.delete_user(&superadmin.id).unwrap_err();
    assert!(matches!(err, super::AuthError::LastAdmin));

    let backup = store.create_user("backup", "secret", UserRole::Admin).unwrap();
    store.delete_user(&superadmin.id).unwrap();

    assert!(store.get_user(&superadmin.id).unwrap().is_none());
    assert_eq!(store.get_user(&backup.id).unwrap().unwrap().role, UserRole::Admin);
}

#[test]
fn revoked_sessions_can_no_longer_be_used() {
    let (store, _db) = test_store();
    let user = store.create_superadmin("root", "secret").unwrap();
    let session = store.create_session(&user.id).unwrap();

    assert!(store.user_from_token(&session.token).unwrap().is_some());

    store.revoke_session(&session.token).unwrap();

    assert!(store.user_from_token(&session.token).unwrap().is_none());
}

#[test]
fn session_storage_contains_only_a_token_digest_and_bulk_logout_works() {
    let (store, _db) = test_store();
    let user = store.create_superadmin("root", "secret").unwrap();
    let session = store.create_session(&user.id).unwrap();
    let read = store.db.begin_read().unwrap();
    let table = read.open_table(super::SESSIONS_TABLE).unwrap();
    assert!(table.get(session.token.as_str()).unwrap().is_none());
    let stored = table.get(super::token_digest(&session.token).as_str()).unwrap().unwrap();
    let decoded: super::StoredSession = bincode::deserialize(stored.value()).unwrap();
    assert_eq!(decoded.user_id, user.id);
    assert!(!stored.value().windows(session.token.len()).any(|bytes| bytes == session.token.as_bytes()));
    drop(stored);
    drop(table);
    drop(read);
    store.clear_sessions().unwrap();
    assert!(store.user_from_token(&session.token).unwrap().is_none());
}

#[test]
fn previous_authentication_tables_are_rejected_without_modification() {
    for name in ["users", "sessions", "security_v1", "opaque_credentials_v1"] {
        let path = std::env::temp_dir().join(format!("phonolite-incompatible-auth-{}.redb", uuid::Uuid::new_v4()));
        let _cleanup = TestDb { path: path.clone() };
        let db = Arc::new(Database::create(&path).unwrap());
        let old: redb::TableDefinition<&str, &[u8]> = redb::TableDefinition::new(name);
        let write = ::library::begin_write(&db).unwrap();

        {
            write.open_table(old).unwrap().insert("account", &b"unsupported data"[..]).unwrap();
        }

        write.commit().unwrap();

        let store = AuthStore::new(db, Duration::from_secs(60));
        let error = store.init_tables().unwrap_err();
        assert!(matches!(error, super::AuthError::IncompatibleSchema));
        assert!(error.to_string().contains("restore a compatible security backup"));
        let read = store.db.begin_read().unwrap();
        assert_eq!(
            read.open_table(old).unwrap().get("account").unwrap().unwrap().value(),
            b"unsupported data"
        );
        assert!(read.open_table(super::USERS_TABLE).is_err());
        assert!(read.open_table(super::SECURITY_TABLE).is_err());
    }
}

#[test]
fn new_schema_reopens_without_converting_or_clearing_sessions() {
    let (store, _db) = test_store();
    let user = store.create_superadmin("root", "secret").unwrap();
    let session = store.create_session(&user.id).unwrap();
    let setup = store.opaque_setup().unwrap().serialize();
    store.init_tables().unwrap();
    assert_eq!(store.opaque_setup().unwrap().serialize(), setup);
    assert_eq!(store.user_from_token(&session.token).unwrap().unwrap().id, user.id);
}

#[test]
fn missing_or_unknown_profile_is_rejected_without_regeneration() {
    let (store, _db) = test_store();
    let write = ::library::begin_write(&store.db).unwrap();

    {
        write.open_table(super::SECURITY_TABLE).unwrap().remove("profile").unwrap();
    }

    write.commit().unwrap();

    assert!(matches!(store.init_tables(), Err(super::AuthError::IncompatibleSchema)));
    let write = ::library::begin_write(&store.db).unwrap();

    {
        write
            .open_table(super::SECURITY_TABLE)
            .unwrap()
            .insert("profile", &b"unsupported"[..])
            .unwrap();
    }

    write.commit().unwrap();

    assert!(matches!(store.init_tables(), Err(super::AuthError::IncompatibleSchema)));
}

#[test]
fn missing_setup_is_never_silently_regenerated_for_enrolled_users() {
    let (store, _db) = test_store();
    store.create_superadmin("root", "secret").unwrap();
    let write = ::library::begin_write(&store.db).unwrap();

    {
        write.open_table(super::SECURITY_TABLE).unwrap().remove("opaque_setup").unwrap();
    }

    write.commit().unwrap();

    assert!(store.init_tables().is_err());
}
