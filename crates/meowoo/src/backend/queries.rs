use super::*;

use std::collections::BTreeSet;

use crate::traffic_accounting::TrafficSample;
use meowoo_model::{CoreSession, DnsQueryAnswer, DnsResultEntry, RuleProvidersSnapshot};
use tokio::task::{AbortHandle, JoinSet};

const RULE_PROVIDER_REFRESH_CONCURRENCY: usize = 4;

struct Scope {
    session: CoreSession,
    endpoint: ControlEndpoint,
    subscription: Option<String>,
}

#[derive(PartialEq, Eq)]
enum Slot {
    Dns,
    ProviderList,
    Refresh(Arc<str>),
    ProviderSnapshot,
    Traffic(u64, OutboundMode),
}

pub(super) enum Reply {
    Dns(Result<DnsQueryAnswer, ClientError>),
    DnsHistory(Vec<DnsResultEntry>),
    ProviderList(Result<RuleProvidersSnapshot, ClientError>),
    Refreshed(Arc<str>, Result<(), ClientError>),
    Providers(RuleProvidersSnapshot),
    Traffic(Option<Box<TrafficSample>>),
}

#[derive(Default)]
pub(super) struct QueryJobs {
    scope: Option<Scope>,
    tasks: JoinSet<Option<Reply>>,
    // Four independent queries plus at most four provider PUTs. Completion looks up by task ID.
    active: Vec<(Slot, AbortHandle)>,
    singles: BTreeSet<String>,
    batch: Option<Batch>,
}

struct Batch {
    total: usize,
    pending: BTreeSet<String>,
    failed: Vec<String>,
}

fn abort_matching(active: &mut Vec<(Slot, AbortHandle)>, matches: impl Fn(&Slot) -> bool) {
    for (_, handle) in active.extract_if(.., |(slot, _)| matches(slot)) {
        handle.abort();
    }
}

impl QueryJobs {
    fn slots(&self) -> impl Iterator<Item = &Slot> {
        self.active.iter().map(|(slot, _)| slot)
    }

    fn start(&mut self, slot: Slot, task: impl Future<Output = Option<Reply>> + Send + 'static) {
        abort_matching(&mut self.active, |key| key == &slot);
        self.active.push((slot, self.tasks.spawn(task)));
    }

    pub(super) fn cancel_providers(&mut self) {
        self.singles.clear();
        self.batch = None;
        abort_matching(&mut self.active, |slot| {
            matches!(
                slot,
                Slot::Refresh(_) | Slot::ProviderList | Slot::ProviderSnapshot
            )
        });
    }

    pub(super) async fn shutdown(&mut self) {
        self.tasks.shutdown().await;
        *self = Self::default();
    }

    pub(super) async fn next(&mut self) -> Reply {
        while let Some(result) = self.tasks.join_next_with_id().await {
            let id = joined_id(&result);
            // Aborting a task cannot retract a result already waiting in the JoinSet.
            let Some(index) = self.active.iter().position(|(_, handle)| handle.id() == id) else {
                continue;
            };
            let (slot, _) = self.active.swap_remove(index);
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
        abort_matching(&mut self.active, |slot| *slot == Slot::Dns);
    }

    fn refresh_pending(&mut self, client: &CoreClient, cancel: &CancellationToken) {
        let mut running = self
            .slots()
            .filter(|s| matches!(s, Slot::Refresh(_)))
            .count();
        let pending = self.batch.iter().flat_map(|b| &b.pending);
        for name in self.singles.iter().chain(pending) {
            if running >= RULE_PROVIDER_REFRESH_CONCURRENCY {
                break;
            }
            if self
                .slots()
                .any(|s| matches!(s, Slot::Refresh(key) if &**key == name))
            {
                continue;
            }
            let client = client.clone();
            let cancel = cancel.clone();
            let name: Arc<str> = Arc::from(name.as_str());
            let slot = Slot::Refresh(name.clone());
            let task = self.tasks.spawn(async move {
                let result = cancel
                    .run_until_cancelled(client.refresh_rule_provider(&name))
                    .await?;
                Some(Reply::Refreshed(name, result))
            });
            self.active.push((slot, task));
            running += 1;
        }
    }

    fn finish_batch(&mut self, emit: &Emitter) -> bool {
        let Some(Batch { total, failed, .. }) =
            self.batch.take_if(|batch| batch.pending.is_empty())
        else {
            return false;
        };
        if failed.is_empty() {
            emit.success(format!("已更新全部 {total} 个规则集"));
        } else {
            emit.error(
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

impl<S: BackendServices> Runtime<S> {
    pub(super) fn reconcile_queries(&mut self) {
        let jobs = &mut self.queries;
        let live = self.machine.status.live_session().zip(self.client.as_ref());
        let subscription = &self.settings.active_subscription_id;
        let current = jobs
            .scope
            .as_ref()
            .map(|s| (&s.session, &s.endpoint, &s.subscription));
        let requested = live
            .as_ref()
            .map(|(session, client)| (session, client.endpoint(), subscription));
        if current != requested {
            *jobs = QueryJobs {
                scope: live.map(|(session, client)| Scope {
                    session,
                    endpoint: client.endpoint().clone(),
                    subscription: subscription.clone(),
                }),
                ..Default::default()
            };
        }
        let visible = self.streams.is_main_visible();
        abort_matching(&mut jobs.active, |slot| match *slot {
            Slot::Traffic(version, mode) => {
                version != self.accounting.sample_version() || mode != self.mode
            }
            Slot::Dns | Slot::ProviderSnapshot => !visible,
            _ => false,
        });
    }

    pub(super) fn poll_usage(&mut self) {
        if self.queries.slots().any(|s| matches!(s, Slot::Traffic(..))) {
            return;
        }
        let Some(client) = live_client(&self.machine, &self.client) else {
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
        let slot = Slot::Traffic(self.accounting.sample_version(), self.mode);
        self.queries.start(slot, async move {
            Some(Reply::Traffic(poll.await.map(Box::new)))
        });
    }

    pub(super) fn refresh_providers(&mut self, name: Option<String>) {
        let Some(client) = live_client(&self.machine, &self.client) else {
            return;
        };
        let jobs = &mut self.queries;
        if let Some(name) = name {
            jobs.singles.insert(name);
            jobs.refresh_pending(client, &self.shutdown);
        } else {
            if jobs.batch.take().is_some() {
                abort_matching(
                    &mut jobs.active,
                    |slot| matches!(slot, Slot::Refresh(name) if !jobs.singles.contains(name.as_ref())),
                );
                jobs.refresh_pending(client, &self.shutdown);
            }
            let cancel = self.shutdown.clone();
            let client = client.clone();
            jobs.start(Slot::ProviderList, async move {
                cancel
                    .run_until_cancelled(client.rule_providers())
                    .await
                    .map(Reply::ProviderList)
            });
        }
    }

    pub(super) fn complete_query(&mut self, reply: Reply) {
        let jobs = &mut self.queries;
        let Some(client) = live_client(&self.machine, &self.client) else {
            return;
        };
        if self.shutdown.is_cancelled() {
            return;
        }
        let refresh_snapshot = match reply {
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
                return;
            }
            Reply::Dns(Err(err)) => return self.emit.error("DNS 解析失败", &err),
            Reply::DnsHistory(list) => return self.emit.send(BackendEvent::DnsResults(list)),
            Reply::ProviderList(Err(err)) => return self.emit.error("读取规则集失败", &err),
            Reply::ProviderList(Ok(list)) => {
                jobs.batch = Some(Batch {
                    total: list.providers.len(),
                    pending: list.providers.into_keys().collect(),
                    failed: Vec::new(),
                });
                jobs.finish_batch(&self.emit)
            }
            Reply::Refreshed(name, result) => {
                let single = jobs.singles.remove(name.as_ref());
                if single {
                    match &result {
                        Ok(()) => self.emit.success(format!("规则集 {name} 已更新")),
                        Err(err) => self.emit.error("更新规则集失败", err),
                    }
                }
                if let Some(batch) = &mut jobs.batch
                    && batch.pending.remove(name.as_ref())
                    && let Err(err) = &result
                {
                    batch.failed.push(format!("{name}: {err}"));
                }
                jobs.finish_batch(&self.emit) || (single && result.is_ok())
            }
            Reply::Providers(list) => return self.emit.send(BackendEvent::RuleProviders(list)),
            Reply::Traffic(sample) => {
                if let Some(sample) = sample
                    && self
                        .accounting
                        .commit_sample(*sample, self.mode, &self.settings)
                        .is_none()
                {
                    return;
                }
                return self.refresh_usage(UsageRefresh::Sample);
            }
        };
        if refresh_snapshot && self.streams.is_main_visible() {
            jobs.snapshot(client.clone());
        }
        jobs.refresh_pending(client, &self.shutdown);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::backend::tests::live_backend_update_rules::read_request;
    use meowoo_platform::{InMemoryCredentialStore, InMemorySystemProxy};
    use tokio::io::AsyncWriteExt;
    use tokio::net::{TcpListener, TcpStream};
    use tokio::time::timeout;

    const LIMIT: Duration = Duration::from_secs(2);

    struct Fixture {
        _temp: tempfile::TempDir,
        rt: BackendRuntime<InMemorySystemProxy, MacHelperInstaller, InMemoryCredentialStore>,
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
            let mut rt = BackendRuntime {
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
                pending_core: Default::default(),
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
                subscriptions: SubscriptionJobs::default(),
                queries: QueryJobs::default(),
                shutdown,
                dirs,
                emit,
            };
            rt.reconcile_queries();
            Self {
                _temp: temp,
                rt,
                events,
                listener,
            }
        }

        async fn command(&mut self, cmd: UiCommand) {
            timeout(LIMIT, self.rt.handle_command(cmd)).await.unwrap();
            self.rt.reconcile_queries();
        }

        async fn serve(&self, path: &str, body: &str) {
            respond(Self::request(&self.listener, path).await, body).await;
        }

        async fn request(listener: &TcpListener, path: &str) -> TcpStream {
            timeout(LIMIT, async {
                let (mut socket, _) = listener.accept().await.unwrap();
                let request = read_request(&mut socket).await;
                assert!(request.starts_with(path), "{request}");
                socket
            })
            .await
            .unwrap()
        }

        async fn wait_for_reply(&self, slot: Slot) {
            timeout(LIMIT, async {
                let (_, handle) = self
                    .rt
                    .queries
                    .active
                    .iter()
                    .find(|(s, _)| *s == slot)
                    .unwrap();
                while !handle.is_finished() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        }

        async fn receive(&mut self) {
            let reply = timeout(LIMIT, self.rt.queries.next()).await.unwrap();
            self.rt.complete_query(reply);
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
        f.rt.poll_usage();
        f.serve("GET /connections ", r#"{"downloadTotal":10}"#)
            .await;
        let _stats = Fixture::request(&f.listener, "GET /statistics ").await;
        f.rt.poll_usage();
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
    async fn flush_discards_queued_answers_and_only_refreshes_history_after_success() {
        let mut f = Fixture::new().await;
        for (cmd, path, level, title) in [
            (
                UiCommand::FlushDnsCache,
                "POST /cache/dns/flush ",
                ToastLevel::Success,
                "已清空 DNS 缓存",
            ),
            (
                UiCommand::FlushFakeIp,
                "POST /cache/fakeip/flush ",
                ToastLevel::Error,
                "清空 Fake-IP 失败",
            ),
        ] {
            f.command(UiCommand::QueryDns("stale.test".into())).await;
            f.serve("POST /dns/query ", "{}").await;
            f.wait_for_reply(Slot::Dns).await;
            let serve = async {
                let mut socket = Fixture::request(&f.listener, path).await;
                if level == ToastLevel::Success {
                    respond(socket, "{}").await;
                    respond(
                        Fixture::request(&f.listener, "GET /dns/results?limit=256 ").await,
                        "[]",
                    )
                    .await;
                } else {
                    socket.write_all(b"HTTP/1.1 500 Failure\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
                }
            };
            let (result, ()) = tokio::join!(timeout(LIMIT, f.rt.handle_command(cmd)), serve);
            result.unwrap();
            if level == ToastLevel::Success {
                assert!(
                    matches!(f.events.try_recv(), Ok(BackendEvent::DnsResults(list)) if list.is_empty())
                );
            }
            assert!(
                matches!(f.events.try_recv(), Ok(BackendEvent::Toast(t)) if t.level == level && t.title == title)
            );
            assert!(f.events.try_recv().is_err());
            assert!(f.rt.queries.active.is_empty());
        }
        f.command(UiCommand::QueryDns("fresh.test".into())).await;
        f.serve("POST /dns/query ", "{}").await;
        f.receive().await;
        assert!(
            matches!(f.events.try_recv(), Ok(BackendEvent::DnsQueryAnswer(a)) if a.name == "fresh.test")
        );
        f.serve("GET /dns/results?", "[]").await;
        f.receive().await;
        assert!(f.rt.queries.tasks.is_empty());
    }

    #[tokio::test]
    async fn cancelling_providers_discards_queued_results_without_losing_dns_or_traffic() {
        let mut f = Fixture::new().await;
        f.command(UiCommand::RefreshRuleProvider("old".into()))
            .await;
        f.serve("PUT /providers/rules/old ", "{}").await;
        f.wait_for_reply(Slot::Refresh("old".into())).await;
        f.command(UiCommand::RefreshAllRuleProviders).await;
        f.serve("GET /providers/rules ", r#"{"providers":{"stale":{}}}"#)
            .await;
        f.wait_for_reply(Slot::ProviderList).await;
        f.command(UiCommand::QueryDns("keep.test".into())).await;
        f.serve("POST /dns/query ", "{}").await;
        f.wait_for_reply(Slot::Dns).await;
        f.rt.poll_usage();
        let poll = Fixture::request(&f.listener, "GET /connections ").await;
        f.rt.queries.cancel_providers();
        assert!(f.rt.queries.singles.is_empty());
        assert_eq!(f.rt.queries.active.len(), 2);
        f.receive().await;
        assert!(
            matches!(f.events.try_recv(), Ok(BackendEvent::DnsQueryAnswer(a)) if a.name == "keep.test")
        );
        assert!(f.events.try_recv().is_err());
        f.serve("GET /dns/results?", "[]").await;
        f.receive().await;
        respond(poll, "{}").await;
        f.receive().await;
        assert!(f.rt.queries.active.is_empty());
        assert!(f.rt.queries.tasks.is_empty());
    }

    #[tokio::test]
    async fn mode_change_retires_a_queued_sample_and_reopens_just_one_poll_slot() {
        let mut f = Fixture::new().await;
        f.rt.poll_usage();
        let old = f.rt.accounting.sample_version();
        f.serve("GET /connections ", r#"{"downloadTotal":500}"#)
            .await;
        f.serve("GET /statistics ", "{}").await;
        f.wait_for_reply(Slot::Traffic(old, f.rt.mode)).await;
        f.rt.mode = OutboundMode::Global;
        f.rt.reconcile_queries();
        assert!(f.rt.queries.active.is_empty());
        f.rt.poll_usage();
        let current = f.rt.accounting.sample_version();
        f.rt.poll_usage();
        assert_eq!(f.rt.accounting.sample_version(), current);
        assert_eq!(f.rt.queries.active.len(), 1);
        f.serve("GET /connections ", r#"{"downloadTotal":80}"#)
            .await;
        f.receive().await;
        assert!(f.rt.queries.active.is_empty());
        let summary =
            f.rt.accounting
                .next_summary_to_emit(true, true, unix_now(), &f.rt.settings)
                .unwrap();
        assert_eq!(summary.today.proxy_down, 80);
    }

    #[tokio::test]
    async fn full_snapshot_preserves_publish_order_when_two_routes_fail() {
        let f = Fixture::new().await;
        let serve = async {
            for _ in 0..5 {
                let (mut socket, _) = f.listener.accept().await.unwrap();
                let request = read_request(&mut socket).await;
                let body = match request.split_whitespace().nth(1).unwrap() {
                    "/rules" | "/statistics" => "{}",
                    path if path.starts_with("/dns/results?") => "[]",
                    "/proxies" | "/providers/rules" => "{",
                    path => panic!("unexpected request {path}"),
                };
                respond(socket, body).await;
            }
        };
        let refresh = refresh_snapshots_for_visibility(
            f.rt.client.as_ref().unwrap(),
            UiVisibility::default(),
            &f.rt.emit,
            true,
        );
        timeout(LIMIT, async {
            let (group, ()) = tokio::join!(refresh, serve);
            assert_eq!(group, None);
        })
        .await
        .unwrap();
        assert!(matches!(f.events.try_recv(), Ok(BackendEvent::Rules(_))));
        assert!(matches!(
            f.events.try_recv(),
            Ok(BackendEvent::DnsResults(_))
        ));
        assert!(matches!(
            f.events.try_recv(),
            Ok(BackendEvent::Statistics(_))
        ));
        assert!(f.events.try_recv().is_err());
    }

    #[tokio::test]
    async fn tray_refresh_only_selects_an_import_test_group_when_a_leaf_exists() {
        let f = Fixture::new().await;
        let visibility = UiVisibility {
            main_visible: false,
            popover_visible: true,
        };
        let proxies = r#"{"proxies":{"leaf":{"name":"leaf","type":"SS"},"group":{"name":"group","type":"Selector","all":["leaf"]}}}"#;
        let direct = r#"{"proxies":{"DIRECT":{"name":"DIRECT","type":"Direct"},"group":{"name":"group","type":"Selector","all":["DIRECT"]}}}"#;
        for (body, select, expected) in [
            (proxies, true, Some("group")),
            (proxies, false, None),
            (direct, true, None),
        ] {
            let (group, ()) = tokio::join!(
                refresh_snapshots_for_visibility(
                    f.rt.client.as_ref().unwrap(),
                    visibility,
                    &f.rt.emit,
                    select
                ),
                f.serve("GET /proxies ", body)
            );
            assert_eq!(group.as_deref(), expected);
            let BackendEvent::Proxies(snapshot) = f.events.try_recv().unwrap() else {
                panic!("expected proxies")
            };
            assert_eq!(snapshot.proxies.len(), 2);
            assert!(snapshot.proxies.contains_key("group"));
            assert!(f.events.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn stable_query_scope_reuses_subscription_and_endpoint_change_expires_answers() {
        let mut f = Fixture::new().await;
        f.command(UiCommand::QueryDns("old-endpoint.test".into()))
            .await;
        f.serve("POST /dns/query ", "{}").await;
        f.wait_for_reply(Slot::Dns).await;
        let identity = |jobs: &QueryJobs| {
            jobs.scope
                .as_ref()
                .unwrap()
                .subscription
                .as_ref()
                .unwrap()
                .as_ptr()
        };
        let original = identity(&f.rt.queries);
        f.rt.reconcile_queries();
        assert_eq!(identity(&f.rt.queries), original);
        assert!(f.rt.queries.active.iter().any(|(s, _)| *s == Slot::Dns));
        let other = TcpListener::bind("127.0.0.1:0").await.unwrap();
        f.rt.client = Some(CoreClient::new(
            ControlEndpoint::Tcp(other.local_addr().unwrap()),
            None,
        ));
        f.rt.reconcile_queries();
        assert!(f.rt.queries.active.is_empty());
        assert!(f.rt.queries.tasks.is_empty());
        assert!(f.events.try_recv().is_err());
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
                f.rt.reconcile_queries();
                f.rt.settings.active_subscription_id = Some("first".into());
            }
            f.rt.reconcile_queries();
            f.rt.poll_usage();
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
    async fn replacing_a_large_batch_preserves_only_shared_puts() {
        let mut f = Fixture::new().await;
        f.rt.streams.visibility.main_visible = false;
        f.command(UiCommand::RefreshRuleProvider("a".into())).await;
        let shared = Fixture::request(&f.listener, "PUT /providers/rules/a ").await;
        f.command(UiCommand::RefreshAllRuleProviders).await;
        let providers: serde_json::Map<_, _> = (0..2048)
            .map(|i| (format!("b{i}"), serde_json::json!({})))
            .chain([("a".into(), serde_json::json!({}))])
            .collect();
        let body = serde_json::json!({"providers": providers}).to_string();
        f.serve("GET /providers/rules ", &body).await;
        f.receive().await;
        assert_eq!(f.rt.queries.active.len(), RULE_PROVIDER_REFRESH_CONCURRENCY);
        let mut held = Vec::new();
        for _ in 1..RULE_PROVIDER_REFRESH_CONCURRENCY {
            held.push(Fixture::request(&f.listener, "PUT /providers/rules/b").await);
        }
        f.command(UiCommand::RefreshAllRuleProviders).await;
        assert_eq!(f.rt.queries.active.len(), 2);
        f.serve("GET /providers/rules ", r#"{"providers":{"a":{}}}"#)
            .await;
        f.receive().await;
        respond(shared, "{}").await;
        f.receive().await;
        assert!(f.rt.queries.active.is_empty());
        let titles: Vec<_> = f
            .events
            .try_iter()
            .filter_map(|event| match event {
                BackendEvent::Toast(notice) => Some(notice.title),
                _ => None,
            })
            .collect();
        assert_eq!(titles, ["规则集 a 已更新", "已更新全部 1 个规则集"]);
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
        f.rt.poll_usage();
        f.serve("GET /connections ", r#"{"downloadTotal":100}"#)
            .await;
        f.receive().await;
        assert_eq!(receiver.try_recv().unwrap(), 100);
        assert!(f.events.try_recv().is_err());

        f.rt.poll_usage();
        let _poll = Fixture::request(&f.listener, "GET /connections ").await;
        f.command(UiCommand::RefreshAllRuleProviders).await;
        let _providers = Fixture::request(&f.listener, "GET /providers/rules ").await;
        f.rt.shutdown.cancel();
        timeout(LIMIT, f.rt.queries.shutdown()).await.unwrap();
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
            f.rt.poll_usage();
            f.serve("GET /connections ", body).await;
            let old = timeout(LIMIT, f.rt.queries.next()).await.unwrap();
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
            f.rt.complete_query(old);
            let summary =
                f.rt.accounting
                    .next_summary_to_emit(true, true, unix_now(), &f.rt.settings)
                    .unwrap();
            assert_eq!(summary.today.proxy_down, 0, "{change}");
        }
        f.rt.poll_usage();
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
        f.rt.poll_usage();
        f.serve("GET /connections ", r#"{"downloadTotal":80}"#)
            .await;
        let old = timeout(LIMIT, f.rt.queries.next()).await.unwrap();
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
        f.rt.complete_query(old);
        f.rt.settings.active_subscription_id = Some("second".into());
        f.rt.reconcile_queries();
        f.rt.poll_usage();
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
