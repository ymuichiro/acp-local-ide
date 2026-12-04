//! Durable stop receipts for Windows preview Job Object helpers. A pending,
//! missing, changed, or unexpected record prevents automatic lock recovery.

use crate::{
    launch_receipts::Receipt,
    windows_paths::{VerifiedDirectoryChain, VerifiedPrivateChild, VerifiedPrivateFile},
    windows_preview::WindowsPreviewDirectory,
};
use anyhow::{Context, Result, ensure};
use std::{
    ffi::OsStr,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

const PENDING: &[u8] = b"pending\n";
const FINISHED: &[u8] = b"windows-job-stopped\n";
const MAX_RECORD: u64 = 128;

fn canonical_uuid(value: &str) -> bool {
    uuid::Uuid::parse_str(value).is_ok_and(|id| id.to_string() == value)
}
fn journal_name(owner: &str) -> Result<String> {
    ensure!(canonical_uuid(owner), "invalid receipt owner");
    Ok(format!(".acp-process-receipts-{owner}"))
}
fn read(file: &VerifiedPrivateFile) -> Result<Vec<u8>> {
    file.revalidate(MAX_RECORD)?;
    let mut input = file.handle();
    input.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    input.take(MAX_RECORD + 1).read_to_end(&mut bytes)?;
    file.revalidate(MAX_RECORD)?;
    Ok(bytes)
}
fn owner_count(directory: &VerifiedPrivateChild, owner: &str) -> Result<usize> {
    let marker = directory.open_private_file(OsStr::new("owner"), MAX_RECORD)?;
    let bytes = read(&marker)?;
    let text = std::str::from_utf8(&bytes)?;
    let mut parts = text.split('\n');
    ensure!(parts.next() == Some(owner), "receipt journal owner changed");
    let raw = parts.next().context("receipt count is missing")?;
    let count: usize = raw.parse()?;
    ensure!(
        count <= 4096
            && raw == count.to_string()
            && parts.next() == Some("")
            && parts.next().is_none(),
        "invalid receipt count"
    );
    Ok(count)
}

pub(crate) struct Journal {
    directory: VerifiedPrivateChild,
    owner: String,
}

impl Journal {
    pub(crate) fn create(preview: &WindowsPreviewDirectory, owner: &str) -> Result<Self> {
        let parent = VerifiedDirectoryChain::open(preview.path())?;
        let name = journal_name(owner)?;
        let directory = parent.create_private_child(OsStr::new(&name))?;
        let marker = directory.create_private_file(OsStr::new("owner"))?;
        let mut output = marker.handle();
        output.write_all(format!("{owner}\n0\n").as_bytes())?;
        output.sync_all()?;
        drop(marker);
        ensure!(owner_count(&directory, owner)? == 0, "new journal changed");
        Ok(Self {
            directory,
            owner: owner.to_owned(),
        })
    }

    pub(crate) fn reserve(&mut self) -> Result<Receipt> {
        let previous = owner_count(&self.directory, &self.owner)?;
        ensure!(previous < 4096, "process receipt limit reached");
        let next = previous + 1;
        let marker = self
            .directory
            .open_writable_private_file(OsStr::new("owner"), MAX_RECORD)?;
        let mut output = marker.handle();
        output.set_len(0)?;
        output.seek(SeekFrom::Start(0))?;
        output.write_all(format!("{}\n{next}\n", self.owner).as_bytes())?;
        output.sync_all()?;
        drop(marker);
        ensure!(
            owner_count(&self.directory, &self.owner)? == next,
            "receipt count changed"
        );
        let name = format!("receipt-{next:08}");
        let file = self.directory.create_private_file(OsStr::new(&name))?;
        let mut output = file.handle();
        output.write_all(PENDING)?;
        output.sync_all()?;
        ensure!(read(&file)? == PENDING, "new process receipt changed");
        let retained = file.handle().try_clone()?;
        Ok(Receipt::for_windows(
            retained,
            self.directory.canonical_path().join(name),
        ))
    }

    pub(crate) fn all_finished(&self) -> Result<()> {
        check_finished(&self.directory, &self.owner)
    }
}

fn check_finished(directory: &VerifiedPrivateChild, owner: &str) -> Result<()> {
    let expected = owner_count(directory, owner)?;
    let mut entries = 0usize;
    for entry in std::fs::read_dir(directory.canonical_path())? {
        let name = entry?.file_name();
        if name == OsStr::new("owner") {
            continue;
        }
        entries += 1;
        ensure!(entries <= 4096, "too many process receipts");
        let name = name.to_str().context("invalid receipt name")?;
        let number: usize = name
            .strip_prefix("receipt-")
            .context("unexpected receipt entry")?
            .parse()?;
        ensure!(
            number > 0 && number <= expected && name == format!("receipt-{number:08}"),
            "unexpected receipt entry"
        );
        let receipt = directory.open_private_file(OsStr::new(name), MAX_RECORD)?;
        ensure!(read(&receipt)? == FINISHED, "process stop is not confirmed");
    }
    ensure!(
        entries == expected && owner_count(directory, owner)? == expected,
        "a process receipt is missing or changed"
    );
    directory.revalidate()?;
    Ok(())
}

pub(crate) fn all_finished(preview: &WindowsPreviewDirectory, owner: &str) -> Result<()> {
    let parent = VerifiedDirectoryChain::open(preview.path())?;
    let directory = parent.open_private_child(OsStr::new(&journal_name(owner)?))?;
    check_finished(&directory, owner)
}

pub(crate) fn completed_journal_name(
    preview: &WindowsPreviewDirectory,
    name: &OsStr,
) -> Result<()> {
    let text = name.to_str().context("invalid journal name")?;
    let owner = text
        .strip_prefix(".acp-process-receipts-")
        .context("invalid journal name")?;
    all_finished(preview, owner)
}

pub(crate) struct PendingReceipt {
    file: VerifiedPrivateFile,
}
impl PendingReceipt {
    pub(crate) fn finish(self) -> Result<()> {
        ensure!(read(&self.file)? == PENDING, "pending receipt changed");
        let mut output = self.file.handle();
        output.set_len(0)?;
        output.seek(SeekFrom::Start(0))?;
        output.write_all(FINISHED)?;
        output.sync_all()?;
        ensure!(read(&self.file)? == FINISHED, "finished receipt changed");
        Ok(())
    }
}

pub(crate) fn open_pending(path: &Path) -> Result<PendingReceipt> {
    ensure!(path.is_absolute(), "receipt path must be absolute");
    let name = path
        .file_name()
        .and_then(OsStr::to_str)
        .context("invalid receipt name")?;
    let number: usize = name
        .strip_prefix("receipt-")
        .context("invalid receipt name")?
        .parse()?;
    ensure!(
        number > 0 && number <= 4096 && name == format!("receipt-{number:08}"),
        "invalid receipt name"
    );
    let journal_path: PathBuf = path.parent().context("receipt journal missing")?.to_owned();
    let journal = journal_path
        .file_name()
        .and_then(OsStr::to_str)
        .context("invalid journal name")?;
    let owner = journal
        .strip_prefix(".acp-process-receipts-")
        .context("invalid journal owner")?;
    ensure!(canonical_uuid(owner), "invalid journal owner");
    let preview_path = journal_path.parent().context("preview parent missing")?;
    let preview = WindowsPreviewDirectory::open_path(preview_path)?;
    let parent = VerifiedDirectoryChain::open(preview.path())?;
    let directory = parent.open_private_child(OsStr::new(journal))?;
    ensure!(
        owner_count(&directory, owner)? >= number,
        "receipt is not registered"
    );
    let file = directory.open_writable_private_file(OsStr::new(name), MAX_RECORD)?;
    ensure!(read(&file)? == PENDING, "receipt is not pending");
    Ok(PendingReceipt { file })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_and_missing_receipts_never_confirm_cleanup() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let preview = WindowsPreviewDirectory::create_path(&temp.path().join("preview"))?;
        let owner = uuid::Uuid::new_v4().to_string();
        let mut journal = Journal::create(&preview, &owner)?;
        let mut receipt = journal.reserve()?;
        let path = receipt.windows_path().to_owned();
        receipt.arm();
        assert!(journal.all_finished().is_err());
        open_pending(&path)?.finish()?;
        drop(receipt);
        journal.all_finished()?;
        std::fs::remove_file(path)?;
        assert!(journal.all_finished().is_err());
        Ok(())
    }
}
