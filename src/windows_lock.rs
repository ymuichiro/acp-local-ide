//! Conservative lock for a marked Windows development-preview store.

use crate::{
    store::{RUST_LOCK_RUNTIME, RUST_RECEIPT_LOCK_RUNTIME},
    windows_paths::{VerifiedPrivateChild, VerifiedPrivateFile},
    windows_preview::WindowsPreviewDirectory,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsStr,
    io::{Read, Seek, SeekFrom, Write},
};
use uuid::Uuid;

const LOCK_NAME: &str = "instance.lock";
const MAX_LOCK: u64 = 1024;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Record<'a> {
    pid: u32,
    owner: &'a str,
    runtime: &'a str,
    agent_processes_possible: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RecoveryRecord {
    pid: u32,
    owner: String,
    runtime: String,
    agent_processes_possible: bool,
}

pub(crate) fn ensure_process_absent(pid: u32) -> Result<()> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{
        Foundation::{ERROR_INVALID_PARAMETER, WAIT_OBJECT_0},
        System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
    };
    ensure!(pid > 4, "invalid lock owner PID");
    // SAFETY: the handle is used only to inspect the recorded process.
    let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if process.is_null() {
        ensure!(
            std::io::Error::last_os_error().raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32),
            "lock owner status cannot be confirmed"
        );
    } else {
        // SAFETY: OpenProcess returned an owned process handle.
        let process = unsafe { OwnedHandle::from_raw_handle(process.cast()) };
        // SAFETY: process is live; zero waits without blocking.
        ensure!(
            unsafe { WaitForSingleObject(process.as_raw_handle().cast(), 0) } == WAIT_OBJECT_0,
            "lock owner is running or cannot be checked"
        );
    }
    Ok(())
}

/// A started agent retains the lock until its supervisor confirms cleanup.
pub struct WindowsInstanceLock {
    file: VerifiedPrivateFile,
    owner: String,
    agent_processes_possible: bool,
    runtime: &'static str,
    preserve: bool,
    cleanup_confirmed: bool,
}

impl WindowsInstanceLock {
    /// Recover only an inactive v2 lock that says no agent or probe started.
    /// A running, inaccessible, malformed or changed owner is retained.
    pub fn recover_pre_agent(preview: &WindowsPreviewDirectory) -> Result<()> {
        Self::recover(preview, false)
    }

    /// Recover only when the owner is gone and every managed Job Object
    /// receipt records confirmed termination. Unknown evidence fails closed.
    pub fn recover_supervised(preview: &WindowsPreviewDirectory) -> Result<()> {
        Self::recover(preview, true)
    }

    fn recover(preview: &WindowsPreviewDirectory, supervised: bool) -> Result<()> {
        preview.check_marker()?;
        let file = preview
            .child()
            .open_deletable_private_file(OsStr::new(LOCK_NAME), MAX_LOCK)?;
        let read_record = || -> Result<Vec<u8>> {
            file.revalidate(MAX_LOCK)?;
            let mut input = file.handle();
            input.seek(SeekFrom::Start(0))?;
            let mut bytes = Vec::new();
            input.take(MAX_LOCK + 1).read_to_end(&mut bytes)?;
            ensure!(bytes.len() <= MAX_LOCK as usize, "lock is too large");
            Ok(bytes)
        };
        let bytes = read_record()?;
        let record: RecoveryRecord = serde_json::from_slice(&bytes)?;
        ensure!(
            record.pid > 4
                && if supervised {
                    record.runtime == RUST_RECEIPT_LOCK_RUNTIME && record.agent_processes_possible
                } else {
                    record.runtime == RUST_LOCK_RUNTIME && !record.agent_processes_possible
                },
            "lock does not match the selected recovery mode"
        );
        ensure!(
            Uuid::parse_str(&record.owner)?.to_string() == record.owner,
            "invalid lock owner"
        );
        ensure_process_absent(record.pid)?;
        if supervised {
            crate::windows_receipts::all_finished(preview, &record.owner)?;
        }
        preview.check_marker()?;
        ensure!(read_record()? == bytes, "lock changed during recovery");
        file.delete_after_close()?;
        Ok(())
    }

    /// Create a new lock exclusively. A partial file is retained on failure.
    pub fn acquire(preview: &WindowsPreviewDirectory) -> Result<Self> {
        Self::acquire_child(preview.child())
    }

    fn acquire_child(directory: &VerifiedPrivateChild) -> Result<Self> {
        let file = directory
            .create_deletable_private_file(OsStr::new(LOCK_NAME))
            .context("preview directory is locked or lock cannot be created safely")?;
        let mut lock = Self {
            file,
            owner: Uuid::new_v4().to_string(),
            agent_processes_possible: false,
            runtime: RUST_LOCK_RUNTIME,
            preserve: true,
            cleanup_confirmed: false,
        };
        lock.write_record()?;
        lock.verify()?;
        lock.preserve = false;
        Ok(lock)
    }

    fn record(&self) -> Result<Vec<u8>> {
        let mut bytes = serde_json::to_vec(&Record {
            pid: std::process::id(),
            owner: &self.owner,
            runtime: self.runtime,
            agent_processes_possible: self.agent_processes_possible,
        })?;
        bytes.push(b'\n');
        ensure!(bytes.len() <= MAX_LOCK as usize, "lock record is too large");
        Ok(bytes)
    }

    fn write_record(&mut self) -> Result<()> {
        let bytes = self.record()?;
        let mut file = self.file.handle();
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        Ok(())
    }

    pub(crate) fn verify(&self) -> Result<()> {
        self.file.revalidate(MAX_LOCK)?;
        let mut file = self.file.handle();
        file.seek(SeekFrom::Start(0))?;
        let mut bytes = Vec::new();
        (&mut file).take(MAX_LOCK + 1).read_to_end(&mut bytes)?;
        ensure!(bytes == self.record()?, "lock record changed");
        self.file.revalidate(MAX_LOCK)?;
        Ok(())
    }

    pub(crate) fn matches_directory(&self, directory: &std::fs::File) -> Result<bool> {
        Ok(crate::windows_paths::identity(self.file.directory())?
            == crate::windows_paths::identity(directory)?)
    }

    /// Record an unmanaged transition; abandoned v2 locks remain retained.
    pub fn mark_agent_processes_possible(&mut self) -> Result<()> {
        self.preserve = true;
        self.verify()?;
        if !self.agent_processes_possible {
            self.agent_processes_possible = true;
            self.write_record()?;
            self.verify()?;
        }
        Ok(())
    }

    pub(crate) fn owner(&self) -> &str {
        &self.owner
    }

    pub(crate) fn mark_managed(&mut self) -> Result<()> {
        self.preserve = true;
        self.verify()?;
        if !self.agent_processes_possible {
            self.agent_processes_possible = true;
            self.runtime = RUST_RECEIPT_LOCK_RUNTIME;
            self.write_record()?;
            self.verify()?;
        } else {
            ensure!(
                self.runtime == RUST_RECEIPT_LOCK_RUNTIME,
                "unmanaged process was previously allowed"
            );
        }
        Ok(())
    }

    pub(crate) fn confirm_clean_shutdown(&mut self) -> Result<()> {
        self.verify()?;
        self.cleanup_confirmed = true;
        self.preserve = false;
        Ok(())
    }
}

impl Drop for WindowsInstanceLock {
    fn drop(&mut self) {
        if !self.preserve
            && (!self.agent_processes_possible || self.cleanup_confirmed)
            && self.verify().is_ok()
        {
            // Mark this same open handle for deletion; do not re-open a name
            // and delete an entry that might have been replaced.
            let _ = self.file.delete_after_close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows_paths::VerifiedDirectoryChain;

    #[test]
    fn lock_is_exclusive_and_retained_after_agent_transition() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let parent = VerifiedDirectoryChain::open(temp.path())?;
        let preview = WindowsPreviewDirectory::create(&parent, OsStr::new("preview"))?;
        let lock = WindowsInstanceLock::acquire(&preview)?;
        assert!(WindowsInstanceLock::acquire(&preview).is_err());
        drop(lock);
        assert!(!preview.path().join(LOCK_NAME).exists());
        let mut lock = WindowsInstanceLock::acquire(&preview)?;
        lock.mark_agent_processes_possible()?;
        let bytes = std::fs::read(preview.path().join(LOCK_NAME))?;
        let record: serde_json::Value = serde_json::from_slice(&bytes)?;
        assert_eq!(record["agentProcessesPossible"], true);
        drop(lock);
        assert_eq!(std::fs::read(preview.path().join(LOCK_NAME))?, bytes);
        assert!(WindowsInstanceLock::acquire(&preview).is_err());
        Ok(())
    }

    #[test]
    fn changed_lock_record_is_never_removed() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let parent = VerifiedDirectoryChain::open(temp.path())?;
        let preview = WindowsPreviewDirectory::create(&parent, OsStr::new("preview"))?;
        let lock = WindowsInstanceLock::acquire(&preview)?;
        std::fs::write(preview.path().join(LOCK_NAME), b"changed")?;
        drop(lock);
        assert_eq!(std::fs::read(preview.path().join(LOCK_NAME))?, b"changed");
        Ok(())
    }
}
