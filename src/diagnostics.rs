//! Read-only diagnostics for a marked development preview's instance lock.

use anyhow::Result;
#[cfg(not(unix))]
use anyhow::bail;
use serde::Serialize;
use std::path::Path;

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LockState {
    Absent,
    PidPresent,
    PidNotFoundAtCheck,
    PidUnverifiable,
    InvalidOrUnavailable,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SocketState {
    Absent,
    PrivateSocket,
    UnexpectedOrUnavailable,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentLaunchState {
    NotStartedAccordingToRecord,
    MayHaveStarted,
    Unknown,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewLockInspection {
    pub lock: LockState,
    pub pid: Option<u32>,
    pub socket: SocketState,
    pub agent_launch: AgentLaunchState,
    pub note: &'static str,
}

#[cfg(unix)]
pub fn inspect_preview_lock(path: &Path) -> Result<PreviewLockInspection> {
    use anyhow::{Context, ensure};
    use serde::Deserialize;
    use std::{
        fs::{self, File, OpenOptions},
        io::Read,
        os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
    };

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Record {
        pid: u32,
        owner: String,
        runtime: Option<String>,
        agent_processes_possible: Option<bool>,
    }

    fn owner() -> u32 {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() }
    }
    fn private_file(path: &Path, limit: usize) -> Result<(File, Vec<u8>)> {
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let before = file.metadata()?;
        ensure!(
            before.is_file()
                && before.uid() == owner()
                && before.nlink() == 1
                && before.mode() & 0o077 == 0
                && before.len() <= limit as u64,
            "unsafe private file"
        );
        let mut bytes = Vec::new();
        (&mut file)
            .take((limit + 1) as u64)
            .read_to_end(&mut bytes)?;
        let after = file.metadata()?;
        let visible = fs::symlink_metadata(path)?;
        ensure!(
            bytes.len() <= limit
                && visible.is_file()
                && !visible.file_type().is_symlink()
                && visible.uid() == owner()
                && visible.nlink() == 1
                && visible.mode() & 0o077 == 0
                && (
                    before.dev(),
                    before.ino(),
                    before.len(),
                    before.mtime(),
                    before.mtime_nsec(),
                    before.ctime(),
                    before.ctime_nsec()
                ) == (
                    after.dev(),
                    after.ino(),
                    after.len(),
                    after.mtime(),
                    after.mtime_nsec(),
                    after.ctime(),
                    after.ctime_nsec()
                )
                && (after.dev(), after.ino()) == (visible.dev(), visible.ino()),
            "private file changed"
        );
        Ok((file, bytes))
    }

    ensure!(path.is_absolute(), "preview directory must be absolute");
    let metadata = fs::symlink_metadata(path).context("preview directory is unavailable")?;
    ensure!(
        metadata.is_dir()
            && !metadata.file_type().is_symlink()
            && metadata.uid() == owner()
            && metadata.mode() & 0o077 == 0,
        "preview directory is not private"
    );
    let directory = fs::canonicalize(path)?;
    let resolved = fs::symlink_metadata(&directory)?;
    ensure!(
        (resolved.dev(), resolved.ino()) == (metadata.dev(), metadata.ino()),
        "preview directory changed"
    );
    let marker = private_file(&directory.join(crate::preview::MARKER_NAME), 256)?.1;
    ensure!(
        marker == crate::preview::MARKER_CONTENT,
        "not a marked development preview"
    );
    let lock_path = directory.join("instance.lock");
    let (lock, pid, agent_launch) = match fs::symlink_metadata(&lock_path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            (LockState::Absent, None, AgentLaunchState::Unknown)
        }
        Err(_) => (
            LockState::InvalidOrUnavailable,
            None,
            AgentLaunchState::Unknown,
        ),
        Ok(_) => match private_file(&lock_path, 1024)
            .ok()
            .and_then(|(_, bytes)| serde_json::from_slice::<Record>(&bytes).ok())
            .filter(|record| {
                record.pid > 0
                    && record.pid <= i32::MAX as u32
                    && uuid::Uuid::parse_str(&record.owner).is_ok()
            }) {
            None => (
                LockState::InvalidOrUnavailable,
                None,
                AgentLaunchState::Unknown,
            ),
            Some(record) => {
                // SAFETY: signal 0 checks the process ID without sending a signal.
                let status = if unsafe { libc::kill(record.pid as i32, 0) } == 0 {
                    LockState::PidPresent
                } else {
                    match std::io::Error::last_os_error().raw_os_error() {
                        Some(libc::ESRCH) => LockState::PidNotFoundAtCheck,
                        _ => LockState::PidUnverifiable,
                    }
                };
                let agent_launch =
                    match (record.runtime.as_deref(), record.agent_processes_possible) {
                        (Some(crate::store::RUST_LOCK_RUNTIME), Some(false)) => {
                            AgentLaunchState::NotStartedAccordingToRecord
                        }
                        (Some(crate::store::RUST_LOCK_RUNTIME), Some(true)) => {
                            AgentLaunchState::MayHaveStarted
                        }
                        (Some(crate::store::RUST_RECEIPT_LOCK_RUNTIME), Some(true)) => {
                            AgentLaunchState::MayHaveStarted
                        }
                        _ => AgentLaunchState::Unknown,
                    };
                (status, Some(record.pid), agent_launch)
            }
        },
    };
    let socket = match fs::symlink_metadata(directory.join("desktop-preview.sock")) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => SocketState::Absent,
        Ok(meta)
            if meta.file_type().is_socket()
                && meta.uid() == owner()
                && meta.nlink() == 1
                && meta.mode() & 0o077 == 0 =>
        {
            SocketState::PrivateSocket
        }
        _ => SocketState::UnexpectedOrUnavailable,
    };
    Ok(PreviewLockInspection {
        lock,
        pid,
        socket,
        agent_launch,
        note: "この結果は確認時点の情報です。PID の再利用や同時起動があり得るため、安全に削除できるという判定ではありません。ロックやソケットの削除・書き換えは行っていません。",
    })
}

#[cfg(not(unix))]
pub fn inspect_preview_lock(_path: &Path) -> Result<PreviewLockInspection> {
    bail!("lock inspection is unavailable on this operating system")
}

/// Explicit recovery for a marked development preview only. It removes a
/// stale v2 lock solely when the durable record says no CLI probe or ACP
/// process was ever started, the owner PID is absent, and no IPC socket exists.
/// Older locks, unknown state, and concurrent recovery attempts are refused.
#[cfg(unix)]
pub fn recover_pre_agent_preview_lock(path: &Path) -> Result<()> {
    recover_pre_agent_preview_lock_inner(path, false, false, || Ok(()))
}

/// Explicitly remove an inactive, private desktop IPC socket along with an
/// otherwise recoverable pre-agent lock. A live or unidentifiable socket is
/// never removed. No agent process may have been started under this lock.
#[cfg(unix)]
pub fn recover_pre_agent_preview_lock_and_stale_socket(path: &Path) -> Result<()> {
    recover_pre_agent_preview_lock_inner(path, true, false, || Ok(()))
}

/// Recover only a v3 lock whose owner is gone and whose supervised original
/// process groups all have completed receipts. Escaped descendants are not
/// covered by this evidence.
#[cfg(unix)]
pub fn recover_supervised_preview_lock(path: &Path) -> Result<()> {
    recover_pre_agent_preview_lock_inner(path, true, true, || Ok(()))
}

#[cfg(unix)]
fn recover_pre_agent_preview_lock_inner(
    path: &Path,
    allow_stale_socket: bool,
    supervised: bool,
    after_validation: impl FnOnce() -> Result<()>,
) -> Result<()> {
    use anyhow::{Context, ensure};
    use rustix::fs::{AtFlags, Mode, OFlags, openat, unlinkat};
    use serde::Deserialize;
    use std::{
        fs::{self, File, OpenOptions},
        io::Read,
        os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
    };

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct Record {
        pid: u32,
        owner: String,
        runtime: String,
        agent_processes_possible: bool,
    }
    type Signature = (u64, u64, u64, i64, i64, i64, i64);
    struct Snapshot {
        record: Record,
        bytes: Vec<u8>,
        signature: Signature,
    }
    fn signature(meta: &fs::Metadata) -> Signature {
        (
            meta.dev(),
            meta.ino(),
            meta.len(),
            meta.mtime(),
            meta.mtime_nsec(),
            meta.ctime(),
            meta.ctime_nsec(),
        )
    }
    fn owned_private_file(meta: &fs::Metadata) -> bool {
        // SAFETY: geteuid has no preconditions.
        let uid = unsafe { libc::geteuid() };
        meta.is_file()
            && !meta.file_type().is_symlink()
            && meta.uid() == uid
            && meta.nlink() == 1
            && meta.mode() & 0o077 == 0
    }
    fn read_snapshot(path: &Path, supervised: bool) -> Result<Snapshot> {
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let before = file.metadata()?;
        ensure!(
            owned_private_file(&before) && before.len() <= 1024,
            "invalid instance lock"
        );
        #[cfg(target_os = "macos")]
        crate::macos_acl::verify(&file, true)?;
        let mut bytes = Vec::new();
        (&mut file).take(1025).read_to_end(&mut bytes)?;
        let after = file.metadata()?;
        let visible = fs::symlink_metadata(path)?;
        ensure!(
            owned_private_file(&after)
                && owned_private_file(&visible)
                && bytes.len() as u64 == after.len()
                && signature(&before) == signature(&after)
                && signature(&after) == signature(&visible),
            "instance lock changed during inspection"
        );
        let record: Record = serde_json::from_slice(&bytes).context("invalid instance lock")?;
        ensure!(
            record.pid > 0
                && record.pid <= i32::MAX as u32
                && uuid::Uuid::parse_str(&record.owner).is_ok()
                && if supervised {
                    record.runtime == crate::store::RUST_RECEIPT_LOCK_RUNTIME
                        && record.agent_processes_possible
                } else {
                    record.runtime == crate::store::RUST_LOCK_RUNTIME
                        && !record.agent_processes_possible
                },
            "agent processes cannot be ruled out from this lock"
        );
        Ok(Snapshot {
            record,
            bytes,
            signature: signature(&after),
        })
    }
    struct RecoveryGuard<'a> {
        file: File,
        directory: &'a File,
        identity: (u64, u64),
    }
    impl RecoveryGuard<'_> {
        fn verify(&self) -> Result<()> {
            let open = self.file.metadata()?;
            let visible = File::from(openat(
                self.directory,
                "instance.lock.recovery",
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )?);
            let visible = visible.metadata()?;
            ensure!(
                owned_private_file(&open)
                    && owned_private_file(&visible)
                    && (open.dev(), open.ino()) == self.identity
                    && (visible.dev(), visible.ino()) == self.identity,
                "recovery guard changed"
            );
            Ok(())
        }
    }
    impl Drop for RecoveryGuard<'_> {
        fn drop(&mut self) {
            if self.verify().is_ok() {
                let _ = unlinkat(self.directory, "instance.lock.recovery", AtFlags::empty());
            }
        }
    }
    fn socket_snapshot(path: &Path) -> Result<Option<Signature>> {
        match fs::symlink_metadata(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).context("inspect preview socket"),
            Ok(meta) => {
                // SAFETY: geteuid has no preconditions.
                let uid = unsafe { libc::geteuid() };
                ensure!(
                    meta.file_type().is_socket()
                        && meta.uid() == uid
                        && meta.nlink() == 1
                        && meta.mode() & 0o077 == 0,
                    "preview socket is not private"
                );
                Ok(Some(signature(&meta)))
            }
        }
    }
    fn check_stale_socket(path: &Path, expected: Option<Signature>) -> Result<()> {
        use rustix::net::{AddressFamily, SocketAddrUnix, SocketType, connect, socket};
        ensure!(socket_snapshot(path)? == expected, "preview socket changed");
        if expected.is_some() {
            let socket = socket(AddressFamily::UNIX, SocketType::STREAM, None)?;
            rustix::io::fcntl_setfd(&socket, rustix::io::FdFlags::CLOEXEC)?;
            let flags = rustix::fs::fcntl_getfl(&socket)?;
            rustix::fs::fcntl_setfl(&socket, flags | rustix::fs::OFlags::NONBLOCK)?;
            let address = SocketAddrUnix::new(path)?;
            ensure!(
                matches!(
                    connect(&socket, &address),
                    Err(rustix::io::Errno::CONNREFUSED)
                ),
                "preview socket is active or its state cannot be confirmed"
            );
            ensure!(socket_snapshot(path)? == expected, "preview socket changed");
        }
        Ok(())
    }
    fn check_inspection(
        path: &Path,
        pid: u32,
        socket: Option<Signature>,
        supervised: bool,
    ) -> Result<()> {
        let report = inspect_preview_lock(path)?;
        ensure!(
            report.lock == LockState::PidNotFoundAtCheck
                && report.pid == Some(pid)
                && report.socket
                    == if socket.is_some() {
                        SocketState::PrivateSocket
                    } else {
                        SocketState::Absent
                    },
            "owner PID or preview socket changed"
        );
        ensure!(
            report.agent_launch
                == if supervised {
                    AgentLaunchState::MayHaveStarted
                } else {
                    AgentLaunchState::NotStartedAccordingToRecord
                },
            "agent processes cannot be ruled out from this lock"
        );
        ensure!(
            matches!(fs::symlink_metadata(path.join(crate::preview::INCOMPLETE_MIGRATION_NAME)),
            Err(ref error) if error.kind() == std::io::ErrorKind::NotFound),
            "an incomplete migration prevents lock recovery"
        );
        check_stale_socket(&path.join("desktop-preview.sock"), socket)?;
        Ok(())
    }

    // Bind the selected directory to a verified descriptor before any removal.
    // This also rejects ancestors that another ordinary user could replace.
    let selected = fs::symlink_metadata(path)?;
    ensure!(
        selected.is_dir() && !selected.file_type().is_symlink(),
        "invalid preview directory"
    );
    let directory = fs::canonicalize(path)?;
    let directory_file = File::from(crate::store::open_verified_data_path_ancestors(
        &directory, true,
    )?);
    let opened = directory_file.metadata()?;
    ensure!(
        (selected.dev(), selected.ino()) == (opened.dev(), opened.ino()),
        "preview directory changed"
    );
    // This also verifies the private directory and completed preview marker.
    let inspection = inspect_preview_lock(path)?;
    ensure!(
        inspection.lock == LockState::PidNotFoundAtCheck,
        "owner PID cannot be ruled out"
    );
    let socket_path = directory.join("desktop-preview.sock");
    let socket = socket_snapshot(&socket_path)?;
    ensure!(
        allow_stale_socket || socket.is_none(),
        "preview socket exists"
    );
    check_stale_socket(&socket_path, socket)?;
    let lock_path = directory.join("instance.lock");
    let before = read_snapshot(&lock_path, supervised)?;
    ensure!(
        inspection.pid == Some(before.record.pid),
        "instance lock changed during inspection"
    );
    let journal = if supervised {
        let journal = crate::launch_receipts::Journal::open(&directory, &before.record.owner)?;
        journal.verify_finished()?;
        Some(journal)
    } else {
        None
    };
    let guard_file = File::from(
        openat(
            &directory_file,
            "instance.lock.recovery",
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .context("another recovery is in progress or needs inspection")?,
    );
    let guard_metadata = guard_file.metadata()?;
    ensure!(
        owned_private_file(&guard_metadata),
        "invalid recovery guard"
    );
    #[cfg(target_os = "macos")]
    crate::macos_acl::verify(&guard_file, true)?;
    let guard = RecoveryGuard {
        identity: (guard_metadata.dev(), guard_metadata.ino()),
        file: guard_file,
        directory: &directory_file,
    };
    guard.verify()?;
    check_inspection(&directory, before.record.pid, socket, supervised)?;
    let current = read_snapshot(&lock_path, supervised)?;
    ensure!(
        current.signature == before.signature && current.bytes == before.bytes,
        "instance lock changed during recovery"
    );
    check_inspection(&directory, current.record.pid, socket, supervised)?;
    let final_snapshot = read_snapshot(&lock_path, supervised)?;
    ensure!(
        final_snapshot.signature == before.signature && final_snapshot.bytes == before.bytes,
        "instance lock changed during recovery"
    );
    guard.verify()?;
    after_validation()?;
    let visible_directory = fs::symlink_metadata(&directory)?;
    ensure!(
        visible_directory.is_dir()
            && !visible_directory.file_type().is_symlink()
            && (visible_directory.dev(), visible_directory.ino()) == (opened.dev(), opened.ino()),
        "preview directory changed during recovery"
    );
    guard.verify()?;
    check_inspection(&directory, before.record.pid, socket, supervised)?;
    if let Some(journal) = &journal {
        journal.verify_finished()?;
    }
    let final_snapshot = read_snapshot(&lock_path, supervised)?;
    ensure!(
        final_snapshot.signature == before.signature && final_snapshot.bytes == before.bytes,
        "instance lock changed during recovery"
    );
    if socket.is_some() {
        unlinkat(&directory_file, "desktop-preview.sock", AtFlags::empty())
            .context("remove verified inactive preview socket")?;
    }
    unlinkat(&directory_file, "instance.lock", AtFlags::empty())
        .context("remove verified instance lock")?;
    // The old lock is already removed. Receipt cleanup is best-effort and is
    // confined to this owner's unique directory; a newly started instance has
    // a different owner and cannot share it.
    if let Some(journal) = journal {
        let _ = journal.remove_finished();
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn recover_pre_agent_preview_lock(_path: &Path) -> Result<()> {
    bail!("lock recovery is unavailable on this operating system")
}

#[cfg(not(unix))]
pub fn recover_pre_agent_preview_lock_and_stale_socket(_path: &Path) -> Result<()> {
    bail!("lock recovery is unavailable on this operating system")
}

#[cfg(not(unix))]
pub fn recover_supervised_preview_lock(_path: &Path) -> Result<()> {
    bail!("lock recovery is unavailable on this operating system")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{
        preview::prepare_data_directory,
        store::{InstanceLock, private_create_new},
    };
    use anyhow::Context;
    use std::{
        fs,
        io::Write,
        os::unix::{ffi::OsStrExt, fs::PermissionsExt},
    };

    #[tokio::test]
    async fn inspection_is_read_only_and_reports_only_verified_local_facts() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let directory = temp.path().join("preview");
        assert!(inspect_preview_lock(&directory).is_err());
        assert!(!directory.exists());
        prepare_data_directory(&directory)?;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
        let directory = fs::canonicalize(directory)?;
        let before: Vec<_> = fs::read_dir(&directory)?
            .map(|item| item.unwrap().file_name())
            .collect();
        let report = inspect_preview_lock(&directory)?;
        assert_eq!(report.lock, LockState::Absent);
        assert_eq!(report.socket, SocketState::Absent);
        assert_eq!(report.agent_launch, AgentLaunchState::Unknown);
        let after: Vec<_> = fs::read_dir(&directory)?
            .map(|item| item.unwrap().file_name())
            .collect();
        assert_eq!(before, after);

        let lock = InstanceLock::acquire(&directory)?;
        let owner: serde_json::Value =
            serde_json::from_slice(&fs::read(directory.join("instance.lock"))?)?;
        assert_eq!(owner["runtime"], "rust-preview-v2");
        let (listener, _incoming) = crate::instance_ipc::listen(&directory)?;
        let report = inspect_preview_lock(&directory)?;
        assert_eq!(report.lock, LockState::PidPresent);
        assert_eq!(report.pid, Some(std::process::id()));
        assert_eq!(report.socket, SocketState::PrivateSocket);
        assert_eq!(
            report.agent_launch,
            AgentLaunchState::NotStartedAccordingToRecord
        );
        assert!(!serde_json::to_string(&report)?.contains(owner["owner"].as_str().unwrap()));
        listener.close().await;
        drop(lock);
        assert_eq!(inspect_preview_lock(&directory)?.lock, LockState::Absent);
        Ok(())
    }

    #[test]
    fn invalid_lock_and_fifo_are_reported_without_modification() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let directory = temp.path().join("preview");
        prepare_data_directory(&directory)?;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
        let directory = fs::canonicalize(directory)?;
        let lock_path = directory.join("instance.lock");
        let mut lock = private_create_new(&lock_path)?;
        lock.write_all(b"not-json")?;
        drop(lock);
        assert_eq!(
            inspect_preview_lock(&directory)?.lock,
            LockState::InvalidOrUnavailable
        );
        assert_eq!(fs::read(&lock_path)?, b"not-json");
        fs::remove_file(&lock_path)?;
        std::os::unix::fs::symlink("missing", &lock_path)?;
        assert_eq!(
            inspect_preview_lock(&directory)?.lock,
            LockState::InvalidOrUnavailable
        );
        assert!(fs::symlink_metadata(&lock_path)?.file_type().is_symlink());
        fs::remove_file(&lock_path)?;
        let fifo = std::ffi::CString::new(lock_path.as_os_str().as_bytes())?;
        // SAFETY: fifo is a valid path inside this test's temporary directory.
        anyhow::ensure!(
            unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) } == 0,
            "create synthetic FIFO"
        );
        assert_eq!(
            inspect_preview_lock(&directory)?.lock,
            LockState::InvalidOrUnavailable
        );
        assert!(!fs::symlink_metadata(&lock_path)?.is_file());
        fs::remove_file(&lock_path)?;
        let mut lock = private_create_new(&lock_path)?;
        write!(
            lock,
            "{}",
            serde_json::json!({"pid":i32::MAX,"owner":uuid::Uuid::new_v4()})
        )?;
        drop(lock);
        let report = inspect_preview_lock(&directory)?;
        assert_eq!(report.pid, Some(i32::MAX as u32));
        assert_eq!(report.lock, LockState::PidNotFoundAtCheck);
        assert!(lock_path.exists());
        Ok(())
    }

    #[test]
    fn recovery_refuses_unproven_locks_and_preserves_them() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let directory = temp.path().join("preview");
        prepare_data_directory(&directory)?;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
        let directory = fs::canonicalize(directory)?;
        let lock = directory.join("instance.lock");
        let owner = uuid::Uuid::new_v4().to_string();
        let record = serde_json::json!({"pid":i32::MAX,"owner":owner,
            "runtime":crate::store::RUST_LOCK_RUNTIME,"agentProcessesPossible":false});
        for value in [
            serde_json::json!({"pid":i32::MAX,"owner":owner,"runtime":"rust-preview-v1"}),
            serde_json::json!({"pid":i32::MAX,"owner":owner,"runtime":crate::store::RUST_LOCK_RUNTIME,"agentProcessesPossible":true}),
            serde_json::json!({"pid":std::process::id(),"owner":owner,"runtime":crate::store::RUST_LOCK_RUNTIME,"agentProcessesPossible":false}),
            serde_json::json!({"pid":i32::MAX,"owner":owner,"runtime":crate::store::RUST_LOCK_RUNTIME,"agentProcessesPossible":false,"unknown":true}),
        ] {
            let bytes = serde_json::to_vec(&value)?;
            let mut file = private_create_new(&lock)?;
            file.write_all(&bytes)?;
            drop(file);
            assert!(recover_pre_agent_preview_lock(&directory).is_err());
            assert_eq!(fs::read(&lock)?, bytes);
            fs::remove_file(&lock)?;
        }
        let mut file = private_create_new(&lock)?;
        file.write_all(b"incomplete")?;
        drop(file);
        assert!(recover_pre_agent_preview_lock(&directory).is_err());
        assert_eq!(fs::read(&lock)?, b"incomplete");
        fs::remove_file(&lock)?;
        let mut file = private_create_new(&lock)?;
        serde_json::to_writer(&mut file, &record)?;
        drop(file);
        let original = fs::read(&lock)?;
        let guard = directory.join("instance.lock.recovery");
        let _guard = private_create_new(&guard)?;
        assert!(recover_pre_agent_preview_lock(&directory).is_err());
        assert_eq!(fs::read(&lock)?, original);
        assert!(guard.exists());
        drop(_guard);
        fs::remove_file(&guard)?;
        let incomplete = directory.join(crate::preview::INCOMPLETE_MIGRATION_NAME);
        let _incomplete = private_create_new(&incomplete)?;
        assert!(recover_pre_agent_preview_lock(&directory).is_err());
        assert_eq!(fs::read(&lock)?, original);
        assert!(incomplete.exists());
        drop(_incomplete);
        fs::remove_file(&incomplete)?;
        fs::remove_file(&lock)?;
        let foreign = directory.join("foreign");
        fs::write(&foreign, &original)?;
        std::os::unix::fs::symlink(&foreign, &lock)?;
        assert!(recover_pre_agent_preview_lock(&directory).is_err());
        assert!(fs::symlink_metadata(&lock)?.file_type().is_symlink());
        assert_eq!(fs::read(&foreign)?, original);
        fs::remove_file(&lock)?;
        fs::set_permissions(&foreign, fs::Permissions::from_mode(0o600))?;
        fs::hard_link(&foreign, &lock)?;
        assert!(recover_pre_agent_preview_lock(&directory).is_err());
        assert_eq!(fs::read(&foreign)?, original);
        assert!(lock.exists());
        Ok(())
    }

    #[test]
    fn recovery_keeps_both_locks_when_an_ancestor_is_replaced_after_validation() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = fs::canonicalize(temp.path())?;
        let selected_parent = root.join("selected");
        let replacement_parent = root.join("replacement");
        let moved_parent = root.join("moved");
        fs::create_dir(&selected_parent)?;
        fs::create_dir(&replacement_parent)?;
        let selected = selected_parent.join("preview");
        let replacement = replacement_parent.join("preview");
        prepare_data_directory(&selected)?;
        prepare_data_directory(&replacement)?;
        let mut original = private_create_new(&selected.join("instance.lock"))?;
        serde_json::to_writer(
            &mut original,
            &serde_json::json!({
                "pid": i32::MAX, "owner": uuid::Uuid::new_v4(),
                "runtime": crate::store::RUST_LOCK_RUNTIME, "agentProcessesPossible": false
            }),
        )?;
        drop(original);
        let original_bytes = fs::read(selected.join("instance.lock"))?;
        let mut other = private_create_new(&replacement.join("instance.lock"))?;
        other.write_all(b"unrelated lock")?;
        drop(other);

        let result = recover_pre_agent_preview_lock_inner(&selected, false, false, || {
            fs::rename(&selected_parent, &moved_parent)?;
            fs::rename(&replacement_parent, &selected_parent)?;
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(
            fs::read(moved_parent.join("preview/instance.lock"))?,
            original_bytes
        );
        assert_eq!(fs::read(selected.join("instance.lock"))?, b"unrelated lock");
        assert!(!moved_parent.join("preview/instance.lock.recovery").exists());
        Ok(())
    }

    #[tokio::test]
    async fn recovery_refuses_socket_and_serializes_competing_attempts() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let directory = temp.path().join("preview");
        prepare_data_directory(&directory)?;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
        let directory = fs::canonicalize(directory)?;
        let lock = directory.join("instance.lock");
        let mut file = private_create_new(&lock)?;
        serde_json::to_writer(
            &mut file,
            &serde_json::json!({"pid":i32::MAX,"owner":uuid::Uuid::new_v4(),
            "runtime":crate::store::RUST_LOCK_RUNTIME,"agentProcessesPossible":false}),
        )?;
        drop(file);
        let (listener, _incoming) = crate::instance_ipc::listen(&directory)?;
        assert!(recover_pre_agent_preview_lock(&directory).is_err());
        assert!(lock.exists());
        listener.close().await;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
        let threads = (0..2)
            .map(|_| {
                let barrier = barrier.clone();
                let directory = directory.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    recover_pre_agent_preview_lock(&directory).is_ok()
                })
            })
            .collect::<Vec<_>>();
        barrier.wait();
        let successes = threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .filter(|success| *success)
            .count();
        assert_eq!(successes, 1);
        assert!(!lock.exists());
        assert!(!directory.join("instance.lock.recovery").exists());
        let reopened = crate::store::Store::open(&directory)?;
        drop(reopened);
        Ok(())
    }

    #[test]
    fn recovery_removes_only_an_inactive_private_socket_with_a_pre_agent_lock() -> Result<()> {
        use std::os::unix::net::UnixListener;

        let temp = tempfile::tempdir()?;
        let directory = temp.path().join("preview");
        prepare_data_directory(&directory)?;
        let directory = fs::canonicalize(directory)?;
        let lock_path = directory.join("instance.lock");
        let socket_path = directory.join("desktop-preview.sock");
        let mut lock = private_create_new(&lock_path)?;
        serde_json::to_writer(
            &mut lock,
            &serde_json::json!({"pid":i32::MAX,"owner":uuid::Uuid::new_v4(),
                "runtime":crate::store::RUST_LOCK_RUNTIME,"agentProcessesPossible":false}),
        )?;
        drop(lock);
        let lock_bytes = fs::read(&lock_path)?;
        let listener = UnixListener::bind(&socket_path)?;
        fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))?;
        assert!(recover_pre_agent_preview_lock_and_stale_socket(&directory).is_err());
        assert_eq!(fs::read(&lock_path)?, lock_bytes);
        assert!(socket_path.exists());
        drop(listener);
        assert!(recover_pre_agent_preview_lock(&directory).is_err());
        assert!(socket_path.exists());
        recover_pre_agent_preview_lock_and_stale_socket(&directory)?;
        assert!(!lock_path.exists());
        assert!(!socket_path.exists());
        assert!(!directory.join("instance.lock.recovery").exists());
        let reopened = crate::store::Store::open(&directory)?;
        drop(reopened);
        Ok(())
    }

    #[test]
    fn recovery_refuses_replaced_or_unrecognized_sockets() -> Result<()> {
        use std::os::unix::net::UnixListener;

        let temp = tempfile::tempdir()?;
        let directory = temp.path().join("preview");
        prepare_data_directory(&directory)?;
        let directory = fs::canonicalize(directory)?;
        let lock_path = directory.join("instance.lock");
        let socket_path = directory.join("desktop-preview.sock");
        let mut lock = private_create_new(&lock_path)?;
        serde_json::to_writer(
            &mut lock,
            &serde_json::json!({"pid":i32::MAX,"owner":uuid::Uuid::new_v4(),
                "runtime":crate::store::RUST_LOCK_RUNTIME,"agentProcessesPossible":false}),
        )?;
        drop(lock);
        let lock_bytes = fs::read(&lock_path)?;

        fs::write(&socket_path, b"not a socket")?;
        assert!(recover_pre_agent_preview_lock_and_stale_socket(&directory).is_err());
        assert_eq!(fs::read(&socket_path)?, b"not a socket");
        fs::remove_file(&socket_path)?;
        let listener = UnixListener::bind(&socket_path)?;
        fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))?;
        drop(listener);
        let mut replacement = None;
        let result = recover_pre_agent_preview_lock_inner(&directory, true, false, || {
            fs::remove_file(&socket_path)?;
            let listener = UnixListener::bind(&socket_path)?;
            fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))?;
            replacement = Some(listener);
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(fs::read(&lock_path)?, lock_bytes);
        assert!(socket_path.exists());
        drop(replacement);
        Ok(())
    }

    #[test]
    fn supervised_recovery_requires_each_durable_receipt_to_be_finished() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let directory = temp.path().join("preview");
        prepare_data_directory(&directory)?;
        let directory = fs::canonicalize(directory)?;
        let owner = uuid::Uuid::new_v4().to_string();
        let mut journal = crate::launch_receipts::Journal::create(&directory, &owner)?;
        let mut receipt = journal.reserve()?;
        receipt.arm();
        drop(receipt);
        let lock_path = directory.join("instance.lock");
        let mut lock = private_create_new(&lock_path)?;
        serde_json::to_writer(
            &mut lock,
            &serde_json::json!({
                "pid": i32::MAX, "owner": owner,
                "runtime": crate::store::RUST_RECEIPT_LOCK_RUNTIME,
                "agentProcessesPossible": true
            }),
        )?;
        drop(lock);
        let before = fs::read(&lock_path)?;
        assert!(recover_supervised_preview_lock(&directory).is_err());
        assert_eq!(fs::read(&lock_path)?, before);

        let receipt_path = fs::read_dir(directory.join(format!(".acp-process-receipts-{owner}")))?
            .map(|entry| entry.unwrap())
            .find(|entry| entry.file_name() != "owner")
            .context("receipt missing")?
            .path();
        let mut receipt = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(receipt_path)?;
        crate::launch_receipts::confirm_finished(&mut receipt)?;
        drop(receipt);
        recover_supervised_preview_lock(&directory)?;
        assert!(!lock_path.exists());
        assert!(
            !directory
                .join(format!(".acp-process-receipts-{owner}"))
                .exists()
        );
        drop(crate::store::Store::open(&directory)?);
        Ok(())
    }

    #[test]
    fn supervised_recovery_preserves_unknown_or_missing_evidence() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let directory = temp.path().join("preview");
        prepare_data_directory(&directory)?;
        let directory = fs::canonicalize(directory)?;
        let owner = uuid::Uuid::new_v4().to_string();
        let journal = crate::launch_receipts::Journal::create(&directory, &owner)?;
        let lock_path = directory.join("instance.lock");
        let mut lock = private_create_new(&lock_path)?;
        serde_json::to_writer(
            &mut lock,
            &serde_json::json!({
                "pid": i32::MAX, "owner": owner,
                "runtime": crate::store::RUST_RECEIPT_LOCK_RUNTIME,
                "agentProcessesPossible": true
            }),
        )?;
        drop(lock);
        let before = fs::read(&lock_path)?;
        let journal_path = directory.join(format!(".acp-process-receipts-{owner}"));
        fs::write(journal_path.join("unrecognized"), b"preserve")?;
        assert!(recover_supervised_preview_lock(&directory).is_err());
        assert_eq!(fs::read(&lock_path)?, before);
        assert_eq!(fs::read(journal_path.join("unrecognized"))?, b"preserve");
        fs::remove_file(journal_path.join("unrecognized"))?;
        drop(journal);
        fs::remove_file(journal_path.join("owner"))?;
        assert!(recover_supervised_preview_lock(&directory).is_err());
        assert_eq!(fs::read(&lock_path)?, before);
        Ok(())
    }

    #[test]
    fn lock_transition_is_durable_and_changed_contents_are_not_removed() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let directory = temp.path().join("data");
        let mut store = crate::store::Store::open(&directory)?;
        let lock = directory.join("instance.lock");
        let initial: serde_json::Value = serde_json::from_slice(&fs::read(&lock)?)?;
        assert_eq!(initial["agentProcessesPossible"], false);
        store.mark_agent_processes_possible(false)?;
        let marked: serde_json::Value = serde_json::from_slice(&fs::read(&lock)?)?;
        assert_eq!(marked["agentProcessesPossible"], true);
        store.mark_agent_processes_possible(false)?;
        fs::write(&lock, b"changed while running")?;
        assert!(store.mark_agent_processes_possible(false).is_err());
        drop(store);
        assert_eq!(fs::read(&lock)?, b"changed while running");
        Ok(())
    }

    #[test]
    fn lock_transition_refuses_changed_pre_agent_contents() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let directory = temp.path().join("data");
        let mut store = crate::store::Store::open(&directory)?;
        let lock = directory.join("instance.lock");
        fs::write(&lock, b"changed before launch")?;
        assert!(store.mark_agent_processes_possible(false).is_err());
        drop(store);
        assert_eq!(fs::read(&lock)?, b"changed before launch");
        Ok(())
    }
}
