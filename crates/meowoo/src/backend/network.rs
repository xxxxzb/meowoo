use super::*;

pub(super) enum Reload {
    Manual,
    HostsChanged,
}

impl<S: BackendServices> Runtime<S> {
    pub(super) async fn publish_live_config(&self) -> bool {
        let Some(core) = &self.client else {
            return false;
        };
        self.emit
            .snapshot(core.configs().await.ok(), BackendEvent::Config)
    }

    pub(super) async fn set_mixed_port(&mut self, new_port: Port) {
        let old_port = self.active_port;
        if !self.machine.status.is_running() {
            self.publish_settings();
            self.emit.warn("请等待内核运行后再切换端口");
            return;
        }
        if new_port == old_port {
            self.set_field(|s| &mut s.mixed_port, new_port);
            return;
        }
        if !is_loopback_port_free(new_port.get()) {
            self.publish_settings();
            self.emit.toast(
                ToastLevel::Error,
                format!("端口 {} 已被占用", new_port.get()),
                None,
            );
            self.publish_live_config().await;
            return;
        }

        // meow 0.30.0 does not rebind mixed-port on PUT /configs.
        let outcome = match self.restart_core_on_port(new_port, old_port).await {
            Ok(outcome) => outcome,
            Err(err) => return self.port_change_failed(old_port, err).await,
        };
        self.active_port = new_port;
        self.invalidate_route(false);
        let saved = self.set_field(|s| &mut s.mixed_port, new_port);
        self.emit.send(BackendEvent::ActivePort(new_port));
        let proxy_updated = self
            .sysproxy_coord
            .settle_for_port_change(old_port.get(), new_port.get(), &self.emit)
            .await;
        self.publish_live_config().await;
        if let Some(core) = self.client.as_ref() {
            let _ =
                refresh_snapshots_for_visibility(core, self.streams.visibility, &self.emit, false)
                    .await;
        }
        if saved && proxy_updated && outcome == PortChangeOutcome::Applied {
            self.emit
                .success(format!("代理端口已切换为 {}", new_port.get()));
        }
    }

    async fn port_change_failed(&mut self, old_port: Port, err: String) {
        self.publish_settings();
        let summary = if self.client.is_none() {
            self.sysproxy_coord
                .suspend(old_port.get(), &self.emit)
                .await;
            self.step_core(CoreEvent::ProcessExited {
                code: None,
                reason: err.clone(),
            })
            .await;
            "原端口恢复失败，正在重试启动内核。"
        } else {
            "未能切换端口，请检查配置和端口占用。"
        };
        self.emit.explain("修改代理端口失败", summary, &err);
        self.publish_live_config().await;
    }

    pub(super) async fn apply_edit(&mut self, next: AppSettings, success: &str) -> bool {
        let applied = self
            .commit_settings(next, SettingsChange::Edit)
            .await
            .is_some();
        if applied {
            self.emit.success(success);
        }
        applied
    }

    pub(super) async fn edit_network(
        &mut self,
        restore_config: bool,
        edit: impl FnOnce(&mut AppSettings),
    ) {
        let mut next = self.settings.clone();
        edit(&mut next);
        if self
            .commit_settings(next, SettingsChange::Edit)
            .await
            .is_none()
        {
            self.publish_settings();
            if restore_config {
                self.publish_live_config().await;
            }
        }
    }

    pub(super) fn set_system_proxy_bypass(&mut self, raw_entries: Vec<String>) {
        let normalized = match validate_system_proxy_bypass_entries(&raw_entries) {
            Ok(valid) => valid,
            Err(err) => {
                self.publish_settings();
                self.emit.explain(
                    "系统代理绕过列表格式无效",
                    &err.user_summary_zh(),
                    &err.to_string(),
                );
                return;
            }
        };
        if !self.set_field(|s| &mut s.system_proxy_bypass, normalized) {
            return;
        }
        if !self.sync_bypass(UpdateBypassOrigin::User) {
            if self.sysproxy_coord.latest_expected_enabled() {
                self.emit.success("系统代理绕过列表已是最新");
            } else {
                self.emit.bypass_saved();
            }
        }
    }

    fn sync_bypass(&mut self, origin: UpdateBypassOrigin) -> bool {
        let bypass = merge_effective_system_proxy_bypass(
            &self.settings.system_proxy_bypass,
            &self.system_hosts.routing_domains,
        );
        self.sysproxy_coord
            .update_effective_bypass(bypass, self.active_port.get(), origin)
    }

    pub(super) async fn reload_config(&mut self, trigger: Reload) {
        let fingerprint = system_hosts_fingerprint(&self.system_hosts_path);
        let automatic = matches!(trigger, Reload::HostsChanged);
        if automatic && fingerprint == self.system_hosts_fingerprint {
            return;
        }
        let hosts = fingerprint
            .as_ref()
            .map(|_| read_system_hosts_from_path(&self.system_hosts_path))
            .unwrap_or_default();
        if automatic && hosts == self.system_hosts {
            self.system_hosts_fingerprint = fingerprint;
            return;
        }
        let previous = std::mem::replace(&mut self.system_hosts, hosts);
        let applied = match trigger {
            Reload::Manual => self.reload_profile().await,
            Reload::HostsChanged => self
                .hot_apply_system_hosts_update()
                .await
                .inspect_err(
                    |err| warn!(error = %err, "failed to hot-apply updated /etc/hosts config"),
                )
                .is_ok(),
        };
        if !applied {
            self.system_hosts = previous;
            return;
        }
        self.system_hosts_fingerprint = fingerprint;
        self.emit.send(BackendEvent::SystemHostsRuleCount(
            self.system_hosts.routing_domains.len(),
        ));
        self.sync_bypass(UpdateBypassOrigin::SystemHostsSync);
    }

    async fn reload_profile(&mut self) -> bool {
        if let Some(sub) = self.settings.active_subscription()
            && sub.kind == SubscriptionKind::LocalFile
            && (sub.has_local_source || read_local_profile_source(&self.dirs, &sub.id).is_some())
        {
            let sub_id = sub.id.clone();
            self.sync_local_profile_from_source(&sub_id, LocalSyncTrigger::ReloadConfig)
                .await
        } else {
            self.apply_edit(self.settings.clone(), "配置已重新载入")
                .await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use meowoo_model::{DnsConfigStrategy, DnsMode};

    #[tokio::test]
    async fn network_edits_preserve_the_configured_port_and_other_preferences() {
        let (_temp, mut rt, _events) = super::super::tests::validated_runtime();
        let next = AppSettings {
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
        rt.settings = next.clone();
        for edit in [
            UiCommand::SetAllowLan(true),
            UiCommand::SetDnsStrategy(DnsConfigStrategy::Override),
            UiCommand::SetIpv6(!next.ipv6),
            UiCommand::SetDnsMode(DnsMode::RedirHost),
            UiCommand::SetDnsUpstream("1.1.1.1".into()),
        ] {
            rt.handle_command(edit).await;
        }
        assert_eq!(rt.settings, expected);
        assert_eq!(
            crate::load_settings_with_env(&rt.dirs, false, None),
            expected
        );
    }
}
