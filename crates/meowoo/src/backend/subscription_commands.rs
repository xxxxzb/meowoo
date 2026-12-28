use super::*;
use meowoo_model::SubscriptionSourceInputKind as InputKind;

fn clean_source(mut source: String) -> String {
    let tail = source
        .trim_start()
        .trim_start_matches('\u{feff}')
        .trim_start();
    let offset = source.len() - tail.len();
    source.truncate(offset + tail.trim_end().len());
    if offset > 0 {
        source.drain(..offset);
    }
    source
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
    Dispatched,
}

pub(super) enum SourceChange {
    Unlink,
    Link(Option<PathBuf>),
}

impl SourceChange {
    pub(super) fn stage(dirs: &AppDirs, id: &str, path: Option<&Path>) -> std::io::Result<Self> {
        let Some(path) = path else {
            return Ok(Self::Unlink);
        };
        let previous = read_local_profile_source(dirs, id);
        write_local_profile_source(dirs, id, path)?;
        Ok(Self::Link(previous))
    }

    pub(super) fn finish(self, dirs: &AppDirs, id: &str, committed: bool) {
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

impl<S: BackendServices> Runtime<S> {
    pub(super) async fn load_source(
        &self,
        id: &str,
    ) -> Result<Option<String>, meowoo_platform::KeychainError> {
        meowoo_platform::keychain::load_async(self.keychain.clone(), format!("subscription:{id}"))
            .await
    }

    pub(super) async fn remote_source(&self, id: &str) -> Result<Option<String>, String> {
        self.load_source(id)
            .await
            .map_err(|e| self.emit.import_error("读取系统钥匙串失败", &e))
    }

    pub(super) async fn preview_subscription(&mut self, request_id: u64, source: String) {
        self.subscriptions.discard_preview(None);
        let source = clean_source(source);
        match meowoo_model::validate_subscription_input(&source) {
            Ok(kind) => {
                self.start_import(kind, source, String::new(), Some(request_id))
                    .await
            }
            Err(error) => {
                SubscriptionRequest::Import(Some(request_id)).failed(&self.emit, error.into())
            }
        }
    }

    pub(super) async fn switch_subscription(&mut self, id: String) {
        let validation = match read_profile(&self.dirs, &id) {
            Ok(yaml) => {
                self.validate_candidate_profile(
                    &mut meowoo_core_manager::config_gen::Profile::stored(yaml),
                    Some(&id),
                )
                .await
            }
            Err(reason) => Err(format_text_error(
                "无法读取目标订阅，请重新同步或导入订阅。",
                &sanitize_validation_error(&reason, &self.dirs),
            )),
        };
        if let Err(err) = validation {
            self.emit.error("切换订阅失败（已保留当前订阅）", err);
            self.publish_subscriptions();
            return;
        }
        let mut next = self.settings.clone();
        next.active_subscription_id = Some(id);
        let applied = self.commit_settings(next, SettingsChange::Switch).await;
        self.publish_subscriptions();
        if let Some(applied) = applied {
            if !applied.usage_alerted {
                self.emit.success("已切换订阅");
            }
            self.refresh_usage(UsageRefresh::Snapshot);
        }
    }

    pub(super) async fn refresh_subscription(&mut self, id: String) {
        let Some(kind) = self.settings.subscription(&id).map(|s| s.kind) else {
            self.emit.toast(ToastLevel::Error, "未找到对应订阅", None);
            return;
        };
        if kind == SubscriptionKind::LocalFile {
            self.sync_local_profile_from_source(&id, LocalSyncTrigger::RefreshCard)
                .await;
            return;
        }
        self.subscriptions.cancel_refresh(&id);
        let url = match self.remote_source(&id).await {
            Ok(Some(url)) => url,
            Ok(None) => {
                self.emit
                    .toast(ToastLevel::Error, "钥匙串中未找到该订阅链接", None);
                return;
            }
            Err(_) => return,
        };
        self.subscriptions.fetch(
            SubscriptionRequest::Refresh(id),
            url,
            String::new(),
            &self.emit,
        );
    }

    pub(super) async fn load_subscription_source(&self, id: String) {
        let source = match self.settings.subscription(&id).map(|s| s.kind) {
            Some(SubscriptionKind::Remote) => self.remote_source(&id).await.ok().flatten(),
            Some(SubscriptionKind::LocalFile) => {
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
        let result = self.try_edit(&id, name.trim(), source).await;
        if matches!(result, Ok(EditOutcome::Dispatched)) {
            return;
        }
        let renamed = matches!(result, Ok(EditOutcome::Renamed));
        self.emit.edit_finished(id, result.map(|_| ()));
        if renamed {
            self.emit.success("已更新订阅名称");
            self.refresh_usage(UsageRefresh::Sample);
        }
    }

    async fn try_edit(
        &mut self,
        id: &str,
        name: &str,
        source: Option<String>,
    ) -> Result<EditOutcome, String> {
        let source = source.map(clean_source).filter(|s| !s.is_empty());
        let existing = self
            .settings
            .subscription(id)
            .ok_or("未找到对应订阅")
            .and_then(|sub| sub.validate_edit_name(name, source.is_some()).map(|()| sub))
            .inspect_err(|message| self.emit.toast(ToastLevel::Error, *message, None))?;
        let unchanged = existing.name == name;
        self.subscriptions.cancel_edit(id, &self.emit);
        let Some(source) = source else {
            if unchanged {
                return Ok(EditOutcome::Finished);
            }
            if !self.edit_settings(|next| {
                next.rename_subscription(id, name.to_owned());
            }) {
                return Err("保存设置失败".into());
            }
            self.publish_subscriptions();
            return Ok(EditOutcome::Renamed);
        };

        let kind = meowoo_model::validate_subscription_input(&source)?;
        self.subscriptions.cancel_source_requests(id);
        if kind == InputKind::RemoteUrl {
            self.subscriptions.fetch(
                SubscriptionRequest::Edit(id.into()),
                source,
                name.into(),
                &self.emit,
            );
            return Ok(EditOutcome::Dispatched);
        }
        let replacement = self.prepare_local_profile(kind, source, Some(id)).await?;
        self.replace_subscription(id, name.to_owned(), replacement)
            .await?;
        Ok(EditOutcome::Finished)
    }

    pub(super) async fn delete_subscription(&mut self, id: String) {
        let Some(sub) = self.settings.subscription(&id) else {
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
        self.subscriptions.cancel_edit(&id, &self.emit);
        self.subscriptions.cancel_source_requests(&id);
        self.accounting.remove_subscription(&id, unix_now());
        let cleanup_failed = remove_sources(&self.dirs, &self.keychain, &id, kind)
            .await
            .is_err();
        self.publish_subscriptions();
        let current = self.settings.active_subscription().map_or_else(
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
    fn cleanup_keeps_the_owned_profile_buffer_and_matches_trim_order() {
        for raw in [
            "",
            "   ",
            " \u{feff}\u{feff} a\n b \n",
            "\u{feff} \u{feff}name",
            "配置 😀 ",
        ] {
            let source = raw.to_string();
            let buffer = source.as_ptr();
            let cleaned = clean_source(source);
            assert_eq!(cleaned.as_ptr(), buffer);
            assert_eq!(cleaned, raw.trim().trim_start_matches('\u{feff}').trim());
        }
    }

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
        let replacement = PreparedImport::local(
            InputKind::LocalPath,
            Some(("profile.yaml".into(), "profile.yaml".into())),
            String::new(),
            3,
            None,
        );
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

        let replacement =
            PreparedImport::local(InputKind::ProxyLinks, None, String::new(), 3, None);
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
