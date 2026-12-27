use super::*;
use meowoo_model::{CoreConfigSnapshot, ProxiesSnapshot};

fn validate_dialer(
    snapshot: Option<&ProxiesSnapshot>,
    exit: &str,
    front: &str,
) -> Result<(), &'static str> {
    let available = snapshot.is_some_and(|snapshot| {
        snapshot
            .proxies
            .get(exit)
            .is_some_and(|n| n.is_chain_candidate(false))
            && snapshot
                .proxies
                .get(front)
                .is_some_and(|n| n.is_chain_candidate(true))
    });
    if !available {
        return Err("节点不可用，请刷新后重新选择");
    }
    if exit == front || front.trim().is_empty() {
        return Err("请选择不同的前置代理和出口节点");
    }
    Ok(())
}

fn mode_snapshot(
    settings: &AppSettings,
    active_port: Port,
    mode: OutboundMode,
) -> CoreConfigSnapshot {
    CoreConfigSnapshot {
        mixed_port: active_port.get(),
        allow_lan: settings.allow_lan,
        mode: mode.as_api_str().to_string(),
        log_level: settings.log_level.as_api_str().to_string(),
        ..CoreConfigSnapshot::default()
    }
}

impl<
    B: SystemProxyBackend + 'static,
    H: HelperServiceInstaller + 'static,
    K: CredentialStore + 'static,
> BackendRuntime<B, H, K>
{
    pub(super) async fn set_mode(&mut self, next_mode: OutboundMode) {
        let client = self.client.as_ref();
        let applied = if let Some(core) = client
            && let Err(err) = core.set_mode(next_mode).await
        {
            self.emit
                .toast_formatted_error("切换出站模式失败", format_client_error(&err));
            false
        } else {
            self.mode = next_mode;
            persist_session_outbound_mode(&mut self.settings, next_mode, &self.dirs, &self.emit);
            true
        };
        if !network::publish_live_config(client, &self.emit).await && applied {
            self.emit.send(BackendEvent::Config(mode_snapshot(
                &self.settings,
                self.active_port,
                next_mode,
            )));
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
            self.emit
                .toast(ToastLevel::Warning, "订阅已切换，请重新选择节点", None);
        } else if let Some(c) = self.client.as_ref() {
            ActiveDelayTest::cancel_chain(&mut self.delay_test, &self.emit);
            let selection = c.select_proxy(&group, &node).await;
            if let Err(e) = &selection {
                self.emit
                    .toast_formatted_error("切换节点失败", format_client_error(e));
            }
            if let Ok(snapshot) = c.proxies().await {
                if selection.is_ok()
                    && snapshot
                        .proxies
                        .get(&node)
                        .is_some_and(meowoo_model::ProxyNode::is_leaf_node)
                    && self.settings.recent_nodes().first() != Some(&node)
                {
                    edit_settings(&self.dirs, &mut self.settings, &self.emit, |next| {
                        next.record_recent_node(&node);
                    });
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
            self.emit
                .toast(ToastLevel::Warning, "订阅已切换，请重新选择节点", None);
            return;
        }
        if let Some(front) = front.as_deref() {
            let current = match &self.client {
                Some(core) => core.proxies().await.ok(),
                None => None,
            };
            if let Err(message) = validate_dialer(current.as_ref(), &exit, front) {
                self.emit.toast(ToastLevel::Warning, message, None);
                return;
            }
        }
        let mut candidate = self.settings.clone();
        if let Some(front) = front {
            candidate.set_dialer_override(subscription_id, exit, front);
        } else {
            candidate.remove_dialer_override(&subscription_id, &exit);
        }
        if self
            .commit_settings(candidate, SettingsChange::Edit)
            .await
            .is_some()
        {
            self.emit.toast(ToastLevel::Success, "链式代理已更新", None);
        }
    }

    pub(super) fn test_delay(
        &mut self,
        subscription_id: Option<String>,
        group: String,
        origin: DelayTestOrigin,
    ) {
        if subscription_id != self.settings.active_subscription_id {
            self.emit
                .toast(ToastLevel::Warning, "订阅已切换，请重新测速", None);
            return;
        }
        spawn_group_delay_test(
            self.client.as_ref(),
            &mut self.delay_test,
            &self.shutdown,
            &self.emit,
            group,
            origin,
        );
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
        let config = mode_snapshot(&settings, Port::DEV_MIXED, OutboundMode::Global);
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
