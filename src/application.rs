//! Lifetime management for the in-process HTTP server and ACP engine.
//! UI and distribution wiring remain under development.

use crate::{
    browser,
    engine::SessionEngine,
    folder_picker::FolderPicker,
    security::{Account, Authentication},
    store::Store,
    tls::HttpsIdentity,
    web,
};
use anyhow::{Context, Result, ensure};
use std::ffi::OsString;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener as StdTcpListener};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
#[cfg(test)]
use std::time::Instant;
use tokio::task::JoinHandle;

pub struct RunningServer {
    pub auth: Arc<Authentication>,
    pub engine: Arc<SessionEngine>,
    address: SocketAddr,
    url: String,
    ca: rustls::pki_types::CertificateDer<'static>,
    // Keep the exact socket bound until shutdown even if the serving task
    // unexpectedly exits. Otherwise another process could take over the
    // port while this launcher still owns the application.
    socket_guard: Option<StdTcpListener>,
    shutdown: Option<axum_server::Handle<SocketAddr>>,
    task: Option<JoinHandle<std::io::Result<()>>>,
    picker: Option<FolderPicker>,
}

/// Agent settings selected by the local launcher, never by an HTTP request.
#[derive(Default)]
pub struct AgentLaunchOptions {
    pub environment: Vec<(OsString, OsString)>,
    pub supervisor: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerBinding {
    pub listen: SocketAddrV4,
    pub https_origin: Option<web::HttpsOrigin>,
}

impl Default for ServerBinding {
    fn default() -> Self {
        4317.into()
    }
}

impl From<u16> for ServerBinding {
    fn from(port: u16) -> Self {
        Self {
            listen: SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
            https_origin: None,
        }
    }
}

impl ServerBinding {
    pub fn read_option<T: AsRef<std::ffi::OsStr>>(
        &mut self,
        argument: &std::ffi::OsStr,
        remaining: &mut impl Iterator<Item = T>,
    ) -> Result<bool> {
        match argument.to_str() {
            Some("--listen") => {
                let value = remaining.next().context("--listen requires IPv4:PORT")?;
                self.listen = value
                    .as_ref()
                    .to_str()
                    .context("invalid listener address")?
                    .parse()?;
            }
            Some("--https-origin") => {
                ensure!(
                    self.https_origin.is_none(),
                    "--https-origin may only be specified once"
                );
                let value = remaining
                    .next()
                    .context("--https-origin requires an HTTPS URL")?;
                self.https_origin = Some(web::HttpsOrigin::parse(
                    value.as_ref().to_str().context("invalid HTTPS URL")?,
                )?);
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}

struct EngineProgram {
    identity: OsString,
    executable: Option<PathBuf>,
}

impl RunningServer {
    pub async fn start(
        store: Store,
        command: OsString,
        prefix: Vec<OsString>,
        port: u16,
    ) -> Result<Self> {
        Self::start_with_ui(store, command, prefix, port, web::UiMode::Development).await
    }

    pub async fn start_with_ui(
        store: Store,
        command: OsString,
        prefix: Vec<OsString>,
        port: u16,
        ui: web::UiMode,
    ) -> Result<Self> {
        Self::start_with_ui_and_picker(store, command, prefix, port, ui, None).await
    }

    pub async fn start_with_ui_and_picker(
        store: Store,
        command: OsString,
        prefix: Vec<OsString>,
        port: u16,
        ui: web::UiMode,
        picker: Option<FolderPicker>,
    ) -> Result<Self> {
        Self::start_with_ui_picker_and_environment(store, command, prefix, port, ui, picker, vec![])
            .await
    }

    /// Environment overrides are selected by the local launcher, never by an
    /// HTTP request. They apply only to the agent child process.
    pub async fn start_with_ui_picker_and_environment(
        store: Store,
        command: OsString,
        prefix: Vec<OsString>,
        port: u16,
        ui: web::UiMode,
        picker: Option<FolderPicker>,
        environment: Vec<(OsString, OsString)>,
    ) -> Result<Self> {
        Self::start_with_ui_picker_and_launch(
            store,
            command,
            prefix,
            port,
            ui,
            picker,
            AgentLaunchOptions {
                environment,
                supervisor: None,
            },
        )
        .await
    }

    pub async fn start_with_ui_picker_and_launch(
        store: Store,
        command: OsString,
        prefix: Vec<OsString>,
        port: u16,
        ui: web::UiMode,
        picker: Option<FolderPicker>,
        launch: AgentLaunchOptions,
    ) -> Result<Self> {
        Self::start_with_binding(store, command, prefix, port.into(), ui, picker, launch).await
    }

    pub async fn start_with_binding(
        store: Store,
        command: OsString,
        prefix: Vec<OsString>,
        binding: ServerBinding,
        ui: web::UiMode,
        picker: Option<FolderPicker>,
        launch: AgentLaunchOptions,
    ) -> Result<Self> {
        let mut program = EngineProgram {
            identity: command.clone(),
            executable: None,
        };
        if command == "copilot"
            && prefix.is_empty()
            && let Some(saved) = store.copilot_profile_command()?
            && saved != "copilot"
        {
            // Earlier launchers stored an executable path as the profile
            // identity. Keep it for existing sessions while resolving the
            // executable from the current configuration.
            program.identity = saved.into();
            #[cfg(target_os = "macos")]
            {
                program.executable = Some(
                    store
                        .copilot_executable_preference()?
                        .unwrap_or_else(|| command.into()),
                );
            }
            #[cfg(not(target_os = "macos"))]
            {
                program.executable = Some(command.into());
            }
        }
        Self::start_inner(store, program, prefix, binding, ui, picker, launch).await
    }

    /// Copilot's configured executable can move without changing the saved
    /// profile used by earlier conversations. The launcher supplies it,
    /// never a browser request.
    pub async fn start_with_copilot_launcher(
        store: Store,
        executable: OsString,
        prefix: Vec<OsString>,
        binding: impl Into<ServerBinding>,
        ui: web::UiMode,
        picker: Option<FolderPicker>,
        launch: AgentLaunchOptions,
    ) -> Result<Self> {
        let identity = store
            .copilot_profile_command()?
            .unwrap_or_else(|| "copilot".to_owned());
        #[cfg(target_os = "macos")]
        let selected = if executable == "copilot" && prefix.is_empty() {
            store
                .copilot_executable_preference()?
                .unwrap_or_else(|| executable.into())
        } else {
            executable.into()
        };
        #[cfg(not(target_os = "macos"))]
        let selected = executable.into();
        Self::start_inner(
            store,
            EngineProgram {
                identity: identity.into(),
                executable: Some(selected),
            },
            prefix,
            binding.into(),
            ui,
            picker,
            launch,
        )
        .await
    }

    async fn start_inner(
        store: Store,
        program: EngineProgram,
        prefix: Vec<OsString>,
        binding: ServerBinding,
        ui: web::UiMode,
        picker: Option<FolderPicker>,
        #[allow(unused_mut)] mut launch: AgentLaunchOptions,
    ) -> Result<Self> {
        #[allow(unused_mut)]
        let mut selected_executable = program.executable;
        #[cfg(target_os = "macos")]
        if selected_executable.is_none() && program.identity == "copilot" && prefix.is_empty() {
            selected_executable = store.copilot_executable_preference()?;
        }
        #[cfg(target_os = "macos")]
        if let Some(path) = &selected_executable
            && path.is_absolute()
        {
            // Preserve the existing search order; append the selected install
            // directory so a CLI script can find a colocated runtime.
            let current = launch
                .environment
                .iter()
                .rev()
                .find(|(key, _)| key == "PATH")
                .map(|(_, value)| value.clone())
                .or_else(|| std::env::var_os("PATH"))
                .unwrap_or_default();
            let mut directories: Vec<_> = std::env::split_paths(&current).collect();
            let parent = path
                .parent()
                .context("selected CLI directory is unavailable")?;
            if !directories.iter().any(|item| item == parent) {
                directories.push(parent.to_path_buf());
            }
            let updated = std::env::join_paths(directories)?;
            launch.environment.retain(|(key, _)| key != "PATH");
            launch.environment.push(("PATH".into(), updated));
        }
        ensure!(
            binding.listen.ip().is_loopback() || binding.https_origin.is_some(),
            "non-loopback HTTPS requires an explicit --https-origin"
        );
        ensure!(
            !binding.listen.ip().is_loopback() || *binding.listen.ip() == Ipv4Addr::LOCALHOST,
            "use 127.0.0.1 for loopback HTTPS"
        );
        ensure!(
            binding.https_origin.is_none() || binding.listen.port() != 0,
            "an explicit HTTPS origin requires a fixed listener port"
        );

        let local_available =
            binding.listen.ip().is_loopback() || binding.listen.ip().is_unspecified();
        let mut names = Vec::new();
        if local_available {
            names.push(Ipv4Addr::LOCALHOST.to_string());
        }
        if let Some(origin) = &binding.https_origin {
            names.push(origin.host().to_owned());
        }
        let identity = HttpsIdentity::load(&store, names)?;
        let auth = Arc::new(Authentication::new(Account::load(&store)?));

        let listener = StdTcpListener::bind(binding.listen).context("bind HTTPS server")?;
        listener.set_nonblocking(true)?;
        let address = listener.local_addr()?;
        let local_host = local_available.then(|| web::loopback_host(address.port()));
        let url = match &local_host {
            Some(host) => format!("https://{host}/"),
            None => format!(
                "{}/",
                binding
                    .https_origin
                    .as_ref()
                    .context("HTTPS origin required")?
                    .origin()
            ),
        };
        let socket_guard = listener
            .try_clone()
            .context("protect HTTPS listener ownership")?;
        let engine = SessionEngine::new(store, program.identity, prefix)
            .with_environment(launch.environment)
            .with_supervisor(launch.supervisor)
            .with_executable_override(selected_executable);
        let engine = Arc::new(engine);
        let app = web::application_router_with_binding(
            auth.clone(),
            engine.clone(),
            local_host,
            ui,
            picker.clone(),
            binding.https_origin,
        );
        let shutdown = axum_server::Handle::new();
        let tls = axum_server::tls_rustls::RustlsConfig::from_config(identity.config);
        let mut server = axum_server::from_tcp_rustls(listener, tls)?.handle(shutdown.clone());
        server
            .http_builder()
            .http1()
            .header_read_timeout(Duration::from_secs(10));
        let task = tokio::spawn(server.serve(app.into_make_service()));
        Ok(Self {
            auth,
            engine,
            address,
            url,
            ca: identity.ca,
            socket_guard: Some(socket_guard),
            shutdown: Some(shutdown),
            task: Some(task),
            picker,
        })
    }

    pub fn address(&self) -> SocketAddr {
        self.address
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn ca_certificate(&self) -> &rustls::pki_types::CertificateDer<'static> {
        &self.ca
    }

    pub fn is_running(&self) -> bool {
        self.task.as_ref().is_some_and(|task| !task.is_finished())
    }

    pub async fn open_browser(&self) -> Result<()> {
        ensure!(self.is_running(), "HTTPS server is not running");
        browser::open_chrome(&self.url).await
    }

    pub async fn shutdown(&mut self) -> Result<()> {
        if let Some(picker) = &self.picker {
            picker.shutdown();
        }
        let auth_result = self.auth.revoke_all();
        if let Some(handle) = self.shutdown.take() {
            handle.graceful_shutdown(Some(Duration::from_secs(3)));
        }
        let engine_result = self.engine.shutdown().await;
        let server_result = if let Some(mut task) = self.task.take() {
            match tokio::time::timeout(Duration::from_secs(5), &mut task).await {
                Ok(Ok(result)) => result.context("HTTPS server stopped with an error"),
                Ok(Err(error)) => Err(error).context("HTTPS server task failed"),
                Err(_) => {
                    task.abort();
                    anyhow::bail!("HTTPS server did not stop within the time limit")
                }
            }
        } else {
            Ok(())
        };
        self.socket_guard.take();
        auth_result?;
        engine_result?;
        server_result
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        if let Some(picker) = &self.picker {
            picker.shutdown();
        }
        let _ = self.auth.revoke_all();
        if let Some(handle) = self.shutdown.take() {
            handle.shutdown();
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use serde_json::{Value, json};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn selected_copilot_survives_restart_without_replacing_session_identity() -> Result<()> {
        use crate::{desktop::set_copilot_for_stopped_preview, provider::CopilotLaunch};
        use std::os::unix::fs::PermissionsExt;
        use std::path::Path;
        let temp = tempfile::tempdir()?;
        let data = temp.path().join("data");
        let workspace = temp.path().join("workspace");
        let executable = temp.path().join("selected copilot.mjs");
        let sessions = temp.path().join("fake-sessions.json");
        let fallback_dir = temp.path().join("fallback-bin");
        let fallback_marker = temp.path().join("unexpected-fallback");
        std::fs::create_dir(&workspace)?;
        std::fs::create_dir(&fallback_dir)?;
        let fallback = fallback_dir.join("copilot");
        std::fs::write(
            &fallback,
            b"#!/bin/sh\nprintf hit > \"$FAKE_FALLBACK_MARKER\"\nexit 90\n",
        )?;
        std::fs::set_permissions(&fallback, std::fs::Permissions::from_mode(0o700))?;
        let node_directory = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .find(|directory| directory.join("node").is_file())
            .context("Node is required for the synthetic ACP")?;
        let test_path = std::env::join_paths([
            fallback_dir.as_path(),
            node_directory.as_path(),
            Path::new("/usr/bin"),
            Path::new("/bin"),
        ])?;
        let script = std::fs::read(std::env::current_dir()?.join("test/fake-copilot.mjs"))?;
        let mut program = b"#!/usr/bin/env node\n".to_vec();
        program.extend(script);
        std::fs::write(&executable, program)?;
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))?;
        crate::preview::prepare_data_directory(&data)?;
        let store = Store::open(&data)?;
        store.add_workspace(&workspace)?;
        assert!(set_copilot_for_stopped_preview(&data, Some(&executable)).is_err());
        drop(store);
        set_copilot_for_stopped_preview(&data, Some(&executable))?;
        assert_eq!(
            Store::open_existing(&data)?.copilot_executable_preference()?,
            Some(executable.clone())
        );

        let options = || AgentLaunchOptions {
            environment: vec![
                ("PATH".into(), test_path.clone()),
                (
                    "FAKE_SESSION_FILE".into(),
                    sessions.clone().into_os_string(),
                ),
                (
                    "FAKE_FALLBACK_MARKER".into(),
                    fallback_marker.clone().into_os_string(),
                ),
            ],
            supervisor: None,
        };
        let start = |store| {
            RunningServer::start_with_ui_picker_and_launch(
                store,
                "copilot".into(),
                vec![],
                0,
                web::UiMode::ExistingPreview,
                None,
                options(),
            )
        };
        let mut server = start(Store::open_existing(&data)?).await?;
        let _subscription = server.engine.subscribe().await;
        server
            .engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        let row_id = server.engine.snapshot().await["active"]["rowId"]
            .as_i64()
            .context("saved session row unavailable")?;
        server.shutdown().await?;
        drop(server);

        let mut server = start(Store::open_existing(&data)?).await?;
        let _subscription = server.engine.subscribe().await;
        server
            .engine
            .open_existing(row_id, CopilotLaunch::default(), None)
            .await?;
        server.shutdown().await?;
        drop(server);

        let moved = temp.path().join("moved copilot.mjs");
        std::fs::rename(&executable, &moved)?;
        let mut server = start(Store::open_existing(&data)?).await?;
        let _subscription = server.engine.subscribe().await;
        assert!(
            server
                .engine
                .open_new(&workspace, CopilotLaunch::default())
                .await
                .is_err()
        );
        assert!(!fallback_marker.exists());
        server.shutdown().await?;
        drop(server);
        assert_eq!(
            Store::open_existing(&data)?.copilot_executable_preference()?,
            Some(executable)
        );
        set_copilot_for_stopped_preview(&data, None)?;
        assert_eq!(
            Store::open_existing(&data)?.copilot_executable_preference()?,
            None
        );

        // The Windows launcher selects an executable independently from the
        // profile: changing paths must retain existing sessions.
        let mut server = RunningServer::start_with_copilot_launcher(
            Store::open_existing(&data)?,
            moved.clone().into_os_string(),
            vec![],
            0,
            web::UiMode::ExistingPreview,
            None,
            options(),
        )
        .await?;
        let _subscription = server.engine.subscribe().await;
        server
            .engine
            .open_existing(row_id, CopilotLaunch::default(), None)
            .await?;
        server
            .engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        server.shutdown().await?;
        drop(server);
        assert_eq!(
            Store::open_existing(&data)?
                .copilot_profile_command()?
                .as_deref(),
            Some("copilot")
        );

        // Older previews could already have stored an explicit path as the
        // profile identity; retain it while selecting a new executable.
        let legacy_data = temp.path().join("legacy-data");
        crate::preview::prepare_data_directory(&legacy_data)?;
        let legacy_store = Store::open(&legacy_data)?;
        legacy_store.add_workspace(&workspace)?;
        legacy_store.upsert_agent("copilot", "copilot", "C:\\old\\copilot.exe")?;
        legacy_store.set_copilot_executable_preference(Some(&moved))?;
        let mut server = start(legacy_store).await?;
        let _subscription = server.engine.subscribe().await;
        server
            .engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        let legacy_row = server.engine.snapshot().await["active"]["rowId"]
            .as_i64()
            .context("legacy session row unavailable")?;
        server.shutdown().await?;
        drop(server);

        // The source launcher with its default executable must honor the
        // saved choice even when an old profile contains a different path.
        let mut server = RunningServer::start_with_copilot_launcher(
            Store::open_existing(&legacy_data)?,
            "copilot".into(),
            vec![],
            0,
            web::UiMode::ExistingPreview,
            None,
            options(),
        )
        .await?;
        let _subscription = server.engine.subscribe().await;
        server
            .engine
            .open_existing(legacy_row, CopilotLaunch::default(), None)
            .await?;
        server.shutdown().await?;
        drop(server);

        // An explicit source-launcher path also preserves the same session.
        let mut server = RunningServer::start_with_copilot_launcher(
            Store::open_existing(&legacy_data)?,
            moved.into_os_string(),
            vec![],
            0,
            web::UiMode::ExistingPreview,
            None,
            options(),
        )
        .await?;
        let _subscription = server.engine.subscribe().await;
        server
            .engine
            .open_existing(legacy_row, CopilotLaunch::default(), None)
            .await?;
        server.shutdown().await?;
        drop(server);
        assert_eq!(
            Store::open_existing(&legacy_data)?
                .copilot_profile_command()?
                .as_deref(),
            Some("C:\\old\\copilot.exe")
        );
        Ok(())
    }

    #[cfg(unix)]
    async fn http_request(
        server: &RunningServer,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: &str,
    ) -> Result<(u16, Vec<u8>)> {
        let address = server.address();
        let mut stream = crate::https_test::connect(server).await?;
        let credential = token
            .map(|token| format!("X-Copilot-Local-Token: {token}\r\n"))
            .unwrap_or_default();
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {address}\r\nOrigin: https://{address}\r\n{credential}X-Acp-Login: 1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await?;
        let mut response = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut response)).await??;
        let boundary = response
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .context("missing HTTP headers")?;
        let headers = std::str::from_utf8(&response[..boundary])?;
        let status: u16 = headers
            .lines()
            .next()
            .context("missing HTTP status")?
            .split_whitespace()
            .nth(1)
            .context("invalid HTTP status")?
            .parse()?;
        let body = &response[boundary + 4..];
        if headers
            .to_ascii_lowercase()
            .contains("transfer-encoding: chunked")
        {
            let mut output = Vec::new();
            let mut remaining = body;
            loop {
                let end = remaining
                    .windows(2)
                    .position(|window| window == b"\r\n")
                    .context("invalid chunk header")?;
                let length = usize::from_str_radix(
                    std::str::from_utf8(&remaining[..end])?
                        .split(';')
                        .next()
                        .context("missing chunk size")?,
                    16,
                )?;
                remaining = &remaining[end + 2..];
                if length == 0 {
                    break;
                }
                ensure!(
                    remaining.len() >= length + 2 && &remaining[length..length + 2] == b"\r\n",
                    "invalid chunk body"
                );
                output.extend_from_slice(&remaining[..length]);
                remaining = &remaining[length + 2..];
            }
            Ok((status, output))
        } else {
            Ok((status, body.to_vec()))
        }
    }

    #[tokio::test]
    async fn server_is_loopback_and_shutdown_revokes_and_releases_port() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let store = Store::open(&temp.path().join("data"))?;
        let mut server = RunningServer::start(store, OsString::from("unused"), vec![], 0).await?;
        let address = server.address();
        assert!(address.ip().is_loopback());
        let now = Instant::now();
        let token = server.auth.issue_session(&address.to_string(), now)?;
        let mut stream = crate::https_test::connect(&server).await?;
        stream.write_all(format!("GET /api/health HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Copilot-Local-Token: {}\r\nConnection: close\r\n\r\n", address.port(), token).as_bytes()).await?;
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).await?;
        assert!(bytes.starts_with(b"HTTP/1.1 200"));
        server.shutdown().await?;
        assert!(server.auth.authenticate(&token, Instant::now()).is_err());
        // Another parallel test may immediately bind this now-free ephemeral
        // port; inspect our own handles instead of connecting to an unknown
        // process after shutdown.
        assert!(server.socket_guard.is_none());
        assert!(server.task.is_none());
        assert!(server.shutdown.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn https_rejects_untrusted_identity_wrong_name_and_plain_http() -> Result<()> {
        use rustls::{ClientConfig, RootCertStore, pki_types::ServerName};
        use tokio::net::TcpStream;
        use tokio_rustls::TlsConnector;

        let temp = tempfile::tempdir()?;
        let mut server = RunningServer::start(
            Store::open(&temp.path().join("data"))?,
            "unused".into(),
            vec![],
            0,
        )
        .await?;
        let address = server.address();

        let config =
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()?
                .with_root_certificates(RootCertStore::empty())
                .with_no_client_auth();
        let untrusted = TlsConnector::from(Arc::new(config))
            .connect(
                ServerName::from(address.ip()),
                TcpStream::connect(address).await?,
            )
            .await;
        assert!(untrusted.is_err());

        let trusted =
            TlsConnector::from(crate::https_test::client_config(server.ca_certificate())?);
        let wrong_name = trusted
            .connect(
                ServerName::try_from("other.example")?,
                TcpStream::connect(address).await?,
            )
            .await;
        assert!(wrong_name.is_err());

        let mut clear = TcpStream::connect(address).await?;
        clear
            .write_all(
                format!("GET / HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            )
            .await?;
        let mut response = [0_u8; 8];
        let read = tokio::time::timeout(Duration::from_secs(2), clear.read(&mut response)).await?;
        assert!(read.is_err() || !response.starts_with(b"HTTP/"));
        assert!(crate::https_test::connect(&server).await.is_ok());
        server.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn guard_prevents_port_takeover_after_server_task_failure() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let store = Store::open(&temp.path().join("data"))?;
        let mut server = RunningServer::start(store, OsString::from("unused"), vec![], 0).await?;
        let address = server.address();
        let task = server.task.take().unwrap();
        task.abort();
        let _ = task.await;
        assert!(StdTcpListener::bind(address).is_err());
        assert!(server.open_browser().await.is_err());
        drop(server);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn existing_interface_real_listener_authenticates_and_runs_fake_agent() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let project = temp.path().join("project");
        std::fs::create_dir(&project)?;
        let project = std::fs::canonicalize(project)?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&project)?;
        let password = "synthetic web passphrase";
        Account::set(&store, "fixture".to_owned(), password)?;

        let mut prefix: Vec<OsString> = Vec::new();
        for key in std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_") || key == "NODE_OPTIONS" || key == "NODE_PATH")
        {
            prefix.extend([OsString::from("-u"), OsString::from(key)]);
        }
        prefix.push(
            format!(
                "FAKE_SESSION_FILE={}",
                temp.path().join("fake-sessions.json").display()
            )
            .into(),
        );
        prefix.push("node".into());
        prefix.push(
            std::env::current_dir()?
                .join("test/fake-copilot.mjs")
                .into_os_string(),
        );
        let mut server = RunningServer::start_with_ui(
            store,
            "/usr/bin/env".into(),
            prefix,
            0,
            web::UiMode::ExistingPreview,
        )
        .await?;
        let address = server.address();
        let (status, html) = http_request(&server, "GET", "/", None, "").await?;
        assert_eq!(status, 200);
        assert!(std::str::from_utf8(&html)?.contains("src=\"/app.mjs\""));
        assert_eq!(
            http_request(&server, "GET", "/api/state", None, "")
                .await?
                .0,
            401
        );
        let login = json!({"id":"fixture", "password":password}).to_string();
        let (status, body) = http_request(&server, "POST", "/api/auth/login", None, &login).await?;
        assert_eq!(status, 200);
        let body: Value = serde_json::from_slice(&body)?;
        let token = body["token"]
            .as_str()
            .context("missing synthetic session token")?;
        let mut events = crate::https_test::connect(&server).await?;
        events.write_all(format!("GET /api/events HTTP/1.1\r\nHost: {address}\r\nOrigin: https://{address}\r\nX-Copilot-Local-Token: {token}\r\nConnection: keep-alive\r\n\r\n").as_bytes()).await?;
        let mut received = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut buffer = [0_u8; 4096];
            loop {
                let count = events.read(&mut buffer).await?;
                ensure!(
                    count > 0 && received.len() < 128 * 1024,
                    "event stream closed before snapshot"
                );
                received.extend_from_slice(&buffer[..count]);
                if received
                    .windows(b"event: snapshot".len())
                    .any(|part| part == b"event: snapshot")
                {
                    return Ok::<_, anyhow::Error>(());
                }
            }
        })
        .await??;
        let (status, body) = http_request(
            &server,
            "POST",
            "/api/open",
            Some(token),
            &json!({"target":null,"cwd":project}).to_string(),
        )
        .await?;
        assert_eq!(status, 200);
        let target: Value = serde_json::from_slice(&body)?;
        let prompt = json!({"target":target,"operationId":uuid::Uuid::new_v4().to_string(),"text":"no-permission synthetic listener check"});
        assert_eq!(
            http_request(
                &server,
                "POST",
                "/api/prompt",
                Some(token),
                &prompt.to_string()
            )
            .await?
            .0,
            202
        );
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if server.engine.snapshot().await["phase"] == "idle" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        let (status, state) = http_request(&server, "GET", "/api/state", Some(token), "").await?;
        assert_eq!(status, 200);
        let state: Value = serde_json::from_slice(&state)?;
        let active = &state["active"];
        let history_url = format!(
            "/api/history?rowId={}&agentProfileId={}&agentSessionId={}",
            active["rowId"].as_i64().context("missing row")?,
            active["agentProfileId"]
                .as_str()
                .context("missing profile")?,
            active["sessionId"].as_str().context("missing session")?
        );
        let (status, history) = http_request(&server, "GET", &history_url, Some(token), "").await?;
        assert_eq!(status, 200);
        let history = std::str::from_utf8(&history)?;
        assert!(history.contains("no-permission synthetic listener check"));
        assert!(history.contains("Fixture did not execute any tool."));
        drop(events);
        server.shutdown().await?;
        Ok(())
    }
}
