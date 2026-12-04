#![cfg(windows)]

//! Synthetic, test-only Windows SQLite/VFS checks. These do not use the
//! application's real data and must be run on an actual Windows environment.

use acp_local_ide::{
    windows_lock::WindowsInstanceLock,
    windows_paths::VerifiedDirectoryChain,
    windows_preview::WindowsPreviewDirectory,
    windows_sqlite_preflight::{FileState, inspect},
};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OpenFlags};
use std::{ffi::OsStr, path::Path};

const DB: &str = "acp-local-ide.sqlite3";

#[test]
fn synthetic_sqlite_wal_and_delete_mode_with_guarded_main_file() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let parent = VerifiedDirectoryChain::open(temp.path())?;
    let preview = WindowsPreviewDirectory::create(&parent, OsStr::new("preview"))?;
    let lock = WindowsInstanceLock::acquire(&preview)?;
    drop(preview.child().create_private_file(OsStr::new(DB))?);
    let guarded = preview
        .child()
        .open_private_file(OsStr::new(DB), 512 * 1024 * 1024)?;
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let db = Connection::open_with_flags(preview.path().join(DB), flags)?;
    db.execute_batch(
        "CREATE TABLE synthetic(value TEXT NOT NULL); INSERT INTO synthetic VALUES('first');",
    )?;
    let mode: String = db.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
    ensure!(
        mode.eq_ignore_ascii_case("wal"),
        "SQLite did not enable WAL"
    );
    db.execute("INSERT INTO synthetic VALUES('second')", [])?;
    let state = inspect(&preview, &lock)?;
    assert!(matches!(state.database, FileState::Present { .. }));
    assert!(matches!(state.wal, FileState::Present { .. }));
    assert!(matches!(state.shared_memory, FileState::Present { .. }));
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM synthetic", [], |row| row
            .get::<_, i64>(0))?,
        2
    );
    drop(db);
    drop(guarded);
    let db = Connection::open_with_flags(preview.path().join(DB), flags)?;
    let mode: String = db.query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))?;
    ensure!(
        mode.eq_ignore_ascii_case("delete"),
        "SQLite did not enable DELETE journaling"
    );
    db.execute("INSERT INTO synthetic VALUES('third')", [])?;
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM synthetic", [], |row| row
            .get::<_, i64>(0))?,
        3
    );
    drop(db);
    inspect(&preview, &lock)?;
    Ok(())
}

fn create_synthetic_database(path: &Path) -> Result<()> {
    let db = Connection::open(path)?;
    db.execute_batch(
        "CREATE TABLE sentinel(value TEXT NOT NULL); INSERT INTO sentinel VALUES('unchanged');",
    )?;
    Ok(())
}

#[test]
#[ignore = "requires Windows symlink creation permission or Developer Mode"]
fn sqlite_nofollow_rejects_a_final_file_symlink() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let target = temp.path().join("synthetic-target.sqlite3");
    let link = temp.path().join("synthetic-link.sqlite3");
    create_synthetic_database(&target)?;
    let before = std::fs::read(&target)?;
    std::os::windows::fs::symlink_file(&target, &link)?;
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let result = Connection::open_with_flags(&link, flags);
    assert!(
        result.is_err(),
        "SQLite VFS followed a final symlink despite SQLITE_OPEN_NOFOLLOW"
    );
    assert_eq!(std::fs::read(&target)?, before);
    Ok(())
}

#[test]
#[ignore = "requires Windows symlink creation permission or Developer Mode"]
fn sqlite_nofollow_rejects_a_directory_symlink() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let real = temp.path().join("real");
    let alias = temp.path().join("alias");
    std::fs::create_dir(&real)?;
    let target = real.join("synthetic.sqlite3");
    create_synthetic_database(&target)?;
    let before = std::fs::read(&target)?;
    std::os::windows::fs::symlink_dir(&real, &alias)?;
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let result = Connection::open_with_flags(alias.join("synthetic.sqlite3"), flags);
    assert!(
        result.is_err(),
        "SQLite VFS followed a directory symlink despite SQLITE_OPEN_NOFOLLOW"
    );
    assert_eq!(std::fs::read(&target)?, before);
    Ok(())
}
