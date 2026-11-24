use std::sync::mpsc;

use sha2::{Digest, Sha256};

use super::*;

const SESSION_TTL: Duration = Duration::from_secs(3600);
const CATALOGUE_DATA: TableDefinition<&str, u8> = TableDefinition::new("catalogue_fixture");

struct StateDirectory(PathBuf);

impl StateDirectory {
    fn new() -> Self {
        let directory = std::env::temp_dir().join(format!("phonolite-auth-migration-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&directory).unwrap();
        Self(directory)
    }

    fn catalogue(&self) -> Arc<Database> {
        Arc::new(Database::create(self.0.join("library.redb")).unwrap())
    }

    fn auth_path(&self) -> PathBuf {
        self.0.join("auth.redb")
    }
}

impl Drop for StateDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn migration_preserves_identity_accounts_and_sessions_and_reopens() {
    let state = StateDirectory::new();
    let catalogue = state.catalogue();
    // Seed the pre-split layout using the existing auth writer on the catalogue.
    let legacy = AuthStore::new(catalogue.clone(), SESSION_TTL);
    legacy.init_tables().unwrap();
    let owner = legacy.create_superadmin("owner", "fixture password").unwrap();
    let identity = legacy.opaque_setup().unwrap().serialize();
    let app = legacy.create_session_with_device(&owner.id, "Windows fixture").unwrap();
    let console = legacy.create_console_session(&owner.id).unwrap();
    let activity = legacy.user_activity().unwrap()[&owner.id].last_login.clone();
    drop(legacy);

    let write = catalogue.begin_write().unwrap();
    write.open_table(CATALOGUE_DATA).unwrap().insert("track", 42).unwrap();
    write.commit().unwrap();
    drop(catalogue);

    let catalogue = state.catalogue();
    let path = state.auth_path();
    drop(open(&path, &catalogue, SESSION_TTL).unwrap());
    let store = open(&path, &catalogue, SESSION_TTL).unwrap();
    assert_eq!(store.opaque_setup().unwrap().serialize(), identity);
    assert_eq!(store.authenticate("owner", "fixture password").unwrap(), Some(owner.clone()));
    assert_eq!(store.user_from_token(&app.token).unwrap(), Some(owner.clone()));
    assert_eq!(store.user_from_token(&console.token).unwrap(), Some(owner.clone()));
    assert_eq!(store.user_activity().unwrap()[&owner.id].last_login, activity);

    let read = catalogue.begin_read().unwrap();
    assert_eq!(read.open_table(CATALOGUE_DATA).unwrap().get("track").unwrap().unwrap().value(), 42);
    for table in REQUIRED_TABLES.into_iter().chain([USER_ACTIVITY_TABLE]) {
        assert!(matches!(read.open_table(table), Err(redb::TableError::TableDoesNotExist(_))));
    }
    assert!(matches!(
        read.open_table(CONSOLE_SESSIONS_TABLE),
        Err(redb::TableError::TableDoesNotExist(_))
    ));

    assert_eq!(store.revoke_account_sessions(&owner.id).unwrap(), 1);
    assert!(store.user_from_token(&app.token).unwrap().is_none());
    assert_eq!(store.user_from_token(&console.token).unwrap(), Some(owner));
}

#[test]
fn restart_after_publication_finishes_cutover_and_requires_the_new_database() {
    let state = StateDirectory::new();
    let catalogue = state.catalogue();
    let legacy = AuthStore::new(catalogue.clone(), SESSION_TTL);
    legacy.init_tables().unwrap();
    let identity = legacy.opaque_setup().unwrap().serialize();
    drop(legacy);

    let path = state.auth_path();
    drop(migration_v050::migrate(&path, &catalogue, SESSION_TTL).unwrap());
    assert!(catalogue_auth(&catalogue).unwrap() == CatalogueAuth::Legacy);

    let reopened = open(&path, &catalogue, SESSION_TTL).unwrap();
    assert_eq!(reopened.opaque_setup().unwrap().serialize(), identity);
    assert!(catalogue_auth(&catalogue).unwrap() == CatalogueAuth::Dedicated);
    drop(reopened);

    fs::remove_file(&path).unwrap();
    let Err(error) = open(&path, &catalogue, SESSION_TTL) else {
        panic!("a migrated installation must require the original auth database");
    };
    assert!(error.to_string().contains("restore it from backup"));
    assert!(!path.exists());
}

#[test]
fn invalid_legacy_or_existing_destination_keeps_the_source() {
    let state = StateDirectory::new();
    let catalogue = state.catalogue();
    let write = catalogue.begin_write().unwrap();
    write.open_table(USERS_TABLE).unwrap();
    write.commit().unwrap();

    let path = state.auth_path();
    assert!(open(&path, &catalogue, SESSION_TTL).is_err());
    assert!(!path.exists());
    assert_eq!(fs::read_dir(&state.0).unwrap().count(), 1);

    fs::write(&path, b"incomplete database").unwrap();
    assert!(open(&path, &catalogue, SESSION_TTL).is_err());
    assert_eq!(fs::read(path).unwrap(), b"incomplete database");
    assert!(catalogue_auth(&catalogue).unwrap() == CatalogueAuth::Legacy);
}

#[test]
fn an_existing_valid_auth_database_takes_precedence_without_erasing_other_legacy_data() {
    let state = StateDirectory::new();
    let catalogue = state.catalogue();
    let legacy = AuthStore::new(catalogue.clone(), SESSION_TTL);
    legacy.init_tables().unwrap();
    let legacy_identity = legacy.opaque_setup().unwrap().serialize();
    drop(legacy);

    let path = state.auth_path();
    let dedicated = install(&path, SESSION_TTL, |store| Ok(store.init_tables()?)).unwrap();
    let identity = dedicated.opaque_setup().unwrap().serialize();
    drop(dedicated);

    let reopened = open(&path, &catalogue, SESSION_TTL).unwrap();
    assert_eq!(reopened.opaque_setup().unwrap().serialize(), identity);
    let legacy = AuthStore::new(catalogue, SESSION_TTL);
    assert_eq!(legacy.opaque_setup().unwrap().serialize(), legacy_identity);
}

#[test]
fn sign_in_can_save_a_session_while_the_catalogue_writer_is_held() {
    let state = StateDirectory::new();
    let catalogue = state.catalogue();
    let store = open(&state.auth_path(), &catalogue, SESSION_TTL).unwrap();
    let owner = store.create_superadmin("owner", "fixture password").unwrap();
    let record_hash = Sha256::digest(store.opaque_record(&owner.id).unwrap().unwrap());
    let writer = library::begin_write(&catalogue).unwrap();
    let (sender, receiver) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let result = store.create_bound_session_with_device(&owner.id, &record_hash, "Windows fixture");
        sender.send(result).unwrap();
    });

    let result = receiver.recv_timeout(Duration::from_secs(5));
    drop(writer);
    worker.join().unwrap();
    assert!(result.expect("sign-in must finish before the catalogue writer is released").is_ok());
}
