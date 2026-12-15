//! Pure application self-update state machine (`AppUpdateMachine::step`).
//!
//! No network, filesystem, process, or UI dependencies live here; the backend executes emitted effects.

use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::types::{compare_semver, fmt_semver, parse_semver};

/// Parsed semantic version of a Meowoo application release.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AppVersion {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Option<String>,
}

impl AppVersion {
    #[must_use]
    pub const fn new(major: u64, minor: u64, patch: u64) -> Self {
        Self {
            major,
            minor,
            patch,
            pre: None,
        }
    }

    /// Parses a version string such as `"0.2.0"`, `"v0.2.1"`, or `"0.3.0-rc.1"`.
    #[must_use]
    pub fn parse_str(raw: &str) -> Option<Self> {
        raw.trim().parse().ok()
    }
}

impl Ord for AppVersion {
    fn cmp(&self, other: &Self) -> Ordering {
        compare_semver(
            (self.major, self.minor, self.patch, self.pre.as_deref()),
            (other.major, other.minor, other.patch, other.pre.as_deref()),
        )
    }
}

impl PartialOrd for AppVersion {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for AppVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt_semver(f, self.major, self.minor, self.patch, self.pre.as_deref())
    }
}

impl FromStr for AppVersion {
    type Err = &'static str;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (major, minor, patch, pre) = parse_semver(s)?;
        Ok(Self {
            major,
            minor,
            patch,
            pre,
        })
    }
}

/// Reason in-place `.app` replacement is disabled and the user must download manually.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ManualUpdateReason {
    AppTranslocation,
    ReadOnlyDirectory,
    DevelopmentBuild,
    UnsupportedPlatform,
    MissingPublicKey,
}

impl ManualUpdateReason {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::AppTranslocation => "当前在隔离目录运行",
            Self::ReadOnlyDirectory => "安装目录为只读",
            Self::DevelopmentBuild => "开发构建需手动更新",
            Self::UnsupportedPlatform => "当前平台暂不支持自动替换",
            Self::MissingPublicKey => "未内置签名公钥",
        }
    }

    #[must_use]
    pub const fn detail(self) -> &'static str {
        match self {
            Self::AppTranslocation => {
                "请先将 Meowoo.app 拖入「应用程序」文件夹后再使用应用内更新，或前往发布页手动下载。"
            }
            Self::ReadOnlyDirectory => {
                "当前应用所在目录不可写入（如从磁盘镜像运行或权限受限），请前往发布页手动下载替换。"
            }
            Self::DevelopmentBuild => "当前进程来自本地开发环境构建，请前往发布页下载正式安装包。",
            Self::UnsupportedPlatform => {
                "仅 macOS 正式包支持应用内原子替换，请前往发布页手动下载。"
            }
            Self::MissingPublicKey => {
                "当前构建未嵌入发布签名公钥，出于安全考虑已降级为前往发布页手动下载。"
            }
        }
    }
}

/// Whether the running app bundle can be atomically replaced in place.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum UpdateCapability {
    Replaceable,
    ManualOnly(ManualUpdateReason),
}

/// Pipeline stage at which an app update failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AppUpdateFailureStage {
    Check,
    Download,
    Verify,
    Install,
}

impl AppUpdateFailureStage {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Check => "检查更新",
            Self::Download => "下载安装包",
            Self::Verify => "校验签名",
            Self::Install => "安装更新",
        }
    }
}

/// Metadata for a newer verified release offer discovered by a manifest check.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppUpdateOffer {
    pub version: String,
    pub release_url: String,
    pub notes: Option<String>,
    pub asset_name: String,
    pub size_bytes: u64,
}

/// User-visible lifecycle state of Meowoo application self-updates.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum AppUpdateStatus {
    #[default]
    Idle,
    Checking {
        manual: bool,
    },
    UpToDate {
        checked_at_unix: u64,
    },
    Downloading {
        version: String,
        received_bytes: u64,
        total_bytes: u64,
    },
    Verifying {
        version: String,
    },
    ReadyToRestart {
        version: String,
        release_url: String,
        notes: Option<String>,
    },
    ManualDownloadRequired {
        version: String,
        release_url: String,
        reason: ManualUpdateReason,
        notes: Option<String>,
    },
    Installing {
        version: String,
    },
    Failed {
        stage: AppUpdateFailureStage,
        reason: String,
        retryable: bool,
    },
}

impl AppUpdateStatus {
    /// Returns the discovered version when the user should be alerted in compact UI surfaces.
    #[must_use]
    pub fn actionable_version(&self) -> Option<&str> {
        match self {
            Self::ReadyToRestart { version, .. } | Self::ManualDownloadRequired { version, .. } => {
                Some(version.as_str())
            }
            _ => None,
        }
    }
}

/// Inputs driving [`AppUpdateMachine::step`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AppUpdateEvent {
    CheckRequested {
        manual: bool,
    },
    CheckFoundUpToDate {
        op_id: u64,
        checked_at_unix: u64,
    },
    CheckFoundNewer {
        op_id: u64,
        offer: AppUpdateOffer,
        capability: UpdateCapability,
    },
    CheckFailed {
        op_id: u64,
        reason: String,
    },
    DownloadProgress {
        op_id: u64,
        received_bytes: u64,
        total_bytes: u64,
    },
    DownloadFinished {
        op_id: u64,
    },
    VerifySucceeded {
        op_id: u64,
        version: String,
        release_url: String,
        notes: Option<String>,
    },
    DownloadOrVerifyFailed {
        op_id: u64,
        stage: AppUpdateFailureStage,
        reason: String,
    },
    RestartToUpdateRequested,
    HandoffFailed {
        reason: String,
    },
    OpenManualDownloadRequested,
    RollbackObserved {
        failed_version: String,
        reason: String,
    },
    DismissError,
}

/// Side effects emitted by [`AppUpdateMachine::step`] for the backend actor to execute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AppUpdateEffect {
    StartCheck { op_id: u64, manual: bool },
    StartDownloadAndVerify { op_id: u64, offer: AppUpdateOffer },
    ApplyAndRestart { version: String },
    OpenExternalUrl { url: String },
    NotifyError { title: String, detail: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct StagedReady {
    version: String,
    release_url: String,
    notes: Option<String>,
}

impl StagedReady {
    fn into_status(self) -> AppUpdateStatus {
        AppUpdateStatus::ReadyToRestart {
            version: self.version,
            release_url: self.release_url,
            notes: self.notes,
        }
    }
}

/// Pure application self-update state machine with monotonic operation fencing, staged-ready
/// protection, and post-rollback auto-download suppression.
#[derive(Clone, Debug)]
pub struct AppUpdateMachine {
    pub status: AppUpdateStatus,
    next_op_id: u64,
    active_op_id: Option<u64>,
    active_manual: bool,
    staged_ready: Option<StagedReady>,
    suppressed_auto_version: Option<String>,
}

impl Default for AppUpdateMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl AppUpdateMachine {
    #[must_use]
    pub fn new() -> Self {
        Self {
            status: AppUpdateStatus::Idle,
            next_op_id: 1,
            active_op_id: None,
            active_manual: false,
            staged_ready: None,
            suppressed_auto_version: None,
        }
    }

    #[must_use]
    pub const fn active_op_id(&self) -> Option<u64> {
        self.active_op_id
    }

    #[must_use]
    pub const fn active_manual(&self) -> bool {
        self.active_manual
    }

    #[must_use]
    pub const fn has_staged_ready(&self) -> bool {
        self.staged_ready.is_some()
    }

    #[must_use]
    pub fn staged_ready_version(&self) -> Option<&str> {
        self.staged_ready.as_ref().map(|s| s.version.as_str())
    }

    #[must_use]
    pub fn suppressed_auto_version(&self) -> Option<&str> {
        self.suppressed_auto_version.as_deref()
    }

    fn alloc_op_id(&mut self) -> u64 {
        let id = self.next_op_id;
        self.next_op_id = self.next_op_id.wrapping_add(1).max(1);
        id
    }

    fn restore_quiet_state(&mut self) {
        self.status = self
            .staged_ready
            .clone()
            .map_or(AppUpdateStatus::Idle, StagedReady::into_status);
    }

    fn is_version_suppressed_for_silent_check(&self, offer_version: &str) -> bool {
        if self.active_manual {
            return false;
        }
        let Some(suppressed) = self.suppressed_auto_version.as_deref() else {
            return false;
        };
        if offer_version == suppressed {
            return true;
        }
        match (
            AppVersion::parse_str(offer_version),
            AppVersion::parse_str(suppressed),
        ) {
            (Some(offer_ver), Some(suppressed_ver)) => offer_ver <= suppressed_ver,
            _ => false,
        }
    }

    pub fn step(&mut self, event: AppUpdateEvent) -> Vec<AppUpdateEffect> {
        match event {
            AppUpdateEvent::CheckRequested { manual } => match &self.status {
                // Never let background silent checks wipe a visible install/rollback failure.
                AppUpdateStatus::Failed {
                    stage: AppUpdateFailureStage::Install,
                    ..
                } if !manual => Vec::new(),
                AppUpdateStatus::Idle
                | AppUpdateStatus::UpToDate { .. }
                | AppUpdateStatus::Failed { .. }
                | AppUpdateStatus::ManualDownloadRequired { .. }
                | AppUpdateStatus::ReadyToRestart { .. } => {
                    let op_id = self.alloc_op_id();
                    self.active_op_id = Some(op_id);
                    self.active_manual = manual;
                    self.status = AppUpdateStatus::Checking { manual };
                    vec![AppUpdateEffect::StartCheck { op_id, manual }]
                }
                AppUpdateStatus::Checking {
                    manual: current_manual,
                } => {
                    if manual && !*current_manual {
                        self.active_manual = true;
                        self.status = AppUpdateStatus::Checking { manual: true };
                    }
                    Vec::new()
                }
                AppUpdateStatus::Downloading { .. } | AppUpdateStatus::Verifying { .. } => {
                    if manual {
                        self.active_manual = true;
                    }
                    Vec::new()
                }
                AppUpdateStatus::Installing { .. } => Vec::new(),
            },

            AppUpdateEvent::CheckFoundUpToDate {
                op_id,
                checked_at_unix,
            } => {
                if !matches!(self.status, AppUpdateStatus::Checking { .. })
                    || self.active_op_id != Some(op_id)
                {
                    return Vec::new();
                }
                self.active_op_id = None;
                if !self.active_manual && self.staged_ready.is_some() {
                    self.restore_quiet_state();
                } else {
                    self.staged_ready = None;
                    self.status = AppUpdateStatus::UpToDate { checked_at_unix };
                }
                Vec::new()
            }

            AppUpdateEvent::CheckFoundNewer {
                op_id,
                offer,
                capability,
            } => {
                if !matches!(self.status, AppUpdateStatus::Checking { .. })
                    || self.active_op_id != Some(op_id)
                {
                    return Vec::new();
                }
                match capability {
                    UpdateCapability::ManualOnly(reason) => {
                        if self.active_manual {
                            self.suppressed_auto_version = None;
                        }
                        self.active_op_id = None;
                        self.staged_ready = None;
                        self.status = AppUpdateStatus::ManualDownloadRequired {
                            version: offer.version,
                            release_url: offer.release_url,
                            reason,
                            notes: offer.notes,
                        };
                        Vec::new()
                    }
                    UpdateCapability::Replaceable => {
                        if self.is_version_suppressed_for_silent_check(&offer.version) {
                            self.active_op_id = None;
                            self.restore_quiet_state();
                            return Vec::new();
                        }
                        if self.active_manual {
                            self.suppressed_auto_version = None;
                        }
                        if let Some(staged) = self.staged_ready.clone()
                            && staged.version == offer.version
                        {
                            self.active_op_id = None;
                            self.status = staged.into_status();
                            return Vec::new();
                        }
                        let dl_op_id = self.alloc_op_id();
                        self.active_op_id = Some(dl_op_id);
                        self.status = AppUpdateStatus::Downloading {
                            version: offer.version.clone(),
                            received_bytes: 0,
                            total_bytes: offer.size_bytes,
                        };
                        vec![AppUpdateEffect::StartDownloadAndVerify {
                            op_id: dl_op_id,
                            offer,
                        }]
                    }
                }
            }

            AppUpdateEvent::CheckFailed { op_id, reason } => {
                if !matches!(self.status, AppUpdateStatus::Checking { .. })
                    || self.active_op_id != Some(op_id)
                {
                    return Vec::new();
                }
                self.active_op_id = None;
                if !self.active_manual {
                    self.restore_quiet_state();
                    Vec::new()
                } else {
                    self.status = AppUpdateStatus::Failed {
                        stage: AppUpdateFailureStage::Check,
                        reason: reason.clone(),
                        retryable: true,
                    };
                    vec![AppUpdateEffect::NotifyError {
                        title: "检查应用更新失败".into(),
                        detail: reason,
                    }]
                }
            }

            AppUpdateEvent::DownloadProgress {
                op_id,
                received_bytes,
                total_bytes,
            } => {
                let AppUpdateStatus::Downloading {
                    version,
                    total_bytes: existing_total,
                    ..
                } = &self.status
                else {
                    return Vec::new();
                };
                if self.active_op_id != Some(op_id) {
                    return Vec::new();
                }
                let effective_total = if total_bytes > 0 {
                    total_bytes
                } else {
                    *existing_total
                };
                let clamped_received = if effective_total > 0 {
                    received_bytes.min(effective_total)
                } else {
                    received_bytes
                };
                self.status = AppUpdateStatus::Downloading {
                    version: version.clone(),
                    received_bytes: clamped_received,
                    total_bytes: effective_total,
                };
                Vec::new()
            }

            AppUpdateEvent::DownloadFinished { op_id } => {
                let AppUpdateStatus::Downloading { version, .. } = &self.status else {
                    return Vec::new();
                };
                if self.active_op_id != Some(op_id) {
                    return Vec::new();
                }
                self.status = AppUpdateStatus::Verifying {
                    version: version.clone(),
                };
                Vec::new()
            }

            AppUpdateEvent::VerifySucceeded {
                op_id,
                version,
                release_url,
                notes,
            } => {
                if !matches!(self.status, AppUpdateStatus::Verifying { .. })
                    || self.active_op_id != Some(op_id)
                {
                    return Vec::new();
                }
                self.active_op_id = None;
                let staged = StagedReady {
                    version,
                    release_url,
                    notes,
                };
                self.status = staged.clone().into_status();
                self.staged_ready = Some(staged);
                Vec::new()
            }

            AppUpdateEvent::DownloadOrVerifyFailed {
                op_id,
                stage,
                reason,
            } => {
                if !matches!(
                    self.status,
                    AppUpdateStatus::Downloading { .. } | AppUpdateStatus::Verifying { .. }
                ) || self.active_op_id != Some(op_id)
                {
                    return Vec::new();
                }
                self.active_op_id = None;
                if !self.active_manual {
                    self.restore_quiet_state();
                    Vec::new()
                } else {
                    self.status = AppUpdateStatus::Failed {
                        stage,
                        reason: reason.clone(),
                        retryable: true,
                    };
                    vec![AppUpdateEffect::NotifyError {
                        title: format!("{}失败", stage.label()),
                        detail: reason,
                    }]
                }
            }

            AppUpdateEvent::RestartToUpdateRequested => {
                let AppUpdateStatus::ReadyToRestart { version, .. } = &self.status else {
                    return Vec::new();
                };
                let version = version.clone();
                self.active_op_id = None;
                self.status = AppUpdateStatus::Installing {
                    version: version.clone(),
                };
                vec![AppUpdateEffect::ApplyAndRestart { version }]
            }

            AppUpdateEvent::HandoffFailed { reason } => {
                if !matches!(self.status, AppUpdateStatus::Installing { .. }) {
                    return Vec::new();
                }
                self.active_op_id = None;
                self.staged_ready = None;
                self.status = AppUpdateStatus::Failed {
                    stage: AppUpdateFailureStage::Install,
                    reason: reason.clone(),
                    retryable: true,
                };
                vec![AppUpdateEffect::NotifyError {
                    title: "应用更新安装失败".into(),
                    detail: reason,
                }]
            }

            AppUpdateEvent::OpenManualDownloadRequested => {
                let AppUpdateStatus::ManualDownloadRequired { release_url, .. } = &self.status
                else {
                    return Vec::new();
                };
                let url = release_url.trim();
                if url.is_empty() {
                    return Vec::new();
                }
                vec![AppUpdateEffect::OpenExternalUrl {
                    url: url.to_string(),
                }]
            }

            AppUpdateEvent::RollbackObserved {
                failed_version,
                reason,
            } => {
                if !matches!(self.status, AppUpdateStatus::Idle) {
                    return Vec::new();
                }
                self.active_op_id = None;
                self.staged_ready = None;
                self.suppressed_auto_version = Some(failed_version.clone());
                self.status = AppUpdateStatus::Failed {
                    stage: AppUpdateFailureStage::Install,
                    reason: reason.clone(),
                    retryable: true,
                };
                vec![AppUpdateEffect::NotifyError {
                    title: format!("应用更新至 v{failed_version} 失败，已自动回滚"),
                    detail: reason,
                }]
            }

            AppUpdateEvent::DismissError => {
                if !matches!(self.status, AppUpdateStatus::Failed { .. }) {
                    return Vec::new();
                }
                self.restore_quiet_state();
                Vec::new()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;

    fn sample_offer(version: &str) -> AppUpdateOffer {
        AppUpdateOffer {
            version: version.into(),
            release_url: format!("https://github.com/xxxxzb/meowoo/releases/tag/v{version}"),
            notes: Some("修复若干问题".into()),
            asset_name: format!("Meowoo-{version}-macos-arm64.zip"),
            size_bytes: 12_000_000,
        }
    }

    #[test]
    fn app_version_parses_and_orders_semver_correctly() {
        let v020: AppVersion = "0.2.0".parse().unwrap();
        let v021: AppVersion = "v0.2.1".parse().unwrap();
        let v021_rc1: AppVersion = "0.2.1-rc.1".parse().unwrap();
        let v021_rc2: AppVersion = "0.2.1-rc.2".parse().unwrap();
        let v021_rc10: AppVersion = "0.2.1-rc.10".parse().unwrap();

        assert!(v021 > v020);
        assert!(v021 > v021_rc10);
        assert!(v021_rc10 > v021_rc2);
        assert!(v021_rc2 > v021_rc1);
        assert!(v021_rc1 > v020);
        assert_eq!(v021.to_string(), "0.2.1");
        assert!("0.2".parse::<AppVersion>().is_err());
        assert!("0.2.0-".parse::<AppVersion>().is_err());
        assert!("0.2.0-bad..pre".parse::<AppVersion>().is_err());
        assert!("0.3.0-rc..1".parse::<AppVersion>().is_err());
        assert!("01.2.3".parse::<AppVersion>().is_err());
        assert!("+1.2.3".parse::<AppVersion>().is_err());
    }

    #[test]
    fn app_version_strictly_rejects_semver_build_metadata() {
        assert!("0.31.2+e82adf4".parse::<AppVersion>().is_err());
        assert!("0.31.2-rc.1+e82adf4".parse::<AppVersion>().is_err());
        assert_eq!(AppVersion::parse_str("0.31.2+e82adf4"), None);
    }

    #[test]
    fn app_version_and_core_version_share_semver_ordering() {
        let pairs = [
            ("0.30.0-alpha.2", "0.30.0-alpha.10"),
            ("0.30.0-alpha.10", "0.30.0-beta.1"),
            ("0.30.0-rc.1", "0.30.0"),
        ];
        for (older, newer) in pairs {
            let a_old: AppVersion = older.parse().unwrap();
            let a_new: AppVersion = newer.parse().unwrap();
            let c_old: crate::types::CoreVersion = older.parse().unwrap();
            let c_new: crate::types::CoreVersion = newer.parse().unwrap();
            assert!(a_new > a_old, "{newer} > {older}");
            assert!(c_new.cmp_precedence(&c_old).is_gt(), "{newer} > {older}");
        }
    }

    #[test]
    fn silent_failure_never_clobbers_staged_ready_and_never_emits_error_toast() {
        let mut m = AppUpdateMachine::new();
        let fx = m.step(AppUpdateEvent::CheckRequested { manual: false });
        let op1 = match fx.as_slice() {
            [AppUpdateEffect::StartCheck { op_id, .. }] => *op_id,
            other => panic!("unexpected effects: {other:?}"),
        };
        let fx = m.step(AppUpdateEvent::CheckFoundNewer {
            op_id: op1,
            offer: sample_offer("0.3.0"),
            capability: UpdateCapability::Replaceable,
        });
        let dl_op = match fx.as_slice() {
            [AppUpdateEffect::StartDownloadAndVerify { op_id, .. }] => *op_id,
            other => panic!("unexpected effects: {other:?}"),
        };
        assert!(
            m.step(AppUpdateEvent::DownloadFinished { op_id: dl_op })
                .is_empty()
        );
        assert!(
            m.step(AppUpdateEvent::VerifySucceeded {
                op_id: dl_op,
                version: "0.3.0".into(),
                release_url: "https://github.com/xxxxzb/meowoo/releases/tag/v0.3.0".into(),
                notes: None,
            })
            .is_empty()
        );
        assert!(matches!(
            m.status,
            AppUpdateStatus::ReadyToRestart { ref version, .. } if version == "0.3.0"
        ));

        // Later silent check fails -> quietly restores ReadyToRestart(0.3.0).
        let fx = m.step(AppUpdateEvent::CheckRequested { manual: false });
        let op2 = match fx.as_slice() {
            [AppUpdateEffect::StartCheck { op_id, .. }] => *op_id,
            other => panic!("unexpected effects: {other:?}"),
        };
        let fail_fx = m.step(AppUpdateEvent::CheckFailed {
            op_id: op2,
            reason: "network offline".into(),
        });
        assert!(fail_fx.is_empty());
        assert!(matches!(
            m.status,
            AppUpdateStatus::ReadyToRestart { ref version, .. } if version == "0.3.0"
        ));
    }

    #[test]
    fn stale_op_ids_are_strictly_ignored() {
        let mut m = AppUpdateMachine::new();
        let _ = m.step(AppUpdateEvent::CheckRequested { manual: true });
        let active = m.active_op_id().unwrap();
        let stale = active + 100;

        let before = m.status.clone();
        assert!(
            m.step(AppUpdateEvent::CheckFoundUpToDate {
                op_id: stale,
                checked_at_unix: 10,
            })
            .is_empty()
        );
        assert!(
            m.step(AppUpdateEvent::CheckFoundNewer {
                op_id: stale,
                offer: sample_offer("0.3.0"),
                capability: UpdateCapability::Replaceable,
            })
            .is_empty()
        );
        assert!(
            m.step(AppUpdateEvent::CheckFailed {
                op_id: stale,
                reason: "stale".into(),
            })
            .is_empty()
        );
        assert_eq!(m.status, before);
        assert_eq!(m.active_op_id(), Some(active));
    }

    #[test]
    fn rollback_suppresses_silent_recheck_and_redownload_until_newer_version_or_manual_retry() {
        let mut m = AppUpdateMachine::new();
        let fx = m.step(AppUpdateEvent::RollbackObserved {
            failed_version: "0.3.0".into(),
            reason: "新版本启动超时".into(),
        });
        assert_eq!(fx.len(), 1);
        assert_eq!(m.suppressed_auto_version(), Some("0.3.0"));
        assert!(matches!(
            m.status,
            AppUpdateStatus::Failed {
                stage: AppUpdateFailureStage::Install,
                ..
            }
        ));

        // 1. Silent auto-check while rollback error is visible MUST be a no-op.
        let before = m.status.clone();
        assert!(
            m.step(AppUpdateEvent::CheckRequested { manual: false })
                .is_empty()
        );
        assert_eq!(m.status, before);
        assert_eq!(m.active_op_id(), None);

        // 2. After dismissing the error, silent check discovering the same (or older) version does NOT download.
        assert!(m.step(AppUpdateEvent::DismissError).is_empty());
        assert_eq!(m.status, AppUpdateStatus::Idle);
        assert_eq!(m.suppressed_auto_version(), Some("0.3.0"));

        let fx = m.step(AppUpdateEvent::CheckRequested { manual: false });
        let op1 = match fx.as_slice() {
            [
                AppUpdateEffect::StartCheck {
                    op_id,
                    manual: false,
                },
            ] => *op_id,
            other => panic!("unexpected effects: {other:?}"),
        };
        let suppressed_fx = m.step(AppUpdateEvent::CheckFoundNewer {
            op_id: op1,
            offer: sample_offer("0.3.0"),
            capability: UpdateCapability::Replaceable,
        });
        assert!(suppressed_fx.is_empty());
        assert_eq!(m.status, AppUpdateStatus::Idle);
        assert_eq!(m.suppressed_auto_version(), Some("0.3.0"));

        // 3. Silent check discovering a strictly newer version (0.3.1 > 0.3.0) DOES proceed.
        let fx = m.step(AppUpdateEvent::CheckRequested { manual: false });
        let op2 = match fx.as_slice() {
            [
                AppUpdateEffect::StartCheck {
                    op_id,
                    manual: false,
                },
            ] => *op_id,
            other => panic!("unexpected effects: {other:?}"),
        };
        let newer_fx = m.step(AppUpdateEvent::CheckFoundNewer {
            op_id: op2,
            offer: sample_offer("0.3.1"),
            capability: UpdateCapability::Replaceable,
        });
        assert!(matches!(
            newer_fx.as_slice(),
            [AppUpdateEffect::StartDownloadAndVerify { offer, .. }] if offer.version == "0.3.1"
        ));
        assert!(matches!(
            m.status,
            AppUpdateStatus::Downloading { ref version, .. } if version == "0.3.1"
        ));

        // 4. Explicit manual retry from RollbackObserved DOES clear suppression and download 0.3.0.
        let mut m2 = AppUpdateMachine::new();
        let _ = m2.step(AppUpdateEvent::RollbackObserved {
            failed_version: "0.3.0".into(),
            reason: "early exit".into(),
        });
        let fx = m2.step(AppUpdateEvent::CheckRequested { manual: true });
        let op3 = match fx.as_slice() {
            [
                AppUpdateEffect::StartCheck {
                    op_id,
                    manual: true,
                },
            ] => *op_id,
            other => panic!("unexpected effects: {other:?}"),
        };
        let retry_fx = m2.step(AppUpdateEvent::CheckFoundNewer {
            op_id: op3,
            offer: sample_offer("0.3.0"),
            capability: UpdateCapability::Replaceable,
        });
        assert!(matches!(
            retry_fx.as_slice(),
            [AppUpdateEffect::StartDownloadAndVerify { offer, .. }] if offer.version == "0.3.0"
        ));
        assert_eq!(m2.suppressed_auto_version(), None);
    }
}
