//! Explicit, isolated development preview. This is not a release launcher.

use acp_local_ide::{
    application::{AgentLaunchOptions, RunningServer, ServerBinding},
    folder_picker::{FolderPicker, is_helper_invocation, run_native_helper},
    preview::prepare_data_directory,
    store::Store,
    web::UiMode,
};
use anyhow::{Context, Result, bail, ensure};
use std::ffi::OsString;
use std::fs;
use std::path::PathBuf;

struct Options {
    data: PathBuf,
    agent: OsString,
    prefix: Vec<OsString>,
    binding: ServerBinding,
    open_browser: bool,
    upgrade_schema_from: Option<u8>,
    ui: UiMode,
    inspect_lock: bool,
    recover_pre_agent_lock: bool,
    recover_pre_agent_lock_and_stale_socket: bool,
    recover_supervised_lock: bool,
}

fn options() -> Result<Options> {
    let mut args = std::env::args_os().skip(1);
    let mut experimental = false;
    let mut data = None;
    let mut agent = OsString::from("copilot");
    let mut prefix = Vec::new();
    let mut binding = ServerBinding::default();
    let mut open_browser = true;
    let mut upgrade_schema_from = None;
    let mut ui = None;
    let mut inspect_lock = false;
    let mut recover_pre_agent_lock = false;
    let mut recover_pre_agent_lock_and_stale_socket = false;
    let mut recover_supervised_lock = false;
    while let Some(arg) = args.next() {
        if binding.read_option(&arg, &mut args)? {
            continue;
        }
        match arg.to_str() {
            Some("--experimental") => experimental = true,
            Some("--no-browser") => open_browser = false,
            Some("--existing-ui" | "--development-ui") => {
                let selected = if arg == "--existing-ui" {
                    UiMode::ExistingPreview
                } else {
                    UiMode::Development
                };
                ensure!(
                    ui.is_none_or(|previous| previous == selected),
                    "choose one UI mode"
                );
                ui = Some(selected);
            }
            Some("--inspect-lock") => inspect_lock = true,
            Some("--recover-pre-agent-lock") => recover_pre_agent_lock = true,
            Some("--recover-pre-agent-lock-and-stale-socket") => {
                recover_pre_agent_lock_and_stale_socket = true
            }
            Some("--recover-supervised-lock") => recover_supervised_lock = true,
            Some("--data-dir") => {
                data = Some(PathBuf::from(
                    args.next().context("--data-dir needs a path")?,
                ))
            }
            Some("--agent") => agent = args.next().context("--agent needs an executable")?,
            Some("--agent-arg") => {
                prefix.push(args.next().context("--agent-arg needs an argument")?)
            }
            Some("--port") => {
                let port = args
                    .next()
                    .context("--port needs a value")?
                    .to_str()
                    .context("invalid port")?
                    .parse()?;
                binding.listen.set_port(port);
            }
            Some("--upgrade-schema-from") => {
                ensure!(
                    upgrade_schema_from.is_none(),
                    "--upgrade-schema-from may only be specified once"
                );
                let version: u8 = args
                    .next()
                    .context("--upgrade-schema-from needs a version")?
                    .to_str()
                    .context("invalid schema version")?
                    .parse()?;
                ensure!(
                    (1..acp_local_ide::migration::CURRENT_PREVIEW_SCHEMA_VERSION)
                        .contains(&i64::from(version)),
                    "unsupported source schema version"
                );
                upgrade_schema_from = Some(version);
            }
            Some("--help" | "-h") => {
                println!(
                    "Development preview only: --experimental --data-dir /absolute/new-directory [--existing-ui | --development-ui] [--agent executable] [--agent-arg value] [--port number | --listen IPv4:PORT] [--https-origin URL]\nThe existing-interface preview is the default. --development-ui selects the separate development interface.\n--inspect-lock examines a marked preview without starting the server or changing files.\n--recover-pre-agent-lock removes only a verified stale v2 lock when no agent process was started and no preview socket exists.\n--recover-pre-agent-lock-and-stale-socket also permits removing the verified inactive private desktop socket. Active or uncertain sockets are retained.\n--recover-supervised-lock checks completed v3 receipts for the supervised original process groups; escaped descendants are not covered.\nNormal startup attempts these verified recoveries automatically.\nTo upgrade an existing marked preview only, stop it first and pass --upgrade-schema-from OLD_VERSION; this creates a backup and exits."
                );
                std::process::exit(0);
            }
            _ => bail!("unknown development preview option"),
        }
    }
    ensure!(
        experimental,
        "pass --experimental to start the incomplete development preview"
    );
    let data = data.context("--data-dir is required for the development preview")?;
    ensure!(
        data.is_absolute(),
        "development data directory must be an absolute path"
    );
    ensure!(
        upgrade_schema_from.is_none() || ui.is_none(),
        "UI options apply only when starting the preview"
    );
    ensure!(
        [
            inspect_lock,
            recover_pre_agent_lock,
            recover_pre_agent_lock_and_stale_socket,
            recover_supervised_lock
        ]
        .into_iter()
        .filter(|selected| *selected)
        .count()
            <= 1,
        "choose one lock operation"
    );
    ensure!(
        !(inspect_lock
            || recover_pre_agent_lock
            || recover_pre_agent_lock_and_stale_socket
            || recover_supervised_lock)
            || (upgrade_schema_from.is_none()
                && ui.is_none()
                && open_browser
                && binding == ServerBinding::default()
                && agent == "copilot"
                && prefix.is_empty()),
        "lock operations cannot be combined with launch or upgrade options"
    );
    Ok(Options {
        data,
        agent,
        prefix,
        binding,
        open_browser,
        upgrade_schema_from,
        ui: ui.unwrap_or(UiMode::ExistingPreview),
        inspect_lock,
        recover_pre_agent_lock,
        recover_pre_agent_lock_and_stale_socket,
        recover_supervised_lock,
    })
}

fn main() -> Result<()> {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if let Some(result) = acp_local_ide::management::run_if_requested(&args) {
        return result;
    }
    #[cfg(windows)]
    if acp_local_ide::windows_supervisor::is_helper_invocation() {
        std::process::exit(acp_local_ide::windows_supervisor::run_helper());
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if acp_local_ide::agent_supervisor::is_group_guard_invocation() {
        return acp_local_ide::agent_supervisor::run_group_guard();
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if acp_local_ide::agent_supervisor::is_helper_invocation() {
        return acp_local_ide::agent_supervisor::run_helper();
    }
    if is_helper_invocation() {
        return run_native_helper();
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run())
}

async fn run() -> Result<()> {
    let options = options()?;
    if options.inspect_lock {
        let report = acp_local_ide::diagnostics::inspect_preview_lock(&options.data)?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    if options.recover_pre_agent_lock {
        #[cfg(windows)]
        acp_local_ide::windows_lock::WindowsInstanceLock::recover_pre_agent(
            &acp_local_ide::windows_preview::WindowsPreviewDirectory::open_path(&options.data)?,
        )?;
        #[cfg(not(windows))]
        acp_local_ide::diagnostics::recover_pre_agent_preview_lock(&options.data)?;
        println!(
            "Verified pre-agent preview lock removed. No agent process was started according to its durable record."
        );
        return Ok(());
    }
    if options.recover_pre_agent_lock_and_stale_socket {
        acp_local_ide::diagnostics::recover_pre_agent_preview_lock_and_stale_socket(&options.data)?;
        println!(
            "Verified pre-agent preview lock and any inactive private desktop socket removed."
        );
        return Ok(());
    }
    if options.recover_supervised_lock {
        #[cfg(windows)]
        acp_local_ide::windows_lock::WindowsInstanceLock::recover_supervised(
            &acp_local_ide::windows_preview::WindowsPreviewDirectory::open_path(&options.data)?,
        )?;
        #[cfg(not(windows))]
        acp_local_ide::diagnostics::recover_supervised_preview_lock(&options.data)?;
        println!("Verified supervised original process groups stopped; instance lock removed.");
        return Ok(());
    }
    if let Some(from) = options.upgrade_schema_from {
        ensure!(
            fs::symlink_metadata(&options.data).is_ok(),
            "an existing marked development directory is required"
        );
        prepare_data_directory(&options.data)?;
        #[cfg(unix)]
        let backup =
            acp_local_ide::migration::upgrade_marked_preview(&options.data, i64::from(from))?;
        #[cfg(windows)]
        let backup = acp_local_ide::windows_backup::upgrade_preview_with_backup(
            &options.data,
            i64::from(from),
        )?;
        println!(
            "Development preview schema upgraded. Backup retained at {}. This is not a production migration.",
            backup.display()
        );
        return Ok(());
    }
    // Register signal handlers before creating the store or announcing
    // readiness, so an immediate stop still releases the instance lock.
    #[cfg(unix)]
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .context("listen for SIGINT")?;
    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .context("listen for SIGTERM")?;
    prepare_data_directory(&options.data)?;
    let store = match Store::open(&options.data) {
        Ok(store) => store,
        Err(error) => {
            #[cfg(not(windows))]
            let recovered =
                acp_local_ide::diagnostics::recover_pre_agent_preview_lock_and_stale_socket(
                    &options.data,
                )
                .is_ok()
                    || acp_local_ide::diagnostics::recover_supervised_preview_lock(&options.data)
                        .is_ok();
            #[cfg(windows)]
            let recovered =
                acp_local_ide::windows_preview::WindowsPreviewDirectory::open_path(&options.data)
                    .and_then(|preview| {
                        acp_local_ide::windows_lock::WindowsInstanceLock::recover_pre_agent(
                            &preview,
                        )
                        .or_else(|_| {
                            acp_local_ide::windows_lock::WindowsInstanceLock::recover_supervised(
                                &preview,
                            )
                        })
                    })
                    .is_ok();
            if recovered {
                Store::open(&options.data)?
            } else {
                return Err(error);
            }
        }
    };
    let picker = FolderPicker::for_current_launcher();
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    let supervisor = Some(std::env::current_exe().context("locate agent supervisor")?);
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    let supervisor = None;
    let mut server = RunningServer::start_with_copilot_launcher(
        store,
        options.agent,
        options.prefix,
        options.binding,
        options.ui,
        picker,
        AgentLaunchOptions {
            environment: vec![],
            supervisor,
        },
    )
    .await?;
    if options.open_browser
        && let Err(error) = server.open_browser().await
    {
        let _ = server.shutdown().await;
        return Err(error);
    }
    println!(
        "Development preview is running on {}. Press Ctrl-C to stop.",
        server.url()
    );
    #[cfg(unix)]
    tokio::select! {
        signal = interrupt.recv() => { signal.context("SIGINT listener closed")?; }
        signal = terminate.recv() => { signal.context("SIGTERM listener closed")?; }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await.context("listen for Ctrl-C")?;
    server.shutdown().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use acp_local_ide::preview::{INCOMPLETE_MIGRATION_NAME, MARKER_CONTENT, MARKER_NAME};

    #[test]
    fn preview_refuses_existing_unmarked_data_and_reuses_its_own_directory() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let existing = temp.path().join("existing");
        fs::create_dir(&existing)?;
        fs::write(existing.join("keep.txt"), b"user data")?;
        assert!(prepare_data_directory(&existing).is_err());
        assert_eq!(fs::read(existing.join("keep.txt"))?, b"user data");
        assert!(!existing.join(MARKER_NAME).exists());
        let existing_empty = temp.path().join("existing-empty");
        fs::create_dir(&existing_empty)?;
        assert!(prepare_data_directory(&existing_empty).is_err());
        assert!(!existing_empty.join(MARKER_NAME).exists());
        let development = temp.path().join("development");
        prepare_data_directory(&development)?;
        fs::write(development.join("created-by-test"), b"data")?;
        prepare_data_directory(&development)?;
        assert_eq!(fs::read(development.join("created-by-test"))?, b"data");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn preview_refuses_a_symlinked_marker() -> Result<()> {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir()?;
        let directory = temp.path().join("development");
        fs::create_dir(&directory)?;
        let outside = temp.path().join("outside");
        fs::write(&outside, MARKER_CONTENT)?;
        symlink(&outside, directory.join(MARKER_NAME))?;
        assert!(prepare_data_directory(&directory).is_err());
        assert_eq!(fs::read(outside)?, MARKER_CONTENT);
        Ok(())
    }

    #[test]
    fn preview_refuses_an_incomplete_migration_even_with_a_valid_marker() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let directory = temp.path().join("development");
        prepare_data_directory(&directory)?;
        fs::write(directory.join(INCOMPLETE_MIGRATION_NAME), b"incomplete")?;
        assert!(prepare_data_directory(&directory).is_err());
        assert_eq!(fs::read(directory.join(MARKER_NAME))?, MARKER_CONTENT);
        assert!(directory.join(INCOMPLETE_MIGRATION_NAME).exists());
        Ok(())
    }
}
