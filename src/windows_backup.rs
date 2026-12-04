//! Offline copy-based Windows preview backup/restore. Source and destination
//! remain separate; incomplete destinations keep a marker and cannot start.

use crate::{
    preview::{INCOMPLETE_MIGRATION_NAME, MARKER_CONTENT, MARKER_NAME},
    store::{DB_NAME, SCHEMA_VERSION, SQLITE_STATE_NAMES},
    windows_paths::{VerifiedDirectoryChain, VerifiedPrivateChild},
    windows_preview::WindowsPreviewDirectory,
    windows_sqlite_preflight::{self, FileState},
    windows_store::WindowsStoreLock,
};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{
    Connection, OpenFlags,
    backup::{Backup, StepResult},
};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsStr,
    io::{Read, Seek, SeekFrom, Write},
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const MAX_FILE: u64 = 512 * 1024 * 1024;
const MAX_TOTAL: u64 = 1024 * 1024 * 1024;
const MAX_ENTRIES: usize = 20_000;
const MAX_DEPTH: usize = 32;

#[derive(Default)]
struct CopyBudget {
    entries: usize,
    bytes: u64,
}

fn copy_tree(
    source: &VerifiedPrivateChild,
    destination: &VerifiedPrivateChild,
    depth: usize,
    budget: &mut CopyBudget,
    preview_root: Option<&WindowsPreviewDirectory>,
) -> Result<()> {
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    ensure!(depth <= MAX_DEPTH, "backup tree is too deep");
    let source_parent = VerifiedDirectoryChain::open(source.canonical_path())?;
    let destination_parent = VerifiedDirectoryChain::open(destination.canonical_path())?;
    for entry in std::fs::read_dir(source.canonical_path())? {
        let entry = entry?;
        let name = entry.file_name();
        if depth == 0 && name == OsStr::new("instance.lock") {
            continue;
        }
        if depth == 0
            && let Some(preview) = preview_root
        {
            if name == OsStr::new(MARKER_NAME)
                || SQLITE_STATE_NAMES
                    .iter()
                    .any(|known| name == OsStr::new(known))
            {
                continue;
            }
            if name
                .to_str()
                .is_some_and(|name| name.starts_with(".acp-process-receipts-"))
            {
                crate::windows_receipts::completed_journal_name(preview, &name)?;
                continue;
            }
        }
        budget.entries = budget
            .entries
            .checked_add(1)
            .context("entry count overflow")?;
        ensure!(budget.entries <= MAX_ENTRIES, "backup entry limit exceeded");
        crate::native_process::windows_safe_component(&name)?;
        let metadata = std::fs::symlink_metadata(entry.path())?;
        ensure!(
            metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
            "backup contains a reparse point"
        );
        if metadata.is_dir() {
            let child_source = source_parent.open_private_child(&name)?;
            let child_destination = destination_parent.create_private_child(&name)?;
            copy_tree(&child_source, &child_destination, depth + 1, budget, None)?;
            continue;
        }
        ensure!(metadata.is_file(), "backup contains a special file");
        let input = source.open_private_file(&name, MAX_FILE)?;
        let before = input.handle().metadata()?;
        budget.bytes = budget
            .bytes
            .checked_add(before.len())
            .context("backup size overflow")?;
        ensure!(budget.bytes <= MAX_TOTAL, "backup size limit exceeded");
        let output = destination.create_private_file(&name)?;
        let mut reader = input.handle();
        reader.seek(SeekFrom::Start(0))?;
        let mut writer = output.handle();
        let mut remaining = before.len();
        let mut digest = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        while remaining > 0 {
            let length = usize::try_from(remaining.min(buffer.len() as u64))?;
            let count = reader.read(&mut buffer[..length])?;
            ensure!(count > 0, "media file became shorter");
            writer.write_all(&buffer[..count])?;
            digest.update(&buffer[..count]);
            remaining -= count as u64;
        }
        let mut extra = [0u8; 1];
        ensure!(reader.read(&mut extra)? == 0, "media file grew");
        writer.sync_all()?;
        let after = input.handle().metadata()?;
        ensure!(
            before.len() == after.len() && before.last_write_time() == after.last_write_time(),
            "media file changed during backup"
        );
        input.revalidate(MAX_FILE)?;
        output.revalidate(MAX_FILE)?;
        let expected = digest.finalize();
        let mut verified = output.handle();
        verified.seek(SeekFrom::Start(0))?;
        let mut digest = Sha256::new();
        loop {
            let count = verified.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            digest.update(&buffer[..count]);
        }
        ensure!(
            digest.finalize() == expected,
            "media backup did not match source"
        );
    }
    source.revalidate()?;
    destination.revalidate()?;
    Ok(())
}

/// Copy a stopped marked preview to a new marked directory. The same operation
/// serves as backup or restore; existing destinations are never replaced.
pub fn copy_preview(source: &Path, destination: &Path) -> Result<()> {
    copy_preview_inner(source, destination, false)
}

/// Restore to a new destination and upgrade its supported older schema only.
pub fn restore_preview(source: &Path, destination: &Path) -> Result<()> {
    copy_preview_inner(source, destination, true)
}

/// Inspect a stopped, marked store without changing its database.
pub fn schema_for_upgrade(source: &Path) -> Result<Option<i64>> {
    let lock = WindowsStoreLock::acquire(source)?;
    let state = windows_sqlite_preflight::inspect(lock.preview(), lock.native())?;
    if state.database == FileState::Absent {
        return Ok(None);
    }
    let guard = lock
        .preview()
        .child()
        .open_private_file(OsStr::new(DB_NAME), MAX_FILE)?;
    let db = Connection::open_with_flags(
        lock.preview().path().join(DB_NAME),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    let version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    guard.revalidate(MAX_FILE)?;
    windows_sqlite_preflight::inspect(lock.preview(), lock.native())?;
    Ok((1..SCHEMA_VERSION).contains(&version).then_some(version))
}

/// Preserve a verified copy and upgrade the original within one SQLite
/// transaction. The instance lock remains held for the entire operation.
pub fn upgrade_preview_with_backup(source: &Path, expected_version: i64) -> Result<PathBuf> {
    ensure!(
        (1..SCHEMA_VERSION).contains(&expected_version),
        "unsupported source schema"
    );
    let lock = WindowsStoreLock::acquire(source)?;
    let state = windows_sqlite_preflight::inspect(lock.preview(), lock.native())?;
    ensure!(
        matches!(state.database, FileState::Present { .. }),
        "source database is missing"
    );
    let guard = lock
        .preview()
        .child()
        .open_private_file(OsStr::new(DB_NAME), MAX_FILE)?;
    let db = Connection::open_with_flags(
        lock.preview().path().join(DB_NAME),
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.execute_batch("PRAGMA foreign_keys = ON; PRAGMA synchronous = FULL;")?;
    let version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    ensure!(
        version == expected_version,
        "source schema changed before backup"
    );
    let data_version: i64 = db.pragma_query_value(None, "data_version", |row| row.get(0))?;
    let backup = lock
        .preview()
        .path()
        .parent()
        .context("source parent missing")?
        .join(format!(
            "acp-local-ide-sqlite-backup-{}",
            uuid::Uuid::new_v4()
        ));
    let upgrade = || -> Result<()> {
        copy_preview_locked(&lock, &backup, false)?;
        db.execute_batch("BEGIN IMMEDIATE;")?;
        let current_data_version: i64 =
            db.pragma_query_value(None, "data_version", |row| row.get(0))?;
        let current_schema: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
        ensure!(
            current_data_version == data_version && current_schema == expected_version,
            "source changed during backup; upgrade was not applied"
        );
        guard.revalidate(MAX_FILE)?;
        windows_sqlite_preflight::inspect(lock.preview(), lock.native())?;
        crate::migration::apply_sqlite_upgrade(&db, expected_version)?;
        guard.revalidate(MAX_FILE)?;
        windows_sqlite_preflight::inspect(lock.preview(), lock.native())?;
        Ok(())
    };
    upgrade().with_context(|| format!(
        "SQLite update failed; the source and any backup or incomplete copy at {} were retained",
        backup.display()
    ))?;
    Ok(backup)
}

fn copy_preview_inner(source: &Path, destination: &Path, upgrade: bool) -> Result<()> {
    ensure!(
        source.is_absolute() && destination.is_absolute(),
        "absolute paths are required"
    );
    let source_lock = WindowsStoreLock::acquire(source)?;
    copy_preview_locked(&source_lock, destination, upgrade)
}

fn verify_indexed_media(db: &Connection, target: &VerifiedPrivateChild) -> Result<()> {
    let media = crate::media::MediaStore::open_existing_child(target)?;
    let mut statement = db.prepare(
        "SELECT DISTINCT a.id,a.mime_type,a.size FROM media_assets a JOIN media_event_refs r ON r.asset_id=a.id"
    )?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let expected_mime: String = row.get(1)?;
        let expected_size: i64 = row.get(2)?;
        let (mime, bytes) = media.read(&id)?;
        ensure!(
            mime == expected_mime && i64::try_from(bytes.len())? == expected_size,
            "referenced copied image metadata differs"
        );
    }
    Ok(())
}

fn copy_preview_locked(
    source_lock: &WindowsStoreLock,
    destination: &Path,
    upgrade: bool,
) -> Result<()> {
    ensure!(
        destination.is_absolute(),
        "absolute destination path is required"
    );
    let preview = source_lock.preview();
    let state = windows_sqlite_preflight::inspect(preview, source_lock.native())?;
    ensure!(
        matches!(state.database, FileState::Present { .. }),
        "source database is missing"
    );
    let source_db_guard = preview
        .child()
        .open_private_file(OsStr::new(DB_NAME), MAX_FILE)?;
    let source_db = Connection::open_with_flags(
        preview.path().join(DB_NAME),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    // Pin the read snapshot before sizing it, so backup cannot grow beyond
    // the bound due to a concurrent writer between the size check and copy.
    source_db.execute_batch("BEGIN;")?;
    let version: i64 = source_db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    ensure!(
        (1..=SCHEMA_VERSION).contains(&version),
        "unsupported source schema"
    );
    let pages: i64 = source_db.pragma_query_value(None, "page_count", |row| row.get(0))?;
    let page_size: i64 = source_db.pragma_query_value(None, "page_size", |row| row.get(0))?;
    ensure!(
        pages >= 0 && (512..=65536).contains(&page_size),
        "invalid source database size"
    );
    let snapshot_bytes = u64::try_from(pages)?
        .checked_mul(u64::try_from(page_size)?)
        .context("source database size overflow")?;
    ensure!(
        snapshot_bytes <= MAX_FILE,
        "source database exceeds backup limit"
    );
    let parent_path = destination.parent().context("destination parent missing")?;
    let name = destination
        .file_name()
        .context("destination name missing")?;
    let parent = VerifiedDirectoryChain::open(parent_path)?;
    ensure!(
        !parent.contains_identity(preview.child().handle())?,
        "destination cannot be inside source"
    );
    let target = parent.create_private_child(name)?;
    // Create the incomplete marker first, before any preview marker or data.
    let incomplete = target.create_deletable_private_file(OsStr::new(INCOMPLETE_MIGRATION_NAME))?;
    let mut output = incomplete.handle();
    output.write_all(b"windows-preview-copy-incomplete\n")?;
    output.sync_all()?;
    let marker = target.create_private_file(OsStr::new(MARKER_NAME))?;
    let mut output = marker.handle();
    output.write_all(MARKER_CONTENT)?;
    output.sync_all()?;
    drop(marker);

    let destination_db_guard = target.create_private_file(OsStr::new(DB_NAME))?;
    let mut destination_db = Connection::open_with_flags(
        target.canonical_path().join(DB_NAME),
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    {
        let backup = Backup::new(&source_db, &mut destination_db)?;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match backup.step(128)? {
                StepResult::Done => break,
                StepResult::More | StepResult::Busy | StepResult::Locked => {
                    ensure!(Instant::now() < deadline, "database backup timed out");
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => bail!("unknown database backup state"),
            }
        }
    }
    source_db.execute_batch("COMMIT;")?;
    drop(source_db);
    if upgrade && version < SCHEMA_VERSION {
        destination_db.execute_batch(
            "PRAGMA foreign_keys = ON; PRAGMA synchronous = FULL; BEGIN IMMEDIATE;",
        )?;
        crate::migration::apply_sqlite_upgrade(&destination_db, version)?;
    }
    let integrity: String = destination_db.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
    ensure!(integrity == "ok", "backup database integrity check failed");
    destination_db.close().map_err(|(_, error)| error)?;
    destination_db_guard.handle().sync_all()?;
    destination_db_guard.revalidate(MAX_FILE)?;
    source_db_guard.revalidate(MAX_FILE)?;
    let mut budget = CopyBudget {
        bytes: snapshot_bytes,
        ..Default::default()
    };
    copy_tree(preview.child(), &target, 0, &mut budget, Some(preview))?;
    if !target.canonical_path().join("media").exists() {
        ensure!(version < 5, "source media directory is missing");
        let target_parent = VerifiedDirectoryChain::open(target.canonical_path())?;
        target_parent.create_private_child(OsStr::new("media"))?;
    }
    let db = Connection::open_with_flags(
        target.canonical_path().join(DB_NAME),
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.execute_batch("PRAGMA foreign_keys = ON; PRAGMA synchronous = FULL;")?;
    let output_version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    ensure!(
        output_version == if upgrade { SCHEMA_VERSION } else { version },
        "copied schema changed"
    );
    if output_version >= 5 {
        verify_indexed_media(&db, &target)?;
    }
    crate::migration::verify_legacy_backup_media(&db, target.canonical_path())?;
    if output_version >= 8 {
        crate::store::verify_all_replay_snapshots(&db)?;
    }
    ensure!(
        !db.prepare("PRAGMA foreign_key_check")?.exists([])?,
        "copied foreign key check failed"
    );
    let integrity: String = db.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    ensure!(integrity == "ok", "copied database integrity check failed");
    db.close().map_err(|(_, error)| error)?;
    destination_db_guard.handle().sync_all()?;
    destination_db_guard.revalidate(MAX_FILE)?;
    let final_bytes = destination_db_guard.handle().metadata()?.len();
    budget.bytes = budget
        .bytes
        .checked_add(final_bytes.saturating_sub(snapshot_bytes))
        .context("copied database size overflow")?;
    ensure!(budget.bytes <= MAX_TOTAL, "copied data size limit exceeded");
    windows_sqlite_preflight::inspect(preview, source_lock.native())?;
    incomplete.revalidate(256)?;
    incomplete.delete_after_close()?;
    drop(incomplete);
    WindowsPreviewDirectory::open_path(destination)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_upgrade_keeps_a_versioned_backup_and_reopens_the_store() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let data = temp.path().join("source");
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace)?;
        crate::preview::prepare_data_directory(&data)?;
        let store = crate::store::Store::open(&data)?;
        store.add_workspace(&workspace)?;
        drop(store);
        let db = Connection::open(data.join(DB_NAME))?;
        db.execute_batch("DROP TABLE replay_snapshot_entries; DROP TABLE replay_snapshots; PRAGMA user_version=7;")?;
        drop(db);

        let lock = WindowsStoreLock::acquire(&data)?;
        assert!(schema_for_upgrade(&data).is_err());
        assert!(upgrade_preview_with_backup(&data, 7).is_err());
        drop(lock);
        assert_eq!(schema_for_upgrade(&data)?, Some(7));
        assert!(upgrade_preview_with_backup(&data, 6).is_err());
        assert_eq!(schema_for_upgrade(&data)?, Some(7));
        let backup = upgrade_preview_with_backup(&data, 7)?;
        let saved =
            Connection::open_with_flags(backup.join(DB_NAME), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        assert_eq!(
            saved.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?,
            7
        );
        assert_eq!(
            saved.query_row("SELECT COUNT(*) FROM workspaces", [], |row| row
                .get::<_, i64>(0))?,
            1
        );
        drop(saved);
        assert_eq!(schema_for_upgrade(&data)?, None);
        assert_eq!(
            crate::store::Store::open_existing(&data)?
                .list_workspaces()?
                .len(),
            1
        );
        assert!(!backup.join(INCOMPLETE_MIGRATION_NAME).exists());
        Ok(())
    }

    #[test]
    fn backup_creates_a_separate_reopenable_copy_without_replacing_it() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        let destination = temp.path().join("backup");
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace)?;
        crate::preview::prepare_data_directory(&source)?;
        let store = crate::store::Store::open(&source)?;
        store.add_workspace(&workspace)?;
        drop(store);
        copy_preview(&source, &destination)?;
        let restored = crate::store::Store::open_existing(&destination)?;
        assert_eq!(restored.list_workspaces()?.len(), 1);
        drop(restored);
        assert!(copy_preview(&source, &destination).is_err());
        assert!(!destination.join(INCOMPLETE_MIGRATION_NAME).exists());
        Ok(())
    }

    #[test]
    fn backup_refuses_a_corrupt_referenced_image_without_changing_the_source() -> Result<()> {
        use crate::media::{ImageInput, validate_images};
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        let temp = tempfile::tempdir()?;
        let root = std::fs::canonicalize(temp.path())?;
        let source = root.join("source");
        let destination = root.join("backup");
        let workspace = root.join("workspace");
        std::fs::create_dir(&workspace)?;
        crate::preview::prepare_data_directory(&source)?;
        let store = crate::store::Store::open(&source)?;
        let workspace_id = store.add_workspace(&workspace)?;
        store.upsert_agent("agent", "copilot", "copilot")?;
        let session =
            store.add_session("agent", "session", workspace_id, &serde_json::json!({}))?;
        let input = ImageInput {
            mime_type: "image/png".into(),
            data: STANDARD.encode(b"\x89PNG\r\n\x1a\nvalid"),
        };
        let saved = store.put_images(&validate_images(&[input])?)?;
        store.append_event_with_media(
            Some(session),
            "user",
            &serde_json::json!({"type":"user"}),
            &saved,
        )?;
        drop(store);
        let parent = VerifiedDirectoryChain::open(&source)?;
        let media = parent.open_private_child(OsStr::new("media"))?;
        let damaged = media.open_writable_private_file(OsStr::new(&saved[0].asset_id), MAX_FILE)?;
        damaged.handle().set_len(0)?;
        damaged.handle().write_all(b"corrupt")?;
        damaged.handle().sync_all()?;
        drop(damaged);
        drop(media);
        drop(parent);
        assert!(copy_preview(&source, &destination).is_err());
        assert!(destination.join(INCOMPLETE_MIGRATION_NAME).exists());
        assert_eq!(
            std::fs::read(source.join("media").join(&saved[0].asset_id))?,
            b"corrupt"
        );
        assert_eq!(
            crate::store::Store::open_existing(&source)?
                .list_sessions()?
                .len(),
            1
        );
        Ok(())
    }
}
