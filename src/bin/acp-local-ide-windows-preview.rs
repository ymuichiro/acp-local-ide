// Shared Windows launcher for the development preview and candidate. Neither
// is a release build until the Windows runtime has been verified.

#[cfg(windows)]
fn is_candidate() -> bool {
    env!("CARGO_BIN_NAME") == "acp-local-ide-windows-app"
}

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if let Some(result) = acp_local_ide::management::run_if_requested(&args) {
        return result;
    }
    use acp_local_ide::{folder_picker, windows_supervisor};
    if windows_supervisor::is_helper_invocation() {
        std::process::exit(windows_supervisor::run_helper());
    }
    if folder_picker::is_helper_invocation() {
        return folder_picker::run_native_helper();
    }
    let mut startup_finished = false;
    let result = (|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?
            .block_on(run(&mut startup_finished))
    })();
    if let Err(error) = &result
        && !startup_finished
        && launched_in_own_console()
    {
        show_startup_error(error);
    }
    result
}

/// A double-clicked console application normally has its own console, whose
/// window disappears when the process exits. Do not display a modal dialog
/// for explicit command-line operations or redirected/automated invocations.
#[cfg(windows)]
fn launched_in_own_console() -> bool {
    use std::io::IsTerminal;
    use windows_sys::Win32::System::Console::GetConsoleProcessList;

    if std::env::args_os().len() != 1
        || !std::io::stdin().is_terminal()
        || !std::io::stdout().is_terminal()
        || !std::io::stderr().is_terminal()
    {
        return false;
    }
    let mut process = 0u32;
    // SAFETY: the pointer refers to one writable process ID. A return value
    // greater than one means the buffer was too small and is not read.
    unsafe { GetConsoleProcessList(&mut process, 1) == 1 && process == std::process::id() }
}

#[cfg(windows)]
fn show_startup_error(error: &anyhow::Error) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};

    let details: String = format!("{error:#}")
        .chars()
        .filter(|character| !character.is_control() || *character == '\n')
        .take(1_024)
        .collect();
    let readme = if is_candidate() {
        "CANDIDATE-README.txt"
    } else {
        "PREVIEW-README.txt"
    };
    let message: Vec<u16> = format!(
        "acp-local-ide を起動できませんでした。\n\n{details}\n\nエラーと同梱の {readme} を確認してください。"
    )
    .encode_utf16()
    .chain(Some(0))
    .collect();
    let title: Vec<u16> = if is_candidate() {
        "acp-local-ide 配布候補"
    } else {
        "acp-local-ide 開発プレビュー"
    }
    .encode_utf16()
    .chain(Some(0))
    .collect();
    // SAFETY: both strings are terminated and live throughout the synchronous
    // call; a null owner is valid for a standalone console application.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            message.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONERROR,
        )
    };
}

/// Register before starting the store or browser so close events received
/// during startup are observed as soon as the server can be shut down.
#[cfg(windows)]
struct WindowsShutdownSignals {
    close: tokio::signal::windows::CtrlClose,
    shutdown: tokio::signal::windows::CtrlShutdown,
    logoff: tokio::signal::windows::CtrlLogoff,
    break_signal: tokio::signal::windows::CtrlBreak,
    interrupt: tokio::signal::windows::CtrlC,
}

#[cfg(windows)]
impl WindowsShutdownSignals {
    fn new() -> std::io::Result<Self> {
        use tokio::signal::windows;
        Ok(Self {
            close: windows::ctrl_close()?,
            shutdown: windows::ctrl_shutdown()?,
            logoff: windows::ctrl_logoff()?,
            break_signal: windows::ctrl_break()?,
            interrupt: windows::ctrl_c()?,
        })
    }

    async fn recv(&mut self) {
        tokio::select! {
            _ = self.close.recv() => {},
            _ = self.shutdown.recv() => {},
            _ = self.logoff.recv() => {},
            _ = self.break_signal.recv() => {},
            _ = self.interrupt.recv() => {},
        }
    }
}

#[cfg(windows)]
async fn run(startup_finished: &mut bool) -> anyhow::Result<()> {
    use acp_local_ide::{
        application::{AgentLaunchOptions, RunningServer, ServerBinding},
        folder_picker::FolderPicker,
        preview::prepare_data_directory,
        store::Store,
        web::UiMode,
        windows_backup,
        windows_first_run::copilot_on_path,
        windows_lock::WindowsInstanceLock,
        windows_preview::WindowsPreviewDirectory,
    };
    use anyhow::{Context, bail, ensure};
    use std::{ffi::OsString, path::PathBuf};

    let mut args = std::env::args_os().skip(1);
    let mut data = None;
    let mut agent = OsString::from("copilot");
    let mut agent_explicit = false;
    let mut choose_agent = false;
    let mut prefix = Vec::new();
    let mut open_browser = true;
    let mut binding = ServerBinding::default();
    let mut copy = None;
    while let Some(argument) = args.next() {
        if binding.read_option(&argument, &mut args)? {
            continue;
        }
        match argument.to_str() {
            Some("--data-dir") => {
                data = Some(PathBuf::from(
                    args.next().context("--data-dir needs a path")?,
                ))
            }
            Some("--agent") => {
                ensure!(!agent_explicit, "--agent may only be specified once");
                agent_explicit = true;
                agent = args.next().context("--agent needs an executable")?;
            }
            Some("--choose-agent") => choose_agent = true,
            Some("--agent-arg") => prefix.push(args.next().context("--agent-arg needs a value")?),
            Some("--no-browser") => open_browser = false,
            Some("--backup-preview" | "--restore-preview") if is_candidate() => {
                bail!(
                    "whole-store backup and restore are not part of the candidate; export conversation history as JSONL"
                )
            }
            Some(operation @ ("--backup-preview" | "--restore-preview")) => {
                ensure!(copy.is_none(), "only one copy operation may be requested");
                let source = PathBuf::from(args.next().context("copy source is missing")?);
                let destination =
                    PathBuf::from(args.next().context("copy destination is missing")?);
                copy = Some((source, destination, operation == "--restore-preview"));
            }
            Some("--version") => {
                if is_candidate() {
                    println!(
                        "acp-local-ide Windows candidate {} ({})",
                        env!("CARGO_PKG_VERSION"),
                        env!("CARGO_BIN_NAME")
                    );
                } else {
                    println!(
                        "acp-local-ide Windows development preview {}",
                        env!("CARGO_PKG_VERSION")
                    );
                }
                return Ok(());
            }
            Some("--help" | "-h") => {
                let title = if is_candidate() {
                    "Windows distribution candidate"
                } else {
                    "Development preview"
                };
                let maintenance = if is_candidate() {
                    "Export conversation history as JSONL; settings and Copilot CLI data are not included."
                } else {
                    "--backup-preview and --restore-preview take SOURCE NEW_DESTINATION. The source is retained."
                };
                println!(
                    "{title} only. Options: --data-dir PATH --listen IPv4:PORT --https-origin URL --agent EXE --agent-arg VALUE --choose-agent --no-browser --version.\n--choose-agent selects or clears the saved CLI path. --agent is for this run only.\nHTTPS and login setup: {}\n{maintenance}\nPress Ctrl+C to stop.",
                    acp_local_ide::management::USAGE
                );
                return Ok(());
            }
            _ => bail!("unknown preview option"),
        }
    }
    if let Some((source, destination, restore)) = copy {
        ensure!(
            data.is_none() && !agent_explicit && !choose_agent && prefix.is_empty() && open_browser,
            "copy operations cannot be combined with launch options"
        );
        if restore {
            windows_backup::restore_preview(&source, &destination)?;
        } else {
            windows_backup::copy_preview(&source, &destination)?;
        }
        println!(
            "Preview data copied to {}. Source retained.",
            destination.display()
        );
        return Ok(());
    }
    ensure!(
        !choose_agent || (open_browser && !agent_explicit && prefix.is_empty()),
        "--choose-agent requires interactive startup without --agent or --agent-arg"
    );
    let data = match data {
        Some(path) => path,
        None => {
            PathBuf::from(std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is unavailable")?)
                .join("acp-local-ide-development-preview")
        }
    };
    ensure!(data.is_absolute(), "preview data path must be absolute");
    let mut shutdown_signals =
        WindowsShutdownSignals::new().context("register Windows shutdown handlers")?;
    tokio::select! {
        biased;
        _ = shutdown_signals.recv() => { *startup_finished = true; return Ok(()); }
        _ = std::future::ready(()) => {}
    }
    prepare_data_directory(&data)?;
    let mut opened = Store::open(&data);
    if opened.is_err() {
        let recovered = WindowsPreviewDirectory::open_path(&data).and_then(|preview| {
            WindowsInstanceLock::recover_pre_agent(&preview)
                .or_else(|_| WindowsInstanceLock::recover_supervised(&preview))
        });
        if recovered.is_ok() {
            opened = Store::open(&data);
        }
    }
    let store = match opened {
        Ok(store) => store,
        Err(original) => {
            let Some(version) = windows_backup::schema_for_upgrade(&data).ok().flatten() else {
                return Err(original);
            };
            ensure!(
                open_browser,
                "older SQLite schema requires interactive startup or --restore-preview to a new directory"
            );
            let description = format!(
                "保存データを更新する必要があります。元のデータのバックアップを別のフォルダーに保存してから更新します。\n\n保存先: {}\n\n更新しますか？",
                data.display()
            );
            let choice = rfd::MessageDialog::new()
                .set_title("保存データの更新")
                .set_description(&description)
                .set_buttons(rfd::MessageButtons::YesNo)
                .show();
            if choice != rfd::MessageDialogResult::Yes {
                *startup_finished = true;
                return Ok(());
            }
            let source = data.clone();
            let mut job = tokio::task::spawn_blocking(move || {
                windows_backup::upgrade_preview_with_backup(&source, version)
            });
            let backup = tokio::select! {
                biased;
                _ = shutdown_signals.recv() => {
                    let _ = job.await;
                    *startup_finished = true;
                    return Ok(());
                }
                result = &mut job => result.context("SQLite update worker failed")??,
            };
            let summary = format!(
                "保存データを更新しました。\n\nバックアップ: {}",
                backup.display()
            );
            rfd::MessageDialog::new()
                .set_title("保存データの更新")
                .set_description(&summary)
                .set_buttons(rfd::MessageButtons::Ok)
                .show();
            Store::open(&data)?
        }
    };
    if !agent_explicit && prefix.is_empty() {
        let mut selected = store.copilot_executable_preference()?;
        let selected_unavailable = selected
            .as_ref()
            .is_some_and(|path| acp_local_ide::store::validate_copilot_executable(path).is_err());
        let prompt = open_browser
            && (choose_agent || selected_unavailable || (selected.is_none() && !copilot_on_path()));
        if prompt {
            let description = if selected_unavailable {
                format!(
                    "保存した Copilot CLI を確認できません。\n\n{}\n\nはい: 別の実行ファイルを選ぶ\nいいえ: 保存した指定を解除して自動検出する\nキャンセル: 終了",
                    selected
                        .as_ref()
                        .expect("unavailable selection exists")
                        .display()
                )
            } else if choose_agent {
                "Copilot CLI の場所を設定します。\n\nはい: 実行ファイルを選ぶ\nいいえ: 保存した指定を解除して自動検出する\nキャンセル: 終了".to_owned()
            } else {
                "Copilot CLI が通常の検索場所に見つかりませんでした。\n\nはい: 実行ファイルを選ぶ\nいいえ: 自動検出のまま起動する\nキャンセル: 終了".to_owned()
            };
            let choice = rfd::MessageDialog::new()
                .set_title("Copilot CLI の設定")
                .set_description(&description)
                .set_buttons(rfd::MessageButtons::YesNoCancel)
                .show();
            match choice {
                rfd::MessageDialogResult::Yes => loop {
                    let Some(path) = rfd::FileDialog::new()
                        .set_title("Copilot CLI の実行ファイルを選択")
                        .add_filter("Windows executable", &["exe"])
                        .pick_file()
                    else {
                        *startup_finished = true;
                        return Ok(());
                    };
                    if let Err(error) = acp_local_ide::store::validate_copilot_executable(&path) {
                        let detail: String = format!("{error:#}").chars().take(1024).collect();
                        rfd::MessageDialog::new()
                            .set_title("Copilot CLI の設定")
                            .set_description(format!(
                                "選択したローカル .exe を使用できません。\n\n{detail}"
                            ))
                            .set_buttons(rfd::MessageButtons::Ok)
                            .show();
                        continue;
                    }
                    store.set_copilot_executable_preference(Some(&path))?;
                    selected = Some(path);
                    break;
                },
                rfd::MessageDialogResult::No => {
                    store.set_copilot_executable_preference(None)?;
                    selected = None;
                }
                _ => {
                    *startup_finished = true;
                    return Ok(());
                }
            }
        }
        if let Some(path) = selected {
            agent = path.into_os_string();
        }
    }
    tokio::select! {
        biased;
        _ = shutdown_signals.recv() => { *startup_finished = true; return Ok(()); }
        _ = std::future::ready(()) => {}
    }
    let supervisor = std::env::current_exe().context("locate agent supervisor")?;
    let mut server = RunningServer::start_with_copilot_launcher(
        store,
        agent,
        prefix,
        binding,
        if is_candidate() {
            UiMode::ExistingCandidate
        } else {
            UiMode::ExistingPreview
        },
        FolderPicker::for_current_launcher(),
        AgentLaunchOptions {
            environment: Vec::new(),
            supervisor: Some(supervisor),
        },
    )
    .await?;
    if open_browser {
        let opened = tokio::select! {
            biased;
            _ = shutdown_signals.recv() => None,
            result = server.open_browser() => Some(result),
        };
        match opened {
            None => {
                *startup_finished = true;
                return server.shutdown().await;
            }
            Some(Err(error)) => {
                let _ = server.shutdown().await;
                return Err(error);
            }
            Some(Ok(())) => {}
        }
    }
    *startup_finished = true;
    // The console may already be closing; a failed status write must not
    // prevent the server and managed agent from being shut down.
    use std::io::Write;
    let label = if is_candidate() {
        "Distribution candidate"
    } else {
        "Development preview"
    };
    let _ = writeln!(
        std::io::stdout().lock(),
        "{label} running on {}. Press Ctrl+C to stop.",
        server.url()
    );
    shutdown_signals.recv().await;
    server.shutdown().await
}

#[cfg(not(windows))]
fn main() {
    eprintln!("The Windows development preview requires Windows.");
}
