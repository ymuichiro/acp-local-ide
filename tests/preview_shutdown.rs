#![cfg(unix)]

#[path = "support/https.rs"]
mod https;

use anyhow::{Context, Result, ensure};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[test]
fn immediate_interrupt_and_termination_release_the_lock() -> Result<()> {
    for signal in [libc::SIGINT, libc::SIGTERM] {
        let temp = tempfile::tempdir()?;
        let data = temp.path().canonicalize()?.join("data");
        let mut child = ChildGuard(
            Command::new(env!("CARGO_BIN_EXE_acp-local-ide-dev"))
                .args(["--experimental", "--data-dir"])
                .arg(&data)
                .args(["--no-browser", "--port", "0"])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?,
        );
        let output = child.0.stdout.take().context("no child stdout")?;
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            let result = BufReader::new(output).read_line(&mut line).map(|_| line);
            let _ = sender.send(result);
        });
        let line = receiver.recv_timeout(Duration::from_secs(10))??;
        ensure!(
            line.starts_with("Development preview is running on https://127.0.0.1:"),
            "server did not start"
        );
        // SAFETY: the PID belongs to our live child process and signal is a
        // valid POSIX signal; this does not target another process group.
        ensure!(
            unsafe { libc::kill(child.0.id() as i32, signal) } == 0,
            "could not send signal"
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.0.try_wait()? {
                break status;
            }
            ensure!(
                Instant::now() < deadline,
                "server did not stop after signal"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        ensure!(status.success(), "server exited with {status}");
        ensure!(
            !data.join("instance.lock").exists(),
            "server left the instance lock"
        );
    }
    Ok(())
}

#[tokio::test]
async fn launcher_serves_existing_interface_by_default_and_can_select_development_ui() -> Result<()>
{
    for (ui_option, expected_script) in [
        (None, "src=\"/app.mjs\""),
        (Some("--existing-ui"), "src=\"/app.mjs\""),
        (Some("--development-ui"), "src=\"/dev-app.mjs\""),
    ] {
        let temp = tempfile::tempdir()?;
        let data = temp.path().canonicalize()?.join("data");
        let mut command = Command::new(env!("CARGO_BIN_EXE_acp-local-ide-dev"));
        command
            .args(["--experimental", "--data-dir"])
            .arg(&data)
            .args(["--no-browser", "--port", "0"]);
        if let Some(option) = ui_option {
            command.arg(option);
        }
        let mut child = ChildGuard(
            command
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?,
        );
        let output = child.0.stdout.take().context("no child stdout")?;
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            let result = BufReader::new(output).read_line(&mut line).map(|_| line);
            let _ = sender.send(result);
        });
        let line = receiver.recv_timeout(Duration::from_secs(10))??;
        let address = line
            .strip_prefix("Development preview is running on https://")
            .and_then(|rest| rest.split_once("/. Press").map(|(address, _)| address))
            .context("launcher did not announce a preview address")?;
        use rustls::pki_types::{CertificateDer, pem::PemObject};
        let identity: serde_json::Value =
            serde_json::from_slice(&std::fs::read(data.join("https-identity-v1.json"))?)?;
        let ca = CertificateDer::from_pem_slice(
            identity["certificate"]
                .as_str()
                .context("missing CA")?
                .as_bytes(),
        )?;
        let mut stream = https::connect_with_ca(address.parse()?, &ca).await?;
        stream
            .write_all(
                format!("GET / HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            )
            .await?;
        let mut response = String::new();
        tokio::time::timeout(Duration::from_secs(5), stream.read_to_string(&mut response))
            .await??;
        ensure!(
            response.starts_with("HTTP/1.1 200") && response.contains(expected_script),
            "selected interface was not served"
        );
        // SAFETY: the PID identifies the live child started above.
        ensure!(
            unsafe { libc::kill(child.0.id() as i32, libc::SIGTERM) } == 0,
            "could not send SIGTERM"
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.0.try_wait()? {
                break status;
            }
            ensure!(Instant::now() < deadline, "preview did not stop");
            std::thread::sleep(Duration::from_millis(10));
        };
        ensure!(
            status.success() && !data.join("instance.lock").exists(),
            "preview did not exit cleanly"
        );
    }
    Ok(())
}

#[test]
fn existing_interface_option_cannot_be_combined_with_schema_upgrade() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let data = temp.path().canonicalize()?.join("not-created");
    for option in ["--existing-ui", "--development-ui"] {
        let output = Command::new(env!("CARGO_BIN_EXE_acp-local-ide-dev"))
            .args(["--experimental", option, "--data-dir"])
            .arg(&data)
            .args(["--upgrade-schema-from", "6"])
            .output()?;
        ensure!(!output.status.success(), "incompatible modes were accepted");
        ensure!(
            !data.exists(),
            "incompatible modes created a data directory"
        );
    }
    let output = Command::new(env!("CARGO_BIN_EXE_acp-local-ide-dev"))
        .args([
            "--experimental",
            "--existing-ui",
            "--development-ui",
            "--data-dir",
        ])
        .arg(&data)
        .output()?;
    ensure!(
        !output.status.success(),
        "conflicting UI modes were accepted"
    );
    ensure!(
        !data.exists(),
        "conflicting UI modes created a data directory"
    );
    Ok(())
}

#[test]
fn lock_recovery_options_refuse_combination_without_creating_data() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let data = temp.path().canonicalize()?.join("not-created");
    for option in [
        "--inspect-lock",
        "--no-browser",
        "--port",
        "0",
        "--existing-ui",
        "--development-ui",
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_acp-local-ide-dev"))
            .args(["--experimental", "--data-dir"])
            .arg(&data)
            .args(["--recover-pre-agent-lock", option])
            .output()?;
        ensure!(
            !output.status.success(),
            "incompatible lock modes were accepted"
        );
        ensure!(
            !data.exists(),
            "incompatible lock modes created a data directory"
        );
    }
    Ok(())
}

#[test]
fn explicit_recovery_clears_a_crashed_rust_launcher_lock_before_any_agent_starts() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let data = temp.path().canonicalize()?.join("data");
    let mut child = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_acp-local-ide-dev"))
            .args(["--experimental", "--data-dir"])
            .arg(&data)
            .args(["--no-browser", "--port", "0"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?,
    );
    let output = child.0.stdout.take().context("no child stdout")?;
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let result = BufReader::new(output).read_line(&mut line).map(|_| line);
        let _ = sender.send(result);
    });
    let line = receiver.recv_timeout(Duration::from_secs(10))??;
    ensure!(
        line.starts_with("Development preview is running on https://127.0.0.1:"),
        "server did not start"
    );
    // The only process killed here is the isolated launcher owned by this test.
    child.0.kill()?;
    child.0.wait()?;
    let lock = data.join("instance.lock");
    let record: serde_json::Value = serde_json::from_slice(&std::fs::read(&lock)?)?;
    ensure!(
        record["runtime"] == "rust-preview-v2" && record["agentProcessesPossible"] == false,
        "runtime marker missing"
    );
    let recovered = Command::new(env!("CARGO_BIN_EXE_acp-local-ide-dev"))
        .args(["--experimental", "--data-dir"])
        .arg(&data)
        .arg("--recover-pre-agent-lock")
        .output()?;
    ensure!(
        recovered.status.success(),
        "verified pre-agent lock was not recovered"
    );
    ensure!(!lock.exists(), "verified pre-agent lock remains");
    let reopened = acp_local_ide::store::Store::open(&data)?;
    drop(reopened);
    ensure!(!lock.exists(), "reopened store did not release its lock");
    Ok(())
}

#[test]
#[ignore = "child fixture for post-agent crash recovery test"]
fn agent_started_crash_fixture() -> Result<()> {
    let data = std::path::PathBuf::from(
        std::env::var_os("ACP_TEST_CHILD_DATA").context("missing test data")?,
    );
    let workspace = data
        .parent()
        .context("missing test parent")?
        .join("project");
    std::fs::create_dir(&workspace)?;
    let store = acp_local_ide::store::Store::open(&data)?;
    store.add_workspace(&workspace)?;
    let script = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test/fake-copilot.mjs");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let engine = acp_local_ide::engine::SessionEngine::new(
            store,
            "node".into(),
            vec![script.into_os_string()],
        )
        .with_supervisor(
            std::env::var_os("ACP_TEST_CHILD_SUPERVISOR").map(std::path::PathBuf::from),
        );
        let _subscription = engine.subscribe().await;
        engine
            .open_new(
                &workspace,
                acp_local_ide::provider::CopilotLaunch::default(),
            )
            .await?;
        println!("ACP_AGENT_CHILD_READY");
        std::io::stdout().flush()?;
        tokio::task::spawn_blocking(|| -> Result<()> {
            let mut line = String::new();
            std::io::stdin().read_line(&mut line)?;
            Ok(())
        })
        .await??;
        engine.shutdown().await?;
        Ok::<(), anyhow::Error>(())
    })
}

#[test]
fn recovery_refuses_a_real_crashed_launcher_after_agent_start() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let data = temp.path().canonicalize()?.join("data");
    let eof = temp.path().join("fake-agent-eof");
    acp_local_ide::preview::prepare_data_directory(&data)?;
    let mut child = ChildGuard(
        Command::new(std::env::current_exe()?)
            .args([
                "--ignored",
                "--exact",
                "agent_started_crash_fixture",
                "--nocapture",
            ])
            .env_clear()
            .env(
                "PATH",
                std::env::var_os("PATH").context("PATH unavailable")?,
            )
            .env("HOME", temp.path())
            .env("ACP_TEST_CHILD_DATA", &data)
            .env("FAKE_EOF_MARKER", &eof)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?,
    );
    let output = child.0.stdout.take().context("no child stdout")?;
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(output).lines() {
            match line {
                Ok(line) if line.contains("ACP_AGENT_CHILD_READY") => {
                    let _ = sender.send(true);
                    return;
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        let _ = sender.send(false);
    });
    ensure!(
        receiver.recv_timeout(Duration::from_secs(15))?,
        "agent fixture did not start"
    );
    child.0.kill()?;
    child.0.wait()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !eof.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    ensure!(
        eof.exists(),
        "synthetic agent did not observe the closed input"
    );
    let lock = data.join("instance.lock");
    let before = std::fs::read(&lock)?;
    let record: serde_json::Value = serde_json::from_slice(&before)?;
    ensure!(
        record["runtime"] == "rust-preview-v2" && record["agentProcessesPossible"] == true,
        "agent start was not recorded"
    );
    let result = Command::new(env!("CARGO_BIN_EXE_acp-local-ide-dev"))
        .args(["--experimental", "--data-dir"])
        .arg(&data)
        .arg("--recover-pre-agent-lock")
        .output()?;
    ensure!(
        !result.status.success(),
        "post-agent lock must not be recovered automatically"
    );
    ensure!(std::fs::read(&lock)? == before, "post-agent lock changed");
    Ok(())
}

#[test]
fn managed_agent_crash_recovers_automatically_after_confirmed_group_stop() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let data = temp.path().canonicalize()?.join("data");
    let pid_file = temp.path().join("agent-pid");
    acp_local_ide::preview::prepare_data_directory(&data)?;
    let mut child = ChildGuard(
        Command::new(std::env::current_exe()?)
            .args([
                "--ignored",
                "--exact",
                "agent_started_crash_fixture",
                "--nocapture",
            ])
            .env_clear()
            .env(
                "PATH",
                std::env::var_os("PATH").context("PATH unavailable")?,
            )
            .env("HOME", temp.path())
            .env("ACP_TEST_CHILD_DATA", &data)
            .env(
                "ACP_TEST_CHILD_SUPERVISOR",
                env!("CARGO_BIN_EXE_acp-local-ide-dev"),
            )
            .env("FAKE_AGENT_PID_FILE", &pid_file)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?,
    );
    let output = child.0.stdout.take().context("no child stdout")?;
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let ready = BufReader::new(output)
            .lines()
            .map_while(Result::ok)
            .any(|line| line.contains("ACP_AGENT_CHILD_READY"));
        let _ = sender.send(ready);
    });
    ensure!(
        receiver.recv_timeout(Duration::from_secs(15))?,
        "managed fixture did not start"
    );
    let pid: i32 = std::fs::read_to_string(&pid_file)?.parse()?;
    ensure!(pid > 1, "invalid synthetic agent PID");
    let lock = data.join("instance.lock");
    let before = std::fs::read(&lock)?;
    let record: serde_json::Value = serde_json::from_slice(&before)?;
    ensure!(
        record["runtime"] == "rust-preview-v3",
        "managed receipt lock missing"
    );
    ensure!(
        acp_local_ide::diagnostics::recover_supervised_preview_lock(&data).is_err(),
        "live owner was recovered"
    );
    ensure!(std::fs::read(&lock)? == before, "live owner's lock changed");

    child.0.kill()?;
    child.0.wait()?;
    let owner = record["owner"].as_str().context("receipt owner missing")?;
    let journal = data.join(format!(".acp-process-receipts-{owner}"));
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let entries = std::fs::read_dir(&journal)?.collect::<std::io::Result<Vec<_>>>()?;
        let receipts: Vec<_> = entries
            .iter()
            .filter(|entry| entry.file_name() != "owner")
            .collect();
        if !receipts.is_empty()
            && receipts.iter().all(|entry| {
                std::fs::read(entry.path()).is_ok_and(|bytes| bytes == b"original-group-stopped\n")
            })
        {
            break;
        }
        ensure!(
            Instant::now() < deadline,
            "supervisor did not confirm group stop"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    // SAFETY: signal 0 only checks the test's recorded child PID.
    ensure!(
        unsafe { libc::kill(pid, 0) } != 0
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH),
        "synthetic agent still exists after receipt completion"
    );
    let mut restarted = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_acp-local-ide-dev"))
            .args(["--experimental", "--data-dir"])
            .arg(&data)
            .args(["--no-browser", "--port", "0"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?,
    );
    let stdout = restarted.0.stdout.take().context("no restart stdout")?;
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = sender.send(BufReader::new(stdout).read_line(&mut line).map(|_| line));
    });
    let line = receiver.recv_timeout(Duration::from_secs(10))??;
    ensure!(
        line.starts_with("Development preview is running on https://127.0.0.1:"),
        "automatic recovery did not restart the server"
    );
    ensure!(!journal.exists(), "completed receipt journal remains");
    // SAFETY: the PID is the live server child started above.
    ensure!(
        unsafe { libc::kill(restarted.0.id() as i32, libc::SIGTERM) } == 0,
        "could not stop restarted server"
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = restarted.0.try_wait()? {
            ensure!(status.success(), "restarted server did not stop cleanly");
            break;
        }
        ensure!(Instant::now() < deadline, "restarted server did not stop");
        std::thread::sleep(Duration::from_millis(10));
    }
    ensure!(!lock.exists(), "restarted server left a lock");
    Ok(())
}
