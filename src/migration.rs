//! SQLite schema upgrades and verified backup and restore.

use crate::store::{
    DB_NAME, GoalFields, InstanceLock, SCHEMA_VERSION, SQLITE_STATE_NAMES, apply_notification,
    create_replay_snapshot_schema, private_create_new, private_directory,
    verify_all_replay_snapshots,
};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension,
    backup::{Backup, StepResult},
    params,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use uuid::Uuid;

// These are development-preview limits, not release migration quotas.
// The SQLite snapshot reserves space from the associated-file tree budget.
const MAX_RECORD_LINE: u64 = 32 * 1024 * 1024;
const MAX_LEGACY_INDEX_BYTES: u64 = 16 * 1024 * 1024;
const MAX_TREE_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_TREE_FILE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_TREE_ENTRIES: usize = 20_000;
const MAX_TREE_DEPTH: usize = 64;
const MAX_SQLITE_BACKUP_BYTES: u64 = MAX_TREE_FILE_BYTES;

/// SQLite schema supported by the current development preview.
pub const CURRENT_PREVIEW_SCHEMA_VERSION: i64 = SCHEMA_VERSION;

pub fn upgrade_sqlite_v1(directory: &Path) -> Result<PathBuf> {
    upgrade_sqlite(directory, 1)
}

/// Version 2 to 3 uses the same verified-backup procedure.
pub fn upgrade_sqlite_v2(directory: &Path) -> Result<PathBuf> {
    upgrade_sqlite(directory, 2)
}

pub fn upgrade_sqlite_v3(directory: &Path) -> Result<PathBuf> {
    upgrade_sqlite(directory, 3)
}

pub fn upgrade_sqlite_v4(directory: &Path) -> Result<PathBuf> {
    upgrade_sqlite(directory, 4)
}

pub fn upgrade_sqlite_v5(directory: &Path) -> Result<PathBuf> {
    upgrade_sqlite(directory, 5)
}

pub fn upgrade_sqlite_v6(directory: &Path) -> Result<PathBuf> {
    upgrade_sqlite(directory, 6)
}

pub fn upgrade_sqlite_v7(directory: &Path) -> Result<PathBuf> {
    upgrade_sqlite(directory, 7)
}

/// Upgrade a marked, stopped preview after an explicit user choice. Keep a
/// verified backup and recheck the marker and directory before the upgrade.
#[cfg(unix)]
pub fn upgrade_marked_preview(directory: &Path, from: i64) -> Result<PathBuf> {
    ensure!(
        directory.is_absolute(),
        "preview directory must be absolute"
    );
    ensure!(
        (1..SCHEMA_VERSION).contains(&from),
        "unsupported source schema"
    );
    let metadata = fs::symlink_metadata(directory)?;
    ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink(),
        "preview directory must be a real directory"
    );
    let directory = fs::canonicalize(directory)?;
    let _directory_guard = crate::store::open_verified_data_path_ancestors(&directory, true)?;
    let identity = crate::store::directory_identity(&directory)?;
    verify_preview_marker(&directory)?;
    let lock = InstanceLock::acquire(&directory)?;
    let backup_dir = directory
        .parent()
        .context("preview parent missing")?
        .join(format!("acp-local-ide-sqlite-backup-{}", Uuid::new_v4()));
    upgrade_sqlite_locked_to(
        &directory,
        from,
        Some(identity),
        &lock,
        Some(&backup_dir),
        false,
    )
    .with_context(|| {
        format!(
            "preview upgrade was not confirmed; inspect the current store and any backup at {}",
            backup_dir.display()
        )
    })
}

/// Back up a stopped, marked development store without changing its schema.
#[cfg(unix)]
pub fn backup_sqlite_for_preview(directory: &Path) -> Result<PathBuf> {
    backup_sqlite_for_preview_inner(directory, None)
}

/// Back up to an explicitly chosen, new directory outside the source store.
/// The caller owns the destination choice; an existing directory is never
/// replaced. The returned path identifies the SQLite file in that directory.
#[cfg(unix)]
pub fn backup_sqlite_for_preview_to(directory: &Path, destination: &Path) -> Result<PathBuf> {
    let (source, destination) = preview_copy_paths(directory, destination)?;
    backup_sqlite_for_preview_inner(&source, Some(&destination))
}

#[cfg(unix)]
fn backup_sqlite_for_preview_inner(
    directory: &Path,
    destination: Option<&Path>,
) -> Result<PathBuf> {
    ensure!(
        directory.is_absolute(),
        "preview directory must be absolute"
    );
    let metadata = fs::symlink_metadata(directory)?;
    ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink(),
        "preview directory must be a real directory"
    );
    verify_preview_marker(directory)?;
    let directory = fs::canonicalize(directory)?;
    let identity = crate::store::directory_identity(&directory)?;
    upgrade_sqlite_inner(&directory, SCHEMA_VERSION, Some(identity), destination)
}

pub(crate) fn verify_preview_marker(directory: &Path) -> Result<()> {
    let mut marker = Vec::new();
    open_regular(&directory.join(crate::preview::MARKER_NAME))?
        .take(256)
        .read_to_end(&mut marker)?;
    ensure!(
        marker == crate::preview::MARKER_CONTENT,
        "source is not a marked development directory"
    );
    Ok(())
}

fn checked_sqlite_snapshot_size(db: &Connection, maximum_bytes: u64) -> Result<u64> {
    ensure!(
        !db.is_autocommit(),
        "SQLite backup requires a read transaction"
    );
    let page_count: i64 = db.pragma_query_value(None, "page_count", |row| row.get(0))?;
    let page_size: i64 = db.pragma_query_value(None, "page_size", |row| row.get(0))?;
    ensure!(page_count >= 0, "invalid SQLite page count");
    ensure!(
        (512..=65_536).contains(&page_size) && (page_size as u64).is_power_of_two(),
        "invalid SQLite page size"
    );
    let bytes = (page_count as u64)
        .checked_mul(page_size as u64)
        .context("SQLite snapshot size overflow")?;
    ensure!(
        bytes <= maximum_bytes,
        "SQLite snapshot exceeds backup limit"
    );
    Ok(bytes)
}

fn backup_sqlite_snapshot(
    source: &Connection,
    destination: &mut Connection,
    maximum_bytes: u64,
) -> Result<()> {
    checked_sqlite_snapshot_size(source, maximum_bytes)?;
    let backup = Backup::new(source, destination)?;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match backup.step(128)? {
            StepResult::Done => break,
            StepResult::More | StepResult::Busy | StepResult::Locked => {
                ensure!(Instant::now() < deadline, "SQLite backup timed out");
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => bail!("unknown SQLite backup state"),
        }
    }
    Ok(())
}

fn upgrade_sqlite(directory: &Path, from: i64) -> Result<PathBuf> {
    upgrade_sqlite_inner(directory, from, None, None)
}

fn upgrade_sqlite_inner(
    directory: &Path,
    from: i64,
    preview_identity: Option<(u64, u64)>,
    backup_destination: Option<&Path>,
) -> Result<PathBuf> {
    private_directory(directory)?;
    let directory = fs::canonicalize(directory)?;
    #[cfg(unix)]
    crate::store::verify_data_path_mode_ancestors(&directory, true)?;
    let lock = InstanceLock::acquire(&directory)?;
    let backup_only = preview_identity.is_some();
    if backup_destination.is_some() {
        upgrade_sqlite_locked_to(
            &directory,
            from,
            preview_identity,
            &lock,
            backup_destination,
            backup_only,
        )
    } else {
        upgrade_sqlite_locked(&directory, from, preview_identity, &lock)
    }
}

/// Caller retains the exclusive lock for the entire backup or upgrade.
pub(crate) fn upgrade_sqlite_locked(
    directory: &Path,
    from: i64,
    preview_identity: Option<(u64, u64)>,
    lock: &InstanceLock,
) -> Result<PathBuf> {
    upgrade_sqlite_locked_to(
        directory,
        from,
        preview_identity,
        lock,
        None,
        preview_identity.is_some(),
    )
}

fn upgrade_sqlite_locked_to(
    directory: &Path,
    from: i64,
    preview_identity: Option<(u64, u64)>,
    lock: &InstanceLock,
    backup_destination: Option<&Path>,
    backup_only: bool,
) -> Result<PathBuf> {
    ensure!(
        lock.is_for_directory(directory),
        "instance lock does not match the data directory"
    );
    let directory = directory.to_path_buf();
    if let Some(identity) = preview_identity {
        ensure!(
            crate::store::directory_identity(&directory)? == identity,
            "preview directory changed"
        );
        verify_preview_marker(&directory)?;
    }
    ensure!(
        matches!(fs::symlink_metadata(directory.join(crate::preview::INCOMPLETE_MIGRATION_NAME)), Err(ref e) if e.kind() == std::io::ErrorKind::NotFound),
        "source contains an incomplete migration or backup"
    );
    let source = directory.join(DB_NAME);
    ensure!(
        open_regular(&source).is_ok(),
        "SQLite source is unavailable or unsafe"
    );
    #[cfg(unix)]
    {
        crate::store::private_database_identity(&source)?;
        crate::store::verify_existing_sqlite_sidecars(&directory)?;
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let db = Connection::open_with_flags(&source, flags)?;
    db.execute_batch("PRAGMA foreign_keys = ON; PRAGMA synchronous = FULL;")?;
    let original_data_version: i64 =
        db.pragma_query_value(None, "data_version", |row| row.get(0))?;
    // Pin a read snapshot before checking its size. Otherwise a writer could
    // enlarge the source between the check and an incremental backup step.
    db.execute_batch("BEGIN;")?;
    let snapshot_bytes = checked_sqlite_snapshot_size(&db, MAX_SQLITE_BACKUP_BYTES)?;
    let version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    ensure!(
        version == from,
        "SQLite database has a different schema version"
    );
    let integrity: String = db.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    ensure!(integrity == "ok", "source SQLite integrity check failed");
    ensure!(
        !db.prepare("PRAGMA foreign_key_check")?.exists([])?,
        "source SQLite foreign key check failed"
    );
    let backup_dir = if let Some(destination) = backup_destination {
        #[cfg(unix)]
        {
            let (source, destination) = preview_copy_paths(&directory, destination)?;
            ensure!(source == directory, "backup source directory changed");
            crate::store::verify_data_path_mode_ancestors(
                destination
                    .parent()
                    .context("backup destination parent missing")?,
                false,
            )?;
            destination
        }
        #[cfg(not(unix))]
        {
            let _ = destination;
            bail!("an explicit backup destination is unavailable on this platform")
        }
    } else {
        let parent = directory.parent().context("data directory has no parent")?;
        parent.join(format!("acp-local-ide-sqlite-backup-{}", Uuid::new_v4()))
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(&backup_dir)?;
    }
    #[cfg(not(unix))]
    fs::create_dir(&backup_dir)?;
    private_directory(&backup_dir)?;
    #[cfg(unix)]
    crate::store::verify_data_path_mode_ancestors(&backup_dir, true)?;
    #[cfg(unix)]
    let backup_handle = rustix::fs::open(
        &backup_dir,
        rustix::fs::OFlags::RDONLY
            | rustix::fs::OFlags::DIRECTORY
            | rustix::fs::OFlags::NOFOLLOW
            | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )?;
    #[cfg(unix)]
    let backup_identity = {
        let metadata = rustix::fs::fstat(&backup_handle)?;
        let identity = (metadata.st_dev as u64, metadata.st_ino as u64);
        ensure!(
            crate::store::directory_identity(&backup_dir)? == identity,
            "backup directory changed during setup"
        );
        identity
    };
    let incomplete = backup_dir.join(crate::preview::INCOMPLETE_MIGRATION_NAME);
    let mut marker = private_create_new(&incomplete)?;
    marker.write_all(b"Backup is incomplete; do not start this directory.\n")?;
    marker.sync_all()?;
    drop(marker);
    let backup_path = backup_dir.join(DB_NAME);
    let empty = private_create_new(&backup_path)?;
    empty.sync_all()?;
    drop(empty);
    let mut destination = Connection::open_with_flags(&backup_path, flags)?;
    backup_sqlite_snapshot(&db, &mut destination, MAX_SQLITE_BACKUP_BYTES)?;
    db.execute_batch("COMMIT;")?;
    let backup_integrity: String =
        destination.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    ensure!(
        backup_integrity == "ok",
        "SQLite backup integrity check failed"
    );
    ensure!(
        !destination
            .prepare("PRAGMA foreign_key_check")?
            .exists([])?,
        "SQLite backup foreign key check failed"
    );
    let backup_version: i64 =
        destination.pragma_query_value(None, "user_version", |row| row.get(0))?;
    ensure!(backup_version == from, "SQLite backup schema mismatch");
    // SQLite's backup API captures the database, including committed WAL
    // content. Copy the rest of the app-owned data separately so a restored
    // database does not refer to missing media or legacy files.
    let tree_limits = reserve_sqlite_backup_budget(
        snapshot_bytes,
        TreeLimits {
            bytes: MAX_TREE_BYTES,
            file_bytes: MAX_TREE_FILE_BYTES,
            entries: MAX_TREE_ENTRIES,
            depth: MAX_TREE_DEPTH,
        },
    )?;
    backup_tree_with_limits(&directory, &backup_dir, true, true, tree_limits)
        .context("backup associated files; SQLite upgrade was not applied")?;
    #[cfg(unix)]
    verify_indexed_backup_media(&destination, &backup_dir, from)
        .context("backup referenced images; SQLite upgrade was not applied")?;
    verify_legacy_backup_media(&destination, &backup_dir)
        .context("backup legacy images; SQLite upgrade was not applied")?;
    if from >= 8 {
        verify_all_replay_snapshots(&destination)
            .context("backup saved replays; SQLite upgrade was not applied")?;
    }
    destination.close().map_err(|(_, error)| error)?;
    open_regular(&backup_path)?.sync_all()?;

    db.execute_batch("BEGIN IMMEDIATE;")?;
    let current_data_version: i64 =
        db.pragma_query_value(None, "data_version", |row| row.get(0))?;
    ensure!(
        current_data_version == original_data_version,
        "SQLite changed during backup; backup retained and upgrade not applied"
    );
    if let Some(identity) = preview_identity {
        ensure!(
            crate::store::directory_identity(&directory)? == identity,
            "preview directory changed while backing up"
        );
        verify_preview_marker(&directory)?;
    }
    #[cfg(unix)]
    ensure!(
        crate::store::directory_identity(&backup_dir)? == backup_identity,
        "backup directory changed before completion"
    );
    #[cfg(unix)]
    remove_restore_marker(&backup_handle)
        .context("finish backup; SQLite upgrade was not applied")?;
    #[cfg(not(unix))]
    fs::remove_file(&incomplete).context("finish backup; SQLite upgrade was not applied")?;
    if backup_only {
        db.execute_batch("ROLLBACK;")?;
        return Ok(backup_path);
    }
    apply_sqlite_upgrade(&db, from)?;
    Ok(backup_path)
}

/// Apply a verified old schema inside an already-started immediate transaction.
pub(crate) fn apply_sqlite_upgrade(db: &Connection, from: i64) -> Result<()> {
    ensure!(
        (1..SCHEMA_VERSION).contains(&from),
        "unsupported source schema"
    );
    if from == 1 {
        db.execute_batch(
            "CREATE INDEX IF NOT EXISTS legacy_records_by_session ON legacy_records(session_id);
         CREATE TABLE file_drafts (
           session_id INTEGER NOT NULL REFERENCES sessions(id),
           workspace_id INTEGER NOT NULL REFERENCES workspaces(id),
           relative_path TEXT NOT NULL,
           text TEXT NOT NULL,
           base_version TEXT,
           revision INTEGER NOT NULL CHECK(revision > 0),
           updated_at TEXT NOT NULL,
           PRIMARY KEY(session_id, workspace_id, relative_path)
         );",
        )?;
    }
    if from < 3 {
        db.execute_batch(
        "CREATE TABLE goals (
           id TEXT PRIMARY KEY, cwd TEXT NOT NULL, title TEXT NOT NULL, now TEXT NOT NULL,
           blocker TEXT NOT NULL, next TEXT NOT NULL, revision INTEGER NOT NULL CHECK(revision > 0),
           created_at TEXT, updated_at TEXT
         ); CREATE INDEX goals_by_cwd ON goals(cwd, id);
         CREATE TABLE goal_tombstones (id TEXT PRIMARY KEY, cwd TEXT NOT NULL, deleted_at TEXT NOT NULL);",
    )?;
        backfill_saved_goals(db).context("saved goals could not be updated; backup retained")?;
    }
    if from < 4 {
        db.execute_batch("CREATE TABLE notifications (
           id TEXT PRIMARY KEY, session_id INTEGER REFERENCES sessions(id), agent_session_id TEXT,
           kind TEXT NOT NULL, at TEXT, read INTEGER NOT NULL CHECK(read IN (0,1)),
           resolved INTEGER NOT NULL CHECK(resolved IN (0,1)), resolution TEXT,
           permission_id TEXT, boot_id TEXT, turn_id TEXT, legacy_payload TEXT CHECK(legacy_payload IS NULL OR json_valid(legacy_payload))
         ); CREATE INDEX notifications_by_session ON notifications(session_id, id);")?;
        backfill_saved_notifications(db)
            .context("saved notifications could not be updated; backup retained")?;
        backfill_event_notifications(db)
            .context("notifications could not be reconstructed; backup retained")?;
    }
    if from < 5 {
        db.execute_batch(
            "CREATE TABLE media_assets (
           id TEXT PRIMARY KEY, mime_type TEXT NOT NULL, size INTEGER NOT NULL CHECK(size > 0)
         );
         CREATE TABLE media_event_refs (
           event_cursor INTEGER NOT NULL REFERENCES events(cursor) ON DELETE CASCADE,
           asset_id TEXT NOT NULL REFERENCES media_assets(id),
           PRIMARY KEY(event_cursor, asset_id)
         );
         CREATE INDEX media_refs_by_asset ON media_event_refs(asset_id);",
        )
        .context("add media schema; backup retained")?;
    }
    if from < 6 {
        db.execute_batch(
            "CREATE TABLE media_deletion_queue (
           asset_id TEXT PRIMARY KEY REFERENCES media_assets(id) ON DELETE CASCADE
         );",
        )
        .context("add media deletion queue; backup retained")?;
    }
    if from < 8 {
        create_replay_snapshot_schema(db).context("add replay snapshots; backup retained")?;
    }
    if from < 9 {
        db.execute_batch("DROP TABLE IF EXISTS composer_drafts;")
            .context("remove saved composer inputs; backup retained")?;
    }
    db.execute_batch("PRAGMA user_version = 9;")
        .context("upgrade SQLite schema; backup retained")?;
    finish_sqlite_upgrade(db)
}

#[cfg(unix)]
pub(crate) fn verify_indexed_backup_media(
    db: &Connection,
    directory: &Path,
    version: i64,
) -> Result<()> {
    if version < 5 {
        return Ok(());
    }
    let mut statement = db.prepare(
        "SELECT DISTINCT a.id,a.mime_type,a.size FROM media_assets a
         JOIN media_event_refs r ON r.asset_id=a.id ORDER BY a.id",
    )?;
    let mut rows = statement.query([])?;
    let mut media = None;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let expected_mime: String = row.get(1)?;
        let expected_size: i64 = row.get(2)?;
        if media.is_none() {
            let path = directory.join("media");
            let metadata =
                fs::symlink_metadata(path).context("referenced media directory missing")?;
            ensure!(
                metadata.is_dir() && !metadata.file_type().is_symlink(),
                "referenced media directory is unsafe"
            );
            let root = std::fs::File::from(rustix::fs::open(
                directory,
                rustix::fs::OFlags::RDONLY
                    | rustix::fs::OFlags::DIRECTORY
                    | rustix::fs::OFlags::NOFOLLOW
                    | rustix::fs::OFlags::CLOEXEC,
                rustix::fs::Mode::empty(),
            )?);
            media = Some(crate::media::MediaStore::open(&root)?);
        }
        let (mime, bytes) = media
            .as_ref()
            .context("media directory unavailable")?
            .read(&id)
            .context("referenced backup image is missing or invalid")?;
        ensure!(
            mime == expected_mime && i64::try_from(bytes.len())? == expected_size,
            "referenced backup image metadata mismatch"
        );
    }
    Ok(())
}

fn finish_sqlite_upgrade(db: &Connection) -> Result<()> {
    let integrity: String = db.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    ensure!(
        integrity == "ok",
        "upgraded SQLite integrity check failed; upgrade not committed"
    );
    ensure!(
        !db.prepare("PRAGMA foreign_key_check")?.exists([])?,
        "upgraded SQLite foreign key check failed; upgrade not committed"
    );
    db.execute_batch("COMMIT;")
        .context("commit SQLite upgrade")?;
    Ok(())
}

fn optional_string<'a>(value: &'a Value, key: &str) -> Result<Option<&'a str>> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if text.len() <= 512 => Ok(Some(text)),
        _ => bail!("invalid legacy notification field"),
    }
}

fn backfill_saved_notifications(db: &Connection) -> Result<usize> {
    let mut statement = db.prepare(
        "SELECT payload FROM legacy_entries WHERE section='notifications' ORDER BY position",
    )?;
    let payloads = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    for payload in &payloads {
        let notice: Value = serde_json::from_str(payload)?;
        let id = optional_string(&notice, "id")?
            .filter(|id| !id.is_empty())
            .context("legacy notification has no ID")?;
        let kind = optional_string(&notice, "kind")?
            .filter(|kind| !kind.is_empty())
            .context("legacy notification has no kind")?;
        let read = notice
            .get("read")
            .and_then(Value::as_bool)
            .context("legacy notification read state is invalid")?;
        let session_name = optional_string(&notice, "sessionId")?;
        let session: Option<i64> = if let Some(session_name) = session_name {
            db.query_row("SELECT id FROM sessions WHERE agent_profile_id='legacy-copilot' AND agent_session_id=?1", [session_name], |row| row.get(0)).optional()?
        } else {
            None
        };
        let was_resolved = if kind == "approval" {
            notice
                .get("resolved")
                .and_then(Value::as_bool)
                .context("legacy approval resolution is invalid")?
        } else {
            true
        };
        let resolution = if kind == "approval" && !was_resolved {
            Some("interrupted")
        } else {
            None
        };
        db.execute("INSERT INTO notifications(id,session_id,agent_session_id,kind,at,read,resolved,resolution,permission_id,boot_id,turn_id,legacy_payload) VALUES(?1,?2,?3,?4,?5,?6,1,?7,?8,?9,?10,?11)",
            params![id,session,session_name,kind,optional_string(&notice,"at")?,read,resolution,optional_string(&notice,"permissionId")?,optional_string(&notice,"bootId")?,optional_string(&notice,"turn")?,payload])?;
    }
    Ok(payloads.len())
}

fn backfill_event_notifications(db: &Connection) -> Result<()> {
    let mut statement = db.prepare("SELECT session_id,kind,payload FROM events WHERE session_id IS NOT NULL AND kind IN ('permission_requested','permission_result','elicitation_requested','elicitation_result','turn_end','turn_error','connection_closed') ORDER BY cursor")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let session: i64 = row.get(0)?;
        let kind: String = row.get(1)?;
        let payload: String = row.get(2)?;
        apply_notification(db, session, &kind, &serde_json::from_str(&payload)?)?;
    }
    drop(rows);
    drop(statement);
    db.execute("UPDATE notifications SET resolved=1,resolution='interrupted' WHERE kind='approval' AND resolved=0", [])?;
    Ok(())
}

/// Preserve exact legacy field values; malformed rows stop migration rather
/// than being guessed or silently dropped. Raw source data remains intact.
fn backfill_saved_goals(db: &Connection) -> Result<usize> {
    let mut statement =
        db.prepare("SELECT payload FROM legacy_entries WHERE section='goals' ORDER BY position")?;
    let payloads = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    let mut counts = HashMap::<String, usize>::new();
    for payload in &payloads {
        let goal: Value = serde_json::from_str(payload)?;
        let text = |key: &str| {
            goal.get(key)
                .and_then(Value::as_str)
                .with_context(|| format!("legacy goal missing {key}"))
        };
        let id = text("id")?;
        let cwd = text("cwd")?;
        ensure!(
            !id.is_empty() && id.len() <= 512 && !id.contains('\0') && Path::new(cwd).is_absolute(),
            "invalid legacy goal identity"
        );
        let fields = GoalFields {
            title: text("title")?.into(),
            now: text("now")?.into(),
            blocker: text("blocker")?.into(),
            next: text("next")?.into(),
        };
        fields.validated()?;
        let revision = goal
            .get("revision")
            .and_then(Value::as_i64)
            .filter(|revision| *revision > 0)
            .context("invalid legacy goal revision")?;
        let optional_time = |key: &str| -> Result<Option<&str>> {
            match goal.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(value)) => Ok(Some(value)),
                _ => bail!("invalid legacy goal timestamp"),
            }
        };
        let count = counts.entry(cwd.to_owned()).or_default();
        *count += 1;
        ensure!(*count <= 100, "legacy workspace has too many goals");
        db.execute("INSERT INTO goals(id,cwd,title,now,blocker,next,revision,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![id,cwd,fields.title,fields.now,fields.blocker,fields.next,revision,optional_time("createdAt")?,optional_time("updatedAt")?])?;
    }
    Ok(payloads.len())
}

fn open_regular(path: &Path) -> Result<File> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_file() && !meta.file_type().is_symlink(),
        "backup source is not a regular file: {}",
        path.display()
    );
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        options
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        verify_open_regular(&file, meta.dev(), meta.ino(), path)?;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file()
                && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
                && crate::windows_paths::file_information(&file)?.nNumberOfLinks == 1,
            "backup file changed or is linked"
        );
    }
    Ok(file)
}

#[cfg(unix)]
fn verify_open_regular(file: &File, device: u64, inode: u64, path: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let opened = file.metadata()?;
    // A private parent keeps read-only mode bits private, but another link,
    // a foreign owner, or write access can expose mutable input.
    // SAFETY: geteuid has no preconditions.
    ensure!(
        opened.is_file()
            && opened.dev() == device
            && opened.ino() == inode
            && opened.uid() == unsafe { libc::geteuid() }
            && opened.nlink() == 1
            && opened.mode() & 0o022 == 0,
        "backup source file is linked, changed, foreign-owned, or writable by others: {}",
        path.display()
    );
    #[cfg(target_os = "macos")]
    crate::macos_acl::verify(file, true)
        .with_context(|| format!("backup source file has an unsafe ACL: {}", path.display()))?;
    Ok(())
}

#[derive(Clone, Copy)]
struct TreeLimits {
    bytes: u64,
    file_bytes: u64,
    entries: usize,
    depth: usize,
}

fn reserve_sqlite_backup_budget(snapshot_bytes: u64, limits: TreeLimits) -> Result<TreeLimits> {
    ensure!(
        snapshot_bytes <= limits.file_bytes,
        "SQLite snapshot exceeds the preview file limit"
    );
    Ok(TreeLimits {
        bytes: limits
            .bytes
            .checked_sub(snapshot_bytes)
            .context("SQLite snapshot exceeds the preview total limit")?,
        // The completed backup includes one SQLite file in addition to the
        // associated entries. Reserve it so the same limits allow restore.
        entries: limits
            .entries
            .checked_sub(1)
            .context("SQLite snapshot exceeds the preview entry limit")?,
        ..limits
    })
}

struct TreeBudget {
    remaining_bytes: u64,
    remaining_entries: usize,
    limits: TreeLimits,
}

fn bounded_file_digest(path: &Path, limit: u64) -> Result<[u8; 32]> {
    bounded_open_file_digest(open_regular(path)?, limit)
}

fn bounded_open_file_digest(mut file: File, limit: u64) -> Result<[u8; 32]> {
    let mut digest = Sha256::new();
    let mut total = 0_u64;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        total = total
            .checked_add(n as u64)
            .context("copied file size overflow")?;
        ensure!(total <= limit, "copied file exceeds the preview limit");
        digest.update(&buffer[..n]);
    }
    Ok(digest.finalize().into())
}

#[cfg(any(unix, test))]
fn backup_tree(source: &Path, destination: &Path, root: bool, skip_sqlite: bool) -> Result<()> {
    backup_tree_with_limits(
        source,
        destination,
        root,
        skip_sqlite,
        TreeLimits {
            bytes: MAX_TREE_BYTES,
            file_bytes: MAX_TREE_FILE_BYTES,
            entries: MAX_TREE_ENTRIES,
            depth: MAX_TREE_DEPTH,
        },
    )
}

fn backup_tree_with_limits(
    source: &Path,
    destination: &Path,
    root: bool,
    skip_sqlite: bool,
    limits: TreeLimits,
) -> Result<()> {
    let mut budget = TreeBudget {
        remaining_bytes: limits.bytes,
        remaining_entries: limits.entries,
        limits,
    };
    #[cfg(unix)]
    {
        use rustix::fs::{Mode, OFlags, open};
        let directory = open(
            source,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        backup_tree_inner_at(
            &directory,
            source,
            destination,
            root,
            skip_sqlite,
            0,
            &mut budget,
        )
    }
    #[cfg(not(unix))]
    {
        backup_tree_inner(source, destination, root, skip_sqlite, 0, &mut budget)
    }
}

#[cfg(not(unix))]
fn backup_tree_inner(
    source: &Path,
    destination: &Path,
    root: bool,
    skip_sqlite: bool,
    depth: usize,
    budget: &mut TreeBudget,
) -> Result<()> {
    ensure!(
        depth <= budget.limits.depth,
        "legacy tree exceeds the preview depth limit"
    );
    private_directory(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        let is_legacy_index = root && name == "index.json";
        if root
            && (name == "instance.lock"
                || (skip_sqlite && SQLITE_STATE_NAMES.iter().any(|item| name == *item)))
        {
            continue;
        }
        budget.remaining_entries = budget
            .remaining_entries
            .checked_sub(1)
            .context("legacy tree exceeds the preview entry limit")?;
        let from = entry.path();
        let to = destination.join(name);
        let meta = fs::symlink_metadata(&from)?;
        if meta.file_type().is_symlink() {
            bail!("refusing symlink in legacy data: {}", from.display());
        }
        if meta.is_dir() {
            backup_tree_inner(&from, &to, false, skip_sqlite, depth + 1, budget)?;
        } else if meta.is_file() {
            let mut input = open_regular(&from)?;
            let file_limit = if is_legacy_index {
                budget.limits.file_bytes.min(MAX_LEGACY_INDEX_BYTES)
            } else {
                budget.limits.file_bytes
            };
            ensure!(
                input.metadata()?.len() <= file_limit
                    && input.metadata()?.len() <= budget.remaining_bytes,
                "legacy tree exceeds the preview byte limit"
            );
            let mut output = private_create_new(&to)?;
            let mut copied = 0_u64;
            let mut buffer = [0_u8; 64 * 1024];
            loop {
                let available = budget
                    .remaining_bytes
                    .min(file_limit.saturating_sub(copied));
                if available == 0 {
                    let mut probe = [0_u8; 1];
                    ensure!(
                        input.read(&mut probe)? == 0,
                        "legacy tree exceeds the preview byte limit"
                    );
                    break;
                }
                let capacity = buffer.len().min(available as usize);
                let n = input.read(&mut buffer[..capacity])?;
                if n == 0 {
                    break;
                }
                output.write_all(&buffer[..n])?;
                copied += n as u64;
                budget.remaining_bytes -= n as u64;
            }
            output.sync_all()?;
            ensure!(
                bounded_file_digest(&from, file_limit)? == bounded_file_digest(&to, file_limit)?,
                "legacy file changed while being backed up: {}",
                from.display()
            );
        } else {
            bail!("unsupported legacy data entry: {}", from.display());
        }
    }
    Ok(())
}

#[cfg(unix)]
fn open_tree_file(
    parent: impl std::os::fd::AsFd,
    name: &std::ffi::OsStr,
    path: &Path,
) -> Result<File> {
    use rustix::fs::{AtFlags, FileType, Mode, OFlags, openat, statat};
    let stat = statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
    ensure!(
        FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile,
        "backup source is not a regular file: {}",
        path.display()
    );
    let fd = openat(
        &parent,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let file = File::from(fd);
    verify_open_regular(&file, stat.st_dev as u64, stat.st_ino as u64, path)?;
    Ok(file)
}

#[cfg(unix)]
fn backup_tree_inner_at(
    source_handle: impl std::os::fd::AsFd,
    source: &Path,
    destination: &Path,
    root: bool,
    skip_sqlite: bool,
    depth: usize,
    budget: &mut TreeBudget,
) -> Result<()> {
    use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, fstat, openat, statat};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    ensure!(
        depth <= budget.limits.depth,
        "legacy tree exceeds the preview depth limit"
    );
    private_directory(destination)?;
    let mut entries = Dir::read_from(&source_handle)?;
    while let Some(entry) = entries.read() {
        let entry = entry?;
        let bytes = entry.file_name().to_bytes();
        if matches!(bytes, b"." | b"..") {
            continue;
        }
        let name = std::ffi::OsStr::from_bytes(bytes);
        let is_legacy_index = root && name == "index.json";
        if root
            && (name == "instance.lock"
                || (skip_sqlite && SQLITE_STATE_NAMES.iter().any(|item| name == *item)))
        {
            continue;
        }
        budget.remaining_entries = budget
            .remaining_entries
            .checked_sub(1)
            .context("legacy tree exceeds the preview entry limit")?;
        let from = source.join(name);
        let to = destination.join(name);
        let stat = statat(&source_handle, name, AtFlags::SYMLINK_NOFOLLOW)?;
        match FileType::from_raw_mode(stat.st_mode) {
            FileType::Directory => {
                let child = openat(
                    &source_handle,
                    name,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )?;
                let opened = fstat(&child)?;
                // SAFETY: geteuid has no preconditions.
                ensure!(
                    opened.st_dev == stat.st_dev
                        && opened.st_ino == stat.st_ino
                        && opened.st_uid == unsafe { libc::geteuid() }
                        && opened.st_mode & 0o022 == 0,
                    "backup source directory changed or is writable by others: {}",
                    from.display()
                );
                #[cfg(target_os = "macos")]
                crate::macos_acl::verify(&child, true).with_context(|| {
                    format!(
                        "backup source directory has an unsafe ACL: {}",
                        from.display()
                    )
                })?;
                backup_tree_inner_at(&child, &from, &to, false, skip_sqlite, depth + 1, budget)?;
            }
            FileType::RegularFile => {
                let mut input = open_tree_file(&source_handle, name, &from)?;
                let original = input.metadata()?;
                let file_limit = if is_legacy_index {
                    budget.limits.file_bytes.min(MAX_LEGACY_INDEX_BYTES)
                } else {
                    budget.limits.file_bytes
                };
                ensure!(
                    original.len() <= file_limit && original.len() <= budget.remaining_bytes,
                    "legacy tree exceeds the preview byte limit"
                );
                let mut output = private_create_new(&to)?;
                let mut copied = 0_u64;
                let mut buffer = [0_u8; 64 * 1024];
                loop {
                    let available = budget
                        .remaining_bytes
                        .min(file_limit.saturating_sub(copied));
                    if available == 0 {
                        let mut probe = [0_u8; 1];
                        ensure!(
                            input.read(&mut probe)? == 0,
                            "legacy tree exceeds the preview byte limit"
                        );
                        break;
                    }
                    let capacity = buffer.len().min(available as usize);
                    let n = input.read(&mut buffer[..capacity])?;
                    if n == 0 {
                        break;
                    }
                    output.write_all(&buffer[..n])?;
                    copied += n as u64;
                    budget.remaining_bytes -= n as u64;
                }
                output.sync_all()?;
                let reopened = open_tree_file(&source_handle, name, &from)?;
                verify_open_regular(&reopened, original.dev(), original.ino(), &from)?;
                ensure!(
                    bounded_open_file_digest(reopened, file_limit)?
                        == bounded_file_digest(&to, file_limit)?,
                    "legacy file changed while being backed up: {}",
                    from.display()
                );
            }
            FileType::Symlink => bail!("refusing symlink in legacy data: {}", from.display()),
            _ => bail!("unsupported legacy data entry: {}", from.display()),
        }
    }
    Ok(())
}

fn verify_legacy_media_at(root: &Path, id: &str) -> Result<()> {
    let (hash, extension) = id.split_once('.').context("invalid legacy image ID")?;
    ensure!(
        hash.len() == 64
            && hash
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            && matches!(extension, "png" | "jpg" | "gif" | "webp"),
        "invalid legacy image ID"
    );
    let media = root.join("media");
    let metadata = fs::symlink_metadata(&media).context("legacy media directory unavailable")?;
    ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink(),
        "legacy media directory is unsafe"
    );
    let path = media.join(id);
    let file = open_regular(&path).with_context(|| format!("legacy image unavailable: {id}"))?;
    ensure!(
        file.metadata()?.len() <= 12 * 1024 * 1024,
        "legacy image exceeds size limit: {id}"
    );
    let mut digest = Sha256::new();
    let size = std::io::copy(&mut (&file).take(12 * 1024 * 1024 + 1), &mut digest)?;
    ensure!(
        size <= 12 * 1024 * 1024 && format!("{:x}", digest.finalize()) == hash,
        "legacy image mismatch: {id}"
    );
    Ok(())
}

pub(crate) fn visit_legacy_media_ids(
    value: &Value,
    mut visit: impl FnMut(&str, &str) -> bool,
) -> bool {
    let mut pending = vec![value];
    while let Some(value) = pending.pop() {
        match value {
            Value::Array(items) => pending.extend(items),
            Value::Object(object) => {
                if let (Some(id), Some(mime)) = (
                    object.get("assetId").and_then(Value::as_str),
                    object.get("mimeType").and_then(Value::as_str),
                ) && mime.starts_with("image/")
                    && !visit(id, mime)
                {
                    return false;
                }
                pending.extend(object.values());
            }
            _ => {}
        }
    }
    true
}

fn legacy_media_ids(value: &Value, ids: &mut HashSet<String>) {
    if value.get("type").and_then(Value::as_str) != Some("user") {
        return;
    }
    if let Some(images) = value.pointer("/data/images").and_then(Value::as_array) {
        for image in images {
            if let (Some(id), Some(mime)) = (
                image.get("assetId").and_then(Value::as_str),
                image.get("mimeType").and_then(Value::as_str),
            ) && mime.starts_with("image/")
            {
                ids.insert(id.to_owned());
            }
        }
    }
}

pub(crate) fn verify_legacy_backup_media(db: &Connection, directory: &Path) -> Result<()> {
    let mut statement = db.prepare("SELECT length(raw),raw FROM legacy_records")?;
    let mut rows = statement.query([])?;
    let mut ids = HashSet::new();
    while let Some(row) = rows.next()? {
        let size: i64 = row.get(0)?;
        ensure!(
            (0..=MAX_RECORD_LINE as i64).contains(&size),
            "legacy record exceeds verification limit"
        );
        let raw: Vec<u8> = row.get(1)?;
        if let Ok(value) = serde_json::from_slice::<Value>(&raw) {
            legacy_media_ids(&value, &mut ids);
        }
    }
    for id in ids {
        verify_legacy_media_at(directory, &id)?;
    }
    Ok(())
}

#[cfg(unix)]
fn preview_copy_paths(source: &Path, destination: &Path) -> Result<(PathBuf, PathBuf)> {
    use std::os::unix::fs::MetadataExt;
    use std::path::Component;
    ensure!(
        source.is_absolute() && destination.is_absolute(),
        "source and destination must be absolute paths"
    );
    let source_meta = fs::symlink_metadata(source).context("inspect source directory")?;
    // SAFETY: geteuid has no preconditions.
    ensure!(
        source_meta.is_dir()
            && !source_meta.file_type().is_symlink()
            && source_meta.uid() == unsafe { libc::geteuid() },
        "source must be a real directory owned by the current user"
    );
    let source = fs::canonicalize(source)?;
    ensure!(
        matches!(
            destination.components().next_back(),
            Some(Component::Normal(_))
        ),
        "invalid destination name"
    );
    let name = destination
        .file_name()
        .context("destination name missing")?;
    let parent = fs::canonicalize(destination.parent().context("destination parent missing")?)?;
    ensure!(
        parent.is_dir() && !parent.starts_with(&source),
        "destination must be outside the source directory"
    );
    let destination = parent.join(name);
    ensure!(
        matches!(fs::symlink_metadata(&destination), Err(ref e) if e.kind() == std::io::ErrorKind::NotFound),
        "destination must not already exist"
    );
    Ok((source, destination))
}

#[cfg(unix)]
pub fn restore_sqlite_copy_for_preview(source: &Path, destination: &Path) -> Result<i64> {
    let (source, destination) = preview_copy_paths(source, destination)?;
    crate::store::verify_data_path_mode_ancestors(&source, true)?;
    crate::store::verify_data_path_mode_ancestors(
        destination.parent().context("destination parent missing")?,
        false,
    )?;
    let source_identity = crate::store::directory_identity(&source)?;
    let _lock = InstanceLock::acquire(&source).context("backup source is already in use")?;
    ensure!(
        crate::store::directory_identity(&source)? == source_identity,
        "backup directory changed"
    );
    ensure!(
        matches!(fs::symlink_metadata(source.join(crate::preview::INCOMPLETE_MIGRATION_NAME)), Err(ref e) if e.kind() == std::io::ErrorKind::NotFound),
        "backup is incomplete or cannot be inspected"
    );
    verify_preview_marker(&source)?;
    let no_sidecars = || -> Result<()> {
        for name in &SQLITE_STATE_NAMES[1..] {
            ensure!(
                matches!(fs::symlink_metadata(source.join(name)), Err(ref e) if e.kind() == std::io::ErrorKind::NotFound),
                "backup has SQLite sidecars or they cannot be inspected"
            );
        }
        Ok(())
    };
    no_sidecars()?;
    open_regular(&source.join(DB_NAME)).context("backup database is unavailable or unsafe")?;
    crate::store::private_database_identity(&source.join(DB_NAME))?;
    fs::create_dir(&destination).context("create new restore destination")?;
    private_directory(&destination)?;
    crate::store::verify_data_path_mode_ancestors(&destination, true)?;
    let destination_handle = rustix::fs::open(
        &destination,
        rustix::fs::OFlags::RDONLY
            | rustix::fs::OFlags::DIRECTORY
            | rustix::fs::OFlags::NOFOLLOW
            | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .context("open restore destination")?;
    let destination_stat = rustix::fs::fstat(&destination_handle)?;
    let destination_identity = (
        destination_stat.st_dev as u64,
        destination_stat.st_ino as u64,
    );
    ensure!(
        crate::store::directory_identity(&destination)? == destination_identity,
        "restore destination changed during setup"
    );
    let incomplete = destination.join(crate::preview::INCOMPLETE_MIGRATION_NAME);
    let mut incomplete_file = private_create_new(&incomplete)?;
    incomplete_file.write_all(b"Restore is incomplete; do not start this directory.\n")?;
    incomplete_file.sync_all()?;
    drop(incomplete_file);
    backup_tree(&source, &destination, true, false)
        .context("copy backup; partial destination was retained")?;
    ensure!(
        crate::store::directory_identity(&source)? == source_identity,
        "backup directory changed while copying"
    );
    no_sidecars()?;
    ensure!(
        bounded_file_digest(&source.join(DB_NAME), MAX_TREE_FILE_BYTES)?
            == bounded_file_digest(&destination.join(DB_NAME), MAX_TREE_FILE_BYTES)?,
        "backup database changed while copying"
    );
    crate::store::private_database_identity(&destination.join(DB_NAME))?;
    let db = Connection::open_with_flags(
        destination.join(DB_NAME),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    let version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    ensure!(
        (1..=SCHEMA_VERSION).contains(&version),
        "unsupported backup schema version"
    );
    let integrity: String = db.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    ensure!(integrity == "ok", "restored SQLite integrity check failed");
    ensure!(
        !db.prepare("PRAGMA foreign_key_check")?.exists([])?,
        "restored SQLite foreign key check failed"
    );
    verify_indexed_backup_media(&db, &destination, version)
        .context("restored referenced images are unavailable or invalid")?;
    verify_legacy_backup_media(&db, &destination)
        .context("restored legacy images are unavailable or invalid")?;
    if version >= 8 {
        verify_all_replay_snapshots(&db).context("restored replay snapshots are invalid")?;
    }
    db.close().map_err(|(_, error)| error)?;
    ensure!(
        crate::store::directory_identity(&destination)? == destination_identity,
        "restore destination changed; incomplete copy was retained"
    );
    remove_restore_marker(&destination_handle)
        .context("finish restore; destination was retained")?;
    Ok(version)
}

#[cfg(unix)]
fn remove_restore_marker(directory: &std::os::fd::OwnedFd) -> Result<()> {
    rustix::fs::unlinkat(
        directory,
        crate::preview::INCOMPLETE_MIGRATION_NAME,
        rustix::fs::AtFlags::empty(),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use serde_json::json;
    use tempfile::tempdir;

    fn legacy_session_file(session: &str) -> String {
        format!("{:x}.jsonl", Sha256::digest(session.as_bytes()))
    }

    #[test]
    fn sqlite_backup_limit_pins_the_snapshot_and_preserves_the_source() -> Result<()> {
        let temp = tempdir()?;
        let path = temp.path().join("source.sqlite3");
        let source = Connection::open(&path)?;
        source.execute_batch(
            "PRAGMA journal_mode=WAL; CREATE TABLE sample(value BLOB); \
             INSERT INTO sample VALUES('before'); BEGIN;",
        )?;
        let snapshot_bytes = checked_sqlite_snapshot_size(&source, u64::MAX)?;
        assert!(snapshot_bytes > 0);
        assert!(checked_sqlite_snapshot_size(&source, snapshot_bytes - 1).is_err());

        // A non-cooperating WAL writer can grow the live DB while the backup
        // is in progress; it must not enlarge or change this pinned snapshot.
        let writer = Connection::open(&path)?;
        writer.execute(
            "INSERT INTO sample VALUES(zeroblob(?1))",
            [i64::try_from(snapshot_bytes * 2)?],
        )?;
        let mut destination = Connection::open(temp.path().join("copy.sqlite3"))?;
        assert!(backup_sqlite_snapshot(&source, &mut destination, snapshot_bytes - 1).is_err());
        backup_sqlite_snapshot(&source, &mut destination, snapshot_bytes)?;
        let copied: i64 =
            destination.query_row("SELECT COUNT(*) FROM sample", [], |row| row.get(0))?;
        assert_eq!(copied, 1);
        destination.execute_batch("BEGIN;")?;
        assert!(checked_sqlite_snapshot_size(&destination, snapshot_bytes)? <= snapshot_bytes);
        destination.execute_batch("COMMIT;")?;
        source.execute_batch("COMMIT;")?;
        let live: i64 = source.query_row("SELECT COUNT(*) FROM sample", [], |row| row.get(0))?;
        assert_eq!(live, 2);
        assert!(checked_sqlite_snapshot_size(&source, u64::MAX).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn sqlite_backup_reserves_capacity_for_a_restorable_tree() -> Result<()> {
        let temp = tempdir()?;
        let source = temp.path().join("source");
        let backup = temp.path().join("backup");
        let restored = temp.path().join("restored");
        fs::create_dir(&source)?;
        fs::create_dir(&backup)?;
        fs::write(source.join(DB_NAME), b"four")?;
        fs::write(source.join("one"), b"12")?;
        fs::write(source.join("two"), b"34")?;
        fs::write(backup.join(DB_NAME), b"four")?;
        let limits = TreeLimits {
            bytes: 8,
            file_bytes: 4,
            entries: 3,
            depth: 1,
        };
        let remaining = reserve_sqlite_backup_budget(4, limits)?;
        assert_eq!((remaining.bytes, remaining.entries), (4, 2));
        backup_tree_with_limits(&source, &backup, true, true, remaining)?;
        backup_tree_with_limits(&backup, &restored, true, false, limits)?;
        assert_eq!(fs::read(restored.join(DB_NAME))?, b"four");
        assert_eq!(fs::read(restored.join("one"))?, b"12");
        assert_eq!(fs::read(restored.join("two"))?, b"34");
        assert!(reserve_sqlite_backup_budget(5, limits).is_err());
        assert!(
            reserve_sqlite_backup_budget(
                4,
                TreeLimits {
                    entries: 0,
                    ..limits
                }
            )
            .is_err()
        );
        assert_eq!(fs::read(source.join(DB_NAME))?, b"four");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn backup_rejects_oversized_saved_index_without_changing_source() -> Result<()> {
        let temp = tempdir()?;
        let source = temp.path().join("source");
        fs::create_dir(&source)?;
        let index = source.join("index.json");
        OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&index)?
            .set_len(MAX_LEGACY_INDEX_BYTES + 1)?;
        let destination = temp.path().join("copy");
        assert!(backup_tree(&source, &destination, true, false).is_err());
        assert!(!destination.join("index.json").exists());
        assert_eq!(fs::metadata(&index)?.len(), MAX_LEGACY_INDEX_BYTES + 1);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn preview_backup_and_restore_reject_writable_parent_before_copying() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempdir()?;
        let root = fs::canonicalize(temp.path())?;
        let data = root.join("data");
        drop(Store::open(&data)?);
        fs::write(
            data.join(crate::preview::MARKER_NAME),
            crate::preview::MARKER_CONTENT,
        )?;
        let backup = backup_sqlite_for_preview(&data)?;
        let backup_root = backup.parent().context("backup has no parent")?;
        let backup_before = fs::read(&backup)?;

        let shared = root.join("shared");
        fs::create_dir(&shared)?;
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o777))?;
        let destination = shared.join("restored");
        assert!(restore_sqlite_copy_for_preview(backup_root, &destination).is_err());
        assert!(!destination.exists());
        assert_eq!(fs::read(&backup)?, backup_before);

        let moved = shared.join("data");
        fs::rename(&data, &moved)?;
        let before = fs::read(moved.join(DB_NAME))?;
        assert!(backup_sqlite_for_preview(&moved).is_err());
        assert_eq!(fs::read(moved.join(DB_NAME))?, before);
        assert!(!moved.join("instance.lock").exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn preview_restore_rejects_hard_linked_extra_files() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempdir()?;
        let root = fs::canonicalize(temp.path())?;
        let data = root.join("data");
        crate::preview::prepare_data_directory(&data)?;
        drop(Store::open(&data)?);
        let backup = backup_sqlite_for_preview(&data)?;
        let backup_root = backup.parent().context("backup has no parent")?;
        let external = root.join("external-file");
        fs::write(&external, b"unchanged")?;
        fs::set_permissions(&external, fs::Permissions::from_mode(0o600))?;
        fs::hard_link(&external, backup_root.join("extra"))?;
        let destination = root.join("restored");
        assert!(restore_sqlite_copy_for_preview(backup_root, &destination).is_err());
        assert!(
            destination
                .join(crate::preview::INCOMPLETE_MIGRATION_NAME)
                .exists()
        );
        assert_eq!(fs::read(&external)?, b"unchanged");
        assert_eq!(fs::read(backup_root.join("extra"))?, b"unchanged");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn backup_source_file_rejects_other_writers_but_keeps_readable_legacy_files() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempdir()?;
        let file = temp.path().join("legacy-file");
        fs::write(&file, b"unchanged")?;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644))?;
        assert!(open_regular(&file).is_ok());
        fs::set_permissions(&file, fs::Permissions::from_mode(0o664))?;
        assert!(open_regular(&file).is_err());
        assert_eq!(fs::read(&file)?, b"unchanged");
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn backup_source_file_rejects_an_acl_grant() -> Result<()> {
        use std::process::Command;
        let temp = tempdir()?;
        let file = temp.path().join("legacy-file");
        fs::write(&file, b"unchanged")?;
        ensure!(
            Command::new("/bin/chmod")
                .args(["+a", "everyone allow write"])
                .arg(&file)
                .status()?
                .success(),
            "could not create synthetic file ACL"
        );
        assert!(open_regular(&file).is_err());
        assert_eq!(fs::read(&file)?, b"unchanged");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn backup_tree_uses_open_source_when_its_path_is_replaced() -> Result<()> {
        use rustix::fs::{Mode, OFlags, open};
        use std::os::unix::fs::symlink;
        let temp = tempdir()?;
        let root = fs::canonicalize(temp.path())?;
        let source = root.join("source");
        let moved = root.join("moved");
        let outside = root.join("outside");
        let destination = root.join("destination");
        fs::create_dir(&source)?;
        fs::create_dir(&outside)?;
        fs::write(source.join("data"), b"original")?;
        fs::write(outside.join("data"), b"outside")?;
        let handle = open(
            &source,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW,
            Mode::empty(),
        )?;
        fs::rename(&source, &moved)?;
        symlink(&outside, &source)?;
        let limits = TreeLimits {
            bytes: 1024,
            file_bytes: 1024,
            entries: 8,
            depth: 4,
        };
        let mut budget = TreeBudget {
            remaining_bytes: limits.bytes,
            remaining_entries: limits.entries,
            limits,
        };
        backup_tree_inner_at(&handle, &source, &destination, true, false, 0, &mut budget)?;
        assert_eq!(fs::read(destination.join("data"))?, b"original");
        assert_eq!(fs::read(outside.join("data"))?, b"outside");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn backup_tree_rejects_a_writable_nested_directory() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempdir()?;
        let source = temp.path().join("source");
        let nested = source.join("nested");
        fs::create_dir_all(&nested)?;
        fs::write(nested.join("data"), b"unchanged")?;
        fs::set_permissions(&nested, fs::Permissions::from_mode(0o777))?;
        let destination = temp.path().join("copy");
        assert!(backup_tree(&source, &destination, true, false).is_err());
        assert_eq!(fs::read(nested.join("data"))?, b"unchanged");
        assert!(!destination.join("nested/data").exists());
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn preview_backup_rejects_a_database_acl_grant_without_modifying_it() -> Result<()> {
        use std::process::Command;
        let temp = tempdir()?;
        let data = fs::canonicalize(temp.path())?.join("data");
        drop(Store::open(&data)?);
        fs::write(
            data.join(crate::preview::MARKER_NAME),
            crate::preview::MARKER_CONTENT,
        )?;
        let database = data.join(DB_NAME);
        let before = fs::read(&database)?;
        ensure!(
            Command::new("/bin/chmod")
                .args(["+a", "everyone allow read"])
                .arg(&database)
                .status()?
                .success(),
            "could not create synthetic database ACL"
        );
        assert!(backup_sqlite_for_preview(&data).is_err());
        assert_eq!(fs::read(&database)?, before);
        assert!(!data.join("instance.lock").exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn preview_tree_copy_limits_bytes_entries_and_depth_without_changing_source() -> Result<()> {
        let temp = tempdir()?;
        let source = temp.path().join("source");
        fs::create_dir(&source)?;
        fs::write(source.join("data"), b"four")?;
        let limits = TreeLimits {
            bytes: 3,
            file_bytes: 8,
            entries: 10,
            depth: 2,
        };
        let destination = temp.path().join("too-large");
        assert!(backup_tree_with_limits(&source, &destination, true, false, limits).is_err());
        assert_eq!(fs::read(source.join("data"))?, b"four");
        assert!(!destination.join("data").exists());

        let destination = temp.path().join("exact");
        backup_tree_with_limits(
            &source,
            &destination,
            true,
            false,
            TreeLimits { bytes: 4, ..limits },
        )?;
        assert_eq!(fs::read(destination.join("data"))?, b"four");

        fs::write(source.join("second"), b"x")?;
        assert!(
            backup_tree_with_limits(
                &source,
                &temp.path().join("too-many"),
                true,
                false,
                TreeLimits {
                    bytes: 20,
                    entries: 1,
                    ..limits
                }
            )
            .is_err()
        );
        fs::remove_file(source.join("second"))?;
        fs::create_dir(source.join("nested"))?;
        assert!(
            backup_tree_with_limits(
                &source,
                &temp.path().join("too-deep"),
                true,
                false,
                TreeLimits {
                    bytes: 20,
                    depth: 0,
                    ..limits
                }
            )
            .is_err()
        );
        assert_eq!(fs::read(source.join("data"))?, b"four");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn restore_marker_removal_is_bound_to_the_open_destination() -> Result<()> {
        use std::os::unix::fs::symlink;
        let temp = tempdir()?;
        let destination = temp.path().join("destination");
        let moved = temp.path().join("moved");
        let other = temp.path().join("other");
        fs::create_dir(&destination)?;
        fs::create_dir(&other)?;
        for directory in [&destination, &other] {
            fs::write(
                directory.join(crate::preview::INCOMPLETE_MIGRATION_NAME),
                b"incomplete",
            )?;
        }
        let handle = rustix::fs::open(
            &destination,
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::DIRECTORY
                | rustix::fs::OFlags::NOFOLLOW,
            rustix::fs::Mode::empty(),
        )?;
        fs::rename(&destination, &moved)?;
        symlink(&other, &destination)?;
        remove_restore_marker(&handle)?;
        assert!(
            !moved
                .join(crate::preview::INCOMPLETE_MIGRATION_NAME)
                .exists()
        );
        assert!(
            other
                .join(crate::preview::INCOMPLETE_MIGRATION_NAME)
                .exists()
        );
        Ok(())
    }

    #[test]
    fn failed_upgrade_integrity_check_does_not_commit() -> Result<()> {
        let temp = tempdir()?;
        let path = temp.path().join("upgrade.sqlite3");
        {
            let db = Connection::open(&path)?;
            db.execute_batch(
                "CREATE TABLE parent(id INTEGER PRIMARY KEY);
                 CREATE TABLE child(parent_id INTEGER REFERENCES parent(id));
                 PRAGMA user_version=1;
                 PRAGMA foreign_keys=OFF;
                 BEGIN IMMEDIATE;
                 INSERT INTO child VALUES (42);
                 PRAGMA user_version=6;",
            )?;
            assert!(finish_sqlite_upgrade(&db).is_err());
        }
        let db = Connection::open(path)?;
        let version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
        let count: i64 = db.query_row("SELECT COUNT(*) FROM child", [], |row| row.get(0))?;
        assert_eq!(version, 1);
        assert_eq!(count, 0);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn migrated_legacy_image_is_available_only_to_its_recorded_session() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempdir()?;
        let data = temp.path().join("legacy");
        let project = temp.path().join("project");
        drop(Store::open(&data)?);
        fs::create_dir(data.join("records"))?;
        fs::create_dir(&project)?;
        let index = json!({"version":1,"workspaces":[project],"sessions":[
            {"sessionId":"one","cwd":project}, {"sessionId":"two","cwd":project}]});
        fs::write(data.join("index.json"), serde_json::to_vec(&index)?)?;
        let bytes = b"\x89PNG\r\n\x1a\nlegacy-image";
        let id = format!("{:x}.png", Sha256::digest(bytes));
        let asset = data.join("media").join(&id);
        fs::write(&asset, bytes)?;
        fs::set_permissions(&asset, fs::Permissions::from_mode(0o600))?;
        let snapshot_bytes = b"\x89PNG\r\n\x1a\nsnapshot-image";
        let snapshot_id = format!("{:x}.png", Sha256::digest(snapshot_bytes));
        let snapshot_asset = data.join("media").join(&snapshot_id);
        fs::write(&snapshot_asset, snapshot_bytes)?;
        fs::set_permissions(&snapshot_asset, fs::Permissions::from_mode(0o600))?;
        let event = json!({"type":"user","data":{"text":"legacy", "images":[{"type":"image","mimeType":"image/png","assetId":id}]}});
        let snapshot = json!({"type":"history_snapshot","data":{"items":[
            "invalid item", {"kind":"user","images":["invalid image", {"mimeType":"image/png","assetId":snapshot_id}]}
        ]}});
        let raw = format!("{event}\n{snapshot}\n");
        fs::write(data.join("records").join(legacy_session_file("one")), &raw)?;
        let db = Connection::open(data.join(DB_NAME))?;
        crate::migrated_store_fixture::seed(&db, &index, &[("one", &raw)])?;
        drop(db);
        let store = Store::open(&data)?;
        let rows = store.list_sessions()?;
        let one = rows
            .iter()
            .find(|row| row.agent_session_id == "one")
            .unwrap()
            .id;
        let two = rows
            .iter()
            .find(|row| row.agent_session_id == "two")
            .unwrap()
            .id;
        assert_eq!(store.read_session_media(one, &id)?.1, bytes);
        assert!(store.read_session_media(two, &id).is_err());
        // Snapshot-only references can originate in agent replay and do not
        // establish that this session supplied the referenced image bytes.
        assert!(store.read_session_media(one, &snapshot_id).is_err());
        assert!(store.read_session_media(two, &snapshot_id).is_err());
        let exported = store.export_history_jsonl(one)?;
        let lines: Vec<Value> = std::str::from_utf8(&exported)?
            .lines()
            .map(serde_json::from_str)
            .collect::<serde_json::Result<_>>()?;
        let image = lines.iter().find(|line| line["assetId"] == id).unwrap();
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        assert_eq!(image["assetId"], id);
        assert_eq!(STANDARD.decode(image["data"].as_str().unwrap())?, bytes);
        assert!(
            !lines
                .iter()
                .any(|line| line["source"] == "media" && line["assetId"] == snapshot_id)
        );
        assert!(lines.iter().any(|line| {
            line["source"] == "legacy-client"
                && line["raw"]
                    .as_str()
                    .is_some_and(|raw| raw.contains(&snapshot_id))
        }));
        assert!(!std::str::from_utf8(&store.export_history_jsonl(two)?)?.contains(&id));
        assert!(!std::str::from_utf8(&store.export_history_jsonl(two)?)?.contains(&snapshot_id));
        assert_eq!(
            fs::read(data.join("records").join(legacy_session_file("one")))?,
            raw.as_bytes()
        );
        fs::remove_file(&snapshot_asset)?;
        assert!(store.export_history_jsonl(one).is_ok());
        assert!(store.export_all_history_jsonl().is_ok());
        assert!(store.export_history_jsonl(two).is_ok());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn migrated_session_deletion_removes_only_identified_copies_and_retains_shared_media()
    -> Result<()> {
        use crate::media::{ImageInput, validate_images};
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        use std::os::unix::fs::PermissionsExt;
        let temp = tempdir()?;
        let data = temp.path().join("legacy");
        let project = temp.path().join("project");
        drop(Store::open(&data)?);
        fs::create_dir(data.join("records"))?;
        fs::create_dir(&project)?;
        let index = json!({"version":1,"workspaces":[project],"sessions":[
            {"sessionId":"one","cwd":project}, {"sessionId":"two","cwd":project}],
            "notifications":[{"id":"n1","sessionId":"one","kind":"complete","read":false},
                {"id":"n2","sessionId":"two","kind":"complete","read":false}]});
        let index_raw = serde_json::to_vec(&index)?;
        fs::write(data.join("index.json"), &index_raw)?;
        let bytes = b"\x89PNG\r\n\x1a\nshared-legacy";
        let id = format!("{:x}.png", Sha256::digest(bytes));
        fs::write(data.join("media").join(&id), bytes)?;
        fs::set_permissions(
            data.join("media").join(&id),
            fs::Permissions::from_mode(0o600),
        )?;
        let record =
            json!({"type":"user","data":{"images":[{"mimeType":"image/png","assetId":id}]}});
        let first_raw = format!("{}\n{{invalid\n", record);
        let second_raw = format!("{}\n", record);
        let first_file = data.join("records").join(legacy_session_file("one"));
        let second_file = data.join("records").join(legacy_session_file("two"));
        fs::write(&first_file, &first_raw)?;
        fs::write(&second_file, &second_raw)?;
        let db = Connection::open(data.join(DB_NAME))?;
        crate::migrated_store_fixture::seed(
            &db,
            &index,
            &[("one", &first_raw), ("two", &second_raw)],
        )?;
        backfill_saved_notifications(&db)?;
        drop(db);
        let store = Store::open(&data)?;
        let sessions = store.list_sessions()?;
        let one = sessions
            .iter()
            .find(|row| row.agent_session_id == "one")
            .unwrap();
        let two = sessions
            .iter()
            .find(|row| row.agent_session_id == "two")
            .unwrap();
        let image = ImageInput {
            mime_type: "image/png".into(),
            data: STANDARD.encode(bytes),
        };
        let media = store.put_images(&validate_images(&[image])?)?;
        store.append_event_with_media(Some(one.id), "user", &json!({"type":"user"}), &media)?;
        let stale = store.preview_session_deletion(one.id, "legacy-copilot", "one")?;
        assert_eq!(
            (
                stale.legacy_record_count,
                stale.media_count,
                stale.unshared_media_count
            ),
            (2, 1, 0)
        );
        assert!(stale.legacy_media_retained);
        store.append_event(Some(one.id), "user", &json!({"type":"user","data":"later"}))?;
        assert!(store.delete_local_session(&stale).is_err());
        let preview = store.preview_session_deletion(one.id, "legacy-copilot", "one")?;
        store.delete_local_session(&preview)?;
        assert!(store.session(one.id).is_err());
        assert_eq!(store.read_session_media(two.id, &id)?.1, bytes);
        assert_eq!(store.notifications(None, 20)?.notifications.len(), 1);
        assert_eq!(fs::read(&first_file)?, first_raw.as_bytes());
        assert_eq!(fs::read(&second_file)?, second_raw.as_bytes());
        assert_eq!(fs::read(data.join("index.json"))?, index_raw);
        drop(store);
        let db = Connection::open(data.join(DB_NAME))?;
        let stored: Vec<u8> =
            db.query_row("SELECT raw FROM legacy_index WHERE id=1", [], |row| {
                row.get(0)
            })?;
        let stored: Value = serde_json::from_slice(&stored)?;
        assert_eq!(stored["sessions"].as_array().unwrap().len(), 1);
        assert_eq!(stored["sessions"][0]["sessionId"], "two");
        assert_eq!(stored["notifications"].as_array().unwrap().len(), 1);
        assert_eq!(
            db.query_row("SELECT count(*) FROM legacy_records", [], |row| row
                .get::<_, i64>(0))?,
            1
        );
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM legacy_entries WHERE section='sessions'",
                [],
                |row| row.get::<_, i64>(0)
            )?,
            1
        );
        db.execute(
            "INSERT INTO media_deletion_queue(asset_id) VALUES(?1)",
            [&id],
        )?;
        drop(db);
        let reopened = Store::open(&data)?;
        assert_eq!(reopened.process_media_deletions()?, 1);
        assert_eq!(reopened.read_session_media(two.id, &id)?.1, bytes);
        let stale_legacy = reopened.preview_session_deletion(two.id, "legacy-copilot", "two")?;
        let db = Connection::open(data.join(DB_NAME))?;
        db.execute(
            "UPDATE legacy_records SET raw=?1 WHERE session_id=?2",
            params![b"changed\n".as_slice(), two.id],
        )?;
        assert!(reopened.delete_local_session(&stale_legacy).is_err());
        assert_eq!(reopened.session(two.id)?.agent_session_id, "two");
        db.execute(
            "UPDATE legacy_entries SET payload='{}' WHERE section='sessions'",
            [],
        )?;
        assert!(
            reopened
                .preview_session_deletion(two.id, "legacy-copilot", "two")
                .is_err()
        );
        assert_eq!(reopened.read_session_media(two.id, &id)?.1, bytes);
        Ok(())
    }

    #[test]
    fn migrated_inline_image_is_paged_without_bytes_and_preserves_raw_history() -> Result<()> {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        let temp = tempdir()?;
        let data = temp.path().canonicalize()?.join("legacy");
        let project = temp.path().join("project");
        #[cfg(windows)]
        crate::preview::prepare_data_directory(&data)?;
        drop(Store::open(&data)?);
        fs::create_dir(data.join("records"))?;
        fs::create_dir(&project)?;
        let index = json!({"version":1,"workspaces":[project],"sessions":[
            {"sessionId":"one","cwd":project}, {"sessionId":"two","cwd":project}]});
        fs::write(data.join("index.json"), serde_json::to_vec(&index)?)?;
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.resize(1200 * 1024, 0x24);
        let encoded = STANDARD.encode(&bytes);
        let event = json!({"type":"user","data":{"id":"legacy","text":"picture", "images":[{"mimeType":"image/png","data":encoded}]}});
        let raw = format!("{}\n", event);
        assert!(raw.len() > 1024 * 1024);
        let record_path = data.join("records").join(legacy_session_file("one"));
        fs::write(&record_path, raw.as_bytes())?;
        let db = Connection::open(data.join(DB_NAME))?;
        crate::migrated_store_fixture::seed(&db, &index, &[("one", &raw)])?;
        drop(db);
        let store = Store::open(&data)?;
        let rows = store.list_sessions()?;
        let one = rows
            .iter()
            .find(|row| row.agent_session_id == "one")
            .unwrap()
            .id;
        let two = rows
            .iter()
            .find(|row| row.agent_session_id == "two")
            .unwrap()
            .id;
        let page = store.history_page(one, None, 10)?;
        let entry = &page.records[0];
        assert!(entry.omitted_bytes.is_none());
        let payload = entry.payload.as_ref().unwrap();
        assert!(payload.to_string().len() < 2048);
        let image = &payload["data"]["images"][0];
        assert!(image.get("data").is_none());
        let position = image["legacyImage"]["position"].as_i64().unwrap();
        let pointer = image["legacyImage"]["pointer"].as_str().unwrap();
        let content_hash = image["legacyImage"]["contentHash"].as_str().unwrap();
        assert_eq!(pointer, "/data/images/0");
        assert_eq!(
            store
                .read_legacy_image(one, position, pointer, content_hash)?
                .1,
            bytes
        );
        assert!(
            store
                .read_legacy_image(two, position, pointer, content_hash)
                .is_err()
        );
        assert!(
            store
                .read_legacy_image(one, position, pointer, &"0".repeat(64))
                .is_err()
        );
        assert!(
            store
                .read_legacy_image(one, position, "/data/text", content_hash)
                .is_err()
        );
        assert_eq!(fs::read(&record_path)?, raw.as_bytes());
        drop(store);
        let db = Connection::open(data.join(DB_NAME))?;
        let replacement = json!({"type":"user","data":{"images":[{"mimeType":"image/png","data":STANDARD.encode(b"\x89PNG\r\n\x1a\nchanged")}]}});
        db.execute(
            "UPDATE legacy_records SET parsed_json=?1 WHERE rowid=?2",
            params![replacement.to_string(), position],
        )?;
        drop(db);
        let reopened = Store::open(&data)?;
        assert!(
            reopened
                .read_legacy_image(one, position, pointer, content_hash)
                .is_err()
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn current_preview_backup_restores_media_and_committed_wal() -> Result<()> {
        use crate::media::{ImageInput, validate_images};
        use base64::{Engine as _, engine::general_purpose::STANDARD};

        let temp = tempdir()?;
        let root = fs::canonicalize(temp.path())?;
        let data = root.join("data");
        let project = root.join("project");
        fs::create_dir(&project)?;
        let store = Store::open(&data)?;
        fs::write(
            data.join(crate::preview::MARKER_NAME),
            crate::preview::MARKER_CONTENT,
        )?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("a", "test", "test-peer")?;
        let session = store.add_session("a", "one", workspace, &json!({}))?;
        let image_bytes = b"\x89PNG\r\n\x1a\nbackup-fixture";
        let image = ImageInput {
            mime_type: "image/png".into(),
            data: STANDARD.encode(image_bytes),
        };
        let saved = store.put_images(&validate_images(&[image])?)?;
        store.append_event_with_media(Some(session), "user", &json!({"type":"user"}), &saved)?;
        drop(store);
        let writer = Connection::open(data.join(DB_NAME))?;
        writer.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA wal_autocheckpoint=0;
             PRAGMA wal_checkpoint(TRUNCATE);
             INSERT INTO app_metadata(key,value) VALUES('backup_wal','committed');",
        )?;
        assert!(fs::metadata(data.join(format!("{DB_NAME}-wal")))?.len() > 0);

        let backup_parent = root.join("別の保存先");
        fs::create_dir(&backup_parent)?;
        let requested_backup = backup_parent.join("backup copy");
        let backup = backup_sqlite_for_preview_to(&data, &requested_backup)?;
        let backup_root = backup.parent().context("backup has no parent")?;
        assert_eq!(backup_root, requested_backup);
        assert!(backup_sqlite_for_preview_to(&data, &requested_backup).is_err());
        assert!(backup_sqlite_for_preview_to(&data, &data.join("nested-backup")).is_err());
        assert!(!data.join("nested-backup").exists());
        let restored = root.join("restored");
        assert_eq!(
            restore_sqlite_copy_for_preview(backup_root, &restored)?,
            SCHEMA_VERSION
        );
        let restored_store = Store::open(&restored)?;
        assert_eq!(
            restored_store
                .read_session_media(session, &saved[0].asset_id)?
                .1,
            image_bytes
        );
        drop(restored_store);
        for directory in [&data, &restored] {
            let db = Connection::open(directory.join(DB_NAME))?;
            assert_eq!(
                db.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?,
                SCHEMA_VERSION
            );
            assert_eq!(
                db.query_row(
                    "SELECT value FROM app_metadata WHERE key='backup_wal'",
                    [],
                    |row| row.get::<_, String>(0)
                )?,
                "committed"
            );
        }
        assert!(
            !backup_root
                .join(crate::preview::INCOMPLETE_MIGRATION_NAME)
                .exists()
        );
        assert!(
            !restored
                .join(crate::preview::INCOMPLETE_MIGRATION_NAME)
                .exists()
        );
        drop(writer);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn current_preview_backup_rejects_unsafe_sources_and_corrupt_media() -> Result<()> {
        use crate::media::{ImageInput, validate_images};
        use base64::{Engine as _, engine::general_purpose::STANDARD};

        let temp = tempdir()?;
        let root = fs::canonicalize(temp.path())?;
        let data = root.join("data");
        let project = root.join("project");
        fs::create_dir(&project)?;
        let store = Store::open(&data)?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("a", "test", "test-peer")?;
        let session = store.add_session("a", "one", workspace, &json!({}))?;
        let image = ImageInput {
            mime_type: "image/png".into(),
            data: STANDARD.encode(b"\x89PNG\r\n\x1a\nfixture"),
        };
        let saved = store.put_images(&validate_images(&[image])?)?;
        store.append_event_with_media(Some(session), "user", &json!({"type":"user"}), &saved)?;
        drop(store);
        assert!(backup_sqlite_for_preview(&data).is_err());
        fs::write(
            data.join(crate::preview::MARKER_NAME),
            crate::preview::MARKER_CONTENT,
        )?;
        let lock = InstanceLock::acquire(&data)?;
        assert!(backup_sqlite_for_preview(&data).is_err());
        drop(lock);
        let incomplete = data.join(crate::preview::INCOMPLETE_MIGRATION_NAME);
        fs::write(&incomplete, b"incomplete")?;
        assert!(backup_sqlite_for_preview(&data).is_err());
        fs::remove_file(incomplete)?;
        let backup = backup_sqlite_for_preview(&data)?;
        let backup_root = backup.parent().context("backup has no parent")?;
        let occupied = root.join("occupied");
        fs::create_dir(&occupied)?;
        fs::write(occupied.join("untouched"), b"retained")?;
        assert!(restore_sqlite_copy_for_preview(backup_root, &occupied).is_err());
        assert_eq!(fs::read(occupied.join("untouched"))?, b"retained");
        fs::write(data.join("media").join(&saved[0].asset_id), b"corrupt")?;
        assert!(backup_sqlite_for_preview(&data).is_err());
        let failed = fs::read_dir(&root)?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<std::io::Result<Vec<_>>>()?
            .into_iter()
            .filter(|path| {
                path.join(crate::preview::INCOMPLETE_MIGRATION_NAME)
                    .exists()
            })
            .count();
        assert_eq!(failed, 1);
        assert!(restore_sqlite_copy_for_preview(backup_root, &root.join("restored")).is_ok());
        Ok(())
    }

    #[test]
    fn upgrades_v6_with_verified_backup_and_reopens() -> Result<()> {
        let temp = tempdir()?;
        let data = temp.path().join("data");
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let store = Store::open(&data)?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("a", "test", "test-peer")?;
        let session = store.add_session("a", "one", workspace, &json!({"title":"kept"}))?;
        store.append_event(Some(session), "user", &json!({"type":"user","data":"kept"}))?;
        drop(store);
        let old = Connection::open(data.join(DB_NAME))?;
        old.execute_batch("DROP TABLE replay_snapshot_entries; DROP TABLE replay_snapshots; DROP TABLE IF EXISTS composer_drafts; PRAGMA user_version = 6;")?;
        drop(old);
        assert!(Store::open(&data).is_err());
        let backup = upgrade_sqlite_v6(&data)?;
        let old = Connection::open(&backup)?;
        assert_eq!(
            old.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?,
            6
        );
        assert_eq!(
            old.query_row("SELECT COUNT(*) FROM events", [], |r| r.get::<_, i64>(0))?,
            1
        );
        drop(old);
        let upgraded = Store::open(&data)?;
        assert_eq!(upgraded.history_page(session, None, 10)?.records.len(), 1);
        drop(upgraded);
        assert!(upgrade_sqlite_v6(&data).is_err());
        assert!(backup.exists());
        Ok(())
    }

    #[test]
    fn upgrades_v7_only_after_a_verified_backup_and_preserves_existing_rows() -> Result<()> {
        let temp = tempdir()?;
        let data = temp.path().join("data");
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let store = Store::open(&data)?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("a", "test", "test-peer")?;
        let session = store.add_session("a", "one", workspace, &json!({"title":"kept"}))?;
        store.append_event(Some(session), "user", &json!({"type":"user","data":"kept"}))?;
        drop(store);
        let old = Connection::open(data.join(DB_NAME))?;
        old.execute_batch("DROP TABLE replay_snapshot_entries; DROP TABLE replay_snapshots; PRAGMA user_version=7;")?;
        drop(old);
        assert!(Store::open(&data).is_err());
        let backup = upgrade_sqlite_v7(&data)?;
        let backup_db = Connection::open(&backup)?;
        assert_eq!(
            backup_db.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?,
            7
        );
        assert_eq!(
            backup_db.query_row("SELECT COUNT(*) FROM events", [], |row| row
                .get::<_, i64>(0))?,
            1
        );
        drop(backup_db);
        let upgraded = Store::open(&data)?;
        assert_eq!(upgraded.history_page(session, None, 10)?.records.len(), 1);
        assert!(upgraded.replay_snapshots(session, "a", "one")?.is_empty());
        drop(upgraded);
        assert!(upgrade_sqlite_v7(&data).is_err());
        assert!(backup.exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn backup_and_restore_preserve_replays_and_reject_corrupted_snapshot_contents() -> Result<()> {
        use crate::replay_archive::{ReplayArchiveWriter, ReplayCaptureIdentity};
        use crate::store::{HistoryCursor, HistorySource};
        let temp = tempdir()?;
        let root = fs::canonicalize(temp.path())?;
        let data = root.join("data");
        let project = root.join("project");
        fs::create_dir(&project)?;
        let store = Store::open(&data)?;
        fs::write(
            data.join(crate::preview::MARKER_NAME),
            crate::preview::MARKER_CONTENT,
        )?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("p", "copilot", "test")?;
        let session = store.add_session("p", "s", workspace, &json!({}))?;
        let cursor = store.append_event(Some(session), "user", &json!({"type":"user"}))?;
        let mut writer = ReplayArchiveWriter::new(
            &root,
            &json!({"source":"manifest",
            "format":"acp-local-ide-agent-replay","schemaVersion":1,"rowId":session,
            "agentProfileId":"p","sessionId":"s","epoch":"e"}),
        )?;
        writer.push(
            &json!({"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk",
            "content":{"type":"text","text":"synthetic"}}}),
        )?;
        let archive = writer.finish()?;
        let saved = store.save_replay_snapshot(
            &archive,
            &ReplayCaptureIdentity {
                row: session,
                profile: "p",
                session: "s",
                epoch: "e",
            },
            &HistoryCursor {
                source: HistorySource::Event,
                position: cursor,
            },
        )?;
        drop(store);
        let backup = backup_sqlite_for_preview(&data)?;
        let backup_root = backup.parent().context("backup directory unavailable")?;
        let restored = root.join("restored");
        assert_eq!(
            restore_sqlite_copy_for_preview(backup_root, &restored)?,
            crate::store::SCHEMA_VERSION
        );
        let restored_store = Store::open(&restored)?;
        assert_eq!(restored_store.replay_snapshots(session, "p", "s")?.len(), 1);
        let page = restored_store
            .saved_replay_page(session, "p", "s", &saved.snapshot.id, 0)?
            .unwrap();
        assert_eq!(
            page.entries[0].params.as_ref().unwrap()["update"]["content"]["text"],
            "synthetic"
        );
        drop(restored_store);
        let tampered = Connection::open(&backup)?;
        tampered.execute(
            "UPDATE replay_snapshot_entries SET params=?1 WHERE snapshot_id=?2",
            params![
                json!({"sessionId":"s","update":{}}).to_string(),
                saved.snapshot.id
            ],
        )?;
        drop(tampered);
        let rejected = root.join("rejected");
        assert!(restore_sqlite_copy_for_preview(backup_root, &rejected).is_err());
        assert!(
            rejected
                .join(crate::preview::INCOMPLETE_MIGRATION_NAME)
                .exists()
        );
        Ok(())
    }

    #[test]
    fn v6_backup_captures_committed_wal_and_restores_in_a_separate_directory() -> Result<()> {
        let temp = tempdir()?;
        let data = temp.path().join("data");
        let store = Store::open(&data)?;
        drop(store);
        fs::create_dir_all(data.join("media"))?;
        fs::write(data.join("media/synthetic"), b"synthetic media")?;

        let writer = Connection::open(data.join(DB_NAME))?;
        writer.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA wal_autocheckpoint = 0;
             DROP TABLE replay_snapshot_entries; DROP TABLE replay_snapshots; DROP TABLE IF EXISTS composer_drafts;
             PRAGMA user_version = 6;
             PRAGMA wal_checkpoint(TRUNCATE);
             INSERT INTO app_metadata(key, value) VALUES ('synthetic_wal', 'committed');",
        )?;
        assert!(fs::metadata(data.join(format!("{DB_NAME}-wal")))?.len() > 0);

        let backup = upgrade_sqlite_v6(&data)?;
        let backed_up = Connection::open(&backup)?;
        assert_eq!(
            backed_up.query_row(
                "SELECT value FROM app_metadata WHERE key = 'synthetic_wal'",
                [],
                |row| row.get::<_, String>(0),
            )?,
            "committed"
        );
        drop(backed_up);

        let restored = temp.path().join("restored");
        backup_tree(
            backup.parent().context("backup has no parent")?,
            &restored,
            true,
            false,
        )?;
        assert_eq!(
            fs::read(restored.join("media/synthetic"))?,
            b"synthetic media"
        );
        let old = Connection::open(restored.join(DB_NAME))?;
        assert_eq!(
            old.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?,
            6
        );
        drop(old);
        upgrade_sqlite_v6(&restored)?;
        let restored_store = Store::open(&restored)?;
        drop(restored_store);
        let reopened = Connection::open(restored.join(DB_NAME))?;
        assert_eq!(
            reopened.query_row(
                "SELECT value FROM app_metadata WHERE key = 'synthetic_wal'",
                [],
                |row| row.get::<_, String>(0),
            )?,
            "committed"
        );
        assert_eq!(fs::read(data.join("media/synthetic"))?, b"synthetic media");
        drop(writer);
        Ok(())
    }

    #[test]
    fn upgrades_v1_only_after_a_verified_backup() -> Result<()> {
        let temp = tempdir()?;
        let data = temp.path().join("data");
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let store = Store::open(&data)?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("a", "test", "test-peer")?;
        let session = store.add_session("a", "one", workspace, &json!({"title":"kept"}))?;
        store.append_event(Some(session), "user", &json!({"type":"user","data":"kept"}))?;
        drop(store);
        let old = Connection::open(data.join(DB_NAME))?;
        old.execute_batch("DROP TABLE replay_snapshot_entries; DROP TABLE replay_snapshots; DROP TABLE IF EXISTS composer_drafts; DROP TABLE media_deletion_queue; DROP TABLE media_event_refs; DROP TABLE media_assets; DROP TABLE notifications; DROP TABLE goal_tombstones; DROP TABLE goals; DROP TABLE file_drafts; PRAGMA user_version = 1;")?;
        drop(old);
        assert!(Store::open(&data).is_err());
        let backup = upgrade_sqlite_v1(&data)?;
        let old = Connection::open(&backup)?;
        assert_eq!(
            old.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?,
            1
        );
        assert_eq!(
            old.query_row("SELECT COUNT(*) FROM events", [], |row| row
                .get::<_, i64>(0))?,
            1
        );
        drop(old);
        let upgraded = Store::open(&data)?;
        assert_eq!(upgraded.list_sessions()?[0].metadata["title"], "kept");
        assert_eq!(upgraded.history_page(session, None, 10)?.records.len(), 1);
        drop(upgraded);
        assert!(upgrade_sqlite_v1(&data).is_err());
        assert!(backup.exists());
        Ok(())
    }

    #[test]
    fn upgrades_v4_after_backup_without_rewriting_events() -> Result<()> {
        let temp = tempdir()?;
        let data = temp.path().join("data");
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let store = Store::open(&data)?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("a", "test", "test-peer")?;
        let session = store.add_session("a", "one", workspace, &json!({}))?;
        store.append_event(Some(session), "user", &json!({"type":"user","data":"kept"}))?;
        drop(store);
        let db = Connection::open(data.join(DB_NAME))?;
        db.execute_batch(
            "DROP TABLE replay_snapshot_entries; DROP TABLE replay_snapshots; DROP TABLE IF EXISTS composer_drafts; DROP TABLE media_deletion_queue; DROP TABLE media_event_refs; DROP TABLE media_assets; PRAGMA user_version = 4;",
        )?;
        drop(db);
        assert!(Store::open(&data).is_err());
        let backup = upgrade_sqlite_v4(&data)?;
        let old = Connection::open(backup)?;
        assert_eq!(
            old.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?,
            4
        );
        assert_eq!(
            old.query_row("SELECT COUNT(*) FROM events", [], |row| row
                .get::<_, i64>(0))?,
            1
        );
        drop(old);
        let upgraded = Store::open(&data)?;
        assert_eq!(upgraded.history_page(session, None, 10)?.records.len(), 1);
        Ok(())
    }

    #[test]
    fn sqlite_backup_includes_committed_uncheckpointed_wal() -> Result<()> {
        let temp = tempdir()?;
        let data = temp.path().join("data");
        let store = Store::open(&data)?;
        drop(store);
        let keeper = Connection::open(data.join(DB_NAME))?;
        keeper.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA wal_autocheckpoint=0;
             DROP TABLE replay_snapshot_entries; DROP TABLE replay_snapshots; DROP TABLE IF EXISTS composer_drafts;
             DROP TABLE media_deletion_queue;
             PRAGMA user_version=5;
             INSERT INTO events(kind,payload) VALUES('user','{\"text\":\"wal-only\"}');",
        )?;
        let main_copy = temp.path().join("main-only.sqlite3");
        fs::copy(data.join(DB_NAME), &main_copy)?;
        let main = Connection::open(main_copy)?;
        assert_eq!(
            main.query_row("SELECT COUNT(*) FROM events", [], |r| r.get::<_, i64>(0))?,
            0
        );
        drop(main);

        let backup = upgrade_sqlite_v5(&data)?;
        let restored = Connection::open(&backup)?;
        assert_eq!(
            restored.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?,
            5
        );
        assert_eq!(
            restored.query_row("SELECT payload FROM events", [], |r| r.get::<_, String>(0))?,
            r#"{"text":"wal-only"}"#
        );
        drop(restored);
        drop(keeper);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn upgrade_and_restore_verify_known_unindexed_legacy_images() -> Result<()> {
        for problem in ["none", "missing", "corrupt", "invalid-id"] {
            let temp = tempdir()?;
            let data = temp.path().join("data");
            let store = Store::open(&data)?;
            drop(store);
            fs::write(
                data.join(crate::preview::MARKER_NAME),
                crate::preview::MARKER_CONTENT,
            )?;
            let bytes = b"\x89PNG\r\n\x1a\nlegacy-backup-fixture";
            let id = format!("{:x}.png", Sha256::digest(bytes));
            let image = data.join("media").join(&id);
            fs::write(&image, bytes)?;
            let db = Connection::open(data.join(DB_NAME))?;
            let reference = if problem == "invalid-id" {
                "../outside"
            } else {
                &id
            };
            let record = serde_json::to_vec(
                &json!({"type":"user","data":{"images":[{"assetId":reference,"mimeType":"image/png"}]}}),
            )?;
            db.execute(
                "INSERT INTO legacy_records(file_name,line_number,session_id,raw,parsed_json)
                 VALUES('synthetic.jsonl',1,NULL,?1,?2)",
                params![record, String::from_utf8(record.clone())?],
            )?;
            db.execute(
                "INSERT INTO legacy_records(file_name,line_number,session_id,raw,parsed_json)
                 VALUES('synthetic.jsonl',2,NULL,?1,NULL)",
                [b"invalid legacy line".as_slice()],
            )?;
            db.execute_batch("DROP TABLE replay_snapshot_entries; DROP TABLE replay_snapshots; DROP TABLE IF EXISTS composer_drafts; PRAGMA user_version=6;")?;
            drop(db);
            match problem {
                "missing" => fs::remove_file(&image)?,
                "corrupt" => fs::write(&image, b"corrupt")?,
                _ => {}
            }
            if problem != "none" {
                assert!(upgrade_sqlite_v6(&data).is_err());
                let db = Connection::open(data.join(DB_NAME))?;
                assert_eq!(
                    db.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?,
                    6
                );
                assert_eq!(
                    db.query_row("SELECT count(*) FROM legacy_records", [], |row| row
                        .get::<_, i64>(0))?,
                    2
                );
                let incomplete = fs::read_dir(temp.path())?
                    .filter_map(|entry| entry.ok())
                    .map(|entry| entry.path())
                    .find(|path| {
                        path.join(crate::preview::INCOMPLETE_MIGRATION_NAME)
                            .exists()
                    });
                assert!(incomplete.is_some());
                continue;
            }
            let backup = upgrade_sqlite_v6(&data)?;
            let backup_root = backup.parent().context("backup parent missing")?;
            let restored = temp.path().join("restored");
            assert_eq!(restore_sqlite_copy_for_preview(backup_root, &restored)?, 6);
            assert_eq!(fs::read(restored.join("media").join(&id))?, bytes);
            fs::write(backup_root.join("media").join(&id), b"corrupt")?;
            let failed = temp.path().join("failed-restore");
            assert!(restore_sqlite_copy_for_preview(backup_root, &failed).is_err());
            assert!(
                failed
                    .join(crate::preview::INCOMPLETE_MIGRATION_NAME)
                    .exists()
            );
            assert_eq!(fs::read(&image)?, bytes);
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn upgrades_v5_with_media_references_after_backup() -> Result<()> {
        use crate::media::{ImageInput, validate_images};
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        let temp = tempdir()?;
        let data = temp.path().join("data");
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let store = Store::open(&data)?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("a", "test", "test-peer")?;
        let session = store.add_session("a", "one", workspace, &json!({}))?;
        let image = ImageInput {
            mime_type: "image/png".into(),
            data: STANDARD.encode(b"\x89PNG\r\n\x1a\nfixture"),
        };
        let saved = store.put_images(&validate_images(&[image])?)?;
        store.append_event_with_media(
            Some(session),
            "user",
            &json!({"type":"user","images":saved}),
            &saved,
        )?;
        drop(store);
        let db = Connection::open(data.join(DB_NAME))?;
        db.execute_batch(
            "DROP TABLE replay_snapshot_entries; DROP TABLE replay_snapshots; DROP TABLE IF EXISTS composer_drafts; DROP TABLE media_deletion_queue; PRAGMA user_version = 5;",
        )?;
        drop(db);
        fs::create_dir(data.join("records"))?;
        fs::write(data.join("records/legacy.txt"), b"retained")?;
        let backup = upgrade_sqlite_v5(&data)?;
        let backup_root = backup.parent().unwrap();
        assert_eq!(
            fs::read(backup_root.join("media").join(&saved[0].asset_id))?,
            b"\x89PNG\r\n\x1a\nfixture"
        );
        assert_eq!(
            fs::read(backup_root.join("records/legacy.txt"))?,
            b"retained"
        );
        let restored = temp.path().join("restored");
        backup_tree(backup_root, &restored, false, false)?;
        upgrade_sqlite_v5(&restored)?;
        let restored_store = Store::open(&restored)?;
        assert_eq!(
            restored_store
                .read_session_media(session, &saved[0].asset_id)?
                .1,
            b"\x89PNG\r\n\x1a\nfixture"
        );
        drop(restored_store);
        assert_eq!(
            Connection::open(&backup)?
                .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?,
            5
        );
        let store = Store::open(&data)?;
        assert_eq!(
            store.read_session_media(session, &saved[0].asset_id)?.1,
            b"\x89PNG\r\n\x1a\nfixture"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn sqlite_upgrade_retains_incomplete_backup_when_indexed_image_is_unusable() -> Result<()> {
        use crate::media::{ImageInput, validate_images};
        use base64::{Engine as _, engine::general_purpose::STANDARD};

        for problem in ["missing", "corrupt", "metadata"] {
            let temp = tempdir()?;
            let data = temp.path().join("data");
            let project = temp.path().join("project");
            fs::create_dir(&project)?;
            let store = Store::open(&data)?;
            let workspace = store.add_workspace(&project)?;
            store.upsert_agent("a", "test", "test-peer")?;
            let session = store.add_session("a", "one", workspace, &json!({}))?;
            let image = ImageInput {
                mime_type: "image/png".into(),
                data: STANDARD.encode(b"\x89PNG\r\n\x1a\nbackup-fixture"),
            };
            let saved = store.put_images(&validate_images(&[image])?)?;
            store.append_event_with_media(
                Some(session),
                "user",
                &json!({"type":"user"}),
                &saved,
            )?;
            drop(store);
            let db = Connection::open(data.join(DB_NAME))?;
            db.execute_batch("DROP TABLE replay_snapshot_entries; DROP TABLE replay_snapshots; DROP TABLE IF EXISTS composer_drafts; PRAGMA user_version = 6;")?;
            if problem == "metadata" {
                db.execute(
                    "UPDATE media_assets SET size=size+1 WHERE id=?1",
                    [&saved[0].asset_id],
                )?;
            }
            drop(db);
            let image_path = data.join("media").join(&saved[0].asset_id);
            match problem {
                "missing" => fs::remove_file(&image_path)?,
                "corrupt" => fs::write(&image_path, b"corrupt")?,
                _ => {}
            }
            let error = upgrade_sqlite_v6(&data).unwrap_err();
            assert!(format!("{error:#}").contains("SQLite upgrade was not applied"));
            let db = Connection::open(data.join(DB_NAME))?;
            assert_eq!(
                db.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?,
                6
            );
            assert_eq!(
                db.query_row("SELECT count(*) FROM media_event_refs", [], |row| row
                    .get::<_, i64>(0))?,
                1
            );
            drop(db);
            let backup = fs::read_dir(temp.path())?
                .map(|entry| entry.map(|entry| entry.path()))
                .collect::<std::io::Result<Vec<_>>>()?
                .into_iter()
                .find(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.starts_with("acp-local-ide-sqlite-backup-"))
                })
                .context("incomplete backup missing")?;
            assert!(
                backup
                    .join(crate::preview::INCOMPLETE_MIGRATION_NAME)
                    .exists()
            );
            assert!(upgrade_sqlite_v6(&backup).is_err());
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn sqlite_upgrade_refuses_unsafe_associated_files_without_changing_source() -> Result<()> {
        use std::os::unix::fs::symlink;
        let temp = tempdir()?;
        let data = temp.path().join("data");
        let store = Store::open(&data)?;
        drop(store);
        let db = Connection::open(data.join(DB_NAME))?;
        db.execute_batch(
            "DROP TABLE replay_snapshot_entries; DROP TABLE replay_snapshots; DROP TABLE IF EXISTS composer_drafts; DROP TABLE media_deletion_queue; PRAGMA user_version = 5;",
        )?;
        drop(db);
        let outside = temp.path().join("outside");
        fs::write(&outside, b"do not modify")?;
        symlink(&outside, data.join("media/unsafe-link"))?;
        assert!(upgrade_sqlite_v5(&data).is_err());
        let db = Connection::open(data.join(DB_NAME))?;
        assert_eq!(
            db.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?,
            5
        );
        assert_eq!(fs::read(outside)?, b"do not modify");
        assert!(
            fs::symlink_metadata(data.join("media/unsafe-link"))?
                .file_type()
                .is_symlink()
        );
        Ok(())
    }

    #[test]
    fn upgrades_v2_goals_after_backup_and_rolls_back_invalid_data() -> Result<()> {
        let temp = tempdir()?;
        let data = temp.path().join("data");
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let store = Store::open(&data)?;
        drop(store);
        let old = Connection::open(data.join(DB_NAME))?;
        let legacy = json!({"id":"old-goal","cwd":project,"title":"  preserved  ","now":"doing","blocker":"","next":"next","revision":4});
        old.execute(
            "INSERT INTO legacy_entries(section, position, payload) VALUES('goals',0,?1)",
            [legacy.to_string()],
        )?;
        old.execute_batch(
            "DROP TABLE replay_snapshot_entries; DROP TABLE replay_snapshots; DROP TABLE IF EXISTS composer_drafts; DROP TABLE media_deletion_queue; DROP TABLE media_event_refs; DROP TABLE media_assets; DROP TABLE notifications; DROP TABLE goal_tombstones; DROP TABLE goals; PRAGMA user_version = 2;",
        )?;
        drop(old);
        let backup = upgrade_sqlite_v2(&data)?;
        let old = Connection::open(&backup)?;
        assert_eq!(
            old.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?,
            2
        );
        drop(old);
        let store = Store::open(&data)?;
        let goal = store.goals(project.to_str().unwrap())?.pop().unwrap();
        assert_eq!(goal.fields.title, "  preserved  ");
        assert_eq!(goal.revision, 4);
        drop(store);
        assert!(upgrade_sqlite_v2(&data).is_err());
        let invalid = temp.path().join("invalid");
        let store = Store::open(&invalid)?;
        drop(store);
        let db = Connection::open(invalid.join(DB_NAME))?;
        db.execute(
            "INSERT INTO legacy_entries(section, position, payload) VALUES('goals',0,?1)",
            [json!({"id":"broken"}).to_string()],
        )?;
        db.execute_batch("DROP TABLE replay_snapshot_entries; DROP TABLE replay_snapshots; DROP TABLE IF EXISTS composer_drafts; DROP TABLE media_deletion_queue; DROP TABLE media_event_refs; DROP TABLE media_assets; DROP TABLE notifications; DROP TABLE goal_tombstones; DROP TABLE goals; PRAGMA user_version = 2;")?;
        drop(db);
        assert!(upgrade_sqlite_v2(&invalid).is_err());
        let db = Connection::open(invalid.join(DB_NAME))?;
        assert_eq!(
            db.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?,
            2
        );
        assert!(
            !db.prepare("SELECT 1 FROM sqlite_master WHERE type='table' AND name='goals'")?
                .exists([])?
        );
        Ok(())
    }

    #[test]
    fn upgrades_v3_after_backup_and_reconstructs_notification_state() -> Result<()> {
        let temp = tempdir()?;
        let data = temp.path().join("data");
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let store = Store::open(&data)?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("a", "test", "fake")?;
        let session = store.add_session("a", "one", workspace, &json!({}))?;
        store.append_event(
            Some(session),
            "permission_requested",
            &json!({"bootId":"boot","seq":1,"turn":"t","data":{"id":"p"}}),
        )?;
        store.append_event(
            Some(session),
            "turn_end",
            &json!({"bootId":"boot","seq":2,"turn":"t","data":{"stopReason":"end_turn"}}),
        )?;
        drop(store);
        let db = Connection::open(data.join(DB_NAME))?;
        db.execute_batch("DROP TABLE replay_snapshot_entries; DROP TABLE replay_snapshots; DROP TABLE IF EXISTS composer_drafts; DROP TABLE media_deletion_queue; DROP TABLE media_event_refs; DROP TABLE media_assets; DROP TABLE notifications; PRAGMA user_version = 3;")?;
        drop(db);
        let backup = upgrade_sqlite_v3(&data)?;
        let old = Connection::open(backup)?;
        assert_eq!(
            old.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?,
            3
        );
        drop(old);
        let store = Store::open(&data)?;
        let notices = store.notifications(None, 10)?.notifications;
        assert_eq!(notices.len(), 2);
        assert_eq!(notices[0].kind, "complete");
        assert_eq!(notices[1].kind, "approval");
        assert_eq!(notices[1].resolution.as_deref(), Some("interrupted"));
        Ok(())
    }
}
