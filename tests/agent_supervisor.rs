#![cfg(any(target_os = "macos", target_os = "linux"))]

#[path = "support/https.rs"]
mod https;

use acp_local_ide::{
    acp::{AcpConnection, AcpEvent},
    application::{AgentLaunchOptions, RunningServer},
    engine::SessionTarget,
    provider::CopilotLaunch,
    store::Store,
    web::UiMode,
};
use anyhow::{Context, Result, ensure};
use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::Duration,
};

fn helper() -> &'static Path {
    static HELPER: OnceLock<PathBuf> = OnceLock::new();
    HELPER
        .get_or_init(|| {
            std::env::var_os("ACP_TEST_BUNDLED_SUPERVISOR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_acp-local-ide-dev")))
        })
        .as_path()
}

async fn open_over_http(
    server: &RunningServer,
    workspace: &Path,
) -> Result<(u16, serde_json::Value)> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let now = std::time::Instant::now();
    let address = server.address();
    let token = server.auth.issue_session(&address.to_string(), now)?;
    let body = json!({"target":null,"cwd":workspace.to_str().context("workspace is not UTF-8")?})
        .to_string();
    let request = format!(
        "POST /api/open HTTP/1.1\r\nHost: {address}\r\nOrigin: https://{address}\r\nX-Copilot-Local-Token: {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut stream = https::connect(server).await?;
    stream.write_all(request.as_bytes()).await?;
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(8), stream.read_to_end(&mut response)).await??;
    let boundary = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .context("missing HTTP headers")?;
    let headers = std::str::from_utf8(&response[..boundary])?;
    ensure!(
        !headers
            .to_ascii_lowercase()
            .contains("transfer-encoding: chunked"),
        "unexpected chunked response"
    );
    let status = headers
        .lines()
        .next()
        .context("missing HTTP status")?
        .split_whitespace()
        .nth(1)
        .context("invalid HTTP status")?
        .parse()?;
    Ok((status, serde_json::from_slice(&response[boundary + 4..])?))
}

fn removed_fake_environment() -> Vec<OsString> {
    std::env::vars_os()
        .filter_map(|(key, _)| {
            key.to_str()
                .is_some_and(|name| name.starts_with("FAKE_"))
                .then_some(key)
        })
        .collect()
}

#[test]
fn guard_can_leave_its_agent_group_and_still_stop_it_on_lost_control() -> Result<()> {
    use std::io::{Read, Write};
    use std::os::unix::{io::AsRawFd, process::CommandExt, process::ExitStatusExt};
    use std::process::{Child, Command, Stdio};
    use std::time::Instant;

    struct OwnedChild(Child);
    impl Drop for OwnedChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    fn read_byte(output: &mut std::process::ChildStdout) -> Result<u8> {
        let mut fd = libc::pollfd {
            fd: output.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        ensure!(
            unsafe { libc::poll(&mut fd, 1, 2000) } > 0 && fd.revents & libc::POLLIN != 0,
            "guard did not acknowledge its transition"
        );
        let mut byte = [0];
        output.read_exact(&mut byte)?;
        Ok(byte[0])
    }

    const CHILD_FLAG: &str = "ACP_TEST_ISOLATED_GROUP_TRANSFER";
    if std::env::var_os(CHILD_FLAG).is_some() {
        // This test process is itself in a new group. A guard implementation
        // that accidentally signals its new group cannot affect the test runner.
        ensure!(
            unsafe { libc::getpid() } == unsafe { libc::getpgrp() },
            "test is not isolated"
        );
        let mut guard = OwnedChild(
            Command::new(helper())
                .arg("--internal-acp-group-guard")
                .process_group(0)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()?,
        );
        let group = i32::try_from(guard.0.id())?;
        ensure!(
            group > 1 && group != unsafe { libc::getpgrp() },
            "invalid guard group"
        );
        let output = guard
            .0
            .stdout
            .as_mut()
            .context("guard stdout unavailable")?;
        ensure!(read_byte(output)? == 1, "guard did not start");
        let mut worker = OwnedChild(
            Command::new("/bin/sleep")
                .arg("4")
                .process_group(group)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?,
        );
        ensure!(
            unsafe { libc::getpgid(worker.0.id() as i32) } == group,
            "synthetic worker joined the wrong group"
        );
        guard
            .0
            .stdin
            .as_mut()
            .context("guard stdin unavailable")?
            .write_all(b"M")?;
        let output = guard
            .0
            .stdout
            .as_mut()
            .context("guard stdout unavailable")?;
        ensure!(
            read_byte(output)? == 2,
            "guard did not acknowledge transfer"
        );
        ensure!(
            unsafe { libc::getpgid(group) } == unsafe { libc::getpgrp() },
            "guard did not leave its original group"
        );
        ensure!(
            unsafe { libc::kill(-group, 0) } == 0,
            "worker group disappeared early"
        );
        drop(guard.0.stdin.take()); // Simulate the supervisor losing its control pipe.
        let worker_status = worker.0.wait()?;
        ensure!(
            worker_status.signal() == Some(libc::SIGKILL),
            "worker was not killed"
        );
        let guard_status = guard.0.wait()?;
        ensure!(
            !guard_status.success(),
            "lost supervisor was reported as a clean exit"
        );
        return Ok(());
    }

    let mut child = OwnedChild(
        Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "guard_can_leave_its_agent_group_and_still_stop_it_on_lost_control",
                "--nocapture",
            ])
            .env(CHILD_FLAG, "1")
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?,
    );
    let pid = i32::try_from(child.0.id())?;
    ensure!(
        pid > 1 && pid != unsafe { libc::getpgrp() },
        "invalid isolated test group"
    );
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(status) = child.0.try_wait()? {
            ensure!(status.success(), "isolated guard transfer failed");
            return Ok(());
        }
        if Instant::now() >= deadline {
            // The group contains only the isolated test and its relocated guard.
            unsafe { libc::kill(-pid, libc::SIGKILL) };
            anyhow::bail!("isolated guard transfer timed out");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[tokio::test]
async fn unreaped_group_member_cannot_be_reported_as_confirmed_stopped() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let ready = temp.path().join("ready");
    let finished = temp.path().join("finished");
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("test/fake-group-zombie.py");
    let arguments = [
        script.into_os_string(),
        "agent".into(),
        ready.as_os_str().to_owned(),
        finished.as_os_str().to_owned(),
    ];
    let (connection, _events) = AcpConnection::spawn_supervised(
        helper(),
        "python3".as_ref(),
        &arguments,
        temp.path(),
        &removed_fake_environment(),
        &[],
    )?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !ready.is_file() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .context("synthetic zombie did not become ready")?;
    let closed = tokio::time::timeout(Duration::from_secs(6), connection.close()).await?;
    // The holder has a fixed lifetime even if this assertion fails. Waiting
    // here prevents the test from leaving a synthetic process in the background.
    tokio::time::timeout(Duration::from_secs(6), async {
        while !finished.is_file() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .context("synthetic zombie holder did not finish")?;
    let error = closed.expect_err("an unreaped group member was reported as stopped");
    ensure!(
        error
            .downcast_ref::<acp_local_ide::acp::AcpProcessCleanupUnconfirmed>()
            .is_some(),
        "group drain uncertainty was not propagated"
    );
    Ok(())
}

#[tokio::test]
async fn unreaped_group_member_keeps_the_server_storage_locked() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let workspace = std::fs::canonicalize(temp.path())?;
    let data = workspace.join("data");
    let ready = workspace.join("ready");
    let finished = workspace.join("finished");
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let prefix = vec![
        root.join("test/fake-group-zombie.py").into_os_string(),
        "relay".into(),
        ready.as_os_str().to_owned(),
        finished.as_os_str().to_owned(),
        root.join("test/fake-copilot.mjs").into_os_string(),
    ];
    let store = Store::open(&data)?;
    store.add_workspace(&workspace)?;
    let mut server = RunningServer::start_with_ui_picker_and_launch(
        store,
        "python3".into(),
        prefix,
        0,
        UiMode::Development,
        None,
        AgentLaunchOptions {
            environment: vec![],
            supervisor: Some(helper().to_path_buf()),
        },
    )
    .await?;
    server
        .engine
        .open_new(&workspace, CopilotLaunch::default())
        .await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !ready.is_file() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .context("synthetic zombie did not become ready")?;
    let stopped = tokio::time::timeout(Duration::from_secs(6), server.shutdown()).await?;
    let held_during_shutdown = data.join("instance.lock").exists();
    tokio::time::timeout(Duration::from_secs(6), async {
        while !finished.is_file() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .context("synthetic zombie holder did not finish")?;
    drop(server);
    let error = stopped.expect_err("an unreaped group member allowed a clean shutdown");
    ensure!(
        error
            .downcast_ref::<acp_local_ide::acp::AcpProcessCleanupUnconfirmed>()
            .is_some(),
        "group drain uncertainty was not propagated"
    );
    ensure!(
        held_during_shutdown && data.join("instance.lock").exists(),
        "unconfirmed group cleanup released the storage lock"
    );
    ensure!(
        Store::open(&data).is_err(),
        "a second store opened unexpectedly"
    );
    Ok(())
}

#[tokio::test]
async fn supervised_agent_exchanges_acp_and_stops_even_when_it_ignores_eof() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("test/fake-copilot.mjs");
    let (connection, mut events) = AcpConnection::spawn_supervised(
        helper(),
        "node".as_ref(),
        &[script.into_os_string()],
        temp.path(),
        &removed_fake_environment(),
        &[("FAKE_IGNORE_EOF".into(), "1".into())],
    )?;
    let connection = Arc::new(connection);
    let peer = connection.clone();
    let consumer = tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            match event {
                AcpEvent::Notification { ack, .. } => ack.processed(),
                AcpEvent::PermissionRequest { id, ack, .. } => {
                    let _ = peer
                        .respond(id, json!({"outcome":{"outcome":"cancelled"}}))
                        .await;
                    ack.processed();
                }
                AcpEvent::FormRequest { id, ack, .. } => {
                    let _ = peer.respond(id, json!({"action":"cancel"})).await;
                    ack.processed();
                }
                AcpEvent::Closed { .. } => break,
            }
        }
    });
    let init = connection
        .request(
            "initialize",
            json!({"protocolVersion":1,"clientCapabilities":{}}),
            Duration::from_secs(5),
        )
        .await?;
    ensure!(init["protocolVersion"] == 1, "initialization failed");
    let echo = connection
        .request(
            "test/echo",
            json!({"marker":"synthetic"}),
            Duration::from_secs(5),
        )
        .await?;
    ensure!(
        echo["marker"] == "synthetic",
        "response did not survive supervision"
    );
    tokio::time::timeout(Duration::from_secs(6), connection.close()).await??;
    tokio::time::timeout(Duration::from_secs(6), consumer).await??;
    Ok(())
}

#[tokio::test]
async fn supervised_launch_preserves_missing_executable_error() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let missing = temp.path().join("missing-agent");
    let error = match AcpConnection::spawn_supervised(
        helper(),
        missing.as_os_str(),
        &[] as &[OsString],
        temp.path(),
        &[],
        &[],
    ) {
        Ok(_) => anyhow::bail!("missing agent unexpectedly started"),
        Err(error) => error,
    };
    let io = error
        .root_cause()
        .downcast_ref::<std::io::Error>()
        .context("missing underlying I/O error")?;
    ensure!(
        io.kind() == std::io::ErrorKind::NotFound,
        "wrong spawn error kind: {:?}; chain: {error:#}",
        io.kind()
    );
    Ok(())
}

async fn ordinary_descendant_after_trigger(stop_before_trigger: bool) -> Result<()> {
    let temp = tempfile::tempdir()?;
    let started = temp.path().join("started");
    let probe = temp.path().join("probe");
    let acknowledged = temp.path().join("acknowledged");
    let after_shutdown = temp.path().join("after-shutdown");
    let completed = temp.path().join("completed");
    // Both processes have bounded lifetimes even if this test fails. Only
    // paths inside the temporary directory can be written by the fixture.
    let program = r#"
        const { spawn } = require('node:child_process');
        const child = `
            const fs = require('node:fs');
            process.on('SIGTERM', () => {});
            fs.writeFileSync(process.env.ACP_TEST_STARTED, 'ready');
            const check = setInterval(() => {
                if (fs.existsSync(process.env.ACP_TEST_PROBE) && !fs.existsSync(process.env.ACP_TEST_ACK))
                    fs.writeFileSync(process.env.ACP_TEST_ACK, 'alive');
                if (fs.existsSync(process.env.ACP_TEST_AFTER_SHUTDOWN)) {
                    fs.writeFileSync(process.env.ACP_TEST_DONE, 'done');
                    clearInterval(check); process.exit(0);
                }
            }, 20);
            setTimeout(() => process.exit(0), 25000);
        `;
        spawn(process.execPath, ['-e', child], { stdio: 'ignore' });
        process.stdin.resume();
        setTimeout(() => process.exit(0), 30000);
    "#;
    let arguments = [OsString::from("-e"), OsString::from(program)];
    let overrides = [
        (
            OsString::from("ACP_TEST_STARTED"),
            started.as_os_str().to_owned(),
        ),
        (
            OsString::from("ACP_TEST_DONE"),
            completed.as_os_str().to_owned(),
        ),
        (
            OsString::from("ACP_TEST_PROBE"),
            probe.as_os_str().to_owned(),
        ),
        (
            OsString::from("ACP_TEST_ACK"),
            acknowledged.as_os_str().to_owned(),
        ),
        (
            OsString::from("ACP_TEST_AFTER_SHUTDOWN"),
            after_shutdown.as_os_str().to_owned(),
        ),
    ];
    let (connection, _events) = AcpConnection::spawn_supervised(
        helper(),
        "node".as_ref(),
        &arguments,
        temp.path(),
        &[],
        &overrides,
    )?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !started.is_file() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .context("descendant did not become ready")?;
    std::fs::write(&probe, b"probe")?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !acknowledged.is_file() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .context("descendant did not acknowledge a probe before shutdown")?;
    ensure!(!completed.exists(), "descendant completed before shutdown");
    if stop_before_trigger {
        tokio::time::timeout(Duration::from_secs(6), connection.close()).await??;
    }
    // The descendant already demonstrated it can observe this directory.
    // In the stop case, this trigger follows close; the live control proves
    // that the same trigger produces a write when the child is still running.
    std::fs::write(&after_shutdown, b"trigger")?;
    if stop_before_trigger {
        tokio::time::sleep(Duration::from_millis(3000)).await;
        ensure!(!completed.exists(), "descendant continued after shutdown");
    } else {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !completed.is_file() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .context("live descendant did not respond to the same trigger")?;
        tokio::time::timeout(Duration::from_secs(6), connection.close()).await??;
    }
    Ok(())
}

#[tokio::test]
async fn shutdown_stops_an_ordinary_descendant_that_ignores_sigterm() -> Result<()> {
    ordinary_descendant_after_trigger(true).await
}

#[tokio::test]
async fn live_ordinary_descendant_responds_to_the_same_trigger() -> Result<()> {
    ordinary_descendant_after_trigger(false).await
}

#[tokio::test]
async fn server_launch_uses_supervisor_without_exposing_control_to_agent() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let workspace = std::fs::canonicalize(temp.path())?;
    let data = workspace.join("data");
    let store = Store::open(&data)?;
    store.add_workspace(&workspace)?;
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("test/fake-copilot.mjs");
    let mut server = RunningServer::start_with_ui_picker_and_launch(
        store,
        "node".into(),
        vec![script.into_os_string()],
        0,
        UiMode::Development,
        None,
        AgentLaunchOptions {
            environment: vec![
                ("FAKE_IGNORE_EOF".into(), "1".into()),
                ("FAKE_EXPECT_NO_SUPERVISOR".into(), "1".into()),
                (
                    "ACP_LOCAL_IDE_SUPERVISOR_FD".into(),
                    "untrusted-override".into(),
                ),
            ],
            supervisor: Some(helper().to_path_buf()),
        },
    )
    .await?;
    server
        .engine
        .open_new(&workspace, CopilotLaunch::default())
        .await?;
    tokio::time::timeout(Duration::from_secs(8), server.shutdown()).await??;
    drop(server);
    ensure!(
        !data.join("instance.lock").exists(),
        "clean shutdown retained the lock"
    );
    Ok(())
}

#[tokio::test]
async fn supervised_context_switches_can_restart_the_agent_repeatedly() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let workspace = temp.path().join("workspace");
    std::fs::create_dir(&workspace)?;
    let workspace = std::fs::canonicalize(workspace)?;
    let data = temp.path().join("data");
    let store = Store::open(&data)?;
    store.add_workspace(&workspace)?;
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("test/fake-copilot.mjs");
    let mut server = RunningServer::start_with_ui_picker_and_launch(
        store,
        "node".into(),
        vec![script.into_os_string()],
        0,
        UiMode::Development,
        None,
        AgentLaunchOptions {
            environment: vec![],
            supervisor: Some(helper().to_path_buf()),
        },
    )
    .await?;
    for index in 0..10 {
        let launch = CopilotLaunch {
            context: (index % 2 == 1).then(|| "long_context".to_owned()),
            ..Default::default()
        };
        server
            .engine
            .open_new(&workspace, launch)
            .await
            .with_context(|| format!("synthetic context switch {index}"))?;
    }
    server.shutdown().await?;
    drop(server);
    ensure!(
        !data.join("instance.lock").exists(),
        "confirmed cleanup retained lock"
    );
    Ok(())
}

async fn start_probe_server(
    temp: &tempfile::TempDir,
    extra: Vec<(OsString, OsString)>,
) -> Result<(RunningServer, SessionTarget, u64)> {
    let workspace = temp.path().join("workspace");
    std::fs::create_dir(&workspace)?;
    let workspace = std::fs::canonicalize(workspace)?;
    let store = Store::open(&temp.path().join("data"))?;
    store.add_workspace(&workspace)?;
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("test/supervised-probe-fixture.mjs");
    let mut environment = vec![
        ("FAKE_PROBE_KILL_SUPERVISOR".into(), "0".into()),
        ("FAKE_PROBE_HANG".into(), "0".into()),
        ("FAKE_PROBE_FAIL".into(), "0".into()),
        ("FAKE_PROBE_READY".into(), "".into()),
    ];
    environment.extend(extra);
    let server = RunningServer::start_with_ui_picker_and_launch(
        store,
        "node".into(),
        vec![script.into_os_string()],
        0,
        UiMode::Development,
        None,
        AgentLaunchOptions {
            environment,
            supervisor: Some(helper().to_path_buf()),
        },
    )
    .await?;
    let opened = server
        .engine
        .open_new(&workspace, CopilotLaunch::default())
        .await?;
    let target = SessionTarget {
        session_id: opened["sessionId"]
            .as_str()
            .context("missing session")?
            .into(),
        epoch: opened["epoch"].as_str().context("missing epoch")?.into(),
    };
    let revision = server.engine.snapshot().await["active"]["configRevision"]
        .as_u64()
        .context("missing configuration revision")?;
    Ok((server, target, revision))
}

async fn wait_for_test_file(path: &Path) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !path.is_file() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("synthetic probe child did not become ready")?;
    Ok(())
}

fn probe_marker_environment(temp: &tempfile::TempDir) -> Vec<(OsString, OsString)> {
    [
        ("FAKE_PROBE_READY", "ready"),
        ("FAKE_PROBE_TRIGGER", "trigger"),
        ("FAKE_PROBE_COMPLETED", "completed"),
    ]
    .into_iter()
    .map(|(key, name)| (key.into(), temp.path().join(name).into_os_string()))
    .collect()
}

#[tokio::test]
async fn managed_probe_stops_its_child_before_returning_features() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let mut environment = probe_marker_environment(&temp);
    environment.extend([
        ("FAKE_EXPECT_NO_SUPERVISOR".into(), "1".into()),
        (
            "ACP_LOCAL_IDE_SUPERVISOR_REPORT_EXIT".into(),
            "untrusted".into(),
        ),
    ]);
    let (mut server, target, revision) = start_probe_server(&temp, environment).await?;
    let features = server.engine.cli_features(&target, revision).await?;
    ensure!(
        features.fusion_model && features.fusion_tier_flag,
        "probe output lost"
    );
    ensure!(
        temp.path().join("ready").is_file(),
        "probe child did not start"
    );
    std::fs::write(temp.path().join("trigger"), b"test")?;
    tokio::time::sleep(Duration::from_millis(600)).await;
    ensure!(
        !temp.path().join("completed").exists(),
        "probe child survived cleanup"
    );
    server.shutdown().await?;
    drop(server);
    ensure!(
        !temp.path().join("data/instance.lock").exists(),
        "clean lock was retained"
    );
    Ok(())
}

#[tokio::test]
async fn failed_probe_exit_is_not_treated_as_successful_features() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (mut server, target, revision) =
        start_probe_server(&temp, vec![("FAKE_PROBE_FAIL".into(), "1".into())]).await?;
    ensure!(
        server.engine.cli_features(&target, revision).await.is_err(),
        "failed probe accepted"
    );
    server.shutdown().await?;
    drop(server);
    ensure!(
        !temp.path().join("data/instance.lock").exists(),
        "confirmed failed probe retained lock"
    );
    Ok(())
}

#[tokio::test]
async fn cancelled_probe_finishes_cleanup_after_the_caller_disconnects() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let mut environment = probe_marker_environment(&temp);
    environment.push(("FAKE_PROBE_HANG".into(), "1".into()));
    let (mut server, target, revision) = start_probe_server(&temp, environment).await?;
    let previous_session = target.session_id.clone();
    let engine = server.engine.clone();
    let task = tokio::spawn(async move { engine.cli_features(&target, revision).await });
    wait_for_test_file(&temp.path().join("ready")).await?;
    task.abort();
    let _ = task.await;
    let opened = tokio::time::timeout(
        Duration::from_secs(10),
        server.engine.open_new(
            &temp.path().join("workspace"),
            CopilotLaunch {
                context: Some("long_context".into()),
                ..Default::default()
            },
        ),
    )
    .await??;
    ensure!(
        opened["sessionId"]
            .as_str()
            .is_some_and(|id| id != previous_session),
        "new session did not start after confirmed probe cleanup"
    );
    tokio::time::timeout(Duration::from_secs(10), server.shutdown()).await??;
    drop(server);
    ensure!(
        !temp.path().join("data/instance.lock").exists(),
        "confirmed background cleanup retained lock"
    );
    std::fs::write(temp.path().join("trigger"), b"test")?;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    ensure!(
        !temp.path().join("completed").exists(),
        "cancelled probe child survived"
    );
    Ok(())
}

#[tokio::test]
async fn failed_probe_supervisor_keeps_lock_and_refuses_restart() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (mut server, target, revision) = start_probe_server(
        &temp,
        vec![("FAKE_PROBE_KILL_SUPERVISOR".into(), "1".into())],
    )
    .await?;
    let probe = server.engine.cli_features(&target, revision).await;
    ensure!(
        probe.is_err_and(|error| error
            .downcast_ref::<acp_local_ide::acp::AcpProcessCleanupUnconfirmed>()
            .is_some()),
        "failed probe supervisor was treated as confirmed"
    );
    let restart = server
        .engine
        .open_new(
            &temp.path().join("workspace"),
            CopilotLaunch {
                context: Some("long_context".into()),
                ..Default::default()
            },
        )
        .await;
    ensure!(
        restart.is_err_and(|error| error
            .downcast_ref::<acp_local_ide::acp::AcpProcessCleanupUnconfirmed>()
            .is_some()),
        "a new agent was allowed while probe cleanup was unconfirmed"
    );
    ensure!(
        server.shutdown().await.is_err(),
        "unconfirmed cleanup was accepted"
    );
    drop(server);
    ensure!(
        temp.path().join("data/instance.lock").exists(),
        "unconfirmed probe released lock"
    );
    Ok(())
}

#[tokio::test]
async fn shutdown_waits_for_a_running_probe_to_finish_cleanup() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let mut environment = probe_marker_environment(&temp);
    environment.push(("FAKE_PROBE_HANG".into(), "1".into()));
    let (mut server, target, revision) = start_probe_server(&temp, environment).await?;
    let engine = server.engine.clone();
    let task = tokio::spawn(async move { engine.cli_features(&target, revision).await });
    wait_for_test_file(&temp.path().join("ready")).await?;
    tokio::time::timeout(Duration::from_secs(10), server.shutdown()).await??;
    ensure!(
        task.await?.is_err(),
        "hanging probe was reported successful"
    );
    drop(server);
    ensure!(
        !temp.path().join("data/instance.lock").exists(),
        "confirmed cleanup retained lock"
    );
    std::fs::write(temp.path().join("trigger"), b"test")?;
    tokio::time::sleep(Duration::from_millis(600)).await;
    ensure!(
        !temp.path().join("completed").exists(),
        "probe child survived shutdown"
    );
    Ok(())
}

#[tokio::test]
async fn live_probe_child_responds_to_the_same_trigger() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("test/supervised-probe-fixture.mjs");
    let status = tokio::process::Command::new("node")
        .arg(script)
        .arg("--help")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .envs(probe_marker_environment(&temp))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await?;
    ensure!(status.success(), "synthetic probe did not start");
    std::fs::write(temp.path().join("trigger"), b"test")?;
    wait_for_test_file(&temp.path().join("completed")).await?;
    Ok(())
}

#[tokio::test]
async fn dropping_a_server_with_an_active_agent_keeps_the_store_lock() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let workspace = std::fs::canonicalize(temp.path())?;
    let data = workspace.join("data");
    let store = Store::open(&data)?;
    store.add_workspace(&workspace)?;
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("test/fake-copilot.mjs");
    let server = RunningServer::start_with_ui_picker_and_launch(
        store,
        "node".into(),
        vec![script.into_os_string()],
        0,
        UiMode::Development,
        None,
        AgentLaunchOptions {
            environment: vec![],
            supervisor: Some(helper().to_path_buf()),
        },
    )
    .await?;
    server
        .engine
        .open_new(&workspace, CopilotLaunch::default())
        .await?;
    drop(server);
    tokio::time::sleep(Duration::from_millis(500)).await;
    ensure!(
        data.join("instance.lock").exists(),
        "unconfirmed owner drop released the lock"
    );
    ensure!(
        Store::open(&data).is_err(),
        "second store opened after unconfirmed owner drop"
    );
    Ok(())
}

#[tokio::test]
async fn rejected_agent_spawn_does_not_leave_a_stale_store_lock() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let workspace = std::fs::canonicalize(temp.path())?;
    let data = workspace.join("data");
    let store = Store::open(&data)?;
    store.add_workspace(&workspace)?;
    let mut server = RunningServer::start_with_ui_picker_and_launch(
        store,
        workspace.join("missing-agent").into_os_string(),
        vec![],
        0,
        UiMode::Development,
        None,
        AgentLaunchOptions {
            environment: vec![],
            supervisor: Some(helper().to_path_buf()),
        },
    )
    .await?;
    ensure!(
        server
            .engine
            .open_new(&workspace, CopilotLaunch::default())
            .await
            .is_err(),
        "missing agent started"
    );
    server.shutdown().await?;
    drop(server);
    ensure!(
        !data.join("instance.lock").exists(),
        "rejected spawn left a stale lock"
    );
    Ok(())
}

#[tokio::test]
async fn failed_supervisor_handshake_blocks_new_agent_and_retains_store_lock() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let workspace = std::fs::canonicalize(temp.path())?;
    let data = workspace.join("data");
    let store = Store::open(&data)?;
    store.add_workspace(&workspace)?;
    // This program exits before the handshake and cannot start the fake agent.
    // The caller still must treat the missing handshake as ambiguous.
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("test/fake-copilot.mjs");
    let mut server = RunningServer::start_with_ui_picker_and_launch(
        store,
        "node".into(),
        vec![script.into_os_string()],
        0,
        UiMode::Development,
        None,
        AgentLaunchOptions {
            environment: vec![],
            supervisor: Some("/usr/bin/false".into()),
        },
    )
    .await?;
    let (status, body) = open_over_http(&server, &workspace).await?;
    ensure!(
        status == 409 && body["details"]["kind"] == "agent_process_cleanup_unconfirmed",
        "failed handshake was not reported over authenticated HTTP"
    );
    let error = server
        .engine
        .open_new(&workspace, CopilotLaunch::default())
        .await
        .unwrap_err();
    ensure!(
        error
            .downcast_ref::<acp_local_ide::acp::AcpProcessCleanupUnconfirmed>()
            .is_some(),
        "new launch was not refused as unconfirmed cleanup"
    );
    ensure!(
        server.shutdown().await.is_err(),
        "unconfirmed cleanup was reported as clean shutdown"
    );
    drop(server);
    ensure!(
        data.join("instance.lock").exists(),
        "failed handshake released the store lock"
    );
    Ok(())
}

#[tokio::test]
async fn failed_initialization_reports_unconfirmed_cleanup_before_allowing_retry() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let workspace = std::fs::canonicalize(temp.path())?;
    let data = workspace.join("data");
    let helper_script = workspace.join("slow-supervisor.mjs");
    let release = workspace.join("release-supervisor");
    std::fs::write(
        &helper_script,
        include_str!("../test/fake-slow-supervisor.mjs"),
    )?;
    std::fs::set_permissions(&helper_script, std::fs::Permissions::from_mode(0o700))?;
    let store = Store::open(&data)?;
    store.add_workspace(&workspace)?;
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("test/fake-copilot.mjs");
    let mut server = RunningServer::start_with_ui_picker_and_launch(
        store,
        "node".into(),
        vec![script.into_os_string()],
        0,
        UiMode::Development,
        None,
        AgentLaunchOptions {
            environment: vec![
                ("FAKE_PROTOCOL_VERSION".into(), "unsupported".into()),
                (
                    "FAKE_SUPERVISOR_RELEASE".into(),
                    release.as_os_str().to_owned(),
                ),
            ],
            supervisor: Some(helper_script),
        },
    )
    .await?;
    let (status, body) = open_over_http(&server, &workspace).await?;
    let state = server.engine.snapshot().await;
    let locked = data.join("instance.lock").exists();
    // Always release this bounded fixture before checking observations.
    std::fs::write(release, b"release")?;
    tokio::time::timeout(Duration::from_secs(5), server.shutdown()).await??;
    drop(server);
    ensure!(
        status == 409 && body["details"]["kind"] == "agent_process_cleanup_unconfirmed",
        "initialization failure concealed the unconfirmed process cleanup: {status}"
    );
    ensure!(
        state["phase"] == "offline"
            && state["error"].as_str()
                == Some(
                    acp_local_ide::acp::AcpProcessCleanupUnconfirmed
                        .to_string()
                        .as_str()
                ),
        "runtime state did not report the unconfirmed cleanup"
    );
    ensure!(locked, "unconfirmed cleanup released the lock");
    ensure!(
        !data.join("instance.lock").exists(),
        "confirmed retry retained the store lock"
    );
    Ok(())
}

#[tokio::test]
async fn timed_out_cleanup_can_be_confirmed_on_retry_before_releasing_lock() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let workspace = std::fs::canonicalize(temp.path())?;
    let data = workspace.join("data");
    let helper_script = workspace.join("slow-supervisor.mjs");
    let release = workspace.join("release-supervisor");
    std::fs::write(
        &helper_script,
        include_str!("../test/fake-slow-supervisor.mjs"),
    )?;
    std::fs::set_permissions(&helper_script, std::fs::Permissions::from_mode(0o700))?;
    let store = Store::open(&data)?;
    store.add_workspace(&workspace)?;
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("test/fake-copilot.mjs");
    let mut server = RunningServer::start_with_ui_picker_and_launch(
        store,
        "node".into(),
        vec![script.into_os_string()],
        0,
        UiMode::Development,
        None,
        AgentLaunchOptions {
            environment: vec![(
                "FAKE_SUPERVISOR_RELEASE".into(),
                release.as_os_str().to_owned(),
            )],
            supervisor: Some(helper_script),
        },
    )
    .await?;
    server
        .engine
        .open_new(&workspace, CopilotLaunch::default())
        .await?;
    let first = server.shutdown().await.unwrap_err();
    ensure!(
        first
            .downcast_ref::<acp_local_ide::acp::AcpProcessCleanupUnconfirmed>()
            .is_some(),
        "timeout did not report unconfirmed cleanup"
    );
    ensure!(
        data.join("instance.lock").exists(),
        "timeout released the store lock"
    );
    std::fs::write(release, b"release")?;
    tokio::time::timeout(Duration::from_secs(5), server.shutdown()).await??;
    drop(server);
    ensure!(
        !data.join("instance.lock").exists(),
        "confirmed retry retained the store lock"
    );
    Ok(())
}

#[tokio::test]
async fn unconfirmed_supervisor_cleanup_keeps_store_locked_after_server_drop() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let workspace = std::fs::canonicalize(temp.path())?;
    let data = workspace.join("data");
    let pid_file = workspace.join("agent.pid");
    let store = Store::open(&data)?;
    store.add_workspace(&workspace)?;
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("test/fake-copilot.mjs");
    let mut server = RunningServer::start_with_ui_picker_and_launch(
        store,
        "node".into(),
        vec![script.into_os_string()],
        0,
        UiMode::Development,
        None,
        AgentLaunchOptions {
            environment: vec![(
                "FAKE_AGENT_PID_FILE".into(),
                pid_file.as_os_str().to_owned(),
            )],
            supervisor: Some(helper().to_path_buf()),
        },
    )
    .await?;
    server
        .engine
        .open_new(&workspace, CopilotLaunch::default())
        .await?;
    let pid: i32 = std::fs::read_to_string(&pid_file)?.parse()?;
    // The fake agent was launched only for this test. Its group leader is the
    // supervisor's private guard, not the test runner or any ambient group.
    let group = unsafe { libc::getpgid(pid) };
    ensure!(
        pid > 1 && group > 1 && group != pid && group != unsafe { libc::getpgrp() },
        "invalid test group"
    );
    ensure!(
        unsafe { libc::getpgid(group) } == group,
        "test guard is not its group leader"
    );
    ensure!(
        unsafe { libc::kill(group, libc::SIGKILL) } == 0,
        "could not stop test guard"
    );
    tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            if server.engine.snapshot().await["phase"] == "offline" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .context("failed guard did not close the session")?;
    let error = server
        .engine
        .open_new(&workspace, CopilotLaunch::default())
        .await
        .unwrap_err();
    ensure!(
        error
            .downcast_ref::<acp_local_ide::acp::AcpProcessCleanupUnconfirmed>()
            .is_some(),
        "new agent was not blocked after unconfirmed cleanup"
    );
    ensure!(
        std::fs::read_to_string(&pid_file)?.parse::<i32>()? == pid,
        "a replacement agent started"
    );
    // The guard's unexpected death must be treated as an unconfirmed cleanup,
    // even if the supervisor also succeeds in stopping this particular fake.
    ensure!(
        server.shutdown().await.is_err(),
        "guard failure was reported as clean shutdown"
    );
    drop(server);
    tokio::time::sleep(Duration::from_millis(300)).await;
    ensure!(
        data.join("instance.lock").exists(),
        "unconfirmed cleanup released the store lock"
    );
    Ok(())
}

#[cfg(target_os = "macos")]
async fn retained_stdio_fixture(mode: &str, confirm: bool) -> Result<()> {
    use std::{
        fs::OpenOptions,
        io::Write,
        os::unix::{fs::OpenOptionsExt, io::AsRawFd, net::UnixStream},
        process::Stdio,
    };
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    const PEER: &str = r#"
import json, os, sys, threading, time
from pathlib import Path

def send(value):
    os.write(1, (json.dumps(value) + "\n").encode())

stop_flood = threading.Event()

def flood():
    for _ in range(250000):
        if stop_flood.is_set():
            return
        send({"jsonrpc":"2.0","method":"session/update","params":{"fixture":True}})

for line in sys.stdin:
    request = json.loads(line)
    if request.get("method") == "session/prompt":
        send({"jsonrpc":"2.0","method":"session/update","params":{}})
        if sys.argv[1] == "exit-cleanly":
            time.sleep(0.05)
            sys.exit(0)
        if sys.argv[1] == "partial-frame":
            assert len(os.read(0, 4096)) > 0
            send({"jsonrpc":"2.0","method":"fixture/partial_frame_forwarded"})
            time.sleep(8)
        if sys.argv[1] == "orderly-fragment":
            send({"jsonrpc":"2.0","id":73,"result":{"stopReason":"end_turn"}})
            os.write(1, b'{"jsonrpc":')
            Path("prefix-written").write_text("one")
            time.sleep(0.25)
            os.write(1, b'"2.0","method":"fixture/first"}\n')
            send({"jsonrpc":"2.0","method":"fixture/second"})
            sys.exit(0)
        if sys.argv[1] == "flood":
            send({"jsonrpc":"2.0","method":"session/request_permission", "id":"test-approval","params":{}})
            threading.Thread(target=flood, daemon=True).start()
    elif request.get("id") == "test-approval":
        assert request["result"]["outcome"]["outcome"] == "cancelled"
        Path("permission-answered").write_text("one")
    elif request.get("method") == "session/cancel":
        assert request == {"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"fixture"}}
        with Path("cancelled").open("x") as marker:
            marker.write("one")
        stop_flood.set()
        send({"jsonrpc":"2.0","id":73 if sys.argv[1] in ("ack", "flood") else 74,
              "result":{"stopReason":"cancelled"}})
"#;
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("receipt");
    let mut receipt = OpenOptions::new()
        .create_new(true)
        .write(true)
        .read(true)
        .mode(0o600)
        .open(&path)?;
    receipt.write_all(b"pending\n")?;
    receipt.sync_all()?;

    let (control, inherited) = UnixStream::pair()?;
    let descriptors = [inherited.as_raw_fd(), receipt.as_raw_fd()];
    let mut command = tokio::process::Command::new(helper());
    command
        .args([
            "--internal-acp-supervisor",
            "python3",
            "-u",
            "-c",
            PEER,
            mode,
        ])
        .current_dir(directory.path())
        .env("ACP_LOCAL_IDE_SUPERVISOR_FD", descriptors[0].to_string())
        .env(
            "ACP_LOCAL_IDE_SUPERVISOR_RECEIPT_FD",
            descriptors[1].to_string(),
        )
        .env("ACP_LOCAL_IDE_SUPERVISOR_ACP_STDIO", "1")
        .env_remove("ACP_LOCAL_IDE_SUPERVISOR_REPORT_EXIT")
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: only async-signal-safe fcntl calls on these two owned descriptors.
    unsafe {
        command.pre_exec(move || {
            for fd in descriptors {
                if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    drop(inherited);
    control.set_nonblocking(true)?;
    let mut control = tokio::net::UnixStream::from_std(control)?;
    let mut input = child.stdin.take().context("fixture stdin missing")?;
    let mut output = BufReader::new(child.stdout.take().context("fixture stdout missing")?);

    let status = tokio::time::timeout(Duration::from_secs(8), async {
        use tokio::io::AsyncReadExt;
        let mut handshake = [0; 5];
        control.read_exact(&mut handshake).await?;
        ensure!(handshake[0] == 0, "fixture agent not started");
        input
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":73,\"method\":\"session/prompt\",\"params\":{\"sessionId\":\"fixture\"}}\n")
            .await?;
        let mut line = Vec::new();
        output.read_until(b'\n', &mut line).await?;
        let frame = serde_json::from_slice::<serde_json::Value>(&line)?;
        ensure!(frame["method"] == "session/update", "fixture prompt not started");
        if mode == "partial-frame" {
            let mut frame = serde_json::to_vec(&json!({
                "jsonrpc": "2.0", "method": "fixture/large_frame",
                "params": { "text": "a".repeat(1024 * 1024) },
            }))?;
            frame.push(b'\n');
            input.write_all(&frame).await?;
            line.clear();
            output.read_until(b'\n', &mut line).await?;
            let frame = serde_json::from_slice::<serde_json::Value>(&line)?;
            ensure!(frame["method"] == "fixture/partial_frame_forwarded",
                "fixture did not read a partial frame");
        }
        if mode == "orderly-fragment" {
            line.clear();
            output.read_until(b'\n', &mut line).await?;
            let frame: serde_json::Value = serde_json::from_slice(&line)?;
            ensure!(frame["id"] == 73 && frame["result"]["stopReason"] == "end_turn",
                "fixture prompt did not finish");
            while !directory.path().join("prefix-written").is_file() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            // Let the relay read the prefix while the CLI waits to write its
            // suffix, so orderly EOF switches modes with a buffered prefix.
            tokio::time::sleep(Duration::from_millis(50)).await;
            control.write_all(&[1]).await?;
            for expected in ["fixture/first", "fixture/second"] {
                line.clear();
                output.read_until(b'\n', &mut line).await?;
                let frame: serde_json::Value = serde_json::from_slice(&line)?;
                ensure!(frame["method"] == expected, "relay dropped an orderly EOF fragment");
            }
            return Ok(child.wait().await?);
        }
        if mode == "flood" {
            line.clear();
            output.read_until(b'\n', &mut line).await?;
            let frame = serde_json::from_slice::<serde_json::Value>(&line)?;
            ensure!(frame["id"] == "test-approval", "fixture did not request permission");
            // Read real frames while a continuously ready CLI is writing and
            // require both a client response and a client notification to pass.
            input.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":\"test-approval\",\"result\":{\"outcome\":{\"outcome\":\"cancelled\"}}}\n").await?;
            input.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"session/cancel\",\"params\":{\"sessionId\":\"fixture\"}}\n").await?;
            loop {
                line.clear();
                ensure!(output.read_until(b'\n', &mut line).await? > 0, "fixture ACP output closed");
                let frame: serde_json::Value = serde_json::from_slice(&line)?;
                if frame["id"] == 73 {
                    ensure!(frame["result"]["stopReason"] == "cancelled", "fixture prompt not cancelled");
                    break;
                }
            }
            ensure!(directory.path().join("permission-answered").is_file(), "relay stalled permission response");
            control.write_all(&[1]).await?;
            return Ok(child.wait().await?);
        }
        if mode != "exit-cleanly" {
            // All application pipes and its private endpoint disappear together.
            drop(input);
            drop(output);
            drop(control);
            drop(child.stderr.take());
            return Ok::<_, anyhow::Error>(child.wait().await?);
        }
        let status = child.wait().await?;
        drop(control);
        Ok(status)
    })
    .await;
    if status.is_err() {
        // Let a bounded supervisor cleanup finish even if the fixture times out.
        let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
    }
    assert_eq!(status??.success(), confirm);
    assert_eq!(
        std::fs::read_to_string(path)?,
        if confirm {
            "original-group-stopped\n"
        } else {
            "pending\n"
        }
    );
    assert_eq!(
        directory.path().join("cancelled").exists(),
        matches!(mode, "ack" | "wrong-rpc-id" | "flood")
    );
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn retained_stdio_requires_the_original_cancelled_prompt_response() -> Result<()> {
    retained_stdio_fixture("ack", true).await?;
    retained_stdio_fixture("wrong-rpc-id", false).await
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn retained_stdio_keeps_recovery_after_orderly_cli_exit_with_a_live_owner() -> Result<()> {
    retained_stdio_fixture("exit-cleanly", true).await
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn retained_stdio_leaves_recovery_pending_after_a_partially_forwarded_frame() -> Result<()> {
    retained_stdio_fixture("partial-frame", false).await
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn retained_stdio_passes_stop_and_permission_reply_during_agent_output() -> Result<()> {
    retained_stdio_fixture("flood", true).await
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn retained_stdio_finishes_a_fragment_before_orderly_eof() -> Result<()> {
    retained_stdio_fixture("orderly-fragment", true).await
}
