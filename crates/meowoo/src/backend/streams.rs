use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct UiVisibility {
    pub(super) main_visible: bool,
    pub(super) popover_visible: bool,
}

impl UiVisibility {
    const FOREGROUND_DEFAULT: Self = Self {
        main_visible: true,
        popover_visible: false,
    };

    const fn stream_profile(self, taking_over: bool) -> StreamProfile {
        if self.main_visible {
            StreamProfile::Full
        } else if self.popover_visible || taking_over {
            StreamProfile::TrafficOnly
        } else {
            StreamProfile::Hibernate
        }
    }

    const fn ui_stream_profile(self) -> StreamProfile {
        self.stream_profile(false)
    }

    pub(super) const fn with_tray(self) -> Self {
        Self {
            popover_visible: true,
            ..self
        }
    }

    pub(super) const fn is_hibernating(self) -> bool {
        !self.main_visible && !self.popover_visible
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

pub(super) struct StreamSupervisor {
    pub(super) snapshots: tokio::task::JoinSet<Vec<BackendEvent>>,
    pub(super) visibility: UiVisibility,
    pub(super) taking_over: bool,
    pub(super) active: Option<ActiveStreams>,
    pub(super) full_bootstrap_done: Arc<AtomicBool>,
    pub(super) exit_probe: Option<CancellationToken>,
    pub(super) site_probe: Option<CancellationToken>,
    bootstrap_cancel: Option<CancellationToken>,
    shutdown: CancellationToken,
    cached_ws_memory_bytes: Option<u64>,
    pub(super) ws_memory_ready: Arc<Notify>,
}

impl StreamSupervisor {
    #[cfg(test)]
    pub(super) fn new() -> Self {
        Self::with_shutdown(CancellationToken::new())
    }

    pub(super) fn with_shutdown(shutdown: CancellationToken) -> Self {
        Self {
            visibility: UiVisibility::FOREGROUND_DEFAULT,
            snapshots: tokio::task::JoinSet::new(),
            taking_over: false,
            active: None,
            full_bootstrap_done: Arc::new(AtomicBool::new(false)),
            exit_probe: None,
            site_probe: None,
            bootstrap_cancel: None,
            shutdown,
            cached_ws_memory_bytes: None,
            ws_memory_ready: Arc::new(Notify::new()),
        }
    }

    pub(super) const fn visibility(&self) -> UiVisibility {
        self.visibility
    }

    pub(super) const fn is_main_visible(&self) -> bool {
        self.visibility.main_visible
    }

    pub(super) const fn is_hibernating(&self) -> bool {
        self.visibility.is_hibernating()
    }

    #[cfg(test)]
    pub(super) fn active_profile(&self) -> StreamProfile {
        self.active
            .as_ref()
            .map_or(StreamProfile::Hibernate, |s| s.profile)
    }

    pub(super) fn set_taking_over(
        &mut self,
        taking_over: bool,
        client: Option<&CoreClient>,
        core_running: bool,
        log_level: meowoo_model::LogLevel,
        emit: &Arc<Emitter>,
    ) {
        if self.taking_over == taking_over {
            return;
        }
        self.taking_over = taking_over;
        self.reconcile(client, core_running, log_level, emit);
    }

    pub(super) fn last_ws_memory_bytes(&self) -> Option<u64> {
        self.active
            .as_ref()
            .and_then(ActiveStreams::last_ws_memory_bytes)
            .or(self.cached_ws_memory_bytes)
    }

    fn stash_ws_memory_bytes(&mut self) {
        if let Some(bytes) = self
            .active
            .as_ref()
            .and_then(ActiveStreams::last_ws_memory_bytes)
        {
            self.cached_ws_memory_bytes = Some(bytes);
        }
    }

    pub(super) fn cancel_bootstrap(&mut self) {
        if let Some(token) = self.bootstrap_cancel.take() {
            token.cancel();
        }
        if !self.snapshots.is_empty() {
            self.snapshots = tokio::task::JoinSet::new();
        }
    }

    pub(super) fn poll_snapshots(&mut self, client: &CoreClient) {
        if self.snapshots.is_empty() && self.is_main_visible() {
            let client = client.clone();
            self.snapshots
                .spawn(async move { fetch_snapshots(&client).await });
        }
    }

    pub(super) fn begin_bootstrap(&mut self) -> CancellationToken {
        self.cancel_bootstrap();
        let token = self.shutdown.child_token();
        self.bootstrap_cancel = Some(token.clone());
        token
    }

    pub(super) fn cancel_probes(&mut self) {
        for token in [self.exit_probe.take(), self.site_probe.take()]
            .into_iter()
            .flatten()
        {
            token.cancel();
        }
    }

    pub(super) fn disconnect(&mut self) {
        self.cancel_probes();
        self.cancel_bootstrap();
        self.active = None;
        self.cached_ws_memory_bytes = None;
    }

    pub(super) fn reconcile(
        &mut self,
        client: Option<&CoreClient>,
        core_running: bool,
        log_level: meowoo_model::LogLevel,
        emit: &Arc<Emitter>,
    ) {
        if !core_running || client.is_none() {
            self.cancel_bootstrap();
            self.active = None;
            self.cached_ws_memory_bytes = None;
            return;
        }
        let desired = self.visibility.stream_profile(self.taking_over);
        if desired != StreamProfile::Full {
            self.cancel_bootstrap();
        }
        match desired {
            StreamProfile::Hibernate => {
                self.stash_ws_memory_bytes();
                self.active = None;
            }
            StreamProfile::TrafficOnly => {
                if self
                    .active
                    .as_ref()
                    .is_some_and(|s| s.profile == StreamProfile::TrafficOnly)
                {
                    return;
                }
                self.stash_ws_memory_bytes();
                if let Some(c) = client {
                    self.active = Some(connect_streams(
                        c,
                        StreamProfile::TrafficOnly,
                        log_level,
                        &self.shutdown,
                        Arc::clone(&self.ws_memory_ready),
                        Arc::clone(emit),
                    ));
                }
            }
            StreamProfile::Full => {
                if self
                    .active
                    .as_ref()
                    .is_some_and(|s| s.profile == StreamProfile::Full && s.log_level == log_level)
                {
                    return;
                }
                self.stash_ws_memory_bytes();
                if let Some(c) = client {
                    self.active = Some(connect_streams(
                        c,
                        StreamProfile::Full,
                        log_level,
                        &self.shutdown,
                        Arc::clone(&self.ws_memory_ready),
                        Arc::clone(emit),
                    ));
                }
            }
        }
    }

    pub(super) fn reconnect(
        &mut self,
        client: Option<&CoreClient>,
        core_running: bool,
        log_level: meowoo_model::LogLevel,
        emit: &Arc<Emitter>,
    ) {
        self.disconnect();
        self.reconcile(client, core_running, log_level, emit);
    }

    pub(super) fn set_visibility(
        &mut self,
        next: UiVisibility,
        client: Option<&CoreClient>,
        core_running: bool,
        log_level: meowoo_model::LogLevel,
        emit: &Arc<Emitter>,
    ) -> VisibilityTransition {
        let prev = self.visibility;
        self.visibility = next;
        self.reconcile(client, core_running, log_level, emit);
        VisibilityTransition {
            main_became_visible: !prev.main_visible && next.main_visible,
            popover_became_visible_alone: !next.main_visible
                && !prev.popover_visible
                && next.popover_visible,
        }
    }
}

impl Drop for StreamSupervisor {
    fn drop(&mut self) {
        self.cancel_bootstrap();
    }
}

pub(super) async fn command_batch(
    first: UiCommand,
    rx: &mut async_mpsc::Receiver<UiCommand>,
    main_visible: bool,
) -> Vec<UiCommand> {
    let opening = !main_visible
        && matches!(
            first,
            UiCommand::SetUiVisibility {
                main_visible: true,
                ..
            }
        );
    let mut batch = vec![first];
    // The blocking bridge can wake the actor between two adjacent visibility messages.
    if opening
        && let Ok(Some(next)) = tokio::time::timeout(Duration::from_millis(4), rx.recv()).await
    {
        batch.push(next);
    }
    while let Ok(next) = rx.try_recv() {
        batch.push(next);
    }
    coalesce_visibility_commands(batch)
}

pub(super) fn coalesce_visibility_commands(batch: Vec<UiCommand>) -> Vec<UiCommand> {
    let limit = batch
        .iter()
        .position(|cmd| matches!(cmd, UiCommand::Quit))
        .unwrap_or(batch.len());
    let final_vis = batch[..limit]
        .iter()
        .rev()
        .find(|cmd| matches!(cmd, UiCommand::SetUiVisibility { .. }))
        .cloned();
    let Some(vis) = final_vis else {
        return batch;
    };
    let mut pending_vis = Some(vis);
    let mut out = Vec::with_capacity(batch.len());
    for (idx, cmd) in batch.into_iter().enumerate() {
        if idx < limit && matches!(cmd, UiCommand::SetUiVisibility { .. }) {
            if let Some(latest) = pending_vis.take() {
                out.push(latest);
            }
        } else {
            out.push(cmd);
        }
    }
    out
}

pub(super) struct ActiveStreams {
    profile: StreamProfile,
    pub(super) log_level: meowoo_model::LogLevel,
    _traffic: Option<StreamHandle>,
    _memory: Option<StreamHandle>,
    _connections: Option<StreamHandle>,
    _logs: Option<StreamHandle>,
    ws_memory_bytes: Arc<AtomicU64>,
    _pump_cancel: CancellationToken,
}

impl ActiveStreams {
    pub(super) fn last_ws_memory_bytes(&self) -> Option<u64> {
        let bytes = self.ws_memory_bytes.load(Ordering::Relaxed);
        (bytes > 0).then_some(bytes)
    }
}

impl Drop for ActiveStreams {
    fn drop(&mut self) {
        self.ws_memory_bytes.store(0, Ordering::Relaxed);
        self._pump_cancel.cancel();
    }
}

pub(super) struct StreamReceivers {
    pub(super) traffic: Option<async_mpsc::Receiver<meowoo_model::TrafficSample>>,
    pub(super) memory: Option<async_mpsc::Receiver<meowoo_model::MemorySample>>,
    pub(super) connections: Option<async_mpsc::Receiver<meowoo_model::ConnectionsSnapshot>>,
    pub(super) logs: Option<async_mpsc::Receiver<LogEntry>>,
}

fn connect_streams(
    client: &CoreClient,
    profile: StreamProfile,
    log_level: meowoo_model::LogLevel,
    shutdown: &CancellationToken,
    ws_memory_ready: Arc<Notify>,
    emit: Arc<Emitter>,
) -> ActiveStreams {
    let (h_traffic, traffic_rx) = match profile {
        StreamProfile::Hibernate => (None, None),
        StreamProfile::TrafficOnly | StreamProfile::Full => {
            let (tx, rx) = async_mpsc::channel(8);
            (Some(client.spawn_traffic_stream(tx)), Some(rx))
        }
    };
    let (h_memory, memory_rx, h_conn, conn_rx, h_logs, log_rx) = match profile {
        StreamProfile::Hibernate | StreamProfile::TrafficOnly => {
            (None, None, None, None, None, None)
        }
        StreamProfile::Full => {
            let (memory_tx, memory_rx) = async_mpsc::channel(8);
            let (conn_tx, conn_rx) = async_mpsc::channel(4);
            let (log_tx, log_rx) = async_mpsc::channel::<LogEntry>(128);
            (
                Some(client.spawn_memory_stream(memory_tx)),
                Some(memory_rx),
                Some(client.spawn_connections_stream(1000, conn_tx)),
                Some(conn_rx),
                Some(client.spawn_logs_stream(log_level, log_tx)),
                Some(log_rx),
            )
        }
    };

    let ws_memory_bytes = Arc::new(AtomicU64::new(0));
    let ws_memory_sink = Arc::clone(&ws_memory_bytes);

    let cancel = shutdown.child_token();
    let pump_cancel = cancel.clone();
    let receivers = StreamReceivers {
        traffic: traffic_rx,
        memory: memory_rx,
        connections: conn_rx,
        logs: log_rx,
    };
    tokio::spawn(run_stream_pump(
        pump_cancel,
        receivers,
        ws_memory_sink,
        ws_memory_ready,
        emit,
    ));

    ActiveStreams {
        profile,
        log_level,
        _traffic: h_traffic,
        _memory: h_memory,
        _connections: h_conn,
        _logs: h_logs,
        ws_memory_bytes,
        _pump_cancel: cancel,
    }
}

pub(super) async fn run_stream_pump(
    pump_cancel: CancellationToken,
    mut rx: StreamReceivers,
    ws_memory_sink: Arc<AtomicU64>,
    ws_memory_ready: Arc<Notify>,
    emit: Arc<Emitter>,
) {
    let mut log_batch = Vec::with_capacity(32);
    let mut flush = delayed_interval(Duration::from_millis(500));
    loop {
        if rx.traffic.is_none()
            && rx.memory.is_none()
            && rx.connections.is_none()
            && rx.logs.is_none()
        {
            break;
        }
        tokio::select! {
            biased;
            _ = pump_cancel.cancelled() => break,
            res = recv_opt(&mut rx.traffic), if rx.traffic.is_some() => match res {
                Some(sample) => emit.send(BackendEvent::Traffic(sample)),
                None => rx.traffic = None,
            },
            res = recv_opt(&mut rx.memory), if rx.memory.is_some() => match res {
                Some(mem) => {
                    // Cache `/memory` WS only as a fallback when OS `phys_footprint` cannot inspect the core PID.
                    if mem.inuse > 0 {
                        let prev = ws_memory_sink.swap(mem.inuse, Ordering::Relaxed);
                        if prev == 0 {
                            ws_memory_ready.notify_one();
                        }
                    }
                }
                None => rx.memory = None,
            },
            res = recv_opt(&mut rx.connections), if rx.connections.is_some() => match res {
                Some(conns) => emit.send(BackendEvent::Connections(conns)),
                None => rx.connections = None,
            },
            res = recv_opt(&mut rx.logs), if rx.logs.is_some() => match res {
                Some(entry) => {
                    log_batch.push(entry);
                    if log_batch.len() >= 32 {
                        emit.send(BackendEvent::LogsBatch(std::mem::take(&mut log_batch)));
                    }
                }
                None => {
                    if !log_batch.is_empty() {
                        emit.send(BackendEvent::LogsBatch(std::mem::take(&mut log_batch)));
                    }
                    rx.logs = None;
                }
            },
            _ = flush.tick(), if rx.logs.is_some() => {
                if !log_batch.is_empty() {
                    emit.send(BackendEvent::LogsBatch(std::mem::take(&mut log_batch)));
                }
            }
        }
    }
}

async fn run_cancellable<F, T>(cancel: Option<&CancellationToken>, fut: F) -> Option<T>
where
    F: std::future::Future<Output = T>,
{
    let Some(token) = cancel else {
        return Some(fut.await);
    };
    tokio::select! {
        biased;
        _ = token.cancelled() => None,
        res = fut => (!token.is_cancelled()).then_some(res),
    }
}

pub(super) async fn bootstrap_main_visible_state(
    client: &CoreClient,
    emit: &Arc<Emitter>,
    include_initial_probes: bool,
    cancel: CancellationToken,
    full_bootstrap_done: Arc<AtomicBool>,
) {
    if include_initial_probes {
        let Some((caps, dns_stats)) =
            run_cancellable(Some(&cancel), client.probe_capabilities()).await
        else {
            return;
        };
        emit.send(BackendEvent::Capabilities {
            capabilities: caps,
            dns_stats,
        });
    }
    if refresh_snapshots_inner(client, emit, Some(&cancel))
        .await
        .is_none()
    {
        return;
    }
    let Some(conns_res) = run_cancellable(Some(&cancel), client.connections()).await else {
        return;
    };
    if let Ok(conns) = conns_res {
        emit.send(BackendEvent::Connections(conns));
    }
    let Some(cfg_res) = run_cancellable(Some(&cancel), client.configs()).await else {
        return;
    };
    if let Ok(cfg) = cfg_res {
        emit.send(BackendEvent::Config(cfg));
    }
    if include_initial_probes {
        full_bootstrap_done.store(true, Ordering::Release);
    }
}

pub(super) async fn refresh_snapshots_for_visibility(
    client: &CoreClient,
    visibility: UiVisibility,
    emit: &Arc<Emitter>,
) -> Option<meowoo_model::ProxiesSnapshot> {
    match visibility.ui_stream_profile() {
        StreamProfile::Full => refresh_snapshots(client, emit).await,
        StreamProfile::TrafficOnly => match client.proxies().await {
            Ok(p) => {
                emit.send(BackendEvent::Proxies(p.clone()));
                Some(p)
            }
            Err(_) => None,
        },
        StreamProfile::Hibernate => None,
    }
}

async fn refresh_snapshots(
    client: &CoreClient,
    emit: &Arc<Emitter>,
) -> Option<meowoo_model::ProxiesSnapshot> {
    refresh_snapshots_inner(client, emit, None).await.flatten()
}

async fn refresh_snapshots_inner(
    client: &CoreClient,
    emit: &Arc<Emitter>,
    cancel: Option<&CancellationToken>,
) -> Option<Option<meowoo_model::ProxiesSnapshot>> {
    let events = run_cancellable(cancel, fetch_snapshots(client)).await?;
    let mut proxies = None;
    for event in events {
        if let BackendEvent::Proxies(snapshot) = &event {
            proxies = Some(snapshot.clone());
        }
        emit.send(event);
    }
    Some(proxies)
}

async fn fetch_snapshots(client: &CoreClient) -> Vec<BackendEvent> {
    let (proxies, rules, providers, dns, statistics) = tokio::join!(
        client.proxies(),
        client.rules(),
        client.rule_providers(),
        client.dns_results(None, 256),
        client.statistics()
    );
    [
        proxies.map(BackendEvent::Proxies),
        rules.map(BackendEvent::Rules),
        providers.map(BackendEvent::RuleProviders),
        dns.map(BackendEvent::DnsResults),
        statistics.map(BackendEvent::Statistics),
    ]
    .into_iter()
    .flatten()
    .collect()
}
