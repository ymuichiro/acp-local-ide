//! Optional manual Chrome check using only a synthetic ACP peer and image.
#![cfg(target_os = "macos")]

use acp_local_ide::{
    application::{AgentLaunchOptions, RunningServer},
    engine::{DirectoryIdentity, PromptAttachments},
    media::ImageInput,
    provider::CopilotLaunch,
    store::{Store, directory_identity},
};
use anyhow::{Context, Result, ensure};
use std::{ffi::OsString, path::PathBuf, time::Duration};

#[path = "support/browser_login.rs"]
mod browser_login;
#[path = "support/migrated_store.rs"]
mod migrated_store;
#[path = "support/synthetic_history.rs"]
mod synthetic_history;

#[tokio::test]
#[ignore = "fixture for isolated Chrome replay recovery"]
async fn replay_recovery_browser_fixture() -> Result<()> {
    use std::io::Write;
    let temp = tempfile::tempdir()?;
    let workspace = temp.path().join("project");
    std::fs::create_dir(&workspace)?;
    let workspace = std::fs::canonicalize(workspace)?;
    let store = Store::open(&temp.path().join("data"))?;
    let password = browser_login::provision(&store)?;
    let workspace_id = store.add_workspace(&workspace)?;
    store.upsert_agent("copilot", "copilot", "/usr/bin/env")?;
    let session = "synthetic-partial-replay";
    let (dev, ino) = directory_identity(&workspace)?;
    let row = store.add_session(
        "copilot",
        session,
        workspace_id,
        &serde_json::json!({"title":"Synthetic partial replay","cwd":workspace,
            "cwdIdentity":{"dev":dev,"ino":ino}}),
    )?;
    let prefix = serde_json::json!({"sessionUpdate":"user_message_chunk",
        "content":{"type":"text","text":"recovery synthetic prompt"}});
    store.append_event(
        Some(row),
        "update",
        &serde_json::json!({"type":"update","replay":true,
        "rowId":row,"agentProfileId":"copilot","sessionId":session,"epoch":"old",
        "bootId":"old","seq":1,"turn":null,"data":prefix}),
    )?;
    let session_file = temp.path().join("fake-sessions.json");
    std::fs::write(
        &session_file,
        serde_json::json!({(session):{"cwd":workspace,
        "title":"Synthetic partial replay","updatedAt":"2026-01-01T00:00:00Z",
        "model":"demo-sonnet","effort":"high","context":"default","used":0,"aic":0,
        "allowAll":"false","history":[prefix,{"sessionUpdate":"agent_message_chunk",
            "content":{"type":"text","text":"recovery synthetic answer"}}]}})
        .to_string(),
    )?;
    let node = std::env::var_os("ACP_TEST_NODE").context("missing synthetic Node executable")?;
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test/fake-copilot.mjs");
    let mut server = RunningServer::start_with_ui_picker_and_launch(
        store,
        "/usr/bin/env".into(),
        vec![
            format!("FAKE_SESSION_FILE={}", session_file.display()).into(),
            node,
            script.into_os_string(),
        ],
        0,
        acp_local_ide::web::UiMode::ExistingCandidate,
        None,
        AgentLaunchOptions {
            environment: vec![],
            supervisor: None,
        },
    )
    .await?;
    let _subscription = server.engine.subscribe().await;
    server
        .engine
        .open_existing(row, CopilotLaunch::default(), None)
        .await?;

    println!(
        "\nACPBROWSER_FIXTURE={}",
        browser_login::manifest(&server, &password, serde_json::json!({}))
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
#[ignore = "fixture for isolated Chrome ACP form and plan tests"]
async fn elicitation_browser_fixture() -> Result<()> {
    use std::io::Write;
    let temp = tempfile::tempdir()?;
    let workspace = temp.path().join(
        if std::env::var_os("ACP_TEST_BROWSER_SETUP_BIDI").is_some() {
            "project\u{202e}example"
        } else {
            "project"
        },
    );
    std::fs::create_dir(&workspace)?;
    let workspace = std::fs::canonicalize(workspace)?;
    std::fs::write(
        workspace.join("reference-browser.txt"),
        "synthetic reference contents\n",
    )?;
    let data = temp.path().join("data");
    let store = Store::open(&data)?;
    let password = browser_login::provision(&store)?;
    let workspace_id = store.add_workspace(&workspace)?;
    if std::env::var_os("ACP_TEST_BROWSER_LARGE_HISTORY").is_some() {
        store.upsert_agent("synthetic-archived", "synthetic", "/usr/bin/env")?;
        let row = store.add_session(
            "synthetic-archived",
            "large-synthetic-history",
            workspace_id,
            &serde_json::json!({"alias":"Large synthetic history"}),
        )?;
        for value in ["Q", "R", "S", "T"] {
            store.append_event(
                Some(row),
                "user",
                &serde_json::json!({"type":"user", "data":value.repeat(9 * 1024 * 1024)}),
            )?;
        }
    }
    let node = std::env::var_os("ACP_TEST_NODE").context("missing synthetic Node executable")?;
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test/fake-copilot.mjs");
    let ui = if std::env::var_os("ACP_TEST_BROWSER_EXISTING").is_some() {
        acp_local_ide::web::UiMode::ExistingPreview
    } else {
        acp_local_ide::web::UiMode::Development
    };
    if std::env::var_os("ACP_TEST_BROWSER_MISSING_RESUME").is_some() {
        let other_workspace = temp.path().join("other-project");
        std::fs::create_dir(&other_workspace)?;
        store.add_workspace(&std::fs::canonicalize(other_workspace)?)?;
    }
    let mut server = RunningServer::start_with_ui(
        store,
        node.clone(),
        vec![script.clone().into_os_string()],
        0,
        ui,
    )
    .await?;
    if std::env::var_os("ACP_TEST_BROWSER_SETUP_FORM").is_none() {
        server
            .engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
    }

    println!(
        "\nACPBROWSER_FIXTURE={}",
        browser_login::manifest(
            &server,
            &password,
            serde_json::json!({"workspace":std::env::var_os("ACP_TEST_BROWSER_SETUP_FORM").map(|_| &workspace)})
        )
    );
    std::io::stdout().flush()?;
    let line = tokio::task::spawn_blocking(|| -> Result<String> {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        Ok(line)
    })
    .await??;
    if line.trim() == "restart" {
        let old_port = server.address().port();
        server.shutdown().await?;
        drop(server);
        let mut next = None;
        for _ in 0..5 {
            let store = Store::open(&data)?;
            let mut candidate = RunningServer::start_with_ui(
                store,
                node.clone(),
                vec![script.clone().into_os_string()],
                0,
                ui,
            )
            .await?;
            if candidate.address().port() != old_port {
                next = Some(candidate);
                break;
            }
            candidate.shutdown().await?;
        }
        server = next.context("could not obtain a different test origin")?;
        server
            .engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;

        println!(
            "\nACPBROWSER_RESTART={}",
            browser_login::manifest(&server, &password, serde_json::json!({}))
        );
        std::io::stdout().flush()?;
        tokio::task::spawn_blocking(|| -> Result<()> {
            let mut line = String::new();
            std::io::stdin().read_line(&mut line)?;
            Ok(())
        })
        .await??;
    }
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "fixture for isolated Chrome raw history record export"]
async fn raw_record_browser_fixture() -> Result<()> {
    use std::io::Write;
    let temp = tempfile::tempdir()?;
    let workspace = temp.path().join("project");
    std::fs::create_dir(&workspace)?;
    let workspace = std::fs::canonicalize(workspace)?;
    let data = temp.path().join("data");
    let store = Store::open(&data)?;
    let password = browser_login::provision(&store)?;
    let workspace_id = store.add_workspace(&workspace)?;
    store.upsert_agent("synthetic", "synthetic", "/usr/bin/env")?;
    store.add_session(
        "synthetic",
        "other-record",
        workspace_id,
        &serde_json::json!({"alias":"別の合成履歴"}),
    )?;
    let row = store.add_session(
        "synthetic",
        "synthetic-record",
        workspace_id,
        &serde_json::json!({"alias":"合成履歴"}),
    )?;
    store.append_event(
        Some(row),
        "user",
        &serde_json::json!({"type":"user", "data":{"text":"x".repeat(1024 * 1024)}}),
    )?;
    drop(store);
    let db = rusqlite::Connection::open(data.join("acp-local-ide.sqlite3"))?;
    db.execute("INSERT INTO legacy_records(file_name,line_number,session_id,raw) VALUES('synthetic.jsonl',1,?1,?2)",
        rusqlite::params![row, b"\xff\0\n".as_slice()])?;
    drop(db);
    let ui = if std::env::var_os("ACP_TEST_BROWSER_EXISTING").is_some() {
        acp_local_ide::web::UiMode::ExistingPreview
    } else {
        acp_local_ide::web::UiMode::Development
    };
    let mut server =
        RunningServer::start_with_ui(Store::open(&data)?, "/usr/bin/env".into(), vec![], 0, ui)
            .await?;

    println!(
        "\nACPBROWSER_FIXTURE={}",
        browser_login::manifest(&server, &password, serde_json::json!({}))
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
#[ignore = "fixture for the isolated Chrome history performance measurement"]
async fn history_benchmark_fixture() -> Result<()> {
    use std::io::Write;

    let temp = tempfile::tempdir()?;
    let workspace = temp.path().join("project");
    std::fs::create_dir(&workspace)?;
    let workspace = std::fs::canonicalize(workspace)?;
    let data = temp.path().join("data");
    let store = Store::open(&data)?;
    let password = browser_login::provision(&store)?;
    store.add_workspace(&workspace)?;
    drop(store);
    let db_path = data.join("acp-local-ide.sqlite3");
    let db = rusqlite::Connection::open(&db_path)?;
    let workspace_id = db.query_row("SELECT id FROM workspaces", [], |row| row.get(0))?;
    drop(db);
    synthetic_history::populate(&db_path, Some(workspace_id))?;
    let node = std::env::var_os("ACP_TEST_NODE").context("missing synthetic Node executable")?;
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test/fake-copilot.mjs");
    let supervisor = PathBuf::from(
        std::env::var_os("ACP_TEST_BUNDLED_SUPERVISOR").context("missing candidate supervisor")?,
    );
    anyhow::ensure!(
        supervisor.is_absolute(),
        "candidate supervisor must be absolute"
    );
    let mut server = RunningServer::start_with_ui_picker_and_launch(
        Store::open(&data)?,
        node,
        vec![script.into_os_string()],
        0,
        acp_local_ide::web::UiMode::ExistingCandidate,
        None,
        AgentLaunchOptions {
            environment: vec![],
            supervisor: Some(supervisor),
        },
    )
    .await?;
    server
        .engine
        .open_new(&workspace, CopilotLaunch::default())
        .await?;

    println!(
        "\nACPBROWSER_FIXTURE={}",
        browser_login::manifest(
            &server,
            &password,
            serde_json::json!({"workspace":workspace})
        )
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
#[ignore = "fixture for the isolated automated Chrome smoke test"]
async fn automated_browser_fixture() -> Result<()> {
    use std::io::Write;

    let temp = tempfile::tempdir()?;
    let workspace = temp.path().join("project");
    std::fs::create_dir(&workspace)?;
    let workspace = std::fs::canonicalize(workspace)?;
    let store = Store::open(&temp.path().join("data"))?;
    let password = browser_login::provision(&store)?;
    store.add_workspace(&workspace)?;
    let node = std::env::var_os("ACP_TEST_NODE").context("missing synthetic Node executable")?;
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test/fake-copilot.mjs");
    let session_file = temp.path().join("fake-sessions.json");
    let candidate = |title| {
        serde_json::json!({
            "cwd":workspace,"title":title,"updatedAt":"2026-01-01T00:00:00Z",
            "model":"demo-sonnet","effort":"high","context":"default","used":0,"aic":0,
            "history":[],"allowAll":"false"
        })
    };
    std::fs::write(
        &session_file,
        serde_json::json!({
            "external-synthetic-a":candidate("External synthetic A"),
            "external-synthetic-b":candidate("External synthetic B"),
            "external-synthetic-c":candidate("External synthetic C")
        })
        .to_string(),
    )?;
    let mut prefix = vec![format!("FAKE_SESSION_FILE={}", session_file.display()).into()];
    if std::env::var_os("ACP_TEST_NO_LIVE_CONTEXT").is_none() {
        prefix.push("FAKE_LIVE_CONTEXT=1".into());
    }
    if std::env::var_os("ACP_TEST_ALTERNATE_CONFIG_IDS").is_some() {
        prefix.push("FAKE_ALTERNATE_CONFIG_IDS=1".into());
    }
    prefix.extend([node, script.into_os_string()]);
    let supervised_launch = || acp_local_ide::application::AgentLaunchOptions {
        environment: vec![],
        supervisor: std::env::var_os("ACP_TEST_BUNDLED_SUPERVISOR").map(PathBuf::from),
    };
    let ui = if std::env::var_os("ACP_TEST_EXISTING_UI").is_some() {
        acp_local_ide::web::UiMode::ExistingPreview
    } else {
        acp_local_ide::web::UiMode::Development
    };
    let mut server = RunningServer::start_with_ui_picker_and_launch(
        store,
        "/usr/bin/env".into(),
        prefix.clone(),
        0,
        ui,
        None,
        supervised_launch(),
    )
    .await?;

    println!(
        "\nACPBROWSER_FIXTURE={}",
        browser_login::manifest(
            &server,
            &password,
            serde_json::json!({"workspace":workspace,"data":std::fs::canonicalize(temp.path().join("data"))?})
        )
    );
    std::io::stdout().flush()?;
    let (sender, mut commands) = tokio::sync::mpsc::unbounded_channel();
    let reader = tokio::task::spawn_blocking(move || -> Result<()> {
        loop {
            let mut line = String::new();
            if std::io::stdin().read_line(&mut line)? == 0 {
                break;
            }
            if sender.send(line.trim().to_owned()).is_err() {
                break;
            }
        }
        Ok(())
    });
    let mut expect_unconfirmed = false;
    while let Some(command) = commands.recv().await {
        match command.as_str() {
            "issue" => {
                println!("ACPBROWSER_READY=1");
                std::io::stdout().flush()?;
            }
            "restart" => {
                let previous_address = server.address();
                server.shutdown().await?;
                drop(server);
                let old_port = std::net::TcpListener::bind(previous_address)?;
                let store = Store::open(&temp.path().join("data"))?;
                server = RunningServer::start_with_ui_picker_and_launch(
                    store,
                    "/usr/bin/env".into(),
                    prefix.clone(),
                    0,
                    ui,
                    None,
                    supervised_launch(),
                )
                .await?;
                drop(old_port);

                println!(
                    "ACPBROWSER_RESTART={}",
                    browser_login::manifest(&server, &password, serde_json::json!({}))
                );
                std::io::stdout().flush()?;
            }
            "expect-unconfirmed" => {
                expect_unconfirmed = true;
                break;
            }
            _ => break,
        }
    }
    let shutdown = server.shutdown().await;
    if expect_unconfirmed {
        ensure!(
            shutdown.as_ref().is_err_and(|error| error
                .chain()
                .any(|source| source.is::<acp_local_ide::acp::AcpProcessCleanupUnconfirmed>()))
                && temp.path().join("data/instance.lock").is_file(),
            "malformed active relay stream did not keep recovery pending"
        );
    } else {
        shutdown?;
    }
    reader.await??;
    Ok(())
}

#[tokio::test]
#[ignore = "fixture for isolated Chrome legacy image recovery"]
async fn legacy_missing_image_browser_fixture() -> Result<()> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use sha2::{Digest, Sha256};
    use std::io::Write;
    let temp = tempfile::tempdir()?;
    let workspace = temp.path().join("project");
    std::fs::create_dir(&workspace)?;
    let data = temp.path().join("data");
    let store = Store::open(&data)?;
    let password = browser_login::provision(&store)?;
    let workspace_id = store.add_workspace(&workspace)?;
    store.upsert_agent("legacy-synthetic", "test", "peer")?;
    let session = store.add_session(
        "legacy-synthetic",
        "legacy-image",
        workspace_id,
        &serde_json::json!({}),
    )?;
    drop(store);
    let image = STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVQIHWP4z8DwHwAFgAI/ScL1GQAAAABJRU5ErkJggg==")?;
    let id = format!("{:x}.png", Sha256::digest(&image));
    let event = serde_json::json!({"type":"user","data":{"text":"synthetic legacy image",
        "images":[{"assetId":id,"mimeType":"image/png"}]}});
    let raw = serde_json::to_vec(&event)?;
    let parsed = serde_json::to_string(&event)?;
    let db = rusqlite::Connection::open(data.join("acp-local-ide.sqlite3"))?;
    db.execute("INSERT INTO legacy_records(file_name,line_number,session_id,raw,parsed_json) VALUES('old',1,?1,?2,?3)",
        rusqlite::params![session, raw, parsed])?;
    db.execute(
        "INSERT INTO legacy_records(file_name,line_number,raw) VALUES('invalid',1,x'ff')",
        [],
    )?;
    drop(db);
    let ui = if std::env::var_os("ACP_TEST_BROWSER_EXISTING").is_some() {
        acp_local_ide::web::UiMode::ExistingPreview
    } else {
        acp_local_ide::web::UiMode::Development
    };
    let mut server =
        RunningServer::start_with_ui(Store::open(&data)?, "/usr/bin/env".into(), vec![], 0, ui)
            .await?;

    println!(
        "\nACP_LEGACY_RECOVERY_FIXTURE={}",
        browser_login::manifest(
            &server,
            &password,
            serde_json::json!({"data":std::fs::canonicalize(&data)?,"mediaId":id})
        )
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
#[ignore = "opens Chrome and waits for the synthetic preview stop marker"]
async fn synthetic_media_history_in_chrome() -> Result<()> {
    let stop = PathBuf::from(
        std::env::var_os("ACP_LOCAL_IDE_MEDIA_STOP").context("missing stop marker path")?,
    );
    anyhow::ensure!(
        stop.is_absolute() && !stop.exists(),
        "stop marker must be a new absolute path"
    );
    let temp = tempfile::tempdir()?;
    let workspace = temp.path().join("project");
    std::fs::create_dir(&workspace)?;
    let store = Store::open(&temp.path().join("data"))?;
    let password = browser_login::provision(&store)?;
    store.add_workspace(&workspace)?;
    let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
    let mut server = RunningServer::start(
        store,
        OsString::from("node"),
        vec![script.into_os_string()],
        0,
    )
    .await?;
    let _subscription = server.engine.subscribe().await;
    let target = server
        .engine
        .open_new(&workspace, CopilotLaunch::default())
        .await?;
    let image = ImageInput {
        mime_type: "image/png".into(),
        data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVQIHWP4z8DwHwAFgAI/ScL1GQAAAABJRU5ErkJggg==".into(),
    };
    server
        .engine
        .submit_once_with_attachments(
            target["sessionId"].as_str().unwrap(),
            target["epoch"].as_str().unwrap(),
            "no-permission synthetic image",
            None,
            &uuid::Uuid::new_v4().to_string(),
            PromptAttachments {
                references: &[],
                images: &[image],
            },
        )
        .await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        while server.engine.snapshot().await["phase"] != "idle" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    println!("Synthetic login: {} / {password}", browser_login::ID);
    println!(
        "Public CA: {}",
        browser_login::manifest(&server, &password, serde_json::Value::Null)["ca"]
    );
    server.open_browser().await?;
    println!(
        "Synthetic image preview: {} (stop marker: {})",
        server.url(),
        stop.display()
    );
    let result = tokio::time::timeout(Duration::from_secs(120), async {
        while !stop.exists() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    server.shutdown().await?;
    result.context("synthetic preview timed out")?;
    Ok(())
}

#[tokio::test]
#[ignore = "opens Chrome for a synthetic migrated inline-image preview"]
async fn synthetic_legacy_image_history_in_chrome() -> Result<()> {
    use serde_json::json;
    let stop = PathBuf::from(
        std::env::var_os("ACP_LOCAL_IDE_MEDIA_STOP").context("missing stop marker path")?,
    );
    anyhow::ensure!(
        stop.is_absolute() && !stop.exists(),
        "stop marker must be a new absolute path"
    );
    let temp = tempfile::tempdir()?;
    let project = temp.path().join("project");
    let data = temp.path().join("legacy");
    std::fs::create_dir(&project)?;
    let project = std::fs::canonicalize(project)?;
    let index = json!({"version":1,"workspaces":[project],"sessions":[{"sessionId":"legacy-one","cwd":project,"title":"旧画像の合成会話"}]});
    let image = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVQIHWP4z8DwHwAFgAI/ScL1GQAAAABJRU5ErkJggg==";
    let event = json!({"type":"user","data":{"id":"legacy-picture","text":"旧形式の合成画像", "images":[{"mimeType":"image/png","data":image}]}});
    drop(Store::open(&data)?);
    migrated_store::seed(
        &rusqlite::Connection::open(data.join("acp-local-ide.sqlite3"))?,
        &index,
        &[("legacy-one", &format!("{event}\n"))],
    )?;
    let store = Store::open(&data)?;
    let password = browser_login::provision(&store)?;
    store.add_workspace(&project)?;
    let row = store.list_sessions()?[0].id;
    let fake = temp.path().join("fake.json");
    std::fs::write(&fake, json!({"legacy-one":{"cwd":project,"title":"旧画像の合成会話","model":"demo-sonnet","effort":"high","context":"default","used":0,"aic":0,"history":[],"allowAll":"false"}}).to_string())?;
    let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
    let mut server = RunningServer::start(
        store,
        "/usr/bin/env".into(),
        vec![
            format!("FAKE_SESSION_FILE={}", fake.display()).into(),
            "node".into(),
            script.into_os_string(),
        ],
        0,
    )
    .await?;
    let _subscription = server.engine.subscribe().await;
    let identity = DirectoryIdentity::from(directory_identity(&project)?);
    server
        .engine
        .open_existing_checked(
            row,
            CopilotLaunch::default(),
            None,
            Some(&identity),
            None,
            None,
        )
        .await?;
    println!("Synthetic login: {} / {password}", browser_login::ID);
    println!(
        "Public CA: {}",
        browser_login::manifest(&server, &password, serde_json::Value::Null)["ca"]
    );
    server.open_browser().await?;
    println!(
        "Synthetic legacy image preview: {} (stop marker: {})",
        server.url(),
        stop.display()
    );
    let result = tokio::time::timeout(Duration::from_secs(120), async {
        while !stop.exists() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    server.shutdown().await?;
    result.context("synthetic preview timed out")?;
    Ok(())
}
