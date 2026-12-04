//! Windows development-preview workspace files. Directory handles are held
//! without delete sharing while paths are used; reparse points and hard-linked
//! files are refused. Windows runtime behavior is not yet verified.

use crate::file_limits::{FileReadTooLarge, MAX_FILE_BYTES};
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Component, Path, PathBuf, Prefix},
    ptr,
};
use windows_sys::Win32::Foundation::GENERIC_READ;
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_INFO,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FileDispositionInfo, GetFileInformationByHandle, MoveFileExW, ReplaceFileW,
    SECURITY_IDENTIFICATION, SetFileInformationByHandle,
};

const MAX_DIRECTORY_ENTRIES: usize = 20_000;
const MAX_PAGE_ENTRIES: usize = 200;

#[derive(Debug)]
pub enum FileConflict {
    Changed,
    Exists,
}
impl std::fmt::Display for FileConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Changed => "file changed outside the editor",
            Self::Exists => "file already exists",
        })
    }
}
impl std::error::Error for FileConflict {}

#[derive(Debug, PartialEq, Eq)]
pub enum FileAccessError {
    Missing,
    Denied,
}
impl std::fmt::Display for FileAccessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Missing => "file or directory no longer exists",
            Self::Denied => "access to file or directory was denied",
        })
    }
}
impl std::error::Error for FileAccessError {}

#[derive(Debug)]
pub struct FilePublishedUnverified;
impl std::fmt::Display for FilePublishedUnverified {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("file publication could not be confirmed")
    }
}
impl std::error::Error for FilePublishedUnverified {}

#[derive(Debug)]
pub(crate) struct WorkspacePathChanged;
impl std::fmt::Display for WorkspacePathChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("workspace changed after opening")
    }
}
impl std::error::Error for WorkspacePathChanged {}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectoryEntry {
    pub name: String,
    pub kind: &'static str,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectoryPage {
    pub entries: Vec<DirectoryEntry>,
    pub next_after: Option<String>,
    pub unsupported_names: usize,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TextFile {
    pub text: String,
    pub version: String,
    pub bytes: usize,
    pub has_bom: bool,
    pub executable: bool,
}
pub(crate) enum FileState {
    Missing,
    Regular,
    Unsupported,
}

fn classify(error: std::io::Error) -> anyhow::Error {
    let reason = match error.kind() {
        std::io::ErrorKind::NotFound => Some(FileAccessError::Missing),
        std::io::ErrorKind::PermissionDenied => Some(FileAccessError::Denied),
        _ => None,
    };
    let error = anyhow::Error::new(error);
    if let Some(reason) = reason {
        error.context(reason)
    } else {
        error.context("file or directory is unavailable")
    }
}

fn relative(path: &Path) -> Result<Vec<&OsStr>> {
    ensure!(!path.is_absolute(), "workspace paths must be relative");
    let mut parts = Vec::new();
    for component in path.components() {
        let Component::Normal(name) = component else {
            bail!("invalid workspace path")
        };
        crate::native_process::windows_safe_component(name)?;
        parts.push(name);
    }
    ensure!(parts.len() <= 128, "workspace path is too deep");
    Ok(parts)
}

fn directory(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .access_mode(0)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .security_qos_flags(SECURITY_IDENTIFICATION)
        .open(path)
        .map_err(classify)?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_dir() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "workspace path contains a reparse point or non-directory"
    );
    Ok(file)
}

fn information(file: &File) -> Result<BY_HANDLE_FILE_INFORMATION> {
    let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // SAFETY: file is live and info is valid writable storage.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle().cast(), info.as_mut_ptr()) } == 0 {
        return Err(std::io::Error::last_os_error()).context("inspect file identity");
    }
    // SAFETY: the successful call initialized the entire structure.
    Ok(unsafe { info.assume_init() })
}

fn identity(info: &BY_HANDLE_FILE_INFORMATION) -> (u32, u64) {
    (
        info.dwVolumeSerialNumber,
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    )
}

struct OpenedText {
    file: File,
    text: TextFile,
    id: (u32, u64),
}
fn read_text(path: &Path, allow_delete: bool) -> Result<OpenedText> {
    let sharing =
        FILE_SHARE_READ | FILE_SHARE_WRITE | if allow_delete { FILE_SHARE_DELETE } else { 0 };
    let mut file = OpenOptions::new()
        .read(true)
        .share_mode(sharing)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .security_qos_flags(SECURITY_IDENTIFICATION)
        .open(path)
        .map_err(classify)?;
    let before = file.metadata()?;
    let first = information(&file)?;
    ensure!(
        before.is_file()
            && before.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
            && first.nNumberOfLinks == 1
            && identity(&first).1 != 0,
        "only unshared regular files are supported"
    );
    ensure!(before.len() <= MAX_FILE_BYTES, FileReadTooLarge);
    let mut bytes = Vec::new();
    (&mut file)
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    let after = file.metadata()?;
    let second = information(&file)?;
    ensure!(
        bytes.len() as u64 <= MAX_FILE_BYTES
            && identity(&first) == identity(&second)
            && second.nNumberOfLinks == 1
            && before.len() == after.len()
            && before.last_write_time() == after.last_write_time(),
        "file changed while being read"
    );
    ensure!(!bytes.contains(&0), "binary files cannot be opened as text");
    let mut digest = Sha256::new();
    digest.update(second.dwVolumeSerialNumber.to_le_bytes());
    digest.update(identity(&second).1.to_le_bytes());
    digest.update(after.len().to_le_bytes());
    digest.update(after.last_write_time().to_le_bytes());
    digest.update(&bytes);
    let version = format!("{:x}", digest.finalize());
    let has_bom = bytes.starts_with(&[0xef, 0xbb, 0xbf]);
    let text = String::from_utf8(bytes).context("file is not valid UTF-8")?;
    Ok(OpenedText {
        file,
        id: identity(&second),
        text: TextFile {
            bytes: text.len(),
            text,
            version,
            has_bom,
            executable: false,
        },
    })
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

pub struct WorkspaceFiles {
    root: PathBuf,
    guards: Vec<File>,
    root_id: (u32, u64),
}
impl WorkspaceFiles {
    pub(crate) fn verified_root_path(&self) -> Result<&Path> {
        let actual = identity(&information(
            self.guards.last().context("workspace handle missing")?,
        )?);
        ensure!(
            actual == self.root_id
                && crate::store::directory_identity(&self.root)?
                    == (u64::from(self.root_id.0), self.root_id.1),
            WorkspacePathChanged
        );
        Ok(&self.root)
    }

    pub fn open_verified(root: &Path, volume: u64, index: u64) -> Result<Self> {
        let mut components = root.components();
        let prefix = match components.next() {
            Some(Component::Prefix(value))
                if matches!(value.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) =>
            {
                value
            }
            _ => bail!("workspace requires a local disk path"),
        };
        ensure!(
            components.next() == Some(Component::RootDir),
            "workspace root must be absolute"
        );
        let mut current = PathBuf::from(prefix.as_os_str());
        current.push(std::path::MAIN_SEPARATOR_STR);
        let mut guards = vec![directory(&current)?];
        for part in components {
            let Component::Normal(name) = part else {
                bail!("invalid workspace root")
            };
            crate::native_process::windows_safe_component(name)?;
            current.push(name);
            guards.push(directory(&current)?);
            ensure!(guards.len() <= 129, "workspace root is too deep");
        }
        let root_id = identity(&information(
            guards.last().context("workspace root is missing")?,
        )?);
        ensure!(
            u64::from(root_id.0) == volume && root_id.1 == index && fs::canonicalize(root)? == root,
            "workspace changed after approval"
        );
        Ok(Self {
            root: root.to_owned(),
            guards,
            root_id,
        })
    }

    fn checked_directory(&self, parts: &[&OsStr]) -> Result<(PathBuf, Vec<File>)> {
        self.verified_root_path()?;
        let mut path = self.root.clone();
        let mut held = Vec::new();
        for part in parts {
            path.push(part);
            held.push(directory(&path)?);
        }
        Ok((path, held))
    }

    pub fn list(&self, path: &Path, after: Option<&str>, limit: usize) -> Result<DirectoryPage> {
        ensure!(
            (1..=MAX_PAGE_ENTRIES).contains(&limit),
            "invalid directory page size"
        );
        if let Some(cursor) = after {
            ensure!(
                relative(Path::new(cursor))?.len() == 1,
                "invalid directory cursor"
            );
        }
        let (parent, _held) = self.checked_directory(&relative(path)?)?;
        let mut names = Vec::new();
        let mut unsupported_names = 0;
        for (index, entry) in fs::read_dir(&parent).map_err(classify)?.enumerate() {
            ensure!(
                index < MAX_DIRECTORY_ENTRIES,
                "directory exceeds scan limit"
            );
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                unsupported_names += 1;
                continue;
            };
            if after.is_none_or(|cursor| name > cursor) {
                names.push(name.to_owned());
            }
        }
        names.sort_unstable();
        let more = names.len() > limit;
        names.truncate(limit);
        let next_after = if more { names.last().cloned() } else { None };
        let entries = names
            .into_iter()
            .map(|name| {
                let kind = match fs::symlink_metadata(parent.join(&name)) {
                    Ok(meta) if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 => {
                        "link"
                    }
                    Ok(meta) if meta.is_dir() => "directory",
                    Ok(meta) if meta.is_file() => "file",
                    Ok(_) => "unsupported",
                    Err(_) => "unavailable",
                };
                DirectoryEntry { name, kind }
            })
            .collect();
        Ok(DirectoryPage {
            entries,
            next_after,
            unsupported_names,
        })
    }

    fn parent_and_name(&self, path: &Path) -> Result<(PathBuf, Vec<File>)> {
        let parts = relative(path)?;
        let (name, parents) = parts.split_last().context("file path is empty")?;
        let (parent, held) = self.checked_directory(parents)?;
        Ok((parent.join(name), held))
    }

    pub fn read_text(&self, path: &Path) -> Result<TextFile> {
        let (path, _held) = self.parent_and_name(path)?;
        Ok(read_text(&path, false)?.text)
    }

    pub(crate) fn file_state(&self, path: &Path) -> Result<FileState> {
        let (path, _held) = match self.parent_and_name(path) {
            Ok(value) => value,
            Err(error)
                if error.downcast_ref::<FileAccessError>() == Some(&FileAccessError::Missing) =>
            {
                return Ok(FileState::Missing);
            }
            Err(error) => return Err(error),
        };
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(FileState::Missing),
            Err(error) => Err(classify(error)),
            Ok(meta)
                if meta.is_file() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 =>
            {
                let file = OpenOptions::new()
                    .read(true)
                    .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                    .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                    .open(path)
                    .map_err(classify)?;
                let opened = file.metadata()?;
                Ok(
                    if opened.is_file()
                        && opened.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
                        && information(&file)?.nNumberOfLinks == 1
                    {
                        FileState::Regular
                    } else {
                        FileState::Unsupported
                    },
                )
            }
            Ok(_) => Ok(FileState::Unsupported),
        }
    }

    pub fn save_text(&self, path: &Path, expected: &str, new_text: &str) -> Result<TextFile> {
        ensure!(
            expected.len() == 64 && expected.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid file version"
        );
        let (target, _held) = self.parent_and_name(path)?;
        let original = read_text(&target, true)?;
        if original.text.version != expected {
            return Err(FileConflict::Changed.into());
        }
        let mut content = new_text.to_owned();
        if original.text.has_bom && !content.starts_with('\u{feff}') {
            content.insert(0, '\u{feff}');
        }
        let without_crlf = original.text.text.replace("\r\n", "");
        if original.text.text.contains("\r\n")
            && !without_crlf.contains(['\r', '\n'])
            && !content.contains('\r')
        {
            content = content.replace('\n', "\r\n");
        }
        ensure!(
            !content.contains('\0') && content.len() as u64 <= MAX_FILE_BYTES,
            "invalid text content"
        );
        let parent = target.parent().context("file parent missing")?;
        let temporary = parent.join(format!(".acp-local-ide-{}.tmp", uuid::Uuid::new_v4()));
        let backup = parent.join(format!(".acp-local-ide-{}.bak", uuid::Uuid::new_v4()));
        ensure!(
            matches!(fs::symlink_metadata(&backup), Err(ref e) if e.kind() == std::io::ErrorKind::NotFound),
            "backup path unavailable"
        );
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&temporary)?;
        output.write_all(content.as_bytes())?;
        output.sync_all()?;
        let temporary_id = identity(&information(&output)?);
        drop(output);
        let current = read_text(&target, true)?;
        if current.text.version != expected || current.id != original.id {
            return Err(FileConflict::Changed.into());
        }
        let replacement = read_text(&temporary, true)?;
        ensure!(
            replacement.id == temporary_id && replacement.text.text == content,
            "temporary file changed"
        );
        drop(replacement);
        // SAFETY: all paths are NUL-terminated, on the same checked parent,
        // and no flag permits ignoring ACL/metadata merge errors.
        let success = unsafe {
            ReplaceFileW(
                wide(&target).as_ptr(),
                wide(&temporary).as_ptr(),
                wide(&backup).as_ptr(),
                0,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        if success == 0 {
            return Err(anyhow::Error::new(std::io::Error::last_os_error())
                .context(FilePublishedUnverified));
        }
        let saved = read_text(&target, false).context(FilePublishedUnverified)?;
        ensure!(saved.text.text == content, FilePublishedUnverified);
        let backup_file = OpenOptions::new()
            .access_mode(GENERIC_READ | DELETE)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&backup)
            .context(FilePublishedUnverified)?;
        let backup_info = information(&backup_file).context(FilePublishedUnverified)?;
        ensure!(
            identity(&backup_info) == original.id && backup_info.nNumberOfLinks == 1,
            FilePublishedUnverified
        );
        let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
        // SAFETY: this handle is the verified backup of the old file only.
        ensure!(
            unsafe {
                SetFileInformationByHandle(
                    backup_file.as_raw_handle().cast(),
                    FileDispositionInfo,
                    (&disposition as *const FILE_DISPOSITION_INFO).cast(),
                    std::mem::size_of_val(&disposition) as u32,
                )
            } != 0,
            FilePublishedUnverified
        );
        drop((backup_file, original.file, current.file));
        Ok(saved.text)
    }

    pub fn create_text(&self, path: &Path, text: &str) -> Result<TextFile> {
        ensure!(
            !text.contains('\0') && text.len() as u64 <= MAX_FILE_BYTES,
            "invalid text content"
        );
        let (target, _held) = self.parent_and_name(path)?;
        let temporary = target
            .parent()
            .context("file parent missing")?
            .join(format!(".acp-local-ide-{}.tmp", uuid::Uuid::new_v4()));
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&temporary)?;
        output.write_all(text.as_bytes())?;
        output.sync_all()?;
        let expected_id = identity(&information(&output)?);
        drop(output);
        let checked = read_text(&temporary, true)?;
        ensure!(
            checked.id == expected_id && checked.text.text == text,
            "temporary file changed"
        );
        drop(checked);
        // SAFETY: both NUL-terminated paths are within the held parent;
        // no REPLACE_EXISTING flag is passed.
        if unsafe { MoveFileExW(wide(&temporary).as_ptr(), wide(&target).as_ptr(), 0) } == 0 {
            let error = std::io::Error::last_os_error();
            if matches!(error.raw_os_error(), Some(80 | 183)) {
                return Err(FileConflict::Exists.into());
            }
            return Err(error.into());
        }
        let saved = read_text(&target, false).context(FilePublishedUnverified)?;
        ensure!(
            saved.id == expected_id && saved.text.text == text,
            FilePublishedUnverified
        );
        Ok(saved.text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_editor_preserves_original_on_conflict_and_rejects_escape() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = fs::canonicalize(temp.path())?;
        let (volume, index) = crate::store::directory_identity(&root)?;
        let files = WorkspaceFiles::open_verified(&root, volume, index)?;
        let created = files.create_text(Path::new("sample.txt"), "first\n")?;
        assert!(
            files
                .create_text(Path::new("sample.txt"), "replace")
                .is_err()
        );
        let saved = files.save_text(Path::new("sample.txt"), &created.version, "second\n")?;
        assert_eq!(saved.text, "second\n");
        let conflict = files
            .save_text(Path::new("sample.txt"), &created.version, "stale")
            .err()
            .context("stale save unexpectedly succeeded")?;
        assert!(matches!(
            conflict.downcast_ref::<FileConflict>(),
            Some(FileConflict::Changed)
        ));
        assert_eq!(fs::read_to_string(root.join("sample.txt"))?, "second\n");
        assert!(files.read_text(Path::new("../outside")).is_err());
        assert_eq!(files.list(Path::new(""), None, 100)?.entries.len(), 1);
        Ok(())
    }
}
