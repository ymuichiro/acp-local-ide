//! Synthetic fixture for measuring the running server and its ACP helpers.
//! It does not start a browser or make model requests.
#![cfg(target_os = "macos")]

use acp_local_ide::{
    application::{AgentLaunchOptions, RunningServer},
    provider::CopilotLaunch,
    store::Store,
    web::UiMode,
};
use anyhow::{Context, Result, ensure};
use std::{io::Write, path::PathBuf};

#[tokio::test]
#[ignore = "fixture for the isolated managed idle footprint measurement"]
async fn managed_idle_fixture() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let workspace = temp.path().join("workspace");
    std::fs::create_dir(&workspace)?;
    let workspace = std::fs::canonicalize(workspace)?;
    let data = temp.path().join("data");
    let store = Store::open(&data)?;
    store.add_workspace(&workspace)?;
    let node = PathBuf::from(std::env::var_os("ACP_TEST_NODE").context("missing test Node")?);
    ensure!(node.is_absolute(), "test Node must be an absolute path");
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test/fake-copilot.mjs");
    let agent_pid_file = temp.path().join("synthetic-agent.pid");
    let mut server = RunningServer::start_with_ui_picker_and_launch(
        store,
        node.into_os_string(),
        vec![script.into_os_string()],
        0,
        UiMode::ExistingPreview,
        None,
        AgentLaunchOptions {
            environment: vec![(
                "FAKE_AGENT_PID_FILE".into(),
                agent_pid_file.clone().into_os_string(),
            )],
            supervisor: Some(PathBuf::from(env!("CARGO_BIN_EXE_acp-local-ide-dev"))),
        },
    )
    .await?;
    server
        .engine
        .open_new(&workspace, CopilotLaunch::default())
        .await?;
    let agent_pid: u32 = std::fs::read_to_string(agent_pid_file)?.trim().parse()?;
    ensure!(agent_pid > 1, "invalid synthetic agent PID");
    println!(
        "\nACPBENCH_READY={}",
        serde_json::json!({"serverPid":std::process::id(),"agentPid":agent_pid})
    );
    std::io::stdout().flush()?;
    tokio::task::spawn_blocking(|| -> Result<()> {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        Ok(())
    })
    .await??;
    server.shutdown().await?;
    drop(server);
    ensure!(
        !data.join("instance.lock").exists(),
        "preview lock was retained"
    );
    Ok(())
}
