//! A small helper which owns an ACP process group while its client is alive.
//!
//! The client holds a private socket endpoint. EOF means the client is gone or
//! has explicitly requested termination. A second small guard owns the process
//! group and kills it if the supervisor itself disappears. Processes which
//! deliberately detach from that group remain outside this boundary.

use anyhow::{Context, Result, ensure};
use std::{
    ffi::{OsStr, OsString},
    io::{self, Read, Write},
    os::unix::{io::AsRawFd, net::UnixStream, process::CommandExt},
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

const HELPER_ARGUMENT: &str = "--internal-acp-supervisor";
const GROUP_GUARD_ARGUMENT: &str = "--internal-acp-group-guard";
const CONTROL_ENVIRONMENT: &str = "ACP_LOCAL_IDE_SUPERVISOR_FD";
const REPORT_EXIT_ENVIRONMENT: &str = "ACP_LOCAL_IDE_SUPERVISOR_REPORT_EXIT";
const RECEIPT_ENVIRONMENT: &str = "ACP_LOCAL_IDE_SUPERVISOR_RECEIPT_FD";
const RELAY_ENVIRONMENT: &str = "ACP_LOCAL_IDE_SUPERVISOR_ACP_STDIO";
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const GUARD_TRANSFER_TIMEOUT: Duration = Duration::from_millis(1000);
const GROUP_DRAIN_TIMEOUT: Duration = Duration::from_millis(1500);

/// The trusted helper reported that the agent executable never started.
#[derive(Debug)]
pub(crate) struct AgentStartRejected(io::Error);

impl std::fmt::Display for AgentStartRejected {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

impl std::error::Error for AgentStartRejected {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

/// This branch must run before creating a GUI or asynchronous runtime.
pub fn is_helper_invocation() -> bool {
    std::env::args_os().nth(1).as_deref() == Some(OsStr::new(HELPER_ARGUMENT))
}

/// This guard is a separate process-group leader and must not enter the UI.
pub fn is_group_guard_invocation() -> bool {
    std::env::args_os()
        .skip(1)
        .eq([OsString::from(GROUP_GUARD_ARGUMENT)])
}

/// On control loss, signal only the original group created for this guard.
/// A transfer moves the guard to its supervisor's separate group so its PID
/// remains reserved while the original group is checked for termination.
pub fn run_group_guard() -> Result<()> {
    // SAFETY: getpid/getpgrp have no preconditions; signal changes only this
    // short-lived guard, before it creates any threads or descendants.
    let pid = unsafe { libc::getpid() };
    let parent = unsafe { libc::getppid() };
    ensure!(
        pid > 1 && parent > 1 && unsafe { libc::getpgrp() } == pid,
        "invalid guard process group"
    );
    ensure!(
        unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) } != libc::SIG_ERR,
        "cannot protect guard from graceful group termination"
    );
    io::stdout().write_all(&[1])?;
    io::stdout().flush()?;
    let operation = (|| -> Result<()> {
        let mut moved = false;
        loop {
            let mut input = [0_u8; 1];
            match io::stdin().read(&mut input) {
                Ok(0) => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error).context("read group guard control"),
                Ok(1) if input == *b"M" && !moved => {
                    ensure!(unsafe { libc::getppid() } == parent, "supervisor changed");
                    let target = unsafe { libc::getpgid(parent) };
                    ensure!(target > 1 && target != pid, "invalid supervisor group");
                    // SAFETY: this process moves itself to its parent's group
                    // in the same session. The original group ID remains
                    // reserved because this process keeps its own PID.
                    if unsafe { libc::setpgid(0, target) } != 0 {
                        return Err(io::Error::last_os_error()).context("move group guard");
                    }
                    moved = true;
                    io::stdout().write_all(&[2])?;
                    io::stdout().flush()?;
                }
                _ => anyhow::bail!("invalid group guard command"),
            }
        }
        Ok(())
    })();
    // SAFETY: pid is still this guard's own, unrecycled PID. Before transfer
    // the guard belongs to that group; after transfer only the original group
    // is targeted, never the supervisor's group.
    let status = unsafe { libc::kill(-pid, libc::SIGKILL) };
    if status != 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(error).context("stop orphaned agent group");
        }
    }
    operation?;
    anyhow::bail!("supervisor control was lost")
}

pub(crate) fn prepare(
    supervisor: &Path,
    program: &OsStr,
    arguments: &[OsString],
    receipt: Option<&crate::launch_receipts::Receipt>,
) -> Result<(tokio::process::Command, UnixStream, UnixStream)> {
    use std::os::unix::io::FromRawFd;
    ensure!(
        supervisor.is_absolute(),
        "agent supervisor path must be absolute"
    );
    let (control, initial_child) =
        UnixStream::pair().context("create supervisor control socket")?;
    // The helper's stdio is replaced during spawn. Keep its control endpoint
    // away from descriptors 0, 1 and 2 even if the launcher had a closed fd.
    let duplicated = unsafe { libc::fcntl(initial_child.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
    if duplicated < 0 {
        return Err(io::Error::last_os_error()).context("duplicate supervisor control");
    }
    // SAFETY: fcntl returned a new owned socket descriptor.
    let child_control = unsafe { UnixStream::from_raw_fd(duplicated) };
    drop(initial_child);
    control.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    let fd = child_control.as_raw_fd();
    let receipt_fd = receipt.map(crate::launch_receipts::Receipt::raw_fd);
    ensure!(
        receipt_fd.is_none_or(|receipt| receipt >= 3 && receipt != fd),
        "invalid receipt descriptor"
    );
    let mut command = tokio::process::Command::new(supervisor);
    // Keep the supervisor and relocated guard out of the client's process
    // group, so terminating the client group cannot kill both during cleanup.
    command
        .arg(HELPER_ARGUMENT)
        .arg(program)
        .args(arguments)
        .process_group(0);
    // SAFETY: the closure only invokes async-signal-safe fcntl operations.
    // The descriptor remains owned by child_control until after spawn.
    unsafe {
        command.pre_exec(move || {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                return Err(io::Error::last_os_error());
            }
            if let Some(receipt_fd) = receipt_fd {
                let flags = libc::fcntl(receipt_fd, libc::F_GETFD);
                if flags < 0
                    || libc::fcntl(receipt_fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0
                {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    Ok((command, control, child_control))
}

/// Apply this after all inherited removals and user-selected overrides.
pub(crate) fn reserve_control_environment(
    command: &mut tokio::process::Command,
    child: &UnixStream,
    receipt: Option<&crate::launch_receipts::Receipt>,
) {
    command.env(CONTROL_ENVIRONMENT, child.as_raw_fd().to_string());
    command.env_remove(REPORT_EXIT_ENVIRONMENT);
    command.env_remove(RELAY_ENVIRONMENT);
    if let Some(receipt) = receipt {
        command.env(RECEIPT_ENVIRONMENT, receipt.raw_fd().to_string());
    } else {
        command.env_remove(RECEIPT_ENVIRONMENT);
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn use_acp_stdio_relay(command: &mut tokio::process::Command) {
    command.env(RELAY_ENVIRONMENT, "1");
}

/// Probes additionally need to distinguish the program's exit status from
/// successful process-group cleanup. The agent never receives this setting.
pub(crate) fn reserve_probe_control_environment(
    command: &mut tokio::process::Command,
    child: &UnixStream,
    receipt: Option<&crate::launch_receipts::Receipt>,
) {
    reserve_control_environment(command, child, receipt);
    command.env(REPORT_EXIT_ENVIRONMENT, "1");
}

/// Receive the helper's fixed-size result without ever reading agent output.
pub(crate) fn finish_handshake(control: &mut UnixStream) -> Result<u32> {
    let mut response = [0_u8; 5];
    control
        .read_exact(&mut response)
        .context("agent supervisor handshake failed")?;
    let number = u32::from_be_bytes(response[1..].try_into().expect("fixed response length"));
    match response[0] {
        // Normal ACP uses this socket only for lifetime control. A probe can
        // additionally read its distinct final status after helper exit.
        0 if number > 1 && number <= i32::MAX as u32 => Ok(number),
        1 if number > 0 && number <= i32::MAX as u32 => {
            Err(AgentStartRejected(io::Error::from_raw_os_error(number as i32)).into())
        }
        _ => anyhow::bail!("invalid agent supervisor handshake"),
    }
}

fn send_handshake(control: &mut UnixStream, status: u8, number: u32) -> io::Result<()> {
    let mut response = [0_u8; 5];
    response[0] = status;
    response[1..].copy_from_slice(&number.to_be_bytes());
    control.write_all(&response)
}

/// Read the optional probe result after the supervisor has exited successfully.
/// Status 2 means the child succeeded; 3 means it failed. Both are sent only
/// after the original process group has been confirmed stopped.
pub(crate) fn finish_probe_result(control: &mut UnixStream) -> Result<bool> {
    let mut response = [0_u8; 5];
    control
        .read_exact(&mut response)
        .context("agent supervisor probe result unavailable")?;
    ensure!(response[1..] == [0; 4], "invalid supervisor probe result");
    match response[0] {
        2 => Ok(true),
        3 => Ok(false),
        _ => anyhow::bail!("invalid supervisor probe result"),
    }
}

pub(crate) fn exited_without_reaping(pid: libc::pid_t) -> io::Result<bool> {
    // SAFETY: zeroed siginfo_t is valid storage, and waitid writes to it.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let status = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: waitid initialized the signal information; zero indicates no
    // waitable child when WNOHANG was used.
    Ok(unsafe { info.si_pid() } == pid)
}

fn signal_group(pid: libc::pid_t, signal: libc::c_int) -> io::Result<bool> {
    // The guard remains a live or unreaped child. Its PID, and hence this
    // original group ID, cannot be recycled while the group is signalled.
    let status = unsafe { libc::kill(-pid, signal) };
    if status == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        Ok(false)
    } else {
        Err(error)
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn request_agent_termination(child: &mut Child) -> Result<()> {
    if child.try_wait()?.is_none() {
        // The direct child stays unreaped until this supervisor waits for it.
        let pid = i32::try_from(child.id()).context("invalid supervised child PID")?;
        ensure!(pid > 1, "invalid supervised child PID");
        signal_child(pid, libc::SIGTERM)?;
    }
    Ok(())
}

fn signal_child(pid: libc::pid_t, signal: libc::c_int) -> io::Result<bool> {
    let status = unsafe { libc::kill(pid, signal) };
    if status == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        Ok(false)
    } else {
        Err(error)
    }
}

fn transfer_guard(guard: &mut Child) -> Result<()> {
    guard
        .stdin
        .as_mut()
        .context("group guard control unavailable")?
        .write_all(b"M")
        .context("request group guard transfer")?;
    let output = guard
        .stdout
        .as_mut()
        .context("group guard response unavailable")?;
    let deadline = Instant::now() + GUARD_TRANSFER_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(!remaining.is_zero(), "group guard transfer timed out");
        let millis = i32::try_from(remaining.as_millis().max(1)).unwrap_or(i32::MAX);
        let mut descriptor = libc::pollfd {
            fd: output.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: descriptor refers to the live pipe owned by guard.
        let status = unsafe { libc::poll(&mut descriptor, 1, millis) };
        if status < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        ensure!(
            status > 0 && descriptor.revents & libc::POLLIN != 0,
            "group guard transfer was not acknowledged"
        );
        let mut byte = [0];
        output.read_exact(&mut byte)?;
        ensure!(byte == [2], "invalid group guard transfer response");
        return Ok(());
    }
}

fn wait_for_group_drain(group: libc::pid_t) -> Result<()> {
    let deadline = Instant::now() + GROUP_DRAIN_TIMEOUT;
    loop {
        // Do not reap the guard here: its PID protects this group ID from reuse
        // even after the guard has moved out of the original process group.
        ensure!(
            !exited_without_reaping(group).context("inspect group guard")?,
            "group guard stopped before group termination was confirmed"
        );
        match signal_group(group, 0) {
            Ok(false) => return Ok(()),
            Ok(true) => {}
            // Darwin can return EPERM for a group containing only zombies.
            // It is not proof of absence; wait for the group to disappear.
            Err(error) if error.raw_os_error() == Some(libc::EPERM) => {}
            Err(error) => return Err(error).context("inspect agent process group"),
        }
        ensure!(
            Instant::now() < deadline,
            "agent process group did not stop"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn stop_group(child: &mut Child, guard: &mut Child, leader_exited: bool) -> Result<()> {
    let pid = i32::try_from(child.id()).context("invalid supervised child PID")?;
    let group = i32::try_from(guard.id()).context("invalid guard PID")?;
    // SAFETY: getpgrp has no preconditions. Never target our own group.
    ensure!(
        pid > 1 && group > 1 && group != unsafe { libc::getpgrp() },
        "invalid supervised process group"
    );
    if !leader_exited {
        let _ = signal_group(group, libc::SIGTERM);
        // An agent can leave its original group. Its unreaped PID is ours.
        let _ = signal_child(pid, libc::SIGTERM);
        std::thread::sleep(Duration::from_millis(250));
    }
    // Move the still-live guard out of the target group. Its allocated PID
    // reserves the old group ID while allowing signal 0 to test whether any
    // member remains. If transfer fails, still attempt termination below but
    // never report the group as confirmed stopped.
    let transfer_result = transfer_guard(guard);
    let group_result = signal_group(group, libc::SIGKILL);
    let agent_result = if leader_exited {
        Ok(false)
    } else {
        signal_child(pid, libc::SIGKILL)
    };
    // Reap the agent first, while the guard reserves the old group ID.
    let agent_wait = if agent_result.is_ok() {
        child.wait().map(|_| ())
    } else {
        child.try_wait().map(|_| ())
    };
    let signal_may_have_failed_for_zombies = group_result
        .as_ref()
        .err()
        .is_some_and(|error| error.raw_os_error() == Some(libc::EPERM));
    let group_wait = if transfer_result.is_ok()
        && (group_result.is_ok() || signal_may_have_failed_for_zombies)
        && agent_result.is_ok()
        && agent_wait.is_ok()
    {
        wait_for_group_drain(group)
    } else {
        Err(anyhow::anyhow!("agent group termination was not confirmed"))
    };
    let guard_result = signal_child(group, libc::SIGKILL);
    let guard_wait = if guard_result.is_ok() {
        guard.wait().map(|_| ())
    } else {
        guard.try_wait().map(|_| ())
    };
    transfer_result.context("transfer agent group guard")?;
    agent_result.context("kill supervised agent")?;
    agent_wait.context("reap supervised agent")?;
    if !signal_may_have_failed_for_zombies {
        group_result.context("kill supervised process group")?;
    }
    group_wait?;
    guard_result.context("kill agent group guard")?;
    guard_wait.context("reap agent group guard")?;
    Ok(())
}

fn monitor(
    control: &mut UnixStream,
    child: &mut Child,
    guard: &mut Child,
) -> Result<Option<std::process::ExitStatus>> {
    let guard_pid = i32::try_from(guard.id()).context("invalid guard PID")?;
    let child_status = loop {
        if exited_without_reaping(guard_pid).context("inspect agent group guard")? {
            let _ = stop_group(child, guard, false);
            anyhow::bail!("agent group guard stopped unexpectedly");
        }
        if let Some(status) = child.try_wait().context("inspect supervised agent")? {
            break Some(status);
        }
        let mut descriptor = libc::pollfd {
            fd: control.as_raw_fd(),
            events: libc::POLLIN | libc::POLLHUP,
            revents: 0,
        };
        // SAFETY: descriptor is initialized and points to one live pollfd.
        let status = unsafe { libc::poll(&mut descriptor, 1, 100) };
        if status < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            let _ = stop_group(child, guard, false);
            return Err(error).context("poll supervisor control");
        }
        if status > 0 && descriptor.revents != 0 {
            // No client data is expected after the handshake. EOF, input, or a
            // socket error all end this ownership relationship conservatively.
            break None;
        }
    };
    stop_group(child, guard, child_status.is_some())?;
    Ok(child_status)
}

fn start_group_guard() -> Result<Child> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg(GROUP_GUARD_ARGUMENT)
        .env_remove(CONTROL_ENVIRONMENT)
        .env_remove(REPORT_EXIT_ENVIRONMENT)
        .env_remove(RECEIPT_ENVIRONMENT)
        .env_remove(RELAY_ENVIRONMENT)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
    let mut guard = command.spawn().context("start agent group guard")?;
    let ready = (|| -> Result<()> {
        let stdout = guard
            .stdout
            .as_mut()
            .context("group guard readiness unavailable")?;
        let mut descriptor = libc::pollfd {
            fd: stdout.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: descriptor points to one initialized pollfd.
        let status = unsafe { libc::poll(&mut descriptor, 1, 2_000) };
        ensure!(
            status > 0 && descriptor.revents & libc::POLLIN != 0,
            "group guard readiness timed out"
        );
        let mut byte = [0_u8; 1];
        stdout.read_exact(&mut byte)?;
        ensure!(byte == [1], "invalid group guard readiness");
        let stdout_fd = stdout.as_raw_fd();
        let stdin = guard
            .stdin
            .as_ref()
            .context("group guard control unavailable")?;
        for fd in [stdin.as_raw_fd(), stdout_fd] {
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            ensure!(
                flags >= 0
                    && unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } >= 0,
                "cannot protect group guard control"
            );
        }
        Ok(())
    })();
    if let Err(error) = ready {
        let _ = guard.kill();
        let _ = guard.wait();
        return Err(error);
    }
    Ok(guard)
}

/// Invoked only as an internal child of a trusted launcher, not over HTTP.
pub fn run_helper() -> Result<()> {
    use std::os::unix::io::FromRawFd;
    let fd: i32 = std::env::var(CONTROL_ENVIRONMENT)?.parse()?;
    ensure!(fd >= 3, "invalid supervisor control descriptor");
    // SAFETY: the launcher supplies ownership of this inherited descriptor.
    let mut control = unsafe { UnixStream::from_raw_fd(fd) };
    control
        .peer_addr()
        .context("invalid supervisor control socket")?;
    // Prevent the agent and its descendants from inheriting the control fd.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    ensure!(
        flags >= 0 && unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } >= 0,
        "cannot protect supervisor control socket"
    );
    let mut receipt = if let Some(value) = std::env::var_os(RECEIPT_ENVIRONMENT) {
        let receipt_fd: i32 = value
            .to_str()
            .context("invalid receipt descriptor")?
            .parse()?;
        ensure!(
            receipt_fd >= 3 && receipt_fd != fd,
            "invalid receipt descriptor"
        );
        let flags = unsafe { libc::fcntl(receipt_fd, libc::F_GETFD) };
        ensure!(
            flags >= 0
                && unsafe { libc::fcntl(receipt_fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } >= 0,
            "cannot protect process receipt"
        );
        // SAFETY: the launcher gives this distinct inherited descriptor to the helper.
        let mut file = unsafe { std::fs::File::from_raw_fd(receipt_fd) };
        crate::launch_receipts::verify_pending(&mut file)?;
        Some(file)
    } else {
        None
    };
    // Caught signals reset at exec, but an inherited ignored SIGCHLD would
    // otherwise let the OS reap the agent before its group is stopped.
    ensure!(
        unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) } != libc::SIG_ERR,
        "cannot configure supervisor child handling"
    );
    let report_exit = std::env::var_os(REPORT_EXIT_ENVIRONMENT).as_deref() == Some(OsStr::new("1"));
    #[cfg(target_os = "macos")]
    let relay_stdio =
        !report_exit && std::env::var_os(RELAY_ENVIRONMENT).as_deref() == Some(OsStr::new("1"));
    let mut args = std::env::args_os().skip(2);
    let program = args.next().context("agent executable is missing")?;
    ensure!(!program.is_empty(), "agent executable is missing");
    let mut guard = start_group_guard()?;
    let group = i32::try_from(guard.id()).context("invalid guard PID")?;
    let mut command = Command::new(program);
    command
        .args(args)
        .env_remove(CONTROL_ENVIRONMENT)
        .env_remove(REPORT_EXIT_ENVIRONMENT)
        .env_remove(RECEIPT_ENVIRONMENT)
        .env_remove(RELAY_ENVIRONMENT)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .process_group(group);
    #[cfg(target_os = "macos")]
    if relay_stdio {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let code = error.raw_os_error().unwrap_or(libc::EIO).unsigned_abs();
            let _ = guard.kill();
            let stopped = guard.wait().is_ok();
            if stopped && let Some(receipt) = &mut receipt {
                crate::launch_receipts::confirm_finished(receipt)?;
            }
            let _ = send_handshake(&mut control, 1, code);
            return Err(error).context("start supervised agent");
        }
    };
    if let Err(error) = send_handshake(&mut control, 0, child.id()) {
        if stop_group(&mut child, &mut guard, false).is_ok()
            && let Some(receipt) = &mut receipt
        {
            crate::launch_receipts::confirm_finished(receipt)?;
        }
        return Err(error).context("report supervised agent start");
    }
    #[cfg(target_os = "macos")]
    let status = if relay_stdio {
        let result = crate::supervised_acp_stdio::relay(&control, &mut child, group);
        let exit_status = child.try_wait()?;
        stop_group(&mut child, &mut guard, exit_status.is_some())?;
        let report = result?;
        ensure!(report.confirmed, "ACP cancellation outcome is unconfirmed");
        report.status
    } else {
        monitor(&mut control, &mut child, &mut guard)?
    };
    #[cfg(not(target_os = "macos"))]
    let status = monitor(&mut control, &mut child, &mut guard)?;
    if let Some(receipt) = &mut receipt {
        crate::launch_receipts::confirm_finished(receipt)?;
    }
    if report_exit && let Some(status) = status {
        send_handshake(&mut control, if status.success() { 2 } else { 3 }, 0)
            .context("report supervised probe result")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_result_distinguishes_child_failure_from_invalid_frames() -> Result<()> {
        let (mut writer, mut reader) = UnixStream::pair()?;
        send_handshake(&mut writer, 2, 0)?;
        send_handshake(&mut writer, 3, 0)?;
        send_handshake(&mut writer, 2, 1)?;
        assert!(finish_probe_result(&mut reader)?);
        assert!(!finish_probe_result(&mut reader)?);
        assert!(finish_probe_result(&mut reader).is_err());
        drop(writer);
        assert!(finish_probe_result(&mut reader).is_err());
        Ok(())
    }

    #[test]
    fn explicit_start_rejection_survives_helper_disconnect() -> Result<()> {
        let (mut client, mut helper) = UnixStream::pair()?;
        client.set_read_timeout(Some(Duration::from_secs(1)))?;
        send_handshake(&mut helper, 1, libc::ENOENT as u32)?;
        drop(helper);
        let error = finish_handshake(&mut client).unwrap_err();
        ensure!(
            error.downcast_ref::<AgentStartRejected>().is_some(),
            "explicit rejection was not recognized"
        );
        ensure!(
            error
                .root_cause()
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.kind() == io::ErrorKind::NotFound),
            "underlying launch error was lost"
        );
        Ok(())
    }

    #[test]
    fn malformed_or_missing_handshake_is_not_a_confirmed_rejection() -> Result<()> {
        for response in [vec![], vec![1, 0, 0, 0, 0], vec![2, 0, 0, 0, 1]] {
            let (mut client, mut helper) = UnixStream::pair()?;
            client.set_read_timeout(Some(Duration::from_secs(1)))?;
            helper.write_all(&response)?;
            drop(helper);
            let error = finish_handshake(&mut client).unwrap_err();
            ensure!(
                error.downcast_ref::<AgentStartRejected>().is_none(),
                "invalid handshake was trusted"
            );
        }
        Ok(())
    }

    #[test]
    fn successful_handshake_remains_valid_if_helper_disconnects_immediately() -> Result<()> {
        let (mut client, mut helper) = UnixStream::pair()?;
        client.set_read_timeout(Some(Duration::from_secs(1)))?;
        send_handshake(&mut helper, 0, 42)?;
        drop(helper);
        assert_eq!(finish_handshake(&mut client)?, 42);
        Ok(())
    }
}
