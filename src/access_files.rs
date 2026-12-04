//! Small security files under the locked, private Store directory.
//! They are kept out of conversation exports and database backups.

use crate::store::Store;
use anyhow::{Context, Result, ensure};
use std::fs;
use std::io::{Read, Write};

const MAX_BYTES: u64 = 16 * 1024;

pub(crate) fn read(store: &Store, name: &str) -> Result<Option<Vec<u8>>> {
    let path = store.data_directory().join(name);
    match fs::symlink_metadata(&path) {
        Ok(metadata) => ensure!(
            metadata.is_file() && metadata.len() <= MAX_BYTES,
            "invalid security file"
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("inspect security file"),
    }
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)?;
        let metadata = file.metadata()?;
        // SAFETY: geteuid has no preconditions.
        ensure!(
            metadata.is_file()
                && metadata.uid() == unsafe { libc::geteuid() }
                && metadata.nlink() == 1
                && metadata.mode() & 0o077 == 0,
            "security file must be private to the current user"
        );
        #[cfg(target_os = "macos")]
        crate::macos_acl::verify(&file, true)?;
        file
    };
    #[cfg(windows)]
    let file = store.open_private_security_file(name, MAX_BYTES)?;
    #[cfg(not(any(unix, windows)))]
    let file = fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= MAX_BYTES, "invalid security file");
    Ok(Some(bytes))
}

pub(crate) fn write(store: &Store, name: &str, bytes: &[u8]) -> Result<()> {
    ensure!(
        bytes.len() as u64 <= MAX_BYTES,
        "invalid security file size"
    );
    // The store owns this directory and keeps the instance lock while the
    // temporary file is written, synced, and moved into place.
    let mut staged = tempfile::NamedTempFile::new_in(store.data_directory())?;
    #[cfg(windows)]
    crate::windows_acl::verify_private_file(staged.as_file())?;
    #[cfg(target_os = "macos")]
    crate::macos_acl::verify(staged.as_file(), true)?;
    staged.write_all(bytes)?;
    staged.as_file().sync_all()?;
    staged
        .persist(store.data_directory().join(name))
        .map_err(|error| error.error)
        .context("commit security file")?;
    #[cfg(unix)]
    fs::File::open(store.data_directory())?.sync_all()?;
    Ok(())
}
