//! Local Unix domain socket (`ui.sock`) IPC server for the resident Meowoo backend process.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use meowoo_ipc::client::DEFAULT_HANDSHAKE_TIMEOUT;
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
use tokio::sync::{Notify, mpsc as tokio_mpsc};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::{debug, info, warn};

use super::events;

const CLIENT_CONTROL_CAPACITY: usize = 32;
const MAX_CONCURRENT_CONNECTIONS: usize = 64;
/// Upper bound on pre-handshake frames so an unauthenticated peer cannot trigger large allocations.
const MAX_HANDSHAKE_FRAME_BYTES: usize = 64 * 1024;
/// Progressive read chunk cap so a peer advertising a 16 MiB header cannot trigger upfront allocation.
const FRAME_READ_CHUNK_BYTES: usize = 64 * 1024;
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

#[derive(Default)]
struct OpenWindowTracker {
    generation: u64,
    in_flight: Option<(Instant, Option<Page>)>,
    last_forwarded: Option<(Instant, Option<Page>)>,
}

struct UiClientChannels {
    page: Page,
    ctrl_tx: tokio_mpsc::Sender<IpcMessage>,
    event_tx: events::EventSender,
    overflow: CancellationToken,
    close_after_frame: CancellationToken,
}

impl UiClientChannels {
    fn deliver(&self, client_id: u64, event: BackendEvent) -> bool {
        self.event_tx.try_send(event).unwrap_or_else(|_| {
            warn!(
                client_id,
                "disconnecting slow UI after reliable IPC event backlog overflow"
            );
            self.overflow.cancel();
            false
        })
    }

    fn is_live(&self) -> bool {
        !self.overflow.is_cancelled()
            && !self.close_after_frame.is_cancelled()
            && !self.ctrl_tx.is_closed()
    }
}

struct HubState {
    state: AppState,
    ui_clients: HashMap<u64, UiClientChannels>,
    next_client_id: u64,
    on_last_ui_disconnected: Option<Arc<dyn Fn() + Send + Sync>>,
    popover_visible: bool,
    visibility_gen: u64,
    open_window: OpenWindowTracker,
    /// When `state.toast` was raised without reaching any window; the next window shows it
    /// once (an info/success toast only within [`QUEUED_TOAST_TTL`]).
    toast_queued_at: Option<Instant>,
}

fn live_windows(
    clients: &HashMap<u64, UiClientChannels>,
) -> impl Iterator<Item = (&u64, &UiClientChannels)> {
    clients.iter().filter(|(_, client)| client.is_live())
}

impl HubState {
    fn is_live(&self, id: u64) -> bool {
        self.ui_clients
            .get(&id)
            .is_some_and(UiClientChannels::is_live)
    }
}

/// How long an info/success toast that reached no window waits for the next one (covers the
/// window the daemon spawns at launch). Warnings and errors wait until a window shows them.
const QUEUED_TOAST_TTL: Duration = Duration::from_secs(30);

/// The resident uses an async queue. Synchronous embedders keep their bounded sender.
pub enum CommandSender {
    Sync(SyncSender<UiCommand>),
    Async(tokio_mpsc::Sender<UiCommand>),
}

impl From<SyncSender<UiCommand>> for CommandSender {
    fn from(tx: SyncSender<UiCommand>) -> Self {
        Self::Sync(tx)
    }
}

impl From<tokio_mpsc::Sender<UiCommand>> for CommandSender {
    fn from(tx: tokio_mpsc::Sender<UiCommand>) -> Self {
        Self::Async(tx)
    }
}

impl CommandSender {
    fn retry_if_full(&self, cmd: UiCommand) -> Option<UiCommand> {
        match self {
            Self::Sync(tx) => match tx.try_send(cmd) {
                Err(std::sync::mpsc::TrySendError::Full(cmd)) => Some(cmd),
                _ => None,
            },
            Self::Async(tx) => match tx.try_send(cmd) {
                Err(tokio_mpsc::error::TrySendError::Full(cmd)) => Some(cmd),
                _ => None,
            },
        }
    }
}

struct SharedServer {
    launcher_welcome: OnceLock<Option<Vec<u8>>>,
    hub: Mutex<HubState>,
    restore_changed: Notify,
    windows_drained: Notify,
    backend_cmd_tx: CommandSender,
    on_open_main_window: Option<GenerationalOpenMainWindowHandler>,
    expected_uid: u32,
    config: IpcServerConfig,
    shutdown: CancellationToken,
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

impl SharedServer {
    fn register_ui_client(&self) -> Option<RegisteredUiClient> {
        let (ctrl_tx, ctrl_rx) = tokio_mpsc::channel(CLIENT_CONTROL_CAPACITY);
        let (event_tx, event_rx) = events::channel(WINDOW_EVENT_CAPACITY);
        let overflow = CancellationToken::new();
        let close_after_frame = CancellationToken::new();
        let mut hub = self.hub.lock().ok()?;
        if self.shutdown.is_cancelled() {
            return None;
        }
        let client_id = hub.next_client_id;
        hub.next_client_id = client_id.wrapping_add(1);
        let toast = hub.state.toast.take();
        let summary = &mut hub.state.traffic_accounting;
        // Skip the time zone lookup for empty startup state, and never clone stale rankings.
        let mut stale = None;
        if *summary != Default::default() {
            let now = jiff::Zoned::now();
            let offset = now.offset().seconds();
            let timestamp = now.timestamp().as_second();
            let local = timestamp.saturating_add(i64::from(offset));
            if local.div_euclid(86400) != summary.local_day_epoch() as i64
                || offset != summary.local_offset_seconds
            {
                stale = Some(std::mem::take(summary));
            }
        }
        let mut snapshot = hub.state.clone();
        if let Some(summary) = stale {
            snapshot.traffic_accounting.domain_history_enabled = summary.domain_history_enabled;
            hub.state.traffic_accounting = summary;
        }
        if let Some((started, Some(page))) = hub.open_window.in_flight.take()
            && started.elapsed() < self.config.open_spawn_inflight_ttl
        {
            snapshot.page = page;
        }
        if let (Some(at), Some(toast)) = (hub.toast_queued_at.take(), toast)
            && (matches!(toast.level, ToastLevel::Warning | ToastLevel::Error)
                || at.elapsed() < QUEUED_TOAST_TTL)
        {
            snapshot.toast = Some(toast);
        }
        hub.state.focus_app_update = false;
        hub.state.app_update_confirmed = false;
        // The writer sends `welcome_msg` before polling `ctrl_rx`/`event_rx`, so registering
        // the channels inside this critical section guarantees `Welcome` strictly precedes any
        // subsequent broadcast `Event` or control frame.
        hub.ui_clients.insert(
            client_id,
            UiClientChannels {
                page: snapshot.page,
                ctrl_tx,
                event_tx,
                overflow: overflow.clone(),
                close_after_frame: close_after_frame.clone(),
            },
        );
        Some(RegisteredUiClient {
            client_id,
            welcome_msg: IpcMessage::welcome(snapshot),
            ctrl_rx,
            event_rx,
            overflow,
            close_after_frame,
        })
    }

    // EOF and visibility commands share one ordering point, including retries after backpressure.
    async fn dispatch_window(&self, id: u64, input: Option<UiCommand>) {
        let disconnected = input.is_none();
        let mut callback = None;
        let mut generation = None;
        let mut result = {
            let Ok(mut hub) = self.hub.lock() else { return };
            let cmd = if let Some(cmd) = input {
                let Some(client) = hub.ui_clients.get_mut(&id).filter(|c| c.is_live()) else {
                    return;
                };
                if let UiCommand::WindowPage(page) = cmd {
                    client.page = page;
                    return;
                }
                cmd
            } else {
                if hub.ui_clients.remove(&id).is_none() || !hub.ui_clients.is_empty() {
                    return;
                }
                self.windows_drained.notify_waiters();
                callback = hub.on_last_ui_disconnected.clone();
                hub.state.release_transient_buffers();
                hub.open_window.last_forwarded = None;
                if !hub.state.is_taking_over_traffic() && !hub.popover_visible {
                    hub.state.clear_rates();
                }
                UiCommand::SetUiVisibility {
                    main_visible: false,
                    popover_visible: hub.popover_visible,
                }
            };
            if let UiCommand::SetUiVisibility {
                popover_visible, ..
            } = cmd
            {
                hub.popover_visible = popover_visible;
                hub.visibility_gen = hub.visibility_gen.wrapping_add(1);
                generation = Some(hub.visibility_gen);
            }
            if self.shutdown.is_cancelled() {
                return;
            }
            self.backend_cmd_tx.retry_if_full(cmd)
        };
        if let Some(callback) = callback {
            callback();
        }
        while let Some(cmd) = result {
            tokio::time::sleep(Duration::from_millis(5)).await;
            let Ok(hub) = self.hub.lock() else { return };
            if self.shutdown.is_cancelled()
                || generation.is_some_and(|g| g != hub.visibility_gen)
                || (!disconnected && !hub.is_live(id))
            {
                return;
            }
            result = self.backend_cmd_tx.retry_if_full(cmd);
        }
    }

    fn handle_open_main_window(
        &self,
        page: Option<Page>,
        source: Option<u64>,
    ) -> OpenMainWindowDecision {
        use OpenMainWindowDecision::*;
        let Ok(mut hub) = self.hub.lock() else {
            return Deduplicated;
        };
        if self.shutdown.is_cancelled() || source.is_some_and(|id| !hub.is_live(id)) {
            return Deduplicated;
        }
        let now = Instant::now();
        let HubState {
            open_window: open,
            ui_clients,
            ..
        } = &mut *hub;
        let duplicate = open.last_forwarded.is_some_and(|(at, last_page)| {
            now.saturating_duration_since(at) < self.config.open_dedup_window
                && (page.is_none() || page == last_page)
        });
        let mut delivered = false;
        for (client_id, ch) in live_windows(ui_clients) {
            open.in_flight = None;
            if duplicate {
                return Deduplicated;
            }
            match ch.ctrl_tx.try_send(IpcMessage::OpenMainWindow { page }) {
                Ok(()) => delivered = true,
                Err(tokio_mpsc::error::TrySendError::Full(_)) => warn!(
                    client_id,
                    "dropping OpenMainWindow: UI window control channel is full"
                ),
                Err(tokio_mpsc::error::TrySendError::Closed(_)) => {}
            }
        }
        if delivered {
            open.last_forwarded = Some((now, page));
            return ForwardedToExisting;
        }
        if let Some((started, pending)) = &mut open.in_flight
            && now.saturating_duration_since(*started) < self.config.open_spawn_inflight_ttl
        {
            *pending = page.or(*pending);
            return Deduplicated;
        }
        let generation = open.generation.wrapping_add(1).max(1);
        open.generation = generation;
        open.in_flight = Some((now, page));
        drop(hub);
        if let Some(handler) = &self.on_open_main_window {
            handler(page, generation);
        }
        Spawned
    }
}

#[derive(Clone)]
struct SocketCleanupGuard {
    path: Arc<Path>,
    identity: (u64, u64),
    cleaned_up: Arc<AtomicBool>,
}

impl SocketCleanupGuard {
    fn cleanup_once(&self) {
        if !self.cleaned_up.swap(true, Ordering::AcqRel) {
            let _ = super::remove_same_socket(&self.path, self.identity);
        }
    }
}

impl Drop for SocketCleanupGuard {
    fn drop(&mut self) {
        self.cleanup_once();
    }
}

pub struct TrafficChange {
    pub was_taking_over: bool,
    pub show_menu_bar_rates: bool,
    pub taking_over: bool,
    pub up: u64,
    pub down: u64,
}

/// Control handle for a running `ui.sock` IPC server.
pub struct IpcServerHandle {
    socket: SocketCleanupGuard,
    shared: Arc<SharedServer>,
    accept_task: Mutex<Option<AbortOnDropHandle<()>>>,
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
        let _ = self.publish_with_traffic(event);
    }

    /// Capture both sides of the event under one lock, including any background rate reset.
    pub fn publish_with_traffic(&self, mut event: BackendEvent) -> Option<TrafficChange> {
        let mut hub = self.shared.hub.lock().ok()?;
        // Before the first window, generation zero still needs a complete Welcome snapshot.
        let window_closed = hub.ui_clients.is_empty() && hub.visibility_gen != 0;
        if window_closed {
            match &mut event {
                BackendEvent::Connections(_)
                | BackendEvent::LogsBatch(_)
                | BackendEvent::DnsResults(_)
                | BackendEvent::DnsQueryAnswer(_)
                | BackendEvent::RuleProviders(_) => return None,
                BackendEvent::Statistics(stats) => stats.proxies.clear(),
                _ => {}
            }
        }
        let was_taking_over = hub.state.is_taking_over_traffic();
        let background_tick = window_closed && matches!(event, BackendEvent::Traffic(_));
        let is_toast = matches!(event, BackendEvent::Toast(_));
        let restored = matches!(
            event,
            BackendEvent::UpdateRestore(state) if state != UpdateRestore::Restoring
        );
        // Registration and all state readers share the hub lock. Keep the original for the snapshot.
        let mut delivered = false;
        for (&id, client) in live_windows(&hub.ui_clients) {
            delivered |= client.deliver(id, event.clone());
        }
        hub.state.apply_event(event);
        if restored {
            self.shared.restore_changed.notify_waiters();
        }
        let now_taking_over = hub.state.is_taking_over_traffic();
        if (was_taking_over || background_tick)
            && !now_taking_over
            && hub.ui_clients.is_empty()
            && !hub.popover_visible
        {
            hub.state.clear_rates();
        }
        if is_toast {
            hub.toast_queued_at = (!delivered).then(Instant::now);
            if delivered {
                hub.state.toast = None;
            }
        }
        Some(TrafficChange {
            was_taking_over,
            show_menu_bar_rates: hub.state.settings.show_menu_bar_rates,
            taking_over: now_taking_over,
            up: hub.state.current_up_bps,
            down: hub.state.current_down_bps,
        })
    }

    /// Only for quick read-only projections. Do not call back into the server under this lock.
    pub fn read_state<T>(&self, project: impl FnOnce(&AppState) -> T) -> Option<T> {
        self.shared.hub.lock().ok().map(|hub| project(&hub.state))
    }

    /// Returns a clone of the server's latest in-memory [`AppState`] snapshot.
    #[must_use]
    pub fn state_snapshot(&self) -> AppState {
        self.read_state(Clone::clone).unwrap_or_default()
    }

    /// Returns `(is_taking_over_traffic, current_up_bps, current_down_bps)` without cloning
    /// the full [`AppState`] snapshot (used on the 1Hz tray traffic pump hot path).
    #[must_use]
    pub fn tray_traffic_snapshot(&self) -> (bool, u64, u64) {
        self.read_state(|state| {
            (
                state.is_taking_over_traffic(),
                state.current_up_bps,
                state.current_down_bps,
            )
        })
        .unwrap_or_default()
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
        self.read_state(meowoo_tray::TrayMenuSnapshot::from_app)
    }

    /// Returns the number of currently connected `UiWindow` clients.
    #[must_use]
    pub fn connected_ui_count(&self) -> usize {
        self.shared.hub.lock().map_or(0, |hub| hub.ui_clients.len())
    }

    pub fn confirm_app_update(&self) {
        if let Ok(mut hub) = self.shared.hub.lock() {
            hub.state.app_update_confirmed = true;
        }
    }

    #[must_use]
    pub fn update_window_page(&self) -> Option<Page> {
        let hub = self.shared.hub.lock().ok()?;
        live_windows(&hub.ui_clients)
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
        self.shared.handle_open_main_window(page, None)
    }

    /// Releases an in-flight `OpenMainWindow` spawn gate unconditionally (e.g. on handoff resume).
    pub fn cancel_pending_open(&self) {
        self.cancel_open(None);
    }

    /// Releases an in-flight `OpenMainWindow` spawn gate only if it still matches `generation`.
    pub fn cancel_pending_open_generation(&self, generation: u64) -> bool {
        self.cancel_open(Some(generation))
    }

    fn cancel_open(&self, generation: Option<u64>) -> bool {
        self.shared.hub.lock().is_ok_and(|mut hub| {
            let open = &mut hub.open_window;
            generation.is_none_or(|id| id == open.generation) && open.in_flight.take().is_some()
        })
    }

    /// Registers a callback invoked whenever the last connected `UiWindow` disconnects and
    /// transient traffic rates are cleared in the authoritative snapshot.
    pub fn set_on_last_ui_disconnected(&self, cb: Arc<dyn Fn() + Send + Sync>) {
        let Ok(mut hub) = self.shared.hub.lock() else {
            return;
        };
        let _old = hub.on_last_ui_disconnected.replace(cb);
        drop(hub);
    }

    /// Broadcasts `IpcMessage::Shutdown { reason }` to all currently connected `UiWindow` clients
    /// and waits (bounded by `wait_timeout`) until every window client has disconnected.
    ///
    /// Returns the number of windows that accepted the shutdown frame into their control queue.
    /// Used before replacing `Meowoo.app` during self-update so no active `meowoo-window` holds
    /// open handles inside the bundle being swapped.
    pub async fn shutdown_ui_clients(&self, reason: &str, wait_timeout: Duration) -> usize {
        let mut notified = 0;
        let mut blocked = Vec::new();
        let frame = || IpcMessage::Shutdown {
            reason: Some(reason.to_owned()),
        };
        if let Ok(hub) = self.shared.hub.lock() {
            for (_, client) in live_windows(&hub.ui_clients) {
                if let Ok(slot) = client.ctrl_tx.try_reserve() {
                    slot.send(frame());
                    notified += 1;
                } else {
                    blocked.push((client.ctrl_tx.clone(), client.close_after_frame.clone()));
                }
            }
        }
        if notified == 0 && blocked.is_empty() {
            return 0;
        }
        // All blocked control queues share one grace period. Healthy windows already have their frame.
        let deadline = tokio::time::Instant::now() + SHUTDOWN_WRITE_TIMEOUT;
        for (sender, closing) in blocked {
            if let Ok(Ok(slot)) = tokio::time::timeout_at(deadline, sender.reserve()).await {
                slot.send(frame());
                notified += 1;
            } else {
                closing.cancel();
            }
        }
        let _ = timeout(wait_timeout, async {
            loop {
                let drained = self.shared.windows_drained.notified();
                if self.connected_ui_count() == 0 {
                    break;
                }
                drained.await;
            }
        })
        .await;
        notified
    }

    /// Stops accepting new connections, closes active clients, and removes the socket file.
    pub async fn shutdown(&self) {
        self.shared.shutdown.cancel();
        let task = self
            .accept_task
            .lock()
            .ok()
            .and_then(|mut task| task.take());
        if let Some(mut handle) = task
            && timeout(Duration::from_secs(2), &mut handle).await.is_err()
        {
            handle.abort();
            let _ = handle.await;
        }
        self.socket.cleanup_once();
    }
}

impl Drop for IpcServerHandle {
    fn drop(&mut self) {
        self.shared.shutdown.cancel();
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
    backend_cmd_tx: impl Into<CommandSender>,
    on_open_main_window: Option<OpenMainWindowHandler>,
) -> Result<IpcServerHandle, IpcServerError> {
    let wrapped = on_open_main_window
        .map(|handler| Arc::new(move |page, _| handler(page)) as GenerationalOpenMainWindowHandler);
    spawn_ipc_server_with_open_generation(config, initial_state, backend_cmd_tx, wrapped)
}

/// Variant of [`spawn_ipc_server`] whose spawn callback receives the monotonic generation token
/// for [`IpcServerHandle::cancel_pending_open_generation`].
pub fn spawn_ipc_server_with_open_generation(
    config: IpcServerConfig,
    initial_state: AppState,
    backend_cmd_tx: impl Into<CommandSender>,
    on_open_main_window: Option<GenerationalOpenMainWindowHandler>,
) -> Result<IpcServerHandle, IpcServerError> {
    let (listener, socket) = bind_private_socket(&config.socket_path)?;
    let expected_uid = config.expected_uid.unwrap_or_else(|| geteuid().as_raw());

    let shared = Arc::new(SharedServer {
        launcher_welcome: OnceLock::new(),
        hub: Mutex::new(HubState {
            state: initial_state,
            ui_clients: HashMap::new(),
            next_client_id: 1,
            on_last_ui_disconnected: None,
            popover_visible: false,
            visibility_gen: 0,
            open_window: OpenWindowTracker::default(),
            toast_queued_at: None,
        }),
        restore_changed: Notify::new(),
        windows_drained: Notify::new(),
        backend_cmd_tx: backend_cmd_tx.into(),
        on_open_main_window,
        expected_uid,
        config,
        shutdown: CancellationToken::new(),
        rejected_peer_count: AtomicUsize::new(0),
    });

    let accept_task = tokio::spawn(run_accept_loop(
        listener,
        socket.clone(),
        Arc::clone(&shared),
    ));

    info!(
        socket = %socket.path.display(),
        expected_uid,
        "meowoo ui.sock ipc server listening"
    );

    Ok(IpcServerHandle {
        socket,
        shared,
        accept_task: Mutex::new(Some(AbortOnDropHandle::new(accept_task))),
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
    if let Some(parent) = socket_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let owned_identity = |meta| {
        super::owned_socket(&meta)
            .ok_or_else(|| IpcServerError::InvalidSocketPath(socket_path.into()))
    };
    if let Some(meta) = crate::private_file::metadata_if_present(socket_path)? {
        let identity = owned_identity(meta)?;
        match std::os::unix::net::UnixStream::connect(socket_path) {
            Ok(_) => return Err(IpcServerError::SocketAlreadyInUse(socket_path.into())),
            Err(err) if err.kind() == io::ErrorKind::ConnectionRefused => {
                super::remove_same_socket(socket_path, identity)?
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    let listener = UnixListener::bind(socket_path)?;
    let socket = SocketCleanupGuard {
        path: Arc::from(socket_path),
        identity: owned_identity(fs::symlink_metadata(socket_path)?)?,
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
) {
    let mut client_tasks = JoinSet::new();

    loop {
        let accepted = tokio::select! {
            biased;
            _ = shared.shutdown.cancelled() => break,
            _ = client_tasks.join_next(), if !client_tasks.is_empty() => continue,
            accepted = listener.accept() => accepted,
        };
        let (stream, _) = match accepted {
            Ok(pair) => pair,
            Err(err) => {
                warn!(error = %err, "ui.sock accept error");
                tokio::time::sleep(Duration::from_millis(25)).await;
                continue;
            }
        };
        let peer_uid = stream.peer_cred().ok().map(|cred| cred.uid());
        if peer_uid != Some(shared.expected_uid) {
            shared.rejected_peer_count.fetch_add(1, Ordering::Relaxed);
            warn!(
                ?peer_uid,
                expected_uid = shared.expected_uid,
                "rejected unauthorized ui.sock peer"
            );
            continue;
        }
        if client_tasks.len() >= MAX_CONCURRENT_CONNECTIONS
            && client_tasks.try_join_next().is_none()
        {
            warn!(
                limit = MAX_CONCURRENT_CONNECTIONS,
                "rejecting ui.sock connection: max concurrent limit reached"
            );
            continue;
        }
        client_tasks.spawn(handle_connection(stream, Arc::clone(&shared)));
    }

    let drain = async { while client_tasks.join_next().await.is_some() {} };
    if timeout(SHUTDOWN_DRAIN_TIMEOUT, drain).await.is_err() {
        client_tasks.shutdown().await;
    }
}

impl SharedServer {
    async fn read_control(&self, stream: &mut (impl AsyncRead + Unpin)) -> Option<IpcMessage> {
        let limit = self.config.max_frame_bytes.min(MAX_HANDSHAKE_FRAME_BYTES);
        let wait = self.config.handshake_timeout;
        let read = read_async_frame(stream, limit, wait);
        let result = tokio::select! {
            biased;
            _ = self.shutdown.cancelled() => return None,
            result = timeout(wait, read) => result,
        };
        match result {
            Ok(Ok(frame)) => return frame,
            Ok(Err(err)) => warn!(error = %err, "ipc control read failed"),
            Err(_) => warn!("ipc control read timed out"),
        }
        None
    }

    async fn send(
        &self,
        writer: &mut (impl AsyncWrite + Unpin),
        msg: IpcMessage,
        wait: Duration,
    ) -> bool {
        let kind = msg.kind_name();
        let write = write_async_frame(writer, msg, self.config.max_frame_bytes);
        sent(kind, wait, write).await
    }

    fn launcher_frame(&self) -> Option<&[u8]> {
        self.launcher_welcome
            .get_or_init(|| {
                let welcome = IpcMessage::welcome(AppState::default());
                encode_frame_with_limit(&welcome, self.config.max_frame_bytes)
                    .inspect_err(|err| debug!(error = %err, "launcher welcome encoding failed"))
                    .ok()
            })
            .as_deref()
    }
}

async fn sent<E: std::fmt::Display>(
    kind: &str,
    wait: Duration,
    write: impl Future<Output = Result<(), E>>,
) -> bool {
    match timeout(wait, write).await {
        Ok(Ok(())) => return true,
        Ok(Err(err)) => debug!(kind, error = %err, "ipc write failed"),
        Err(_) => warn!(kind, "ipc write timed out"),
    }
    false
}

async fn handle_connection(mut stream: UnixStream, shared: Arc<SharedServer>) {
    let Some(hello) = shared.read_control(&mut stream).await else {
        return;
    };
    match validate_hello(&hello) {
        Ok(ClientRole::UiWindow) => handle_ui_window(stream, shared).await,
        Ok(ClientRole::Launcher) => {
            if !shared.shutdown.is_cancelled()
                && let Some(frame) = shared.launcher_frame()
                && sent(
                    "welcome",
                    shared.config.handshake_timeout,
                    stream.write_all(frame),
                )
                .await
            {
                shared.read_peer(&mut stream, None).await;
            }
        }
        Err(err) => {
            warn!(error = %err, "rejected ipc handshake");
            let reject = IpcMessage::Shutdown {
                reason: Some(err.to_string()),
            };
            shared
                .send(&mut stream, reject, SHUTDOWN_WRITE_TIMEOUT)
                .await;
        }
    }
}

async fn handle_ui_window(mut stream: UnixStream, shared: Arc<SharedServer>) {
    let changed = shared.restore_changed.notified();
    let restoring = shared
        .hub
        .lock()
        .is_ok_and(|hub| hub.state.update_restore == UpdateRestore::Restoring);
    if restoring {
        let grace = Duration::from_millis(200).min(shared.config.handshake_timeout / 2);
        tokio::select! {
            _ = shared.shutdown.cancelled() => return,
            _ = timeout(grace, changed) => {}
        }
    }
    let Some(mut window) = shared.register_ui_client() else {
        return;
    };
    let id = window.client_id;
    debug!(client_id = id, "ui window connected to ui.sock");
    {
        let (mut reader, mut writer) = stream.split();
        let closing = &window.close_after_frame;
        let server = &shared;
        let outgoing = async move {
            let mut next = Some(window.welcome_msg);
            while let Some(msg) = next {
                let last = matches!(msg, IpcMessage::Shutdown { .. });
                if !server.send(&mut writer, msg, DEFAULT_WRITE_TIMEOUT).await || last {
                    break;
                }
                // Graceful close is observed only between complete frames.
                next = tokio::select! {
                    biased;
                    _ = server.shutdown.cancelled() => Some(IpcMessage::Shutdown {
                        reason: Some("server shutting down".into()),
                    }),
                    _ = closing.cancelled() => break,
                    ctrl = window.ctrl_rx.recv() => ctrl,
                    event = window.event_rx.recv() => event.map(|event| IpcMessage::Event { event }),
                };
            }
        };
        tokio::pin!(outgoing);
        let duplex = async {
            tokio::select! {
                _ = &mut outgoing => {}
                _ = closing.run_until_cancelled(shared.read_peer(&mut reader, Some(id))) => {
                    if closing.is_cancelled() {
                        outgoing.as_mut().await;
                    }
                }
            }
        };
        tokio::select! {
            biased;
            _ = shared.shutdown.cancelled() => {
                let _ = timeout(SHUTDOWN_WRITE_TIMEOUT, outgoing).await;
            }
            _ = window.overflow.cancelled() => {}
            _ = duplex => {}
        }
    }
    drop(stream);
    shared.dispatch_window(id, None).await;
}

impl SharedServer {
    async fn read_peer(&self, reader: &mut (impl AsyncRead + Unpin), window: Option<u64>) {
        use IpcMessage::*;
        let cfg = &self.config;
        loop {
            let frame = if let Some(client_id) = window {
                read_async_frame(reader, cfg.max_frame_bytes, cfg.frame_read_timeout)
                    .await
                    .inspect_err(|err| debug!(client_id, error = %err, "ui window read terminated"))
                    .ok()
                    .flatten()
            } else {
                self.read_control(reader).await
            };
            let Some(frame) = frame else { return };
            let page = match frame {
                Shutdown { .. } => return,
                OpenMainWindow { page } => page,
                ActivateWindow {
                    target: Some(WindowTarget::Popover),
                } => continue,
                ActivateWindow { .. } => None,
                Command { command } if let Some(id) = window => {
                    self.dispatch_window(id, Some(*command)).await;
                    continue;
                }
                other => {
                    warn!(?window, kind = other.kind_name(), "disallowed ipc message");
                    if window.is_none() {
                        return;
                    }
                    continue;
                }
            };
            self.handle_open_main_window(page, window);
        }
    }
}

async fn write_async_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    msg: IpcMessage,
    max_frame_bytes: usize,
) -> Result<(), IpcError> {
    let frame = encode_frame_with_limit(&msg, max_frame_bytes)?;
    drop(msg);
    writer.write_all(&frame).await?;
    writer.flush().await?;
    Ok(())
}

async fn read_async_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
    max_frame_bytes: usize,
    frame_read_timeout: Duration,
) -> Result<Option<IpcMessage>, IpcError> {
    let mut header = [0; FRAME_HEADER_LEN];
    // Idle windows have no deadline. Once a frame starts, header and payload share one.
    let first = loop {
        match reader.read(&mut header).await {
            Ok(0) => return Ok(None),
            Ok(n) => break n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err.into()),
        }
    };
    let mut message = "ipc frame header read timed out";
    let payload = timeout(frame_read_timeout, async {
        reader
            .read_exact(&mut header[first..])
            .await
            .map_err(|err| match err.kind() {
                io::ErrorKind::UnexpectedEof => IpcError::UnexpectedEof,
                _ => IpcError::Io(err),
            })?;
        let len = meowoo_ipc::framing::payload_len(header, max_frame_bytes)?;
        message = "ipc frame payload read timed out";
        let mut body = reader.take(len as u64);
        let mut bytes = Vec::with_capacity(len.min(FRAME_READ_CHUNK_BYTES));
        while body.limit() > 0 {
            match body.read_buf(&mut bytes).await {
                Ok(0) => return Err(IpcError::UnexpectedEof),
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err.into()),
            }
        }
        Ok(bytes)
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, message))??;
    Ok(Some(serde_json::from_slice(&payload)?))
}

#[cfg(test)]
mod event_delivery_tests {
    use std::sync::mpsc;

    use super::*;

    #[tokio::test]
    async fn one_shot_broadcast_reaches_every_live_window_and_only_queues_without_a_recipient() {
        use meowoo_model::ToastNotice;
        let tmp = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::sync_channel(1);
        let server = spawn_ipc_server(
            IpcServerConfig::for_data_dir(tmp.path()),
            AppState::default(),
            tx,
            None,
        )
        .unwrap();
        let mut first = server.shared.register_ui_client().unwrap();
        let mut last = server.shared.register_ui_client().unwrap();
        let closing = server.shared.register_ui_client().unwrap();
        closing.close_after_frame.cancel();
        let notice = ToastNotice::new(ToastLevel::Warning, "delivery", None, None);
        let event = BackendEvent::Toast(notice.clone());
        server.publish_event(event.clone());
        for window in [&mut first, &mut last] {
            let result = timeout(Duration::from_secs(2), window.event_rx.recv())
                .await
                .unwrap();
            assert_eq!(result.as_deref(), Some(&event));
        }
        assert!(server.state_snapshot().toast.is_none());
        first.overflow.cancel();
        last.close_after_frame.cancel();
        server.publish_event(event);
        assert_eq!(server.state_snapshot().toast.as_ref(), Some(&notice));
        let next = server.shared.register_ui_client().unwrap();
        assert!(
            matches!(next.welcome_msg,IpcMessage::Welcome{state,..} if state.toast==Some(notice))
        );
        assert!(server.state_snapshot().toast.is_none());
        server.shutdown().await;
    }

    #[tokio::test]
    async fn connection_limit_releases_capacity_after_a_window_exits() {
        let tmp = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::sync_channel(1);
        let server = spawn_ipc_server(
            IpcServerConfig::for_data_dir(tmp.path()),
            AppState::default(),
            tx,
            None,
        )
        .unwrap();
        let wait = Duration::from_secs(5);
        let connect = async || {
            let mut socket = UnixStream::connect(server.socket_path()).await.unwrap();
            write_async_frame(
                &mut socket,
                IpcMessage::hello(ClientRole::UiWindow),
                DEFAULT_MAX_FRAME_BYTES,
            )
            .await
            .unwrap();
            assert!(matches!(
                read_async_frame(&mut socket, DEFAULT_MAX_FRAME_BYTES, wait).await,
                Ok(Some(IpcMessage::Welcome { .. }))
            ));
            socket
        };
        timeout(wait, async {
            let mut peers = Vec::new();
            for _ in 0..MAX_CONCURRENT_CONNECTIONS {
                peers.push(connect().await);
            }
            assert_eq!(server.connected_ui_count(), MAX_CONCURRENT_CONNECTIONS);
            let mut extra = UnixStream::connect(server.socket_path()).await.unwrap();
            assert_eq!(extra.read(&mut [0]).await.unwrap(), 0);
            peers.pop();
            while server.connected_ui_count() == MAX_CONCURRENT_CONNECTIONS {
                tokio::task::yield_now().await;
            }
            peers.push(connect().await);
            assert_eq!(server.connected_ui_count(), MAX_CONCURRENT_CONNECTIONS);
        })
        .await
        .unwrap();
        server.shutdown().await;
    }

    #[tokio::test]
    async fn revoked_peers_cannot_activate_other_windows_or_restart_after_shutdown() {
        let tmp = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::sync_channel(1);
        let server = spawn_ipc_server(
            IpcServerConfig::for_data_dir(tmp.path()),
            AppState::default(),
            tx,
            None,
        )
        .unwrap();
        let revoked = server.shared.register_ui_client().unwrap();
        let mut live = server.shared.register_ui_client().unwrap();
        revoked.overflow.cancel();
        let page = Some(Page::Settings);
        assert_eq!(
            server
                .shared
                .handle_open_main_window(page, Some(revoked.client_id)),
            OpenMainWindowDecision::Deduplicated
        );
        assert!(live.ctrl_rx.try_recv().is_err());
        assert_eq!(
            server.request_open_main_window(page),
            OpenMainWindowDecision::ForwardedToExisting
        );
        assert_eq!(
            live.ctrl_rx.try_recv().unwrap(),
            IpcMessage::OpenMainWindow { page }
        );
        server.shutdown().await;
        assert!(server.shared.register_ui_client().is_none());
        assert_eq!(
            server.request_open_main_window(Some(Page::Rules)),
            OpenMainWindowDecision::Deduplicated
        );
        assert!(live.ctrl_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn async_commands_retry_without_holding_the_hub_and_stop_after_disconnect() {
        let tmp = tempfile::tempdir().unwrap();
        let (tx, mut rx) = tokio_mpsc::channel(1);
        let server = spawn_ipc_server(
            IpcServerConfig::for_data_dir(tmp.path()),
            AppState::default(),
            tx,
            None,
        )
        .unwrap();
        let shared = &server.shared;
        let window = shared.register_ui_client().unwrap();
        let id = window.client_id;
        let other = shared.register_ui_client().unwrap();
        let send = |cmd| shared.dispatch_window(id, Some(cmd));
        send(UiCommand::ReloadConfig).await;
        for live in [true, false] {
            let pending = send(UiCommand::CheckAppUpdate);
            tokio::pin!(pending);
            tokio::select! {
                biased;
                _ = &mut pending => panic!("full queue must suspend the sender"),
                _ = std::future::ready(()) => {}
            }
            assert!(shared.hub.try_lock().unwrap().is_live(id));
            if !live {
                shared.dispatch_window(id, None).await;
            }
            assert_eq!(
                rx.try_recv().unwrap(),
                if live {
                    UiCommand::ReloadConfig
                } else {
                    UiCommand::CheckAppUpdate
                }
            );
            timeout(Duration::from_secs(1), pending).await.unwrap();
            assert_eq!(rx.len(), usize::from(live));
        }
        assert!(rx.try_recv().is_err());
        drop(rx);
        timeout(
            Duration::from_secs(1),
            shared.dispatch_window(other.client_id, Some(UiCommand::Quit)),
        )
        .await
        .unwrap();
        server.shutdown().await;
    }

    #[tokio::test]
    async fn last_window_notifies_after_cache_release_before_retry_and_new_visibility_wins() {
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
        let window = shared.register_ui_client().unwrap();
        server.publish_event(BackendEvent::LogsBatch(vec![Default::default()]));
        let observer = Arc::downgrade(shared);
        let (events, seen) = mpsc::channel();
        server.set_on_last_ui_disconnected(Arc::new(move || {
            let shared = observer.upgrade().unwrap();
            let hub = shared.hub.try_lock().unwrap();
            events
                .send((hub.ui_clients.len(), hub.state.logs.len()))
                .unwrap();
        }));
        let drained = shared.windows_drained.notified();
        let disconnect = shared.dispatch_window(window.client_id, None);
        tokio::pin!(disconnect);
        tokio::select! {
            biased;
            _ = &mut disconnect => panic!("the hidden command must still be waiting"),
            _ = std::future::ready(()) => {}
        }
        assert_eq!(seen.try_recv().unwrap(), (0, 0));
        timeout(Duration::from_secs(1), drained).await.unwrap();
        let next = shared.register_ui_client().unwrap();
        assert_eq!(rx.try_recv().unwrap(), UiCommand::Quit);
        let show = UiCommand::SetUiVisibility {
            main_visible: true,
            popover_visible: true,
        };
        shared
            .dispatch_window(next.client_id, Some(show.clone()))
            .await;
        assert_eq!(rx.try_recv().unwrap(), show);
        timeout(Duration::from_secs(1), disconnect).await.unwrap();
        assert!(rx.try_recv().is_err());
        assert!(seen.try_recv().is_err());
        server.shutdown().await;
    }

    #[tokio::test]
    async fn blocked_command_does_not_stall_window_output_or_escape_after_shutdown() {
        let tmp = tempfile::tempdir().unwrap();
        let (tx, commands) = mpsc::sync_channel(1);
        tx.send(UiCommand::Quit).unwrap();
        let server = spawn_ipc_server(
            IpcServerConfig::for_data_dir(tmp.path()),
            AppState::default(),
            tx,
            None,
        )
        .unwrap();
        let wait = Duration::from_secs(3);
        let max = DEFAULT_MAX_FRAME_BYTES;
        let (mut peer, stream) = UnixStream::pair().unwrap();
        let task = tokio::spawn(handle_ui_window(stream, Arc::clone(&server.shared)));
        timeout(wait, async {
            assert!(matches!(
                read_async_frame(&mut peer, max, wait).await,
                Ok(Some(IpcMessage::Welcome { .. }))
            ));
            let command = UiCommand::SetUiVisibility {
                main_visible: true,
                popover_visible: false,
            };
            write_async_frame(&mut peer, IpcMessage::command(command), max)
                .await
                .unwrap();
            while server.shared.hub.lock().unwrap().visibility_gen == 0 {
                tokio::task::yield_now().await;
            }
            let page = Some(Page::Proxies);
            assert_eq!(
                server.request_open_main_window(page),
                OpenMainWindowDecision::ForwardedToExisting
            );
            let event = BackendEvent::ExitChecking(324);
            server.publish_event(event.clone());
            for msg in [
                IpcMessage::OpenMainWindow { page },
                IpcMessage::event(event),
            ] {
                assert_eq!(
                    read_async_frame(&mut peer, max, wait).await.unwrap(),
                    Some(msg)
                );
            }
            server.shutdown().await;
            assert!(matches!(
                read_async_frame(&mut peer, max, wait).await,
                Ok(Some(IpcMessage::Shutdown { .. }))
            ));
            task.await.unwrap();
            assert_eq!(commands.try_recv().unwrap(), UiCommand::Quit);
            assert!(commands.try_recv().is_err());
            assert_eq!(server.connected_ui_count(), 0);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn fragmented_large_frame_preserves_following_bytes_and_eof() {
        let first = IpcMessage::Shutdown {
            reason: Some("x".repeat(FRAME_READ_CHUNK_BYTES * 3)),
        };
        let next = IpcMessage::hello(ClientRole::Launcher);
        let mut data = meowoo_ipc::encode_frame(&first).unwrap();
        data.extend(meowoo_ipc::encode_frame(&next).unwrap());
        let (mut sender, mut receiver) = tokio::io::duplex(1024);
        let write = async move {
            for bytes in data.chunks(997) {
                sender.write_all(bytes).await.unwrap();
            }
        };
        let read = async {
            for expected in [Some(first), Some(next), None] {
                assert_eq!(
                    read_async_frame(&mut receiver, DEFAULT_MAX_FRAME_BYTES, Duration::MAX)
                        .await
                        .unwrap(),
                    expected
                );
            }
        };
        tokio::join!(read, write);
        for mut short in [&[0u8][..], &[0, 0, 0, 9, b'{'][..]] {
            assert!(matches!(
                read_async_frame(&mut short, 32, Duration::MAX).await,
                Err(IpcError::UnexpectedEof)
            ));
        }
    }

    #[tokio::test]
    async fn shutdown_sends_immediately_and_stalled_queues_share_one_grace_period() {
        let tmp = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::sync_channel(1);
        let server = spawn_ipc_server(
            IpcServerConfig::for_data_dir(tmp.path()),
            AppState::default(),
            tx,
            None,
        )
        .unwrap();
        let slow: Vec<_> = (0..8)
            .map(|_| server.shared.register_ui_client().unwrap())
            .collect();
        for client in server.shared.hub.lock().unwrap().ui_clients.values() {
            for _ in 0..CLIENT_CONTROL_CAPACITY {
                client
                    .ctrl_tx
                    .try_send(IpcMessage::OpenMainWindow { page: None })
                    .unwrap();
            }
        }
        let mut fast = server.shared.register_ui_client().unwrap();
        let shutdown = server.shutdown_ui_clients("update", Duration::ZERO);
        tokio::pin!(shutdown);
        tokio::select! {
            biased;
            _ = &mut shutdown => panic!("stalled queues need their grace period"),
            _ = std::future::ready(()) => {}
        }
        assert_eq!(
            fast.ctrl_rx.try_recv().unwrap(),
            IpcMessage::Shutdown {
                reason: Some("update".into())
            }
        );
        assert!(slow.iter().all(|c| !c.close_after_frame.is_cancelled()));
        assert_eq!(
            timeout(SHUTDOWN_WRITE_TIMEOUT * 3, shutdown).await.unwrap(),
            1
        );
        assert!(slow.iter().all(|c| c.close_after_frame.is_cancelled()));
        server.shutdown().await;
    }

    #[tokio::test]
    async fn window_shutdown_handles_unbounded_wait_without_polling_or_overflow() {
        let temp = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::sync_channel(1);
        let server = spawn_ipc_server(
            IpcServerConfig::for_data_dir(temp.path()),
            AppState::default(),
            tx,
            None,
        )
        .unwrap();
        let mut client = server.shared.register_ui_client().unwrap();
        let disconnect = async {
            assert!(matches!(
                client.ctrl_rx.recv().await,
                Some(IpcMessage::Shutdown { .. })
            ));
            server.shared.dispatch_window(client.client_id, None).await;
        };
        let (closed, ()) = tokio::join!(
            timeout(
                Duration::from_secs(2),
                server.shutdown_ui_clients("test", Duration::MAX)
            ),
            disconnect
        );
        assert_eq!(closed.unwrap(), 1);
        assert_eq!(server.connected_ui_count(), 0);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn control_frames_observe_one_deadline_and_never_accept_an_oversized_header() {
        let tmp = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::sync_channel(1);
        let mut config = IpcServerConfig::for_data_dir(tmp.path());
        config.handshake_timeout = Duration::from_millis(60);
        let server = spawn_ipc_server(config, AppState::default(), tx, None).unwrap();
        let (mut peer, mut stream) = UnixStream::pair().unwrap();
        let deadline = Duration::from_secs(1);
        assert_eq!(
            timeout(deadline, server.shared.read_control(&mut stream))
                .await
                .unwrap(),
            None
        );
        peer.write_u32(MAX_HANDSHAKE_FRAME_BYTES as u32 + 1)
            .await
            .unwrap();
        assert_eq!(
            timeout(deadline, server.shared.read_control(&mut stream))
                .await
                .unwrap(),
            None
        );
        let (mut peer, mut stream) = UnixStream::pair().unwrap();
        peer.write_u32(8).await.unwrap();
        peer.write_u8(b'{').await.unwrap();
        assert_eq!(
            timeout(deadline, server.shared.read_control(&mut stream))
                .await
                .unwrap(),
            None
        );
        server.shutdown().await;
    }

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
        let first_result = timeout(Duration::from_secs(2), async {
            loop {
                let event = window.event_rx.recv().await.unwrap();
                if !matches!(*event, BackendEvent::LogsBatch(_)) {
                    break *event;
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
            tokio::spawn(handle_ui_window(stream, Arc::clone(&server.shared)));
            assert!(matches!(
                read_async_frame(&mut peer, DEFAULT_MAX_FRAME_BYTES, wait).await,
                Ok(Some(IpcMessage::Welcome { .. }))
            ));
            peer
        };
        timeout(wait, async {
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
                IpcMessage::OpenMainWindow {
                    page: Some(Page::Dns),
                },
                DEFAULT_MAX_FRAME_BYTES,
            )
            .await
            .unwrap();
            assert!(
                timeout(Duration::from_millis(50), spawned.recv())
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
        let pending = shared.dispatch_window(slow.client_id, Some(UiCommand::SetAllowLan(true)));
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
            healthy.event_rx.recv().await.as_deref(),
            Some(&BackendEvent::ExitChecking(999))
        );
        assert_eq!(rx.try_recv().unwrap(), UiCommand::Quit);
        pending.await;
        shared
            .dispatch_window(slow.client_id, Some(UiCommand::Quit))
            .await;
        assert!(rx.try_recv().is_err());
        shared
            .dispatch_window(healthy.client_id, Some(UiCommand::SetAllowLan(false)))
            .await;
        assert_eq!(rx.try_recv().unwrap(), UiCommand::SetAllowLan(false));
        server.shutdown().await;
    }
}
