use super::*;

impl<
    B: SystemProxyBackend + 'static,
    H: HelperServiceInstaller + 'static,
    K: CredentialStore + 'static,
> BackendRuntime<B, H, K>
{
    pub(super) async fn preview_subscription(&mut self, request_id: u64, source: String) {
        self.subscriptions.discard_preview(None);
        let source = source.trim().trim_start_matches('\u{feff}').trim();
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
        let prev_active = self.settings.active_subscription_id.clone();
        let candidate = read_profile(&self.dirs, &id);
        let validation = match candidate {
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
            self.emit.send(BackendEvent::Subscriptions(
                self.settings.subscriptions.clone(),
                prev_active,
            ));
            return;
        }
        let mut next = self.settings.clone();
        next.active_subscription_id = Some(id);
        if let Some(applied) = self
            .apply_settings_change_inner(
                SettingsChange::Switch(&mut next),
                self.streams.visibility(),
            )
            .await
        {
            self.settings = next;
            self.subscriptions.preserve_selection();
            self.emit.send(BackendEvent::Subscriptions(
                self.settings.subscriptions.clone(),
                self.settings.active_subscription_id.clone(),
            ));
            if !applied.usage_alerted {
                self.emit.toast(ToastLevel::Success, "已切换订阅", None);
            }
            self.refresh_usage(UsageRefresh::Snapshot);
        } else {
            self.emit.send(BackendEvent::Subscriptions(
                self.settings.subscriptions.clone(),
                prev_active,
            ));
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
        let url = match meowoo_platform::keychain::load_async(
            Arc::clone(&self.keychain),
            format!("subscription:{id}"),
        )
        .await
        {
            Ok(Some(url)) => url,
            Ok(None) => {
                self.emit
                    .toast(ToastLevel::Error, "钥匙串中未找到该订阅链接", None);
                return;
            }
            Err(e) => {
                self.emit
                    .toast_formatted_error("读取系统钥匙串失败", format_keychain_error(&e));
                return;
            }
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

    pub(super) async fn load_subscription_source(&mut self, id: String) {
        let source = match self.settings.subscriptions.iter().find(|s| s.id == id) {
            Some(sub) if sub.kind == SubscriptionKind::Remote => {
                match meowoo_platform::keychain::load_async(
                    Arc::clone(&self.keychain),
                    format!("subscription:{id}"),
                )
                .await
                {
                    Ok(url) => url,
                    Err(e) => {
                        self.emit
                            .toast_formatted_error("读取系统钥匙串失败", format_keychain_error(&e));
                        None
                    }
                }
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
        let Some(existing) = self
            .settings
            .subscriptions
            .iter()
            .find(|s| s.id == id)
            .cloned()
        else {
            self.emit.toast(ToastLevel::Error, "未找到对应订阅", None);
            self.emit.send(BackendEvent::SubscriptionEditFinished {
                id,
                ok: false,
                error: Some("未找到对应订阅".into()),
            });
            return;
        };
        let new_name = name.trim().to_string();
        let new_source = source
            .map(|s| s.trim().trim_start_matches('\u{feff}').trim().to_string())
            .filter(|s| !s.is_empty());
        if let Err(message) = existing.validate_edit_name(&new_name, new_source.is_some()) {
            self.emit.toast(ToastLevel::Error, message, None);
            self.emit.send(BackendEvent::SubscriptionEditFinished {
                id,
                ok: false,
                error: Some(message.into()),
            });
            return;
        }
        self.subscriptions.cancel_edit(&id, &self.emit);

        let Some(src) = new_source else {
            if existing.name == new_name {
                self.emit.send(BackendEvent::SubscriptionEditFinished {
                    id,
                    ok: true,
                    error: None,
                });
                return;
            }
            if edit_settings(&self.dirs, &mut self.settings, &self.emit, |next| {
                next.rename_subscription(&id, new_name);
            }) {
                self.emit.send(BackendEvent::Subscriptions(
                    self.settings.subscriptions.clone(),
                    self.settings.active_subscription_id.clone(),
                ));
                self.emit.send(BackendEvent::SubscriptionEditFinished {
                    id,
                    ok: true,
                    error: None,
                });
                self.emit.toast(ToastLevel::Success, "已更新订阅名称", None);
                self.refresh_usage(UsageRefresh::Sample);
            } else {
                self.emit.send(BackendEvent::SubscriptionEditFinished {
                    id,
                    ok: false,
                    error: Some("保存设置失败".into()),
                });
            }
            return;
        };

        let kind = match meowoo_model::validate_subscription_input(&src) {
            Ok(kind) => kind,
            Err(message) => {
                self.emit.send(BackendEvent::SubscriptionEditFinished {
                    id,
                    ok: false,
                    error: Some(message.into()),
                });
                return;
            }
        };
        self.subscriptions.cancel_refresh(&id);
        self.subscriptions.cancel_usage(&id);

        let prev_was_remote = existing.kind == SubscriptionKind::Remote;
        match kind {
            SubscriptionSourceInputKind::RemoteUrl => {
                let fetcher = match SubscriptionFetcher::new() {
                    Ok(f) => f,
                    Err(e) => {
                        let formatted = format_config_gen_error(&e);
                        let inline_err = formatted.summary.clone();
                        self.emit
                            .toast_formatted_error("初始化下载器失败", formatted);
                        self.emit.send(BackendEvent::SubscriptionEditFinished {
                            id,
                            ok: false,
                            error: Some(inline_err),
                        });
                        return;
                    }
                };
                self.subscriptions
                    .start(SubscriptionRequest::Edit(id.clone()), async move {
                        let result = fetcher.fetch(&src).await;
                        Download::Edit {
                            id,
                            name: new_name,
                            url: src,
                            result,
                        }
                    });
            }
            SubscriptionSourceInputKind::ProxyLinks | SubscriptionSourceInputKind::Yaml => {
                let (normalized, node_count) = match self
                    .parse_and_validate_proxy_links(
                        &src,
                        Some(&id),
                        "节点配置校验失败（已保留原订阅）",
                    )
                    .await
                {
                    Ok(v) => v,
                    Err(inline_err) => {
                        self.emit.send(BackendEvent::SubscriptionEditFinished {
                            id,
                            ok: false,
                            error: Some(inline_err),
                        });
                        return;
                    }
                };
                self.sample_usage(UsageRefresh::Sample).await;
                let mut next = self.settings.clone();
                let Some(sub) = next.rename_subscription(&id, new_name) else {
                    return;
                };
                sub.kind = SubscriptionKind::LocalFile;
                sub.source_label = format!("{node_count} 个导入节点");
                sub.has_local_source = false;
                sub.node_count = node_count;
                sub.used_bytes = None;
                sub.total_bytes = None;
                sub.expire_date = None;
                sub.userinfo_synced_at_unix = None;
                sub.usage_sync_error = None;
                sub.mark_updated("刚刚更新", unix_now());
                if let Some(cfg) = next.existing_usage_estimate_mut(&id) {
                    cfg.calibration = None;
                }
                if !self.commit_profile_refresh(&id, &normalized, next).await {
                    self.emit.send(BackendEvent::SubscriptionEditFinished {
                        id,
                        ok: false,
                        error: Some("保存或应用订阅配置失败".into()),
                    });
                    return;
                }
                if prev_was_remote {
                    remove_import_credential(&self.keychain, &id, &self.emit).await;
                }
                let _ = std::fs::remove_file(self.dirs.profile_source_path(&id));
                self.accounting
                    .reset_subscription_calibration(&id, unix_now());
                self.emit.toast(ToastLevel::Success, "订阅已更新", None);
                self.refresh_usage(UsageRefresh::Snapshot);
                self.emit.send(BackendEvent::SubscriptionEditFinished {
                    id,
                    ok: true,
                    error: None,
                });
            }
            SubscriptionSourceInputKind::LocalPath => {
                let (src_path, file_name, normalized, node_count) = match self
                    .read_and_validate_local_profile(
                        &src,
                        Some(&id),
                        "本地配置校验失败（已保留原订阅）",
                    )
                    .await
                {
                    Ok(v) => v,
                    Err(inline_err) => {
                        self.emit.send(BackendEvent::SubscriptionEditFinished {
                            id,
                            ok: false,
                            error: Some(inline_err),
                        });
                        return;
                    }
                };
                self.sample_usage(UsageRefresh::Sample).await;
                let prev_local_source = read_local_profile_source(&self.dirs, &id);
                if let Err(e) = write_local_profile_source(&self.dirs, &id, &src_path) {
                    let formatted = format_io_error("记录本地源文件路径", &e);
                    let inline_err = formatted.summary.clone();
                    self.emit
                        .toast_formatted_error("记录本地源文件路径失败", formatted);
                    self.emit.send(BackendEvent::SubscriptionEditFinished {
                        id,
                        ok: false,
                        error: Some(inline_err),
                    });
                    return;
                }
                let mut next = self.settings.clone();
                let Some(sub) = next.rename_subscription(&id, new_name) else {
                    return;
                };
                sub.kind = SubscriptionKind::LocalFile;
                sub.source_label = file_name;
                sub.has_local_source = true;
                sub.node_count = node_count;
                sub.used_bytes = None;
                sub.total_bytes = None;
                sub.expire_date = None;
                sub.userinfo_synced_at_unix = None;
                sub.usage_sync_error = None;
                sub.mark_updated("刚刚同步", unix_now());
                if let Some(cfg) = next.existing_usage_estimate_mut(&id) {
                    cfg.calibration = None;
                }
                if !self.commit_profile_refresh(&id, &normalized, next).await {
                    match prev_local_source {
                        Some(prev_path) => {
                            let _ = write_local_profile_source(&self.dirs, &id, &prev_path);
                        }
                        None => {
                            let _ = std::fs::remove_file(self.dirs.profile_source_path(&id));
                        }
                    }
                    self.emit.send(BackendEvent::SubscriptionEditFinished {
                        id,
                        ok: false,
                        error: Some("保存或应用订阅配置失败".into()),
                    });
                    return;
                }
                if prev_was_remote {
                    remove_import_credential(&self.keychain, &id, &self.emit).await;
                }
                self.accounting
                    .reset_subscription_calibration(&id, unix_now());
                self.emit.toast(ToastLevel::Success, "订阅已更新", None);
                self.refresh_usage(UsageRefresh::Snapshot);
                self.emit.send(BackendEvent::SubscriptionEditFinished {
                    id,
                    ok: true,
                    error: None,
                });
            }
        }
    }

    pub(super) async fn delete_subscription(&mut self, id: String) {
        let Some(sub) = self.settings.subscriptions.iter().find(|sub| sub.id == id) else {
            self.emit
                .send(BackendEvent::Settings(Box::new(self.settings.clone())));
            return;
        };
        let remote = sub.kind == SubscriptionKind::Remote;
        let was_active = self.settings.active_subscription_id.as_deref() == Some(id.as_str());
        let mut next = self.settings.clone();
        next.delete_subscription(&id);
        let committed = if was_active {
            self.apply_settings_change_inner(
                SettingsChange::Switch(&mut next),
                self.streams.visibility(),
            )
            .await
            .is_some()
        } else {
            save_or_notify(&self.dirs, &next, &self.emit)
        };
        if !committed {
            self.emit
                .send(BackendEvent::Settings(Box::new(self.settings.clone())));
            self.emit.send(BackendEvent::Subscriptions(
                self.settings.subscriptions.clone(),
                self.settings.active_subscription_id.clone(),
            ));
            return;
        }
        self.settings = next;
        if !was_active {
            self.emit
                .send(BackendEvent::Settings(Box::new(self.settings.clone())));
        }
        if was_active {
            self.subscriptions.preserve_selection();
        }
        self.subscriptions.cancel_edit(&id, &self.emit);
        self.subscriptions.cancel_refresh(&id);
        self.subscriptions.cancel_usage(&id);
        self.accounting.remove_subscription(&id, unix_now());
        let mut cleanup_failed = remote
            && meowoo_platform::keychain::delete_async(
                Arc::clone(&self.keychain),
                format!("subscription:{id}"),
            )
            .await
            .is_err();
        for path in [
            self.dirs.profile_path(&id),
            self.dirs.profile_source_path(&id),
        ] {
            if let Err(err) = std::fs::remove_file(path) {
                cleanup_failed |= err.kind() != std::io::ErrorKind::NotFound;
            }
        }
        self.emit.send(BackendEvent::Subscriptions(
            self.settings.subscriptions.clone(),
            self.settings.active_subscription_id.clone(),
        ));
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
