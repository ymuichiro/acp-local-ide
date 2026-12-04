//! Windows development-preview storage. This does not enable ACP process
//! startup: the Windows Job Object lifecycle is still a separate requirement.

use crate::{
    store::{DB_NAME, SCHEMA_VERSION, initialize_database},
    windows_lock::WindowsInstanceLock,
    windows_paths::VerifiedPrivateFile,
    windows_preview::WindowsPreviewDirectory,
    windows_sqlite_preflight::{self, FileState},
};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OpenFlags};
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

const MAX_DATABASE_BYTES: u64 = 512 * 1024 * 1024;

/// The preview, ancestor handles, and exclusive lock must outlive SQLite.
pub(crate) struct WindowsStoreLock {
    native: WindowsInstanceLock,
    preview: WindowsPreviewDirectory,
    pub(crate) agent_cleanup_unconfirmed: Arc<AtomicBool>,
    pub(crate) probe_cleanup_unconfirmed: Arc<AtomicBool>,
    marked: bool,
    journal: Option<crate::windows_receipts::Journal>,
}

impl WindowsStoreLock {
    pub(crate) fn preview(&self) -> &WindowsPreviewDirectory {
        &self.preview
    }

    pub(crate) fn native(&self) -> &WindowsInstanceLock {
        &self.native
    }
    pub(crate) fn acquire(path: &Path) -> Result<Self> {
        let preview = WindowsPreviewDirectory::open_path(path)?;
        let native = WindowsInstanceLock::acquire(&preview)?;
        Ok(Self {
            native,
            preview,
            agent_cleanup_unconfirmed: Arc::new(AtomicBool::new(false)),
            probe_cleanup_unconfirmed: Arc::new(AtomicBool::new(false)),
            marked: false,
            journal: None,
        })
    }

    pub(crate) fn mark_agent_processes_possible(&mut self, supervised: bool) -> Result<()> {
        ensure!(supervised, "Windows agents require process supervision");
        if self.marked {
            return self.native.verify();
        }
        let journal = crate::windows_receipts::Journal::create(&self.preview, self.native.owner())?;
        self.native.mark_managed()?;
        self.journal = Some(journal);
        self.marked = true;
        Ok(())
    }

    pub(crate) fn reserve_receipt(&mut self) -> Result<crate::launch_receipts::Receipt> {
        self.journal
            .as_mut()
            .context("Windows process journal unavailable")?
            .reserve()
    }
}

impl Drop for WindowsStoreLock {
    fn drop(&mut self) {
        if self.marked
            && !self.agent_cleanup_unconfirmed.load(Ordering::Acquire)
            && !self.probe_cleanup_unconfirmed.load(Ordering::Acquire)
            && self
                .journal
                .as_ref()
                .is_some_and(|journal| journal.all_finished().is_ok())
        {
            let _ = self.native.confirm_clean_shutdown();
        }
    }
}

pub(crate) struct OpenedStore {
    pub(crate) db: Connection,
    pub(crate) directory: PathBuf,
    pub(crate) database_guard: VerifiedPrivateFile,
    pub(crate) lock: WindowsStoreLock,
}

pub(crate) fn open(path: &Path, allow_create: bool) -> Result<OpenedStore> {
    let lock = WindowsStoreLock::acquire(path)?;
    let state = windows_sqlite_preflight::inspect(&lock.preview, &lock.native)?;
    let creating = state.database == FileState::Absent;
    if creating {
        ensure!(allow_create, "existing SQLite database is required");
        match std::fs::symlink_metadata(lock.preview.path().join("index.json")) {
            Ok(_) => bail!(
                "this directory contains an unsupported JSON store; choose a SQLite data directory"
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }

    let database_guard = if creating {
        // Exclusive creation prevents replacing an existing database. On any
        // later failure the partial file is deliberately retained; a later
        // open will reject its incomplete schema instead of overwriting it.
        let file = lock
            .preview
            .child()
            .create_private_file(OsStr::new(DB_NAME))?;
        file.handle().sync_all()?;
        file
    } else {
        lock.preview
            .child()
            .open_private_file(OsStr::new(DB_NAME), MAX_DATABASE_BYTES)?
    };
    database_guard.revalidate(MAX_DATABASE_BYTES)?;
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let db = Connection::open_with_flags(lock.preview.path().join(DB_NAME), flags)
        .context("open Windows preview SQLite database")?;
    database_guard.revalidate(MAX_DATABASE_BYTES)?;
    windows_sqlite_preflight::inspect(&lock.preview, &lock.native)?;
    db.execute_batch("PRAGMA foreign_keys = ON; PRAGMA synchronous = FULL;")?;
    if creating {
        initialize_database(&db)?;
        database_guard.handle().sync_all()?;
    }
    let version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    ensure!(
        version == SCHEMA_VERSION,
        "unsupported or incomplete SQLite schema {version}"
    );
    database_guard.revalidate(MAX_DATABASE_BYTES)?;
    windows_sqlite_preflight::inspect(&lock.preview, &lock.native)?;
    let directory = lock.preview.path().to_owned();
    Ok(OpenedStore {
        db,
        directory,
        database_guard,
        lock,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_cli_choice_survives_reopen_and_rejects_missing_executable() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let data = temp.path().join("preview");
        crate::preview::prepare_data_directory(&data)?;
        let executable = std::env::current_exe()?;
        let store = crate::store::Store::open(&data)?;
        store.set_copilot_executable_preference(Some(&executable))?;
        assert!(
            store
                .set_copilot_executable_preference(Some(&temp.path().join("missing.exe")))
                .is_err()
        );
        assert_eq!(
            store.copilot_executable_preference()?,
            Some(executable.clone())
        );
        drop(store);
        let store = crate::store::Store::open_existing(&data)?;
        assert_eq!(store.copilot_executable_preference()?, Some(executable));
        store.set_copilot_executable_preference(None)?;
        assert_eq!(store.copilot_executable_preference()?, None);
        Ok(())
    }

    #[test]
    fn marked_store_is_exclusive_and_reopens_without_replacing_data() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("preview");
        crate::preview::prepare_data_directory(&path)?;
        let first = open(&path, true)?;
        first.db.execute_batch(
            "CREATE TABLE synthetic (value TEXT NOT NULL); INSERT INTO synthetic VALUES ('kept');",
        )?;
        assert!(open(&path, true).is_err());
        drop(first);
        let reopened = open(&path, false)?;
        let value: String = reopened
            .db
            .query_row("SELECT value FROM synthetic", [], |row| row.get(0))?;
        assert_eq!(value, "kept");
        Ok(())
    }

    #[test]
    fn uncertain_agent_cleanup_keeps_the_lock() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("preview");
        crate::preview::prepare_data_directory(&path)?;
        let mut opened = open(&path, true)?;
        opened.lock.mark_agent_processes_possible(true)?;
        opened
            .lock
            .agent_cleanup_unconfirmed
            .store(true, Ordering::Release);
        drop(opened);
        assert!(path.join("instance.lock").exists());
        assert!(open(&path, false).is_err());
        Ok(())
    }
}
