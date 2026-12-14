use super::*;

#[derive(Default)]
pub(super) struct CoreUpdateJobs {
    pub(super) checks: tokio::task::JoinSet<
        Result<meowoo_model::CoreUpdateInfo, meowoo_core_manager::ReleaseError>,
    >,
    pub(super) downloads: tokio::task::JoinSet<Result<PreparedCore, String>>,
}

pub(super) struct PreparedCore {
    pub(super) channel: UpdateChannel,
    pub(super) version: String,
    pub(super) sha: String,
    pub(super) binary: PathBuf,
}

pub(super) async fn prepare_core_update(
    store: CoreStore,
    port: u16,
    channel: UpdateChannel,
    version: String,
    emit: Arc<Emitter>,
    internal_tx: async_mpsc::Sender<CoreEvent>,
) -> Result<PreparedCore, String> {
    let describe = |err| format_release_error(&err).summary;
    let client = ReleaseClient::new(Some(port)).map_err(describe)?;
    let asset = client.fetch_latest_asset(channel).await.map_err(describe)?;
    if asset.version != version {
        return Err("可用内核版本已改变，请重新检查更新".into());
    }
    let (bytes, sha) = client
        .download_verified_archive_with_progress(&asset, |received_bytes, total_bytes| {
            emit.send(BackendEvent::CoreUpgradeProgress {
                received_bytes,
                total_bytes,
            });
        })
        .await
        .map_err(describe)?;
    let _ = internal_tx
        .send(CoreEvent::UpgradeStageChanged(UpgradeStage::Verifying))
        .await;
    emit.send(BackendEvent::CoreUpgradeStage(UpgradeStage::Verifying));
    let _ = internal_tx
        .send(CoreEvent::UpgradeStageChanged(UpgradeStage::Extracting))
        .await;
    emit.send(BackendEvent::CoreUpgradeStage(UpgradeStage::Extracting));
    let prepared = tokio::task::spawn_blocking(move || {
        let binary = store
            .stage_verified_archive(&version, &asset.archive_name, &bytes, &sha)
            .map_err(|err| err.to_string())?;
        Ok::<_, String>(PreparedCore {
            channel,
            version,
            sha,
            binary,
        })
    })
    .await
    .map_err(|err| err.to_string())??;
    let _ = internal_tx
        .send(CoreEvent::UpgradeStageChanged(UpgradeStage::Validating))
        .await;
    emit.send(BackendEvent::CoreUpgradeStage(UpgradeStage::Validating));
    let actual = validate_version(&prepared.binary)
        .await
        .map_err(|err| err.to_string())?;
    if channel != UpdateChannel::Alpha && actual.to_string() != prepared.version {
        return Err(format!(
            "版本不匹配：预期 {}，实际 {actual}",
            prepared.version
        ));
    }
    Ok(prepared)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_upgrade_flow<H: HelperServiceInstaller + 'static>(
    dirs: &AppDirs,
    store: &CoreStore,
    settings: &AppSettings,
    mode: OutboundMode,
    prepared: PreparedCore,
    emit: &Arc<Emitter>,
    machine: &mut CoreMachine,
    managed_core: &mut Option<ManagedCore>,
    helper: &mut HelperBridge<H>,
    client: &mut Option<CoreClient>,
    streams: &mut StreamSupervisor,
    accounting: &mut TrafficAccountingRuntime,
    internal_tx: &async_mpsc::Sender<CoreEvent>,
) {
    let under_helper = helper.should_supervise_under_helper();
    let helper_sync_ctx = if under_helper {
        if !helper.can_run_installer() {
            let _ = internal_tx
                .send(CoreEvent::UpgradeAborted {
                    reason:
                        "当前隔离模式下无法执行管理员授权更新特权助手内核；请关闭隔离模式后重试"
                            .into(),
                })
                .await;
            return;
        }
        if helper.op_in_flight {
            let _ = internal_tx
                .send(CoreEvent::UpgradeAborted {
                    reason: "特权助手正在安装或卸载中，请等待完成后再升级内核".into(),
                })
                .await;
            return;
        }
        let Some(helper_bin) = helper
            .helper_binary_override
            .clone()
            .or_else(locate_helper_binary)
        else {
            let _ = internal_tx
                .send(CoreEvent::UpgradeAborted {
                    reason: "未找到 meowoo-helper 可执行文件，无法同步新内核至特权助手".into(),
                })
                .await;
            return;
        };
        let Some(socket_path) = helper.policy.socket_path().map(PathBuf::from) else {
            let _ = internal_tx
                .send(CoreEvent::UpgradeAborted {
                    reason: "特权助手套接字路径不可用，无法同步新内核".into(),
                })
                .await;
            return;
        };
        let allow_uid = match current_effective_uid() {
            Ok(uid) => uid,
            Err(e) => {
                let _ = internal_tx
                    .send(CoreEvent::UpgradeAborted {
                        reason: format!("无法获取当前用户 UID：{e}"),
                    })
                    .await;
                return;
            }
        };
        Some((helper_bin, socket_path, allow_uid))
    } else {
        None
    };

    let PreparedCore {
        version,
        sha: expected_sha,
        binary: staged_bin,
        ..
    } = prepared;
    let prepare = async {
        let profile = load_active_profile_yaml(dirs, settings)?;
        let yaml = build_runtime_config(
            settings,
            mode,
            under_helper && helper.tun_desired,
            profile.as_deref(),
        )
        .map_err(|err| err.to_string())?;
        validate_and_commit_yaml(dirs, &staged_bin, &yaml).await
    }
    .await;
    if let Err(e) = prepare {
        let _ = internal_tx
            .send(CoreEvent::UpgradeAborted {
                reason: format!("当前配置无法通过新内核校验：{e}"),
            })
            .await;
        return;
    }

    if let Some((source_helper_binary, socket_path, allow_uid)) = helper_sync_ctx {
        sync_verified_core_to_helper(
            dirs,
            store,
            settings,
            mode,
            &version,
            &expected_sha,
            &staged_bin,
            source_helper_binary,
            socket_path,
            allow_uid,
            emit,
            machine,
            helper,
            client,
            streams,
            accounting,
            internal_tx,
        )
        .await;
        return;
    }

    // Step 5-7 (user-mode): stop old core, start new core on identical port, health check within 5s.
    let _ = machine.step(CoreEvent::UpgradeStageChanged(UpgradeStage::Restarting));
    emit.send(BackendEvent::CoreUpgradeStage(UpgradeStage::Restarting));
    accounting
        .finalize_before_core_stop(client.as_ref(), mode, settings, unix_now())
        .await;
    streams.disconnect();
    if let Some(mut old) = managed_core.take() {
        old.stop_gracefully().await;
    }

    let core = match ManagedCore::spawn(&staged_bin, dirs) {
        Ok(c) => c,
        Err(e) => {
            let _ = internal_tx
                .send(CoreEvent::UpgradeFailed {
                    reason: e.to_string(),
                })
                .await;
            return;
        }
    };
    let pid = core.pid();
    *managed_core = Some(core);

    let _ = machine.step(CoreEvent::UpgradeStageChanged(UpgradeStage::HealthChecking));
    emit.send(BackendEvent::CoreUpgradeStage(UpgradeStage::HealthChecking));

    let Some(c) = client.as_ref() else {
        let _ = internal_tx
            .send(CoreEvent::UpgradeFailed {
                reason: "control client missing".into(),
            })
            .await;
        return;
    };

    match health_check(c, settings.mixed_port.get(), Duration::from_secs(5)).await {
        Ok(ver) => {
            let config = c.configs().await;
            if !config.is_ok_and(|cfg| {
                cfg.mode.eq_ignore_ascii_case(mode.as_api_str())
                    && cfg
                        .log_level
                        .eq_ignore_ascii_case(settings.log_level.as_api_str())
                    && cfg.mixed_port == settings.mixed_port.get()
            }) {
                let _ = internal_tx
                    .send(CoreEvent::UpgradeFailed {
                        reason: "新内核未应用预期模式、日志级别或代理端口".into(),
                    })
                    .await;
                return;
            }
            if let Err(err) = store.commit_version(&version, &expected_sha) {
                let _ = internal_tx
                    .send(CoreEvent::UpgradeFailed {
                        reason: format!("保存内核版本失败：{err}"),
                    })
                    .await;
                return;
            }
            emit.toast(ToastLevel::Success, format!("内核已升级至 {ver}"), None);
            let _ = internal_tx
                .send(CoreEvent::UpgradeSucceeded {
                    version: ver,
                    pid,
                    started_at_unix: unix_now(),
                    under_helper: false,
                })
                .await;
        }
        Err(e) => {
            let _ = internal_tx
                .send(CoreEvent::UpgradeFailed {
                    reason: e.to_string(),
                })
                .await;
        }
    }
}

/// Syncs an already downloaded, SHA-256 + `-v` + `-t` verified core binary into `meowoo-helper`
/// via one-time explicit macOS administrator authorization, keeping the previous helper & proxy
/// alive if authorization is canceled or fails.
#[allow(clippy::too_many_arguments)]
pub(super) async fn sync_verified_core_to_helper<H: HelperServiceInstaller + 'static>(
    dirs: &AppDirs,
    store: &CoreStore,
    settings: &AppSettings,
    mode: OutboundMode,
    target_version: &str,
    expected_sha: &str,
    staged_bin: &Path,
    source_helper_binary: PathBuf,
    socket_path: PathBuf,
    allow_uid: u32,
    emit: &Arc<Emitter>,
    machine: &mut CoreMachine,
    helper: &mut HelperBridge<H>,
    client: &mut Option<CoreClient>,
    streams: &mut StreamSupervisor,
    accounting: &mut TrafficAccountingRuntime,
    internal_tx: &async_mpsc::Sender<CoreEvent>,
) {
    emit.toast(
        ToastLevel::Info,
        format!("新内核 {target_version} 校验通过，等待管理员授权同步至特权助手"),
        Some("授权期间不会卸载特权助手，完成后将自动恢复原有代理与 TUN 状态。".into()),
    );
    let installer = Arc::clone(&helper.installer);
    let req = HelperInstallRequest {
        source_helper_binary,
        source_core_binary: Some(staged_bin.to_path_buf()),
        source_geodata_files: collect_seed_geodata_files(&dirs.home_dir),
        allow_uid,
        log_file: Some(dirs.logs_dir.join("helper-installer.log")),
    };
    let install_res = tokio::task::spawn_blocking(move || installer.install(&req)).await;
    match install_res {
        Ok(Ok(())) => {
            // Only now is the core actually being switched; a canceled authorization must not
            // report a Restarting stage.
            let _ = machine.step(CoreEvent::UpgradeStageChanged(UpgradeStage::Restarting));
            emit.send(BackendEvent::CoreUpgradeStage(UpgradeStage::Restarting));
        }
        Ok(Err(HelperInstallError::UserCanceled)) => {
            let _ = internal_tx
                .send(CoreEvent::UpgradeAborted {
                    reason: "已取消管理员授权，当前特权助手与内核继续运行".into(),
                })
                .await;
            return;
        }
        Ok(Err(e)) => {
            let _ = internal_tx
                .send(CoreEvent::UpgradeAborted {
                    reason: format!("同步新内核至特权助手失败：{e}"),
                })
                .await;
            return;
        }
        Err(e) => {
            let _ = internal_tx
                .send(CoreEvent::UpgradeAborted {
                    reason: format!("同步特权助手任务异常中断：{e}"),
                })
                .await;
            return;
        }
    }

    accounting
        .finalize_before_core_stop(client.as_ref(), mode, settings, unix_now())
        .await;
    streams.disconnect();

    if let Err(e) = wait_for_helper_ready(&socket_path, HELPER_STARTUP_WAIT_TIMEOUT).await {
        let reason = match e {
            HelperOpError::UserCanceled => "已取消管理员授权".into(),
            HelperOpError::VersionMismatch {
                installed,
                expected,
            } => format!("特权助手协议版本不匹配（已安装 v{installed}，需要 v{expected}）"),
            HelperOpError::Failed(detail) => format!("特权助手重启就绪超时：{detail}"),
        };
        let _ = internal_tx.send(CoreEvent::UpgradeFailed { reason }).await;
        return;
    }

    let Some(hc) = helper.client() else {
        let _ = internal_tx
            .send(CoreEvent::UpgradeFailed {
                reason: "特权助手客户端不可用".into(),
            })
            .await;
        return;
    };
    let preserve_tun = helper.tun_desired;
    let _ = machine.step(CoreEvent::UpgradeStageChanged(UpgradeStage::HealthChecking));
    emit.send(BackendEvent::CoreUpgradeStage(UpgradeStage::HealthChecking));
    let active_sub_yaml = match load_active_profile_yaml(dirs, settings) {
        Ok(profile) => profile,
        Err(reason) => {
            let _ = internal_tx.send(CoreEvent::UpgradeFailed { reason }).await;
            return;
        }
    };
    let yaml = match build_runtime_config(settings, mode, preserve_tun, active_sub_yaml.as_deref())
    {
        Ok(y) => y,
        Err(e) => {
            let _ = internal_tx
                .send(CoreEvent::UpgradeFailed {
                    reason: format!("生成运行时配置失败：{e}"),
                })
                .await;
            return;
        }
    };

    let applied = match hc.apply_core(yaml.clone(), preserve_tun).await {
        Ok(status) => Ok((status, yaml)),
        Err(HelperClientError::Remote { code, message })
            if preserve_tun && (code == "tun_blocked" || code == "tun_apply_failed") =>
        {
            helper.tun_desired = false;
            helper.tun_status = if code == "tun_blocked" {
                TunStatus::BlockedByOther {
                    reason: message.clone(),
                }
            } else {
                TunStatus::Off
            };
            emit.toast_formatted_error(
                "内核已更新，但 TUN 模式未能重新开启",
                format_text_error("已回退为普通代理模式以保持联网。", &message),
            );
            match build_runtime_config(settings, mode, false, active_sub_yaml.as_deref()) {
                Ok(yaml_off) => hc
                    .apply_core(yaml_off.clone(), false)
                    .await
                    .map(|st| (st, yaml_off))
                    .map_err(|err| err.to_string()),
                Err(e) => Err(e.to_string()),
            }
        }
        Err(err) => Err(err.to_string()),
    };

    match applied {
        Ok((status, applied_yaml)) => {
            let _ = atomic_write_private(&dirs.config_yaml, applied_yaml.as_bytes());
            helper.service_state = HelperServiceState::Installed;
            helper.core_pid = status.core_pid;
            helper.tun_desired = status.tun_enabled;
            helper.tun_status = if status.tun_enabled {
                TunStatus::Running
            } else {
                TunStatus::Off
            };
            helper.consecutive_probe_failures = 0;
            if let Ok(hc_client) = make_helper_core_client(&status) {
                *client = Some(hc_client);
            }
            let ver = status
                .core_version
                .unwrap_or_else(|| target_version.to_string());
            emit.send(BackendEvent::Tun(helper.tun_status.clone()));
            match store.commit_version(target_version, expected_sha) {
                Ok(_) => emit.toast(
                    ToastLevel::Success,
                    format!("内核已升级至 {ver}（特权助手已同步）"),
                    None,
                ),
                Err(err) => emit.toast_formatted_error(
                    "特权助手已升级，本地内核版本保存失败",
                    format_text_error(
                        "特权助手已升级，但保存本地内核版本记录失败，请检查文件权限后重试。",
                        &err.to_string(),
                    ),
                ),
            }
            let _ = internal_tx
                .send(CoreEvent::UpgradeSucceeded {
                    version: ver,
                    pid: status.core_pid,
                    started_at_unix: unix_now(),
                    under_helper: true,
                })
                .await;
        }
        Err(reason) => {
            let _ = internal_tx
                .send(CoreEvent::UpgradeFailed {
                    reason: format!("同步新内核至特权助手后启动失败：{reason}"),
                })
                .await;
        }
    }
}
