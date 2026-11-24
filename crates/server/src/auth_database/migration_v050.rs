//! One-time 0.5.0 migration from a shared catalogue and auth database.

use std::path::Path;
use std::time::Duration;

use redb::{Database, ReadTransaction, ReadableTable, RedbValue, TableDefinition, TableError, WriteTransaction};

use crate::auth::store::{CONSOLE_SESSIONS_TABLE, USER_ACTIVITY_TABLE};
use crate::auth::AuthStore;

use super::{install, DatabaseResult, REQUIRED_TABLES};

pub(super) fn migrate(path: &Path, catalogue: &Database, session_ttl: Duration) -> DatabaseResult<AuthStore> {
    install(path, session_ttl, |store| {
        let source = catalogue.begin_read()?;
        let target = store.db.begin_write()?;
        for table in REQUIRED_TABLES {
            copy_table(&source, &target, table, false)?;
        }
        copy_table(&source, &target, USER_ACTIVITY_TABLE, true)?;
        copy_table(&source, &target, CONSOLE_SESSIONS_TABLE, true)?;
        target.commit()?;

        Ok(())
    })
}

fn copy_table<V: RedbValue + 'static>(
    source: &ReadTransaction<'_>,
    target: &WriteTransaction<'_>,
    definition: TableDefinition<&str, V>,
    optional: bool,
) -> DatabaseResult<()> {
    let mut target = target.open_table(definition)?;
    match source.open_table(definition) {
        Ok(source) => {
            for entry in source.iter()? {
                let (key, value) = entry?;
                target.insert(key.value(), value.value())?;
            }
        }
        Err(TableError::TableDoesNotExist(_)) if optional => {}
        Err(error) => return Err(error.into()),
    }

    Ok(())
}

pub(super) fn retire_if_copied(catalogue: &Database, auth: &Database, write: &WriteTransaction<'_>) -> DatabaseResult<()> {
    // Startup owns both file locks. A restart after publication can finish the
    // cutover, and a separately supplied auth.redb must never erase other users.
    let source = catalogue.begin_read()?;
    let target = auth.begin_read()?;
    for table in REQUIRED_TABLES.into_iter().chain([USER_ACTIVITY_TABLE]) {
        if !same_rows(&source, &target, table)? {
            warn_legacy_retained();
            return Ok(());
        }
    }
    if !same_rows(&source, &target, CONSOLE_SESSIONS_TABLE)? {
        warn_legacy_retained();
        return Ok(());
    }
    drop(source);

    for table in REQUIRED_TABLES.into_iter().chain([USER_ACTIVITY_TABLE]) {
        write.delete_table(table)?;
    }
    write.delete_table(CONSOLE_SESSIONS_TABLE)?;
    Ok(())
}

fn warn_legacy_retained() {
    tracing::warn!("Using existing auth.redb. Legacy catalogue auth records differ and were retained.");
}

fn same_rows<V: RedbValue + 'static>(
    source: &ReadTransaction<'_>,
    target: &ReadTransaction<'_>,
    definition: TableDefinition<&str, V>,
) -> DatabaseResult<bool>
where
    for<'a> V::SelfType<'a>: PartialEq,
{
    let target = target.open_table(definition)?;
    let source = match source.open_table(definition) {
        Ok(table) => table,
        Err(TableError::TableDoesNotExist(_)) => return Ok(target.is_empty()?),
        Err(error) => return Err(error.into()),
    };
    if source.len()? != target.len()? {
        return Ok(false);
    }

    for entry in source.iter()? {
        let (key, value) = entry?;
        if target.get(key.value())?.is_none_or(|copied| value.value() != copied.value()) {
            return Ok(false);
        }
    }

    Ok(true)
}
