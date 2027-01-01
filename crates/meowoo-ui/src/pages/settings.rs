//! Settings page: Appearance thumbnails, Subscriptions, Network, DNS, Core updates, and General.

use std::rc::Rc;

use crate::layout::{
    ElementExt, flex_col, full_row, inline_row, row_strip, split_row, stack, styled_text,
};
use meowoo_model::format::format_bytes;
use meowoo_model::{
    AppUpdateStatus, CompatibilityStatus, CoreStatus, DnsConfigStrategy, DnsMode,
    HelperServiceState, LogLevel, Port, SubscriptionKind, SubscriptionMeta, SystemProxyState,
    ThemePreference, TunStatus, UiCommand, UpdateChannel, UpgradeStage, UsageSourceState,
    WindowMaterial, default_system_proxy_bypass, parse_system_proxy_bypass_input,
    summarize_system_proxy_bypass,
};
use rune::{Color, El, Tx, col, el, row};

use super::subscription_import;
use crate::icons;
use crate::state::UiState;
use crate::theme::{Palette, mono, motion, sans};
use crate::widgets::ButtonStyle::Tonal;
use crate::widgets::{
    pill, progress_bar, progress_bar_fluid, shimmer_bar, switch_control, tag, themed_text_input,
};

const UPSTREAM_PRESETS: &[&str] = &[
    "https://223.5.5.5/dns-query",
    "https://doh.pub/dns-query",
    "https://1.1.1.1/dns-query",
    "https://dns.google/dns-query",
];

const APP_UPDATE_SECTION_KEY: &str = "settings-app-update-section";
pub(crate) const APP_UPDATE_ROW_KEY: &str = "app-update-row";

pub fn view(s: &UiState, p: &Palette) -> El {
    let mut inner = stack(26.0).max_w(760.0).min_w(0.0).pb(72.0).children([
        appearance_section(s, p),
        subscriptions_section(s, p),
        network_section(s, p),
        dns_section(s, p),
        update_section(s, p),
        general_section(s, p),
    ]);

    if let CoreStatus::GaveUp { reason } = &s.app.core_status {
        let retry = p.primary("core-retry", "重试启动", |st| {
            st.send_action(UiCommand::RetryCore)
        });
        let details = col().gap(4.0).children([
            p.title("内核已停止重试").color(p.bad_ink),
            p.mono_caption(reason),
        ]);
        inner.push_child(
            col()
                .padding(16.0)
                .child(split_row(0.0).children([details, retry]))
                .in_page_card("set-core-gaveup-card", p),
        );
    }

    row().w_full().justify_center().child(inner)
}

impl Palette {
    fn section(&self, title: &str, key: &str, body: El, trailing: Option<El>) -> El {
        let head = split_row(0.0)
            .px(4.0)
            .child(self.label(title))
            .children(trailing);
        stack(10.0).child(head).child(body.in_page_card(key, self))
    }

    fn service_title(&self, title: &str, key: &str, badge: Option<El>) -> El {
        inline_row(8.0)
            .child(self.title(title))
            .children(badge.map(|badge| el().key(key).child(badge)))
    }

    fn setting_selector<T: Copy + PartialEq + 'static, const N: usize>(
        &self,
        scope: &str,
        current: T,
        options: [(&str, T); N],
        label: fn(T) -> &'static str,
        command: impl Fn(T) -> UiCommand + Copy + 'static,
    ) -> El {
        let choices = options.map(|(key, value)| (key, label(value), value));
        self.segments(scope, current, choices, move |st, value| {
            st.send_action(command(value))
        })
    }

    fn setting(&self, title: &str, subtitle: &str, control: El, last: bool) -> El {
        let description = flex_col(3.0)
            .shrink()
            .child(self.title(title))
            .child(self.note(subtitle).wrap());
        setting_line(description, last, self).child(control)
    }

    fn preference(&self, key: &str, on: bool, command: impl Fn(bool) -> UiCommand + 'static) -> El {
        switch_control(key, on, false, self, move |st| st.send_action(command(!on)))
    }
}

fn setting_line(content: El, last: bool, p: &Palette) -> El {
    let line = split_row(16.0).insets(18.0, 14.0).child(content);
    if last { line } else { line.bottom_divider(p) }
}

fn appearance_section(s: &UiState, p: &Palette) -> El {
    let dark_p = Palette::dark();
    let light_p = Palette::light();
    let swatch = |pref: ThemePreference, label: &str| {
        let active = s.app.settings.theme == pref;
        let (palette, side_bg, bar_bg) = match pref {
            ThemePreference::Dark => (&dark_p, dark_p.side_top, dark_p.seg_on),
            ThemePreference::Light => (&light_p, light_p.side_top, light_p.line2),
            ThemePreference::System => (&dark_p, light_p.win, dark_p.seg_on),
        };

        let mut preview = el()
            .size(84.0, 56.0)
            .rounded(8.0)
            .padding(2.0)
            .border(1.0, if active { p.accent_line } else { p.line2 })
            .child(
                row()
                    .w_full()
                    .h_full()
                    .rounded(6.0)
                    .fill(palette.win)
                    .children([
                        el().w(24.0)
                            .h_full()
                            .corners([6.0, 0.0, 0.0, 6.0])
                            .fill(side_bg)
                            .border_sides([0.0, 1.0, 0.0, 0.0], p.line),
                        col().grow(1.0).insets(6.0, 7.0).gap(4.0).children([
                            el().size(28.0, 5.0).radius(2.0).fill(palette.accent_fill),
                            el().w_full().h(5.0).radius(2.0).fill(bar_bg),
                            el().w_full().h(5.0).radius(2.0).fill(bar_bg),
                        ]),
                    ]),
            );
        if active {
            preview.push_child(
                el().key("settings-theme-ring")
                    .matched("settings-theme-active")
                    .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                    .rounded(8.0)
                    .border(2.0, p.accent_fill)
                    .motion(motion::INDICATOR)
                    .a11y_hidden(),
            );
        }

        col()
            .key(format!("theme-{label}"))
            .items_center()
            .gap(8.0)
            .pressable(0.97)
            .on_press(move |st: &mut UiState| st.send_action(UiCommand::SetTheme(pref)))
            .children([
                preview,
                styled_text(
                    label,
                    sans(12.0, if active { 500.0 } else { 400.0 }),
                    if active { p.ink } else { p.ink2 },
                ),
            ])
    };

    let mode_picker = row().gap(12.0).children([
        swatch(ThemePreference::System, "跟随系统"),
        swatch(ThemePreference::Dark, "深色"),
        swatch(ThemePreference::Light, "浅色"),
    ]);

    let material_seg = p.setting_selector(
        "set-window-material-seg",
        s.app.settings.window_material,
        [
            ("mat-solid", WindowMaterial::Solid),
            ("mat-glass", WindowMaterial::Glass),
        ],
        WindowMaterial::label,
        UiCommand::SetWindowMaterial,
    );
    let body = col().children([
        p.setting(
            "明暗模式",
            "深色适合长时间盯着流量，浅色在白天更清爽",
            mode_picker,
            false,
        ),
        p.setting(
            "窗口材质",
            "开启后整窗透出 macOS 原生通透玻璃层次",
            material_seg,
            true,
        ),
    ]);
    p.section("外观", "set-appearance-card", body, None)
}

impl Palette {
    pub(super) fn editor_panel(
        &self,
        (form_key, error_key): (&str, &str),
        gap: f32,
        bottom: bool,
        fields: impl IntoIterator<Item = El>,
        error: Option<&str>,
    ) -> El {
        stack(gap)
            .key(form_key)
            .insets(18.0, 14.0)
            .border_sides([1.0, 0.0, if bottom { 1.0 } else { 0.0 }, 0.0], self.line)
            .transition(crate::layout::slide_in(-8.0))
            .children(fields)
            .children(error.map(|message| {
                field_error(error_key, message, self).transition(crate::layout::slide_in(-4.0))
            }))
    }
}

fn field_error(key: &str, err: &str, p: &Palette) -> El {
    full_row(6.0).key(key).min_w(0.0).children([
        crate::layout::dot(5.0, p.bad),
        styled_text(err, sans(11.5, 500.0).lh(16.0), p.bad_ink)
            .flexible()
            .wrap(),
    ])
}

fn subscription_summary(s: &UiState, sub: &SubscriptionMeta, active: bool, p: &Palette) -> El {
    let line = || full_row(8.0).min_w(0.0).flex_wrap();
    let mut title = line().child(
        p.title(s.app.settings.subscription_label(sub))
            .min_w(0.0)
            .truncate_middle(),
    );
    if active {
        title.push_child(p.success_badge("使用中"));
    }
    let local = sub.kind == SubscriptionKind::LocalFile;
    if local {
        let kind = if sub.has_local_source {
            "本地文件"
        } else {
            "本地快照"
        };
        title.push_child(tag(kind, p));
    }

    let usage = s.app.resolve_subscription_usage_view(Some(sub));
    let configured = usage.source_state != UsageSourceState::Unconfigured;
    if configured {
        let badge_key = if usage.source_state == UsageSourceState::LocalEstimate {
            format!("sub-est-{}", sub.id)
        } else {
            format!("sub-source-{}", sub.id)
        };
        title.push_child(p.usage_source(badge_key, &usage));
    }
    let mut summary = line();
    if configured && let Some(total) = usage.quota_bytes {
        let ratio = super::usage_ratio(usage.used_bytes, total);
        summary.extend_children([
            progress_bar(ratio, 148.0, !active, p),
            p.mono_caption(crate::state::quota_label(usage.used_bytes, total))
                .key(format!("sub-usage-{}", sub.id)),
        ]);
    } else {
        summary.push_child(p.caption(format!("{} 个节点", sub.node_count)));
    }
    let mut detail = |item| {
        summary.extend_children([p.caption("·"), item]);
    };
    if local && sub.has_local_source && !sub.source_label.is_empty() {
        detail(p.mono_caption(&sub.source_label).truncate_to_fit());
    }
    if let Some(exp) = &sub.expire_date {
        detail(p.caption(format!("{exp} 到期")));
    }
    if let Some(upd) = sub.updated_display(crate::state::unix_now()) {
        detail(p.caption(upd));
    }

    flex_col(7.0).child(title).child(summary)
}

fn subscriptions_section(s: &UiState, p: &Palette) -> El {
    let add_btn = p.button("sub-add-btn", Tonal, &icons::PLUS, "添加订阅", |st| {
        if st.subscriptions.add_open {
            st.cancel_subscription_import();
        } else {
            st.subscriptions.close_edit();
            st.subscriptions.more_id = None;
            st.subscriptions.imported_id = None;
            st.subscriptions.add_open = true;
        }
    });

    let settings = &s.app.settings;
    let form = &s.subscriptions;
    let mut cards_col = col();
    if form.add_open {
        cards_col.push_child(subscription_import::form(s, p, false));
    } else {
        cards_col.extend_children(subscription_import::success(s, p));
        if settings.subscriptions.is_empty() {
            cards_col.push_child(el().key("sub-empty").w_full().insets(18.0, 20.0).child(
                p.note("尚未添加订阅。当前使用内置默认配置运行，点击右上角「添加订阅」导入链接或本地 YAML。"),
            ));
        }
    }
    for (i, sub) in settings.subscriptions.iter().enumerate() {
        let active = settings.active_subscription_id.as_ref() == Some(&sub.id);
        let editing = form.editing_id.as_ref() == Some(&sub.id);
        let more = form.more_id.as_ref() == Some(&sub.id);
        let divider = i + 1 < settings.subscriptions.len();
        let icon = match sub.kind {
            SubscriptionKind::Remote => &icons::REFRESH,
            SubscriptionKind::LocalFile => &icons::FILE,
        };
        let key = |part: &str| ["sub-", part, "-", &sub.id].concat();
        let id = Rc::<str>::from(sub.id.as_str());
        let mut actions = inline_row(4.0).group_opacity(if editing { 1.0 } else { 0.60 }, 1.0);
        let refresh = sub.can_refresh();
        if !active || refresh {
            let id = Rc::clone(&id);
            let (action, label, command): (_, _, fn(String) -> UiCommand) = if active {
                ("ref", "更新", UiCommand::RefreshSubscription)
            } else {
                ("use", "使用", UiCommand::SwitchSubscription)
            };
            actions.push_child(p.ghost(key(action), label, false, move |st| {
                st.send_action(command(id.to_string()))
            }));
        }
        let edit_id = Rc::clone(&id);
        let name = sub.name.clone();
        let more_id = Rc::clone(&id);
        actions.extend_children([
            p.ghost(key("edit"), "编辑", editing, move |st| {
                if st.subscriptions.editing_id.as_deref() == Some(edit_id.as_ref()) {
                    st.subscriptions.close_edit();
                } else {
                    st.open_subscription_edit(&edit_id, &name, refresh);
                }
            }),
            p.ghost(key("more"), "更多", more, move |st| {
                st.subscriptions.more_id = (!more).then(|| more_id.to_string());
            }),
        ]);
        let mut line = full_row(14.0)
            .key(key("row"))
            .insets(18.0, 15.0)
            .hover_row(p)
            .children([
                p.selection_icon(icon, active, 36.0, 16.0)
                    .border(1.0, if active { p.accent_line } else { p.line }),
                subscription_summary(s, sub, active, p),
                actions,
            ]);
        if !editing && !more && divider {
            line = line.bottom_divider(p);
        }
        cards_col.push_child(line);
        if more {
            let delete = p.danger(key("del"), "删除订阅…", move |st| {
                st.subscriptions.more_id = None;
                st.subscriptions.delete_id = Some(id.to_string());
            });
            cards_col.push_child(
                row()
                    .key(key("actions"))
                    .w_full()
                    .px(18.0)
                    .pb(8.0)
                    .justify_end()
                    .bottom_divider(p)
                    .child(delete),
            );
        }
        if editing {
            cards_col.push_child(subscription_import::edit_form(s, sub, divider, p));
        }
    }
    p.section("订阅", "set-subscriptions-card", cards_col, Some(add_btn))
}

pub(crate) fn delete_confirmation(s: &UiState, p: &Palette) -> Option<El> {
    let id = s.subscriptions.delete_id.as_deref()?;
    let settings = &s.app.settings;
    let sub = s.subscription(id)?;
    let name = settings.subscription_label(sub);
    let next = settings.subscription_after_deletion(id);
    let target = next.map_or_else(|| "默认配置".into(), |sub| settings.subscription_label(sub));
    let change = if settings.active_subscription_id.as_deref() != Some(id) {
        format!("删除后继续使用「{target}」")
    } else if next.is_some() {
        format!("删除后切换到「{target}」")
    } else {
        "删除后回到默认配置".to_owned()
    };
    let source = if sub.has_local_source {
        "原始 YAML 文件会保留。"
    } else if sub.kind == SubscriptionKind::Remote {
        "钥匙串中的订阅链接也会移除，请先确认可以重新获取。"
    } else {
        "请先保留原始链接或配置，删除后无法撤销。"
    };
    let dismiss = |st: &mut UiState| st.subscriptions.delete_id = None;
    let cancel = p
        .tonal("sub-delete-cancel", "取消", dismiss)
        .focusable(true)
        .autofocus()
        .default_button();
    let confirm = p
        .danger("sub-delete-confirm", "确认删除", |st| {
            let Some(id) = st.subscriptions.delete_id.take() else {
                return;
            };
            if !st.dispatch(UiCommand::DeleteSubscription(id.clone())) {
                st.submission_failed("无法连接后台，订阅未删除。");
            } else {
                let form = &mut st.subscriptions;
                if form.editing_id.as_ref() == Some(&id) {
                    form.close_edit();
                }
                form.imported_id.take_if(|current| *current == id);
            }
        })
        .fill(p.bad_soft)
        .focusable(true);
    let impact = format!(
        "将移除本地副本（{} 个节点）、规则调整、用量校准与设置、收藏、最近使用、策略组排序和链式代理覆盖。{source}",
        sub.node_count
    );
    let dialog = col()
        .padding(22.0)
        .gap(12.0)
        .children([
            styled_text(format!("删除「{name}」？"), sans(16.0, 600.0), p.ink)
                .key("sub-delete-name")
                .w_full()
                .max_lines(3),
            styled_text(impact, sans(13.0, 400.0).lh(21.0), p.ink2)
                .key("sub-delete-impact")
                .w_full()
                .wrap(),
            p.title(change)
                .key("sub-delete-target")
                .w_full()
                .max_lines(3),
            row_strip(8.0)
                .justify_end()
                .pt(6.0)
                .child(cancel)
                .child(confirm),
        ])
        .in_card(p)
        .key("sub-delete-dialog")
        .w(446.0)
        .modal(true, dismiss)
        .focus_return(format!("sub-more-{id}"));
    Some(
        el().pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .fill(p.shadow_color(if p.dark { 0.48 } else { 0.22 }))
            .center()
            .child(dialog),
    )
}

fn status_text(message: impl Into<String>, color: Color) -> El {
    styled_text(message, sans(12.0, 400.0).lh(17.0), color).paragraph()
}

fn status_detail(key: &str, message: impl Into<String>, color: Color) -> El {
    el().key(key)
        .w_full()
        .min_w(0.0)
        .child(status_text(message, color))
}

fn status_line(title: El, detail: El, last: bool, p: &Palette) -> El {
    setting_line(flex_col(4.0).children([title, detail]), last, p)
}

fn network_switch(s: &UiState, p: &Palette, key: &str, on: bool, action: fn(&mut UiState)) -> El {
    if s.app.update_restore.is_active() {
        tag("恢复中", p)
    } else {
        switch_control(key, on, false, p, action)
    }
}

fn system_proxy_row(s: &UiState, p: &Palette) -> El {
    let sys_on = s.app.system_proxy.is_ours();
    let mut badge = None;
    let subtitle_el = match &s.app.system_proxy {
        SystemProxyState::Off => p.note("让浏览器和大多数应用经 Meowoo 上网").paragraph(),
        SystemProxyState::Ours { port } => p
            .note(format!("已接管系统代理 · 指向 Meowoo 当前监听端口 {port}"))
            .paragraph(),
        SystemProxyState::OtherApp { .. } => {
            let active_port = s.app.active_mixed_port().get();
            let ep = s.app.system_proxy.other_app_display().unwrap_or_default();
            badge = Some(p.warning_badge("其他应用控制"));
            status_detail(
                "set-sysproxy-other-status",
                format!("当前由其他应用控制（{ep}）· Meowoo 当前监听端口 {active_port}"),
                p.warn_ink,
            )
        }
    };

    let control = network_switch(s, p, "set-sysproxy", sys_on, UiState::toggle_system_proxy);
    let title = p.service_title("系统代理", "set-sysproxy-other-badge", badge);
    status_line(title, subtitle_el, false, p).child(control)
}

fn system_proxy_bypass_row(s: &UiState, p: &Palette) -> El {
    let editing = s.sysproxy_bypass_open;
    let entries = &s.app.settings.system_proxy_bypass;
    let summary = summarize_system_proxy_bypass(entries);
    let count = tag(format!("{} 项", entries.len()), p);

    let subtitle_el = status_detail(
        "set-sysproxy-bypass-summary",
        format!("{summary} · 默认优先遵循系统 /etc/hosts"),
        p.ink3,
    );
    let title = p.service_title("绕过系统代理", "set-sysproxy-bypass-count", Some(count));
    let header = status_line(title, subtitle_el, editing, p)
        .key("set-sysproxy-bypass-row")
        .child(p.ghost("set-sysproxy-bypass-edit", "编辑", editing, |st| {
            if st.sysproxy_bypass_open {
                st.close_sysproxy_bypass_edit();
            } else {
                st.open_sysproxy_bypass_edit();
            }
        }));
    if !editing {
        return header;
    }

    let has_err = s.sysproxy_bypass_error.is_some();
    let field = themed_text_input(&s.sysproxy_bypass_edit, mono(12.0, 400.0).lh(18.0), p)
        .key("set-sysproxy-bypass-in")
        .w_full()
        .min_w(0.0)
        .placeholder("例如：127.0.0.1, localhost, *.local, 10.0.0.0/8", p.ink3)
        .on_edit(|st: &mut UiState| &mut st.sysproxy_bypass_edit)
        .on_input_change(|st: &mut UiState, _| st.sysproxy_bypass_error = None)
        .on_submit(|st: &mut UiState, _| {
            st.sysproxy_bypass_edit.insert("\n");
            st.sysproxy_bypass_error = None;
        });

    let input_box = p
        .input_frame(el(), has_err.then_some(3.0))
        .w_full()
        .min_w(0.0)
        .child(
            el().w_full()
                .min_w(0.0)
                .insets(10.0, 8.0)
                .clip_rounded(6.0)
                .child(rune::auto_grow(field, 3, 6)),
        );

    let help = "支持每行一条、逗号或分号分隔（域名、通配符或 CIDR）；留空可清空绕过列表。默认优先遵循系统 /etc/hosts。";
    let help = styled_text(help, sans(11.5, 400.0).lh(16.0), p.ink3).paragraph();
    let form = p.editor_panel(
        ("set-sysproxy-bypass-form", "set-sysproxy-bypass-error"),
        10.0,
        true,
        [help, input_box],
        s.sysproxy_bypass_error.as_deref(),
    );
    let reset = p.ghost("set-sysproxy-bypass-reset", "恢复默认", false, |st| {
        apply_sysproxy_bypass(st, default_system_proxy_bypass())
    });
    let actions =
        inline_row(8.0).children([
            p.tonal(
                "set-sysproxy-bypass-cancel",
                "取消",
                UiState::close_sysproxy_bypass_edit,
            ),
            p.primary("set-sysproxy-bypass-save", "保存", |st| {
                match parse_system_proxy_bypass_input(&st.sysproxy_bypass_edit.text) {
                    Ok(entries) => apply_sysproxy_bypass(st, entries),
                    Err(err) => st.sysproxy_bypass_error = Some(err.user_summary_zh()),
                }
            }),
        ]);
    let form = form.child(split_row(8.0).children([reset, actions]));
    col().w_full().min_w(0.0).child(header).child(form)
}

fn apply_sysproxy_bypass(st: &mut UiState, entries: Vec<String>) {
    if st.dispatch(UiCommand::SetSystemProxyBypass(entries)) {
        st.close_sysproxy_bypass_edit();
    } else {
        st.sysproxy_bypass_error = Some("未能提交绕过列表，请重试".into());
    }
}

fn tun_row(s: &UiState, p: &Palette) -> El {
    let app = &s.app;
    let tun_on = app.tun_status.is_active();

    let (badge, message, ink) = match &app.tun_status {
        TunStatus::Off if app.helper_service == HelperServiceState::Uninstalling => (
            Some(p.warning_badge("卸载中…")),
            "正在卸载特权助手并平滑迁回普通用户态内核…".into(),
            p.ink2,
        ),
        TunStatus::Off => {
            let message = if app.helper_service.is_installed() || app.core_status.is_under_helper()
            {
                "接管所有应用与命令行流量 · 特权助手已就绪，开关 TUN 仅热重载配置且不中断连接"
            } else {
                "接管所有应用的流量，包括不认系统代理的命令行工具（首次开启需管理员授权安装特权助手）"
            };
            (None, message.into(), p.ink3)
        }
        TunStatus::InstallingHelper => (
            Some(pill("安装助手中…", p.accent_text, p.accent_soft, false)),
            "正在通过 macOS 管理员授权安装特权助手（meowoo-helper），请在系统弹窗中确认…".into(),
            p.ink2,
        ),
        TunStatus::Running => (
            Some(p.success_badge("已开启")),
            "正在接管全部应用与命令行流量 · 内核由特权助手托管，关闭或退出时自动恢复路由与 DNS"
                .into(),
            p.ink2,
        ),
        TunStatus::BlockedByOther { reason } => (
            Some(p.warning_badge("被占用")),
            format!("TUN 启动受阻：{reason}"),
            p.warn_ink,
        ),
        TunStatus::HelperVersionMismatch {
            installed,
            expected,
        } => (
            Some(p.warning_badge("版本不匹配")),
            format!(
                "已安装的特权助手协议版本为 v{installed}，当前客户端需要 v{expected}，请点击下方「升级修复」"
            ),
            p.warn_ink,
        ),
    };
    let subtitle = status_detail("set-tun-status-detail", message, ink);
    let control = network_switch(s, p, "set-tun", tun_on, UiState::toggle_tun);
    let title = p.service_title("TUN 模式", "set-tun-status-badge", badge);
    status_line(title, subtitle, false, p)
        .key("set-tun-row")
        .child(control)
}

fn helper_service_row(s: &UiState, p: &Palette) -> El {
    use HelperServiceState::*;
    let effective_state = match s.app.tun_status {
        TunStatus::InstallingHelper => Installing,
        TunStatus::HelperVersionMismatch {
            installed,
            expected,
        } => VersionMismatch {
            installed,
            expected,
        },
        _ => s.app.helper_service,
    };

    let install = |st: &mut UiState| st.send_action(UiCommand::InstallHelper);
    let uninstall = |label: &str| {
        p.danger("set-helper-uninstall", label, |st| {
            st.send_action(UiCommand::UninstallHelper)
        })
    };
    let busy = |label: &str| el().key("set-helper-busy").child(tag(label, p));
    let (badge, message, ink) = match effective_state {
        NotInstalled => (
            tag("未安装", p),
            "作为 macOS LaunchDaemon 托管 TUN 与内核；仅在安装或卸载时请求一次系统授权，日常绝不调用 sudo"
                .into(),
            p.ink3,
        ),
        Installing => (
            pill("安装中…", p.accent_text, p.accent_soft, false),
            "正在配置 root:wheel LaunchDaemon 并校验特权助手协议…".into(),
            p.ink2,
        ),
        Installed if s.app.core_status.is_under_helper() => (
            p.success_badge("已安装 · 托管内核"),
            "meow 内核当前统一由特权助手托管；卸载后将清理系统服务并平滑迁回普通用户态内核".into(),
            p.ink3,
        ),
        Installed => (
            p.success_badge("已安装"),
            "特权助手已就绪；开启 TUN 模式后内核将由特权助手托管".into(),
            p.ink3,
        ),
        Uninstalling => (
            p.warning_badge("卸载中…"),
            "正在移除 LaunchDaemon、清理套接字与数据目录，并将内核平滑迁回普通模式…".into(),
            p.ink2,
        ),
        VersionMismatch {
            installed,
            expected,
        } => (
            p.warning_badge(format!("v{installed} → v{expected}")),
            format!(
                "检测到已安装的特权助手协议为 v{installed}（需要 v{expected}），建议一键升级修复以恢复 TUN 托管"
            ),
            p.warn_ink,
        ),
    };

    let subtitle_el = status_detail("set-helper-status", message, ink);
    let controls = match effective_state {
        _ if s.app.update_restore.is_active() || s.app.core_update_in_progress() => busy("请稍候"),
        NotInstalled => p.tonal("set-helper-install", "安装特权助手", install),
        Installing => busy("正在安装…"),
        Installed => uninstall("卸载特权助手"),
        Uninstalling => busy("正在卸载…"),
        VersionMismatch { .. } => inline_row(6.0)
            .child(p.primary("set-helper-repair", "升级修复", install))
            .child(uninstall("卸载")),
    };
    let title = p.service_title("特权助手", "set-helper-badge", Some(badge));
    status_line(title, subtitle_el, false, p)
        .key("set-helper-row")
        .child(controls)
}

fn port_row(s: &UiState, p: &Palette) -> El {
    let has_err = s.port_error.is_some();
    let mut left_col = flex_col(4.0)
        .child(p.title("代理端口"))
        .child(p.note("HTTP 与 SOCKS5 共用（回车应用）").paragraph());
    if let Some(err) = &s.port_error {
        left_col.push_child(field_error("set-port-error", err, p));
    }
    let port_box = p.number_field(
        themed_text_input(&s.port_edit, mono(12.0, 400.0), p)
            .key("set-port-in")
            .on_edit(|st: &mut UiState| &mut st.port_edit)
            .on_input_change(|st: &mut UiState, _| st.port_error = None)
            .on_submit(apply_port),
        96.0,
        10.0,
        has_err.then_some(3.0),
    );
    setting_line(left_col, false, p)
        .key("set-port-row")
        .child(port_box)
}

fn network_section(s: &UiState, p: &Palette) -> El {
    let lan_on = s.app.settings.allow_lan;

    let body = col().children([
        system_proxy_row(s, p),
        system_proxy_bypass_row(s, p),
        tun_row(s, p),
        helper_service_row(s, p),
        port_row(s, p),
        p.setting(
            "允许局域网连接",
            "同一网络内的手机、电视可以把这台电脑当代理（仅限内网段）",
            p.preference("set-lan", lan_on, UiCommand::SetAllowLan),
            true,
        ),
    ]);

    p.section("网络", "set-network-card", body, None)
}

fn validate_port_input(raw: &str) -> Result<Port, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err("端口号格式不正确，请输入纯数字端口（1024–65535）");
    }
    trimmed
        .parse::<u16>()
        .ok()
        .and_then(|n| Port::try_new(n).ok())
        .ok_or("端口号超出范围，请输入 1024–65535 之间的非特权端口")
}

fn apply_port(st: &mut UiState, tx: &mut Tx) {
    match validate_port_input(&st.port_edit.text) {
        Ok(port) => {
            st.port_error = None;
            tx.blur();
            st.dispatch(UiCommand::SetMixedPort(port));
        }
        Err(msg) => {
            st.port_edit
                .replace_text(st.app.active_mixed_port().to_string());
            st.port_error = Some(msg.into());
        }
    }
}

fn dns_section(s: &UiState, p: &Palette) -> El {
    use DnsConfigStrategy::{Override, Subscription};
    let settings = &s.app.settings;
    let override_enabled = settings.dns_strategy.is_override();

    let override_sub = if override_enabled {
        "已开启，使用下方 Meowoo 配置覆盖订阅 DNS 并忽略订阅 hosts"
    } else {
        "已关闭，优先保留订阅自带的 DNS 与 hosts 配置（缺省时自动回退内置）"
    };

    let mut card_el = col().children([
        p.setting(
            "DNS 覆写",
            override_sub,
            p.preference("set-dns-override", override_enabled, |enabled| {
                UiCommand::SetDnsStrategy(if enabled { Override } else { Subscription })
            }),
            false,
        ),
        p.setting(
            "IPv6",
            "关闭可避免部分网络与订阅因 IPv6 解析引发连接异常",
            p.preference("set-ipv6", settings.ipv6, UiCommand::SetIpv6),
            !override_enabled,
        ),
    ]);

    if override_enabled {
        let mode_seg = p.setting_selector(
            "settings:dns-mode-seg",
            settings.dns_mode,
            [
                ("dns-mode-fakeip", DnsMode::FakeIp),
                ("dns-mode-redir", DnsMode::RedirHost),
            ],
            DnsMode::label,
            UiCommand::SetDnsMode,
        );
        let upstream_btn = el()
            .key("set-dns-upstream")
            .h(28.0)
            .px(10.0)
            .rounded(7.0)
            .fill(p.field_bg)
            .border(1.0, p.line2)
            .hover(p.nav_hover)
            .pressable(0.97)
            .center()
            .on_press(move |st: &mut UiState| {
                let idx = UPSTREAM_PRESETS
                    .iter()
                    .position(|&u| u == st.app.settings.dns_upstream)
                    .unwrap_or(0);
                let next = UPSTREAM_PRESETS[(idx + 1) % UPSTREAM_PRESETS.len()];
                st.dispatch(UiCommand::SetDnsUpstream(next.into()));
            })
            .child(p.data_text(&settings.dns_upstream).color(p.ink));

        card_el.push_child(
            col()
                .key("set-dns-override-panel")
                .w_full()
                .transition(crate::layout::slide_in(-8.0))
                .children([
                    p.setting(
                        "解析方式",
                        "Fake-IP 更快；Redir-Host 兼容性更好",
                        mode_seg,
                        false,
                    ),
                    p.setting("上游服务器", "加密 DNS，点击切换预设", upstream_btn, true),
                ]),
        );
    }

    p.section("DNS", "set-dns-card", card_el, None)
}

fn update_section(s: &UiState, p: &Palette) -> El {
    let lv_seg = p.setting_selector(
        "settings:log-level-seg",
        s.app.settings.log_level,
        [
            ("set-lv-dbg", LogLevel::Debug),
            ("set-lv-inf", LogLevel::Info),
            ("set-lv-wrn", LogLevel::Warning),
            ("set-lv-err", LogLevel::Error),
        ],
        LogLevel::label,
        UiCommand::SetLogLevel,
    );
    let config = inline_row(8.0).children([
        p.ghost("set-reveal-cfg", "在访达中显示", false, |st| {
            st.send_action(UiCommand::RevealConfigFile)
        }),
        p.tonal("set-reload-cfg", "重新载入", |st| {
            st.send_action(UiCommand::ReloadConfig)
        }),
    ]);
    let auto = s.app.settings.auto_check_app_update;
    let auto_check = p.preference(
        "set-auto-app-update",
        auto,
        UiCommand::SetAutoCheckAppUpdate,
    );
    let body = col().children([
        app_update_row(s, p),
        p.setting(
            "自动检查并后台准备更新",
            "启动后及每 12 小时静默检查新版本，完成离线验签后再提示重启",
            auto_check,
            false,
        ),
        core_update_row(s, p),
        p.setting("配置文件", &s.app.config_path_display, config, false),
        p.setting("日志级别", "排查问题时再调高", lv_seg, true),
    ]);
    p.section("应用与内核", "set-app-update-card", body, None)
        .key(APP_UPDATE_SECTION_KEY)
}

fn update_progress((key, shimmer): (&str, &str), download: Option<(u64, u64)>, p: &Palette) -> El {
    let bar = match download {
        Some((received, total)) if total > 0 => {
            progress_bar_fluid(received as f32 / total as f32, false, p)
        }
        _ => shimmer_bar(shimmer, p),
    };
    el().key(key).w_full().pt(4.0).child(bar)
}

fn download_label(prefix: &str, version: &str, (received, total): (u64, u64)) -> String {
    let size = if total == 0 {
        "未知大小".into()
    } else {
        format_bytes(total)
    };
    format!("{prefix}{version}（{} / {size}）", format_bytes(received))
}

fn app_update_row(s: &UiState, p: &Palette) -> El {
    use AppUpdateStatus::*;
    let busy = |label: &str| el().key("app-update-busy").child(tag(label, p));
    let check = |st: &mut UiState| st.send_action(UiCommand::CheckAppUpdate);
    let ready = |message, ink| {
        (
            status_text(message, ink),
            p.ghost("app-check-update", "检查更新", false, check),
        )
    };

    let mut title_row = inline_row(8.0)
        .child(p.title("Meowoo"))
        .child(tag(format!("v{}", s.app.app_version), p));

    let progress_keys = ("app-update-progress", "app-update-shimmer");
    let mut progress_el = None;
    let mut progress = |label: &str, message: String, download| {
        progress_el = Some(update_progress(progress_keys, download, p));
        (status_text(message, p.ink2), busy(label))
    };
    let (subtitle, action_el) = match &s.app.app_update {
        UpToDate { .. } => ready("当前已是最新正式版", p.good_ink),
        Idle if s.app.app_update_confirmed => ready("应用已更新", p.good_ink),
        Idle => ready("更新应用时，代理内核会继续运行", p.ink3),
        Checking { .. } => progress("检查中…", "正在检查 Meowoo 新版本…".into(), None),
        Downloading {
            version,
            received_bytes,
            total_bytes,
        } => {
            let bytes = (*received_bytes, *total_bytes);
            let label = download_label("正在后台下载 v", version, bytes);
            progress("下载中…", label, Some(bytes))
        }
        Verifying { version } => progress(
            "校验签名…",
            format!("正在离线校验 v{version} 的 SHA-256 与 Ed25519 签名…"),
            None,
        ),
        ReadyToRestart { version, notes, .. } => {
            title_row.push_child(p.success_badge(format!("v{version} 已就绪")));
            let summary = notes
                .as_deref()
                .and_then(|n| n.lines().map(str::trim).find(|l| !l.is_empty()))
                .map(|first| format!("仅重启应用，保留代理连接 · {first}"))
                .unwrap_or_else(|| "仅重启应用，保留代理连接".into());
            let action = if s.app.update_restore.is_active() {
                busy("等待代理恢复")
            } else if s.app.core_update_in_progress() {
                busy("等待内核更新完成")
            } else {
                p.primary("app-restart-update", "重启应用", |st| {
                    st.send_action(UiCommand::RestartToApplyAppUpdate)
                })
            };
            (status_text(summary, p.ink2), action)
        }
        ManualDownloadRequired {
            version,
            reason,
            release_url,
            ..
        } => {
            title_row.push_child(p.warning_badge(format!("发现 v{version}")));
            let url = release_url.clone();
            (
                status_text(
                    format!("{}：{}", reason.label(), reason.detail()),
                    p.warn_ink,
                ),
                p.tonal("app-manual-download", "前往下载", move |st| {
                    st.send_action(UiCommand::OpenAppReleasePage(url.clone()))
                }),
            )
        }
        Installing { version } => progress(
            "正在安装…",
            format!("正在更新 Meowoo 至 v{version}，代理内核继续运行…"),
            None,
        ),
        Failed { stage, reason, .. } => {
            title_row.push_child(pill("更新失败", p.bad_ink, p.bad_soft, false));
            (
                status_text(format!("{}失败：{reason}", stage.label()), p.bad_ink),
                p.tonal("app-retry-update", "重试", check),
            )
        }
    };
    let content = flex_col(4.0)
        .children([title_row, subtitle])
        .children(progress_el);
    setting_line(content, false, p)
        .key(APP_UPDATE_ROW_KEY)
        .child(action_el)
}

fn format_core_version_label(raw: &str) -> String {
    match raw.trim() {
        "" => "—".into(),
        version if version.starts_with(|c: char| c.is_ascii_digit()) => format!("v{version}"),
        version => version.into(),
    }
}

fn core_update_row(s: &UiState, p: &Palette) -> El {
    let app = &s.app;
    let version = format_core_version_label(&app.core_version_display());
    let below_minimum = app.core_compatibility == CompatibilityStatus::BelowMinimum;
    let mut badge = None;
    let mut activity = None;
    let mut download = None;
    let subtitle = match &app.core_status {
        CoreStatus::Upgrading {
            to_version, stage, ..
        } => {
            let version = format_core_version_label(to_version);
            activity = Some(("core-upgrade-busy", "升级中…"));
            let label = match (stage, app.core_upgrade_progress) {
                (UpgradeStage::Downloading, Some(bytes)) => {
                    download = Some(bytes);
                    download_label("正在下载新内核 ", &version, bytes)
                }
                (UpgradeStage::Downloading, None) => format!("正在下载新内核 {version}…"),
                (UpgradeStage::Authorizing, _) => "等待管理员授权 · 取消后继续使用当前内核".into(),
                _ => format!("{} {version}…", stage.label()),
            };
            status_text(label, p.ink2)
        }
        CoreStatus::RollingBack { to_version, reason } => {
            let target_label = format_core_version_label(to_version);
            badge = Some(p.warning_badge("正在回滚"));
            activity = Some(("core-upgrade-busy", "回滚中…"));
            status_text(
                format!("升级失败，正在回滚至 {target_label}：{reason}"),
                p.warn_ink,
            )
        }
        _ if app.core_update_checking => {
            activity = Some(("core-check-busy", "检查中…"));
            status_text("正在检查 meow-rs 新版本…", p.ink2)
        }
        _ => match &app.core_update {
            Some(info) if info.is_newer => {
                let latest_label = format_core_version_label(&info.latest_version);
                badge = Some(p.success_badge(format!("发现 {latest_label}")));
                let compat_tag = match app.core_compatibility {
                    CompatibilityStatus::Supported => "",
                    CompatibilityStatus::UnverifiedHigher => " · 未验证版本",
                    CompatibilityStatus::BelowMinimum => " · 低于最低支持版本",
                };
                status_text(
                    format!(
                        "发现新版本 {latest_label}{compat_tag} · 切换内核时连接会短暂中断，端口保持不变"
                    ),
                    if below_minimum { p.bad_ink } else { p.ink2 },
                )
            }
            Some(_) if below_minimum => {
                status_text("当前已是最新版本 · 低于最低支持版本", p.bad_ink)
            }
            Some(info) => {
                let label = match info.channel {
                    UpdateChannel::Stable => "当前已是最新正式版",
                    UpdateChannel::Alpha => "当前已是最新 Alpha 版",
                };
                status_text(label, p.good_ink)
            }
            None if below_minimum => status_text("独立版本化内核 · 低于最低支持版本", p.bad_ink),
            None => status_text("升级内核时连接会短暂中断，应用保持打开", p.ink3),
        },
    };

    if badge.is_none() && app.core_compatibility == CompatibilityStatus::UnverifiedHigher {
        badge = Some(p.warning_badge("未验证版本"));
    }
    let title_row = full_row(8.0)
        .min_w(0.0)
        .flex_wrap()
        .child(p.title("meow-rs"))
        .child(tag(version, p))
        .children(badge);
    let progress_keys = ("core-upgrade-progress", "core-upgrade-shimmer");
    let progress_el = activity.map(|_| update_progress(progress_keys, download, p));
    let channel_seg = p.setting_selector(
        "settings:update-channel-seg",
        app.settings.update_channel,
        [
            ("ch-stable", UpdateChannel::Stable),
            ("ch-alpha", UpdateChannel::Alpha),
        ],
        UpdateChannel::label,
        UiCommand::SetUpdateChannel,
    );
    let blocked = if app.update_restore.is_active()
        || matches!(app.app_update, AppUpdateStatus::Installing { .. })
    {
        Some(("core-upgrade-busy", "等待应用就绪"))
    } else {
        activity
    };
    let mut core_actions = inline_row(8.0);
    if let Some((key, label)) = blocked {
        core_actions.push_child(el().key(key).child(tag(label, p)));
    } else {
        core_actions.push_child(p.ghost("core-check-update", "检查更新", false, |st| {
            st.send_action(UiCommand::CheckCoreUpdate)
        }));
        if let Some(info) = app.core_update.as_ref().filter(|info| info.is_newer) {
            let target = info.latest_version.clone();
            let ch = info.channel;
            core_actions.push_child(p.primary("core-upgrade", "升级内核", move |st| {
                st.send_action(UiCommand::StartCoreUpgrade {
                    version: target.clone(),
                    channel: ch,
                })
            }));
        }
    }

    let content = flex_col(4.0)
        .children([title_row, subtitle])
        .children(progress_el)
        .child(el().pt(4.0).child(channel_seg));
    setting_line(content, false, p)
        .key("core-update-row")
        .child(core_actions)
}

fn general_section(s: &UiState, p: &Palette) -> El {
    let settings = &s.app.settings;
    let login = p.preference(
        "set-login-item",
        settings.launch_at_login,
        UiCommand::SetLaunchAtLogin,
    );
    let privacy = p.preference("set-privacy", settings.privacy_mode, |_| {
        UiCommand::SetPrivacyMode(true)
    });
    let toggle_exit = |st: &mut UiState| {
        let manual = !st.app.settings.manual_exit_check;
        st.send_action(UiCommand::SetManualExitCheck(manual))
    };
    let automatic = !settings.manual_exit_check;
    let body = col().children([
        p.setting(
            "自动检测出口",
            "线路变更后，经本机代理访问 Cloudflare 检测出口 IP。关闭后可手动检测。",
            switch_control("set-auto-exit", automatic, false, p, toggle_exit),
            false,
        ),
        p.setting(
            "截图隐私模式",
            "仅显示流量和运行摘要，隐藏地址、节点、订阅及通知详情。",
            privacy,
            false,
        ),
        p.setting(
            "菜单栏显示网速",
            "在菜单栏图标旁显示实时上传和下载速度。",
            p.preference(
                "set-menu-bar-rates",
                settings.show_menu_bar_rates,
                UiCommand::SetShowMenuBarRates,
            ),
            false,
        ),
        p.setting("登录时打开", "开机后在菜单栏静默运行", login, true),
    ]);
    p.section("通用", "set-general-card", body, None)
}
