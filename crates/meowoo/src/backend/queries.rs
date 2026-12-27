use super::*;

use std::collections::{BTreeSet, HashMap};

use crate::traffic_accounting::TrafficSample;
use meowoo_core_client::ClientError;
use meowoo_model::{CoreSession, DnsQueryAnswer, DnsResultEntry, RuleProvidersSnapshot};
use tokio::task::{AbortHandle, JoinSet};

const RULE_PROVIDER_REFRESH_CONCURRENCY: usize = 4;

#[derive(PartialEq, Eq)]
struct Scope {
    session: CoreSession,
    endpoint: ControlEndpoint,
    subscription: Option<String>,
}

#[derive(PartialEq, Eq, Hash)]
enum Slot {
    Dns,
    ProviderList,
    Refresh(String),
    ProviderSnapshot,
    Traffic,
}

pub(super) enum Reply {
    Dns(Result<DnsQueryAnswer, ClientError>),
    DnsHistory(Vec<DnsResultEntry>),
    ProviderList(Result<RuleProvidersSnapshot, ClientError>),
    Refreshed(String, Result<(), ClientError>),
    Providers(RuleProvidersSnapshot),
    Traffic(Option<Box<TrafficSample>>),
}

#[derive(Default)]
pub(super) struct QueryJobs {
    scope: Option<Scope>,
    tasks: JoinSet<Option<Reply>>,
    active: HashMap<Slot, AbortHandle>,
    poll: Option<(u64, OutboundMode)>,
    singles: BTreeSet<String>,
    batch: Option<Batch>,
}

struct Batch {
    total: usize,
    pending: BTreeSet<String>,
    failed: Vec<String>,
}

impl QueryJobs {
    fn cancel(&mut self, slot: &Slot) {
        if let Some(old) = self.active.remove(slot) {
            old.abort();
        }
    }

    fn start(&mut self, slot: Slot, task: impl Future<Output = Option<Reply>> + Send + 'static) {
        self.cancel(&slot);
        self.active.insert(slot, self.tasks.spawn(task));
    }

    pub(super) async fn shutdown(mut self) {
        self.tasks.shutdown().await;
    }

    pub(super) async fn next(&mut self) -> Reply {
        while let Some(result) = self.tasks.join_next_with_id().await {
            let id = match &result {
                Ok((id, _)) => *id,
                Err(err) => err.id(),
            };
            // Aborting a task cannot retract a result already waiting in the JoinSet.
            let Some((slot, _)) = self.active.extract_if(|_, handle| handle.id() == id).next()
            else {
                continue;
            };
            if slot == Slot::Traffic {
                self.poll = None;
            }
            match result {
                Ok((_, Some(reply))) => return reply,
                Ok((_, None)) => {}
                Err(err) => {
                    if let Slot::Refresh(name) = slot {
                        return Reply::Refreshed(name, Err(ClientError::Http(err.to_string())));
                    }
                    warn!(error = %err, "background core query interrupted");
                }
            }
        }
        std::future::pending().await
    }

    pub(super) fn dns(&mut self, client: CoreClient, domain: String) {
        self.start(Slot::Dns, async move {
            Some(Reply::Dns(client.dns_query(&domain).await))
        });
    }

    pub(super) fn cancel_dns(&mut self) {
        self.cancel(&Slot::Dns);
    }

    fn refresh_pending(&mut self, client: &CoreClient, cancel: &CancellationToken) {
        let mut available = RULE_PROVIDER_REFRESH_CONCURRENCY.saturating_sub(
            self.active
                .keys()
                .filter(|k| matches!(k, Slot::Refresh(_)))
                .count(),
        );
        let pending = self
            .singles
            .iter()
            .chain(self.batch.iter().flat_map(|b| &b.pending));
        let mut next = Vec::new();
        for name in pending {
            if available == 0 {
                break;
            }
            if !self.active.contains_key(&Slot::Refresh(name.clone())) && !next.contains(name) {
                next.push(name.clone());
                available -= 1;
            }
        }
        for name in next {
            let client = client.clone();
            let cancel = cancel.clone();
            self.start(Slot::Refresh(name.clone()), async move {
                let result = cancel
                    .run_until_cancelled(client.refresh_rule_provider(&name))
                    .await?;
                Some(Reply::Refreshed(name, result))
            });
        }
    }

    fn finish_batch(&mut self, emit: &Emitter) -> bool {
        let Some(Batch { total, failed, .. }) =
            self.batch.take_if(|batch| batch.pending.is_empty())
        else {
            return false;
        };
        if failed.is_empty() {
            emit.toast(
                ToastLevel::Success,
                format!("已更新全部 {total} 个规则集"),
                None,
            );
        } else {
            emit.toast_formatted_error(
                format!("{} 个规则集更新失败", failed.len()),
                FormattedError::with_detail(
                    "部分规则集拉取失败，请检查网络连接或展开详情查看失败项。",
                    failed.join("\n"),
                ),
            );
        }
        true
    }

    fn snapshot(&mut self, client: CoreClient) {
        self.start(Slot::ProviderSnapshot, async move {
            client.rule_providers().await.ok().map(Reply::Providers)
        });
    }
}

impl<
    B: SystemProxyBackend + 'static,
    H: HelperServiceInstaller + 'static,
    K: CredentialStore + 'static,
> BackendRuntime<B, H, K>
{
    pub(super) fn reconcile_queries(&self, jobs: &mut QueryJobs) {
        let scope = self
            .machine
            .status
            .live_session()
            .zip(self.client.as_ref())
            .map(|(session, client)| Scope {
                session,
                endpoint: client.endpoint().clone(),
                subscription: self.settings.active_subscription_id.clone(),
            });
        if jobs.scope != scope {
            *jobs = QueryJobs {
                scope,
                ..Default::default()
            };
        }
        if jobs
            .poll
            .is_some_and(|poll| poll != (self.accounting.sample_version(), self.mode))
        {
            jobs.cancel(&Slot::Traffic);
            jobs.poll = None;
        }
        if !self.streams.is_main_visible() {
            jobs.cancel_dns();
            jobs.cancel(&Slot::ProviderSnapshot);
        }
    }

    pub(super) fn poll_usage(&mut self, jobs: &mut QueryJobs) {
        if jobs.active.contains_key(&Slot::Traffic) {
            return;
        }
        let Some(client) = self
            .client
            .as_ref()
            .filter(|_| self.machine.has_live_core())
        else {
            self.refresh_usage(UsageRefresh::Sample);
            return;
        };
        let poll = self.accounting.start_sample(
            client,
            self.mode,
            &self.settings,
            unix_now(),
            ACCOUNTING_RPC_TIMEOUT,
        );
        jobs.poll = Some((self.accounting.sample_version(), self.mode));
        jobs.start(Slot::Traffic, async move {
            Some(Reply::Traffic(poll.await.map(Box::new)))
        });
    }

    pub(super) fn refresh_providers(&mut self, jobs: &mut QueryJobs, name: Option<String>) {
        let Some(client) = self
            .client
            .as_ref()
            .filter(|_| self.machine.has_live_core())
        else {
            return;
        };
        let cancel = self
            .rule_provider_refresh
            .get_or_insert_with(|| self.shutdown.child_token());
        if let Some(name) = name {
            jobs.singles.insert(name);
            jobs.refresh_pending(client, cancel);
        } else {
            if let Some(batch) = jobs.batch.take() {
                for name in batch.pending {
                    if !jobs.singles.contains(&name) {
                        jobs.cancel(&Slot::Refresh(name));
                    }
                }
                jobs.refresh_pending(client, cancel);
            }
            let client = client.clone();
            let cancel = cancel.clone();
            jobs.start(Slot::ProviderList, async move {
                cancel
                    .run_until_cancelled(client.rule_providers())
                    .await
                    .map(Reply::ProviderList)
            });
        }
    }

    fn advance_provider_refresh(&self, jobs: &mut QueryJobs, single_updated: bool) {
        let (Some(client), Some(cancel)) = (&self.client, &self.rule_provider_refresh) else {
            return;
        };
        let batch_done = jobs.finish_batch(&self.emit);
        if (single_updated || batch_done) && self.streams.is_main_visible() {
            jobs.snapshot(client.clone());
        }
        jobs.refresh_pending(client, cancel);
    }

    pub(super) fn complete_query(&mut self, jobs: &mut QueryJobs, reply: Reply) {
        let Some(client) = self.client.as_ref() else {
            return;
        };
        if self.shutdown.is_cancelled() || !self.machine.has_live_core() {
            return;
        }
        match reply {
            Reply::Dns(Ok(answer)) => {
                self.emit.send(BackendEvent::DnsQueryAnswer(answer));
                let client = client.clone();
                jobs.start(Slot::Dns, async move {
                    client
                        .dns_results(None, 256)
                        .await
                        .ok()
                        .map(Reply::DnsHistory)
                });
            }
            Reply::Dns(Err(err)) => self
                .emit
                .toast_formatted_error("DNS 解析失败", format_client_error(&err)),
            Reply::DnsHistory(list) => self.emit.send(BackendEvent::DnsResults(list)),
            Reply::ProviderList(Err(err)) => self
                .emit
                .toast_formatted_error("读取规则集失败", format_client_error(&err)),
            Reply::ProviderList(Ok(list)) => {
                jobs.batch = Some(Batch {
                    total: list.providers.len(),
                    pending: list.providers.into_keys().collect(),
                    failed: Vec::new(),
                });
                self.advance_provider_refresh(jobs, false);
            }
            Reply::Refreshed(name, result) => {
                let single = jobs.singles.remove(&name);
                if single {
                    match &result {
                        Ok(()) => self.emit.toast(
                            ToastLevel::Success,
                            format!("规则集 {name} 已更新"),
                            None,
                        ),
                        Err(err) => self
                            .emit
                            .toast_formatted_error("更新规则集失败", format_client_error(err)),
                    }
                }
                if let Some(batch) = &mut jobs.batch
                    && batch.pending.remove(&name)
                    && let Err(err) = &result
                {
                    batch.failed.push(format!("{name}: {err}"));
                }
                self.advance_provider_refresh(jobs, single && result.is_ok());
            }
            Reply::Providers(list) => self.emit.send(BackendEvent::RuleProviders(list)),
            Reply::Traffic(sample) => {
                if let Some(sample) = sample
                    && self
                        .accounting
                        .commit_sample(*sample, self.mode, &self.settings)
                        .is_none()
                {
                    return;
                }
                self.refresh_usage(UsageRefresh::Sample);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use meowoo_platform::{InMemoryCredentialStore, InMemorySystemProxy};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::time::timeout;

    const LIMIT: Duration = Duration::from_secs(2);

    struct Fixture {
        _temp: tempfile::TempDir,
        rt: BackendRuntime<InMemorySystemProxy, MacHelperInstaller, InMemoryCredentialStore>,
        jobs: QueryJobs,
        events: mpsc::Receiver<BackendEvent>,
        listener: TcpListener,
    }

    impl Fixture {
        async fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let dirs = AppDirs::from_root(temp.path().into());
            dirs.ensure_layout().unwrap();
            let settings = AppSettings {
                active_subscription_id: Some("first".into()),
                subscriptions: ["first", "second"]
                    .map(|id| SubscriptionMeta {
                        id: id.into(),
                        kind: SubscriptionKind::LocalFile,
                        ..Default::default()
                    })
                    .into(),
                ..Default::default()
            };
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client =
                CoreClient::new(ControlEndpoint::Tcp(listener.local_addr().unwrap()), None);
            let (tx, events) = mpsc::sync_channel(64);
            let emit = Arc::new(Emitter {
                tx: tx.into(),
                waker: Default::default(),
            });
            let shutdown = CancellationToken::new();
            let mut machine = CoreMachine::new();
            step_supervision_running(&mut machine, "0.30.0".into(), Some(1), false);
            let rt = BackendRuntime {
                store: CoreStore::new(dirs.clone(), None),
                sysproxy_coord: SysproxyCoordinator::new(
                    Arc::new(SystemProxyService::new(InMemorySystemProxy::new())),
                    SystemProxyState::Off,
                ),
                system_hosts_path: dirs.root.join("isolated-hosts"),
                system_hosts: Default::default(),
                system_hosts_fingerprint: None,
                keychain: Default::default(),
                active_port: settings.mixed_port,
                settings,
                mode: OutboundMode::Rule,
                machine,
                managed_core: None,
                pending_under_helper: false,
                pending_core_version: None,
                helper: HelperBridge::new(
                    HelperEndpointPolicy::DisabledForIsolation {
                        reason: "query tests",
                    },
                    Arc::new(MacHelperInstaller),
                    false,
                ),
                client: Some(client),
                streams: StreamSupervisor::with_shutdown(shutdown.clone()),
                accounting: TrafficAccountingRuntime::load(
                    dirs.traffic_ledger_json.clone(),
                    unix_now(),
                ),
                delay_test: None,
                backoff_deadline: None,
                internal_tx: async_mpsc::channel(8).0,
                app_updater: AppUpdateRuntime::new(&dirs, false, false, &emit),
                core_updates: Default::default(),
                subscriptions: SubscriptionJobs::with_shutdown(shutdown.clone()),
                rule_provider_refresh: None,
                shutdown,
                dirs,
                emit,
            };
            let mut jobs = QueryJobs::default();
            rt.reconcile_queries(&mut jobs);
            Self {
                _temp: temp,
                rt,
                jobs,
                events,
                listener,
            }
        }

        async fn command(&mut self, cmd: UiCommand) {
            timeout(LIMIT, self.rt.dispatch_command(cmd, &mut self.jobs))
                .await
                .unwrap();
            self.rt.reconcile_queries(&mut self.jobs);
        }

        async fn serve(&self, path: &str, body: &str) {
            respond(Self::request(&self.listener, path).await, body).await;
        }

        async fn request(listener: &TcpListener, path: &str) -> TcpStream {
            timeout(LIMIT, async {
                let (socket, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(socket);
                let mut request = String::new();
                while !request.ends_with("\r\n\r\n") {
                    assert_ne!(reader.read_line(&mut request).await.unwrap(), 0);
                }
                assert!(request.starts_with(path), "{request}");
                let len = request
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find_map(|(key, value)| {
                        key.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or_default();
                reader.read_exact(&mut vec![0; len]).await.unwrap();
                reader.into_inner()
            })
            .await
            .unwrap()
        }

        async fn wait_for_reply(&self, slot: Slot) {
            timeout(LIMIT, async {
                while !self.jobs.active[&slot].is_finished() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        }

        async fn receive(&mut self) {
            let reply = timeout(LIMIT, self.jobs.next()).await.unwrap();
            self.rt.complete_query(&mut self.jobs, reply);
        }
    }

    async fn respond(mut socket: TcpStream, body: &str) {
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(response.as_bytes()).await.unwrap();
    }

    #[tokio::test]
    async fn stalled_queries_allow_commands_and_only_latest_dns_answer_is_emitted() {
        let mut f = Fixture::new().await;
        f.command(UiCommand::QueryDns("old.test".into())).await;
        let old = Fixture::request(&f.listener, "POST /dns/query ").await;
        f.command(UiCommand::RefreshRuleProvider("local".into()))
            .await;
        let _refresh = Fixture::request(&f.listener, "PUT /providers/rules/local ").await;
        f.rt.poll_usage(&mut f.jobs);
        f.serve("GET /connections ", r#"{"downloadTotal":10}"#)
            .await;
        let _stats = Fixture::request(&f.listener, "GET /statistics ").await;
        f.rt.poll_usage(&mut f.jobs);
        f.command(UiCommand::SetPrivacyMode(true)).await;
        assert!(matches!(
            f.events.try_recv(),
            Ok(BackendEvent::PrivacyMode { enabled: true, .. })
        ));
        respond(old, "{}").await;
        f.wait_for_reply(Slot::Dns).await;
        f.command(UiCommand::QueryDns("latest.test".into())).await;
        f.serve("POST /dns/query ", "{}").await;
        f.receive().await;
        assert!(
            matches!(f.events.try_recv(), Ok(BackendEvent::DnsQueryAnswer(a)) if a.name == "latest.test")
        );
        f.serve("GET /dns/results?", "[]").await;
        f.receive().await;
        assert!(
            matches!(f.events.try_recv(), Ok(BackendEvent::DnsResults(list)) if list.is_empty())
        );
    }

    #[tokio::test]
    async fn queued_dns_answers_expire_on_core_change_and_subscription_round_trip() {
        let mut f = Fixture::new().await;
        for change_core in [true, false] {
            f.command(UiCommand::QueryDns("expired.test".into())).await;
            f.serve("POST /dns/query ", "{}").await;
            f.wait_for_reply(Slot::Dns).await;
            if change_core {
                step_supervision_running(&mut f.rt.machine, "0.30.0".into(), Some(2), false);
            } else {
                f.rt.settings.active_subscription_id = Some("second".into());
                f.rt.reconcile_queries(&mut f.jobs);
                f.rt.settings.active_subscription_id = Some("first".into());
            }
            f.rt.reconcile_queries(&mut f.jobs);
            f.rt.poll_usage(&mut f.jobs);
            f.serve("GET /connections ", "{}").await;
            f.receive().await;
            assert!(
                !f.events
                    .try_iter()
                    .any(|event| matches!(event, BackendEvent::DnsQueryAnswer(_)))
            );
        }
    }

    #[tokio::test]
    async fn single_and_batch_share_a_put_and_announce_both_results() {
        let mut f = Fixture::new().await;
        f.command(UiCommand::RefreshRuleProvider("a".into())).await;
        let single = Fixture::request(&f.listener, "PUT /providers/rules/a ").await;
        f.command(UiCommand::RefreshAllRuleProviders).await;
        let providers = r#"{"providers":{"a":{},"b":{}}}"#;
        f.serve("GET /providers/rules ", providers).await;
        f.receive().await;
        f.serve("PUT /providers/rules/b ", "{}").await;
        f.receive().await;
        respond(single, "{}").await;
        f.receive().await;
        f.serve("GET /providers/rules ", providers).await;
        f.receive().await;
        let mut titles = Vec::new();
        let mut counts = Vec::new();
        for ev in f.events.try_iter() {
            match ev {
                BackendEvent::Toast(t) => titles.push(t.title),
                BackendEvent::RuleProviders(snapshot) => counts.push(snapshot.providers.len()),
                _ => {}
            }
        }
        assert_eq!(titles, ["规则集 a 已更新", "已更新全部 2 个规则集"]);
        assert_eq!(counts, [2]);
    }

    #[tokio::test]
    async fn hidden_poll_updates_tray_and_shutdown_drops_pending_requests() {
        let mut f = Fixture::new().await;
        let (sender, receiver) = mpsc::channel();
        f.rt.accounting.tray_usage = Some(Box::new(move |summary| {
            sender
                .send(summary.subscription_usages["first"].cycle_weighted_proxy_bytes)
                .unwrap();
        }));
        f.rt.streams.visibility.main_visible = false;
        f.rt.mode = OutboundMode::Global;
        f.rt.poll_usage(&mut f.jobs);
        f.serve("GET /connections ", r#"{"downloadTotal":100}"#)
            .await;
        f.receive().await;
        assert_eq!(receiver.try_recv().unwrap(), 100);
        assert!(f.events.try_recv().is_err());

        f.rt.poll_usage(&mut f.jobs);
        let _poll = Fixture::request(&f.listener, "GET /connections ").await;
        f.command(UiCommand::RefreshAllRuleProviders).await;
        let _providers = Fixture::request(&f.listener, "GET /providers/rules ").await;
        f.rt.shutdown.cancel();
        timeout(LIMIT, f.jobs.shutdown()).await.unwrap();
        drop(f.rt);
        assert!(matches!(
            f.events.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
    }

    #[tokio::test]
    async fn saved_multiplier_and_billing_cycle_invalidate_pending_samples() {
        let mut f = Fixture::new().await;
        let body = r#"{"downloadTotal":100,"connections":[{"id":"a","chains":["香港 2x"],"download":100}]}"#;
        for change in ["multiplier", "day", "offset"] {
            f.rt.poll_usage(&mut f.jobs);
            f.serve("GET /connections ", body).await;
            let old = timeout(LIMIT, f.jobs.next()).await.unwrap();
            let mut next = f.rt.settings.clone();
            let cfg = next.usage_estimate_mut(Some("first"));
            match change {
                "multiplier" => cfg.auto_parse_multiplier = false,
                "day" => cfg.reset_day = 15,
                _ => cfg.reset_offset = 480.into(),
            }
            let prefs = meowoo_model::UsagePreferences {
                quota_bytes: 10000,
                reset_day: cfg.reset_day,
                reset_offset: cfg.reset_offset,
                auto_parse_multiplier: cfg.auto_parse_multiplier,
                alerts_enabled: cfg.alerts_enabled,
                system_notifications_enabled: cfg.system_notifications_enabled,
                alert_thresholds_pct: cfg.alert_thresholds_pct.clone(),
            };
            prefs.apply_to(cfg, unix_now()).unwrap();
            f.command(UiCommand::SaveUsagePreferences {
                request_id: 1,
                subscription_id: "first".into(),
                preferences: Some(prefs),
            })
            .await;
            assert_eq!(f.rt.settings.usage_estimate("first"), Some(&*cfg));
            f.rt.complete_query(&mut f.jobs, old);
            let summary =
                f.rt.accounting
                    .next_summary_to_emit(true, true, unix_now(), &f.rt.settings)
                    .unwrap();
            assert_eq!(summary.today.proxy_down, 0, "{change}");
        }
        f.rt.poll_usage(&mut f.jobs);
        f.serve("GET /connections ", body).await;
        f.receive().await;
        let summary =
            f.rt.accounting
                .next_summary_to_emit(true, true, unix_now(), &f.rt.settings)
                .unwrap();
        assert_eq!(summary.today.proxy_down, 100);
        assert_eq!(
            summary.subscription_usages["first"].cycle_weighted_proxy_bytes,
            100
        );
    }

    #[tokio::test]
    async fn late_poll_cannot_rewind_the_final_subscription_sample() {
        let mut f = Fixture::new().await;
        f.rt.mode = OutboundMode::Global;
        f.rt.poll_usage(&mut f.jobs);
        f.serve("GET /connections ", r#"{"downloadTotal":80}"#)
            .await;
        let old = timeout(LIMIT, f.jobs.next()).await.unwrap();
        let client = f.rt.client.clone().unwrap();
        let now = unix_now();
        let socket = async {
            let request = Fixture::request(&f.listener, "GET /connections ").await;
            respond(request, r#"{"downloadTotal":100}"#).await;
        };
        let final_sample =
            f.rt.accounting
                .finish_subscription_interval(&client, f.rt.mode, &f.rt.settings, now);
        tokio::join!(socket, final_sample);
        f.rt.complete_query(&mut f.jobs, old);
        f.rt.settings.active_subscription_id = Some("second".into());
        f.rt.reconcile_queries(&mut f.jobs);
        f.rt.poll_usage(&mut f.jobs);
        f.serve("GET /connections ", r#"{"downloadTotal":125}"#)
            .await;
        f.receive().await;
        let summary =
            f.rt.accounting
                .next_summary_to_emit(true, true, unix_now(), &f.rt.settings)
                .unwrap();
        assert_eq!(summary.today.proxy_down, 125);
        assert_eq!(
            summary.subscription_usages["first"].cycle_weighted_proxy_bytes,
            100
        );
        assert_eq!(
            summary.subscription_usages["second"].cycle_weighted_proxy_bytes,
            25
        );
    }
}
