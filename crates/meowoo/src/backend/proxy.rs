use super::*;

impl<
    B: SystemProxyBackend + 'static,
    H: HelperServiceInstaller + 'static,
    K: CredentialStore + 'static,
> BackendRuntime<B, H, K>
{
    pub(super) async fn set_mode(&mut self, next_mode: OutboundMode) {
        if let Some(c) = self.client.as_ref() {
            if let Err(e) = c.set_mode(next_mode).await {
                self.emit
                    .toast_formatted_error("切换出站模式失败", format_client_error(&e));
                if let Ok(cfg) = c.configs().await {
                    self.emit.send(BackendEvent::Config(cfg));
                }
            } else {
                self.mode = next_mode;
                persist_session_outbound_mode(
                    &mut self.settings,
                    next_mode,
                    &self.dirs,
                    &self.emit,
                );
                if let Ok(cfg) = c.configs().await {
                    self.emit.send(BackendEvent::Config(cfg));
                } else {
                    self.emit
                        .send(BackendEvent::Config(meowoo_model::CoreConfigSnapshot {
                            mixed_port: self.active_port.get(),
                            allow_lan: self.settings.allow_lan,
                            mode: next_mode.as_api_str().to_string(),
                            log_level: self.settings.log_level.as_api_str().to_string(),
                            ..meowoo_model::CoreConfigSnapshot::default()
                        }));
                }
            }
        } else {
            self.mode = next_mode;
            persist_session_outbound_mode(&mut self.settings, next_mode, &self.dirs, &self.emit);
            self.emit
                .send(BackendEvent::Config(meowoo_model::CoreConfigSnapshot {
                    mixed_port: self.active_port.get(),
                    allow_lan: self.settings.allow_lan,
                    mode: next_mode.as_api_str().to_string(),
                    log_level: self.settings.log_level.as_api_str().to_string(),
                    ..meowoo_model::CoreConfigSnapshot::default()
                }));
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
        let mut candidate = self.settings.clone();
        if let Some(front) = front {
            let current = match &self.client {
                Some(core) => core.proxies().await.ok(),
                None => None,
            };
            let valid = current.as_ref().is_some_and(|snapshot| {
                snapshot
                    .proxies
                    .get(&exit)
                    .is_some_and(|n| n.is_chain_candidate(false))
                    && snapshot
                        .proxies
                        .get(&front)
                        .is_some_and(|n| n.is_chain_candidate(true))
            });
            if !valid {
                self.emit
                    .toast(ToastLevel::Warning, "节点不可用，请刷新后重新选择", None);
                return;
            }
            if exit == front || front.trim().is_empty() {
                self.emit
                    .toast(ToastLevel::Warning, "请选择不同的前置代理和出口节点", None);
                return;
            }
            candidate
                .dialer_overrides
                .entry(subscription_id)
                .or_default()
                .insert(exit, front);
        } else if let Some(map) = candidate.dialer_overrides.get_mut(&subscription_id) {
            map.remove(&exit);
            if map.is_empty() {
                candidate.dialer_overrides.remove(&subscription_id);
            }
        }
        if self
            .apply_settings_change(&candidate, self.streams.visibility())
            .await
        {
            self.settings = candidate;
            self.emit.toast(ToastLevel::Success, "链式代理已更新", None);
        }
    }

    pub(super) fn test_chain_delay(&mut self, exit: String) {
        spawn_group_delay_test(
            self.client.as_ref(),
            &mut self.delay_test,
            &self.shutdown,
            &self.emit,
            exit,
            DelayTestOrigin::Chain,
        );
    }

    pub(super) fn test_group_delay(&mut self, group: String) {
        spawn_group_delay_test(
            self.client.as_ref(),
            &mut self.delay_test,
            &self.shutdown,
            &self.emit,
            group,
            DelayTestOrigin::Manual,
        );
    }
}
