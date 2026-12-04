#![cfg(unix)]

use acp_local_ide::preview::prepare_data_directory;
use anyhow::{Result, ensure};
use std::{
    fs,
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    process::Command,
};

#[test]
fn inspect_lock_command_never_starts_or_modifies_a_preview() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let directory = temp.path().join("preview");
    prepare_data_directory(&directory)?;
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
    let directory = fs::canonicalize(directory)?;
    let lock_path = directory.join("instance.lock");
    let owner = uuid::Uuid::new_v4().to_string();
    let record = serde_json::json!({"pid":std::process::id(),"owner":owner}).to_string();
    let mut lock = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&lock_path)?;
    lock.write_all(record.as_bytes())?;
    drop(lock);
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_acp-local-ide-dev"))
            .arg("--experimental")
            .arg("--data-dir")
            .arg(&directory)
            .arg("--inspect-lock")
            .output()
    };
    let result = run()?;
    ensure!(result.status.success(), "inspection command failed");
    let report: serde_json::Value = serde_json::from_slice(&result.stdout)?;
    assert_eq!(report["lock"], "pid_present");
    assert_eq!(report["pid"], std::process::id());
    assert_eq!(report["socket"], "absent");
    assert!(!std::str::from_utf8(&result.stdout)?.contains(&owner));
    assert_eq!(fs::read_to_string(&lock_path)?, record);
    assert!(!directory.join("acp-local-ide.sqlite3").exists());
    assert!(!directory.join("desktop-preview.sock").exists());

    let missing = temp.path().join("missing");
    let result = Command::new(env!("CARGO_BIN_EXE_acp-local-ide-dev"))
        .arg("--experimental")
        .arg("--data-dir")
        .arg(&missing)
        .arg("--inspect-lock")
        .output()?;
    assert!(!result.status.success());
    assert!(!missing.exists());
    Ok(())
}
