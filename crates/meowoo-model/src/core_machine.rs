//! Pure core-supervisor state machine (`step(&mut CoreStatus, CoreEvent) -> Vec<CoreEffect>`).
//!
//! No I/O, timers, or process handles live here; the runtime executes emitted effects.

use serde::{Deserialize, Serialize};

pub const MAX_CONSECUTIVE_FAILURES: u32 = 5;
pub const MAX_BACKOFF_SECS: u64 = 30;

crate::types::named_options! {
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum UpgradeStage(label -> &'static str) {
        Downloading => "正在下载新内核",
        Verifying => "正在校验 SHA-256",
        Extracting => "正在安全解压",
        Validating => "正在验证版本与配置",
        Authorizing => "等待管理员授权",
        Restarting => "正在切换内核",
        HealthChecking => "正在健康检查",
    }
}

impl UpgradeStage {
    #[must_use]
    pub const fn is_pre_swap(self) -> bool {
        matches!(
            self,
            Self::Downloading
                | Self::Verifying
                | Self::Extracting
                | Self::Validating
                | Self::Authorizing
        )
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
        previous: PreUpgradeCore,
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
    fn running_session(&self) -> Option<CoreSession> {
        match *self {
            Self::Running {
                pid,
                started_at_unix,
                under_helper,
                ..
            } => Some(CoreSession {
                pid,
                started_at_unix,
                under_helper,
            }),
            _ => None,
        }
    }

    #[must_use]
    pub fn live_session(&self) -> Option<CoreSession> {
        match *self {
            Self::Upgrading {
                previous: PreUpgradeCore::Alive(session),
                stage,
                ..
            } if stage.is_pre_swap() => Some(session),
            _ => self.running_session(),
        }
    }

    #[must_use]
    pub fn is_running(&self) -> bool {
        matches!(self, Self::Running { .. })
    }

    #[must_use]
    pub fn is_under_helper(&self) -> bool {
        self.running_session()
            .is_some_and(|session| session.under_helper)
    }

    #[must_use]
    pub fn running_pid(&self) -> Option<u32> {
        self.running_session().and_then(|session| session.pid)
    }

    #[must_use]
    pub fn running_version(&self) -> Option<&str> {
        match self {
            Self::Running { version, .. } => Some(version),
            Self::Upgrading { from_version, .. } => Some(from_version),
            Self::RollingBack { to_version, .. } => Some(to_version),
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
            Self::Upgrading {
                previous: PreUpgradeCore::Exited { .. },
                stage,
                ..
            } if stage.is_pre_swap() => "原内核已退出",
            Self::Upgrading { .. } => "内核升级中",
            Self::RollingBack { .. } => "正在回滚内核",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoreEvent {
    StartRequested,
    HealthCheckPassed(String, CoreSession),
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
    UpgradeSucceeded(String, CoreSession),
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
    RollbackSucceeded(String, CoreSession),
    RollbackFailed {
        reason: String,
    },
    /// Running core ownership migrated cleanly between user-mode `ManagedCore` and privileged
    /// `meowoo-helper` (or restarted on a new port under the active supervisor).
    SupervisionTransferred(String, CoreSession),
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

impl CoreEffect {
    fn notify(title: &str, detail: String) -> Self {
        Self::NotifyError {
            title: title.into(),
            detail,
        }
    }
}

/// Computes bounded exponential backoff: 1s, 2s, 4s, 8s, 16s, capped at 30s.
#[must_use]
pub fn backoff_secs(attempt: u32) -> u64 {
    let shift = attempt.saturating_sub(1).min(5);
    (1u64 << shift).min(MAX_BACKOFF_SECS)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct CoreSession {
    pub pid: Option<u32>,
    pub started_at_unix: u64,
    pub under_helper: bool,
}

impl CoreSession {
    fn running(self, version: String) -> CoreStatus {
        CoreStatus::Running {
            version,
            pid: self.pid,
            started_at_unix: self.started_at_unix,
            under_helper: self.under_helper,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum PreUpgradeCore {
    Alive(CoreSession),
    Exited { reason: String },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct CoreMachine {
    pub status: CoreStatus,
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
        self.status.live_session().is_some()
    }

    #[must_use]
    pub fn is_pre_swap_under_helper(&self) -> bool {
        matches!(self.status, CoreStatus::Upgrading { .. })
            && self
                .status
                .live_session()
                .is_some_and(|session| session.under_helper)
    }

    fn schedule_backoff(&mut self, attempt: u32, reason: String) -> CoreEffect {
        let wait_secs = backoff_secs(attempt);
        self.status = CoreStatus::Backoff {
            attempt,
            wait_secs,
            reason,
        };
        CoreEffect::ScheduleBackoff { attempt, wait_secs }
    }

    fn give_up(&mut self, title: &str, reason: String) -> CoreEffect {
        self.status = CoreStatus::GaveUp {
            reason: reason.clone(),
        };
        CoreEffect::notify(title, reason)
    }

    pub fn step(&mut self, event: CoreEvent) -> Vec<CoreEffect> {
        use CoreEffect::*;
        use CoreEvent::*;
        use CoreStatus::*;
        use std::mem::take;

        match (&mut self.status, event) {
            (Stopped | GaveUp { .. }, StartRequested) | (GaveUp { .. }, RetryRequested) => {
                self.status = Starting { attempt: 1 };
                vec![ReapStalePid, SpawnCore, StartHealthCheck]
            }
            (Backoff { attempt, .. }, BackoffElapsed) => {
                self.status = Starting {
                    attempt: attempt.saturating_add(1),
                };
                vec![SpawnCore, StartHealthCheck]
            }
            (Starting { .. }, HealthCheckPassed(version, session))
            | (Running { .. }, SupervisionTransferred(version, session))
            | (Upgrading { .. }, UpgradeSucceeded(version, session))
            | (RollingBack { .. }, RollbackSucceeded(version, session)) => {
                self.status = session.running(version);
                vec![ConnectStreams]
            }
            (Starting { attempt }, HealthCheckFailed { reason } | ProcessExited { reason, .. }) => {
                let attempt = *attempt;
                let next = if attempt >= MAX_CONSECUTIVE_FAILURES {
                    self.give_up("内核连续启动失败", reason)
                } else {
                    self.schedule_backoff(attempt, reason)
                };
                vec![DisconnectStreams, StopCore, next]
            }
            (Running { .. }, ProcessExited { reason, .. }) => {
                vec![DisconnectStreams, self.schedule_backoff(1, reason)]
            }
            (
                Running {
                    version,
                    pid,
                    started_at_unix,
                    under_helper,
                },
                UpgradeRequested { target_version },
            ) => {
                self.status = Upgrading {
                    previous: PreUpgradeCore::Alive(CoreSession {
                        pid: *pid,
                        started_at_unix: *started_at_unix,
                        under_helper: *under_helper,
                    }),
                    from_version: take(version),
                    to_version: target_version.clone(),
                    stage: UpgradeStage::Downloading,
                };
                vec![RunUpgrade { target_version }]
            }
            (Upgrading { stage, .. }, UpgradeStageChanged(next)) => {
                *stage = next;
                Vec::new()
            }
            (Upgrading { previous, .. }, ProcessExited { reason, .. })
                if matches!(previous, PreUpgradeCore::Alive(_)) =>
            {
                *previous = PreUpgradeCore::Exited { reason };
                vec![DisconnectStreams]
            }
            (
                Upgrading {
                    previous,
                    from_version,
                    ..
                },
                outcome @ (UpgradeAborted { .. } | UpgradeCanceled),
            ) => {
                let retry = match previous {
                    PreUpgradeCore::Alive(session) => {
                        self.status = session.running(take(from_version));
                        None
                    }
                    PreUpgradeCore::Exited { reason } => {
                        let reason = take(reason);
                        Some(self.schedule_backoff(1, reason))
                    }
                };
                match (retry, outcome) {
                    (None, UpgradeAborted { reason }) => vec![CoreEffect::notify(
                        "内核升级未执行，当前内核继续运行",
                        reason,
                    )],
                    (Some(retry), UpgradeAborted { reason }) => vec![
                        DisconnectStreams,
                        retry,
                        CoreEffect::notify("内核升级未执行，原内核已退出正在重连", reason),
                    ],
                    (Some(retry), _) => vec![DisconnectStreams, retry],
                    (None, _) => Vec::new(),
                }
            }
            (Upgrading { from_version, .. }, UpgradeFailed { reason }) => {
                self.status = RollingBack {
                    to_version: take(from_version),
                    reason: reason.clone(),
                };
                vec![
                    DisconnectStreams,
                    SpawnPreviousCore,
                    CoreEffect::notify("内核升级失败，正在回滚", reason),
                ]
            }
            (RollingBack { .. }, RollbackFailed { reason }) => {
                vec![self.give_up("内核回滚失败", reason)]
            }
            (Stopped, StopRequested) => Vec::new(),
            (_, StopRequested) => {
                self.status = Stopped;
                vec![DisconnectStreams, StopCore]
            }
            _ => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_labels_and_serialized_names_remain_distinct() {
        for (stage, name, label) in [
            (UpgradeStage::Downloading, "Downloading", "正在下载新内核"),
            (UpgradeStage::Verifying, "Verifying", "正在校验 SHA-256"),
            (UpgradeStage::Extracting, "Extracting", "正在安全解压"),
            (UpgradeStage::Validating, "Validating", "正在验证版本与配置"),
            (UpgradeStage::Authorizing, "Authorizing", "等待管理员授权"),
            (UpgradeStage::Restarting, "Restarting", "正在切换内核"),
            (
                UpgradeStage::HealthChecking,
                "HealthChecking",
                "正在健康检查",
            ),
        ] {
            assert_eq!(stage.label(), label);
            let wire = serde::de::value::StrDeserializer::<serde::de::value::Error>::new(name);
            assert_eq!(Deserialize::deserialize(wire).ok(), Some(stage));
        }
    }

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

        let fx = m.step(CoreEvent::HealthCheckPassed(
            "0.30.0".into(),
            CoreSession {
                pid: Some(42),
                started_at_unix: 100,
                under_helper: false,
            },
        ));
        assert!(m.status.is_running());
        assert_eq!(fx, vec![CoreEffect::ConnectStreams]);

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

        let fx = m.step(CoreEvent::RetryRequested);
        assert_eq!(m.status, CoreStatus::Starting { attempt: 1 });
        assert!(fx.contains(&CoreEffect::ReapStalePid));
    }

    #[test]
    fn upgrade_keeps_only_the_first_exit_reason_and_orders_recovery_effects() {
        use CoreEffect::*;
        use CoreEvent::*;

        let mut m = CoreMachine::new();
        m.step(StartRequested);
        m.step(HealthCheckPassed(
            "old".into(),
            CoreSession {
                pid: Some(7),
                started_at_unix: 17,
                under_helper: true,
            },
        ));
        m.step(UpgradeRequested {
            target_version: "new".into(),
        });
        assert_eq!(m.status.running_pid(), None);
        assert!(!m.status.is_under_helper());
        assert!(m.is_pre_swap_under_helper());
        let mut rollback = m.clone();
        for reason in ["first", "duplicate"] {
            m.step(ProcessExited {
                code: None,
                reason: reason.into(),
            });
        }
        assert_eq!(
            m.step(UpgradeAborted {
                reason: "checksum".into()
            }),
            [
                DisconnectStreams,
                ScheduleBackoff {
                    attempt: 1,
                    wait_secs: 1
                },
                NotifyError {
                    title: "内核升级未执行，原内核已退出正在重连".into(),
                    detail: "checksum".into()
                },
            ]
        );
        assert_eq!(
            m.status,
            CoreStatus::Backoff {
                attempt: 1,
                wait_secs: 1,
                reason: "first".into()
            }
        );

        rollback.step(UpgradeStageChanged(UpgradeStage::HealthChecking));
        assert_eq!(
            rollback.step(UpgradeFailed {
                reason: "timeout".into()
            }),
            [
                DisconnectStreams,
                SpawnPreviousCore,
                NotifyError {
                    title: "内核升级失败，正在回滚".into(),
                    detail: "timeout".into()
                },
            ]
        );
        assert_eq!(rollback.status.running_version(), Some("old"));
        assert_eq!(
            rollback.step(RollbackFailed {
                reason: "missing".into()
            }),
            [NotifyError {
                title: "内核回滚失败".into(),
                detail: "missing".into()
            }]
        );
        assert_eq!(
            rollback.step(StartRequested),
            [ReapStalePid, SpawnCore, StartHealthCheck]
        );
    }

    #[test]
    fn upgrade_failure_rolls_back_to_previous_version() {
        let mut m = CoreMachine::new();
        m.step(CoreEvent::StartRequested);
        m.step(CoreEvent::HealthCheckPassed(
            "0.30.0".into(),
            CoreSession {
                pid: Some(10),
                started_at_unix: 1,
                under_helper: false,
            },
        ));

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

        let fx = m.step(CoreEvent::RollbackSucceeded(
            "0.30.0".into(),
            CoreSession {
                pid: Some(11),
                started_at_unix: 2,
                under_helper: false,
            },
        ));
        assert!(m.status.is_running());
        assert_eq!(fx, vec![CoreEffect::ConnectStreams]);
    }

    #[test]
    fn pre_swap_upgrade_abort_restores_running_without_disconnecting_streams() {
        let mut m = CoreMachine::new();
        m.step(CoreEvent::StartRequested);
        m.step(CoreEvent::HealthCheckPassed(
            "0.30.0".into(),
            CoreSession {
                pid: Some(42),
                started_at_unix: 100,
                under_helper: false,
            },
        ));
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
        m.step(CoreEvent::HealthCheckPassed(
            "0.30.0".into(),
            CoreSession {
                pid: Some(42),
                started_at_unix: 100,
                under_helper: false,
            },
        ));
        assert!(!m.status.is_under_helper());

        let fx = m.step(CoreEvent::SupervisionTransferred(
            "0.30.0".into(),
            CoreSession {
                pid: Some(88),
                started_at_unix: 200,
                under_helper: true,
            },
        ));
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

        let fx = m.step(CoreEvent::SupervisionTransferred(
            "0.30.0".into(),
            CoreSession {
                pid: Some(99),
                started_at_unix: 300,
                under_helper: false,
            },
        ));
        assert_eq!(fx, vec![CoreEffect::ConnectStreams]);
        assert!(!m.status.is_under_helper());
        assert_eq!(m.status.running_pid(), Some(99));
    }

    #[test]
    fn pre_swap_process_exit_during_upgrade_enters_backoff_on_abort_instead_of_restoring_dead_pid()
    {
        let mut m = CoreMachine::new();
        m.step(CoreEvent::StartRequested);
        m.step(CoreEvent::HealthCheckPassed(
            "0.30.0".into(),
            CoreSession {
                pid: Some(42),
                started_at_unix: 100,
                under_helper: true,
            },
        ));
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
        live.step(CoreEvent::HealthCheckPassed(
            "0.30.0".into(),
            CoreSession {
                pid: Some(42),
                started_at_unix: 100,
                under_helper: false,
            },
        ));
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
        exited.step(CoreEvent::HealthCheckPassed(
            "0.30.0".into(),
            CoreSession {
                pid: Some(42),
                started_at_unix: 100,
                under_helper: false,
            },
        ));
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

        m.step(CoreEvent::HealthCheckPassed(
            "0.30.0".into(),
            CoreSession {
                pid: Some(42),
                started_at_unix: 100,
                under_helper: false,
            },
        ));
        assert!(m.has_live_core());

        m.step(CoreEvent::UpgradeRequested {
            target_version: "0.31.0".into(),
        });
        for stage in [
            UpgradeStage::Downloading,
            UpgradeStage::Verifying,
            UpgradeStage::Extracting,
            UpgradeStage::Validating,
            UpgradeStage::Authorizing,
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
