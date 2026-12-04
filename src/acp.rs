//! Bounded, bidirectional ACP v1 transport over a child process's stdio.

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
#[cfg(not(windows))]
use tokio::process::Command;
use tokio::process::{Child, ChildStdin};
use tokio::sync::{Mutex, mpsc, oneshot, watch};

pub(crate) const MAX_MESSAGE: usize = 16 * 1024 * 1024;
const MAX_EVENTS: usize = 512;
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_REQUEST_INTERACTION: Duration = Duration::from_secs(300);
// JSON-RPC IDs cross into agents that may use JavaScript numbers.
const MAX_REQUEST_ID: u64 = 9_007_199_254_740_991;
type Pending = Arc<std::sync::Mutex<HashMap<u64, PendingRequest>>>;
type Writer = Arc<Mutex<Option<ChildStdin>>>;

fn require_implemented_process_lifecycle(is_windows: bool, supervised: bool) -> Result<()> {
    ensure!(
        !is_windows || supervised,
        "Windows ACP requires supervision; no agent was started"
    );
    Ok(())
}

struct PendingRequest {
    reply: oneshot::Sender<std::result::Result<Value, RequestFailure>>,
    method: String,
    request_scoped: bool,
    interactions: watch::Sender<usize>,
}

/// A form's parent is identified on the same connection and remains live only
/// until its response, timeout, cancellation, or connection shutdown.
pub(crate) struct PendingRequestScope {
    pending: Pending,
    id: u64,
    method: String,
    lifetime: watch::Receiver<usize>,
}

impl PendingRequestScope {
    pub(crate) fn method(&self) -> &str {
        &self.method
    }
    pub(crate) fn is_live(&self) -> bool {
        self.lifetime.has_changed().is_ok()
    }
    pub(crate) fn lifetime(&self) -> watch::Receiver<usize> {
        self.lifetime.clone()
    }
}

impl Drop for PendingRequestScope {
    fn drop(&mut self) {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(request) = pending.get_mut(&self.id) {
            let active = *request.interactions.borrow();
            request.interactions.send_replace(active.saturating_sub(1));
        }
    }
}

fn allocate_request_id(next: &AtomicU64) -> Result<u64> {
    next.try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
        if value <= MAX_REQUEST_ID {
            Some(value + 1)
        } else {
            None
        }
    })
    .map_err(|_| anyhow::anyhow!("ACP request IDs exhausted; reconnect the agent"))
}
#[cfg(any(target_os = "macos", target_os = "linux"))]
type SupervisorControl = Arc<std::sync::Mutex<Option<std::os::unix::net::UnixStream>>>;

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn release_supervisor(control: &Option<SupervisorControl>) -> bool {
    if let Some(control) = control {
        control
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        true
    } else {
        false
    }
}

#[cfg(target_os = "macos")]
fn request_supervisor_eof(control: &Option<SupervisorControl>) {
    use std::io::Write;
    if let Some(control) = control
        && let Some(socket) = control
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
    {
        let _ = socket.set_write_timeout(Some(Duration::from_millis(100)));
        let _ = socket.write_all(&[crate::supervised_acp_stdio::ORDERLY_EOF]);
    }
}

#[derive(Debug)]
enum RequestFailure {
    Transport(AcpCloseReason),
    Remote(i64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AcpCloseReason {
    Connection,
    MessageLimit,
    InvalidMessage,
    EventProcessing,
}

/// A prior agent may still be running, so a new one must not be started.
#[derive(Debug)]
pub struct AcpProcessCleanupUnconfirmed;

impl std::fmt::Display for AcpProcessCleanupUnconfirmed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("The previous agent process could not be confirmed stopped. Check its state before restarting.")
    }
}

impl std::error::Error for AcpProcessCleanupUnconfirmed {}

pub(crate) struct ProcessLease {
    unconfirmed: Arc<AtomicBool>,
    confirmed: AtomicBool,
}

#[derive(Default)]
pub(crate) struct ProcessTracking {
    pub(crate) cleanup: Option<Arc<AtomicBool>>,
    pub(crate) receipt: Option<crate::launch_receipts::Receipt>,
}

impl ProcessLease {
    pub(crate) fn begin(unconfirmed: Arc<AtomicBool>) -> Result<Self> {
        unconfirmed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| AcpProcessCleanupUnconfirmed)?;
        Ok(Self {
            unconfirmed,
            confirmed: AtomicBool::new(false),
        })
    }

    pub(crate) fn confirm(&self) {
        // A second close on an old peer must never clear a newer peer's lease.
        if !self.confirmed.swap(true, Ordering::AcqRel) {
            self.unconfirmed.store(false, Ordering::Release);
        }
    }
}

impl std::fmt::Display for AcpCloseReason {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Connection => "ACP connection closed or failed.",
            Self::MessageLimit => "An ACP message exceeded the size limit.",
            Self::InvalidMessage => "The agent sent an incomplete or invalid ACP message.",
            Self::EventProcessing => "An ACP event could not be processed.",
        })
    }
}

impl std::error::Error for AcpCloseReason {}

#[derive(Debug)]
pub struct AcpRequestTimeout;

impl std::fmt::Display for AcpRequestTimeout {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ACP request timed out; the operation was not retried.")
    }
}

impl std::error::Error for AcpRequestTimeout {}

pub(crate) struct PendingResponse {
    id: u64,
    receiver: Option<oneshot::Receiver<std::result::Result<Value, RequestFailure>>>,
    pending: Pending,
    interactions: watch::Receiver<usize>,
}

impl Drop for PendingResponse {
    fn drop(&mut self) {
        // A cancelled caller must not leave a request appearing live until an
        // untrusted peer eventually responds (which might never happen).
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.id);
    }
}

impl PendingResponse {
    pub(crate) async fn wait(self, timeout: Option<Duration>) -> Result<Value> {
        self.wait_with_interaction_limit(timeout, MAX_REQUEST_INTERACTION)
            .await
    }

    async fn wait_with_interaction_limit(
        mut self,
        timeout: Option<Duration>,
        interaction_limit: Duration,
    ) -> Result<Value> {
        let receiver = self
            .receiver
            .take()
            .context("ACP response already consumed")?;
        let result = match timeout {
            Some(limit) => {
                let mut receiver = receiver;
                let started = tokio::time::Instant::now();
                let hard_deadline = started + limit + interaction_limit;
                let mut idle_deadline = started + limit;
                loop {
                    let active = *self.interactions.borrow_and_update();
                    let deadline = if active > 0 {
                        hard_deadline
                    } else {
                        idle_deadline.min(hard_deadline)
                    };
                    tokio::select! {
                        result = &mut receiver => break result,
                        changed = self.interactions.changed() => {
                            if changed.is_err() { break receiver.await; }
                            if *self.interactions.borrow() == 0 {
                                idle_deadline = (tokio::time::Instant::now() + limit).min(hard_deadline);
                            }
                        }
                        _ = tokio::time::sleep_until(deadline) => return Err(AcpRequestTimeout.into()),
                    }
                }
            }
            None => receiver.await,
        };
        match result {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(RequestFailure::Transport(reason))) => Err(reason.into()),
            Ok(Err(RequestFailure::Remote(code))) => Err(AcpRemoteError { code }.into()),
            Err(_) => Err(AcpCloseReason::Connection.into()),
        }
    }
}

#[derive(Debug)]
pub struct AcpRemoteError {
    pub code: i64,
}
impl std::fmt::Display for AcpRemoteError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "ACP request failed with code {}", self.code)
    }
}
impl std::error::Error for AcpRemoteError {}

#[derive(Debug)]
pub enum AcpEvent {
    Notification {
        method: String,
        params: Value,
        ack: EventAcknowledgement,
    },
    PermissionRequest {
        id: Value,
        params: Value,
        ack: EventAcknowledgement,
    },
    FormRequest {
        id: Value,
        params: Value,
        ack: EventAcknowledgement,
    },
    Closed {
        reason: AcpCloseReason,
    },
}

/// An event must be durably handled before a later RPC response is delivered.
/// Dropping it without acknowledgement fails the connection closed.
#[derive(Debug)]
pub struct EventAcknowledgement(Option<oneshot::Sender<()>>);

impl EventAcknowledgement {
    pub fn processed(mut self) {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(());
        }
    }
}

async fn dispatch_event(
    events: &mpsc::Sender<AcpEvent>,
    make: impl FnOnce(EventAcknowledgement) -> AcpEvent,
) -> Result<()> {
    let (sender, receiver) = oneshot::channel();
    events
        .try_send(make(EventAcknowledgement(Some(sender))))
        .context("ACP event consumer unavailable or too slow")?;
    tokio::time::timeout(Duration::from_secs(30), receiver)
        .await
        .context("ACP event processing timed out")?
        .context("ACP event was not acknowledged")?;
    Ok(())
}

pub struct AcpConnection {
    writer: Writer,
    pending: Pending,
    next_id: AtomicU64,
    closed: Arc<AtomicBool>,
    form_enabled: Arc<AtomicBool>,
    child: Arc<Mutex<Child>>,
    process_lease: Option<ProcessLease>,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    supervisor_control: Option<SupervisorControl>,
    #[cfg(windows)]
    supervisor_stop: watch::Sender<bool>,
    #[cfg(all(test, unix))]
    agent_pid: Option<u32>,
}

async fn write_message(writer: &Writer, value: &Value) -> Result<()> {
    write_message_with_timeout(writer, value, WRITE_TIMEOUT).await
}

async fn write_message_with_timeout(
    writer: &Writer,
    value: &Value,
    timeout: Duration,
) -> Result<()> {
    let mut data = serde_json::to_vec(value)?;
    ensure!(
        data.len() < MAX_MESSAGE,
        "outgoing ACP message exceeds limit"
    );
    data.push(b'\n');
    // `write_all` is not cancellation safe: dropping it after a partial write
    // would splice a later JSON message onto an incomplete line. Once writing
    // has reserved the writer, a separate task finishes the frame. If the
    // caller is cancelled while still waiting for the writer, the queued frame
    // is skipped. Once reserved, delivery must be treated as unknown.
    struct WriteInterest(Arc<AtomicBool>);
    impl Drop for WriteInterest {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }
    let alive = Arc::new(AtomicBool::new(true));
    let _interest = WriteInterest(alive.clone());
    let writer = writer.clone();
    let deadline = tokio::time::Instant::now() + timeout;
    tokio::spawn(async move {
        let mut output = tokio::time::timeout_at(deadline, writer.lock())
            .await
            .context("ACP write queue timed out")?;
        ensure!(
            alive.load(Ordering::Acquire),
            "ACP write was cancelled before starting"
        );
        let result = match tokio::time::timeout_at(
            deadline,
            output
                .as_mut()
                .context("ACP input is closed")?
                .write_all(&data),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "ACP write timed out",
            )),
        };
        if result.is_err() {
            // The peer may have received only a prefix; never append another
            // frame to an input stream whose boundary is now uncertain.
            output.take();
        }
        result.context("write ACP message")
    })
    .await
    .context("ACP write task failed")?
}

fn fail_pending(pending: &Pending, reason: AcpCloseReason) {
    let replies: Vec<_> = pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .drain()
        .map(|(_, request)| request.reply)
        .collect();
    for reply in replies {
        let _ = reply.send(Err(RequestFailure::Transport(reason)));
    }
}

impl AcpConnection {
    /// Enable only when the same connection advertises form support and its
    /// consumer can safely handle the complete request lifecycle.
    pub(crate) fn enable_form_elicitation(&self) {
        self.form_enabled.store(true, Ordering::Release);
    }

    /// Validate a parent request on this connection and keep its deadline
    /// active while a bounded setup form is being answered.
    pub(crate) fn enter_request_scope(&self, parent: &Value) -> Option<PendingRequestScope> {
        let id = parent.as_u64()?;
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let request = pending.get_mut(&id)?;
        if !request.request_scoped {
            return None;
        }
        let active = (*request.interactions.borrow()).checked_add(1)?;
        request.interactions.send_replace(active);
        Some(PendingRequestScope {
            pending: self.pending.clone(),
            id,
            method: request.method.clone(),
            lifetime: request.interactions.subscribe(),
        })
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) async fn lock_writer_for_test(
        &self,
    ) -> tokio::sync::MutexGuard<'_, Option<ChildStdin>> {
        self.writer.lock().await
    }

    #[cfg(test)]
    pub(crate) async fn child_exited_for_test(&self) -> std::io::Result<bool> {
        Ok(self.child.lock().await.try_wait()?.is_some())
    }

    #[cfg(all(test, unix))]
    pub(crate) async fn child_id_for_test(&self) -> Option<u32> {
        self.agent_pid
    }

    #[cfg(all(test, unix))]
    pub(crate) async fn supervisor_id_for_test(&self) -> Option<u32> {
        self.child.lock().await.id()
    }

    /// Launch an executable directly, without a shell. Provider-specific
    /// environment sanitization belongs to the provider adapter.
    pub fn spawn(
        program: &OsStr,
        arguments: &[impl AsRef<OsStr>],
        cwd: &Path,
        remove_env: &[OsString],
    ) -> Result<(Self, mpsc::Receiver<AcpEvent>)> {
        Self::spawn_with_env(program, arguments, cwd, remove_env, &[])
    }

    /// As above, with explicit per-child overrides, never process-wide changes.
    pub fn spawn_with_env(
        program: &OsStr,
        arguments: &[impl AsRef<OsStr>],
        cwd: &Path,
        remove_env: &[OsString],
        override_env: &[(OsString, OsString)],
    ) -> Result<(Self, mpsc::Receiver<AcpEvent>)> {
        Self::spawn_with_env_and_supervisor(
            program,
            arguments,
            cwd,
            remove_env,
            override_env,
            None,
            ProcessTracking::default(),
        )
    }

    /// The trusted launcher supplies its own absolute executable as supervisor.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn spawn_supervised(
        supervisor: &Path,
        program: &OsStr,
        arguments: &[impl AsRef<OsStr>],
        cwd: &Path,
        remove_env: &[OsString],
        override_env: &[(OsString, OsString)],
    ) -> Result<(Self, mpsc::Receiver<AcpEvent>)> {
        Self::spawn_with_env_and_supervisor(
            program,
            arguments,
            cwd,
            remove_env,
            override_env,
            Some(supervisor),
            ProcessTracking::default(),
        )
    }

    pub(crate) fn spawn_with_env_and_supervisor(
        program: &OsStr,
        arguments: &[impl AsRef<OsStr>],
        cwd: &Path,
        remove_env: &[OsString],
        override_env: &[(OsString, OsString)],
        supervisor: Option<&Path>,
        tracking: ProcessTracking,
    ) -> Result<(Self, mpsc::Receiver<AcpEvent>)> {
        let ProcessTracking {
            cleanup: process_tracker,
            mut receipt,
        } = tracking;
        // Direct Child::kill does not establish that Windows descendants have
        // stopped; only the launcher's Job Object helper may start an agent.
        require_implemented_process_lifecycle(cfg!(windows), supervisor.is_some())?;
        ensure!(
            receipt.is_none() || supervisor.is_some(),
            "process receipt requires a supervisor"
        );
        ensure!(
            cwd.is_absolute() && cwd.is_dir(),
            "ACP working directory must be an existing absolute directory"
        );
        let program =
            crate::native_process::resolve_for_workspace(program, remove_env, override_env, cwd)
                .context("resolve ACP executable")?;
        let arguments = arguments
            .iter()
            .map(|arg| arg.as_ref().to_os_string())
            .collect::<Vec<_>>();
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let (mut command, mut supervisor_control, child_control) = if let Some(path) = supervisor {
            let (command, control, child) =
                crate::agent_supervisor::prepare(path, &program, &arguments, receipt.as_ref())?;
            (command, Some(control), Some(child))
        } else {
            let mut command = Command::new(&program);
            command.args(&arguments);
            (command, None, None)
        };
        #[cfg(windows)]
        let mut command = crate::windows_supervisor::prepare(
            supervisor.context("Windows agent supervisor unavailable")?,
            &program,
            &arguments,
            false,
            receipt.as_ref(),
        )?;
        #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
        let mut command = {
            ensure!(
                supervisor.is_none(),
                "agent supervision is unavailable on this platform"
            );
            let mut command = Command::new(&program);
            command.args(&arguments);
            command
        };
        command
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // A supervised child must receive control-socket EOF rather than
            // being killed before it can stop its own agent process group.
            .kill_on_drop(supervisor.is_none());
        for key in remove_env {
            command.env_remove(key);
        }
        for (key, value) in override_env {
            command.env(key, value);
        }
        #[cfg(unix)]
        command.env(
            "PATH",
            crate::native_process::unix_path_for_workspace(remove_env, override_env, cwd)?,
        );
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if let Some(control) = &child_control {
            crate::agent_supervisor::reserve_control_environment(
                &mut command,
                control,
                receipt.as_ref(),
            );
            #[cfg(target_os = "macos")]
            crate::agent_supervisor::use_acp_stdio_relay(&mut command);
        }
        // Reserve ownership before spawning. If the transport or supervisor
        // fails after this point, dropping the peer alone cannot confirm exit.
        let process_lease = process_tracker.map(ProcessLease::begin).transpose()?;
        if let Some(receipt) = &mut receipt {
            receipt.arm();
        }
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                if let Some(lease) = &process_lease {
                    lease.confirm();
                }
                if let Some(receipt) = &mut receipt {
                    let _ = receipt.confirm_unstarted();
                }
                return Err(error).context("start ACP executable");
            }
        };
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        drop(child_control);
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let agent_pid = if let Some(control) = supervisor_control.as_mut() {
            match crate::agent_supervisor::finish_handshake(control) {
                Ok(pid) => Some(pid),
                Err(error) => {
                    if error
                        .downcast_ref::<crate::agent_supervisor::AgentStartRejected>()
                        .is_some()
                    {
                        if let Some(lease) = &process_lease {
                            lease.confirm();
                        }
                        return Err(error);
                    }
                    return Err(error.context(AcpProcessCleanupUnconfirmed));
                }
            }
        } else {
            child.id()
        };
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        let agent_pid = child.id();
        #[cfg(not(all(test, unix)))]
        let _ = agent_pid;
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let supervisor_control =
            supervisor_control.map(|control| Arc::new(std::sync::Mutex::new(Some(control))));
        let stdin = child.stdin.take().context("ACP stdin unavailable")?;
        let stdout = child.stdout.take().context("ACP stdout unavailable")?;
        let mut stderr = child.stderr.take().context("ACP stderr unavailable")?;
        // Never leave the child blocked on stderr. Diagnostics will be exposed
        // separately with explicit size and sensitive-data handling.
        #[cfg(windows)]
        let (supervisor_stop, mut stop_stderr) = watch::channel(false);
        #[cfg(windows)]
        tokio::spawn(async move {
            let mut sink = tokio::io::sink();
            tokio::select! {
                _ = tokio::io::copy(&mut stderr, &mut sink) => {},
                _ = stop_stderr.changed() => {},
            }
        });
        #[cfg(not(windows))]
        tokio::spawn(async move {
            let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
        });

        let writer = Arc::new(Mutex::new(Some(stdin)));
        let pending: Pending = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let form_enabled = Arc::new(AtomicBool::new(false));
        let child = Arc::new(Mutex::new(child));
        let (events, receiver) = mpsc::channel(MAX_EVENTS);
        let task_writer = writer.clone();
        let task_pending = pending.clone();
        let task_closed = closed.clone();
        let task_form_enabled = form_enabled.clone();
        #[cfg(not(windows))]
        let task_child = child.clone();
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let task_supervisor = supervisor_control.clone();
        #[cfg(windows)]
        let task_supervisor_stop = supervisor_stop.clone();

        tokio::spawn(async move {
            let mut reason = AcpCloseReason::Connection;
            let _ = async {
                let mut reader = BufReader::new(stdout);
                loop {
                    reason = AcpCloseReason::Connection;
                    let mut line = Vec::new();
                    let count = (&mut reader).take((MAX_MESSAGE + 1) as u64)
                        .read_until(b'\n', &mut line).await?;
                    if count == 0 { bail!("ACP protocol stream closed"); }
                    reason = AcpCloseReason::MessageLimit;
                    ensure!(line.len() <= MAX_MESSAGE, "incoming ACP message exceeds limit");
                    reason = AcpCloseReason::InvalidMessage;
                    ensure!(line.last() == Some(&b'\n'), "incomplete ACP message");
                    if line.iter().all(u8::is_ascii_whitespace) { continue; }
                    let msg: Value = serde_json::from_slice(&line).context("invalid ACP JSON")?;
                    let obj = msg.as_object().context("invalid JSON-RPC envelope")?;
                    ensure!(obj.get("jsonrpc").and_then(Value::as_str) == Some("2.0"), "invalid JSON-RPC version");
                    if let Some(id) = obj.get("id") {
                        ensure!(id.is_string() || id.is_i64() || id.is_u64() || id.is_null(), "invalid JSON-RPC ID");
                    }
                    if let Some(method) = obj.get("method") {
                        let method = method.as_str().context("invalid JSON-RPC method")?;
                        let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));
                        if let Some(id) = obj.get("id") {
                            if method == "session/request_permission" {
                                reason = AcpCloseReason::EventProcessing;
                                dispatch_event(&events, |ack| AcpEvent::PermissionRequest { id: id.clone(), params, ack }).await?;
                            } else if method == "elicitation/create" {
                                if task_form_enabled.load(Ordering::Acquire)
                                    && params.get("mode").and_then(Value::as_str) == Some("form") {
                                    reason = AcpCloseReason::EventProcessing;
                                    dispatch_event(&events, |ack| AcpEvent::FormRequest { id: id.clone(), params, ack }).await?;
                                } else {
                                    write_message(&task_writer, &json!({"jsonrpc":"2.0", "id":id,
                                        "error":{"code":-32602,"message":"Elicitation mode is not enabled"}})).await?;
                                }
                            } else {
                                reason = AcpCloseReason::Connection;
                                write_message(&task_writer, &json!({"jsonrpc":"2.0", "id":id,
                                    "error":{"code":-32601,"message":"Client method is not enabled"}})).await?;
                            }
                        } else {
                            reason = AcpCloseReason::EventProcessing;
                            dispatch_event(&events, |ack| AcpEvent::Notification { method: method.to_owned(), params, ack }).await?;
                        }
                        continue;
                    }
                    let id = obj.get("id").context("response is missing its ID")?;
                    let has_result = obj.contains_key("result");
                    let has_error = obj.contains_key("error");
                    ensure!(has_result != has_error, "invalid JSON-RPC response");
                    let result = if has_result {
                        Ok(obj["result"].clone())
                    } else {
                        let error = obj["error"].as_object().context("invalid ACP error")?;
                        let code = error.get("code").and_then(Value::as_i64).context("invalid ACP error code")?;
                        ensure!(error.get("message").and_then(Value::as_str).is_some(), "invalid ACP error message");
                        Err(RequestFailure::Remote(code))
                    };
                    if let Some(id) = id.as_u64()
                        && let Some(request) = task_pending.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&id)
                    {
                        let _ = request.reply.send(result);
                    }
                }
                #[allow(unreachable_code)]
                Ok::<(), anyhow::Error>(())
            }.await;
            task_closed.store(true, Ordering::Release);
            fail_pending(&task_pending, reason);
            let _ = events.try_send(AcpEvent::Closed { reason });
            // A bad protocol stream must not leave an agent running unattended.
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            if !release_supervisor(&task_supervisor) {
                let _ = task_child.lock().await.start_kill();
            }
            #[cfg(windows)]
            task_supervisor_stop.send_replace(true);
            #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
            let _ = task_child.lock().await.start_kill();
        });

        Ok((
            Self {
                writer,
                pending,
                next_id: AtomicU64::new(1),
                closed,
                form_enabled,
                child,
                process_lease,
                #[cfg(any(target_os = "macos", target_os = "linux"))]
                supervisor_control,
                #[cfg(windows)]
                supervisor_stop,
                #[cfg(all(test, unix))]
                agent_pid,
            },
            receiver,
        ))
    }

    pub async fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        self.request_inner(method, params, Some(timeout)).await
    }

    /// Prompt turns can run until the user stops them; a lost connection still
    /// resolves the request with an error and must never trigger an automatic retry.
    pub async fn request_without_timeout(&self, method: &str, params: Value) -> Result<Value> {
        self.request_inner(method, params, None).await
    }

    async fn request_inner(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> Result<Value> {
        self.start_request(method, params)
            .await?
            .wait(timeout)
            .await
    }

    /// Register and write a request before returning its response handle. The
    /// caller can order subsequent notifications after the completed write.
    pub(crate) async fn start_request(
        &self,
        method: &str,
        params: Value,
    ) -> Result<PendingResponse> {
        ensure!(!method.is_empty(), "ACP method is empty");
        let id = allocate_request_id(&self.next_id)?;
        let (tx, rx) = oneshot::channel();
        let (interactions, activity) = watch::channel(0);
        let request_scoped = matches!(
            method,
            "initialize" | "authenticate" | "session/new" | "session/list"
        ) && params.get("sessionId").is_none_or(Value::is_null);
        {
            let mut pending = self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Check while holding the same lock used to drain requests on EOF.
            ensure!(
                !self.closed.load(Ordering::Acquire),
                "ACP connection is closed"
            );
            pending.insert(
                id,
                PendingRequest {
                    reply: tx,
                    method: method.to_owned(),
                    request_scoped,
                    interactions,
                },
            );
        }
        let response = PendingResponse {
            id,
            receiver: Some(rx),
            pending: self.pending.clone(),
            interactions: activity,
        };
        write_message(
            &self.writer,
            &json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
        )
        .await?;
        Ok(response)
    }

    pub async fn notify(&self, method: &str, params: Value) -> Result<()> {
        ensure!(
            !self.closed.load(Ordering::Acquire),
            "ACP connection is closed"
        );
        write_message(
            &self.writer,
            &json!({"jsonrpc":"2.0","method":method,"params":params}),
        )
        .await
    }

    pub async fn respond(&self, id: Value, result: Value) -> Result<()> {
        ensure!(
            id.is_string() || id.is_i64() || id.is_u64() || id.is_null(),
            "invalid JSON-RPC ID"
        );
        ensure!(
            !self.closed.load(Ordering::Acquire),
            "ACP connection is closed"
        );
        write_message(
            &self.writer,
            &json!({"jsonrpc":"2.0","id":id,"result":result}),
        )
        .await
    }

    /// Best-effort synchronous termination for owner-drop paths.
    pub fn abort(&self) {
        self.closed.store(true, Ordering::Release);
        #[cfg(windows)]
        {
            self.supervisor_stop.send_replace(true);
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if release_supervisor(&self.supervisor_control) {
            return;
        }
        #[cfg(not(windows))]
        if let Ok(mut child) = self.child.try_lock() {
            let _ = child.start_kill();
        }
    }

    pub async fn close(&self) -> Result<()> {
        let first_close = !self.closed.swap(true, Ordering::AcqRel);
        if first_close {
            fail_pending(&self.pending, AcpCloseReason::Connection);
        }
        let mut child = self.child.lock().await;
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let supervised = self.supervisor_control.is_some();
        #[cfg(windows)]
        let supervised = true;
        #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
        let supervised = false;
        if let Some(status) = child.try_wait()? {
            ensure!(
                !supervised || status.success(),
                AcpProcessCleanupUnconfirmed
            );
            self.confirm_process_exit();
            return Ok(());
        }
        // Dropping the pipe sends EOF; AsyncWrite::shutdown on Tokio's Unix
        // ChildStdin is a no-op. Keep the child lock while waiting so the
        // stdout-reader cleanup cannot kill it before it has exited.
        if let Ok(mut stdin) =
            tokio::time::timeout(Duration::from_millis(250), self.writer.lock()).await
        {
            stdin.take();
            drop(stdin);
            #[cfg(target_os = "macos")]
            request_supervisor_eof(&self.supervisor_control);
            if let Ok(result) = tokio::time::timeout(Duration::from_secs(1), child.wait()).await {
                let status = result?;
                ensure!(
                    !supervised || status.success(),
                    AcpProcessCleanupUnconfirmed
                );
                self.confirm_process_exit();
                return Ok(());
            }
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if supervised {
            release_supervisor(&self.supervisor_control);
            let status = tokio::time::timeout(Duration::from_secs(3), child.wait())
                .await
                .map_err(|_| AcpProcessCleanupUnconfirmed)??;
            ensure!(status.success(), AcpProcessCleanupUnconfirmed);
            self.confirm_process_exit();
            return Ok(());
        }
        #[cfg(windows)]
        {
            self.supervisor_stop.send_replace(true);
            let status = tokio::time::timeout(Duration::from_secs(6), child.wait())
                .await
                .map_err(|_| AcpProcessCleanupUnconfirmed)??;
            ensure!(status.success(), AcpProcessCleanupUnconfirmed);
            self.confirm_process_exit();
            Ok(())
        }
        #[cfg(unix)]
        if let Some(pid) = child.id() {
            // SAFETY: this PID is the child created by this connection.
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGTERM);
            }
        }
        #[cfg(not(any(unix, windows)))]
        child.start_kill()?;
        #[cfg(not(windows))]
        match tokio::time::timeout(Duration::from_secs(2), child.wait()).await {
            Ok(result) => {
                result?;
            }
            Err(_) => {
                child.start_kill()?;
                child.wait().await?;
            }
        }
        #[cfg(not(windows))]
        {
            self.confirm_process_exit();
            Ok(())
        }
    }

    fn confirm_process_exit(&self) {
        if let Some(lease) = &self.process_lease {
            lease.confirm();
        }
    }
}

impl Drop for AcpConnection {
    fn drop(&mut self) {
        // Explicit close also reaps the process. On an unexpected drop, still
        // request termination instead of letting an agent run unattended.
        #[cfg(windows)]
        {
            self.supervisor_stop.send_replace(true);
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if release_supervisor(&self.supervisor_control) {
            return;
        }
        #[cfg(not(windows))]
        if let Ok(mut child) = self.child.try_lock() {
            let _ = child.start_kill();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    #[test]
    fn windows_lifecycle_guard_requires_supervision() {
        assert!(require_implemented_process_lifecycle(false, false).is_ok());
        assert!(require_implemented_process_lifecycle(true, true).is_ok());
        let error = require_implemented_process_lifecycle(true, false).unwrap_err();
        assert!(error.to_string().contains("no agent was started"));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_transport_refuses_before_resolving_or_reserving_a_process() -> Result<()> {
        let tracker = Arc::new(AtomicBool::new(false));
        let args: Vec<OsString> = Vec::new();
        let error = match AcpConnection::spawn_with_env_and_supervisor(
            OsStr::new("nonexistent-agent.exe"),
            &args,
            Path::new("relative-and-invalid"),
            &[],
            &[],
            None,
            ProcessTracking {
                cleanup: Some(tracker.clone()),
                receipt: None,
            },
        ) {
            Ok(_) => bail!("Windows transport unexpectedly started an agent"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("no agent was started"));
        assert!(!tracker.load(Ordering::Acquire));
        Ok(())
    }

    #[test]
    fn an_old_confirmed_lease_cannot_release_a_new_agent_lease() -> Result<()> {
        let tracker = Arc::new(AtomicBool::new(false));
        let first = ProcessLease::begin(tracker.clone())?;
        assert!(ProcessLease::begin(tracker.clone()).is_err());
        first.confirm();
        let second = ProcessLease::begin(tracker.clone())?;
        first.confirm();
        assert!(tracker.load(Ordering::Acquire));
        second.confirm();
        assert!(!tracker.load(Ordering::Acquire));
        Ok(())
    }

    #[test]
    fn outgoing_ids_do_not_wrap_or_exceed_the_acp_integer_range() -> Result<()> {
        let ids = AtomicU64::new(MAX_REQUEST_ID);
        assert_eq!(allocate_request_id(&ids)?, MAX_REQUEST_ID);
        assert!(allocate_request_id(&ids).is_err());
        assert!(allocate_request_id(&ids).is_err());
        Ok(())
    }

    fn fixture() -> Result<(AcpConnection, mpsc::Receiver<AcpEvent>)> {
        let cwd = std::env::current_dir()?;
        let script = cwd.join("test/fake-copilot.mjs");
        let remove_env: Vec<OsString> = std::env::vars_os()
            .map(|(key, _)| key)
            .filter(|key| key.to_string_lossy().starts_with("FAKE_"))
            .collect();
        AcpConnection::spawn(
            OsStr::new("node"),
            &[OsString::from(script)],
            &cwd,
            &remove_env,
        )
    }

    #[cfg_attr(windows, ignore = "Windows ACP process lifecycle is not implemented")]
    #[tokio::test]
    async fn request_scoped_form_holds_only_its_live_parent_and_resumes_its_timeout() -> Result<()>
    {
        let cwd = std::env::current_dir()?;
        let script = cwd.join("test/fake-copilot.mjs");
        let remove_env: Vec<OsString> = std::env::vars_os()
            .map(|(key, _)| key)
            .filter(|key| key.to_string_lossy().starts_with("FAKE_"))
            .collect();
        let (peer, mut events) = AcpConnection::spawn_with_env(
            OsStr::new("node"),
            &[script.into_os_string()],
            &cwd,
            &remove_env,
            &[
                ("FAKE_REQUEST_SCOPED_FORM".into(), "1".into()),
                ("FAKE_REQUEST_SCOPED_HANG".into(), "1".into()),
            ],
        )?;
        peer.enable_form_elicitation();
        // Warm the child before starting the intentionally short parent timer.
        peer.request("test/echo", json!({}), Duration::from_secs(3))
            .await?;
        let pending = peer
            .start_request("session/new", json!({"cwd":"synthetic","mcpServers":[]}))
            .await?;
        let parent = pending.id;
        let waiting = tokio::spawn(pending.wait(Some(Duration::from_millis(200))));
        let (id, params, ack) =
            match tokio::time::timeout(Duration::from_secs(2), events.recv()).await? {
                Some(AcpEvent::FormRequest { id, params, ack }) => (id, params, ack),
                _ => bail!("expected request-scoped form"),
            };
        assert_eq!(params["requestId"], parent);
        assert!(
            peer.enter_request_scope(&json!(parent.to_string()))
                .is_none()
        );
        assert!(peer.enter_request_scope(&json!(-1)).is_none());
        let scope = peer
            .enter_request_scope(&params["requestId"])
            .context("parent unavailable")?;
        let second_scope = peer
            .enter_request_scope(&params["requestId"])
            .context("second scope unavailable")?;
        assert_eq!(scope.method(), "session/new");
        assert!(scope.is_live());
        let mut lifetime = scope.lifetime();
        ack.processed();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!waiting.is_finished());
        drop(second_scope);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!waiting.is_finished());
        peer.respond(id, json!({"action":"cancel"})).await?;
        drop(scope);
        let timeout = tokio::time::timeout(Duration::from_secs(2), waiting)
            .await??
            .unwrap_err();
        assert!(timeout.downcast_ref::<AcpRequestTimeout>().is_some());
        while lifetime.changed().await.is_ok() {}
        assert!(peer.enter_request_scope(&json!(parent)).is_none());
        peer.close().await?;
        Ok(())
    }

    #[cfg_attr(windows, ignore = "Windows ACP process lifecycle is not implemented")]
    #[tokio::test]
    async fn request_scope_has_a_hard_deadline_and_rejects_unrelated_or_completed_ids() -> Result<()>
    {
        let cwd = std::env::current_dir()?;
        let script = cwd.join("test/fake-copilot.mjs");
        let remove_env: Vec<OsString> = std::env::vars_os()
            .map(|(key, _)| key)
            .filter(|key| key.to_string_lossy().starts_with("FAKE_"))
            .collect();
        let (peer, mut events) = AcpConnection::spawn_with_env(
            OsStr::new("node"),
            &[script.into_os_string()],
            &cwd,
            &remove_env,
            &[("FAKE_REQUEST_SCOPED_FORM".into(), "1".into())],
        )?;
        peer.enable_form_elicitation();
        peer.request("test/echo", json!({}), Duration::from_secs(3))
            .await?;
        let unrelated = peer.start_request("test/hang", json!({})).await?;
        assert!(peer.enter_request_scope(&json!(unrelated.id)).is_none());
        drop(unrelated);
        let parent = peer
            .start_request("session/new", json!({"cwd":"synthetic"}))
            .await?;
        let parent_id = parent.id;
        let waiting = tokio::spawn(parent.wait_with_interaction_limit(
            Some(Duration::from_millis(250)),
            Duration::from_millis(150),
        ));
        let (id, params, ack) =
            match tokio::time::timeout(Duration::from_secs(2), events.recv()).await? {
                Some(AcpEvent::FormRequest { id, params, ack }) => (id, params, ack),
                _ => bail!("expected request-scoped form"),
            };
        let scope = peer
            .enter_request_scope(&params["requestId"])
            .context("parent unavailable")?;
        ack.processed();
        let timeout = tokio::time::timeout(Duration::from_secs(2), waiting)
            .await??
            .unwrap_err();
        assert!(timeout.downcast_ref::<AcpRequestTimeout>().is_some());
        assert!(!scope.is_live());
        assert!(peer.enter_request_scope(&json!(parent_id)).is_none());
        peer.respond(id, json!({"action":"cancel"})).await?;
        drop(scope);
        peer.close().await?;
        Ok(())
    }

    #[cfg_attr(windows, ignore = "Windows ACP process lifecycle is not implemented")]
    #[tokio::test]
    async fn cancelled_or_timed_out_requests_release_pending_ids_even_during_write() -> Result<()> {
        let (peer, _events) = fixture()?;
        let peer = Arc::new(peer);
        let pending = peer.start_request("test/hang", json!({})).await?;
        assert_eq!(peer.pending.lock().unwrap().len(), 1);
        drop(pending);
        assert!(peer.pending.lock().unwrap().is_empty());

        let late = peer
            .start_request("test/echo", json!({"delay":100,"value":"old"}))
            .await?;
        drop(late);
        let fresh = peer
            .request("test/echo", json!({"value":"new"}), Duration::from_secs(3))
            .await?;
        assert_eq!(fresh["value"], "new");
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(peer.pending.lock().unwrap().is_empty());

        let timeout = peer
            .request("test/hang", json!({}), Duration::from_millis(30))
            .await
            .unwrap_err();
        assert!(timeout.downcast_ref::<AcpRequestTimeout>().is_some());
        assert!(peer.pending.lock().unwrap().is_empty());

        // The entry is registered before acquiring the writer. Cancelling at
        // that exact point must also remove it, even though no request was sent.
        let writer = peer.writer.lock().await;
        let another_peer = peer.clone();
        let task = tokio::spawn(async move {
            another_peer
                .start_request("test/countable", json!({}))
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while peer.pending.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        task.abort();
        assert!(task.await.is_err());
        assert!(peer.pending.lock().unwrap().is_empty());
        drop(writer);

        tokio::time::sleep(Duration::from_millis(50)).await;
        let count = peer
            .request("test/count", json!({}), Duration::from_secs(3))
            .await?;
        assert_eq!(count["count"], 0);

        let echoed = peer
            .request(
                "test/echo",
                json!({"value":"synthetic"}),
                Duration::from_secs(3),
            )
            .await?;
        assert_eq!(echoed["value"], "synthetic");
        assert!(peer.pending.lock().unwrap().is_empty());
        peer.close().await?;
        Ok(())
    }

    #[cfg_attr(windows, ignore = "Windows ACP process lifecycle is not implemented")]
    #[tokio::test]
    async fn cancelling_a_partial_write_does_not_corrupt_the_next_json_rpc_frame() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let script = temp.path().join("slow-reader.mjs");
        std::fs::write(
            &script,
            r#"
            import { createInterface } from 'node:readline';
            const input = createInterface({ input: process.stdin, crlfDelay: Infinity });
            process.stdin.pause();
            setTimeout(() => process.stdin.resume(), 500);
            input.on('line', line => {
              try {
                const request = JSON.parse(line);
                process.stdout.write(JSON.stringify({jsonrpc:'2.0',id:request.id,result:{value:request.params.value}}) + '\n');
              } catch { process.exit(2); }
            });
        "#,
        )?;
        let (peer, _events) = AcpConnection::spawn(
            OsStr::new("node"),
            &[script.into_os_string()],
            temp.path(),
            &[],
        )?;
        let peer = Arc::new(peer);
        let sender = peer.clone();
        let task = tokio::spawn(async move {
            sender
                .start_request(
                    "synthetic",
                    json!({"value":"old", "padding":"x".repeat(8 * 1024 * 1024)}),
                )
                .await
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while peer.writer.try_lock().is_ok() || peer.pending.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        task.abort();
        assert!(task.await.is_err());
        assert!(peer.pending.lock().unwrap().is_empty());
        let next = peer
            .request("synthetic", json!({"value":"new"}), Duration::from_secs(8))
            .await?;
        assert_eq!(next["value"], "new");
        assert!(peer.pending.lock().unwrap().is_empty());
        peer.close().await?;
        Ok(())
    }

    #[cfg_attr(windows, ignore = "Windows ACP process lifecycle is not implemented")]
    #[tokio::test]
    async fn write_failure_closes_the_input_so_no_later_frame_uses_a_partial_line() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let script = temp.path().join("close-input.mjs");
        std::fs::write(
            &script,
            "process.stdin.once('data', () => process.exit(0)); setInterval(() => {}, 1000);",
        )?;
        let (peer, _events) = AcpConnection::spawn(
            OsStr::new("node"),
            &[script.into_os_string()],
            temp.path(),
            &[],
        )?;
        let failed = tokio::time::timeout(
            Duration::from_secs(5),
            peer.start_request("synthetic", json!({"padding":"x".repeat(8 * 1024 * 1024)})),
        )
        .await?;
        assert!(failed.is_err());
        assert!(peer.writer.lock().await.is_none());
        assert!(peer.pending.lock().unwrap().is_empty());
        assert!(peer.start_request("synthetic", json!({})).await.is_err());
        peer.close().await?;
        Ok(())
    }

    #[cfg_attr(windows, ignore = "Windows ACP process lifecycle is not implemented")]
    #[tokio::test]
    async fn stalled_write_times_out_and_closes_its_partial_stream() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let script = temp.path().join("stalled-input.mjs");
        std::fs::write(
            &script,
            "process.stdin.pause(); setInterval(() => {}, 1000);",
        )?;
        let (peer, _events) = AcpConnection::spawn(
            OsStr::new("node"),
            &[script.into_os_string()],
            temp.path(),
            &[],
        )?;
        let error = write_message_with_timeout(
            &peer.writer,
            &json!({"jsonrpc":"2.0","id":1,"method":"synthetic", "params":{"padding":"x".repeat(8 * 1024 * 1024)}}),
            Duration::from_millis(150),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error
                .root_cause()
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
            Some(std::io::ErrorKind::TimedOut)
        );
        assert!(peer.writer.lock().await.is_none());
        assert!(peer.start_request("synthetic", json!({})).await.is_err());
        peer.close().await?;
        Ok(())
    }

    #[cfg_attr(windows, ignore = "Windows ACP process lifecycle is not implemented")]
    #[tokio::test]
    async fn write_queue_timeout_leaves_the_active_stream_intact() -> Result<()> {
        let (peer, _events) = fixture()?;
        let writer = peer.writer.lock().await;
        let result = write_message_with_timeout(
            &peer.writer,
            &json!({"jsonrpc":"2.0","id":1,"method":"test/countable"}),
            Duration::from_millis(50),
        )
        .await;
        assert!(result.is_err());
        drop(writer);
        let count = peer
            .request("test/count", json!({}), Duration::from_secs(3))
            .await?;
        assert_eq!(count["count"], 0);
        peer.close().await?;
        Ok(())
    }

    #[cfg_attr(windows, ignore = "Windows ACP process lifecycle is not implemented")]
    #[tokio::test]
    async fn one_transport_correlates_concurrent_sessions_and_keeps_the_other_after_close()
    -> Result<()> {
        let temp = tempfile::tempdir()?;
        let first = temp.path().join("first workspace");
        let second = temp.path().join("second workspace");
        std::fs::create_dir(&first)?;
        std::fs::create_dir(&second)?;
        let cwd = std::env::current_dir()?;
        let script = cwd.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .map(|(key, _)| key)
            .filter(|key| key.to_string_lossy().starts_with("FAKE_"))
            .collect::<Vec<_>>();
        let (peer, mut events) = AcpConnection::spawn_with_env(
            OsStr::new("node"),
            &[script.into_os_string()],
            &cwd,
            &remove_env,
            &[
                ("FAKE_SESSION_INFO".into(), "1".into()),
                ("FAKE_SESSION_CLOSE".into(), "1".into()),
            ],
        )?;
        let peer = Arc::new(peer);
        let collected = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let recorded = collected.clone();
        let responder = peer.clone();
        let consumer = tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                match event {
                    AcpEvent::Notification {
                        method,
                        params,
                        ack,
                    } => {
                        if method == "session/update"
                            && let (Some(session), Some(text)) = (
                                params.get("sessionId").and_then(Value::as_str),
                                params
                                    .pointer("/update/content/text")
                                    .and_then(Value::as_str),
                            )
                        {
                            recorded
                                .lock()
                                .await
                                .push((session.to_owned(), text.to_owned()));
                        }
                        ack.processed();
                    }
                    AcpEvent::PermissionRequest { id, ack, .. } => {
                        responder
                            .respond(id, json!({"outcome":{"outcome":"cancelled"}}))
                            .await?;
                        ack.processed();
                    }
                    AcpEvent::FormRequest { id, ack, .. } => {
                        responder.respond(id, json!({"action":"cancel"})).await?;
                        ack.processed();
                    }
                    AcpEvent::Closed { .. } => break,
                }
            }
            Ok::<(), anyhow::Error>(())
        });
        peer.request(
            "initialize",
            json!({"protocolVersion":1,"clientCapabilities":{}}),
            Duration::from_secs(3),
        )
        .await?;
        let (opened_first, opened_second) = tokio::join!(
            peer.request(
                "session/new",
                json!({"cwd": first,"mcpServers":[]}),
                Duration::from_secs(3)
            ),
            peer.request(
                "session/new",
                json!({"cwd": second,"mcpServers":[]}),
                Duration::from_secs(3)
            )
        );
        let opened_first = opened_first?;
        let opened_second = opened_second?;
        let first_id = opened_first["sessionId"]
            .as_str()
            .context("first session missing")?;
        let second_id = opened_second["sessionId"]
            .as_str()
            .context("second session missing")?;
        assert_ne!(first_id, second_id);
        let prompt = |session_id: &str| json!({"sessionId":session_id,"prompt":[{"type":"text","text":"/session info"}]});
        let (first_result, second_result) = tokio::join!(
            peer.request("session/prompt", prompt(first_id), Duration::from_secs(3)),
            peer.request("session/prompt", prompt(second_id), Duration::from_secs(3))
        );
        assert_eq!(first_result?["stopReason"], "end_turn");
        assert_eq!(second_result?["stopReason"], "end_turn");
        peer.request(
            "session/close",
            json!({"sessionId":first_id}),
            Duration::from_secs(3),
        )
        .await?;
        assert_eq!(
            peer.request("session/prompt", prompt(second_id), Duration::from_secs(3))
                .await?["stopReason"],
            "end_turn"
        );
        let output = collected.lock().await.clone();
        let first_text = output
            .iter()
            .filter(|(id, _)| id == first_id)
            .map(|(_, text)| text.as_str())
            .collect::<Vec<_>>();
        let second_text = output
            .iter()
            .filter(|(id, _)| id == second_id)
            .map(|(_, text)| text.as_str())
            .collect::<Vec<_>>();
        assert_eq!(first_text.len(), 1);
        assert_eq!(second_text.len(), 2);
        assert!(
            first_text
                .iter()
                .all(|text| text.contains(first.to_str().unwrap())
                    && !text.contains(second.to_str().unwrap()))
        );
        assert!(
            second_text
                .iter()
                .all(|text| text.contains(second.to_str().unwrap())
                    && !text.contains(first.to_str().unwrap()))
        );
        peer.close().await?;
        tokio::time::timeout(Duration::from_secs(3), consumer).await???;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn close_sends_eof_then_bounds_unresponsive_peers_and_blocked_writes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cwd = std::env::current_dir()?;
        let script = cwd.join("test/fake-copilot.mjs");
        let remove_env: Vec<OsString> = std::env::vars_os()
            .map(|(key, _)| key)
            .filter(|key| key.to_string_lossy().starts_with("FAKE_"))
            .collect();
        for ignore_eof in [false, true] {
            let marker = temp
                .path()
                .join(if ignore_eof { "stalled" } else { "graceful" });
            let mut env = vec![("FAKE_EOF_MARKER".into(), marker.clone().into_os_string())];
            if ignore_eof {
                env.push(("FAKE_IGNORE_EOF".into(), "1".into()));
            }
            let (conn, _events) = AcpConnection::spawn_with_env(
                OsStr::new("node"),
                &[OsString::from(&script)],
                &cwd,
                &remove_env,
                &env,
            )?;
            conn.request("test/echo", json!({"value":1}), Duration::from_secs(3))
                .await?;
            tokio::time::timeout(Duration::from_secs(4), conn.close()).await??;
            assert_eq!(std::fs::read(marker)?, b"received");
            assert!(conn.child.lock().await.try_wait()?.is_some());
        }
        let (conn, _events) = fixture()?;
        conn.request("test/echo", json!({"value":1}), Duration::from_secs(3))
            .await?;
        let guard = conn.lock_writer_for_test().await;
        tokio::time::timeout(Duration::from_secs(4), conn.close()).await??;
        drop(guard);
        assert!(conn.child.lock().await.try_wait()?.is_some());
        Ok(())
    }

    #[cfg_attr(windows, ignore = "Windows ACP process lifecycle is not implemented")]
    #[tokio::test]
    async fn handles_fragmented_utf8_and_concurrent_responses() -> Result<()> {
        let (conn, _events) = fixture()?;
        let timeout = Duration::from_secs(3);
        let (a, b) = tokio::join!(
            conn.request("test/echo", json!({"value":1,"delay":80}), timeout),
            conn.request("test/echo", json!({"value":2,"delay":0}), timeout),
        );
        assert_eq!(a?["value"], 1);
        assert_eq!(b?["value"], 2);
        assert_eq!(
            conn.request("test/utf8", json!({}), timeout).await?["text"],
            "日本語🧠"
        );
        conn.close().await?;
        Ok(())
    }

    #[cfg_attr(windows, ignore = "Windows ACP process lifecycle is not implemented")]
    #[tokio::test]
    async fn rejects_unsupported_agent_client_requests() -> Result<()> {
        let (conn, _events) = fixture()?;
        let result = conn
            .request("test/client-method", json!({}), Duration::from_secs(3))
            .await?;
        assert_eq!(result["error"]["code"], -32601);
        conn.close().await?;
        Ok(())
    }

    #[cfg_attr(windows, ignore = "Windows ACP process lifecycle is not implemented")]
    #[tokio::test]
    async fn unadvertised_elicitation_modes_are_rejected_without_hanging() -> Result<()> {
        let (conn, _events) = fixture()?;
        for mode in ["form", "url"] {
            let result = conn
                .request(
                    "test/client-elicitation",
                    json!({"mode":mode}),
                    Duration::from_secs(3),
                )
                .await?;
            assert_eq!(result["error"]["code"], -32602);
        }
        assert_eq!(
            conn.request("test/echo", json!({"value":1}), Duration::from_secs(3))
                .await?["value"],
            1
        );
        conn.close().await?;
        Ok(())
    }

    #[cfg_attr(windows, ignore = "Windows ACP process lifecycle is not implemented")]
    #[tokio::test]
    async fn url_elicitation_is_still_rejected_when_form_mode_is_enabled() -> Result<()> {
        let (conn, _events) = fixture()?;
        conn.enable_form_elicitation();
        let result = conn
            .request(
                "test/client-elicitation",
                json!({"mode":"url"}),
                Duration::from_secs(3),
            )
            .await?;
        assert_eq!(result["error"]["code"], -32602);
        conn.close().await?;
        Ok(())
    }

    #[cfg_attr(windows, ignore = "Windows ACP process lifecycle is not implemented")]
    #[tokio::test]
    async fn permission_request_can_be_cancelled_without_blocking_the_stream() -> Result<()> {
        let (conn, mut events) = fixture()?;
        let conn = Arc::new(conn);
        let event_peer = conn.clone();
        let answered = Arc::new(AtomicBool::new(false));
        let event_answered = answered.clone();
        let handler = tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                match event {
                    AcpEvent::PermissionRequest { id, ack, .. } => {
                        event_peer
                            .respond(id, json!({"outcome":{"outcome":"cancelled"}}))
                            .await?;
                        event_answered.store(true, Ordering::Release);
                        ack.processed();
                    }
                    AcpEvent::FormRequest { id, ack, .. } => {
                        event_peer.respond(id, json!({"action":"cancel"})).await?;
                        ack.processed();
                    }
                    AcpEvent::Notification { ack, .. } => ack.processed(),
                    AcpEvent::Closed { .. } => break,
                }
            }
            Ok::<(), anyhow::Error>(())
        });
        let timeout = Duration::from_secs(3);
        conn.request(
            "initialize",
            json!({"protocolVersion":1,"clientCapabilities":{}}),
            timeout,
        )
        .await?;
        let session = conn
            .request(
                "session/new",
                json!({"cwd":std::env::current_dir()?,"mcpServers":[]}),
                timeout,
            )
            .await?;
        let session_id = session["sessionId"]
            .as_str()
            .context("missing test session")?;
        let result = conn
            .request(
                "session/prompt",
                json!({
                    "sessionId":session_id,"prompt":[{"type":"text","text":"ask permission"}]
                }),
                timeout,
            )
            .await?;
        assert!(answered.load(Ordering::Acquire));
        assert_eq!(result["stopReason"], "end_turn");
        conn.close().await?;
        handler.await??;
        Ok(())
    }

    #[cfg_attr(windows, ignore = "Windows ACP process lifecycle is not implemented")]
    #[tokio::test]
    async fn timeout_does_not_retry_and_late_work_does_not_block_other_requests() -> Result<()> {
        let (conn, _events) = fixture()?;
        let error = conn
            .request("test/hang", json!({}), Duration::from_millis(50))
            .await
            .unwrap_err();
        assert!(error.downcast_ref::<AcpRequestTimeout>().is_some());
        assert_eq!(
            conn.request("test/echo", json!({"ok":true}), Duration::from_secs(3))
                .await?["ok"],
            true
        );
        conn.close().await?;
        Ok(())
    }

    #[cfg_attr(windows, ignore = "Windows ACP process lifecycle is not implemented")]
    #[tokio::test]
    async fn dropped_event_acknowledgement_fails_connection_closed() -> Result<()> {
        let (conn, mut events) = fixture()?;
        let timeout = Duration::from_secs(3);
        conn.request(
            "initialize",
            json!({"protocolVersion":1,"clientCapabilities":{}}),
            timeout,
        )
        .await?;
        let open = conn.request(
            "session/new",
            json!({"cwd":std::env::current_dir()?,"mcpServers":[]}),
            timeout,
        );
        let abandon = async {
            match tokio::time::timeout(timeout, events.recv()).await? {
                Some(AcpEvent::Notification { ack, .. }) => {
                    drop(ack);
                    Ok::<(), anyhow::Error>(())
                }
                other => bail!("unexpected event: {other:?}"),
            }
        };
        let (result, abandoned) = tokio::join!(open, abandon);
        abandoned?;
        assert_eq!(
            result.unwrap_err().downcast_ref::<AcpCloseReason>(),
            Some(&AcpCloseReason::EventProcessing)
        );
        conn.close().await?;
        Ok(())
    }

    #[cfg_attr(windows, ignore = "Windows ACP process lifecycle is not implemented")]
    #[tokio::test]
    async fn malformed_json_fails_pending_requests() -> Result<()> {
        let (conn, _events) = fixture()?;
        assert!(
            conn.request("test/invalid", json!({}), Duration::from_secs(3))
                .await
                .is_err()
        );
        assert!(
            conn.request("test/echo", json!({}), Duration::from_secs(3))
                .await
                .is_err()
        );
        conn.close().await?;
        Ok(())
    }

    #[cfg_attr(windows, ignore = "Windows ACP process lifecycle is not implemented")]
    #[tokio::test]
    async fn close_reasons_are_typed_and_do_not_expose_peer_content() -> Result<()> {
        for (method, expected) in [
            ("test/invalid", AcpCloseReason::InvalidMessage),
            ("test/incomplete", AcpCloseReason::InvalidMessage),
            ("test/invalid-error", AcpCloseReason::InvalidMessage),
            ("test/oversized", AcpCloseReason::MessageLimit),
            ("test/close", AcpCloseReason::Connection),
        ] {
            let (conn, mut events) = fixture()?;
            let error = conn
                .request(method, json!({}), Duration::from_secs(10))
                .await
                .unwrap_err();
            assert_eq!(error.downcast_ref::<AcpCloseReason>(), Some(&expected));
            assert!(!format!("{error:#}").contains("synthetic-protocol-secret"));
            match tokio::time::timeout(Duration::from_secs(3), events.recv()).await? {
                Some(AcpEvent::Closed { reason }) => assert_eq!(reason, expected),
                other => bail!("unexpected event: {other:?}"),
            }
            conn.close().await?;
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "explicit real CLI probe; no model prompt is sent"]
    async fn real_copilot_initialize_with_isolated_working_directory() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let remove_env =
            crate::provider::permission_bypass_environment(std::env::vars_os().map(|(key, _)| key));
        let overrides = [(
            OsString::from("COPILOT_HOME"),
            temp.path().as_os_str().to_owned(),
        )];
        let args = [OsString::from("--acp"), OsString::from("--stdio")];
        let (conn, _events) = AcpConnection::spawn_with_env(
            OsStr::new("copilot"),
            &args,
            temp.path(),
            &remove_env,
            &overrides,
        )?;
        let response = conn
            .request(
                "initialize",
                json!({
                    "protocolVersion":1, "clientCapabilities":{},
                    "clientInfo":{"name":"acp-local-ide-test","version":"0.1.0"}
                }),
                Duration::from_secs(20),
            )
            .await?;
        assert_eq!(response["protocolVersion"], 1);
        assert!(response["agentCapabilities"].is_object());
        conn.close().await?;
        Ok(())
    }
}
