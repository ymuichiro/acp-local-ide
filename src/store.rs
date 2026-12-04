//! Private SQLite storage. Legacy stores are not opened implicitly; the
//! separate migration path works on an explicit copy and retains the source.

use anyhow::{Context, Result, bail, ensure};
#[cfg(any(unix, test))]
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
#[cfg(not(windows))]
use rusqlite::OpenFlags;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::Write;
#[cfg(unix)]
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use uuid::Uuid;

use crate::media::MediaInfo;
#[cfg(any(unix, windows))]
use crate::media::MediaInspection;
#[cfg(any(unix, windows))]
use crate::media::{MediaStore, ValidatedMedia};
use crate::provider::FusionRequest;
use crate::replay_archive::{
    ReplayArchive, ReplayCaptureIdentity, ReplayCaptureStats, ReplayPage, ReplayPageEntry,
};

pub struct RequestedSettingsUpdate<'a> {
    pub expected_context: Option<&'a Value>,
    pub expected_fusion: Option<&'a Value>,
    pub expected_legacy_fusion: Option<&'a Value>,
    pub context: Option<&'a str>,
    pub fusion: Option<&'a FusionRequest>,
}

/// Events inserted through this handle share one SQLite transaction. Image
/// files are stored separately and may remain unreferenced if it rolls back.
pub(crate) struct EventBatch<'a> {
    db: &'a Connection,
    store: &'a Store,
}

impl EventBatch<'_> {
    pub(crate) fn append_update(
        &self,
        session: i64,
        payload: &Value,
        media: &[MediaInfo],
    ) -> Result<i64> {
        #[cfg(not(any(unix, windows)))]
        ensure!(media.is_empty(), "images are unsupported on this platform");
        let references: Vec<_> = media
            .iter()
            .map(|image| (image.asset_id.as_str(), image.mime_type, image.size))
            .collect();
        Store::insert_event_with_media(self.db, Some(session), "update", payload, &references)
    }

    pub(crate) fn replay_recovery_plan(
        &self,
        archive: &ReplayArchive,
        identity: &ReplayCaptureIdentity<'_>,
        basis: &HistoryCursor,
    ) -> Result<ReplayRecoveryPlan> {
        self.store
            .replay_recovery_plan_inside(archive, identity, basis)
    }
}

pub(crate) const SCHEMA_VERSION: i64 = 9;
pub(crate) const RUST_LOCK_RUNTIME: &str = "rust-preview-v2";
#[cfg(any(unix, windows))]
pub(crate) const RUST_RECEIPT_LOCK_RUNTIME: &str = "rust-preview-v3";
pub(crate) const DB_NAME: &str = "acp-local-ide.sqlite3";
pub(crate) const SQLITE_STATE_NAMES: [&str; 4] = [
    DB_NAME,
    "acp-local-ide.sqlite3-wal",
    "acp-local-ide.sqlite3-shm",
    "acp-local-ide.sqlite3-journal",
];

#[cfg(not(windows))]
fn ensure_no_sqlite_state(directory: &Path) -> Result<()> {
    for name in SQLITE_STATE_NAMES {
        ensure!(
            matches!(fs::symlink_metadata(directory.join(name)), Err(ref e) if e.kind() == std::io::ErrorKind::NotFound),
            "SQLite state exists or cannot be inspected: {name}; refusing to create a new database"
        );
    }
    Ok(())
}

#[cfg(unix)]
pub fn directory_identity(path: &Path) -> Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_dir() && !meta.file_type().is_symlink() && fs::canonicalize(path)? == path,
        "directory changed or is unavailable"
    );
    Ok((meta.dev(), meta.ino()))
}

/// Refuse a canonical data path whose directory entries can be replaced by
/// another ordinary user under Unix mode bits. This is an additional check,
/// not an ACL, mount-point, or same-user adversary guarantee.
#[cfg(unix)]
pub(crate) fn verify_data_path_mode_ancestors(path: &Path, private_leaf: bool) -> Result<()> {
    open_verified_data_path_ancestors(path, private_leaf).map(drop)
}

#[cfg(unix)]
pub(crate) fn verify_open_data_directory(fd: impl std::os::fd::AsFd, private: bool) -> Result<()> {
    use rustix::fs::{FileType, fstat};
    let metadata = fstat(&fd)?;
    // SAFETY: geteuid has no preconditions.
    let user = unsafe { libc::geteuid() };
    ensure!(
        FileType::from_raw_mode(metadata.st_mode) == FileType::Directory,
        "data path ancestor is not a directory"
    );
    ensure!(
        metadata.st_uid == 0 || metadata.st_uid == user,
        "data path has an ancestor owned by another user"
    );
    let mode = metadata.st_mode;
    ensure!(
        mode & 0o022 == 0 || mode & 0o1000 != 0,
        "data path has a writable ancestor without sticky protection"
    );
    if private {
        ensure!(
            metadata.st_uid == user && mode & 0o077 == 0,
            "data directory must be private and owned by the current user"
        );
    }
    #[cfg(target_os = "macos")]
    crate::macos_acl::verify(&fd, private)?;
    Ok(())
}

/// Open the final component of a canonical path while checking each opened
/// ancestor. Callers can keep the descriptor for subsequent relative I/O.
#[cfg(unix)]
pub(crate) fn open_verified_data_path_ancestors(
    path: &Path,
    private_leaf: bool,
) -> Result<std::os::fd::OwnedFd> {
    use rustix::fs::{Mode, OFlags, open, openat};
    use std::path::Component;

    // A search-only descriptor permits fstat/openat without requiring the
    // ability to list ancestor directories. This also works when a sandbox
    // denies reading their contents but permits traversal.
    #[cfg(target_os = "macos")]
    let access = OFlags::from_bits_retain(libc::O_SEARCH as u32);
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let access = OFlags::PATH;
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "android")))]
    let access = OFlags::RDONLY;
    let flags = access | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut current = open("/", flags, Mode::empty())?;
    verify_open_data_directory(&current, false)?;
    let mut components = path.components().peekable();
    ensure!(
        components.next() == Some(Component::RootDir),
        "data path must be absolute"
    );
    while let Some(component) = components.next() {
        let Component::Normal(name) = component else {
            bail!("data path must be canonical");
        };
        current = openat(&current, name, flags, Mode::empty())?;
        verify_open_data_directory(&current, private_leaf && components.peek().is_none())?;
    }
    Ok(current)
}

#[cfg(any(windows, test))]
pub(crate) fn windows_identity_filesystem_supported(name: &[u16]) -> bool {
    let Some(end) = name.iter().position(|unit| *unit == 0) else {
        return false;
    };
    String::from_utf16(&name[..end]).is_ok_and(|text| text.eq_ignore_ascii_case("NTFS"))
}

#[cfg(windows)]
pub fn directory_identity(path: &Path) -> Result<(u64, u64)> {
    use std::os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    };
    use std::path::{Component, Prefix};
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
        GetFileInformationByHandle, GetVolumeInformationByHandleW, SECURITY_IDENTIFICATION,
    };
    ensure!(
        path.is_absolute()
            && matches!(path.components().next(),
            Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))),
        "workspace requires an absolute disk path"
    );
    let file = OpenOptions::new()
        .access_mode(0)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .security_qos_flags(SECURITY_IDENTIFICATION)
        .open(path)?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_dir()
            && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
            && fs::canonicalize(path)? == path,
        "directory changed or is unavailable"
    );
    // The 64-bit index is not guaranteed unique on ReFS, and FAT IDs can
    // change. Until the storage schema supports full 128-bit IDs, accept only
    // NTFS and still treat deletion/reuse as a known limitation.
    let mut filesystem = [0u16; 32];
    // SAFETY: file owns a valid handle; optional outputs are null; filesystem
    // is a live writable array of exactly the specified UTF-16 length.
    let volume_ok = unsafe {
        GetVolumeInformationByHandleW(
            file.as_raw_handle().cast(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            filesystem.as_mut_ptr(),
            filesystem.len() as u32,
        )
    };
    if volume_ok == 0 {
        return Err(std::io::Error::last_os_error()).context("read workspace filesystem");
    }
    ensure!(
        windows_identity_filesystem_supported(&filesystem),
        "workspace identity requires NTFS"
    );
    let mut information = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // SAFETY: file owns a valid handle for the duration of the call and the
    // output points to properly aligned writable storage of the required size.
    let ok = unsafe {
        GetFileInformationByHandle(file.as_raw_handle().cast(), information.as_mut_ptr())
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error()).context("read workspace identity");
    }
    // SAFETY: the successful call initialized the entire output structure.
    let information = unsafe { information.assume_init() };
    let index =
        (u64::from(information.nFileIndexHigh) << 32) | u64::from(information.nFileIndexLow);
    ensure!(index != 0, "workspace file identity is unavailable");
    Ok((u64::from(information.dwVolumeSerialNumber), index))
}

#[cfg(not(any(unix, windows)))]
pub fn directory_identity(_path: &Path) -> Result<(u64, u64)> {
    bail!("directory identity validation is not implemented for this platform")
}

#[cfg(unix)]
fn protect_open_directory(directory: &fs::File) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let meta = directory.metadata()?;
    ensure!(meta.is_dir(), "data directory must be a real directory");
    // SAFETY: geteuid has no preconditions and returns the current process's effective UID.
    ensure!(
        meta.uid() == unsafe { libc::geteuid() },
        "data directory has a different owner"
    );
    directory.set_permissions(fs::Permissions::from_mode(0o700))?;
    Ok(())
}

pub(crate) fn private_directory(path: &Path) -> Result<()> {
    open_private_directory(path).map(drop)
}

#[cfg(unix)]
fn open_private_directory(path: &Path) -> Result<fs::File> {
    open_private_directory_inner(path, || Ok(()), || Ok(()))
}

#[cfg(unix)]
fn open_existing_private_directory(path: &Path) -> Result<fs::File> {
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink(),
        "existing real data directory required"
    );
    let canonical = fs::canonicalize(path)?;
    let handle = open_verified_data_path_ancestors(&canonical, true)?;
    verify_directory_handle(path, &handle, true)?;
    Ok(fs::File::from(handle))
}

#[cfg(not(unix))]
fn open_private_directory(_path: &Path) -> Result<fs::File> {
    // Do not create a path before Windows user-only ACLs are implemented.
    bail!("private data directory ACLs are not yet implemented for this platform")
}

#[cfg(not(any(unix, windows)))]
fn open_existing_private_directory(_path: &Path) -> Result<fs::File> {
    bail!("private data directory ACLs are not yet implemented for this platform")
}

#[cfg(unix)]
fn open_private_directory_inner(
    path: &Path,
    after_parent_open: impl FnOnce() -> Result<()>,
    after_directory_open: impl FnOnce() -> Result<()>,
) -> Result<fs::File> {
    use rustix::fs::{Mode, OFlags, mkdirat, openat};
    use rustix::io::Errno;
    use std::os::unix::fs::MetadataExt;

    let absolute = if path.is_absolute() {
        path.to_owned()
    } else {
        std::env::current_dir()?.join(path)
    };
    let parent_path = absolute
        .parent()
        .context("data directory parent is missing")?;
    let name = absolute
        .file_name()
        .context("data directory name is missing")?;
    let mut ancestor = parent_path.to_path_buf();
    let mut missing = Vec::new();
    let resolved = loop {
        match fs::canonicalize(&ancestor) {
            Ok(resolved) => break resolved,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                missing.push(
                    ancestor
                        .file_name()
                        .context("invalid missing data directory component")?
                        .to_owned(),
                );
                ancestor = ancestor
                    .parent()
                    .context("data path ancestor is missing")?
                    .to_path_buf();
            }
            Err(error) => return Err(error).context("resolve data path ancestor"),
        }
    };
    let mut directory = open_verified_data_path_ancestors(&resolved, false)?;
    let mut resolved_parent = resolved;
    for component in missing.iter().rev() {
        verify_directory_handle(&resolved_parent, &directory, false)?;
        match mkdirat(&directory, component, Mode::from_bits_truncate(0o700)) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(error) => return Err(error).context("create data directory ancestor"),
        }
        directory = openat(
            &directory,
            component,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        verify_open_data_directory(&directory, false)?;
        resolved_parent.push(component);
        verify_directory_handle(&resolved_parent, &directory, true)?;
    }
    after_parent_open()?;
    verify_directory_handle(parent_path, &directory, false)?;
    ensure!(
        fs::canonicalize(parent_path)? == resolved_parent,
        "data parent path changed during initialization"
    );
    match mkdirat(&directory, name, Mode::from_bits_truncate(0o700)) {
        Ok(()) | Err(Errno::EXIST) => {}
        Err(error) => return Err(error).context("create data directory"),
    }
    let fd = openat(
        &directory,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let result = fs::File::from(fd);
    let metadata = result.metadata()?;
    // SAFETY: geteuid has no preconditions.
    ensure!(
        metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o022 == 0,
        "data directory must be owned by the current user and not writable by others"
    );
    #[cfg(target_os = "macos")]
    crate::macos_acl::verify(&result, true)?;
    after_directory_open()?;
    verify_directory_handle(parent_path, &directory, false)?;
    verify_directory_handle(&absolute, &result, true)?;
    protect_open_directory(&result)?;
    verify_open_data_directory(&result, true)?;
    verify_directory_handle(parent_path, &directory, false)?;
    verify_directory_handle(&absolute, &result, true)?;
    Ok(result)
}

#[cfg(unix)]
fn verify_directory_handle(
    path: &Path,
    directory: impl std::os::fd::AsFd,
    reject_leaf_symlink: bool,
) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let metadata = if reject_leaf_symlink {
        fs::symlink_metadata(path)?
    } else {
        fs::metadata(path)?
    };
    let opened = rustix::fs::fstat(directory)?;
    ensure!(
        metadata.is_dir()
            && (!reject_leaf_symlink || !metadata.file_type().is_symlink())
            && metadata.dev() == opened.st_dev as u64
            && metadata.ino() == opened.st_ino,
        "data directory path changed during initialization"
    );
    Ok(())
}

#[cfg(unix)]
pub(crate) fn private_database_identity(path: &Path) -> Result<(u64, u64)> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    // SAFETY: geteuid has no preconditions.
    ensure!(
        meta.is_file()
            && !meta.file_type().is_symlink()
            && meta.uid() == unsafe { libc::geteuid() }
            && meta.nlink() == 1
            && meta.mode() & 0o077 == 0,
        "database must be an owner-controlled private regular file"
    );
    #[cfg(target_os = "macos")]
    crate::macos_acl::verify(&file, true)?;
    Ok((meta.dev(), meta.ino()))
}

#[cfg(unix)]
pub(crate) fn verify_existing_sqlite_sidecars(directory: &Path) -> Result<()> {
    for name in &SQLITE_STATE_NAMES[1..] {
        let path = directory.join(name);
        match fs::symlink_metadata(&path) {
            Ok(_) => {
                private_database_identity(&path)
                    .with_context(|| format!("unsafe SQLite sidecar: {name}"))?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

pub(crate) fn private_create_new(path: &Path) -> Result<fs::File> {
    private_create_new_with_read(path, false)
}

fn private_create_new_with_read(path: &Path, readable: bool) -> Result<fs::File> {
    let mut opts = OpenOptions::new();
    opts.read(readable).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    opts.open(path)
        .with_context(|| format!("create {}", path.display()))
}

/// Compatible with the existing application's exclusive instance.lock name.
/// An existing lock is never removed unless it belongs to this instance.
pub(crate) struct InstanceLock {
    path: PathBuf,
    owner: String,
    file: fs::File,
    initialized: bool,
    agent_processes_possible: bool,
    runtime: &'static str,
    #[cfg(unix)]
    journal: Option<crate::launch_receipts::Journal>,
    agent_cleanup_unconfirmed: Arc<AtomicBool>,
    probe_cleanup_unconfirmed: Arc<AtomicBool>,
    #[cfg(unix)]
    identity: (u64, u64),
}

impl InstanceLock {
    pub(crate) fn is_for_directory(&self, directory: &Path) -> bool {
        self.path.parent() == Some(directory)
    }

    pub(crate) fn acquire(directory: &Path) -> Result<Self> {
        let path = directory.join("instance.lock");
        let owner = Uuid::new_v4().to_string();
        // Keep the created lock readable so cleanup never reopens its path.
        #[cfg(unix)]
        let file = private_create_new_with_read(&path, true);
        #[cfg(not(unix))]
        let file = private_create_new(&path);
        let file = file.context("data directory is locked or cannot be safely locked")?;
        #[cfg(unix)]
        let identity = {
            use std::os::unix::fs::MetadataExt;
            let metadata = file.metadata()?;
            (metadata.dev(), metadata.ino())
        };
        let mut lock = Self {
            path,
            owner,
            file,
            initialized: false,
            agent_processes_possible: false,
            runtime: RUST_LOCK_RUNTIME,
            #[cfg(unix)]
            journal: None,
            agent_cleanup_unconfirmed: Arc::new(AtomicBool::new(false)),
            probe_cleanup_unconfirmed: Arc::new(AtomicBool::new(false)),
            #[cfg(unix)]
            identity,
        };
        // A participating legacy Node store must not treat an abandoned Rust
        // lock as its own: the agent or its descendants may still be running.
        let record = serde_json::json!({
            "pid": std::process::id(), "owner": lock.owner,
            "runtime": RUST_LOCK_RUNTIME, "agentProcessesPossible": false
        });
        serde_json::to_writer(&mut lock.file, &record)?;
        lock.file.write_all(b"\n")?;
        lock.file.sync_all()?;
        lock.initialized = true;
        Ok(lock)
    }

    /// Persist this transition before any CLI probe or ACP process can start.
    /// The started bit never reverts. Managed launches additionally create a
    /// durable receipt journal, while any direct launch leaves v2 recovery
    /// conservative for the rest of this lock's lifetime.
    #[cfg(not(windows))]
    fn mark_agent_processes_possible(&mut self, supervised: bool) -> Result<()> {
        #[cfg(not(unix))]
        {
            let _ = supervised;
            bail!("lock transition is unavailable on this platform");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            fn verify(file: &fs::File, path: &Path, identity: (u64, u64)) -> Result<()> {
                let open = file.metadata()?;
                let visible = fs::symlink_metadata(path)?;
                // SAFETY: geteuid has no preconditions.
                let uid = unsafe { libc::geteuid() };
                ensure!(
                    open.is_file()
                        && visible.is_file()
                        && !visible.file_type().is_symlink()
                        && open.uid() == uid
                        && visible.uid() == uid
                        && open.nlink() == 1
                        && visible.nlink() == 1
                        && open.mode() & 0o077 == 0
                        && visible.mode() & 0o077 == 0
                        && (open.dev(), open.ino()) == identity
                        && (visible.dev(), visible.ino()) == identity,
                    "instance lock changed before agent launch"
                );
                Ok(())
            }
            verify(&self.file, &self.path, self.identity)?;
            use std::os::unix::fs::OpenOptionsExt;
            let mut reader = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&self.path)?;
            verify(&reader, &self.path, self.identity)?;
            let mut existing = Vec::new();
            (&mut reader).take(1025).read_to_end(&mut existing)?;
            let mut expected = serde_json::to_vec(&serde_json::json!({"pid":std::process::id(),
                "owner":self.owner, "runtime":self.runtime, "agentProcessesPossible":self.agent_processes_possible}))?;
            expected.push(b'\n');
            ensure!(
                existing == expected,
                "instance lock contents changed before agent launch"
            );
            verify(&reader, &self.path, self.identity)?;
            if self.agent_processes_possible && (supervised || self.runtime == RUST_LOCK_RUNTIME) {
                return Ok(());
            }
            let next_runtime = if supervised && !self.agent_processes_possible {
                let directory = self.path.parent().context("lock parent unavailable")?;
                self.journal = Some(crate::launch_receipts::Journal::create(
                    directory,
                    &self.owner,
                )?);
                RUST_RECEIPT_LOCK_RUNTIME
            } else {
                // A direct child is not covered by the managed journal.
                RUST_LOCK_RUNTIME
            };
            let record = serde_json::json!({"pid":std::process::id(), "owner":self.owner,
                "runtime":next_runtime, "agentProcessesPossible":true});
            let mut expected = serde_json::to_vec(&record)?;
            expected.push(b'\n');
            self.file.set_len(0)?;
            self.file.seek(SeekFrom::Start(0))?;
            self.file.write_all(&expected)?;
            self.file.sync_all()?;
            reader.seek(SeekFrom::Start(0))?;
            let mut written = Vec::new();
            (&mut reader).take(1025).read_to_end(&mut written)?;
            ensure!(
                written == expected,
                "instance lock contents changed during agent launch"
            );
            verify(&reader, &self.path, self.identity)?;
            verify(&self.file, &self.path, self.identity)?;
            self.agent_processes_possible = true;
            self.runtime = next_runtime;
            Ok(())
        }
    }
}

#[cfg(unix)]
impl InstanceLock {
    fn same_lock_metadata(a: &fs::Metadata, b: &fs::Metadata) -> bool {
        use std::os::unix::fs::MetadataExt;
        a.dev() == b.dev()
            && a.ino() == b.ino()
            && a.uid() == b.uid()
            && a.gid() == b.gid()
            && a.mode() == b.mode()
            && a.nlink() == b.nlink()
            && a.len() == b.len()
            && a.mtime() == b.mtime()
            && a.mtime_nsec() == b.mtime_nsec()
            && a.ctime() == b.ctime()
            && a.ctime_nsec() == b.ctime_nsec()
    }

    fn held_lock_matches(&self, expected: &fs::Metadata) -> bool {
        self.file
            .metadata()
            .is_ok_and(|current| Self::same_lock_metadata(expected, &current))
    }

    fn visible_lock_is_ours(&self) -> bool {
        let Ok(meta) = fs::symlink_metadata(&self.path) else {
            return false;
        };
        if !meta.is_file() || meta.file_type().is_symlink() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if (meta.dev(), meta.ino()) != self.identity {
                return false;
            }
        }
        true
    }

    fn cleanup_with_hooks(
        &mut self,
        after_check: impl FnOnce(),
        after_read: impl FnOnce(),
        remove_file: impl FnOnce(&Path) -> std::io::Result<()>,
    ) {
        // A dropped ACP connection or capability probe is not evidence that
        // the respective child and its original process group have stopped.
        if self.agent_cleanup_unconfirmed.load(Ordering::Acquire)
            || self.probe_cleanup_unconfirmed.load(Ordering::Acquire)
        {
            return;
        }
        // A replacement, malformed, or symlinked lock must not be removed.
        if !self.visible_lock_is_ours() {
            return;
        }
        after_check();
        let Ok(before) = self.file.metadata() else {
            return;
        };
        if !before.is_file() || before.len() > 1024 {
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            // SAFETY: geteuid has no preconditions.
            let uid = unsafe { libc::geteuid() };
            if (before.dev(), before.ino()) != self.identity
                || before.uid() != uid
                || before.nlink() != 1
                || before.mode() & 0o077 != 0
            {
                return;
            }
        }
        if self.file.seek(SeekFrom::Start(0)).is_err() {
            return;
        }
        let mut bytes = Vec::new();
        if (&mut self.file).take(1025).read_to_end(&mut bytes).is_err() || bytes.len() > 1024 {
            return;
        }
        let Ok(after) = self.file.metadata() else {
            return;
        };
        if !Self::same_lock_metadata(&before, &after) || after.len() != bytes.len() as u64 {
            return;
        }
        after_read();
        // Only an incomplete initial creation is known to be ours. A later
        // malformed record may have changed while an agent was running.
        let belongs_to_us = if !self.initialized {
            true
        } else {
            let mut expected = match serde_json::to_vec(&serde_json::json!({
                "pid": std::process::id(), "owner": self.owner,
                "runtime": self.runtime, "agentProcessesPossible": self.agent_processes_possible
            })) {
                Ok(bytes) => bytes,
                Err(_) => return,
            };
            expected.push(b'\n');
            bytes == expected
        };
        if !belongs_to_us || !self.held_lock_matches(&after) || !self.visible_lock_is_ours() {
            return;
        }
        // Verify without consuming recovery evidence: if removing the lock
        // fails, a later recovery still needs the complete journal.
        if let Some(journal) = &self.journal
            && journal.verify_finished().is_err()
        {
            return;
        }
        // This narrows replacement races, but POSIX unlink still acts on a
        // name and cannot atomically compare it with the held descriptor.
        if self.held_lock_matches(&after)
            && self.visible_lock_is_ours()
            && remove_file(&self.path).is_ok()
            && let Some(journal) = &self.journal
        {
            // If cleanup fails, retain the finished journal for inspection
            // rather than losing recovery evidence before unlink.
            let _ = journal.remove_finished();
        }
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        self.cleanup_with_hooks(|| {}, || {}, |path| fs::remove_file(path));
        #[cfg(not(unix))]
        {
            // Keep the existing non-Unix behavior; Windows' active store uses
            // a separate handle-based lock implementation.
            if self.agent_cleanup_unconfirmed.load(Ordering::Acquire)
                || self.probe_cleanup_unconfirmed.load(Ordering::Acquire)
            {
                return;
            }
            let Ok(meta) = fs::symlink_metadata(&self.path) else {
                return;
            };
            if !meta.is_file() || meta.file_type().is_symlink() {
                return;
            }
            let Ok(bytes) = fs::read(&self.path) else {
                return;
            };
            let belongs_to_us = if !self.initialized {
                true
            } else {
                let mut expected = match serde_json::to_vec(&serde_json::json!({
                    "pid": std::process::id(), "owner": self.owner,
                    "runtime": self.runtime, "agentProcessesPossible": self.agent_processes_possible
                })) {
                    Ok(bytes) => bytes,
                    Err(_) => return,
                };
                expected.push(b'\n');
                bytes == expected
            };
            if belongs_to_us {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}

pub struct Store {
    // Drop the connection before the lock.
    db: Connection,
    directory: PathBuf,
    #[cfg(any(unix, windows))]
    media: MediaStore,
    // Keep the verified directory open for anonymous export staging. Opening a
    // pathname again later could refer to a different directory.
    #[cfg(unix)]
    export_directory: fs::File,
    #[cfg(windows)]
    _database_guard: crate::windows_paths::VerifiedPrivateFile,
    #[cfg(not(windows))]
    _lock: InstanceLock,
    #[cfg(windows)]
    _lock: crate::windows_store::WindowsStoreLock,
}

pub struct PreparedHistoryExport {
    pub file: fs::File,
    pub length: u64,
}

#[cfg(unix)]
#[derive(Clone, Copy)]
struct HistoryExportLimits {
    input_bytes: i64,
    output_bytes: usize,
    media_count: usize,
    record_bytes: i64,
}

#[cfg(unix)]
const SMALL_HISTORY_EXPORT: HistoryExportLimits = HistoryExportLimits {
    input_bytes: 16 * 1024 * 1024,
    output_bytes: 32 * 1024 * 1024,
    media_count: 256,
    record_bytes: 16 * 1024 * 1024,
};

#[cfg(unix)]
const STAGED_HISTORY_EXPORT: HistoryExportLimits = HistoryExportLimits {
    input_bytes: 256 * 1024 * 1024,
    output_bytes: 512 * 1024 * 1024,
    media_count: 2048,
    // Previously migrated records can contain lines up to 32 MiB.
    record_bytes: 32 * 1024 * 1024,
};

#[cfg(any(unix, windows))]
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnconfirmedMedia {
    pub ids: Vec<String>,
    pub names_truncated: bool,
    pub unknown_names: usize,
    pub legacy_present: bool,
}

#[cfg(any(unix, windows))]
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MissingIndexedMedia {
    pub ids: Vec<String>,
    pub truncated: bool,
}

#[cfg(any(unix, windows))]
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MissingReferencedMedia {
    pub ids: Vec<String>,
    pub truncated: bool,
    pub legacy_scan_incomplete: bool,
}

#[cfg(any(unix, windows))]
#[derive(Default)]
struct LegacyMediaReferences {
    pairs: std::collections::BTreeSet<(String, String)>,
    records_scanned: usize,
    records_invalid: usize,
    truncated: bool,
}

/// Scan only a bounded prefix of raw legacy records. A partial or malformed
/// scan is never used to prove that a file is unreferenced.
#[cfg(any(unix, windows))]
fn scan_legacy_media_references(db: &Connection) -> Result<LegacyMediaReferences> {
    const MAX_RECORDS: usize = 1_000;
    const MAX_RECORD_BYTES: i64 = 8 * 1024 * 1024;
    const MAX_TOTAL_BYTES: i64 = 32 * 1024 * 1024;
    const MAX_REFERENCES: usize = 2_000;
    let mut scan = LegacyMediaReferences::default();
    let mut bytes = 0_i64;
    let mut statement = db.prepare(
        "SELECT length(raw), CASE WHEN length(raw)<=?1 THEN raw END
         FROM legacy_records ORDER BY rowid LIMIT ?2",
    )?;
    let mut rows = statement.query(params![MAX_RECORD_BYTES, (MAX_RECORDS + 1) as i64])?;
    while let Some(row) = rows.next()? {
        if scan.records_scanned == MAX_RECORDS {
            scan.truncated = true;
            break;
        }
        let size: i64 = row.get(0)?;
        if !(0..=MAX_RECORD_BYTES).contains(&size) || size > MAX_TOTAL_BYTES - bytes {
            scan.truncated = true;
            break;
        }
        bytes += size;
        let raw: Vec<u8> = row.get(1)?;
        scan.records_scanned += 1;
        let Ok(value) = serde_json::from_slice::<Value>(&raw) else {
            scan.records_invalid += 1;
            continue;
        };
        let completed = crate::migration::visit_legacy_media_ids(&value, |id, mime| {
            if id.len() > 128 || mime.len() > 128 {
                return false;
            }
            let reference = (id.to_owned(), mime.to_owned());
            if !scan.pairs.contains(&reference) && scan.pairs.len() == MAX_REFERENCES {
                return false;
            }
            scan.pairs.insert(reference);
            true
        });
        if !completed {
            scan.truncated = true;
            break;
        }
    }
    Ok(scan)
}

#[cfg(any(unix, windows))]
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaAudit {
    pub referenced_checked: usize,
    pub valid: usize,
    pub missing: usize,
    pub invalid_or_unavailable: usize,
    pub metadata_mismatch: usize,
    pub unconfirmed_names: usize,
    pub unknown_names: usize,
    pub referenced_truncated: bool,
    pub names_truncated: bool,
    pub byte_budget_exceeded: bool,
    pub legacy_present: bool,
    pub legacy_records_scanned: usize,
    pub legacy_records_invalid: usize,
    pub legacy_references_checked: usize,
    pub legacy_valid: usize,
    pub legacy_missing: usize,
    pub legacy_invalid_or_unavailable: usize,
    pub legacy_metadata_mismatch: usize,
    pub legacy_scan_truncated: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRecord {
    pub id: i64,
    pub agent_profile_id: String,
    pub agent_kind: String,
    pub agent_executable: Option<String>,
    pub agent_session_id: String,
    pub workspace: Option<String>,
    pub metadata: Value,
}

/// A saved-session edit used a stale revision or a different session identity.
#[derive(Debug)]
pub struct SessionLabelsConflict;

impl std::fmt::Display for SessionLabelsConflict {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "saved session changed while editing")
    }
}
impl std::error::Error for SessionLabelsConflict {}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionDeletionPreview {
    pub row_id: i64,
    pub agent_profile_id: String,
    pub agent_session_id: String,
    pub event_count: i64,
    pub legacy_record_count: i64,
    pub draft_count: i64,
    pub notification_count: i64,
    pub replay_snapshot_count: i64,
    pub replay_snapshot_bytes: i64,
    pub media_count: i64,
    pub unshared_media_count: i64,
    pub legacy_media_retained: bool,
    pub fingerprint: String,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ReplaySnapshotInfo {
    pub id: String,
    pub captured_at: String,
    pub entry_count: usize,
    pub byte_count: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplaySnapshotSaveResult {
    pub snapshot: ReplaySnapshotInfo,
    pub already_saved: bool,
}

/// Snapshot limits prevent silent deletion while bounding SQLite growth.
const MAX_REPLAY_SNAPSHOTS_PER_SESSION: i64 = 16;
const MAX_REPLAY_SNAPSHOTS_TOTAL: i64 = 4096;
const MAX_REPLAY_SNAPSHOT_BYTES_TOTAL: i64 = 512 * 1024 * 1024;

#[derive(Debug)]
pub struct ReplaySnapshotLimit;
impl std::fmt::Display for ReplaySnapshotLimit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "saved replay snapshot limit reached")
    }
}
impl std::error::Error for ReplaySnapshotLimit {}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionDeletionResult {
    pub pending_media_cleanup: Option<usize>,
}

#[derive(Debug)]
pub enum SessionDeletionError {
    Changed,
    LegacyUnsupported,
    Active,
}
impl std::fmt::Display for SessionDeletionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "session cannot be deleted in its current state")
    }
}
impl std::error::Error for SessionDeletionError {}

fn update_hash(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_be_bytes());
    hash.update(bytes);
}

pub(crate) fn session_tombstone_key(agent: &str, session: &str) -> String {
    let mut hash = Sha256::new();
    update_hash(&mut hash, agent.as_bytes());
    update_hash(&mut hash, session.as_bytes());
    format!("deleted-session:{:x}", hash.finalize())
}

/// History cursors refer to a specific row within a session. Imported JSONL
/// precedes events written by this store; cursor values never execute work.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HistoryCursor {
    pub source: HistorySource,
    pub position: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ReplayRecoveryPlan {
    pub matched: usize,
    pub remaining: usize,
    pub digest: String,
}

#[derive(Debug)]
pub(crate) struct ReplayRecoveryConflict;

impl std::fmt::Display for ReplayRecoveryConflict {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .write_str("ローカル履歴と再生通知の対応を確認できないため、履歴は変更していません。")
    }
}
impl std::error::Error for ReplayRecoveryConflict {}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HistorySource {
    Legacy,
    Event,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryRecord {
    pub cursor: HistoryCursor,
    pub payload: Option<Value>,
    pub invalid_legacy_line: bool,
    pub omitted_bytes: Option<i64>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryPage {
    /// Oldest first; each successive page requested with `before` is older.
    pub records: Vec<HistoryRecord>,
    pub next_before: Option<HistoryCursor>,
}

#[derive(Debug)]
pub struct ExportLimit;
impl std::fmt::Display for ExportLimit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "history exceeds the export size limit")
    }
}
impl std::error::Error for ExportLimit {}

#[derive(Debug)]
pub struct HistoryRecordUnavailable;
impl std::fmt::Display for HistoryRecordUnavailable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "history record is unavailable")
    }
}
impl std::error::Error for HistoryRecordUnavailable {}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileDraft {
    pub session_id: i64,
    pub workspace_id: i64,
    pub relative_path: String,
    pub text: String,
    pub base_version: Option<String>,
    pub revision: i64,
    pub updated_at: String,
}

#[derive(Debug, Serialize)]
pub struct DraftEntry {
    pub path: String,
    pub revision: i64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftPage {
    pub entries: Vec<DraftEntry>,
    pub next_after: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GoalFields {
    pub title: String,
    pub now: String,
    pub blocker: String,
    pub next: String,
}

impl GoalFields {
    pub(crate) fn validated(&self) -> Result<Self> {
        fn field(value: &str, max: usize) -> Result<String> {
            ensure!(
                !value.contains('\0') && value.encode_utf16().count() <= max,
                "invalid goal field"
            );
            Ok(value.trim().to_owned())
        }
        let result = Self {
            title: field(&self.title, 160)?,
            now: field(&self.now, 4000)?,
            blocker: field(&self.blocker, 4000)?,
            next: field(&self.next, 4000)?,
        };
        ensure!(!result.title.is_empty(), "goal title is required");
        Ok(result)
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Goal {
    pub id: String,
    pub cwd: String,
    #[serde(flatten)]
    pub fields: GoalFields,
    pub revision: i64,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Notification {
    pub cursor: i64,
    pub id: String,
    pub session_id: Option<i64>,
    pub agent_session_id: Option<String>,
    pub agent_profile_id: Option<String>,
    pub kind: String,
    pub at: Option<String>,
    pub read: bool,
    pub resolved: bool,
    pub resolution: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationPage {
    pub notifications: Vec<Notification>,
    pub next_before: Option<i64>,
}

/// Preferences for which app-wide desktop notifications may be shown.
/// Browser permission and the independent desktop-enabled switch still apply.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct NotificationPreferences {
    pub complete: bool,
    pub approval: bool,
    pub error: bool,
    pub sound: bool,
}

impl Default for NotificationPreferences {
    fn default() -> Self {
        Self {
            complete: true,
            approval: true,
            error: true,
            sound: false,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct NotificationPreferenceState {
    pub revision: i64,
    pub configured: bool,
    pub values: NotificationPreferences,
}

#[derive(Debug)]
pub struct NotificationPreferencesConflict;

impl std::fmt::Display for NotificationPreferencesConflict {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "notification preferences changed while editing")
    }
}
impl std::error::Error for NotificationPreferencesConflict {}

const MAX_NOTIFICATION_PREFERENCE_REVISION: i64 = 9_007_199_254_740_991;

fn read_notification_preferences(db: &Connection) -> Result<NotificationPreferenceState> {
    let stored: Option<(i64, Option<String>)> = db
        .query_row(
            "SELECT length(CAST(value AS BLOB)), \
             CASE WHEN length(CAST(value AS BLOB)) <= 512 THEN value ELSE NULL END \
             FROM app_metadata WHERE key='notification_preferences_v1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((length, raw)) = stored else {
        return Ok(NotificationPreferenceState {
            revision: 0,
            configured: false,
            values: NotificationPreferences::default(),
        });
    };
    ensure!(
        (0..=512).contains(&length),
        "invalid notification preferences"
    );
    let state: NotificationPreferenceState =
        serde_json::from_str(raw.as_deref().context("invalid notification preferences")?)
            .context("invalid notification preferences")?;
    ensure!(
        state.configured && (1..=MAX_NOTIFICATION_PREFERENCE_REVISION).contains(&state.revision),
        "invalid notification preferences"
    );
    Ok(state)
}

pub(crate) fn apply_notification(
    db: &Connection,
    session: i64,
    kind: &str,
    event: &Value,
) -> Result<()> {
    if event.get("replay").and_then(Value::as_bool) == Some(true) {
        return Ok(());
    }
    let data = event.get("data").unwrap_or(&Value::Null);
    if matches!(kind, "permission_result" | "elicitation_result") {
        if let Some(id) = data.get("id").and_then(Value::as_str) {
            let notification_kind = if kind == "permission_result" {
                "approval"
            } else {
                "question"
            };
            db.execute("UPDATE notifications SET resolved=1,resolution='responded' WHERE session_id=?1 AND kind=?2 AND permission_id=?3 AND resolved=0", params![session,notification_kind,id])?;
        }
        return Ok(());
    }
    if matches!(kind, "turn_end" | "turn_error" | "connection_closed") {
        db.execute("UPDATE notifications SET resolved=1,resolution='interrupted' WHERE session_id=?1 AND kind IN ('approval','question') AND resolved=0", [session])?;
    }
    let notification_kind = match kind {
        "permission_requested" => "approval",
        "elicitation_requested" => "question",
        "turn_end" if data.get("stopReason").and_then(Value::as_str) == Some("end_turn") => {
            "complete"
        }
        "turn_error" | "connection_closed" => "error",
        _ => return Ok(()),
    };
    let (Some(boot), Some(seq)) = (
        event.get("bootId").and_then(Value::as_str),
        event.get("seq").and_then(Value::as_u64),
    ) else {
        return Ok(());
    };
    ensure!(
        !boot.is_empty() && boot.len() <= 128 && seq > 0,
        "invalid notification identity"
    );
    let turn = event
        .get("turn")
        .and_then(Value::as_str)
        .filter(|turn| turn.len() <= 128);
    if notification_kind == "error"
        && let Some(turn) = turn
    {
        let exists: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM notifications WHERE session_id=?1 AND kind='error' AND boot_id=?2 AND turn_id=?3)", params![session,boot,turn], |row| row.get(0))?;
        if exists {
            return Ok(());
        }
    }
    let permission = if matches!(notification_kind, "approval" | "question") {
        Some(
            data.get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty() && id.len() <= 512)
                .context("invalid permission notification")?,
        )
    } else {
        None
    };
    let at = event
        .get("at")
        .and_then(Value::as_str)
        .filter(|at| at.len() <= 128);
    let id = format!("{boot}:{seq}");
    db.execute("INSERT OR IGNORE INTO notifications(id,session_id,agent_session_id,kind,at,read,resolved,resolution,permission_id,boot_id,turn_id,legacy_payload)
        SELECT ?1,id,agent_session_id,?2,?3,0,?4,NULL,?5,?6,?7,NULL FROM sessions WHERE id=?8",
        params![id,notification_kind,at,!matches!(notification_kind,"approval" | "question"),permission,boot,turn,session])?;
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub enum WorkspaceAuthorizationError {
    ApprovalRequired,
    Missing,
    Denied,
}

impl std::fmt::Display for WorkspaceAuthorizationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::ApprovalRequired => "workspace requires explicit approval",
            Self::Missing => "workspace directory is unavailable",
            Self::Denied => "workspace directory access was denied",
        })
    }
}
impl std::error::Error for WorkspaceAuthorizationError {}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspacePreview {
    pub display_path: String,
    pub canonical_path: String,
    pub dev: String,
    pub ino: String,
}

pub fn preview_workspace(input: &Path) -> Result<WorkspacePreview> {
    ensure!(input.is_absolute(), "workspace must be an absolute path");
    let canonical = fs::canonicalize(input).context("resolve workspace")?;
    let (dev, ino) = directory_identity(&canonical)?;
    Ok(WorkspacePreview {
        display_path: input
            .to_str()
            .context("workspace path is not valid UTF-8")?
            .to_owned(),
        canonical_path: canonical
            .to_str()
            .context("workspace path is not valid UTF-8")?
            .to_owned(),
        dev: dev.to_string(),
        ino: ino.to_string(),
    })
}

pub struct DraftWrite<'a> {
    pub session_id: i64,
    pub workspace_id: i64,
    pub relative_path: &'a str,
    pub text: &'a str,
    pub base_version: Option<&'a str>,
    pub expected_revision: Option<i64>,
}

const MAX_HISTORY_RECORD_BYTES: i64 = 1024 * 1024;
const MAX_HISTORY_PAGE_BYTES: i64 = 2 * 1024 * 1024;
const MAX_HISTORY_PAGE_RECORDS: usize = 100;
const MAX_LEGACY_INPUT_BYTES: i64 = 32 * 1024 * 1024;

/// Replay snapshots are separate from canonical local events. Their entries
/// are immutable through the application and disappear with the session.
pub(crate) fn create_replay_snapshot_schema(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE replay_snapshots (
           id TEXT PRIMARY KEY,
           session_id INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
           captured_at TEXT NOT NULL,
           capture_epoch TEXT NOT NULL,
           basis_source TEXT NOT NULL CHECK(basis_source IN ('event','legacy')),
           basis_position INTEGER NOT NULL CHECK(basis_position > 0),
           content_hash TEXT NOT NULL CHECK(length(content_hash) = 64),
           entry_count INTEGER NOT NULL CHECK(entry_count > 0 AND entry_count <= 8192),
           byte_count INTEGER NOT NULL CHECK(byte_count > 0 AND byte_count <= 68157440),
           UNIQUE(session_id, content_hash)
         );
         CREATE INDEX replay_snapshots_by_session ON replay_snapshots(session_id, captured_at, id);
         CREATE TABLE replay_snapshot_entries (
           snapshot_id TEXT NOT NULL REFERENCES replay_snapshots(id) ON DELETE CASCADE,
           position INTEGER NOT NULL CHECK(position >= 0),
           params TEXT NOT NULL CHECK(json_valid(params)),
           params_hash TEXT NOT NULL CHECK(length(params_hash) = 64),
           PRIMARY KEY(snapshot_id, position)
         );",
    )?;
    Ok(())
}

pub(crate) fn initialize_database(db: &Connection) -> Result<()> {
    let version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    ensure!(
        version == 0,
        "new database unexpectedly has schema version {version}"
    );
    db.execute_batch(
        "BEGIN IMMEDIATE;
         CREATE TABLE workspaces (
           id INTEGER PRIMARY KEY,
           canonical_path TEXT NOT NULL UNIQUE,
           display_path TEXT NOT NULL,
           approved INTEGER NOT NULL CHECK(approved IN (0, 1))
         );
         CREATE TABLE agent_profiles (
           id TEXT PRIMARY KEY,
           kind TEXT NOT NULL,
           executable TEXT
         );
         CREATE TABLE sessions (
           id INTEGER PRIMARY KEY,
           agent_profile_id TEXT NOT NULL REFERENCES agent_profiles(id),
           agent_session_id TEXT NOT NULL,
           workspace_id INTEGER REFERENCES workspaces(id),
           metadata TEXT NOT NULL CHECK(json_valid(metadata)),
           UNIQUE(agent_profile_id, agent_session_id)
         );
         CREATE TABLE events (
           cursor INTEGER PRIMARY KEY AUTOINCREMENT,
           session_id INTEGER REFERENCES sessions(id),
           kind TEXT NOT NULL,
           payload TEXT NOT NULL CHECK(json_valid(payload))
         );
         CREATE INDEX events_by_session_cursor ON events(session_id, cursor);
         CREATE TABLE legacy_index (
           id INTEGER PRIMARY KEY CHECK(id = 1),
           raw BLOB NOT NULL
         );
         CREATE TABLE legacy_entries (
           section TEXT NOT NULL,
           position INTEGER NOT NULL,
           payload TEXT NOT NULL CHECK(json_valid(payload)),
           PRIMARY KEY(section, position)
         );
         CREATE TABLE legacy_records (
           file_name TEXT NOT NULL,
           line_number INTEGER NOT NULL,
           session_id INTEGER REFERENCES sessions(id),
           raw BLOB NOT NULL,
           parsed_json TEXT CHECK(parsed_json IS NULL OR json_valid(parsed_json)),
           PRIMARY KEY(file_name, line_number)
         );
         CREATE INDEX legacy_records_by_session ON legacy_records(session_id);
         CREATE TABLE file_drafts (
           session_id INTEGER NOT NULL REFERENCES sessions(id),
           workspace_id INTEGER NOT NULL REFERENCES workspaces(id),
           relative_path TEXT NOT NULL,
           text TEXT NOT NULL,
           base_version TEXT,
           revision INTEGER NOT NULL CHECK(revision > 0),
           updated_at TEXT NOT NULL,
           PRIMARY KEY(session_id, workspace_id, relative_path)
         );
         CREATE TABLE app_metadata (
           key TEXT PRIMARY KEY,
           value TEXT NOT NULL
         );
         CREATE TABLE goals (
           id TEXT PRIMARY KEY,
           cwd TEXT NOT NULL,
           title TEXT NOT NULL,
           now TEXT NOT NULL,
           blocker TEXT NOT NULL,
           next TEXT NOT NULL,
           revision INTEGER NOT NULL CHECK(revision > 0),
           created_at TEXT,
           updated_at TEXT
         );
         CREATE INDEX goals_by_cwd ON goals(cwd, id);
         CREATE TABLE goal_tombstones (id TEXT PRIMARY KEY, cwd TEXT NOT NULL, deleted_at TEXT NOT NULL);
         CREATE TABLE notifications (
           id TEXT PRIMARY KEY, session_id INTEGER REFERENCES sessions(id), agent_session_id TEXT,
           kind TEXT NOT NULL, at TEXT, read INTEGER NOT NULL CHECK(read IN (0,1)),
           resolved INTEGER NOT NULL CHECK(resolved IN (0,1)), resolution TEXT,
           permission_id TEXT, boot_id TEXT, turn_id TEXT, legacy_payload TEXT CHECK(legacy_payload IS NULL OR json_valid(legacy_payload))
         );
         CREATE INDEX notifications_by_session ON notifications(session_id, id);
         CREATE TABLE media_assets (
           id TEXT PRIMARY KEY,
           mime_type TEXT NOT NULL,
           size INTEGER NOT NULL CHECK(size > 0)
         );
         CREATE TABLE media_event_refs (
           event_cursor INTEGER NOT NULL REFERENCES events(cursor) ON DELETE CASCADE,
           asset_id TEXT NOT NULL REFERENCES media_assets(id),
           PRIMARY KEY(event_cursor, asset_id)
         );
         CREATE INDEX media_refs_by_asset ON media_event_refs(asset_id);
         CREATE TABLE media_deletion_queue (
           asset_id TEXT PRIMARY KEY REFERENCES media_assets(id) ON DELETE CASCADE
         );
         ",
    )?;
    create_replay_snapshot_schema(db)?;
    db.execute_batch("PRAGMA user_version = 9; COMMIT;")?;
    Ok(())
}

#[cfg(not(windows))]
struct InitialDatabase(PathBuf);
#[cfg(not(windows))]
impl Drop for InitialDatabase {
    fn drop(&mut self) {
        // Only a uniquely named file created by this process is removed.
        let _ = fs::remove_file(&self.0);
    }
}

#[cfg(not(windows))]
fn create_initialized_database(directory: &Path, destination: &Path) -> Result<()> {
    let temporary_path = directory.join(format!(".initial-{}.sqlite3", Uuid::new_v4()));
    let file = private_create_new(&temporary_path)?;
    let temporary = InitialDatabase(temporary_path);
    file.sync_all()?;
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let db = Connection::open_with_flags(&temporary.0, flags)?;
    db.execute_batch("PRAGMA foreign_keys = ON; PRAGMA synchronous = FULL;")?;
    initialize_database(&db)?;
    db.close().map_err(|(_, error)| error)?;
    OpenOptions::new()
        .read(true)
        .open(&temporary.0)?
        .sync_all()?;
    // A hard link is atomic and cannot replace an existing destination.
    ensure_no_sqlite_state(directory)?;
    fs::hard_link(&temporary.0, destination).context("publish new SQLite database")?;
    Ok(())
}

#[cfg(any(target_os = "macos", windows))]
fn validate_copilot_executable_path(path: &Path) -> Result<()> {
    let text = path.to_str().context("executable path must be UTF-8")?;
    ensure!(
        path.is_absolute() && text.len() <= 4096 && !text.chars().any(char::is_control),
        "executable must have a bounded absolute path"
    );
    ensure!(
        path.components()
            .all(|component| !matches!(component, std::path::Component::ParentDir)),
        "executable path cannot contain parent traversal"
    );
    #[cfg(target_os = "macos")]
    std::env::join_paths([path.parent().context("executable parent is unavailable")?])
        .context("executable directory cannot be used in PATH")?;
    Ok(())
}

/// Validate a user-selected executable without starting it. The engine
/// resolves and checks it again when it starts the CLI.
#[cfg(target_os = "macos")]
pub fn validate_copilot_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    validate_copilot_executable_path(path)?;
    let metadata = fs::metadata(path).context("selected executable is unavailable")?;
    ensure!(
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0,
        "selected path is not an executable file"
    );
    Ok(())
}

/// Windows selection follows the same local-executable checks as launch.
#[cfg(windows)]
pub fn validate_copilot_executable(path: &Path) -> Result<()> {
    validate_copilot_executable_path(path)?;
    crate::native_process::resolve(path.as_os_str(), &[], &[])
        .context("selected local .exe could not be verified")?;
    Ok(())
}

#[cfg(target_os = "macos")]
const COPILOT_EXECUTABLE_KEY: &str = "copilot_executable_v1";
#[cfg(windows)]
const COPILOT_EXECUTABLE_KEY: &str = "copilot_executable_windows_v1";

impl Store {
    pub(crate) fn agent_cleanup_tracker(&self) -> Arc<AtomicBool> {
        self._lock.agent_cleanup_unconfirmed.clone()
    }

    pub(crate) fn probe_cleanup_tracker(&self) -> Arc<AtomicBool> {
        self._lock.probe_cleanup_unconfirmed.clone()
    }

    pub(crate) fn mark_agent_processes_possible(&mut self, supervised: bool) -> Result<()> {
        self._lock.mark_agent_processes_possible(supervised)
    }

    pub(crate) fn reserve_process_receipt(
        &mut self,
    ) -> Result<Option<crate::launch_receipts::Receipt>> {
        #[cfg(windows)]
        return self._lock.reserve_receipt().map(Some);
        #[cfg(unix)]
        if self._lock.runtime == RUST_RECEIPT_LOCK_RUNTIME {
            return self
                ._lock
                .journal
                .as_mut()
                .context("process receipt journal unavailable")?
                .reserve()
                .map(Some);
        }
        #[cfg(not(windows))]
        Ok(None)
    }

    /// Names without an indexed event reference are only candidates for
    /// manual export; legacy records may still refer to them. Never delete or
    /// decode anything during this bounded directory scan.
    #[cfg(any(unix, windows))]
    pub fn unconfirmed_media(&self) -> Result<UnconfirmedMedia> {
        self.unconfirmed_media_limited(4_000)
    }

    #[cfg(any(unix, windows))]
    fn unconfirmed_media_limited(&self, limit: usize) -> Result<UnconfirmedMedia> {
        let (names, names_truncated) = self.media.inspect_names(limit)?;
        let mut ids = Vec::new();
        let mut unknown_names = 0;
        let mut referenced = self
            .db
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM media_event_refs WHERE asset_id=?1)")?;
        for name in names {
            if let Some(id) = name {
                if !referenced.query_row([&id], |row| row.get::<_, bool>(0))? {
                    ids.push(id);
                }
            } else {
                unknown_names += 1;
            }
        }
        ids.sort_unstable();
        Ok(UnconfirmedMedia {
            ids,
            names_truncated,
            unknown_names,
            legacy_present: has_legacy_data(&self.db)?,
        })
    }

    /// Explicit recovery access is global to the authenticated local user,
    /// unlike session media access. Recheck the index and the complete file
    /// integrity before returning bytes. Legacy or in-flight references may
    /// still exist, so neither listing nor export authorizes deletion.
    #[cfg(any(unix, windows))]
    pub fn read_unconfirmed_media(&self, id: &str) -> Result<(&'static str, Vec<u8>)> {
        ensure!((68..=69).contains(&id.len()), "invalid image ID");
        ensure!(
            !self.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM media_event_refs WHERE asset_id=?1)",
                [id],
                |row| row.get::<_, bool>(0),
            )?,
            "image now has an indexed event reference"
        );
        self.media.read(id)
    }

    /// Inspect only a bounded prefix of known indexed references. A name that
    /// exists but cannot be read, or is a link, is not considered missing.
    #[cfg(any(unix, windows))]
    pub fn missing_indexed_media(&self) -> Result<MissingIndexedMedia> {
        self.missing_indexed_media_limited(2_000)
    }

    #[cfg(any(unix, windows))]
    fn missing_indexed_media_limited(&self, limit: usize) -> Result<MissingIndexedMedia> {
        let mut statement = self.db.prepare(
            "SELECT a.id FROM media_assets a
             WHERE EXISTS (SELECT 1 FROM media_event_refs r WHERE r.asset_id=a.id)
             ORDER BY a.id LIMIT ?1",
        )?;
        let mut rows = statement.query([(limit + 1) as i64])?;
        let mut ids = Vec::new();
        let mut scanned = 0;
        while let Some(row) = rows.next()? {
            if scanned == limit {
                return Ok(MissingIndexedMedia {
                    ids,
                    truncated: true,
                });
            }
            let id: String = row.get(0)?;
            if self.media.is_missing(&id)? {
                ids.push(id);
            }
            scanned += 1;
        }
        Ok(MissingIndexedMedia {
            ids,
            truncated: false,
        })
    }

    /// The file and SQLite are separate stores. Any error must be treated as
    /// an unknown publication outcome; callers must not retry automatically.
    #[cfg(any(unix, windows))]
    pub fn restore_missing_indexed_media(&self, id: &str, bytes: Vec<u8>) -> Result<()> {
        ensure!((68..=69).contains(&id.len()), "invalid image ID");
        let tx = rusqlite::Transaction::new_unchecked(
            &self.db,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let item: Option<(String, i64)> = tx
            .query_row(
                "SELECT a.mime_type,a.size FROM media_assets a WHERE a.id=?1
             AND EXISTS (SELECT 1 FROM media_event_refs r WHERE r.asset_id=a.id)",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let (mime, size) = item.context("indexed image reference is unavailable")?;
        self.media
            .restore_missing(id, &mime, usize::try_from(size)?, bytes)?;
        tx.commit()?;
        Ok(())
    }

    /// Include known references in a bounded prefix of legacy records. An
    /// incomplete legacy scan is reported and is never evidence of absence.
    #[cfg(any(unix, windows))]
    pub fn missing_referenced_media(&self) -> Result<MissingReferencedMedia> {
        const MAX_IDS: usize = 2_000;
        let indexed = self.missing_indexed_media_limited(MAX_IDS)?;
        let mut ids = indexed.ids;
        let mut seen = ids
            .iter()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>();
        let mut truncated = indexed.truncated;
        let scan = scan_legacy_media_references(&self.db)?;
        let mut incomplete = scan.truncated || scan.records_invalid > 0;
        for (id, mime) in scan.pairs {
            let Ok((_, expected_mime)) = crate::media::decode_id(&id) else {
                incomplete = true;
                continue;
            };
            if mime != expected_mime {
                incomplete = true;
                continue;
            }
            if !seen.contains(&id) && self.media.is_missing(&id)? {
                if ids.len() == MAX_IDS {
                    truncated = true;
                } else {
                    seen.insert(id.clone());
                    ids.push(id);
                }
            }
        }
        Ok(MissingReferencedMedia {
            ids,
            truncated,
            legacy_scan_incomplete: incomplete,
        })
    }

    /// Restore only content referenced by an indexed event or by a known
    /// legacy record found during the bounded scan. Publication remains
    /// exclusive and any error has an unknown outcome.
    #[cfg(any(unix, windows))]
    pub fn restore_missing_referenced_media(&self, id: &str, bytes: Vec<u8>) -> Result<()> {
        let (_, id_mime) = crate::media::decode_id(id)?;
        let tx = rusqlite::Transaction::new_unchecked(
            &self.db,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let stored: Option<(String, i64, bool)> = tx
            .query_row(
                "SELECT a.mime_type, a.size,
                    EXISTS (SELECT 1 FROM media_event_refs r WHERE r.asset_id=a.id)
             FROM media_assets a WHERE a.id=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if !stored
            .as_ref()
            .is_some_and(|(_, _, referenced)| *referenced)
        {
            let scan = scan_legacy_media_references(&tx)?;
            ensure!(
                scan.pairs.contains(&(id.to_owned(), id_mime.to_owned())),
                "legacy image reference is unavailable or outside the scan limit"
            );
        }
        let expected_size = match stored {
            Some((mime, size, _)) => {
                ensure!(mime == id_mime, "image metadata is inconsistent");
                usize::try_from(size)?
            }
            None => bytes.len(),
        };
        self.media
            .restore_missing(id, id_mime, expected_size, bytes)?;
        tx.commit()?;
        Ok(())
    }

    #[cfg(any(unix, windows))]
    pub fn inspect_media(&self) -> Result<MediaAudit> {
        const MAX_REFERENCES: usize = 2_000;
        const MAX_NAMES: usize = 4_000;
        const MAX_BYTES: u64 = 128 * 1024 * 1024;
        self.inspect_media_limited(MAX_REFERENCES, MAX_NAMES, MAX_BYTES)
    }

    #[cfg(any(unix, windows))]
    fn inspect_media_limited(
        &self,
        max_references: usize,
        max_names: usize,
        max_bytes: u64,
    ) -> Result<MediaAudit> {
        let mut result = MediaAudit {
            referenced_checked: 0,
            valid: 0,
            missing: 0,
            invalid_or_unavailable: 0,
            metadata_mismatch: 0,
            unconfirmed_names: 0,
            unknown_names: 0,
            referenced_truncated: false,
            names_truncated: false,
            byte_budget_exceeded: false,
            legacy_present: has_legacy_data(&self.db)?,
            legacy_records_scanned: 0,
            legacy_records_invalid: 0,
            legacy_references_checked: 0,
            legacy_valid: 0,
            legacy_missing: 0,
            legacy_invalid_or_unavailable: 0,
            legacy_metadata_mismatch: 0,
            legacy_scan_truncated: false,
        };
        let mut statement = self.db.prepare(
            "SELECT a.id, a.mime_type, a.size FROM media_assets a
             WHERE EXISTS (SELECT 1 FROM media_event_refs r WHERE r.asset_id=a.id)
             ORDER BY a.id LIMIT ?1",
        )?;
        let mut rows = statement.query([(max_references + 1) as i64])?;
        let mut remaining = max_bytes;
        while let Some(row) = rows.next()? {
            if result.referenced_checked == max_references {
                result.referenced_truncated = true;
                break;
            }
            let id: String = row.get(0)?;
            let expected_mime: String = row.get(1)?;
            let expected_size: i64 = row.get(2)?;
            let (inspection, charged) = self.media.inspect(&id, remaining);
            remaining -= charged;
            match inspection {
                MediaInspection::Valid { mime, size } => {
                    if mime == expected_mime && i64::try_from(size).ok() == Some(expected_size) {
                        result.valid += 1;
                    } else {
                        result.metadata_mismatch += 1;
                    }
                }
                MediaInspection::Missing => result.missing += 1,
                MediaInspection::InvalidOrUnavailable => result.invalid_or_unavailable += 1,
                MediaInspection::BudgetExceeded => {
                    result.byte_budget_exceeded = true;
                    break;
                }
            }
            result.referenced_checked += 1;
        }
        self.inspect_legacy_media(&mut result, &mut remaining)?;
        let (names, truncated) = self.media.inspect_names(max_names)?;
        result.names_truncated = truncated;
        let mut referenced = self
            .db
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM media_event_refs WHERE asset_id=?1)")?;
        for name in names {
            match name {
                Some(id) => {
                    if !referenced.query_row([id], |row| row.get::<_, bool>(0))? {
                        result.unconfirmed_names += 1;
                    }
                }
                None => result.unknown_names += 1,
            }
        }
        Ok(result)
    }

    #[cfg(any(unix, windows))]
    fn inspect_legacy_media(&self, result: &mut MediaAudit, remaining: &mut u64) -> Result<()> {
        let scan = scan_legacy_media_references(&self.db)?;
        result.legacy_records_scanned = scan.records_scanned;
        result.legacy_records_invalid = scan.records_invalid;
        result.legacy_scan_truncated = scan.truncated;
        for (id, expected_mime) in scan.pairs {
            let (inspection, charged) = self.media.inspect(&id, *remaining);
            *remaining -= charged;
            match inspection {
                MediaInspection::Valid { mime, .. } if mime == expected_mime => {
                    result.legacy_valid += 1;
                }
                MediaInspection::Valid { .. } => result.legacy_metadata_mismatch += 1,
                MediaInspection::Missing => result.legacy_missing += 1,
                MediaInspection::InvalidOrUnavailable => result.legacy_invalid_or_unavailable += 1,
                MediaInspection::BudgetExceeded => {
                    result.byte_budget_exceeded = true;
                    break;
                }
            }
            result.legacy_references_checked += 1;
        }
        Ok(())
    }

    /// Open a fresh or already initialized SQLite store. Directories containing
    /// a JSON store without a database are rejected.
    pub fn open(directory: &Path) -> Result<Self> {
        Self::open_inner(directory, true)
    }

    /// Recovery tools must not create a new database when the expected one is
    /// absent. The same instance lock and private-path checks still apply.
    pub fn open_existing(directory: &Path) -> Result<Self> {
        let metadata =
            fs::symlink_metadata(directory).context("existing data directory is required")?;
        ensure!(
            metadata.is_dir() && !metadata.file_type().is_symlink(),
            "existing data directory is required"
        );
        Self::open_inner(directory, false)
    }

    #[cfg(not(windows))]
    fn open_inner(directory: &Path, allow_create: bool) -> Result<Self> {
        let _private_root = if allow_create {
            open_private_directory(directory)?
        } else {
            open_existing_private_directory(directory)?
        };
        #[cfg(unix)]
        let root_identity = {
            use std::os::unix::fs::MetadataExt;
            let meta = _private_root.metadata()?;
            (meta.dev(), meta.ino())
        };
        // macOS commonly exposes /var as a symlink to /private/var. Resolve
        // ancestors after rejecting a symlink as the data directory itself;
        // SQLite's NOFOLLOW also checks components in the supplied path.
        let directory = fs::canonicalize(directory).context("resolve data directory")?;
        #[cfg(unix)]
        verify_data_path_mode_ancestors(&directory, true)?;
        #[cfg(unix)]
        ensure!(
            directory_identity(&directory)? == root_identity,
            "data directory changed during startup"
        );
        let lock = InstanceLock::acquire(&directory)?;
        let db_path = directory.join(DB_NAME);
        let db_exists = match fs::symlink_metadata(&db_path) {
            Ok(meta) => {
                ensure!(
                    meta.is_file() && !meta.file_type().is_symlink(),
                    "database must be a regular file"
                );
                true
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
            Err(err) => return Err(err.into()),
        };

        if !db_exists {
            ensure!(allow_create, "existing SQLite database is required");
            match fs::symlink_metadata(directory.join("index.json")) {
                Ok(_) => bail!(
                    "this directory contains an unsupported JSON store; choose a SQLite data directory"
                ),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
            ensure_no_sqlite_state(&directory)?;
            create_initialized_database(&directory, &db_path)?;
        }

        #[cfg(unix)]
        verify_existing_sqlite_sidecars(&directory)?;
        #[cfg(unix)]
        let database_identity = private_database_identity(&db_path)?;
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        let db = Connection::open_with_flags(&db_path, flags).context("open SQLite database")?;
        #[cfg(unix)]
        ensure!(
            private_database_identity(&db_path)? == database_identity
                && directory_identity(&directory)? == root_identity,
            "data directory or database changed during startup"
        );
        db.execute_batch("PRAGMA foreign_keys = ON; PRAGMA synchronous = FULL;")?;
        let version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
        ensure!(
            version == SCHEMA_VERSION,
            "unsupported or incomplete SQLite schema {version}"
        );
        #[cfg(unix)]
        let media = MediaStore::open(&_private_root)?;
        #[cfg(unix)]
        ensure!(
            private_database_identity(&db_path)? == database_identity
                && directory_identity(&directory)? == root_identity,
            "data directory or database changed during startup"
        );
        db.execute("UPDATE notifications SET resolved=1, resolution='interrupted' WHERE kind IN ('approval','question') AND resolved=0", [])?;
        let store = Self {
            db,
            directory,
            #[cfg(unix)]
            media,
            #[cfg(unix)]
            export_directory: _private_root,
            _lock: lock,
        };
        // Resume only deletions the user previously confirmed. Failures leave
        // the queue intact and are reported by the application state.
        #[cfg(unix)]
        let _ = store.process_media_deletions();
        Ok(store)
    }

    #[cfg(windows)]
    fn open_inner(directory: &Path, allow_create: bool) -> Result<Self> {
        let opened = crate::windows_store::open(directory, allow_create)?;
        let media = MediaStore::open(opened.lock.preview())?;
        opened.db.execute(
            "UPDATE notifications SET resolved=1, resolution='interrupted' WHERE kind IN ('approval','question') AND resolved=0",
            [],
        )?;
        let store = Self {
            db: opened.db,
            directory: opened.directory,
            media,
            _database_guard: opened.database_guard,
            _lock: opened.lock,
        };
        let _ = store.process_media_deletions();
        Ok(store)
    }

    #[cfg(windows)]
    pub(crate) fn open_private_security_file(&self, name: &str, limit: u64) -> Result<fs::File> {
        let file = self
            ._lock
            .preview()
            .child()
            .open_private_file(std::ffi::OsStr::new(name), limit)?;
        file.handle()
            .try_clone()
            .context("open private security file")
    }

    pub fn data_directory(&self) -> &Path {
        &self.directory
    }

    /// Save one complete agent replay separately from the local event log.
    /// Both passes are identity checked; the transaction is rolled back if
    /// the temporary archive changes or a record cannot be persisted.
    pub(crate) fn save_replay_snapshot(
        &self,
        archive: &ReplayArchive,
        identity: &ReplayCaptureIdentity<'_>,
        basis: &HistoryCursor,
    ) -> Result<ReplaySnapshotSaveResult> {
        let stats = archive.visit(identity, |_, _| Ok(()))?;
        let tx = self.db.unchecked_transaction()?;
        verify_replay_session(&tx, identity.row, identity.profile, identity.session)?;
        let source = match basis.source {
            HistorySource::Legacy => "legacy",
            HistorySource::Event => "event",
        };
        let basis_exists: bool = match basis.source {
            HistorySource::Legacy => tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM legacy_records WHERE session_id=?1 AND rowid=?2)",
                params![identity.row, basis.position],
                |row| row.get(0),
            )?,
            HistorySource::Event => tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM events WHERE session_id=?1 AND cursor=?2)",
                params![identity.row, basis.position],
                |row| row.get(0),
            )?,
        };
        ensure!(
            basis.position > 0 && basis_exists,
            "replay comparison basis changed"
        );
        let existing: Option<String> = tx
            .query_row(
                "SELECT id FROM replay_snapshots WHERE session_id=?1 AND content_hash=?2",
                params![identity.row, stats.digest],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(id) = existing {
            let (snapshot, saved_stats) =
                replay_snapshot_info(&tx, identity.row, identity.profile, identity.session, &id)?;
            ensure!(saved_stats == stats, "saved replay metadata changed");
            verify_saved_replay(&tx, &id, identity.session, &saved_stats)?;
            tx.commit()?;
            return Ok(ReplaySnapshotSaveResult {
                snapshot,
                already_saved: true,
            });
        }
        let session_count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM replay_snapshots WHERE session_id=?1",
            [identity.row],
            |row| row.get(0),
        )?;
        let (total_count, total_bytes): (i64, i64) = tx.query_row(
            "SELECT COUNT(*),COALESCE(SUM(byte_count),0) FROM replay_snapshots",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let bytes = i64::try_from(stats.bytes)?;
        if session_count >= MAX_REPLAY_SNAPSHOTS_PER_SESSION
            || total_count >= MAX_REPLAY_SNAPSHOTS_TOTAL
            || total_bytes < 0
            || total_bytes
                .checked_add(bytes)
                .is_none_or(|total| total > MAX_REPLAY_SNAPSHOT_BYTES_TOTAL)
        {
            return Err(ReplaySnapshotLimit.into());
        }
        let id = Uuid::new_v4().to_string();
        let captured_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        tx.execute("INSERT INTO replay_snapshots(id,session_id,captured_at,capture_epoch,basis_source,basis_position,content_hash,entry_count,byte_count)
            VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)", params![id,identity.row,captured_at,identity.epoch,source,basis.position,stats.digest,i64::try_from(stats.count)?,bytes])?;
        let written = archive.visit(identity, |index, text| {
            let record_hash = format!("{:x}", Sha256::digest(text.as_bytes()));
            tx.execute("INSERT INTO replay_snapshot_entries(snapshot_id,position,params,params_hash) VALUES(?1,?2,?3,?4)",
                params![id, i64::try_from(index)?, text,record_hash])?;
            Ok(())
        })?;
        ensure!(written == stats, "replay archive changed during saving");
        tx.commit()?;
        Ok(ReplaySnapshotSaveResult {
            snapshot: ReplaySnapshotInfo {
                id,
                captured_at,
                entry_count: stats.count,
                byte_count: stats.bytes,
            },
            already_saved: false,
        })
    }

    pub(crate) fn replay_snapshots(
        &self,
        row: i64,
        profile: &str,
        session: &str,
    ) -> Result<Vec<ReplaySnapshotInfo>> {
        verify_replay_session(&self.db, row, profile, session)?;
        let mut statement = self.db.prepare("SELECT id FROM replay_snapshots WHERE session_id=?1 ORDER BY captured_at DESC,id DESC LIMIT ?2")?;
        let ids = statement
            .query_map(params![row, MAX_REPLAY_SNAPSHOTS_PER_SESSION + 1], |row| {
                row.get::<_, String>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        ensure!(
            ids.len() <= MAX_REPLAY_SNAPSHOTS_PER_SESSION as usize,
            "too many saved replay snapshots"
        );
        ids.iter()
            .map(|id| {
                replay_snapshot_info(&self.db, row, profile, session, id).map(|(info, _)| info)
            })
            .collect()
    }

    pub(crate) fn saved_replay_page(
        &self,
        row: i64,
        profile: &str,
        session: &str,
        id: &str,
        start: usize,
    ) -> Result<Option<ReplayPage>> {
        const PAGE_RECORDS: usize = 32;
        const PAGE_BYTES: usize = 512 * 1024;
        const RECORD_BYTES: usize = 256 * 1024;
        let (info, _) = replay_snapshot_info(&self.db, row, profile, session, id)?;
        if start > info.entry_count {
            return Ok(None);
        }
        let mut statement = self.db.prepare("SELECT position,length(CAST(params AS BLOB)),params_hash,
            CASE WHEN length(CAST(params AS BLOB))<=?3 THEN params ELSE NULL END
            FROM replay_snapshot_entries WHERE snapshot_id=?1 AND position>=?2 ORDER BY position LIMIT ?4")?;
        let mut rows = statement.query(params![
            id,
            i64::try_from(start)?,
            RECORD_BYTES as i64,
            PAGE_RECORDS as i64
        ])?;
        let mut entries = Vec::new();
        let mut bytes = 0_usize;
        while let Some(item) = rows.next()? {
            let position = usize::try_from(item.get::<_, i64>(0)?)?;
            let size = usize::try_from(item.get::<_, i64>(1)?)?;
            ensure!(
                position == start + entries.len() && position < info.entry_count && size > 0,
                "saved replay order changed"
            );
            if size > RECORD_BYTES {
                entries.push(ReplayPageEntry {
                    index: position,
                    params: None,
                    omitted_bytes: Some(size),
                });
                continue;
            }
            if !entries.is_empty() && bytes.saturating_add(size) > PAGE_BYTES {
                break;
            }
            let raw: String = item.get(3)?;
            let expected_hash: String = item.get(2)?;
            ensure!(
                format!("{:x}", Sha256::digest(raw.as_bytes())) == expected_hash,
                "saved replay record changed"
            );
            let value: Value = serde_json::from_str(&raw)?;
            ensure!(
                value.get("sessionId").and_then(Value::as_str) == Some(session)
                    && value.get("update").is_some_and(Value::is_object),
                "saved replay target changed"
            );
            entries.push(ReplayPageEntry {
                index: position,
                params: Some(value),
                omitted_bytes: None,
            });
            bytes += size;
        }
        let next = start + entries.len();
        ensure!(
            next == info.entry_count || !entries.is_empty(),
            "saved replay is incomplete"
        );
        Ok(Some(ReplayPage {
            start,
            next: (next < info.entry_count).then_some(next),
            total: info.entry_count,
            entries,
        }))
    }

    pub(crate) fn delete_replay_snapshot(
        &self,
        row: i64,
        profile: &str,
        session: &str,
        id: &str,
    ) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        replay_snapshot_info(&tx, row, profile, session, id)?;
        let count = tx.execute(
            "DELETE FROM replay_snapshots WHERE id=?1 AND session_id=?2",
            params![id, row],
        )?;
        ensure!(count == 1, "saved replay changed");
        tx.commit()?;
        Ok(())
    }

    /// Export only a fully verified snapshot. Large entries omitted by the
    /// page API remain in this explicit, bounded JSONL download.
    pub(crate) fn export_saved_replay(
        &self,
        row: i64,
        profile: &str,
        session: &str,
        id: &str,
    ) -> Result<Vec<u8>> {
        const MAX_OUTPUT: usize = 66 * 1024 * 1024;
        let tx = self.db.unchecked_transaction()?;
        let (info, stats) = replay_snapshot_info(&tx, row, profile, session, id)?;
        verify_saved_replay(&tx, id, session, &stats)?;
        let mut result = serde_json::to_vec(&serde_json::json!({"source":"manifest",
            "format":"acp-local-ide-saved-agent-replay","schemaVersion":1,"rowId":row,
            "agentProfileId":profile,"sessionId":session,"snapshotId":id,
            "capturedAt":info.captured_at,"sensitive":true}))?;
        result.push(b'\n');
        {
            let mut statement = tx.prepare(
                "SELECT params FROM replay_snapshot_entries WHERE snapshot_id=?1 ORDER BY position",
            )?;
            let mut rows = statement.query([id])?;
            while let Some(item) = rows.next()? {
                let raw: String = item.get(0)?;
                let next = result
                    .len()
                    .checked_add(raw.len() + 40)
                    .context("saved replay export size overflow")?;
                ensure!(next <= MAX_OUTPUT, "saved replay export exceeds limit");
                result.extend_from_slice(b"{\"source\":\"session/update\",\"params\":");
                result.extend_from_slice(raw.as_bytes());
                result.extend_from_slice(b"}\n");
            }
        }
        tx.commit()?;
        Ok(result)
    }

    pub fn add_workspace(&self, input: &Path) -> Result<i64> {
        self.add_workspace_inner(input, None)
    }

    pub fn add_workspace_verified(&self, input: &Path, expected: &WorkspacePreview) -> Result<i64> {
        self.add_workspace_inner(input, Some(expected))
    }

    fn add_workspace_inner(
        &self,
        input: &Path,
        expected: Option<&WorkspacePreview>,
    ) -> Result<i64> {
        let preview = preview_workspace(input)?;
        if let Some(expected) = expected {
            ensure!(&preview == expected, "workspace changed after confirmation");
        }
        let dev: u64 = preview.dev.parse()?;
        let ino: u64 = preview.ino.parse()?;
        let identity = serde_json::json!({"dev":dev,"ino":ino}).to_string();
        let tx = self.db.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO workspaces(canonical_path, display_path, approved) VALUES (?1, ?2, 1)
             ON CONFLICT(canonical_path) DO UPDATE SET approved = 1, display_path = excluded.display_path",
            params![preview.canonical_path, preview.display_path],
        )?;
        let id: i64 = tx.query_row(
            "SELECT id FROM workspaces WHERE canonical_path = ?1",
            [&preview.canonical_path],
            |row| row.get(0),
        )?;
        tx.execute(
            "INSERT INTO app_metadata(key, value) VALUES (?1, ?2)
                    ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![format!("workspace_identity:{id}"), identity],
        )?;
        ensure!(
            preview_workspace(input)? == preview,
            "workspace changed while being approved"
        );
        tx.commit()?;
        Ok(id)
    }

    pub fn list_workspaces(&self) -> Result<Vec<(i64, String, String)>> {
        let mut stmt = self
            .db
            .prepare("SELECT id, canonical_path, display_path FROM workspaces WHERE approved = 1 ORDER BY id")?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    #[cfg(unix)]
    fn current_root_identity(&self, id: i64, root: &Path) -> Result<Option<(u64, u64)>> {
        use std::os::unix::fs::MetadataExt;
        let raw: Option<String> = self
            .db
            .query_row(
                "SELECT value FROM app_metadata WHERE key = ?1",
                [format!("workspace_identity:{id}")],
                |row| row.get(0),
            )
            .optional()?;
        let Some(raw) = raw else { return Ok(None) };
        let stored: Value = serde_json::from_str(&raw)?;
        let (Some(dev), Some(ino)) = (stored["dev"].as_u64(), stored["ino"].as_u64()) else {
            return Ok(None);
        };
        let Ok(meta) = fs::symlink_metadata(root) else {
            return Ok(None);
        };
        if !meta.is_dir()
            || meta.file_type().is_symlink()
            || meta.dev() != dev
            || meta.ino() != ino
            || fs::canonicalize(root).ok().as_deref() != Some(root)
        {
            return Ok(None);
        }
        Ok(Some((dev, ino)))
    }

    #[cfg(windows)]
    fn current_root_identity(&self, id: i64, root: &Path) -> Result<Option<(u64, u64)>> {
        let raw: Option<String> = self
            .db
            .query_row(
                "SELECT value FROM app_metadata WHERE key = ?1",
                [format!("workspace_identity:{id}")],
                |row| row.get(0),
            )
            .optional()?;
        let Some(raw) = raw else { return Ok(None) };
        let stored: Value = serde_json::from_str(&raw)?;
        let (Some(volume), Some(index)) = (stored["dev"].as_u64(), stored["ino"].as_u64()) else {
            return Ok(None);
        };
        let identity = (volume, index);
        Ok((directory_identity(root).ok() == Some(identity)).then_some(identity))
    }

    #[cfg(not(any(unix, windows)))]
    fn current_root_identity(&self, _id: i64, _root: &Path) -> Result<Option<(u64, u64)>> {
        bail!("workspace identity validation is not implemented for this platform")
    }

    /// Resolve an existing directory against explicitly approved roots.
    /// A session subdirectory is recorded without approving it as a new root.
    pub fn authorize_workspace(&self, input: &Path) -> Result<(i64, PathBuf)> {
        ensure!(input.is_absolute(), "workspace must be an absolute path");
        let canonical = fs::canonicalize(input).map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => {
                anyhow::Error::new(WorkspaceAuthorizationError::Missing)
            }
            std::io::ErrorKind::PermissionDenied => {
                anyhow::Error::new(WorkspaceAuthorizationError::Denied)
            }
            _ => anyhow::Error::new(error).context("resolve workspace"),
        })?;
        if !canonical.is_dir() {
            return Err(WorkspaceAuthorizationError::Missing.into());
        }
        let roots = self.list_workspaces()?;
        let mut allowed = false;
        for (id, root, _) in roots {
            let path = Path::new(&root);
            if canonical.starts_with(path) && self.current_root_identity(id, path)?.is_some() {
                allowed = true;
                break;
            }
        }
        if !allowed {
            return Err(WorkspaceAuthorizationError::ApprovalRequired.into());
        }
        let text = canonical
            .to_str()
            .context("workspace path is not valid UTF-8")?;
        self.db.execute(
            "INSERT INTO workspaces(canonical_path, display_path, approved) VALUES (?1, ?1, 0)
             ON CONFLICT(canonical_path) DO NOTHING",
            [text],
        )?;
        let id = self.db.query_row(
            "SELECT id FROM workspaces WHERE canonical_path = ?1",
            [text],
            |row| row.get(0),
        )?;
        Ok((id, canonical))
    }

    /// An explicit, local launcher choice; this does not change saved agent
    /// profile identities or permit a web request to choose an executable.
    #[cfg(any(target_os = "macos", windows))]
    pub fn copilot_executable_preference(&self) -> Result<Option<PathBuf>> {
        let value: Option<String> = self
            .db
            .query_row(
                "SELECT value FROM app_metadata WHERE key=?1",
                [COPILOT_EXECUTABLE_KEY],
                |row| row.get(0),
            )
            .optional()?;
        value
            .map(|value| {
                let path = PathBuf::from(value);
                validate_copilot_executable_path(&path)?;
                Ok(path)
            })
            .transpose()
    }

    #[cfg(any(target_os = "macos", windows))]
    pub fn set_copilot_executable_preference(&self, path: Option<&Path>) -> Result<()> {
        if let Some(path) = path {
            validate_copilot_executable(path)?;
            let value = path.to_str().context("executable path must be UTF-8")?;
            self.db.execute(
                "INSERT INTO app_metadata(key,value) VALUES(?1,?2) \
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![COPILOT_EXECUTABLE_KEY, value],
            )?;
        } else {
            self.db.execute(
                "DELETE FROM app_metadata WHERE key=?1",
                [COPILOT_EXECUTABLE_KEY],
            )?;
        }
        Ok(())
    }

    /// Keep the existing profile key when a launcher chooses a different
    /// executable for the same Copilot installation.
    pub fn copilot_profile_command(&self) -> Result<Option<String>> {
        let profile: Option<(String, Option<String>)> = self
            .db
            .query_row(
                "SELECT kind,executable FROM agent_profiles WHERE id='copilot'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        match profile {
            None => Ok(None),
            Some((kind, command)) => {
                ensure!(
                    kind == "copilot",
                    "saved Copilot profile has a different agent kind"
                );
                let command = command
                    .filter(|value| !value.is_empty())
                    .context("saved Copilot profile has no executable identity")?;
                Ok(Some(command))
            }
        }
    }

    pub fn upsert_agent(&self, id: &str, kind: &str, executable: &str) -> Result<()> {
        ensure!(
            !id.is_empty() && !kind.is_empty() && !executable.is_empty(),
            "agent fields must not be empty"
        );
        let previous: Option<(String, Option<String>)> = self
            .db
            .query_row(
                "SELECT kind, executable FROM agent_profiles WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((old_kind, old_executable)) = previous {
            ensure!(
                old_kind == kind && old_executable.as_deref() == Some(executable),
                "agent profile already refers to a different executable or kind"
            );
        } else {
            self.db.execute(
                "INSERT INTO agent_profiles(id, kind, executable) VALUES (?1, ?2, ?3)",
                params![id, kind, executable],
            )?;
        }
        Ok(())
    }

    pub fn add_session(
        &self,
        agent: &str,
        session: &str,
        workspace: i64,
        metadata: &Value,
    ) -> Result<i64> {
        ensure!(!session.is_empty(), "session ID must not be empty");
        ensure!(
            !self.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM app_metadata WHERE key=?1)",
                [session_tombstone_key(agent, session)],
                |row| row.get::<_, bool>(0)
            )?,
            "deleted session identity cannot be automatically recreated"
        );
        self.db.execute(
            "INSERT INTO sessions(agent_profile_id, agent_session_id, workspace_id, metadata)
             VALUES (?1, ?2, ?3, ?4)",
            params![agent, session, workspace, serde_json::to_string(metadata)?],
        )?;
        Ok(self.db.last_insert_rowid())
    }

    pub fn find_session_id(&self, agent: &str, session: &str) -> Result<Option<i64>> {
        Ok(self
            .db
            .query_row(
                "SELECT id FROM sessions WHERE agent_profile_id=?1 AND agent_session_id=?2",
                params![agent, session],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn session_was_deleted(&self, agent: &str, session: &str) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM app_metadata WHERE key=?1)",
            [session_tombstone_key(agent, session)],
            |row| row.get(0),
        )?)
    }

    /// Record an agent-side deletion attempt before it can leave this process.
    /// An unfinished attempt is never silently retried after a restart.
    pub fn begin_agent_session_deletion(
        &self,
        row_id: i64,
        agent: &str,
        session: &str,
        attempt: &str,
    ) -> Result<()> {
        ensure!(
            Uuid::parse_str(attempt).is_ok_and(|id| id.to_string() == attempt),
            "invalid deletion attempt"
        );
        let tx = self.db.unchecked_transaction()?;
        let raw: String = tx.query_row("SELECT metadata FROM sessions WHERE id=?1 AND agent_profile_id=?2 AND agent_session_id=?3",
            params![row_id, agent, session], |row| row.get(0))?;
        let mut metadata: Value = serde_json::from_str(&raw)?;
        let object = metadata
            .as_object_mut()
            .context("invalid saved session metadata")?;
        ensure!(
            !object.contains_key("_acpLocalAgentDeletion")
                || object
                    .get("_acpLocalAgentDeletion")
                    .and_then(|entry| entry.get("status"))
                    .and_then(Value::as_str)
                    == Some("reviewed_unknown"),
            "an agent deletion was already attempted; review its outcome"
        );
        let at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        object.insert(
            "_acpLocalAgentDeletion".into(),
            serde_json::json!({"attemptId":attempt,"status":"pending","requestedAt":at}),
        );
        tx.execute(
            "UPDATE sessions SET metadata=?1 WHERE id=?2",
            params![serde_json::to_string(&metadata)?, row_id],
        )?;
        tx.execute("INSERT INTO events(session_id,kind,payload) VALUES(?1,'agent_delete_requested',?2)", params![row_id,
            serde_json::json!({"type":"agent_delete_requested","at":at,"data":{"attemptId":attempt}}).to_string()])?;
        tx.commit()?;
        Ok(())
    }

    pub fn finish_agent_session_deletion(
        &self,
        row_id: i64,
        agent: &str,
        session: &str,
        attempt: &str,
        confirmed: bool,
    ) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        let raw: String = tx.query_row("SELECT metadata FROM sessions WHERE id=?1 AND agent_profile_id=?2 AND agent_session_id=?3",
            params![row_id, agent, session], |row| row.get(0))?;
        let mut metadata: Value = serde_json::from_str(&raw)?;
        let entry = metadata
            .get_mut("_acpLocalAgentDeletion")
            .and_then(Value::as_object_mut)
            .context("deletion attempt is missing")?;
        ensure!(
            entry.get("attemptId").and_then(Value::as_str) == Some(attempt)
                && entry.get("status").and_then(Value::as_str) == Some("pending"),
            "deletion attempt changed"
        );
        let status = if confirmed {
            "removed_from_list"
        } else {
            "unknown"
        };
        let at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        entry.insert("status".into(), Value::String(status.into()));
        entry.insert("finishedAt".into(), Value::String(at.clone()));
        tx.execute(
            "UPDATE sessions SET metadata=?1 WHERE id=?2",
            params![serde_json::to_string(&metadata)?, row_id],
        )?;
        tx.execute("INSERT INTO events(session_id,kind,payload) VALUES(?1,'agent_delete_result',?2)", params![row_id,
            serde_json::json!({"type":"agent_delete_result","at":at,"data":{"attemptId":attempt,"status":status}}).to_string()])?;
        tx.commit()?;
        Ok(())
    }

    pub fn acknowledge_agent_deletion_unknown(
        &self,
        row_id: i64,
        agent: &str,
        session: &str,
        attempt: &str,
    ) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        let raw: String = tx.query_row("SELECT metadata FROM sessions WHERE id=?1 AND agent_profile_id=?2 AND agent_session_id=?3",
            params![row_id, agent, session], |row| row.get(0))?;
        let mut metadata: Value = serde_json::from_str(&raw)?;
        let entry = metadata
            .get_mut("_acpLocalAgentDeletion")
            .and_then(Value::as_object_mut)
            .context("deletion attempt is missing")?;
        ensure!(
            entry.get("attemptId").and_then(Value::as_str) == Some(attempt)
                && matches!(
                    entry.get("status").and_then(Value::as_str),
                    Some("pending" | "unknown")
                ),
            "deletion result changed"
        );
        let at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        entry.insert("status".into(), Value::String("reviewed_unknown".into()));
        entry.insert("reviewedAt".into(), Value::String(at.clone()));
        tx.execute(
            "UPDATE sessions SET metadata=?1 WHERE id=?2",
            params![serde_json::to_string(&metadata)?, row_id],
        )?;
        tx.execute("INSERT INTO events(session_id,kind,payload) VALUES(?1,'agent_delete_reviewed',?2)", params![row_id,
            serde_json::json!({"type":"agent_delete_reviewed","at":at,"data":{"attemptId":attempt,"status":"unknown"}}).to_string()])?;
        tx.commit()?;
        Ok(())
    }

    pub fn preview_session_deletion(
        &self,
        row_id: i64,
        agent: &str,
        session: &str,
    ) -> Result<SessionDeletionPreview> {
        deletion_preview(&self.db, row_id, agent, session)
    }

    /// Remove only the identified application-owned rows. Source files,
    /// backups, ambiguous legacy media, the agent and other tabs are retained.
    pub fn delete_local_session(
        &self,
        expected: &SessionDeletionPreview,
    ) -> Result<SessionDeletionResult> {
        let tx = self.db.unchecked_transaction()?;
        let (current, legacy) = deletion_preview_and_legacy(
            &tx,
            expected.row_id,
            &expected.agent_profile_id,
            &expected.agent_session_id,
        )?;
        if &current != expected {
            return Err(SessionDeletionError::Changed.into());
        }
        if let Some(mut index) = legacy.index_to_edit {
            index
                .get_mut("sessions")
                .and_then(Value::as_array_mut)
                .context("invalid legacy sessions")?
                .retain(|item| {
                    item.get("sessionId").and_then(Value::as_str)
                        != Some(expected.agent_session_id.as_str())
                });
            if let Some(notices) = index.get_mut("notifications") {
                notices
                    .as_array_mut()
                    .context("invalid legacy notifications")?
                    .retain(|item| {
                        item.get("sessionId").and_then(Value::as_str)
                            != Some(expected.agent_session_id.as_str())
                    });
            }
            tx.execute(
                "UPDATE legacy_index SET raw=?1 WHERE id=1",
                [serde_json::to_vec(&index)?],
            )?;
            tx.execute("DELETE FROM legacy_entries WHERE section='sessions' AND json_extract(payload,'$.sessionId')=?1", [&expected.agent_session_id])?;
            tx.execute("DELETE FROM legacy_entries WHERE section='notifications' AND json_extract(payload,'$.sessionId')=?1", [&expected.agent_session_id])?;
            tx.execute(
                "DELETE FROM legacy_records WHERE session_id=?1",
                [expected.row_id],
            )?;
        }
        if !legacy.present {
            tx.execute("INSERT OR IGNORE INTO media_deletion_queue(asset_id)
            SELECT DISTINCT refs.asset_id FROM media_event_refs refs JOIN events e ON e.cursor=refs.event_cursor
            WHERE e.session_id=?1 AND NOT EXISTS (
                SELECT 1 FROM media_event_refs other JOIN events other_event ON other_event.cursor=other.event_cursor
                WHERE other.asset_id=refs.asset_id AND other_event.session_id IS NOT ?1
            )", [expected.row_id])?;
        }
        tx.execute(
            "DELETE FROM file_drafts WHERE session_id=?1",
            [expected.row_id],
        )?;
        tx.execute(
            "DELETE FROM notifications WHERE session_id=?1",
            [expected.row_id],
        )?;
        tx.execute("DELETE FROM events WHERE session_id=?1", [expected.row_id])?;
        let count = tx.execute(
            "DELETE FROM sessions WHERE id=?1 AND agent_profile_id=?2 AND agent_session_id=?3",
            params![
                expected.row_id,
                expected.agent_profile_id,
                expected.agent_session_id
            ],
        )?;
        if count != 1 {
            return Err(SessionDeletionError::Changed.into());
        }
        tx.execute(
            "INSERT INTO app_metadata(key,value) VALUES (?1,?2)",
            params![
                session_tombstone_key(&expected.agent_profile_id, &expected.agent_session_id),
                chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
            ],
        )?;
        tx.commit()?;
        #[cfg(any(unix, windows))]
        let pending_media_cleanup = self.process_media_deletions().ok();
        #[cfg(not(any(unix, windows)))]
        let pending_media_cleanup = self.pending_media_deletions().ok();
        Ok(SessionDeletionResult {
            pending_media_cleanup,
        })
    }

    pub fn pending_media_deletions(&self) -> Result<usize> {
        let count: i64 =
            self.db
                .query_row("SELECT COUNT(*) FROM media_deletion_queue", [], |row| {
                    row.get(0)
                })?;
        Ok(usize::try_from(count)?)
    }

    #[cfg(any(unix, windows))]
    pub fn process_media_deletions(&self) -> Result<usize> {
        // Old raw records can reference files without a media_event_refs row.
        // Until all legacy references can be indexed, never unlink a queued
        // file when such records may still be present.
        if has_legacy_data(&self.db)? {
            return self.pending_media_deletions();
        }
        let mut statement = self
            .db
            .prepare("SELECT asset_id FROM media_deletion_queue ORDER BY asset_id LIMIT 256")?;
        let ids = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        for id in ids {
            let tx = self.db.unchecked_transaction()?;
            let referenced: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM media_event_refs WHERE asset_id=?1)",
                [&id],
                |row| row.get(0),
            )?;
            if referenced {
                tx.execute("DELETE FROM media_deletion_queue WHERE asset_id=?1", [&id])?;
                tx.commit()?;
            } else if self.media.remove(&id).is_ok() {
                // The queue is removed by the foreign key. If a crash occurs
                // after unlink, retry treats the already-missing file as done.
                tx.execute("DELETE FROM media_assets WHERE id=?1 AND NOT EXISTS (SELECT 1 FROM media_event_refs WHERE asset_id=?1)", [&id])?;
                tx.commit()?;
            }
        }
        self.pending_media_deletions()
    }

    /// Change only app-local labels, never the agent's session or source files.
    /// The revision belongs to these labels, not to branch/cwd metadata.
    pub fn update_session_labels(
        &self,
        row_id: i64,
        agent_profile_id: &str,
        agent_session_id: &str,
        expected_revision: u64,
        alias: &str,
        archived: bool,
    ) -> Result<SessionRecord> {
        const MAX_REVISION: u64 = 9_007_199_254_740_991;
        ensure!(
            row_id > 0 && !agent_profile_id.is_empty() && !agent_session_id.is_empty(),
            "invalid session identity"
        );
        ensure!(
            alias.encode_utf16().count() <= 200 && !alias.contains(['\r', '\n', '\0']),
            "invalid session label"
        );
        ensure!(
            expected_revision < MAX_REVISION,
            "invalid session label revision"
        );
        let tx = self.db.unchecked_transaction()?;
        let raw: Option<String> = tx.query_row(
            "SELECT metadata FROM sessions WHERE id = ?1 AND agent_profile_id = ?2 AND agent_session_id = ?3",
            params![row_id, agent_profile_id, agent_session_id], |row| row.get(0),
        ).optional()?;
        let raw = raw.ok_or(SessionLabelsConflict)?;
        let mut metadata: Value = serde_json::from_str(&raw)?;
        let object = metadata
            .as_object_mut()
            .context("session metadata is not an object")?;
        let revision = match object.get("_acpLocalLabelsRevision") {
            None => 0,
            Some(value) => value
                .as_u64()
                .filter(|value| *value <= MAX_REVISION)
                .context("invalid stored session label revision")?,
        };
        if revision != expected_revision {
            return Err(SessionLabelsConflict.into());
        }
        if alias.is_empty() {
            object.remove("alias");
        } else {
            object.insert("alias".into(), Value::String(alias.to_owned()));
        }
        object.insert("archived".into(), Value::Bool(archived));
        object.insert("_acpLocalLabelsRevision".into(), Value::from(revision + 1));
        let changed = tx.execute(
            "UPDATE sessions SET metadata = ?1 WHERE id = ?2 AND metadata = ?3",
            params![serde_json::to_string(&metadata)?, row_id, raw],
        )?;
        if changed != 1 {
            return Err(SessionLabelsConflict.into());
        }
        tx.commit()?;
        self.session(row_id)
    }

    pub fn append_event(&self, session: Option<i64>, kind: &str, payload: &Value) -> Result<i64> {
        self.append_event_with_media(session, kind, payload, &[])
    }

    #[cfg(any(unix, windows))]
    pub fn put_images(&self, images: &[ValidatedMedia]) -> Result<Vec<MediaInfo>> {
        images.iter().map(|image| self.media.put(image)).collect()
    }

    #[cfg(any(unix, windows))]
    pub fn externalize_update_media(&self, update: &Value) -> Result<(Value, Vec<MediaInfo>)> {
        self.media.externalize_update(update)
    }

    #[cfg(any(unix, windows))]
    pub fn read_session_media(&self, session: i64, id: &str) -> Result<(&'static str, Vec<u8>)> {
        ensure!(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM media_event_refs r JOIN events e ON e.cursor=r.event_cursor WHERE e.session_id=?1 AND r.asset_id=?2)
                OR EXISTS(SELECT 1 FROM legacy_records l WHERE l.session_id=?1 AND l.parsed_json IS NOT NULL AND (
                  (json_extract(l.parsed_json, '$.type')='user' AND EXISTS (
                    SELECT 1 FROM json_each(CASE WHEN json_type(l.parsed_json, '$.data.images')='array'
                      THEN json_extract(l.parsed_json, '$.data.images') ELSE '[]' END) item
                    WHERE item.type='object' AND json_extract(CASE WHEN item.type='object' THEN item.value ELSE '{}' END, '$.assetId')=?2
                      AND json_extract(CASE WHEN item.type='object' THEN item.value ELSE '{}' END, '$.mimeType') IN ('image/png','image/jpeg','image/gif','image/webp')
                  ))
                ))",
            params![session, id], |row| row.get::<_, bool>(0)
        )?, "image is not referenced by this session");
        self.media.read(id)
    }

    pub fn read_legacy_image(
        &self,
        session: i64,
        position: i64,
        pointer: &str,
        content_hash: &str,
    ) -> Result<(&'static str, Vec<u8>)> {
        ensure!(position > 0, "invalid legacy record position");
        let raw: Option<String> = self.db.query_row(
            "SELECT parsed_json FROM legacy_records WHERE rowid=?1 AND session_id=?2 AND parsed_json IS NOT NULL AND length(CAST(parsed_json AS BLOB)) <= ?3",
            params![position, session, MAX_LEGACY_INPUT_BYTES], |row| row.get(0),
        ).optional()?;
        let event: Value = serde_json::from_str(&raw.context("legacy image record unavailable")?)?;
        crate::media::legacy_image_bytes(&event, pointer, content_hash)
    }

    fn append_event_with_media_inner(
        &self,
        session: Option<i64>,
        kind: &str,
        payload: &Value,
        media: &[(&str, &str, usize)],
    ) -> Result<i64> {
        let tx = self.db.unchecked_transaction()?;
        let cursor = Self::insert_event_with_media(&tx, session, kind, payload, media)?;
        tx.commit()?;
        Ok(cursor)
    }

    fn insert_event_with_media(
        db: &Connection,
        session: Option<i64>,
        kind: &str,
        payload: &Value,
        media: &[(&str, &str, usize)],
    ) -> Result<i64> {
        ensure!(!kind.is_empty(), "event kind must not be empty");
        ensure!(
            media.is_empty() || session.is_some(),
            "media requires a session"
        );
        let data = serde_json::to_string(payload)?;
        ensure!(
            data.len() <= 16 * 1024 * 1024,
            "event exceeds the 16 MiB limit"
        );
        db.execute(
            "INSERT INTO events(session_id, kind, payload) VALUES (?1, ?2, ?3)",
            params![session, kind, data],
        )?;
        let cursor = db.last_insert_rowid();
        for (id, mime, size) in media {
            db.execute("INSERT INTO media_assets(id,mime_type,size) VALUES(?1,?2,?3) ON CONFLICT(id) DO NOTHING", params![id, mime, *size as i64])?;
            ensure!(db.query_row("SELECT EXISTS(SELECT 1 FROM media_assets WHERE id=?1 AND mime_type=?2 AND size=?3)", params![id, mime, *size as i64], |row| row.get::<_, bool>(0))?, "image metadata conflicts with existing data");
            db.execute(
                "INSERT OR IGNORE INTO media_event_refs(event_cursor,asset_id) VALUES(?1,?2)",
                params![cursor, id],
            )?;
            db.execute("DELETE FROM media_deletion_queue WHERE asset_id=?1", [id])?;
        }
        if let Some(session) = session {
            apply_notification(db, session, kind, payload)?;
            if kind == "update" {
                apply_session_info(db, session, payload.get("data"))?;
            }
        }
        Ok(cursor)
    }

    pub(crate) fn with_event_batch<T>(
        &self,
        operation: impl FnOnce(&EventBatch<'_>) -> Result<T>,
    ) -> Result<T> {
        let tx = self.db.unchecked_transaction()?;
        let result = operation(&EventBatch {
            db: &tx,
            store: self,
        })?;
        tx.commit()?;
        Ok(result)
    }

    /// Stream committed events for the initial replay without retaining the
    /// entire history in memory. The caller holds the store lock throughout.
    pub(crate) fn visit_event_range(
        &self,
        session: i64,
        first: i64,
        last: i64,
        mut visit: impl FnMut(i64, Value) -> Result<()>,
    ) -> Result<()> {
        ensure!(first > 0 && last >= first, "invalid event range");
        let mut statement = self.db.prepare(
            "SELECT cursor,payload FROM events WHERE session_id=?1 AND cursor BETWEEN ?2 AND ?3 ORDER BY cursor",
        )?;
        let mut rows = statement.query(params![session, first, last])?;
        while let Some(row) = rows.next()? {
            let cursor = row.get(0)?;
            let payload: String = row.get(1)?;
            visit(cursor, serde_json::from_str(&payload)?)?;
        }
        Ok(())
    }

    #[cfg(any(unix, windows))]
    pub fn append_event_with_media(
        &self,
        session: Option<i64>,
        kind: &str,
        payload: &Value,
        media: &[MediaInfo],
    ) -> Result<i64> {
        let refs: Vec<_> = media
            .iter()
            .map(|image| (image.asset_id.as_str(), image.mime_type, image.size))
            .collect();
        self.append_event_with_media_inner(session, kind, payload, &refs)
    }

    #[cfg(not(any(unix, windows)))]
    pub fn append_event_with_media(
        &self,
        session: Option<i64>,
        kind: &str,
        payload: &Value,
        media: &[MediaInfo],
    ) -> Result<i64> {
        ensure!(media.is_empty(), "images are unsupported on this platform");
        self.append_event_with_media_inner(session, kind, payload, &[])
    }

    pub fn update_requested_settings(
        &self,
        session: i64,
        agent: &str,
        agent_session: &str,
        update: RequestedSettingsUpdate<'_>,
    ) -> Result<()> {
        ensure!(
            update
                .context
                .is_none_or(|value| matches!(value, "inherit" | "default" | "long_context")),
            "invalid context setting"
        );
        if let Some(fusion) = update.fusion {
            fusion.validate()?;
        }
        let tx = self.db.unchecked_transaction()?;
        let raw: String = tx.query_row(
            "SELECT metadata FROM sessions WHERE id=?1 AND agent_profile_id=?2 AND agent_session_id=?3",
            params![session, agent, agent_session],
            |row| row.get(0),
        )?;
        let mut metadata: Value = serde_json::from_str(&raw)?;
        let object = metadata
            .as_object_mut()
            .context("session metadata is not an object")?;
        ensure!(
            object.get("requestedContext") == update.expected_context
                && object.get("requestedFusion") == update.expected_fusion
                && object.get("fusion") == update.expected_legacy_fusion,
            "saved launch settings changed while opening"
        );
        if let Some(requested) = update.context {
            object.insert(
                "requestedContext".into(),
                Value::String(requested.to_owned()),
            );
        }
        object.insert(
            "requestedFusion".into(),
            serde_json::to_value(update.fusion)?,
        );
        tx.execute(
            "UPDATE sessions SET metadata=?1 WHERE id=?2",
            params![serde_json::to_string(&metadata)?, session],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn observe_branch(&self, session: i64, branch: Option<&str>) -> Result<()> {
        let raw: String = self.db.query_row(
            "SELECT metadata FROM sessions WHERE id = ?1",
            [session],
            |row| row.get(0),
        )?;
        let mut metadata: Value = serde_json::from_str(&raw)?;
        let object = metadata
            .as_object_mut()
            .context("session metadata is not an object")?;
        let mut branches = object
            .get("branches")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for candidate in [object.get("branch").and_then(Value::as_str), branch]
            .into_iter()
            .flatten()
        {
            if !branches
                .iter()
                .any(|value| value.as_str() == Some(candidate))
            {
                branches.push(Value::String(candidate.to_owned()));
            }
        }
        object.insert(
            "branch".into(),
            branch.map_or(Value::Null, |s| Value::String(s.to_owned())),
        );
        object.insert("branches".into(), Value::Array(branches));
        self.db.execute(
            "UPDATE sessions SET metadata = ?1 WHERE id = ?2",
            params![serde_json::to_string(&metadata)?, session],
        )?;
        Ok(())
    }

    pub fn confirm_session_directory(
        &self,
        session: i64,
        expected: &Value,
        identity: (u64, u64),
    ) -> Result<()> {
        let raw: String = self.db.query_row(
            "SELECT metadata FROM sessions WHERE id = ?1",
            [session],
            |row| row.get(0),
        )?;
        let mut metadata: Value = serde_json::from_str(&raw)?;
        let object = metadata
            .as_object_mut()
            .context("session metadata is not an object")?;
        let previous = object.get("cwdIdentity").cloned().unwrap_or(Value::Null);
        ensure!(
            &previous == expected,
            "session directory changed while confirming"
        );
        let next = serde_json::json!({"dev":identity.0,"ino":identity.1});
        if previous == next {
            return Ok(());
        }
        let mut history = object
            .get("cwdIdentityHistory")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        ensure!(
            history.len() < 256,
            "directory confirmation history limit reached"
        );
        history.push(serde_json::json!({"previous":previous,"current":next,
            "confirmedAt":chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)}));
        object.insert("cwdIdentityHistory".into(), Value::Array(history));
        object.insert("cwdIdentity".into(), next);
        self.db.execute(
            "UPDATE sessions SET metadata = ?1 WHERE id = ?2",
            params![serde_json::to_string(&metadata)?, session],
        )?;
        Ok(())
    }

    pub fn event_payload(&self, cursor: i64) -> Result<Option<Value>> {
        let raw: Option<String> = self
            .db
            .query_row(
                "SELECT payload FROM events WHERE cursor = ?1",
                [cursor],
                |row| row.get(0),
            )
            .optional()?;
        raw.map(|value| serde_json::from_str(&value).map_err(Into::into))
            .transpose()
    }

    pub fn latest_history_cursor(&self, session: i64) -> Result<Option<HistoryCursor>> {
        let event: Option<i64> = self.db.query_row(
            "SELECT MAX(cursor) FROM events WHERE session_id = ?1",
            [session],
            |row| row.get(0),
        )?;
        if let Some(position) = event {
            return Ok(Some(HistoryCursor {
                source: HistorySource::Event,
                position,
            }));
        }
        let legacy: Option<i64> = self.db.query_row(
            "SELECT MAX(rowid) FROM legacy_records WHERE session_id = ?1",
            [session],
            |row| row.get(0),
        )?;
        Ok(legacy.map(|position| HistoryCursor {
            source: HistorySource::Legacy,
            position,
        }))
    }

    /// A failed write can have an uncertain outcome. Do not inspect a
    /// connection that may still contain an unfinished transaction.
    pub(crate) fn recovery_history_cursor(&self, session: i64) -> Result<Option<HistoryCursor>> {
        ensure!(
            self.db.is_autocommit(),
            "storage transaction did not finish"
        );
        self.latest_history_cursor(session)
    }

    /// An operation ID is recorded with the user event before it can be sent
    /// to an agent. A recovered record means "do not resend", not "succeeded".
    pub fn operation_event(&self, operation_id: &str) -> Result<Option<Value>> {
        let raw: Option<String> = self
            .db
            .query_row(
                "SELECT payload FROM events WHERE kind = 'user'
             AND json_extract(payload, '$.data.operationId') = ?1 ORDER BY cursor LIMIT 1",
                [operation_id],
                |row| row.get(0),
            )
            .optional()?;
        raw.map(|value| serde_json::from_str(&value).map_err(Into::into))
            .transpose()
    }

    fn validate_draft_path(relative_path: &str) -> Result<()> {
        use std::path::Component;
        ensure!(
            !relative_path.is_empty()
                && relative_path.len() <= 4096
                && !relative_path.contains('\0'),
            "invalid draft path"
        );
        let path = Path::new(relative_path);
        ensure!(
            !path.is_absolute() && path.components().all(|c| matches!(c, Component::Normal(_))),
            "invalid draft path"
        );
        #[cfg(not(windows))]
        let normalized: PathBuf = path
            .components()
            .map(|component| component.as_os_str())
            .collect();
        #[cfg(not(windows))]
        ensure!(
            normalized.to_str() == Some(relative_path),
            "draft path must be normalized"
        );
        #[cfg(windows)]
        {
            let normalized = path
                .components()
                .map(|part| {
                    part.as_os_str()
                        .to_str()
                        .context("draft path must be UTF-8")
                })
                .collect::<Result<Vec<_>>>()?
                .join("/");
            ensure!(
                normalized == relative_path,
                "draft path must use normalized forward slashes"
            );
        }
        Ok(())
    }

    fn validate_draft_target(
        &self,
        session: i64,
        workspace: i64,
        relative_path: &str,
    ) -> Result<()> {
        Self::validate_draft_path(relative_path)?;
        self.registered_workspace_for_session(session, workspace)?;
        Ok(())
    }

    fn registered_workspace_for_session(
        &self,
        session: i64,
        workspace: i64,
    ) -> Result<(PathBuf, PathBuf)> {
        let (root, cwd, approved): (String, Option<String>, bool) = self.db.query_row(
            "SELECT root.canonical_path, cwd.canonical_path, root.approved FROM sessions s
             JOIN workspaces root ON root.id = ?2 LEFT JOIN workspaces cwd ON cwd.id = s.workspace_id
             WHERE s.id = ?1", params![session, workspace],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).context("unknown draft target")?;
        ensure!(
            approved
                && cwd
                    .as_deref()
                    .is_some_and(|cwd| Path::new(cwd).starts_with(Path::new(&root))),
            "draft workspace does not contain the session working directory"
        );
        Ok((
            PathBuf::from(root),
            PathBuf::from(cwd.context("session working directory unavailable")?),
        ))
    }

    /// Returns the approved root and its recorded filesystem identity for
    /// descriptor-based access. Drafts remain readable if the folder vanishes.
    pub fn workspace_for_session(
        &self,
        session: i64,
        workspace: i64,
    ) -> Result<(PathBuf, u64, u64)> {
        let (root, cwd) = self.registered_workspace_for_session(session, workspace)?;
        let (dev, ino) = self
            .current_root_identity(workspace, &root)?
            .context("workspace changed or needs explicit confirmation")?;
        let actual = directory_identity(&cwd)?;
        let record = self.session(session)?;
        let saved = (
            record
                .metadata
                .pointer("/cwdIdentity/dev")
                .and_then(Value::as_u64),
            record
                .metadata
                .pointer("/cwdIdentity/ino")
                .and_then(Value::as_u64),
        );
        ensure!(
            saved == (Some(actual.0), Some(actual.1)),
            "session working directory changed or needs confirmation"
        );
        Ok((root, dev, ino))
    }

    pub fn list_file_drafts(
        &self,
        session: i64,
        workspace: i64,
        after: Option<&str>,
        limit: usize,
    ) -> Result<DraftPage> {
        self.registered_workspace_for_session(session, workspace)?;
        ensure!((1..=100).contains(&limit), "invalid draft page limit");
        if let Some(after) = after {
            Self::validate_draft_path(after)?;
        }
        let mut statement = self.db.prepare(
            "SELECT relative_path, revision FROM file_drafts
             WHERE session_id = ?1 AND workspace_id = ?2
               AND (?3 IS NULL OR relative_path COLLATE BINARY > ?3)
             ORDER BY relative_path COLLATE BINARY LIMIT ?4",
        )?;
        let mut entries = statement
            .query_map(
                params![session, workspace, after, (limit + 1) as i64],
                |row| {
                    Ok(DraftEntry {
                        path: row.get(0)?,
                        revision: row.get(1)?,
                    })
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for entry in &entries {
            Self::validate_draft_path(&entry.path)?;
            ensure!(entry.revision > 0, "invalid stored draft revision");
        }
        let next_after = if entries.len() > limit {
            entries.pop();
            entries.last().map(|entry| entry.path.clone())
        } else {
            None
        };
        Ok(DraftPage {
            entries,
            next_after,
        })
    }

    pub fn file_draft(
        &self,
        session: i64,
        workspace: i64,
        relative_path: &str,
    ) -> Result<Option<FileDraft>> {
        self.validate_draft_target(session, workspace, relative_path)?;
        Ok(self
            .db
            .query_row(
                "SELECT text, base_version, revision, updated_at FROM file_drafts
             WHERE session_id = ?1 AND workspace_id = ?2 AND relative_path = ?3",
                params![session, workspace, relative_path],
                |row| {
                    Ok(FileDraft {
                        session_id: session,
                        workspace_id: workspace,
                        relative_path: relative_path.to_owned(),
                        text: row.get(0)?,
                        base_version: row.get(1)?,
                        revision: row.get(2)?,
                        updated_at: row.get(3)?,
                    })
                },
            )
            .optional()?)
    }

    /// `None` inserts a new draft; an existing draft requires its exact
    /// revision. A slow save in one tab cannot overwrite a newer draft.
    pub fn save_file_draft(&self, input: DraftWrite<'_>) -> Result<FileDraft> {
        let DraftWrite {
            session_id: session,
            workspace_id: workspace,
            relative_path,
            text,
            base_version,
            expected_revision,
        } = input;
        self.validate_draft_target(session, workspace, relative_path)?;
        ensure!(
            text.len() <= 1024 * 1024 && !text.contains('\0'),
            "invalid draft content"
        );
        if let Some(version) = base_version {
            ensure!(
                version.len() == 64 && version.bytes().all(|b| b.is_ascii_hexdigit()),
                "invalid base version"
            );
        }
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let changed = if let Some(revision) = expected_revision {
            ensure!(revision > 0, "invalid draft revision");
            self.db.execute("UPDATE file_drafts SET text = ?4, base_version = ?5, revision = revision + 1, updated_at = ?6
                WHERE session_id = ?1 AND workspace_id = ?2 AND relative_path = ?3 AND revision = ?7",
                params![session, workspace, relative_path, text, base_version, now, revision])?
        } else {
            let count: i64 = self.db.query_row(
                "SELECT COUNT(*) FROM file_drafts WHERE session_id = ?1 AND workspace_id = ?2",
                params![session, workspace],
                |row| row.get(0),
            )?;
            ensure!(count < 256, "draft limit reached");
            self.db.execute("INSERT OR IGNORE INTO file_drafts(session_id, workspace_id, relative_path, text, base_version, revision, updated_at)
                VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6)", params![session, workspace, relative_path, text, base_version, now])?
        };
        ensure!(changed == 1, "draft changed in another tab");
        self.file_draft(session, workspace, relative_path)?
            .context("saved draft unavailable")
    }

    pub fn delete_file_draft(
        &self,
        session: i64,
        workspace: i64,
        relative_path: &str,
        expected_revision: i64,
    ) -> Result<()> {
        self.validate_draft_target(session, workspace, relative_path)?;
        ensure!(expected_revision > 0, "invalid draft revision");
        let changed = self.db.execute(
            "DELETE FROM file_drafts WHERE session_id = ?1 AND workspace_id = ?2
            AND relative_path = ?3 AND revision = ?4",
            params![session, workspace, relative_path, expected_revision],
        )?;
        ensure!(changed == 1, "draft changed or was already removed");
        Ok(())
    }

    pub fn goals(&self, cwd: &str) -> Result<Vec<Goal>> {
        let mut statement = self.db.prepare("SELECT id,cwd,title,now,blocker,next,revision,created_at,updated_at FROM goals WHERE cwd=?1 ORDER BY created_at,id LIMIT 101")?;
        let rows = statement.query_map([cwd], |row| {
            Ok(Goal {
                id: row.get(0)?,
                cwd: row.get(1)?,
                fields: GoalFields {
                    title: row.get(2)?,
                    now: row.get(3)?,
                    blocker: row.get(4)?,
                    next: row.get(5)?,
                },
                revision: row.get(6)?,
                created_at: row.get(7)?,
                updated_at: row.get(8)?,
            })
        })?;
        let goals: Vec<Goal> = rows.collect::<rusqlite::Result<_>>()?;
        ensure!(goals.len() <= 100, "goal limit exceeded");
        Ok(goals)
    }

    pub fn create_goal(&self, cwd: &str, id: &str, fields: &GoalFields) -> Result<Goal> {
        let fields = fields.validated()?;
        ensure!(
            Uuid::parse_str(id).is_ok_and(|parsed| parsed.to_string() == id),
            "invalid goal ID"
        );
        ensure!(
            !self.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM goal_tombstones WHERE id=?1)",
                [id],
                |row| row.get::<_, bool>(0)
            )?,
            "deleted goal ID cannot be reused"
        );
        if let Some(existing_cwd) = self
            .db
            .query_row("SELECT cwd FROM goals WHERE id=?1", [id], |row| {
                row.get::<_, String>(0)
            })
            .optional()?
        {
            ensure!(existing_cwd == cwd, "goal ID already exists");
            let goal = self
                .goals(cwd)?
                .into_iter()
                .find(|goal| goal.id == id)
                .context("existing goal unavailable")?;
            ensure!(
                goal.fields == fields,
                "goal ID was already used with different content"
            );
            return Ok(goal);
        }
        let count: i64 =
            self.db
                .query_row("SELECT count(*) FROM goals WHERE cwd=?1", [cwd], |row| {
                    row.get(0)
                })?;
        ensure!(count < 100, "goal limit reached");
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        self.db.execute("INSERT INTO goals(id,cwd,title,now,blocker,next,revision,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?6,1,?7,?7)",
            params![id, cwd, fields.title, fields.now, fields.blocker, fields.next, now])?;
        Ok(Goal {
            id: id.into(),
            cwd: cwd.into(),
            fields,
            revision: 1,
            created_at: Some(now.clone()),
            updated_at: Some(now),
        })
    }

    pub fn update_goal(
        &self,
        cwd: &str,
        id: &str,
        revision: i64,
        fields: &GoalFields,
    ) -> Result<Goal> {
        ensure!(id.len() <= 512 && revision > 0, "invalid goal target");
        let fields = fields.validated()?;
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let changed = self.db.execute("UPDATE goals SET title=?1,now=?2,blocker=?3,next=?4,revision=revision+1,updated_at=?5 WHERE id=?6 AND cwd=?7 AND revision=?8",
            params![fields.title,fields.now,fields.blocker,fields.next,now,id,cwd,revision])?;
        ensure!(
            changed == 1,
            "goal changed or does not belong to this workspace"
        );
        self.goals(cwd)?
            .into_iter()
            .find(|goal| goal.id == id)
            .context("updated goal unavailable")
    }

    pub fn delete_goal(&self, cwd: &str, id: &str, revision: i64) -> Result<()> {
        ensure!(id.len() <= 512 && revision > 0, "invalid goal target");
        let tx = self.db.unchecked_transaction()?;
        let changed = tx.execute(
            "DELETE FROM goals WHERE id=?1 AND cwd=?2 AND revision=?3",
            params![id, cwd, revision],
        )?;
        ensure!(
            changed == 1,
            "goal changed or does not belong to this workspace"
        );
        let legacy: Option<Vec<u8>> = tx
            .query_row("SELECT raw FROM legacy_index WHERE id=1", [], |row| {
                row.get(0)
            })
            .optional()?;
        if let Some(raw) = legacy {
            let mut index: Value =
                serde_json::from_slice(&raw).context("legacy index could not be updated safely")?;
            if let Some(value) = index.get_mut("goals") {
                let goals = value
                    .as_array_mut()
                    .context("legacy goal list is invalid")?;
                let before = goals.len();
                goals.retain(|goal| {
                    !(goal.get("id").and_then(Value::as_str) == Some(id)
                        && goal.get("cwd").and_then(Value::as_str) == Some(cwd))
                });
                if goals.len() != before {
                    tx.execute(
                        "UPDATE legacy_index SET raw=?1 WHERE id=1",
                        [serde_json::to_vec(&index)?],
                    )?;
                }
            }
        }
        tx.execute("DELETE FROM legacy_entries WHERE section='goals' AND json_extract(payload,'$.id')=?1 AND json_extract(payload,'$.cwd')=?2", params![id,cwd])?;
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        tx.execute(
            "INSERT INTO goal_tombstones(id,cwd,deleted_at) VALUES(?1,?2,?3)",
            params![id, cwd, now],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn notifications(&self, before: Option<i64>, limit: usize) -> Result<NotificationPage> {
        ensure!(
            (1..=100).contains(&limit) && before.is_none_or(|cursor| cursor > 0),
            "invalid notification page"
        );
        let mut statement = self.db.prepare("SELECT n.rowid,n.id,n.session_id,n.agent_session_id,s.agent_profile_id,n.kind,n.at,n.read,n.resolved,n.resolution FROM notifications n LEFT JOIN sessions s ON s.id=n.session_id AND s.agent_session_id=n.agent_session_id WHERE n.rowid < ?1 ORDER BY n.rowid DESC LIMIT ?2")?;
        let rows = statement.query_map(
            params![before.unwrap_or(i64::MAX), (limit + 1) as i64],
            |row| {
                Ok(Notification {
                    cursor: row.get(0)?,
                    id: row.get(1)?,
                    session_id: row.get(2)?,
                    agent_session_id: row.get(3)?,
                    agent_profile_id: row.get(4)?,
                    kind: row.get(5)?,
                    at: row.get(6)?,
                    read: row.get(7)?,
                    resolved: row.get(8)?,
                    resolution: row.get(9)?,
                })
            },
        )?;
        let mut notifications: Vec<_> = rows.collect::<rusqlite::Result<_>>()?;
        let has_more = notifications.len() > limit;
        notifications.truncate(limit);
        let next_before = if has_more {
            notifications.last().map(|notice| notice.cursor)
        } else {
            None
        };
        Ok(NotificationPage {
            notifications,
            next_before,
        })
    }

    pub fn mark_notifications_read(&self, ids: &[String]) -> Result<()> {
        ensure!(
            ids.len() <= 100 && ids.iter().all(|id| !id.is_empty() && id.len() <= 512),
            "invalid notification IDs"
        );
        let tx = self.db.unchecked_transaction()?;
        for id in ids {
            tx.execute("UPDATE notifications SET read=1 WHERE id=?1", [id])?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn delete_notification(&self, id: &str) -> Result<()> {
        ensure!(!id.is_empty() && id.len() <= 512, "invalid notification ID");
        let tx = self.db.unchecked_transaction()?;
        ensure!(
            tx.execute("DELETE FROM notifications WHERE id=?1", [id])? == 1,
            "notification not found"
        );
        let legacy: Option<Vec<u8>> = tx
            .query_row("SELECT raw FROM legacy_index WHERE id=1", [], |row| {
                row.get(0)
            })
            .optional()?;
        if let Some(raw) = legacy {
            let mut index: Value =
                serde_json::from_slice(&raw).context("legacy index could not be updated safely")?;
            if let Some(value) = index.get_mut("notifications") {
                let notices = value
                    .as_array_mut()
                    .context("legacy notification list is invalid")?;
                let before = notices.len();
                notices.retain(|notice| notice.get("id").and_then(Value::as_str) != Some(id));
                if notices.len() != before {
                    tx.execute(
                        "UPDATE legacy_index SET raw=?1 WHERE id=1",
                        [serde_json::to_vec(&index)?],
                    )?;
                }
            }
        }
        tx.execute("DELETE FROM legacy_entries WHERE section='notifications' AND json_extract(payload,'$.id')=?1", [id])?;
        tx.commit()?;
        Ok(())
    }

    pub fn desktop_notifications_enabled(&self) -> Result<bool> {
        let value: Option<String> = self
            .db
            .query_row(
                "SELECT value FROM app_metadata WHERE key='desktop_notifications'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        match value.as_deref() {
            None | Some("false") => Ok(false),
            Some("true") => Ok(true),
            _ => bail!("invalid notification preference"),
        }
    }

    pub fn set_desktop_notifications_enabled(&self, enabled: bool) -> Result<()> {
        self.db.execute("INSERT INTO app_metadata(key,value) VALUES('desktop_notifications',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [if enabled {"true"} else {"false"}])?;
        Ok(())
    }

    pub fn notification_preferences(&self) -> Result<NotificationPreferenceState> {
        read_notification_preferences(&self.db)
    }

    pub fn set_notification_preferences(
        &self,
        expected_revision: i64,
        values: NotificationPreferences,
    ) -> Result<NotificationPreferenceState> {
        ensure!(
            (0..MAX_NOTIFICATION_PREFERENCE_REVISION).contains(&expected_revision),
            "invalid notification preference revision"
        );
        let tx = self.db.unchecked_transaction()?;
        let current = read_notification_preferences(&tx)?;
        if current.revision != expected_revision {
            return Err(NotificationPreferencesConflict.into());
        }
        let updated = NotificationPreferenceState {
            revision: current.revision + 1,
            configured: true,
            values,
        };
        tx.execute(
            "INSERT INTO app_metadata(key,value) VALUES('notification_preferences_v1',?1) \
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [serde_json::to_string(&updated)?],
        )?;
        tx.commit()?;
        Ok(updated)
    }

    /// Controls and diagnostics alone are not a conversation transcript.
    pub fn has_conversation_history(&self, session: i64) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT EXISTS(
               SELECT 1 FROM events WHERE session_id = ?1 AND (
                 kind IN ('user', 'history_snapshot') OR
                 (kind = 'update' AND json_extract(payload, '$.data.sessionUpdate') IN
                   ('user_message_chunk', 'agent_message_chunk', 'agent_thought_chunk', 'tool_call', 'tool_call_update', 'plan'))
               )
               UNION ALL
               SELECT 1 FROM legacy_records WHERE session_id = ?1 AND parsed_json IS NOT NULL AND (
                 json_extract(parsed_json, '$.type') IN ('user', 'history_snapshot') OR
                 (json_extract(parsed_json, '$.type') = 'update' AND json_extract(parsed_json, '$.data.sessionUpdate') IN
                   ('user_message_chunk', 'agent_message_chunk', 'agent_thought_chunk', 'tool_call', 'tool_call_update', 'plan'))
               ) LIMIT 1
             )", [session], |row| row.get(0),
        )?)
    }

    /// A recovery is safe to offer only when the recorded replay updates are
    /// an exact prefix of this capture and no local conversation edits exist.
    /// Legacy and unknown local records are deliberately not inferred away.
    pub(crate) fn replay_recovery_plan(
        &self,
        archive: &ReplayArchive,
        identity: &ReplayCaptureIdentity<'_>,
        basis: &HistoryCursor,
    ) -> Result<ReplayRecoveryPlan> {
        let tx = self.db.unchecked_transaction()?;
        let result = self.replay_recovery_plan_inside(archive, identity, basis)?;
        tx.commit()?;
        Ok(result)
    }

    fn replay_recovery_plan_inside(
        &self,
        archive: &ReplayArchive,
        identity: &ReplayCaptureIdentity<'_>,
        basis: &HistoryCursor,
    ) -> Result<ReplayRecoveryPlan> {
        const MAX_LOCAL_EVENTS: usize = 10_000;
        const MAX_LOCAL_BYTES: usize = 65 * 1024 * 1024;
        verify_replay_session(&self.db, identity.row, identity.profile, identity.session)?;
        ensure!(
            basis.source == HistorySource::Event
                && self.latest_history_cursor(identity.row)?.as_ref() == Some(basis),
            ReplayRecoveryConflict
        );
        let has_legacy: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM legacy_records WHERE session_id=?1)",
            [identity.row],
            |row| row.get(0),
        )?;
        ensure!(!has_legacy, ReplayRecoveryConflict);
        let mut statement = self.db.prepare(
            "SELECT cursor,kind,length(CAST(payload AS BLOB)),payload FROM events
             WHERE session_id=?1 AND cursor<=?2 ORDER BY cursor LIMIT ?3",
        )?;
        let mut rows = statement.query(params![
            identity.row,
            basis.position,
            (MAX_LOCAL_EVENTS + 1) as i64
        ])?;
        let mut count = 0_usize;
        let mut bytes = 0_usize;
        let mut last_cursor = None;
        let mut next_local = || -> Result<Option<Value>> {
            while let Some(row) = rows.next()? {
                count += 1;
                let cursor: i64 = row.get(0)?;
                let kind: String = row.get(1)?;
                let size: i64 = row.get(2)?;
                let size = usize::try_from(size).map_err(|_| ReplayRecoveryConflict)?;
                bytes = bytes.checked_add(size).ok_or(ReplayRecoveryConflict)?;
                ensure!(
                    count <= MAX_LOCAL_EVENTS && bytes <= MAX_LOCAL_BYTES,
                    ReplayRecoveryConflict
                );
                last_cursor = Some(cursor);
                let raw: String = row.get(3)?;
                let event: Value =
                    serde_json::from_str(&raw).map_err(|_| ReplayRecoveryConflict)?;
                ensure!(
                    event.get("type").and_then(Value::as_str) == Some(kind.as_str())
                        && event.get("rowId").and_then(Value::as_i64) == Some(identity.row)
                        && event.get("agentProfileId").and_then(Value::as_str)
                            == Some(identity.profile)
                        && event.get("sessionId").and_then(Value::as_str) == Some(identity.session),
                    ReplayRecoveryConflict
                );
                match event.get("replay") {
                    Some(Value::Bool(true)) => {
                        ensure!(kind == "update", ReplayRecoveryConflict);
                        return Ok(Some(
                            event.get("data").cloned().ok_or(ReplayRecoveryConflict)?,
                        ));
                    }
                    None | Some(Value::Bool(false)) => {
                        let control = kind == "update"
                            && matches!(
                                event.pointer("/data/sessionUpdate").and_then(Value::as_str),
                                Some(
                                    "available_commands_update"
                                        | "config_option_update"
                                        | "usage_update"
                                        | "session_info_update"
                                )
                            );
                        let closure = kind == "connection_closed"
                            && event.get("turn").is_none_or(Value::is_null);
                        ensure!(
                            control || closure || kind == "launch_policy",
                            ReplayRecoveryConflict
                        );
                    }
                    _ => return Err(ReplayRecoveryConflict.into()),
                }
            }
            Ok(None)
        };
        let mut matched = 0_usize;
        let mut exhausted = false;
        let stats = archive.visit(identity, |_, raw| {
            if exhausted {
                return Ok(());
            }
            let Some(local) = next_local()? else {
                exhausted = true;
                return Ok(());
            };
            let params: Value = serde_json::from_str(raw)?;
            let update = params.get("update").ok_or(ReplayRecoveryConflict)?;
            #[cfg(any(unix, windows))]
            let normalized = crate::media::canonicalize_update_media(update)
                .map_err(|_| ReplayRecoveryConflict)?;
            #[cfg(not(any(unix, windows)))]
            let normalized = update.clone();
            ensure!(local == normalized, ReplayRecoveryConflict);
            matched += 1;
            Ok(())
        })?;
        ensure!(
            next_local()?.is_none() && matched > 0,
            ReplayRecoveryConflict
        );
        drop(next_local);
        ensure!(last_cursor == Some(basis.position), ReplayRecoveryConflict);
        Ok(ReplayRecoveryPlan {
            matched,
            remaining: stats
                .count
                .checked_sub(matched)
                .ok_or(ReplayRecoveryConflict)?,
            digest: stats.digest,
        })
    }

    /// Only a terminal event proves a turn outcome. A recorded user request
    /// without one can have reached the agent and remains indeterminate.
    pub fn last_turn_event(&self, session: i64) -> Result<Option<(String, Value)>> {
        let raw: Option<(String, String)> = self
            .db
            .query_row(
                "SELECT kind,payload FROM events WHERE session_id=?1 AND
             (kind IN ('user','turn_end','turn_error') OR
              (kind='connection_closed' AND json_type(payload,'$.turn')='text'))
             ORDER BY cursor DESC LIMIT 1",
                [session],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((kind, payload)) = raw {
            return Ok(Some((kind, serde_json::from_str(&payload)?)));
        }

        // Imported records predate all native events. Use the old store's
        // actual turn record, never its potentially stale activity metadata.
        // A malformed, incomplete, oversized, or unknown later line leaves
        // the outcome unknown rather than promoting an older completion.
        let agent_session: Option<String> = self
            .db
            .query_row(
                "SELECT agent_session_id FROM sessions WHERE id=?1",
                [session],
                |row| row.get(0),
            )
            .optional()?;
        let Some(agent_session) = agent_session else {
            return Ok(None);
        };
        let mut statement = self.db.prepare(
            "SELECT length(raw), substr(raw,-1,1)=x'0a',
                    CASE WHEN length(raw)<=131072 THEN parsed_json END
             FROM legacy_records WHERE session_id=?1 ORDER BY rowid DESC LIMIT 128",
        )?;
        let mut rows = statement.query([session])?;
        let mut bytes = 0_u64;
        let mut cleanup_turn: Option<String> = None;
        while let Some(row) = rows.next()? {
            let size: i64 = row.get(0)?;
            let complete: Option<bool> = row.get(1)?;
            let payload: Option<String> = row.get(2)?;
            bytes = bytes.saturating_add(u64::try_from(size).unwrap_or(u64::MAX));
            if complete != Some(true) || bytes > 1024 * 1024 {
                return Ok(None);
            }
            let Some(event) = payload.and_then(|text| serde_json::from_str::<Value>(&text).ok())
            else {
                return Ok(None);
            };
            if event.get("sessionId").and_then(Value::as_str) != Some(agent_session.as_str()) {
                return Ok(None);
            }
            match event.get("replay") {
                Some(Value::Bool(true)) => continue,
                None | Some(Value::Bool(false)) => {}
                _ => return Ok(None),
            }
            let in_turn = match event.get("turn") {
                None | Some(Value::Null) => false,
                Some(Value::String(turn)) if !turn.trim().is_empty() => true,
                _ => return Ok(None),
            };
            let Some(kind) = event.get("type").and_then(Value::as_str) else {
                return Ok(None);
            };
            match kind {
                "user" | "turn_error" => return Ok(Some((kind.to_owned(), event))),
                "turn_end" if in_turn => {
                    if cleanup_turn
                        .as_deref()
                        .is_some_and(|turn| event.get("turn").and_then(Value::as_str) != Some(turn))
                    {
                        return Ok(None);
                    }
                    return Ok(Some((kind.to_owned(), event)));
                }
                "turn_end" => return Ok(None),
                "connection_closed" if in_turn => return Ok(Some((kind.to_owned(), event))),
                // A permission result can be written during cleanup after a
                // completed turn. Other in-turn records are inconclusive.
                "permission_result" => {
                    if let Some(turn) = event.get("turn").and_then(Value::as_str) {
                        if cleanup_turn
                            .as_deref()
                            .is_some_and(|previous| previous != turn)
                        {
                            return Ok(None);
                        }
                        cleanup_turn = Some(turn.to_owned());
                    }
                    continue;
                }
                _ if in_turn => return Ok(None),
                "account_quota"
                | "cancel_requested"
                | "config_changed"
                | "connection_closed"
                | "diagnostic_requested"
                | "diagnostic_result"
                | "diagnostic_update"
                | "history_snapshot"
                | "initialized"
                | "notification"
                | "permission_denied"
                | "permission_requested"
                | "process_start"
                | "session_deleted"
                | "session_label_changed"
                | "session_opened"
                | "stderr"
                | "turn_workspace"
                | "update"
                | "workspace_added" => continue,
                _ => return Ok(None),
            }
        }
        Ok(None)
    }

    /// Page through one session without losing the ordering of imported and
    /// new events. Invalid legacy lines and oversized entries are explicitly
    /// marked; their original bytes remain available for a future export.
    pub fn history_page(
        &self,
        session: i64,
        before: Option<&HistoryCursor>,
        limit: usize,
    ) -> Result<HistoryPage> {
        self.history_page_through(session, before, None, limit)
    }

    /// Feed the immutable local-history prefix to the limited replay comparison.
    /// Old imported formats and oversized inputs remain explicitly unknown.
    pub(crate) fn feed_replay_text_comparison(
        &self,
        row_id: i64,
        profile: &str,
        session: &str,
        through: &HistoryCursor,
        comparison: &mut crate::replay_text::TextComparator,
    ) -> Result<()> {
        const MAX_EVENTS: usize = 8192;
        const MAX_BYTES: usize = 8 * 1024 * 1024;
        if through.source != HistorySource::Event || through.position <= 0 {
            comparison.unavailable();
            return Ok(());
        }
        let legacy: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM legacy_records WHERE session_id=?1)",
            [row_id],
            |row| row.get(0),
        )?;
        if legacy {
            comparison.unavailable();
            return Ok(());
        }
        let started = std::time::Instant::now();
        let mut statement = self.db.prepare(
            "SELECT cursor,length(CAST(payload AS BLOB)),payload FROM events WHERE session_id=?1 AND cursor<=?2 ORDER BY cursor LIMIT ?3"
        )?;
        let mut rows =
            statement.query(params![row_id, through.position, (MAX_EVENTS + 1) as i64])?;
        let mut count = 0_usize;
        let mut bytes = 0_usize;
        let mut last_cursor = None;
        while let Some(row) = rows.next()? {
            count += 1;
            last_cursor = Some(row.get::<_, i64>(0)?);
            let size: i64 = row.get(1)?;
            let Ok(size) = usize::try_from(size) else {
                comparison.unavailable();
                return Ok(());
            };
            let Some(total) = bytes.checked_add(size) else {
                comparison.unavailable();
                return Ok(());
            };
            if count > MAX_EVENTS
                || total > MAX_BYTES
                || started.elapsed() > std::time::Duration::from_secs(2)
            {
                comparison.unavailable();
                return Ok(());
            }
            bytes = total;
            let raw: String = row.get(2)?;
            let Ok(event) = serde_json::from_str::<Value>(&raw) else {
                comparison.unavailable();
                return Ok(());
            };
            if event.get("rowId").and_then(Value::as_i64) != Some(row_id)
                || event.get("agentProfileId").and_then(Value::as_str) != Some(profile)
                || event.get("sessionId").and_then(Value::as_str) != Some(session)
            {
                comparison.unavailable();
                return Ok(());
            }
            comparison.local_event(&event);
        }
        if last_cursor != Some(through.position) {
            comparison.unavailable();
        }
        Ok(())
    }

    /// `through` is an inclusive high-water mark, allowing an SSE snapshot
    /// and its history to be reconciled without capturing later events twice.
    pub fn history_page_through(
        &self,
        session: i64,
        before: Option<&HistoryCursor>,
        through: Option<&HistoryCursor>,
        limit: usize,
    ) -> Result<HistoryPage> {
        ensure!(
            (1..=MAX_HISTORY_PAGE_RECORDS).contains(&limit),
            "invalid history page size"
        );
        ensure!(
            self.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1)",
                [session],
                |r| r.get::<_, bool>(0)
            )?,
            "unknown session"
        );
        let (source, position) = match before {
            None => (2_i64, 0_i64),
            Some(cursor) => {
                ensure!(cursor.position > 0, "invalid history cursor");
                (
                    match cursor.source {
                        HistorySource::Legacy => 0,
                        HistorySource::Event => 1,
                    },
                    cursor.position,
                )
            }
        };
        let (upper_source, upper_position) = match through {
            None => (2_i64, 0_i64),
            Some(cursor) => {
                ensure!(cursor.position > 0, "invalid history watermark");
                (
                    match cursor.source {
                        HistorySource::Legacy => 0,
                        HistorySource::Event => 1,
                    },
                    cursor.position,
                )
            }
        };
        let mut statement = self.db.prepare(
            "SELECT source, position,
                    CASE WHEN byte_count <= CASE WHEN source=0 THEN ?8 ELSE ?4 END THEN payload ELSE NULL END,
                    byte_count, invalid
             FROM (
               SELECT 1 AS source, cursor AS position, payload,
                      length(CAST(payload AS BLOB)) AS byte_count, 0 AS invalid
                 FROM events WHERE session_id = ?1
               UNION ALL
               SELECT 0 AS source, rowid AS position, parsed_json AS payload,
                      length(CAST(COALESCE(parsed_json, raw) AS BLOB)) AS byte_count,
                      parsed_json IS NULL AS invalid
                 FROM legacy_records WHERE session_id = ?1
             )
             WHERE (source < ?2 OR (source = ?2 AND position < ?3))
             AND (source < ?6 OR (source = ?6 AND position <= ?7))
             ORDER BY source DESC, position DESC LIMIT ?5",
        )?;
        let mut rows = statement.query(params![
            session,
            source,
            position,
            MAX_HISTORY_RECORD_BYTES,
            (limit + 1) as i64,
            upper_source,
            upper_position,
            MAX_LEGACY_INPUT_BYTES
        ])?;
        let mut records = Vec::new();
        let mut bytes = 0_i64;
        let mut legacy_input = 0_i64;
        let mut has_more = false;
        while let Some(row) = rows.next()? {
            if records.len() == limit {
                has_more = true;
                break;
            }
            let row_source: i64 = row.get(0)?;
            let position: i64 = row.get(1)?;
            let payload: Option<String> = row.get(2)?;
            let byte_count: i64 = row.get(3)?;
            let invalid: bool = row.get(4)?;
            if row_source == 0 && payload.is_some() {
                if !records.is_empty() && legacy_input + byte_count > MAX_LEGACY_INPUT_BYTES {
                    has_more = true;
                    break;
                }
                legacy_input += byte_count;
            }
            let mut parsed = payload
                .map(|text| serde_json::from_str::<Value>(&text))
                .transpose()?;
            let mut omitted = byte_count > MAX_HISTORY_RECORD_BYTES;
            let mut included_bytes = if omitted || invalid { 0 } else { byte_count };
            if row_source == 0
                && let Some(value) = &mut parsed
            {
                if crate::media::sanitize_legacy_images(value, position).is_err() {
                    omitted = true;
                } else {
                    let sanitized_bytes = serde_json::to_vec(value)?.len() as i64;
                    omitted = sanitized_bytes > MAX_HISTORY_RECORD_BYTES;
                    included_bytes = if omitted { 0 } else { sanitized_bytes };
                }
            }
            if !records.is_empty() && bytes + included_bytes > MAX_HISTORY_PAGE_BYTES {
                has_more = true;
                break;
            }
            bytes += included_bytes;
            records.push(HistoryRecord {
                cursor: HistoryCursor {
                    source: if row_source == 1 {
                        HistorySource::Event
                    } else {
                        HistorySource::Legacy
                    },
                    position,
                },
                payload: if omitted { None } else { parsed },
                invalid_legacy_line: invalid,
                omitted_bytes: omitted.then_some(byte_count),
            });
        }
        // Query order is newest-first, so the final row is the continuation.
        let next_before = if has_more {
            records.last().map(|row| row.cursor.clone())
        } else {
            None
        };
        records.reverse();
        Ok(HistoryPage {
            records,
            next_before,
        })
    }

    /// Export exactly one stored record without interpreting it. Legacy rows
    /// retain their original bytes (including any final newline); event rows
    /// contain the UTF-8 JSON stored in SQLite. Referenced files are separate.
    pub fn export_raw_history_record(
        &self,
        session: i64,
        cursor: &HistoryCursor,
    ) -> Result<Vec<u8>> {
        const MAX_RAW_RECORD_BYTES: i64 = 64 * 1024 * 1024;
        ensure!(cursor.position > 0, "invalid history cursor");
        let sql = match cursor.source {
            HistorySource::Legacy => {
                "SELECT length(raw), CASE WHEN length(raw)<=?3 THEN raw ELSE NULL END FROM legacy_records WHERE session_id=?1 AND rowid=?2"
            }
            HistorySource::Event => {
                "SELECT length(CAST(payload AS BLOB)), CASE WHEN length(CAST(payload AS BLOB))<=?3 THEN CAST(payload AS BLOB) ELSE NULL END FROM events WHERE session_id=?1 AND cursor=?2"
            }
        };
        let (length, bytes): (i64, Option<Vec<u8>>) = self
            .db
            .query_row(
                sql,
                params![session, cursor.position, MAX_RAW_RECORD_BYTES],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .ok_or(HistoryRecordUnavailable)?;
        if length > MAX_RAW_RECORD_BYTES {
            return Err(ExportLimit.into());
        }
        let bytes = bytes.context("history record is unavailable")?;
        ensure!(
            i64::try_from(bytes.len())? == length,
            "history record changed"
        );
        Ok(bytes)
    }

    /// Export one app-side session and its known, verified image files. The
    /// response is built before sending, so a missing file or a size limit
    /// never produces a silently incomplete successful download.
    pub fn export_history_jsonl(&self, session: i64) -> Result<Vec<u8>> {
        self.export_history_jsonl_small(Some(session))
    }

    pub fn export_all_history_jsonl(&self) -> Result<Vec<u8>> {
        self.export_history_jsonl_small(None)
    }

    #[cfg(not(unix))]
    fn export_history_jsonl_small(&self, _session: Option<i64>) -> Result<Vec<u8>> {
        bail!("image-inclusive export is unavailable on this platform")
    }

    #[cfg(unix)]
    fn export_history_jsonl_small(&self, session: Option<i64>) -> Result<Vec<u8>> {
        let mut output = Vec::new();
        self.export_history_jsonl_scope(session, &mut output, SMALL_HISTORY_EXPORT)?;
        Ok(output)
    }

    /// Stage a complete, checked snapshot before starting the HTTP response.
    /// The file is unlinked before any user data is written and closes when
    /// the response is dropped, including on failed or cancelled downloads.
    #[cfg(unix)]
    pub fn prepare_history_export(&self, session: Option<i64>) -> Result<PreparedHistoryExport> {
        use rustix::fs::{AtFlags, Mode, OFlags, openat, unlinkat};
        use std::os::unix::fs::MetadataExt;

        let root = self.export_directory.metadata()?;
        // SAFETY: geteuid has no preconditions.
        let user = unsafe { libc::geteuid() };
        ensure!(
            root.is_dir() && root.uid() == user && root.mode() & 0o077 == 0,
            "export directory is no longer private"
        );
        #[cfg(target_os = "macos")]
        crate::macos_acl::verify(&self.export_directory, true)?;
        let name = format!(".history-export-{}", Uuid::new_v4());
        let fd = openat(
            &self.export_directory,
            name.as_str(),
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .context("create temporary history export")?;
        let mut file = fs::File::from(fd);
        // Never write sensitive content to a named file, even on failure.
        unlinkat(&self.export_directory, name.as_str(), AtFlags::empty())
            .context("unlink temporary history export")?;
        let meta = file.metadata()?;
        ensure!(
            meta.is_file() && meta.uid() == user && meta.nlink() == 0 && meta.mode() & 0o077 == 0,
            "temporary history export is not private"
        );
        #[cfg(target_os = "macos")]
        crate::macos_acl::verify(&file, true)?;
        {
            let mut buffered = std::io::BufWriter::new(&mut file);
            self.export_history_jsonl_scope(session, &mut buffered, STAGED_HISTORY_EXPORT)?;
            buffered
                .flush()
                .context("finish temporary history export")?;
        }
        let length = file.metadata()?.len();
        ensure!(
            length > 0 && length <= STAGED_HISTORY_EXPORT.output_bytes as u64,
            "invalid history export size"
        );
        file.seek(SeekFrom::Start(0))?;
        Ok(PreparedHistoryExport { file, length })
    }

    #[cfg(not(unix))]
    pub fn prepare_history_export(&self, _session: Option<i64>) -> Result<PreparedHistoryExport> {
        bail!("image-inclusive export is unavailable on this platform")
    }

    #[cfg(unix)]
    fn export_history_jsonl_scope(
        &self,
        session: Option<i64>,
        destination: &mut dyn Write,
        limits: HistoryExportLimits,
    ) -> Result<()> {
        #[cfg(unix)]
        #[derive(Default)]
        struct ExpectedImage {
            mime: Option<String>,
            size: Option<i64>,
        }
        #[cfg(unix)]
        fn include_image(
            images: &mut std::collections::BTreeMap<String, ExpectedImage>,
            id: &str,
            mime: Option<&str>,
            size: Option<i64>,
            max_media_count: usize,
        ) -> Result<()> {
            ensure!(id.len() <= 128, "invalid legacy image ID");
            ensure!(
                mime.is_none_or(|value| value.len() <= 128),
                "invalid legacy image MIME type"
            );
            let expected = images.entry(id.to_owned()).or_default();
            if let Some(mime) = mime {
                ensure!(
                    expected
                        .mime
                        .as_deref()
                        .is_none_or(|previous| previous == mime),
                    "conflicting referenced image MIME types"
                );
                expected.mime = Some(mime.to_owned());
            }
            if let Some(size) = size {
                ensure!(
                    expected.size.is_none_or(|previous| previous == size),
                    "conflicting referenced image sizes"
                );
                expected.size = Some(size);
            }
            if images.len() > max_media_count {
                return Err(ExportLimit.into());
            }
            Ok(())
        }
        #[cfg(unix)]
        let mut media = std::collections::BTreeMap::<String, ExpectedImage>::new();
        let tx = self.db.unchecked_transaction()?;
        let bytes: i64 = tx.query_row("SELECT COALESCE((SELECT sum(length(raw)+length(CAST(file_name AS BLOB))) FROM legacy_records WHERE (?1 IS NULL OR session_id=?1)),0) + COALESCE((SELECT sum(length(CAST(payload AS BLOB))) FROM events WHERE (?1 IS NULL OR session_id=?1)),0) + COALESCE((SELECT sum(length(CAST(s.metadata AS BLOB))+length(CAST(s.agent_session_id AS BLOB))+length(CAST(s.agent_profile_id AS BLOB))+length(CAST(p.kind AS BLOB))+COALESCE(length(CAST(p.executable AS BLOB)),0)+COALESCE(length(CAST(w.canonical_path AS BLOB)),0)) FROM sessions s JOIN agent_profiles p ON p.id=s.agent_profile_id LEFT JOIN workspaces w ON w.id=s.workspace_id WHERE (?1 IS NULL OR s.id=?1)),0)", [session], |row| row.get(0))?;
        let session_count: i64 = tx.query_row(
            "SELECT count(*) FROM sessions WHERE (?1 IS NULL OR id=?1)",
            [session],
            |row| row.get(0),
        )?;
        // A single corrupt row or huge manifest must not allocate the entire
        // aggregate budget in RAM while a staged export is being prepared.
        let largest_record: i64 = tx.query_row(
            "SELECT MAX(COALESCE((SELECT max(length(raw)) FROM legacy_records WHERE (?1 IS NULL OR session_id=?1)),0), COALESCE((SELECT max(length(CAST(file_name AS BLOB))) FROM legacy_records WHERE (?1 IS NULL OR session_id=?1)),0), COALESCE((SELECT max(length(CAST(payload AS BLOB))) FROM events WHERE (?1 IS NULL OR session_id=?1)),0))",
            [session], |row| row.get(0))?;
        let session_bytes: i64 = tx.query_row("SELECT COALESCE(sum(length(CAST(s.metadata AS BLOB))+length(CAST(s.agent_session_id AS BLOB))+length(CAST(s.agent_profile_id AS BLOB))+length(CAST(p.kind AS BLOB))+COALESCE(length(CAST(p.executable AS BLOB)),0)+COALESCE(length(CAST(w.canonical_path AS BLOB)),0)),0) FROM sessions s JOIN agent_profiles p ON p.id=s.agent_profile_id LEFT JOIN workspaces w ON w.id=s.workspace_id WHERE (?1 IS NULL OR s.id=?1)", [session], |row| row.get(0))?;
        let record_count: i64 = tx.query_row("SELECT (SELECT count(*) FROM legacy_records WHERE (?1 IS NULL OR session_id=?1)) + (SELECT count(*) FROM events WHERE (?1 IS NULL OR session_id=?1))", [session], |row| row.get(0))?;
        if bytes > limits.input_bytes
            || session_count > 10_000
            || session_bytes > 16 * 1024 * 1024
            || largest_record > limits.record_bytes
            || record_count > 1_000_000
        {
            return Err(ExportLimit.into());
        }
        let sessions = match session {
            Some(id) => vec![self.session(id)?],
            None => self.list_sessions()?,
        };
        struct LimitedWriter<'a> {
            destination: &'a mut dyn Write,
            written: usize,
            max: usize,
            limit_hit: bool,
        }
        impl Write for LimitedWriter<'_> {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                if data.len() > self.max.saturating_sub(self.written) {
                    self.limit_hit = true;
                    return Err(std::io::Error::other("export size limit"));
                }
                let written = self.destination.write(data)?;
                self.written += written;
                Ok(written)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                self.destination.flush()
            }
        }
        fn write_line(output: &mut LimitedWriter<'_>, value: &Value) -> Result<()> {
            if let Err(error) = serde_json::to_writer(&mut *output, value) {
                return if output.limit_hit {
                    Err(ExportLimit.into())
                } else {
                    Err(error.into())
                };
            }
            if let Err(error) = output.write_all(b"\n") {
                return if output.limit_hit {
                    Err(ExportLimit.into())
                } else {
                    Err(error.into())
                };
            }
            Ok(())
        }
        let mut output = LimitedWriter {
            destination,
            written: 0,
            max: limits.output_bytes,
            limit_hit: false,
        };
        write_line(
            &mut output,
            &serde_json::json!({"source":"manifest","format":"acp-local-ide-rust-history","schemaVersion":2,
            "exportedAt":chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis,true),"sessions":sessions,
            "recordIdentity":"rowId, agentProfileId and sessionId; null indicates an unassociated record",
            "scope":"App-side history records and verified session image references; drafts, goals, notifications, migration index, Copilot CLI data and backups are not included.",
            "legacyImageReferences":"Only submitted-user attachments and indexed session images are included. Other legacy references remain in raw records without image bytes and may be unavailable.","sensitive":true,"liveSnapshot":true}),
        )?;
        {
            let mut statement = tx.prepare("SELECT l.raw,l.file_name,l.line_number,l.session_id,s.agent_profile_id,s.agent_session_id FROM legacy_records l LEFT JOIN sessions s ON s.id=l.session_id WHERE (?1 IS NULL OR l.session_id=?1) ORDER BY l.file_name,l.line_number")?;
            let mut rows = statement.query([session])?;
            while let Some(record) = rows.next()? {
                let raw: Vec<u8> = record.get(0)?;
                let file_name: String = record.get(1)?;
                let line_number: i64 = record.get(2)?;
                let row_id: Option<i64> = record.get(3)?;
                let profile: Option<String> = record.get(4)?;
                let agent_session: Option<String> = record.get(5)?;
                #[cfg(unix)]
                if let Ok(value) = serde_json::from_slice::<Value>(&raw) {
                    let mut add_image = |image: &Value| -> Result<()> {
                        if let Some(id) = image.get("assetId").and_then(Value::as_str) {
                            let mime = image
                                .get("mimeType")
                                .map(|value| {
                                    value.as_str().context("invalid legacy image MIME type")
                                })
                                .transpose()?;
                            include_image(&mut media, id, mime, None, limits.media_count)?;
                        }
                        Ok(())
                    };
                    if value.get("type").and_then(Value::as_str) == Some("user")
                        && let Some(images) =
                            value.pointer("/data/images").and_then(Value::as_array)
                    {
                        for image in images {
                            if matches!(
                                image.get("mimeType").and_then(Value::as_str),
                                Some("image/png" | "image/jpeg" | "image/gif" | "image/webp")
                            ) {
                                add_image(image)?;
                            }
                        }
                    }
                }
                let complete = raw.ends_with(b"\n");
                let content = if complete {
                    &raw[..raw.len() - 1]
                } else {
                    &raw[..]
                };
                let value = match std::str::from_utf8(content) {
                    Ok(text) => {
                        serde_json::json!({"source":"legacy-client","rowId":row_id,"agentProfileId":profile,"sessionId":agent_session,"fileName":file_name,"lineNumber":line_number,"raw":text,"partial":!complete,"lineEnding":if complete {"lf"} else {"none"}})
                    }
                    Err(_) => {
                        serde_json::json!({"source":"legacy-client","rowId":row_id,"agentProfileId":profile,"sessionId":agent_session,"fileName":file_name,"lineNumber":line_number,"rawBase64":BASE64.encode(&raw),"encoding":"base64","partial":!complete})
                    }
                };
                write_line(&mut output, &value)?;
            }
        }
        {
            let mut statement = tx.prepare("SELECT e.payload,e.session_id,s.agent_profile_id,s.agent_session_id,e.cursor FROM events e LEFT JOIN sessions s ON s.id=e.session_id WHERE (?1 IS NULL OR e.session_id=?1) ORDER BY e.cursor")?;
            let mut rows = statement.query([session])?;
            while let Some(record) = rows.next()? {
                let raw: String = record.get(0)?;
                let row_id: Option<i64> = record.get(1)?;
                let profile: Option<String> = record.get(2)?;
                let agent_session: Option<String> = record.get(3)?;
                let cursor: i64 = record.get(4)?;
                write_line(
                    &mut output,
                    &serde_json::json!({"source":"client","rowId":row_id,"agentProfileId":profile,"sessionId":agent_session,"cursor":cursor,"raw":raw}),
                )?;
            }
        }
        #[cfg(unix)]
        {
            let oversized_metadata: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM media_assets a JOIN media_event_refs r ON r.asset_id=a.id JOIN events e ON e.cursor=r.event_cursor WHERE (?1 IS NULL OR e.session_id=?1) AND (length(CAST(a.id AS BLOB)) > 128 OR length(CAST(a.mime_type AS BLOB)) > 128))",
                [session], |row| row.get(0))?;
            if oversized_metadata {
                return Err(ExportLimit.into());
            }
            let mut statement = tx.prepare(
                "SELECT DISTINCT a.id,a.mime_type,a.size FROM media_assets a
                JOIN media_event_refs r ON r.asset_id=a.id JOIN events e ON e.cursor=r.event_cursor
                WHERE (?1 IS NULL OR e.session_id=?1) ORDER BY a.id LIMIT ?2",
            )?;
            let mut rows = statement.query(params![session, (limits.media_count + 1) as i64])?;
            while let Some(record) = rows.next()? {
                let id: String = record.get(0)?;
                let mime: String = record.get(1)?;
                let size: i64 = record.get(2)?;
                include_image(&mut media, &id, Some(&mime), Some(size), limits.media_count)?;
            }
            drop(rows);
            drop(statement);
            for (id, expected) in media {
                let (mime, bytes) = self
                    .media
                    .read(&id)
                    .context("referenced image is unavailable or invalid; export stopped")?;
                ensure!(
                    expected
                        .mime
                        .as_deref()
                        .is_none_or(|expected| mime == expected)
                        && expected.size.is_none_or(
                            |expected| i64::try_from(bytes.len()).ok() == Some(expected)
                        ),
                    "referenced image metadata changed; export stopped"
                );
                if bytes.len().div_ceil(3).saturating_mul(4)
                    > limits.output_bytes.saturating_sub(output.written)
                {
                    return Err(ExportLimit.into());
                }
                write_line(
                    &mut output,
                    &serde_json::json!({"source":"media", "assetId":id,
                    "mimeType":mime, "encoding":"base64", "data":BASE64.encode(bytes)}),
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn list_sessions(&self) -> Result<Vec<SessionRecord>> {
        let mut stmt = self.db.prepare(
            "SELECT s.id, s.agent_profile_id, p.kind, p.executable, s.agent_session_id, w.canonical_path, s.metadata
             FROM sessions s JOIN agent_profiles p ON p.id = s.agent_profile_id
             LEFT JOIN workspaces w ON w.id = s.workspace_id ORDER BY s.id DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            let metadata: String = row.get(6)?;
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                metadata,
            ))
        })?;
        rows.map(|row| {
            let (id, agent, kind, executable, session, workspace, metadata) = row?;
            Ok(SessionRecord {
                id,
                agent_profile_id: agent,
                agent_kind: kind,
                agent_executable: executable,
                agent_session_id: session,
                workspace,
                metadata: serde_json::from_str(&metadata)?,
            })
        })
        .collect()
    }

    pub fn session(&self, row_id: i64) -> Result<SessionRecord> {
        let (agent_profile_id, agent_kind, agent_executable, agent_session_id, workspace, metadata): (String, String, Option<String>, String, Option<String>, String) = self.db.query_row(
            "SELECT s.agent_profile_id, p.kind, p.executable, s.agent_session_id, w.canonical_path, s.metadata
             FROM sessions s JOIN agent_profiles p ON p.id = s.agent_profile_id
             LEFT JOIN workspaces w ON w.id = s.workspace_id WHERE s.id = ?1",
            [row_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)),
        ).context("unknown session")?;
        Ok(SessionRecord {
            id: row_id,
            agent_profile_id,
            agent_kind,
            agent_executable,
            agent_session_id,
            workspace,
            metadata: serde_json::from_str(&metadata)?,
        })
    }
}

fn has_legacy_data(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM legacy_index UNION ALL
        SELECT 1 FROM legacy_entries UNION ALL SELECT 1 FROM legacy_records UNION ALL
        SELECT 1 FROM notifications WHERE legacy_payload IS NOT NULL LIMIT 1)",
        [],
        |row| row.get(0),
    )?)
}

struct LegacyDeletionSnapshot {
    present: bool,
    index_to_edit: Option<Value>,
    record_count: i64,
}

/// The old index is duplicated as raw JSON and as normalized entries. Only
/// delete when these copies, the linked notifications and the session identity
/// agree; unknown formats remain available for a future migration tool.
fn legacy_deletion_snapshot(
    db: &Connection,
    row_id: i64,
    agent: &str,
    session: &str,
    hash: &mut Sha256,
) -> Result<LegacyDeletionSnapshot> {
    fn inspect(
        db: &Connection,
        row_id: i64,
        agent: &str,
        session: &str,
        hash: &mut Sha256,
    ) -> Result<LegacyDeletionSnapshot> {
        const MAX_INDEX_BYTES: i64 = 8 * 1024 * 1024;
        const MAX_RECORD_BYTES: i64 = 128 * 1024 * 1024;
        const MAX_RECORDS: i64 = 100_000;
        const MAX_RECORD_NAME_BYTES: i64 = 1024;
        let present = has_legacy_data(db)?;
        update_hash(hash, &[u8::from(present)]);
        if !present {
            return Ok(LegacyDeletionSnapshot {
                present,
                index_to_edit: None,
                record_count: 0,
            });
        }
        let index_length: Option<i64> = db
            .query_row(
                "SELECT length(raw) FROM legacy_index WHERE id=1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        ensure!(
            index_length.is_some_and(|length| (1..=MAX_INDEX_BYTES).contains(&length)),
            "legacy index unavailable or too large"
        );
        let raw: Vec<u8> = db.query_row("SELECT raw FROM legacy_index WHERE id=1", [], |row| {
            row.get(0)
        })?;
        update_hash(hash, &raw);
        let index: Value = serde_json::from_slice(&raw)?;
        let object = index.as_object().context("legacy index is not an object")?;
        ensure!(
            object.keys().all(|key| matches!(
                key.as_str(),
                "version" | "workspaces" | "sessions" | "notifications" | "goals"
            )),
            "unknown legacy index section"
        );
        ensure!(
            object.get("version").and_then(Value::as_i64) == Some(1),
            "unsupported legacy index version"
        );
        let workspaces = object
            .get("workspaces")
            .and_then(Value::as_array)
            .context("invalid legacy workspaces")?;
        ensure!(
            workspaces.iter().all(Value::is_string),
            "invalid legacy workspace"
        );
        let sessions = object
            .get("sessions")
            .and_then(Value::as_array)
            .context("invalid legacy sessions")?;
        for section in ["notifications", "goals"] {
            ensure!(
                object.get(section).is_none_or(Value::is_array),
                "invalid legacy section"
            );
        }
        let (entry_count, entry_bytes): (i64, i64) = db.query_row(
            "SELECT count(*),COALESCE(sum(length(CAST(payload AS BLOB))),0) FROM legacy_entries",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        ensure!(
            entry_count <= 100_000 && entry_bytes <= 32 * 1024 * 1024,
            "legacy entries exceed deletion preview limit"
        );
        let mut entries = std::collections::BTreeMap::<String, Vec<Value>>::new();
        let mut statement =
            db.prepare("SELECT section,payload FROM legacy_entries ORDER BY section,position")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let section: String = row.get(0)?;
            let payload: String = row.get(1)?;
            entries
                .entry(section)
                .or_default()
                .push(serde_json::from_str(&payload)?);
        }
        for (section, value) in object {
            if let Some(expected) = value.as_array() {
                ensure!(
                    entries.remove(section).unwrap_or_default() == *expected,
                    "legacy index copies differ"
                );
            }
        }
        ensure!(entries.is_empty(), "unknown legacy entries");
        let matches = sessions
            .iter()
            .filter(|item| item.get("sessionId").and_then(Value::as_str) == Some(session))
            .count();
        ensure!(
            matches <= 1 && (matches == 0 || agent == "legacy-copilot"),
            "legacy session identity is ambiguous"
        );
        let migrated = matches == 1;
        let mut matched_notices = 0_i64;
        if let Some(notices) = object.get("notifications").and_then(Value::as_array) {
            for notice in notices
                .iter()
                .filter(|item| item.get("sessionId").and_then(Value::as_str) == Some(session))
            {
                matched_notices += 1;
                ensure!(migrated, "legacy notification identity is ambiguous");
                let id = notice
                    .get("id")
                    .and_then(Value::as_str)
                    .context("legacy notification ID missing")?;
                let saved: Option<(Option<i64>, Option<String>)> = db
                    .query_row(
                        "SELECT session_id,legacy_payload FROM notifications WHERE id=?1",
                        [id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                let (linked, payload) = saved.context("legacy notification missing")?;
                ensure!(
                    linked == Some(row_id)
                        && payload
                            .as_deref()
                            .map(serde_json::from_str::<Value>)
                            .transpose()?
                            .as_ref()
                            == Some(notice),
                    "legacy notification copies differ"
                );
            }
        }
        let linked_notices: i64 = db.query_row(
            "SELECT count(*) FROM notifications WHERE session_id=?1 AND legacy_payload IS NOT NULL",
            [row_id],
            |row| row.get(0),
        )?;
        ensure!(
            matched_notices == linked_notices,
            "legacy notification list differs"
        );
        let (record_count, bytes, max_name_bytes): (i64, i64, i64) = db.query_row(
            "SELECT count(*),
                    COALESCE(sum(length(CAST(file_name AS BLOB))+length(raw)+COALESCE(length(CAST(parsed_json AS BLOB)),0)),0),
                    COALESCE(max(length(CAST(file_name AS BLOB))),0)
             FROM legacy_records WHERE session_id=?1",
            [row_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        ensure!(
            record_count <= MAX_RECORDS
                && bytes <= MAX_RECORD_BYTES
                && max_name_bytes <= MAX_RECORD_NAME_BYTES,
            "legacy records exceed deletion preview limit"
        );
        let mut statement = db.prepare("SELECT file_name,line_number,raw,parsed_json FROM legacy_records WHERE session_id=?1 ORDER BY file_name,line_number")?;
        let mut rows = statement.query([row_id])?;
        let mut count = 0;
        while let Some(row) = rows.next()? {
            ensure!(migrated, "legacy records have no matching session");
            let name: String = row.get(0)?;
            let line: i64 = row.get(1)?;
            let raw: Vec<u8> = row.get(2)?;
            let parsed: Option<String> = row.get(3)?;
            update_hash(hash, &serde_json::to_vec(&(name, line, parsed))?);
            update_hash(hash, &raw);
            count += 1;
        }
        Ok(LegacyDeletionSnapshot {
            present,
            index_to_edit: migrated.then_some(index),
            record_count: count,
        })
    }
    inspect(db, row_id, agent, session, hash)
        .map_err(|_| SessionDeletionError::LegacyUnsupported.into())
}

fn verify_replay_session(db: &Connection, row: i64, profile: &str, session: &str) -> Result<()> {
    ensure!(
        row > 0
            && !profile.trim().is_empty()
            && profile.len() <= 512
            && !session.trim().is_empty()
            && session.len() <= 512,
        "invalid replay session identity"
    );
    let exists: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1 AND agent_profile_id=?2 AND agent_session_id=?3)",
        params![row,profile,session], |row| row.get(0))?;
    ensure!(exists, "replay session changed");
    Ok(())
}

fn replay_snapshot_info(
    db: &Connection,
    row: i64,
    profile: &str,
    session: &str,
    id: &str,
) -> Result<(ReplaySnapshotInfo, ReplayCaptureStats)> {
    verify_replay_session(db, row, profile, session)?;
    ensure!(
        Uuid::parse_str(id).is_ok_and(|value| value.to_string() == id),
        "invalid replay snapshot identity"
    );
    let (captured_at, count, bytes, digest): (String, i64, i64, String) = db.query_row(
        "SELECT captured_at,entry_count,byte_count,content_hash FROM replay_snapshots WHERE id=?1 AND session_id=?2",
        params![id,row], |item| Ok((item.get(0)?,item.get(1)?,item.get(2)?,item.get(3)?)),
    ).context("saved replay snapshot unavailable")?;
    ensure!(
        chrono::DateTime::parse_from_rfc3339(&captured_at).is_ok()
            && (1..=8192).contains(&count)
            && (1..=65 * 1024 * 1024).contains(&bytes)
            && digest.len() == 64
            && digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
        "invalid saved replay metadata"
    );
    let stats = ReplayCaptureStats {
        count: usize::try_from(count)?,
        bytes: usize::try_from(bytes)?,
        digest,
    };
    Ok((
        ReplaySnapshotInfo {
            id: id.to_owned(),
            captured_at,
            entry_count: stats.count,
            byte_count: stats.bytes,
        },
        stats,
    ))
}

fn verify_saved_replay(
    db: &Connection,
    id: &str,
    session: &str,
    expected: &ReplayCaptureStats,
) -> Result<()> {
    let mut statement = db.prepare(
        "SELECT position,length(CAST(params AS BLOB)),
        CASE WHEN length(CAST(params AS BLOB))<=?2 THEN params ELSE NULL END,params_hash
        FROM replay_snapshot_entries WHERE snapshot_id=?1 ORDER BY position",
    )?;
    let mut rows = statement.query(params![id, i64::try_from(expected.bytes)?])?;
    let mut digest = Sha256::new();
    digest.update(b"acp-local-ide-replay-snapshot-v1\0");
    let mut count = 0_usize;
    let mut bytes = 0_usize;
    while let Some(row) = rows.next()? {
        ensure!(
            usize::try_from(row.get::<_, i64>(0)?)? == count && count < expected.count,
            "saved replay order changed"
        );
        let size = usize::try_from(row.get::<_, i64>(1)?)?;
        bytes = bytes
            .checked_add(size)
            .context("saved replay size overflow")?;
        ensure!(bytes <= expected.bytes, "saved replay size changed");
        let raw: String = row.get(2)?;
        let record_hash: String = row.get(3)?;
        ensure!(raw.len() == size, "saved replay size changed");
        ensure!(
            format!("{:x}", Sha256::digest(raw.as_bytes())) == record_hash,
            "saved replay record changed"
        );
        let params: Value = serde_json::from_str(&raw)?;
        ensure!(
            params.get("sessionId").and_then(Value::as_str) == Some(session)
                && params.get("update").is_some_and(Value::is_object),
            "saved replay target changed"
        );
        digest.update((raw.len() as u64).to_be_bytes());
        digest.update(raw.as_bytes());
        count += 1;
    }
    ensure!(
        count == expected.count
            && bytes == expected.bytes
            && format!("{:x}", digest.finalize()) == expected.digest,
        "saved replay content changed"
    );
    Ok(())
}

/// Validate complete snapshot contents before marking a backup or restore
/// usable. This does not attempt to establish the agent's truthfulness.
pub(crate) fn verify_all_replay_snapshots(db: &Connection) -> Result<()> {
    let mut statement = db.prepare("SELECT r.id,r.session_id,s.agent_profile_id,s.agent_session_id
        FROM replay_snapshots r JOIN sessions s ON s.id=r.session_id ORDER BY r.session_id,r.id LIMIT ?1")?;
    let rows = statement
        .query_map([MAX_REPLAY_SNAPSHOTS_TOTAL + 1], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ensure!(
        rows.len() <= MAX_REPLAY_SNAPSHOTS_TOTAL as usize,
        "too many saved replay snapshots"
    );
    let mut total = 0_usize;
    let mut per_session = std::collections::BTreeMap::<i64, usize>::new();
    for (id, row, profile, session) in rows {
        let (_, stats) = replay_snapshot_info(db, row, &profile, &session, &id)?;
        total = total
            .checked_add(stats.bytes)
            .context("saved replay size overflow")?;
        let count = per_session.entry(row).or_default();
        *count += 1;
        ensure!(
            total <= MAX_REPLAY_SNAPSHOT_BYTES_TOTAL as usize
                && *count <= MAX_REPLAY_SNAPSHOTS_PER_SESSION as usize,
            "saved replay limits exceeded"
        );
        verify_saved_replay(db, &id, &session, &stats)?;
    }
    Ok(())
}

fn deletion_preview(
    db: &Connection,
    row_id: i64,
    agent: &str,
    session: &str,
) -> Result<SessionDeletionPreview> {
    Ok(deletion_preview_and_legacy(db, row_id, agent, session)?.0)
}

fn deletion_preview_and_legacy(
    db: &Connection,
    row_id: i64,
    agent: &str,
    session: &str,
) -> Result<(SessionDeletionPreview, LegacyDeletionSnapshot)> {
    ensure!(
        row_id > 0
            && !agent.is_empty()
            && !session.is_empty()
            && agent.len() <= 512
            && session.len() <= 512,
        "invalid session deletion target"
    );
    let saved: Option<(String, Option<String>)> = db.query_row(
        "SELECT s.metadata,w.canonical_path FROM sessions s LEFT JOIN workspaces w ON w.id=s.workspace_id
         WHERE s.id=?1 AND s.agent_profile_id=?2 AND s.agent_session_id=?3",
        params![row_id, agent, session], |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?;
    let (metadata, workspace) = saved.ok_or(SessionDeletionError::Changed)?;
    let (event_count, last_cursor): (i64, i64) = db.query_row(
        "SELECT COUNT(*),COALESCE(MAX(cursor),0) FROM events WHERE session_id=?1",
        [row_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let mut hash = Sha256::new();
    update_hash(
        &mut hash,
        &serde_json::to_vec(&(
            row_id,
            agent,
            session,
            metadata,
            workspace,
            event_count,
            last_cursor,
        ))?,
    );
    let legacy = legacy_deletion_snapshot(db, row_id, agent, session, &mut hash)?;
    let mut replay_snapshot_count = 0_i64;
    let mut replay_snapshot_bytes = 0_i64;
    {
        let mut statement = db.prepare(
            "SELECT id,captured_at,capture_epoch,basis_source,basis_position,content_hash,entry_count,byte_count
             FROM replay_snapshots WHERE session_id=?1 ORDER BY id",
        )?;
        let mut rows = statement.query([row_id])?;
        while let Some(row) = rows.next()? {
            let item = (
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, i64>(7)?,
            );
            replay_snapshot_count += 1;
            replay_snapshot_bytes = replay_snapshot_bytes
                .checked_add(item.7)
                .context("snapshot size overflow")?;
            ensure!(
                replay_snapshot_count <= MAX_REPLAY_SNAPSHOTS_PER_SESSION
                    && replay_snapshot_bytes <= MAX_REPLAY_SNAPSHOT_BYTES_TOTAL,
                "saved replay snapshots exceed deletion preview limits"
            );
            update_hash(&mut hash, &serde_json::to_vec(&item)?);
        }
    }
    let mut draft_count = 0;
    {
        let mut statement = db.prepare(
            "SELECT workspace_id,relative_path,revision,text,base_version,updated_at
            FROM file_drafts WHERE session_id=?1 ORDER BY workspace_id,relative_path",
        )?;
        let mut rows = statement.query([row_id])?;
        while let Some(row) = rows.next()? {
            let item: (i64, String, i64, String, Option<String>, String) = (
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            );
            update_hash(&mut hash, &serde_json::to_vec(&item)?);
            draft_count += 1;
        }
    }
    let mut notification_count = 0;
    {
        let mut statement = db.prepare("SELECT id,agent_session_id,kind,at,read,resolved,resolution,permission_id,boot_id,turn_id
            FROM notifications WHERE session_id=?1 ORDER BY id")?;
        let mut rows = statement.query([row_id])?;
        while let Some(row) = rows.next()? {
            let item = serde_json::json!([
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, Option<String>>(9)?
            ]);
            update_hash(&mut hash, &serde_json::to_vec(&item)?);
            notification_count += 1;
        }
    }
    let mut media_count = 0;
    let mut unshared_media_count = 0;
    {
        let mut statement = db.prepare("SELECT DISTINCT a.id,a.mime_type,a.size,
            EXISTS(SELECT 1 FROM media_event_refs other JOIN events other_event ON other_event.cursor=other.event_cursor
                WHERE other.asset_id=a.id AND other_event.session_id IS NOT ?1) AS shared
            FROM media_assets a JOIN media_event_refs refs ON refs.asset_id=a.id
            JOIN events e ON e.cursor=refs.event_cursor WHERE e.session_id=?1 ORDER BY a.id")?;
        let mut rows = statement.query([row_id])?;
        while let Some(row) = rows.next()? {
            let item = (
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, bool>(3)?,
            );
            update_hash(&mut hash, &serde_json::to_vec(&item)?);
            media_count += 1;
            if !item.3 && !legacy.present {
                unshared_media_count += 1;
            }
        }
    }
    Ok((
        SessionDeletionPreview {
            row_id,
            agent_profile_id: agent.into(),
            agent_session_id: session.into(),
            event_count,
            legacy_record_count: legacy.record_count,
            draft_count,
            notification_count,
            replay_snapshot_count,
            replay_snapshot_bytes,
            media_count,
            unshared_media_count,
            legacy_media_retained: legacy.present,
            fingerprint: format!("{:x}", hash.finalize()),
        },
        legacy,
    ))
}

/// Keep the agent-reported title separate from the user's local alias. Invalid
/// or unusually large fields remain in the event log but do not become labels.
fn apply_session_info(db: &Connection, session: i64, update: Option<&Value>) -> Result<()> {
    let Some(update) = update.filter(|value| {
        value.get("sessionUpdate").and_then(Value::as_str) == Some("session_info_update")
    }) else {
        return Ok(());
    };
    let title = update
        .get("title")
        .and_then(Value::as_str)
        .filter(|value| value.encode_utf16().count() <= 1024 && !value.contains('\0'));
    let updated = update
        .get("updatedAt")
        .and_then(Value::as_str)
        .filter(|value| value.len() <= 128 && !value.contains('\0'));
    if title.is_none() && updated.is_none() {
        return Ok(());
    }
    let raw: String = db.query_row(
        "SELECT metadata FROM sessions WHERE id=?1",
        [session],
        |row| row.get(0),
    )?;
    let mut metadata: Value = serde_json::from_str(&raw)?;
    let object = metadata
        .as_object_mut()
        .context("session metadata is not an object")?;
    if let Some(title) = title {
        object.insert("title".into(), Value::String(title.into()));
    }
    if let Some(updated) = updated {
        object.insert("updatedAt".into(), Value::String(updated.into()));
    }
    db.execute(
        "UPDATE sessions SET metadata=?1 WHERE id=?2",
        params![serde_json::to_string(&metadata)?, session],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    #[cfg(unix)]
    #[test]
    fn instance_lock_cleanup_retains_replacements_before_and_after_read() -> Result<()> {
        use std::os::unix::fs::symlink;
        for (kind, late) in [("file", false), ("symlink", false), ("file", true)] {
            let temp = tempdir()?;
            let directory = temp.path();
            let mut lock = InstanceLock::acquire(directory)?;
            let path = directory.join("instance.lock");
            let original = directory.join("original-lock");
            let outside = directory.join("replacement-content");
            let contents = fs::read(&path)?;
            fs::write(&outside, &contents)?;
            let replace = || {
                fs::rename(&path, &original).unwrap();
                if kind == "symlink" {
                    symlink(&outside, &path).unwrap();
                } else {
                    fs::write(&path, &contents).unwrap();
                }
            };
            if late {
                lock.cleanup_with_hooks(|| {}, replace, |path| fs::remove_file(path));
            } else {
                lock.cleanup_with_hooks(replace, || {}, |path| fs::remove_file(path));
            }
            let replacement = fs::symlink_metadata(&path)?;
            assert_eq!(replacement.file_type().is_symlink(), kind == "symlink");
            assert_eq!(fs::read(&outside)?, contents);
            assert_eq!(fs::read(&original)?, contents);
            drop(lock);
            assert!(fs::symlink_metadata(&path).is_ok());
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn instance_lock_cleanup_fifo_replacement_does_not_block() -> Result<()> {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::{FileTypeExt, symlink};
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};
        const CASE: &str = "ACP_TEST_LOCK_DROP_FIFO_CASE";
        const ROOT: &str = "ACP_TEST_LOCK_DROP_FIFO_ROOT";
        if let Some(kind) = std::env::var_os(CASE) {
            let kind = kind.to_string_lossy();
            let root =
                PathBuf::from(std::env::var_os(ROOT).context("missing synthetic test directory")?);
            let mut lock = InstanceLock::acquire(&root)?;
            let path = root.join("instance.lock");
            let moved = root.join("original-lock");
            let fifo = root.join("replacement-fifo");
            lock.cleanup_with_hooks(
                || {
                    fs::rename(&path, &moved).unwrap();
                    let target = if kind == "symlink" { &fifo } else { &path };
                    let target = CString::new(target.as_os_str().as_bytes()).unwrap();
                    // SAFETY: the C string is NUL-terminated and valid for this call.
                    assert_eq!(unsafe { libc::mkfifo(target.as_ptr(), 0o600) }, 0);
                    if kind == "symlink" {
                        symlink(&fifo, &path).unwrap();
                    }
                },
                || {},
                |path| fs::remove_file(path),
            );
            let meta = fs::symlink_metadata(&path)?;
            assert!(if kind == "symlink" {
                meta.file_type().is_symlink()
            } else {
                meta.file_type().is_fifo()
            });
            assert!(moved.is_file());
            return Ok(());
        }
        for kind in ["fifo", "symlink"] {
            let temp = tempdir()?;
            let mut child = Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "store::tests::instance_lock_cleanup_fifo_replacement_does_not_block",
                    "--nocapture",
                ])
                .env(CASE, kind)
                .env(ROOT, temp.path())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?;
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                if let Some(status) = child.try_wait()? {
                    ensure!(status.success(), "synthetic {kind} cleanup child failed");
                    break;
                }
                if Instant::now() >= deadline {
                    child.kill()?;
                    child.wait()?;
                    bail!("synthetic {kind} cleanup blocked");
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn instance_lock_cleanup_preserves_lifecycle_and_changed_records() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        for mode in [
            "plain",
            "direct",
            "supervised",
            "incomplete",
            "agent",
            "probe",
            "supervised_agent",
            "supervised_probe",
            "pending",
            "supervised_hardlink",
            "supervised_writable",
            "supervised_changed",
            "supervised_oversized",
            "changed",
            "oversized",
        ] {
            let temp = tempdir()?;
            fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700))?;
            let mut lock = InstanceLock::acquire(temp.path())?;
            let path = temp.path().join("instance.lock");
            match mode {
                "direct" => lock.mark_agent_processes_possible(false)?,
                "supervised" => lock.mark_agent_processes_possible(true)?,
                "incomplete" => {
                    lock.initialized = false;
                    fs::write(&path, b"incomplete")?;
                }
                "agent" => lock
                    .agent_cleanup_unconfirmed
                    .store(true, Ordering::Release),
                "probe" => lock
                    .probe_cleanup_unconfirmed
                    .store(true, Ordering::Release),
                "supervised_agent" => {
                    lock.mark_agent_processes_possible(true)?;
                    lock.agent_cleanup_unconfirmed
                        .store(true, Ordering::Release);
                }
                "supervised_probe" => {
                    lock.mark_agent_processes_possible(true)?;
                    lock.probe_cleanup_unconfirmed
                        .store(true, Ordering::Release);
                }
                "pending" => {
                    lock.mark_agent_processes_possible(true)?;
                    let mut receipt = lock
                        .journal
                        .as_mut()
                        .context("missing journal")?
                        .reserve()?;
                    receipt.arm();
                }
                "supervised_hardlink" => {
                    lock.mark_agent_processes_possible(true)?;
                    fs::hard_link(&path, temp.path().join("linked-lock"))?;
                }
                "supervised_writable" => {
                    lock.mark_agent_processes_possible(true)?;
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o666))?;
                }
                "supervised_changed" => {
                    lock.mark_agent_processes_possible(true)?;
                    fs::write(&path, b"changed")?;
                }
                "supervised_oversized" => {
                    lock.mark_agent_processes_possible(true)?;
                    fs::write(&path, vec![b'x'; 4096])?;
                }
                "changed" => fs::write(&path, b"changed")?,
                "oversized" => fs::write(&path, vec![b'x'; 4096])?,
                _ => {}
            }
            let journal = temp
                .path()
                .join(format!(".acp-process-receipts-{}", lock.owner));
            drop(lock);
            let retained = matches!(
                mode,
                "agent"
                    | "probe"
                    | "supervised_agent"
                    | "supervised_probe"
                    | "pending"
                    | "supervised_hardlink"
                    | "supervised_writable"
                    | "supervised_changed"
                    | "supervised_oversized"
                    | "changed"
                    | "oversized"
            );
            assert_eq!(path.exists(), retained, "{mode}");
            if mode.starts_with("supervised_") || mode == "pending" {
                assert!(journal.is_dir(), "{mode} journal was removed");
            }
            if !retained {
                drop(InstanceLock::acquire(temp.path())?);
                assert!(!path.exists());
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn instance_lock_cleanup_preserves_supervised_journal_if_unlink_fails() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempdir()?;
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700))?;
        let mut lock = InstanceLock::acquire(temp.path())?;
        lock.mark_agent_processes_possible(true)?;
        let path = temp.path().join("instance.lock");
        let journal = temp
            .path()
            .join(format!(".acp-process-receipts-{}", lock.owner));
        lock.cleanup_with_hooks(
            || {},
            || {},
            |_| Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
        );
        assert!(path.is_file());
        assert!(journal.join("owner").is_file());
        drop(lock);
        assert!(!path.exists());
        assert!(!journal.exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn instance_lock_cleanup_keeps_in_place_changes_after_read() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempdir()?;
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700))?;
        let mut lock = InstanceLock::acquire(temp.path())?;
        lock.mark_agent_processes_possible(true)?;
        let path = temp.path().join("instance.lock");
        let journal = temp
            .path()
            .join(format!(".acp-process-receipts-{}", lock.owner));
        lock.cleanup_with_hooks(
            || {},
            || fs::write(&path, b"changed after read").unwrap(),
            |path| fs::remove_file(path),
        );
        assert_eq!(fs::read(&path)?, b"changed after read");
        assert!(journal.join("owner").is_file());
        drop(lock);
        assert_eq!(fs::read(&path)?, b"changed after read");
        assert!(journal.join("owner").is_file());
        Ok(())
    }

    #[cfg(not(unix))]
    #[test]
    fn instance_lock_cleanup_preserves_a_different_non_unix_replacement() -> Result<()> {
        let temp = tempdir()?;
        let lock = InstanceLock::acquire(temp.path())?;
        let path = temp.path().join("instance.lock");
        fs::rename(&path, temp.path().join("original-lock"))?;
        fs::write(&path, b"different replacement")?;
        drop(lock);
        assert_eq!(fs::read(&path)?, b"different replacement");
        Ok(())
    }

    #[test]
    fn windows_workspace_identity_rejects_other_or_invalid_filesystem_names() {
        let encoded = |value: &str| value.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
        assert!(windows_identity_filesystem_supported(&encoded("NTFS")));
        assert!(windows_identity_filesystem_supported(&encoded("ntfs")));
        for other in ["ReFS", "FAT32", "exFAT", "", "NTFS-extra"] {
            assert!(!windows_identity_filesystem_supported(&encoded(other)));
        }
        assert!(!windows_identity_filesystem_supported(&[
            b'N' as u16,
            b'T' as u16,
            b'F' as u16,
            b'S' as u16
        ]));
        assert!(!windows_identity_filesystem_supported(&[0xd800, 0]));
    }

    #[cfg(windows)]
    #[test]
    fn windows_workspace_directory_identity_distinguishes_replacement() -> Result<()> {
        let temp = tempdir()?;
        let original = temp.path().join("workspace");
        let moved = temp.path().join("old-workspace");
        fs::create_dir(&original)?;
        let canonical = fs::canonicalize(&original)?;
        let first = directory_identity(&canonical)?;
        assert_eq!(directory_identity(&canonical)?, first);
        fs::rename(&original, &moved)?;
        fs::create_dir(&original)?;
        let replacement = directory_identity(&fs::canonicalize(&original)?)?;
        assert_ne!(first, replacement);
        assert!(directory_identity(&temp.path().join("missing")).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn store_rejects_a_writable_parent_without_sticky_protection() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempdir()?;
        let parent = temp.path().join("shared");
        fs::create_dir(&parent)?;
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o777))?;
        let data = parent.join("data");
        let error = Store::open(&data)
            .err()
            .context("unsafe parent was accepted")?;
        assert!(error.to_string().contains("writable ancestor"));
        assert!(!data.exists());
        assert!(!data.join(DB_NAME).exists());
        assert!(!data.join("instance.lock").exists());

        // A sticky parent owned by the current user protects its child names
        // under ordinary mode-bit rules; this does not test ACL access.
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o1777))?;
        drop(Store::open(&data)?);
        assert!(data.join(DB_NAME).is_file());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn store_does_not_change_existing_directory_under_unsafe_parent() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempdir()?;
        let parent = temp.path().join("shared");
        fs::create_dir(&parent)?;
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o777))?;
        let data = parent.join("existing");
        fs::create_dir(&data)?;
        fs::set_permissions(&data, fs::Permissions::from_mode(0o755))?;
        fs::write(data.join("keep"), b"untouched")?;
        assert!(Store::open(&data).is_err());
        assert_eq!(fs::metadata(&data)?.permissions().mode() & 0o777, 0o755);
        assert_eq!(fs::read(data.join("keep"))?, b"untouched");
        assert!(!data.join(DB_NAME).exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn store_creates_missing_private_ancestors_and_keeps_existing_data() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempdir()?;
        let data = temp.path().join("new").join("nested").join("data");
        drop(Store::open(&data)?);
        for directory in [
            data.clone(),
            data.parent().unwrap().to_path_buf(),
            temp.path().join("new"),
        ] {
            assert_eq!(fs::metadata(directory)?.permissions().mode() & 0o077, 0);
        }
        fs::write(data.join("keep"), b"untouched")?;
        drop(Store::open(&data)?);
        assert_eq!(fs::read(data.join("keep"))?, b"untouched");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn store_refuses_replaced_parent_before_creating_data() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempdir()?;
        let parent = temp.path().join("parent");
        let moved = temp.path().join("original-parent");
        fs::create_dir(&parent)?;
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o700))?;
        let data = parent.join("data");
        let result = open_private_directory_inner(
            &data,
            || {
                fs::rename(&parent, &moved)?;
                fs::create_dir(&parent)?;
                fs::write(parent.join("keep"), b"replacement")?;
                Ok(())
            },
            || Ok(()),
        );
        assert!(result.is_err());
        assert!(!data.exists());
        assert!(!moved.join("data").exists());
        assert_eq!(fs::read(parent.join("keep"))?, b"replacement");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn store_refuses_replaced_data_before_changing_permissions() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempdir()?;
        let data = temp.path().join("data");
        let moved = temp.path().join("original-data");
        fs::create_dir(&data)?;
        fs::set_permissions(&data, fs::Permissions::from_mode(0o755))?;
        let result = open_private_directory_inner(
            &data,
            || Ok(()),
            || {
                fs::rename(&data, &moved)?;
                fs::create_dir(&data)?;
                fs::set_permissions(&data, fs::Permissions::from_mode(0o755))?;
                fs::write(data.join("keep"), b"replacement")?;
                Ok(())
            },
        );
        assert!(result.is_err());
        assert_eq!(fs::metadata(&moved)?.permissions().mode() & 0o777, 0o755);
        assert_eq!(fs::metadata(&data)?.permissions().mode() & 0o777, 0o755);
        assert_eq!(fs::read(data.join("keep"))?, b"replacement");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn store_refuses_writable_data_without_changing_it() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempdir()?;
        let data = temp.path().join("data");
        fs::create_dir(&data)?;
        fs::set_permissions(&data, fs::Permissions::from_mode(0o777))?;
        assert!(Store::open(&data).is_err());
        assert_eq!(fs::metadata(&data)?.permissions().mode() & 0o777, 0o777);
        assert!(!data.join(DB_NAME).exists());
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn store_refuses_data_acl_before_changing_permissions() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempdir()?;
        let data = temp.path().join("data");
        fs::create_dir(&data)?;
        fs::set_permissions(&data, fs::Permissions::from_mode(0o755))?;
        ensure!(
            std::process::Command::new("/bin/chmod")
                .args(["+a", "everyone allow readattr"])
                .arg(&data)
                .status()?
                .success(),
            "could not create a synthetic ACL"
        );
        assert!(Store::open(&data).is_err());
        assert_eq!(fs::metadata(&data)?.permissions().mode() & 0o777, 0o755);
        assert!(!data.join(DB_NAME).exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn sqlite_page_limit_preserves_events_and_leaves_failed_image_unreferenced() -> Result<()> {
        use crate::media::{ImageInput, validate_images};

        let temp = tempdir()?;
        let data = temp.path().join("data");
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let store = Store::open(&data)?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("a", "test", "test-peer")?;
        let session = store.add_session("a", "one", workspace, &json!({}))?;
        let make_image = |suffix: u8| -> Result<Vec<MediaInfo>> {
            let mut bytes = b"\x89PNG\r\n\x1a\nsynthetic".to_vec();
            bytes.push(suffix);
            store.put_images(&validate_images(&[ImageInput {
                mime_type: "image/png".into(),
                data: BASE64.encode(bytes),
            }])?)
        };
        let existing = make_image(1)?;
        store.append_event_with_media(Some(session), "user", &json!({"text":"kept"}), &existing)?;
        let pending = make_image(2)?;
        let pages: i64 = store
            .db
            .pragma_query_value(None, "page_count", |row| row.get(0))?;
        let maximum: i64 = store
            .db
            .pragma_query_value(None, "max_page_count", |row| row.get(0))?;
        store.db.pragma_update(None, "max_page_count", pages)?;
        let error = store
            .append_event_with_media(
                Some(session),
                "user",
                &json!({"text":"x".repeat(1024 * 1024)}),
                &pending,
            )
            .expect_err("the bounded database should reject the large event");
        assert!(matches!(
            error.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::SqliteFailure(code, _))
                if code.code == rusqlite::ErrorCode::DiskFull
        ));
        assert_eq!(store.history_page(session, None, 10)?.records.len(), 1);
        assert!(
            store
                .read_session_media(session, &existing[0].asset_id)
                .is_ok()
        );
        assert!(
            store
                .read_session_media(session, &pending[0].asset_id)
                .is_err()
        );
        let audit = store.inspect_media()?;
        assert_eq!(audit.unconfirmed_names, 1);
        assert!(data.join("media").join(&pending[0].asset_id).is_file());
        assert_eq!(
            store
                .db
                .pragma_query_value(None, "integrity_check", |row| row.get::<_, String>(0))?,
            "ok"
        );
        store.db.pragma_update(None, "max_page_count", maximum)?;
        drop(store);

        let reopened = Store::open(&data)?;
        assert_eq!(reopened.history_page(session, None, 10)?.records.len(), 1);
        assert!(
            reopened
                .read_session_media(session, &existing[0].asset_id)
                .is_ok()
        );
        assert!(data.join("media").join(&pending[0].asset_id).is_file());
        reopened.append_event_with_media(
            Some(session),
            "user",
            &json!({"text":"retry"}),
            &pending,
        )?;
        assert!(
            reopened
                .read_session_media(session, &pending[0].asset_id)
                .is_ok()
        );
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "fills an explicitly marked, small disposable APFS disk image"]
    fn filesystem_enospc_preserves_data_and_recovers() -> Result<()> {
        use crate::media::{ImageInput, validate_images};
        use std::os::{fd::AsRawFd, unix::fs::MetadataExt};

        let volume =
            PathBuf::from(std::env::var_os("ACP_TEST_FULL_VOLUME").context("missing test volume")?);
        let nonce = std::env::var("ACP_TEST_FULL_VOLUME_NONCE").context("missing test marker")?;
        ensure!(
            nonce.len() == 64
                && nonce
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
            "invalid test marker"
        );
        ensure!(
            volume.is_absolute() && fs::canonicalize(&volume)? == volume,
            "test volume must be an absolute real path"
        );
        let root = fs::File::open(&volume)?;
        let root_meta = root.metadata()?;
        let parent_meta = fs::metadata(volume.parent().context("test volume has no parent")?)?;
        ensure!(
            root_meta.is_dir() && root_meta.dev() != parent_meta.dev(),
            "test volume must be a separate filesystem"
        );
        let marker_path = volume.join("acp-local-ide-full-test-marker");
        let marker_meta = fs::symlink_metadata(&marker_path)?;
        // SAFETY: geteuid does not dereference pointers or modify memory.
        let uid = unsafe { libc::geteuid() };
        ensure!(
            marker_meta.is_file()
                && !marker_meta.file_type().is_symlink()
                && marker_meta.nlink() == 1
                && marker_meta.uid() == uid,
            "invalid test volume marker"
        );
        ensure!(
            fs::read(&marker_path)? == nonce.as_bytes(),
            "test volume marker does not match"
        );
        // SAFETY: fstatfs initializes the provided statfs value on success;
        // root holds an open descriptor for the volume throughout the check.
        let mut stats: libc::statfs = unsafe { std::mem::zeroed() };
        ensure!(
            unsafe { libc::fstatfs(root.as_raw_fd(), &mut stats) } == 0,
            "could not inspect test filesystem"
        );
        let total = u64::from(stats.f_bsize)
            .checked_mul(stats.f_blocks)
            .context("filesystem size overflow")?;
        ensure!(
            (16 * 1024 * 1024..=256 * 1024 * 1024).contains(&total),
            "test filesystem has an unsafe size"
        );

        struct Filler(PathBuf);
        impl Drop for Filler {
            fn drop(&mut self) {
                let _ = fs::remove_file(&self.0);
            }
        }
        fn fill_volume(path: PathBuf) -> Result<(Filler, u64)> {
            let filler = Filler(path);
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&filler.0)?;
            let mut bytes = vec![0_u8; 1024 * 1024];
            let mut written = 0_u64;
            let mut chunk_size = bytes.len();
            loop {
                getrandom::fill(&mut bytes[..chunk_size]).context("random filler unavailable")?;
                match file.write(&bytes[..chunk_size]) {
                    Ok(0) => bail!("zero-length write did not report a full filesystem"),
                    Ok(n) => {
                        written += n as u64;
                        ensure!(written <= 256 * 1024 * 1024, "filler exceeded safety limit");
                    }
                    Err(error)
                        if error.raw_os_error() == Some(libc::ENOSPC) && chunk_size > 4096 =>
                    {
                        chunk_size = (chunk_size / 16).max(4096);
                    }
                    Err(error) if error.raw_os_error() == Some(libc::ENOSPC) => break,
                    Err(error) => return Err(error.into()),
                }
            }
            if let Err(error) = file.sync_all() {
                ensure!(
                    error.raw_os_error() == Some(libc::ENOSPC),
                    "unexpected filler sync error: {error}"
                );
            }
            Ok((filler, written))
        }
        fn reserve_space(path: PathBuf) -> Result<Filler> {
            let reserve = Filler(path);
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&reserve.0)?;
            let mut bytes = vec![0_u8; 1024 * 1024];
            getrandom::fill(&mut bytes).context("random reserve unavailable")?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            Ok(reserve)
        }
        fn release_reserve(reserve: Filler) -> Result<()> {
            fs::remove_file(&reserve.0).context("release reserved space")?;
            Ok(())
        }
        fn is_full(error: &anyhow::Error) -> bool {
            error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::StorageFull)
                || error
                    .downcast_ref::<rustix::io::Errno>()
                    .is_some_and(|error| *error == rustix::io::Errno::NOSPC)
                || matches!(error.downcast_ref::<rusqlite::Error>(),
                    Some(rusqlite::Error::SqliteFailure(code, _)) if matches!(code.code,
                        rusqlite::ErrorCode::DiskFull | rusqlite::ErrorCode::CannotOpen))
        }

        for mode in ["DELETE", "WAL"] {
            let case = tempfile::Builder::new()
                .prefix("acp-disk-full-")
                .tempdir_in(&volume)?;
            let data = case.path().join("data");
            let project = case.path().join("project");
            fs::create_dir(&project)?;
            let store = Store::open(&data)?;
            store
                .db
                .execute_batch(&format!("PRAGMA journal_mode={mode};"))?;
            let actual_mode: String = store
                .db
                .pragma_query_value(None, "journal_mode", |row| row.get(0))?;
            ensure!(
                actual_mode.eq_ignore_ascii_case(mode),
                "unexpected journal mode"
            );
            let workspace = store.add_workspace(&project)?;
            store.upsert_agent("a", "test", "test-peer")?;
            let session = store.add_session("a", "one", workspace, &json!({}))?;
            let image = |suffix: u8, length: usize| -> Result<Vec<ValidatedMedia>> {
                let mut bytes = vec![suffix; length];
                bytes[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
                validate_images(&[ImageInput {
                    mime_type: "image/png".into(),
                    data: BASE64.encode(bytes),
                }])
            };
            let kept = store.put_images(&image(1, 64)?)?;
            let missing = store.put_images(&image(4, 256 * 1024)?)?;
            store.append_event_with_media(
                Some(session),
                "user",
                &json!({"text":"kept"}),
                &[kept[0].clone(), missing[0].clone()],
            )?;
            fs::remove_file(data.join("media").join(&missing[0].asset_id))?;
            let mut replacement = vec![4_u8; 256 * 1024];
            replacement[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
            let legacy = store.put_images(&image(5, 256 * 1024)?)?;
            let mut legacy_replacement = vec![5_u8; 256 * 1024];
            legacy_replacement[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
            let legacy_raw = serde_json::to_vec(&json!({"type":"user","data":{"images":[
                {"assetId":legacy[0].asset_id,"mimeType":"image/png"}]}}))?;
            store.db.execute(
                "INSERT INTO legacy_records(file_name,line_number,raw) VALUES('legacy-full',1,?1)",
                [legacy_raw],
            )?;
            fs::remove_file(data.join("media").join(&legacy[0].asset_id))?;
            let pending = store.put_images(&image(2, 64)?)?;
            let (filler, written) = fill_volume(case.path().join("filler"))?;
            let failed_image = image(3, 256 * 1024)?;
            let failed_id = failed_image[0].info().asset_id.clone();
            let image_error = store
                .put_images(&failed_image)
                .expect_err("image write unexpectedly succeeded on a full volume");
            let image_full = image_error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::StorageFull)
                || image_error
                    .downcast_ref::<rustix::io::Errno>()
                    .is_some_and(|error| *error == rustix::io::Errno::NOSPC);
            ensure!(image_full, "unexpected image write error: {image_error:#}");
            let restore_error = store
                .restore_missing_referenced_media(&missing[0].asset_id, replacement.clone())
                .expect_err("image restore unexpectedly succeeded on a full volume");
            ensure!(
                is_full(&restore_error),
                "unexpected image restoration error: {restore_error:#}"
            );
            let legacy_error = store
                .restore_missing_referenced_media(&legacy[0].asset_id, legacy_replacement.clone())
                .expect_err("legacy image restore unexpectedly succeeded on a full volume");
            ensure!(
                is_full(&legacy_error),
                "unexpected legacy restoration error: {legacy_error:#}"
            );
            ensure!(
                !data.join("media").join(&legacy[0].asset_id).exists(),
                "failed legacy image restore was published"
            );
            ensure!(
                !data.join("media").join(&missing[0].asset_id).exists(),
                "failed image restore was published"
            );
            ensure!(
                !data.join("media").join(failed_id).exists(),
                "failed image was published"
            );
            ensure!(
                fs::read_dir(data.join("media"))?.all(|entry| entry.is_ok_and(|entry| !entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".partial-"))),
                "partial image remained after write failure"
            );
            let error = store
                .append_event_with_media(
                    Some(session),
                    "user",
                    &json!({"text":"x".repeat(1024 * 1024)}),
                    &pending,
                )
                .expect_err("full volume must reject the large event");
            let sqlite_code = match error.downcast_ref::<rusqlite::Error>() {
                Some(rusqlite::Error::SqliteFailure(code, _)) => code.code,
                _ => bail!("unexpected SQLite error: {error:#}"),
            };
            ensure!(
                matches!(
                    sqlite_code,
                    rusqlite::ErrorCode::DiskFull | rusqlite::ErrorCode::CannotOpen
                ),
                "unexpected SQLite error: {error:#}"
            );
            ensure!(
                store.history_page(session, None, 10)?.records.len() == 1,
                "existing event was lost"
            );
            ensure!(
                store.read_session_media(session, &kept[0].asset_id).is_ok(),
                "existing image was lost"
            );
            ensure!(
                store
                    .read_session_media(session, &pending[0].asset_id)
                    .is_err(),
                "failed event unexpectedly referenced image"
            );
            drop(filler);
            drop(store);
            let reopened = Store::open(&data)?;
            let integrity: String =
                reopened
                    .db
                    .pragma_query_value(None, "integrity_check", |row| row.get(0))?;
            ensure!(
                integrity == "ok" && reopened.history_page(session, None, 10)?.records.len() == 1,
                "reopened database failed verification"
            );
            ensure!(
                reopened
                    .read_session_media(session, &kept[0].asset_id)
                    .is_ok(),
                "existing image missing after restart"
            );
            reopened.restore_missing_referenced_media(&missing[0].asset_id, replacement.clone())?;
            reopened.restore_missing_referenced_media(
                &legacy[0].asset_id,
                legacy_replacement.clone(),
            )?;
            ensure!(
                reopened.media.read(&legacy[0].asset_id)?.1 == legacy_replacement,
                "missing legacy image did not recover after space returned"
            );
            ensure!(
                reopened
                    .read_session_media(session, &missing[0].asset_id)?
                    .1
                    == replacement,
                "missing indexed image did not recover after space returned"
            );
            ensure!(
                data.join("media").join(&pending[0].asset_id).is_file(),
                "unreferenced image was removed"
            );
            reopened.append_event_with_media(
                Some(session),
                "user",
                &json!({"text":"retry"}),
                &pending,
            )?;
            ensure!(
                reopened
                    .read_session_media(session, &pending[0].asset_id)
                    .is_ok(),
                "retry did not link pending image"
            );
            println!(
                "{mode}: filesystem ENOSPC, SQLite {sqlite_code:?}, failed media/event, indexed image restoration rejected, legacy image restoration rejected, preserved data, reopen and retry passed; filled {written} bytes"
            );
        }

        // Prepare a real backup on the host filesystem, then restore it into
        // the nearly full disposable image. Only synthetic data is involved.
        let host = tempfile::Builder::new()
            .prefix("acp-restore-source-")
            .tempdir()
            .context("create restore source")?;
        let host_root = fs::canonicalize(host.path())?;
        let original = host_root.join("original");
        crate::preview::prepare_data_directory(&original)?;
        let project = host_root.join("project");
        fs::create_dir(&project)?;
        let source = Store::open(&original)?;
        let workspace = source.add_workspace(&project)?;
        source.upsert_agent("a", "test", "test-peer")?;
        let session = source.add_session("a", "restore", workspace, &json!({}))?;
        source.append_event(
            Some(session),
            "user",
            &json!({"text":"x".repeat(3 * 1024 * 1024)}),
        )?;
        drop(source);
        let backup_file = crate::migration::backup_sqlite_for_preview(&original)
            .context("create restore backup")?;
        let backup = backup_file.parent().context("backup directory missing")?;
        let original_digest = Sha256::digest(fs::read(original.join(DB_NAME))?);
        let backup_digest = Sha256::digest(fs::read(backup.join(DB_NAME))?);
        let case = tempfile::Builder::new()
            .prefix("acp-full-restore-")
            .tempdir_in(&volume)?;
        let reserve = reserve_space(case.path().join("reserve"))?;
        let (filler, written) =
            fill_volume(case.path().join("filler")).context("fill restore volume")?;
        ensure!(
            written > 1024 * 1024,
            "test volume has too little disposable filler"
        );
        release_reserve(reserve)?;
        let partial = case.path().join("partial-restore");
        let error = crate::migration::restore_sqlite_copy_for_preview(backup, &partial)
            .expect_err("restore unexpectedly succeeded with insufficient space");
        let full = error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::StorageFull)
            || error
                .downcast_ref::<rustix::io::Errno>()
                .is_some_and(|error| *error == rustix::io::Errno::NOSPC);
        ensure!(full, "restore failed for a different reason: {error:#}");
        ensure!(
            partial
                .join(crate::preview::INCOMPLETE_MIGRATION_NAME)
                .is_file(),
            "partial restore did not retain its incomplete marker"
        );
        ensure!(
            Sha256::digest(
                fs::read(original.join(DB_NAME)).context("read original after failed restore")?
            ) == original_digest,
            "original database changed during failed restore"
        );
        ensure!(
            Sha256::digest(
                fs::read(backup.join(DB_NAME)).context("read backup after failed restore")?
            ) == backup_digest,
            "backup database changed during failed restore"
        );
        drop(filler);
        ensure!(
            crate::preview::prepare_data_directory(&partial).is_err(),
            "incomplete restore could be started"
        );
        let recovered = case.path().join("recovered");
        ensure!(
            crate::migration::restore_sqlite_copy_for_preview(backup, &recovered)?
                == SCHEMA_VERSION,
            "restore returned an unexpected version"
        );
        crate::preview::prepare_data_directory(&recovered)?;
        let restored = Store::open(&recovered)?;
        let retained: i64 = restored.db.query_row(
            "SELECT COUNT(*) FROM events WHERE session_id=?1 AND kind='user'",
            [session],
            |row| row.get(0),
        )?;
        ensure!(retained == 1, "recovered backup did not retain its event");
        let restored_payload: String = restored.db.query_row(
            "SELECT payload FROM events WHERE session_id=?1 AND kind='user'",
            [session],
            |row| row.get(0),
        )?;
        let restored_payload: Value = serde_json::from_str(&restored_payload)?;
        let restored_text = restored_payload
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("");
        ensure!(
            restored_text.len() == 3 * 1024 * 1024
                && restored_text.bytes().all(|byte| byte == b'x'),
            "recovered event content differs"
        );
        println!(
            "RESTORE: insufficient APFS space, incomplete destination rejected, original and backup unchanged, fresh restore passed"
        );
        drop(restored);
        drop(case);

        let case = tempfile::Builder::new()
            .prefix("acp-full-backup-")
            .tempdir_in(&volume)?;
        let original = case.path().join("original");
        crate::preview::prepare_data_directory(&original)?;
        let project = case.path().join("project");
        fs::create_dir(&project)?;
        let source = Store::open(&original)?;
        let workspace = source.add_workspace(&project)?;
        source.upsert_agent("a", "test", "test-peer")?;
        let session = source.add_session("a", "backup", workspace, &json!({}))?;
        source.append_event(
            Some(session),
            "user",
            &json!({"text":"x".repeat(3 * 1024 * 1024)}),
        )?;
        drop(source);
        let original_digest = Sha256::digest(fs::read(original.join(DB_NAME))?);
        let reserve = reserve_space(case.path().join("reserve"))?;
        let (filler, _) = fill_volume(case.path().join("filler")).context("fill backup volume")?;
        release_reserve(reserve)?;
        let error = crate::migration::backup_sqlite_for_preview(&original)
            .expect_err("backup unexpectedly succeeded with insufficient space");
        let io_full = error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::StorageFull)
            || error
                .downcast_ref::<rustix::io::Errno>()
                .is_some_and(|error| *error == rustix::io::Errno::NOSPC);
        let sqlite_full = matches!(error.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::SqliteFailure(code, _)) if matches!(code.code,
                rusqlite::ErrorCode::DiskFull | rusqlite::ErrorCode::CannotOpen));
        ensure!(
            io_full || sqlite_full,
            "backup failed for a different reason: {error:#}"
        );
        let backups: Vec<PathBuf> = fs::read_dir(case.path())?
            .collect::<std::io::Result<Vec<_>>>()?
            .into_iter()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("acp-local-ide-sqlite-backup-")
            })
            .map(|entry| entry.path())
            .collect();
        ensure!(backups.len() == 1, "partial backup directory was not found");
        ensure!(
            backups[0]
                .join(crate::preview::INCOMPLETE_MIGRATION_NAME)
                .is_file(),
            "partial backup did not retain its incomplete marker"
        );
        drop(filler);
        ensure!(
            Sha256::digest(fs::read(original.join(DB_NAME))?) == original_digest,
            "original database changed during failed backup"
        );
        ensure!(
            crate::preview::prepare_data_directory(&backups[0]).is_err(),
            "incomplete backup could be started"
        );
        let complete = crate::migration::backup_sqlite_for_preview(&original)?;
        ensure!(
            complete.is_file() && complete.parent() != Some(backups[0].as_path()),
            "new backup was not created separately"
        );
        crate::preview::prepare_data_directory(
            complete.parent().context("backup parent missing")?,
        )?;
        let backup_db = Connection::open_with_flags(
            &complete,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        let payload: String = backup_db.query_row(
            "SELECT payload FROM events WHERE session_id=?1 AND kind='user'",
            [session],
            |row| row.get(0),
        )?;
        let payload: Value = serde_json::from_str(&payload)?;
        let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
        ensure!(
            text.len() == 3 * 1024 * 1024 && text.bytes().all(|byte| byte == b'x'),
            "completed backup event content differs"
        );
        println!(
            "BACKUP: insufficient APFS space, incomplete backup rejected, original unchanged, fresh backup passed"
        );
        drop(backup_db);
        drop(case);

        Ok(())
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "child fixture for SQLite process-termination recovery"]
    fn sqlite_uncommitted_crash_fixture() -> Result<()> {
        use std::io::Write;
        let data = PathBuf::from(std::env::var_os("ACP_TEST_SQLITE_CRASH_DATA").context("data")?);
        let session: i64 = std::env::var("ACP_TEST_SQLITE_CRASH_SESSION")?.parse()?;
        let mode = std::env::var("ACP_TEST_SQLITE_CRASH_MODE")?;
        ensure!(matches!(mode.as_str(), "delete" | "wal"), "invalid mode");
        let store = Store::open(&data)?;
        let actual: String = store
            .db
            .pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        if actual != mode {
            let selected: String = store.db.query_row(
                if mode == "wal" {
                    "PRAGMA journal_mode=WAL"
                } else {
                    "PRAGMA journal_mode=DELETE"
                },
                [],
                |row| row.get(0),
            )?;
            ensure!(selected == mode, "journal mode not applied");
        }
        store
            .db
            .execute_batch("PRAGMA wal_autocheckpoint=0; PRAGMA cache_size=10;")?;
        store.append_event(Some(session), "user", &json!({"text":"committed child"}))?;
        let sidecar = data.join(if mode == "wal" {
            "acp-local-ide.sqlite3-wal"
        } else {
            "acp-local-ide.sqlite3-journal"
        });
        let before = fs::metadata(&sidecar).map_or(0, |item| item.len());
        let transaction = store.db.unchecked_transaction()?;
        transaction.execute(
            "INSERT INTO events(session_id,kind,payload) VALUES(?1,'user',?2)",
            params![
                session,
                json!({"text":"x".repeat(4 * 1024 * 1024)}).to_string()
            ],
        )?;
        let after = fs::metadata(&sidecar)?.len();
        println!("ACP_SQLITE_CRASH_READY {before} {after}");
        std::io::stdout().flush()?;
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        drop(transaction);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn sqlite_rolls_back_uncommitted_events_after_process_termination() -> Result<()> {
        use std::io::{BufRead, BufReader};
        use std::process::{Child, Command, Stdio};
        use std::sync::mpsc;
        use std::time::Duration;

        struct ChildGuard(Child);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                if self.0.try_wait().ok().flatten().is_none() {
                    let _ = self.0.kill();
                    let _ = self.0.wait();
                }
            }
        }

        for mode in ["delete", "wal"] {
            let temp = tempdir()?;
            let root = fs::canonicalize(temp.path())?;
            let data = root.join("data");
            let project = root.join("project");
            fs::create_dir(&project)?;
            crate::preview::prepare_data_directory(&data)?;
            let store = Store::open(&data)?;
            let workspace = store.add_workspace(&project)?;
            store.upsert_agent("a", "test", "test-peer")?;
            let session = store.add_session("a", "one", workspace, &json!({}))?;
            store.append_event(Some(session), "user", &json!({"text":"committed parent"}))?;
            drop(store);
            let mut child = ChildGuard(
                Command::new(std::env::current_exe()?)
                    .args([
                        "--ignored",
                        "--exact",
                        "store::tests::sqlite_uncommitted_crash_fixture",
                        "--nocapture",
                    ])
                    .env_clear()
                    .env("ACP_TEST_SQLITE_CRASH_DATA", &data)
                    .env("ACP_TEST_SQLITE_CRASH_SESSION", session.to_string())
                    .env("ACP_TEST_SQLITE_CRASH_MODE", mode)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::inherit())
                    .spawn()?,
            );
            let output = child.0.stdout.take().context("missing child output")?;
            let (sender, receiver) = mpsc::channel();
            std::thread::spawn(move || {
                for line in BufReader::new(output).lines().map_while(|line| line.ok()) {
                    if let Some((_, values)) = line.split_once("ACP_SQLITE_CRASH_READY ") {
                        let _ = sender.send(values.to_owned());
                        return;
                    }
                }
            });
            let values = receiver.recv_timeout(Duration::from_secs(15))?;
            let sizes: Vec<u64> = values
                .split_whitespace()
                .map(str::parse)
                .collect::<std::result::Result<_, _>>()?;
            ensure!(
                sizes.len() == 2 && sizes[1] > sizes[0],
                "no transaction data reached the sidecar"
            );
            child.0.kill()?;
            child.0.wait()?;
            assert!(data.join("instance.lock").exists());
            crate::diagnostics::recover_pre_agent_preview_lock(&data)?;
            let reopened = Store::open(&data)?;
            let page = reopened.history_page(session, None, 10)?;
            assert_eq!(page.records.len(), 2);
            let kinds: Vec<_> = page
                .records
                .iter()
                .filter_map(|item| item.payload.as_ref().map(Value::to_string))
                .collect();
            assert!(kinds.iter().any(|item| item.contains("committed parent")));
            assert!(kinds.iter().any(|item| item.contains("committed child")));
            assert_eq!(
                reopened
                    .db
                    .pragma_query_value(None, "integrity_check", |row| row.get::<_, String>(0))?,
                "ok"
            );
        }
        Ok(())
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "android"))]
    #[test]
    fn store_can_inspect_an_execute_only_parent_without_listing_it() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempdir()?;
        let parent = temp.path().join("search-only");
        let data = parent.join("data");
        fs::create_dir(&parent)?;
        fs::create_dir(&data)?;
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o111))?;
        let result = Store::open(&data);
        // Restore permissions even when the operation failed, so the test's
        // temporary directory can be removed by its owner.
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o700))?;
        drop(result?);
        assert!(data.join(DB_NAME).is_file());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn data_path_ancestor_scan_does_not_follow_a_symlink() -> Result<()> {
        use std::os::unix::fs::symlink;
        let temp = tempdir()?;
        let root = fs::canonicalize(temp.path())?;
        fs::create_dir(root.join("actual"))?;
        symlink(root.join("actual"), root.join("link"))?;
        assert!(verify_data_path_mode_ancestors(&root.join("link"), true).is_err());
        assert!(root.join("actual").is_dir());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn directory_permissions_follow_the_open_handle_after_a_path_swap() -> Result<()> {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink};
        let temp = tempdir()?;
        let directory = temp.path().join("data");
        let moved = temp.path().join("original");
        let target = temp.path().join("unrelated");
        fs::create_dir(&directory)?;
        fs::write(&target, "keep")?;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644))?;
        let opened = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&directory)?;
        fs::rename(&directory, &moved)?;
        symlink(&target, &directory)?;
        protect_open_directory(&opened)?;
        assert_eq!(fs::metadata(&target)?.permissions().mode() & 0o777, 0o644);
        assert_eq!(fs::metadata(&moved)?.permissions().mode() & 0o777, 0o700);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn opening_a_non_private_database_fails_without_modifying_it() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempdir()?;
        let data = temp.path().join("data");
        drop(Store::open(&data)?);
        let database = data.join(DB_NAME);
        let before = fs::read(&database)?;
        fs::set_permissions(&database, fs::Permissions::from_mode(0o644))?;
        assert!(Store::open(&data).is_err());
        assert_eq!(fs::read(&database)?, before);
        assert_eq!(fs::metadata(&database)?.permissions().mode() & 0o777, 0o644);
        assert!(!data.join("instance.lock").exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn notification_preferences_persist_and_reject_stale_or_corrupt_writes() -> Result<()> {
        let temp = tempdir()?;
        let data = temp.path().join("data");
        let store = Store::open(&data)?;
        let initial = store.notification_preferences()?;
        assert_eq!(initial.revision, 0);
        assert!(!initial.configured);
        let values = NotificationPreferences {
            complete: false,
            approval: true,
            error: false,
            sound: true,
        };
        let saved = store.set_notification_preferences(initial.revision, values.clone())?;
        assert_eq!(saved.revision, 1);
        assert!(saved.configured);
        assert_eq!(saved.values, values);
        assert!(
            store
                .set_notification_preferences(0, NotificationPreferences::default())
                .unwrap_err()
                .downcast_ref::<NotificationPreferencesConflict>()
                .is_some()
        );
        assert!(!store.desktop_notifications_enabled()?);
        drop(store);
        let store = Store::open(&data)?;
        assert_eq!(store.notification_preferences()?, saved);
        store.db.execute(
            "UPDATE app_metadata SET value=?1 WHERE key='notification_preferences_v1'",
            ["{invalid"],
        )?;
        assert!(store.notification_preferences().is_err());
        assert!(store.set_notification_preferences(1, values).is_err());
        let retained: String = store.db.query_row(
            "SELECT value FROM app_metadata WHERE key='notification_preferences_v1'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(retained, "{invalid");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn opening_a_non_private_sqlite_sidecar_does_not_touch_the_database() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempdir()?;
        let data = temp.path().join("data");
        drop(Store::open(&data)?);
        let database = data.join(DB_NAME);
        let before = fs::read(&database)?;
        let sidecar = data.join(SQLITE_STATE_NAMES[1]);
        fs::write(&sidecar, b"synthetic sidecar")?;
        fs::set_permissions(&sidecar, fs::Permissions::from_mode(0o644))?;
        let error = Store::open(&data)
            .err()
            .context("unsafe sidecar was accepted")?;
        assert!(error.to_string().contains("unsafe SQLite sidecar"));
        assert_eq!(fs::read(&sidecar)?, b"synthetic sidecar");
        assert_eq!(fs::read(&database)?, before);
        assert!(!data.join("instance.lock").exists());
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn private_store_rejects_allow_acls_on_its_root_and_database() -> Result<()> {
        use std::process::Command;
        let temp = tempdir()?;
        let data = temp.path().join("data");
        drop(Store::open(&data)?);
        let database = data.join(DB_NAME);
        let before = fs::read(&database)?;
        ensure!(
            Command::new("/bin/chmod")
                .args(["+a", "everyone allow read"])
                .arg(&database)
                .status()?
                .success(),
            "could not create synthetic database ACL"
        );
        assert!(Store::open(&data).is_err());
        assert_eq!(fs::read(&database)?, before);
        ensure!(
            Command::new("/bin/chmod")
                .arg("-N")
                .arg(&database)
                .status()?
                .success(),
            "could not remove synthetic database ACL"
        );
        ensure!(
            Command::new("/bin/chmod")
                .args(["+a", "everyone allow readattr"])
                .arg(&data)
                .status()?
                .success(),
            "could not create synthetic directory ACL"
        );
        assert!(Store::open(&data).is_err());
        assert_eq!(fs::read(&database)?, before);
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn private_store_rejects_an_acl_grant_on_an_existing_sqlite_sidecar() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;
        let temp = tempdir()?;
        let data = temp.path().join("data");
        drop(Store::open(&data)?);
        let database = data.join(DB_NAME);
        let before = fs::read(&database)?;
        let sidecar = data.join(SQLITE_STATE_NAMES[1]);
        fs::write(&sidecar, b"synthetic sidecar")?;
        fs::set_permissions(&sidecar, fs::Permissions::from_mode(0o600))?;
        ensure!(
            Command::new("/bin/chmod")
                .args(["+a", "everyone allow read"])
                .arg(&sidecar)
                .status()?
                .success(),
            "could not create synthetic sidecar ACL"
        );
        let error = Store::open(&data)
            .err()
            .context("unsafe sidecar was accepted")?;
        assert!(error.to_string().contains("unsafe SQLite sidecar"));
        assert_eq!(fs::read(&sidecar)?, b"synthetic sidecar");
        assert_eq!(fs::read(&database)?, before);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn replay_recovery_rejects_differences_local_turns_and_legacy_records() -> Result<()> {
        use crate::replay_archive::ReplayArchiveWriter;
        let temp = tempdir()?;
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let store = Store::open(&temp.path().join("data"))?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("p", "copilot", "test")?;
        for case in ["different", "local-turn", "legacy"] {
            let row = store.add_session("p", case, workspace, &json!({}))?;
            let update = json!({"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"saved"}});
            let event = json!({"type":"update","replay":true,"rowId":row,"agentProfileId":"p",
                "sessionId":case,"epoch":"old","seq":1,"bootId":"old","data":update});
            store.append_event(Some(row), "update", &event)?;
            if case == "local-turn" {
                store.append_event(
                    Some(row),
                    "user",
                    &json!({"type":"user","rowId":row,
                    "agentProfileId":"p","sessionId":case,"data":{"text":"local work"}}),
                )?;
            }
            if case == "legacy" {
                store.db.execute("INSERT INTO legacy_records(file_name,line_number,session_id,raw,parsed_json) VALUES(?1,1,?2,?3,?4)",
                    params![format!("{case}.jsonl"), row, b"{}".as_slice(), "{}"]) ?;
            }
            let basis = store.latest_history_cursor(row)?.context("missing basis")?;
            let identity = ReplayCaptureIdentity {
                row,
                profile: "p",
                session: case,
                epoch: "e",
            };
            let mut writer = ReplayArchiveWriter::new(
                temp.path(),
                &json!({"source":"manifest",
                "format":"acp-local-ide-agent-replay","schemaVersion":1,"rowId":row,
                "agentProfileId":"p","sessionId":case,"epoch":"e"}),
            )?;
            writer.push(
                &json!({"sessionId":case,"update":{"sessionUpdate":"user_message_chunk",
                "content":{"type":"text","text":if case == "different" {"other"} else {"saved"}}}}),
            )?;
            writer.push(
                &json!({"sessionId":case,"update":{"sessionUpdate":"agent_message_chunk",
                "content":{"type":"text","text":"answer"}}}),
            )?;
            let archive = writer.finish()?;
            let error = store
                .replay_recovery_plan(&archive, &identity, &basis)
                .unwrap_err();
            assert!(
                error.downcast_ref::<ReplayRecoveryConflict>().is_some(),
                "{case}: {error}"
            );
            assert_eq!(store.latest_history_cursor(row)?, Some(basis));
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn replay_snapshot_quota_preserves_existing_data_and_allows_duplicates() -> Result<()> {
        use crate::replay_archive::ReplayArchiveWriter;
        let temp = tempdir()?;
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let store = Store::open(&temp.path().join("data"))?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("p", "copilot", "test")?;
        let row = store.add_session("p", "s", workspace, &json!({}))?;
        let cursor = store.append_event(Some(row), "user", &json!({"type":"user"}))?;
        let basis = HistoryCursor {
            source: HistorySource::Event,
            position: cursor,
        };
        let identity = ReplayCaptureIdentity {
            row,
            profile: "p",
            session: "s",
            epoch: "e",
        };
        let archive = |marker: i32| -> Result<_> {
            let mut writer = ReplayArchiveWriter::new(
                temp.path(),
                &json!({"source":"manifest",
                "format":"acp-local-ide-agent-replay","schemaVersion":1,"rowId":row,
                "agentProfileId":"p","sessionId":"s","epoch":"e"}),
            )?;
            writer.push(
                &json!({"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk",
                "content":{"type":"text","text":marker.to_string()}}}),
            )?;
            writer.finish()
        };
        let first = archive(0)?;
        let invalid_basis = HistoryCursor {
            source: HistorySource::Event,
            position: cursor + 1,
        };
        assert!(
            store
                .save_replay_snapshot(&first, &identity, &invalid_basis)
                .is_err()
        );
        for i in 0..16 {
            let candidate = archive(i)?;
            assert!(
                !store
                    .save_replay_snapshot(&candidate, &identity, &basis)?
                    .already_saved
            );
        }
        assert!(
            store
                .save_replay_snapshot(&first, &identity, &basis)?
                .already_saved
        );
        let overflow_archive = archive(16)?;
        let overflow = store
            .save_replay_snapshot(&overflow_archive, &identity, &basis)
            .unwrap_err();
        assert!(overflow.downcast_ref::<ReplaySnapshotLimit>().is_some());
        let retained = store.replay_snapshots(row, "p", "s")?;
        assert_eq!(retained.len(), 16);
        store.delete_replay_snapshot(row, "p", "s", &retained[0].id)?;
        assert!(
            !store
                .save_replay_snapshot(&overflow_archive, &identity, &basis)?
                .already_saved
        );
        assert_eq!(store.replay_snapshots(row, "p", "s")?.len(), 16);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn saved_replays_are_idempotent_scoped_checked_and_removed_with_the_session() -> Result<()> {
        use crate::replay_archive::ReplayArchiveWriter;
        let temp = tempdir()?;
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let data = temp.path().join("data");
        let store = Store::open(&data)?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("p", "copilot", "test")?;
        let row = store.add_session("p", "s", workspace, &json!({}))?;
        let other = store.add_session("p", "other", workspace, &json!({}))?;
        let cursor = store.append_event(Some(row), "user", &json!({"type":"user"}))?;
        let basis = HistoryCursor {
            source: HistorySource::Event,
            position: cursor,
        };
        let make_archive = |epoch: &str, marker: &str| -> Result<_> {
            let mut writer = ReplayArchiveWriter::new(
                temp.path(),
                &json!({"source":"manifest",
                "format":"acp-local-ide-agent-replay","schemaVersion":1,"rowId":row,
                "agentProfileId":"p","sessionId":"s","epoch":epoch}),
            )?;
            for index in 0..35 {
                let text = if index == 5 {
                    "x".repeat(256 * 1024 + 128)
                } else {
                    format!("{marker}-{index}")
                };
                writer.push(
                    &json!({"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk",
                    "content":{"type":"text","text":text}}}),
                )?;
            }
            writer.finish()
        };
        let identity = ReplayCaptureIdentity {
            row,
            profile: "p",
            session: "s",
            epoch: "e1",
        };
        let archive = make_archive("e1", "first")?;
        let stale_deletion = store.preview_session_deletion(row, "p", "s")?;
        let saved = store.save_replay_snapshot(&archive, &identity, &basis)?;
        assert!(!saved.already_saved);
        assert_eq!(saved.snapshot.entry_count, 35);
        assert!(saved.snapshot.byte_count > 256 * 1024);
        assert!(store.delete_local_session(&stale_deletion).is_err());
        let replacement = make_archive("e2", "first")?;
        let second_identity = ReplayCaptureIdentity {
            epoch: "e2",
            ..identity
        };
        let duplicate = store.save_replay_snapshot(&replacement, &second_identity, &basis)?;
        assert!(duplicate.already_saved);
        assert_eq!(duplicate.snapshot.id, saved.snapshot.id);
        assert_eq!(store.replay_snapshots(row, "p", "s")?.len(), 1);
        assert!(store.replay_snapshots(row, "p", "other").is_err());
        assert!(
            store
                .saved_replay_page(other, "p", "other", &saved.snapshot.id, 0)
                .is_err()
        );
        let first = store
            .saved_replay_page(row, "p", "s", &saved.snapshot.id, 0)?
            .unwrap();
        assert_eq!(first.entries.len(), 32);
        assert!(first.entries[5].omitted_bytes.is_some());
        assert_eq!(first.next, Some(32));
        let last = store
            .saved_replay_page(row, "p", "s", &saved.snapshot.id, 32)?
            .unwrap();
        assert_eq!(last.entries.len(), 3);
        assert_eq!(last.next, None);
        assert!(
            store
                .saved_replay_page(row, "p", "s", &saved.snapshot.id, 36)?
                .is_none()
        );
        let exported =
            String::from_utf8(store.export_saved_replay(row, "p", "s", &saved.snapshot.id)?)?;
        assert_eq!(exported.lines().count(), 36);
        assert!(exported.contains("first-0"));
        assert!(exported.contains(&"x".repeat(256 * 1024 + 128)));
        let original: String = store.db.query_row(
            "SELECT params FROM replay_snapshot_entries WHERE snapshot_id=?1 AND position=0",
            [&saved.snapshot.id],
            |row| row.get(0),
        )?;
        store.db.execute(
            "UPDATE replay_snapshot_entries SET params=?1 WHERE snapshot_id=?2 AND position=0",
            params![
                json!({"sessionId":"s","update":{}}).to_string(),
                saved.snapshot.id
            ],
        )?;
        assert!(
            store
                .saved_replay_page(row, "p", "s", &saved.snapshot.id, 0)
                .is_err()
        );
        assert!(
            store
                .export_saved_replay(row, "p", "s", &saved.snapshot.id)
                .is_err()
        );
        assert!(
            store
                .save_replay_snapshot(&archive, &identity, &basis)
                .is_err()
        );
        store.db.execute(
            "UPDATE replay_snapshot_entries SET params=?1 WHERE snapshot_id=?2 AND position=0",
            params![original, saved.snapshot.id],
        )?;
        let additional = make_archive("e3", "other")?;
        let third_identity = ReplayCaptureIdentity {
            epoch: "e3",
            ..identity
        };
        let second = store.save_replay_snapshot(&additional, &third_identity, &basis)?;
        assert!(!second.already_saved);
        assert_eq!(
            store
                .preview_session_deletion(row, "p", "s")?
                .replay_snapshot_count,
            2
        );
        store.delete_replay_snapshot(row, "p", "s", &second.snapshot.id)?;
        assert!(
            store
                .delete_replay_snapshot(other, "p", "other", &saved.snapshot.id)
                .is_err()
        );
        drop(store);
        let reopened = Store::open(&data)?;
        assert_eq!(reopened.replay_snapshots(row, "p", "s")?.len(), 1);
        let preview = reopened.preview_session_deletion(row, "p", "s")?;
        assert_eq!(preview.replay_snapshot_count, 1);
        assert_eq!(
            preview.replay_snapshot_bytes as usize,
            saved.snapshot.byte_count
        );
        reopened.delete_local_session(&preview)?;
        assert_eq!(
            reopened
                .db
                .query_row("SELECT COUNT(*) FROM replay_snapshot_entries", [], |row| {
                    row.get::<_, i64>(0)
                })?,
            0
        );
        assert!(reopened.session(other).is_ok());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn replay_comparison_refuses_missing_watermark_corruption_and_legacy_records() -> Result<()> {
        use crate::replay_text::TextComparator;
        let temp = tempdir()?;
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let store = Store::open(&temp.path().join("data"))?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("p", "copilot", "test")?;
        let row = store.add_session("p", "s", workspace, &json!({}))?;
        let payload = json!({"rowId":row,"agentProfileId":"p","sessionId":"s",
            "type":"user","data":{"text":"hello"}});
        let cursor = store.append_event(Some(row), "user", &payload)?;
        let compare = |through: i64| -> Result<_> {
            let mut comparison = TextComparator::default();
            comparison.agent_update(
                &json!({"sessionId":"s","update":{"sessionUpdate":"user_message_chunk",
                "content":{"type":"text","text":"hello"}}}),
                "s",
            );
            store.feed_replay_text_comparison(
                row,
                "p",
                "s",
                &HistoryCursor {
                    source: HistorySource::Event,
                    position: through,
                },
                &mut comparison,
            )?;
            Ok(comparison.finish())
        };
        assert_eq!(compare(cursor)?.status, "matches");
        assert_eq!(compare(cursor + 1)?.status, "unavailable");
        store.db.execute("INSERT INTO legacy_records(file_name,line_number,session_id,raw) VALUES('old',1,?1,x'7b7d')", [row])?;
        assert_eq!(compare(cursor)?.status, "unavailable");
        store
            .db
            .execute("DELETE FROM legacy_records WHERE session_id=?1", [row])?;
        store
            .db
            .execute_batch("PRAGMA ignore_check_constraints=ON")?;
        store.db.execute(
            "UPDATE events SET payload='bad-json' WHERE cursor=?1",
            [cursor],
        )?;
        store
            .db
            .execute_batch("PRAGMA ignore_check_constraints=OFF")?;
        assert_eq!(compare(cursor)?.status, "unavailable");
        let retained: String = store.db.query_row(
            "SELECT payload FROM events WHERE cursor=?1",
            [cursor],
            |r| r.get(0),
        )?;
        assert_eq!(retained, "bad-json");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn store_refuses_orphaned_sqlite_sidecars_before_initializing() -> Result<()> {
        for suffix in ["-wal", "-shm", "-journal"] {
            let temp = tempdir()?;
            let sidecar = temp.path().join(format!("{DB_NAME}{suffix}"));
            fs::write(&sidecar, b"unrecovered state")?;
            let error = match Store::open(temp.path()) {
                Ok(_) => panic!("store accepted orphaned {suffix}"),
                Err(error) => error,
            };
            assert!(format!("{error:#}").contains("SQLite"));
            assert!(!temp.path().join(DB_NAME).exists());
            assert_eq!(fs::read(sidecar)?, b"unrecovered state");
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn missing_indexed_image_can_be_restored_only_from_exact_bytes_without_overwriting()
    -> Result<()> {
        use crate::media::{ImageInput, validate_images};
        use std::os::unix::fs::symlink;
        let temp = tempdir()?;
        let data = temp.path().join("data");
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let store = Store::open(&data)?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("a", "test", "peer")?;
        let session = store.add_session("a", "one", workspace, &serde_json::json!({}))?;
        let bytes = b"\x89PNG\r\n\x1a\nmissing synthetic image".to_vec();
        let images = validate_images(&[ImageInput {
            mime_type: "image/png".into(),
            data: BASE64.encode(&bytes),
        }])?;
        let image = store.put_images(&images)?.remove(0);
        store.append_event_with_media(
            Some(session),
            "user",
            &serde_json::json!({}),
            std::slice::from_ref(&image),
        )?;
        let path = data.join("media").join(&image.asset_id);
        fs::remove_file(&path)?;
        let missing = store.missing_indexed_media()?;
        assert_eq!(missing.ids, vec![image.asset_id.clone()]);
        assert!(!missing.truncated);
        assert!(store.missing_indexed_media_limited(0)?.truncated);
        assert!(
            store
                .restore_missing_indexed_media(&image.asset_id, b"incorrect".to_vec())
                .is_err()
        );
        assert!(!path.exists());
        store.restore_missing_indexed_media(&image.asset_id, bytes.clone())?;
        assert_eq!(store.read_session_media(session, &image.asset_id)?.1, bytes);
        assert!(
            store
                .restore_missing_indexed_media(&image.asset_id, bytes.clone())
                .is_err()
        );
        assert_eq!(fs::read(&path)?, bytes);
        fs::remove_file(&path)?;
        symlink("unrelated", &path)?;
        assert!(store.missing_indexed_media()?.ids.is_empty());
        assert!(
            store
                .restore_missing_indexed_media(&image.asset_id, bytes.clone())
                .is_err()
        );
        assert!(fs::symlink_metadata(&path)?.file_type().is_symlink());
        fs::remove_file(&path)?;
        store.db.execute(
            "UPDATE media_assets SET size=size+1 WHERE id=?1",
            [&image.asset_id],
        )?;
        assert!(
            store
                .restore_missing_indexed_media(&image.asset_id, bytes.clone())
                .is_err()
        );
        assert!(!path.exists());
        store.db.execute(
            "UPDATE media_assets SET size=size-1 WHERE id=?1",
            [&image.asset_id],
        )?;
        store.db.execute(
            "DELETE FROM media_event_refs WHERE asset_id=?1",
            [&image.asset_id],
        )?;
        assert!(
            store
                .restore_missing_indexed_media(&image.asset_id, bytes)
                .is_err()
        );
        assert!(!path.exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn missing_legacy_image_requires_a_current_reference_and_never_overwrites() -> Result<()> {
        use crate::media::{ImageInput, validate_images};
        use std::os::unix::fs::symlink;
        let temp = tempdir()?;
        let data = temp.path().join("data");
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let store = Store::open(&data)?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("a", "test", "peer")?;
        let session = store.add_session("a", "one", workspace, &serde_json::json!({}))?;
        let bytes = b"\x89PNG\r\n\x1a\nlegacy synthetic image".to_vec();
        let images = validate_images(&[ImageInput {
            mime_type: "image/png".into(),
            data: BASE64.encode(&bytes),
        }])?;
        let image = images[0].info();
        let event = serde_json::json!({"type":"user","data":{"text":"old",
            "images":[{"assetId":image.asset_id,"mimeType":"image/png"}]}});
        let raw = serde_json::to_vec(&event)?;
        let parsed = serde_json::to_string(&event)?;
        store.db.execute("INSERT INTO legacy_records(file_name,line_number,session_id,raw,parsed_json) VALUES('old',1,?1,?2,?3)",
            params![session, raw, parsed])?;
        // Invalid legacy rows cannot be used as evidence of absence, but do
        // not prevent restoring an independently confirmed matching reference.
        store.db.execute(
            "INSERT INTO legacy_records(file_name,line_number,raw) VALUES('broken',1,x'ff')",
            [],
        )?;
        let missing = store.missing_referenced_media()?;
        assert_eq!(missing.ids, vec![image.asset_id.clone()]);
        assert!(missing.legacy_scan_incomplete);
        assert!(!missing.truncated);
        let path = data.join("media").join(&image.asset_id);
        assert!(
            store
                .restore_missing_referenced_media(&image.asset_id, b"incorrect".to_vec())
                .is_err()
        );
        assert!(!path.exists());
        store.db.execute(
            "INSERT INTO media_assets(id,mime_type,size) VALUES(?1,'image/png',?2)",
            params![image.asset_id, i64::try_from(bytes.len())? + 1],
        )?;
        assert!(
            store
                .restore_missing_referenced_media(&image.asset_id, bytes.clone())
                .is_err()
        );
        assert!(!path.exists());
        store
            .db
            .execute("DELETE FROM media_assets WHERE id=?1", [&image.asset_id])?;
        store.restore_missing_referenced_media(&image.asset_id, bytes.clone())?;
        assert_eq!(store.read_session_media(session, &image.asset_id)?.1, bytes);
        let retained: Vec<u8> = store.db.query_row(
            "SELECT raw FROM legacy_records WHERE file_name='old'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(retained, raw);
        assert!(
            store
                .restore_missing_referenced_media(&image.asset_id, bytes.clone())
                .is_err()
        );
        assert_eq!(fs::read(&path)?, bytes);
        fs::remove_file(&path)?;
        symlink("unrelated", &path)?;
        assert!(
            !store
                .missing_referenced_media()?
                .ids
                .contains(&image.asset_id)
        );
        assert!(
            store
                .restore_missing_referenced_media(&image.asset_id, bytes.clone())
                .is_err()
        );
        assert!(fs::symlink_metadata(&path)?.file_type().is_symlink());
        fs::remove_file(&path)?;
        store
            .db
            .execute("DELETE FROM legacy_records WHERE file_name='old'", [])?;
        assert!(
            store
                .restore_missing_referenced_media(&image.asset_id, bytes)
                .is_err()
        );
        assert!(!path.exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn legacy_recovery_does_not_guess_beyond_its_bounded_scan() -> Result<()> {
        use crate::media::{ImageInput, validate_images};
        let temp = tempdir()?;
        let store = Store::open(&temp.path().join("data"))?;
        let bytes = b"\x89PNG\r\n\x1a\nlate legacy image".to_vec();
        let image = validate_images(&[ImageInput {
            mime_type: "image/png".into(),
            data: BASE64.encode(&bytes),
        }])?[0]
            .info();
        store.db.execute_batch("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<1000)
            INSERT INTO legacy_records(file_name,line_number,raw) SELECT 'prefix',i,x'7b7d' FROM n;")?;
        let raw = serde_json::to_vec(
            &serde_json::json!({"assetId":image.asset_id,"mimeType":"image/png"}),
        )?;
        store.db.execute(
            "INSERT INTO legacy_records(file_name,line_number,raw) VALUES('late',1,?1)",
            [raw],
        )?;
        let missing = store.missing_referenced_media()?;
        assert!(missing.legacy_scan_incomplete);
        assert!(!missing.ids.contains(&image.asset_id));
        assert!(
            store
                .restore_missing_referenced_media(&image.asset_id, bytes)
                .is_err()
        );
        assert!(!temp.path().join("data/media").join(image.asset_id).exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn missing_media_deduplicates_indexed_and_legacy_references_and_flags_bad_metadata()
    -> Result<()> {
        use crate::media::{ImageInput, validate_images};
        let temp = tempdir()?;
        let data = temp.path().join("data");
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let store = Store::open(&data)?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("a", "test", "peer")?;
        let session = store.add_session("a", "one", workspace, &serde_json::json!({}))?;
        let bytes = b"\x89PNG\r\n\x1a\nshared image".to_vec();
        let image = store
            .put_images(&validate_images(&[ImageInput {
                mime_type: "image/png".into(),
                data: BASE64.encode(&bytes),
            }])?)?
            .remove(0);
        store.append_event_with_media(
            Some(session),
            "user",
            &serde_json::json!({}),
            std::slice::from_ref(&image),
        )?;
        let invalid_id = format!("{}.jpg", "b".repeat(64));
        let raw = serde_json::to_vec(&serde_json::json!({"images":[
            {"assetId":image.asset_id,"mimeType":"image/png"},
            {"assetId":invalid_id,"mimeType":"image/png"}]}))?;
        store.db.execute(
            "INSERT INTO legacy_records(file_name,line_number,raw) VALUES('old',1,?1)",
            [raw],
        )?;
        fs::remove_file(data.join("media").join(&image.asset_id))?;
        let missing = store.missing_referenced_media()?;
        assert_eq!(missing.ids, vec![image.asset_id.clone()]);
        assert!(missing.legacy_scan_incomplete);
        store.restore_missing_referenced_media(&image.asset_id, bytes.clone())?;
        assert_eq!(store.read_session_media(session, &image.asset_id)?.1, bytes);
        Ok(())
    }

    #[test]
    fn existing_only_store_does_not_create_a_missing_directory_or_database() -> Result<()> {
        let temp = tempdir()?;
        let absent = temp.path().join("absent");
        assert!(Store::open_existing(&absent).is_err());
        assert!(!absent.exists());
        let empty = temp.path().join("empty");
        fs::create_dir(&empty)?;
        assert!(Store::open_existing(&empty).is_err());
        assert!(!empty.join(DB_NAME).exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn unconfirmed_images_can_be_exported_without_modifying_or_misclassifying_them() -> Result<()> {
        use crate::media::{ImageInput, validate_images};
        use std::os::unix::fs::{PermissionsExt, symlink};

        let temp = tempdir()?;
        let data = temp.path().join("data");
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let store = Store::open(&data)?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("a", "test", "test-peer")?;
        let session = store.add_session("a", "one", workspace, &serde_json::json!({}))?;
        let bytes = |suffix| {
            let mut value = b"\x89PNG\r\n\x1a\nsynthetic".to_vec();
            value.push(suffix);
            value
        };
        let images = (0..4)
            .map(|suffix| {
                validate_images(&[ImageInput {
                    mime_type: "image/png".into(),
                    data: BASE64.encode(bytes(suffix)),
                }])
            })
            .collect::<Result<Vec<_>>>()?;
        let media = images
            .iter()
            .map(|image| store.put_images(image).map(|mut result| result.remove(0)))
            .collect::<Result<Vec<_>>>()?;
        store.append_event_with_media(
            Some(session),
            "user",
            &serde_json::json!({}),
            &media[..1],
        )?;
        store.db.execute("INSERT INTO legacy_records(file_name,line_number,session_id,raw) VALUES('old',1,?1,?2)",
            params![session, serde_json::to_vec(&serde_json::json!({"assetId":media[1].asset_id,"mimeType":"image/png"}))?])?;
        let media_dir = data.join("media");
        fs::remove_file(media_dir.join(&media[2].asset_id))?;
        symlink("outside", media_dir.join(&media[2].asset_id))?;
        fs::set_permissions(
            media_dir.join(&media[3].asset_id),
            fs::Permissions::from_mode(0o644),
        )?;
        fs::write(media_dir.join("unknown-name"), b"untouched")?;

        let result = store.unconfirmed_media()?;
        assert_eq!(result.ids.len(), 3);
        assert!(!result.ids.contains(&media[0].asset_id));
        assert!(result.ids.contains(&media[1].asset_id)); // May still be referenced by legacy data.
        assert!(result.legacy_present);
        assert_eq!(result.unknown_names, 1);
        assert!(!result.names_truncated);
        assert_eq!(
            store.read_unconfirmed_media(&media[1].asset_id)?.1,
            bytes(1)
        );
        assert!(store.read_unconfirmed_media(&media[0].asset_id).is_err());
        assert!(store.read_unconfirmed_media(&media[2].asset_id).is_err());
        assert!(store.read_unconfirmed_media(&media[3].asset_id).is_err());
        assert!(store.read_unconfirmed_media("../outside").is_err());
        let limited = store.unconfirmed_media_limited(1)?;
        assert!(limited.names_truncated);
        store.append_event_with_media(
            Some(session),
            "user",
            &serde_json::json!({}),
            &media[1..2],
        )?;
        assert!(store.read_unconfirmed_media(&media[1].asset_id).is_err());
        assert!(media_dir.join(&media[1].asset_id).exists());
        assert_eq!(fs::read(media_dir.join("unknown-name"))?, b"untouched");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn media_inspection_is_bounded_repeatable_and_read_only() -> Result<()> {
        use crate::media::{ImageInput, validate_images};
        use std::os::unix::fs::{PermissionsExt, symlink};

        let temp = tempdir()?;
        let data = temp.path().join("data");
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let store = Store::open(&data)?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("a", "test", "test-peer")?;
        let one = store.add_session("a", "one", workspace, &serde_json::json!({}))?;
        let two = store.add_session("a", "two", workspace, &serde_json::json!({}))?;
        let mut media = Vec::new();
        for suffix in 0..8 {
            let mut bytes = b"\x89PNG\r\n\x1a\nsynthetic".to_vec();
            bytes.push(suffix);
            let images = validate_images(&[ImageInput {
                mime_type: "image/png".into(),
                data: BASE64.encode(bytes),
            }])?;
            media.push(store.put_images(&images)?.remove(0));
        }
        for image in &media[..7] {
            store.append_event_with_media(
                Some(one),
                "user",
                &serde_json::json!({}),
                std::slice::from_ref(image),
            )?;
        }
        store.append_event_with_media(Some(two), "user", &serde_json::json!({}), &media[..1])?;
        let directory = data.join("media");
        fs::remove_file(directory.join(&media[1].asset_id))?;
        fs::write(directory.join(&media[2].asset_id), b"corrupt")?;
        fs::set_permissions(
            directory.join(&media[3].asset_id),
            fs::Permissions::from_mode(0o644),
        )?;
        fs::remove_file(directory.join(&media[4].asset_id))?;
        symlink("unknown", directory.join(&media[4].asset_id))?;
        store.db.execute(
            "UPDATE media_assets SET size=size+1 WHERE id=?1",
            [&media[5].asset_id],
        )?;
        fs::hard_link(
            directory.join(&media[6].asset_id),
            directory.join("hardlink"),
        )?;
        #[cfg(target_os = "linux")]
        let unknown = {
            use std::os::unix::ffi::OsStringExt;
            std::ffi::OsString::from_vec(vec![0xff])
        };
        #[cfg(not(target_os = "linux"))]
        let unknown = std::ffi::OsString::from("unrecognized");
        fs::write(directory.join(&unknown), b"untouched")?;
        store.db.execute("INSERT INTO legacy_records(file_name,line_number,session_id,raw) VALUES('old',1,?1,x'01')", [one])?;
        let legacy = serde_json::json!({"nested": [
            {"assetId":media[0].asset_id,"mimeType":"image/png"},
            {"assetId":media[0].asset_id,"mimeType":"image/png"},
            {"assetId":media[0].asset_id,"mimeType":"image/jpeg"},
            {"assetId":media[1].asset_id,"mimeType":"image/png"},
            {"assetId":media[2].asset_id,"mimeType":"image/png"},
            {"assetId":"invalid","mimeType":"image/png"}
        ]});
        store.db.execute(
            "INSERT INTO legacy_records(file_name,line_number,session_id,raw) VALUES('old',2,?1,?2)",
            params![one, serde_json::to_vec(&legacy)?],
        )?;
        let before: i64 =
            store
                .db
                .query_row("SELECT count(*) FROM media_event_refs", [], |row| {
                    row.get(0)
                })?;

        let audit = store.inspect_media_limited(100, 100, 1024 * 1024)?;
        assert_eq!(
            (
                audit.referenced_checked,
                audit.valid,
                audit.missing,
                audit.invalid_or_unavailable,
                audit.metadata_mismatch
            ),
            (7, 1, 1, 4, 1)
        );
        assert_eq!(
            (
                audit.unconfirmed_names,
                audit.unknown_names,
                audit.legacy_present
            ),
            (1, 2, true)
        );
        assert_eq!(
            (
                audit.legacy_records_scanned,
                audit.legacy_records_invalid,
                audit.legacy_references_checked,
                audit.legacy_valid,
                audit.legacy_missing,
                audit.legacy_invalid_or_unavailable,
                audit.legacy_metadata_mismatch,
                audit.legacy_scan_truncated,
            ),
            (2, 1, 5, 1, 1, 2, 1, false)
        );
        let again = store.inspect_media_limited(100, 100, 1024 * 1024)?;
        assert_eq!((again.unconfirmed_names, again.unknown_names), (1, 2));
        let limited = store.inspect_media_limited(1, 1, 1024 * 1024)?;
        assert!(limited.referenced_truncated && limited.names_truncated);
        let limited = store.inspect_media_limited(100, 100, 0)?;
        assert!(limited.byte_budget_exceeded);
        store.db.execute(
            "WITH RECURSIVE numbers(n) AS (
                SELECT 3 UNION ALL SELECT n+1 FROM numbers WHERE n<1001
             ) INSERT INTO legacy_records(file_name,line_number,session_id,raw)
               SELECT 'old',n,?1,x'01' FROM numbers",
            [one],
        )?;
        let limited = store.inspect_media_limited(100, 100, 1024 * 1024)?;
        assert_eq!(limited.legacy_records_scanned, 1000);
        assert!(limited.legacy_scan_truncated);
        store.db.execute(
            "DELETE FROM legacy_records WHERE file_name='old' AND line_number>=3",
            [],
        )?;
        let many: Vec<Value> = (0..2001)
            .map(|n| serde_json::json!({"assetId":format!("{n:064x}.png"),"mimeType":"image/png"}))
            .collect();
        store.db.execute(
            "INSERT INTO legacy_records(file_name,line_number,session_id,raw) VALUES('old',3,?1,?2)",
            params![one, serde_json::to_vec(&many)?],
        )?;
        let limited = store.inspect_media_limited(100, 100, 1024 * 1024)?;
        assert!(limited.legacy_scan_truncated);
        assert_eq!(limited.legacy_references_checked, 2000);
        store.db.execute(
            "DELETE FROM legacy_records WHERE file_name='old' AND line_number=3",
            [],
        )?;
        store.db.execute(
            "INSERT INTO legacy_records(file_name,line_number,session_id,raw) VALUES('old',3,?1,zeroblob(8388609))",
            [one],
        )?;
        let limited = store.inspect_media_limited(100, 100, 1024 * 1024)?;
        assert!(limited.legacy_scan_truncated);
        assert_eq!(limited.legacy_records_scanned, 2);
        assert_eq!(
            before,
            store
                .db
                .query_row("SELECT count(*) FROM media_event_refs", [], |row| row
                    .get::<_, i64>(0))?
        );
        assert_eq!(fs::read(directory.join(&unknown))?, b"untouched");
        assert!(
            fs::symlink_metadata(directory.join(&media[4].asset_id))?
                .file_type()
                .is_symlink()
        );
        Ok(())
    }

    #[test]
    fn legacy_deletion_rejects_excessive_record_names_and_counts() -> Result<()> {
        let temp = tempdir()?;
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let store = Store::open(&temp.path().join("data"))?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("legacy-copilot", "copilot", "test-peer")?;
        let session =
            store.add_session("legacy-copilot", "one", workspace, &serde_json::json!({}))?;
        let entry = serde_json::json!({"sessionId":"one"});
        let index = serde_json::json!({"version":1,"workspaces":[],"sessions":[entry]});
        store.db.execute(
            "INSERT INTO legacy_index(id,raw) VALUES(1,?1)",
            [serde_json::to_vec(&index)?],
        )?;
        store.db.execute(
            "INSERT INTO legacy_entries(section,position,payload) VALUES('sessions',0,?1)",
            [serde_json::to_string(&entry)?],
        )?;
        store.db.execute(
            "INSERT INTO legacy_records(file_name,line_number,session_id,raw) VALUES('old.jsonl',1,?1,x'01')",
            [session],
        )?;
        let preview = store.preview_session_deletion(session, "legacy-copilot", "one")?;
        store.db.execute(
            "UPDATE legacy_records SET file_name=?1 WHERE session_id=?2",
            params!["é".repeat(513), session],
        )?;
        assert!(
            store
                .preview_session_deletion(session, "legacy-copilot", "one")
                .is_err()
        );
        assert!(store.delete_local_session(&preview).is_err());
        assert!(store.session(session).is_ok());
        store.db.execute(
            "UPDATE legacy_records SET file_name='old.jsonl' WHERE session_id=?1",
            [session],
        )?;
        store.db.execute(
            "WITH RECURSIVE numbers(n) AS (
                SELECT 2 UNION ALL SELECT n+1 FROM numbers WHERE n<100001
             ) INSERT INTO legacy_records(file_name,line_number,session_id,raw)
               SELECT 'old.jsonl',n,?1,x'' FROM numbers",
            [session],
        )?;
        assert!(
            store
                .preview_session_deletion(session, "legacy-copilot", "one")
                .is_err()
        );
        assert!(store.delete_local_session(&preview).is_err());
        assert_eq!(
            store.db.query_row(
                "SELECT count(*) FROM legacy_records WHERE session_id=?1",
                [session],
                |row| row.get::<_, i64>(0)
            )?,
            100_001
        );
        assert!(store.session(session).is_ok());
        store.db.execute(
            "DELETE FROM legacy_records WHERE session_id=?1 AND line_number=100001",
            [session],
        )?;
        let boundary = store.preview_session_deletion(session, "legacy-copilot", "one")?;
        assert_eq!(boundary.legacy_record_count, 100_000);
        store.db.execute(
            "INSERT INTO legacy_records(file_name,line_number,session_id,raw) VALUES('old.jsonl',100001,?1,x'')",
            [session],
        )?;
        assert!(store.delete_local_session(&boundary).is_err());
        assert!(store.session(session).is_ok());
        Ok(())
    }

    #[test]
    fn session_deletion_checks_snapshot_and_preserves_other_data() -> Result<()> {
        let temp = tempdir()?;
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        fs::write(project.join("a.txt"), "saved file")?;
        let data = temp.path().join("data");
        let store = Store::open(&data)?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("agent", "copilot", "test-peer")?;
        let first = store.add_session(
            "agent",
            "first",
            workspace,
            &serde_json::json!({"title":"first"}),
        )?;
        let second = store.add_session(
            "agent",
            "second",
            workspace,
            &serde_json::json!({"title":"second"}),
        )?;
        store.append_event(
            Some(first),
            "turn_end",
            &serde_json::json!({"bootId":"test","seq":1,"data":{"stopReason":"end_turn"}}),
        )?;
        store.append_event(Some(second), "user", &serde_json::json!({"text":"other"}))?;
        let draft = store.save_file_draft(DraftWrite {
            session_id: first,
            workspace_id: workspace,
            relative_path: "a.txt",
            text: "first draft",
            base_version: None,
            expected_revision: None,
        })?;
        store.save_file_draft(DraftWrite {
            session_id: second,
            workspace_id: workspace,
            relative_path: "b.txt",
            text: "other draft",
            base_version: None,
            expected_revision: None,
        })?;
        let old = store.preview_session_deletion(first, "agent", "first")?;
        assert_eq!(
            (old.event_count, old.draft_count, old.notification_count),
            (1, 1, 1)
        );
        store.save_file_draft(DraftWrite {
            session_id: first,
            workspace_id: workspace,
            relative_path: "a.txt",
            text: "new draft",
            base_version: None,
            expected_revision: Some(draft.revision),
        })?;
        assert!(store.delete_local_session(&old).is_err());
        assert_eq!(store.session(first)?.agent_session_id, "first");
        assert!(
            store
                .preview_session_deletion(second, "agent", "first")
                .is_err()
        );
        let current = store.preview_session_deletion(first, "agent", "first")?;
        store.delete_local_session(&current)?;
        assert!(store.session(first).is_err());
        assert_eq!(store.session(second)?.agent_session_id, "second");
        assert_eq!(
            store.file_draft(second, workspace, "b.txt")?.unwrap().text,
            "other draft"
        );
        assert_eq!(fs::read_to_string(project.join("a.txt"))?, "saved file");
        assert!(store.notifications(None, 20)?.notifications.is_empty());
        assert!(
            store
                .add_session("agent", "first", workspace, &serde_json::json!({}))
                .is_err()
        );
        drop(store);
        let reopened = Store::open(&data)?;
        assert_eq!(reopened.list_sessions()?.len(), 1);
        assert!(
            reopened
                .add_session("agent", "first", workspace, &serde_json::json!({}))
                .is_err()
        );
        reopened.db.execute(
            "INSERT INTO legacy_index(id,raw) VALUES(1,?1)",
            [b"{}".as_slice()],
        )?;
        let err = reopened
            .preview_session_deletion(second, "agent", "second")
            .unwrap_err();
        assert!(matches!(
            err.downcast_ref::<SessionDeletionError>(),
            Some(SessionDeletionError::LegacyUnsupported)
        ));
        assert_eq!(reopened.session(second)?.agent_session_id, "second");
        Ok(())
    }

    #[test]
    fn last_turn_event_keeps_an_interrupted_request_indeterminate() -> Result<()> {
        let temp = tempdir()?;
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let store = Store::open(&temp.path().join("data"))?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("a", "test", "test-peer")?;
        let session = store.add_session("a", "one", workspace, &serde_json::json!({}))?;
        store.append_event(Some(session), "user", &serde_json::json!({"turn":"one"}))?;
        assert_eq!(store.last_turn_event(session)?.unwrap().0, "user");
        store.append_event(
            Some(session),
            "turn_end",
            &serde_json::json!({"turn":"one","data":{"stopReason":"cancelled"}}),
        )?;
        store.append_event(
            Some(session),
            "connection_closed",
            &serde_json::json!({"turn":null}),
        )?;
        let (kind, event) = store.last_turn_event(session)?.unwrap();
        assert_eq!(kind, "turn_end");
        assert_eq!(event["data"]["stopReason"], "cancelled");
        store.append_event(Some(session), "user", &serde_json::json!({"turn":"two"}))?;
        store.append_event(
            Some(session),
            "connection_closed",
            &serde_json::json!({"turn":"two"}),
        )?;
        assert_eq!(
            store.last_turn_event(session)?.unwrap().0,
            "connection_closed"
        );
        Ok(())
    }

    #[test]
    fn imported_turn_outcome_uses_complete_records_and_yields_to_new_events() -> Result<()> {
        let temp = tempdir()?;
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let store = Store::open(&temp.path().join("data"))?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("legacy", "copilot", "test-peer")?;
        let session = store.add_session("legacy", "one", workspace, &json!({}))?;
        let insert = |line: i64, value: &Value, newline: bool| -> Result<()> {
            let text = serde_json::to_string(value)?;
            let raw = if newline {
                format!("{text}\n")
            } else {
                text.clone()
            };
            store.db.execute(
                "INSERT INTO legacy_records(file_name,line_number,session_id,raw,parsed_json) VALUES ('one.jsonl',?1,?2,?3,?4)",
                params![line, session, raw.as_bytes(), text],
            )?;
            Ok(())
        };
        insert(
            1,
            &json!({"type":"user","sessionId":"one","turn":"t"}),
            true,
        )?;
        insert(
            2,
            &json!({"type":"turn_end","sessionId":"one","turn":"t","data":{"stopReason":"end_turn"}}),
            true,
        )?;
        insert(
            3,
            &json!({"type":"session_opened","sessionId":"one","turn":null}),
            true,
        )?;
        let (kind, event) = store.last_turn_event(session)?.unwrap();
        assert_eq!(kind, "turn_end");
        assert_eq!(event["data"]["stopReason"], "end_turn");

        insert(
            4,
            &json!({"type":"permission_result","sessionId":"one","turn":"t"}),
            true,
        )?;
        assert_eq!(store.last_turn_event(session)?.unwrap().0, "turn_end");
        store.db.execute(
            "DELETE FROM legacy_records WHERE session_id=?1 AND line_number=4",
            [session],
        )?;
        insert(
            4,
            &json!({"type":"permission_result","sessionId":"one","turn":"another"}),
            true,
        )?;
        assert!(store.last_turn_event(session)?.is_none());
        store.db.execute(
            "DELETE FROM legacy_records WHERE session_id=?1 AND line_number=4",
            [session],
        )?;
        insert(
            4,
            &json!({"type":"user","sessionId":"one","turn":"replay","replay":true}),
            true,
        )?;
        assert_eq!(store.last_turn_event(session)?.unwrap().0, "turn_end");
        store.db.execute(
            "DELETE FROM legacy_records WHERE session_id=?1 AND line_number=4",
            [session],
        )?;
        insert(
            4,
            &json!({"type":"future_event","sessionId":"one","turn":null}),
            true,
        )?;
        assert!(store.last_turn_event(session)?.is_none());
        store.db.execute(
            "DELETE FROM legacy_records WHERE session_id=?1 AND line_number=4",
            [session],
        )?;

        // A later unreadable, partial, or mismatched line cannot prove the old
        // completion remains the most recent turn.
        store.db.execute("INSERT INTO legacy_records(file_name,line_number,session_id,raw,parsed_json) VALUES ('one.jsonl',4,?1,x'ff0a',NULL)", [session])?;
        assert!(store.last_turn_event(session)?.is_none());
        store.db.execute(
            "DELETE FROM legacy_records WHERE session_id=?1 AND line_number=4",
            [session],
        )?;
        insert(
            4,
            &json!({"type":"user","sessionId":"one","turn":"next"}),
            false,
        )?;
        assert!(store.last_turn_event(session)?.is_none());
        store.db.execute(
            "DELETE FROM legacy_records WHERE session_id=?1 AND line_number=4",
            [session],
        )?;
        insert(
            4,
            &json!({"type":"user","sessionId":"another","turn":"next"}),
            true,
        )?;
        assert!(store.last_turn_event(session)?.is_none());
        store.db.execute(
            "DELETE FROM legacy_records WHERE session_id=?1 AND line_number=4",
            [session],
        )?;
        insert(
            4,
            &json!({"type":"user","sessionId":"one","turn":"next"}),
            true,
        )?;
        assert_eq!(store.last_turn_event(session)?.unwrap().0, "user");

        // A later native event is authoritative, regardless of legacy status.
        store.append_event(
            Some(session),
            "turn_end",
            &json!({"data":{"stopReason":"cancelled"}}),
        )?;
        assert_eq!(
            store.last_turn_event(session)?.unwrap().1["data"]["stopReason"],
            "cancelled"
        );
        Ok(())
    }

    #[test]
    fn persists_workspace_session_and_ordered_events() -> Result<()> {
        let temp = tempdir()?;
        let data = temp.path().join("data");
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let db = Store::open(&data)?;
        let workspace = db.add_workspace(&project)?;
        assert_eq!(db.add_workspace(&project)?, workspace);
        db.upsert_agent("copilot", "copilot", "/usr/bin/copilot")?;
        assert!(
            db.upsert_agent("copilot", "other", "/usr/bin/copilot")
                .is_err()
        );
        assert!(
            db.upsert_agent("copilot", "copilot", "/another/copilot")
                .is_err()
        );
        let session = db.add_session(
            "copilot",
            "session-1",
            workspace,
            &serde_json::json!({"title":"test"}),
        )?;
        let first = db.append_event(
            Some(session),
            "user",
            &serde_json::json!({"text":"こんにちは"}),
        )?;
        let second =
            db.append_event(Some(session), "response", &serde_json::json!({"text":"ok"}))?;
        assert!(second > first);
        assert_eq!(
            db.event_payload(first)?,
            Some(serde_json::json!({"text":"こんにちは"}))
        );
        assert!(
            db.append_event(Some(999), "bad", &serde_json::json!({}))
                .is_err()
        );
        drop(db);
        let reopened = Store::open(&data)?;
        assert_eq!(reopened.list_workspaces()?.len(), 1);
        assert_eq!(
            reopened.event_payload(second)?,
            Some(serde_json::json!({"text":"ok"}))
        );
        Ok(())
    }

    #[test]
    fn history_pages_isolate_sessions_and_mark_oversized_records() -> Result<()> {
        let temp = tempdir()?;
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let store = Store::open(&temp.path().join("data"))?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("a", "test", "test-peer")?;
        let session = store.add_session("a", "one", workspace, &serde_json::json!({}))?;
        let other = store.add_session("a", "two", workspace, &serde_json::json!({}))?;
        store.append_event(Some(session), "user", &serde_json::json!({"n":1}))?;
        store.append_event(Some(other), "user", &serde_json::json!({"secret":"other"}))?;
        store.append_event(
            Some(session),
            "update",
            &serde_json::json!({"large":"x".repeat(MAX_HISTORY_RECORD_BYTES as usize)}),
        )?;
        store.append_event(Some(session), "update", &serde_json::json!({"n":3}))?;
        let first = store.history_page(session, None, 2)?;
        assert_eq!(first.records.len(), 2);
        assert!(first.records[0].omitted_bytes.is_some());
        assert!(first.records[0].payload.is_none());
        assert_eq!(first.records[1].payload.as_ref().unwrap()["n"], 3);
        let second = store.history_page(session, first.next_before.as_ref(), 2)?;
        assert_eq!(second.records.len(), 1);
        assert_eq!(second.records[0].payload.as_ref().unwrap()["n"], 1);
        assert!(second.next_before.is_none());
        assert!(store.history_page(9999, None, 10).is_err());
        assert!(store.history_page(session, None, 101).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn session_media_references_are_transactional_and_isolated() -> Result<()> {
        use crate::media::{ImageInput, validate_images};

        let temp = tempdir()?;
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let store = Store::open(&temp.path().join("data"))?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("a", "test", "test-peer")?;
        let one = store.add_session("a", "one", workspace, &serde_json::json!({}))?;
        let two = store.add_session("a", "two", workspace, &serde_json::json!({}))?;
        let input = ImageInput {
            mime_type: "image/png".into(),
            data: BASE64.encode(b"\x89PNG\r\n\x1a\nsynthetic"),
        };
        let images = validate_images(&[input])?;
        let media = store.put_images(&images)?;
        let payload = serde_json::json!({"type":"user","data":{"images":media}});
        let cursor = store.append_event_with_media(Some(one), "user", &payload, &media)?;
        assert!(store.read_session_media(two, &media[0].asset_id).is_err());
        assert_eq!(
            store.read_session_media(one, &media[0].asset_id)?.1,
            b"\x89PNG\r\n\x1a\nsynthetic"
        );
        assert!(
            !store
                .event_payload(cursor)?
                .unwrap()
                .to_string()
                .contains("synthetic")
        );
        let mut wrong = media[0].clone();
        wrong.size += 1;
        assert!(
            store
                .append_event_with_media(Some(two), "user", &payload, &[wrong])
                .is_err()
        );
        assert!(store.history_page(two, None, 10)?.records.is_empty());
        let stale = store.preview_session_deletion(one, "a", "one")?;
        store.append_event_with_media(Some(two), "user", &payload, &media)?;
        assert!(store.delete_local_session(&stale).is_err());
        let preview = store.preview_session_deletion(one, "a", "one")?;
        assert_eq!((preview.media_count, preview.unshared_media_count), (1, 0));
        assert_eq!(
            store.delete_local_session(&preview)?.pending_media_cleanup,
            Some(0)
        );
        assert!(store.read_session_media(one, &media[0].asset_id).is_err());
        assert!(store.read_session_media(two, &media[0].asset_id).is_ok());
        let preview = store.preview_session_deletion(two, "a", "two")?;
        assert_eq!((preview.media_count, preview.unshared_media_count), (1, 1));
        assert_eq!(
            store.delete_local_session(&preview)?.pending_media_cleanup,
            Some(0)
        );
        assert!(
            !temp
                .path()
                .join("data/media")
                .join(&media[0].asset_id)
                .exists()
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn failed_media_deletion_remains_queued_and_recovers_after_restart() -> Result<()> {
        use crate::media::{ImageInput, validate_images};
        use std::os::unix::fs::PermissionsExt;
        let temp = tempdir()?;
        let data = temp.path().join("data");
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let store = Store::open(&data)?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("a", "test", "test-peer")?;
        let session = store.add_session("a", "one", workspace, &serde_json::json!({}))?;
        let image = ImageInput {
            mime_type: "image/png".into(),
            data: BASE64.encode(b"\x89PNG\r\n\x1a\nsynthetic"),
        };
        let media = store.put_images(&validate_images(&[image])?)?;
        store.append_event_with_media(
            Some(session),
            "user",
            &serde_json::json!({"type":"user","images":media}),
            &media,
        )?;
        let path = data.join("media").join(&media[0].asset_id);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        let preview = store.preview_session_deletion(session, "a", "one")?;
        assert_eq!(
            store.delete_local_session(&preview)?.pending_media_cleanup,
            Some(1)
        );
        assert!(path.exists());
        assert_eq!(store.pending_media_deletions()?, 1);
        drop(store);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        let reopened = Store::open(&data)?;
        assert_eq!(reopened.pending_media_deletions()?, 0);
        assert!(!path.exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn media_cleanup_recovers_if_file_was_unlinked_before_database_commit() -> Result<()> {
        use crate::media::{ImageInput, validate_images};
        let temp = tempdir()?;
        let data = temp.path().join("data");
        let store = Store::open(&data)?;
        let image = ImageInput {
            mime_type: "image/png".into(),
            data: BASE64.encode(b"\x89PNG\r\n\x1a\nfixture"),
        };
        let media = store.put_images(&validate_images(&[image])?)?;
        store.db.execute(
            "INSERT INTO media_assets(id,mime_type,size) VALUES(?1,?2,?3)",
            params![media[0].asset_id, media[0].mime_type, media[0].size as i64],
        )?;
        store.db.execute(
            "INSERT INTO media_deletion_queue(asset_id) VALUES(?1)",
            [&media[0].asset_id],
        )?;
        store.media.remove(&media[0].asset_id)?;
        drop(store);
        let reopened = Store::open(&data)?;
        assert_eq!(reopened.pending_media_deletions()?, 0);
        assert!(!reopened.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM media_assets WHERE id=?1)",
            [&media[0].asset_id],
            |row| row.get::<_, bool>(0)
        )?);
        Ok(())
    }

    #[test]
    fn unfinished_agent_deletion_survives_restart_without_a_second_attempt() -> Result<()> {
        let temp = tempdir()?;
        let data = temp.path().join("data");
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let store = Store::open(&data)?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("a", "test", "test-peer")?;
        let row = store.add_session("a", "one", workspace, &serde_json::json!({}))?;
        let attempt = Uuid::new_v4().to_string();
        store.begin_agent_session_deletion(row, "a", "one", &attempt)?;
        drop(store);
        let reopened = Store::open(&data)?;
        assert_eq!(
            reopened.session(row)?.metadata["_acpLocalAgentDeletion"]["status"],
            "pending"
        );
        assert!(
            reopened
                .begin_agent_session_deletion(row, "a", "one", &Uuid::new_v4().to_string())
                .is_err()
        );
        assert_eq!(reopened.history_page(row, None, 10)?.records.len(), 1);
        assert!(
            reopened
                .acknowledge_agent_deletion_unknown(row, "a", "one", &Uuid::new_v4().to_string())
                .is_err()
        );
        reopened.acknowledge_agent_deletion_unknown(row, "a", "one", &attempt)?;
        assert_eq!(
            reopened.session(row)?.metadata["_acpLocalAgentDeletion"]["status"],
            "reviewed_unknown"
        );
        let next = Uuid::new_v4().to_string();
        reopened.begin_agent_session_deletion(row, "a", "one", &next)?;
        assert!(
            reopened
                .finish_agent_session_deletion(row, "a", "one", &attempt, true)
                .is_err()
        );
        assert_eq!(
            reopened.session(row)?.metadata["_acpLocalAgentDeletion"]["attemptId"],
            next
        );
        Ok(())
    }

    #[test]
    fn raw_history_record_export_keeps_original_bytes_and_limits_scope() -> Result<()> {
        let temp = tempdir()?;
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let store = Store::open(&temp.path().join("data"))?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("test", "test", "fake")?;
        let one = store.add_session("test", "one", workspace, &serde_json::json!({}))?;
        let two = store.add_session("test", "two", workspace, &serde_json::json!({}))?;
        let original = b"\xffpartial\0\n";
        store.db.execute("INSERT INTO legacy_records(file_name,line_number,session_id,raw) VALUES('one.jsonl',1,?1,?2)", params![one, original.as_slice()])?;
        let legacy = HistoryCursor {
            source: HistorySource::Legacy,
            position: store.db.last_insert_rowid(),
        };
        assert_eq!(store.export_raw_history_record(one, &legacy)?, original);
        assert!(store.export_raw_history_record(two, &legacy).is_err());
        let text = "x".repeat(16 * 1024 * 1024 - 200);
        let cursor = store.append_event(
            Some(one),
            "user",
            &serde_json::json!({"type":"user","data":text}),
        )?;
        store.append_event(
            Some(one),
            "user",
            &serde_json::json!({"data":"x".repeat(4096)}),
        )?;
        let event = HistoryCursor {
            source: HistorySource::Event,
            position: cursor,
        };
        let raw = store.export_raw_history_record(one, &event)?;
        assert_eq!(
            serde_json::from_slice::<Value>(&raw)?["data"]
                .as_str()
                .unwrap()
                .len(),
            16 * 1024 * 1024 - 200
        );
        assert!(store.export_history_jsonl(one).is_err());
        assert!(store.export_raw_history_record(two, &event).is_err());
        assert!(
            store
                .export_raw_history_record(
                    one,
                    &HistoryCursor {
                        source: HistorySource::Event,
                        position: 0
                    }
                )
                .is_err()
        );
        store.db.execute("INSERT INTO legacy_records(file_name,line_number,session_id,raw) VALUES('huge.jsonl',1,?1,zeroblob(67108865))", [one])?;
        let too_large = HistoryCursor {
            source: HistorySource::Legacy,
            position: store.db.last_insert_rowid(),
        };
        assert!(
            store
                .export_raw_history_record(one, &too_large)
                .unwrap_err()
                .downcast_ref::<ExportLimit>()
                .is_some()
        );
        assert_eq!(store.export_raw_history_record(one, &legacy)?, original);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn staged_history_export_handles_large_scoped_snapshots_and_removes_temporary_names()
    -> Result<()> {
        use std::io::{BufRead, BufReader};
        use std::os::unix::fs::MetadataExt;

        let temp = tempdir()?;
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let data = temp.path().join("data");
        let store = Store::open(&data)?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("test", "test", "fake")?;
        let one = store.add_session("test", "one", workspace, &serde_json::json!({}))?;
        let other = store.add_session("test", "other", workspace, &serde_json::json!({}))?;
        let invalid = b"\xffpartial";
        store.db.execute("INSERT INTO legacy_records(file_name,line_number,session_id,raw) VALUES('old',1,?1,?2)", params![one, invalid.as_slice()])?;
        for byte in ["x", "y"] {
            store.append_event(
                Some(one),
                "user",
                &serde_json::json!({"data":byte.repeat(9 * 1024 * 1024)}),
            )?;
        }
        store.append_event(
            Some(other),
            "user",
            &serde_json::json!({"data":"other-secret"}),
        )?;
        assert!(store.export_history_jsonl(one).is_err());
        let prepared = store.prepare_history_export(Some(one))?;
        assert!(prepared.length > 18 * 1024 * 1024);
        assert_eq!(prepared.file.metadata()?.nlink(), 0);
        assert!(!fs::read_dir(&data)?.any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".history-export-")
        }));
        // Changes made after preparation cannot enter this already-complete snapshot.
        store.append_event(
            Some(one),
            "user",
            &serde_json::json!({"data":"after-preparation"}),
        )?;
        let mut reader = BufReader::new(prepared.file);
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let manifest: Value = serde_json::from_str(&line)?;
        assert_eq!(manifest["sessions"].as_array().unwrap().len(), 1);
        line.clear();
        reader.read_line(&mut line)?;
        let legacy: Value = serde_json::from_str(&line)?;
        assert_eq!(
            BASE64.decode(legacy["rawBase64"].as_str().unwrap())?,
            invalid
        );
        for byte in ["x", "y"] {
            line.clear();
            reader.read_line(&mut line)?;
            let event: Value = serde_json::from_str(&line)?;
            let raw: Value = serde_json::from_str(event["raw"].as_str().unwrap())?;
            assert_eq!(raw["data"].as_str().unwrap().len(), 9 * 1024 * 1024);
            assert!(raw["data"].as_str().unwrap().starts_with(byte));
            assert!(!line.contains("other-secret"));
        }
        line.clear();
        assert_eq!(reader.read_line(&mut line)?, 0);

        // A migrated legacy line can be larger than a new event. It still
        // belongs in the whole-history archive, even if it is not UTF-8.
        store.db.execute("INSERT INTO legacy_records(file_name,line_number,session_id,raw) VALUES('large-legacy',1,?1,CAST(zeroblob(17825791) || x'ff' AS BLOB))", [one])?;
        let with_large_legacy = store.prepare_history_export(Some(one))?;
        assert!(with_large_legacy.length > 40 * 1024 * 1024);
        let mut large_reader = BufReader::new(with_large_legacy.file);
        let mut large_line = String::new();
        large_reader.read_line(&mut large_line)?; // manifest
        large_line.clear();
        large_reader.read_line(&mut large_line)?;
        let large_record: Value = serde_json::from_str(&large_line)?;
        assert_eq!(large_record["fileName"], "large-legacy");
        let restored = BASE64.decode(large_record["rawBase64"].as_str().unwrap())?;
        assert_eq!(restored.len(), 17 * 1024 * 1024);
        assert!(restored[..restored.len() - 1].iter().all(|byte| *byte == 0));
        assert_eq!(restored.last(), Some(&0xff));
        drop((large_reader, large_line, large_record, restored));
        store.db.execute(
            "DELETE FROM legacy_records WHERE file_name='large-legacy'",
            [],
        )?;
        // The oversized row is rejected before it is read or any response is published.
        store.db.execute("INSERT INTO legacy_records(file_name,line_number,session_id,raw) VALUES('oversized',1,?1,zeroblob(33554433))", [one])?;
        assert!(
            store
                .prepare_history_export(Some(one))
                .err()
                .unwrap()
                .downcast_ref::<ExportLimit>()
                .is_some()
        );
        assert!(!fs::read_dir(&data)?.any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".history-export-")
        }));
        assert!(store.prepare_history_export(Some(other)).is_ok());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn history_export_distinguishes_output_limit_from_storage_failure() -> Result<()> {
        struct Failure {
            written: usize,
            capacity: usize,
        }
        impl Write for Failure {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                if self.written == self.capacity {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::StorageFull,
                        "synthetic full disk",
                    ));
                }
                let count = data.len().min(self.capacity - self.written);
                self.written += count;
                Ok(count)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let temp = tempdir()?;
        let store = Store::open(&temp.path().join("data"))?;
        let mut simulated_disk = Failure {
            written: 0,
            capacity: 128,
        };
        let failure = store
            .export_history_jsonl_scope(None, &mut simulated_disk, SMALL_HISTORY_EXPORT)
            .unwrap_err();
        assert_eq!(simulated_disk.written, simulated_disk.capacity);
        assert!(failure.downcast_ref::<ExportLimit>().is_none());
        // A failed partial serialization must not damage the source or keep a
        // transaction open; a later independent export can still succeed.
        assert!(store.export_all_history_jsonl()?.ends_with(b"\n"));
        let mut limit = SMALL_HISTORY_EXPORT;
        limit.output_bytes = 4;
        let failure = store
            .export_history_jsonl_scope(None, &mut Vec::new(), limit)
            .unwrap_err();
        assert!(failure.downcast_ref::<ExportLimit>().is_some());
        Ok(())
    }

    #[test]
    fn export_keeps_invalid_legacy_bytes_and_isolates_sessions() -> Result<()> {
        let temp = tempdir()?;
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let store = Store::open(&temp.path().join("data"))?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("test", "test", "fake")?;
        let session = store.add_session("test", "one", workspace, &serde_json::json!({}))?;
        let other = store.add_session("test", "two", workspace, &serde_json::json!({}))?;
        let raw = b"\xff\0\n";
        store.db.execute("INSERT INTO legacy_records(file_name,line_number,session_id,raw,parsed_json) VALUES('one.jsonl',1,?1,?2,NULL)", params![session,raw.as_slice()])?;
        store.append_event(
            Some(session),
            "user",
            &serde_json::json!({"type":"user","data":"mine"}),
        )?;
        store.append_event(
            Some(other),
            "user",
            &serde_json::json!({"type":"user","data":"other-secret"}),
        )?;
        let bytes = store.export_history_jsonl(session)?;
        let text = std::str::from_utf8(&bytes)?;
        assert!(!text.contains("other-secret"));
        let rows: Vec<Value> = text
            .lines()
            .map(serde_json::from_str)
            .collect::<serde_json::Result<_>>()?;
        assert_eq!(rows[0]["source"], "manifest");
        assert_eq!(rows[0]["format"], "acp-local-ide-rust-history");
        assert_eq!(rows[0]["schemaVersion"], 2);
        assert_eq!(rows[1]["encoding"], "base64");
        assert_eq!(BASE64.decode(rows[1]["rawBase64"].as_str().unwrap())?, raw);
        assert!(rows[2]["raw"].as_str().unwrap().contains("mine"));
        assert!(store.export_history_jsonl(999).is_err());
        Ok(())
    }

    #[test]
    fn all_history_export_preserves_unassociated_records_and_profile_identity() -> Result<()> {
        let temp = tempdir()?;
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let store = Store::open(&temp.path().join("data"))?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("a", "test", "fake")?;
        store.upsert_agent("b", "test", "fake")?;
        let one = store.add_session("a", "same", workspace, &serde_json::json!({}))?;
        let two = store.add_session("b", "same", workspace, &serde_json::json!({}))?;
        store.append_event(Some(one), "user", &serde_json::json!({"data":"first"}))?;
        store.append_event(Some(two), "user", &serde_json::json!({"data":"second"}))?;
        store.append_event(None, "system", &serde_json::json!({"data":"unassociated"}))?;
        store.db.execute("INSERT INTO legacy_records(file_name,line_number,session_id,raw) VALUES('orphan.jsonl',7,NULL,?1)", [b"\xffpartial".as_slice()])?;
        let bytes = store.export_all_history_jsonl()?;
        let lines: Vec<Value> = std::str::from_utf8(&bytes)?
            .lines()
            .map(serde_json::from_str)
            .collect::<serde_json::Result<_>>()?;
        assert_eq!(lines[0]["sessions"].as_array().unwrap().len(), 2);
        let orphan = lines
            .iter()
            .find(|line| line["source"] == "legacy-client")
            .unwrap();
        assert!(orphan["rowId"].is_null());
        assert_eq!(orphan["fileName"], "orphan.jsonl");
        assert_eq!(orphan["lineNumber"], 7);
        assert_eq!(
            BASE64.decode(orphan["rawBase64"].as_str().unwrap())?,
            b"\xffpartial"
        );
        let clients: Vec<_> = lines
            .iter()
            .filter(|line| line["source"] == "client")
            .collect();
        assert_eq!(clients.len(), 3);
        assert_eq!(
            (
                clients[0]["rowId"].as_i64(),
                clients[0]["agentProfileId"].as_str(),
                clients[0]["sessionId"].as_str()
            ),
            (Some(one), Some("a"), Some("same"))
        );
        assert_eq!(
            (
                clients[1]["rowId"].as_i64(),
                clients[1]["agentProfileId"].as_str(),
                clients[1]["sessionId"].as_str()
            ),
            (Some(two), Some("b"), Some("same"))
        );
        assert!(clients[2]["rowId"].is_null());
        let single = store.export_history_jsonl(one)?;
        let single: Vec<Value> = std::str::from_utf8(&single)?
            .lines()
            .map(serde_json::from_str)
            .collect::<serde_json::Result<_>>()?;
        assert!(!single.iter().any(|line| line["source"] == "legacy-client"));
        assert_eq!(
            single
                .iter()
                .filter(|line| line["source"] == "client")
                .count(),
            1
        );
        store.append_event(
            Some(two),
            "user",
            &serde_json::json!({"large":"x".repeat(9 * 1024 * 1024)}),
        )?;
        store.append_event(
            Some(two),
            "user",
            &serde_json::json!({"large":"y".repeat(9 * 1024 * 1024)}),
        )?;
        assert!(store.export_all_history_jsonl().is_err());
        assert!(store.export_history_jsonl(one).is_ok());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn export_preserves_ambiguous_legacy_references_without_other_session_images() -> Result<()> {
        use crate::media::{ImageInput, validate_images};
        let temp = tempdir()?;
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let store = Store::open(&temp.path().join("data"))?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("a", "test", "fake")?;
        let one = store.add_session("a", "one", workspace, &serde_json::json!({}))?;
        let two = store.add_session("a", "two", workspace, &serde_json::json!({}))?;
        let bytes = b"\x89PNG\r\n\x1a\nnested";
        let images = store.put_images(&validate_images(&[ImageInput {
            mime_type: "image/png".into(),
            data: BASE64.encode(bytes),
        }])?)?;
        let user = serde_json::json!({"type":"user","data":{"images":[
            {"assetId":images[0].asset_id,"mimeType":"image/png"}
        ]}});
        let raw = |id: &str| {
            serde_json::json!({"type":"update","data":{"nested":[
                {"assetId":id,"mimeType":"image/png"}
            ]}})
        };
        store.db.execute(
            "INSERT INTO legacy_records(file_name,line_number,session_id,raw,parsed_json) VALUES('one',1,?1,?2,?3)",
            params![one, serde_json::to_vec(&user)?, serde_json::to_string(&user)?],
        )?;
        let forged = raw(&images[0].asset_id);
        store.db.execute(
            "INSERT INTO legacy_records(file_name,line_number,session_id,raw,parsed_json) VALUES('two',1,?1,?2,?3)",
            params![two, serde_json::to_vec(&forged)?, serde_json::to_string(&forged)?],
        )?;
        assert!(store.read_session_media(two, &images[0].asset_id).is_err());
        assert_eq!(store.read_session_media(one, &images[0].asset_id)?.1, bytes);
        let exported = store.export_history_jsonl(one)?;
        let lines: Vec<Value> = std::str::from_utf8(&exported)?
            .lines()
            .map(serde_json::from_str)
            .collect::<serde_json::Result<_>>()?;
        let image = lines.iter().find(|row| row["source"] == "media").unwrap();
        assert_eq!(image["assetId"], images[0].asset_id);
        assert_eq!(BASE64.decode(image["data"].as_str().unwrap())?, bytes);
        let second = store.export_history_jsonl(two)?;
        let second: Vec<Value> = std::str::from_utf8(&second)?
            .lines()
            .map(serde_json::from_str)
            .collect::<serde_json::Result<_>>()?;
        assert!(second.iter().all(|row| row["source"] != "media"));
        assert_eq!(
            serde_json::from_str::<Value>(second[1]["raw"].as_str().unwrap())?,
            forged
        );
        assert!(
            second[0]["legacyImageReferences"]
                .as_str()
                .unwrap()
                .contains("remain in raw")
        );
        store.db.execute(
            "UPDATE legacy_records SET raw=?1 WHERE session_id=?2",
            params![
                serde_json::to_vec(&raw(&format!("{}.png", "0".repeat(64))))?,
                two
            ],
        )?;
        assert!(store.export_history_jsonl(two).is_ok());
        assert!(store.export_all_history_jsonl().is_ok());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn node_compatible_conversion_accepts_real_sqlite_export_with_legacy_image() -> Result<()> {
        use crate::media::{ImageInput, validate_images};
        use std::process::{Command, Stdio};
        let temp = tempdir()?;
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let store = Store::open(&temp.path().join("data"))?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("a", "test", "fake")?;
        let session = store.add_session(
            "a",
            "one",
            workspace,
            &serde_json::json!({"alias":"example"}),
        )?;
        let image_bytes = b"\x89PNG\r\n\x1a\nlegacy";
        let images = store.put_images(&validate_images(&[ImageInput {
            mime_type: "image/png".into(),
            data: BASE64.encode(image_bytes),
        }])?)?;
        let raw = serde_json::to_vec(&serde_json::json!({"type":"user", "data":{"images":[
            {"assetId":images[0].asset_id,"mimeType":"image/png"}
        ]}}))?;
        store.db.execute(
            "INSERT INTO legacy_records(file_name,line_number,session_id,raw) VALUES('one.jsonl',1,?1,?2)",
            params![session, raw],
        )?;
        store.append_event(
            Some(session),
            "user",
            &serde_json::json!({"type":"user","data":{"text":"new"}}),
        )?;
        let export = store.export_history_jsonl(session)?;
        let script = r#"import { legacyJsonlFromRustExport } from './public/history.mjs';
            let text = ''; process.stdin.setEncoding('utf8');
            for await (const part of process.stdin) text += part;
            process.stdout.write(legacyJsonlFromRustExport(text));"#;
        let mut child = Command::new("node")
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .args(["--input-type=module", "-e", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        child
            .stdin
            .take()
            .context("missing converter input")?
            .write_all(&export)?;
        let output = child.wait_with_output()?;
        ensure!(
            output.status.success(),
            "converter failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let lines: Vec<Value> = std::str::from_utf8(&output.stdout)?
            .lines()
            .map(serde_json::from_str)
            .collect::<serde_json::Result<_>>()?;
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["schemaVersion"], 1);
        assert_eq!(lines[0]["sessions"][0]["sessionId"], "one");
        assert_eq!(lines[1]["source"], "client");
        assert_eq!(lines[1]["partial"], true);
        let legacy: Value =
            serde_json::from_str(lines[1]["raw"].as_str().context("missing raw record")?)?;
        assert_eq!(
            legacy["data"]["images"][0]["data"],
            BASE64.encode(image_bytes)
        );
        assert!(legacy["data"]["images"][0].get("assetId").is_none());
        assert_eq!(lines[2]["sessionId"], "one");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn export_rejects_conflicting_legacy_image_mime() -> Result<()> {
        use crate::media::{ImageInput, validate_images};
        let temp = tempdir()?;
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let store = Store::open(&temp.path().join("data"))?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("a", "test", "fake")?;
        let one = store.add_session("a", "one", workspace, &serde_json::json!({}))?;
        let two = store.add_session("a", "two", workspace, &serde_json::json!({}))?;
        let media = store.put_images(&validate_images(&[ImageInput {
            mime_type: "image/png".into(),
            data: BASE64.encode(b"\x89PNG\r\n\x1a\nsynthetic"),
        }])?)?;
        let image = |mime: &str| {
            serde_json::to_vec(&serde_json::json!({"type":"user","data":{"images":[
                {"assetId":media[0].asset_id,"mimeType":mime}
            ]}}))
        };
        store.db.execute(
            "INSERT INTO legacy_records(file_name,line_number,session_id,raw) VALUES('one',1,?1,?2)",
            params![one, image("image/png")?],
        )?;
        assert!(store.export_history_jsonl(one).is_ok());
        store.db.execute(
            "UPDATE legacy_records SET raw=?1 WHERE session_id=?2",
            params![image("image/jpeg")?, one],
        )?;
        assert!(store.export_history_jsonl(one).is_err());
        assert!(store.export_history_jsonl(two).is_ok());
        assert!(store.export_all_history_jsonl().is_err());
        store.db.execute(
            "INSERT INTO legacy_records(file_name,line_number,session_id,raw) VALUES('one',2,?1,?2)",
            params![one, image("image/png")?],
        )?;
        assert!(store.export_history_jsonl(one).is_err());
        store.db.execute(
            "DELETE FROM legacy_records WHERE session_id=?1 AND line_number=2",
            [one],
        )?;
        store.append_event_with_media(
            Some(one),
            "user",
            &serde_json::json!({"type":"user"}),
            &media,
        )?;
        assert!(store.export_history_jsonl(one).is_err());
        store.db.execute(
            "UPDATE legacy_records SET raw=?1 WHERE session_id=?2",
            params![image("image/png")?, one],
        )?;
        assert!(store.export_history_jsonl(one).is_ok());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn export_includes_only_verified_referenced_images_and_fails_if_tampered() -> Result<()> {
        use crate::media::{ImageInput, validate_images};
        let temp = tempdir()?;
        let data = temp.path().join("data");
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let store = Store::open(&data)?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("a", "test", "test-peer")?;
        let one = store.add_session("a", "one", workspace, &serde_json::json!({}))?;
        let two = store.add_session("a", "two", workspace, &serde_json::json!({}))?;
        let mine = b"\x89PNG\r\n\x1a\nmy-image";
        let other = b"\x89PNG\r\n\x1a\nother-image";
        let inputs: Vec<_> = [mine.as_slice(), other.as_slice()]
            .into_iter()
            .map(|bytes| ImageInput {
                mime_type: "image/png".into(),
                data: BASE64.encode(bytes),
            })
            .collect();
        let media = store.put_images(&validate_images(&inputs)?)?;
        store.append_event_with_media(
            Some(one),
            "user",
            &serde_json::json!({"type":"user"}),
            &media[..1],
        )?;
        store.append_event_with_media(
            Some(two),
            "user",
            &serde_json::json!({"type":"user"}),
            &media[1..],
        )?;
        let export = store.export_history_jsonl(one)?;
        let lines: Vec<Value> = std::str::from_utf8(&export)?
            .lines()
            .map(serde_json::from_str)
            .collect::<serde_json::Result<_>>()?;
        let images: Vec<_> = lines
            .iter()
            .filter(|line| line["source"] == "media")
            .collect();
        assert_eq!(images.len(), 1);
        assert_eq!(images[0]["assetId"], media[0].asset_id);
        assert_eq!(BASE64.decode(images[0]["data"].as_str().unwrap())?, mine);
        assert!(!std::str::from_utf8(&export)?.contains(&media[1].asset_id));
        let all = store.export_all_history_jsonl()?;
        let all: Vec<Value> = std::str::from_utf8(&all)?
            .lines()
            .map(serde_json::from_str)
            .collect::<serde_json::Result<_>>()?;
        assert_eq!(
            all.iter().filter(|line| line["source"] == "media").count(),
            2
        );
        fs::write(data.join("media").join(&media[0].asset_id), b"tampered")?;
        assert!(store.export_history_jsonl(one).is_err());
        assert!(store.export_all_history_jsonl().is_err());
        assert!(store.export_history_jsonl(two).is_ok());
        Ok(())
    }

    #[test]
    fn notifications_keep_no_content_and_distinguish_read_resolution_and_restart() -> Result<()> {
        let temp = tempdir()?;
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let data = temp.path().join("data");
        let store = Store::open(&data)?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("test", "test", "fake")?;
        let session = store.add_session("test", "one", workspace, &serde_json::json!({}))?;
        let event = |seq, turn, data| serde_json::json!({"bootId":"boot","seq":seq,"turn":turn,"at":"2026-10-31T00:00:00Z","data":data});
        store.append_event(
            Some(session),
            "permission_requested",
            &event(
                1,
                "t1",
                serde_json::json!({"id":"permission","toolCall":{"title":"secret command"}}),
            ),
        )?;
        let first = store.notifications(None, 10)?;
        assert_eq!(first.notifications.len(), 1);
        assert_eq!(first.notifications[0].kind, "approval");
        assert_eq!(
            first.notifications[0].agent_profile_id.as_deref(),
            Some("test")
        );
        store.db.execute(
            "UPDATE notifications SET agent_session_id='stale' WHERE id='boot:1'",
            [],
        )?;
        assert!(
            store.notifications(None, 10)?.notifications[0]
                .agent_profile_id
                .is_none()
        );
        store.db.execute(
            "UPDATE notifications SET agent_session_id='one' WHERE id='boot:1'",
            [],
        )?;
        assert!(!first.notifications[0].read && !first.notifications[0].resolved);
        assert!(!serde_json::to_string(&first)?.contains("secret command"));
        store.mark_notifications_read(&["boot:1".into()])?;
        store.append_event(
            Some(session),
            "permission_result",
            &event(2, "t1", serde_json::json!({"id":"permission"})),
        )?;
        store.append_event(
            Some(session),
            "turn_end",
            &event(3, "t1", serde_json::json!({"stopReason":"end_turn"})),
        )?;
        store.append_event(
            Some(session),
            "turn_error",
            &event(4, "t2", serde_json::json!({})),
        )?;
        store.append_event(
            Some(session),
            "connection_closed",
            &event(5, "t2", serde_json::json!({})),
        )?;
        let page = store.notifications(None, 10)?;
        assert_eq!(page.notifications.len(), 3);
        assert_eq!(page.notifications[0].kind, "error");
        assert!(page.notifications[2].read && page.notifications[2].resolved);
        assert_eq!(
            page.notifications[2].resolution.as_deref(),
            Some("responded")
        );
        store.append_event(
            Some(session),
            "permission_requested",
            &event(6, "t3", serde_json::json!({"id":"pending"})),
        )?;
        assert!(!store.desktop_notifications_enabled()?);
        store.set_desktop_notifications_enabled(true)?;
        drop(store);
        let store = Store::open(&data)?;
        let notice = store.notifications(None, 10)?.notifications.remove(0);
        assert_eq!(notice.id, "boot:6");
        assert_eq!(notice.resolution.as_deref(), Some("interrupted"));
        assert!(store.desktop_notifications_enabled()?);
        store.delete_notification("boot:6")?;
        assert_eq!(store.history_page(session, None, 100)?.records.len(), 6);
        assert!(
            store
                .mark_notifications_read(&vec!["x".into(); 101])
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn question_notifications_are_distinct_from_approvals_and_resolve_on_restart() -> Result<()> {
        let temp = tempdir()?;
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let data = temp.path().join("data");
        let store = Store::open(&data)?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("test", "test", "fake")?;
        let session = store.add_session("test", "one", workspace, &json!({}))?;
        let event = |seq, data| json!({"bootId":"boot","seq":seq,"turn":"t1","data":data});
        store.append_event(
            Some(session),
            "permission_requested",
            &event(1, json!({"id":"same"})),
        )?;
        store.append_event(
            Some(session),
            "elicitation_requested",
            &event(2, json!({"id":"same","message":"private-question"})),
        )?;
        let page = store.notifications(None, 10)?;
        assert_eq!(page.notifications[0].kind, "question");
        assert!(!page.notifications[0].resolved);
        assert!(!serde_json::to_string(&page)?.contains("private-question"));
        store.append_event(
            Some(session),
            "elicitation_result",
            &event(3, json!({"id":"same","action":"decline"})),
        )?;
        let page = store.notifications(None, 10)?;
        assert!(page.notifications[0].resolved);
        assert!(!page.notifications[1].resolved);
        store.append_event(
            Some(session),
            "elicitation_requested",
            &event(4, json!({"id":"pending"})),
        )?;
        drop(store);
        let store = Store::open(&data)?;
        let page = store.notifications(None, 10)?;
        assert_eq!(page.notifications[0].kind, "question");
        assert_eq!(
            page.notifications[0].resolution.as_deref(),
            Some("interrupted")
        );
        assert_eq!(
            page.notifications[2].resolution.as_deref(),
            Some("interrupted")
        );
        Ok(())
    }

    #[test]
    fn file_drafts_survive_reopen_and_reject_stale_or_outside_updates() -> Result<()> {
        let temp = tempdir()?;
        let data = temp.path().join("data");
        let project = temp.path().join("project");
        let other = temp.path().join("other");
        fs::create_dir(&project)?;
        fs::create_dir(&other)?;
        let store = Store::open(&data)?;
        let workspace = store.add_workspace(&project)?;
        let other_workspace = store.add_workspace(&other)?;
        store.upsert_agent("a", "test", "test-peer")?;
        let session = store.add_session("a", "one", workspace, &serde_json::json!({}))?;
        let version = "a".repeat(64);
        let write = |workspace_id, relative_path, text, expected_revision| DraftWrite {
            session_id: session,
            workspace_id,
            relative_path,
            text,
            base_version: Some(&version),
            expected_revision,
        };
        let first = store.save_file_draft(write(workspace, "sub/file.txt", "first", None))?;
        assert_eq!(first.revision, 1);
        assert!(
            store
                .save_file_draft(write(workspace, "sub/file.txt", "lost", None))
                .is_err()
        );
        let second = store.save_file_draft(write(workspace, "sub/file.txt", "second", Some(1)))?;
        assert_eq!(second.revision, 2);
        assert!(
            store
                .save_file_draft(write(workspace, "sub/file.txt", "stale", Some(1)))
                .is_err()
        );
        assert!(
            store
                .save_file_draft(write(workspace, "../escape", "bad", None))
                .is_err()
        );
        assert!(
            store
                .save_file_draft(write(other_workspace, "file", "bad", None))
                .is_err()
        );
        assert!(
            store
                .delete_file_draft(session, workspace, "sub/file.txt", 1)
                .is_err()
        );
        drop(store);
        let reopened = Store::open(&data)?;
        assert_eq!(
            reopened
                .file_draft(session, workspace, "sub/file.txt")?
                .unwrap()
                .text,
            "second"
        );
        reopened.delete_file_draft(session, workspace, "sub/file.txt", 2)?;
        assert!(
            reopened
                .file_draft(session, workspace, "sub/file.txt")?
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn draft_listing_is_scoped_paginated_and_survives_missing_workspace() -> Result<()> {
        let temp = tempdir()?;
        let project = temp.path().join("project");
        let other = temp.path().join("other");
        fs::create_dir(&project)?;
        fs::create_dir(&other)?;
        let store = Store::open(&temp.path().join("data"))?;
        let workspace = store.add_workspace(&project)?;
        let other_workspace = store.add_workspace(&other)?;
        store.upsert_agent("a", "test", "test-peer")?;
        let session = store.add_session("a", "one", workspace, &serde_json::json!({}))?;
        let second = store.add_session("a", "two", workspace, &serde_json::json!({}))?;
        for (session_id, relative_path) in [
            (session, "z"),
            (session, "a"),
            (session, "é"),
            (second, "private"),
        ] {
            store.save_file_draft(DraftWrite {
                session_id,
                workspace_id: workspace,
                relative_path,
                text: "secret",
                base_version: None,
                expected_revision: None,
            })?;
        }
        fs::remove_dir(&project)?;
        let page = store.list_file_drafts(session, workspace, None, 2)?;
        assert_eq!(
            page.entries
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            ["a", "z"]
        );
        assert_eq!(page.next_after.as_deref(), Some("z"));
        let last = store.list_file_drafts(session, workspace, page.next_after.as_deref(), 2)?;
        assert_eq!(
            last.entries
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            ["é"]
        );
        assert!(last.next_after.is_none());
        assert_eq!(
            store.list_file_drafts(second, workspace, None, 2)?.entries[0].path,
            "private"
        );
        assert!(
            store
                .list_file_drafts(session, other_workspace, None, 2)
                .is_err()
        );
        assert!(
            store
                .list_file_drafts(session, workspace, Some("../bad"), 2)
                .is_err()
        );
        assert!(store.list_file_drafts(session, workspace, None, 0).is_err());
        assert!(
            store
                .list_file_drafts(session, workspace, None, 101)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn lock_is_exclusive_and_released_by_its_owner() -> Result<()> {
        let temp = tempdir()?;
        let first = Store::open(temp.path())?;
        assert!(Store::open(temp.path()).is_err());
        drop(first);
        let _second = Store::open(temp.path())?;
        Ok(())
    }

    #[test]
    fn approved_root_does_not_implicitly_approve_sibling_or_subdirectory_as_root() -> Result<()> {
        let temp = tempdir()?;
        let data = temp.path().join("data");
        let project = temp.path().join("project");
        let sibling = temp.path().join("project-other");
        fs::create_dir(&project)?;
        fs::create_dir(project.join("subdir"))?;
        fs::create_dir(&sibling)?;
        let store = Store::open(&data)?;
        store.add_workspace(&project)?;
        let (_, resolved) = store.authorize_workspace(&project.join("subdir"))?;
        assert_eq!(resolved, fs::canonicalize(project.join("subdir"))?);
        assert_eq!(store.list_workspaces()?.len(), 1);
        let unapproved = store.authorize_workspace(&sibling).unwrap_err();
        assert_eq!(
            unapproved.downcast_ref::<WorkspaceAuthorizationError>(),
            Some(&WorkspaceAuthorizationError::ApprovalRequired)
        );
        let missing = store
            .authorize_workspace(&project.join("missing"))
            .unwrap_err();
        assert_eq!(
            missing.downcast_ref::<WorkspaceAuthorizationError>(),
            Some(&WorkspaceAuthorizationError::Missing)
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn replaced_workspace_requires_explicit_reconfirmation() -> Result<()> {
        let temp = tempdir()?;
        let data = temp.path().join("data");
        let project = temp.path().join("project");
        let old = temp.path().join("old-project");
        fs::create_dir(&project)?;
        let store = Store::open(&data)?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("a", "test", "test-peer")?;
        let original = directory_identity(&fs::canonicalize(&project)?)?;
        let session = store.add_session(
            "a",
            "one",
            workspace,
            &serde_json::json!({"cwdIdentity":{"dev":original.0,"ino":original.1}}),
        )?;
        let (_, dev, ino) = store.workspace_for_session(session, workspace)?;
        fs::rename(&project, &old)?;
        fs::create_dir(&project)?;
        let replaced = store.authorize_workspace(&project).unwrap_err();
        assert_eq!(
            replaced.downcast_ref::<WorkspaceAuthorizationError>(),
            Some(&WorkspaceAuthorizationError::ApprovalRequired)
        );
        assert!(store.workspace_for_session(session, workspace).is_err());
        assert!(
            crate::files::WorkspaceFiles::open_verified(&fs::canonicalize(&project)?, dev, ino)
                .is_err()
        );
        assert_eq!(store.add_workspace(&project)?, workspace);
        assert!(store.authorize_workspace(&project).is_ok());
        assert!(store.workspace_for_session(session, workspace).is_err());
        Ok(())
    }

    #[test]
    fn refuses_legacy_data_without_creating_sqlite_or_touching_source() -> Result<()> {
        let temp = tempdir()?;
        let data = temp.path().canonicalize()?.join("data");
        #[cfg(any(unix, windows))]
        crate::preview::prepare_data_directory(&data)?;
        #[cfg(not(any(unix, windows)))]
        fs::create_dir(&data)?;
        let source = data.join("index.json");
        fs::write(&source, b"{legacy bytes}")?;
        assert!(
            matches!(Store::open(&data), Err(error) if error.to_string().contains("unsupported JSON store"))
        );
        assert_eq!(fs::read(&source)?, b"{legacy bytes}");
        assert!(!data.join(DB_NAME).exists());
        assert!(!data.join("instance.lock").exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_symlinked_database() -> Result<()> {
        use std::os::unix::fs::symlink;
        let temp = tempdir()?;
        let outside = temp.path().join("outside");
        fs::write(&outside, b"do not modify")?;
        let data = temp.path().join("data");
        fs::create_dir(&data)?;
        symlink(&outside, data.join(DB_NAME))?;
        assert!(Store::open(&data).is_err());
        assert_eq!(fs::read(&outside)?, b"do not modify");
        Ok(())
    }
}
