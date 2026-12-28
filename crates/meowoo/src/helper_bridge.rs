//! Privileged helper runtime bridge for the backend actor.
//!
//! Coordinates helper socket probing, non-blocking one-time macOS administrator install/uninstall
//! tasks, protocol version checks, and strict dev/test endpoint isolation.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use meowoo_core_manager::CoreStore;
use meowoo_core_manager::paths::AppDirs;
use meowoo_model::{HelperServiceState, TunStatus};
use meowoo_platform::helper::{
    HelperClient, HelperClientError, HelperEndpointPolicy, HelperInstallError,
    HelperInstallRequest, HelperServiceInstaller, collect_seed_geodata_files,
    current_effective_uid, locate_helper_binary,
};
use tokio::task::JoinHandle;

pub(crate) const HELPER_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
pub(crate) const HELPER_STARTUP_WAIT_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Debug)]
pub(crate) enum HelperOpError {
    UserCanceled,
    VersionMismatch { installed: u32, expected: u32 },
    Failed(String),
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum HelperAction {
    Install { enable_tun_after: bool },
    Uninstall,
}

type HelperResult = Result<(), HelperOpError>;

impl HelperAction {
    fn interrupted(self, e: tokio::task::JoinError) -> HelperOpError {
        let action = match self {
            Self::Install { .. } => "安装",
            Self::Uninstall => "卸载",
        };
        HelperOpError::Failed(format!("{action}任务异常中断: {e}"))
    }
}

impl From<HelperInstallError> for HelperOpError {
    fn from(err: HelperInstallError) -> Self {
        match err {
            HelperInstallError::UserCanceled => Self::UserCanceled,
            err => Self::Failed(err.to_string()),
        }
    }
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
    pub consecutive_probe_failures: u32,
    pending: Option<(HelperAction, JoinHandle<HelperResult>)>,
}

impl<H: HelperServiceInstaller + 'static> HelperBridge<H> {
    #[must_use]
    pub fn new(
        policy: HelperEndpointPolicy,
        installer: Arc<H>,
        allow_installer_in_override: bool,
    ) -> Self {
        Self {
            policy,
            installer,
            allow_installer_in_override,
            helper_binary_override: None,
            service_state: HelperServiceState::NotInstalled,
            tun_status: TunStatus::Off,
            tun_desired: false,
            core_pid: None,
            pending: None,
            consecutive_probe_failures: 0,
        }
    }

    #[must_use]
    pub fn client(&self) -> Option<HelperClient> {
        HelperClient::for_policy(&self.policy)
    }

    pub fn installation_probe(&self) -> Option<HelperClient> {
        let client = self.client()?.with_timeout(HELPER_PROBE_TIMEOUT);
        if client.socket_path() == Path::new(meowoo_platform::helper::DEFAULT_HELPER_SOCKET_PATH) {
            return Some(client.with_expected_peer_uid(0));
        }
        Some(client)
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
        self.service_state == HelperServiceState::Installed && self.policy.socket_path().is_some()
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
    pub async fn probe(&mut self) {
        let Some(client) = self.client() else {
            self.reset_service();
            return;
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
                self.note_mismatch(installed, expected);
                self.tun_desired = false;
                self.core_pid = None;
            }
            Err(_) if !matches!(self.tun_status, TunStatus::BlockedByOther { .. }) => {
                self.reset_service()
            }
            Err(_) => {
                self.service_state = HelperServiceState::NotInstalled;
                self.tun_desired = false;
                self.core_pid = None;
            }
        }
    }

    pub fn reset_service(&mut self) {
        self.service_state = HelperServiceState::NotInstalled;
        self.core_pid = None;
        self.tun_desired = false;
        self.tun_status = TunStatus::Off;
    }

    pub fn wants_tun(&self) -> bool {
        self.tun_desired || self.tun_status.is_active()
    }

    pub fn binary(&self) -> Option<PathBuf> {
        self.helper_binary_override
            .clone()
            .or_else(locate_helper_binary)
    }

    pub fn note_mismatch(&mut self, installed: u32, expected: u32) {
        self.service_state = HelperServiceState::VersionMismatch {
            installed,
            expected,
        };
        self.tun_status = TunStatus::HelperVersionMismatch {
            installed,
            expected,
        };
    }

    pub fn busy(&self) -> bool {
        self.pending.is_some()
    }

    pub fn start(
        &mut self,
        action: HelperAction,
        task: impl Future<Output = HelperResult> + Send + 'static,
    ) {
        self.service_state = match action {
            HelperAction::Install { enable_tun_after } => {
                if enable_tun_after
                    || matches!(self.tun_status, TunStatus::HelperVersionMismatch { .. })
                {
                    self.tun_status = TunStatus::InstallingHelper;
                }
                HelperServiceState::Installing
            }
            HelperAction::Uninstall => HelperServiceState::Uninstalling,
        };
        self.pending = Some((action, tokio::spawn(task)));
    }

    pub async fn next(&mut self) -> (HelperAction, HelperResult) {
        let Some((action, task)) = &mut self.pending else {
            return std::future::pending().await;
        };
        let result = task
            .await
            .unwrap_or_else(|err| Err(action.interrupted(err)));
        let action = *action;
        self.pending = None;
        (action, result)
    }

    pub fn installation(
        &self,
        dirs: &AppDirs,
        source_helper_binary: PathBuf,
        source_core_binary: Option<PathBuf>,
        allow_uid: u32,
    ) -> impl FnOnce() -> Result<(), HelperInstallError> + Send + 'static + use<H> {
        let installer = self.installer.clone();
        let request = HelperInstallRequest {
            source_helper_binary,
            source_core_binary,
            source_geodata_files: collect_seed_geodata_files(&dirs.home_dir),
            allow_uid,
            log_file: Some(dirs.logs_dir.join("helper-installer.log")),
        };
        move || installer.install(&request)
    }

    pub fn spawn_install(&mut self, dirs: &AppDirs, store: &CoreStore, enable_tun_after: bool) {
        let Some(client) = self.installation_probe() else {
            return;
        };
        let install = self
            .binary()
            .ok_or_else(|| {
                HelperOpError::Failed(
                    "未找到 meowoo-helper 可执行文件，请重新安装完整 Meowoo 应用包".into(),
                )
            })
            .and_then(|binary| {
                let uid =
                    current_effective_uid().map_err(|e| HelperOpError::Failed(e.to_string()))?;
                Ok(self.installation(dirs, binary, store.resolve_binary().ok(), uid))
            });
        let action = HelperAction::Install { enable_tun_after };
        self.start(action, async move {
            tokio::task::spawn_blocking(install?)
                .await
                .map_err(|e| action.interrupted(e))??;
            client
                .wait_for_ready(HELPER_STARTUP_WAIT_TIMEOUT)
                .await
                .map(|_| ())
                .map_err(|err| match err {
                    HelperClientError::VersionMismatch {
                        installed,
                        expected,
                    } => HelperOpError::VersionMismatch {
                        installed,
                        expected,
                    },
                    other => HelperOpError::Failed(other.to_string()),
                })
        });
    }

    pub fn spawn_uninstall(&mut self, dirs: &AppDirs) {
        let installer = self.installer.clone();
        let log_file = dirs.logs_dir.join("helper-installer.log");
        let action = HelperAction::Uninstall;
        self.start(action, async move {
            tokio::task::spawn_blocking(move || installer.uninstall(Some(&log_file)))
                .await
                .map_err(|e| action.interrupted(e))?
                .map_err(Into::into)
        });
    }
}
