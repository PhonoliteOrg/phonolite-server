use std::sync::mpsc;

use sha2::{Digest, Sha256};

use super::*;

const SESSION_TTL: Duration = Duration::from_secs(3600);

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
fn catalogue_accounts_from_before_auth_redb_are_refused_and_left_alone() {
    let state = StateDirectory::new();
    let catalogue = state.catalogue();
    let legacy = AuthStore::new(catalogue.clone(), SESSION_TTL);
    legacy.init_tables().unwrap();
    let identity = legacy.opaque_setup().unwrap().serialize();
    drop(legacy);

    let path = state.auth_path();
    let Err(error) = open(&path, &catalogue, SESSION_TTL) else {
        panic!("startup must not convert or replace accounts kept in the catalogue");
    };
    assert!(error.to_string().contains("unsupported authentication database format"));
    assert!(!path.exists());
    assert_eq!(fs::read_dir(&state.0).unwrap().count(), 1);
    assert_eq!(catalogue_auth(&catalogue).unwrap(), CatalogueAuth::Unsupported);
    assert_eq!(AuthStore::new(catalogue, SESSION_TTL).opaque_setup().unwrap().serialize(), identity);
}

#[test]
fn a_fresh_install_creates_auth_redb_and_then_requires_it() {
    let state = StateDirectory::new();
    let catalogue = state.catalogue();
    let path = state.auth_path();
    let identity = open(&path, &catalogue, SESSION_TTL).unwrap().opaque_setup().unwrap().serialize();
    assert_eq!(catalogue_auth(&catalogue).unwrap(), CatalogueAuth::Dedicated);

    let reopened = open(&path, &catalogue, SESSION_TTL).unwrap();
    assert_eq!(reopened.opaque_setup().unwrap().serialize(), identity);
    drop(reopened);

    fs::remove_file(&path).unwrap();
    let Err(error) = open(&path, &catalogue, SESSION_TTL) else {
        panic!("an installation must require its original auth database");
    };
    assert!(error.to_string().contains("restore it from backup"));
    assert!(!path.exists());

    fs::write(&path, b"incomplete database").unwrap();
    assert!(open(&path, &catalogue, SESSION_TTL).is_err());
    assert_eq!(fs::read(path).unwrap(), b"incomplete database");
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
