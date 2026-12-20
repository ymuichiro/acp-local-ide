// Shared macOS launcher for the development preview and distribution candidate.

#[cfg(target_os = "macos")]
mod macos {
    use acp_local_ide::{
        desktop::{
            CopilotNodeHint, PreviewCommand, PreviewConfig, PreviewEvent, PreviewHandle,
            StartFailure, copilot_launch_environment, detect_preview_schema_for_upgrade,
            inspect_copilot_node_hint, macos_copilot_search_paths, parse_macos_launch_options,
            set_copilot_for_stopped_preview, start_preview,
        },
        folder_picker::{is_helper_invocation, run_native_helper},
        macos_appkit::{Launcher, LauncherConfig, MainThread},
    };
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::mpsc::{self, Receiver, TryRecvError};
    use std::time::{Duration, Instant};

    fn is_candidate() -> bool {
        env!("CARGO_BIN_NAME") == "acp-local-ide-app"
    }

    fn alert_choice(response: isize, button_count: usize) -> Option<usize> {
        response
            .checked_sub(1000)
            .and_then(|value| usize::try_from(value).ok())
            .filter(|index| *index < button_count)
    }

    enum PendingAction {
        Upgrade(i64),
        SetCopilot(Option<PathBuf>),
    }

    #[derive(Clone, Copy)]
    enum OfflineKind {
        Upgrade,
        SetCopilot,
    }

    enum OfflineSuccess {
        Upgrade(PathBuf),
        SetCopilot(Option<PathBuf>),
    }

    struct OfflineJob {
        kind: OfflineKind,
        result: Receiver<Result<OfflineSuccess, String>>,
    }

    struct DelegateState {
        worker: RefCell<Option<PreviewHandle>>,
        deferred_worker_events: RefCell<VecDeque<PreviewEvent>>,
        worker_generation: Cell<u64>,
        config: RefCell<Option<PreviewConfig>>,
        restart_config: PreviewConfig,
        pending_action: RefCell<Option<PendingAction>>,
        offline_job: RefCell<Option<OfflineJob>>,
        agent_label: String,
        configured_agent: Cell<bool>,
        runtime_label: Option<String>,
        runtime_warning: bool,
        worker_alive: Cell<bool>,
        opening: Cell<bool>,
        terminating: Cell<bool>,
        termination_deferred: Cell<bool>,
        termination_started: Cell<Option<Instant>>,
        termination_warning: Cell<bool>,
        dialog_active: Cell<bool>,
    }

    struct Delegate {
        main_thread: MainThread,
        state: DelegateState,
    }

    impl Launcher for Delegate {
        fn did_finish_launching(&self) {
            acp_local_ide::appearance::refresh_macos_appearance(&self.main_thread);
            let config = self.state.config.borrow_mut().take();
            if let Some(config) = config {
                self.begin_startup(config);
            }
        }

        fn open_browser(&self) {
            self.request_open();
        }

        fn choose_copilot(&self, reset: bool) {
            self.request_copilot_change(reset);
        }

        fn should_defer_termination(&self) -> bool {
            let state = &self.state;
            state.pending_action.borrow_mut().take();
            if state.offline_job.borrow().is_some() {
                if !state.terminating.replace(true) {
                    state.termination_started.set(Some(Instant::now()));
                }
                state.termination_deferred.set(true);
                return true;
            }
            if !state.worker_alive.get() {
                state.terminating.set(true);
                return false;
            }
            if !state.terminating.replace(true) {
                state.termination_started.set(Some(Instant::now()));
                if !self.send_worker(PreviewCommand::Shutdown) {
                    state.worker_alive.set(false);
                    return false;
                }
            }
            state.termination_deferred.set(true);
            true
        }

        fn poll(&self, modal: bool) {
            if modal {
                self.poll_modal_worker();
            } else {
                self.poll_worker();
            }
        }
    }

    impl Delegate {
        fn poll_worker(&self) {
            acp_local_ide::appearance::refresh_macos_appearance(&self.main_thread);
            if self.state.dialog_active.get() {
                return;
            }
            let generation = self.state.worker_generation.get();
            let mut disconnected = false;
            for _ in 0..32 {
                if self.state.worker_generation.get() != generation {
                    break;
                }
                let event = {
                    let deferred = self.state.deferred_worker_events.borrow_mut().pop_front();
                    if let Some(event) = deferred {
                        Some(Ok(event))
                    } else {
                        self.state
                            .worker
                            .borrow()
                            .as_ref()
                            .map(|worker| worker.events.try_recv())
                    }
                };
                match event {
                    Some(Ok(event)) => self.handle_event(event),
                    Some(Err(TryRecvError::Disconnected)) => {
                        disconnected = true;
                        break;
                    }
                    Some(Err(TryRecvError::Empty)) | None => break,
                }
            }
            let state = &self.state;
            if disconnected
                && state.worker_generation.get() == generation
                && state.worker_alive.replace(false)
            {
                state.pending_action.borrow_mut().take();
                self.show_message("アプリの管理プロセスが予期せず停止しました。作業場所と履歴を確認してください。");
                self.finish_termination_if_requested();
            }
            self.poll_offline_job();
            if state.terminating.get()
                && !state.termination_warning.get()
                && state
                    .termination_started
                    .get()
                    .is_some_and(|at| at.elapsed() >= Duration::from_secs(15))
            {
                state.termination_warning.set(true);
                self.show_message("終了処理がまだ完了していません。エージェントと保存処理の停止を待っています。強制終了すると結果を確認できない場合があります。");
            }
        }

        fn poll_modal_worker(&self) {
            if !self.state.dialog_active.get() {
                // AppKit waits for TerminateLater in a modal run-loop
                // mode, where the normal worker timer does not run.
                if self.state.terminating.get() {
                    self.poll_worker();
                }
                return;
            }
            let state = &self.state;
            // During termination, an offline backup or restore must also
            // be allowed to finish while a warning is visible.
            if state.terminating.get() {
                self.poll_offline_job();
            }
            let mut abort_dialog = false;
            {
                let worker = state.worker.borrow();
                if let Some(worker) = worker.as_ref() {
                    for _ in 0..32 {
                        match worker.events.try_recv() {
                            Ok(event) => {
                                abort_dialog =
                                    matches!(event, PreviewEvent::Stopped { signal: true, .. })
                                        || (state.terminating.get()
                                            && matches!(
                                                event,
                                                PreviewEvent::Stopped { .. }
                                                    | PreviewEvent::StartFailed(_)
                                            ));
                                state.deferred_worker_events.borrow_mut().push_back(event);
                                if abort_dialog {
                                    break;
                                }
                            }
                            Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
                        }
                    }
                }
            }
            if abort_dialog {
                // A shutdown is cancellation, never approval of the
                // operation the native confirmation was asking about.
                self.main_thread.abort_modal();
            }
        }

        fn begin_startup(&self, config: PreviewConfig) {
            match detect_preview_schema_for_upgrade(&config.data_directory) {
                Ok(Some(version)) => {
                    let description = format!(
                        "保存データの形式を更新する必要があります。\n\n保存先: {}\n形式: {version} → {}\n\n更新前にバックアップを作成します。旧バージョンでは更新後のデータを開けない場合があります。続けますか？",
                        config.data_directory.display(),
                        acp_local_ide::migration::CURRENT_PREVIEW_SCHEMA_VERSION
                    );
                    let result = self.show_alert(
                        "保存データの更新",
                        &description,
                        &["バックアップして更新", "終了"],
                    );
                    if result == Some(0) {
                        self.start_offline_job(PendingAction::Upgrade(version));
                    } else {
                        self.state.opening.set(false);
                        self.main_thread.terminate();
                    }
                    return;
                }
                Ok(None) => {}
                Err(error) => {
                    self.state.opening.set(false);
                    let detail: String = format!("{error:#}").chars().take(1024).collect();
                    self.show_message(&format!(
                        "保存データの形式を確認できません。データは変更していません。\n\n{detail}"
                    ));
                    return;
                }
            }
            self.start_worker(config);
        }

        fn new(
            main_thread: MainThread,
            config: PreviewConfig,
            agent_label: String,
            runtime_label: Option<String>,
            runtime_warning: bool,
        ) -> Self {
            let restart_config = config.clone();
            let state = DelegateState {
                worker: RefCell::new(None),
                deferred_worker_events: RefCell::new(VecDeque::new()),
                worker_generation: Cell::new(0),
                config: RefCell::new(Some(config)),
                restart_config,
                pending_action: RefCell::new(None),
                offline_job: RefCell::new(None),
                agent_label,
                configured_agent: Cell::new(false),
                runtime_label,
                runtime_warning,
                worker_alive: Cell::new(false),
                opening: Cell::new(true),
                terminating: Cell::new(false),
                termination_deferred: Cell::new(false),
                termination_started: Cell::new(None),
                termination_warning: Cell::new(false),
                dialog_active: Cell::new(false),
            };
            Self { main_thread, state }
        }

        fn show_alert(&self, title: &str, message: &str, buttons: &[&str]) -> Option<usize> {
            let state = &self.state;
            if buttons.is_empty() || state.dialog_active.replace(true) {
                return None;
            }
            let response = self.main_thread.show_alert(title, message, buttons);
            state.dialog_active.set(false);
            // AppKit assigns 1000, 1001, ... in the order buttons were added.
            alert_choice(response, buttons.len())
        }

        fn show_message(&self, message: &str) {
            let title = if is_candidate() {
                "ACP Local IDE"
            } else {
                "ACP Local IDE 開発プレビュー"
            };
            let _ = self.show_alert(title, message, &["OK"]);
        }

        fn start_worker(&self, config: PreviewConfig) {
            let state = &self.state;
            state.deferred_worker_events.borrow_mut().clear();
            self.main_thread.hide_reuse_warning(true);
            state.opening.set(config.open_on_start);
            state
                .worker_generation
                .set(state.worker_generation.get().wrapping_add(1));
            *state.worker.borrow_mut() = Some(start_preview(config));
            state.worker_alive.set(true);
        }

        fn request_copilot_change(&self, reset: bool) {
            let state = &self.state;
            if state.terminating.get()
                || state.opening.get()
                || state.dialog_active.get()
                || state.pending_action.borrow().is_some()
                || state.offline_job.borrow().is_some()
            {
                return;
            }
            if !state.worker_alive.get() {
                self.show_message("アプリが起動していません。保存先と起動環境を確認してください。");
                return;
            }
            let selected = if reset {
                None
            } else {
                state.dialog_active.set(true);
                let selected = self
                    .main_thread
                    .pick_path("Copilot CLI の実行ファイルを選択", false);
                state.dialog_active.set(false);
                let path = match selected {
                    Ok(Some(path)) => path,
                    Ok(None) => return,
                    Err(_) => {
                        self.show_message("実行ファイルを選択できませんでした。");
                        return;
                    }
                };
                if let Err(error) = acp_local_ide::store::validate_copilot_executable(&path) {
                    let detail: String = format!("{error:#}").chars().take(1024).collect();
                    self.show_message(&format!("実行ファイルを選択できませんでした。\n\n{detail}"));
                    return;
                }
                Some(path)
            };
            if state.terminating.get() || !state.worker_alive.get() {
                return;
            }
            let choice = selected.as_ref().map_or_else(
                || "自動検出に戻します。".to_owned(),
                |path| format!("次の実行ファイルを使用します。\n\n{}", path.display()),
            );
            let description = format!(
                "{choice}\n\n現在の会話とサーバーを停止して設定を保存し、画面を開き直します。進行中の処理は停止します。未送信の入力を確認してから進めてください。"
            );
            let result = self.show_alert(
                "Copilot CLI の設定",
                &description,
                &["停止して変更", "キャンセル"],
            );
            if result != Some(0) || state.terminating.get() || !state.worker_alive.get() {
                return;
            }
            *state.pending_action.borrow_mut() = Some(PendingAction::SetCopilot(selected));
            if !self.send_worker(PreviewCommand::Shutdown) {
                state.pending_action.borrow_mut().take();
                self.show_message("アプリを停止できません。CLI の設定は変更していません。");
            }
        }

        fn start_offline_job(&self, action: PendingAction) {
            let state = &self.state;
            let kind = match &action {
                PendingAction::Upgrade(_) => OfflineKind::Upgrade,
                PendingAction::SetCopilot(_) => OfflineKind::SetCopilot,
            };
            let current = state.restart_config.data_directory.clone();
            let (sender, result) = mpsc::channel();
            *state.offline_job.borrow_mut() = Some(OfflineJob { kind, result });
            let spawned = std::thread::Builder::new()
                .name("acp-local-ide-data-operation".to_owned())
                .spawn(move || {
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                        || -> anyhow::Result<OfflineSuccess> {
                            match action {
                                PendingAction::Upgrade(version) => {
                                    let backup = acp_local_ide::migration::upgrade_marked_preview(
                                        &current, version,
                                    )?;
                                    Ok(OfflineSuccess::Upgrade(backup))
                                }
                                PendingAction::SetCopilot(path) => {
                                    set_copilot_for_stopped_preview(&current, path.as_deref())?;
                                    Ok(OfflineSuccess::SetCopilot(path))
                                }
                            }
                        },
                    ));
                    let result = match outcome {
                        Ok(Ok(value)) => Ok(value),
                        Ok(Err(error)) => Err(format!("{error:#}").chars().take(2048).collect()),
                        Err(_) => Err("データ処理が予期せず停止しました。".to_owned()),
                    };
                    let _ = sender.send(result);
                });
            if let Err(error) = spawned {
                state.offline_job.borrow_mut().take();
                self.show_message(&format!("データ処理を開始できませんでした。\n\n{error}"));
                if !state.terminating.get() && !matches!(kind, OfflineKind::Upgrade) {
                    self.start_worker(state.restart_config.clone());
                } else if matches!(kind, OfflineKind::Upgrade) {
                    state.opening.set(false);
                }
            }
        }

        fn poll_offline_job(&self) {
            let state = &self.state;
            let completed = {
                let job = state.offline_job.borrow();
                let Some(job) = job.as_ref() else { return };
                match job.result.try_recv() {
                    Ok(result) => Some((job.kind, result)),
                    Err(TryRecvError::Empty) => None,
                    Err(TryRecvError::Disconnected) => Some((
                        job.kind,
                        Err("データ処理が予期せず停止しました。".to_owned()),
                    )),
                }
            };
            let Some((kind, result)) = completed else {
                return;
            };
            state.offline_job.borrow_mut().take();
            if state.terminating.get() {
                self.finish_termination_if_requested();
                return;
            }
            let restart = match result {
                Ok(OfflineSuccess::Upgrade(backup)) => {
                    self.show_message(&format!(
                        "保存データの形式を更新しました。更新前のバックアップを保持しています。\n\n{}",
                        backup.display()
                    ));
                    true
                }
                Ok(OfflineSuccess::SetCopilot(path)) => {
                    let detail = path.as_ref().map_or_else(
                        || "自動検出に戻しました。".to_owned(),
                        |path| format!("指定した CLI を保存しました。\n\n{}", path.display()),
                    );
                    self.show_message(&detail);
                    true
                }
                Err(detail) => {
                    match kind {
                        OfflineKind::Upgrade => self.show_message(&format!("保存データの更新結果を確認できませんでした。自動再起動は行いません。現在の保存先と、表示されたバックアップを確認してください。\n\n{detail}")),
                        OfflineKind::SetCopilot => self.show_message(&format!("CLI 設定の保存結果を確認できませんでした。アプリを開き直して設定を確認してください。\n\n{detail}")),
                    }
                    state.opening.set(false);
                    false
                }
            };
            if restart && !state.terminating.get() {
                if matches!(kind, OfflineKind::Upgrade) {
                    self.begin_startup(state.restart_config.clone());
                } else {
                    self.start_worker(state.restart_config.clone());
                }
            }
        }

        fn request_open(&self) {
            let state = &self.state;
            if !state.restart_config.allow_browser || state.terminating.get() || state.opening.get()
            {
                return;
            }
            if !state.worker_alive.get() || !self.send_worker(PreviewCommand::OpenBrowser) {
                self.show_message("アプリが起動していません。アプリを終了し、保存先と起動環境を確認してください。");
                return;
            }
            state.opening.set(true);
        }

        fn send_worker(&self, command: PreviewCommand) -> bool {
            self.state
                .worker
                .borrow()
                .as_ref()
                .is_some_and(|worker| worker.send(command))
        }

        fn finish_termination_if_requested(&self) {
            if self.state.termination_deferred.replace(false) {
                self.main_thread.reply_to_termination();
            }
        }

        fn handle_event(&self, event: PreviewEvent) {
            let state = &self.state;
            match event {
                PreviewEvent::ConfiguredCopilot(path) => {
                    state.configured_agent.set(path.is_some());
                    let label = path.as_ref().map_or_else(
                        || state.agent_label.clone(),
                        |path| format!("指定中の Copilot CLI: {}", path.display()),
                    );
                    self.main_thread.set_agent_title(&label);
                    if let Some(initial_label) = state.runtime_label.as_deref() {
                        let label = if path.is_some() {
                            "Node.js: 指定先の環境は未確認"
                        } else {
                            initial_label
                        };
                        self.main_thread.set_runtime_title(label);
                    }
                }
                PreviewEvent::Ready => {
                    if state.runtime_warning
                        && !state.configured_agent.get()
                        && !state.terminating.get()
                    {
                        self.show_message("検出した Copilot CLI は Node.js を必要とする形式ですが、このアプリの起動環境の PATH では Node.js を確認できませんでした。Finder の PATH はターミナルと異なる場合があります。CLI と Node.js の導入・起動環境を確認してください。この確認では候補を実行せず、設定も変更しません。");
                    }
                }
                PreviewEvent::VerificationReady(url) => {
                    use std::io::Write;
                    let _ = writeln!(std::io::stdout().lock(), "ACP local verification: {url}");
                }
                PreviewEvent::ReusedExisting => {
                    state.worker_alive.set(false);
                    state.opening.set(false);
                    state.pending_action.borrow_mut().take();
                    if state.terminating.get() {
                        self.finish_termination_if_requested();
                    } else {
                        self.main_thread.terminate();
                    }
                }
                PreviewEvent::ReuseUnavailable => {
                    if !state.terminating.get() {
                        self.main_thread.hide_reuse_warning(false);
                    }
                }
                PreviewEvent::BrowserOpened => state.opening.set(false),
                PreviewEvent::BrowserOpenFailed => {
                    state.opening.set(false);
                    if !state.terminating.get() {
                        self.show_message("Google Chrome を開けませんでした。Chrome の導入と起動状態を確認し、メニューの「Chrome で開く」から再試行してください。");
                    }
                }
                PreviewEvent::ServerFailed => {
                    state.pending_action.borrow_mut().take();
                    self.show_message("ローカルサーバーが停止しました。作業場所と履歴を確認してからアプリを開き直してください。");
                }
                PreviewEvent::StartFailed(reason) => {
                    state.worker_alive.set(false);
                    state.opening.set(false);
                    state.pending_action.borrow_mut().take();
                    let message = match reason {
                        StartFailure::Data => {
                            "保存先を開けません。同じ保存先を使うアプリやエージェントの実行状態、保存先の権限を確認してください。前回の終了が確認できない場合はロックが保持されます。"
                        }
                        StartFailure::Server => {
                            "ローカルサーバーを起動できませんでした。保存先とローカル接続の状態を確認してください。"
                        }
                        StartFailure::Worker => "アプリの管理処理を開始できませんでした。",
                    };
                    self.show_message(message);
                    self.finish_termination_if_requested();
                }
                PreviewEvent::Stopped { clean, signal } => {
                    state.worker_alive.set(false);
                    state.opening.set(false);
                    let selected = state.pending_action.borrow_mut().take();
                    if !clean {
                        self.show_message("エージェントまたはサーバーの終了をすべて確認できませんでした。作業場所と履歴を確認してください。エージェントの停止が未確認の場合、保存先のロックは保持されます。");
                    }
                    if state.terminating.get() {
                        self.finish_termination_if_requested();
                    } else if signal {
                        self.main_thread.terminate();
                    } else if clean && let Some(action) = selected {
                        self.start_offline_job(action);
                    }
                }
            }
        }
    }

    const DATA_DIRECTORY: &str = "Library/Application Support/acp-local-ide-desktop-preview";

    pub fn run() -> anyhow::Result<()> {
        if acp_local_ide::agent_supervisor::is_group_guard_invocation() {
            return acp_local_ide::agent_supervisor::run_group_guard();
        }
        if acp_local_ide::agent_supervisor::is_helper_invocation() {
            return acp_local_ide::agent_supervisor::run_helper();
        }
        if is_helper_invocation() {
            return run_native_helper();
        }
        if std::env::args_os()
            .skip(1)
            .eq([std::ffi::OsString::from("--version")])
        {
            if is_candidate() {
                println!(
                    "acp-local-ide candidate {} ({})",
                    env!("CARGO_PKG_VERSION"),
                    env!("CARGO_BIN_NAME")
                );
            } else {
                println!("acp-local-ide preview {}", env!("CARGO_PKG_VERSION"));
            }
            return Ok(());
        }
        let args: Vec<_> = std::env::args_os().skip(1).collect();
        if args.first().is_some_and(|arg| arg == "setup") {
            return acp_local_ide::management::setup(&args[1..], || {
                let main_thread =
                    MainThread::new().ok_or_else(|| anyhow::anyhow!("main thread required"))?;
                Ok(main_thread.home_directory()?.join(DATA_DIRECTORY))
            });
        }
        if let Some(result) = acp_local_ide::management::run_if_requested(&args) {
            return result;
        }
        if args.as_slice() == [std::ffi::OsString::from("--help")] {
            let title = if is_candidate() {
                "ACP Local IDE distribution candidate"
            } else {
                "ACP Local IDE development preview"
            };
            let maintenance = if is_candidate() {
                "Offline maintenance: --upgrade-preview-schema DIRECTORY OLD_VERSION"
            } else {
                "Offline maintenance: --backup-preview SOURCE [NEW_DIRECTORY]\n\
                --restore-preview BACKUP NEW_DIRECTORY\n\
                --upgrade-preview-schema DIRECTORY OLD_VERSION"
            };
            let export_note = if is_candidate() {
                "The candidate exports conversation history as JSONL; it has no whole-store backup or restore command."
            } else {
                "Offline maintenance is limited to isolated development data; stop the application first."
            };
            println!(
                "{title}\nLaunch: [--data-dir /absolute/marked-preview] [--listen IPv4:PORT] [--https-origin URL]\n--no-browser requires an isolated --data-dir in the macOS user temporary directory and loopback HTTPS.\n{maintenance}\n\
                Diagnostics: --inspect-lock DIRECTORY\n\
                --recover-pre-agent-lock DIRECTORY\n\
                --recover-pre-agent-lock-and-stale-socket DIRECTORY\n\
                --recover-supervised-lock DIRECTORY\n\
                HTTPS and login setup: {}\n{}\n\
                {export_note}",
                acp_local_ide::management::SETUP_USAGE,
                acp_local_ide::management::USAGE
            );
            return Ok(());
        }
        if let Some(result) = acp_local_ide::maintenance::run_if_requested(&args, !is_candidate()) {
            return result;
        }
        if args.first().is_some_and(|arg| arg == "--inspect-lock") {
            anyhow::ensure!(
                args.len() == 2,
                "--inspect-lock requires exactly one absolute preview directory"
            );
            let report =
                acp_local_ide::diagnostics::inspect_preview_lock(&PathBuf::from(&args[1]))?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            return Ok(());
        }
        if args
            .first()
            .is_some_and(|arg| arg == "--recover-pre-agent-lock")
        {
            anyhow::ensure!(
                args.len() == 2,
                "--recover-pre-agent-lock requires exactly one absolute preview directory"
            );
            acp_local_ide::diagnostics::recover_pre_agent_preview_lock(&PathBuf::from(&args[1]))?;
            println!(
                "Verified pre-agent preview lock removed. No agent process was started according to its durable record."
            );
            return Ok(());
        }
        if args
            .first()
            .is_some_and(|arg| arg == "--recover-pre-agent-lock-and-stale-socket")
        {
            anyhow::ensure!(
                args.len() == 2,
                "--recover-pre-agent-lock-and-stale-socket requires exactly one absolute preview directory"
            );
            acp_local_ide::diagnostics::recover_pre_agent_preview_lock_and_stale_socket(
                &PathBuf::from(&args[1]),
            )?;
            println!(
                "Verified pre-agent preview lock and any inactive private desktop socket removed."
            );
            return Ok(());
        }
        if args
            .first()
            .is_some_and(|arg| arg == "--recover-supervised-lock")
        {
            anyhow::ensure!(
                args.len() == 2,
                "--recover-supervised-lock requires exactly one absolute preview directory"
            );
            acp_local_ide::diagnostics::recover_supervised_preview_lock(&PathBuf::from(&args[1]))?;
            println!("Verified supervised original process groups stopped; instance lock removed.");
            return Ok(());
        }
        let main_thread =
            MainThread::new().ok_or_else(|| anyhow::anyhow!("main thread required"))?;
        let home = main_thread.home_directory()?;
        let options = parse_macos_launch_options(&args)?;
        let data_directory = options
            .data_directory
            .unwrap_or_else(|| home.join(DATA_DIRECTORY));
        let additional = macos_copilot_search_paths(&home)?;
        let inherited = std::env::var_os("PATH");
        let (agent, agent_environment) =
            copilot_launch_environment(inherited.as_deref(), &additional)?;
        let runtime_hint = inspect_copilot_node_hint(&agent, &agent_environment);
        let runtime_label = match runtime_hint {
            CopilotNodeHint::Unknown => None,
            CopilotNodeHint::PathCandidate => {
                Some("Node.js: PATH に候補あり（実行未確認）".to_owned())
            }
            CopilotNodeHint::PathUnconfirmed => Some("Node.js: PATH で未確認".to_owned()),
        };
        let runtime_warning = runtime_hint == CopilotNodeHint::PathUnconfirmed;
        let label = if agent == "copilot" {
            "起動時の Copilot CLI: 見つかりません".to_owned()
        } else {
            format!(
                "PATH の Copilot CLI 候補: {}",
                PathBuf::from(&agent).display()
            )
        };
        let config = PreviewConfig {
            data_directory,
            binding: options.binding,
            ui_mode: if is_candidate() {
                acp_local_ide::web::UiMode::ExistingCandidate
            } else {
                acp_local_ide::web::UiMode::ExistingPreview
            },
            // The startup hint is not an explicit executable selection. The
            // engine resolves it again after the workspace is known.
            agent: "copilot".into(),
            prefix: vec![],
            agent_environment,
            agent_supervisor: Some(std::env::current_exe()?),
            native_picker: true,
            open_on_start: !options.no_browser,
            allow_browser: !options.no_browser,
            handle_signals: true,
        };
        let delegate = Delegate::new(main_thread, config, label, runtime_label, runtime_warning);
        main_thread.run_launcher(
            LauncherConfig {
                agent_title: &delegate.state.agent_label,
                runtime_title: delegate.state.runtime_label.as_deref(),
                allow_browser: delegate.state.restart_config.allow_browser,
                is_candidate: is_candidate(),
            },
            &delegate,
        );
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::alert_choice;

        #[test]
        fn aborting_a_confirmation_never_selects_an_action() {
            assert_eq!(alert_choice(-1001, 3), None);
            assert_eq!(alert_choice(0, 3), None);
            assert_eq!(alert_choice(1003, 3), None);
            assert_eq!(alert_choice(1000, 3), Some(0));
            assert_eq!(alert_choice(1001, 3), Some(1));
            assert_eq!(alert_choice(1002, 3), Some(2));
        }
    }
}

#[cfg(target_os = "macos")]
fn main() -> anyhow::Result<()> {
    macos::run()
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("The desktop preview launcher currently supports macOS only.");
}
