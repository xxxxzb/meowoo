use super::*;
use meowoo_model::SubscriptionSourceInputKind as InputKind;

fn clean_source(source: &str) -> &str {
    source.trim().trim_start_matches('\u{feff}').trim()
}

async fn remote_source<K: CredentialStore + 'static>(
    keychain: &Arc<K>,
    id: &str,
    emit: &Emitter,
) -> Result<Option<String>, ()> {
    meowoo_platform::keychain::load_async(Arc::clone(keychain), format!("subscription:{id}"))
        .await
        .map_err(|err| {
            emit.toast_formatted_error("读取系统钥匙串失败", format_keychain_error(&err))
        })
}

async fn remove_sources<K: CredentialStore + 'static>(
    dirs: &AppDirs,
    keychain: &Arc<K>,
    id: &str,
    kind: SubscriptionKind,
) -> Result<(), ()> {
    let mut failed = kind == SubscriptionKind::Remote
        && meowoo_platform::keychain::delete_async(
            Arc::clone(keychain),
            format!("subscription:{id}"),
        )
        .await
        .is_err();
    for path in [dirs.profile_path(id), dirs.profile_source_path(id)] {
        if let Err(err) = std::fs::remove_file(path) {
            failed |= err.kind() != std::io::ErrorKind::NotFound;
        }
    }
    if failed { Err(()) } else { Ok(()) }
}

enum EditOutcome {
    Finished,
    Renamed,
    Downloading,
}

struct LocalReplacement {
    file: Option<(PathBuf, String)>,
    body: String,
    node_count: usize,
}

impl LocalReplacement {
    fn update_settings(
        &self,
        next: &mut AppSettings,
        id: &str,
        name: String,
        now: u64,
    ) -> Result<(), &'static str> {
        let sub = next.rename_subscription(id, name).ok_or("未找到对应订阅")?;
        sub.kind = SubscriptionKind::LocalFile;
        let node_count = self.node_count;
        sub.node_count = node_count;
        sub.has_local_source = self.file.is_some();
        if let Some((_, label)) = &self.file {
            sub.source_label.clone_from(label);
            sub.mark_updated("刚刚同步", now);
        } else {
            sub.source_label = format!("{node_count} 个导入节点");
            sub.mark_updated("刚刚更新", now);
        }
        sub.used_bytes = None;
        sub.total_bytes = None;
        sub.expire_date = None;
        sub.userinfo_synced_at_unix = None;
        sub.usage_sync_error = None;
        if let Some(cfg) = next.existing_usage_estimate_mut(id) {
            cfg.calibration = None;
        }
        Ok(())
    }
}

enum SourceChange {
    Unlink,
    Link(Option<PathBuf>),
}

impl SourceChange {
    fn stage(dirs: &AppDirs, id: &str, path: Option<&Path>) -> std::io::Result<Self> {
        let Some(path) = path else {
            return Ok(Self::Unlink);
        };
        let previous = read_local_profile_source(dirs, id);
        write_local_profile_source(dirs, id, path)?;
        Ok(Self::Link(previous))
    }

    fn finish(self, dirs: &AppDirs, id: &str, committed: bool) {
        match (self, committed) {
            (Self::Link(Some(path)), false) => {
                let _ = write_local_profile_source(dirs, id, &path);
            }
            (Self::Link(None), false) | (Self::Unlink, true) => {
                let _ = std::fs::remove_file(dirs.profile_source_path(id));
            }
            (Self::Link(_), true) | (Self::Unlink, false) => {}
        }
    }
}

impl<
    B: SystemProxyBackend + 'static,
    H: HelperServiceInstaller + 'static,
    K: CredentialStore + 'static,
> BackendRuntime<B, H, K>
{
    pub(super) async fn preview_subscription(&mut self, request_id: u64, source: String) {
        self.subscriptions.discard_preview(None);
        let source = clean_source(&source);
        match meowoo_model::validate_subscription_input(source) {
            Ok(kind) => {
                self.start_import(kind, source.to_owned(), String::new(), Some(request_id))
                    .await
            }
            Err(error) => self.emit.send(BackendEvent::SubscriptionPreview {
                request_id,
                result: Err(error.into()),
            }),
        }
    }

    pub(super) async fn switch_subscription(&mut self, id: String) {
        let validation = match read_profile(&self.dirs, &id) {
            Ok(yaml) => {
                validate_candidate_profile(
                    &self.dirs,
                    &self.store,
                    &self.settings,
                    self.active_port,
                    self.mode,
                    &yaml,
                    Some(&id),
                    &self.system_hosts,
                )
                .await
            }
            Err(reason) => Err(format_text_error(
                "无法读取目标订阅，请重新同步或导入订阅。",
                &sanitize_validation_error(&reason, &self.dirs),
            )),
        };
        if let Err(err) = validation {
            self.emit
                .toast_formatted_error("切换订阅失败（已保留当前订阅）", err);
            self.publish_subscriptions();
            return;
        }
        let mut next = self.settings.clone();
        next.active_subscription_id = Some(id);
        if let Some(applied) = self.commit_settings(next, SettingsChange::Switch).await {
            self.subscriptions.preserve_selection();
            self.publish_subscriptions();
            if !applied.usage_alerted {
                self.emit.toast(ToastLevel::Success, "已切换订阅", None);
            }
            self.refresh_usage(UsageRefresh::Snapshot);
        } else {
            self.publish_subscriptions();
        }
    }

    pub(super) async fn refresh_subscription(&mut self, id: String) {
        let Some(kind) = self
            .settings
            .subscriptions
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.kind)
        else {
            self.emit.toast(ToastLevel::Error, "未找到对应订阅", None);
            return;
        };
        if kind == SubscriptionKind::LocalFile {
            self.sync_local_profile_from_source(&id, LocalSyncTrigger::RefreshCard)
                .await;
            return;
        }
        self.subscriptions.cancel_refresh(&id);
        let url = match remote_source(&self.keychain, &id, &self.emit).await {
            Ok(Some(url)) => url,
            Ok(None) => {
                self.emit
                    .toast(ToastLevel::Error, "钥匙串中未找到该订阅链接", None);
                return;
            }
            Err(()) => return,
        };
        let fetcher = match SubscriptionFetcher::new() {
            Ok(f) => f,
            Err(e) => {
                self.emit
                    .toast_formatted_error("更新订阅失败", format_config_gen_error(&e));
                return;
            }
        };
        self.subscriptions
            .start(SubscriptionRequest::Refresh(id.clone()), async move {
                let result = fetcher.fetch(&url).await;
                Download::Refresh { id, result }
            });
    }

    pub(super) async fn load_subscription_source(&self, id: String) {
        let source = match self.settings.subscriptions.iter().find(|s| s.id == id) {
            Some(sub) if sub.kind == SubscriptionKind::Remote => {
                remote_source(&self.keychain, &id, &self.emit)
                    .await
                    .ok()
                    .flatten()
            }
            Some(sub) if sub.kind == SubscriptionKind::LocalFile => {
                read_local_profile_source(&self.dirs, &id).map(|p| p.to_string_lossy().into_owned())
            }
            _ => None,
        };
        self.emit
            .send(BackendEvent::SubscriptionSourceLoaded { id, source });
    }

    pub(super) async fn edit_subscription(
        &mut self,
        id: String,
        name: String,
        source: Option<String>,
    ) {
        let result = self.try_edit(&id, name.trim(), source.as_deref()).await;
        if matches!(result, Ok(EditOutcome::Downloading)) {
            return;
        }
        let renamed = matches!(result, Ok(EditOutcome::Renamed));
        self.emit.send(BackendEvent::SubscriptionEditFinished {
            id,
            ok: result.is_ok(),
            error: result.err(),
        });
        if renamed {
            self.emit.toast(ToastLevel::Success, "已更新订阅名称", None);
            self.refresh_usage(UsageRefresh::Sample);
        }
    }

    async fn try_edit(
        &mut self,
        id: &str,
        name: &str,
        source: Option<&str>,
    ) -> Result<EditOutcome, String> {
        let source = source.map(clean_source).filter(|s| !s.is_empty());
        let existing = self
            .settings
            .subscriptions
            .iter()
            .find(|sub| sub.id == id)
            .ok_or("未找到对应订阅")
            .and_then(|sub| sub.validate_edit_name(name, source.is_some()).map(|()| sub))
            .inspect_err(|message| self.emit.toast(ToastLevel::Error, *message, None))?;
        self.subscriptions.cancel_edit(id, &self.emit);
        let Some(source) = source else {
            if existing.name == name {
                return Ok(EditOutcome::Finished);
            }
            if !edit_settings(&self.dirs, &mut self.settings, &self.emit, |next| {
                next.rename_subscription(id, name.to_owned());
            }) {
                return Err("保存设置失败".into());
            }
            self.publish_subscriptions();
            return Ok(EditOutcome::Renamed);
        };

        let kind = meowoo_model::validate_subscription_input(source)?;
        self.subscriptions.cancel_source_requests(id);
        let was_remote = existing.kind == SubscriptionKind::Remote;
        let replacement = match kind {
            InputKind::RemoteUrl => {
                self.subscriptions
                    .start_remote_edit(id, name, source, &self.emit)?;
                return Ok(EditOutcome::Downloading);
            }
            InputKind::ProxyLinks | InputKind::Yaml => {
                let (body, node_count) = self
                    .parse_and_validate_proxy_links(
                        source,
                        Some(id),
                        "节点配置校验失败（已保留原订阅）",
                    )
                    .await?;
                LocalReplacement {
                    file: None,
                    body,
                    node_count,
                }
            }
            InputKind::LocalPath => {
                let (path, label, body, node_count) = self
                    .read_and_validate_local_profile(
                        source,
                        Some(id),
                        "本地配置校验失败（已保留原订阅）",
                    )
                    .await?;
                LocalReplacement {
                    file: Some((path, label)),
                    body,
                    node_count,
                }
            }
        };
        self.replace_local_profile(id, name, replacement, was_remote)
            .await?;
        Ok(EditOutcome::Finished)
    }

    async fn replace_local_profile(
        &mut self,
        id: &str,
        name: &str,
        replacement: LocalReplacement,
        was_remote: bool,
    ) -> Result<(), String> {
        self.sample_usage(UsageRefresh::Sample).await;
        let path = replacement.file.as_ref().map(|(path, _)| path.as_path());
        let change = SourceChange::stage(&self.dirs, id, path).map_err(|err| {
            let formatted = format_io_error("记录本地源文件路径", &err);
            let message = formatted.summary.clone();
            self.emit
                .toast_formatted_error("记录本地源文件路径失败", formatted);
            message
        })?;
        let mut next = self.settings.clone();
        if let Err(message) =
            replacement.update_settings(&mut next, id, name.to_owned(), unix_now())
        {
            change.finish(&self.dirs, id, false);
            return Err(message.into());
        }
        let committed = self
            .commit_profile_refresh(id, &replacement.body, next)
            .await;
        if committed && was_remote {
            remove_import_credential(&self.keychain, id, &self.emit).await;
        }
        change.finish(&self.dirs, id, committed);
        if !committed {
            return Err("保存或应用订阅配置失败".into());
        }
        self.accounting
            .reset_subscription_calibration(id, unix_now());
        self.emit.toast(ToastLevel::Success, "订阅已更新", None);
        self.refresh_usage(UsageRefresh::Snapshot);
        Ok(())
    }

    pub(super) async fn delete_subscription(&mut self, id: String) {
        let Some(sub) = self.settings.subscriptions.iter().find(|sub| sub.id == id) else {
            self.publish_settings();
            return;
        };
        let kind = sub.kind;
        let was_active = self.settings.active_subscription_id.as_deref() == Some(id.as_str());
        let mut next = self.settings.clone();
        next.delete_subscription(&id);
        let change = if was_active {
            SettingsChange::Switch
        } else {
            SettingsChange::Persist
        };
        if self.commit_settings(next, change).await.is_none() {
            self.publish_settings();
            self.publish_subscriptions();
            return;
        }
        if was_active {
            self.subscriptions.preserve_selection();
        }
        self.subscriptions.cancel_edit(&id, &self.emit);
        self.subscriptions.cancel_source_requests(&id);
        self.accounting.remove_subscription(&id, unix_now());
        let cleanup_failed = remove_sources(&self.dirs, &self.keychain, &id, kind)
            .await
            .is_err();
        self.publish_subscriptions();
        let current = self
            .settings
            .active_subscription_id
            .as_ref()
            .and_then(|id| self.settings.subscriptions.iter().find(|sub| &sub.id == id))
            .map_or_else(
                || "默认配置".into(),
                |sub| self.settings.subscription_label(sub),
            );
        let summary = Some(format!("正在使用「{current}」"));
        if cleanup_failed {
            self.emit.toast(
                ToastLevel::Warning,
                "订阅已移除，部分本地文件或钥匙串记录未能清理",
                summary,
            );
        } else {
            self.emit.toast(ToastLevel::Success, "已删除订阅", summary);
        }
        self.refresh_usage(UsageRefresh::Snapshot);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use meowoo_model::{StatsUsageConfig, UsageCalibration};
    use meowoo_platform::InMemoryCredentialStore;

    #[test]
    fn replacing_a_remote_source_clears_provider_data_but_keeps_the_subscription()
    -> Result<(), &'static str> {
        let mut settings = AppSettings {
            active_subscription_id: Some("keep".into()),
            subscriptions: vec![SubscriptionMeta {
                id: "keep".into(),
                kind: SubscriptionKind::Remote,
                name: "original".into(),
                used_bytes: Some(10),
                total_bytes: Some(100),
                expire_date: Some("2026-12-31".into()),
                userinfo_synced_at_unix: Some(20),
                usage_sync_error: Some("offline".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        *settings.usage_estimate_mut(Some("keep")) = StatsUsageConfig {
            calibration: Some(UsageCalibration::default()),
            ..Default::default()
        };
        let mut replacement = LocalReplacement {
            file: Some(("profile.yaml".into(), "profile.yaml".into())),
            body: String::new(),
            node_count: 3,
        };
        replacement.update_settings(&mut settings, "keep", "new".into(), 42)?;
        let sub = &settings.subscriptions[0];
        assert_eq!(settings.active_subscription_id.as_deref(), Some("keep"));
        assert_eq!(sub.kind, SubscriptionKind::LocalFile);
        assert_eq!(sub.name, "new");
        assert_eq!(sub.source_label, "profile.yaml");
        assert!(sub.can_refresh());
        assert_eq!(sub.updated_at_unix, Some(42));
        assert_eq!(
            (sub.used_bytes, sub.total_bytes, sub.userinfo_synced_at_unix),
            (None, None, None)
        );
        assert!(sub.expire_date.is_none() && sub.usage_sync_error.is_none());
        assert!(
            settings
                .usage_estimate_for(Some("keep"))
                .calibration
                .is_none()
        );

        replacement.file = None;
        replacement.update_settings(&mut settings, "keep", "pasted".into(), 43)?;
        let sub = &settings.subscriptions[0];
        assert!(!sub.can_refresh());
        assert_eq!(sub.source_label, "3 个导入节点");
        Ok(())
    }

    #[test]
    fn linked_and_pasted_edits_keep_the_previous_source_until_commit() -> std::io::Result<()> {
        let temp = tempfile::tempdir()?;
        let dirs = AppDirs::from_root(temp.path().into());
        dirs.ensure_layout()?;
        let old = dirs.root.join("old.yaml");
        let new = dirs.root.join("new.yaml");
        SourceChange::stage(&dirs, "id", Some(&new))?.finish(&dirs, "id", false);
        assert!(!dirs.profile_source_path("id").exists());
        write_local_profile_source(&dirs, "id", &old)?;
        SourceChange::stage(&dirs, "id", Some(&new))?.finish(&dirs, "id", false);
        assert_eq!(read_local_profile_source(&dirs, "id"), Some(old));
        SourceChange::stage(&dirs, "id", Some(&new))?.finish(&dirs, "id", true);
        assert_eq!(read_local_profile_source(&dirs, "id").as_ref(), Some(&new));
        SourceChange::stage(&dirs, "id", None)?.finish(&dirs, "id", false);
        assert_eq!(read_local_profile_source(&dirs, "id"), Some(new));
        SourceChange::stage(&dirs, "id", None)?.finish(&dirs, "id", true);
        assert!(!dirs.profile_source_path("id").exists());
        Ok(())
    }

    #[tokio::test]
    async fn failed_profile_cleanup_still_removes_source_and_credential()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let dirs = AppDirs::from_root(temp.path().into());
        dirs.ensure_layout()?;
        let keychain = Arc::new(InMemoryCredentialStore::default());
        keychain.store("subscription:id", "example")?;
        std::fs::create_dir(dirs.profile_path("id"))?;
        write_local_profile_source(&dirs, "id", Path::new("old.yaml"))?;
        assert!(
            remove_sources(&dirs, &keychain, "id", SubscriptionKind::Remote)
                .await
                .is_err()
        );
        assert!(!dirs.profile_source_path("id").exists());
        assert!(keychain.load("subscription:id")?.is_none());
        Ok(())
    }
}
