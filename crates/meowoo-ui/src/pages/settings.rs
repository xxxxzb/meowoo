//! Settings page: Appearance thumbnails, Subscriptions, Network, DNS, Core updates, and General.

use meowoo_model::format::format_bytes;
use meowoo_model::{
    AppUpdateStatus, CompatibilityStatus, CoreStatus, DnsConfigStrategy, DnsMode,
    HelperServiceState, LogLevel, Port, SubscriptionKind, SubscriptionMeta, SystemProxyState,
    ThemePreference, TunStatus, UiCommand, UpdateChannel, UpgradeStage, UsageSourceState,
    WindowMaterial, default_system_proxy_bypass, format_system_proxy_bypass_for_editor,
    parse_system_proxy_bypass_input, summarize_system_proxy_bypass,
};
use rune::{Cursor, El, Shadow, TextEdit, Transition, col, el, icon, row, text};

use crate::icons;
use crate::state::{SubscriptionFormErrorField, UiState};
use crate::theme::{Palette, mono, motion, sans};
use crate::widgets::{
    button_ghost, button_primary, button_primary_busy, button_tonal, card, pill, progress_bar,
    progress_bar_fluid, seg_container, seg_item, shimmer_bar, switch_control, tag,
    themed_text_input, usage_source_badge_colors,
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
    let mut inner = col()
        .w_full()
        .max_w(760.0)
        .min_w(0.0)
        .gap(26.0)
        .pb(72.0)
        .child(appearance_section(s, p))
        .child(subscriptions_section(s, p))
        .child(network_section(s, p))
        .child(dns_section(s, p))
        .child(update_section(s, p))
        .child(general_section(s, p));

    if let Some(reason) = match &s.app.core_status {
        meowoo_model::CoreStatus::GaveUp { reason } => Some(reason.as_str()),
        _ => None,
    } {
        inner = inner.child(
            card(p)
                .key("set-core-gaveup-card")
                .w_full()
                .padding(16.0)
                .child(
                    row()
                        .w_full()
                        .items_center()
                        .justify_between()
                        .child(
                            col()
                                .gap(4.0)
                                .child(
                                    text("内核已停止重试")
                                        .font(sans(13.0, 500.0))
                                        .color(p.bad_ink),
                                )
                                .child(text(reason).font(mono(11.0, 400.0)).color(p.ink3)),
                        )
                        .child(button_primary("core-retry", None, "重试启动", p, |st| {
                            st.dispatch(UiCommand::RetryCore);
                        })),
                )
                .into_el(),
        );
    }

    row().w_full().justify_center().child(inner)
}

fn section(title: &str, trailing: Option<El>, body: El, p: &Palette) -> El {
    let mut head = row()
        .w_full()
        .px(4.0)
        .items_center()
        .justify_between()
        .child(text(title).font(sans(12.0, 500.0)).color(p.ink2));
    if let Some(tr) = trailing {
        head = head.child(tr);
    }
    col().w_full().gap(10.0).child(head).child(body)
}

fn setting_row(title: &str, subtitle: &str, control: El, last: bool, p: &Palette) -> El {
    let mut r = row()
        .w_full()
        .px(18.0)
        .py(14.0)
        .gap(16.0)
        .items_center()
        .justify_between()
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(3.0)
                .child(text(title).font(sans(13.0, 500.0)).color(p.ink))
                .child(text(subtitle).font(sans(12.0, 400.0)).color(p.ink3).wrap()),
        )
        .child(control);
    if !last {
        r = r.border_sides([0.0, 0.0, 1.0, 0.0], p.line);
    }
    r
}

fn appearance_section(s: &UiState, p: &Palette) -> El {
    let dark_p = Palette::dark();
    let light_p = Palette::light();
    let swatch = |pref: ThemePreference, label: &str| {
        let active = s.app.settings.theme == pref;
        let (bg, side_bg, accent_bar, bar_bg) = match pref {
            ThemePreference::Dark => (
                dark_p.win,
                dark_p.side_top,
                dark_p.accent_fill,
                dark_p.seg_on,
            ),
            ThemePreference::Light => (
                light_p.win,
                light_p.side_top,
                light_p.accent_fill,
                light_p.line2,
            ),
            ThemePreference::System => (dark_p.win, light_p.win, dark_p.accent_fill, dark_p.seg_on),
        };

        let mut preview = el()
            .size(84.0, 56.0)
            .radius(8.0)
            .continuous_corners()
            .padding(2.0)
            .border(1.0, if active { p.accent_line } else { p.line2 })
            .child(
                row()
                    .w_full()
                    .h_full()
                    .radius(6.0)
                    .continuous_corners()
                    .fill(bg)
                    .child(
                        el().w(24.0)
                            .h_full()
                            .corners([6.0, 0.0, 0.0, 6.0])
                            .fill(side_bg)
                            .border_sides([0.0, 1.0, 0.0, 0.0], p.line),
                    )
                    .child(
                        col()
                            .grow(1.0)
                            .px(6.0)
                            .py(7.0)
                            .gap(4.0)
                            .child(el().size(28.0, 5.0).radius(2.0).fill(accent_bar))
                            .child(el().w_full().h(5.0).radius(2.0).fill(bar_bg))
                            .child(el().w_full().h(5.0).radius(2.0).fill(bar_bg)),
                    ),
            );
        if active {
            preview = preview.child(
                el().key("settings-theme-ring")
                    .matched("settings-theme-active")
                    .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                    .radius(8.0)
                    .continuous_corners()
                    .border(2.0, p.accent_fill)
                    .motion(motion::INDICATOR)
                    .a11y_hidden(),
            );
        }

        col()
            .key(format!("theme-{label}"))
            .items_center()
            .gap(8.0)
            .press_scale(0.97)
            .hover_motion(motion::HOVER_IN, motion::HOVER_OUT)
            .cursor(Cursor::Pointer)
            .on_press(move |st: &mut UiState| {
                let mut cfg = st.app.settings.clone();
                cfg.theme = pref;
                st.dispatch(UiCommand::SaveSettings(cfg));
            })
            .child(preview)
            .child(
                text(label)
                    .font(sans(12.0, if active { 500.0 } else { 400.0 }))
                    .color(if active { p.ink } else { p.ink2 }),
            )
    };

    let mode_picker = row()
        .gap(12.0)
        .child(swatch(ThemePreference::System, "跟随系统"))
        .child(swatch(ThemePreference::Dark, "深色"))
        .child(swatch(ThemePreference::Light, "浅色"));

    let mat = s.app.settings.window_material;
    let material_seg = seg_container(
        "set-window-material-seg",
        p,
        vec![
            seg_item(
                "mat-solid",
                WindowMaterial::Solid.label(),
                mat == WindowMaterial::Solid,
                p,
                |st| {
                    let mut cfg = st.app.settings.clone();
                    cfg.window_material = WindowMaterial::Solid;
                    st.dispatch(UiCommand::SaveSettings(cfg));
                },
            ),
            seg_item(
                "mat-glass",
                WindowMaterial::Glass.label(),
                mat == WindowMaterial::Glass,
                p,
                |st| {
                    let mut cfg = st.app.settings.clone();
                    cfg.window_material = WindowMaterial::Glass;
                    st.dispatch(UiCommand::SaveSettings(cfg));
                },
            ),
        ],
    );

    section(
        "外观",
        None,
        card(p)
            .key("set-appearance-card")
            .w_full()
            .child(setting_row(
                "明暗模式",
                "深色适合长时间盯着流量，浅色在白天更清爽",
                mode_picker,
                false,
                p,
            ))
            .child(setting_row(
                "窗口材质",
                "开启后整窗透出 macOS 原生通透玻璃层次",
                material_seg,
                true,
                p,
            ))
            .into_el(),
        p,
    )
}

struct SubscriptionFormSpec<'a> {
    form_key: &'a str,
    name_key: &'a str,
    url_key: &'a str,
    save_key: &'a str,
    cancel_key: &'a str,
    error_key: &'a str,
    name_edit: &'a TextEdit,
    source_edit: &'a TextEdit,
    source_placeholder: &'a str,
    error: Option<&'a str>,
    error_field: Option<SubscriptionFormErrorField>,
    saving: bool,
    top_divider: bool,
    bottom_divider: bool,
    name_accessor: fn(&mut UiState) -> &mut TextEdit,
    source_accessor: fn(&mut UiState) -> &mut TextEdit,
    on_name_change: fn(&mut UiState),
    on_source_change: fn(&mut UiState),
    on_submit: fn(&mut UiState),
    on_cancel: fn(&mut UiState),
}

fn subscription_form_row(spec: SubscriptionFormSpec<'_>, p: &Palette) -> El {
    let name_has_err =
        spec.error.is_some() && spec.error_field == Some(SubscriptionFormErrorField::Name);
    let url_has_err =
        spec.error.is_some() && spec.error_field != Some(SubscriptionFormErrorField::Name);
    let on_submit = spec.on_submit;
    let on_name_change = spec.on_name_change;
    let on_source_change = spec.on_source_change;
    let on_cancel = spec.on_cancel;
    let mut name_box = el()
        .w(160.0)
        .h(32.0)
        .px(10.0)
        .radius(7.0)
        .continuous_corners()
        .clip_rounded(7.0)
        .fill(p.field_bg)
        .border(1.0, if name_has_err { p.bad } else { p.line2 })
        .focus_within_ring(2.5, 1.0, p.focus_ring_color())
        .items_center()
        .child(
            themed_text_input(spec.name_edit, sans(12.0, 400.0), p)
                .key(spec.name_key)
                .single_line()
                .w_full()
                .min_w(0.0)
                .placeholder("订阅名称", p.ink3)
                .on_edit(spec.name_accessor)
                .on_input_paste(|st: &mut UiState, clip, _| {
                    if meowoo_model::settings::subscription_name_contains_source(clip.text()) {
                        st.sub_edit_error_field = Some(SubscriptionFormErrorField::Name);
                        st.sub_edit_error = Some("请将链接或配置粘贴到来源输入框。".into());
                        return true;
                    }
                    false
                })
                .on_input_change(move |st: &mut UiState, _| on_name_change(st))
                .on_submit(move |st: &mut UiState, _| on_submit(st)),
        );
    if name_has_err {
        name_box = name_box.box_shadow(Shadow {
            x: 0.0,
            y: 0.0,
            blur: 0.0,
            spread: 3.0,
            color: p.bad_soft,
            inset: false,
        });
    }
    let mut sub_url_box = el()
        .grow(1.0)
        .shrink()
        .h(32.0)
        .radius(7.0)
        .continuous_corners()
        .fill(p.field_bg)
        .border(1.0, if url_has_err { p.bad } else { p.line2 })
        .focus_within_ring(2.5, 1.0, p.focus_ring_color())
        .items_center()
        .child(
            row()
                .w_full()
                .h_full()
                .pl(10.0)
                .pr(2.0)
                .clip_rounded(6.0)
                .items_center()
                .child(
                    themed_text_input(spec.source_edit, mono(12.0, 400.0), p)
                        .key(spec.url_key)
                        .single_line()
                        .grow(1.0)
                        .min_w(0.0)
                        .placeholder(spec.source_placeholder, p.ink3)
                        .on_edit(spec.source_accessor)
                        .on_input_paste(|st: &mut UiState, content, _| {
                            if !content.text().contains('\n') {
                                return false;
                            }
                            st.sub_edit_source_edit.set_revealed(false);
                            st.sub_edit_source_edit.replace_text(content.text().trim());
                            st.sub_edit_source_dirty = true;
                            st.sub_edit_error = None;
                            true
                        })
                        .on_input_change(move |st: &mut UiState, _| on_source_change(st))
                        .on_submit(move |st: &mut UiState, _| on_submit(st)),
                )
                .child(super::subscription_import::reveal_button(
                    spec.source_edit,
                    true,
                    p,
                )),
        );
    if url_has_err {
        sub_url_box = sub_url_box.box_shadow(Shadow {
            x: 0.0,
            y: 0.0,
            blur: 0.0,
            spread: 3.0,
            color: p.bad_soft,
            inset: false,
        });
    }

    let save_btn = if spec.saving {
        button_primary_busy(
            spec.save_key,
            &icons::REFRESH,
            "保存中…",
            true,
            false,
            p,
            |_| {},
        )
    } else {
        button_primary(spec.save_key, None, "保存", p, on_submit)
    };

    let mut form = col()
        .key(spec.form_key)
        .w_full()
        .px(18.0)
        .py(14.0)
        .gap(8.0)
        .border_sides(
            [
                if spec.top_divider { 1.0 } else { 0.0 },
                0.0,
                if spec.bottom_divider { 1.0 } else { 0.0 },
                0.0,
            ],
            p.line,
        )
        .transition(
            Transition::offset(0.0, -8.0)
                .combined(Transition::opacity())
                .springs(motion::OVERLAY_SPRINGS),
        )
        .child(
            row()
                .w_full()
                .items_center()
                .gap(10.0)
                .child(name_box)
                .child(sub_url_box)
                .child(save_btn)
                .child(button_tonal(spec.cancel_key, None, "取消", p, move |st| {
                    on_cancel(st);
                })),
        );
    if let Some(err) = spec.error {
        form = form.child(
            row()
                .key(spec.error_key)
                .w_full()
                .min_w(0.0)
                .items_center()
                .gap(6.0)
                .transition(
                    Transition::offset(0.0, -4.0)
                        .combined(Transition::opacity())
                        .springs(motion::OVERLAY_SPRINGS),
                )
                .child(el().size(5.0, 5.0).radius(2.5).fill(p.bad))
                .child(
                    text(err)
                        .font(sans(11.5, 500.0).lh(16.0))
                        .color(p.bad_ink)
                        .grow(1.0)
                        .min_w(0.0)
                        .wrap(),
                ),
        );
    }
    form
}

fn edit_source_placeholder(sub: &SubscriptionMeta) -> String {
    match sub.kind {
        SubscriptionKind::Remote => {
            if sub.source_label.is_empty() {
                "新订阅链接 https://…（留空保持原链接）".into()
            } else {
                format!("新链接，留空保持 {}", sub.source_label)
            }
        }
        SubscriptionKind::LocalFile if sub.has_local_source => {
            if sub.source_label.is_empty() {
                "新链接或路径（留空保持原文件）".into()
            } else {
                format!("新链接或路径，留空保持 {}", sub.source_label)
            }
        }
        SubscriptionKind::LocalFile => {
            "留空仅改名，或输入订阅链接 / 节点链接 / 本地 YAML 路径".into()
        }
    }
}

fn subscriptions_section(s: &UiState, p: &Palette) -> El {
    let add_btn = button_tonal("sub-add-btn", Some(&icons::PLUS), "添加订阅", p, |st| {
        if st.app.add_sub_open {
            st.cancel_subscription_import();
        } else {
            st.close_subscription_edit();
            st.sub_more_id = None;
            st.imported_sub_id = None;
            st.app.add_sub_open = true;
        }
    });

    let mut cards_col = card(p).key("set-subscriptions-card").w_full();
    if s.app.add_sub_open {
        cards_col = cards_col.child(super::subscription_import::form(s, p, false));
    } else if let Some(success) = super::subscription_import::success(s, p) {
        cards_col = cards_col.child(success);
    }

    if s.app.settings.subscriptions.is_empty() && !s.app.add_sub_open {
        cards_col = cards_col.child(
            el().key("sub-empty").w_full().px(18.0).py(20.0).child(
                text("尚未添加订阅。当前使用内置默认配置运行，点击右上角「添加订阅」导入链接或本地 YAML。")
                    .font(sans(12.0, 400.0))
                    .color(p.ink3),
            ),
        );
    } else {
        let len = s.app.settings.subscriptions.len();
        for (i, sub) in s.app.settings.subscriptions.iter().enumerate() {
            let active = s.app.settings.active_subscription_id.as_deref() == Some(sub.id.as_str());
            let sub_id = sub.id.clone();
            let sub_ic = match sub.kind {
                SubscriptionKind::Remote => &icons::REFRESH,
                SubscriptionKind::LocalFile => &icons::FILE,
            };
            let mut l1 = row()
                .w_full()
                .min_w(0.0)
                .flex_wrap()
                .items_center()
                .gap(8.0)
                .child(
                    text(s.app.settings.subscription_label(sub))
                        .font(sans(13.0, 500.0))
                        .color(p.ink)
                        .min_w(0.0)
                        .truncate_middle(),
                );
            if active {
                l1 = l1.child(pill("使用中", p.good_ink, p.good_soft, false));
            }
            if sub.kind == SubscriptionKind::LocalFile {
                l1 = l1.child(tag(
                    if sub.has_local_source {
                        "本地文件"
                    } else {
                        "本地快照"
                    },
                    p,
                ));
            }

            let usage = s.app.resolve_subscription_usage_view(Some(sub));
            if usage.source_state != UsageSourceState::Unconfigured {
                let (src_fg, src_bg) = usage_source_badge_colors(&usage, p);
                let badge_key = if usage.source_state == UsageSourceState::LocalEstimate {
                    format!("sub-est-{}", sub.id)
                } else {
                    format!("sub-source-{}", sub.id)
                };
                l1 = l1.child(el().key(badge_key).child(pill(
                    usage.source_badge_label(),
                    src_fg,
                    src_bg,
                    false,
                )));
            }
            let mut l2 = row()
                .w_full()
                .min_w(0.0)
                .flex_wrap()
                .items_center()
                .gap(8.0);
            if usage.source_state != UsageSourceState::Unconfigured
                && let Some(total) = usage.quota_bytes
            {
                let ratio = if total > 0 {
                    (usage.used_bytes as f32 / total as f32).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                l2 = l2.child(progress_bar(ratio, 148.0, !active, p)).child(
                    text(format!(
                        "{} / {}",
                        format_bytes(usage.used_bytes),
                        format_bytes(total)
                    ))
                    .key(format!("sub-usage-{}", sub.id))
                    .font(mono(11.0, 400.0))
                    .color(p.ink3),
                );
            } else {
                l2 = l2.child(
                    text(format!("{} 个节点", sub.node_count))
                        .font(sans(11.0, 400.0))
                        .color(p.ink3),
                );
            }
            if sub.kind == SubscriptionKind::LocalFile
                && sub.has_local_source
                && !sub.source_label.is_empty()
            {
                l2 = l2
                    .child(text("·").font(sans(11.0, 400.0)).color(p.ink3))
                    .child(
                        text(&sub.source_label)
                            .font(mono(11.0, 400.0))
                            .color(p.ink3)
                            .truncate()
                            .min_w(0.0),
                    );
            }
            if let Some(exp) = &sub.expire_date {
                l2 = l2
                    .child(text("·").font(sans(11.0, 400.0)).color(p.ink3))
                    .child(
                        text(format!("{exp} 到期"))
                            .font(sans(11.0, 400.0))
                            .color(p.ink3),
                    );
            }
            if let Some(upd) = sub.updated_display(crate::state::unix_now()) {
                l2 = l2
                    .child(text("·").font(sans(11.0, 400.0)).color(p.ink3))
                    .child(text(upd).font(sans(11.0, 400.0)).color(p.ink3));
            }

            let more_id = sub.id.clone();
            let more_open = s.sub_more_id.as_ref() == Some(&sub.id);
            let editing_this = s.editing_sub_id.as_deref() == Some(sub.id.as_str());
            let sub_for_edit = sub.clone();
            let mut actions = row()
                .items_center()
                .gap(4.0)
                .group_opacity(if editing_this { 1.0 } else { 0.60 }, 1.0);
            if active && sub.can_refresh() {
                actions = actions.child(button_ghost(
                    format!("sub-ref-{}", sub.id),
                    None,
                    "更新",
                    false,
                    false,
                    p,
                    move |st| {
                        st.dispatch(UiCommand::RefreshSubscription(sub_id.clone()));
                    },
                ));
            } else if !active {
                actions = actions.child(button_ghost(
                    format!("sub-use-{}", sub.id),
                    None,
                    "使用",
                    false,
                    false,
                    p,
                    move |st| {
                        st.dispatch(UiCommand::SwitchSubscription(sub_id.clone()));
                    },
                ));
            }
            let edit_btn = button_ghost(
                format!("sub-edit-{}", sub.id),
                None,
                "编辑",
                editing_this,
                false,
                p,
                move |st| {
                    if st.editing_sub_id.as_deref() == Some(sub_for_edit.id.as_str()) {
                        st.close_subscription_edit();
                    } else {
                        st.begin_subscription_edit(&sub_for_edit);
                    }
                },
            );
            actions = actions.child(edit_btn).child(button_ghost(
                format!("sub-more-{}", sub.id),
                None,
                "更多",
                more_open,
                false,
                p,
                move |st| {
                    st.sub_more_id = (!more_open).then(|| more_id.clone());
                },
            ));

            let mut row_el = row()
                .key(format!("sub-row-{}", sub.id))
                .w_full()
                .px(18.0)
                .py(15.0)
                .gap(14.0)
                .items_center()
                .hover_group()
                .hover(p.row_hover)
                .hover_motion(motion::HOVER_IN, motion::HOVER_OUT)
                .child(
                    el().size(36.0, 36.0)
                        .radius(9.0)
                        .continuous_corners()
                        .fill(if active { p.accent_soft } else { p.tag_bg })
                        .border(1.0, if active { p.accent_line } else { p.line })
                        .center()
                        .child(icon(sub_ic, 16.0).color(if active { p.accent } else { p.ink2 })),
                )
                .child(col().grow(1.0).min_w(0.0).gap(7.0).child(l1).child(l2))
                .child(actions);
            if !editing_this && !more_open && i + 1 < len {
                row_el = row_el.border_sides([0.0, 0.0, 1.0, 0.0], p.line);
            }
            cards_col = cards_col.child(row_el);
            if more_open {
                let id = sub.id.clone();
                cards_col = cards_col.child(
                    row()
                        .key(format!("sub-actions-{id}"))
                        .w_full()
                        .px(18.0)
                        .pb(8.0)
                        .justify_end()
                        .border_sides([0.0, 0.0, 1.0, 0.0], p.line)
                        .child(button_ghost(
                            format!("sub-del-{id}"),
                            None,
                            "删除订阅…",
                            false,
                            true,
                            p,
                            move |st| {
                                st.sub_more_id = None;
                                st.sub_delete_id = Some(id.clone());
                            },
                        )),
                );
            }
            if editing_this {
                let placeholder = edit_source_placeholder(sub);
                let edit_form = subscription_form_row(
                    SubscriptionFormSpec {
                        form_key: "sub-edit-form",
                        name_key: "sub-edit-name-in",
                        url_key: "sub-edit-url-in",
                        save_key: "sub-edit-save",
                        cancel_key: "sub-edit-cancel",
                        error_key: "sub-edit-error",
                        name_edit: &s.sub_edit_name_edit,
                        source_edit: &s.sub_edit_source_edit,
                        source_placeholder: &placeholder,
                        error: s.sub_edit_error.as_deref(),
                        error_field: s.sub_edit_error_field,
                        saving: s.sub_edit_saving,
                        top_divider: true,
                        bottom_divider: i + 1 < len,
                        name_accessor: |st| &mut st.sub_edit_name_edit,
                        source_accessor: |st| &mut st.sub_edit_source_edit,
                        on_name_change: |st| {
                            st.sub_edit_error = None;
                            st.sub_edit_error_field = None;
                        },
                        on_source_change: |st| {
                            st.sub_edit_source_dirty = true;
                            st.sub_edit_error = None;
                            st.sub_edit_error_field = None;
                        },
                        on_submit: submit_subscription_edit,
                        on_cancel: UiState::close_subscription_edit,
                    },
                    p,
                );
                cards_col = cards_col.child(edit_form);
            }
        }
    }

    section("订阅", Some(add_btn), cards_col.into_el(), p)
}

pub(crate) fn delete_confirmation(s: &UiState, p: &Palette) -> Option<El> {
    let id = s.sub_delete_id.as_deref()?;
    let settings = &s.app.settings;
    let sub = settings.subscriptions.iter().find(|sub| sub.id == id)?;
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
    let cancel = button_tonal("sub-delete-cancel", None, "取消", p, |st| {
        st.sub_delete_id = None
    })
    .focusable(true)
    .autofocus()
    .default_button();
    let confirm = button_ghost(
        "sub-delete-confirm",
        None,
        "确认删除",
        false,
        true,
        p,
        |st| {
            let Some(id) = st.sub_delete_id.take() else {
                return;
            };
            if st.dispatch(UiCommand::DeleteSubscription(id.clone())) {
                if st.editing_sub_id.as_ref() == Some(&id) {
                    st.close_subscription_edit();
                }
                if st.imported_sub_id.as_ref() == Some(&id) {
                    st.imported_sub_id = None;
                }
            } else {
                st.show_toast(
                    meowoo_model::ToastLevel::Error,
                    "无法连接后台，订阅未删除。",
                    None,
                );
            }
        },
    )
    .fill(p.bad_soft)
    .focusable(true);
    let dialog = card(p).key("sub-delete-dialog").w(446.0).padding(22.0).gap(12.0)
        .child(text(format!("删除「{name}」？")).key("sub-delete-name").font(sans(16.0, 600.0)).color(p.ink).w_full().max_lines(3))
        .child(text(format!("将移除本地副本（{} 个节点）、规则调整、用量校准与设置、收藏、最近使用、策略组排序和链式代理覆盖。{source}", sub.node_count))
            .key("sub-delete-impact").font(sans(13.0, 400.0).lh(21.0)).color(p.ink2).w_full().wrap())
        .child(text(change).key("sub-delete-target").font(sans(13.0, 500.0)).color(p.ink).w_full().max_lines(3))
        .child(row().w_full().justify_end().gap(8.0).pt(6.0).child(cancel).child(confirm))
        .into_el().modal(true, |st: &mut UiState| st.sub_delete_id = None).focus_return(format!("sub-more-{id}"));
    Some(
        el().pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .fill(p.shadow_color(if p.dark { 0.48 } else { 0.22 }))
            .center()
            .child(dialog),
    )
}

fn submit_subscription_edit(st: &mut UiState) {
    if st.sub_edit_saving {
        return;
    }
    let Some(id) = st.editing_sub_id.clone() else {
        return;
    };
    let Some(existing) = st
        .app
        .settings
        .subscriptions
        .iter()
        .find(|s| s.id == id)
        .cloned()
    else {
        st.close_subscription_edit();
        return;
    };
    let name = st.sub_edit_name_edit.text.trim().to_string();
    if name.is_empty() {
        st.sub_edit_error_field = Some(SubscriptionFormErrorField::Name);
        st.sub_edit_error = Some("请输入订阅名称".into());
        return;
    }
    if meowoo_model::settings::subscription_name_contains_source(&name) {
        st.sub_edit_error_field = Some(SubscriptionFormErrorField::Name);
        st.sub_edit_error = Some("请使用不含链接的订阅名称。".into());
        return;
    }
    st.sub_edit_source_edit.set_revealed(false);
    let raw_src = st.sub_edit_source_edit.text.trim().to_string();
    let source_change =
        if raw_src.is_empty() || st.sub_edit_loaded_source.as_deref() == Some(raw_src.as_str()) {
            None
        } else {
            Some(raw_src)
        };

    if let Some(source) = &source_change
        && let Err(message) = meowoo_model::validate_subscription_input(source)
    {
        st.sub_edit_error_field = Some(SubscriptionFormErrorField::Source);
        st.sub_edit_error = Some(message.into());
        return;
    }
    if source_change.is_none() && name == existing.name {
        st.close_subscription_edit();
        return;
    }
    st.sub_edit_error = None;
    st.sub_edit_error_field = None;
    if source_change.is_none() {
        if st.dispatch(UiCommand::EditSubscription {
            id,
            name,
            source: None,
        }) {
            st.close_subscription_edit();
        }
    } else if st.dispatch(UiCommand::EditSubscription {
        id: id.clone(),
        name,
        source: source_change,
    }) {
        st.sub_edit_saving = true;
        if let Some(session) = st.sub_edit_active_session {
            st.sub_edit_inflight.push_back((id, session));
        }
    }
}

fn system_proxy_row(s: &UiState, p: &Palette) -> El {
    let sys_on = s.app.system_proxy.is_ours();
    let active_port = s.app.active_mixed_port().get();

    let mut title_row = row()
        .items_center()
        .gap(8.0)
        .child(text("系统代理").font(sans(13.0, 500.0)).color(p.ink));

    let subtitle_el = match &s.app.system_proxy {
        SystemProxyState::Off => text("让浏览器和大多数应用经 Meowoo 上网")
            .font(sans(12.0, 400.0))
            .color(p.ink3)
            .w_full()
            .min_w(0.0)
            .wrap(),
        SystemProxyState::Ours { port } => {
            text(format!("已接管系统代理 · 指向 Meowoo 当前监听端口 {port}"))
                .font(sans(12.0, 400.0))
                .color(p.ink3)
                .w_full()
                .min_w(0.0)
                .wrap()
        }
        SystemProxyState::OtherApp { .. } => {
            let ep = s.app.system_proxy.other_app_display().unwrap_or_default();
            title_row = title_row.child(el().key("set-sysproxy-other-badge").child(pill(
                "其他应用控制",
                p.warn_ink,
                p.warn_soft,
                false,
            )));
            el().key("set-sysproxy-other-status")
                .w_full()
                .min_w(0.0)
                .child(
                    text(format!(
                        "当前由其他应用控制（{ep}）· Meowoo 当前监听端口 {active_port}"
                    ))
                    .font(sans(12.0, 400.0).lh(17.0))
                    .color(p.warn_ink)
                    .w_full()
                    .min_w(0.0)
                    .wrap(),
                )
        }
    };

    row()
        .w_full()
        .px(18.0)
        .py(14.0)
        .gap(16.0)
        .items_center()
        .justify_between()
        .border_sides([0.0, 0.0, 1.0, 0.0], p.line)
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(4.0)
                .child(title_row)
                .child(subtitle_el),
        )
        .child(if s.app.update_restore.is_active() {
            tag("恢复中", p)
        } else {
            switch_control("set-sysproxy", sys_on, false, p, |st| {
                st.dispatch(UiCommand::ToggleSystemProxy);
            })
        })
}

fn system_proxy_bypass_row(s: &UiState, p: &Palette) -> El {
    let editing = s.sysproxy_bypass_open;
    let count = s.app.settings.system_proxy_bypass.len();
    let summary = summarize_system_proxy_bypass(&s.app.settings.system_proxy_bypass);

    let title_row = row()
        .items_center()
        .gap(8.0)
        .child(text("绕过系统代理").font(sans(13.0, 500.0)).color(p.ink))
        .child(
            el().key("set-sysproxy-bypass-count")
                .child(tag(format!("{count} 项"), p)),
        );

    let subtitle_el = el()
        .key("set-sysproxy-bypass-summary")
        .w_full()
        .min_w(0.0)
        .child(
            text(format!("{summary} · 默认优先遵循系统 /etc/hosts"))
                .font(sans(12.0, 400.0).lh(17.0))
                .color(p.ink3)
                .w_full()
                .min_w(0.0)
                .wrap(),
        );

    let mut header = row()
        .key("set-sysproxy-bypass-row")
        .w_full()
        .px(18.0)
        .py(14.0)
        .gap(16.0)
        .items_center()
        .justify_between()
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(4.0)
                .child(title_row)
                .child(subtitle_el),
        )
        .child(button_ghost(
            "set-sysproxy-bypass-edit",
            None,
            "编辑",
            editing,
            false,
            p,
            |st| {
                if st.sysproxy_bypass_open {
                    st.close_sysproxy_bypass_edit();
                } else {
                    st.open_sysproxy_bypass_edit();
                }
            },
        ));
    if !editing {
        header = header.border_sides([0.0, 0.0, 1.0, 0.0], p.line);
        return header;
    }

    let has_err = s.sysproxy_bypass_error.is_some();
    let field = themed_text_input(&s.sysproxy_bypass_edit, mono(12.0, 400.0).lh(18.0), p)
        .key("set-sysproxy-bypass-in")
        .w_full()
        .min_w(0.0)
        .placeholder("例如：127.0.0.1, localhost, *.local, 10.0.0.0/8", p.ink3)
        .on_edit(|st: &mut UiState| &mut st.sysproxy_bypass_edit)
        .on_input_change(|st: &mut UiState, _| {
            st.sysproxy_bypass_error = None;
        })
        .on_submit(|st: &mut UiState, _| {
            st.sysproxy_bypass_edit.insert("\n");
            st.sysproxy_bypass_error = None;
        });

    let mut input_box = el()
        .w_full()
        .min_w(0.0)
        .radius(7.0)
        .continuous_corners()
        .fill(p.field_bg)
        .border(1.0, if has_err { p.bad } else { p.line2 })
        .focus_within_ring(2.5, 1.0, p.focus_ring_color())
        .child(
            el().w_full()
                .min_w(0.0)
                .px(10.0)
                .py(8.0)
                .clip_rounded(6.0)
                .child(rune::auto_grow(field, 3, 6)),
        );
    if has_err {
        input_box = input_box.box_shadow(Shadow {
            x: 0.0,
            y: 0.0,
            blur: 0.0,
            spread: 3.0,
            color: p.bad_soft,
            inset: false,
        });
    }

    let mut form = col()
        .key("set-sysproxy-bypass-form")
        .w_full()
        .px(18.0)
        .py(14.0)
        .gap(10.0)
        .border_sides([1.0, 0.0, 1.0, 0.0], p.line)
        .transition(
            Transition::offset(0.0, -8.0)
                .combined(Transition::opacity())
                .springs(motion::OVERLAY_SPRINGS),
        )
        .child(
            text("支持每行一条、逗号或分号分隔（域名、通配符或 CIDR）；留空可清空绕过列表。默认优先遵循系统 /etc/hosts。")
                .font(sans(11.5, 400.0).lh(16.0))
                .color(p.ink3)
                .w_full()
                .min_w(0.0)
                .wrap(),
        )
        .child(input_box);

    if let Some(err) = &s.sysproxy_bypass_error {
        form = form.child(
            row()
                .key("set-sysproxy-bypass-error")
                .w_full()
                .min_w(0.0)
                .items_center()
                .gap(6.0)
                .transition(
                    Transition::offset(0.0, -4.0)
                        .combined(Transition::opacity())
                        .springs(motion::OVERLAY_SPRINGS),
                )
                .child(el().size(5.0, 5.0).radius(2.5).fill(p.bad))
                .child(
                    text(err)
                        .font(sans(11.5, 500.0).lh(16.0))
                        .color(p.bad_ink)
                        .grow(1.0)
                        .min_w(0.0)
                        .wrap(),
                ),
        );
    }

    form = form.child(
        row()
            .w_full()
            .items_center()
            .justify_between()
            .gap(8.0)
            .child(button_ghost(
                "set-sysproxy-bypass-reset",
                None,
                "恢复默认",
                false,
                false,
                p,
                reset_sysproxy_bypass,
            ))
            .child(
                row()
                    .items_center()
                    .gap(8.0)
                    .child(button_tonal(
                        "set-sysproxy-bypass-cancel",
                        None,
                        "取消",
                        p,
                        UiState::close_sysproxy_bypass_edit,
                    ))
                    .child(button_primary(
                        "set-sysproxy-bypass-save",
                        None,
                        "保存",
                        p,
                        submit_sysproxy_bypass,
                    )),
            ),
    );

    col().w_full().min_w(0.0).child(header).child(form)
}

fn submit_sysproxy_bypass(st: &mut UiState) {
    match parse_system_proxy_bypass_input(&st.sysproxy_bypass_edit.text) {
        Ok(entries) => {
            st.sysproxy_bypass_error = None;
            if st.dispatch(UiCommand::SetSystemProxyBypass(entries)) {
                st.close_sysproxy_bypass_edit();
            }
        }
        Err(err) => {
            st.sysproxy_bypass_error = Some(err.user_summary_zh());
        }
    }
}

fn reset_sysproxy_bypass(st: &mut UiState) {
    let defaults = default_system_proxy_bypass();
    st.sysproxy_bypass_edit
        .replace_text(format_system_proxy_bypass_for_editor(&defaults));
    st.sysproxy_bypass_error = None;
    if st.dispatch(UiCommand::SetSystemProxyBypass(defaults)) {
        st.close_sysproxy_bypass_edit();
    }
}

fn tun_row(s: &UiState, p: &Palette) -> El {
    let tun_on = s.app.tun_status.is_active();
    let busy = s.app.tun_status.is_busy() || s.app.helper_service.is_busy();

    let mut title_row = row()
        .items_center()
        .gap(8.0)
        .child(text("TUN 模式").font(sans(13.0, 500.0)).color(p.ink));

    let (badge, subtitle_text, subtitle_color) = match &s.app.tun_status {
        TunStatus::Off => {
            if s.app.helper_service == HelperServiceState::Uninstalling {
                (
                    Some(pill("卸载中…", p.warn_ink, p.warn_soft, false)),
                    "正在卸载特权助手并平滑迁回普通用户态内核…".to_string(),
                    p.ink2,
                )
            } else if s.app.helper_service.is_installed() || s.app.core_status.is_under_helper() {
                (
                    None,
                    "接管所有应用与命令行流量 · 特权助手已就绪，开关 TUN 仅热重载配置且不中断连接"
                        .to_string(),
                    p.ink3,
                )
            } else {
                (
                    None,
                    "接管所有应用的流量，包括不认系统代理的命令行工具（首次开启需管理员授权安装特权助手）"
                        .to_string(),
                    p.ink3,
                )
            }
        }
        TunStatus::InstallingHelper => (
            Some(pill("安装助手中…", p.accent_text, p.accent_soft, false)),
            "正在通过 macOS 管理员授权安装特权助手（meowoo-helper），请在系统弹窗中确认…"
                .to_string(),
            p.ink2,
        ),
        TunStatus::Running => (
            Some(pill("已开启", p.good_ink, p.good_soft, false)),
            "正在接管全部应用与命令行流量 · 内核由特权助手托管，关闭或退出时自动恢复路由与 DNS"
                .to_string(),
            p.ink2,
        ),
        TunStatus::BlockedByOther { reason } => (
            Some(pill("被占用", p.warn_ink, p.warn_soft, false)),
            format!("TUN 启动受阻：{reason}"),
            p.warn_ink,
        ),
        TunStatus::HelperVersionMismatch {
            installed,
            expected,
        } => (
            Some(pill("版本不匹配", p.warn_ink, p.warn_soft, false)),
            format!(
                "已安装的特权助手协议版本为 v{installed}，当前客户端需要 v{expected}，请点击下方「升级修复」"
            ),
            p.warn_ink,
        ),
    };

    if let Some(badge_el) = badge {
        title_row = title_row.child(el().key("set-tun-status-badge").child(badge_el));
    }

    let subtitle_el = el().key("set-tun-status-detail").w_full().min_w(0.0).child(
        text(subtitle_text)
            .font(sans(12.0, 400.0).lh(17.0))
            .color(subtitle_color)
            .w_full()
            .min_w(0.0)
            .wrap(),
    );

    let control = if s.app.update_restore.is_active() {
        tag("恢复中", p)
    } else {
        switch_control("set-tun", tun_on, false, p, move |st| {
            if !busy {
                st.dispatch(UiCommand::ToggleTun);
            }
        })
    };

    row()
        .key("set-tun-row")
        .w_full()
        .px(18.0)
        .py(14.0)
        .gap(16.0)
        .items_center()
        .justify_between()
        .border_sides([0.0, 0.0, 1.0, 0.0], p.line)
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(4.0)
                .child(title_row)
                .child(subtitle_el),
        )
        .child(control)
}

fn helper_service_row(s: &UiState, p: &Palette) -> El {
    let under_helper = s.app.core_status.is_under_helper();
    let effective_state = match &s.app.tun_status {
        TunStatus::InstallingHelper => HelperServiceState::Installing,
        TunStatus::HelperVersionMismatch {
            installed,
            expected,
        } => HelperServiceState::VersionMismatch {
            installed: *installed,
            expected: *expected,
        },
        _ => s.app.helper_service,
    };

    let (badge_el, status_text, status_color, actions_el) = match effective_state {
        HelperServiceState::NotInstalled => (
            tag("未安装", p),
            "作为 macOS LaunchDaemon 托管 TUN 与内核；仅在安装或卸载时请求一次系统授权，日常绝不调用 sudo"
                .to_string(),
            p.ink3,
            button_tonal("set-helper-install", None, "安装特权助手", p, |st| {
                st.dispatch(UiCommand::InstallHelper);
            }),
        ),
        HelperServiceState::Installing => (
            pill("安装中…", p.accent_text, p.accent_soft, false),
            "正在配置 root:wheel LaunchDaemon 并校验特权助手协议…".to_string(),
            p.ink2,
            el().key("set-helper-busy").child(tag("正在安装…", p)),
        ),
        HelperServiceState::Installed => {
            let (badge_label, detail) = if under_helper {
                (
                    "已安装 · 托管内核",
                    "meow 内核当前统一由特权助手托管；卸载后将清理系统服务并平滑迁回普通用户态内核",
                )
            } else {
                (
                    "已安装",
                    "特权助手已就绪；开启 TUN 模式后内核将由特权助手托管",
                )
            };
            (
                pill(badge_label, p.good_ink, p.good_soft, false),
                detail.to_string(),
                p.ink3,
                button_ghost(
                    "set-helper-uninstall",
                    None,
                    "卸载特权助手",
                    false,
                    true,
                    p,
                    |st| {
                        st.dispatch(UiCommand::UninstallHelper);
                    },
                ),
            )
        }
        HelperServiceState::Uninstalling => (
            pill("卸载中…", p.warn_ink, p.warn_soft, false),
            "正在移除 LaunchDaemon、清理套接字与数据目录，并将内核平滑迁回普通模式…".to_string(),
            p.ink2,
            el().key("set-helper-busy").child(tag("正在卸载…", p)),
        ),
        HelperServiceState::VersionMismatch {
            installed,
            expected,
        } => (
            pill(format!("v{installed} → v{expected}"), p.warn_ink, p.warn_soft, false),
            format!(
                "检测到已安装的特权助手协议为 v{installed}（需要 v{expected}），建议一键升级修复以恢复 TUN 托管"
            ),
            p.warn_ink,
            row()
                .items_center()
                .gap(6.0)
                .child(button_primary(
                    "set-helper-repair",
                    None,
                    "升级修复",
                    p,
                    |st| {
                        st.dispatch(UiCommand::InstallHelper);
                    },
                ))
                .child(button_ghost(
                    "set-helper-uninstall",
                    None,
                    "卸载",
                    false,
                    true,
                    p,
                    |st| {
                        st.dispatch(UiCommand::UninstallHelper);
                    },
                )),
        ),
    };

    let title_row = row()
        .items_center()
        .gap(8.0)
        .child(text("特权助手").font(sans(13.0, 500.0)).color(p.ink))
        .child(el().key("set-helper-badge").child(badge_el));

    let subtitle_el = el().key("set-helper-status").w_full().min_w(0.0).child(
        text(status_text)
            .font(sans(12.0, 400.0).lh(17.0))
            .color(status_color)
            .w_full()
            .min_w(0.0)
            .wrap(),
    );

    row()
        .key("set-helper-row")
        .w_full()
        .px(18.0)
        .py(14.0)
        .gap(16.0)
        .items_center()
        .justify_between()
        .border_sides([0.0, 0.0, 1.0, 0.0], p.line)
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(4.0)
                .child(title_row)
                .child(subtitle_el),
        )
        .child(
            if s.app.update_restore.is_active() || s.app.core_update_in_progress() {
                el().key("set-helper-busy").child(tag("请稍候", p))
            } else {
                actions_el
            },
        )
}

fn port_row(s: &UiState, p: &Palette) -> El {
    let has_err = s.port_error.is_some();
    let mut left_col = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(4.0)
        .child(text("代理端口").font(sans(13.0, 500.0)).color(p.ink))
        .child(
            text("HTTP 与 SOCKS5 共用（回车应用）")
                .font(sans(12.0, 400.0))
                .color(p.ink3)
                .w_full()
                .min_w(0.0)
                .wrap(),
        );
    if let Some(err) = &s.port_error {
        left_col = left_col.child(
            row()
                .key("set-port-error")
                .w_full()
                .min_w(0.0)
                .items_center()
                .gap(6.0)
                .child(el().size(5.0, 5.0).radius(2.5).fill(p.bad))
                .child(
                    text(err)
                        .font(sans(11.5, 500.0).lh(16.0))
                        .color(p.bad_ink)
                        .grow(1.0)
                        .min_w(0.0)
                        .wrap(),
                ),
        );
    }

    let mut port_box = el()
        .w(96.0)
        .h(28.0)
        .radius(7.0)
        .continuous_corners()
        .fill(p.field_bg)
        .border(1.0, if has_err { p.bad } else { p.line2 })
        .focus_within_ring(2.5, 1.0, p.focus_ring_color())
        .items_center()
        .child(
            el().w_full()
                .h_full()
                .px(10.0)
                .clip_rounded(6.0)
                .items_center()
                .child(
                    themed_text_input(&s.port_edit, mono(12.0, 400.0), p)
                        .key("set-port-in")
                        .single_line()
                        .w_full()
                        .min_w(0.0)
                        .on_edit(|st: &mut UiState| &mut st.port_edit)
                        .on_input_change(|st: &mut UiState, _| {
                            st.port_error = None;
                        })
                        .on_submit(|st: &mut UiState, _| apply_port(st)),
                ),
        );
    if has_err {
        port_box = port_box.box_shadow(Shadow {
            x: 0.0,
            y: 0.0,
            blur: 0.0,
            spread: 3.0,
            color: p.bad_soft,
            inset: false,
        });
    }

    row()
        .key("set-port-row")
        .w_full()
        .px(18.0)
        .py(14.0)
        .gap(16.0)
        .items_center()
        .justify_between()
        .border_sides([0.0, 0.0, 1.0, 0.0], p.line)
        .child(left_col)
        .child(port_box)
}

fn network_section(s: &UiState, p: &Palette) -> El {
    let lan_on = s.app.settings.allow_lan;

    let body = card(p)
        .key("set-network-card")
        .w_full()
        .child(system_proxy_row(s, p))
        .child(system_proxy_bypass_row(s, p))
        .child(tun_row(s, p))
        .child(helper_service_row(s, p))
        .child(port_row(s, p))
        .child(setting_row(
            "允许局域网连接",
            "同一网络内的手机、电视可以把这台电脑当代理（仅限内网段）",
            switch_control("set-lan", lan_on, false, p, move |st| {
                st.dispatch(UiCommand::SetAllowLan(!lan_on));
            }),
            true,
            p,
        ))
        .into_el();

    section("网络", None, body, p)
}

fn validate_port_input(raw: &str) -> Result<Port, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err("端口号格式不正确，请输入纯数字端口（1024–65535）");
    }
    match trimmed
        .parse::<u16>()
        .ok()
        .and_then(|n| Port::try_new(n).ok())
    {
        Some(port) => Ok(port),
        None => Err("端口号超出范围，请输入 1024–65535 之间的非特权端口"),
    }
}

fn apply_port(st: &mut UiState) {
    match validate_port_input(&st.port_edit.text) {
        Ok(port) => {
            st.port_error = None;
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
    let override_enabled = s.app.settings.dns_strategy.is_override();
    let ipv6_enabled = s.app.settings.ipv6;

    let override_sub = if override_enabled {
        "已开启，使用下方 Meowoo 配置覆盖订阅 DNS 并忽略订阅 hosts"
    } else {
        "已关闭，优先保留订阅自带的 DNS 与 hosts 配置（缺省时自动回退内置）"
    };

    let mut card_el = card(p)
        .key("set-dns-card")
        .w_full()
        .child(setting_row(
            "DNS 覆写",
            override_sub,
            switch_control("set-dns-override", override_enabled, false, p, move |st| {
                let next = if override_enabled {
                    DnsConfigStrategy::Subscription
                } else {
                    DnsConfigStrategy::Override
                };
                st.dispatch(UiCommand::SetDnsStrategy(next));
            }),
            false,
            p,
        ))
        .child(setting_row(
            "IPv6",
            "关闭可避免部分网络与订阅因 IPv6 解析引发连接异常",
            switch_control("set-ipv6", ipv6_enabled, false, p, move |st| {
                st.dispatch(UiCommand::SetIpv6(!ipv6_enabled));
            }),
            !override_enabled,
            p,
        ));

    if override_enabled {
        let mode_seg = seg_container(
            "settings:dns-mode-seg",
            p,
            vec![
                seg_item(
                    "dns-mode-fakeip",
                    "Fake-IP",
                    s.app.settings.dns_mode == DnsMode::FakeIp,
                    p,
                    |st| {
                        st.dispatch(UiCommand::SetDnsMode(DnsMode::FakeIp));
                    },
                ),
                seg_item(
                    "dns-mode-redir",
                    "Redir-Host",
                    s.app.settings.dns_mode == DnsMode::RedirHost,
                    p,
                    |st| {
                        st.dispatch(UiCommand::SetDnsMode(DnsMode::RedirHost));
                    },
                ),
            ],
        );

        let current_up = s.app.settings.dns_upstream.clone();
        let upstream_btn = el()
            .key("set-dns-upstream")
            .h(28.0)
            .px(10.0)
            .radius(7.0)
            .continuous_corners()
            .fill(p.field_bg)
            .border(1.0, p.line2)
            .hover(p.nav_hover)
            .hover_motion(motion::HOVER_IN, motion::HOVER_OUT)
            .press_scale(0.97)
            .cursor(Cursor::Pointer)
            .center()
            .on_press(move |st: &mut UiState| {
                let idx = UPSTREAM_PRESETS
                    .iter()
                    .position(|&u| u == st.app.settings.dns_upstream)
                    .unwrap_or(0);
                let next = UPSTREAM_PRESETS[(idx + 1) % UPSTREAM_PRESETS.len()];
                st.dispatch(UiCommand::SetDnsUpstream(next.into()));
            })
            .child(text(current_up).font(mono(12.0, 400.0)).color(p.ink));

        card_el = card_el.child(
            col()
                .key("set-dns-override-panel")
                .w_full()
                .transition(
                    Transition::offset(0.0, -8.0)
                        .combined(Transition::opacity())
                        .springs(motion::OVERLAY_SPRINGS),
                )
                .child(setting_row(
                    "解析方式",
                    "Fake-IP 更快；Redir-Host 兼容性更好",
                    mode_seg,
                    false,
                    p,
                ))
                .child(setting_row(
                    "上游服务器",
                    "加密 DNS，点击切换预设",
                    upstream_btn,
                    true,
                    p,
                )),
        );
    }

    section("DNS", None, card_el.into_el(), p)
}

fn update_section(s: &UiState, p: &Palette) -> El {
    let (app_row, auto_row) = app_update_rows(s, p);
    let body = card(p)
        .key("set-app-update-card")
        .w_full()
        .child(app_row)
        .child(auto_row)
        .children(core_rows(s, p))
        .into_el();

    section("应用与内核", None, body, p).key(APP_UPDATE_SECTION_KEY)
}

fn app_update_rows(s: &UiState, p: &Palette) -> (El, El) {
    let mut title_row = row()
        .items_center()
        .gap(8.0)
        .child(text("Meowoo").font(sans(13.0, 500.0)).color(p.ink))
        .child(tag(format!("v{}", s.app.app_version), p));

    let mut progress_el: Option<El> = None;
    let (subtitle_text, subtitle_color) = match &s.app.app_update {
        AppUpdateStatus::Idle if s.app.app_update_confirmed => ("应用已更新".into(), p.good_ink),
        AppUpdateStatus::Idle => ("更新应用时，代理内核会继续运行".into(), p.ink3),
        AppUpdateStatus::Checking { .. } => {
            progress_el = Some(
                el().key("app-update-progress")
                    .w_full()
                    .pt(4.0)
                    .child(shimmer_bar("app-update-shimmer", p)),
            );
            ("正在检查 Meowoo 新版本…".to_string(), p.ink2)
        }
        AppUpdateStatus::UpToDate { .. } => ("当前已是最新正式版".to_string(), p.good_ink),
        AppUpdateStatus::Downloading {
            version,
            received_bytes,
            total_bytes,
        } => {
            let ratio = if *total_bytes > 0 {
                *received_bytes as f32 / *total_bytes as f32
            } else {
                0.0
            };
            progress_el = Some(el().key("app-update-progress").w_full().pt(4.0).child(
                if *total_bytes > 0 {
                    progress_bar_fluid(ratio, false, p)
                } else {
                    shimmer_bar("app-update-shimmer", p)
                },
            ));
            let total_label = if *total_bytes > 0 {
                format_bytes(*total_bytes)
            } else {
                "未知大小".to_string()
            };
            (
                format!(
                    "正在后台下载 v{version}（{} / {total_label}）",
                    format_bytes(*received_bytes)
                ),
                p.ink2,
            )
        }
        AppUpdateStatus::Verifying { version } => {
            progress_el = Some(
                el().key("app-update-progress")
                    .w_full()
                    .pt(4.0)
                    .child(shimmer_bar("app-update-shimmer", p)),
            );
            (
                format!("正在离线校验 v{version} 的 SHA-256 与 Ed25519 签名…"),
                p.ink2,
            )
        }
        AppUpdateStatus::ReadyToRestart { version, notes, .. } => {
            title_row = title_row.child(pill(
                format!("v{version} 已就绪"),
                p.good_ink,
                p.good_soft,
                false,
            ));
            let summary = notes
                .as_deref()
                .and_then(|n| n.lines().map(str::trim).find(|l| !l.is_empty()))
                .map(|first| format!("仅重启应用，保留代理连接 · {first}"))
                .unwrap_or_else(|| "仅重启应用，保留代理连接".into());
            (summary, p.ink2)
        }
        AppUpdateStatus::ManualDownloadRequired {
            version, reason, ..
        } => {
            title_row = title_row.child(pill(
                format!("发现 v{version}"),
                p.warn_ink,
                p.warn_soft,
                false,
            ));
            (
                format!("{}：{}", reason.label(), reason.detail()),
                p.warn_ink,
            )
        }
        AppUpdateStatus::Installing { version } => {
            progress_el = Some(
                el().key("app-update-progress")
                    .w_full()
                    .pt(4.0)
                    .child(shimmer_bar("app-update-shimmer", p)),
            );
            (
                format!("正在更新 Meowoo 至 v{version}，代理内核继续运行…"),
                p.ink2,
            )
        }
        AppUpdateStatus::Failed { stage, reason, .. } => {
            title_row = title_row.child(pill("更新失败", p.bad_ink, p.bad_soft, false));
            (format!("{}失败：{reason}", stage.label()), p.bad_ink)
        }
    };

    let action_el = match &s.app.app_update {
        AppUpdateStatus::Idle | AppUpdateStatus::UpToDate { .. } => button_ghost(
            "app-check-update",
            None,
            "检查更新",
            false,
            false,
            p,
            |st| {
                st.dispatch(UiCommand::CheckAppUpdate);
            },
        ),
        AppUpdateStatus::Checking { .. } => el().key("app-update-busy").child(tag("检查中…", p)),
        AppUpdateStatus::Downloading { .. } => el().key("app-update-busy").child(tag("下载中…", p)),
        AppUpdateStatus::Verifying { .. } => el().key("app-update-busy").child(tag("校验签名…", p)),
        AppUpdateStatus::Installing { .. } => {
            el().key("app-update-busy").child(tag("正在安装…", p))
        }
        AppUpdateStatus::ReadyToRestart { .. } if s.app.update_restore.is_active() => {
            el().key("app-update-busy").child(tag("等待代理恢复", p))
        }
        AppUpdateStatus::ReadyToRestart { .. } if s.app.core_update_in_progress() => el()
            .key("app-update-busy")
            .child(tag("等待内核更新完成", p)),
        AppUpdateStatus::ReadyToRestart { .. } => {
            button_primary("app-restart-update", None, "重启应用", p, |st| {
                st.dispatch(UiCommand::RestartToApplyAppUpdate);
            })
        }
        AppUpdateStatus::ManualDownloadRequired { release_url, .. } => {
            let url = release_url.clone();
            button_tonal("app-manual-download", None, "前往下载", p, move |st| {
                st.dispatch(UiCommand::OpenAppReleasePage(url.clone()));
            })
        }
        AppUpdateStatus::Failed { .. } => {
            button_tonal("app-retry-update", None, "重试", p, |st| {
                st.dispatch(UiCommand::CheckAppUpdate);
            })
        }
    };

    let mut left_col = col().grow(1.0).min_w(0.0).gap(4.0).child(title_row).child(
        text(subtitle_text)
            .font(sans(12.0, 400.0).lh(17.0))
            .color(subtitle_color)
            .w_full()
            .min_w(0.0)
            .wrap(),
    );
    if let Some(bar) = progress_el {
        left_col = left_col.child(bar);
    }

    let update_row = row()
        .key(APP_UPDATE_ROW_KEY)
        .w_full()
        .px(18.0)
        .py(14.0)
        .gap(16.0)
        .items_center()
        .justify_between()
        .border_sides([0.0, 0.0, 1.0, 0.0], p.line)
        .child(left_col)
        .child(action_el);

    let auto_check = s.app.settings.auto_check_app_update;
    let auto_row = setting_row(
        "自动检查并后台准备更新",
        "启动后及每 12 小时静默检查新版本，完成离线验签后再提示重启",
        switch_control("set-auto-app-update", auto_check, false, p, move |st| {
            st.dispatch(UiCommand::SetAutoCheckAppUpdate(!auto_check));
        }),
        false,
        p,
    );

    (update_row, auto_row)
}

fn format_core_version_label(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "—" {
        return "—".to_string();
    }
    let body = trimmed.strip_prefix('v').unwrap_or(trimmed);
    if body.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        format!("v{body}")
    } else {
        trimmed.to_string()
    }
}

fn core_rows(s: &UiState, p: &Palette) -> Vec<El> {
    let ver_label = format_core_version_label(&s.app.core_version_display());
    let compat_tag = match s.app.core_compatibility {
        CompatibilityStatus::Supported => "",
        CompatibilityStatus::UnverifiedHigher => " · 未验证版本",
        CompatibilityStatus::BelowMinimum => " · 低于最低支持版本",
    };

    let upgrading = matches!(s.app.core_status, CoreStatus::Upgrading { .. });
    let rolling_back = matches!(s.app.core_status, CoreStatus::RollingBack { .. });
    let checking = s.app.core_update_checking;
    let busy = upgrading || rolling_back;
    let has_newer_offer =
        !busy && !checking && s.app.core_update.as_ref().is_some_and(|info| info.is_newer);

    let mut title_row = row()
        .w_full()
        .min_w(0.0)
        .flex_wrap()
        .items_center()
        .gap(8.0)
        .child(text("meow-rs").font(sans(13.0, 500.0)).color(p.ink))
        .child(tag(ver_label, p));

    if s.app.core_compatibility == CompatibilityStatus::UnverifiedHigher
        && !rolling_back
        && !has_newer_offer
    {
        title_row = title_row.child(pill("未验证版本", p.warn_ink, p.warn_soft, false));
    }

    let mut progress_el: Option<El> = None;
    let (subtitle_text, subtitle_color) = if let CoreStatus::Upgrading {
        to_version, stage, ..
    } = &s.app.core_status
    {
        let target_label = format_core_version_label(to_version);
        if matches!(stage, UpgradeStage::Downloading) {
            if let Some((received, total)) = s.app.core_upgrade_progress {
                let ratio = if total > 0 {
                    received as f32 / total as f32
                } else {
                    0.0
                };
                progress_el = Some(el().key("core-upgrade-progress").w_full().pt(4.0).child(
                    if total > 0 {
                        progress_bar_fluid(ratio, false, p)
                    } else {
                        shimmer_bar("core-upgrade-shimmer", p)
                    },
                ));
                let total_label = if total > 0 {
                    format_bytes(total)
                } else {
                    "未知大小".to_string()
                };
                (
                    format!(
                        "正在下载新内核 {target_label}（{} / {total_label}）",
                        format_bytes(received)
                    ),
                    p.ink2,
                )
            } else {
                progress_el = Some(
                    el().key("core-upgrade-progress")
                        .w_full()
                        .pt(4.0)
                        .child(shimmer_bar("core-upgrade-shimmer", p)),
                );
                (format!("正在下载新内核 {target_label}…"), p.ink2)
            }
        } else {
            progress_el = Some(
                el().key("core-upgrade-progress")
                    .w_full()
                    .pt(4.0)
                    .child(shimmer_bar("core-upgrade-shimmer", p)),
            );
            if *stage == UpgradeStage::Authorizing {
                ("等待管理员授权 · 取消后继续使用当前内核".into(), p.ink2)
            } else {
                (format!("{} {target_label}…", stage.label()), p.ink2)
            }
        }
    } else if let CoreStatus::RollingBack { to_version, reason } = &s.app.core_status {
        let target_label = format_core_version_label(to_version);
        title_row = title_row.child(pill("正在回滚", p.warn_ink, p.warn_soft, false));
        progress_el = Some(
            el().key("core-upgrade-progress")
                .w_full()
                .pt(4.0)
                .child(shimmer_bar("core-upgrade-shimmer", p)),
        );
        (
            format!("升级失败，正在回滚至 {target_label}：{reason}"),
            p.warn_ink,
        )
    } else if checking {
        progress_el = Some(
            el().key("core-upgrade-progress")
                .w_full()
                .pt(4.0)
                .child(shimmer_bar("core-upgrade-shimmer", p)),
        );
        ("正在检查 meow-rs 新版本…".to_string(), p.ink2)
    } else {
        match &s.app.core_update {
            Some(info) if info.is_newer => {
                let latest_label = format_core_version_label(&info.latest_version);
                title_row = title_row.child(pill(
                    format!("发现 {latest_label}"),
                    p.good_ink,
                    p.good_soft,
                    false,
                ));
                let color = if s.app.core_compatibility == CompatibilityStatus::BelowMinimum {
                    p.bad_ink
                } else {
                    p.ink2
                };
                (
                    format!(
                        "发现新版本 {latest_label}{compat_tag} · 切换内核时连接会短暂中断，端口保持不变"
                    ),
                    color,
                )
            }
            Some(info) => match s.app.core_compatibility {
                CompatibilityStatus::BelowMinimum => {
                    ("当前已是最新版本 · 低于最低支持版本".to_string(), p.bad_ink)
                }
                CompatibilityStatus::Supported | CompatibilityStatus::UnverifiedHigher => {
                    let label = match info.channel {
                        UpdateChannel::Stable => "当前已是最新正式版",
                        UpdateChannel::Alpha => "当前已是最新 Alpha 版",
                    };
                    (label.to_string(), p.good_ink)
                }
            },
            None => match s.app.core_compatibility {
                CompatibilityStatus::BelowMinimum => {
                    ("独立版本化内核 · 低于最低支持版本".to_string(), p.bad_ink)
                }
                CompatibilityStatus::Supported | CompatibilityStatus::UnverifiedHigher => {
                    ("升级内核时连接会短暂中断，应用保持打开".into(), p.ink3)
                }
            },
        }
    };

    let channel_seg = seg_container(
        "settings:update-channel-seg",
        p,
        vec![
            seg_item(
                "ch-stable",
                "稳定版",
                s.app.settings.update_channel == UpdateChannel::Stable,
                p,
                |st| {
                    st.dispatch(UiCommand::SetUpdateChannel(UpdateChannel::Stable));
                },
            ),
            seg_item(
                "ch-alpha",
                "Alpha",
                s.app.settings.update_channel == UpdateChannel::Alpha,
                p,
                |st| {
                    st.dispatch(UiCommand::SetUpdateChannel(UpdateChannel::Alpha));
                },
            ),
        ],
    );

    // 检查更新常驻，与升级按钮同排；通道分段在标题下方，动作区只留按钮。升级/回滚进行中
    // 以 busy 标签替代动作按钮。
    let mut core_actions = row().items_center().gap(8.0);
    if s.app.update_restore.is_active()
        || matches!(s.app.app_update, AppUpdateStatus::Installing { .. })
    {
        core_actions =
            core_actions.child(el().key("core-upgrade-busy").child(tag("等待应用就绪", p)));
    } else if busy {
        core_actions = core_actions.child(el().key("core-upgrade-busy").child(tag(
            if rolling_back {
                "回滚中…"
            } else {
                "升级中…"
            },
            p,
        )));
    } else if checking {
        core_actions = core_actions.child(el().key("core-check-busy").child(tag("检查中…", p)));
    } else {
        core_actions = core_actions.child(button_ghost(
            "core-check-update",
            None,
            "检查更新",
            false,
            false,
            p,
            |st| {
                st.dispatch(UiCommand::CheckCoreUpdate);
            },
        ));
        if let Some(info) = &s.app.core_update
            && info.is_newer
        {
            let target = info.latest_version.clone();
            let ch = info.channel;
            core_actions = core_actions.child(button_primary(
                "core-upgrade",
                None,
                "升级内核",
                p,
                move |st| {
                    st.dispatch(UiCommand::StartCoreUpgrade {
                        version: target.clone(),
                        channel: ch,
                    });
                },
            ));
        }
    }

    let mut left_col = col().grow(1.0).min_w(0.0).gap(4.0).child(title_row).child(
        text(subtitle_text)
            .font(sans(12.0, 400.0).lh(17.0))
            .color(subtitle_color)
            .w_full()
            .min_w(0.0)
            .wrap(),
    );
    if let Some(bar) = progress_el {
        left_col = left_col.child(bar);
    }
    left_col = left_col.child(el().pt(4.0).child(channel_seg));

    let core_update_row = row()
        .key("core-update-row")
        .w_full()
        .px(18.0)
        .py(14.0)
        .gap(16.0)
        .items_center()
        .justify_between()
        .border_sides([0.0, 0.0, 1.0, 0.0], p.line)
        .child(left_col)
        .child(core_actions);

    let lv_seg = seg_container(
        "settings:log-level-seg",
        p,
        vec![
            seg_item(
                "set-lv-dbg",
                "调试",
                s.app.settings.log_level == LogLevel::Debug,
                p,
                |st| {
                    st.dispatch(UiCommand::SetLogLevel(LogLevel::Debug));
                },
            ),
            seg_item(
                "set-lv-inf",
                "信息",
                s.app.settings.log_level == LogLevel::Info,
                p,
                |st| {
                    st.dispatch(UiCommand::SetLogLevel(LogLevel::Info));
                },
            ),
            seg_item(
                "set-lv-wrn",
                "警告",
                s.app.settings.log_level == LogLevel::Warning,
                p,
                |st| {
                    st.dispatch(UiCommand::SetLogLevel(LogLevel::Warning));
                },
            ),
            seg_item(
                "set-lv-err",
                "错误",
                s.app.settings.log_level == LogLevel::Error,
                p,
                |st| {
                    st.dispatch(UiCommand::SetLogLevel(LogLevel::Error));
                },
            ),
        ],
    );

    vec![
        core_update_row,
        setting_row(
            "配置文件",
            &s.app.config_path_display,
            row()
                .items_center()
                .gap(8.0)
                .child(button_ghost(
                    "set-reveal-cfg",
                    None,
                    "在访达中显示",
                    false,
                    false,
                    p,
                    |st| {
                        st.dispatch(UiCommand::RevealConfigFile);
                    },
                ))
                .child(button_tonal(
                    "set-reload-cfg",
                    None,
                    "重新载入",
                    p,
                    |st| {
                        st.dispatch(UiCommand::ReloadConfig);
                    },
                )),
            false,
            p,
        ),
        setting_row("日志级别", "排查问题时再调高", lv_seg, true, p),
    ]
}

fn general_section(s: &UiState, p: &Palette) -> El {
    let login = s.app.settings.launch_at_login;
    let body = card(p)
        .key("set-general-card")
        .child(setting_row(
            "自动检测出口",
            "线路变更后，经本机代理访问 Cloudflare 检测出口 IP。关闭后可手动检测。",
            switch_control(
                "set-auto-exit",
                !s.app.settings.manual_exit_check,
                false,
                p,
                |st| {
                    let mut cfg = st.app.settings.clone();
                    cfg.manual_exit_check = !cfg.manual_exit_check;
                    st.dispatch(UiCommand::SaveSettings(cfg));
                },
            ),
            false,
            p,
        ))
        .child(setting_row(
            "截图隐私模式",
            "仅显示流量和运行摘要，隐藏地址、节点、订阅及通知详情。",
            switch_control("set-privacy", s.app.settings.privacy_mode, false, p, |st| {
                let mut cfg = st.app.settings.clone();
                cfg.privacy_mode = true;
                st.dispatch(UiCommand::SaveSettings(cfg));
            }),
            false,
            p,
        ))
        .w_full()
        .child(setting_row(
            "登录时打开",
            "开机后在菜单栏静默运行",
            switch_control("set-login-item", login, false, p, move |st| {
                st.dispatch(UiCommand::SetLaunchAtLogin(!login));
            }),
            true,
            p,
        ))
        .into_el();
    section("通用", None, body, p)
}
