//! Local, owner-checked request to reopen an existing desktop preview.
//!
//! The request contains no port, bootstrap code, session token or user data.

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::{
    fs::{self, OpenOptions},
    io::{Read, Seek, SeekFrom},
    os::unix::{
        ffi::OsStrExt,
        fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::mpsc,
    task::{JoinHandle, JoinSet},
};
use uuid::Uuid;

const SOCKET_NAME: &str = "desktop-preview.sock";
const REQUEST: &[u8] = b"acp-local-ide desktop preview reopen v1\n";
const RESPONSE: &[u8] = b"accepted\n";
const TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub(crate) struct IpcPathTooLong;

impl std::fmt::Display for IpcPathTooLong {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("desktop preview IPC path is too long")
    }
}
impl std::error::Error for IpcPathTooLong {}

fn socket_path(directory: &Path) -> Result<PathBuf> {
    let path = directory.join(SOCKET_NAME);
    // Leave two bytes for the terminator and possible structure padding.
    let capacity = std::mem::size_of::<libc::sockaddr_un>()
        .saturating_sub(std::mem::offset_of!(libc::sockaddr_un, sun_path));
    if path.as_os_str().as_bytes().len() > capacity.saturating_sub(2) {
        return Err(IpcPathTooLong.into());
    }
    Ok(path)
}

fn own_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and returns this process's UID.
    unsafe { libc::geteuid() }
}

fn private_directory(directory: &Path) -> Result<(u64, u64)> {
    let metadata = fs::symlink_metadata(directory)?;
    ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink(),
        "invalid IPC directory"
    );
    ensure!(
        metadata.uid() == own_uid() && metadata.mode() & 0o077 == 0,
        "IPC directory is not private"
    );
    Ok((metadata.dev(), metadata.ino()))
}

fn owned_socket_identity(path: &Path) -> Result<(u64, u64)> {
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.file_type().is_socket() && metadata.uid() == own_uid(),
        "invalid IPC socket"
    );
    ensure!(metadata.nlink() == 1, "invalid IPC socket link count");
    Ok((metadata.dev(), metadata.ino()))
}

fn socket_identity(path: &Path) -> Result<(u64, u64)> {
    let identity = owned_socket_identity(path)?;
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        (metadata.dev(), metadata.ino()) == identity && metadata.mode() & 0o077 == 0,
        "IPC socket is not private"
    );
    Ok(identity)
}

struct SocketGuard {
    directory: PathBuf,
    directory_id: (u64, u64),
    path: PathBuf,
    identity: (u64, u64),
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        if private_directory(&self.directory).ok() == Some(self.directory_id)
            && owned_socket_identity(&self.path).ok() == Some(self.identity)
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

pub(crate) struct InstanceListener {
    task: Option<JoinHandle<()>>,
    _socket: SocketGuard,
}

impl Drop for InstanceListener {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl InstanceListener {
    pub(crate) async fn close(mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
            let _ = task.await;
        }
    }
}

pub(crate) fn listen(directory: &Path) -> Result<(InstanceListener, mpsc::Receiver<()>)> {
    let directory = fs::canonicalize(directory)?;
    let directory_id = private_directory(&directory)?;
    let path = socket_path(&directory)?;
    // Bind never unlinks an existing path; stale or foreign sockets fail closed.
    let listener = UnixListener::bind(&path).context("bind desktop preview IPC")?;
    let identity = owned_socket_identity(&path)?;
    let guard = SocketGuard {
        directory,
        directory_id,
        path,
        identity,
    };
    fs::set_permissions(&guard.path, fs::Permissions::from_mode(0o600))?;
    ensure!(
        socket_identity(&guard.path)? == identity,
        "IPC socket changed during setup"
    );
    let (sender, receiver) = mpsc::channel(1);
    let task = tokio::spawn(async move {
        let mut clients = JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { break };
                    if clients.len() >= 4 { continue; }
                    let sender = sender.clone();
                    clients.spawn(async move {
                        let _ = tokio::time::timeout(TIMEOUT, serve_one(stream, sender)).await;
                    });
                }
                _ = clients.join_next(), if !clients.is_empty() => {}
            }
        }
    });
    Ok((
        InstanceListener {
            task: Some(task),
            _socket: guard,
        },
        receiver,
    ))
}

async fn serve_one(mut stream: UnixStream, sender: mpsc::Sender<()>) -> Result<()> {
    let peer = stream.peer_cred()?;
    ensure!(
        peer.uid() == own_uid() && peer.pid().is_some_and(|pid| pid > 0),
        "IPC peer is not the owner"
    );
    let mut request = vec![0; REQUEST.len()];
    stream.read_exact(&mut request).await?;
    ensure!(request == REQUEST, "unknown IPC request");
    match sender.try_send(()) {
        Ok(()) | Err(mpsc::error::TrySendError::Full(())) => {}
        Err(mpsc::error::TrySendError::Closed(())) => bail!("desktop preview is stopping"),
    }
    stream.write_all(RESPONSE).await?;
    Ok(())
}

#[derive(Deserialize)]
struct LockRecord {
    pid: u32,
    owner: String,
}

/// Send only a non-secret reopen request after the socket owner and the
/// process ID in the private instance lock match the actual connected peer.
pub(crate) async fn request_reopen(directory: &Path) -> Result<()> {
    let directory = fs::canonicalize(directory)?;
    let directory_id = private_directory(&directory)?;
    let lock_path = directory.join("instance.lock");
    let mut lock = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&lock_path)?;
    let metadata = lock.metadata()?;
    ensure!(
        metadata.is_file()
            && metadata.uid() == own_uid()
            && metadata.nlink() == 1
            && metadata.mode() & 0o077 == 0
            && metadata.len() <= 1024,
        "invalid instance lock"
    );
    let lock_id = (metadata.dev(), metadata.ino());
    let mut bytes = Vec::new();
    (&mut lock).take(1025).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 1024, "instance lock exceeds limit");
    let record: LockRecord = serde_json::from_slice(&bytes)?;
    ensure!(
        record.pid > 0 && record.pid <= i32::MAX as u32 && Uuid::parse_str(&record.owner).is_ok(),
        "invalid instance owner"
    );
    let path = socket_path(&directory)?;
    let socket_id = socket_identity(&path)?;
    let operation = async {
        let mut stream = UnixStream::connect(&path).await?;
        let peer = stream.peer_cred()?;
        ensure!(
            peer.uid() == own_uid() && peer.pid() == Some(record.pid as i32),
            "IPC peer does not own the lock"
        );
        let lock_metadata = fs::symlink_metadata(&lock_path)?;
        ensure!(
            lock_metadata.is_file()
                && !lock_metadata.file_type().is_symlink()
                && lock_metadata.uid() == own_uid()
                && lock_metadata.nlink() == 1
                && lock_metadata.mode() & 0o077 == 0
                && (lock_metadata.dev(), lock_metadata.ino()) == lock_id
                && private_directory(&directory)? == directory_id
                && socket_identity(&path)? == socket_id,
            "IPC identity changed"
        );
        lock.seek(SeekFrom::Start(0))?;
        let mut current = Vec::new();
        (&mut lock).take(1025).read_to_end(&mut current)?;
        ensure!(current == bytes, "instance lock changed");
        stream.write_all(REQUEST).await?;
        let mut response = vec![0; RESPONSE.len()];
        stream.read_exact(&mut response).await?;
        if response != RESPONSE {
            bail!("IPC request was not accepted");
        }
        Ok(())
    };
    tokio::time::timeout(TIMEOUT, operation)
        .await
        .context("desktop preview IPC timed out")?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{InstanceLock, private_create_new};
    use std::io::Write;

    #[tokio::test]
    async fn matching_private_lock_and_peer_reopen_without_sharing_a_secret() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let directory = fs::canonicalize(temp.path())?;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
        let _lock = InstanceLock::acquire(&directory)?;
        let (listener, mut incoming) = listen(&directory)?;
        request_reopen(&directory).await?;
        request_reopen(&directory).await?;
        assert_eq!(
            tokio::time::timeout(TIMEOUT, incoming.recv()).await?,
            Some(())
        );
        assert!(incoming.try_recv().is_err());
        listener.close().await;
        assert!(!directory.join(SOCKET_NAME).exists());
        assert!(directory.join("instance.lock").exists());
        Ok(())
    }

    #[tokio::test]
    async fn wrong_process_symlink_and_bad_permissions_do_not_send_a_request() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let directory = fs::canonicalize(temp.path())?;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
        let lock_path = directory.join("instance.lock");
        let mut lock = private_create_new(&lock_path)?;
        writeln!(
            lock,
            "{}",
            serde_json::json!({"pid":std::process::id() + 1,"owner":Uuid::new_v4()})
        )?;
        drop(lock);
        let (listener, mut incoming) = listen(&directory)?;
        assert!(request_reopen(&directory).await.is_err());
        assert!(incoming.try_recv().is_err());
        fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o644))?;
        assert!(request_reopen(&directory).await.is_err());
        fs::remove_file(&lock_path)?;
        std::os::unix::fs::symlink("missing", &lock_path)?;
        assert!(request_reopen(&directory).await.is_err());
        fs::remove_file(&lock_path)?;
        let fifo = std::ffi::CString::new(lock_path.as_os_str().as_bytes())?;
        // SAFETY: fifo is a valid NUL-terminated path inside this test directory.
        ensure!(
            unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) } == 0,
            "create synthetic FIFO"
        );
        assert!(request_reopen(&directory).await.is_err());
        assert!(incoming.try_recv().is_err());
        listener.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn closing_never_removes_a_replaced_socket() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let directory = fs::canonicalize(temp.path())?;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
        let path = directory.join(SOCKET_NAME);
        let (listener, _incoming) = listen(&directory)?;
        assert!(listen(&directory).is_err());
        fs::remove_file(&path)?;
        let replacement = UnixListener::bind(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        listener.close().await;
        assert!(path.exists());
        drop(replacement);
        Ok(())
    }

    #[tokio::test]
    async fn a_socket_symlink_is_neither_followed_nor_removed() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let directory = fs::canonicalize(temp.path())?;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
        let _lock = InstanceLock::acquire(&directory)?;
        let path = directory.join(SOCKET_NAME);
        std::os::unix::fs::symlink("unrelated-target", &path)?;
        assert!(request_reopen(&directory).await.is_err());
        assert!(listen(&directory).is_err());
        assert!(fs::symlink_metadata(&path)?.file_type().is_symlink());
        Ok(())
    }
}
