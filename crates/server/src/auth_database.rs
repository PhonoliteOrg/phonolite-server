use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use redb::{Database, ReadableTable, TableDefinition, TableHandle};

use crate::auth::store::{
    is_unsupported_auth_table, CONSOLE_SESSIONS_TABLE, OPAQUE_TABLE, SECURITY_TABLE, SESSIONS_TABLE, USERS_TABLE, USER_ACTIVITY_TABLE,
};
use crate::auth::{AuthError, AuthStore};

// TODO: Remove the legacy copy and cutover code in the server release after 0.5.0.
// Keep the startup checks for a missing auth.redb or an upgrade that skipped 0.5.0.
mod migration_v050;

#[cfg(test)]
mod tests;

type DatabaseResult<T> = Result<T, Box<dyn std::error::Error>>;

const REQUIRED_TABLES: [TableDefinition<&str, &[u8]>; 4] = [USERS_TABLE, SESSIONS_TABLE, SECURITY_TABLE, OPAQUE_TABLE];
// Table presence records that this installation has used auth.redb. A later
// startup with a missing file must stop before it can generate a new identity.
const DEDICATED_AUTH: TableDefinition<&str, u8> = TableDefinition::new("dedicated_auth_v1");

#[derive(PartialEq, Eq)]
enum CatalogueAuth {
    Fresh,
    Legacy,
    Unsupported,
    Dedicated,
}

pub(crate) fn open(path: &Path, catalogue: &Database, session_ttl: Duration) -> DatabaseResult<AuthStore> {
    let layout = catalogue_auth(catalogue)?;
    let store = if path.try_exists()? {
        open_existing(path, session_ttl)?
    } else {
        match layout {
            CatalogueAuth::Fresh => install(path, session_ttl, |store| Ok(store.init_tables()?))?,
            CatalogueAuth::Legacy => migration_v050::migrate(path, catalogue, session_ttl)?,
            CatalogueAuth::Unsupported => return Err(AuthError::IncompatibleSchema.into()),
            CatalogueAuth::Dedicated => {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("Authentication database {} is missing; restore it from backup", path.display()),
                )
                .into());
            }
        }
    };

    if layout != CatalogueAuth::Dedicated {
        sync_parent(path)?;
        let write = library::begin_write(catalogue)?;
        if layout == CatalogueAuth::Legacy {
            migration_v050::retire_if_copied(catalogue, &store.db, &write)?;
        }

        write.open_table(DEDICATED_AUTH)?;
        write.commit()?;
    }

    Ok(store)
}

fn catalogue_auth(catalogue: &Database) -> DatabaseResult<CatalogueAuth> {
    let read = catalogue.begin_read()?;
    let mut layout = CatalogueAuth::Fresh;
    for table in read.list_tables()? {
        let name = table.name();
        if name == DEDICATED_AUTH.name() {
            return Ok(CatalogueAuth::Dedicated);
        }
        if is_unsupported_auth_table(name) {
            layout = CatalogueAuth::Unsupported;
        } else if layout == CatalogueAuth::Fresh
            && (REQUIRED_TABLES.iter().any(|definition| definition.name() == name)
                || USER_ACTIVITY_TABLE.name() == name
                || CONSOLE_SESSIONS_TABLE.name() == name)
        {
            layout = CatalogueAuth::Legacy;
        }
    }

    Ok(layout)
}

fn open_existing(path: &Path, session_ttl: Duration) -> DatabaseResult<AuthStore> {
    let open = || -> DatabaseResult<AuthStore> {
        if !fs::metadata(path)?.is_file() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "expected a database file").into());
        }
        // redb 1.5 can initialize files with an invalid signature even through
        // Database::open. Reject those files before handing them to redb.
        const REDB_SIGNATURE: &[u8; 9] = b"redb\x1a\n\xa9\r\n";
        let mut signature = [0; REDB_SIGNATURE.len()];
        File::open(path)?.read_exact(&mut signature)?;
        if &signature != REDB_SIGNATURE {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid redb file signature").into());
        }

        crate::tls::harden_file(path)?;
        let store = AuthStore::new(Arc::new(Database::open(path)?), session_ttl);
        validate(&store)?;
        Ok(store)
    };

    open().map_err(|error| io::Error::other(format!("Could not open authentication database {}: {error}", path.display())).into())
}

fn validate(store: &AuthStore) -> DatabaseResult<()> {
    let read = store.db.begin_read()?;
    let users = read.open_table(USERS_TABLE)?;
    let records = read.open_table(OPAQUE_TABLE)?;
    let security = read.open_table(SECURITY_TABLE)?;
    read.open_table(SESSIONS_TABLE)?;
    read.open_table(CONSOLE_SESSIONS_TABLE)?;
    read.open_table(USER_ACTIVITY_TABLE)?;

    if security
        .get("profile")?
        .is_none_or(|profile| profile.value() != crate::security_protocol::PROFILE.as_bytes())
    {
        return Err(AuthError::IncompatibleSchema.into());
    }
    if users.len()? != records.len()? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Incomplete OPAQUE credential records; restore a security backup",
        )
        .into());
    }

    store.opaque_setup()?;
    Ok(())
}

fn install(path: &Path, session_ttl: Duration, populate: impl FnOnce(&AuthStore) -> DatabaseResult<()>) -> DatabaseResult<AuthStore> {
    let staged_path = path.with_extension(format!("{}.pending", uuid::Uuid::new_v4()));
    crate::tls::write_secret(&staged_path, &[])?;
    let staged = StagedDatabase(staged_path);

    // Create the database in the already restricted file. Redb initializes an
    // empty file, and closing it releases the file lock before publication.
    let store = AuthStore::new(Arc::new(Database::create(&staged.0)?), session_ttl);
    populate(&store)?;
    validate(&store)?;
    drop(store);

    OpenOptions::new().write(true).open(&staged.0)?.sync_all()?;
    publish(&staged.0, path)?;
    open_existing(path, session_ttl)
}

struct StagedDatabase(PathBuf);

impl Drop for StagedDatabase {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_file(&self.0) {
            if error.kind() != io::ErrorKind::NotFound {
                tracing::warn!(path = %self.0.display(), %error, "Could not remove staged authentication database");
            }
        }
    }
}

#[cfg(not(windows))]
fn publish(staged: &Path, path: &Path) -> io::Result<()> {
    // A same-directory hard link installs the completed file atomically and
    // fails if another process already published a destination.
    fs::hard_link(staged, path)
}

#[cfg(windows)]
fn publish(staged: &Path, path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_WRITE_THROUGH};

    let staged: Vec<u16> = staged.as_os_str().encode_wide().chain(Some(0)).collect();
    let path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // Omitting MOVEFILE_REPLACE_EXISTING protects a destination that appeared
    // during staging. Both strings are NUL-terminated and live across the call.
    if unsafe { MoveFileExW(staged.as_ptr(), path.as_ptr(), MOVEFILE_WRITE_THROUGH) } == 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(())
}

fn sync_parent(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        let directory = path.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or(Path::new("."));
        File::open(directory)?.sync_all()?;
    }
    // Windows publication uses MOVEFILE_WRITE_THROUGH.
    #[cfg(not(unix))]
    let _ = path;

    Ok(())
}
