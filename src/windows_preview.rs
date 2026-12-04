//! Experimental marked Windows preview-directory initialization. Native ACL
//! behavior and the resulting application startup are unverified on Windows.

use crate::{
    preview::{INCOMPLETE_MIGRATION_NAME, MARKER_CONTENT, MARKER_NAME},
    windows_paths::{VerifiedDirectoryChain, VerifiedPrivateChild},
};
use anyhow::{Context, Result, ensure};
use std::{
    ffi::OsStr,
    io::{Read, Write},
    path::Path,
};

/// A private, marked child and its guarded ancestors. This is not a database
/// lock and does not by itself make a SQLite path or sidecars safe.
#[derive(Clone)]
pub struct WindowsPreviewDirectory {
    child: VerifiedPrivateChild,
}

impl WindowsPreviewDirectory {
    /// Open a marked preview by its absolute path, keeping its validated
    /// parent chain and the child handle alive for the caller.
    pub fn open_path(path: &Path) -> Result<Self> {
        ensure!(path.is_absolute(), "preview directory must be absolute");
        let parent_path = path.parent().context("preview parent is missing")?;
        let name = path.file_name().context("preview name is missing")?;
        let parent = VerifiedDirectoryChain::open(parent_path)?;
        let preview = Self::open_existing(&parent, name)?;
        ensure!(
            std::fs::canonicalize(path)? == preview.path(),
            "preview path changed during verification"
        );
        Ok(preview)
    }

    /// Create only a previously nonexistent marked preview, leaving any
    /// partial result in place if a later verification fails.
    pub fn create_path(path: &Path) -> Result<Self> {
        ensure!(path.is_absolute(), "preview directory must be absolute");
        let parent_path = path.parent().context("preview parent is missing")?;
        let name = path.file_name().context("preview name is missing")?;
        let parent = VerifiedDirectoryChain::open(parent_path)?;
        let preview = Self::create(&parent, name)?;
        ensure!(
            std::fs::canonicalize(path)? == preview.path(),
            "preview path changed during creation"
        );
        Ok(preview)
    }

    /// Exclusively create a new child and its marker. Any failure after the
    /// directory is created leaves the partial result for inspection; it is
    /// never automatically removed or retried.
    pub fn create(parent: &VerifiedDirectoryChain, name: &OsStr) -> Result<Self> {
        let child = parent.create_private_child(name)?;
        let preview = Self { child };
        preview.child.revalidate()?;
        ensure!(
            std::fs::read_dir(preview.path())?.next().is_none(),
            "new preview directory is not empty"
        );
        {
            let marker = preview.child.create_private_file(OsStr::new(MARKER_NAME))?;
            let mut output = marker.handle();
            output.write_all(MARKER_CONTENT)?;
            output.sync_all()?;
        }
        preview
            .check_marker()
            .context("new preview marker could not be verified; inspect before retrying")?;
        Ok(preview)
    }

    /// Open only an existing private, completely marked child.
    pub fn open_existing(parent: &VerifiedDirectoryChain, name: &OsStr) -> Result<Self> {
        let child = parent.open_private_child(name)?;
        let preview = Self { child };
        preview.check_marker()?;
        Ok(preview)
    }

    pub(crate) fn check_marker(&self) -> Result<()> {
        self.child.revalidate()?;
        let incomplete = self.path().join(INCOMPLETE_MIGRATION_NAME);
        match std::fs::symlink_metadata(incomplete) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => anyhow::bail!("preview data directory contains an incomplete migration"),
            Err(error) => return Err(error).context("inspect incomplete migration marker"),
        }
        let marker = self.child.open_private_file(OsStr::new(MARKER_NAME), 256)?;
        let mut bytes = Vec::new();
        marker.handle().take(257).read_to_end(&mut bytes)?;
        ensure!(
            bytes == MARKER_CONTENT,
            "invalid development preview marker"
        );
        self.child.revalidate()?;
        Ok(())
    }

    pub fn path(&self) -> &Path {
        self.child.canonical_path()
    }
    pub fn child(&self) -> &VerifiedPrivateChild {
        &self.child
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_marker_is_exclusive_and_invalid_existing_state_is_preserved() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let parent = VerifiedDirectoryChain::open(temp.path())?;
        let preview = WindowsPreviewDirectory::create(&parent, OsStr::new("preview"))?;
        assert_eq!(
            std::fs::read(preview.path().join(MARKER_NAME))?,
            MARKER_CONTENT
        );
        assert!(WindowsPreviewDirectory::create(&parent, OsStr::new("preview")).is_err());
        let reopened = WindowsPreviewDirectory::open_existing(&parent, OsStr::new("preview"))?;
        assert_eq!(reopened.path(), preview.path());
        drop(reopened);
        std::fs::write(preview.path().join(MARKER_NAME), b"changed")?;
        assert!(WindowsPreviewDirectory::open_existing(&parent, OsStr::new("preview")).is_err());
        assert_eq!(std::fs::read(preview.path().join(MARKER_NAME))?, b"changed");
        Ok(())
    }
}
