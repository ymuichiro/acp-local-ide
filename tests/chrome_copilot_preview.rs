//! Fixture for a bounded, isolated real Copilot + installed Chrome probe.
#![cfg(target_os = "macos")]

#[path = "support/browser_login.rs"]
mod browser_login;

use acp_local_ide::{
    application::{AgentLaunchOptions, RunningServer},
    browser,
    files::{FileAccessError, WorkspaceFiles},
    provider::CopilotLaunch,
    review::{self, Scope},
    store::Store,
    web::UiMode,
};
use anyhow::{Context, Result, ensure};
use std::{
    io::Write,
    path::{Path, PathBuf},
};

#[tokio::test]
#[ignore = "requires the bounded browser/Copilot probe harness and may use a model request"]
async fn model_browser_fixture() -> Result<()> {
    ensure!(
        std::env::var_os("ACP_TEST_BROWSER_MODEL_PROBE").as_deref() == Some("1".as_ref()),
        "this fixture requires the isolated probe harness"
    );
    let root = PathBuf::from(std::env::var_os("ACP_PROBE_ROOT").context("missing probe root")?)
        .canonicalize()?;
    let workspace = root.join("workspace").canonicalize()?;
    let data = root.join("data");
    ensure!(workspace.parent() == Some(root.as_path()) && !data.exists());
    let store = Store::open(&data)?;
    let password = browser_login::provision(&store)?;
    if std::env::var_os("ACP_PROBE_START_EMPTY").as_deref() != Some("1".as_ref()) {
        store.add_workspace(&workspace)?;
    }
    let executable = std::env::var_os("ACP_PROBE_COPILOT").context("missing Copilot path")?;
    let command = if std::env::var_os("ACP_PROBE_SELECTED_CLI").as_deref() == Some("1".as_ref()) {
        store.set_copilot_executable_preference(Some(Path::new(&executable)))?;
        "copilot".into()
    } else {
        executable
    };
    let supervisor =
        PathBuf::from(std::env::var_os("ACP_TEST_SUPERVISOR").context("missing probe supervisor")?);
    let ui = match std::env::var("ACP_PROBE_UI").as_deref() {
        Ok("existing") => UiMode::ExistingPreview,
        _ => UiMode::Development,
    };
    let mut server = RunningServer::start_with_ui_picker_and_launch(
        store,
        command,
        vec![],
        0,
        ui,
        None,
        AgentLaunchOptions {
            environment: vec![],
            supervisor: Some(supervisor),
        },
    )
    .await?;
    if std::env::var_os("ACP_PROBE_UI_START").as_deref() != Some("1".as_ref()) {
        server
            .engine
            .open_new(
                &workspace,
                CopilotLaunch {
                    model: Some("gpt-6-luna".into()),
                    ..Default::default()
                },
            )
            .await?;
    }
    let review_kind = match WorkspaceFiles::open(&workspace) {
        Err(error) if error.downcast_ref::<FileAccessError>() == Some(&FileAccessError::Denied) => {
            "workspace_denied"
        }
        Err(error)
            if error.downcast_ref::<FileAccessError>() == Some(&FileAccessError::Missing) =>
        {
            "workspace_missing"
        }
        Err(_) => "workspace_open",
        Ok(files) => match review::review(&files, Scope::Working, None, None, None, None).await {
            Ok(result) if result.available && result.is_git => "ok",
            Ok(_) => "not_git",
            Err(error) if error.to_string() == "Git repository could not be verified" => {
                "repository"
            }
            Err(error) if error.to_string() == "Git object format unavailable" => "object_format",
            Err(error) if error.to_string() == "Git index could not be read" => "index",
            Err(error) if error.to_string() == "Git is unavailable" => "executable",
            Err(_) => "other",
        },
    };
    println!("\nACPBROWSER_GIT_PREFLIGHT={review_kind}");
    // The harness reads this from a pipe and never records it.
    println!(
        "\nACPBROWSER_MODEL_FIXTURE={}",
        browser_login::manifest(&server, &password, serde_json::Value::Null)
    );
    std::io::stdout().flush()?;
    tokio::task::spawn_blocking(|| -> Result<()> {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        Ok(())
    })
    .await??;
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "opens an installed Chrome tab for an isolated probe"]
async fn open_normal_browser_fixture() -> Result<()> {
    ensure!(
        std::env::var_os("ACP_TEST_BROWSER_MODEL_PROBE").as_deref() == Some("1".as_ref()),
        "this fixture requires the isolated probe harness"
    );
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    ensure!(line.len() <= 4096, "probe input too large");
    let value: serde_json::Value = serde_json::from_str(&line)?;
    let address: std::net::SocketAddr = value["address"]
        .as_str()
        .context("missing local address")?
        .parse()?;
    ensure!(address.ip() == std::net::Ipv4Addr::LOCALHOST);
    browser::open_chrome(&format!("https://{address}/")).await?;
    Ok(())
}
