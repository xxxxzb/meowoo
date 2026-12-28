use super::*;
use meowoo_model::{CoreConfigSnapshot, ProxiesSnapshot};

impl Emitter {
    fn testing_delay(&self, group: String, testing: bool) {
        self.send(BackendEvent::GroupDelayTesting { group, testing });
    }

    pub(super) fn mode_config(&self, settings: &AppSettings, port: Port, mode: OutboundMode) {
        self.send(BackendEvent::Config(CoreConfigSnapshot {
            mixed_port: port.get(),
            allow_lan: settings.allow_lan,
            mode: mode.as_api_str().to_string(),
            log_level: settings.log_level.as_api_str().to_string(),
            ..Default::default()
        }));
    }
}

pub(super) struct ActiveDelayTest {
    group: String,
    origin: DelayTestOrigin,
    cancel: tokio_util::sync::DropGuard,
}

impl ActiveDelayTest {
    pub(super) fn cancel_chain(active: &mut Option<Self>, emit: &Emitter) {
        if let Some(test) = active.take_if(|test| test.origin == DelayTestOrigin::Chain) {
            drop(test.cancel);
            emit.testing_delay(test.group, false);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DelayTestOrigin {
    Chain,
    Manual,
    Auto,
}

fn validate_dialer(
    snapshot: Option<&ProxiesSnapshot>,
    exit: &str,
    front: &str,
) -> Result<(), &'static str> {
    let available = |name: &str, as_front| {
        snapshot
            .and_then(|s| s.proxies.get(name))
            .is_some_and(|node| node.is_chain_candidate(as_front))
    };
    if !available(exit, false) || !available(front, true) {
        return Err("节点不可用，请刷新后重新选择");
    }
    if exit == front || front.trim().is_empty() {
        return Err("请选择不同的前置代理和出口节点");
    }
    Ok(())
}

impl<S: BackendServices> Runtime<S> {
    pub(super) async fn set_mode(&mut self, next_mode: OutboundMode) {
        let applied = match &self.client {
            Some(core) => self
                .emit
                .command_ok("切换出站模式失败", core.set_mode(next_mode).await),
            None => true,
        };
        if applied {
            self.mode = next_mode;
            LAST_MODE.save(&mut self.settings, &self.dirs, &self.emit, next_mode);
        }
        if !self.publish_live_config().await && applied {
            self.emit
                .mode_config(&self.settings, self.active_port, next_mode);
        }
        self.invalidate_route(true);
    }

    pub(super) async fn select_proxy(
        &mut self,
        subscription_id: Option<String>,
        group: String,
        node: String,
    ) {
        if subscription_id != self.settings.active_subscription_id {
            self.emit.warn("订阅已切换，请重新选择节点");
        } else if let Some(c) = self.client.as_ref() {
            ActiveDelayTest::cancel_chain(&mut self.delay_test, &self.emit);
            let selected = self
                .emit
                .command_ok("切换节点失败", c.select_proxy(&group, &node).await);
            if let Ok(snapshot) = c.proxies().await {
                if selected
                    && snapshot
                        .proxies
                        .get(&node)
                        .is_some_and(meowoo_model::ProxyNode::is_leaf_node)
                    && self.settings.recent_nodes().first() != Some(&node)
                {
                    self.edit_settings(|next| next.record_recent_node(&node));
                }
                self.emit.send(BackendEvent::Proxies(snapshot));
            }
        }
        self.invalidate_route(true);
    }

    pub(super) async fn set_dialer_proxy(
        &mut self,
        subscription_id: String,
        exit: String,
        front: Option<String>,
    ) {
        if self.settings.active_subscription_id.as_ref() != Some(&subscription_id) {
            self.emit.warn("订阅已切换，请重新选择节点");
            return;
        }
        if let Some(front) = front.as_deref() {
            let current = match &self.client {
                Some(core) => core.proxies().await.ok(),
                None => None,
            };
            if let Err(message) = validate_dialer(current.as_ref(), &exit, front) {
                self.emit.warn(message);
                return;
            }
        }
        let mut candidate = self.settings.clone();
        if let Some(front) = front {
            candidate.set_dialer_override(subscription_id, exit, front);
        } else {
            candidate.remove_dialer_override(&subscription_id, &exit);
        }
        self.apply_edit(candidate, "链式代理已更新").await;
    }

    pub(super) fn test_delay(
        &mut self,
        subscription_id: Option<String>,
        group: String,
        origin: DelayTestOrigin,
    ) {
        if subscription_id != self.settings.active_subscription_id {
            self.emit.warn("订阅已切换，请重新测速");
            return;
        }
        self.start_delay(group, origin);
    }

    pub(super) fn start_delay(&mut self, group: String, origin: DelayTestOrigin) {
        // Latest-wins cancellation for repeated speed-test requests.
        if let Some(prev) = self.delay_test.take() {
            drop(prev.cancel);
            if prev.group != group {
                self.emit.testing_delay(prev.group, false);
            }
        }
        let Some(c) = self.client.clone() else {
            return self.emit.testing_delay(group, false);
        };
        let token = self.shutdown.child_token();
        self.delay_test = Some(ActiveDelayTest {
            origin,
            group: group.clone(),
            cancel: token.clone().drop_guard(),
        });
        let emit = self.emit.clone();
        emit.testing_delay(group.clone(), true);
        tokio::spawn(async move {
            // Never emit `testing: false` on cancellation: if superseded by a newer test for the same
            // group, clearing here would race and wipe out the newer test's spinner.
            let measure = async {
                if origin == DelayTestOrigin::Chain {
                    c.proxy_delay(&group, DELAY_TEST_URL, DELAY_TIMEOUT_MS)
                        .await
                        .map(Some)
                } else {
                    c.group_delay(&group, DELAY_TEST_URL, DELAY_TIMEOUT_MS)
                        .await
                        .map(|_| None)
                }
            };
            let Some(delay_res) = while_current(&token, measure).await else {
                return;
            };
            match delay_res {
                Ok(Some(0)) => emit.warn("链路测速未收到响应"),
                Ok(Some(ms)) => emit.success(format!("链路延迟 {ms} ms")),
                Err(e) if origin != DelayTestOrigin::Auto => emit.error("测速失败", &e),
                _ => {}
            }
            let Some(proxies_res) = while_current(&token, c.proxies()).await else {
                return;
            };
            emit.snapshot(proxies_res.ok(), BackendEvent::Proxies);
            emit.testing_delay(group, false);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use meowoo_model::ProxyNode;

    #[test]
    fn offline_mode_snapshot_uses_the_running_port_and_requested_mode() {
        let settings = AppSettings {
            mixed_port: Port::DEFAULT_MIXED,
            allow_lan: true,
            last_session_outbound_mode: Some(OutboundMode::Direct),
            ..Default::default()
        };
        let (tx, events) = mpsc::sync_channel(1);
        Emitter::new(tx, Default::default()).mode_config(
            &settings,
            Port::DEV_MIXED,
            OutboundMode::Global,
        );
        let Ok(BackendEvent::Config(config)) = events.try_recv() else {
            panic!("expected an offline mode snapshot");
        };
        assert_eq!(config.mixed_port, Port::DEV_MIXED.get());
        assert_eq!(config.mode, "global");
        assert!(config.allow_lan);
    }

    #[test]
    fn a_group_can_front_a_chain_but_cannot_be_its_exit() {
        let mut snapshot = ProxiesSnapshot::default();
        for (name, all) in [("leaf", None), ("group", Some(vec!["leaf".into()]))] {
            snapshot.proxies.insert(
                name.into(),
                ProxyNode {
                    name: name.into(),
                    all,
                    ..Default::default()
                },
            );
        }
        assert!(validate_dialer(Some(&snapshot), "leaf", "group").is_ok());
        assert!(validate_dialer(Some(&snapshot), "group", "leaf").is_err());
        assert!(validate_dialer(Some(&snapshot), "leaf", "leaf").is_err());
        assert!(validate_dialer(None, "leaf", "group").is_err());
    }
}
