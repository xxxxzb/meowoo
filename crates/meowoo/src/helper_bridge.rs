//! Privileged helper runtime bridge for the backend actor.
//!
//! Coordinates helper socket probing, non-blocking one-time macOS administrator install/uninstall
//! tasks, protocol version checks, and strict dev/test endpoint isolation.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use meowoo_core_manager::CoreStore;
use meowoo_core_manager::paths::AppDirs;
use meowoo_helper_proto::HelperStatus;
use meowoo_model::{HelperServiceState, TunStatus};
use meowoo_platform::helper::{
    HelperClient, HelperClientError, HelperEndpointPolicy, HelperInstallError,
    HelperInstallRequest, HelperServiceInstaller, collect_seed_geodata_files,
    current_effective_uid, locate_helper_binary,
};
use tokio::sync::mpsc as async_mpsc;

const HELPER_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
pub(crate) const HELPER_STARTUP_WAIT_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Debug)]
pub(crate) enum HelperOpError {
    UserCanceled,
    VersionMismatch { installed: u32, expected: u32 },
    Failed(String),
}

#[derive(Debug)]
pub(crate) enum HelperAsyncMsg {
    InstallFinished {
        enable_tun_after: bool,
        result: Result<HelperStatus, HelperOpError>,
    },
    UninstallFinished {
        result: Result<(), HelperOpError>,
    },
}

pub(crate) struct HelperBridge<H: HelperServiceInstaller + 'static> {
    pub policy: HelperEndpointPolicy,
    pub installer: Arc<H>,
    pub allow_installer_in_override: bool,
    pub helper_binary_override: Option<PathBuf>,
    pub service_state: HelperServiceState,
    pub tun_status: TunStatus,
    pub tun_desired: bool,
    pub core_pid: Option<u32>,
    pub op_in_flight: bool,
    pub consecutive_probe_failures: u32,
    pub tx: async_mpsc::Sender<HelperAsyncMsg>,
    pub rx: async_mpsc::Receiver<HelperAsyncMsg>,
}

impl<H: HelperServiceInstaller + 'static> HelperBridge<H> {
    #[must_use]
    pub fn new(
        policy: HelperEndpointPolicy,
        installer: Arc<H>,
        allow_installer_in_override: bool,
    ) -> Self {
        let (tx, rx) = async_mpsc::channel(8);
        Self {
            policy,
            installer,
            allow_installer_in_override,
            helper_binary_override: None,
            service_state: HelperServiceState::NotInstalled,
            tun_status: TunStatus::Off,
            tun_desired: false,
            core_pid: None,
            op_in_flight: false,
            consecutive_probe_failures: 0,
            tx,
            rx,
        }
    }

    #[must_use]
    pub fn client(&self) -> Option<HelperClient> {
        HelperClient::for_policy(&self.policy)
    }

    #[must_use]
    pub fn can_run_installer(&self) -> bool {
        match &self.policy {
            HelperEndpointPolicy::Production { .. } => true,
            HelperEndpointPolicy::IsolatedOverride(_) => self.allow_installer_in_override,
            HelperEndpointPolicy::DisabledForIsolation { .. } => false,
        }
    }

    #[must_use]
    pub fn should_supervise_under_helper(&self) -> bool {
        self.service_state == HelperServiceState::Installed && self.client().is_some()
    }

    #[must_use]
    pub fn is_permanently_absent_on_host(&self) -> bool {
        match &self.policy {
            HelperEndpointPolicy::Production {
                socket_path,
                plist_path,
            } => !socket_path.exists() && !plist_path.exists(),
            HelperEndpointPolicy::IsolatedOverride(sock) => !sock.exists(),
            HelperEndpointPolicy::DisabledForIsolation { .. } => true,
        }
    }

    /// Probes the configured helper endpoint on startup or after failed/canceled operations.
    pub async fn probe(&mut self) -> (HelperServiceState, TunStatus) {
        let Some(client) = self.client() else {
            self.service_state = HelperServiceState::NotInstalled;
            self.tun_status = TunStatus::Off;
            self.tun_desired = false;
            self.core_pid = None;
            return (self.service_state, self.tun_status.clone());
        };
        match client.with_timeout(HELPER_PROBE_TIMEOUT).ping().await {
            Ok(status) => {
                self.service_state = HelperServiceState::Installed;
                self.core_pid = status.core_pid;
                self.consecutive_probe_failures = 0;
                if status.core_running && status.tun_enabled {
                    self.tun_status = TunStatus::Running;
                    self.tun_desired = true;
                } else if matches!(
                    self.tun_status,
                    TunStatus::InstallingHelper | TunStatus::HelperVersionMismatch { .. }
                ) {
                    self.tun_status = TunStatus::Off;
                }
            }
            Err(HelperClientError::VersionMismatch {
                installed,
                expected,
            }) => {
                self.service_state = HelperServiceState::VersionMismatch {
                    installed,
                    expected,
                };
                self.tun_status = TunStatus::HelperVersionMismatch {
                    installed,
                    expected,
                };
                self.tun_desired = false;
                self.core_pid = None;
            }
            Err(_) => {
                self.service_state = HelperServiceState::NotInstalled;
                if !matches!(self.tun_status, TunStatus::BlockedByOther { .. }) {
                    self.tun_status = TunStatus::Off;
                }
                self.tun_desired = false;
                self.core_pid = None;
            }
        }
        (self.service_state, self.tun_status.clone())
    }

    /// Spawns the one-time administrator install/upgrade flow off the actor loop so UI/traffic
    /// events stay live while the macOS authorization dialog is open.
    pub fn spawn_install(&mut self, dirs: &AppDirs, store: &CoreStore, enable_tun_after: bool) {
        let Some(socket_path) = self.policy.socket_path().map(PathBuf::from) else {
            return;
        };
        let installer = Arc::clone(&self.installer);
        let helper_bin = self
            .helper_binary_override
            .clone()
            .or_else(locate_helper_binary);
        let core_bin = store.resolve_binary().ok();
        let geodata_files = collect_seed_geodata_files(&dirs.home_dir);
        let log_file = dirs.logs_dir.join("helper-installer.log");
        let tx = self.tx.clone();

        self.op_in_flight = true;
        self.service_state = HelperServiceState::Installing;
        if enable_tun_after || matches!(self.tun_status, TunStatus::HelperVersionMismatch { .. }) {
            self.tun_status = TunStatus::InstallingHelper;
        }

        tokio::spawn(async move {
            let Some(source_helper_binary) = helper_bin else {
                let _ = tx
                    .send(HelperAsyncMsg::InstallFinished {
                        enable_tun_after,
                        result: Err(HelperOpError::Failed(
                            "未找到 meowoo-helper 可执行文件，请重新安装完整 Meowoo 应用包".into(),
                        )),
                    })
                    .await;
                return;
            };
            let allow_uid = match current_effective_uid() {
                Ok(uid) => uid,
                Err(e) => {
                    let _ = tx
                        .send(HelperAsyncMsg::InstallFinished {
                            enable_tun_after,
                            result: Err(HelperOpError::Failed(e.to_string())),
                        })
                        .await;
                    return;
                }
            };
            let req = HelperInstallRequest {
                source_helper_binary,
                source_core_binary: core_bin,
                source_geodata_files: geodata_files,
                allow_uid,
                log_file: Some(log_file),
            };
            let install_res = tokio::task::spawn_blocking(move || installer.install(&req)).await;
            let op_res = match install_res {
                Ok(Ok(())) => {
                    wait_for_helper_ready(&socket_path, HELPER_STARTUP_WAIT_TIMEOUT).await
                }
                Ok(Err(HelperInstallError::UserCanceled)) => Err(HelperOpError::UserCanceled),
                Ok(Err(e)) => Err(HelperOpError::Failed(e.to_string())),
                Err(e) => Err(HelperOpError::Failed(format!("安装任务异常中断: {e}"))),
            };
            let _ = tx
                .send(HelperAsyncMsg::InstallFinished {
                    enable_tun_after,
                    result: op_res,
                })
                .await;
        });
    }

    /// Spawns the one-time administrator uninstall flow off the actor loop.
    pub fn spawn_uninstall(&mut self, dirs: &AppDirs) {
        let installer = Arc::clone(&self.installer);
        let log_file = dirs.logs_dir.join("helper-installer.log");
        let tx = self.tx.clone();

        self.op_in_flight = true;
        self.service_state = HelperServiceState::Uninstalling;

        tokio::spawn(async move {
            let uninstall_res =
                tokio::task::spawn_blocking(move || installer.uninstall(Some(&log_file))).await;
            let op_res = match uninstall_res {
                Ok(Ok(())) => Ok(()),
                Ok(Err(HelperInstallError::UserCanceled)) => Err(HelperOpError::UserCanceled),
                Ok(Err(e)) => Err(HelperOpError::Failed(e.to_string())),
                Err(e) => Err(HelperOpError::Failed(format!("卸载任务异常中断: {e}"))),
            };
            let _ = tx
                .send(HelperAsyncMsg::UninstallFinished { result: op_res })
                .await;
        });
    }
}

pub(crate) async fn wait_for_helper_ready(
    socket_path: &Path,
    timeout: Duration,
) -> Result<HelperStatus, HelperOpError> {
    let mut client =
        HelperClient::new(socket_path.to_path_buf()).with_timeout(HELPER_PROBE_TIMEOUT);
    if cfg!(debug_assertions)
        && socket_path != Path::new(meowoo_platform::helper::DEFAULT_HELPER_SOCKET_PATH)
        && let Ok(uid) = current_effective_uid()
    {
        client = client.with_expected_peer_uid(uid);
    }
    let deadline = Instant::now() + timeout;
    let mut last_err = "等待特权助手就绪超时".to_string();
    while Instant::now() < deadline {
        match client.ping().await {
            Ok(status) => return Ok(status),
            Err(HelperClientError::VersionMismatch {
                installed,
                expected,
            }) => {
                return Err(HelperOpError::VersionMismatch {
                    installed,
                    expected,
                });
            }
            Err(e) => {
                last_err = e.to_string();
            }
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    Err(HelperOpError::Failed(last_err))
}
