use std::collections::HashSet;
use std::net::IpAddr;

use meowoo_model::format::{format_bytes, redact_urls_in_text};
use meowoo_model::{AppState, OutboundMode, Port, ProxyNode, ResolvedUsageView, UsageAlertLevel};

use crate::bridge::TrayInputs;
use meowoo_model::api::DelayStatus;
use meowoo_model::stats::UsageOutlook;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayCopy {
    Address,
    Terminal,
}

impl TrayCopy {
    #[must_use]
    pub fn text(self, port: Port) -> String {
        let address = format!("http://127.0.0.1:{port}");
        match self {
            Self::Address => address,
            Self::Terminal => format!(
                "export http_proxy={address} https_proxy={address} all_proxy=socks5h://127.0.0.1:{port}"
            ),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TraySelection {
    SwitchSubscription(String),
    SelectProxy {
        subscription_id: Option<String>,
        group: String,
        node: String,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub struct TrayChoice {
    pub label: String,
    pub selected: bool,
    pub target: TraySelection,
}

#[derive(Debug, PartialEq, Eq)]
pub struct TrayChoiceMenu {
    pub title: String,
    pub choices: Vec<TrayChoice>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct TrayQuickActions {
    pub subscriptions: TrayChoiceMenu,
    pub exit_line: String,
    pub usage_line: String,
    pub budget: Option<String>,
    pub favorites: TrayChoiceMenu,
    pub recent: TrayChoiceMenu,
    pub copy_port: Option<Port>,
    pub check_title: String,
    pub check_enabled: bool,
}

impl TrayQuickActions {
    pub(crate) fn from_app(app: &AppState, inputs: &TrayInputs<'_>) -> Self {
        let usage = app.resolved_active_subscription_usage();
        let ready = app.core_is_serving() && !app.update_restore.is_active();
        let copy_port = app.active_port.filter(|_| ready);
        let chain =
            if ready && (app.mode != OutboundMode::Global || app.global_proxy_group().is_some()) {
                app.primary_chain()
            } else {
                Vec::new()
            };
        let groups = chain
            .iter()
            .filter_map(|name| app.proxy_page_group(name))
            .filter(|node| node.is_selectable())
            .collect::<Vec<_>>();
        let exit_line = if !ready {
            "出口 · 内核未就绪".into()
        } else if app.mode == OutboundMode::Direct || chain.last().is_some_and(|n| n == "DIRECT") {
            "出口 · 直连".into()
        } else if matches!(
            chain.last().map(String::as_str),
            Some("REJECT" | "REJECT-DROP")
        ) {
            "出口 · 拒绝连接".into()
        } else if let Some(leaf) = chain
            .last()
            .filter(|n| !app.proxies.proxies.get(*n).is_some_and(ProxyNode::is_group))
        {
            let name = if inputs.privacy {
                "已隐藏".into()
            } else {
                menu_name(leaf)
            };
            let delay = delay_label(app, leaf, &groups);
            format!("出口 · {name} · {delay}")
        } else {
            "出口 · 暂无节点".into()
        };
        Self {
            subscriptions: subscriptions(app, inputs.privacy),
            exit_line,
            usage_line: usage_line(&usage),
            budget: usage
                .remaining_bytes
                .filter(|&v| v > 0)
                .and_then(|_| usage.budget_label()),
            favorites: shortcuts("常用节点", inputs.favorites, app, &groups, inputs.privacy),
            recent: shortcuts("最近使用", inputs.recent, app, &groups, inputs.privacy),
            copy_port,
            check_title: check_title(app, inputs, ready),
            check_enabled: copy_port.is_some() && !inputs.exit_pending,
        }
    }
}

pub(crate) fn menu_name(raw: &str) -> String {
    let redacted;
    let name = if raw.contains("://") {
        redacted = redact_urls_in_text(raw);
        &redacted
    } else {
        raw
    };
    let chars = name.trim().chars().filter(|c| !c.is_control());
    let label: String = if chars.clone().nth(30).is_some() {
        let tail: Vec<_> = chars.clone().rev().take(7).collect();
        chars
            .take(22)
            .chain(['…'])
            .chain(tail.into_iter().rev())
            .collect()
    } else {
        chars.collect()
    };
    if label.contains('&') {
        label.replace('&', "&&")
    } else {
        label
    }
}

fn subscriptions(app: &AppState, privacy: bool) -> TrayChoiceMenu {
    let active = app.active_subscription();
    let mut title = "暂无订阅".into();
    let choices = app
        .settings
        .subscriptions
        .iter()
        .enumerate()
        .map(|(idx, sub)| {
            let label = if privacy || sub.name.trim().is_empty() {
                format!("订阅 {}", idx + 1)
            } else {
                menu_name(&app.settings.subscription_label(sub))
            };
            let selected = active.is_some_and(|s| s.id == sub.id);
            if selected {
                title = format!("切换订阅 · {label}");
            }
            TrayChoice {
                label,
                selected,
                target: TraySelection::SwitchSubscription(sub.id.clone()),
            }
        })
        .collect();
    TrayChoiceMenu { title, choices }
}

fn shortcuts(
    title: &str,
    names: &[String],
    app: &AppState,
    groups: &[&ProxyNode],
    privacy: bool,
) -> TrayChoiceMenu {
    let mut seen = HashSet::new();
    let mut choices = Vec::new();
    for name in names {
        if !seen.insert(name)
            || !app
                .proxies
                .proxies
                .get(name)
                .is_some_and(|n| !n.is_group() && !n.is_builtin() && !n.hidden.unwrap_or(false))
        {
            continue;
        }
        let Some(group) = groups
            .iter()
            .find(|g| g.all.as_ref().is_some_and(|all| all.contains(name)))
        else {
            continue;
        };
        let display = if privacy {
            format!("节点 {}", choices.len() + 1)
        } else {
            menu_name(name)
        };
        choices.push(TrayChoice {
            label: format!("{display} · {}", delay_label(app, name, groups)),
            selected: group.now.as_ref() == Some(name),
            target: TraySelection::SelectProxy {
                subscription_id: app.settings.active_subscription_id.clone(),
                group: group.name.clone(),
                node: name.clone(),
            },
        });
    }
    let title = match choices.first() {
        Some(first) => format!("{title} · {}", first.label),
        None => format!("{title}（暂无可切换节点）"),
    };
    TrayChoiceMenu { title, choices }
}

fn delay_label(app: &AppState, name: &str, groups: &[&ProxyNode]) -> String {
    if let Some(testing) = &app.testing_group
        && groups.iter().any(|g| {
            g.name == *testing
                && g.all
                    .as_ref()
                    .is_some_and(|nodes| nodes.iter().any(|n| n == name))
        })
    {
        return "测速中…".into();
    }
    match app
        .proxies
        .proxies
        .get(name)
        .map(|node| node.delay_status(false))
    {
        Some(DelayStatus::Success(ms)) => format!("{ms} ms"),
        Some(DelayStatus::Timeout) => "测速超时".into(),
        Some(DelayStatus::Failed) => "测速失败".into(),
        Some(DelayStatus::Testing) => "测速中…".into(),
        _ => "未测速".into(),
    }
}

fn check_title(app: &AppState, inputs: &TrayInputs<'_>, ready: bool) -> String {
    if !ready {
        "检测当前出口（内核未就绪）".into()
    } else if app.active_port.is_none() {
        "检测当前出口（端口待确认）".into()
    } else if inputs.exit_pending {
        "正在检测出口…".into()
    } else if inputs.exit_failed {
        "出口检测失败 · 重新检测".into()
    } else if let Some(ip) = app
        .exit_ip
        .as_deref()
        .and_then(|ip| ip.trim().parse::<IpAddr>().ok())
    {
        if inputs.privacy {
            "检测当前出口 · 上次结果已隐藏".into()
        } else {
            format!("检测当前出口 · 上次 {ip}")
        }
    } else {
        "检测当前出口 · 尚未检测".into()
    }
}

fn usage_line(usage: &ResolvedUsageView) -> String {
    let (Some(remaining), Some(quota)) = (usage.remaining_bytes, usage.quota_bytes) else {
        return if usage.sync_error.is_some() {
            "用量同步失败 · 暂无额度".into()
        } else {
            "尚未设置套餐额度".into()
        };
    };
    let amount = if usage.used_bytes > quota {
        format!("已超额 {}", format_bytes(usage.used_bytes - quota))
    } else if remaining == 0 {
        "套餐已用尽".into()
    } else {
        let risk = match usage.budget_outlook() {
            Some(
                UsageOutlook::RunsOutIn(_)
                | UsageOutlook::LessThanOneDay
                | UsageOutlook::JustShortOfReset,
            ) => "预计超额",
            Some(UsageOutlook::EnoughUntilReset) => "预计够用",
            _ => "暂无预测",
        };
        format!("余 {} · {risk}", format_bytes(remaining))
    };
    let source = usage.source_badge_label();
    match usage.alert_level {
        UsageAlertLevel::None => format!("{amount} · {source}"),
        UsageAlertLevel::Warning { threshold_pct }
        | UsageAlertLevel::Critical { threshold_pct } => {
            format!("{amount} · 用量已达 {threshold_pct}% · {source}")
        }
    }
}

#[cfg(test)]
mod tests;
