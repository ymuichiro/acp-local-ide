#![cfg(unix)]

use acp_local_ide::store::Store;
use anyhow::{Context, Result, ensure};
use serde_json::json;
use std::process::Command;

#[test]
fn explicit_current_preview_backup_and_restore_need_no_upgrade() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let source = base.join("preview");
    let restored = base.join("restored");
    let backup_destination = base.join("separate-backup");
    let store = Store::open(&source)?;
    drop(store);
    std::fs::write(
        source.join(acp_local_ide::preview::MARKER_NAME),
        acp_local_ide::preview::MARKER_CONTENT,
    )?;
    let backup_binary = env!("CARGO_BIN_EXE_acp-local-ide-backup-preview");
    let denied = Command::new(backup_binary)
        .arg("--source")
        .arg(&source)
        .output()?;
    ensure!(!denied.status.success(), "backup accepted without opt-in");
    let backup = Command::new(backup_binary)
        .args(["--experimental", "--source"])
        .arg(&source)
        .arg("--destination")
        .arg(&backup_destination)
        .output()?;
    ensure!(
        backup.status.success(),
        "backup failed: {}",
        String::from_utf8_lossy(&backup.stderr)
    );
    let output = String::from_utf8(backup.stdout)?;
    let directory = output
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("Preview backup directory: "))
        .context("backup directory missing from output")?;
    ensure!(
        std::path::Path::new(directory) == backup_destination,
        "wrong backup destination"
    );
    let restore = Command::new(env!("CARGO_BIN_EXE_acp-local-ide-restore-preview"))
        .args(["--experimental", "--source", directory, "--destination"])
        .arg(&restored)
        .output()?;
    ensure!(
        restore.status.success(),
        "restore failed: {}",
        String::from_utf8_lossy(&restore.stderr)
    );
    ensure!(
        !String::from_utf8(restore.stdout)?.contains("--upgrade-schema-from"),
        "current schema was incorrectly reported as needing an upgrade"
    );
    drop(Store::open(&restored)?);
    ensure!(source.exists(), "source was removed");
    ensure!(
        std::path::Path::new(directory).exists(),
        "backup was removed"
    );
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn desktop_launchers_reject_retired_node_data_options() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let source = temp.path().canonicalize()?.join("legacy");
    let destination = temp.path().canonicalize()?.join("destination");
    std::fs::create_dir(&source)?;
    let index = br#"{"version":1,"workspaces":[],"sessions":[]}"#;
    std::fs::write(source.join("index.json"), index)?;
    for binary in [
        env!("CARGO_BIN_EXE_acp-local-ide-app"),
        env!("CARGO_BIN_EXE_acp-local-ide-preview-app"),
    ] {
        for operation in [
            "--legacy-data-dir",
            "--import-legacy-preview",
            "--merge-legacy-preview",
        ] {
            let output = Command::new(binary)
                .arg(operation)
                .arg(&source)
                .arg(&destination)
                .output()?;
            ensure!(
                !output.status.success(),
                "accepted removed option {operation}"
            );
            ensure!(
                String::from_utf8_lossy(&output.stderr).contains("unknown preview launcher option")
            );
            ensure!(!destination.exists());
            ensure!(std::fs::read(source.join("index.json"))? == index);
        }
    }
    Ok(())
}

#[test]
fn composer_v8_upgrade_drops_only_saved_inputs_and_keeps_the_backup() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let data = temp.path().join("preview");
    drop(Store::open(&data)?);
    std::fs::write(
        data.join(acp_local_ide::preview::MARKER_NAME),
        acp_local_ide::preview::MARKER_CONTENT,
    )?;
    let db_name = "acp-local-ide.sqlite3";
    let db = rusqlite::Connection::open(data.join(db_name))?;
    db.execute_batch(
        "CREATE TABLE composer_drafts(text TEXT);
         INSERT INTO composer_drafts VALUES ('synthetic old draft');
         PRAGMA user_version=8;",
    )?;
    drop(db);
    let output = Command::new(env!("CARGO_BIN_EXE_acp-local-ide-dev"))
        .args(["--experimental", "--data-dir"])
        .arg(&data)
        .args(["--upgrade-schema-from", "8"])
        .output()?;
    ensure!(
        output.status.success(),
        "upgrade failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let db = rusqlite::Connection::open(data.join(db_name))?;
    let exists = |name: &str| {
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name=?1)",
            [name],
            |r| r.get::<_, bool>(0),
        )
    };
    assert!(!exists("composer_drafts")?);
    assert!(exists("file_drafts")?);
    assert!(exists("goals")?);
    let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    assert_eq!(
        version,
        acp_local_ide::migration::CURRENT_PREVIEW_SCHEMA_VERSION
    );
    let backup = std::fs::read_dir(temp.path())?
        .filter_map(|item| item.ok())
        .map(|item| item.path())
        .find(|path| path != &data && path.join(db_name).is_file())
        .context("schema upgrade backup missing")?;
    let old = rusqlite::Connection::open(backup.join(db_name))?;
    assert_eq!(
        old.query_row("SELECT text FROM composer_drafts", [], |r| r
            .get::<_, String>(0))?,
        "synthetic old draft"
    );
    Ok(())
}

#[test]
fn explicit_preview_schema_upgrade_requires_marker_and_retains_backup() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let data = temp.path().join("preview");
    let store = Store::open(&data)?;
    drop(store);
    let db = rusqlite::Connection::open(data.join("acp-local-ide.sqlite3"))?;
    db.execute_batch("DROP TABLE replay_snapshot_entries; DROP TABLE replay_snapshots; DROP TABLE IF EXISTS composer_drafts; PRAGMA user_version=6;")?;
    drop(db);
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_acp-local-ide-dev"))
            .args(["--experimental", "--data-dir"])
            .arg(&data)
            .args(["--upgrade-schema-from", "6"])
            .output()
    };
    ensure!(!run()?.status.success(), "unmarked data was upgraded");
    std::fs::write(
        data.join(acp_local_ide::preview::MARKER_NAME),
        acp_local_ide::preview::MARKER_CONTENT,
    )?;
    let output = run()?;
    ensure!(
        output.status.success(),
        "upgrade failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let line = String::from_utf8(output.stdout)?;
    ensure!(
        line.contains("Backup retained at"),
        "backup location missing"
    );
    let backup_count = std::fs::read_dir(temp.path())?
        .filter_map(|item| item.ok())
        .filter(|item| {
            item.file_name()
                .to_string_lossy()
                .starts_with("acp-local-ide-sqlite-backup-")
        })
        .count();
    ensure!(backup_count == 1, "backup missing");
    let store = Store::open(&data)?;
    drop(store);
    ensure!(!run()?.status.success(), "same upgrade ran twice");
    Ok(())
}

#[test]
fn preview_backup_restores_only_to_a_new_verified_copy() -> Result<()> {
    use acp_local_ide::media::{ImageInput, validate_images};
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let data = base.join("preview");
    let project = base.join("project");
    std::fs::create_dir(&project)?;
    let store = Store::open(&data)?;
    let workspace = store.add_workspace(&project)?;
    store.upsert_agent("synthetic", "test", "test-peer")?;
    let session = store.add_session("synthetic", "one", workspace, &json!({"title":"kept"}))?;
    let image_bytes = b"\x89PNG\r\n\x1a\nrestore-fixture";
    let images = store.put_images(&validate_images(&[ImageInput {
        mime_type: "image/png".into(),
        data: STANDARD.encode(image_bytes),
    }])?)?;
    store.append_event_with_media(Some(session), "user", &json!({"type":"user"}), &images)?;
    drop(store);
    let keeper = rusqlite::Connection::open(data.join("acp-local-ide.sqlite3"))?;
    keeper.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
         DROP TABLE replay_snapshot_entries; DROP TABLE replay_snapshots; DROP TABLE IF EXISTS composer_drafts; PRAGMA user_version=6;",
    )?;
    keeper.execute(
        "INSERT INTO events(session_id,kind,payload) VALUES(?1,'user',?2)",
        rusqlite::params![
            session,
            json!({"type":"user","data":"wal-only"}).to_string()
        ],
    )?;
    let main_only = base.join("main-only.sqlite3");
    std::fs::copy(data.join("acp-local-ide.sqlite3"), &main_only)?;
    let main = rusqlite::Connection::open(&main_only)?;
    ensure!(
        main.query_row("SELECT count(*) FROM events", [], |row| row
            .get::<_, i64>(0))?
            == 1
    );
    drop(main);
    std::fs::write(
        data.join(acp_local_ide::preview::MARKER_NAME),
        acp_local_ide::preview::MARKER_CONTENT,
    )?;
    let upgrade = Command::new(env!("CARGO_BIN_EXE_acp-local-ide-dev"))
        .args(["--experimental", "--data-dir"])
        .arg(&data)
        .args(["--upgrade-schema-from", "6"])
        .output()?;
    ensure!(
        upgrade.status.success(),
        "initial upgrade failed: {}",
        String::from_utf8_lossy(&upgrade.stderr)
    );
    drop(keeper);
    let backup = std::fs::read_dir(&base)?
        .filter_map(|entry| entry.ok())
        .find(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("acp-local-ide-sqlite-backup-")
        })
        .context("backup missing")?
        .path();
    let destination = base.join("restored");
    let binary = env!("CARGO_BIN_EXE_acp-local-ide-restore-preview");
    let run = |experimental: bool, target: &std::path::Path| -> Result<std::process::Output> {
        let mut command = Command::new(binary);
        if experimental {
            command.arg("--experimental");
        }
        Ok(command
            .arg("--source")
            .arg(&backup)
            .arg("--destination")
            .arg(target)
            .output()?)
    };
    ensure!(
        !run(false, &destination)?.status.success() && !destination.exists(),
        "restore without experimental flag was accepted"
    );
    let sentinel = base.join("existing");
    std::fs::create_dir(&sentinel)?;
    std::fs::write(sentinel.join("keep"), b"keep")?;
    ensure!(
        !run(true, &sentinel)?.status.success(),
        "existing directory accepted"
    );
    ensure!(
        std::fs::read(sentinel.join("keep"))? == b"keep",
        "existing data changed"
    );
    let locked_copy = base.join("locked-copy");
    std::fs::write(backup.join("instance.lock"), b"other owner")?;
    ensure!(
        !run(true, &locked_copy)?.status.success() && !locked_copy.exists(),
        "locked backup was accepted"
    );
    ensure!(std::fs::read(backup.join("instance.lock"))? == b"other owner");
    std::fs::remove_file(backup.join("instance.lock"))?;
    let incomplete_copy = base.join("incomplete-copy");
    let backup_incomplete = backup.join(acp_local_ide::preview::INCOMPLETE_MIGRATION_NAME);
    std::fs::write(&backup_incomplete, b"incomplete")?;
    ensure!(
        !run(true, &incomplete_copy)?.status.success() && !incomplete_copy.exists(),
        "incomplete backup was accepted"
    );
    std::fs::remove_file(&backup_incomplete)?;
    let restored = run(true, &destination)?;
    ensure!(
        restored.status.success()
            && String::from_utf8_lossy(&restored.stdout).contains("schema: 6"),
        "restore failed: {}",
        String::from_utf8_lossy(&restored.stderr)
    );
    ensure!(
        !destination
            .join(acp_local_ide::preview::INCOMPLETE_MIGRATION_NAME)
            .exists(),
        "completed copy is marked incomplete"
    );
    let upgrade = Command::new(env!("CARGO_BIN_EXE_acp-local-ide-dev"))
        .args(["--experimental", "--data-dir"])
        .arg(&destination)
        .args(["--upgrade-schema-from", "6"])
        .output()?;
    ensure!(
        upgrade.status.success(),
        "restored copy upgrade failed: {}",
        String::from_utf8_lossy(&upgrade.stderr)
    );
    let restored_store = Store::open(&destination)?;
    ensure!(restored_store.list_sessions()?[0].metadata["title"] == "kept");
    let history = restored_store.history_page(session, None, 10)?;
    ensure!(history.records.len() == 2);
    ensure!(
        history.records.iter().any(|record| record
            .payload
            .as_ref()
            .is_some_and(|value| value["data"] == "wal-only")),
        "committed WAL-only event was not restored"
    );
    ensure!(
        restored_store
            .read_session_media(session, &images[0].asset_id)?
            .1
            == image_bytes
    );
    drop(restored_store);
    let db = rusqlite::Connection::open(backup.join("acp-local-ide.sqlite3"))?;
    ensure!(db.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))? == 6);
    drop(db);

    std::fs::write(backup.join("acp-local-ide.sqlite3-wal"), b"")?;
    let sidecar_copy = base.join("sidecar-copy");
    ensure!(
        !run(true, &sidecar_copy)?.status.success() && !sidecar_copy.exists(),
        "backup with SQLite sidecar was accepted"
    );
    std::fs::remove_file(backup.join("acp-local-ide.sqlite3-wal"))?;
    std::fs::remove_file(backup.join("media").join(&images[0].asset_id))?;
    let broken_copy = base.join("broken-copy");
    ensure!(
        !run(true, &broken_copy)?.status.success(),
        "missing image was accepted"
    );
    ensure!(
        broken_copy
            .join(acp_local_ide::preview::INCOMPLETE_MIGRATION_NAME)
            .exists(),
        "failed restore has no incomplete marker"
    );
    let launch = Command::new(env!("CARGO_BIN_EXE_acp-local-ide-dev"))
        .args(["--experimental", "--data-dir"])
        .arg(&broken_copy)
        .args(["--upgrade-schema-from", "6"])
        .output()?;
    ensure!(
        !launch.status.success(),
        "failed restore was accepted by the launcher"
    );
    Ok(())
}

#[test]
fn failed_schema_backup_is_not_accepted_as_a_preview() -> Result<()> {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir()?;
    let data = temp.path().join("preview");
    let store = Store::open(&data)?;
    drop(store);
    let db = rusqlite::Connection::open(data.join("acp-local-ide.sqlite3"))?;
    db.execute_batch("DROP TABLE replay_snapshot_entries; DROP TABLE replay_snapshots; DROP TABLE IF EXISTS composer_drafts; PRAGMA user_version=6;")?;
    drop(db);
    std::fs::write(
        data.join(acp_local_ide::preview::MARKER_NAME),
        acp_local_ide::preview::MARKER_CONTENT,
    )?;
    symlink("missing", data.join("unsafe-link"))?;
    let output = Command::new(env!("CARGO_BIN_EXE_acp-local-ide-dev"))
        .args(["--experimental", "--data-dir"])
        .arg(&data)
        .args(["--upgrade-schema-from", "6"])
        .output()?;
    ensure!(!output.status.success(), "unsafe backup was accepted");
    let backup = std::fs::read_dir(temp.path())?
        .filter_map(|item| item.ok())
        .find(|item| {
            item.file_name()
                .to_string_lossy()
                .starts_with("acp-local-ide-sqlite-backup-")
        })
        .context("partial backup missing")?
        .path();
    ensure!(
        backup
            .join(acp_local_ide::preview::INCOMPLETE_MIGRATION_NAME)
            .exists(),
        "partial backup has no incomplete marker"
    );
    let launch = Command::new(env!("CARGO_BIN_EXE_acp-local-ide-dev"))
        .args(["--experimental", "--data-dir"])
        .arg(&backup)
        .arg("--no-browser")
        .output()?;
    ensure!(
        !launch.status.success()
            && String::from_utf8_lossy(&launch.stderr).contains("incomplete migration"),
        "partial backup was accepted"
    );
    let db = rusqlite::Connection::open(data.join("acp-local-ide.sqlite3"))?;
    ensure!(
        db.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))? == 6,
        "source was upgraded despite backup failure"
    );
    Ok(())
}
