//! Marker shared by the isolated development launcher and migration preview.

pub const MARKER_NAME: &str = ".acp-local-ide-development";
pub const MARKER_CONTENT: &[u8] = b"acp-local-ide development data v1\n";
pub const INCOMPLETE_MIGRATION_NAME: &str = ".acp-local-ide-migration-incomplete";

use anyhow::Result;
#[cfg(not(windows))]
use anyhow::bail;
#[cfg(unix)]
use anyhow::{Context, ensure};
#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::io::{Read, Write};
use std::path::Path;

/// Prepare only a new or already marked development data directory.
#[cfg(unix)]
pub fn prepare_data_directory(path: &Path) -> Result<()> {
    prepare_data_directory_inner(path, || Ok(()), || Ok(()))
}

#[cfg(windows)]
pub fn prepare_data_directory(path: &Path) -> Result<()> {
    use crate::windows_preview::WindowsPreviewDirectory;
    match std::fs::symlink_metadata(path) {
        Ok(_) => WindowsPreviewDirectory::open_path(path).map(drop),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            WindowsPreviewDirectory::create_path(path).map(drop)
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(not(any(unix, windows)))]
pub fn prepare_data_directory(_path: &Path) -> Result<()> {
    bail!("private preview data directories are not implemented for this platform")
}

#[cfg(unix)]
fn prepare_data_directory_inner(
    path: &Path,
    after_parent_open: impl FnOnce() -> Result<()>,
    after_directory_open: impl FnOnce() -> Result<()>,
) -> Result<()> {
    use rustix::fs::{AtFlags, Dir, Mode, OFlags, fstat, mkdirat, openat, statat};
    use rustix::io::Errno;

    ensure!(path.is_absolute(), "preview data path must be absolute");
    let parent_path = path.parent().context("preview data parent is missing")?;
    let name = path.file_name().context("preview data name is missing")?;
    let canonical_parent = fs::canonicalize(parent_path).context("resolve preview data parent")?;
    let parent = crate::store::open_verified_data_path_ancestors(&canonical_parent, false)?;
    let parent_identity = fstat(&parent)?;
    after_parent_open()?;
    verify_path_identity(parent_path, &canonical_parent, &parent_identity, false)?;

    let created = match mkdirat(&parent, name, Mode::from_bits_truncate(0o700)) {
        Ok(()) => true,
        Err(Errno::EXIST) => false,
        Err(error) => return Err(error).context("create development data directory"),
    };
    let directory = openat(
        &parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .context("open development data directory")?;
    crate::store::verify_open_data_directory(&directory, true)?;
    let directory_identity = fstat(&directory)?;
    after_directory_open()?;
    let canonical_directory = canonical_parent.join(name);
    verify_path_identity(parent_path, &canonical_parent, &parent_identity, false)?;
    verify_path_identity(path, &canonical_directory, &directory_identity, true)?;

    match statat(
        &directory,
        INCOMPLETE_MIGRATION_NAME,
        AtFlags::SYMLINK_NOFOLLOW,
    ) {
        Ok(_) => bail!("development data directory contains an incomplete migration"),
        Err(Errno::NOENT) => {}
        Err(error) => return Err(error).context("inspect incomplete migration marker"),
    }
    match openat(
        &directory,
        MARKER_NAME,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => {
            let marker = fs::File::from(fd);
            verify_marker(&marker)?;
            let mut contents = Vec::new();
            marker.take(257).read_to_end(&mut contents)?;
            ensure!(
                contents == MARKER_CONTENT,
                "invalid development data marker"
            );
        }
        Err(Errno::NOENT) => {
            ensure!(
                created,
                "development preview requires a new directory or a completed preview directory"
            );
            let mut entries = Dir::read_from(&directory)?;
            while let Some(entry) = entries.read() {
                let entry = entry?;
                ensure!(
                    matches!(entry.file_name().to_bytes(), b"." | b".."),
                    "new development directory is not empty"
                );
            }
            let fd = openat(
                &directory,
                MARKER_NAME,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::from_bits_truncate(0o600),
            )?;
            let mut marker = fs::File::from(fd);
            verify_marker(&marker)?;
            marker.write_all(MARKER_CONTENT)?;
            marker.sync_all()?;
        }
        Err(error) => return Err(error).context("open development data marker"),
    }
    verify_path_identity(parent_path, &canonical_parent, &parent_identity, false)?;
    verify_path_identity(path, &canonical_directory, &directory_identity, true)?;
    Ok(())
}

#[cfg(unix)]
fn verify_marker(marker: &fs::File) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let metadata = marker.metadata()?;
    // SAFETY: geteuid has no preconditions.
    ensure!(
        metadata.is_file()
            && metadata.uid() == unsafe { libc::geteuid() }
            && metadata.nlink() == 1
            && metadata.mode() & 0o022 == 0,
        "invalid development data marker"
    );
    #[cfg(target_os = "macos")]
    crate::macos_acl::verify(marker, true)?;
    Ok(())
}

#[cfg(unix)]
fn verify_path_identity(
    path: &Path,
    canonical: &Path,
    expected: &rustix::fs::Stat,
    reject_leaf_symlink: bool,
) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let metadata = if reject_leaf_symlink {
        fs::symlink_metadata(path)?
    } else {
        fs::metadata(path)?
    };
    ensure!(
        metadata.is_dir()
            && (!reject_leaf_symlink || !metadata.file_type().is_symlink())
            && metadata.dev() == expected.st_dev as u64
            && metadata.ino() == expected.st_ino
            && fs::canonicalize(path)? == canonical,
        "preview data path changed during initialization"
    );
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    #[test]
    fn refuses_writable_ancestor_before_creating_anything() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let parent = temp.path().join("shared");
        fs::create_dir(&parent)?;
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o777))?;
        let data = parent.join("preview");
        assert!(prepare_data_directory(&data).is_err());
        assert!(!data.exists());
        Ok(())
    }

    #[test]
    fn refuses_shared_existing_directory_without_changing_it() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let data = temp.path().join("preview");
        fs::create_dir(&data)?;
        fs::set_permissions(&data, fs::Permissions::from_mode(0o755))?;
        fs::write(data.join(MARKER_NAME), MARKER_CONTENT)?;
        assert!(prepare_data_directory(&data).is_err());
        assert_eq!(fs::metadata(&data)?.mode() & 0o777, 0o755);
        assert_eq!(fs::read(data.join(MARKER_NAME))?, MARKER_CONTENT);
        Ok(())
    }

    #[test]
    fn refuses_hard_linked_marker_without_modifying_either_path() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let data = temp.path().join("preview");
        fs::create_dir(&data)?;
        fs::set_permissions(&data, fs::Permissions::from_mode(0o700))?;
        let outside = temp.path().join("outside");
        fs::write(&outside, MARKER_CONTENT)?;
        fs::hard_link(&outside, data.join(MARKER_NAME))?;
        assert!(prepare_data_directory(&data).is_err());
        assert_eq!(fs::read(&outside)?, MARKER_CONTENT);
        assert_eq!(fs::metadata(&outside)?.nlink(), 2);
        Ok(())
    }

    #[test]
    fn creates_private_directory_and_reuses_its_marker() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let data = temp.path().join("preview");
        prepare_data_directory(&data)?;
        assert_eq!(fs::metadata(&data)?.mode() & 0o077, 0);
        assert_eq!(fs::metadata(data.join(MARKER_NAME))?.mode() & 0o077, 0);
        prepare_data_directory(&data)?;
        Ok(())
    }

    #[test]
    fn refuses_replaced_parent_before_creating_a_directory() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let parent = temp.path().join("parent");
        let moved = temp.path().join("original-parent");
        fs::create_dir(&parent)?;
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o700))?;
        let data = parent.join("preview");
        let result = prepare_data_directory_inner(
            &data,
            || {
                fs::rename(&parent, &moved)?;
                fs::create_dir(&parent)?;
                fs::write(parent.join("untouched"), b"replacement")?;
                Ok(())
            },
            || Ok(()),
        );
        assert!(result.is_err());
        assert_eq!(fs::read(parent.join("untouched"))?, b"replacement");
        assert!(!data.exists());
        assert!(!moved.join("preview").exists());
        Ok(())
    }

    #[test]
    fn refuses_replaced_directory_before_creating_marker() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let data = temp.path().join("preview");
        let moved = temp.path().join("original-preview");
        let result = prepare_data_directory_inner(
            &data,
            || Ok(()),
            || {
                fs::rename(&data, &moved)?;
                fs::create_dir(&data)?;
                fs::write(data.join("untouched"), b"replacement")?;
                Ok(())
            },
        );
        assert!(result.is_err());
        assert_eq!(fs::read(data.join("untouched"))?, b"replacement");
        assert!(!data.join(MARKER_NAME).exists());
        assert!(!moved.join(MARKER_NAME).exists());
        Ok(())
    }

    #[test]
    fn rejects_leaf_and_marker_symlinks_but_accepts_a_resolved_parent() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let parent = temp.path().join("parent");
        fs::create_dir(&parent)?;
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o700))?;
        let alias = temp.path().join("alias");
        symlink(&parent, &alias)?;
        let data = alias.join("preview");
        prepare_data_directory(&data)?;
        let leaf_link = temp.path().join("leaf-link");
        symlink(parent.join("preview"), &leaf_link)?;
        assert!(prepare_data_directory(&leaf_link).is_err());
        let original = parent.join("preview").join(MARKER_NAME);
        let outside = temp.path().join("outside");
        fs::rename(&original, &outside)?;
        symlink(&outside, &original)?;
        assert!(prepare_data_directory(&data).is_err());
        assert_eq!(fs::read(outside)?, MARKER_CONTENT);
        Ok(())
    }

    #[test]
    fn rejects_fifo_marker_without_waiting_for_a_writer() -> Result<()> {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let temp = tempfile::tempdir()?;
        let data = temp.path().join("preview");
        fs::create_dir(&data)?;
        fs::set_permissions(&data, fs::Permissions::from_mode(0o700))?;
        let marker = data.join(MARKER_NAME);
        let name = CString::new(marker.as_os_str().as_bytes())?;
        // SAFETY: the CString is NUL-terminated and points to a valid path.
        ensure!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) } == 0);
        assert!(prepare_data_directory(&data).is_err());
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn refuses_marker_with_an_allow_acl_without_changing_it() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let data = temp.path().join("preview");
        prepare_data_directory(&data)?;
        let marker = data.join(MARKER_NAME);
        ensure!(
            std::process::Command::new("/bin/chmod")
                .args(["+a", "everyone allow readattr"])
                .arg(&marker)
                .status()?
                .success(),
            "could not create a synthetic ACL"
        );
        assert!(prepare_data_directory(&data).is_err());
        assert_eq!(fs::read(marker)?, MARKER_CONTENT);
        Ok(())
    }
}
