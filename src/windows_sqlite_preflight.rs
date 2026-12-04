//! Read-only SQLite state inspection for a marked Windows preview. This is
//! used by storage before and after opening SQLite, but is not a VFS guard.

use crate::{
    store::SQLITE_STATE_NAMES, windows_lock::WindowsInstanceLock,
    windows_preview::WindowsPreviewDirectory,
};
use anyhow::{Result, ensure};
use std::{ffi::OsStr, io};

const MAX_PREVIEW_FILE: u64 = 512 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileState {
    Absent,
    Present { bytes: u64 },
}

/// A bounded point-in-time inspection. It is not a lock on these names and
/// cannot prove what a later SQLite VFS open will access.
#[derive(Debug, PartialEq, Eq)]
pub struct SqliteState {
    pub database: FileState,
    pub wal: FileState,
    pub shared_memory: FileState,
    pub journal: FileState,
}

/// Inspect only the four known database names under a marked private preview
/// whose matching instance lock is held. No files or SQLite connection are
/// created or modified. Unknown names and later changes are not covered.
pub fn inspect(
    preview: &WindowsPreviewDirectory,
    lock: &WindowsInstanceLock,
) -> Result<SqliteState> {
    ensure!(
        lock.matches_directory(preview.child().handle())?,
        "lock belongs to another preview"
    );
    lock.verify()?;
    preview.check_marker()?;
    let mut states = Vec::with_capacity(SQLITE_STATE_NAMES.len());
    for name in SQLITE_STATE_NAMES {
        let path = preview.path().join(name);
        match std::fs::symlink_metadata(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => states.push(FileState::Absent),
            Err(error) => return Err(error.into()),
            Ok(_) => {
                let file = preview
                    .child()
                    .open_private_file(OsStr::new(name), MAX_PREVIEW_FILE)?;
                let bytes = file.handle().metadata()?.len();
                ensure!(
                    bytes <= MAX_PREVIEW_FILE,
                    "SQLite state grew beyond preview limit"
                );
                states.push(FileState::Present { bytes });
            }
        }
    }
    ensure!(
        states[0] != FileState::Absent
            || states[1..].iter().all(|state| *state == FileState::Absent),
        "SQLite sidecar exists without its database"
    );
    preview.check_marker()?;
    lock.verify()?;
    Ok(SqliteState {
        database: states[0],
        wal: states[1],
        shared_memory: states[2],
        journal: states[3],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows_paths::VerifiedDirectoryChain;
    use std::io::Write;

    #[test]
    fn preflight_is_read_only_and_requires_a_matching_lock() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let parent = VerifiedDirectoryChain::open(temp.path())?;
        let one = WindowsPreviewDirectory::create(&parent, OsStr::new("one"))?;
        let two = WindowsPreviewDirectory::create(&parent, OsStr::new("two"))?;
        let lock = WindowsInstanceLock::acquire(&one)?;
        assert!(inspect(&two, &lock).is_err());
        assert_eq!(
            inspect(&one, &lock)?,
            SqliteState {
                database: FileState::Absent,
                wal: FileState::Absent,
                shared_memory: FileState::Absent,
                journal: FileState::Absent
            }
        );
        let journal = one
            .child()
            .create_private_file(OsStr::new(SQLITE_STATE_NAMES[3]))?;
        drop(journal);
        assert!(inspect(&one, &lock).is_err());
        std::fs::remove_file(one.path().join(SQLITE_STATE_NAMES[3]))?;
        let database = one
            .child()
            .create_private_file(OsStr::new(SQLITE_STATE_NAMES[0]))?;
        let mut file = database.handle();
        file.write_all(b"synthetic database")?;
        file.sync_all()?;
        drop(database);
        assert_eq!(
            inspect(&one, &lock)?.database,
            FileState::Present { bytes: 18 }
        );
        assert_eq!(
            std::fs::read(one.path().join(SQLITE_STATE_NAMES[0]))?,
            b"synthetic database"
        );
        let alias = one.path().join("database-hardlink");
        std::fs::hard_link(one.path().join(SQLITE_STATE_NAMES[0]), &alias)?;
        assert!(inspect(&one, &lock).is_err());
        std::fs::remove_file(alias)?;
        assert!(inspect(&one, &lock).is_ok());
        Ok(())
    }
}
