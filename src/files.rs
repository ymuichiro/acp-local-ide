//! Unix workspace file access, confined by directory descriptors.
//! A caller must first confirm and authorize the canonical workspace root.

use crate::file_limits::{FileReadTooLarge, MAX_FILE_BYTES};
use anyhow::{Context, Result, bail, ensure};
use rustix::fs::{self, AtFlags, Dir, FileType, Mode, OFlags};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::Read;
#[cfg(target_os = "macos")]
use std::io::Write;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};

const MAX_DIRECTORY_ENTRIES: usize = 20_000;
const MAX_PAGE_ENTRIES: usize = 200;

#[derive(Debug)]
pub enum FileConflict {
    Changed,
    Exists,
}

impl std::fmt::Display for FileConflict {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Changed => write!(formatter, "file changed outside the editor"),
            Self::Exists => write!(formatter, "file already exists"),
        }
    }
}

impl std::error::Error for FileConflict {}

#[derive(Debug, PartialEq, Eq)]
pub enum FileAccessError {
    Missing,
    Denied,
}

impl std::fmt::Display for FileAccessError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Missing => "file or directory no longer exists",
            Self::Denied => "access to file or directory was denied",
        })
    }
}

impl std::error::Error for FileAccessError {}

fn file_open_error(error: rustix::io::Errno) -> anyhow::Error {
    let classified = match error {
        rustix::io::Errno::NOENT => Some(FileAccessError::Missing),
        rustix::io::Errno::ACCESS | rustix::io::Errno::PERM => Some(FileAccessError::Denied),
        _ => None,
    };
    let error = anyhow::Error::new(error);
    match classified {
        Some(kind) => error.context(kind),
        None => error.context("file or directory is unavailable or is a link"),
    }
}

#[cfg(target_os = "macos")]
#[derive(Debug)]
pub struct FilePublishedUnverified;

#[cfg(target_os = "macos")]
impl std::fmt::Display for FilePublishedUnverified {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("file was published but could not be confirmed")
    }
}

#[cfg(target_os = "macos")]
impl std::error::Error for FilePublishedUnverified {}

#[cfg(target_os = "macos")]
fn finish_publication(
    parent: &OwnedFd,
    name: &std::ffi::OsStr,
    cleanup: Option<&TemporaryFile<'_>>,
) -> Result<TextFile> {
    (|| -> Result<TextFile> {
        if let Some(cleanup) = cleanup {
            cleanup.remove()?;
        }
        Ok(read_text_at(parent, name, false)?.text)
    })()
    .context(FilePublishedUnverified)
}

fn directories() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

fn relative_components(path: &Path) -> Result<Vec<&std::ffi::OsStr>> {
    ensure!(
        !path.is_absolute(),
        "use a path relative to the approved workspace"
    );
    let mut result = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(name) => result.push(name),
            _ => bail!("invalid relative path"),
        }
    }
    Ok(result)
}

fn open_absolute_root(path: &Path) -> Result<OwnedFd> {
    ensure!(path.is_absolute(), "workspace root must be absolute");
    let mut current = fs::open("/", directories(), Mode::empty()).map_err(file_open_error)?;
    for component in path.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(name) => {
                current = fs::openat(&current, name, directories(), Mode::empty())
                    .map_err(file_open_error)
                    .context("workspace path contains a link or inaccessible directory")?
            }
            _ => bail!("invalid workspace root"),
        }
    }
    Ok(current)
}

fn open_directory(root: &OwnedFd, components: &[&std::ffi::OsStr]) -> Result<OwnedFd> {
    let mut current = fs::openat(root, ".", directories(), Mode::empty())?;
    for name in components {
        current =
            fs::openat(&current, *name, directories(), Mode::empty()).map_err(file_open_error)?;
    }
    Ok(current)
}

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

#[derive(Debug)]
pub(crate) struct WorkspacePathChanged;

impl std::fmt::Display for WorkspacePathChanged {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("workspace changed after opening")
    }
}

impl std::error::Error for WorkspacePathChanged {}

pub struct WorkspaceFiles {
    root: OwnedFd,
    root_path: std::path::PathBuf,
}

impl WorkspaceFiles {
    /// Git is started with this already-open directory as its current
    /// directory, avoiding a fresh lookup of a replaced workspace path.
    pub(crate) fn raw_directory_fd(&self) -> RawFd {
        self.root.as_raw_fd()
    }

    pub(crate) fn verified_root_path(&self) -> Result<&Path> {
        use std::os::unix::fs::MetadataExt;
        let opened = fs::fstat(&self.root)?;
        let visible =
            std::fs::symlink_metadata(&self.root_path).map_err(|_| WorkspacePathChanged)?;
        if !visible.is_dir()
            || visible.file_type().is_symlink()
            || visible.dev() != opened.st_dev as u64
            || visible.ino() != opened.st_ino as u64
        {
            return Err(WorkspacePathChanged.into());
        }
        Ok(&self.root_path)
    }

    pub fn open(canonical_root: &Path) -> Result<Self> {
        Ok(Self {
            root: open_absolute_root(canonical_root)?,
            root_path: canonical_root.to_path_buf(),
        })
    }

    pub fn open_verified(
        canonical_root: &Path,
        expected_dev: u64,
        expected_ino: u64,
    ) -> Result<Self> {
        let workspace = Self::open(canonical_root)?;
        let stat = fs::fstat(&workspace.root)?;
        ensure!(
            stat.st_dev as u64 == expected_dev && stat.st_ino as u64 == expected_ino,
            "workspace changed after it was approved"
        );
        Ok(workspace)
    }

    /// Names are sorted by UTF-8 byte order, bounded, and never followed if
    /// they are symbolic links. Non-UTF-8 names are reported as a count.
    pub fn list(&self, path: &Path, after: Option<&str>, limit: usize) -> Result<DirectoryPage> {
        ensure!(
            (1..=MAX_PAGE_ENTRIES).contains(&limit),
            "invalid directory page size"
        );
        if let Some(after) = after {
            let components = relative_components(Path::new(after))?;
            ensure!(
                components.len() == 1 && after != "." && after != "..",
                "invalid directory cursor"
            );
        }
        let components = relative_components(path)?;
        let parent = open_directory(&self.root, &components)?;
        let mut dir = Dir::read_from(&parent)?;
        let mut names = Vec::new();
        let mut unsupported_names = 0;
        let mut scanned = 0;
        while let Some(entry) = dir.read() {
            let entry = entry?;
            let name = entry.file_name().to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            scanned += 1;
            ensure!(
                scanned <= MAX_DIRECTORY_ENTRIES,
                "directory exceeds the scan limit"
            );
            let Ok(name) = std::str::from_utf8(name) else {
                unsupported_names += 1;
                continue;
            };
            if after.is_none_or(|cursor| name > cursor) {
                names.push(name.to_owned());
            }
        }
        names.sort_unstable();
        let has_more = names.len() > limit;
        names.truncate(limit);
        let next_after = if has_more {
            names.last().cloned()
        } else {
            None
        };
        let entries = names
            .into_iter()
            .map(|name| {
                let kind = match fs::statat(&parent, name.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
                    Ok(stat) => match FileType::from_raw_mode(stat.st_mode) {
                        FileType::Directory => "directory",
                        FileType::RegularFile => "file",
                        FileType::Symlink => "link",
                        _ => "unsupported",
                    },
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

    /// Read only a small, regular, unshared UTF-8 file. Symlinks, special
    /// files, binary data, and changed-during-read files are refused.
    pub fn read_text(&self, path: &Path) -> Result<TextFile> {
        let components = relative_components(path)?;
        let (name, parents) = components.split_last().context("file path is empty")?;
        let parent = open_directory(&self.root, parents)?;
        Ok(read_text_at(&parent, name, false)?.text)
    }

    /// Inspect without following links. An inaccessible or replaced parent is
    /// an error, not evidence that a tracked file was deleted.
    pub(crate) fn file_state(&self, path: &Path) -> Result<FileState> {
        let components = relative_components(path)?;
        let (name, parents) = components.split_last().context("file path is empty")?;
        let mut parent = fs::openat(&self.root, ".", directories(), Mode::empty())?;
        for part in parents {
            parent = match fs::openat(&parent, *part, directories(), Mode::empty()) {
                Ok(fd) => fd,
                Err(rustix::io::Errno::NOENT) => return Ok(FileState::Missing),
                Err(error) => return Err(error.into()),
            };
        }
        match fs::statat(&parent, *name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat)
                if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
                    && stat.st_nlink == 1 =>
            {
                Ok(FileState::Regular)
            }
            Ok(_) => Ok(FileState::Unsupported),
            Err(rustix::io::Errno::NOENT) => Ok(FileState::Missing),
            Err(error) => Err(error.into()),
        }
    }

    /// Save only when the file still matches the last read. Metadata is copied
    /// to a private temporary inode before a same-directory replacement.
    /// A concurrent external writer can still race the final replacement.
    #[cfg(target_os = "macos")]
    pub fn save_text(
        &self,
        path: &Path,
        expected_version: &str,
        new_text: &str,
    ) -> Result<TextFile> {
        ensure!(
            expected_version.len() == 64 && expected_version.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid file version"
        );
        ensure!(
            !new_text.contains('\0'),
            "binary content cannot be saved as text"
        );
        let components = relative_components(path)?;
        let (name, parents) = components.split_last().context("file path is empty")?;
        let parent = open_directory(&self.root, parents)?;
        let original = read_text_at(&parent, name, true)?;
        if original.text.version != expected_version {
            return Err(FileConflict::Changed.into());
        }
        let content = preserve_text_format(&original.text, new_text);
        ensure!(
            content.len() as u64 <= MAX_FILE_BYTES,
            "file exceeds the text size limit"
        );

        let temporary_name = format!(".acp-local-ide-{}.tmp", uuid::Uuid::new_v4());
        let fd = fs::openat(
            &parent,
            temporary_name.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_bits_truncate(0o600),
        )?;
        let mut temporary = File::from(fd);
        let temporary_identity = temporary.metadata()?;
        let _cleanup = TemporaryFile {
            parent: &parent,
            name: &temporary_name,
            dev: temporary_identity.dev(),
            ino: temporary_identity.ino(),
        };
        copy_metadata(&original.file, &temporary)?;
        let copied = temporary.metadata()?;
        ensure!(
            copied.uid() == original.metadata.uid()
                && copied.gid() == original.metadata.gid()
                && copied.mode() & 0o7777 == original.metadata.mode() & 0o7777,
            "file ownership or permissions could not be preserved"
        );
        temporary.write_all(content.as_bytes())?;
        temporary.sync_all()?;

        // Re-read through the same directory descriptor immediately before
        // replacing. This detects ordinary external edits and link swaps.
        let current = read_text_at(&parent, name, true)?;
        if current.text.version != expected_version
            || identity(&current.file.metadata()?) != identity(&current.metadata)
        {
            return Err(FileConflict::Changed.into());
        }
        let path_stat = fs::statat(&parent, *name, AtFlags::SYMLINK_NOFOLLOW)?;
        if FileType::from_raw_mode(path_stat.st_mode) != FileType::RegularFile
            || path_stat.st_dev as u64 != current.metadata.dev()
            || path_stat.st_ino as u64 != current.metadata.ino()
        {
            return Err(FileConflict::Changed.into());
        }
        let temporary_stat =
            fs::statat(&parent, temporary_name.as_str(), AtFlags::SYMLINK_NOFOLLOW)?;
        ensure!(
            FileType::from_raw_mode(temporary_stat.st_mode) == FileType::RegularFile
                && temporary_stat.st_dev as u64 == temporary_identity.dev()
                && temporary_stat.st_ino as u64 == temporary_identity.ino()
                && temporary.metadata()?.nlink() == 1,
            "temporary file changed before replacement"
        );
        fs::renameat(&parent, temporary_name.as_str(), &parent, *name)?;
        finish_publication(&parent, name, None)
    }

    /// Publish a newly written file with a no-replace hard link. If the name
    /// already exists, including a link, it is never overwritten.
    #[cfg(target_os = "macos")]
    pub fn create_text(&self, path: &Path, text: &str) -> Result<TextFile> {
        ensure!(
            text.len() as u64 <= MAX_FILE_BYTES && !text.contains('\0'),
            "invalid text content"
        );
        let components = relative_components(path)?;
        let (name, parents) = components.split_last().context("file path is empty")?;
        let parent = open_directory(&self.root, parents)?;
        let temporary_name = format!(".acp-local-ide-{}.tmp", uuid::Uuid::new_v4());
        let fd = fs::openat(
            &parent,
            temporary_name.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_bits_truncate(0o600),
        )?;
        let mut temporary = File::from(fd);
        let meta = temporary.metadata()?;
        let cleanup = TemporaryFile {
            parent: &parent,
            name: &temporary_name,
            dev: meta.dev(),
            ino: meta.ino(),
        };
        temporary.write_all(text.as_bytes())?;
        temporary.sync_all()?;
        let stat = fs::statat(&parent, temporary_name.as_str(), AtFlags::SYMLINK_NOFOLLOW)?;
        ensure!(
            FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
                && stat.st_dev as u64 == meta.dev()
                && stat.st_ino as u64 == meta.ino()
                && temporary.metadata()?.nlink() == 1,
            "temporary file changed before creation"
        );
        let linked = fs::linkat(
            &parent,
            temporary_name.as_str(),
            &parent,
            *name,
            AtFlags::empty(),
        );
        if let Err(error) = linked {
            if error == rustix::io::Errno::EXIST {
                return Err(FileConflict::Exists.into());
            }
            return Err(error).context("file could not be created");
        }
        finish_publication(&parent, name, Some(&cleanup))
    }
}

struct OpenedText {
    file: File,
    metadata: std::fs::Metadata,
    text: TextFile,
}

fn read_text_at(parent: &OwnedFd, name: &std::ffi::OsStr, writable: bool) -> Result<OpenedText> {
    let fd = fs::openat(
        parent,
        name,
        (if writable {
            OFlags::RDWR
        } else {
            OFlags::RDONLY
        }) | OFlags::NOFOLLOW
            | OFlags::CLOEXEC
            | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(file_open_error)?;
    let mut file = File::from(fd);
    let before = file.metadata()?;
    ensure!(
        before.is_file() && before.nlink() == 1,
        "only unshared regular files can be opened"
    );
    ensure!(before.len() <= MAX_FILE_BYTES, FileReadTooLarge);
    let mut bytes = Vec::new();
    (&mut file)
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_FILE_BYTES,
        "file exceeds the text size limit"
    );
    let after = file.metadata()?;
    ensure!(
        identity(&before) == identity(&after),
        "file changed while being read"
    );
    ensure!(!bytes.contains(&0), "binary files cannot be opened as text");
    let mut digest = Sha256::new();
    for part in identity(&after) {
        digest.update(part.to_le_bytes());
    }
    digest.update(&bytes);
    let version = format!("{:x}", digest.finalize());
    let has_bom = bytes.starts_with(&[0xef, 0xbb, 0xbf]);
    let text = String::from_utf8(bytes).context("file is not valid UTF-8")?;
    let text = TextFile {
        bytes: text.len(),
        text,
        version,
        has_bom,
        executable: after.mode() & 0o111 != 0,
    };
    Ok(OpenedText {
        file,
        metadata: after,
        text,
    })
}

#[cfg(target_os = "macos")]
fn preserve_text_format(original: &TextFile, content: &str) -> String {
    let mut result = content.to_owned();
    if original.has_bom && !result.starts_with('\u{feff}') {
        result.insert(0, '\u{feff}');
    }
    let without_crlf = original.text.replace("\r\n", "");
    if original.text.contains("\r\n")
        && !without_crlf.contains(['\r', '\n'])
        && !result.contains('\r')
    {
        result = result.replace('\n', "\r\n");
    }
    result
}

#[cfg(target_os = "macos")]
fn copy_metadata(source: &File, destination: &File) -> Result<()> {
    let state = fs::copyfile_state_alloc()?;
    // SAFETY: state was allocated above, both file descriptors are open, and
    // this invocation frees the state exactly once after fcopyfile returns.
    let result = unsafe { fs::fcopyfile(source, destination, state, fs::CopyfileFlags::METADATA) };
    // SAFETY: state was allocated above and has not yet been freed.
    let freed = unsafe { fs::copyfile_state_free(state) };
    result.context("copy file metadata")?;
    freed.context("release metadata copy state")?;
    Ok(())
}

#[cfg(target_os = "macos")]
struct TemporaryFile<'a> {
    parent: &'a OwnedFd,
    name: &'a str,
    dev: u64,
    ino: u64,
}

#[cfg(target_os = "macos")]
impl TemporaryFile<'_> {
    fn remove(&self) -> Result<()> {
        let stat = fs::statat(self.parent, self.name, AtFlags::SYMLINK_NOFOLLOW)?;
        ensure!(
            FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
                && stat.st_dev as u64 == self.dev
                && stat.st_ino as u64 == self.ino,
            "temporary file was replaced"
        );
        fs::unlinkat(self.parent, self.name, AtFlags::empty())?;
        Ok(())
    }
}

#[cfg(target_os = "macos")]
impl Drop for TemporaryFile<'_> {
    fn drop(&mut self) {
        let _ = self.remove();
    }
}

fn identity(metadata: &std::fs::Metadata) -> [u64; 8] {
    [
        metadata.dev(),
        metadata.ino(),
        metadata.nlink(),
        metadata.len(),
        metadata.mtime() as u64,
        metadata.mtime_nsec() as u64,
        metadata.ctime() as u64,
        metadata.ctime_nsec() as u64,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn file_open_errors_distinguish_missing_denied_and_other_failures() {
        for (error, expected) in [
            (rustix::io::Errno::NOENT, FileAccessError::Missing),
            (rustix::io::Errno::ACCESS, FileAccessError::Denied),
            (rustix::io::Errno::PERM, FileAccessError::Denied),
        ] {
            assert_eq!(
                file_open_error(error).downcast_ref::<FileAccessError>(),
                Some(&expected)
            );
        }
        assert!(
            file_open_error(rustix::io::Errno::LOOP)
                .downcast_ref::<FileAccessError>()
                .is_none()
        );
    }

    #[test]
    fn workspace_root_open_preserves_missing_and_link_boundaries() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = std::fs::canonicalize(temp.path())?;
        let missing = match WorkspaceFiles::open(&root.join("missing")) {
            Ok(_) => panic!("missing workspace was opened"),
            Err(error) => error,
        };
        assert_eq!(
            missing.downcast_ref::<FileAccessError>(),
            Some(&FileAccessError::Missing)
        );
        std::fs::create_dir(root.join("real"))?;
        symlink("real", root.join("link"))?;
        assert!(WorkspaceFiles::open(&root.join("link")).is_err());
        Ok(())
    }

    #[test]
    fn paginates_and_refuses_escape_symlinks_hardlinks_and_binary() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("project");
        let outside = temp.path().join("outside.txt");
        std::fs::create_dir(&root)?;
        std::fs::write(&outside, "outside")?;
        std::fs::write(root.join("a.txt"), "\u{feff}hello\r\nworld\r\n")?;
        std::fs::create_dir(root.join("sub"))?;
        std::fs::write(root.join("sub/b.txt"), "safe")?;
        std::fs::write(root.join("binary"), b"a\0b")?;
        std::fs::hard_link(&outside, root.join("hardlink"))?;
        symlink(&outside, root.join("link"))?;
        symlink(&root, temp.path().join("root-link"))?;
        let files = WorkspaceFiles::open(&std::fs::canonicalize(&root)?)?;
        assert!(WorkspaceFiles::open(&temp.path().join("root-link")).is_err());
        let first = files.list(Path::new(""), None, 2)?;
        assert_eq!(
            first
                .entries
                .iter()
                .map(|e| e.name.as_str())
                .collect::<Vec<_>>(),
            ["a.txt", "binary"]
        );
        let second = files.list(Path::new(""), first.next_after.as_deref(), 2)?;
        assert_eq!(
            second
                .entries
                .iter()
                .map(|e| e.name.as_str())
                .collect::<Vec<_>>(),
            ["hardlink", "link"]
        );
        assert_eq!(second.entries[1].kind, "link");
        let content = files.read_text(Path::new("a.txt"))?;
        assert!(content.has_bom);
        assert_eq!(content.text, "\u{feff}hello\r\nworld\r\n");
        assert_eq!(files.read_text(Path::new("sub/b.txt"))?.text, "safe");
        assert!(files.read_text(Path::new("link")).is_err());
        assert!(files.read_text(Path::new("hardlink")).is_err());
        assert!(files.read_text(Path::new("binary")).is_err());
        assert!(files.read_text(Path::new("../outside.txt")).is_err());
        assert!(files.read_text(&outside).is_err());
        assert!(files.list(Path::new("sub/../../"), None, 2).is_err());
        Ok(())
    }

    #[test]
    fn refuses_oversized_and_invalid_utf8_text() -> Result<()> {
        let temp = tempfile::tempdir()?;
        std::fs::write(
            temp.path().join("large"),
            vec![b'a'; MAX_FILE_BYTES as usize + 1],
        )?;
        std::fs::write(temp.path().join("invalid"), [0xff, 0xfe])?;
        let files = WorkspaceFiles::open(&std::fs::canonicalize(temp.path())?)?;
        assert!(files.read_text(Path::new("large")).is_err());
        assert!(files.read_text(Path::new("invalid")).is_err());
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn save_detects_conflicts_and_preserves_bom_crlf_mode_and_attributes() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        let root = std::fs::canonicalize(temp.path())?;
        let file = root.join("script.txt");
        std::fs::write(&file, "\u{feff}first\r\nsecond\r\n")?;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o751))?;
        let attribute = "com.example.acp-local-ide.test";
        fs::fsetxattr(
            File::open(&file)?,
            attribute,
            b"sample",
            fs::XattrFlags::empty(),
        )?;
        let files = WorkspaceFiles::open(&root)?;
        let first = files.read_text(Path::new("script.txt"))?;
        std::fs::write(&file, "external update")?;
        assert!(
            files
                .save_text(Path::new("script.txt"), &first.version, "my edit")
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(&file)?, "external update");
        std::fs::write(&file, "\u{feff}first\r\nsecond\r\n")?;
        let current = files.read_text(Path::new("script.txt"))?;
        let saved =
            files.save_text(Path::new("script.txt"), &current.version, "edited\nlines\n")?;
        assert_eq!(saved.text, "\u{feff}edited\r\nlines\r\n");
        assert_eq!(
            std::fs::metadata(&file)?.permissions().mode() & 0o777,
            0o751
        );
        let mut attribute_value = [0_u8; 32];
        let n = fs::fgetxattr(File::open(&file)?, attribute, &mut attribute_value)?;
        assert_eq!(&attribute_value[..n], b"sample");
        assert!(std::fs::read_dir(&root)?.all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".acp-local-ide-")
        }));
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn save_refuses_a_file_replaced_by_a_link() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = std::fs::canonicalize(temp.path())?;
        let outside = root.join("outside");
        let file = root.join("file");
        std::fs::write(&outside, "do not change")?;
        std::fs::write(&file, "initial")?;
        let files = WorkspaceFiles::open(&root)?;
        let initial = files.read_text(Path::new("file"))?;
        std::fs::remove_file(&file)?;
        symlink(&outside, &file)?;
        assert!(
            files
                .save_text(Path::new("file"), &initial.version, "overwrite")
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(outside)?, "do not change");
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn new_file_creation_never_overwrites_existing_file_or_link() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = std::fs::canonicalize(temp.path())?;
        let outside = root.join("existing");
        std::fs::write(&outside, "keep")?;
        symlink(&outside, root.join("link"))?;
        let files = WorkspaceFiles::open(&root)?;
        assert!(files.create_text(Path::new("existing"), "replace").is_err());
        assert!(files.create_text(Path::new("link"), "replace").is_err());
        assert_eq!(std::fs::read_to_string(&outside)?, "keep");
        let created = files.create_text(Path::new("new.txt"), "new content\n")?;
        assert_eq!(created.text, "new content\n");
        assert!(files.create_text(Path::new("new.txt"), "replace").is_err());
        assert_eq!(
            std::fs::read_to_string(root.join("new.txt"))?,
            "new content\n"
        );
        assert!(std::fs::read_dir(&root)?.all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".acp-local-ide-")
        }));
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn post_publication_failure_is_unverified_and_keeps_file() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let file = temp.path().join("published");
        std::fs::write(&file, "published content")?;
        std::fs::hard_link(&file, temp.path().join("other-link"))?;
        let parent = fs::open(temp.path(), directories(), Mode::empty())?;
        let error = finish_publication(&parent, "published".as_ref(), None)
            .err()
            .unwrap();
        assert!(error.downcast_ref::<FilePublishedUnverified>().is_some());
        assert_eq!(std::fs::read_to_string(&file)?, "published content");

        let missing_cleanup = TemporaryFile {
            parent: &parent,
            name: "missing-temp",
            dev: 0,
            ino: 0,
        };
        let error = finish_publication(&parent, "published".as_ref(), Some(&missing_cleanup))
            .err()
            .unwrap();
        assert!(error.downcast_ref::<FilePublishedUnverified>().is_some());
        assert_eq!(std::fs::read_to_string(&file)?, "published content");
        Ok(())
    }
}
