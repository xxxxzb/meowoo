use super::*;
use meowoo_model::UsagePreferences;

pub(super) struct SyncReceipt {
    emit: Arc<Emitter>,
    request_id: u64,
    pub(super) subscription_id: String,
}

impl SyncReceipt {
    pub(super) fn new(emit: &Arc<Emitter>, request_id: u64, subscription_id: String) -> Self {
        Self {
            emit: Arc::clone(emit),
            request_id,
            subscription_id,
        }
    }
}

impl Drop for SyncReceipt {
    fn drop(&mut self) {
        self.emit.send(BackendEvent::SubscriptionUsageSyncFinished {
            request_id: self.request_id,
            subscription_id: std::mem::take(&mut self.subscription_id),
        });
    }
}

impl<S: BackendServices> Runtime<S> {
    pub(super) fn save_usage_preferences(
        &mut self,
        request_id: u64,
        subscription_id: String,
        preferences: Option<UsagePreferences>,
    ) {
        let result = self.commit_usage(&subscription_id, preferences);
        if result.is_ok() {
            self.publish_settings();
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
        if id != meowoo_model::BOOTSTRAP_RULE_SCOPE && self.settings.subscription(id).is_none() {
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

    fn usage_scope<'a>(&self, id: &'a str, remote: bool) -> Option<&'a str> {
        let id = id.trim();
        match id {
            "" => self.emit.toast(ToastLevel::Error, "无效的订阅标识", None),
            meowoo_model::BOOTSTRAP_RULE_SCOPE if !remote => return Some(id),
            _ => match self.settings.subscription(id) {
                None => self.emit.toast(ToastLevel::Error, "未找到对应订阅", None),
                Some(sub) if remote && sub.kind != SubscriptionKind::Remote => self.emit.toast(
                    ToastLevel::Error,
                    "本地配置不支持远端流量同步",
                    Some("请在输入框填写当前已用 GB 后手动校准。".into()),
                ),
                Some(_) => return Some(id),
            },
        }
        None
    }

    pub(super) async fn calibrate_usage(&mut self, subscription_id: String, used_bytes: u64) {
        let Some(sub_id) = self.usage_scope(&subscription_id, false) else {
            return;
        };
        if sub_id == self.settings.active_rule_scope_key()
            && !self.drain_live_usage(ACCOUNTING_RPC_TIMEOUT).await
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
            self.edit_settings(|next| {
                clear_calibration(next, sub_id);
            });
        }
        self.refresh_usage(UsageRefresh::Snapshot);
    }

    pub(super) fn usage_sync_failed(
        &mut self,
        id: &str,
        reason: &str,
        now: u64,
        error: FormattedError,
    ) {
        if self.degrade_subscription_usage_to_local(id, reason, now, None) {
            self.emit.error("订阅用量同步失败，已转为本地估算", error);
        }
    }

    pub(super) async fn sync_usage(&mut self, request_id: u64, id: String) {
        let receipt = SyncReceipt::new(&self.emit, request_id, id);
        let Some(sub_id) = self.usage_scope(&receipt.subscription_id, true) else {
            return;
        };
        self.subscriptions.cancel_usage(sub_id);
        // Drain pending /connections delta first so pre-sync traffic is attributed cleanly.
        self.sample_usage(UsageRefresh::Sample).await;
        let now = unix_now();

        let failed =
            |rt: &mut Self, reason: &str, err| rt.usage_sync_failed(sub_id, reason, now, err);
        let url = match self.load_source(sub_id).await {
            Ok(Some(url)) => url,
            Ok(None) => {
                return failed(
                    self,
                    "未找到订阅链接",
                    FormattedError::summary_only(
                        "系统钥匙串中未找到该订阅链接，已保留上次已知基准并继续累加本地代理流量。",
                    ),
                );
            }
            Err(e) => {
                let mut error = FormattedError::from(&e);
                error
                    .summary
                    .push_str(" 已保留上次基准并按本地代理流量继续估算。");
                return failed(self, "无法读取订阅链接", error);
            }
        };
        let fetcher = match SubscriptionFetcher::new() {
            Ok(f) => f,
            Err(e) => return failed(self, "初始化同步请求失败", FormattedError::from(&e)),
        };
        self.subscriptions
            .start(SubscriptionRequest::Usage(receipt), async move {
                let result = fetcher.fetch_userinfo(&url).await;
                Download::Usage(result)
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
        for id in ["a", " a "] {
            for request_id in 1..=3 {
                let receipt = SyncReceipt {
                    emit: Arc::clone(&emit),
                    request_id,
                    subscription_id: id.into(),
                };
                jobs.start(SubscriptionRequest::Usage(receipt), async move {
                    assert_ne!(request_id, 2);
                    Download::Usage(Ok(Default::default()))
                });
                let task = jobs.tasks.join_next_with_id().await.unwrap();
                if request_id == 1 {
                    jobs.cancel_usage("a");
                }
                let download = jobs.complete(task, &emit);
                if request_id == 1 {
                    assert!(download.is_none());
                }
                if request_id == 3 {
                    assert!(download.is_some());
                    assert!(events.try_recv().is_err());
                }
                if request_id == 2 {
                    assert!(
                        matches!(events.try_recv(), Ok(BackendEvent::Toast(t)) if t.title == "订阅请求异常中断")
                    );
                }
                drop(download);
                assert!(matches!(
                    events.try_recv(),
                    Ok(BackendEvent::SubscriptionUsageSyncFinished { request_id: got, subscription_id })
                        if got == request_id && subscription_id == id
                ));
                assert!(events.try_recv().is_err());
            }
        }
    }
}
