//! Durable evidence for managed ACP and CLI-probe process groups.
//!
//! A pending receipt is synchronized before a helper can start. Only the
//! trusted helper can mark it finished after confirming its original process
//! group has drained. Missing, changed, or pending evidence fails closed.

use anyhow::Result;
#[cfg(unix)]
use anyhow::{Context, ensure};
#[cfg(unix)]
use std::io::Read;
use std::{
    fs::File,
    io::{Seek, SeekFrom, Write},
};

#[cfg(unix)]
const PENDING: &[u8] = b"pending\n";
#[cfg(not(windows))]
const FINISHED: &[u8] = b"original-group-stopped\n";
#[cfg(windows)]
const FINISHED: &[u8] = b"windows-job-stopped\n";

pub(crate) struct Receipt {
    file: File,
    armed: bool,
    #[cfg(windows)]
    path: std::path::PathBuf,
}

impl Receipt {
    #[cfg(windows)]
    pub(crate) fn for_windows(file: File, path: std::path::PathBuf) -> Self {
        Self {
            file,
            armed: false,
            path,
        }
    }

    #[cfg(windows)]
    pub(crate) fn windows_path(&self) -> &std::path::Path {
        &self.path
    }
    /// Set before calling spawn: even a panic or interrupted spawn must leave
    /// pending evidence unless the caller knows no child was created.
    pub(crate) fn arm(&mut self) {
        self.armed = true;
    }

    pub(crate) fn confirm_unstarted(&mut self) -> Result<()> {
        finish(&mut self.file)
    }

    #[cfg(unix)]
    pub(crate) fn raw_fd(&self) -> std::os::fd::RawFd {
        use std::os::fd::AsRawFd;
        self.file.as_raw_fd()
    }
}

impl Drop for Receipt {
    fn drop(&mut self) {
        if !self.armed {
            // No spawn was attempted. Failure leaves the receipt pending and
            // therefore blocks later recovery instead of guessing.
            let _ = finish(&mut self.file);
        }
    }
}

fn finish(file: &mut File) -> Result<()> {
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(FINISHED)?;
    file.sync_all()?;
    Ok(())
}

#[cfg(unix)]
pub(crate) fn verify_pending(file: &mut File) -> Result<()> {
    verify_private_file(file)?;
    file.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    (&mut *file).take(129).read_to_end(&mut bytes)?;
    ensure!(bytes == PENDING, "invalid pending process receipt");
    verify_private_file(file)?;
    Ok(())
}

#[cfg(unix)]
pub(crate) fn confirm_finished(file: &mut File) -> Result<()> {
    verify_pending(file)?;
    finish(file)?;
    verify_private_file(file)
}

#[cfg(unix)]
fn verify_private_file(file: &File) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata()?;
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    ensure!(
        metadata.is_file()
            && metadata.uid() == uid
            && metadata.nlink() == 1
            && metadata.mode() & 0o077 == 0
            && metadata.len() <= 128,
        "invalid process receipt file"
    );
    #[cfg(target_os = "macos")]
    crate::macos_acl::verify(file, true)?;
    Ok(())
}

#[cfg(unix)]
pub(crate) struct Journal {
    directory: std::path::PathBuf,
    handle: File,
    identity: (u64, u64),
    owner: String,
    count: usize,
}

#[cfg(unix)]
impl Journal {
    fn name(owner: &str) -> Result<String> {
        let parsed = uuid::Uuid::parse_str(owner).context("invalid receipt owner")?;
        ensure!(parsed.to_string() == owner, "noncanonical receipt owner");
        Ok(format!(".acp-process-receipts-{owner}"))
    }

    pub(crate) fn create(directory: &std::path::Path, owner: &str) -> Result<Self> {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        let path = directory.join(Self::name(owner)?);
        let parent = File::open(directory)?;
        crate::store::verify_open_data_directory(&parent, true)?;
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700).create(&path)?;
        let handle = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&path)?;
        crate::store::verify_open_data_directory(&handle, true)?;
        use std::os::unix::fs::MetadataExt;
        let metadata = handle.metadata()?;
        let journal = Self {
            directory: path,
            handle,
            identity: (metadata.dev(), metadata.ino()),
            owner: owner.to_owned(),
            count: 0,
        };
        journal.verify_directory()?;
        let mut marker = journal.create_file("owner")?;
        marker.write_all(owner.as_bytes())?;
        marker.write_all(b"\n")?;
        marker.sync_all()?;
        journal.handle.sync_all()?;
        parent.sync_all()?;
        journal.verify_directory()?;
        Ok(journal)
    }

    pub(crate) fn open(directory: &std::path::Path, owner: &str) -> Result<Self> {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let path = directory.join(Self::name(owner)?);
        let handle = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&path)?;
        crate::store::verify_open_data_directory(&handle, true)?;
        let metadata = handle.metadata()?;
        let journal = Self {
            directory: path,
            handle,
            identity: (metadata.dev(), metadata.ino()),
            owner: owner.to_owned(),
            count: 0,
        };
        journal.verify_directory()?;
        Ok(journal)
    }

    fn verify_directory(&self) -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        crate::store::verify_open_data_directory(&self.handle, true)?;
        let visible = std::fs::symlink_metadata(&self.directory)?;
        ensure!(
            visible.is_dir()
                && !visible.file_type().is_symlink()
                && (visible.dev(), visible.ino()) == self.identity,
            "process receipt directory changed"
        );
        Ok(())
    }

    fn create_file(&self, name: &str) -> Result<File> {
        use rustix::fs::{Mode, OFlags, openat};
        let fd = openat(
            &self.handle,
            name,
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?;
        let file = File::from(fd);
        verify_private_file(&file)?;
        Ok(file)
    }

    pub(crate) fn reserve(&mut self) -> Result<Receipt> {
        ensure!(self.count < 10_000, "too many process receipts in this run");
        self.verify_directory()?;
        let name = uuid::Uuid::new_v4().to_string();
        let mut file = self.create_file(&name)?;
        file.write_all(PENDING)?;
        file.sync_all()?;
        self.handle.sync_all()?;
        self.verify_directory()?;
        self.count += 1;
        Ok(Receipt { file, armed: false })
    }

    /// Once the application PID is absent, no new receipt can be reserved.
    /// A helper may still finish a receipt; partial evidence remains pending.
    pub(crate) fn verify_finished(&self) -> Result<Vec<String>> {
        use std::os::unix::fs::OpenOptionsExt;
        self.verify_directory()?;
        let mut names = Vec::new();
        let mut marker_found = false;
        for item in std::fs::read_dir(&self.directory)? {
            ensure!(names.len() < 10_001, "too many process receipts");
            let item = item?;
            let name = item
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("invalid receipt name"))?;
            let expected = if name == "owner" {
                ensure!(!marker_found, "duplicate receipt marker");
                marker_found = true;
                format!("{}\n", self.owner).into_bytes()
            } else {
                let parsed = uuid::Uuid::parse_str(&name).context("invalid receipt name")?;
                ensure!(parsed.to_string() == name, "invalid receipt name");
                FINISHED.to_vec()
            };
            let mut file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
                .open(item.path())?;
            verify_private_file(&file)?;
            let mut bytes = Vec::new();
            (&mut file).take(129).read_to_end(&mut bytes)?;
            ensure!(bytes == expected, "process termination is not confirmed");
            verify_private_file(&file)?;
            names.push(name);
        }
        ensure!(marker_found, "process receipt marker missing");
        self.verify_directory()?;
        Ok(names)
    }

    pub(crate) fn remove_finished(&self) -> Result<()> {
        use rustix::fs::{AtFlags, unlinkat};
        let names = self.verify_finished()?;
        for name in names {
            unlinkat(&self.handle, name.as_str(), AtFlags::empty())?;
        }
        self.verify_directory()?;
        std::fs::remove_dir(&self.directory)?;
        Ok(())
    }
}
