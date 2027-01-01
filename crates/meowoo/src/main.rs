//! Resident Meowoo daemon executable: supervises the `meow` proxy core, hosts the native
//! macOS `Accessory` menu bar (`meowoo-tray`), serves `ui.sock` IPC for on-demand `meowoo-window`
//! processes, and enforces single-instance activation with zero `rune` or `meowoo-ui` linkage.

#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
compile_error!(
    "Meowoo only supports Apple Silicon macOS (aarch64-apple-darwin); Intel Mac (x86_64) is not supported."
);

mod backend;
mod error_format;
mod helper_bridge;
mod log_file;
mod rollback_preferences;
mod traffic_accounting;

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::sync::mpsc;

use meowoo::ipc::{
    GenerationalOpenMainWindowHandler, IpcServerConfig, IpcServerHandle, acquire_for_launch,
    spawn_ipc_server_with_open_generation,
};
use meowoo_core_manager::SYSTEM_HOSTS_PATH;
use meowoo_core_manager::paths::AppDirs;
use meowoo_model::{AppSettings, AppState, AppUpdateStatus, BackendEvent, Page, Port, UiCommand};
use meowoo_platform::app_update::{self, ENV_UPDATE_READY_FILE, ENV_UPDATE_ROLLED_BACK};
use meowoo_platform::helper::resolve_helper_endpoint_from_env;
use meowoo_platform::resolve_system_proxy_policy_from_env;
use meowoo_tray::{
    NativeTrayEvent, StatusBarPresentation, StatusBarRateSmoother, TrayMenuSnapshot,
    TrayQuickActions, TraySelection, dispatch_to_main, run_accessory_app_loop,
    stop_accessory_app_loop,
};
use rustix::process::{Pid, Signal, kill_process};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{error, info, warn};
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

const WINDOW_BIN_NAME: &str = "meowoo-window";
const WINDOW_EXIT_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Default, PartialEq, Eq)]
struct DaemonCli {
    background: bool,
    page: Option<Page>,
}

fn launch_window(
    background: bool,
    requested: Option<Page>,
    resume: Option<&str>,
) -> (bool, Option<Page>) {
    let hidden = background || (requested.is_none() && resume == Some("background"));
    (
        hidden,
        requested.or_else(|| resume.and_then(Page::from_scene_name)),
    )
}

fn parse_cli_args(args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> DaemonCli {
    let mut cli = DaemonCli::default();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let arg = arg.as_ref().to_string_lossy();
        if arg == "--background" || arg == "--no-window" {
            cli.background = true;
        } else if arg == "--page" {
            let Some(value) = args.next() else { break };
            cli.page = Page::from_scene_name(&value.as_ref().to_string_lossy());
        } else if let Some(page) = arg.strip_prefix("--page=") {
            cli.page = Page::from_scene_name(page);
        }
    }
    cli
}

fn env_truthy(val: Option<&OsStr>) -> bool {
    val.is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

fn init_tracing(logs_dir: Option<&Path>) {
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "meowoo=info,meowoo_core_manager=info,meowoo_core_client=info".into());
    let file = logs_dir.and_then(|dir| {
        log_file::RotatingLogWriter::new(dir)
            .inspect_err(|err| {
                eprintln!(
                    "meowoo: failed to initialize app log file in {}: {err}",
                    dir.display()
                )
            })
            .ok()
    });
    if let Some(file) = file {
        let _ = tracing_subscriber::registry()
            .with(env_filter)
            .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
            .with(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_writer(file),
            )
            .try_init();
    } else {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(env_filter)
            .try_init();
    }
}

fn resolve_app_dirs(env_data_dir: Option<&OsStr>) -> (AppDirs, bool) {
    match env_data_dir.filter(|dir| !dir.is_empty()) {
        Some(dir) => (AppDirs::from_root(dir.into()), true),
        None => (AppDirs::default_platform(), false),
    }
}

fn resolve_window_binary() -> Option<PathBuf> {
    std::env::var_os("MEOWOO_WINDOW_BIN")
        .map(PathBuf::from)
        .filter(|p| p.is_file())
        .or_else(|| {
            let sibling = std::env::current_exe()
                .ok()?
                .with_file_name(WINDOW_BIN_NAME);
            sibling.is_file().then_some(sibling)
        })
}

fn load_settings_with_env(
    dirs: &AppDirs,
    dev_mode: bool,
    env_mixed_port: Option<&OsStr>,
) -> AppSettings {
    let mut settings = if let Ok(raw) = std::fs::read_to_string(&dirs.settings_json)
        && let Ok(mut parsed) = serde_json::from_str::<AppSettings>(&raw)
    {
        rollback_preferences::restore(dirs, &raw, &mut parsed);
        backend::migrate_rule_placements(dirs, &mut parsed);
        parsed
    } else {
        rollback_preferences::discard(dirs);
        let mut defaults = AppSettings::default();
        if dev_mode {
            defaults.mixed_port = Port::DEV_MIXED;
        }
        defaults
    };
    if let Some(port) = env_mixed_port
        .and_then(|v| v.to_str())
        .and_then(|s| s.parse::<u16>().ok())
        .and_then(|p| Port::try_new(p).ok())
    {
        settings.mixed_port = port;
    }
    settings
}

fn event_affects_tray(event: &BackendEvent, taking_over: bool) -> bool {
    match event {
        BackendEvent::CoreStatus(_)
        | BackendEvent::CoreUpgradeStage(_)
        | BackendEvent::ActivePort(_)
        | BackendEvent::SystemProxy(_)
        | BackendEvent::SystemProxyTakeoverRequired(_)
        | BackendEvent::Tun(_)
        | BackendEvent::HelperService(_)
        | BackendEvent::Config(_)
        | BackendEvent::Proxies(_)
        | BackendEvent::Rules(_)
        | BackendEvent::GroupDelayTesting { .. }
        | BackendEvent::Subscriptions(_, _)
        | BackendEvent::TrafficAccounting(_)
        | BackendEvent::PrivacyMode { .. }
        | BackendEvent::RouteChanged { .. }
        | BackendEvent::ExitChecking(_)
        | BackendEvent::ExitIp { .. }
        | BackendEvent::AppUpdateStatus(_)
        | BackendEvent::UpdateRestore(_)
        | BackendEvent::Settings(_) => true,
        BackendEvent::Traffic(_) => taking_over,
        _ => false,
    }
}

fn tray_selection_command(selection: TraySelection) -> UiCommand {
    match selection {
        TraySelection::SwitchSubscription(id) => UiCommand::SwitchSubscription(id),
        TraySelection::SelectProxy {
            subscription_id,
            group,
            node,
        } => UiCommand::SelectProxy {
            subscription_id,
            group,
            node,
        },
    }
}

#[derive(Clone, Default)]
struct WindowGroup {
    tasks: TaskTracker,
    terminate: CancellationToken,
    server: Weak<IpcServerHandle>,
}

#[derive(Clone, Default)]
struct WindowProcessManager(Arc<Mutex<WindowGroup>>);

impl WindowProcessManager {
    fn group(&self) -> std::sync::MutexGuard<'_, WindowGroup> {
        self.0.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn bind(
        &self,
        dirs: &AppDirs,
        state: AppState,
        tx: mpsc::Sender<UiCommand>,
    ) -> Result<Arc<IpcServerHandle>, String> {
        // Publish the weak handle under the same lock used to take launch tickets.
        let mut group = self.group();
        let manager = self.clone();
        let rt = tokio::runtime::Handle::current();
        let open: GenerationalOpenMainWindowHandler = Arc::new(move |page, generation| {
            let ticket = manager.group().clone();
            rt.spawn(manager.clone().open(ticket, page, generation));
        });
        let server = spawn_ipc_server_with_open_generation(
            IpcServerConfig::for_data_dir(&dirs.root),
            state,
            tx,
            Some(open),
        )
        .map(Arc::new)
        .map_err(|e| format!("failed to bind ui.sock: {e}"))?;
        group.server = Arc::downgrade(&server);
        Ok(server)
    }

    fn handoff(self, server: Arc<IpcServerHandle>) -> backend::BeforeAppUpdateHandoff {
        Arc::new(move || Box::pin(self.clone().suspend_for_handoff(Arc::clone(&server))))
    }

    async fn suspend_for_handoff(self, server: Arc<IpcServerHandle>) -> backend::ResumeWindows {
        self.group().tasks.close();
        let page = server.update_window_page();
        let notified = server
            .shutdown_ui_clients("applying app update", WINDOW_EXIT_WAIT_TIMEOUT)
            .await;
        info!(
            notified,
            "shut down active meowoo-window clients via ui.sock before app update"
        );
        self.wait_all_exited(WINDOW_EXIT_WAIT_TIMEOUT).await;
        backend::ResumeWindows {
            page,
            on_failure: Box::new(move || {
                *self.group() = WindowGroup {
                    server: Arc::downgrade(&server),
                    ..Default::default()
                };
                server.cancel_pending_open();
                if let Some(page) = page {
                    let _ = server.request_open_main_window(Some(page));
                }
            }),
        }
    }

    fn launch(
        &self,
        group: WindowGroup,
        cmd: &mut tokio::process::Command,
    ) -> Option<impl Future<Output = ()> + use<>> {
        // Close and launch share the lock. Old groups stay closed after a rollback.
        let _guard = self.group();
        if group.tasks.is_closed() {
            return None;
        }
        let child = cmd
            .spawn()
            .inspect_err(|err| warn!(error = %err, "failed to spawn meowoo-window"))
            .ok()?;
        let reap = reap_window(child, group.terminate);
        Some(group.tasks.track_future(reap))
    }

    async fn wait_all_exited(&self, timeout: Duration) {
        let group = self.group().clone();
        if tokio::time::timeout(timeout, group.tasks.wait())
            .await
            .is_err()
        {
            group.terminate.cancel();
            let _ = tokio::time::timeout(Duration::from_millis(400), group.tasks.wait()).await;
        }
    }

    async fn open(self, ticket: WindowGroup, page: Option<Page>, generation: u64) {
        let Some(server) = ticket.server.upgrade() else {
            return;
        };
        if let Some(bin) = resolve_window_binary() {
            let mut cmd = tokio::process::Command::new(bin);
            cmd.arg("--socket")
                .arg(server.socket_path())
                .stdin(Stdio::null());
            if let Some(page) = page {
                cmd.arg("--page").arg(page.scene_name());
            }
            if let Some(reap) = self.launch(ticket, &mut cmd) {
                reap.await;
            }
        } else {
            warn!("meowoo-window sibling binary not found; cannot open main window");
        }
        server.cancel_pending_open_generation(generation);
    }
}

async fn reap_window(mut child: tokio::process::Child, terminate: CancellationToken) {
    let pid = child.id();
    info!(?pid, "spawned meowoo-window");
    let status = tokio::select! {
        result = child.wait() => result,
        () = terminate.cancelled() => {
            if let Some(pid) = child.id().and_then(|id| i32::try_from(id).ok()).and_then(Pid::from_raw) {
                let _ = kill_process(pid, Signal::TERM);
            }
            child.wait().await
        }
    };
    info!(?pid, ?status, "meowoo-window exited");
}

struct TraySyncCoalescer {
    server: Arc<IpcServerHandle>,
    tx: mpsc::Sender<UiCommand>,
    enabled: bool,
    pending: Mutex<Option<TrayRefresh>>,
}

#[derive(Default)]
struct TrayRefresh {
    menu: bool,
    force_checks: bool,
    presentation: Option<StatusBarPresentation>,
}

impl TraySyncCoalescer {
    fn run(self: Arc<Self>, drive: impl FnOnce() + Send + 'static) -> Result<(), String> {
        if !self.enabled {
            drive();
            return Ok(());
        }
        struct StopTray;
        impl Drop for StopTray {
            fn drop(&mut self) {
                stop_accessory_app_loop();
            }
        }
        let thread = std::thread::Builder::new()
            .name("meowoo-backend-rt".into())
            .spawn(move || {
                let _stop = StopTray;
                drive();
            })
            .map_err(|e| format!("failed to spawn backend runtime thread: {e}"))?;
        let tx = self.tx.clone();
        run_accessory_app_loop(move || {
            let initial = self.server.read_state(|app| {
                (
                    TrayMenuSnapshot::from_app(app),
                    StatusBarPresentation::from_app(app),
                )
            });
            if let Some((menu, status)) = initial {
                meowoo_tray::install_snapshot(menu, status, move |event| self.handle(event));
            }
        });
        meowoo_tray::teardown();
        let _ = tx.blocking_send(UiCommand::Quit);
        thread
            .join()
            .map_err(|_| "meowoo backend thread panicked".to_string())
    }

    fn handle(self: &Arc<Self>, event: NativeTrayEvent) {
        let server = &self.server;
        use NativeTrayEvent::*;
        let (command, refresh) = match event {
            LeftClickDown(_) | RightClickDown => return,
            ToggleSystemProxy => (Some(UiCommand::ToggleSystemProxy), true),
            ToggleTun => {
                let ready =
                    server.read_state(|s| !s.tun_status.is_busy() && !s.helper_service.is_busy());
                ((ready == Some(true)).then_some(UiCommand::ToggleTun), true)
            }
            SetMode(mode) => (Some(UiCommand::SetMode(mode)), true),
            Select(target) => (Some(tray_selection_command(target)), true),
            Copy(kind) => {
                if let Some(port) = server.read_state(TrayQuickActions::copy_port).flatten()
                    && !meowoo_tray::copy_proxy(kind, port)
                {
                    warn!("failed to copy local proxy settings to the pasteboard");
                }
                return;
            }
            RefreshExit => {
                let ready = server.read_state(TrayQuickActions::can_check) == Some(true);
                (ready.then_some(UiCommand::RefreshExit), false)
            }
            AppUpdateAction => {
                let action = server.read_state(|app| match &app.app_update {
                    AppUpdateStatus::ReadyToRestart { .. } => UiCommand::RestartToApplyAppUpdate,
                    AppUpdateStatus::ManualDownloadRequired { release_url, .. } => {
                        UiCommand::OpenAppReleasePage(release_url.clone())
                    }
                    _ => UiCommand::CheckAppUpdate,
                });
                if matches!(action, Some(UiCommand::CheckAppUpdate)) {
                    server.request_open_main_window(Some(Page::Settings));
                }
                (action, false)
            }
            OpenMain => {
                let _ = server.request_open_main_window(None);
                return;
            }
            Quit => (Some(UiCommand::Quit), false),
        };
        if let Some(cmd) = command
            && let Err(err) = self.tx.try_send(cmd)
        {
            warn!(error = %err, "tray command delivery failed");
        }
        if refresh {
            self.schedule(true);
        }
    }

    fn run_pump(self: Arc<Self>, mut events: meowoo::ipc::events::EventReceiver) {
        let server = &self.server;
        let mut smoother = StatusBarRateSmoother::default();
        let mut last = None;
        while let Some(event) = events.blocking_recv() {
            let prompt = matches!(event, BackendEvent::SystemProxyTakeoverRequired(_));
            let tick = matches!(event, BackendEvent::Traffic(_));
            let affects_menu = event_affects_tray(&event, false);
            let Some(change) = server.publish_with_traffic(event) else {
                continue;
            };
            if prompt && server.connected_ui_count() == 0 {
                let _ = server.request_open_main_window(Some(Page::Settings));
            }
            if !self.enabled {
                continue;
            }
            let (active, up, down) = (change.taking_over, change.up, change.down);
            let next = if tick {
                if !change.show_menu_bar_rates {
                    continue;
                }
                let next = smoother.on_traffic_tick(active, up, down);
                if !active || last.as_ref() == Some(&next) {
                    continue;
                }
                next
            } else if affects_menu || active != change.was_taking_over {
                if change.show_menu_bar_rates {
                    smoother.sync_non_traffic(active, up, down)
                } else {
                    smoother.reset();
                    StatusBarPresentation::icon_only(active)
                }
            } else {
                continue;
            };
            last = Some(next.clone());
            self.enqueue(TrayRefresh {
                menu: !tick,
                presentation: Some(next),
                force_checks: false,
            });
        }
    }

    fn observe(self: &Arc<Self>) -> Option<traffic_accounting::TrayUsage> {
        if !self.enabled {
            return None;
        }
        let disconnected = Arc::downgrade(self);
        self.server.set_on_last_ui_disconnected(Arc::new(move || {
            if let Some(tray) = disconnected.upgrade() {
                tray.schedule(false);
            }
        }));
        let tray = Arc::clone(self);
        Some(Box::new(move |summary| {
            tray.server.update_background_usage(summary);
            tray.schedule(false);
        }))
    }

    fn schedule(self: &Arc<Self>, force_checks: bool) {
        self.enqueue(TrayRefresh {
            menu: true,
            force_checks,
            presentation: None,
        });
    }

    fn queue(&self, refresh: TrayRefresh) -> bool {
        let Ok(mut guard) = self.pending.lock() else {
            return false;
        };
        let Some(pending) = guard.as_mut() else {
            *guard = Some(refresh);
            return true;
        };
        pending.menu |= refresh.menu;
        pending.force_checks |= refresh.force_checks;
        if refresh.presentation.is_some() {
            pending.presentation = refresh.presentation;
        }
        false
    }

    fn enqueue(self: &Arc<Self>, refresh: TrayRefresh) {
        if !self.enabled || !self.queue(refresh) {
            return;
        }
        let coalescer = Arc::clone(self);
        dispatch_to_main(move || {
            let server = &coalescer.server;
            let Ok(Some(refresh)) = coalescer.pending.lock().map(|mut slot| slot.take()) else {
                return;
            };
            let menu = refresh.menu.then(|| server.tray_menu_snapshot()).flatten();
            let presentation = refresh.presentation.unwrap_or_else(|| {
                server
                    .read_state(StatusBarPresentation::from_app)
                    .unwrap_or(StatusBarPresentation::Inactive)
            });
            meowoo_tray::sync_snapshot(menu, &presentation, refresh.force_checks);
        });
    }
}

async fn forward_quit_signal(tx: mpsc::Sender<UiCommand>) {
    use tokio::signal::unix::{SignalKind, signal};
    async fn wait(kind: SignalKind) {
        let Ok(mut stream) = signal(kind) else {
            return std::future::pending().await;
        };
        stream.recv().await;
    }
    let name = tokio::select! {
        () = wait(SignalKind::terminate()) => "SIGTERM",
        () = wait(SignalKind::interrupt()) => "SIGINT",
    };
    info!("received {name}; initiating graceful Meowoo shutdown");
    let _ = tx.send(UiCommand::Quit).await;
}

fn main() {
    // Detached `--apply-app-update` helper mode must run before single-instance locking or AppKit init.
    if let Some(exit_code) = app_update::run_apply_helper_if_requested() {
        std::process::exit(exit_code);
    }

    if let Err(reason) = run() {
        error!(reason, "meowoo failed");
        eprintln!("meowoo: {reason}");
        std::process::exit(1);
    }
}

fn backend_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    // The core handles proxy traffic separately. These workers drive IPC and control requests.
    if std::env::var_os("TOKIO_WORKER_THREADS").is_none() {
        builder.worker_threads(4);
    }
    builder.enable_all().thread_name("meowoo-backend").build()
}

fn run() -> Result<(), String> {
    let mut cli = parse_cli_args(std::env::args_os().skip(1));
    cli.background |= env_truthy(std::env::var_os("MEOWOO_NO_WINDOW").as_deref());
    let no_tray = env_truthy(std::env::var_os("MEOWOO_NO_TRAY").as_deref());

    let (dirs, isolated) = resolve_app_dirs(std::env::var_os("MEOWOO_DATA_DIR").as_deref());
    let _single_instance_guard = match acquire_for_launch(&dirs.root, cli.page, cli.background) {
        Ok(Some(guard)) => guard,
        Ok(None) => {
            init_tracing(None);
            info!(
                background = cli.background,
                "another Meowoo instance is already running"
            );
            return Ok(());
        }
        Err(err) => {
            init_tracing(None);
            return Err(format!("single-instance lock error: {err}"));
        }
    };
    dirs.ensure_layout().map_err(|e| {
        format!(
            "failed to initialize app data directory {}: {e}",
            dirs.root.display()
        )
    })?;
    init_tracing(Some(&dirs.logs_dir));

    let settings = load_settings_with_env(
        &dirs,
        std::env::var_os("MEOWOO_DEV").is_some(),
        std::env::var_os("MEOWOO_MIXED_PORT").as_deref(),
    );
    let after_app_update = backend::has_pending_app_handoff(&dirs)
        || [ENV_UPDATE_READY_FILE, ENV_UPDATE_ROLLED_BACK]
            .iter()
            .any(|key| std::env::var_os(key).is_some_and(|value| !value.is_empty()));
    let resume_window = after_app_update
        .then(|| std::env::var(app_update::ENV_UPDATE_WINDOW).ok())
        .flatten();
    let (no_window, initial_page) =
        launch_window(cli.background, cli.page, resume_window.as_deref());
    let mut initial_state = AppState::default();
    initial_state.focus_app_update =
        !no_window && cli.page.is_none() && initial_page == Some(Page::Settings);
    initial_state.mode = settings.effective_outbound_mode();
    initial_state.settings = settings.clone();
    if after_app_update {
        initial_state.update_restore = meowoo_model::UpdateRestore::Restoring;
    }
    initial_state.config_path_display = dirs.config_yaml.to_string_lossy().into_owned();

    let rt = backend_runtime().map_err(|e| format!("failed to create tokio runtime: {e}"))?;
    let entered = rt.enter();
    let (tx, rx) = mpsc::channel(128);
    let _ = tx.try_send(UiCommand::SetUiVisibility {
        main_visible: false,
        popover_visible: false,
    });
    let windows = WindowProcessManager::default();
    let server = windows.bind(&dirs, initial_state, tx.clone())?;
    let (events, receiver) = meowoo::ipc::events::channel(256);
    let tray = Arc::new(TraySyncCoalescer {
        enabled: !no_tray,
        pending: Mutex::default(),
        server: Arc::clone(&server),
        tx: tx.clone(),
    });
    let pump = Arc::clone(&tray);
    let pump_thread = std::thread::Builder::new()
        .name("meowoo-ipc-event-pump".into())
        .spawn(move || pump.run_pump(receiver))
        .map_err(|e| format!("failed to spawn backend event pump: {e}"))?;
    let shutdown = CancellationToken::new();
    let launch = backend::BackendLaunch {
        tray_usage: tray.observe(),
        after_app_update,
        dirs,
        settings,
        allow_auto_app_update: !isolated,
        helper_policy: resolve_helper_endpoint_from_env(false, isolated),
        sysproxy_policy: resolve_system_proxy_policy_from_env(false),
        system_hosts_path: PathBuf::from(SYSTEM_HOSTS_PATH),
        on_before_app_update_handoff: Some(windows.clone().handoff(Arc::clone(&server))),
        shutdown: shutdown.clone(),
    };
    drop(entered);
    tray.run(move || {
        match app_update::acknowledge_update_ready_from_env() {
            Ok(true) => server.confirm_app_update(),
            Ok(false) => {}
            Err(err) => warn!(error = %err, "failed to acknowledge app update readiness"),
        }
        let signal_task = rt.spawn(forward_quit_signal(tx));
        if !no_window {
            let _ = server.request_open_main_window(initial_page);
        }
        rt.block_on(async {
            backend::run_backend_with_launch(
                launch,
                rx,
                backend::EventSink::Pump(events),
                Default::default(),
            )
            .await;
            shutdown.cancel();
            windows.group().tasks.close();
            signal_task.abort();
            let _ = server
                .shutdown_ui_clients("meowoo shutting down", Duration::from_secs(1))
                .await;
            server.shutdown().await;
            windows.wait_all_exited(WINDOW_EXIT_WAIT_TIMEOUT).await;
        });
        rt.shutdown_timeout(Duration::from_secs(2));
        let _ = pump_thread.join();
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_workers_remain_bounded_and_honor_explicit_overrides() {
        let rt = backend_runtime().unwrap();
        let expected = std::env::var("TOKIO_WORKER_THREADS")
            .map(|s| s.parse::<usize>().unwrap())
            .unwrap_or(4);
        assert_eq!(rt.metrics().num_workers(), expected);
        rt.block_on(async {
            let reply = tokio::spawn(async { tokio::time::sleep(Duration::from_millis(1)).await });
            tokio::time::timeout(Duration::from_secs(2), reply)
                .await
                .unwrap()
                .unwrap();
        });
    }

    #[test]
    fn repeated_and_trailing_page_flags_match_the_launch_contract() {
        assert_eq!(
            parse_cli_args(["--page=logs", "--page", "rules", "--no-window", "--page"]),
            DaemonCli {
                background: true,
                page: Some(Page::Rules)
            }
        );
        assert_eq!(
            parse_cli_args(["--page", "logs", "--page=unknown"]),
            DaemonCli::default()
        );
        assert_eq!(
            parse_cli_args(["--page", "--background"]),
            DaemonCli::default()
        );
    }

    #[test]
    fn relaunch_restores_the_window_unless_overridden() {
        assert_eq!(launch_window(false, None, None), (false, None));
        assert_eq!(launch_window(false, None, Some("background")), (true, None));
        assert_eq!(
            launch_window(false, None, Some("logs")),
            (false, Some(Page::Logs))
        );
        assert_eq!(
            launch_window(false, Some(Page::Dns), Some("background")),
            (false, Some(Page::Dns))
        );
        assert_eq!(
            launch_window(true, None, Some("settings")),
            (true, Some(Page::Settings))
        );
    }

    #[test]
    fn tray_selections_send_the_original_ids_instead_of_display_labels() {
        assert_eq!(
            tray_selection_command(TraySelection::SwitchSubscription("sub-2".into())),
            UiCommand::SwitchSubscription("sub-2".into())
        );
        let name = "东京 & 香港 · 01";
        assert_eq!(
            tray_selection_command(TraySelection::SelectProxy {
                subscription_id: Some("sub-2".into()),
                group: "GLOBAL".into(),
                node: name.into(),
            }),
            UiCommand::SelectProxy {
                subscription_id: Some("sub-2".into()),
                group: "GLOBAL".into(),
                node: name.into(),
            }
        );
    }

    #[test]
    fn tray_updates_usage_exit_and_subscription_even_without_traffic_takeover() {
        for event in [
            BackendEvent::Subscriptions(Vec::new(), None),
            BackendEvent::Rules(Default::default()),
            BackendEvent::TrafficAccounting(Box::default()),
            BackendEvent::ExitChecking(1),
            BackendEvent::ExitIp {
                request: 1,
                checked_at: 1,
                country: None,
                ip: Some("203.0.113.23".into()),
                location: None,
            },
            BackendEvent::GroupDelayTesting {
                group: "GLOBAL".into(),
                testing: true,
            },
            BackendEvent::ActivePort(Port::DEV_MIXED),
            BackendEvent::Settings(Box::default()),
        ] {
            assert!(event_affects_tray(&event, false), "{event:?}");
        }
        assert!(!event_affects_tray(
            &BackendEvent::Connections(Default::default()),
            true
        ));
        assert!(!event_affects_tray(
            &BackendEvent::Traffic(Default::default()),
            false
        ));
    }

    #[tokio::test]
    async fn rate_refresh_skips_menu_work_and_preserves_queued_checks() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::channel(1);
        let server = meowoo::ipc::spawn_ipc_server(
            IpcServerConfig::for_data_dir(dir.path()),
            AppState::default(),
            tx.clone(),
            None,
        )
        .unwrap();
        let coalescer = TraySyncCoalescer {
            server: Arc::new(server),
            tx,
            enabled: true,
            pending: Mutex::default(),
        };
        let rate = || TrayRefresh {
            presentation: Some(StatusBarPresentation::Inactive),
            ..Default::default()
        };
        assert!(coalescer.queue(rate()));
        assert!(!coalescer.pending.lock().unwrap().take().unwrap().menu);
        assert!(coalescer.queue(TrayRefresh {
            menu: true,
            force_checks: true,
            presentation: None
        }));
        assert!(!coalescer.queue(rate()));
        let pending = coalescer.pending.lock().unwrap().take().unwrap();
        assert!(pending.menu && pending.force_checks && pending.presentation.is_some());
    }

    #[tokio::test]
    async fn tray_dispatch_uses_current_state_without_appkit_or_real_proxy_operations() {
        use NativeTrayEvent::*;
        use meowoo_model::{CoreStatus, HelperServiceState, ManualUpdateReason, TunStatus};
        let dir = tempfile::tempdir().unwrap();
        let (tx, mut rx) = mpsc::channel(16);
        let (open, pages) = std::sync::mpsc::channel();
        let server = Arc::new(
            meowoo::ipc::spawn_ipc_server(
                IpcServerConfig::for_data_dir(dir.path()),
                AppState::default(),
                tx.clone(),
                Some(Arc::new(move |page| open.send(page).unwrap())),
            )
            .unwrap(),
        );
        let tray = Arc::new(TraySyncCoalescer {
            server: Arc::clone(&server),
            tx,
            enabled: false,
            pending: Mutex::default(),
        });
        let click = |event| tray.handle(event);
        click(RightClickDown);
        click(RefreshExit);
        server.publish_event(BackendEvent::Tun(TunStatus::InstallingHelper));
        server.publish_event(BackendEvent::HelperService(
            HelperServiceState::NotInstalled,
        ));
        click(ToggleTun);
        server.publish_event(BackendEvent::Tun(TunStatus::Off));
        server.publish_event(BackendEvent::HelperService(
            HelperServiceState::Uninstalling,
        ));
        click(ToggleTun);
        assert!(rx.try_recv().is_err());
        server.publish_event(BackendEvent::HelperService(HelperServiceState::Installed));
        click(ToggleTun);
        assert_eq!(rx.try_recv().unwrap(), UiCommand::ToggleTun);
        server.publish_event(BackendEvent::CoreStatus(CoreStatus::Running {
            version: "test".into(),
            pid: None,
            started_at_unix: 10,
            under_helper: false,
        }));
        server.publish_event(BackendEvent::ActivePort(Port::DEV_MIXED));
        click(RefreshExit);
        assert_eq!(rx.try_recv().unwrap(), UiCommand::RefreshExit);
        server.publish_event(BackendEvent::ExitChecking(1));
        click(RefreshExit);
        assert!(rx.try_recv().is_err());
        click(AppUpdateAction);
        assert_eq!(pages.try_recv().unwrap(), Some(Page::Settings));
        assert_eq!(rx.try_recv().unwrap(), UiCommand::CheckAppUpdate);
        let release_url = "https://example.org/releases".to_owned();
        server.publish_event(BackendEvent::AppUpdateStatus(
            AppUpdateStatus::ReadyToRestart {
                version: "v2".into(),
                release_url: release_url.clone(),
                notes: None,
            },
        ));
        click(AppUpdateAction);
        assert_eq!(rx.try_recv().unwrap(), UiCommand::RestartToApplyAppUpdate);
        server.publish_event(BackendEvent::AppUpdateStatus(
            AppUpdateStatus::ManualDownloadRequired {
                version: "v2".into(),
                release_url: release_url.clone(),
                notes: None,
                reason: ManualUpdateReason::DevelopmentBuild,
            },
        ));
        click(AppUpdateAction);
        assert_eq!(
            rx.try_recv().unwrap(),
            UiCommand::OpenAppReleasePage(release_url)
        );
        assert!(pages.try_recv().is_err());
        click(Select(TraySelection::SwitchSubscription("line-a".into())));
        click(ToggleSystemProxy);
        click(Quit);
        assert_eq!(
            rx.try_recv().unwrap(),
            UiCommand::SwitchSubscription("line-a".into())
        );
        assert_eq!(rx.try_recv().unwrap(), UiCommand::ToggleSystemProxy);
        assert_eq!(rx.try_recv().unwrap(), UiCommand::Quit);
        assert!(tray.pending.lock().unwrap().is_none());
        server.shutdown().await;
    }

    #[tokio::test]
    async fn launch_tickets_keep_the_binding_across_rollback_without_owning_the_server() {
        let temp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(temp.path().to_owned());
        let (commands, _receiver) = mpsc::channel(4);
        let manager = WindowProcessManager::default();
        let server = manager.bind(&dirs, AppState::default(), commands).unwrap();
        let first = manager.group().clone();
        assert!(Arc::ptr_eq(&first.server.upgrade().unwrap(), &server));
        let resume = manager.clone().handoff(Arc::clone(&server))().await;
        assert!(resume.page.is_none());
        (resume.on_failure)();
        let current = manager.group().clone();
        assert!(first.tasks.is_closed());
        assert!(!current.tasks.is_closed());
        assert!(Arc::ptr_eq(&current.server.upgrade().unwrap(), &server));
        let path = server.socket_path().to_owned();
        drop(server);
        assert!(first.server.upgrade().is_none());
        assert!(current.server.upgrade().is_none());
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn failed_handoff_allows_window_requests_again() {
        let temp = tempfile::tempdir().unwrap();
        let (commands, _receiver) = mpsc::channel(4);
        let manager = WindowProcessManager::default();
        let observer = manager.clone();
        let (opened, received) = std::sync::mpsc::channel();
        let server = Arc::new(
            meowoo::ipc::spawn_ipc_server(
                IpcServerConfig::for_data_dir(temp.path()),
                AppState::default(),
                commands,
                Some(Arc::new(move |page| {
                    if !observer.group().tasks.is_closed() {
                        opened.send(page).unwrap();
                    }
                })),
            )
            .unwrap(),
        );
        let ticket = manager.group().clone();
        let mut cmd = tokio::process::Command::new("/usr/bin/true");
        let resume = manager
            .clone()
            .suspend_for_handoff(Arc::clone(&server))
            .await;
        assert!(manager.launch(ticket.clone(), &mut cmd).is_none());
        let _ = server.request_open_main_window(None);
        assert!(received.try_recv().is_err());
        assert_eq!(resume.page, None);
        (resume.on_failure)();
        assert!(manager.launch(ticket, &mut cmd).is_none());
        let _ = server.request_open_main_window(Some(Page::Settings));
        assert_eq!(received.try_recv().unwrap(), Some(Page::Settings));
        server.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn handoff_drains_the_window_before_rollback_reopens_its_page() {
        let dir = tempfile::tempdir().unwrap();
        let (commands, received) = std::sync::mpsc::sync_channel(4);
        let manager = WindowProcessManager::default();
        let (opened, pages) = std::sync::mpsc::channel();
        let observer = manager.clone();
        let mut state = AppState::default();
        state.page = Page::Logs;
        let server = Arc::new(
            meowoo::ipc::spawn_ipc_server(
                IpcServerConfig::for_data_dir(dir.path()),
                state,
                commands,
                Some(Arc::new(move |page| {
                    opened
                        .send((page, observer.group().tasks.is_closed()))
                        .unwrap();
                })),
            )
            .unwrap(),
        );
        let window = meowoo::ipc::connect_ui_session(server.socket_path()).unwrap();
        let old = manager.group().clone();
        let resume = manager.clone().handoff(Arc::clone(&server))().await;
        assert!(old.tasks.is_closed());
        assert_eq!(resume.page, Some(Page::Logs));
        assert_eq!(server.connected_ui_count(), 0);
        assert_eq!(
            window
                .control_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap(),
            meowoo::ipc::WindowControlMessage::Shutdown {
                reason: Some("applying app update".into())
            }
        );
        assert_eq!(
            received.recv_timeout(Duration::from_secs(2)).unwrap(),
            UiCommand::SetUiVisibility {
                main_visible: false,
                popover_visible: false
            }
        );
        assert!(pages.try_recv().is_err());
        (resume.on_failure)();
        assert_eq!(pages.try_recv().unwrap(), (Some(Page::Logs), false));
        assert!(pages.try_recv().is_err());
        assert!(old.tasks.is_closed());
        window.disconnect_and_join();
        server.shutdown().await;
    }

    #[tokio::test]
    async fn manager_tracks_launched_children_and_wakes_after_the_last_reap() {
        let manager = WindowProcessManager::default();
        let group = manager.group().clone();
        let mut cmd = tokio::process::Command::new("/bin/sleep");
        let reap = manager.launch(group.clone(), cmd.arg("30")).unwrap();
        assert_eq!(group.tasks.len(), 1);
        manager.group().tasks.close();
        assert!(manager.launch(group.clone(), &mut cmd).is_none());
        let completed = tokio::spawn(reap);
        manager.wait_all_exited(Duration::from_millis(20)).await;
        assert!(group.terminate.is_cancelled());
        assert!(group.tasks.is_empty());
        completed.await.unwrap();
    }

    #[test]
    fn cli_parses_background_and_page_flags() {
        assert_eq!(parse_cli_args([] as [&str; 0]), DaemonCli::default());
        assert_eq!(
            parse_cli_args(["--background", "--page", "settings"]),
            DaemonCli {
                background: true,
                page: Some(Page::Settings),
            }
        );
        assert_eq!(
            parse_cli_args(["--no-window", "--page=proxies"]),
            DaemonCli {
                background: true,
                page: Some(Page::Proxies),
            }
        );
    }

    #[test]
    fn rule_rollback_migrates_existing_settings_before_environment_overrides() {
        let temp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(temp.path().to_owned());
        dirs.ensure_layout().unwrap();
        let user = "DOMAIN,office.test,DIRECT";
        let raw = serde_json::json!({
            "mixed_port": 17890, "active_subscription_id": "office",
            "subscriptions": [{"id":"office","name":"Office"}],
            "rule_overlays": {"office":{
                "added_rules": [user],
                "moves": [{"rule":{"rule":user},"placement":{"kind":"before_first_fallback"}}],
                "disabled_rules":[{"rule":"MATCH,A"}]
            }}
        });
        std::fs::write(&dirs.settings_json, raw.to_string()).unwrap();
        std::fs::write(
            dirs.profile_path("office"),
            "rules:\n  - FINAL,skip\n  - MATCH,A\n  - MATCH,B\n",
        )
        .unwrap();
        let current = load_settings_with_env(&dirs, false, Some(OsStr::new("18999")));
        assert_eq!(current.mixed_port.get(), 18999);
        let mut saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&dirs.settings_json).unwrap()).unwrap();
        assert_eq!(saved["mixed_port"], 17890);
        assert_eq!(saved["subscriptions"][0]["name"], "Office");
        let mv = &mut saved["rule_overlays"]["office"]["moves"][0];
        assert_eq!(
            mv["placement"],
            serde_json::json!({"kind":"before","anchor":{"rule":"MATCH,B"}})
        );
        mv.as_object_mut().unwrap().remove("follow_fallback");
        let old: AppSettings = serde_json::from_value(saved).unwrap();
        let previous = meowoo_model::rule_overlay::apply_legacy_meow_rule_overlay(
            &["MATCH,A".into(), "MATCH,B".into()],
            old.active_rule_overlay(),
        );
        assert_eq!(previous.raw_rules(), ["MATCH,A", user, "MATCH,B"]);
        assert!(previous.entries[0].disabled);
        let loaded = load_settings_with_env(&dirs, false, None);
        let changed = meowoo_model::rule_overlay::apply_meow_rule_overlay(
            &["MATCH,C".into(), "MATCH,B".into()],
            loaded.active_rule_overlay(),
        );
        assert_eq!(changed.raw_rules(), [user, "MATCH,C", "MATCH,B"]);
    }

    #[test]
    fn rule_rollback_retries_missing_profile_and_recovers_stable_occurrences() {
        use meowoo_model::rule_overlay::apply_meow_rule_overlay;
        use meowoo_model::{RuleOverlay, RuleRef};

        let temp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(temp.path().to_owned());
        dirs.ensure_layout().unwrap();
        let user = "DOMAIN,x.test,REJECT";
        let raw = serde_json::json!({
            "subscriptions": [{"id":"office", "name":"Office"}],
            "rule_overlays": {"office":{
                "added_rules": [user],
                "moves": [{"rule":{"rule":user, "occurrence":1},
                           "placement":{"kind":"before_first_fallback"}}],
                "disabled_rules":[{"rule":user}]
            }}
        });
        std::fs::write(&dirs.settings_json, raw.to_string()).unwrap();
        let saved_overlay = || {
            let saved: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&dirs.settings_json).unwrap()).unwrap();
            saved["rule_overlays"]["office"].clone()
        };
        for yaml in [None, Some("rules: [")] {
            if let Some(yaml) = yaml {
                std::fs::write(dirs.profile_path("office"), yaml).unwrap();
            }
            load_settings_with_env(&dirs, false, None);
            let wire = saved_overlay();
            let mv = &wire["moves"][0];
            assert_eq!(mv["placement"]["kind"], "before");
            assert_eq!(mv["placement"]["anchor"], mv["rule"]);
            let pending: RuleOverlay = serde_json::from_value(wire).unwrap();
            assert!(pending.needs_fallback_migration());
        }

        std::fs::write(dirs.profile_path("office"), "rules:\n  - MATCH,DIRECT\n").unwrap();
        load_settings_with_env(&dirs, false, None);
        let mut wire = saved_overlay();
        let restored: RuleOverlay = serde_json::from_value(wire.clone()).unwrap();
        assert!(!restored.needs_fallback_migration());
        assert_eq!(restored.moves[0].rule, RuleRef::new(user, 1));
        assert_eq!(restored.disabled_rules, [RuleRef::new(user, 0)]);
        assert_eq!(
            wire["moves"][0]["placement"]["anchor"]["rule"],
            "MATCH,DIRECT"
        );
        wire.as_object_mut().unwrap().remove("stable_occurrences");
        wire["moves"][0]
            .as_object_mut()
            .unwrap()
            .remove("follow_fallback");
        let old: RuleOverlay = serde_json::from_value(wire).unwrap();
        let base = ["MATCH,DIRECT".to_owned()];
        let resolved = apply_meow_rule_overlay(&base, Some(&old));
        assert_eq!(resolved.raw_rules(), [user, "MATCH,DIRECT"]);
        assert!(!resolved.has_disabled());
    }

    #[test]
    fn rule_rollback_remaps_duplicate_moves_anchors_and_disabled_references() {
        use meowoo_model::rule_overlay::{apply_legacy_meow_rule_overlay, apply_meow_rule_overlay};
        use meowoo_model::{ResolvedRules, RuleOverlay, RulePlacement, RuleRef};

        let user = "DOMAIN,x.test,REJECT";
        let marker = "DOMAIN,marker.test,DIRECT";
        let base = [
            marker.to_owned(),
            "MATCH,DIRECT".into(),
            user.into(),
            user.into(),
            user.into(),
        ];
        let mut overlay = RuleOverlay::default();
        overlay.insert_user_rule(user, &base[..3]);
        overlay.insert_user_rule(user, &base[..2]);
        overlay.set_disabled(RuleRef::new(user, 0), true);
        overlay.set_disabled(RuleRef::new(user, 2), true);
        overlay.record_move(RuleRef::new(user, 2), RulePlacement::Top, &base);
        overlay.record_move(
            RuleRef::new(marker, 0),
            RulePlacement::After {
                anchor: RuleRef::new(user, 1),
            },
            &base,
        );
        overlay.record_move(
            RuleRef::new(user, 0),
            RulePlacement::Before {
                anchor: RuleRef::new(user, 3),
            },
            &base,
        );
        let rows = |rules: ResolvedRules| {
            rules
                .entries
                .into_iter()
                .map(|e| (e.id.rule, e.disabled))
                .collect::<Vec<_>>()
        };
        for count in [0, 3, 1, 2] {
            let profile = &base[..2 + count];
            overlay.refresh_fallback_anchors(profile);
            let expected = rows(apply_meow_rule_overlay(profile, Some(&overlay)));
            let mut wire = serde_json::to_value(&overlay).unwrap();
            assert_eq!(
                serde_json::from_value::<RuleOverlay>(wire.clone()).unwrap(),
                overlay
            );
            wire.as_object_mut().unwrap().remove("stable_occurrences");
            for mv in wire["moves"].as_array_mut().unwrap() {
                mv.as_object_mut().unwrap().remove("follow_fallback");
            }
            let old: RuleOverlay = serde_json::from_value(wire).unwrap();
            assert_eq!(old.moves[0].rule, RuleRef::new(user, count));
            assert_eq!(old.moves[1].rule, RuleRef::new(user, count + 1));
            assert_eq!(
                rows(apply_legacy_meow_rule_overlay(profile, Some(&old))),
                expected
            );
            assert_eq!(rows(apply_meow_rule_overlay(profile, Some(&old))), expected);
        }
    }

    #[test]
    fn rule_rollback_saves_concrete_anchors_and_preserves_manual_moves() {
        use meowoo_model::rule_overlay::{apply_legacy_meow_rule_overlay, apply_meow_rule_overlay};
        use meowoo_model::{RuleOverlay, RulePlacement, RuleRef};

        let user = "DOMAIN,example.test,DIRECT";
        let mut overlay = RuleOverlay::default();
        let mut base = vec!["DOMAIN,other.test,REJECT".to_owned()];
        overlay.insert_user_rule(user, &base);
        for step in 0..4 {
            match step {
                1 => base.push("MATCH,A".into()),
                2 => base[1] = "MATCH,B".into(),
                3 => overlay.record_move(RuleRef::new(user, 0), RulePlacement::Top, &base),
                _ => {}
            }
            overlay.refresh_fallback_anchors(&base);
            let mut wire = serde_json::to_value(&overlay).unwrap();
            assert_eq!(
                serde_json::from_value::<RuleOverlay>(wire.clone()).unwrap(),
                overlay
            );
            for mv in wire["moves"].as_array_mut().unwrap() {
                assert!(matches!(
                    mv["placement"]["kind"].as_str(),
                    Some("before" | "after" | "top")
                ));
                mv.as_object_mut().unwrap().remove("follow_fallback");
            }
            let legacy = serde_json::from_value::<RuleOverlay>(wire).unwrap();
            assert_eq!(
                apply_legacy_meow_rule_overlay(&base, Some(&legacy)),
                apply_meow_rule_overlay(&base, Some(&overlay))
            );
        }
    }

    #[test]
    fn explicit_data_directory_keeps_whitespace_and_isolation_together() {
        let (dirs, isolated) = resolve_app_dirs(Some(OsStr::new("  ")));
        assert!(isolated);
        assert_eq!(dirs.root, Path::new("  "));
    }

    #[test]
    fn env_overrides_data_dir_and_mixed_port_safely() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (dirs, isolated) = resolve_app_dirs(Some(tmp.path().as_os_str()));
        assert!(isolated);
        assert_eq!(dirs.root, tmp.path());

        let settings = load_settings_with_env(&dirs, false, Some(OsStr::new("18999")));
        assert_eq!(settings.mixed_port.get(), 18999);

        // Privileged port (< 1024) is ignored and falls back safely.
        let fallback = load_settings_with_env(&dirs, true, Some(OsStr::new("80")));
        assert_eq!(fallback.mixed_port, Port::DEV_MIXED);
    }

    #[test]
    fn verify_meowoo_live_e2e_checks_actual_pid_and_control_sock_names() {
        let dirs = AppDirs::from_root(PathBuf::from("/tmp/meowoo-check"));
        let pid_name = dirs
            .pid_file
            .file_name()
            .and_then(OsStr::to_str)
            .expect("pid filename");
        let sock_name = dirs
            .control_sock
            .file_name()
            .and_then(OsStr::to_str)
            .expect("control socket filename");

        let script_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("crates dir")
            .parent()
            .expect("workspace root")
            .join(".agents/skills/verify-meowoo/scripts/verify-meowoo.sh");
        let script = std::fs::read_to_string(&script_path).expect("read verify-meowoo.sh");

        let expected_pid = format!("${{data_dir}}/{pid_name}");
        let expected_sock = format!("${{data_dir}}/{sock_name}");
        assert!(
            script.contains(&expected_pid),
            "verify-meowoo.sh must check stale pid file '{expected_pid}'"
        );
        assert!(
            script.contains(&expected_sock),
            "verify-meowoo.sh must check stale socket '{expected_sock}'"
        );
        assert!(
            !script.contains("control.sock"),
            "verify-meowoo.sh still references stale name 'control.sock'"
        );
    }

    #[test]
    fn verify_meowoo_resident_audit_checks_linkage_zero_window_residual_and_footprint_cap() {
        let script_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("crates dir")
            .parent()
            .expect("workspace root")
            .join(".agents/skills/verify-meowoo/scripts/verify-meowoo.sh");
        let script = std::fs::read_to_string(&script_path).expect("read verify-meowoo.sh");

        for required in [
            "resident-audit)",
            "cmd_resident_audit()",
            "otool -L",
            "Metal|QuartzCore|AVFoundation|IOSurface",
            "max_footprint_mb=\"20\"",
            "limit_mb * 1_000_000",
            "trap cleanup_resident_daemon EXIT INT TERM",
            "subprocess.check_output([\"ps\", \"-eo\", \"pid=,args=\"]",
            "proc_pid_rusage",
            "residual_windows",
            "sock_mode",
        ] {
            assert!(
                script.contains(required),
                "verify-meowoo.sh resident-audit must enforce '{required}'"
            );
        }
        assert!(
            !script.contains("ps -eo pid=,args= | uv run python -"),
            "verify-meowoo.sh must not pipe ps into `python - <<'PY'` (heredoc overrides stdin)"
        );
    }
}
