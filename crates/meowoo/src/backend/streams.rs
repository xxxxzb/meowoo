use super::*;
use meowoo_model::{
    DnsResultEntry, LogLevel, ProxiesSnapshot, ProxyNode, RuleProvidersSnapshot, RulesSnapshot,
    StatisticsSnapshot,
};
use tokio_util::sync::DropGuard;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct UiVisibility {
    pub(super) main_visible: bool,
    pub(super) popover_visible: bool,
}

impl Default for UiVisibility {
    fn default() -> Self {
        Self {
            main_visible: true,
            popover_visible: false,
        }
    }
}

impl UiVisibility {
    const fn stream_profile(self, taking_over: bool) -> StreamProfile {
        if self.main_visible {
            StreamProfile::Full
        } else if self.popover_visible || taking_over {
            StreamProfile::TrafficOnly
        } else {
            StreamProfile::Hibernate
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StreamProfile {
    Hibernate,
    TrafficOnly,
    Full,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct VisibilityTransition {
    pub(super) main_became_visible: bool,
    pub(super) popover_became_visible_alone: bool,
}

pub(super) enum StreamChange {
    Reconcile,
    Reconnect,
    Takeover(bool),
    Visibility(UiVisibility),
}

#[derive(Default)]
pub(super) struct StreamSupervisor {
    pub(super) snapshots: tokio::task::JoinSet<Snapshots>,
    pub(super) visibility: UiVisibility,
    pub(super) taking_over: bool,
    active: Option<ActiveStreams>,
    full_bootstrap_done: Arc<AtomicBool>,
    pub(super) exit_probe: Option<DropGuard>,
    site_probe: Option<DropGuard>,
    bootstrap_cancel: Option<DropGuard>,
    shutdown: CancellationToken,
    pub(super) last_emitted_memory: Option<ProcessMemorySnapshot>,
    cached_ws_memory_bytes: Option<u64>,
    pub(super) ws_memory_ready: Arc<Notify>,
}

fn replace_token(root: &CancellationToken, slot: &mut Option<DropGuard>) -> CancellationToken {
    let token = root.child_token();
    *slot = Some(token.clone().drop_guard());
    token
}

impl StreamSupervisor {
    #[cfg(test)]
    pub(super) fn new() -> Self {
        Self::with_shutdown(CancellationToken::new())
    }

    pub(super) fn with_shutdown(shutdown: CancellationToken) -> Self {
        Self {
            shutdown,
            ..Default::default()
        }
    }

    pub(super) const fn is_main_visible(&self) -> bool {
        self.visibility.main_visible
    }

    pub(super) fn is_hibernating(&self) -> bool {
        self.visibility.stream_profile(false) == StreamProfile::Hibernate
    }

    pub(super) fn active_profile(&self) -> StreamProfile {
        match &self.active {
            None => StreamProfile::Hibernate,
            Some(s) if s.full.is_some() => StreamProfile::Full,
            Some(_) => StreamProfile::TrafficOnly,
        }
    }

    pub(super) fn command_bridge(
        &mut self,
        mut cmd_rx: async_mpsc::Receiver<UiCommand>,
    ) -> async_mpsc::Receiver<UiCommand> {
        let (tx, rx) = async_mpsc::channel::<UiCommand>(128);
        let mut forwarding = true;
        let mut quit_queued = false;
        // Only drain the startup snapshot. Concurrent senders can keep refilling it.
        let queued = cmd_rx.len();
        for cmd in std::iter::from_fn(|| cmd_rx.try_recv().ok()).take(queued) {
            if let UiCommand::SetUiVisibility {
                main_visible,
                popover_visible,
            } = cmd
            {
                self.visibility.main_visible = main_visible;
                self.visibility.popover_visible = popover_visible;
            } else if forwarding {
                quit_queued |= matches!(cmd, UiCommand::Quit);
                forwarding = tx.try_send(cmd).is_ok();
            }
        }
        if quit_queued {
            self.shutdown.cancel();
        }
        let shutdown = self.shutdown.clone();
        tokio::spawn(async move {
            while let Some(cmd) = tokio::select! {
                _ = tx.closed() => None,
                cmd = cmd_rx.recv() => cmd,
            } {
                let quit = matches!(cmd, UiCommand::Quit);
                if quit {
                    shutdown.cancel();
                }
                if tx.send(cmd).await.is_err() || quit {
                    break;
                }
            }
        });
        rx
    }

    pub(super) fn last_ws_memory_bytes(&self) -> Option<u64> {
        self.active
            .as_ref()
            .map(|s| s.ws_memory_bytes.load(Ordering::Relaxed))
            .filter(|&bytes| bytes > 0)
            .or(self.cached_ws_memory_bytes)
    }

    pub(super) fn cancel_bootstrap(&mut self) {
        self.bootstrap_cancel = None;
        if !self.snapshots.is_empty() {
            self.snapshots = Default::default();
        }
    }

    pub(super) fn poll_snapshots(&mut self, client: &CoreClient) {
        if self.snapshots.is_empty() && self.is_main_visible() {
            let client = client.clone();
            self.snapshots
                .spawn(async move { Snapshots::fetch(&client).await });
        }
    }

    pub(super) fn begin_exit_probe(&mut self) -> CancellationToken {
        replace_token(&self.shutdown, &mut self.exit_probe)
    }

    pub(super) fn begin_site_probe(&mut self) -> CancellationToken {
        replace_token(&self.shutdown, &mut self.site_probe)
    }

    pub(super) fn bootstrap(&mut self, client: CoreClient, emit: Arc<Emitter>, reconnected: bool) {
        self.cancel_bootstrap();
        if reconnected {
            self.full_bootstrap_done.store(false, Ordering::Release);
        }
        let done = self.full_bootstrap_done.clone();
        let initial = !done.load(Ordering::Acquire);
        let cancel = replace_token(&self.shutdown, &mut self.bootstrap_cancel);
        let visible = self.is_main_visible();
        tokio::spawn(async move {
            if visible {
                return bootstrap_main_visible_state(&client, &emit, initial, cancel, done).await;
            }
            emit.snapshot(
                cancel_first(&cancel, client.configs()).await?.ok(),
                BackendEvent::Config,
            );
            let fetch = async { tokio::join!(client.rules(), client.proxies()) };
            let (rules, proxies) = cancel_first(&cancel, fetch).await?;
            emit.send(BackendEvent::Rules(rules.unwrap_or_default()));
            emit.snapshot(proxies.ok(), BackendEvent::Proxies);
            Some(())
        });
    }

    pub(super) fn cancel_probes(&mut self) {
        self.exit_probe = None;
        self.site_probe = None;
    }

    pub(super) fn disconnect(&mut self) {
        self.cancel_probes();
        self.stop_streams();
    }

    fn stop_streams(&mut self) {
        self.cancel_bootstrap();
        self.active = None;
        self.cached_ws_memory_bytes = None;
    }

    pub(super) fn update(
        &mut self,
        change: StreamChange,
        client: Option<&CoreClient>,
        log_level: LogLevel,
        emit: &Arc<Emitter>,
    ) -> VisibilityTransition {
        let prev = self.visibility;
        match change {
            StreamChange::Visibility(next) => self.visibility = next,
            StreamChange::Reconnect => self.disconnect(),
            StreamChange::Takeover(active) => self.taking_over = active,
            StreamChange::Reconcile => {}
        }
        self.reconcile(client, log_level, emit);
        VisibilityTransition {
            main_became_visible: !prev.main_visible && self.visibility.main_visible,
            popover_became_visible_alone: !self.visibility.main_visible
                && !prev.popover_visible
                && self.visibility.popover_visible,
        }
    }

    fn reconcile(&mut self, client: Option<&CoreClient>, log_level: LogLevel, emit: &Arc<Emitter>) {
        let Some(client) = client else {
            return self.stop_streams();
        };
        let desired = self.visibility.stream_profile(self.taking_over);
        if desired != StreamProfile::Full {
            self.cancel_bootstrap();
        }
        let full = self.active.as_ref().and_then(|s| s.full.as_ref());
        if self.active_profile() == desired && full.is_none_or(|(level, _)| *level == log_level) {
            return;
        }
        self.cached_ws_memory_bytes = self.last_ws_memory_bytes();
        self.active = (desired != StreamProfile::Hibernate).then(|| {
            let mut rx = StreamReceivers::default();
            let traffic = client.spawn_traffic_stream(channel(&mut rx.traffic, 8));
            let full = (desired == StreamProfile::Full).then(|| {
                let memory = channel(&mut rx.memory, 8);
                let connections = channel(&mut rx.connections, 4);
                let logs = channel(&mut rx.logs, 128);
                let tasks = [
                    client.spawn_memory_stream(memory),
                    client.spawn_connections_stream(1000, connections),
                    client.spawn_logs_stream(log_level, logs),
                ];
                (log_level, tasks)
            });
            let cancel = self.shutdown.child_token();
            let ws_memory_bytes = Arc::default();
            tokio::spawn(run_stream_pump(
                cancel.clone(),
                rx,
                Arc::clone(&ws_memory_bytes),
                self.ws_memory_ready.clone(),
                emit.clone(),
            ));
            ActiveStreams {
                _traffic: traffic,
                full,
                ws_memory_bytes,
                cancel,
            }
        });
    }
}

impl<S: BackendServices> Runtime<S> {
    pub(super) async fn set_visibility(&mut self, next: UiVisibility) {
        if !next.main_visible {
            self.subscriptions.discard_preview(None);
        }
        let closing = !next.main_visible && self.streams.is_main_visible();
        let transition = self.update_streams(StreamChange::Visibility(next));
        if closing {
            self.sample_usage(UsageRefresh::Sample).await;
        }
        if transition.main_became_visible {
            self.sample_usage(UsageRefresh::Reopen).await;
            if let Some(c) = self.live_client().cloned() {
                self.streams.bootstrap(c, self.emit.clone(), false);
            }
        } else if transition.popover_became_visible_alone
            && let Some(c) = self.live_client().cloned()
        {
            let emit = self.emit.clone();
            let shutdown = self.shutdown.clone();
            tokio::spawn(async move {
                if let Some(Ok(proxies)) = cancel_first(&shutdown, c.proxies()).await {
                    emit.send(BackendEvent::Proxies(proxies));
                }
            });
        }
    }
}

pub(super) async fn command_batch(
    first: UiCommand,
    rx: &mut async_mpsc::Receiver<UiCommand>,
    main_visible: bool,
) -> impl Iterator<Item = UiCommand> + use<> {
    // A sender can wake the actor between two adjacent visibility messages.
    let next = if let UiCommand::SetUiVisibility {
        main_visible: true, ..
    } = first
        && !main_visible
    {
        tokio::time::timeout(Duration::from_millis(4), rx.recv())
            .await
            .ok()
            .flatten()
            .or_else(|| rx.try_recv().ok())
    } else {
        rx.try_recv().ok()
    };
    let Some(next) = next else {
        return Some(first).into_iter().chain(Vec::new());
    };
    let mut batch = Vec::with_capacity(rx.len() + 2);
    batch.extend([first, next]);
    batch.extend(std::iter::from_fn(|| rx.try_recv().ok()));
    None.into_iter().chain(coalesce_visibility_commands(batch))
}

pub(super) fn coalesce_visibility_commands(mut batch: Vec<UiCommand>) -> Vec<UiCommand> {
    let visibility = |cmd: &UiCommand| matches!(cmd, UiCommand::SetUiVisibility { .. });
    let mut positions = batch
        .iter()
        .take_while(|cmd| !matches!(cmd, UiCommand::Quit))
        .enumerate()
        .filter_map(|(i, cmd)| visibility(cmd).then_some(i));
    if let Some(first) = positions.next()
        && let Some(last) = positions.last()
    {
        batch.swap(first, last);
        batch
            .extract_if(first + 1..=last, |cmd| visibility(cmd))
            .for_each(drop);
    }
    batch
}

struct ActiveStreams {
    _traffic: StreamHandle,
    full: Option<(LogLevel, [StreamHandle; 3])>,
    ws_memory_bytes: Arc<AtomicU64>,
    cancel: CancellationToken,
}

impl Drop for ActiveStreams {
    fn drop(&mut self) {
        self.ws_memory_bytes.store(0, Ordering::Relaxed);
        self.cancel.cancel();
    }
}

#[derive(Default)]
pub(super) struct StreamReceivers {
    pub(super) traffic: Option<async_mpsc::Receiver<meowoo_model::TrafficSample>>,
    pub(super) memory: Option<async_mpsc::Receiver<meowoo_model::MemorySample>>,
    pub(super) connections: Option<async_mpsc::Receiver<meowoo_model::ConnectionsSnapshot>>,
    pub(super) logs: Option<async_mpsc::Receiver<LogEntry>>,
}

fn channel<T>(
    slot: &mut Option<async_mpsc::Receiver<T>>,
    capacity: usize,
) -> async_mpsc::Sender<T> {
    let (tx, rx) = async_mpsc::channel(capacity);
    *slot = Some(rx);
    tx
}

async fn recv_stream<T>(rx: &mut Option<async_mpsc::Receiver<T>>) -> Option<T> {
    let Some(active) = rx else {
        return std::future::pending().await;
    };
    let value = active.recv().await;
    if value.is_none() {
        *rx = None;
    }
    value
}

pub(super) async fn run_stream_pump(
    pump_cancel: CancellationToken,
    mut rx: StreamReceivers,
    ws_memory_sink: Arc<AtomicU64>,
    ws_memory_ready: Arc<Notify>,
    emit: Arc<Emitter>,
) {
    const LOG_BATCH: usize = 32;
    let mut log_batch = Vec::with_capacity(if rx.logs.is_some() { LOG_BATCH } else { 0 });
    let send_logs = |batch: &mut Vec<LogEntry>| {
        if !batch.is_empty() {
            emit.send(BackendEvent::LogsBatch(std::mem::take(batch)));
        }
    };
    let mut flush = delayed_interval(Duration::from_millis(500));
    while rx.traffic.is_some()
        || rx.memory.is_some()
        || rx.connections.is_some()
        || rx.logs.is_some()
    {
        tokio::select! {
            biased;
            _ = pump_cancel.cancelled() => break,
            sample = recv_stream(&mut rx.traffic) => {
                emit.snapshot(sample, BackendEvent::Traffic);
            }
            memory = recv_stream(&mut rx.memory) => {
                if let Some(mem) = memory && mem.inuse > 0
                    && ws_memory_sink.swap(mem.inuse, Ordering::Relaxed) == 0 {
                    ws_memory_ready.notify_one();
                }
            }
            conns = recv_stream(&mut rx.connections) => {
                emit.snapshot(conns, BackendEvent::Connections);
            }
            entry = recv_stream(&mut rx.logs) => {
                if let Some(entry) = entry {
                    log_batch.push(entry);
                }
                if rx.logs.is_none() || log_batch.len() >= LOG_BATCH {
                    send_logs(&mut log_batch);
                }
            }
            _ = flush.tick(), if rx.logs.is_some() => send_logs(&mut log_batch),
        }
    }
}

pub(super) async fn bootstrap_main_visible_state(
    client: &CoreClient,
    emit: &Arc<Emitter>,
    include_initial_probes: bool,
    cancel: CancellationToken,
    full_bootstrap_done: Arc<AtomicBool>,
) -> Option<()> {
    // Pin large concurrent requests here so the cancellation wrappers only store references.
    if include_initial_probes {
        let (capabilities, dns_stats) =
            while_current(&cancel, std::pin::pin!(client.probe_capabilities())).await?;
        emit.send(BackendEvent::Capabilities {
            capabilities,
            dns_stats,
        });
    }
    while_current(&cancel, std::pin::pin!(Snapshots::fetch(client)))
        .await?
        .publish(emit, false);
    emit.snapshot(
        while_current(&cancel, client.connections()).await?.ok(),
        BackendEvent::Connections,
    );
    emit.snapshot(
        while_current(&cancel, client.configs()).await?.ok(),
        BackendEvent::Config,
    );
    if include_initial_probes {
        full_bootstrap_done.store(true, Ordering::Release);
    }
    Some(())
}

pub(super) async fn refresh_snapshots_for_visibility(
    client: &CoreClient,
    visibility: UiVisibility,
    emit: &Emitter,
    select_test_group: bool,
) -> Option<String> {
    let snapshots = match visibility.stream_profile(false) {
        // Keep five concurrent HTTP futures out of the resident command loop while idle.
        StreamProfile::Full => Box::pin(Snapshots::fetch(client)).await,
        StreamProfile::TrafficOnly => Snapshots {
            proxies: client.proxies().await.ok(),
            ..Default::default()
        },
        StreamProfile::Hibernate => return None,
    };
    snapshots.publish(emit, select_test_group)
}

#[derive(Default)]
pub(super) struct Snapshots {
    proxies: Option<ProxiesSnapshot>,
    rules: Option<RulesSnapshot>,
    providers: Option<RuleProvidersSnapshot>,
    dns: Option<Vec<DnsResultEntry>>,
    statistics: Option<StatisticsSnapshot>,
}

impl Snapshots {
    async fn fetch(client: &CoreClient) -> Self {
        let (proxies, rules, providers, dns, statistics) = tokio::join!(
            client.proxies(),
            client.rules(),
            client.rule_providers(),
            client.dns_results(None, 256),
            client.statistics()
        );
        Self {
            proxies: proxies.ok(),
            rules: rules.ok(),
            providers: providers.ok(),
            dns: dns.ok(),
            statistics: statistics.ok(),
        }
    }

    pub(super) fn publish(self, emit: &Emitter, select_test_group: bool) -> Option<String> {
        let test_group = self
            .proxies
            .as_ref()
            .filter(|p| select_test_group && p.proxies.values().any(ProxyNode::is_leaf_node))
            .and_then(|p| p.visible_groups().first().map(|group| group.name.clone()));
        emit.snapshot(self.proxies, BackendEvent::Proxies);
        emit.snapshot(self.rules, BackendEvent::Rules);
        emit.snapshot(self.providers, BackendEvent::RuleProviders);
        emit.snapshot(self.dns, BackendEvent::DnsResults);
        emit.snapshot(self.statistics, BackendEvent::Statistics);
        test_group
    }
}
