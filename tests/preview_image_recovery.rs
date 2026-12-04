#![cfg(unix)]

use acp_local_ide::{
    media::{ImageInput, validate_images},
    preview::prepare_data_directory,
    store::Store,
};
use anyhow::Result;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::{fs, os::unix::fs::symlink, path::Path, process::Command};

fn command(data: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_acp-local-ide-recover-image-preview"));
    command.arg("--experimental").arg("--data-dir").arg(data);
    command
}

#[test]
fn stopped_preview_recovers_only_a_missing_indexed_exact_image() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let data = temp.path().join("data");
    let project = temp.path().join("project");
    fs::create_dir(&project)?;
    prepare_data_directory(&data)?;
    let store = Store::open_existing(&data);
    assert!(store.is_err());
    assert!(!data.join("acp-local-ide.sqlite3").exists());
    let store = Store::open(&data)?;
    let workspace = store.add_workspace(&project)?;
    store.upsert_agent("a", "test", "peer")?;
    let session = store.add_session("a", "one", workspace, &serde_json::json!({}))?;
    let bytes = b"\x89PNG\r\n\x1a\nsynthetic offline recovery".to_vec();
    let images = validate_images(&[ImageInput {
        mime_type: "image/png".into(),
        data: STANDARD.encode(&bytes),
    }])?;
    let image = store.put_images(&images)?.remove(0);
    store.append_event_with_media(
        Some(session),
        "user",
        &serde_json::json!({}),
        std::slice::from_ref(&image),
    )?;
    let target = data.join("media").join(&image.asset_id);
    fs::remove_file(&target)?;
    assert!(!command(&data).arg("--list").output()?.status.success()); // The running store holds its lock.
    drop(store);

    let listing = command(&data).arg("--list").output()?;
    assert!(listing.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&listing.stdout)?;
    assert_eq!(parsed["ids"], serde_json::json!([image.asset_id]));
    assert_eq!(parsed["truncated"], false);
    let source = temp.path().join("replacement.png");
    fs::write(&source, b"incorrect")?;
    let run_restore = |source: &Path, confirm: bool| -> Result<std::process::Output> {
        let mut command = command(&data);
        command
            .arg("--restore-image")
            .arg(&image.asset_id)
            .arg("--source")
            .arg(source);
        if confirm {
            command.arg("--confirm-restore-missing");
        }
        Ok(command.output()?)
    };
    assert!(!run_restore(&source, false)?.status.success());
    assert!(!run_restore(&source, true)?.status.success());
    assert!(!target.exists());
    fs::write(&source, &bytes)?;
    let link = temp.path().join("replacement-link");
    symlink(&source, &link)?;
    assert!(!run_restore(&link, true)?.status.success());
    assert!(!target.exists());
    assert!(run_restore(&source, true)?.status.success());
    assert_eq!(fs::read(&source)?, bytes);
    assert_eq!(fs::read(&target)?, bytes);
    assert!(!run_restore(&source, true)?.status.success());
    assert_eq!(fs::read(&target)?, bytes);
    let reopened = Store::open_existing(&data)?;
    assert_eq!(
        reopened.read_session_media(session, &image.asset_id)?.1,
        bytes
    );
    assert!(reopened.missing_indexed_media()?.ids.is_empty());
    Ok(())
}

#[test]
fn stopped_preview_recovers_a_known_legacy_reference_from_an_exact_copy() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let data = temp.path().join("data");
    let project = temp.path().join("project");
    fs::create_dir(&project)?;
    prepare_data_directory(&data)?;
    let store = Store::open(&data)?;
    let workspace = store.add_workspace(&project)?;
    store.upsert_agent("a", "test", "peer")?;
    let session = store.add_session("a", "one", workspace, &serde_json::json!({}))?;
    let bytes = b"\x89PNG\r\n\x1a\nsynthetic legacy offline recovery".to_vec();
    let image = validate_images(&[ImageInput {
        mime_type: "image/png".into(),
        data: STANDARD.encode(&bytes),
    }])?[0]
        .info();
    drop(store);
    let db = rusqlite::Connection::open(data.join("acp-local-ide.sqlite3"))?;
    let event = serde_json::json!({"type":"user","data":{"images":[{"assetId":image.asset_id,"mimeType":"image/png"}]}});
    let raw = serde_json::to_vec(&event)?;
    let parsed = serde_json::to_string(&event)?;
    db.execute("INSERT INTO legacy_records(file_name,line_number,session_id,raw,parsed_json) VALUES('old',1,?1,?2,?3)",
        rusqlite::params![session, raw, parsed])?;
    db.execute(
        "INSERT INTO legacy_records(file_name,line_number,raw) VALUES('invalid',1,x'ff')",
        [],
    )?;
    drop(db);
    let listing = command(&data).arg("--list").output()?;
    assert!(listing.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&listing.stdout)?;
    assert_eq!(parsed["ids"], serde_json::json!([image.asset_id]));
    assert_eq!(parsed["legacyScanIncomplete"], true);
    let source = temp.path().join("replacement.png");
    fs::write(&source, &bytes)?;
    let output = command(&data)
        .arg("--restore-image")
        .arg(&image.asset_id)
        .arg("--source")
        .arg(&source)
        .arg("--confirm-restore-missing")
        .output()?;
    assert!(output.status.success());
    assert_eq!(fs::read(&source)?, bytes);
    let reopened = Store::open_existing(&data)?;
    assert_eq!(
        reopened.read_session_media(session, &image.asset_id)?.1,
        bytes
    );
    assert!(
        !reopened
            .missing_referenced_media()?
            .ids
            .contains(&image.asset_id)
    );
    Ok(())
}
