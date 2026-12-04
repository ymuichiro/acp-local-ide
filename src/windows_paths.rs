//! Experimental Windows ancestor-chain verification and private child
//! creation. The native Windows behavior remains unverified.

use anyhow::{Context, Result, bail, ensure};
use std::{
    ffi::OsStr,
    fs::{File, OpenOptions},
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Component, Path, PathBuf, Prefix},
    ptr,
    sync::Arc,
};
use windows_sys::Win32::{
    Foundation::{GENERIC_READ, GENERIC_WRITE},
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CreateDirectoryW, DELETE, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FileDispositionInfo, GetDriveTypeW,
        GetFileInformationByHandle, GetVolumeInformationByHandleW, READ_CONTROL,
        SECURITY_IDENTIFICATION, SetFileInformationByHandle,
    },
    System::{
        SystemServices::FILE_PERSISTENT_ACLS,
        WindowsProgramming::{DRIVE_FIXED, DRIVE_REMOVABLE},
    },
};

/// Keep all checked directory handles alive while their canonical path is used.
/// This does not prevent every mount, ACL, existing-handle, or same-user race.
#[derive(Clone)]
pub struct VerifiedDirectoryChain {
    canonical: PathBuf,
    handles: Arc<Vec<File>>,
    user: Vec<u8>,
}

/// A verified child and all of its ancestor handles remain open together.
#[derive(Clone)]
pub struct VerifiedPrivateChild {
    parent: VerifiedDirectoryChain,
    canonical: PathBuf,
    handle: Arc<File>,
}

/// Keep the private directory and its ancestor guard alive while using a file.
pub struct VerifiedPrivateFile {
    directory: Arc<File>,
    parent: VerifiedDirectoryChain,
    directory_path: PathBuf,
    canonical: PathBuf,
    handle: File,
}

fn open_directory(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .access_mode(READ_CONTROL)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .security_qos_flags(SECURITY_IDENTIFICATION)
        .open(path)?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_dir() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "directory reparse point or non-directory is unsupported"
    );
    Ok(file)
}

pub(crate) fn file_information(file: &File) -> Result<BY_HANDLE_FILE_INFORMATION> {
    let mut information = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // SAFETY: file owns a valid handle and information is a writable output.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle().cast(), information.as_mut_ptr()) }
        == 0
    {
        return Err(std::io::Error::last_os_error()).context("read directory identity");
    }
    // SAFETY: the successful Windows call initialized the structure.
    Ok(unsafe { information.assume_init() })
}

pub(crate) fn identity(file: &File) -> Result<(u32, u64)> {
    let information = file_information(file)?;
    let index =
        (u64::from(information.nFileIndexHigh) << 32) | u64::from(information.nFileIndexLow);
    ensure!(index != 0, "directory identity is unavailable");
    Ok((information.dwVolumeSerialNumber, index))
}

impl VerifiedDirectoryChain {
    /// Inspect an existing local NTFS directory and each ancestor. A directory
    /// that cannot be checked is refused; no directory or file is created.
    pub fn open(path: &Path) -> Result<Self> {
        let user = crate::windows_acl::effective_user_sid()?;
        let mut components = path.components();
        let prefix = match components.next() {
            Some(Component::Prefix(prefix)) => prefix,
            _ => bail!("absolute drive path required"),
        };
        let drive = match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => letter,
            _ => bail!("network and device paths are unsupported"),
        };
        ensure!(
            path.is_absolute() && components.next() == Some(Component::RootDir),
            "absolute drive root required"
        );
        let root = format!("{}:\\", char::from(drive));
        let wide_root = OsStr::new(&root)
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>();
        // SAFETY: wide_root is a live NUL-terminated Windows drive root.
        ensure!(
            matches!(
                unsafe { GetDriveTypeW(wide_root.as_ptr()) },
                DRIVE_FIXED | DRIVE_REMOVABLE
            ),
            "remote or unknown drive is unsupported"
        );
        let rest = components.collect::<Vec<_>>();
        ensure!(rest.len() <= 128, "directory path is too deep");
        let mut current = PathBuf::from(prefix.as_os_str());
        current.push(std::path::MAIN_SEPARATOR_STR);
        let mut handles = Vec::with_capacity(rest.len() + 1);
        for part in std::iter::once(None).chain(rest.iter().copied().map(Some)) {
            if let Some(Component::Normal(name)) = part {
                crate::native_process::windows_safe_component(name)?;
                current.push(name);
            } else if part.is_some() {
                bail!("non-canonical directory path");
            }
            let file = open_directory(&current)?;
            if part.is_none() {
                crate::windows_acl::verify_drive_root(&file)?;
            } else {
                crate::windows_acl::verify_directory_ancestor(&file)?;
            }
            handles.push(file);
        }
        let leaf = handles.last().context("directory handle missing")?;
        let mut filesystem = [0u16; 32];
        let mut flags = 0u32;
        // SAFETY: leaf is a valid handle; the output buffers and flags are
        // live and sized as stated, and unused outputs are null.
        let ok = unsafe {
            GetVolumeInformationByHandleW(
                leaf.as_raw_handle().cast(),
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut flags,
                filesystem.as_mut_ptr(),
                filesystem.len() as u32,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error()).context("read directory volume");
        }
        ensure!(
            flags & FILE_PERSISTENT_ACLS != 0
                && crate::store::windows_identity_filesystem_supported(&filesystem),
            "directory chain requires NTFS with persistent ACLs"
        );
        let canonical = std::fs::canonicalize(path)?;
        ensure!(
            canonical.is_absolute()
                && matches!(canonical.components().next(),
            Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))),
            "resolved directory is not a local drive path"
        );
        ensure!(
            crate::windows_acl::effective_user_sid()? == user,
            "effective user changed"
        );
        Ok(Self {
            canonical,
            handles: Arc::new(handles),
            user,
        })
    }

    fn recheck(&self) -> Result<File> {
        ensure!(
            crate::windows_acl::effective_user_sid()? == self.user,
            "effective user changed"
        );
        for (index, handle) in self.handles.iter().enumerate() {
            if index == 0 {
                crate::windows_acl::verify_drive_root(handle)?;
            } else {
                crate::windows_acl::verify_directory_ancestor(handle)?;
            }
        }
        let current = open_directory(&self.canonical)?;
        ensure!(
            identity(&current)? == identity(self.leaf())?
                && std::fs::canonicalize(&self.canonical)? == self.canonical
                && crate::windows_acl::effective_user_sid()? == self.user,
            "directory chain changed after verification"
        );
        Ok(current)
    }

    fn child_path(&self, name: &OsStr) -> Result<PathBuf> {
        crate::native_process::windows_safe_component(name)?;
        Ok(self.canonical.join(name))
    }

    /// Open an existing private child while retaining its checked parent chain.
    /// An existing entry is never modified to make it pass this check.
    pub fn open_private_child(&self, name: &OsStr) -> Result<VerifiedPrivateChild> {
        let path = self.child_path(name)?;
        let _current_parent = self.recheck()?;
        let handle = open_directory(&path)?;
        crate::windows_acl::verify_private_directory(&handle)?;
        let canonical = std::fs::canonicalize(&path)?;
        ensure!(
            canonical == path && crate::windows_acl::effective_user_sid()? == self.user,
            "private child changed during verification"
        );
        Ok(VerifiedPrivateChild {
            parent: self.clone(),
            canonical,
            handle: Arc::new(handle),
        })
    }

    /// Create one new private child, then re-open and verify it. Existing names
    /// are never replaced. If verification fails after creation, the result
    /// is unknown and is deliberately retained for inspection; do not retry
    /// automatically. This is not wired to app storage or release startup.
    pub fn create_private_child(&self, name: &OsStr) -> Result<VerifiedPrivateChild> {
        let path = self.child_path(name)?;
        let security = crate::windows_acl::PrivateDirectorySecurity::for_effective_user()?;
        let _current_parent = self.recheck()?;
        let wide = path
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>();
        // SAFETY: wide is NUL-terminated and the descriptor remains alive
        // throughout this call. Parent guards remain owned by self.
        let created = security
            .with_attributes(|attributes| unsafe { CreateDirectoryW(wide.as_ptr(), attributes) });
        if created == 0 {
            return Err(std::io::Error::last_os_error()).context("create private directory");
        }
        self.open_private_child(name)
            .context("created directory could not be verified; inspect before retrying")
    }

    /// This path is valid only while this guard is retained. Callers must
    /// still use safe creation/opening and verify any newly opened child.
    pub fn canonical_path(&self) -> &Path {
        &self.canonical
    }

    /// The leaf remains open until this guard is dropped.
    pub fn leaf(&self) -> &File {
        self.handles.last().expect("open always retains a root")
    }

    pub(crate) fn contains_identity(&self, target: &File) -> Result<bool> {
        let expected = identity(target)?;
        for handle in self.handles.iter() {
            if identity(handle)? == expected {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl VerifiedPrivateChild {
    /// This path is valid only while this child guard and its parent are alive.
    pub fn canonical_path(&self) -> &Path {
        &self.canonical
    }
    pub fn handle(&self) -> &File {
        &self.handle
    }
    pub fn parent(&self) -> &VerifiedDirectoryChain {
        &self.parent
    }

    /// Recheck the held parent chain, private DACL and leaf identity.
    pub fn revalidate(&self) -> Result<()> {
        self.recheck().map(drop)
    }

    fn recheck(&self) -> Result<File> {
        let _parent = self.parent.recheck()?;
        let current = open_directory(&self.canonical)?;
        crate::windows_acl::verify_private_directory(&current)?;
        ensure!(
            identity(&current)? == identity(&self.handle)?
                && std::fs::canonicalize(&self.canonical)? == self.canonical
                && crate::windows_acl::effective_user_sid()? == self.parent.user,
            "private directory changed after verification"
        );
        Ok(current)
    }

    fn checked_file(
        &self,
        path: PathBuf,
        file: File,
        max_bytes: u64,
    ) -> Result<VerifiedPrivateFile> {
        let metadata = file.metadata()?;
        let information = file_information(&file)?;
        let reported_length =
            (u64::from(information.nFileSizeHigh) << 32) | u64::from(information.nFileSizeLow);
        ensure!(
            metadata.is_file()
                && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
                && information.nNumberOfLinks == 1
                && metadata.len() == reported_length
                && reported_length <= max_bytes
                && identity(&file)?.0 == identity(&self.handle)?.0,
            "private file type, link count, size or volume is invalid"
        );
        crate::windows_acl::verify_private_file(&file)?;
        ensure!(
            std::fs::canonicalize(&path)? == path
                && crate::windows_acl::effective_user_sid()? == self.parent.user,
            "private file changed during verification"
        );
        Ok(VerifiedPrivateFile {
            directory: self.handle.clone(),
            parent: self.parent.clone(),
            directory_path: self.canonical.clone(),
            canonical: path,
            handle: file,
        })
    }

    /// Open a bounded existing file for reading without following a reparse
    /// point or accepting hard links. Read operations must enforce their own
    /// byte limit because a file can grow after this check.
    pub fn open_private_file(&self, name: &OsStr, max_bytes: u64) -> Result<VerifiedPrivateFile> {
        crate::native_process::windows_safe_component(name)?;
        let _directory = self.recheck()?;
        let path = self.canonical.join(name);
        let file = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(&path)?;
        self.checked_file(path, file, max_bytes)
    }

    /// Open an existing file with delete access while preventing another
    /// recovery opener from simultaneously acquiring delete access.
    pub(crate) fn open_deletable_private_file(
        &self,
        name: &OsStr,
        max_bytes: u64,
    ) -> Result<VerifiedPrivateFile> {
        crate::native_process::windows_safe_component(name)?;
        let _directory = self.recheck()?;
        let path = self.canonical.join(name);
        let file = OpenOptions::new()
            .access_mode(GENERIC_READ | GENERIC_WRITE | DELETE)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(&path)?;
        self.checked_file(path, file, max_bytes)
    }

    pub(crate) fn open_writable_private_file(
        &self,
        name: &OsStr,
        max_bytes: u64,
    ) -> Result<VerifiedPrivateFile> {
        crate::native_process::windows_safe_component(name)?;
        let _directory = self.recheck()?;
        let path = self.canonical.join(name);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(&path)?;
        self.checked_file(path, file, max_bytes)
    }

    /// Create an empty file under this verified private directory. Existing
    /// names are never replaced. The file inherits the parent's ACL. If the
    /// later checks fail, leave the result in place and inspect before retry.
    pub fn create_private_file(&self, name: &OsStr) -> Result<VerifiedPrivateFile> {
        self.create_private_file_with_access(name, false)
    }

    pub(crate) fn create_deletable_private_file(
        &self,
        name: &OsStr,
    ) -> Result<VerifiedPrivateFile> {
        self.create_private_file_with_access(name, true)
    }

    fn create_private_file_with_access(
        &self,
        name: &OsStr,
        deletable: bool,
    ) -> Result<VerifiedPrivateFile> {
        crate::native_process::windows_safe_component(name)?;
        let _directory = self.recheck()?;
        let path = self.canonical.join(name);
        let mut options = OpenOptions::new();
        options
            .read(true)
            .write(true)
            .create_new(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .security_qos_flags(SECURITY_IDENTIFICATION);
        if deletable {
            options.access_mode(GENERIC_READ | GENERIC_WRITE | DELETE);
        }
        let file = options.open(&path)?;
        self.checked_file(path, file, 0)
            .context("created file could not be verified; inspect before retrying")
    }
}

impl VerifiedPrivateFile {
    pub fn canonical_path(&self) -> &Path {
        &self.canonical
    }
    pub fn handle(&self) -> &File {
        &self.handle
    }
    pub fn directory(&self) -> &File {
        &self.directory
    }

    pub(crate) fn revalidate(&self, max_bytes: u64) -> Result<()> {
        let _parent = self.parent.recheck()?;
        let directory = open_directory(&self.directory_path)?;
        crate::windows_acl::verify_private_directory(&directory)?;
        ensure!(
            identity(&directory)? == identity(&self.directory)?
                && std::fs::canonicalize(&self.directory_path)? == self.directory_path,
            "private file directory changed"
        );
        let visible = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(&self.canonical)?;
        for file in [&self.handle, &visible] {
            let metadata = file.metadata()?;
            let info = file_information(file)?;
            let size = (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow);
            ensure!(
                metadata.is_file()
                    && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
                    && info.nNumberOfLinks == 1
                    && metadata.len() == size
                    && size <= max_bytes,
                "private file changed or is unavailable"
            );
            crate::windows_acl::verify_private_file(file)?;
        }
        ensure!(
            identity(&visible)? == identity(&self.handle)?
                && identity(&visible)?.0 == identity(&directory)?.0
                && std::fs::canonicalize(&self.canonical)? == self.canonical
                && crate::windows_acl::effective_user_sid()? == self.parent.user,
            "private file changed during verification"
        );
        Ok(())
    }

    /// Mark the already-open file for deletion when its final handle closes.
    /// Only a caller that created and revalidated the exact file may use this.
    pub(crate) fn delete_after_close(&self) -> Result<()> {
        let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
        // SAFETY: the file is live and the input structure matches the class.
        if unsafe {
            SetFileInformationByHandle(
                self.handle.as_raw_handle().cast(),
                FileDispositionInfo,
                (&disposition as *const FILE_DISPOSITION_INFO).cast(),
                std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error()).context("mark private file for deletion");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_ancestor_chain_is_read_only_and_does_not_create_missing_paths() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let existing = temp.path().join("existing");
        std::fs::create_dir(&existing)?;
        let chain = VerifiedDirectoryChain::open(&existing)?;
        assert_eq!(chain.canonical_path(), std::fs::canonicalize(&existing)?);
        assert!(chain.leaf().metadata()?.is_dir());
        let missing = existing.join("missing");
        assert!(VerifiedDirectoryChain::open(&missing).is_err());
        assert!(!missing.exists());
        Ok(())
    }

    #[test]
    fn new_private_child_is_not_replaced_and_stays_guarded() -> Result<()> {
        use std::io::{Read, Write};
        let temp = tempfile::tempdir()?;
        let chain = VerifiedDirectoryChain::open(temp.path())?;
        assert!(
            chain
                .create_private_child(OsStr::new("../outside"))
                .is_err()
        );
        let child = chain.create_private_child(OsStr::new("private"))?;
        assert!(child.handle().metadata()?.is_dir());
        assert_eq!(child.parent().canonical_path(), chain.canonical_path());
        let marker = child.create_private_file(OsStr::new("marker"))?;
        let mut writer = marker.handle();
        writer.write_all(b"synthetic marker")?;
        writer.sync_all()?;
        assert!(child.create_private_file(OsStr::new("marker")).is_err());
        drop(marker);
        assert!(child.open_private_file(OsStr::new("marker"), 3).is_err());
        let marker = child.open_private_file(OsStr::new("marker"), 64)?;
        let mut bytes = Vec::new();
        let mut reader = marker.handle();
        reader.read_to_end(&mut bytes)?;
        assert_eq!(bytes, b"synthetic marker");
        drop(marker);
        let hardlink = child.canonical_path().join("other-name");
        std::fs::hard_link(child.canonical_path().join("marker"), &hardlink)?;
        assert!(child.open_private_file(OsStr::new("marker"), 64).is_err());
        std::fs::remove_file(hardlink)?;
        assert!(child.open_private_file(OsStr::new("marker"), 64).is_ok());
        let moved = temp.path().join("moved");
        assert!(std::fs::rename(child.canonical_path(), &moved).is_err());
        assert!(chain.create_private_child(OsStr::new("private")).is_err());
        drop(child);
        let reopened = chain.open_private_child(OsStr::new("private"))?;
        assert!(reopened.handle().metadata()?.is_dir());
        drop(reopened);
        let regular = temp.path().join("regular");
        std::fs::write(&regular, b"unchanged synthetic file")?;
        assert!(chain.create_private_child(OsStr::new("regular")).is_err());
        assert_eq!(std::fs::read(regular)?, b"unchanged synthetic file");
        Ok(())
    }

    #[test]
    #[ignore = "requires Windows symlink creation permission or Developer Mode"]
    fn ancestor_chain_refuses_a_directory_reparse_point() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let real = temp.path().join("real");
        let alias = temp.path().join("alias");
        std::fs::create_dir(&real)?;
        std::os::windows::fs::symlink_dir(&real, &alias)?;
        assert!(VerifiedDirectoryChain::open(&alias).is_err());
        assert!(std::fs::symlink_metadata(&alias)?.file_type().is_symlink());
        Ok(())
    }

    #[test]
    #[ignore = "requires Windows symlink creation permission or Developer Mode"]
    fn private_file_open_refuses_a_file_reparse_point() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let chain = VerifiedDirectoryChain::open(temp.path())?;
        let child = chain.create_private_child(OsStr::new("private"))?;
        drop(child.create_private_file(OsStr::new("regular"))?);
        let alias = child.canonical_path().join("alias");
        std::os::windows::fs::symlink_file(child.canonical_path().join("regular"), &alias)?;
        assert!(child.open_private_file(OsStr::new("alias"), 64).is_err());
        assert!(std::fs::symlink_metadata(&alias)?.file_type().is_symlink());
        Ok(())
    }
}
