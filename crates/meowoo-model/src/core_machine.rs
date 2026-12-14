//! Pure core-supervisor state machine (`step(&mut CoreStatus, CoreEvent) -> Vec<CoreEffect>`).
//!
//! No I/O, timers, or process handles live here; the runtime executes emitted effects.

use serde::{Deserialize, Serialize};

pub const MAX_CONSECUTIVE_FAILURES: u32 = 5;
pub const MAX_BACKOFF_SECS: u64 = 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum UpgradeStage {
    Downloading,
    Verifying,
    Extracting,
    Validating,
    Restarting,
    HealthChecking,
}

impl UpgradeStage {
    #[must_use]
    pub const fn is_pre_swap(self) -> bool {
        matches!(
            self,
            Self::Downloading | Self::Verifying | Self::Extracting | Self::Validating
        )
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Downloading => "正在下载新内核",
            Self::Verifying => "正在校验 SHA-256",
            Self::Extracting => "正在安全解压",
            Self::Validating => "正在验证版本与配置",
            Self::Restarting => "正在切换内核",
            Self::HealthChecking => "正在健康检查",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum CoreStatus {
    #[default]
    Stopped,
    Starting {
        attempt: u32,
    },
    Running {
        version: String,
        pid: Option<u32>,
        started_at_unix: u64,
        under_helper: bool,
    },
    Backoff {
        attempt: u32,
        wait_secs: u64,
        reason: String,
    },
    GaveUp {
        reason: String,
    },
    Upgrading {
        from_version: String,
        to_version: String,
        stage: UpgradeStage,
    },
    RollingBack {
        to_version: String,
        reason: String,
    },
}

impl CoreStatus {
    #[must_use]
    pub fn is_running(&self) -> bool {
        matches!(self, Self::Running { .. })
    }

    #[must_use]
    pub fn is_under_helper(&self) -> bool {
        matches!(
            self,
            Self::Running {
                under_helper: true,
                ..
            }
        )
    }

    #[must_use]
    pub fn running_pid(&self) -> Option<u32> {
        match self {
            Self::Running { pid, .. } => *pid,
            _ => None,
        }
    }

    #[must_use]
    pub fn running_version(&self) -> Option<&str> {
        match self {
            Self::Running { version, .. } => Some(version.as_str()),
            Self::Upgrading { from_version, .. } => Some(from_version.as_str()),
            Self::RollingBack { to_version, .. } => Some(to_version.as_str()),
            _ => None,
        }
    }

    #[must_use]
    pub fn status_label(&self) -> &'static str {
        match self {
            Self::Stopped => "内核已停止",
            Self::Starting { .. } => "内核启动中",
            Self::Running { .. } => "内核运行中",
            Self::Backoff { .. } => "内核重连中",
            Self::GaveUp { .. } => "内核启动失败",
            Self::Upgrading { .. } => "内核升级中",
            Self::RollingBack { .. } => "正在回滚内核",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoreEvent {
    StartRequested,
    HealthCheckPassed {
        version: String,
        pid: Option<u32>,
        started_at_unix: u64,
        under_helper: bool,
    },
    HealthCheckFailed {
        reason: String,
    },
    ProcessExited {
        code: Option<i32>,
        reason: String,
    },
    BackoffElapsed,
    StopRequested,
    RetryRequested,
    UpgradeRequested {
        target_version: String,
    },
    UpgradeStageChanged(UpgradeStage),
    UpgradeSucceeded {
        version: String,
        pid: Option<u32>,
        started_at_unix: u64,
        under_helper: bool,
    },
    /// Upgrade failed before stopping the running core (e.g. download, SHA-256, or `-t` check).
    /// Restores the live running core, or enters backoff if it exited during staging.
    UpgradeAborted {
        reason: String,
    },
    /// Upgrade canceled before stopping the running core (e.g. update channel switched).
    /// Restores the live running core without an error toast, or enters backoff if it exited.
    UpgradeCanceled,
    /// Upgrade failed after stopping the old core; triggers rollback to previous version.
    UpgradeFailed {
        reason: String,
    },
    RollbackSucceeded {
        version: String,
        pid: Option<u32>,
        started_at_unix: u64,
        under_helper: bool,
    },
    RollbackFailed {
        reason: String,
    },
    /// Running core ownership migrated cleanly between user-mode `ManagedCore` and privileged
    /// `meowoo-helper` (or restarted on a new port under the active supervisor).
    SupervisionTransferred {
        version: String,
        pid: Option<u32>,
        started_at_unix: u64,
        under_helper: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoreEffect {
    ReapStalePid,
    SpawnCore,
    StartHealthCheck,
    ScheduleBackoff { attempt: u32, wait_secs: u64 },
    StopCore,
    ConnectStreams,
    DisconnectStreams,
    RunUpgrade { target_version: String },
    SpawnPreviousCore,
    NotifyError { title: String, detail: String },
}

/// Computes bounded exponential backoff: 1s, 2s, 4s, 8s, 16s, capped at 30s.
#[must_use]
pub fn backoff_secs(attempt: u32) -> u64 {
    let shift = attempt.saturating_sub(1).min(5);
    (1u64 << shift).min(MAX_BACKOFF_SECS)
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum PreUpgradeCore {
    Alive(CoreStatus),
    Exited { reason: String },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct CoreMachine {
    pub status: CoreStatus,
    pre_upgrade_core: Option<PreUpgradeCore>,
}

impl CoreMachine {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` while a live core process is serving traffic: either `CoreStatus::Running`
    /// or a pre-swap upgrade stage whose pre-upgrade core has not exited.
    #[must_use]
    pub fn has_live_core(&self) -> bool {
        match (&self.status, &self.pre_upgrade_core) {
            (CoreStatus::Running { .. }, _) => true,
            (
                CoreStatus::Upgrading { stage, .. },
                Some(PreUpgradeCore::Alive(CoreStatus::Running { .. })),
            ) => stage.is_pre_swap(),
            _ => false,
        }
    }

    /// Returns `true` when in a pre-swap upgrade stage while the still-running old core is
    /// supervised by `meowoo-helper` so helper supervision keeps watching for crashes.
    #[must_use]
    pub fn is_pre_swap_under_helper(&self) -> bool {
        matches!(
            (&self.status, &self.pre_upgrade_core),
            (
                CoreStatus::Upgrading { stage, .. },
                Some(PreUpgradeCore::Alive(CoreStatus::Running {
                    under_helper: true,
                    ..
                }))
            ) if stage.is_pre_swap()
        )
    }

    pub fn step(&mut self, event: CoreEvent) -> Vec<CoreEffect> {
        match (&self.status, event) {
            (CoreStatus::Stopped, CoreEvent::StartRequested) => {
                self.status = CoreStatus::Starting { attempt: 1 };
                vec![
                    CoreEffect::ReapStalePid,
                    CoreEffect::SpawnCore,
                    CoreEffect::StartHealthCheck,
                ]
            }
            (
                CoreStatus::Starting { .. },
                CoreEvent::HealthCheckPassed {
                    version,
                    pid,
                    started_at_unix,
                    under_helper,
                },
            ) => {
                self.status = CoreStatus::Running {
                    version,
                    pid,
                    started_at_unix,
                    under_helper,
                };
                vec![CoreEffect::ConnectStreams]
            }
            (
                CoreStatus::Starting { attempt },
                CoreEvent::HealthCheckFailed { reason } | CoreEvent::ProcessExited { reason, .. },
            ) => {
                let next_attempt = *attempt;
                if next_attempt >= MAX_CONSECUTIVE_FAILURES {
                    self.status = CoreStatus::GaveUp {
                        reason: reason.clone(),
                    };
                    vec![
                        CoreEffect::DisconnectStreams,
                        CoreEffect::StopCore,
                        CoreEffect::NotifyError {
                            title: "内核连续启动失败".into(),
                            detail: reason,
                        },
                    ]
                } else {
                    let wait_secs = backoff_secs(next_attempt);
                    self.status = CoreStatus::Backoff {
                        attempt: next_attempt,
                        wait_secs,
                        reason,
                    };
                    vec![
                        CoreEffect::DisconnectStreams,
                        CoreEffect::StopCore,
                        CoreEffect::ScheduleBackoff {
                            attempt: next_attempt,
                            wait_secs,
                        },
                    ]
                }
            }
            (CoreStatus::Running { .. }, CoreEvent::ProcessExited { reason, .. }) => {
                let wait_secs = backoff_secs(1);
                self.status = CoreStatus::Backoff {
                    attempt: 1,
                    wait_secs,
                    reason,
                };
                vec![
                    CoreEffect::DisconnectStreams,
                    CoreEffect::ScheduleBackoff {
                        attempt: 1,
                        wait_secs,
                    },
                ]
            }
            (CoreStatus::Backoff { attempt, .. }, CoreEvent::BackoffElapsed) => {
                let next = attempt.saturating_add(1);
                self.status = CoreStatus::Starting { attempt: next };
                vec![CoreEffect::SpawnCore, CoreEffect::StartHealthCheck]
            }
            (CoreStatus::GaveUp { .. }, CoreEvent::RetryRequested | CoreEvent::StartRequested) => {
                self.status = CoreStatus::Starting { attempt: 1 };
                vec![
                    CoreEffect::ReapStalePid,
                    CoreEffect::SpawnCore,
                    CoreEffect::StartHealthCheck,
                ]
            }
            (
                CoreStatus::Running {
                    version,
                    pid,
                    started_at_unix,
                    under_helper,
                },
                CoreEvent::UpgradeRequested { target_version },
            ) => {
                let from_version = version.clone();
                self.pre_upgrade_core = Some(PreUpgradeCore::Alive(CoreStatus::Running {
                    version: from_version.clone(),
                    pid: *pid,
                    started_at_unix: *started_at_unix,
                    under_helper: *under_helper,
                }));
                self.status = CoreStatus::Upgrading {
                    from_version,
                    to_version: target_version.clone(),
                    stage: UpgradeStage::Downloading,
                };
                vec![CoreEffect::RunUpgrade { target_version }]
            }
            (
                CoreStatus::Upgrading {
                    from_version,
                    to_version,
                    ..
                },
                CoreEvent::UpgradeStageChanged(stage),
            ) => {
                self.status = CoreStatus::Upgrading {
                    from_version: from_version.clone(),
                    to_version: to_version.clone(),
                    stage,
                };
                Vec::new()
            }
            (CoreStatus::Upgrading { .. }, CoreEvent::ProcessExited { reason, .. }) => {
                if matches!(self.pre_upgrade_core, Some(PreUpgradeCore::Alive(_))) {
                    self.pre_upgrade_core = Some(PreUpgradeCore::Exited { reason });
                    vec![CoreEffect::DisconnectStreams]
                } else {
                    Vec::new()
                }
            }
            (
                CoreStatus::Upgrading { .. },
                CoreEvent::UpgradeSucceeded {
                    version,
                    pid,
                    started_at_unix,
                    under_helper,
                },
            ) => {
                self.pre_upgrade_core = None;
                self.status = CoreStatus::Running {
                    version,
                    pid,
                    started_at_unix,
                    under_helper,
                };
                vec![CoreEffect::ConnectStreams]
            }
            (CoreStatus::Upgrading { from_version, .. }, CoreEvent::UpgradeAborted { reason }) => {
                let from_version = from_version.clone();
                self.abort_pre_swap_upgrade(&from_version, Some(reason))
            }
            (CoreStatus::Upgrading { from_version, .. }, CoreEvent::UpgradeCanceled) => {
                let from_version = from_version.clone();
                self.abort_pre_swap_upgrade(&from_version, None)
            }
            (CoreStatus::Upgrading { from_version, .. }, CoreEvent::UpgradeFailed { reason }) => {
                self.pre_upgrade_core = None;
                let prev = from_version.clone();
                self.status = CoreStatus::RollingBack {
                    to_version: prev,
                    reason: reason.clone(),
                };
                vec![
                    CoreEffect::DisconnectStreams,
                    CoreEffect::SpawnPreviousCore,
                    CoreEffect::NotifyError {
                        title: "内核升级失败，正在回滚".into(),
                        detail: reason,
                    },
                ]
            }
            (
                CoreStatus::RollingBack { .. },
                CoreEvent::RollbackSucceeded {
                    version,
                    pid,
                    started_at_unix,
                    under_helper,
                },
            ) => {
                self.status = CoreStatus::Running {
                    version,
                    pid,
                    started_at_unix,
                    under_helper,
                };
                vec![CoreEffect::ConnectStreams]
            }
            (CoreStatus::RollingBack { .. }, CoreEvent::RollbackFailed { reason }) => {
                self.status = CoreStatus::GaveUp {
                    reason: reason.clone(),
                };
                vec![CoreEffect::NotifyError {
                    title: "内核回滚失败".into(),
                    detail: reason,
                }]
            }
            (
                CoreStatus::Running { .. },
                CoreEvent::SupervisionTransferred {
                    version,
                    pid,
                    started_at_unix,
                    under_helper,
                },
            ) => {
                self.status = CoreStatus::Running {
                    version,
                    pid,
                    started_at_unix,
                    under_helper,
                };
                vec![CoreEffect::ConnectStreams]
            }
            (_, CoreEvent::StopRequested) => {
                if self.status == CoreStatus::Stopped {
                    Vec::new()
                } else {
                    self.pre_upgrade_core = None;
                    self.status = CoreStatus::Stopped;
                    vec![CoreEffect::DisconnectStreams, CoreEffect::StopCore]
                }
            }
            _ => Vec::new(),
        }
    }

    fn abort_pre_swap_upgrade(
        &mut self,
        from_version: &str,
        notify_reason: Option<String>,
    ) -> Vec<CoreEffect> {
        match self.pre_upgrade_core.take() {
            Some(PreUpgradeCore::Alive(prev)) => {
                self.status = prev;
                match notify_reason {
                    Some(detail) => vec![CoreEffect::NotifyError {
                        title: "内核升级未执行，当前内核继续运行".into(),
                        detail,
                    }],
                    None => Vec::new(),
                }
            }
            Some(PreUpgradeCore::Exited {
                reason: exit_reason,
            }) => {
                let wait_secs = backoff_secs(1);
                self.status = CoreStatus::Backoff {
                    attempt: 1,
                    wait_secs,
                    reason: exit_reason,
                };
                let mut fx = vec![
                    CoreEffect::DisconnectStreams,
                    CoreEffect::ScheduleBackoff {
                        attempt: 1,
                        wait_secs,
                    },
                ];
                if let Some(detail) = notify_reason {
                    fx.push(CoreEffect::NotifyError {
                        title: "内核升级未执行，原内核已退出正在重连".into(),
                        detail,
                    });
                }
                fx
            }
            None => {
                let wait_secs = backoff_secs(1);
                self.status = CoreStatus::Backoff {
                    attempt: 1,
                    wait_secs,
                    reason: format!("升级中止且原内核 {from_version} 状态丢失"),
                };
                let mut fx = vec![
                    CoreEffect::DisconnectStreams,
                    CoreEffect::ScheduleBackoff {
                        attempt: 1,
                        wait_secs,
                    },
                ];
                if let Some(detail) = notify_reason {
                    fx.push(CoreEffect::NotifyError {
                        title: "内核升级未执行，正在重连内核".into(),
                        detail,
                    });
                }
                fx
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_running_crash_backoff_and_give_up() {
        let mut m = CoreMachine::new();
        let fx = m.step(CoreEvent::StartRequested);
        assert_eq!(m.status, CoreStatus::Starting { attempt: 1 });
        assert_eq!(
            fx,
            vec![
                CoreEffect::ReapStalePid,
                CoreEffect::SpawnCore,
                CoreEffect::StartHealthCheck,
            ]
        );

        let fx = m.step(CoreEvent::HealthCheckPassed {
            version: "0.30.0".into(),
            pid: Some(42),
            started_at_unix: 100,
            under_helper: false,
        });
        assert!(m.status.is_running());
        assert_eq!(fx, vec![CoreEffect::ConnectStreams]);

        // Unexpected exit enters backoff at attempt 1 (1s)
        let fx = m.step(CoreEvent::ProcessExited {
            code: Some(1),
            reason: "segfault".into(),
        });
        assert!(matches!(
            m.status,
            CoreStatus::Backoff {
                attempt: 1,
                wait_secs: 1,
                ..
            }
        ));
        assert!(fx.contains(&CoreEffect::DisconnectStreams));

        // Fail attempts 2..=5 -> GaveUp on 5th consecutive failure
        for expected_attempt in 2..=5 {
            let _ = m.step(CoreEvent::BackoffElapsed);
            assert_eq!(
                m.status,
                CoreStatus::Starting {
                    attempt: expected_attempt
                }
            );
            let fx = m.step(CoreEvent::HealthCheckFailed {
                reason: "timeout".into(),
            });
            if expected_attempt < 5 {
                assert!(matches!(
                    m.status,
                    CoreStatus::Backoff {
                        attempt,
                        ..
                    } if attempt == expected_attempt
                ));
            } else {
                assert!(matches!(m.status, CoreStatus::GaveUp { .. }));
                assert!(
                    fx.iter()
                        .any(|e| matches!(e, CoreEffect::NotifyError { .. }))
                );
            }
        }

        // User retry resets attempt counter to 1
        let fx = m.step(CoreEvent::RetryRequested);
        assert_eq!(m.status, CoreStatus::Starting { attempt: 1 });
        assert!(fx.contains(&CoreEffect::ReapStalePid));
    }

    #[test]
    fn upgrade_failure_rolls_back_to_previous_version() {
        let mut m = CoreMachine::new();
        m.step(CoreEvent::StartRequested);
        m.step(CoreEvent::HealthCheckPassed {
            version: "0.30.0".into(),
            pid: Some(10),
            started_at_unix: 1,
            under_helper: false,
        });

        let fx = m.step(CoreEvent::UpgradeRequested {
            target_version: "0.31.0".into(),
        });
        assert_eq!(
            fx,
            vec![CoreEffect::RunUpgrade {
                target_version: "0.31.0".into()
            }]
        );

        let fx = m.step(CoreEvent::UpgradeFailed {
            reason: "config check failed".into(),
        });
        assert!(matches!(
            m.status,
            CoreStatus::RollingBack { ref to_version, .. } if to_version == "0.30.0"
        ));
        assert!(fx.contains(&CoreEffect::SpawnPreviousCore));

        let fx = m.step(CoreEvent::RollbackSucceeded {
            version: "0.30.0".into(),
            pid: Some(11),
            started_at_unix: 2,
            under_helper: false,
        });
        assert!(m.status.is_running());
        assert_eq!(fx, vec![CoreEffect::ConnectStreams]);
    }

    #[test]
    fn pre_swap_upgrade_abort_restores_running_without_disconnecting_streams() {
        let mut m = CoreMachine::new();
        m.step(CoreEvent::StartRequested);
        m.step(CoreEvent::HealthCheckPassed {
            version: "0.30.0".into(),
            pid: Some(42),
            started_at_unix: 100,
            under_helper: false,
        });
        m.step(CoreEvent::UpgradeRequested {
            target_version: "0.31.0".into(),
        });
        let fx = m.step(CoreEvent::UpgradeAborted {
            reason: "download timed out".into(),
        });
        assert_eq!(
            m.status,
            CoreStatus::Running {
                version: "0.30.0".into(),
                pid: Some(42),
                started_at_unix: 100,
                under_helper: false,
            }
        );
        assert!(!fx.contains(&CoreEffect::DisconnectStreams));
        assert!(!fx.contains(&CoreEffect::SpawnPreviousCore));
        assert!(matches!(fx.as_slice(), [CoreEffect::NotifyError { .. }]));
    }

    #[test]
    fn stop_is_idempotent_and_never_restarts() {
        let mut m = CoreMachine::new();
        m.step(CoreEvent::StartRequested);
        let fx = m.step(CoreEvent::StopRequested);
        assert_eq!(m.status, CoreStatus::Stopped);
        assert_eq!(
            fx,
            vec![CoreEffect::DisconnectStreams, CoreEffect::StopCore]
        );
        assert!(m.step(CoreEvent::StopRequested).is_empty());
        assert!(
            m.step(CoreEvent::ProcessExited {
                code: Some(0),
                reason: "normal".into(),
            })
            .is_empty()
        );
    }

    #[test]
    fn supervision_transfer_updates_under_helper_and_upgrade_abort_preserves_it() {
        let mut m = CoreMachine::new();
        m.step(CoreEvent::StartRequested);
        m.step(CoreEvent::HealthCheckPassed {
            version: "0.30.0".into(),
            pid: Some(42),
            started_at_unix: 100,
            under_helper: false,
        });
        assert!(!m.status.is_under_helper());

        // Transfer from user-mode ManagedCore -> privileged helper
        let fx = m.step(CoreEvent::SupervisionTransferred {
            version: "0.30.0".into(),
            pid: Some(88),
            started_at_unix: 200,
            under_helper: true,
        });
        assert_eq!(fx, vec![CoreEffect::ConnectStreams]);
        assert!(m.status.is_under_helper());
        assert_eq!(m.status.running_pid(), Some(88));

        // Pre-swap upgrade abort must preserve under_helper == true
        m.step(CoreEvent::UpgradeRequested {
            target_version: "0.31.0".into(),
        });
        m.step(CoreEvent::UpgradeAborted {
            reason: "network error".into(),
        });
        assert_eq!(
            m.status,
            CoreStatus::Running {
                version: "0.30.0".into(),
                pid: Some(88),
                started_at_unix: 200,
                under_helper: true,
            }
        );

        // Migrate back to user-mode ManagedCore on helper uninstall
        let fx = m.step(CoreEvent::SupervisionTransferred {
            version: "0.30.0".into(),
            pid: Some(99),
            started_at_unix: 300,
            under_helper: false,
        });
        assert_eq!(fx, vec![CoreEffect::ConnectStreams]);
        assert!(!m.status.is_under_helper());
        assert_eq!(m.status.running_pid(), Some(99));
    }

    #[test]
    fn pre_swap_process_exit_during_upgrade_enters_backoff_on_abort_instead_of_restoring_dead_pid()
    {
        let mut m = CoreMachine::new();
        m.step(CoreEvent::StartRequested);
        m.step(CoreEvent::HealthCheckPassed {
            version: "0.30.0".into(),
            pid: Some(42),
            started_at_unix: 100,
            under_helper: true,
        });
        m.step(CoreEvent::UpgradeRequested {
            target_version: "0.31.0".into(),
        });
        assert!(m.is_pre_swap_under_helper());

        let exit_fx = m.step(CoreEvent::ProcessExited {
            code: Some(137),
            reason: "killed".into(),
        });
        assert_eq!(exit_fx, vec![CoreEffect::DisconnectStreams]);
        assert!(matches!(
            m.status,
            CoreStatus::Upgrading {
                stage: UpgradeStage::Downloading,
                ..
            }
        ));
        assert!(!m.is_pre_swap_under_helper());

        assert!(
            m.step(CoreEvent::ProcessExited {
                code: Some(137),
                reason: "killed".into(),
            })
            .is_empty()
        );

        let abort_fx = m.step(CoreEvent::UpgradeAborted {
            reason: "sha mismatch".into(),
        });
        assert_eq!(
            m.status,
            CoreStatus::Backoff {
                attempt: 1,
                wait_secs: 1,
                reason: "killed".into(),
            }
        );
        assert!(abort_fx.contains(&CoreEffect::DisconnectStreams));
        assert!(abort_fx.contains(&CoreEffect::ScheduleBackoff {
            attempt: 1,
            wait_secs: 1,
        }));
        assert!(
            abort_fx
                .iter()
                .any(|e| matches!(e, CoreEffect::NotifyError { .. }))
        );
    }

    #[test]
    fn upgrade_canceled_omits_error_notification_for_live_and_exited_cores() {
        let mut live = CoreMachine::new();
        live.step(CoreEvent::StartRequested);
        live.step(CoreEvent::HealthCheckPassed {
            version: "0.30.0".into(),
            pid: Some(42),
            started_at_unix: 100,
            under_helper: false,
        });
        live.step(CoreEvent::UpgradeRequested {
            target_version: "0.31.0".into(),
        });
        let fx = live.step(CoreEvent::UpgradeCanceled);
        assert_eq!(
            live.status,
            CoreStatus::Running {
                version: "0.30.0".into(),
                pid: Some(42),
                started_at_unix: 100,
                under_helper: false,
            }
        );
        assert!(fx.is_empty());

        let mut exited = CoreMachine::new();
        exited.step(CoreEvent::StartRequested);
        exited.step(CoreEvent::HealthCheckPassed {
            version: "0.30.0".into(),
            pid: Some(42),
            started_at_unix: 100,
            under_helper: false,
        });
        exited.step(CoreEvent::UpgradeRequested {
            target_version: "0.31.0".into(),
        });
        exited.step(CoreEvent::ProcessExited {
            code: Some(9),
            reason: "killed".into(),
        });
        let fx = exited.step(CoreEvent::UpgradeCanceled);
        assert_eq!(
            exited.status,
            CoreStatus::Backoff {
                attempt: 1,
                wait_secs: 1,
                reason: "killed".into(),
            }
        );
        assert_eq!(
            fx,
            vec![
                CoreEffect::DisconnectStreams,
                CoreEffect::ScheduleBackoff {
                    attempt: 1,
                    wait_secs: 1,
                },
            ]
        );
    }

    #[test]
    fn has_live_core_tracks_running_pre_swap_exit_and_post_swap_stages() {
        let mut m = CoreMachine::new();
        assert!(!m.has_live_core());

        m.step(CoreEvent::StartRequested);
        assert!(!m.has_live_core());

        m.step(CoreEvent::HealthCheckPassed {
            version: "0.30.0".into(),
            pid: Some(42),
            started_at_unix: 100,
            under_helper: false,
        });
        assert!(m.has_live_core());

        m.step(CoreEvent::UpgradeRequested {
            target_version: "0.31.0".into(),
        });
        for stage in [
            UpgradeStage::Downloading,
            UpgradeStage::Verifying,
            UpgradeStage::Extracting,
            UpgradeStage::Validating,
        ] {
            m.step(CoreEvent::UpgradeStageChanged(stage));
            assert!(
                m.has_live_core(),
                "pre-swap stage {stage:?} with alive old core must report has_live_core == true"
            );
        }

        let mut aborted = m.clone();
        aborted.step(CoreEvent::UpgradeAborted {
            reason: "network error".into(),
        });
        assert!(aborted.has_live_core());

        let mut exited = m.clone();
        exited.step(CoreEvent::ProcessExited {
            code: Some(137),
            reason: "killed".into(),
        });
        assert!(!exited.has_live_core());
        exited.step(CoreEvent::UpgradeCanceled);
        assert!(matches!(exited.status, CoreStatus::Backoff { .. }));
        assert!(!exited.has_live_core());

        for stage in [UpgradeStage::Restarting, UpgradeStage::HealthChecking] {
            m.step(CoreEvent::UpgradeStageChanged(stage));
            assert!(
                !m.has_live_core(),
                "post-swap stage {stage:?} must report has_live_core == false"
            );
        }

        m.step(CoreEvent::UpgradeFailed {
            reason: "health check failed".into(),
        });
        assert!(matches!(m.status, CoreStatus::RollingBack { .. }));
        assert!(!m.has_live_core());

        m.step(CoreEvent::RollbackFailed {
            reason: "rollback failed".into(),
        });
        assert!(matches!(m.status, CoreStatus::GaveUp { .. }));
        assert!(!m.has_live_core());

        m.step(CoreEvent::StopRequested);
        assert_eq!(m.status, CoreStatus::Stopped);
        assert!(!m.has_live_core());
    }
}
