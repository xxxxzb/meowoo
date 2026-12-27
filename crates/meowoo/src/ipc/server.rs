//! Local Unix domain socket (`ui.sock`) IPC server for the resident Meowoo backend process.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use meowoo_ipc::delivery::WINDOW_EVENT_CAPACITY;
use meowoo_ipc::{
    ClientRole, DEFAULT_MAX_FRAME_BYTES, FRAME_HEADER_LEN, IpcError, IpcMessage, WindowTarget,
    encode_frame_with_limit, resolve_ui_socket_path, validate_hello,
};
use meowoo_model::{AppState, BackendEvent, Page, ToastLevel, UiCommand, UpdateRestore};
use rustix::process::geteuid;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc as tokio_mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use super::events;

const CLIENT_CONTROL_CAPACITY: usize = 32;
const MAX_CONCURRENT_CONNECTIONS: usize = 64;
/// Upper bound on pre-handshake frames so an unauthenticated peer cannot trigger large allocations.
const MAX_HANDSHAKE_FRAME_BYTES: usize = 64 * 1024;
/// Progressive read chunk cap so a peer advertising a 16 MiB header cannot trigger upfront allocation.
const FRAME_READ_CHUNK_BYTES: usize = 64 * 1024;
const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_FRAME_READ_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const SHUTDOWN_WRITE_TIMEOUT: Duration = Duration::from_millis(200);
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
const DEFAULT_OPEN_INFLIGHT_TTL: Duration = Duration::from_secs(5);
const DEFAULT_OPEN_DEDUP_WINDOW: Duration = Duration::from_millis(350);

/// Callback invoked by the IPC server when `OpenMainWindow` requires spawning a UI window process.
///
/// Must be fast and non-blocking because it may be called from a Tokio worker task.
pub type OpenMainWindowHandler = Arc<dyn Fn(Option<Page>) + Send + Sync>;

/// Generational variant of [`OpenMainWindowHandler`] that receives the monotonic spawn generation
/// token so exiting child processes only cancel their own in-flight spawn gate.
pub type GenerationalOpenMainWindowHandler = Arc<dyn Fn(Option<Page>, u64) + Send + Sync>;

/// Outcome of processing an `OpenMainWindow` request through the server's deduplicator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenMainWindowDecision {
    /// No UI window was connected; the spawn callback was invoked.
    Spawned,
    /// A UI window was already connected; activation was forwarded to it over IPC.
    ForwardedToExisting,
    /// Coalesced because a spawn is already in flight or an identical activation just fired.
    Deduplicated,
}

/// Configuration for [`spawn_ipc_server`].
#[derive(Clone, Debug)]
pub struct IpcServerConfig {
    /// Path to the Unix domain socket (`ui.sock` or short-hash fallback).
    pub socket_path: PathBuf,
    /// Expected peer UID verified via `peer_cred()` (`getpeereid` on macOS).
    /// When `None`, defaults to the current process's effective UID.
    pub expected_uid: Option<u32>,
    /// Maximum encoded JSON payload size per frame in bytes.
    pub max_frame_bytes: usize,
    /// Timeout applied to initial handshake and ephemeral launcher requests.
    pub handshake_timeout: Duration,
    /// Timeout applied to finishing an in-progress frame once its first header byte arrives.
    pub frame_read_timeout: Duration,
    /// Maximum duration an unfulfilled `OpenMainWindow` spawn stays in-flight before expiring.
    pub open_spawn_inflight_ttl: Duration,
    /// Burst deduplication window when forwarding `OpenMainWindow` to an already-connected window.
    pub open_dedup_window: Duration,
}

impl IpcServerConfig {
    /// Creates a server config targeting the resolved `ui.sock` path for `data_dir`.
    #[must_use]
    pub fn for_data_dir(data_dir: &Path) -> Self {
        Self::new(resolve_ui_socket_path(data_dir))
    }

    /// Creates a server config targeting an explicit Unix socket path.
    #[must_use]
    pub fn new(socket_path: PathBuf) -> Self {
        Self {
            socket_path,
            expected_uid: None,
            max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            frame_read_timeout: DEFAULT_FRAME_READ_TIMEOUT,
            open_spawn_inflight_ttl: DEFAULT_OPEN_INFLIGHT_TTL,
            open_dedup_window: DEFAULT_OPEN_DEDUP_WINDOW,
        }
    }

    /// Overrides the expected peer UID checked on every accepted connection.
    #[must_use]
    pub const fn with_expected_uid(mut self, uid: u32) -> Self {
        self.expected_uid = Some(uid);
        self
    }

    /// Overrides the per-frame read timeout applied once the first byte of a frame arrives.
    #[must_use]
    pub const fn with_frame_read_timeout(mut self, timeout: Duration) -> Self {
        self.frame_read_timeout = timeout;
        self
    }

    /// Overrides the in-flight TTL for deduplicating `OpenMainWindow` spawns.
    #[must_use]
    pub const fn with_open_spawn_inflight_ttl(mut self, ttl: Duration) -> Self {
        self.open_spawn_inflight_ttl = ttl;
        self
    }

    /// Overrides the burst deduplication window for already-connected `OpenMainWindow` forwards.
    #[must_use]
    pub const fn with_open_dedup_window(mut self, window: Duration) -> Self {
        self.open_dedup_window = window;
        self
    }
}

/// Errors returned while binding or starting the IPC server.
#[derive(Debug, Error)]
pub enum IpcServerError {
    #[error("refused non-socket or symlink path: {}", .0.display())]
    InvalidSocketPath(PathBuf),
    #[error("ipc socket is already served by another live process: {}", .0.display())]
    SocketAlreadyInUse(PathBuf),
    #[error("ipc server io error: {0}")]
    Io(#[from] io::Error),
}

struct OpenWindowTracker {
    next_generation: u64,
    in_flight: Option<(u64, Instant)>,
    pending_page: Option<Page>,
    last_forwarded: Option<(Instant, Option<Page>)>,
}

impl OpenWindowTracker {
    const fn new() -> Self {
        Self {
            next_generation: 1,
            in_flight: None,
            pending_page: None,
            last_forwarded: None,
        }
    }
}

struct UiClientChannels {
    page: Page,
    ctrl_tx: tokio_mpsc::Sender<IpcMessage>,
    event_tx: events::EventSender,
    overflow: CancellationToken,
    close_after_frame: CancellationToken,
}

impl UiClientChannels {
    fn is_live(&self) -> bool {
        !self.overflow.is_cancelled()
            && !self.close_after_frame.is_cancelled()
            && !self.ctrl_tx.is_closed()
    }
}

struct HubState {
    state: AppState,
    ui_clients: HashMap<u64, UiClientChannels>,
    main_visible: bool,
    popover_visible: bool,
    visibility_gen: u64,
    open_window: OpenWindowTracker,
    /// When `state.toast` was raised without reaching any window; the next window shows it
    /// once (an info/success toast only within [`QUEUED_TOAST_TTL`]).
    toast_queued_at: Option<Instant>,
}

/// How long an info/success toast that reached no window waits for the next one (covers the
/// window the daemon spawns at launch). Warnings and errors wait until a window shows them.
const QUEUED_TOAST_TTL: Duration = Duration::from_secs(30);

struct SharedServer {
    hub: Mutex<HubState>,
    restore_changed: tokio::sync::Notify,
    backend_cmd_tx: std::sync::mpsc::SyncSender<UiCommand>,
    on_open_main_window: Option<GenerationalOpenMainWindowHandler>,
    on_last_ui_disconnected: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    expected_uid: u32,
    max_frame_bytes: usize,
    handshake_timeout: Duration,
    frame_read_timeout: Duration,
    open_spawn_inflight_ttl: Duration,
    open_dedup_window: Duration,
    next_client_id: AtomicU64,
    rejected_peer_count: AtomicUsize,
}

struct RegisteredUiClient {
    client_id: u64,
    welcome_msg: IpcMessage,
    ctrl_rx: tokio_mpsc::Receiver<IpcMessage>,
    event_rx: events::EventReceiver,
    overflow: CancellationToken,
    close_after_frame: CancellationToken,
}

struct AbortOnDrop<T>(Option<JoinHandle<T>>);

impl<T> AbortOnDrop<T> {
    const fn new(handle: JoinHandle<T>) -> Self {
        Self(Some(handle))
    }

    fn take(&mut self) -> Option<JoinHandle<T>> {
        self.0.take()
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

impl SharedServer {
    fn publish_event(&self, mut event: BackendEvent) {
        let Ok(mut hub) = self.hub.lock() else {
            return;
        };
        // Before the first window, generation zero still needs a complete Welcome snapshot.
        let window_closed = hub.ui_clients.is_empty() && hub.visibility_gen != 0;
        if window_closed {
            match &mut event {
                BackendEvent::Connections(_)
                | BackendEvent::LogsBatch(_)
                | BackendEvent::DnsResults(_)
                | BackendEvent::DnsQueryAnswer(_)
                | BackendEvent::RuleProviders(_) => return,
                BackendEvent::Statistics(stats) => stats.proxies.clear(),
                _ => {}
            }
        }
        let was_taking_over = hub.state.is_taking_over_traffic();
        let background_tick = window_closed && matches!(event, BackendEvent::Traffic(_));
        let is_toast = matches!(event, BackendEvent::Toast(_));
        hub.state.apply_event(event.clone());
        if matches!(event, BackendEvent::UpdateRestore(state) if state != UpdateRestore::Restoring)
        {
            self.restore_changed.notify_waiters();
        }
        let now_taking_over = hub.state.is_taking_over_traffic();
        if (was_taking_over || background_tick)
            && !now_taking_over
            && hub.ui_clients.is_empty()
            && !hub.popover_visible
        {
            hub.state.current_down_bps = 0;
            hub.state.current_up_bps = 0;
            hub.state.current_proxy_bps = 0;
            hub.state.current_direct_bps = 0;
        }
        let mut delivered = false;
        for (&client_id, ch) in &hub.ui_clients {
            if !ch.is_live() {
                continue;
            }
            match ch.event_tx.try_send(event.clone()) {
                Ok(accepted) => delivered |= accepted,
                Err(_) => {
                    warn!(
                        client_id,
                        "disconnecting slow UI after reliable IPC event backlog overflow"
                    );
                    ch.overflow.cancel();
                }
            }
        }
        if is_toast {
            // A toast is one-shot: once a window has it, later windows must not replay it.
            // One that reached no window (none open, closing or backed up) waits for the next.
            if delivered {
                hub.state.toast = None;
                hub.toast_queued_at = None;
            } else {
                hub.toast_queued_at = Some(Instant::now());
            }
        }
    }

    fn tray_traffic_snapshot(&self) -> (bool, u64, u64) {
        self.hub.lock().map_or((false, 0, 0), |hub| {
            (
                hub.state.is_taking_over_traffic(),
                hub.state.current_up_bps,
                hub.state.current_down_bps,
            )
        })
    }

    fn state_snapshot(&self) -> AppState {
        self.hub
            .lock()
            .map(|hub| hub.state.clone())
            .unwrap_or_default()
    }

    fn connected_ui_count(&self) -> usize {
        self.hub.lock().map_or(0, |hub| hub.ui_clients.len())
    }

    fn register_ui_client(&self) -> Option<RegisteredUiClient> {
        let client_id = self.next_client_id.fetch_add(1, Ordering::Relaxed);
        let (ctrl_tx, ctrl_rx) = tokio_mpsc::channel(CLIENT_CONTROL_CAPACITY);
        let (event_tx, event_rx) = events::channel(WINDOW_EVENT_CAPACITY);
        let overflow = CancellationToken::new();
        let close_after_frame = CancellationToken::new();
        let Ok(mut hub) = self.hub.lock() else {
            return None;
        };
        let now = jiff::Zoned::now();
        let local = now
            .timestamp()
            .as_second()
            .saturating_add(i64::from(now.offset().seconds()));
        let mut snapshot = hub.state.clone();
        let summary = &mut snapshot.traffic_accounting;
        if local.div_euclid(86400) != summary.local_day_epoch() as i64
            || now.offset().seconds() != summary.local_offset_seconds
        {
            *summary = meowoo_model::TrafficAccountingSummary {
                domain_history_enabled: summary.domain_history_enabled,
                ..Default::default()
            };
        }
        // Only apply `pending_page` to this connecting window's initial snapshot (never mutate
        // `hub.state.page`) and only while the in-flight spawn TTL has not expired.
        let pending_page = hub.open_window.pending_page.take();
        if let Some((_, started)) = hub.open_window.in_flight.take()
            && Instant::now().saturating_duration_since(started) < self.open_spawn_inflight_ttl
            && let Some(page) = pending_page
        {
            snapshot.page = page;
        }
        let must_show = hub
            .state
            .toast
            .as_ref()
            .is_some_and(|t| matches!(t.level, ToastLevel::Warning | ToastLevel::Error));
        let toast_fresh = hub
            .toast_queued_at
            .take()
            .is_some_and(|at| must_show || at.elapsed() < QUEUED_TOAST_TTL);
        if !toast_fresh {
            snapshot.toast = None;
        }
        hub.state.toast = None;
        let page = snapshot.page;
        hub.state.focus_app_update = false;
        hub.state.app_update_confirmed = false;
        let welcome_msg = IpcMessage::welcome(snapshot);
        // `writer_task` writes `welcome_msg` before polling `ctrl_rx`/`event_rx`, so registering
        // the channels inside this critical section guarantees `Welcome` strictly precedes any
        // subsequent broadcast `Event` or control frame.
        hub.ui_clients.insert(
            client_id,
            UiClientChannels {
                page,
                ctrl_tx,
                event_tx,
                overflow: overflow.clone(),
                close_after_frame: close_after_frame.clone(),
            },
        );
        Some(RegisteredUiClient {
            client_id,
            welcome_msg,
            ctrl_rx,
            event_rx,
            overflow,
            close_after_frame,
        })
    }

    /// Removes a disconnected UI window client and, if no UI window clients remain (and the server
    /// is not shutting down), immediately attempts to emit `SetUiVisibility { main_visible: false }`
    /// while holding `hub` so it is strictly serialized against any rapid reconnecting window.
    fn unregister_ui_client(
        &self,
        client_id: u64,
        shutting_down: bool,
    ) -> Option<(u64, UiCommand)> {
        let (deferred, notify_last_disconnected) = {
            let Ok(mut hub) = self.hub.lock() else {
                return None;
            };
            hub.ui_clients.remove(&client_id)?;
            if !hub.ui_clients.is_empty() {
                return None;
            }
            hub.state.release_transient_buffers();
            hub.main_visible = false;
            hub.visibility_gen = hub.visibility_gen.wrapping_add(1);
            let vis_gen = hub.visibility_gen;
            hub.open_window.last_forwarded = None;
            // Preserve live speed fields when traffic takeover (system proxy or TUN) or popover
            // keeps `/traffic` running in the background; zero them only when fully hibernating.
            if !hub.state.is_taking_over_traffic() && !hub.popover_visible {
                hub.state.current_down_bps = 0;
                hub.state.current_up_bps = 0;
                hub.state.current_proxy_bps = 0;
                hub.state.current_direct_bps = 0;
            }
            if shutting_down {
                (None, false)
            } else {
                let downgrade = UiCommand::SetUiVisibility {
                    main_visible: false,
                    popover_visible: hub.popover_visible,
                };
                let deferred = match self.backend_cmd_tx.try_send(downgrade) {
                    Ok(()) | Err(std::sync::mpsc::TrySendError::Disconnected(_)) => None,
                    Err(std::sync::mpsc::TrySendError::Full(cmd)) => Some((vis_gen, cmd)),
                };
                (deferred, true)
            }
        };
        if notify_last_disconnected
            && let Some(cb) = self
                .on_last_ui_disconnected
                .lock()
                .ok()
                .and_then(|g| g.clone())
        {
            cb();
        }
        deferred
    }

    /// Forwards a `UiCommand` from an authenticated `UiWindow`. Visibility commands are updated
    /// and `try_send`-dispatched inside the `hub` lock so they stay strictly ordered with
    /// disconnect downgrades.
    async fn dispatch_ui_command(&self, client_id: u64, cmd: UiCommand) {
        let (generation, cmd) = {
            let Ok(mut hub) = self.hub.lock() else {
                return;
            };
            let Some(window) = hub.ui_clients.get_mut(&client_id).filter(|ch| ch.is_live()) else {
                return;
            };
            if let UiCommand::WindowPage(page) = cmd {
                window.page = page;
                return;
            }
            let generation = if let UiCommand::SetUiVisibility {
                main_visible,
                popover_visible,
            } = cmd
            {
                hub.main_visible = main_visible;
                hub.popover_visible = popover_visible;
                hub.visibility_gen = hub.visibility_gen.wrapping_add(1);
                Some(hub.visibility_gen)
            } else {
                None
            };
            match self.backend_cmd_tx.try_send(cmd) {
                Ok(()) | Err(std::sync::mpsc::TrySendError::Disconnected(_)) => return,
                Err(std::sync::mpsc::TrySendError::Full(cmd)) => (generation, cmd),
            }
        };
        self.deliver_deferred_command(Some(client_id), generation, cmd)
            .await;
    }

    async fn deliver_deferred_command(
        &self,
        client_id: Option<u64>,
        expected_gen: Option<u64>,
        mut cmd: UiCommand,
    ) {
        loop {
            tokio::time::sleep(Duration::from_millis(5)).await;
            let retry = {
                let Ok(hub) = self.hub.lock() else {
                    return;
                };
                if expected_gen.is_some_and(|gen_id| hub.visibility_gen != gen_id)
                    || client_id.is_some_and(|id| {
                        !hub.ui_clients
                            .get(&id)
                            .is_some_and(UiClientChannels::is_live)
                    })
                {
                    return;
                }
                match self.backend_cmd_tx.try_send(cmd) {
                    Ok(()) | Err(std::sync::mpsc::TrySendError::Disconnected(_)) => return,
                    Err(std::sync::mpsc::TrySendError::Full(returned)) => returned,
                }
            };
            cmd = retry;
        }
    }

    fn handle_open_main_window(&self, page: Option<Page>) -> OpenMainWindowDecision {
        let now = Instant::now();
        let (decision, spawn_generation) = {
            let Ok(mut hub) = self.hub.lock() else {
                return OpenMainWindowDecision::Deduplicated;
            };

            let has_live_ui_client = hub.ui_clients.values().any(UiClientChannels::is_live);
            if has_live_ui_client {
                hub.open_window.in_flight = None;
                let within_window =
                    hub.open_window
                        .last_forwarded
                        .is_some_and(|(last_at, last_page)| {
                            now.saturating_duration_since(last_at) < self.open_dedup_window
                                && (page.is_none() || page == last_page)
                        });
                if within_window {
                    (OpenMainWindowDecision::Deduplicated, None)
                } else {
                    let msg = IpcMessage::OpenMainWindow { page };
                    let mut delivered = 0usize;
                    for (&client_id, ch) in &hub.ui_clients {
                        if !ch.is_live() {
                            continue;
                        }
                        match ch.ctrl_tx.try_send(msg.clone()) {
                            Ok(()) => delivered += 1,
                            Err(tokio_mpsc::error::TrySendError::Full(_)) => warn!(
                                client_id,
                                "dropping OpenMainWindow: UI window control channel is full"
                            ),
                            Err(tokio_mpsc::error::TrySendError::Closed(_)) => {}
                        }
                    }
                    if delivered > 0 {
                        hub.open_window.last_forwarded = Some((now, page));
                        (OpenMainWindowDecision::ForwardedToExisting, None)
                    } else {
                        Self::decide_spawn_locked(&mut hub, now, page, self.open_spawn_inflight_ttl)
                    }
                }
            } else {
                Self::decide_spawn_locked(&mut hub, now, page, self.open_spawn_inflight_ttl)
            }
        };

        if decision == OpenMainWindowDecision::Spawned
            && let Some(generation) = spawn_generation
            && let Some(handler) = &self.on_open_main_window
        {
            handler(page, generation);
        }
        decision
    }

    fn decide_spawn_locked(
        hub: &mut HubState,
        now: Instant,
        page: Option<Page>,
        inflight_ttl: Duration,
    ) -> (OpenMainWindowDecision, Option<u64>) {
        if let Some((_, started)) = hub.open_window.in_flight
            && now.saturating_duration_since(started) < inflight_ttl
        {
            if page.is_some() {
                hub.open_window.pending_page = page;
            }
            (OpenMainWindowDecision::Deduplicated, None)
        } else {
            let generation = hub.open_window.next_generation;
            hub.open_window.next_generation = generation.wrapping_add(1).max(1);
            hub.open_window.in_flight = Some((generation, now));
            hub.open_window.pending_page = page;
            (OpenMainWindowDecision::Spawned, Some(generation))
        }
    }

    fn cancel_pending_open(&self) {
        if let Ok(mut hub) = self.hub.lock() {
            hub.open_window.in_flight = None;
            hub.open_window.pending_page = None;
        }
    }

    fn cancel_pending_open_generation(&self, generation: u64) -> bool {
        let Ok(mut hub) = self.hub.lock() else {
            return false;
        };
        if hub
            .open_window
            .in_flight
            .is_some_and(|(active_gen, _)| active_gen == generation)
        {
            hub.open_window.in_flight = None;
            hub.open_window.pending_page = None;
            true
        } else {
            false
        }
    }
}

#[derive(Clone)]
struct SocketCleanupGuard {
    path: PathBuf,
    identity: (u64, u64),
    cleaned_up: Arc<AtomicBool>,
}

impl SocketCleanupGuard {
    fn cleanup_once(&self) {
        if self.cleaned_up.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = super::remove_same_socket(&self.path, self.identity);
    }
}

impl Drop for SocketCleanupGuard {
    fn drop(&mut self) {
        self.cleanup_once();
    }
}

/// Control handle for a running `ui.sock` IPC server.
pub struct IpcServerHandle {
    socket: SocketCleanupGuard,
    shared: Arc<SharedServer>,
    shutdown_tx: watch::Sender<bool>,
    accept_task: Mutex<Option<JoinHandle<()>>>,
}

impl IpcServerHandle {
    /// Returns the bound Unix domain socket path.
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket.path
    }

    /// Returns the peer UID enforced on accepted connections.
    #[must_use]
    pub fn expected_uid(&self) -> u32 {
        self.shared.expected_uid
    }

    /// Applies `event` to the server's in-memory [`AppState`] snapshot and broadcasts it to all
    /// connected `UiWindow` clients.
    pub fn publish_event(&self, event: BackendEvent) {
        self.shared.publish_event(event);
    }

    /// Returns a clone of the server's latest in-memory [`AppState`] snapshot.
    #[must_use]
    pub fn state_snapshot(&self) -> AppState {
        self.shared.state_snapshot()
    }

    /// Returns `(is_taking_over_traffic, current_up_bps, current_down_bps)` without cloning
    /// the full [`AppState`] snapshot (used on the 1Hz tray traffic pump hot path).
    #[must_use]
    pub fn tray_traffic_snapshot(&self) -> (bool, u64, u64) {
        self.shared.tray_traffic_snapshot()
    }

    pub fn update_background_usage(&self, summary: &meowoo_model::TrafficAccountingSummary) {
        if let Ok(mut hub) = self.shared.hub.lock() {
            let current = &mut hub.state.traffic_accounting;
            if current.local_day_epoch() != summary.local_day_epoch()
                || current.local_offset_seconds != summary.local_offset_seconds
            {
                current.clone_from(summary);
                return;
            }
            current.local_offset_seconds = summary.local_offset_seconds;
            current.as_of_unix = summary.as_of_unix;
            current
                .subscription_usages
                .clone_from(&summary.subscription_usages);
            current
                .active_subscription_usage
                .clone_from(&summary.active_subscription_usage);
            current
                .subscription_daily_history
                .clone_from(&summary.subscription_daily_history);
            current.domain_history_enabled = summary.domain_history_enabled;
            if !current.domain_history_enabled {
                for ranking in current.sampled_rankings.values_mut() {
                    ranking.domains = Default::default();
                }
            }
        }
    }

    #[must_use]
    pub fn tray_menu_snapshot(&self) -> Option<meowoo_tray::TrayMenuSnapshot> {
        self.shared
            .hub
            .lock()
            .ok()
            .map(|hub| meowoo_tray::TrayMenuSnapshot::from_app(&hub.state))
    }

    /// Returns the number of currently connected `UiWindow` clients.
    #[must_use]
    pub fn connected_ui_count(&self) -> usize {
        self.shared.connected_ui_count()
    }

    pub fn confirm_app_update(&self) {
        if let Ok(mut hub) = self.shared.hub.lock() {
            hub.state.app_update_confirmed = true;
        }
    }

    #[must_use]
    pub fn update_window_page(&self) -> Option<Page> {
        let hub = self.shared.hub.lock().ok()?;
        hub.ui_clients
            .iter()
            .filter(|(_, window)| window.is_live())
            .max_by_key(|(id, _)| *id)
            .map(|(_, window)| window.page)
    }

    /// Returns how many unauthorized peer connections were rejected by UID verification.
    #[must_use]
    pub fn rejected_peer_count(&self) -> usize {
        self.shared.rejected_peer_count.load(Ordering::Relaxed)
    }

    /// Routes an `OpenMainWindow` request through the server's deduplicator (usable from both
    /// local tray actions and IPC peers).
    pub fn request_open_main_window(&self, page: Option<Page>) -> OpenMainWindowDecision {
        self.shared.handle_open_main_window(page)
    }

    /// Releases an in-flight `OpenMainWindow` spawn gate unconditionally (e.g. on handoff resume).
    pub fn cancel_pending_open(&self) {
        self.shared.cancel_pending_open();
    }

    /// Releases an in-flight `OpenMainWindow` spawn gate only if it still matches `generation`.
    pub fn cancel_pending_open_generation(&self, generation: u64) -> bool {
        self.shared.cancel_pending_open_generation(generation)
    }

    /// Registers a callback invoked whenever the last connected `UiWindow` disconnects and
    /// transient traffic rates are cleared in the authoritative snapshot.
    pub fn set_on_last_ui_disconnected(&self, cb: Arc<dyn Fn() + Send + Sync>) {
        if let Ok(mut guard) = self.shared.on_last_ui_disconnected.lock() {
            *guard = Some(cb);
        }
    }

    /// Broadcasts `IpcMessage::Shutdown { reason }` to all currently connected `UiWindow` clients
    /// and waits (bounded by `wait_timeout`) until every window client has disconnected.
    ///
    /// Returns the number of windows that accepted the shutdown frame into their control queue.
    /// Used before replacing `Meowoo.app` during self-update so no active `meowoo-window` holds
    /// open handles inside the bundle being swapped.
    pub async fn shutdown_ui_clients(&self, reason: &str, wait_timeout: Duration) -> usize {
        let targets: Vec<_> = self
            .shared
            .hub
            .lock()
            .map(|hub| {
                hub.ui_clients
                    .values()
                    .filter(|ch| ch.is_live())
                    .map(|ch| (ch.ctrl_tx.clone(), ch.close_after_frame.clone()))
                    .collect()
            })
            .unwrap_or_default();
        if targets.is_empty() {
            return 0;
        }
        let msg = IpcMessage::Shutdown {
            reason: Some(reason.to_string()),
        };
        let mut notified = 0;
        for (tx, close_after_frame) in targets {
            match tokio::time::timeout(SHUTDOWN_WRITE_TIMEOUT, tx.send(msg.clone())).await {
                Ok(Ok(())) => notified += 1,
                Ok(Err(_)) | Err(_) => close_after_frame.cancel(),
            }
        }
        let deadline = tokio::time::Instant::now() + wait_timeout;
        while self.connected_ui_count() > 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        notified
    }

    /// Stops accepting new connections, closes active clients, and removes the socket file.
    pub async fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
        let task = self
            .accept_task
            .lock()
            .ok()
            .and_then(|mut guard| guard.take());
        if let Some(mut handle) = task
            && tokio::time::timeout(Duration::from_secs(2), &mut handle)
                .await
                .is_err()
        {
            handle.abort();
            let _ = handle.await;
        }
        self.socket.cleanup_once();
    }
}

impl Drop for IpcServerHandle {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Ok(mut guard) = self.accept_task.lock()
            && let Some(handle) = guard.take()
        {
            handle.abort();
        }
        self.socket.cleanup_once();
    }
}

/// Binds `config.socket_path` with `0600` permissions and starts the async IPC server task.
///
/// Must be called inside a Tokio runtime.
///
/// # Errors
/// Returns [`IpcServerError::InvalidSocketPath`] if `socket_path` is a symlink or non-socket file,
/// [`IpcServerError::SocketAlreadyInUse`] if another live server is already listening on it, or
/// [`IpcServerError::Io`] on filesystem/bind failures.
pub fn spawn_ipc_server(
    config: IpcServerConfig,
    initial_state: AppState,
    backend_cmd_tx: std::sync::mpsc::SyncSender<UiCommand>,
    on_open_main_window: Option<OpenMainWindowHandler>,
) -> Result<IpcServerHandle, IpcServerError> {
    let wrapped: Option<GenerationalOpenMainWindowHandler> = on_open_main_window.map(|handler| {
        let cb: GenerationalOpenMainWindowHandler = Arc::new(move |page, _gen| handler(page));
        cb
    });
    spawn_ipc_server_with_open_generation(config, initial_state, backend_cmd_tx, wrapped)
}

/// Variant of [`spawn_ipc_server`] whose spawn callback receives the monotonic generation token
/// for [`IpcServerHandle::cancel_pending_open_generation`].
pub fn spawn_ipc_server_with_open_generation(
    config: IpcServerConfig,
    initial_state: AppState,
    backend_cmd_tx: std::sync::mpsc::SyncSender<UiCommand>,
    on_open_main_window: Option<GenerationalOpenMainWindowHandler>,
) -> Result<IpcServerHandle, IpcServerError> {
    let (listener, socket) = bind_private_socket(&config.socket_path)?;
    let expected_uid = config.expected_uid.unwrap_or_else(|| geteuid().as_raw());

    let shared = Arc::new(SharedServer {
        hub: Mutex::new(HubState {
            state: initial_state,
            ui_clients: HashMap::new(),
            main_visible: false,
            popover_visible: false,
            visibility_gen: 0,
            open_window: OpenWindowTracker::new(),
            toast_queued_at: None,
        }),
        restore_changed: tokio::sync::Notify::new(),
        backend_cmd_tx,
        on_open_main_window,
        on_last_ui_disconnected: Mutex::new(None),
        expected_uid,
        max_frame_bytes: config.max_frame_bytes,
        handshake_timeout: config.handshake_timeout,
        frame_read_timeout: config.frame_read_timeout,
        open_spawn_inflight_ttl: config.open_spawn_inflight_ttl,
        open_dedup_window: config.open_dedup_window,
        next_client_id: AtomicU64::new(1),
        rejected_peer_count: AtomicUsize::new(0),
    });

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let accept_shared = Arc::clone(&shared);
    let accept_task = tokio::spawn(run_accept_loop(
        listener,
        socket.clone(),
        accept_shared,
        shutdown_rx,
    ));

    info!(
        socket = %socket.path.display(),
        expected_uid,
        "meowoo ui.sock ipc server listening"
    );

    Ok(IpcServerHandle {
        socket,
        shared,
        shutdown_tx,
        accept_task: Mutex::new(Some(accept_task)),
    })
}

/// Spawns a lightweight background thread that forwards events from a blocking
/// `std::sync::mpsc::Receiver<BackendEvent>` (such as `backend::run_backend`'s event channel)
/// into `server_handle.publish_event(...)`.
///
/// # Errors
/// Returns an [`io::Error`] if the OS thread cannot be spawned.
pub fn spawn_std_event_pump(
    event_rx: std::sync::mpsc::Receiver<BackendEvent>,
    server: Arc<IpcServerHandle>,
) -> io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("meowoo-ipc-event-pump".into())
        .spawn(move || {
            while let Ok(event) = event_rx.recv() {
                server.publish_event(event);
            }
        })
}

fn bind_private_socket(
    socket_path: &Path,
) -> Result<(UnixListener, SocketCleanupGuard), IpcServerError> {
    use rustix::fs::{AtFlags, CWD, Mode, chmodat};
    if let Some(parent) = socket_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    match fs::symlink_metadata(socket_path) {
        Ok(meta) => {
            if meta.uid() != geteuid().as_raw() || !meta.file_type().is_socket() {
                return Err(IpcServerError::InvalidSocketPath(socket_path.to_path_buf()));
            }
            match std::os::unix::net::UnixStream::connect(socket_path) {
                Ok(_) => {
                    return Err(IpcServerError::SocketAlreadyInUse(
                        socket_path.to_path_buf(),
                    ));
                }
                Err(err) if err.kind() == io::ErrorKind::ConnectionRefused => {
                    super::remove_same_socket(socket_path, (meta.dev(), meta.ino()))?;
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(IpcServerError::Io(err)),
    }

    let listener = UnixListener::bind(socket_path)?;
    let meta = fs::symlink_metadata(socket_path)?;
    if meta.uid() != geteuid().as_raw() || !meta.file_type().is_socket() {
        return Err(IpcServerError::InvalidSocketPath(socket_path.to_path_buf()));
    }
    let socket = SocketCleanupGuard {
        path: socket_path.to_path_buf(),
        identity: (meta.dev(), meta.ino()),
        cleaned_up: Arc::new(AtomicBool::new(false)),
    };
    chmodat(
        CWD,
        socket_path,
        Mode::RUSR | Mode::WUSR,
        AtFlags::SYMLINK_NOFOLLOW,
    )
    .map_err(io::Error::from)?;
    Ok((listener, socket))
}

async fn run_accept_loop(
    listener: UnixListener,
    _cleanup: SocketCleanupGuard,
    shared: Arc<SharedServer>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let conn_limiter = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS));
    let mut client_tasks: JoinSet<()> = JoinSet::new();

    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        while client_tasks.try_join_next().is_some() {}

        tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _)) => {
                        let peer_uid = stream.peer_cred().ok().map(|cred| cred.uid());
                        if peer_uid != Some(shared.expected_uid) {
                            shared.rejected_peer_count.fetch_add(1, Ordering::Relaxed);
                            warn!(
                                peer_uid = ?peer_uid,
                                expected_uid = shared.expected_uid,
                                "rejected unauthorized ui.sock peer"
                            );
                            drop(stream);
                            continue;
                        }
                        let Ok(permit) = Arc::clone(&conn_limiter).try_acquire_owned() else {
                            warn!(
                                limit = MAX_CONCURRENT_CONNECTIONS,
                                "rejecting ui.sock connection: max concurrent limit reached"
                            );
                            drop(stream);
                            continue;
                        };
                        let task_shared = Arc::clone(&shared);
                        let task_shutdown = shutdown_rx.clone();
                        client_tasks.spawn(handle_connection(
                            stream,
                            task_shared,
                            task_shutdown,
                            permit,
                        ));
                    }
                    Err(err) => {
                        warn!(error = %err, "ui.sock accept error");
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                }
            }
        }
    }

    let deadline = tokio::time::Instant::now() + SHUTDOWN_DRAIN_TIMEOUT;
    while !client_tasks.is_empty() {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }
        match tokio::time::timeout(deadline - now, client_tasks.join_next()).await {
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => break,
        }
    }
    client_tasks.abort_all();
    while client_tasks.join_next().await.is_some() {}
}

async fn handle_connection(
    mut stream: UnixStream,
    shared: Arc<SharedServer>,
    mut shutdown_rx: watch::Receiver<bool>,
    _permit: OwnedSemaphorePermit,
) {
    if *shutdown_rx.borrow() {
        return;
    }

    let handshake_limit = shared.max_frame_bytes.min(MAX_HANDSHAKE_FRAME_BYTES);
    let first_msg = tokio::select! {
        biased;
        changed = shutdown_rx.changed() => {
            if changed.is_err() || *shutdown_rx.borrow() {
                return;
            }
            return;
        }
        res = tokio::time::timeout(
            shared.handshake_timeout,
            read_async_frame(&mut stream, handshake_limit, shared.handshake_timeout),
        ) => {
            match res {
                Ok(Ok(Some(msg))) => msg,
                Ok(Ok(None)) => return,
                Ok(Err(err)) => {
                    warn!(error = %err, "ipc handshake read failed");
                    return;
                }
                Err(_) => {
                    warn!("ipc handshake timed out");
                    return;
                }
            }
        }
    };

    let role = match validate_hello(&first_msg) {
        Ok(role) => role,
        Err(err) => {
            warn!(error = %err, "rejected ipc handshake");
            let reject = IpcMessage::Shutdown {
                reason: Some(err.to_string()),
            };
            let _ = tokio::time::timeout(
                SHUTDOWN_WRITE_TIMEOUT,
                write_async_frame(&mut stream, &reject, shared.max_frame_bytes),
            )
            .await;
            return;
        }
    };

    match role {
        ClientRole::UiWindow => handle_ui_window(stream, shared, shutdown_rx).await,
        ClientRole::Launcher => handle_launcher(stream, shared, shutdown_rx).await,
    }
}

async fn handle_ui_window(
    stream: UnixStream,
    shared: Arc<SharedServer>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    if *shutdown_rx.borrow() {
        return;
    }
    let changed = shared.restore_changed.notified();
    let restoring = shared
        .hub
        .lock()
        .is_ok_and(|hub| hub.state.update_restore == UpdateRestore::Restoring);
    if restoring {
        let grace = Duration::from_millis(200).min(shared.handshake_timeout / 2);
        tokio::select! {
            _ = shutdown_rx.changed() => return,
            _ = tokio::time::timeout(grace, changed) => {}
        }
    }
    let Some(RegisteredUiClient {
        client_id,
        welcome_msg,
        mut ctrl_rx,
        mut event_rx,
        overflow,
        close_after_frame,
    }) = shared.register_ui_client()
    else {
        return;
    };
    debug!(client_id, "ui window connected to ui.sock");

    let (mut read_half, mut write_half) = stream.into_split();
    let max_frame_bytes = shared.max_frame_bytes;
    let frame_read_timeout = shared.frame_read_timeout;
    let mut writer_shutdown = shutdown_rx.clone();
    let writer_close = close_after_frame.clone();

    let mut writer_guard = AbortOnDrop::new(tokio::spawn(async move {
        let mut sent_shutdown = false;
        if !write_client_frame(
            &mut write_half,
            &welcome_msg,
            max_frame_bytes,
            client_id,
            "welcome",
        )
        .await
        {
            let _ = write_half.shutdown().await;
            return;
        }

        loop {
            if *writer_shutdown.borrow() {
                let bye = IpcMessage::Shutdown {
                    reason: Some("server shutting down".into()),
                };
                let _ = tokio::time::timeout(
                    SHUTDOWN_WRITE_TIMEOUT,
                    write_async_frame(&mut write_half, &bye, max_frame_bytes),
                )
                .await;
                sent_shutdown = true;
                break;
            }
            tokio::select! {
                biased;
                changed = writer_shutdown.changed() => {
                    if changed.is_err() || *writer_shutdown.borrow() {
                        let bye = IpcMessage::Shutdown {
                            reason: Some("server shutting down".into()),
                        };
                        let _ = tokio::time::timeout(
                            SHUTDOWN_WRITE_TIMEOUT,
                            write_async_frame(&mut write_half, &bye, max_frame_bytes),
                        )
                        .await;
                        sent_shutdown = true;
                        break;
                    }
                }
                // Finish an in-flight frame before closing, even when the control queue is full.
                _ = writer_close.cancelled() => break,
                maybe_ctrl = ctrl_rx.recv() => {
                    let Some(msg) = maybe_ctrl else {
                        break;
                    };
                    let is_shutdown_msg = matches!(msg, IpcMessage::Shutdown { .. });
                    if !write_client_frame(&mut write_half, &msg, max_frame_bytes, client_id, "control").await {
                        break;
                    }
                    if is_shutdown_msg {
                        sent_shutdown = true;
                        break;
                    }
                }
                maybe_event = event_rx.recv() => {
                    let Some(event) = maybe_event else {
                        break;
                    };
                    let msg = IpcMessage::event(event);
                    if !write_client_frame(&mut write_half, &msg, max_frame_bytes, client_id, "event").await {
                        break;
                    }
                }
            }
        }
        if !sent_shutdown && *writer_shutdown.borrow() {
            let bye = IpcMessage::Shutdown {
                reason: Some("server shutting down".into()),
            };
            let _ = tokio::time::timeout(
                SHUTDOWN_WRITE_TIMEOUT,
                write_async_frame(&mut write_half, &bye, max_frame_bytes),
            )
            .await;
        }
        let _ = write_half.shutdown().await;
    }));

    let mut writer_finished = false;
    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        let Some(writer_handle) = writer_guard.0.as_mut() else {
            writer_finished = true;
            break;
        };
        tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            _ = overflow.cancelled() => break,
            _ = writer_handle => {
                let _ = writer_guard.take();
                writer_finished = true;
                break;
            }
            frame = read_async_frame(&mut read_half, max_frame_bytes, frame_read_timeout),
                if !close_after_frame.is_cancelled() => {
                if close_after_frame.is_cancelled() {
                    continue;
                }
                match frame {
                    Ok(Some(IpcMessage::Command { command })) => {
                        tokio::select! {
                            biased;
                            _ = overflow.cancelled() => break,
                            _ = shutdown_rx.changed() => break,
                            _ = shared.dispatch_ui_command(client_id, *command) => {}
                        }
                    }
                    Ok(Some(IpcMessage::OpenMainWindow { page })) => {
                        let _ = shared.handle_open_main_window(page);
                    }
                    Ok(Some(IpcMessage::ActivateWindow { target })) => {
                        if target != Some(WindowTarget::Popover) {
                            let _ = shared.handle_open_main_window(None);
                        }
                    }
                    Ok(Some(IpcMessage::Shutdown { .. })) | Ok(None) => {
                        break;
                    }
                    Ok(Some(other)) => {
                        warn!(
                            client_id,
                            kind = other.kind_name(),
                            "ignoring unexpected ipc message from ui window"
                        );
                    }
                    Err(err) => {
                        debug!(client_id, error = %err, "ui window read terminated");
                        break;
                    }
                }
            }
        }
    }

    let shutting_down = *shutdown_rx.borrow();
    if !writer_finished && let Some(mut writer_task) = writer_guard.take() {
        if shutting_down {
            // Let `writer_task` flush the `Shutdown` frame before we unregister/drop channels.
            if tokio::time::timeout(SHUTDOWN_WRITE_TIMEOUT, &mut writer_task)
                .await
                .is_err()
            {
                writer_task.abort();
                let _ = writer_task.await;
            }
        } else {
            writer_task.abort();
            let _ = writer_task.await;
        }
    }

    // Unregister after `writer_task` stops and atomically emit `SetUiVisibility(false)` inside
    // the hub lock so a rapid reconnect's `SetUiVisibility(true)` can never be overwritten out of order.
    if let Some((vis_gen, deferred_downgrade)) =
        shared.unregister_ui_client(client_id, shutting_down)
    {
        shared
            .deliver_deferred_command(None, Some(vis_gen), deferred_downgrade)
            .await;
    }
}

async fn handle_launcher(
    mut stream: UnixStream,
    shared: Arc<SharedServer>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    if *shutdown_rx.borrow() {
        return;
    }
    let welcome = IpcMessage::welcome(AppState::default());
    if let Err(err) = tokio::time::timeout(
        shared.handshake_timeout,
        write_async_frame(&mut stream, &welcome, shared.max_frame_bytes),
    )
    .await
    .unwrap_or_else(|_| Err(IpcError::Io(io::Error::from(io::ErrorKind::TimedOut))))
    {
        debug!(error = %err, "failed to send welcome to launcher");
        return;
    }

    let launcher_limit = shared.max_frame_bytes.min(MAX_HANDSHAKE_FRAME_BYTES);
    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            res = tokio::time::timeout(
                shared.handshake_timeout,
                read_async_frame(&mut stream, launcher_limit, shared.handshake_timeout),
            ) => {
                match res {
                    Ok(Ok(Some(IpcMessage::OpenMainWindow { page }))) => {
                        let _ = shared.handle_open_main_window(page);
                    }
                    Ok(Ok(Some(IpcMessage::ActivateWindow { target }))) => {
                        if target != Some(WindowTarget::Popover) {
                            let _ = shared.handle_open_main_window(None);
                        }
                    }
                    Ok(Ok(Some(IpcMessage::Shutdown { .. }))) | Ok(Ok(None)) => {
                        break;
                    }
                    Ok(Ok(Some(other))) => {
                        warn!(
                            kind = other.kind_name(),
                            "closing launcher connection after disallowed ipc message"
                        );
                        break;
                    }
                    Ok(Err(err)) => {
                        debug!(error = %err, "launcher read error");
                        break;
                    }
                    Err(_) => {
                        debug!("launcher connection timed out");
                        break;
                    }
                }
            }
        }
    }
}

async fn write_async_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    msg: &IpcMessage,
    max_frame_bytes: usize,
) -> Result<(), IpcError> {
    let frame = encode_frame_with_limit(msg, max_frame_bytes)?;
    writer.write_all(&frame).await?;
    writer.flush().await?;
    Ok(())
}

async fn write_client_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    msg: &IpcMessage,
    max_frame_bytes: usize,
    client_id: u64,
    kind: &'static str,
) -> bool {
    match tokio::time::timeout(
        DEFAULT_WRITE_TIMEOUT,
        write_async_frame(writer, msg, max_frame_bytes),
    )
    .await
    {
        Ok(Ok(())) => true,
        Ok(Err(err)) => {
            debug!(client_id, kind, error = %err, "ui window write failed");
            false
        }
        Err(_) => {
            warn!(client_id, kind, "ui window write timed out");
            false
        }
    }
}

async fn read_exact_before<R: AsyncRead + Unpin>(
    reader: &mut R,
    buf: &mut [u8],
    deadline: tokio::time::Instant,
    timeout_msg: &'static str,
) -> Result<(), IpcError> {
    let mut read = 0usize;
    while read < buf.len() {
        match tokio::time::timeout_at(deadline, reader.read(&mut buf[read..])).await {
            Ok(Ok(0)) => return Err(IpcError::UnexpectedEof),
            Ok(Ok(n)) => read += n,
            Ok(Err(err)) if err.kind() == io::ErrorKind::Interrupted => continue,
            Ok(Err(err)) => return Err(IpcError::Io(err)),
            Err(_) => {
                return Err(IpcError::Io(io::Error::new(
                    io::ErrorKind::TimedOut,
                    timeout_msg,
                )));
            }
        }
    }
    Ok(())
}

async fn read_async_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
    max_frame_bytes: usize,
    frame_read_timeout: Duration,
) -> Result<Option<IpcMessage>, IpcError> {
    let mut header = [0u8; FRAME_HEADER_LEN];
    // Wait untimed for the first byte so idle connections stay open indefinitely.
    let first_read = loop {
        match reader.read(&mut header).await {
            Ok(0) => return Ok(None),
            Ok(n) => break n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(IpcError::Io(err)),
        }
    };

    let deadline = tokio::time::Instant::now() + frame_read_timeout;
    if first_read < FRAME_HEADER_LEN {
        read_exact_before(
            reader,
            &mut header[first_read..],
            deadline,
            "ipc frame header read timed out",
        )
        .await?;
    }

    let len = u32::from_be_bytes(header) as usize;
    if len == 0 {
        return Err(IpcError::EmptyFrame);
    }
    if len > max_frame_bytes {
        return Err(IpcError::FrameTooLarge {
            len,
            max: max_frame_bytes,
        });
    }

    let mut payload = Vec::with_capacity(len.min(FRAME_READ_CHUNK_BYTES));
    while payload.len() < len {
        let start = payload.len();
        let step = (len - start).min(FRAME_READ_CHUNK_BYTES);
        payload.resize(start + step, 0);
        read_exact_before(
            reader,
            &mut payload[start..],
            deadline,
            "ipc frame payload read timed out",
        )
        .await?;
    }

    Ok(Some(serde_json::from_slice(&payload)?))
}

#[cfg(test)]
mod event_delivery_tests {
    use std::sync::mpsc;

    use super::*;

    #[tokio::test]
    async fn paused_writer_preserves_results_and_control_during_log_pressure() {
        let tmp = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::sync_channel(1);
        let server = spawn_ipc_server(
            IpcServerConfig::for_data_dir(tmp.path()),
            AppState::default(),
            tx,
            None,
        )
        .unwrap();
        let mut window = server.shared.register_ui_client().unwrap();
        let result = BackendEvent::SubscriptionImportResult {
            request_id: 42,
            result: Ok("plan".into()),
        };
        for _ in 0..1024 {
            server.publish_event(BackendEvent::LogsBatch(vec![]));
        }
        server.publish_event(result.clone());
        let page = Some(Page::Proxies);
        assert_eq!(
            server.request_open_main_window(page),
            OpenMainWindowDecision::ForwardedToExisting
        );
        assert_eq!(server.shutdown_ui_clients("done", Duration::ZERO).await, 1);
        assert_eq!(
            window.ctrl_rx.try_recv().unwrap(),
            IpcMessage::OpenMainWindow { page }
        );
        assert_eq!(
            window.ctrl_rx.try_recv().unwrap(),
            IpcMessage::Shutdown {
                reason: Some("done".into())
            }
        );
        let first_result = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let event = window.event_rx.recv().await.unwrap();
                if !matches!(event, BackendEvent::LogsBatch(_)) {
                    break event;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(first_result, result);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn shutdown_skips_stalled_window_and_closes_at_frame_boundary() {
        let tmp = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::sync_channel(1);
        let (spawn, mut spawned) = tokio_mpsc::unbounded_channel();
        let server = spawn_ipc_server(
            IpcServerConfig::for_data_dir(tmp.path()),
            AppState::default(),
            tx,
            Some(Arc::new(move |page| {
                let _ = spawn.send(page);
            })),
        )
        .unwrap();
        let wait = Duration::from_secs(3);
        let connect = async || {
            let (mut peer, stream) = UnixStream::pair().unwrap();
            tokio::spawn(handle_ui_window(
                stream,
                Arc::clone(&server.shared),
                server.shutdown_tx.subscribe(),
            ));
            assert!(matches!(
                read_async_frame(&mut peer, DEFAULT_MAX_FRAME_BYTES, wait).await,
                Ok(Some(IpcMessage::Welcome { .. }))
            ));
            peer
        };
        tokio::time::timeout(wait, async {
            let mut peer = connect().await;
            server.publish_event(BackendEvent::LogsBatch(vec![meowoo_model::LogEntry {
                message: "x".repeat(1024 * 1024),
                ..Default::default()
            }]));
            let frame_len = peer.read_u32().await.unwrap() as usize;
            for i in 0..CLIENT_CONTROL_CAPACITY {
                let page = if i % 2 == 0 { Page::Dns } else { Page::Proxies };
                assert_eq!(
                    server.request_open_main_window(Some(page)),
                    OpenMainWindowDecision::ForwardedToExisting
                );
            }
            let mut healthy = connect().await;
            assert_eq!(
                server.shutdown_ui_clients("update", Duration::ZERO).await,
                1
            );
            server.publish_event(BackendEvent::ExitChecking(345));
            assert_eq!(
                read_async_frame(&mut healthy, DEFAULT_MAX_FRAME_BYTES, wait)
                    .await
                    .unwrap(),
                Some(IpcMessage::Shutdown {
                    reason: Some("update".into())
                })
            );
            assert!(
                read_async_frame(&mut healthy, DEFAULT_MAX_FRAME_BYTES, wait)
                    .await
                    .unwrap()
                    .is_none()
            );
            write_async_frame(
                &mut peer,
                &IpcMessage::OpenMainWindow {
                    page: Some(Page::Dns),
                },
                DEFAULT_MAX_FRAME_BYTES,
            )
            .await
            .unwrap();
            assert!(
                tokio::time::timeout(Duration::from_millis(50), spawned.recv())
                    .await
                    .is_err()
            );
            let mut remaining = Vec::new();
            peer.read_to_end(&mut remaining).await.unwrap();
            assert_eq!(remaining.len(), frame_len);
            while server.connected_ui_count() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        server.shutdown().await;
    }

    #[tokio::test]
    async fn reliable_overflow_revokes_new_and_deferred_commands_only_for_the_slow_window() {
        let tmp = tempfile::tempdir().unwrap();
        let (tx, rx) = mpsc::sync_channel(1);
        tx.send(UiCommand::Quit).unwrap();
        let server = spawn_ipc_server(
            IpcServerConfig::for_data_dir(tmp.path()),
            AppState::default(),
            tx,
            None,
        )
        .unwrap();
        let shared = &server.shared;
        let slow = shared.register_ui_client().unwrap();
        let pending = shared.dispatch_ui_command(slow.client_id, UiCommand::SetAllowLan(true));
        tokio::pin!(pending);
        tokio::select! {
            biased;
            _ = &mut pending => panic!("command unexpectedly completed"),
            _ = std::future::ready(()) => {}
        }
        for id in 0..WINDOW_EVENT_CAPACITY {
            server.publish_event(BackendEvent::ExitChecking(id as u64));
        }
        let mut healthy = shared.register_ui_client().unwrap();
        server.publish_event(BackendEvent::ExitChecking(999));
        assert!(slow.overflow.is_cancelled());
        assert_eq!(
            healthy.event_rx.recv().await,
            Some(BackendEvent::ExitChecking(999))
        );
        assert_eq!(rx.try_recv().unwrap(), UiCommand::Quit);
        pending.await;
        shared
            .dispatch_ui_command(slow.client_id, UiCommand::Quit)
            .await;
        assert!(rx.try_recv().is_err());
        shared
            .dispatch_ui_command(healthy.client_id, UiCommand::SetAllowLan(false))
            .await;
        assert_eq!(rx.try_recv().unwrap(), UiCommand::SetAllowLan(false));
        server.shutdown().await;
    }
}
