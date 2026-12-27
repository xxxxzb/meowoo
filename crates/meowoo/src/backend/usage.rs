use super::*;
use meowoo_model::UsagePreferences;

pub(super) struct SyncReceipt {
    emit: Arc<Emitter>,
    request_id: u64,
    subscription_id: String,
}

impl Drop for SyncReceipt {
    fn drop(&mut self) {
        self.emit.send(BackendEvent::SubscriptionUsageSyncFinished {
            request_id: self.request_id,
            subscription_id: std::mem::take(&mut self.subscription_id),
        });
    }
}

impl<
    B: SystemProxyBackend + 'static,
    H: HelperServiceInstaller + 'static,
    K: CredentialStore + 'static,
> BackendRuntime<B, H, K>
{
    pub(super) fn save_usage_preferences(
        &mut self,
        request_id: u64,
        subscription_id: String,
        preferences: Option<UsagePreferences>,
    ) {
        let result = self.commit_usage(&subscription_id, preferences);
        if result.is_ok() {
            self.emit
                .send(BackendEvent::Settings(Box::new(self.settings.clone())));
            self.refresh_usage(UsageRefresh::Snapshot);
        }
        self.emit.send(BackendEvent::UsagePreferencesSaved {
            request_id,
            subscription_id,
            result,
        });
    }

    fn commit_usage(
        &mut self,
        id: &str,
        preferences: Option<UsagePreferences>,
    ) -> Result<(), String> {
        if id != meowoo_model::BOOTSTRAP_RULE_SCOPE
            && !self.settings.subscriptions.iter().any(|s| s.id == id)
        {
            return Err("未找到对应订阅".into());
        }
        let now = unix_now();
        let mut next = self.settings.clone();
        let cfg = next.usage_estimate_mut(Some(id));
        if let Some(prefs) = preferences {
            prefs.apply_to(cfg, now)?;
        } else {
            cfg.quota_bytes = None;
            cfg.calibration = None;
            next.prune_default_usage_estimate(Some(id));
        }
        self.accounting
            .commit_usage_preferences(id, &self.settings, &next, now, || {
                save_settings(&self.dirs, &next)
            })
            .map_err(|err| {
                warn!(error = %err, "failed to persist usage preferences");
                "用量设置未保存，请检查本地存储后重试".to_owned()
            })?;
        self.accounting.invalidate_samples();
        self.settings = next;
        Ok(())
    }

    pub(super) async fn calibrate_usage(&mut self, subscription_id: String, used_bytes: u64) {
        let sub_id = subscription_id.trim();
        if sub_id.is_empty() {
            self.emit.toast(ToastLevel::Error, "无效的订阅标识", None);
            return;
        }
        if sub_id != meowoo_model::BOOTSTRAP_RULE_SCOPE
            && !self.settings.subscriptions.iter().any(|s| s.id == sub_id)
        {
            self.emit.toast(ToastLevel::Error, "未找到对应订阅", None);
            return;
        }
        if sub_id == self.settings.active_rule_scope_key()
            && self.machine.has_live_core()
            && let Some(core) = &self.client
            && self
                .accounting
                .sample_interval(
                    core,
                    self.mode,
                    &self.settings,
                    unix_now(),
                    ACCOUNTING_RPC_TIMEOUT,
                )
                .await
                .is_none()
        {
            self.emit
                .toast(ToastLevel::Error, "暂时无法核对流量，请重新校准", None);
            return;
        }
        let now = unix_now();
        if !self
            .accounting
            .calibrate_subscription(sub_id, used_bytes, now)
        {
            self.emit
                .toast(ToastLevel::Error, "校准未保存，请检查本地存储后重试", None);
            return;
        }
        self.subscriptions.cancel_usage(sub_id);
        if self
            .settings
            .usage_estimate(sub_id)
            .is_some_and(|cfg| cfg.calibration.is_some())
        {
            edit_settings(&self.dirs, &mut self.settings, &self.emit, |next| {
                if let Some(cfg) = next.existing_usage_estimate_mut(sub_id) {
                    cfg.calibration = None;
                }
            });
        }
        self.refresh_usage(UsageRefresh::Snapshot);
    }

    pub(super) async fn sync_usage(&mut self, request_id: u64, id: String) {
        let receipt = SyncReceipt {
            emit: Arc::clone(&self.emit),
            request_id,
            subscription_id: id.clone(),
        };
        let sub_id = id.trim().to_string();
        if sub_id.is_empty() {
            self.emit.toast(ToastLevel::Error, "无效的订阅标识", None);
            return;
        }
        let Some(sub_kind) = self
            .settings
            .subscriptions
            .iter()
            .find(|s| s.id == sub_id)
            .map(|sub| sub.kind)
        else {
            self.emit.toast(ToastLevel::Error, "未找到对应订阅", None);
            return;
        };
        if sub_kind != SubscriptionKind::Remote {
            self.emit.toast(
                ToastLevel::Error,
                "本地配置不支持远端流量同步",
                Some("请在输入框填写当前已用 GB 后手动校准。".into()),
            );
            return;
        }

        self.subscriptions.cancel_usage(&sub_id);
        // Drain pending /connections delta first so pre-sync traffic is attributed cleanly.
        self.sample_usage(UsageRefresh::Sample).await;
        let now = unix_now();

        let url = match meowoo_platform::keychain::load_async(
            Arc::clone(&self.keychain),
            format!("subscription:{sub_id}"),
        )
        .await
        {
            Ok(Some(url)) => url,
            Ok(None) => {
                if !self.degrade_subscription_usage_to_local(&sub_id, "未找到订阅链接", now, None)
                {
                    return;
                }
                self.emit.toast(
                    ToastLevel::Error,
                    "订阅用量同步失败，已转为本地估算",
                    Some(
                        "系统钥匙串中未找到该订阅链接，已保留上次已知基准并继续累加本地代理流量。"
                            .into(),
                    ),
                );
                return;
            }
            Err(e) => {
                let formatted = format_keychain_error(&e);
                if !self.degrade_subscription_usage_to_local(&sub_id, "无法读取订阅链接", now, None)
                {
                    return;
                }
                self.emit.toast_formatted_error(
                    "订阅用量同步失败，已转为本地估算",
                    FormattedError::with_detail(
                        format!(
                            "{} 已保留上次基准并按本地代理流量继续估算。",
                            formatted.summary
                        ),
                        formatted.detail.unwrap_or_default(),
                    ),
                );
                return;
            }
        };

        let fetcher = match SubscriptionFetcher::new() {
            Ok(f) => f,
            Err(e) => {
                let formatted = format_config_gen_error(&e);
                if !self.degrade_subscription_usage_to_local(
                    &sub_id,
                    "初始化同步请求失败",
                    now,
                    None,
                ) {
                    return;
                }
                self.emit
                    .toast_formatted_error("订阅用量同步失败，已转为本地估算", formatted);
                return;
            }
        };

        self.subscriptions
            .start_usage(sub_id.clone(), receipt, async move {
                let result = fetcher.fetch_userinfo(&url).await;
                Download::Usage { id: sub_id, result }
            });
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[tokio::test]
    async fn usage_receipt_follows_cancellation_panic_and_completion() {
        let (tx, events) = std::sync::mpsc::sync_channel(16);
        let emit = Arc::new(Emitter {
            tx: tx.into(),
            waker: Default::default(),
        });
        let mut jobs = SubscriptionJobs::default();
        for request_id in 1..=3 {
            let receipt = SyncReceipt {
                emit: Arc::clone(&emit),
                request_id,
                subscription_id: "a".into(),
            };
            jobs.start_usage("a".into(), receipt, async move {
                assert_ne!(request_id, 2);
                Download::Usage {
                    id: "a".into(),
                    result: Ok(Default::default()),
                }
            });
            let task = jobs.tasks.join_next_with_id().await.unwrap();
            if request_id == 1 {
                jobs.cancel_usage("a");
            }
            let download = jobs.complete(task, &emit);
            if request_id == 3 {
                assert!(download.is_some());
                assert!(events.try_recv().is_err());
            }
            drop(download);
            assert_eq!(events.try_iter().filter(|ev| matches!(ev,BackendEvent::SubscriptionUsageSyncFinished {request_id:got, subscription_id} if *got==request_id && subscription_id=="a")).count(),1);
        }
    }
}
