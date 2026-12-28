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

crate::types::named_options! {
    /// Reason in-place `.app` replacement is disabled and the user must download manually.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub enum ManualUpdateReason (label, detail) {
        AppTranslocation => (
            "当前在隔离目录运行",
            "请先将 Meowoo.app 拖入「应用程序」文件夹后再使用应用内更新，或前往发布页手动下载。"
        ),
        ReadOnlyDirectory => (
            "安装目录为只读",
            "当前应用所在目录不可写入（如从磁盘镜像运行或权限受限），请前往发布页手动下载替换。"
        ),
        DevelopmentBuild => (
            "开发构建需手动更新",
            "当前进程来自本地开发环境构建，请前往发布页下载正式安装包。"
        ),
        UnsupportedPlatform => (
            "当前平台暂不支持自动替换",
            "仅 macOS 正式包支持应用内原子替换，请前往发布页手动下载。"
        ),
        MissingPublicKey => (
            "未内置签名公钥",
            "当前构建未嵌入发布签名公钥，出于安全考虑已降级为前往发布页手动下载。"
        ),
    }
}

/// Whether the running app bundle can be atomically replaced in place.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum UpdateCapability {
    Replaceable,
    ManualOnly(ManualUpdateReason),
}

crate::types::named_options! {
/// Pipeline stage at which an app update failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AppUpdateFailureStage(label -> &'static str) {
        Check => "检查更新",
        Download => "下载安装包",
        Verify => "校验签名",
        Install => "安装更新",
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

impl AppUpdateEvent {
    fn op_id(&self) -> Option<u64> {
        match *self {
            Self::CheckFoundUpToDate { op_id, .. }
            | Self::CheckFoundNewer { op_id, .. }
            | Self::CheckFailed { op_id, .. }
            | Self::DownloadProgress { op_id, .. }
            | Self::DownloadFinished { op_id }
            | Self::VerifySucceeded { op_id, .. }
            | Self::DownloadOrVerifyFailed { op_id, .. } => Some(op_id),
            Self::CheckRequested { .. }
            | Self::RestartToUpdateRequested
            | Self::HandoffFailed { .. }
            | Self::OpenManualDownloadRequested
            | Self::RollbackObserved { .. }
            | Self::DismissError => None,
        }
    }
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

/// Pure application self-update state machine with monotonic operation fencing, staged-ready
/// protection, and post-rollback auto-download suppression.
#[derive(Clone, Debug, Default)]
pub struct AppUpdateMachine {
    pub status: AppUpdateStatus,
    last_op_id: u64,
    active: bool,
    active_manual: bool,
    staged_ready: Option<StagedReady>,
    suppressed_auto_version: Option<String>,
}

impl AppUpdateMachine {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub const fn active_op_id(&self) -> Option<u64> {
        if self.active {
            Some(self.last_op_id)
        } else {
            None
        }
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

    fn start_operation(&mut self, status: AppUpdateStatus) -> u64 {
        self.last_op_id = self.last_op_id.wrapping_add(1).max(1);
        self.active = true;
        self.status = status;
        self.last_op_id
    }

    fn restore_quiet_state(&mut self) {
        self.status = match &self.staged_ready {
            Some(staged) => AppUpdateStatus::ReadyToRestart {
                version: staged.version.clone(),
                release_url: staged.release_url.clone(),
                notes: staged.notes.clone(),
            },
            None => AppUpdateStatus::Idle,
        };
    }

    fn is_suppressed(&self, version: &str) -> bool {
        self.suppressed_auto_version().is_some_and(|failed| {
            version == failed
                || matches!(
                    (AppVersion::parse_str(version), AppVersion::parse_str(failed)),
                    (Some(offer), Some(rollback)) if offer <= rollback
                )
        })
    }

    fn fail(
        &mut self,
        stage: AppUpdateFailureStage,
        reason: String,
        title: Option<String>,
    ) -> Vec<AppUpdateEffect> {
        self.active = false;
        let Some(title) = title else {
            self.restore_quiet_state();
            return Vec::new();
        };
        self.status = AppUpdateStatus::Failed {
            stage,
            reason: reason.clone(),
            retryable: true,
        };
        vec![AppUpdateEffect::NotifyError {
            title,
            detail: reason,
        }]
    }

    pub fn step(&mut self, event: AppUpdateEvent) -> Vec<AppUpdateEffect> {
        use AppUpdateEffect::*;
        use AppUpdateEvent::*;
        use AppUpdateFailureStage::{Check, Install};
        use AppUpdateStatus::*;

        if let Some(id) = event.op_id()
            && self.active_op_id() != Some(id)
        {
            return Vec::new();
        }

        match (&mut self.status, event) {
            (Installing { .. }, CheckRequested { .. })
            | (Failed { stage: Install, .. }, CheckRequested { manual: false }) => {}
            (Checking { manual: current }, CheckRequested { manual }) => {
                if manual && !*current {
                    *current = true;
                    self.active_manual = true;
                }
            }
            (Downloading { .. } | Verifying { .. }, CheckRequested { manual }) => {
                self.active_manual |= manual;
            }
            (_, CheckRequested { manual }) => {
                self.active_manual = manual;
                let op_id = self.start_operation(Checking { manual });
                return vec![StartCheck { op_id, manual }];
            }
            (
                Checking { .. },
                CheckFoundUpToDate {
                    checked_at_unix, ..
                },
            ) => {
                self.active = false;
                if !self.active_manual && self.has_staged_ready() {
                    self.restore_quiet_state();
                } else {
                    self.staged_ready = None;
                    self.status = UpToDate { checked_at_unix };
                }
            }
            (
                Checking { .. },
                CheckFoundNewer {
                    offer, capability, ..
                },
            ) => {
                self.active = false;
                if self.active_manual {
                    self.suppressed_auto_version = None;
                }
                if let UpdateCapability::ManualOnly(reason) = capability {
                    self.staged_ready = None;
                    self.status = ManualDownloadRequired {
                        version: offer.version,
                        release_url: offer.release_url,
                        reason,
                        notes: offer.notes,
                    };
                } else if self.staged_ready_version() == Some(&offer.version)
                    || self.is_suppressed(&offer.version)
                {
                    self.restore_quiet_state();
                } else {
                    let op_id = self.start_operation(Downloading {
                        version: offer.version.clone(),
                        received_bytes: 0,
                        total_bytes: offer.size_bytes,
                    });
                    return vec![StartDownloadAndVerify { op_id, offer }];
                }
            }
            (Checking { .. }, CheckFailed { reason, .. }) => {
                let title = self.active_manual.then(|| "检查应用更新失败".into());
                return self.fail(Check, reason, title);
            }
            (
                Downloading {
                    received_bytes,
                    total_bytes,
                    ..
                },
                DownloadProgress {
                    received_bytes: received,
                    total_bytes: total,
                    ..
                },
            ) => {
                if total > 0 {
                    *total_bytes = total;
                }
                *received_bytes = if *total_bytes == 0 {
                    received
                } else {
                    received.min(*total_bytes)
                };
            }
            (Downloading { version, .. }, DownloadFinished { .. }) => {
                self.status = Verifying {
                    version: std::mem::take(version),
                };
            }
            (
                Verifying { .. },
                VerifySucceeded {
                    version,
                    release_url,
                    notes,
                    ..
                },
            ) => {
                self.active = false;
                self.staged_ready = Some(StagedReady {
                    version,
                    release_url,
                    notes,
                });
                self.restore_quiet_state();
            }
            (
                Downloading { .. } | Verifying { .. },
                DownloadOrVerifyFailed { stage, reason, .. },
            ) => {
                let title = self.active_manual.then(|| format!("{}失败", stage.label()));
                return self.fail(stage, reason, title);
            }
            (ReadyToRestart { version, .. }, RestartToUpdateRequested) => {
                let version = std::mem::take(version);
                self.active = false;
                self.status = Installing {
                    version: version.clone(),
                };
                return vec![ApplyAndRestart { version }];
            }
            (Installing { .. }, HandoffFailed { reason }) => {
                self.staged_ready = None;
                return self.fail(Install, reason, Some("应用更新安装失败".into()));
            }
            (ManualDownloadRequired { release_url, .. }, OpenManualDownloadRequested) => {
                let url = release_url.trim();
                if !url.is_empty() {
                    return vec![OpenExternalUrl { url: url.into() }];
                }
            }
            (
                Idle,
                RollbackObserved {
                    failed_version,
                    reason,
                },
            ) => {
                let title = format!("应用更新至 v{failed_version} 失败，已自动回滚");
                self.suppressed_auto_version = Some(failed_version);
                self.staged_ready = None;
                return self.fail(Install, reason, Some(title));
            }
            (Failed { .. }, DismissError) => self.restore_quiet_state(),
            _ => {}
        }
        Vec::new()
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
    fn stage_labels_and_serialized_names_remain_distinct() {
        for (stage, name, label) in [
            (AppUpdateFailureStage::Check, "Check", "检查更新"),
            (AppUpdateFailureStage::Download, "Download", "下载安装包"),
            (AppUpdateFailureStage::Verify, "Verify", "校验签名"),
            (AppUpdateFailureStage::Install, "Install", "安装更新"),
        ] {
            assert_eq!(stage.label(), label);
            let wire = serde::de::value::StrDeserializer::<serde::de::value::Error>::new(name);
            assert_eq!(Deserialize::deserialize(wire).ok(), Some(stage));
        }
    }

    #[test]
    fn manual_download_reasons_distinguish_security_and_deployment_conditions() {
        use ManualUpdateReason::*;
        for (reason, label, detail) in [
            (AppTranslocation, "隔离", "应用程序"),
            (ReadOnlyDirectory, "只读", "目录不可写入"),
            (DevelopmentBuild, "开发", "开发环境"),
            (UnsupportedPlatform, "平台", "macOS"),
            (MissingPublicKey, "签名公钥", "签名公钥"),
        ] {
            assert!(reason.label().contains(label));
            assert!(reason.detail().contains(detail));
            assert!(reason.detail().contains("发布页"));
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
    fn operation_wrap_and_manual_promotion_preserve_the_download_fence() {
        use AppUpdateEvent::*;

        let mut m = AppUpdateMachine {
            last_op_id: u64::MAX - 1,
            ..Default::default()
        };
        let check = u64::MAX;
        assert_eq!(
            m.step(CheckRequested { manual: false }),
            [AppUpdateEffect::StartCheck {
                op_id: check,
                manual: false
            }]
        );
        let mut offer = sample_offer("0.3.0");
        offer.size_bytes = 0;
        assert_eq!(
            m.step(CheckFoundNewer {
                op_id: check,
                offer: offer.clone(),
                capability: UpdateCapability::Replaceable
            }),
            [AppUpdateEffect::StartDownloadAndVerify { op_id: 1, offer }]
        );
        for op_id in [0, check] {
            assert!(m.step(DownloadFinished { op_id }).is_empty());
        }
        assert!(m.step(CheckRequested { manual: true }).is_empty());
        assert!(m.step(CheckRequested { manual: false }).is_empty());
        assert!(m.active_manual());
        assert_eq!(m.active_op_id(), Some(1));
        for (received, total, expected, known) in [
            (12, 0, 12, 0),
            (15, 10, 10, 10),
            (20, 0, 10, 10),
            (21, 30, 21, 30),
        ] {
            assert!(
                m.step(DownloadProgress {
                    op_id: 1,
                    received_bytes: received,
                    total_bytes: total
                })
                .is_empty()
            );
            assert_eq!(
                m.status,
                AppUpdateStatus::Downloading {
                    version: "0.3.0".into(),
                    received_bytes: expected,
                    total_bytes: known,
                }
            );
        }
        assert!(m.step(DownloadFinished { op_id: 1 }).is_empty());
        assert_eq!(m.active_op_id(), Some(1));
        assert_eq!(
            m.step(DownloadOrVerifyFailed {
                op_id: 1,
                stage: AppUpdateFailureStage::Verify,
                reason: "signature".into()
            }),
            [AppUpdateEffect::NotifyError {
                title: "校验签名失败".into(),
                detail: "signature".into()
            }]
        );
        assert_eq!(m.active_op_id(), None);
        assert!(m.active_manual());
    }

    #[test]
    fn same_version_and_dismissed_failure_restore_verified_metadata() {
        use AppUpdateEvent::*;

        let mut m = AppUpdateMachine::new();
        m.step(CheckRequested { manual: false });
        m.step(CheckFoundNewer {
            op_id: 1,
            offer: sample_offer("0.3.0"),
            capability: UpdateCapability::Replaceable,
        });
        m.step(DownloadFinished { op_id: 2 });
        m.step(VerifySucceeded {
            op_id: 2,
            version: "0.3.0".into(),
            release_url: "verified".into(),
            notes: Some("original".into()),
        });
        let ready = m.status.clone();
        assert!(matches!(ready, AppUpdateStatus::ReadyToRestart { .. }));
        m.step(CheckRequested { manual: true });
        assert!(
            m.step(CheckFoundNewer {
                op_id: 3,
                offer: sample_offer("0.3.0"),
                capability: UpdateCapability::Replaceable,
            })
            .is_empty()
        );
        assert_eq!(m.status, ready);
        m.step(CheckRequested { manual: false });
        m.step(CheckRequested { manual: true });
        assert_eq!(
            m.step(CheckFailed {
                op_id: 4,
                reason: "offline".into()
            }),
            [AppUpdateEffect::NotifyError {
                title: "检查应用更新失败".into(),
                detail: "offline".into()
            }]
        );
        assert!(m.step(DismissError).is_empty());
        assert_eq!(m.status, ready);
        m.step(CheckRequested { manual: true });
        m.step(CheckFoundUpToDate {
            op_id: 5,
            checked_at_unix: 17,
        });
        assert_eq!(
            m.status,
            AppUpdateStatus::UpToDate {
                checked_at_unix: 17
            }
        );
        assert!(!m.has_staged_ready());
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
    fn rollback_suppression_uses_exact_text_or_parsed_precedence() {
        use AppUpdateEvent::*;

        for (failed, offered, suppress) in [
            ("0.3.0-rc.10", "v0.3.0-rc.2", true),
            ("0.3.0-rc.10", "0.3.0", false),
            ("nightly", "nightly", true),
            ("nightly", "0.3.0", false),
            ("0.3.0", "nightly", false),
        ] {
            let mut m = AppUpdateMachine::new();
            m.step(RollbackObserved {
                failed_version: failed.into(),
                reason: "timeout".into(),
            });
            m.step(DismissError);
            m.step(CheckRequested { manual: false });
            let effects = m.step(CheckFoundNewer {
                op_id: 1,
                offer: sample_offer(offered),
                capability: UpdateCapability::Replaceable,
            });
            assert_eq!(effects.is_empty(), suppress, "{failed} -> {offered}");
            assert_eq!(m.status == AppUpdateStatus::Idle, suppress);
            assert_eq!(m.suppressed_auto_version(), Some(failed));
        }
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
