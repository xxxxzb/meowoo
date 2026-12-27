use super::*;
use meowoo_model::{DnsConfigStrategy, DnsMode};

pub(super) enum NetworkEdit {
    AllowLan(bool),
    DnsStrategy(DnsConfigStrategy),
    Ipv6(bool),
    DnsMode(DnsMode),
    DnsUpstream(String),
}

impl NetworkEdit {
    fn apply(self, settings: &mut AppSettings) {
        match self {
            Self::AllowLan(value) => settings.allow_lan = value,
            Self::DnsStrategy(strategy) => settings.dns_strategy = strategy,
            Self::Ipv6(enabled) => settings.ipv6 = enabled,
            Self::DnsMode(mode) => settings.dns_mode = mode,
            Self::DnsUpstream(upstream) => settings.dns_upstream = upstream,
        }
    }
}

pub(super) async fn publish_live_config(client: Option<&CoreClient>, emit: &Emitter) -> bool {
    if let Some(core) = client
        && let Ok(config) = core.configs().await
    {
        emit.send(BackendEvent::Config(config));
        true
    } else {
        false
    }
}

impl<
    B: SystemProxyBackend + 'static,
    H: HelperServiceInstaller + 'static,
    K: CredentialStore + 'static,
> BackendRuntime<B, H, K>
{
    pub(super) fn toggle_system_proxy(&mut self) {
        // Persist the intended state immediately: quitting before the OS write settles would
        // otherwise leave a stale expectation on disk and flip the proxy back on at launch.
        let intended = self.sysproxy_coord.toggle_for_core(
            self.machine.status.is_running(),
            self.active_port.get(),
            &self.emit,
        );
        persist_session_proxy_expectation_value(
            &mut self.settings,
            intended,
            &self.dirs,
            &self.emit,
        );
    }

    pub(super) fn force_takeover_system_proxy(&mut self) {
        if !self.machine.status.is_running() {
            self.emit
                .toast(ToastLevel::Warning, "请等待内核运行后再接管系统代理", None);
            return;
        }
        self.sysproxy_coord
            .request_force_takeover(self.active_port.get());
        persist_session_proxy_expectation_value(&mut self.settings, true, &self.dirs, &self.emit);
    }

    pub(super) async fn set_mixed_port(&mut self, new_port: Port) {
        let old_port = self.active_port;
        if !self.machine.status.is_running() {
            self.publish_settings();
            self.emit
                .toast(ToastLevel::Warning, "请等待内核运行后再切换端口", None);
            return;
        }
        if new_port == old_port {
            self.save_mixed_port(new_port);
            return;
        }
        if !is_loopback_port_free(new_port.get()) {
            self.publish_settings();
            self.emit.toast(
                ToastLevel::Error,
                format!("端口 {} 已被占用", new_port.get()),
                None,
            );
            publish_live_config(self.client.as_ref(), &self.emit).await;
            return;
        }

        // meow 0.30.0 does not rebind mixed-port on PUT /configs.
        let outcome = match self.restart_core_on_port(new_port, old_port).await {
            Ok(outcome) => outcome,
            Err(err) => {
                self.port_change_failed(old_port, err).await;
                return;
            }
        };
        self.active_port = new_port;
        self.invalidate_route(false);
        let saved = self.save_mixed_port(new_port);
        self.emit.send(BackendEvent::ActivePort(new_port));
        let proxy_updated = self
            .sysproxy_coord
            .settle_for_port_change(old_port.get(), new_port.get(), &self.emit)
            .await;
        publish_live_config(self.client.as_ref(), &self.emit).await;
        if let Some(core) = self.client.as_ref() {
            let _ =
                refresh_snapshots_for_visibility(core, self.streams.visibility(), &self.emit).await;
        }
        if saved && proxy_updated && !outcome.tun_degraded {
            self.emit.toast(
                ToastLevel::Success,
                format!("代理端口已切换为 {}", new_port.get()),
                None,
            );
        }
    }

    fn save_mixed_port(&mut self, port: Port) -> bool {
        edit_settings(&self.dirs, &mut self.settings, &self.emit, |next| {
            next.mixed_port = port
        })
    }

    async fn port_change_failed(&mut self, old_port: Port, err: String) {
        self.publish_settings();
        let summary = if self.client.is_none() {
            self.sysproxy_coord
                .suspend(old_port.get(), &self.emit)
                .await;
            let effects = self.machine.step(CoreEvent::ProcessExited {
                code: None,
                reason: err.clone(),
            });
            self.emit
                .send(BackendEvent::CoreStatus(self.machine.status.clone()));
            self.execute_effects(effects).await;
            "原端口恢复失败，正在重试启动内核。"
        } else {
            "未能切换端口，请检查配置和端口占用。"
        };
        self.emit
            .toast_formatted_error("修改代理端口失败", format_text_error(summary, &err));
        publish_live_config(self.client.as_ref(), &self.emit).await;
    }

    pub(super) async fn edit_network(&mut self, edit: NetworkEdit) {
        let restore_config = matches!(edit, NetworkEdit::AllowLan(_));
        let mut next = self.settings.clone();
        edit.apply(&mut next);
        if self
            .commit_settings(next, SettingsChange::Edit)
            .await
            .is_none()
        {
            self.publish_settings();
            if restore_config {
                publish_live_config(self.client.as_ref(), &self.emit).await;
            }
        }
    }

    pub(super) fn set_system_proxy_bypass(&mut self, raw_entries: Vec<String>) {
        let normalized = match validate_system_proxy_bypass_entries(&raw_entries) {
            Ok(valid) => valid,
            Err(err) => {
                self.publish_settings();
                self.emit.toast_formatted_error(
                    "系统代理绕过列表格式无效",
                    format_text_error(&err.user_summary_zh(), &err.to_string()),
                );
                return;
            }
        };
        if !edit_settings(&self.dirs, &mut self.settings, &self.emit, |next| {
            next.system_proxy_bypass = normalized;
        }) {
            return;
        }
        let effective = self.effective_sysproxy_bypass();
        let applied_async = self.sysproxy_coord.update_effective_bypass(
            effective,
            self.active_port.get(),
            UpdateBypassOrigin::User,
        );
        if !applied_async {
            if self.sysproxy_coord.latest_expected_enabled() {
                self.emit
                    .toast(ToastLevel::Success, "系统代理绕过列表已是最新", None);
            } else {
                self.emit.toast(
                    ToastLevel::Success,
                    "已保存系统代理绕过列表",
                    Some("开启系统代理后生效。".into()),
                );
            }
        }
    }

    pub(super) async fn reload_config(&mut self) {
        let prev_hosts = self.system_hosts.clone();
        let prev_fp = self.system_hosts_fingerprint;
        self.reload_system_hosts_from_disk();
        let active_local_sync_id = self
            .settings
            .active_subscription_id
            .as_deref()
            .and_then(|active_id| {
                self.settings
                    .subscriptions
                    .iter()
                    .find(|s| s.id == active_id && s.kind == SubscriptionKind::LocalFile)
            })
            .filter(|sub| {
                sub.has_local_source || read_local_profile_source(&self.dirs, &sub.id).is_some()
            })
            .map(|sub| sub.id.clone());

        let reloaded = if let Some(sub_id) = active_local_sync_id {
            self.sync_local_profile_from_source(&sub_id, LocalSyncTrigger::ReloadConfig)
                .await
        } else if self
            .commit_settings(self.settings.clone(), SettingsChange::Edit)
            .await
            .is_some()
        {
            self.emit.toast(ToastLevel::Success, "配置已重新载入", None);
            true
        } else {
            false
        };
        if reloaded {
            self.emit.send(BackendEvent::SystemHostsRuleCount(
                self.system_hosts.routing_domains.len(),
            ));
            let effective = self.effective_sysproxy_bypass();
            let _ = self.sysproxy_coord.update_effective_bypass(
                effective,
                self.active_port.get(),
                UpdateBypassOrigin::SystemHostsSync,
            );
        } else {
            self.system_hosts = prev_hosts;
            self.system_hosts_fingerprint = prev_fp;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_edits_preserve_the_configured_port_and_other_preferences() {
        let mut next = AppSettings {
            mixed_port: Port::DEV_MIXED,
            privacy_mode: true,
            ..Default::default()
        };
        let expected = AppSettings {
            allow_lan: true,
            dns_strategy: DnsConfigStrategy::Override,
            ipv6: !next.ipv6,
            dns_mode: DnsMode::RedirHost,
            dns_upstream: "1.1.1.1".into(),
            ..next.clone()
        };
        for edit in [
            NetworkEdit::AllowLan(true),
            NetworkEdit::DnsStrategy(DnsConfigStrategy::Override),
            NetworkEdit::Ipv6(!next.ipv6),
            NetworkEdit::DnsMode(DnsMode::RedirHost),
            NetworkEdit::DnsUpstream("1.1.1.1".into()),
        ] {
            edit.apply(&mut next);
        }
        assert_eq!(next, expected);
    }
}
