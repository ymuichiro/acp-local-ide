//! The macOS supervisor retains ACP stdio when the application disappears.

use crate::acp::MAX_MESSAGE;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::io;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::process::{Child, ExitStatus};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, copy, sink};
use tokio::net::unix::pipe::{Receiver, Sender};
use tokio::time::{interval, timeout};

pub(crate) const ORDERLY_EOF: u8 = 1;
const CANCEL_GRACE: Duration = Duration::from_millis(750);
const LOST_OWNER_TERM_GRACE: Duration = Duration::from_millis(2300);
const ORDERLY_EXIT_GRACE: Duration = Duration::from_millis(800);

struct Prompt {
    id: u64,
    session: String,
    cancel_sent: bool,
}

#[derive(Default)]
struct Conversation {
    pending: Option<Prompt>,
    uncertain: bool,
}

impl Conversation {
    fn sent(&mut self, frame: &[u8]) {
        if frame.iter().all(u8::is_ascii_whitespace) {
            return;
        }
        let Ok(value) = serde_json::from_slice::<Value>(frame) else {
            self.uncertain = true;
            return;
        };
        match value["method"].as_str() {
            Some("session/prompt") => {
                let id = value["id"].as_u64();
                let session = value["params"]["sessionId"]
                    .as_str()
                    .filter(|session| !session.is_empty() && session.len() <= 4096);
                if let (Some(id), Some(session), None) = (id, session, &self.pending)
                    && value["jsonrpc"] == "2.0"
                {
                    self.pending = Some(Prompt {
                        id,
                        session: session.to_owned(),
                        cancel_sent: false,
                    });
                } else {
                    self.uncertain = true;
                }
            }
            Some("session/cancel") => {
                if let Some(prompt) = &mut self.pending
                    && value["jsonrpc"] == "2.0"
                    && value.get("id").is_none()
                    && value["params"]["sessionId"] == prompt.session
                {
                    prompt.cancel_sent = true;
                }
            }
            _ => {}
        }
    }

    fn received(&mut self, frame: &[u8]) {
        let Some(prompt) = &self.pending else {
            return;
        };
        let Ok(value) = serde_json::from_slice::<Value>(frame) else {
            return;
        };
        let valid_result = value.get("error").is_none()
            && matches!(
                value["result"]["stopReason"].as_str(),
                Some("end_turn" | "cancelled" | "max_tokens" | "max_turn_requests" | "refusal")
            );
        let valid_error = value.get("result").is_none()
            && value["error"]["code"].is_i64()
            && value["error"]["message"].is_string();
        if matched_response(&value, prompt.id) && (valid_result || valid_error) {
            self.pending = None;
        }
    }

    /// A partial client write cannot be followed by a new JSON-RPC frame.
    async fn cancel(
        self,
        agent_in: &mut Sender,
        agent_out: &mut BufReader<Receiver>,
        prefix: Vec<u8>,
        partial_write: bool,
    ) -> bool {
        let Some(prompt) = self.pending else {
            return !self.uncertain && !partial_write;
        };
        if self.uncertain || partial_write {
            return false;
        }
        timeout(CANCEL_GRACE, async {
            if !prompt.cancel_sent {
                let mut cancel = serde_json::to_vec(&json!({
                    "jsonrpc": "2.0", "method": "session/cancel",
                    "params": { "sessionId": prompt.session },
                }))?;
                cancel.push(b'\n');
                agent_in.write_all(&cancel).await?;
            }
            let mut frame = prefix;
            loop {
                if !read_frame(agent_out, &mut frame).await? {
                    return Ok(false);
                }
                if let Ok(value) = serde_json::from_slice::<Value>(&frame)
                    && matched_response(&value, prompt.id)
                {
                    return Ok::<bool, anyhow::Error>(
                        value.get("error").is_none()
                            && value["result"]["stopReason"] == "cancelled",
                    );
                }
                frame.clear();
            }
        })
        .await
        .is_ok_and(|result| result.unwrap_or(false))
    }
}

fn matched_response(value: &Value, id: u64) -> bool {
    value["jsonrpc"] == "2.0" && value.get("method").is_none() && value["id"].as_u64() == Some(id)
}

async fn read_frame(input: &mut BufReader<Receiver>, frame: &mut Vec<u8>) -> io::Result<bool> {
    let remaining = MAX_MESSAGE + 1 - frame.len();
    input
        .take(remaining as u64)
        .read_until(b'\n', frame)
        .await?;
    if frame.is_empty() {
        return Ok(false);
    }
    if frame.len() > MAX_MESSAGE || frame.last() != Some(&b'\n') {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(true)
}

enum Progress {
    Received,
    Sent,
    Pending,
    InputClosed,
    OutputClosed,
}

struct Frame {
    bytes: Vec<u8>,
    offset: usize,
    ready: bool,
}

impl Frame {
    const fn new() -> Self {
        Self {
            bytes: Vec::new(),
            offset: 0,
            ready: false,
        }
    }

    async fn advance(
        &mut self,
        input: &mut BufReader<Receiver>,
        output: &mut Sender,
    ) -> io::Result<Progress> {
        if !self.ready {
            self.ready = read_frame(input, &mut self.bytes).await?;
            return Ok(if self.ready {
                Progress::Received
            } else {
                Progress::InputClosed
            });
        }
        match output.write(&self.bytes[self.offset..]).await {
            Ok(0) => Ok(Progress::OutputClosed),
            Ok(count) => {
                self.offset += count;
                Ok(if self.offset == self.bytes.len() {
                    Progress::Sent
                } else {
                    Progress::Pending
                })
            }
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(Progress::OutputClosed),
            Err(error) => Err(error),
        }
    }

    async fn report_invalid_agent_frame(&self, output: &mut Sender) {
        // Give the application's parser the same bounded bytes it would have
        // read from the original pipe. No later bytes may follow this frame.
        let _ = timeout(CANCEL_GRACE, output.write_all(&self.bytes)).await;
    }

    fn reset(&mut self) {
        self.bytes.clear();
        self.offset = 0;
        self.ready = false;
    }
}

fn standard_fd(fd: libc::c_int) -> io::Result<OwnedFd> {
    // SAFETY: the launcher supplies pipes for all three standard descriptors.
    unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned()
}

enum Direction {
    AgentToApp,
    AppToAgent,
}

enum End {
    OwnerLost,
    OrderlyEof,
    AgentOutputClosed,
}

pub(crate) struct Report {
    pub(crate) status: Option<ExitStatus>,
    pub(crate) confirmed: bool,
}

pub(crate) fn relay(
    control: &UnixStream,
    agent: &mut Child,
    guard_pid: libc::pid_t,
) -> Result<Report> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(relay_loop(control, agent, guard_pid))
}

async fn relay_loop(
    control: &UnixStream,
    agent: &mut Child,
    guard_pid: libc::pid_t,
) -> Result<Report> {
    let control = control.try_clone()?;
    control.set_nonblocking(true)?;
    let mut control = tokio::net::UnixStream::from_std(control)?;
    let mut app_in = BufReader::new(Receiver::from_owned_fd(standard_fd(libc::STDIN_FILENO)?)?);
    let mut app_out = Sender::from_owned_fd(standard_fd(libc::STDOUT_FILENO)?)?;
    let mut agent_in =
        Sender::from_owned_fd(agent.stdin.take().context("ACP stdin missing")?.into())?;
    let mut agent_out = BufReader::new(Receiver::from_owned_fd(
        agent.stdout.take().context("ACP stdout missing")?.into(),
    )?);
    let mut agent_err =
        Receiver::from_owned_fd(agent.stderr.take().context("ACP stderr missing")?.into())?;
    let mut app_err = Sender::from_owned_fd(standard_fd(libc::STDERR_FILENO)?)?;
    // A lost stderr reader must not block the CLI's cancellation or shutdown.
    let stderr = tokio::spawn(async move {
        let _ = copy(&mut agent_err, &mut app_err).await;
        let _ = copy(&mut agent_err, &mut sink()).await;
    });

    let mut client = Frame::new();
    let mut server = Frame::new();
    let mut watched = Conversation::default();
    let mut command = [0u8; 1];
    let mut app_input_closed = false;
    let mut monitor = interval(Duration::from_millis(100));
    let mut exit_observed = None;
    let end = loop {
        tokio::select! {
            biased;
            action = control.read(&mut command) => {
                break if matches!(action, Ok(1)) && command == [ORDERLY_EOF] {
                    End::OrderlyEof
                } else {
                    End::OwnerLost
                };
            }
            _ = monitor.tick() => {
                ensure!(!crate::agent_supervisor::exited_without_reaping(guard_pid)?,
                    "agent group guard stopped unexpectedly");
                if agent.try_wait()?.is_some()
                    && exit_observed.get_or_insert_with(std::time::Instant::now).elapsed()
                        >= Duration::from_millis(250)
                {
                    break End::AgentOutputClosed;
                }
            }
            transfer = async {
                // Each iteration chooses the first direction to poll without
                // favoring a stream that is continuously ready. Lifecycle
                // control still takes precedence in the enclosing select.
                tokio::select! {
                    result = server.advance(&mut agent_out, &mut app_out) => (Direction::AgentToApp, result),
                    result = client.advance(&mut app_in, &mut agent_in), if !app_input_closed => (Direction::AppToAgent, result),
                }
            } => {
                match transfer {
                    (Direction::AgentToApp, Ok(Progress::Received)) => watched.received(&server.bytes),
                    (Direction::AgentToApp, Ok(Progress::Sent)) => server.reset(),
                    (Direction::AgentToApp, Ok(Progress::Pending)) => {}
                    (Direction::AgentToApp, Ok(Progress::InputClosed)) => break End::AgentOutputClosed,
                    (Direction::AgentToApp, Ok(Progress::OutputClosed)) => break End::OwnerLost,
                    (Direction::AgentToApp, Err(error)) => {
                        if error.kind() == io::ErrorKind::InvalidData {
                            server.report_invalid_agent_frame(&mut app_out).await;
                        }
                        return Err(error).context("relay agent ACP output");
                    }
                    (Direction::AppToAgent, Ok(Progress::Sent)) => {
                        watched.sent(&client.bytes);
                        client.reset();
                    }
                    (Direction::AppToAgent, Ok(Progress::Received | Progress::Pending)) => {}
                    (Direction::AppToAgent, Ok(Progress::InputClosed)) => {
                        // Standard input can close first when the application
                        // dies. Keep CLI stdin open until private control settles.
                        app_input_closed = true;
                    }
                    (Direction::AppToAgent, Ok(Progress::OutputClosed)) => break End::AgentOutputClosed,
                    (Direction::AppToAgent, Err(error)) if error.kind() == io::ErrorKind::InvalidData => break End::OwnerLost,
                    (Direction::AppToAgent, Err(error)) => return Err(error).context("relay client ACP input"),
                }
            }
        }
    };

    let owner_lost = matches!(end, End::OwnerLost);
    let report = match end {
        End::OwnerLost | End::OrderlyEof
            if client.offset != 0 || watched.pending.is_some() || watched.uncertain =>
        {
            drop(app_out);
            let prefix = if server.ready {
                Vec::new()
            } else {
                server.bytes
            };
            let confirmed = watched
                .cancel(&mut agent_in, &mut agent_out, prefix, client.offset != 0)
                .await;
            if owner_lost && !confirmed {
                crate::agent_supervisor::request_agent_termination(agent)?;
                let _ = timeout(LOST_OWNER_TERM_GRACE, async {
                    tokio::select! {
                        status = wait_for_agent(agent) => status,
                        () = async {
                            let _ = copy(&mut agent_out, &mut sink()).await;
                            std::future::pending::<()>().await;
                        } => unreachable!(),
                    }
                })
                .await
                .ok()
                .transpose()?;
            }
            Report {
                status: agent.try_wait()?,
                confirmed,
            }
        }
        End::OwnerLost => Report {
            status: agent.try_wait()?,
            confirmed: true,
        },
        End::OrderlyEof => {
            drop(agent_in);
            // Preserve ordinary EOF for CLI shutdown. No pending prompt can
            // reach this branch, but continue draining its final output.
            let exit = timeout(ORDERLY_EXIT_GRACE, async {
                loop {
                    match server.advance(&mut agent_out, &mut app_out).await {
                        Ok(Progress::Sent) => server.reset(),
                        Ok(Progress::InputClosed) => break,
                        Ok(Progress::OutputClosed) => return Err(io::ErrorKind::BrokenPipe.into()),
                        Ok(Progress::Received | Progress::Pending) => {}
                        Err(error) => {
                            if error.kind() == io::ErrorKind::InvalidData {
                                server.report_invalid_agent_frame(&mut app_out).await;
                            }
                            return Err(error);
                        }
                    }
                }
                wait_for_agent(agent).await
            })
            .await;
            match exit {
                Ok(Ok(status)) => Report {
                    status: Some(status),
                    confirmed: true,
                },
                Ok(Err(_)) => Report {
                    status: agent.try_wait()?,
                    confirmed: false,
                },
                Err(_) => Report {
                    status: agent.try_wait()?,
                    confirmed: server.bytes.is_empty(),
                },
            }
        }
        End::AgentOutputClosed => {
            // A CLI terminated independently while its owner remains alive
            // may complete its own graceful shutdown (for example on SIGTERM).
            // Do not infer that from a closed stream or from a forced exit.
            let status = timeout(Duration::from_millis(200), async {
                loop {
                    let mut byte = [0];
                    match control.try_read(&mut byte) {
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                        _ => return Ok(None),
                    }
                    if let Some(status) = agent.try_wait()? {
                        return Ok::<Option<ExitStatus>, io::Error>(Some(status));
                    }
                    tokio::select! {
                        biased;
                        _ = control.read(&mut byte) => return Ok(None),
                        _ = tokio::time::sleep(Duration::from_millis(10)) => {}
                    }
                }
            })
            .await
            .ok()
            .transpose()?
            .flatten();
            Report {
                status: status.or(agent.try_wait()?),
                confirmed: !watched.uncertain
                    && client.offset == 0
                    && (watched.pending.is_none() || status.is_some_and(|exit| exit.success())),
            }
        }
    };
    stderr.abort();
    Ok(report)
}

async fn wait_for_agent(agent: &mut Child) -> io::Result<ExitStatus> {
    loop {
        if let Some(status) = agent.try_wait()? {
            return Ok(status);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_partial_client_frame_does_not_receive_an_appended_cancel() -> Result<()> {
        let (mut agent_input, mut agent_read) = tokio::net::unix::pipe::pipe()?;
        let (_agent_output, agent_response) = tokio::net::unix::pipe::pipe()?;
        let mut agent_response = BufReader::new(agent_response);
        let mut conversation = Conversation::default();
        conversation.sent(&serde_json::to_vec(&json!({
            "jsonrpc": "2.0", "id": 12, "method": "session/prompt",
            "params": {"sessionId": "f".repeat(4096)},
        }))?);
        for response in [
            json!({"jsonrpc": "2.0", "id": 12, "result": {"stopReason": true}}),
            json!({"jsonrpc": "2.0", "id": 12, "result": {"stopReason": "unknown-reason"}}),
            json!({"jsonrpc": "2.0", "id": 13, "result": {"stopReason": "cancelled"}}),
            json!({"jsonrpc": "2.0", "id": 12, "result": {"stopReason": "cancelled"}, "error": {}}),
        ] {
            conversation.received(&serde_json::to_vec(&response)?);
            assert!(conversation.pending.is_some());
        }
        conversation.received(&serde_json::to_vec(&json!({
            "jsonrpc": "2.0", "id": 12, "error": {"code": -32000, "message": "fixture error"},
        }))?);
        assert!(conversation.pending.is_none());
        conversation.sent(&serde_json::to_vec(&json!({
            "jsonrpc": "2.0", "id": 14, "method": "session/prompt",
            "params": {"sessionId": "fixture-next"},
        }))?);
        assert!(!conversation.uncertain);
        agent_input.write_all(b"{\"partial\":").await?;
        assert!(
            !conversation
                .cancel(&mut agent_input, &mut agent_response, Vec::new(), true)
                .await
        );
        let mut bytes = [0; 11];
        agent_read.read_exact(&mut bytes).await?;
        assert_eq!(&bytes, b"{\"partial\":");
        drop(agent_input);
        assert_eq!(agent_read.read(&mut bytes).await?, 0);
        Ok(())
    }
}
