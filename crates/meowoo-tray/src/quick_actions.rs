use std::collections::HashSet;
use std::net::IpAddr;

use meowoo_model::format::{format_bytes, redact_urls_in_text};
use meowoo_model::{AppState, OutboundMode, Port, ProxyNode, ResolvedUsageView, UsageAlertLevel};
use unicode_segmentation::UnicodeSegmentation;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayCopy {
    Address,
    Terminal,
}

impl TrayCopy {
    #[must_use]
    pub fn text(self, port: Port) -> String {
        let address = format_args!("http://127.0.0.1:{port}");
        match self {
            Self::Address => address.to_string(),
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
    pub usage_alert: bool,
    pub budget: Option<String>,
    pub favorites: TrayChoiceMenu,
    pub recent: TrayChoiceMenu,
    pub copy_port: Option<Port>,
    pub check_title: String,
    pub check_enabled: bool,
}

impl TrayQuickActions {
    #[must_use]
    pub fn copy_port(app: &AppState) -> Option<Port> {
        app.listening_port()
    }

    #[must_use]
    pub fn can_check(app: &AppState) -> bool {
        !app.exit_pending && Self::copy_port(app).is_some()
    }

    fn ready(app: &AppState) -> bool {
        app.core_is_serving() && !app.update_restore.is_active()
    }

    pub(crate) fn from_app(app: &AppState) -> Self {
        let settings = &app.settings;
        let usage = app.resolved_active_subscription_usage();
        let ready = Self::ready(app);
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
        let leaf = chain.last().map(String::as_str);
        let node = leaf.and_then(|name| app.proxies.proxies.get(name));
        let exit_line = match (app.mode, leaf) {
            _ if !ready => "节点　内核未就绪".into(),
            (OutboundMode::Direct, _) | (_, Some("DIRECT")) => "节点　直连".into(),
            (_, Some("REJECT" | "REJECT-DROP")) => "节点　拒绝连接".into(),
            (_, Some(name)) if !node.is_some_and(ProxyNode::is_group) => {
                node_line(app, &groups, name, node, None)
            }
            _ => "节点　未选择".into(),
        };
        Self {
            subscriptions: subscriptions(app),
            exit_line,
            usage_line: usage_line(&usage),
            usage_alert: !matches!(usage.alert_level, UsageAlertLevel::None),
            budget: match usage.remaining_bytes {
                Some(1..)
                    if matches!(
                        usage.budget_outlook(),
                        Some(meowoo_model::stats::UsageOutlook::EnoughUntilReset)
                    ) =>
                {
                    usage
                        .daily_budget_label()
                        .map(|amount| format!("每日可用 {amount}"))
                }
                Some(1..) => usage.budget_label(),
                _ => None,
            },
            favorites: shortcuts("常用节点", settings.favorite_nodes(), app, &groups),
            recent: shortcuts("最近使用", settings.recent_nodes(), app, &groups),
            copy_port: Self::copy_port(app),
            check_title: check_title(app, ready),
            check_enabled: Self::can_check(app),
        }
    }
}

pub(crate) fn menu_name(raw: &str) -> String {
    menu_label(raw, None)
}

pub(crate) fn menu_label(raw: &str, delay: Option<u16>) -> String {
    bounded_label::<30>(raw, delay)
}

fn summary_name(raw: &str) -> String {
    bounded_label::<18>(raw, None)
}

fn bounded_label<const LIMIT: usize>(raw: &str, delay: Option<u16>) -> String {
    // C1 controls begin with 0xc2. URLs and menu mnemonics also need the full text path.
    const SPECIAL: [bool; 256] = {
        let mut flags = [false; 256];
        let mut i = 0;
        while i < flags.len() {
            flags[i] = matches!(i as u8, 0..=31 | 127 | 0xc2 | b'&' | b':');
            i += 1;
        }
        flags
    };
    let mut digits = std::fmt::NumBuffer::new();
    let ms = delay.map(|v| v.format_into(&mut digits));
    let name = raw.trim();
    let suffix = ms.map_or(0, |n| n.len() + "  ( ms)".len());
    let mut label = String::with_capacity(name.len().min(4 * LIMIT) + suffix);
    if name.len() <= 4 * LIMIT
        && (name.len() <= LIMIT || name.chars().count() <= LIMIT)
        && !name.bytes().any(|b| SPECIAL[b as usize])
    {
        label.push_str(name);
    } else {
        let redacted = raw.contains("://").then(|| redact_urls_in_text(raw));
        let name = redacted.as_deref().map_or(name, str::trim);
        let mut parts = name
            .graphemes(true)
            .filter(|g| !g.starts_with(char::is_control));
        let mut append = |part: &str| {
            for ch in part.chars() {
                label.push(ch);
                if ch == '&' {
                    label.push('&');
                }
            }
        };
        if parts.clone().nth(LIMIT).is_some() {
            let tail: [_; 7] = std::array::from_fn(|_| parts.next_back());
            parts.take(LIMIT - 8).for_each(&mut append);
            append("…");
            tail.into_iter().rev().flatten().for_each(append);
        } else {
            parts.for_each(append);
        }
        label.shrink_to(label.len() + suffix);
    }
    if let Some(ms) = ms {
        label.push_str("  (");
        label.push_str(ms);
        label.push_str(" ms)");
    }
    label
}

fn subscriptions(app: &AppState) -> TrayChoiceMenu {
    let settings = &app.settings;
    let mut title = None;
    let mut choices = Vec::with_capacity(settings.subscriptions.len());
    for (index, sub) in settings.subscriptions.iter().enumerate() {
        let numbered = settings.privacy_mode || sub.name.trim().is_empty();
        let name = (!numbered).then(|| settings.subscription_label(sub));
        let label = name
            .as_deref()
            .map_or_else(|| format!("订阅 {}", index + 1), menu_name);
        let selected = settings.active_subscription_id.as_ref() == Some(&sub.id);
        if selected {
            let summary = name
                .as_deref()
                .map_or_else(|| format!("第 {} 项", index + 1), summary_name);
            title = Some(format!("订阅　{summary}"));
        }
        choices.push(TrayChoice {
            label,
            selected,
            target: TraySelection::SwitchSubscription(sub.id.clone()),
        });
    }
    TrayChoiceMenu {
        title: title.unwrap_or_else(|| "订阅　未选择".into()),
        choices,
    }
}

fn shortcuts(
    title: &str,
    names: &[String],
    app: &AppState,
    groups: &[&ProxyNode],
) -> TrayChoiceMenu {
    let mut seen = HashSet::new();
    let mut choices = Vec::new();
    let names = if groups.is_empty() { &[] } else { names };
    for name in names {
        let Some(node) = app.proxies.proxies.get(name) else {
            continue;
        };
        if node.is_group() || node.is_builtin() || node.hidden == Some(true) {
            continue;
        }
        if names.len() > 1 && !seen.insert(name) {
            continue;
        }
        let Some(group) = groups.iter().find(|g| includes(g, name)) else {
            continue;
        };
        choices.push(TrayChoice {
            label: node_line(app, groups, name, Some(node), Some(choices.len() + 1)),
            selected: group.now.as_ref() == Some(name),
            target: TraySelection::SelectProxy {
                subscription_id: app.settings.active_subscription_id.clone(),
                group: group.name.clone(),
                node: name.clone(),
            },
        });
    }
    TrayChoiceMenu {
        title: title.into(),
        choices,
    }
}

fn includes(group: &ProxyNode, name: &str) -> bool {
    group.all.iter().flatten().any(|n| n == name)
}

fn node_line(
    app: &AppState,
    groups: &[&ProxyNode],
    name: &str,
    node: Option<&ProxyNode>,
    shortcut: Option<usize>,
) -> String {
    use meowoo_model::api::DelayStatus::*;
    let prefix = if shortcut.is_some() { "" } else { "节点　" };
    let display = match shortcut {
        None if !app.settings.privacy_mode => summary_name(name),
        Some(_) if !app.settings.privacy_mode => menu_name(name),
        Some(i) => format!("节点 {i}"),
        None => "已隐藏".into(),
    };
    let running = app
        .testing_group
        .as_ref()
        .is_some_and(|t| groups.iter().any(|g| g.name == *t && includes(g, name)));
    let missing = if running { Testing } else { Untested };
    let delay = match node.map_or(missing, |n| n.delay_status(running)) {
        Success(ms) => return format!("{prefix}{display} · {ms} ms"),
        Timeout => "测速超时",
        Failed => "测速失败",
        Testing => "测速中…",
        Untested if shortcut.is_none() => return format!("{prefix}{display}"),
        Untested => "未测速",
    };
    format!("{prefix}{display} · {delay}")
}

fn check_title(app: &AppState, ready: bool) -> String {
    match app.exit_ip.as_deref() {
        _ if !ready => "检测当前出口（内核未就绪）",
        _ if app.active_port.is_none() => "检测当前出口（端口待确认）",
        _ if app.exit_pending => "正在检测出口…",
        _ if app.exit_failed => "出口检测失败 · 重新检测",
        Some(raw) if let Ok(ip) = raw.trim().parse::<IpAddr>() => {
            if !app.settings.privacy_mode {
                return format!("检测当前出口 · 上次 {ip}");
            }
            "检测当前出口 · 上次结果已隐藏"
        }
        _ => "检测当前出口 · 尚未检测",
    }
    .into()
}

fn usage_line(usage: &ResolvedUsageView) -> String {
    use meowoo_model::stats::UsageOutlook::*;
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
            Some(RunsOutIn(_) | LessThanOneDay | JustShortOfReset) => "预计超额",
            Some(EnoughUntilReset) => "预计够用",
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
