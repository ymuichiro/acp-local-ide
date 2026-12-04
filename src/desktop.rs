//! Lifecycle of the isolated desktop preview. Native UI code owns the main
//! thread; this worker owns the server, authentication and agent child.

use crate::{
    application::{AgentLaunchOptions, RunningServer, ServerBinding},
    folder_picker::FolderPicker,
    preview::prepare_data_directory,
    store::Store,
    web::UiMode,
};
use std::ffi::OsString;
use std::future::Future;
#[cfg(target_os = "macos")]
use std::path::Path;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

type BrowserFuture<'a> = Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>>;
type BrowserOpener = Arc<dyn for<'a> Fn(&'a RunningServer) -> BrowserFuture<'a> + Send + Sync>;

struct SignalWatcher {
    #[cfg(unix)]
    interrupt: Option<tokio::signal::unix::Signal>,
    #[cfg(unix)]
    terminate: Option<tokio::signal::unix::Signal>,
}

impl SignalWatcher {
    fn new(enabled: bool) -> std::result::Result<Self, StartFailure> {
        #[cfg(unix)]
        {
            let register = |kind| {
                if enabled {
                    tokio::signal::unix::signal(kind)
                        .map(Some)
                        .map_err(|_| StartFailure::Worker)
                } else {
                    Ok(None)
                }
            };
            Ok(Self {
                interrupt: register(tokio::signal::unix::SignalKind::interrupt())?,
                terminate: register(tokio::signal::unix::SignalKind::terminate())?,
            })
        }
        #[cfg(not(unix))]
        {
            let _ = enabled;
            Ok(Self {})
        }
    }

    async fn recv(&mut self) {
        #[cfg(unix)]
        tokio::select! {
            _ = wait_for_signal(&mut self.interrupt) => {},
            _ = wait_for_signal(&mut self.terminate) => {},
        }
        #[cfg(not(unix))]
        std::future::pending().await
    }
}

/// Finder does not necessarily inherit a shell's PATH. Include common
/// user-level CLI locations and, last, mise's global Node installation.
/// The latter is a direct installation, not a project-sensitive mise shim.
#[cfg(target_os = "macos")]
pub fn macos_copilot_search_paths(home: &std::path::Path) -> anyhow::Result<Vec<PathBuf>> {
    anyhow::ensure!(home.is_absolute(), "macOS home directory must be absolute");
    Ok(vec![
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
        home.join(".local/bin"),
        PathBuf::from("/usr/bin"),
        PathBuf::from("/bin"),
        PathBuf::from("/usr/sbin"),
        PathBuf::from("/sbin"),
        home.join(".local/share/mise/installs/node/global/bin"),
    ])
}

#[cfg(target_os = "macos")]
#[derive(Debug, Default, PartialEq, Eq)]
pub struct MacosLaunchOptions {
    pub data_directory: Option<PathBuf>,
    pub binding: ServerBinding,
    pub no_browser: bool,
}

#[cfg(target_os = "macos")]
pub fn parse_macos_launch_options(args: &[OsString]) -> anyhow::Result<MacosLaunchOptions> {
    use anyhow::{Context, ensure};
    let mut result = MacosLaunchOptions::default();
    let mut arguments = args.iter();
    let mut seen_process_serial = false;
    while let Some(argument) = arguments.next() {
        if argument.to_str().is_some_and(|arg| {
            arg.strip_prefix("-psn_").is_some_and(|suffix| {
                !suffix.is_empty()
                    && suffix
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || byte == b'_')
            })
        }) {
            ensure!(
                !seen_process_serial,
                "duplicate macOS process serial number"
            );
            seen_process_serial = true;
            continue;
        }
        if result.binding.read_option(argument, &mut arguments)? {
            continue;
        }
        if argument == "--no-browser" {
            ensure!(
                !result.no_browser,
                "--no-browser may only be specified once"
            );
            result.no_browser = true;
            continue;
        }
        let slot = match argument.to_str() {
            Some("--data-dir") => &mut result.data_directory,
            _ => anyhow::bail!("unknown preview launcher option"),
        };
        ensure!(
            slot.is_none(),
            "a directory option was specified more than once"
        );
        let directory = PathBuf::from(arguments.next().context("directory option needs a path")?);
        ensure!(
            directory.is_absolute(),
            "launcher directories must be absolute paths"
        );
        *slot = Some(directory);
    }
    if result.no_browser {
        let directory = result
            .data_directory
            .as_deref()
            .context("--no-browser requires an explicit isolated --data-dir")?;
        ensure!(
            *result.binding.listen.ip() == std::net::Ipv4Addr::LOCALHOST
                && result.binding.https_origin.is_none(),
            "--no-browser requires local HTTPS on 127.0.0.1 without an origin override"
        );
        verify_macos_temporary_data_directory(directory)?;
    }
    Ok(result)
}

#[cfg(target_os = "macos")]
fn macos_user_temporary_directory() -> anyhow::Result<PathBuf> {
    use anyhow::ensure;
    use std::os::unix::ffi::OsStrExt;

    let mut buffer = [0_u8; libc::PATH_MAX as usize];
    // SAFETY: confstr writes into this buffer and reports the required length,
    // including the terminating NUL. The OS resolves its per-user temp root.
    let length = unsafe {
        libc::confstr(
            libc::_CS_DARWIN_USER_TEMP_DIR,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
        )
    };
    ensure!(
        length > 1 && length <= buffer.len(),
        "cannot determine the macOS user temporary directory"
    );
    Ok(Path::new(std::ffi::OsStr::from_bytes(&buffer[..length - 1])).canonicalize()?)
}

#[cfg(target_os = "macos")]
fn verify_macos_temporary_data_directory(directory: &Path) -> anyhow::Result<()> {
    use anyhow::{Context, ensure};
    let temporary = macos_user_temporary_directory()?;
    let parent = directory
        .parent()
        .context("verification data directory needs a parent")?;
    let name = directory
        .file_name()
        .context("verification data directory needs a name")?;
    let destination = parent.canonicalize()?.join(name);
    ensure!(
        destination != temporary && destination.starts_with(&temporary),
        "--no-browser requires a data directory inside the macOS user temporary directory"
    );
    ensure!(
        !std::fs::symlink_metadata(&destination).is_ok_and(|entry| entry.file_type().is_symlink()),
        "verification data directory must not be a symbolic link"
    );
    Ok(())
}

/// Resolve the GUI launch environment without using a shell or treating a
/// relative PATH entry as the application's working directory.
#[cfg(unix)]
pub fn copilot_launch_environment(
    inherited_path: Option<&std::ffi::OsStr>,
    additional_directories: &[PathBuf],
) -> anyhow::Result<(OsString, Vec<(OsString, OsString)>)> {
    use std::os::unix::fs::PermissionsExt;
    let mut directories = Vec::new();
    let inherited = inherited_path.into_iter().flat_map(std::env::split_paths);
    for path in inherited
        .take(128)
        .chain(additional_directories.iter().cloned())
    {
        if path.is_absolute() && !directories.contains(&path) {
            directories.push(path);
        }
    }
    anyhow::ensure!(
        !directories.is_empty(),
        "no absolute agent search directories"
    );
    let path = std::env::join_paths(&directories)?;
    let agent = directories
        .iter()
        .map(|directory| directory.join("copilot"))
        .find(|candidate| {
            std::fs::metadata(candidate).is_ok_and(|metadata| {
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            })
        })
        .map(PathBuf::into_os_string)
        .unwrap_or_else(|| OsString::from("copilot"));
    Ok((agent, vec![(OsString::from("PATH"), path)]))
}

/// A best-effort, read-only hint for one known CLI script entry point. A PATH
/// candidate may itself be a shim; this does not establish that it will run,
/// or that it will preserve the environment passed to the child.
#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
pub enum CopilotNodeHint {
    Unknown,
    PathCandidate,
    PathUnconfirmed,
}

#[cfg(unix)]
pub fn inspect_copilot_node_hint(
    agent: &std::ffi::OsStr,
    environment: &[(OsString, OsString)],
) -> CopilotNodeHint {
    use std::io::Read;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let path = std::path::Path::new(agent);
    if !path.is_absolute() {
        return CopilotNodeHint::Unknown;
    }
    let Ok(mut file) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    else {
        return CopilotNodeHint::Unknown;
    };
    if !file.metadata().is_ok_and(|meta| meta.is_file()) {
        return CopilotNodeHint::Unknown;
    }
    let mut first_bytes = [0u8; 256];
    let Ok(count) = file.read(&mut first_bytes) else {
        return CopilotNodeHint::Unknown;
    };
    let Some(end) = first_bytes[..count].iter().position(|byte| *byte == b'\n') else {
        return CopilotNodeHint::Unknown;
    };
    let first_line = first_bytes[..end]
        .strip_suffix(b"\r")
        .unwrap_or(&first_bytes[..end]);
    if first_line != b"#!/usr/bin/env node" && first_line != b"#!/usr/bin/env -S node" {
        return CopilotNodeHint::Unknown;
    }
    let path = environment.iter().find(|(key, _)| key == "PATH");
    if path.is_some_and(|(_, value)| {
        std::env::split_paths(value)
            .filter(|part| part.is_absolute())
            .any(|directory| {
                std::fs::metadata(directory.join("node"))
                    .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
            })
    }) {
        CopilotNodeHint::PathCandidate
    } else {
        CopilotNodeHint::PathUnconfirmed
    }
}

#[derive(Clone)]
pub struct PreviewConfig {
    pub data_directory: PathBuf,
    pub binding: ServerBinding,
    pub ui_mode: UiMode,
    pub agent: OsString,
    pub prefix: Vec<OsString>,
    pub agent_environment: Vec<(OsString, OsString)>,
    pub agent_supervisor: Option<PathBuf>,
    pub native_picker: bool,
    pub open_on_start: bool,
    pub allow_browser: bool,
    /// Only standalone launchers should install process-wide signal handlers.
    pub handle_signals: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreviewCommand {
    OpenBrowser,
    Shutdown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartFailure {
    Data,
    Server,
    Worker,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreviewEvent {
    #[cfg(target_os = "macos")]
    ConfiguredCopilot(Option<PathBuf>),
    Ready,
    VerificationReady(String),
    ReusedExisting,
    ReuseUnavailable,
    BrowserOpened,
    BrowserOpenFailed,
    ServerFailed,
    StartFailed(StartFailure),
    Stopped {
        clean: bool,
        signal: bool,
    },
}

#[cfg(target_os = "macos")]
pub fn detect_preview_schema_for_upgrade(
    directory: &std::path::Path,
) -> anyhow::Result<Option<i64>> {
    use anyhow::{Context, ensure};
    use rusqlite::{Connection, OpenFlags};
    ensure!(
        directory.is_absolute(),
        "preview data directory must be absolute"
    );
    match std::fs::symlink_metadata(directory) {
        Ok(metadata) => ensure!(
            metadata.is_dir() && !metadata.file_type().is_symlink(),
            "preview store must be a real directory"
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("inspect preview directory"),
    }
    let directory = std::fs::canonicalize(directory)?;
    crate::store::verify_data_path_mode_ancestors(&directory, true)?;
    match std::fs::symlink_metadata(directory.join(crate::preview::INCOMPLETE_MIGRATION_NAME)) {
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("inspect preview migration state"),
    }
    crate::migration::verify_preview_marker(&directory)?;
    let _lock = match crate::store::InstanceLock::acquire(&directory) {
        Ok(lock) => lock,
        Err(_) => {
            let recovered =
                crate::diagnostics::recover_pre_agent_preview_lock_and_stale_socket(&directory)
                    .is_ok()
                    || crate::diagnostics::recover_supervised_preview_lock(&directory).is_ok();
            if !recovered {
                return Ok(None);
            }
            match crate::store::InstanceLock::acquire(&directory) {
                Ok(lock) => lock,
                Err(_) => return Ok(None),
            }
        }
    };
    let database = directory.join(crate::store::DB_NAME);
    match std::fs::symlink_metadata(&database) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("inspect preview database"),
    }
    crate::store::private_database_identity(&database)?;
    crate::store::verify_existing_sqlite_sidecars(&directory)?;
    let db = Connection::open_with_flags(
        database,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    let version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    Ok((1..crate::store::SCHEMA_VERSION)
        .contains(&version)
        .then_some(version))
}

pub struct PreviewHandle {
    commands: UnboundedSender<PreviewCommand>,
    pub events: Receiver<PreviewEvent>,
}

impl PreviewHandle {
    pub fn send(&self, command: PreviewCommand) -> bool {
        self.commands.send(command).is_ok()
    }
}

impl Drop for PreviewHandle {
    fn drop(&mut self) {
        let _ = self.commands.send(PreviewCommand::Shutdown);
    }
}

/// Change the native launcher preference only while the marked store is
/// stopped. `Store::open_existing` acquires the regular instance lock.
#[cfg(target_os = "macos")]
pub fn set_copilot_for_stopped_preview(
    directory: &Path,
    path: Option<&Path>,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        directory.is_absolute() && std::fs::symlink_metadata(directory)?.is_dir(),
        "existing preview directory is required"
    );
    crate::preview::prepare_data_directory(directory)?;
    let store = Store::open_existing(directory)?;
    crate::preview::prepare_data_directory(directory)?;
    store.set_copilot_executable_preference(path)
}

pub fn start_preview(config: PreviewConfig) -> PreviewHandle {
    start_preview_with_opener(config, Arc::new(|server| Box::pin(server.open_browser())))
}

fn start_preview_with_opener(config: PreviewConfig, opener: BrowserOpener) -> PreviewHandle {
    let (commands, receiver) = unbounded_channel();
    let (events, event_receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let report = events.clone();
        // Nothing captured by this worker is reused after a panic; dropping
        // the runtime and server triggers their fail-closed cleanup paths.
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|_| StartFailure::Worker)?;
            runtime.block_on(run_preview(config, receiver, events, opener))
        }));
        match outcome {
            Ok(Ok(())) => {}
            Ok(Err(stage)) => {
                let _ = report.send(PreviewEvent::StartFailed(stage));
            }
            Err(_) => {
                let _ = report.send(PreviewEvent::StartFailed(StartFailure::Worker));
            }
        }
    });
    PreviewHandle {
        commands,
        events: event_receiver,
    }
}

async fn run_preview(
    config: PreviewConfig,
    mut commands: UnboundedReceiver<PreviewCommand>,
    events: Sender<PreviewEvent>,
    opener: BrowserOpener,
) -> std::result::Result<(), StartFailure> {
    let mut signals = SignalWatcher::new(config.handle_signals)?;
    if !config.data_directory.is_absolute() {
        return Err(StartFailure::Data);
    }
    prepare_data_directory(&config.data_directory).map_err(|_| StartFailure::Data)?;
    let store = match Store::open(&config.data_directory) {
        Ok(store) => store,
        Err(_) => {
            #[cfg(unix)]
            if config.open_on_start && config.allow_browser {
                let reopened = tokio::select! {
                    result = crate::instance_ipc::request_reopen(&config.data_directory) => result.is_ok(),
                    _ = signals.recv() => {
                        let _ = events.send(PreviewEvent::Stopped { clean: true, signal: true });
                        return Ok(());
                    }
                };
                if reopened {
                    let _ = events.send(PreviewEvent::ReusedExisting);
                    return Ok(());
                }
            }
            #[cfg(unix)]
            {
                let recovered = crate::diagnostics::recover_pre_agent_preview_lock_and_stale_socket(
                    &config.data_directory,
                )
                .is_ok()
                    || crate::diagnostics::recover_supervised_preview_lock(&config.data_directory)
                        .is_ok();
                if recovered {
                    Store::open(&config.data_directory).map_err(|_| StartFailure::Data)?
                } else {
                    return Err(StartFailure::Data);
                }
            }
            #[cfg(not(unix))]
            return Err(StartFailure::Data);
        }
    };
    #[cfg(target_os = "macos")]
    if config.native_picker && config.agent == "copilot" && config.prefix.is_empty() {
        let selected = store
            .copilot_executable_preference()
            .map_err(|_| StartFailure::Data)?;
        let _ = events.send(PreviewEvent::ConfiguredCopilot(selected));
    }
    let picker = config
        .native_picker
        .then(FolderPicker::for_current_launcher)
        .flatten();
    let mut server = RunningServer::start_with_binding(
        store,
        config.agent,
        config.prefix,
        config.binding,
        config.ui_mode,
        picker,
        AgentLaunchOptions {
            environment: config.agent_environment,
            supervisor: config.agent_supervisor,
        },
    )
    .await
    .map_err(|_| StartFailure::Server)?;

    #[cfg(unix)]
    let (instance_listener, incoming_reopen, reuse_unavailable) = if config.allow_browser {
        match crate::instance_ipc::listen(&config.data_directory) {
            Ok((listener, receiver)) => (Some(listener), Some(receiver), false),
            Err(error)
                if error
                    .downcast_ref::<crate::instance_ipc::IpcPathTooLong>()
                    .is_some() =>
            {
                (None, None, true)
            }
            Err(_) => {
                let _ = server.shutdown().await;
                return Err(StartFailure::Data);
            }
        }
    } else {
        (None, None, false)
    };
    #[cfg(unix)]
    let mut reopen_requests = incoming_reopen;
    #[cfg(not(unix))]
    let mut reopen_requests: Option<tokio::sync::mpsc::Receiver<()>> = None;

    let mut open = config.open_on_start && config.allow_browser;
    let ready = if config.allow_browser {
        PreviewEvent::Ready
    } else {
        PreviewEvent::VerificationReady(server.url().to_owned())
    };
    let mut stopping = events.send(ready).is_err();
    #[cfg(unix)]
    if reuse_unavailable && events.send(PreviewEvent::ReuseUnavailable).is_err() {
        stopping = true;
    }
    let mut stopped_by_signal = false;
    let mut interval = tokio::time::interval(Duration::from_millis(500));
    while !stopping {
        if open {
            open = false;
            // Keep the same launch attempt alive when repeated open requests
            // arrive. A shutdown cancels it and revokes all launch codes.
            let attempt = opener(&server);
            tokio::pin!(attempt);
            loop {
                tokio::select! {
                    result = &mut attempt => {
                        let event = if result.is_ok() { PreviewEvent::BrowserOpened } else { PreviewEvent::BrowserOpenFailed };
                        if events.send(event).is_err() { stopping = true; }
                        break;
                    }
                    command = commands.recv() => match command {
                        Some(PreviewCommand::OpenBrowser) => open = config.allow_browser,
                        Some(PreviewCommand::Shutdown) | None => { stopping = true; break; }
                    },
                    request = wait_for_reopen(&mut reopen_requests) => match request {
                        Some(()) => open = true,
                        None => { let _ = events.send(PreviewEvent::ServerFailed); stopping = true; break; }
                    },
                    _ = signals.recv() => { stopping = true; stopped_by_signal = true; break; },
                }
            }
        } else {
            tokio::select! {
                command = commands.recv() => match command {
                    Some(PreviewCommand::OpenBrowser) => open = config.allow_browser,
                    Some(PreviewCommand::Shutdown) | None => stopping = true,
                },
                request = wait_for_reopen(&mut reopen_requests) => match request {
                    Some(()) => open = true,
                    None => { let _ = events.send(PreviewEvent::ServerFailed); stopping = true; }
                },
                _ = signals.recv() => { stopping = true; stopped_by_signal = true; },
                _ = interval.tick() => {
                    if !server.is_running() {
                        let _ = events.send(PreviewEvent::ServerFailed);
                        stopping = true;
                    }
                }
            }
        }
    }
    #[cfg(unix)]
    if let Some(listener) = instance_listener {
        listener.close().await;
    }
    let clean = server.shutdown().await.is_ok();
    drop(server);
    let _ = events.send(PreviewEvent::Stopped {
        clean,
        signal: stopped_by_signal,
    });
    Ok(())
}

#[cfg(unix)]
async fn wait_for_signal(signal: &mut Option<tokio::signal::unix::Signal>) {
    if let Some(signal) = signal {
        let _ = signal.recv().await;
    } else {
        std::future::pending().await
    }
}

async fn wait_for_reopen(receiver: &mut Option<tokio::sync::mpsc::Receiver<()>>) -> Option<()> {
    if let Some(receiver) = receiver {
        receiver.recv().await
    } else {
        std::future::pending().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Context, Result, ensure};
    use tempfile::tempdir;

    #[cfg(target_os = "macos")]
    #[test]
    fn no_browser_requires_an_explicit_private_verification_location() -> Result<()> {
        use std::os::unix::fs::symlink;

        let temporary = tempfile::tempdir_in(macos_user_temporary_directory()?)?;
        let directory = temporary.path().join("fixture");
        let dir = directory
            .to_str()
            .context("test fixture path is not UTF-8")?;
        let parse = |args: &[&str]| {
            parse_macos_launch_options(
                &args.iter().copied().map(OsString::from).collect::<Vec<_>>(),
            )
        };
        let default = parse(&[])?;
        assert!(!default.no_browser);
        assert!(default.data_directory.is_none());
        assert!(!parse(&["--data-dir", dir])?.no_browser);

        let options = parse(&["--no-browser", "--data-dir", dir, "--listen", "127.0.0.1:0"])?;
        assert!(options.no_browser);
        assert_eq!(options.data_directory.as_ref(), Some(&directory));
        assert_eq!(options.binding.listen.port(), 0);

        let outside = "/acp-local-ide-verification-fixture";
        for invalid in [
            vec!["--no-browser"],
            vec!["--no-browser", "--data-dir", "relative"],
            vec!["--no-browser", "--data-dir", outside],
            vec!["--no-browser", "--no-browser", "--data-dir", dir],
            vec!["--no-browser", "--data-dir", dir, "--listen", "0.0.0.0:0"],
            vec![
                "--no-browser",
                "--data-dir",
                dir,
                "--https-origin",
                "https://example.test",
            ],
        ] {
            assert!(parse(&invalid).is_err(), "accepted {invalid:?}");
        }
        symlink("/", &directory)?;
        assert!(parse(&["--no-browser", "--data-dir", dir]).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn verification_ignores_browser_requests_and_cleans_the_store() -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let temporary = tempdir()?;
        let directory = temporary.path().join("fixture");
        let mut settings = config(directory.clone());
        settings.allow_browser = false;
        settings.open_on_start = true;
        let attempts = Arc::new(AtomicUsize::new(0));
        let opener_attempts = Arc::clone(&attempts);
        let opener: BrowserOpener = Arc::new(move |_| {
            opener_attempts.fetch_add(1, Ordering::Relaxed);
            Box::pin(async { Ok(()) })
        });
        let handle = start_preview_with_opener(settings, opener);
        let PreviewEvent::VerificationReady(url) =
            handle.events.recv_timeout(Duration::from_secs(5))?
        else {
            anyhow::bail!("verification worker did not announce readiness");
        };
        assert!(url.starts_with("https://127.0.0.1:"));
        assert!(
            crate::instance_ipc::request_reopen(&directory)
                .await
                .is_err()
        );
        assert!(handle.send(PreviewCommand::OpenBrowser));
        assert!(handle.send(PreviewCommand::Shutdown));
        assert_eq!(
            handle.events.recv_timeout(Duration::from_secs(5))?,
            PreviewEvent::Stopped {
                clean: true,
                signal: false
            }
        );
        assert_eq!(attempts.load(Ordering::Relaxed), 0);
        Store::open(&directory)?;
        Ok(())
    }

    async fn http_request(
        server: &RunningServer,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: &str,
    ) -> Result<(u16, Vec<u8>)> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let address = server.address();
        let mut stream = crate::https_test::connect(server).await?;
        let credential = token
            .map(|value| format!("X-Copilot-Local-Token: {value}\r\n"))
            .unwrap_or_default();
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {address}\r\nOrigin: https://{address}\r\n{credential}X-Acp-Login: 1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await?;
        let mut response = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut response)).await??;
        let boundary = response
            .windows(4)
            .position(|bytes| bytes == b"\r\n\r\n")
            .context("missing HTTP headers")?;
        let headers = std::str::from_utf8(&response[..boundary])?;
        let status = headers
            .lines()
            .next()
            .context("missing status")?
            .split_whitespace()
            .nth(1)
            .context("invalid status")?
            .parse()?;
        ensure!(
            !headers
                .to_ascii_lowercase()
                .contains("transfer-encoding: chunked"),
            "unexpected chunked response"
        );
        Ok((status, response[boundary + 4..].to_vec()))
    }

    fn config(data: PathBuf) -> PreviewConfig {
        PreviewConfig {
            data_directory: data,
            binding: 0.into(),
            ui_mode: UiMode::ExistingPreview,
            agent: "node".into(),
            prefix: vec![],
            agent_environment: vec![],
            agent_supervisor: None,
            native_picker: false,
            open_on_start: false,
            allow_browser: true,
            handle_signals: false,
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn finder_process_serial_can_accompany_https_options() -> Result<()> {
        let origin = "https://ide.example.net:4317";
        let args = [
            "-psn_0_1234",
            "--listen",
            "0.0.0.0:4317",
            "--https-origin",
            origin,
        ]
        .map(OsString::from);
        let options = parse_macos_launch_options(&args)?;
        assert_eq!(options.binding.listen, "0.0.0.0:4317".parse()?);
        assert_eq!(
            options.binding.https_origin,
            Some(crate::web::HttpsOrigin::parse(origin)?)
        );
        let invalid = ["-psn_invalid", "--https-origin", origin].map(OsString::from);
        assert!(parse_macos_launch_options(&invalid).is_err());
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn detected_old_preview_is_upgraded_only_after_a_verified_backup() -> Result<()> {
        let temp = tempdir()?;
        let root = temp.path().canonicalize()?;
        let data = root.join("preview");
        let workspace = root.join("workspace");
        std::fs::create_dir(&workspace)?;
        assert_eq!(detect_preview_schema_for_upgrade(&data)?, None);
        assert!(!data.exists());
        prepare_data_directory(&data)?;
        let store = Store::open(&data)?;
        let workspace_id = store.add_workspace(&workspace)?;
        store.upsert_agent("test-agent", "copilot", "copilot")?;
        let session = store.add_session(
            "test-agent",
            "old-session",
            workspace_id,
            &serde_json::json!({}),
        )?;
        store.append_event(Some(session), "user", &serde_json::json!({"text":"kept"}))?;
        drop(store);
        let database = data.join(crate::store::DB_NAME);
        let db = rusqlite::Connection::open(&database)?;
        db.execute_batch("DROP TABLE replay_snapshot_entries; DROP TABLE replay_snapshots; PRAGMA user_version=7;")?;
        drop(db);

        let lock = crate::store::InstanceLock::acquire(&data)?;
        assert_eq!(detect_preview_schema_for_upgrade(&data)?, None);
        assert!(crate::migration::upgrade_marked_preview(&data, 7).is_err());
        drop(lock);
        assert_eq!(detect_preview_schema_for_upgrade(&data)?, Some(7));
        assert!(crate::migration::upgrade_marked_preview(&data, 6).is_err());
        assert_eq!(detect_preview_schema_for_upgrade(&data)?, Some(7));

        let backup = crate::migration::upgrade_marked_preview(&data, 7)?;
        let saved = rusqlite::Connection::open_with_flags(
            &backup,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        assert_eq!(
            saved.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?,
            7
        );
        assert_eq!(
            saved.query_row("SELECT COUNT(*) FROM events", [], |row| row
                .get::<_, i64>(0))?,
            1
        );
        drop(saved);
        assert_eq!(detect_preview_schema_for_upgrade(&data)?, None);
        assert_eq!(Store::open_existing(&data)?.list_sessions()?.len(), 1);
        assert!(backup.is_file());
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn schema_upgrade_rejects_unmarked_or_incomplete_directories() -> Result<()> {
        let temp = tempdir()?;
        let root = temp.path().canonicalize()?;
        let data = root.join("unmarked");
        std::fs::create_dir(&data)?;
        assert!(detect_preview_schema_for_upgrade(&data).is_err());
        assert!(crate::migration::upgrade_marked_preview(&data, 7).is_err());
        assert!(!data.join(crate::store::DB_NAME).exists());
        let marked = root.join("incomplete");
        prepare_data_directory(&marked)?;
        std::fs::write(
            marked.join(crate::preview::INCOMPLETE_MIGRATION_NAME),
            b"incomplete",
        )?;
        assert_eq!(detect_preview_schema_for_upgrade(&marked)?, None);
        assert!(crate::migration::upgrade_marked_preview(&marked, 7).is_err());
        let partial = root.join("unmarked-partial");
        std::fs::create_dir(&partial)?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&partial, std::fs::Permissions::from_mode(0o700))?;
        std::fs::write(
            partial.join(crate::preview::INCOMPLETE_MIGRATION_NAME),
            b"incomplete",
        )?;
        assert_eq!(detect_preview_schema_for_upgrade(&partial)?, None);
        Ok(())
    }

    #[test]
    fn desktop_worker_starts_and_quits_with_an_isolated_store() -> Result<()> {
        let temp = tempdir()?;
        let directory = temp.path().join("preview");
        let handle = start_preview(config(directory.clone()));
        assert_eq!(
            handle.events.recv_timeout(Duration::from_secs(5))?,
            PreviewEvent::Ready
        );
        ensure!(
            handle.send(PreviewCommand::Shutdown),
            "worker stopped early"
        );
        assert_eq!(
            handle.events.recv_timeout(Duration::from_secs(10))?,
            PreviewEvent::Stopped {
                clean: true,
                signal: false
            }
        );
        // The first worker has released the exclusive store lock.
        let _reopened = Store::open(&directory)?;
        Ok(())
    }

    #[test]
    fn desktop_worker_refuses_an_existing_unmarked_or_locked_store() -> Result<()> {
        let temp = tempdir()?;
        let existing = temp.path().join("existing");
        std::fs::create_dir(&existing)?;
        let refused = start_preview(config(existing.clone()));
        assert_eq!(
            refused.events.recv_timeout(Duration::from_secs(5))?,
            PreviewEvent::StartFailed(StartFailure::Data)
        );
        assert!(std::fs::read_dir(existing)?.next().is_none());

        let directory = temp.path().join("preview");
        let first = start_preview(config(directory.clone()));
        assert_eq!(
            first.events.recv_timeout(Duration::from_secs(5))?,
            PreviewEvent::Ready
        );
        let second = start_preview(config(directory));
        assert_eq!(
            second.events.recv_timeout(Duration::from_secs(5))?,
            PreviewEvent::StartFailed(StartFailure::Data)
        );
        ensure!(first.send(PreviewCommand::Shutdown), "worker stopped early");
        assert_eq!(
            first.events.recv_timeout(Duration::from_secs(10))?,
            PreviewEvent::Stopped {
                clean: true,
                signal: false
            }
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn second_desktop_launcher_requests_reopen_from_the_existing_worker() -> Result<()> {
        let temp = tempdir()?;
        let directory = temp.path().join("preview");
        let (opened, wait_opened) = mpsc::channel();
        let opener: BrowserOpener = Arc::new(move |_| {
            let opened = opened.clone();
            Box::pin(async move {
                opened.send(()).context("report simulated browser open")?;
                Ok(())
            })
        });
        let first = start_preview_with_opener(config(directory.clone()), opener);
        assert_eq!(
            first.events.recv_timeout(Duration::from_secs(5))?,
            PreviewEvent::Ready
        );
        let mut settings = config(directory);
        settings.open_on_start = true;
        let second = start_preview_with_opener(
            settings,
            Arc::new(|_| {
                Box::pin(async { anyhow::bail!("second worker must not open a browser") })
            }),
        );
        assert_eq!(
            second.events.recv_timeout(Duration::from_secs(5))?,
            PreviewEvent::ReusedExisting
        );
        wait_opened.recv_timeout(Duration::from_secs(5))?;
        assert_eq!(
            first.events.recv_timeout(Duration::from_secs(5))?,
            PreviewEvent::BrowserOpened
        );
        ensure!(first.send(PreviewCommand::Shutdown), "worker stopped early");
        assert_eq!(
            first.events.recv_timeout(Duration::from_secs(10))?,
            PreviewEvent::Stopped {
                clean: true,
                signal: false
            }
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn desktop_reopen_checks_peer_identity_across_processes() -> Result<()> {
        use std::io::{BufRead, BufReader, Write};
        use std::process::{Child, Command, Stdio};
        use std::time::Instant;
        const CHILD_PATH: &str = "ACP_LOCAL_IDE_SYNTHETIC_REOPEN_TEST_PATH";
        const READY: &str = "ACP_SYNTHETIC_REOPEN_READY";
        const OPENED: &str = "ACP_SYNTHETIC_REOPEN_OPENED";
        if let Some(path) = std::env::var_os(CHILD_PATH) {
            let opener: BrowserOpener = Arc::new(|_| Box::pin(async { Ok(()) }));
            let handle = start_preview_with_opener(config(path.into()), opener);
            assert_eq!(
                handle.events.recv_timeout(Duration::from_secs(5))?,
                PreviewEvent::Ready
            );
            println!("{READY}");
            std::io::stdout().flush()?;
            assert_eq!(
                handle.events.recv_timeout(Duration::from_secs(10))?,
                PreviewEvent::BrowserOpened
            );
            println!("{OPENED}");
            std::io::stdout().flush()?;
            let mut line = String::new();
            std::io::stdin().read_line(&mut line)?;
            ensure!(line.trim() == "stop", "unexpected parent command");
            ensure!(
                handle.send(PreviewCommand::Shutdown),
                "worker stopped early"
            );
            assert_eq!(
                handle.events.recv_timeout(Duration::from_secs(10))?,
                PreviewEvent::Stopped {
                    clean: true,
                    signal: false
                }
            );
            return Ok(());
        }
        struct ChildGuard(Child);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                if self.0.try_wait().ok().flatten().is_none() {
                    let _ = self.0.kill();
                    let _ = self.0.wait();
                }
            }
        }
        let temp = tempdir()?;
        let directory = temp.path().join("preview");
        let child = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "desktop::tests::desktop_reopen_checks_peer_identity_across_processes",
                "--nocapture",
            ])
            .env(CHILD_PATH, &directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut child = ChildGuard(child);
        let output = child.0.stdout.take().context("child stdout unavailable")?;
        let (messages, wait_messages) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(output)
                .lines()
                .map_while(std::result::Result::ok)
            {
                if line.contains(READY) {
                    let _ = messages.send(READY);
                }
                if line.contains(OPENED) {
                    let _ = messages.send(OPENED);
                }
            }
        });
        assert_eq!(wait_messages.recv_timeout(Duration::from_secs(10))?, READY);
        let mut settings = config(directory.clone());
        settings.open_on_start = true;
        let second = start_preview_with_opener(
            settings,
            Arc::new(|_| {
                Box::pin(async { anyhow::bail!("second process must not open a browser") })
            }),
        );
        assert_eq!(
            second.events.recv_timeout(Duration::from_secs(5))?,
            PreviewEvent::ReusedExisting
        );
        assert_eq!(wait_messages.recv_timeout(Duration::from_secs(5))?, OPENED);
        child
            .0
            .stdin
            .take()
            .context("child stdin unavailable")?
            .write_all(b"stop\n")?;
        let started = Instant::now();
        let status = loop {
            if let Some(status) = child.0.try_wait()? {
                break status;
            }
            ensure!(
                started.elapsed() < Duration::from_secs(10),
                "synthetic child did not stop"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        reader
            .join()
            .map_err(|_| anyhow::anyhow!("child stdout reader failed"))?;
        ensure!(status.success(), "synthetic reopen child failed");
        let _reopened = Store::open(&directory)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn existing_foreign_socket_is_not_removed_or_used() -> Result<()> {
        use std::os::unix::net::UnixListener;
        let temp = tempdir()?;
        let directory = temp.path().join("preview");
        prepare_data_directory(&directory)?;
        let socket = directory.join("desktop-preview.sock");
        let foreign = UnixListener::bind(&socket)?;
        let handle = start_preview(config(directory.clone()));
        assert_eq!(
            handle.events.recv_timeout(Duration::from_secs(10))?,
            PreviewEvent::StartFailed(StartFailure::Data)
        );
        assert!(socket.exists());
        assert!(!directory.join("instance.lock").exists());
        drop(foreign);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn long_socket_path_keeps_single_instance_protection_and_starts_the_preview() -> Result<()> {
        let temp = tempdir()?;
        let parent = temp.path().join("x".repeat(120));
        std::fs::create_dir(&parent)?;
        let directory = parent.join("preview");
        let first = start_preview(config(directory.clone()));
        assert_eq!(
            first.events.recv_timeout(Duration::from_secs(5))?,
            PreviewEvent::Ready
        );
        assert_eq!(
            first.events.recv_timeout(Duration::from_secs(5))?,
            PreviewEvent::ReuseUnavailable
        );
        let mut second_config = config(directory);
        second_config.open_on_start = true;
        let second = start_preview(second_config);
        assert_eq!(
            second.events.recv_timeout(Duration::from_secs(5))?,
            PreviewEvent::StartFailed(StartFailure::Data)
        );
        ensure!(first.send(PreviewCommand::Shutdown), "worker stopped early");
        assert_eq!(
            first.events.recv_timeout(Duration::from_secs(10))?,
            PreviewEvent::Stopped {
                clean: true,
                signal: false
            }
        );
        Ok(())
    }

    #[test]
    fn quitting_while_browser_launch_is_stalled_still_releases_the_store() -> Result<()> {
        let temp = tempdir()?;
        let directory = temp.path().join("preview");
        let (started, wait_started) = mpsc::channel();
        let opener: BrowserOpener = Arc::new(move |_| {
            let _ = started.send(());
            Box::pin(std::future::pending())
        });
        let mut settings = config(directory.clone());
        settings.open_on_start = true;
        let handle = start_preview_with_opener(settings, opener);
        assert_eq!(
            handle.events.recv_timeout(Duration::from_secs(5))?,
            PreviewEvent::Ready
        );
        wait_started.recv_timeout(Duration::from_secs(5))?;
        ensure!(
            handle.send(PreviewCommand::Shutdown),
            "worker stopped early"
        );
        assert_eq!(
            handle.events.recv_timeout(Duration::from_secs(5))?,
            PreviewEvent::Stopped {
                clean: true,
                signal: false
            }
        );
        let _reopened = Store::open(&directory)?;
        Ok(())
    }

    #[test]
    fn browser_launch_failure_is_reported_without_stopping_the_server() -> Result<()> {
        let temp = tempdir()?;
        let directory = temp.path().join("preview");
        let opener: BrowserOpener =
            Arc::new(|_| Box::pin(async { anyhow::bail!("private synthetic detail") }));
        let mut settings = config(directory.clone());
        settings.open_on_start = true;
        let handle = start_preview_with_opener(settings, opener);
        assert_eq!(
            handle.events.recv_timeout(Duration::from_secs(5))?,
            PreviewEvent::Ready
        );
        assert_eq!(
            handle.events.recv_timeout(Duration::from_secs(5))?,
            PreviewEvent::BrowserOpenFailed
        );
        assert!(Store::open(&directory).is_err());
        ensure!(
            handle.send(PreviewCommand::Shutdown),
            "worker stopped early"
        );
        assert_eq!(
            handle.events.recv_timeout(Duration::from_secs(5))?,
            PreviewEvent::Stopped {
                clean: true,
                signal: false
            }
        );
        Ok(())
    }

    #[test]
    fn desktop_worker_serves_existing_preview_with_https_password_authentication() -> Result<()> {
        let temp = tempdir()?;
        let mut settings = config(temp.path().join("preview"));
        settings.open_on_start = true;
        prepare_data_directory(&settings.data_directory)?;
        let password = "synthetic web passphrase";
        {
            let store = Store::open(&settings.data_directory)?;
            crate::security::Account::set(&store, "fixture".to_owned(), password)?;
        }

        let opener: BrowserOpener = Arc::new(move |server| {
            Box::pin(async move {
                let address = server.address();
                ensure!(address.ip().is_loopback(), "not a loopback listener");
                ensure!(
                    http_request(server, "GET", "/api/health", None, "")
                        .await?
                        .0
                        == 401,
                    "unauthenticated request accepted"
                );
                let body = serde_json::json!({"id": "fixture", "password": password}).to_string();
                let (status, reply) =
                    http_request(server, "POST", "/api/auth/login", None, &body).await?;
                ensure!(status == 200, "password login failed");
                let reply: serde_json::Value = serde_json::from_slice(&reply)?;
                let token = reply["token"].as_str().context("missing session token")?;
                let (status, html) = http_request(server, "GET", "/", None, "").await?;
                ensure!(
                    status == 200 && std::str::from_utf8(&html)?.contains("src=\"/app.mjs\""),
                    "existing preview was not served"
                );
                ensure!(
                    http_request(server, "GET", "/api/health", Some(token), "")
                        .await?
                        .0
                        == 200,
                    "authenticated health request failed"
                );
                Ok(())
            })
        });
        let handle = start_preview_with_opener(settings, opener);
        assert_eq!(
            handle.events.recv_timeout(Duration::from_secs(5))?,
            PreviewEvent::Ready
        );
        assert_eq!(
            handle.events.recv_timeout(Duration::from_secs(10))?,
            PreviewEvent::BrowserOpened
        );
        ensure!(
            handle.send(PreviewCommand::Shutdown),
            "worker stopped early"
        );
        assert_eq!(
            handle.events.recv_timeout(Duration::from_secs(5))?,
            PreviewEvent::Stopped {
                clean: true,
                signal: false
            }
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn desktop_worker_handles_sigterm_during_stalled_browser_launch() -> Result<()> {
        use std::io::{BufRead, BufReader, Write};
        use std::process::{Child, Command, Stdio};
        use std::time::Instant;

        const CHILD_PATH: &str = "ACP_LOCAL_IDE_SYNTHETIC_SIGNAL_TEST_PATH";
        const READY: &str = "ACP_SYNTHETIC_DESKTOP_READY";
        if let Some(path) = std::env::var_os(CHILD_PATH) {
            let mut settings = config(path.into());
            settings.handle_signals = true;
            settings.open_on_start = true;
            let (started, wait_started) = mpsc::channel();
            let opener: BrowserOpener = Arc::new(move |_| {
                let _ = started.send(());
                Box::pin(std::future::pending())
            });
            let handle = start_preview_with_opener(settings, opener);
            assert_eq!(
                handle.events.recv_timeout(Duration::from_secs(5))?,
                PreviewEvent::Ready
            );
            wait_started.recv_timeout(Duration::from_secs(5))?;
            println!("{READY}");
            std::io::stdout().flush()?;
            assert_eq!(
                handle.events.recv_timeout(Duration::from_secs(10))?,
                PreviewEvent::Stopped {
                    clean: true,
                    signal: true
                }
            );
            return Ok(());
        }

        struct ChildGuard(Child);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                if self.0.try_wait().ok().flatten().is_none() {
                    let _ = self.0.kill();
                    let _ = self.0.wait();
                }
            }
        }
        let temp = tempdir()?;
        let directory = temp.path().join("preview");
        let child = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "desktop::tests::desktop_worker_handles_sigterm_during_stalled_browser_launch",
                "--nocapture",
            ])
            .env(CHILD_PATH, &directory)
            .stdout(Stdio::piped())
            .spawn()?;
        let mut child = ChildGuard(child);
        let output = child.0.stdout.take().context("child stdout unavailable")?;
        let (ready, wait_ready) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            let mut notified = false;
            for line in BufReader::new(output)
                .lines()
                .map_while(std::result::Result::ok)
            {
                if !notified && line.contains(READY) {
                    let _ = ready.send(());
                    notified = true;
                }
            }
        });
        wait_ready.recv_timeout(Duration::from_secs(10))?;
        let pid = i32::try_from(child.0.id())?;
        // SAFETY: the PID identifies the subprocess created immediately above.
        ensure!(
            unsafe { libc::kill(pid, libc::SIGTERM) } == 0,
            "could not signal synthetic child"
        );
        let started = Instant::now();
        let status = loop {
            if let Some(status) = child.0.try_wait()? {
                break status;
            }
            ensure!(
                started.elapsed() < Duration::from_secs(10),
                "synthetic child did not stop"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        reader
            .join()
            .map_err(|_| anyhow::anyhow!("child stdout reader failed"))?;
        ensure!(status.success(), "synthetic signal child failed");
        let _reopened = Store::open(&directory)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn gui_agent_detection_ignores_relative_path_entries_and_keeps_node_search_path() -> Result<()>
    {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempdir()?;
        let bin = temp.path().join("bin");
        std::fs::create_dir(&bin)?;
        let agent = bin.join("copilot");
        std::fs::write(&agent, b"synthetic executable")?;
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o700))?;
        let inherited = std::env::join_paths([PathBuf::from("."), bin.clone(), bin.clone()])?;
        let (selected, environment) = copilot_launch_environment(Some(&inherited), &[])?;
        assert_eq!(selected, agent.into_os_string());
        assert_eq!(environment.len(), 1);
        assert_eq!(environment[0].0, "PATH");
        assert_eq!(
            std::env::split_paths(&environment[0].1).collect::<Vec<_>>(),
            vec![bin]
        );
        assert!(copilot_launch_environment(Some(std::ffi::OsStr::new(".:relative")), &[]).is_err());
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn gui_finds_the_official_user_install_without_searching_inside_a_workspace() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempdir()?;
        let root = temp.path().canonicalize()?;
        let home = root.join("home");
        let local_bin = home.join(".local/bin");
        let workspace = root.join("project");
        let empty = root.join("empty");
        std::fs::create_dir_all(&local_bin)?;
        std::fs::create_dir(&workspace)?;
        std::fs::create_dir(&empty)?;
        let agent = local_bin.join("copilot");
        std::fs::write(&agent, b"synthetic executable")?;
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o700))?;
        let defaults = macos_copilot_search_paths(&home)?;
        assert!(defaults.contains(&local_bin));
        assert!(macos_copilot_search_paths(std::path::Path::new("relative")).is_err());
        // Keep the test independent of locally installed Homebrew packages.
        let isolated = defaults
            .into_iter()
            .map(|path| {
                if path == local_bin {
                    path
                } else {
                    empty.clone()
                }
            })
            .collect::<Vec<_>>();
        let inherited = std::env::join_paths([&empty])?;
        let (hint, environment) = copilot_launch_environment(Some(&inherited), &isolated)?;
        assert_eq!(hint, agent.clone().into_os_string());
        assert_eq!(
            crate::native_process::resolve_for_workspace(
                std::ffi::OsStr::new("copilot"),
                &[],
                &environment,
                &workspace
            )?,
            agent.into_os_string()
        );
        assert!(
            crate::native_process::resolve_for_workspace(
                std::ffi::OsStr::new("copilot"),
                &[],
                &environment,
                &home
            )
            .is_err()
        );
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn finder_path_can_run_a_node_cli_using_mise_global_without_a_shim() -> Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let temp = tempdir()?;
        let root = temp.path().canonicalize()?;
        let home = root.join("home");
        let local_bin = home.join(".local/bin");
        let installs = home.join(".local/share/mise/installs/node");
        let global_bin = installs.join("global/bin");
        let first_bin = installs.join("one/bin");
        let second_bin = installs.join("two/bin");
        let inherited_bin = root.join("inherited");
        let empty = root.join("empty");
        let workspace = root.join("workspace");
        for directory in [
            &local_bin,
            &first_bin,
            &second_bin,
            &inherited_bin,
            &empty,
            &workspace,
        ] {
            std::fs::create_dir_all(directory)?;
        }
        for (directory, output) in [
            (&first_bin, "global-one"),
            (&second_bin, "global-two"),
            (&inherited_bin, "inherited"),
        ] {
            let node = directory.join("node");
            std::fs::write(&node, format!("#!/bin/sh\nprintf '%s' '{output}'\n"))?;
            std::fs::set_permissions(node, std::fs::Permissions::from_mode(0o700))?;
        }
        symlink("one", installs.join("global"))?;
        let agent = local_bin.join("copilot");
        std::fs::write(&agent, b"#!/usr/bin/env node\n// synthetic CLI\n")?;
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o700))?;

        // Substitute empty directories for system paths so an installed Node
        // or Copilot on the developer's Mac cannot influence the result.
        let defaults = macos_copilot_search_paths(&home)?;
        assert_eq!(defaults.last(), Some(&global_bin));
        let isolated = defaults
            .into_iter()
            .map(|path| {
                if path == local_bin || path == global_bin {
                    path
                } else {
                    empty.clone()
                }
            })
            .collect::<Vec<_>>();
        let make_environment = |inherited: &std::path::Path| -> Result<_> {
            let path = std::env::join_paths([inherited])?;
            let (selected, environment) = copilot_launch_environment(Some(&path), &isolated)?;
            assert_eq!(selected, agent.as_os_str());
            Ok(environment)
        };
        let run = |environment: &[(OsString, OsString)]| -> Result<String> {
            let path =
                crate::native_process::unix_path_for_workspace(&[], environment, &workspace)?;
            let result = std::process::Command::new(&agent)
                .env_clear()
                .env("PATH", path)
                .current_dir(&workspace)
                .output()?;
            anyhow::ensure!(result.status.success(), "synthetic CLI failed");
            Ok(String::from_utf8(result.stdout)?)
        };

        let environment = make_environment(&empty)?;
        assert_eq!(run(&environment)?, "global-one");
        assert_eq!(run(&make_environment(&inherited_bin)?)?, "inherited");
        let fingerprint = || {
            crate::launch_identity::fingerprint(
                &[3; 32],
                agent.as_os_str(),
                &[],
                &environment,
                &[],
                &[],
            )
        };
        let first = fingerprint().expect("global runtime must be identifiable");
        std::fs::remove_file(installs.join("global"))?;
        symlink("two", installs.join("global"))?;
        assert_eq!(run(&environment)?, "global-two");
        assert_ne!(Some(first), fingerprint());

        // A global link redirected into the workspace must not add that
        // directory to the search path given to the agent.
        std::fs::remove_file(installs.join("global"))?;
        std::fs::create_dir(workspace.join("bin"))?;
        symlink(&workspace, installs.join("global"))?;
        let path = crate::native_process::unix_path_for_workspace(&[], &environment, &workspace)?;
        assert!(std::env::split_paths(&path).all(|entry| !entry.starts_with(&workspace)));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn node_runtime_hint_is_read_only_bounded_and_does_not_claim_a_candidate_works() -> Result<()> {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::{PermissionsExt, symlink};
        let temp = tempdir()?;
        let bin = temp.path().join("bin");
        std::fs::create_dir(&bin)?;
        let script = temp.path().join("script.js");
        let agent = bin.join("copilot");
        let marker = temp.path().join("executed");
        std::fs::write(&script, b"#!/usr/bin/env node\nthis is not executed\n")?;
        symlink(&script, &agent)?;
        let env = vec![(OsString::from("PATH"), bin.clone().into_os_string())];
        assert_eq!(
            inspect_copilot_node_hint(agent.as_os_str(), &env),
            CopilotNodeHint::PathUnconfirmed
        );

        let node = bin.join("node");
        std::fs::write(&node, format!("#!/bin/sh\ntouch '{}'\n", marker.display()))?;
        std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o700))?;
        assert_eq!(
            inspect_copilot_node_hint(agent.as_os_str(), &env),
            CopilotNodeHint::PathCandidate
        );
        assert!(!marker.exists());
        std::fs::write(&script, b"#!/usr/bin/env -S node\r\nnot executed\n")?;
        assert_eq!(
            inspect_copilot_node_hint(agent.as_os_str(), &env),
            CopilotNodeHint::PathCandidate
        );

        std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o600))?;
        assert_eq!(
            inspect_copilot_node_hint(agent.as_os_str(), &env),
            CopilotNodeHint::PathUnconfirmed
        );
        std::fs::write(&script, b"#!/bin/sh\nexit 0\n")?;
        assert_eq!(
            inspect_copilot_node_hint(agent.as_os_str(), &env),
            CopilotNodeHint::Unknown
        );
        std::fs::write(&script, vec![b'x'; 4096])?;
        assert_eq!(
            inspect_copilot_node_hint(agent.as_os_str(), &env),
            CopilotNodeHint::Unknown
        );
        assert_eq!(
            inspect_copilot_node_hint(std::ffi::OsStr::new("copilot"), &env),
            CopilotNodeHint::Unknown
        );
        let fifo = temp.path().join("fifo");
        let fifo_path = std::ffi::CString::new(fifo.as_os_str().as_bytes())?;
        // SAFETY: this creates a synthetic FIFO within the temporary directory.
        ensure!(
            unsafe { libc::mkfifo(fifo_path.as_ptr(), 0o600) } == 0,
            "mkfifo"
        );
        assert_eq!(
            inspect_copilot_node_hint(fifo.as_os_str(), &env),
            CopilotNodeHint::Unknown
        );
        assert!(!marker.exists());
        Ok(())
    }
}
